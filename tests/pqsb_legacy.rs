//! End-to-end integration tests for TradeLayer's bare PQSB-Legacy post-quantum
//! L1 custody & unilateral-exit rail:
//! - Real Bitcoin mainnet PQSB-Legacy funding & spend verification (blocks 978,535 / 978,560)
//! - Live Bitcoin Core v31.1.0 mined regtest blocks fed directly into `admission::admit_block`
//!   and `node_ingest::NodeIngest::admit` (Commit `ref:0` Vault ID attribution + Withdraw
//!   bare PQSB-Legacy sender authentication + P2A CPFP exclusion)
//! - Pure-Rust consensus witness/`scriptSig` mutation fuzzer (100% rejection)
//! - Encrypted AES-256-GCM vault persistence, pre-solved unilateral exit, P2A CPFP child,
//!   and direct-to-miner OTS retry safety + mempool-leak guard
//! - L2 ML-DSA-65 channel epoch binding & disjoint rollover enforcement.

use std::collections::BTreeMap;
use tradelayer_core::admission::{
    admit_block, pqsb_vault_address, AdmissionContext, AdmissionNetwork, CandidateOutcome,
    ParentOutpoint, ParentOutput, ParentOutputSource, ParentSourceError,
};
use tradelayer_core::bitcoin_inclusion::BitcoinPowProfile;
use tradelayer_core::bitcoin_standard_input::{
    check_bitcoin_input_against_claimed_parent_output, check_bitcoin_standard_input,
    BitcoinInputTemplate, BITCOIN_STANDARD_INPUT_FLAGS,
};
use tradelayer_core::bitcoin_witness_binding::BitcoinWitnessRules;
use tradelayer_core::bootstrap::{BootstrapControl, ClaimedNodeIdentity};
use tradelayer_core::chain::{BlockId, Tip};
use tradelayer_core::consensus_source::SourceBlockMode;
use tradelayer_core::daemon::{
    Daemon, ObservationRpc, ObservationRpcError, ObservationStore, ObserverConfig,
};
use tradelayer_core::network_profile::TradeLayerMainnet;
use tradelayer_core::node_ingest::{
    NodeBinding, NodeIngest, NodeIngestConfig, PrevoutProvider, PQSB_ADMISSION_SCOPE,
};
use tradelayer_core::pqsb_legacy::{
    hex_decode, inspect_pqsb_legacy_script, parse_push_only_script_sig, verify_pqsb_legacy_input,
    EpochChannelBinding, MlDsa65KeyCommitment, PqsbLegacyError, PqsbLegacyLock, PqsbLegacyParams,
    PqsbNetwork, PqsbVaultId, RawTx, TxOut, DEFAULT_PAST_LOCKTIME, MAX_LEGACY_SCRIPT_BYTES,
    MAX_LEGACY_SCRIPT_OPS, P2A_MIN_VALUE_SATS, P2A_SCRIPT_PUBKEY, SEQ_BIP68_DISABLE,
};
use tradelayer_core::pqsb_relay::{
    DirectMinerRelay, MinerSubmissionReceipt, RelayError, SafeDirectMinerSubmitter,
    SubmissionJournalEntry,
};
use tradelayer_core::pqsb_vault_store::{
    build_cpfp_p2a_child_plan, EncryptedVaultEnvelope, PqsbVaultRecord, SealedVaultStatus,
    VaultStoreError,
};
use tradelayer_core::validity_source::SourceValue;

const MAINNET_FUNDING_HEX: &str = include_str!("../fixtures/pqsb_legacy_mainnet_124_funding.hex");
const MAINNET_SPEND_HEX: &str = include_str!("../fixtures/pqsb_legacy_mainnet_124_spend.hex");
const REGTEST_BLOCKS_JSON: &str = include_str!("../fixtures/pqsb_legacy_regtest_blocks.json");

fn json_str_field<'a>(doc: &'a str, key: &str) -> &'a str {
    let needle = format!("\"{key}\": \"");
    let start = doc.find(&needle).expect("json key") + needle.len();
    let end = doc[start..].find('"').expect("closing quote") + start;
    &doc[start..end]
}

fn json_u64_field(doc: &str, key: &str) -> u64 {
    let needle = format!("\"{key}\": ");
    let start = doc.find(&needle).expect("json num key") + needle.len();
    let tail = &doc[start..];
    let end = tail
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(tail.len());
    tail[..end].parse().expect("valid u64")
}

fn block_id_from_display_hex(hex: &str) -> BlockId {
    let bytes = hex_decode(hex).expect("valid block hex");
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    BlockId(arr)
}

fn txid_raw_from_display_hex(hex: &str) -> [u8; 32] {
    let mut bytes = hex_decode(hex).expect("valid txid hex");
    bytes.reverse();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    arr
}

fn push_bytes_script(item: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let n = item.len();
    if n == 0 {
        out.push(0x00);
    } else if n == 1 && (1..=16).contains(&item[0]) {
        out.push(0x50 + item[0]);
    } else if n <= 75 {
        out.push(n as u8);
        out.extend_from_slice(item);
    } else if n <= 255 {
        out.push(0x4c);
        out.push(n as u8);
        out.extend_from_slice(item);
    } else {
        out.push(0x4d);
        out.extend_from_slice(&(n as u16).to_le_bytes());
        out.extend_from_slice(item);
    }
    out
}

fn encode_items_script_sig(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for item in items {
        out.extend_from_slice(&push_bytes_script(item));
    }
    out
}

struct StaticParentSource {
    entries: BTreeMap<ParentOutpoint, ParentOutput>,
}

impl ParentOutputSource for StaticParentSource {
    fn parent_output(
        &mut self,
        outpoint: &ParentOutpoint,
    ) -> Result<Option<ParentOutput>, ParentSourceError> {
        Ok(self.entries.get(outpoint).cloned())
    }
}

struct StaticPrevoutProvider {
    entries: BTreeMap<ParentOutpoint, ParentOutput>,
}

impl PrevoutProvider for StaticPrevoutProvider {
    fn parent_source(
        &mut self,
        _block: BlockId,
    ) -> Result<Box<dyn ParentOutputSource>, String> {
        Ok(Box::new(StaticParentSource {
            entries: self.entries.clone(),
        }))
    }
}

#[test]
fn mainnet_block_978535_978560_pqsb_legacy_spend_verifies_and_rejects_tamper() {
    let funding_raw = hex_decode(MAINNET_FUNDING_HEX).expect("valid mainnet funding hex");
    let spend_raw = hex_decode(MAINNET_SPEND_HEX).expect("valid mainnet spend hex");

    let funding_tx = RawTx::parse(&funding_raw).expect("parse funding tx");
    let bare_spk = &funding_tx.outputs[0].script_pubkey;
    assert_eq!(bare_spk.len(), 9_987);

    let summary = inspect_pqsb_legacy_script(bare_spk).expect("valid bare PQSB-Legacy script");
    assert_eq!(summary.script_bytes, 9_987);
    assert_eq!(summary.counted_ops, 199);
    assert_eq!(summary.d_lens, [56, 56, 56, 56]);

    let vault_id =
        PqsbVaultId::from_bare_script(PqsbNetwork::Mainnet, bare_spk).expect("vault id");
    let vault_addr = vault_id.to_address();
    assert!(vault_addr.starts_with("tlpq1"));
    assert_eq!(
        pqsb_vault_address(AdmissionNetwork::Mainnet, bare_spk).as_deref(),
        Some(vault_addr.as_str())
    );

    // 1. Direct PQSB-Legacy consensus VM verification
    let verified = verify_pqsb_legacy_input(PqsbNetwork::Mainnet, &spend_raw, 0, bare_spk)
        .expect("real Bitcoin mainnet PQSB-Legacy spend MUST verify");
    assert_eq!(verified.vault_id, vault_id);
    assert_eq!(verified.ecdsa_checks, 29);
    assert!(verified.peak_stack <= 1_000);

    // 2. TradeLayer `bitcoin_standard_input` verification (both full funding + claimed parent)
    let std_sat = check_bitcoin_standard_input(
        BITCOIN_STANDARD_INPUT_FLAGS,
        &funding_raw,
        0,
        &spend_raw,
        0,
    )
    .expect("check_bitcoin_standard_input accepts bare PQSB-Legacy");
    assert_eq!(std_sat.template(), BitcoinInputTemplate::PqsbLegacyBare);

    let claimed_sat = check_bitcoin_input_against_claimed_parent_output(
        BITCOIN_STANDARD_INPUT_FLAGS,
        &spend_raw,
        0,
        funding_tx.outputs[0].value_sats,
        bare_spk,
    )
    .expect("check_bitcoin_input_against_claimed_parent_output accepts bare PQSB-Legacy");
    assert_eq!(claimed_sat.template(), BitcoinInputTemplate::PqsbLegacyBare);
    assert!(!claimed_sat.amount_is_signed());

    // 3. 1-satoshi tamper on output 0 MUST fail verification
    let mut tampered = RawTx::parse(&spend_raw).expect("parse spend");
    tampered.outputs[0].value_sats -= 1;
    let tampered_raw = tampered.serialize(false);
    assert!(verify_pqsb_legacy_input(PqsbNetwork::Mainnet, &tampered_raw, 0, bare_spk).is_err());
    assert!(check_bitcoin_input_against_claimed_parent_output(
        BITCOIN_STANDARD_INPUT_FLAGS,
        &tampered_raw,
        0,
        funding_tx.outputs[0].value_sats,
        bare_spk,
    )
    .is_err());
}

#[test]
fn bitcoin_core_31_1_mined_regtest_commit_and_withdraw_admitted_by_tradelayer() {
    assert_eq!(
        PQSB_ADMISSION_SCOPE,
        "input0-p2pkh-p2wpkh-pqsb-legacy-bare-sighash-all"
    );

    let fund_height = json_u64_field(REGTEST_BLOCKS_JSON, "funding_block_height");
    let fund_hash = block_id_from_display_hex(json_str_field(REGTEST_BLOCKS_JSON, "funding_block_hash"));
    let fund_parent =
        block_id_from_display_hex(json_str_field(REGTEST_BLOCKS_JSON, "funding_block_parent"));
    let fund_block_raw = hex_decode(json_str_field(REGTEST_BLOCKS_JSON, "funding_block_hex")).unwrap();
    let fund_txid_raw = txid_raw_from_display_hex(json_str_field(REGTEST_BLOCKS_JSON, "funding_txid"));
    let fund_prev_txid =
        txid_raw_from_display_hex(json_str_field(REGTEST_BLOCKS_JSON, "funding_prevout_txid"));
    let fund_prev_vout = json_u64_field(REGTEST_BLOCKS_JSON, "funding_prevout_vout") as u32;
    let fund_prev_sats = json_u64_field(REGTEST_BLOCKS_JSON, "funding_prevout_sats");
    let fund_prev_spk =
        hex_decode(json_str_field(REGTEST_BLOCKS_JSON, "funding_prevout_spk_hex")).unwrap();

    let vault_script = hex_decode(json_str_field(REGTEST_BLOCKS_JSON, "vault_script_hex")).unwrap();
    let expected_vault_id_bytes =
        hex_decode(json_str_field(REGTEST_BLOCKS_JSON, "vault_id_hex")).unwrap();
    let vault_sats = json_u64_field(REGTEST_BLOCKS_JSON, "vault_sats");

    let spend_height = json_u64_field(REGTEST_BLOCKS_JSON, "spend_block_height");
    let spend_hash =
        block_id_from_display_hex(json_str_field(REGTEST_BLOCKS_JSON, "spend_block_hash"));
    let spend_parent =
        block_id_from_display_hex(json_str_field(REGTEST_BLOCKS_JSON, "spend_block_parent"));
    let spend_block_raw =
        hex_decode(json_str_field(REGTEST_BLOCKS_JSON, "spend_block_hex")).unwrap();

    // Confirm Rust canonical Vault ID matches Python regtest derivation bit-for-bit
    let vault_id = PqsbVaultId::from_bare_script(PqsbNetwork::Regtest, &vault_script).unwrap();
    assert_eq!(vault_id.digest.as_slice(), expected_vault_id_bytes.as_slice());
    let vault_addr = vault_id.to_address();
    assert!(vault_addr.starts_with("tlrpq1"));

    // Populate prevout map for both Block 106 (coinbase P2WPKH -> PQSB funding + TL Commit)
    // and Block 107 (PQSB bare vault -> TL Withdraw + P2A CPFP child)
    let mut prevouts = BTreeMap::new();
    prevouts.insert(
        ParentOutpoint {
            txid_raw: fund_prev_txid,
            vout: fund_prev_vout,
        },
        ParentOutput {
            amount_satoshis: fund_prev_sats,
            script_pubkey: fund_prev_spk,
        },
    );
    prevouts.insert(
        ParentOutpoint {
            txid_raw: fund_txid_raw,
            vout: 0,
        },
        ParentOutput {
            amount_satoshis: vault_sats,
            script_pubkey: vault_script.clone(),
        },
    );

    // --- Block 106: Funding + TradeLayer Commit (`tl41,100000,ref:0,0,,0`) ---
    let fund_ctx = AdmissionContext {
        height: fund_height,
        block: fund_hash,
        parent: fund_parent,
        pow: BitcoinPowProfile::RegtestLike,
        rules: BitcoinWitnessRules::SegwitActive,
        network: AdmissionNetwork::Regtest,
    };
    let mut source = StaticParentSource {
        entries: prevouts.clone(),
    };
    let fund_outcomes = admit_block(&fund_block_raw, &fund_ctx, &mut source)
        .expect("admit_block accepts real Bitcoin Core regtest funding block");
    assert_eq!(fund_outcomes.len(), 1);
    assert!(fund_outcomes[0].is_authenticated());

struct MockRegtestRpc {
    heights: BTreeMap<u64, BlockId>,
    raws: BTreeMap<BlockId, Vec<u8>>,
    tip: Tip,
}

impl ObservationRpc for MockRegtestRpc {
    fn verify_identity(&mut self) -> Result<ClaimedNodeIdentity, ObservationRpcError> {
        Ok(ClaimedNodeIdentity {
            network: TradeLayerMainnet::Bitcoin,
            test: false,
            genesis: TradeLayerMainnet::Bitcoin.genesis(),
        })
    }
    fn reported_tip(&mut self) -> Result<Tip, ObservationRpcError> {
        Ok(self.tip)
    }
    fn block_hash(&mut self, height: u64) -> Result<BlockId, ObservationRpcError> {
        self.heights
            .get(&height)
            .copied()
            .ok_or(ObservationRpcError::Unavailable)
    }
    fn raw_block(&mut self, hash: BlockId) -> Result<Vec<u8>, ObservationRpcError> {
        self.raws
            .get(&hash)
            .cloned()
            .ok_or(ObservationRpcError::Unavailable)
    }
}

    // --- Observe both real Bitcoin Core v31.1.0 blocks through production Daemon -> ObservationStore ---
    let mut rpc_heights = BTreeMap::new();
    rpc_heights.insert(fund_height - 1, fund_parent);
    rpc_heights.insert(fund_height, fund_hash);
    rpc_heights.insert(spend_height, spend_hash);
    let mut rpc_raws = BTreeMap::new();
    rpc_raws.insert(fund_hash, fund_block_raw.clone());
    rpc_raws.insert(spend_hash, spend_block_raw.clone());
    let rpc = MockRegtestRpc {
        heights: rpc_heights,
        raws: rpc_raws,
        tip: Tip {
            height: spend_height,
            id: spend_hash,
        },
    };
    let obs_dir = std::env::temp_dir().join(format!("tl-pqsb-obs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&obs_dir);
    std::fs::create_dir_all(&obs_dir).unwrap();
    let obs_cfg = ObserverConfig::new(
        TradeLayerMainnet::Bitcoin,
        Tip {
            height: fund_height - 1,
            id: fund_parent,
        },
    )
    .unwrap();
    let store = ObservationStore::initialize(&obs_dir, obs_cfg).unwrap();
    let mut daemon = Daemon::new(rpc, store);
    let control = BootstrapControl::default();
    let mut now = 10_000u64;
    for _ in 0..64 {
        if daemon.store().records().unwrap().len() == 2 {
            break;
        }
        now += 11_000;
        daemon.step(now, &control).unwrap();
    }
    let records = daemon.store().records().unwrap().to_vec();
    assert_eq!(records.len(), 2, "Daemon must observe both regtest blocks");
    let _ = std::fs::remove_dir_all(&obs_dir);

    let ingest = NodeIngest::new(NodeIngestConfig {
        binding: NodeBinding {
            network: TradeLayerMainnet::Bitcoin,
            base: Tip {
                height: fund_height - 1,
                id: fund_parent,
            },
        },
        admission_network: AdmissionNetwork::Regtest,
        pow: BitcoinPowProfile::RegtestLike,
        rules: BitcoinWitnessRules::SegwitActive,
        mode: SourceBlockMode::Realtime,
    });
    let mut provider = StaticPrevoutProvider {
        entries: prevouts.clone(),
    };
    let admitted_fund = ingest
        .admit(&records[0], &mut provider)
        .expect("NodeIngest admits funding + TL Commit block");
    assert_eq!(admitted_fund.report.authenticated, 1);
    assert_eq!(admitted_fund.block.transactions.len(), 1);
    let commit_row = &admitted_fund.block.transactions[0];
    assert_eq!(commit_row.payload, "41,100000,ref:0,0,,0");
    // Reference output 0 MUST resolve the 9,987 B bare PQSB-Legacy output to `tlrpq1...`!
    let SourceValue::Array(ref refs) = commit_row.reference else {
        panic!("expected reference array");
    };
    assert!(!refs.is_empty());
    let SourceValue::Object(ref ref0) = refs[0] else {
        panic!("expected ref0 object");
    };
    let ref0_addr = ref0
        .iter()
        .find(|(k, _)| k == "address")
        .map(|(_, v)| v.clone())
        .unwrap();
    assert_eq!(ref0_addr, SourceValue::String(vault_addr.clone()));

    // --- Block 107: Bare PQSB-Legacy Spend + TL Withdraw (`tl210,...`) + P2A CPFP Child ---
    let spend_ctx = AdmissionContext {
        height: spend_height,
        block: spend_hash,
        parent: spend_parent,
        pow: BitcoinPowProfile::RegtestLike,
        rules: BitcoinWitnessRules::SegwitActive,
        network: AdmissionNetwork::Regtest,
    };
    let spend_outcomes = admit_block(&spend_block_raw, &spend_ctx, &mut source)
        .expect("admit_block accepts real Bitcoin Core regtest PQSB spend + P2A CPFP block");
    assert_eq!(spend_outcomes.len(), 1);
    match &spend_outcomes[0] {
        CandidateOutcome::Authenticated { sender, .. } => {
            assert_eq!(sender.template, BitcoinInputTemplate::PqsbLegacyBare);
            assert_eq!(sender.address, vault_addr);
            assert_eq!(sender.parent_amount_satoshis, vault_sats);
            assert!(!sender.parent_amount_is_signed);
        }
        other => panic!("expected Authenticated PQSB-Legacy spend, got: {other:?}"),
    }

    let admitted_spend = ingest
        .admit(&records[1], &mut provider)
        .expect("NodeIngest admits PQSB Withdrawal + P2A CPFP block");
    assert_eq!(admitted_spend.report.authenticated, 1);
    assert_eq!(admitted_spend.block.transactions.len(), 1);
    let wd_row = &admitted_spend.block.transactions[0];
    assert_eq!(wd_row.sender, SourceValue::String(vault_addr));
    assert_eq!(wd_row.payload, "l0,1,100000,0,ref:0");
    // Reference array should contain ONLY the P2WPKH payout (output 0), NOT the 4-byte P2A anchor!
    let SourceValue::Array(ref wd_refs) = wd_row.reference else {
        panic!("expected reference array");
    };
    assert_eq!(wd_refs.len(), 1);
}

#[test]
fn rust_consensus_witness_and_scriptsig_mutation_fuzzer_rejects_all() {
    let vault_script = hex_decode(json_str_field(REGTEST_BLOCKS_JSON, "vault_script_hex")).unwrap();
    let spend_raw = hex_decode(json_str_field(REGTEST_BLOCKS_JSON, "spend_tx_hex")).unwrap();
    let honest_tx = RawTx::parse(&spend_raw).unwrap();

    // Baseline honest spend passes
    let ok = verify_pqsb_legacy_input(PqsbNetwork::Regtest, &spend_raw, 0, &vault_script)
        .expect("honest regtest spend passes");
    assert!(ok.sequence_bip68_disabled);
    assert_eq!(ok.ecdsa_checks, 29);

    let items = parse_push_only_script_sig(&honest_tx.inputs[0].script_sig).unwrap();
    assert_eq!(items.len(), 57);

    let mut total_mutations = 0usize;
    let mut check_rejected = |label: &str, mutated_raw: &[u8]| {
        total_mutations += 1;
        assert!(
            verify_pqsb_legacy_input(PqsbNetwork::Regtest, mutated_raw, 0, &vault_script).is_err(),
            "CRITICAL: Rust verifier accepted mutated spend `{label}`"
        );
    };

    let with_items = |new_items: &[Vec<u8>]| -> Vec<u8> {
        let mut tx = honest_tx.clone();
        tx.inputs[0].script_sig = encode_items_script_sig(new_items);
        tx.serialize(false)
    };

    // 1. Single-bit flip in EVERY ONE of the 57 scriptSig stack items (57 cases)
    for idx in 0..items.len() {
        let mut mut_items = items.clone();
        if mut_items[idx].is_empty() {
            mut_items[idx].push(0x01);
        } else {
            let mid = mut_items[idx].len() / 2;
            mut_items[idx][mid] ^= 0x01;
        }
        check_rejected(&format!("bitflip_item_{idx}"), &with_items(&mut_items));
    }

    // 2. Truncation by 1 byte on every non-empty item (50+ cases)
    for idx in 0..items.len() {
        if !items[idx].is_empty() {
            let mut mut_items = items.clone();
            mut_items[idx].pop();
            check_rejected(&format!("truncate_item_{idx}"), &with_items(&mut_items));
        }
    }

    // 3. Pairwise swaps of adjacent items & cross-slot scalar/opening swaps (20 cases)
    for idx in (0..items.len() - 1).step_by(3) {
        let mut mut_items = items.clone();
        if mut_items[idx] != mut_items[idx + 1] {
            mut_items.swap(idx, idx + 1);
            check_rejected(&format!("swap_{idx}_{}", idx + 1), &with_items(&mut_items));
        }
    }

    // 4. Stack-count tamper: drop last item, append dummy push, duplicate item 0
    {
        let dropped = items[..items.len() - 1].to_vec();
        check_rejected("drop_last_item", &with_items(&dropped));
        let mut extra = items.clone();
        extra.push(vec![0x01]);
        check_rejected("append_extra_item", &with_items(&extra));
        let mut dup = items.clone();
        dup.insert(0, items[0].clone());
        check_rejected("duplicate_item_0", &with_items(&dup));
    }

    // 5. Non-push opcode injected into scriptSig (OP_NOP = 0x61)
    {
        let mut tx = honest_tx.clone();
        tx.inputs[0].script_sig.push(0x61);
        check_rejected("non_push_opcode_in_scriptsig", &tx.serialize(false));
    }

    // 6. Non-SIGHASH_ALL on co-signing signature (0x02 = SIGHASH_NONE, 0x81 = ANYONECANPAY)
    for ht in [0x02u8, 0x03, 0x81] {
        let mut mut_items = items.clone();
        let last = mut_items.len() - 1;
        *mut_items[last].last_mut().unwrap() = ht;
        check_rejected(&format!("non_all_sighash_{ht:#x}"), &with_items(&mut_items));
    }

    // 7. Transaction-level tampering: output value -1 sat, OP_RETURN 1-bit flip, P2A tamper, nSequence flip
    {
        let mut tx = honest_tx.clone();
        tx.outputs[0].value_sats -= 1;
        check_rejected("tamper_payout_minus_1", &tx.serialize(false));

        let mut tx = honest_tx.clone();
        *tx.outputs[1].script_pubkey.last_mut().unwrap() ^= 0x01;
        check_rejected("tamper_op_return_1bit", &tx.serialize(false));

        let mut tx = honest_tx.clone();
        tx.outputs[2].value_sats += 1;
        check_rejected("tamper_p2a_value", &tx.serialize(false));

        let mut tx = honest_tx.clone();
        tx.inputs[0].sequence ^= 1;
        check_rejected("tamper_sequence_1bit", &tx.serialize(false));
    }

    assert!(
        total_mutations >= 130,
        "expected >=130 mutations, ran {total_mutations}"
    );
}

struct MockDirectMiner {
    exposes_mempool: bool,
    submissions: std::cell::RefCell<Vec<Vec<Vec<u8>>>>,
}

impl DirectMinerRelay for MockDirectMiner {
    fn backend_name(&self) -> &str {
        if self.exposes_mempool {
            "public-mempool-forbidden"
        } else {
            "mara-slipstream-mock"
        }
    }

    fn exposes_to_public_mempool(&self) -> bool {
        self.exposes_mempool
    }

    fn submit_nonstandard_package(
        &self,
        raw_txs: &[Vec<u8>],
    ) -> Result<MinerSubmissionReceipt, RelayError> {
        self.submissions.borrow_mut().push(raw_txs.to_vec());
        let ptx = RawTx::parse(&raw_txs[0]).unwrap();
        let child_hex = raw_txs
            .get(1)
            .map(|c| RawTx::parse(c).unwrap().txid_display_hex());
        let count = self.submissions.borrow().len() as u32;
        Ok(MinerSubmissionReceipt {
            backend: self.backend_name().to_owned(),
            parent_txid_hex: ptx.txid_display_hex(),
            cpfp_child_txid_hex: child_hex,
            accepted: true,
            miner_reference: format!("slipstream-req-{count}"),
            attempt_number: count,
        })
    }
}

#[test]
fn encrypted_vault_presolved_unilateral_exit_p2a_cpfp_and_relay_ots_safety() {
    let hd_seed = [0x5au8; 32];
    let wrong_seed = [0x5bu8; 32];
    let lock = PqsbLegacyLock::derive_from_hd_seed(&hd_seed, 42, PqsbLegacyParams::LEVEL_REGTEST_FAST)
        .unwrap();
    assert!(lock.script_pubkey.len() <= MAX_LEGACY_SCRIPT_BYTES);
    assert!(lock.counted_ops() <= MAX_LEGACY_SCRIPT_OPS);
    let vault_id = lock.vault_id(PqsbNetwork::Regtest);

    // 1. Offline pre-solved unilateral exit with payout + TradeLayer OP_RETURN + P2A CPFP anchor
    let funding_txid = [0x33u8; 32];
    let payout_spk = [vec![0x00, 0x14], vec![0x77u8; 20]].concat();
    let mut op_ret = vec![0x6a, 21];
    op_ret.extend_from_slice(b"tll0,1,100000,0,ref:0");
    let outputs = vec![
        TxOut {
            value_sats: 97_760,
            script_pubkey: payout_spk.clone(),
        },
        TxOut {
            value_sats: 0,
            script_pubkey: op_ret,
        },
        TxOut {
            value_sats: P2A_MIN_VALUE_SATS,
            script_pubkey: P2A_SCRIPT_PUBKEY.to_vec(),
        },
    ];
    let (exit_tx, _) = lock
        .solve_cpu(funding_txid, 0, outputs, DEFAULT_PAST_LOCKTIME, 1_000_000)
        .expect("CPU solver solves regtest unilateral exit");
    assert_ne!(exit_tx.inputs[0].sequence & SEQ_BIP68_DISABLE, 0);
    let exit_raw = exit_tx.serialize(false);

    // 2. Seal pre-solved exit into AES-256-GCM vault record & verify zero plaintext leakage
    let mut record = PqsbVaultRecord::new(PqsbNetwork::Regtest, &lock);
    record
        .seal_presolved_exit(funding_txid, 0, 100_000, exit_raw.clone())
        .expect("seal pre-solved exit");
    assert_eq!(record.status, SealedVaultStatus::PreSolvedImmutable);
    // Idempotent re-seal succeeds
    record
        .seal_presolved_exit(funding_txid, 0, 100_000, exit_raw.clone())
        .expect("idempotent re-seal");

    let nonce = [0x99u8; 12];
    let envelope = record.encrypt(&hd_seed, nonce).unwrap();
    let wire = envelope.to_bytes();
    // Confirm cosig_privkey & aux_secrets do NOT appear in ciphertext!
    assert!(!wire
        .windows(32)
        .any(|w| w == lock.secrets.cosig_privkey.as_slice()));
    assert!(!wire
        .windows(32)
        .any(|w| w == lock.secrets.aux_secrets[0].as_slice()));

    // Atomic disk persistence roundtrip
    let tmp_path = std::env::temp_dir().join("tl_pqsb_integration_vault.tlpqsb");
    envelope.write_atomic(&tmp_path).unwrap();
    let loaded_env = EncryptedVaultEnvelope::read_file(&tmp_path).unwrap();
    let _ = std::fs::remove_file(&tmp_path);

    let restored = PqsbVaultRecord::decrypt(&hd_seed, &loaded_env).unwrap();
    assert_eq!(restored.vault_id, vault_id);
    assert_eq!(restored.status, SealedVaultStatus::PreSolvedImmutable);
    assert_eq!(
        restored.presolved_exit.as_ref().unwrap().exit_raw_tx,
        exit_raw
    );
    // Wrong HD seed MUST fail AES-GCM authentication
    assert!(matches!(
        PqsbVaultRecord::decrypt(&wrong_seed, &loaded_env),
        Err(VaultStoreError::Crypto(_))
    ));
    // Mutated 1-bit ciphertext MUST fail authentication
    let mut bad_wire = wire.clone();
    *bad_wire.last_mut().unwrap() ^= 0x01;
    let bad_env = EncryptedVaultEnvelope::from_bytes(&bad_wire).unwrap();
    assert!(matches!(
        PqsbVaultRecord::decrypt(&hd_seed, &bad_env),
        Err(VaultStoreError::Crypto(_))
    ));

    // 3. Build P2A CPFP fee-bump child (no modification to parent tx!)
    let plan = build_cpfp_p2a_child_plan(
        restored.presolved_exit.as_ref().unwrap(),
        [0x88u8; 32],
        0,
        100_000,
        payout_spk.clone(),
        25,
    )
    .expect("build P2A CPFP child plan");
    assert!(plan.effective_package_sat_per_vb >= 25);
    assert_eq!(plan.unsigned_child.inputs[0].prev_vout, 2);
    let child_raw_1 = plan.unsigned_child.serialize(false);

    // 4. Direct-to-miner relay safety: refuse public-mempool backend, allow bit-identical retry + higher CPFP child, quarantine RBF
    let bad_relay = MockDirectMiner {
        exposes_mempool: true,
        submissions: std::cell::RefCell::new(Vec::new()),
    };
    assert!(matches!(
        SafeDirectMinerSubmitter::new(PqsbNetwork::Regtest, bad_relay),
        Err(RelayError::PublicMempoolForbidden)
    ));

    let good_relay = MockDirectMiner {
        exposes_mempool: false,
        submissions: std::cell::RefCell::new(Vec::new()),
    };
    let mut submitter = SafeDirectMinerSubmitter::new(PqsbNetwork::Regtest, good_relay).unwrap();
    let r1 = submitter
        .submit_spend_package(&lock.script_pubkey, &exit_raw, Some(&child_raw_1))
        .expect("first direct-to-miner submission succeeds");
    assert_eq!(r1.attempt_number, 1);

    // Retry with exact same parent + bumped CPFP child (higher fee) -> ALLOWED!
    let plan2 = build_cpfp_p2a_child_plan(
        restored.presolved_exit.as_ref().unwrap(),
        [0x88u8; 32],
        0,
        100_000,
        payout_spk,
        50,
    )
    .unwrap();
    let child_raw_2 = plan2.unsigned_child.serialize(false);
    let r2 = submitter
        .submit_spend_package(&lock.script_pubkey, &exit_raw, Some(&child_raw_2))
        .expect("retry with identical parent + bumped CPFP child succeeds");
    assert_eq!(r2.attempt_number, 2);

    // Mutated / RBF parent spend for the same vault outpoint -> REFUSED & QUARANTINED!
    let mut mutated_exit = exit_tx.clone();
    mutated_exit.outputs[0].value_sats -= 500;
    // Solve a second distinct spend on the SAME outpoint (simulating an illegal RBF re-solve)
    let (rbf_tx, _) = lock
        .solve_cpu(
            funding_txid,
            0,
            mutated_exit.outputs,
            DEFAULT_PAST_LOCKTIME + 1,
            1_000_000,
        )
        .unwrap();
    let rbf_raw = rbf_tx.serialize(false);
    assert_ne!(rbf_raw, exit_raw);
    assert!(matches!(
        submitter.submit_spend_package(&lock.script_pubkey, &rbf_raw, None),
        Err(RelayError::OtsMutatedSpendRefused { .. })
    ));
    assert!(matches!(
        submitter.journal_entry(vault_id, funding_txid, 0),
        Some(SubmissionJournalEntry::Quarantined { .. })
    ));
    // Vault is now permanently quarantined even if original spend is re-attempted
    assert!(matches!(
        submitter.submit_spend_package(&lock.script_pubkey, &exit_raw, None),
        Err(RelayError::VaultQuarantined)
    ));
    // Also confirm `seal_presolved_exit` quarantines on conflicting spend
    let mut record2 = restored;
    assert!(matches!(
        record2.seal_presolved_exit(funding_txid, 0, 100_000, rbf_raw),
        Err(VaultStoreError::OtsConflictQuarantined)
    ));
    assert_eq!(record2.status, SealedVaultStatus::Quarantined);
}

#[test]
fn l2_ml_dsa_65_epoch_binding_and_disjoint_rollover() {
    let seed = [0x21u8; 32];
    let lock_e1 = PqsbLegacyLock::derive_from_hd_seed(&seed, 1, PqsbLegacyParams::LEVEL_REGTEST_FAST)
        .unwrap();
    let lock_e2 = PqsbLegacyLock::derive_from_hd_seed(&seed, 2, PqsbLegacyParams::LEVEL_REGTEST_FAST)
        .unwrap();
    let vid1 = lock_e1.vault_id(PqsbNetwork::Mainnet);
    let vid2 = lock_e2.vault_id(PqsbNetwork::Mainnet);
    assert_ne!(vid1, vid2);

    // Wrong ML-DSA-65 pubkey size rejected
    assert!(MlDsa65KeyCommitment::from_pubkey_bytes(&[0u8; 32]).is_err());
    let pk_a = MlDsa65KeyCommitment::from_pubkey_bytes(&[0xaa; 1_952]).unwrap();
    let pk_b = MlDsa65KeyCommitment::from_pubkey_bytes(&[0xbb; 1_952]).unwrap();

    // Reusing the same vault ID as rollover target violates OTS and MUST fail
    let bad_binding = EpochChannelBinding {
        vault_id: vid1,
        epoch_id: 7,
        party_a_ml_dsa: pk_a,
        party_b_ml_dsa: pk_b,
        vwap_state_root: [0x11; 32],
        next_epoch_vault_id: Some(vid1),
    };
    assert!(matches!(
        bad_binding.binding_digest(),
        Err(PqsbLegacyError::OtsViolation(_))
    ));

    // Fresh disjoint rollover vault produces a standard <=80-byte OP_RETURN anchor
    let good_binding = EpochChannelBinding {
        vault_id: vid1,
        epoch_id: 7,
        party_a_ml_dsa: pk_a,
        party_b_ml_dsa: pk_b,
        vwap_state_root: [0x11; 32],
        next_epoch_vault_id: Some(vid2),
    };
    let op_ret = good_binding.to_op_return_script().unwrap();
    assert_eq!(op_ret[0], 0x6a);
    assert!(op_ret.len() <= 80);
}
