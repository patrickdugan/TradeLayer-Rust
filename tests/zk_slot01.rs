//! End-to-end tests for TradeLayer's hardened Slot 0x01 Keccak-WHIR settlement flow
//! (`ZK_VAULT_CREATE` type 39 / `0x27` and `ZK_SETTLE` type 40 / `0x28`).
//!
//! Covers:
//! - 80-byte OP_RETURN wire bounds (48 B `ZK_VAULT_CREATE`, 79 B compact `ZK_SETTLE(vault_seq_id)`,
//!   107 B full `ZK_SETTLE(vault_id)`, rejection of `vault_seq_id == 0`).
//! - Sequential `vault_seq_id` assignment, `TLRG\x05` snapshot round-trip (preserving `TLRG\x01..03`
//!   when empty), and `main_hash` coverage of `next_vault_seq_id` + per-vault `seq_id`.
//! - Deterministic mock & sidecar pre-spawn negative checks (missing `.proof`, corrupted proof hash,
//!   missing `.manifest.json`, missing `<vk_hash>.policy.json`, malformed policy, missing `<lf_hash>.lf.json`).
//! - Real `tl-whir-slot01` binary end-to-end hardened verification:
//!   1. Compact 79-byte `ZK_SETTLE(SeqId)` (`nonce = 1`) AND full 107-byte `ZK_SETTLE(Full)` (`nonce = 2`)
//!      settling cleanly while reusing the same pinned commitment root across nonces.
//!   2. Rogue dummy-witness proof (cryptographically valid WHIR proof for a fake witness satisfying
//!      the exact predicate) rejected with zero balance or `main_hash` change.
//!   3. Rogue `LinearForm` (1 weight altered in `<lf_hash>.lf.json`) AND out-of-range predicate
//!      rejected with zero balance or `main_hash` change.
//!   4. Reorg rollback & `seq_id` reassignment safety: Vault A (`seq_id = 1`) rolled back to restore
//!      `next_vault_seq_id = 1`, Vault B created on competing fork (`seq_id = 1`, distinct `vault_id`),
//!      Vault A's compact `ZK_SETTLE(SeqId(1))` rejected because `Slot01PublicInputs.vault_id` binds
//!      Vault B's full 32-byte `vault_id`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tradelayer_core::chain::{BlockHeader, BlockId, Tip};
use tradelayer_core::consensus_source::{
    SourceBlockMode, SourceConsensusConfig, SourceConsensusPolicy, SourceDisposition,
    SourceTransaction, UnverifiedSourceBlock,
};
use tradelayer_core::economic::{EconomicConfig, EconomicState, SettlementPolicy};
use tradelayer_core::economic_chain::{DurableEconomicChain, EconomicChain, EconomicChainConfig};
use tradelayer_core::joint::JointProtocolState;
use tradelayer_core::ledger::{AccountId, Ledger, Operation, PropertyId, PropertyKind, TxId};
use tradelayer_core::network_profile::TradeLayerMainnet;
use tradelayer_core::registry::Registry;
use tradelayer_core::storage::Recovery;
use tradelayer_core::tally::FeeRoute;
use tradelayer_core::validity_source::SourceValue as V;
use tradelayer_core::zk_nova::keccak::keccak256;
use tradelayer_core::zk_slot01::*;
use tradelayer_core::zk_verify::{
    zk_row_payload, ZkFeePolicy, ZkNodeFrame, ZkVerifier, ZkWireError,
};

const NET: TradeLayerMainnet = TradeLayerMainnet::Bitcoin;

fn acct(name: &str) -> AccountId {
    AccountId::try_from(name).unwrap()
}

fn prop(id: u32) -> PropertyId {
    PropertyId::try_from(id).unwrap()
}

fn txid(tag: u8) -> TxId {
    TxId::from_bytes([tag; 32])
}

fn anchor() -> Tip {
    Tip {
        height: 100,
        id: BlockId([0xaa; 32]),
    }
}

fn bootstrap_ledger() -> Ledger {
    let mut ledger = Ledger::new();
    ledger
        .apply(
            txid(200),
            Operation::CreateProperty {
                id: prop(1),
                issuer: acct("issuer"),
                kind: PropertyKind::Fixed,
                initial_atoms: 1_000_000,
            },
        )
        .unwrap();
    ledger
}

fn build_chain(rollback_limit: usize) -> (EconomicChain, EconomicChainConfig) {
    let ledger = bootstrap_ledger();
    let joint = JointProtocolState::from_bootstrap_unverified(
        NET,
        acct("issuer"),
        ledger.clone(),
        BTreeSet::new(),
    )
    .unwrap();
    let fee = ZkFeePolicy {
        property: prop(1),
        amount_atoms: 0,
        sink: acct("issuer"),
    };
    let economics = EconomicConfig {
        native_entitlements: None,
        insurance: None,
        network: NET,
        anchor: anchor(),
        contract: 1.try_into().unwrap(),
        collateral: prop(1),
        inverse: false,
        notional: "1".parse().unwrap(),
        initial_margin_per_contract: "1".parse().unwrap(),
        fee_route: FeeRoute::Native(1),
        policy: SettlementPolicy::ConservingV1,
        funding: None,
        marking: None,
        liquidation: None,
        amm: None,
        contract_binding: None,
        source_consensus: Some(SourceConsensusConfig {
            zk_verify: Some(fee),
            bootstrap_commitment: EconomicState::source_bootstrap_commitment(&joint).unwrap(),
            catalog_bootstrap_commitment: None,
            policy: SourceConsensusPolicy::ConservingSequentialV1,
        }),
    };
    let config = EconomicChainConfig {
        economics,
        admin: acct("issuer"),
        permitted_spot_properties: BTreeSet::new(),
        rollback_limit,
    };
    let chain = EconomicChain::new_unverified(config.clone(), ledger).unwrap();
    (chain, config)
}

fn zk_row(position: u32, id_byte: u8, sender: &str, vout: u32, frame: &[u8]) -> SourceTransaction {
    SourceTransaction {
        position,
        txid: txid(id_byte),
        payload: zk_row_payload(frame),
        marker: V::String("tl".into()),
        sender: V::String(sender.into()),
        reference: V::Object(vec![("vout".into(), V::number(f64::from(vout)))]),
        sender_amount: V::number(0.0),
        reference_amount: V::number(0.0),
    }
}

fn next_block(
    chain: &EconomicChain,
    block_marker: u8,
    rows: Vec<SourceTransaction>,
) -> UnverifiedSourceBlock {
    UnverifiedSourceBlock {
        network: NET,
        header: BlockHeader {
            height: chain.tip().height + 1,
            id: BlockId([block_marker; 32]),
            parent: chain.tip().id,
        },
        mode: SourceBlockMode::Realtime,
        transactions: rows,
    }
}

fn apply_block(
    chain: &mut EconomicChain,
    block_marker: u8,
    rows: Vec<SourceTransaction>,
    verifier: &dyn ZkVerifier,
) -> Vec<(SourceDisposition, String)> {
    let block = next_block(chain, block_marker, rows);
    let report = chain
        .apply_source_zk_unverified_block(&block, verifier)
        .unwrap();
    report
        .receipts
        .into_iter()
        .map(|r| (r.disposition, r.reason))
        .collect()
}

fn apply_durable_block(
    chain: &mut DurableEconomicChain,
    block_marker: u8,
    rows: Vec<SourceTransaction>,
    verifier: &dyn ZkVerifier,
) -> Vec<(SourceDisposition, String)> {
    let head = chain.head().unwrap();
    let block = next_block(chain.chain().unwrap(), block_marker, rows);
    let (_new_head, report) = chain
        .apply_source_zk_unverified_block(head, &block, verifier)
        .unwrap();
    report
        .receipts
        .into_iter()
        .map(|r| (r.disposition, r.reason))
        .collect()
}

fn durable_state(chain: &DurableEconomicChain) -> &EconomicState {
    chain.chain().unwrap().state()
}

fn tickers() -> BTreeMap<String, u32> {
    BTreeMap::from([("MLSETTLE".to_owned(), 1)])
}

fn unique_temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dirname = format!("tl_slot01_test_{label}_{}_{}", std::process::id(), seq);
    let candidates = [std::env::temp_dir(), PathBuf::from("/dev/shm")];
    for base in candidates {
        let dir = base.join(&dirname);
        let _ = fs::remove_dir_all(&dir);
        if fs::create_dir_all(&dir).is_ok() {
            return dir;
        }
    }
    panic!("unable to create temp directory for test {label}");
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// Wire Frame Bounds (<= 80-Byte Bitcoin OP_RETURN Policy) & `vault_seq_id`
// ---------------------------------------------------------------------------

#[test]
fn slot01_wire_frames_fit_within_80_byte_op_return_limit() {
    let vk_hash = [0x42u8; 32];
    let create = ZkVaultCreatePayload {
        property_id: 1,
        amount: 10_000,
        slot_id: SLOT01_ID,
        vk_hash,
    };
    let create_frame = create.encode_frame();
    assert_eq!(create_frame.len(), ZK_VAULT_CREATE_FRAME_LEN);
    assert_eq!(create_frame.len(), 48);
    assert!(create_frame.len() <= 80);
    assert!(ZkNodeFrame::is_zk_frame(&create_frame));
    assert_eq!(
        ZkNodeFrame::decode(&create_frame).unwrap(),
        ZkNodeFrame::VaultCreate(create)
    );

    // Every strict prefix and every extra trailing byte is rejected.
    for cut in 0..create_frame.len() {
        assert!(ZkNodeFrame::decode(&create_frame[..cut]).is_err());
    }
    let mut extended = create_frame.clone();
    extended.push(0);
    assert_eq!(
        ZkNodeFrame::decode(&extended),
        Err(ZkWireError::TrailingBytes)
    );

    let vault_id = [0x19u8; 32];
    let proof_hash = [0x55u8; 32];
    let payout_commitment = [0x77u8; 32];

    let settle_compact = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(1),
        nonce: 1,
        proof_hash,
        payout_commitment,
    };
    let compact_frame = settle_compact.encode_frame();
    assert_eq!(compact_frame.len(), ZK_SETTLE_COMPACT_FRAME_LEN);
    assert_eq!(compact_frame.len(), 79);
    assert!(compact_frame.len() <= 80);
    assert!(ZkNodeFrame::is_zk_frame(&compact_frame));
    assert_eq!(
        ZkNodeFrame::decode(&compact_frame).unwrap(),
        ZkNodeFrame::Settle(settle_compact)
    );

    // Compact frame with vault_seq_id == 0 is strictly rejected.
    let zero_seq_frame = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(0),
        nonce: 1,
        proof_hash,
        payout_commitment,
    }
    .encode_frame();
    assert_eq!(zero_seq_frame.len(), 79);
    assert_eq!(
        ZkNodeFrame::decode(&zero_seq_frame),
        Err(ZkWireError::InvalidVaultSeqId)
    );

    let settle_full = ZkSettlePayload {
        vault_id: VaultIdRef::Full(vault_id),
        nonce: 2,
        proof_hash,
        payout_commitment,
    };
    let full_frame = settle_full.encode_frame();
    assert_eq!(full_frame.len(), ZK_SETTLE_FULL_FRAME_LEN);
    assert_eq!(full_frame.len(), 107);
    assert_eq!(
        ZkNodeFrame::decode(&full_frame).unwrap(),
        ZkNodeFrame::Settle(settle_full)
    );

    // Any intermediate/trailing length on ZK_SETTLE is rejected.
    let mut bad_len = compact_frame.clone();
    bad_len.push(0);
    assert!(ZkNodeFrame::decode(&bad_len).is_err());
    let mut full_extended = full_frame.clone();
    full_extended.push(0);
    assert_eq!(
        ZkNodeFrame::decode(&full_extended),
        Err(ZkWireError::TrailingBytes)
    );
}

// ---------------------------------------------------------------------------
// Case 1: Vault Creation, Sequential `seq_id`, Balance Deduction & TLRG\x05
// ---------------------------------------------------------------------------

#[test]
fn case1_vault_creation_seq_id_assignment_and_tlrg_v5_snapshot() {
    // Empty registry preserves pre-Slot01 snapshot format (NOT TLRG\x05).
    let empty_reg_bytes = Registry::new(acct("issuer")).snapshot_bytes().unwrap();
    assert_ne!(&empty_reg_bytes[..5], b"TLRG\x05");

    let (mut chain, config) = build_chain(8);
    let verifier = MockSlot01Verifier::new();
    let vk_hash = keccak256(b"slot01-test-vk-v1");

    assert_eq!(
        chain
            .state()
            .joint()
            .registry()
            .next_zk_slot01_vault_seq_id(),
        1
    );
    let hash_before = compute_consensus_main_hash(chain.state(), &tickers());

    // Invalid slot (0x02) and over-balance lock are rejected with zero state mutation.
    let bad_slot = ZkVaultCreatePayload {
        property_id: 1,
        amount: 500,
        slot_id: 2,
        vk_hash,
    }
    .encode_frame();
    let over_balance = ZkVaultCreatePayload {
        property_id: 1,
        amount: 2_000_000,
        slot_id: SLOT01_ID,
        vk_hash,
    }
    .encode_frame();
    let res = apply_block(
        &mut chain,
        1,
        vec![
            zk_row(0, 10, "issuer", 0, &bad_slot),
            zk_row(1, 11, "issuer", 0, &over_balance),
        ],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(res[1].0, SourceDisposition::EconomicRejected);
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct("issuer")),
        1_000_000
    );
    assert_eq!(chain.state().joint().registry().zk_slot01_vault_count(), 0);
    assert_eq!(
        chain
            .state()
            .joint()
            .registry()
            .next_zk_slot01_vault_seq_id(),
        1
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_before
    );

    // Valid ZK_VAULT_CREATE #1 locking 10,000 units into Slot 0x01 -> seq_id = 1.
    let valid_create_1 = ZkVaultCreatePayload {
        property_id: 1,
        amount: 10_000,
        slot_id: SLOT01_ID,
        vk_hash,
    }
    .encode_frame();
    let res = apply_block(
        &mut chain,
        2,
        vec![zk_row(0, 12, "issuer", 0, &valid_create_1)],
        &verifier,
    );
    let expected_vid_1 = compute_vault_id(txid(12), 0, &acct("issuer"), prop(1));
    assert_eq!(res[0].0, SourceDisposition::Applied);
    assert_eq!(res[0].1, slot01_reason_vault_created(&expected_vid_1));

    // Exact balance deduction, escrow reconciliation & seq_id = 1.
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct("issuer")),
        990_000
    );
    let escrow_1 = vault_escrow_account(&expected_vid_1).unwrap();
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &escrow_1),
        10_000
    );
    let reg = chain.state().joint().registry();
    assert_eq!(reg.next_zk_slot01_vault_seq_id(), 2);
    let vault_1 = reg
        .zk_slot01_vault(&expected_vid_1)
        .expect("vault #1 persisted in registry");
    assert_eq!(vault_1.seq_id, 1);
    assert_eq!(vault_1.creator, acct("issuer"));
    assert_eq!(vault_1.property_id, prop(1));
    assert_eq!(vault_1.balance, 10_000);
    assert_eq!(vault_1.nonce, 0);
    assert_eq!(vault_1.slot_id, SLOT01_ID);
    assert_eq!(vault_1.vk_hash, vk_hash);
    assert_eq!(reg.zk_slot01_vault_by_seq_id(1), Some(vault_1));
    assert_eq!(reg.zk_slot01_vault_by_seq_id(0), None);
    assert_eq!(reg.zk_slot01_vault_by_seq_id(2), None);

    // Registry snapshot uses TLRG\x05 when vaults exist.
    let reg_snap = reg.snapshot_bytes().unwrap();
    assert_eq!(&reg_snap[..5], b"TLRG\x05");

    let hash_after_1 = compute_consensus_main_hash(chain.state(), &tickers());
    assert_ne!(hash_after_1, hash_before);

    // Valid ZK_VAULT_CREATE #2 -> seq_id = 2, next_vault_seq_id = 3.
    let valid_create_2 = ZkVaultCreatePayload {
        property_id: 1,
        amount: 2_500,
        slot_id: SLOT01_ID,
        vk_hash,
    }
    .encode_frame();
    let res = apply_block(
        &mut chain,
        3,
        vec![zk_row(0, 13, "issuer", 1, &valid_create_2)],
        &verifier,
    );
    let expected_vid_2 = compute_vault_id(txid(13), 1, &acct("issuer"), prop(1));
    assert_eq!(res[0].0, SourceDisposition::Applied);
    assert_ne!(expected_vid_1, expected_vid_2);
    let reg = chain.state().joint().registry();
    assert_eq!(reg.next_zk_slot01_vault_seq_id(), 3);
    assert_eq!(reg.zk_slot01_vault_by_seq_id(2).unwrap().vault_id, expected_vid_2);
    assert_eq!(reg.zk_slot01_vault_by_seq_id(2).unwrap().seq_id, 2);

    let hash_after_2 = compute_consensus_main_hash(chain.state(), &tickers());
    assert_ne!(hash_after_2, hash_after_1);

    // Full TLRG\x05 checkpoint round-trips bit-for-bit cleanly.
    let checkpoint = chain.checkpoint_bytes().unwrap();
    let restored =
        EconomicChain::from_checkpoint_bytes(&checkpoint, config, chain.tip()).unwrap();
    assert_eq!(restored, chain);
    assert_eq!(
        restored
            .state()
            .joint()
            .registry()
            .next_zk_slot01_vault_seq_id(),
        3
    );
}

// ---------------------------------------------------------------------------
// Cases 2, 3, 4, 5 + Compact/Full + Rollback (Deterministic Mock Verifier)
// ---------------------------------------------------------------------------

#[test]
fn cases_2_3_4_5_settle_3_payees_replay_missing_blob_tamper_and_rollback() {
    let (mut chain, config) = build_chain(16);
    let mut verifier = MockSlot01Verifier::new();
    let vk_hash = keccak256(b"slot01-test-vk-v1");

    // 1. Create vault (10,000 units locked by issuer -> seq_id = 1).
    let create_frame = ZkVaultCreatePayload {
        property_id: 1,
        amount: 10_000,
        slot_id: SLOT01_ID,
        vk_hash,
    }
    .encode_frame();
    let res = apply_block(
        &mut chain,
        1,
        vec![zk_row(0, 1, "issuer", 0, &create_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::Applied);
    let vault_id = compute_vault_id(txid(1), 0, &acct("issuer"), prop(1));
    assert_eq!(
        chain
            .state()
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .seq_id,
        1
    );
    let tip_before_settle = chain.tip();
    let hash_before_settle = compute_consensus_main_hash(chain.state(), &tickers());

    // 2. CASE 2: Valid compact 79-byte ZK_SETTLE(SeqId(1)) releasing to 3 dynamic payees.
    let payouts_1 = vec![
        Slot01Payout {
            address: acct("payee_c"),
            property_id: prop(1),
            amount: 200,
        },
        Slot01Payout {
            address: acct("payee_a"),
            property_id: prop(1),
            amount: 500,
        },
        Slot01Payout {
            address: acct("payee_b"),
            property_id: prop(1),
            amount: 300,
        },
    ];
    let (proof_hash_1, payout_commit_1) = verifier
        .register_valid(
            b"TLW1-mock-valid-proof-n1".to_vec(),
            vault_id,
            1,
            vk_hash,
            payouts_1,
        )
        .unwrap();
    let settle_n1_frame = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(1),
        nonce: 1,
        proof_hash: proof_hash_1,
        payout_commitment: payout_commit_1,
    }
    .encode_frame();
    assert_eq!(settle_n1_frame.len(), 79);

    let res = apply_block(
        &mut chain,
        2,
        vec![zk_row(0, 2, "unprivileged_relayer", 0, &settle_n1_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::Applied);
    assert!(res[0].1.starts_with(ZK_SLOT01_SETTLED_PREFIX));
    assert_eq!(verifier.calls(), 1);

    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct("payee_a")),
        500
    );
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct("payee_b")),
        300
    );
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct("payee_c")),
        200
    );
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct("unprivileged_relayer")),
        0
    );
    let vault = chain
        .state()
        .joint()
        .registry()
        .zk_slot01_vault(&vault_id)
        .unwrap();
    assert_eq!(vault.balance, 9_000);
    assert_eq!(vault.nonce, 1);
    let hash_after_settle_1 = compute_consensus_main_hash(chain.state(), &tickers());
    assert_ne!(hash_after_settle_1, hash_before_settle);

    // 2b. Full 107-byte ZK_SETTLE(Full(vault_id), nonce=2) also settles cleanly.
    let payouts_2 = vec![Slot01Payout {
        address: acct("payee_d"),
        property_id: prop(1),
        amount: 400,
    }];
    let (proof_hash_2, payout_commit_2) = verifier
        .register_valid(
            b"TLW1-mock-valid-proof-n2".to_vec(),
            vault_id,
            2,
            vk_hash,
            payouts_2,
        )
        .unwrap();
    let settle_n2_full_frame = ZkSettlePayload {
        vault_id: VaultIdRef::Full(vault_id),
        nonce: 2,
        proof_hash: proof_hash_2,
        payout_commitment: payout_commit_2,
    }
    .encode_frame();
    assert_eq!(settle_n2_full_frame.len(), 107);
    let res = apply_block(
        &mut chain,
        3,
        vec![zk_row(0, 3, "unprivileged_relayer", 0, &settle_n2_full_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::Applied);
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct("payee_d")),
        400
    );
    assert_eq!(
        chain
            .state()
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .balance,
        8_600
    );
    assert_eq!(
        chain
            .state()
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .nonce,
        2
    );
    let hash_after_settle_2 = compute_consensus_main_hash(chain.state(), &tickers());
    assert_ne!(hash_after_settle_2, hash_after_settle_1);

    // 3. CASE 3: Replayed nonce=1 rejected with ZERO balance change and verifier NOT invoked.
    let calls_before_replay = verifier.calls();
    let res = apply_block(
        &mut chain,
        4,
        vec![zk_row(0, 4, "unprivileged_relayer", 0, &settle_n1_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert!(
        res[0].1.contains("InvalidZkVaultNonce"),
        "expected nonce rejection, got {}",
        res[0].1
    );
    assert_eq!(
        verifier.calls(),
        calls_before_replay,
        "replayed nonce must fail before spawning verifier"
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_after_settle_2
    );

    // 4. CASE 4: Missing sidecar proof blob rejected cleanly as a deterministic no-op.
    let missing_proof_hash = keccak256(b"this-proof-blob-does-not-exist-in-sidecar");
    let settle_missing_frame = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(1),
        nonce: 3,
        proof_hash: missing_proof_hash,
        payout_commitment: payout_commit_1,
    }
    .encode_frame();
    let res = apply_block(
        &mut chain,
        5,
        vec![zk_row(0, 5, "unprivileged_relayer", 0, &settle_missing_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(
        res[0].1,
        slot01_reason_rejected(Slot01Reject::MissingProofBlob)
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_after_settle_2
    );

    // 5. CASE 5: Tampered payout recipient rejected because payout_commitment fails WHIR transcript.
    let tampered_payouts = vec![
        Slot01Payout {
            address: acct("attacker_evil"),
            property_id: prop(1),
            amount: 500,
        },
        Slot01Payout {
            address: acct("payee_b"),
            property_id: prop(1),
            amount: 300,
        },
        Slot01Payout {
            address: acct("payee_c"),
            property_id: prop(1),
            amount: 200,
        },
    ];
    let tampered_commitment = compute_payout_commitment(&tampered_payouts).unwrap();
    let tampered_proof_bytes = b"TLW1-proof-bound-to-original-payees".to_vec();
    let tampered_proof_hash = keccak256(&tampered_proof_bytes);
    verifier.register_entry(
        tampered_proof_hash,
        MockSlot01ProofEntry {
            proof_bytes: tampered_proof_bytes,
            payouts: tampered_payouts,
            transcript_payout_commitment: payout_commit_1,
            transcript_vault_id: vault_id,
            transcript_nonce: 3,
            transcript_vk_hash: vk_hash,
        },
    );
    let settle_tampered_frame = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(1),
        nonce: 3,
        proof_hash: tampered_proof_hash,
        payout_commitment: tampered_commitment,
    }
    .encode_frame();
    let res = apply_block(
        &mut chain,
        6,
        vec![zk_row(0, 6, "unprivileged_relayer", 0, &settle_tampered_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(res[0].1, slot01_reason_rejected(Slot01Reject::InvalidProof));
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct("attacker_evil")),
        0
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_after_settle_2
    );

    // 6. Checkpoint round-trip & Reorg rollback back to before settlement and back to anchor.
    let checkpoint = chain.checkpoint_bytes().unwrap();
    let restored =
        EconomicChain::from_checkpoint_bytes(&checkpoint, config, chain.tip()).unwrap();
    assert_eq!(restored, chain);

    chain.rollback_to_tip(tip_before_settle).unwrap();
    assert_eq!(
        chain
            .state()
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .balance,
        10_000
    );
    assert_eq!(
        chain
            .state()
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .nonce,
        0
    );
    assert_eq!(
        chain
            .state()
            .joint()
            .registry()
            .next_zk_slot01_vault_seq_id(),
        2
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_before_settle
    );

    // Roll back past vault creation to anchor -> next_vault_seq_id restores to 1!
    chain.rollback_to_tip(anchor()).unwrap();
    assert_eq!(chain.state().joint().registry().zk_slot01_vault_count(), 0);
    assert_eq!(
        chain
            .state()
            .joint()
            .registry()
            .next_zk_slot01_vault_seq_id(),
        1
    );
}

// ---------------------------------------------------------------------------
// Sidecar Negative Pre-Checks via Real `Slot01SubprocessVerifier`
// ---------------------------------------------------------------------------

#[test]
fn subprocess_verifier_rejects_missing_sidecar_policy_and_lf_deterministically() {
    let tmp = TempDirGuard(unique_temp_dir("sidecar_neg"));
    let sidecar_dir = tmp.0.join("sidecar");
    fs::create_dir_all(&sidecar_dir).unwrap();

    // Even with a nonexistent binary path, every sidecar integrity/presence check must fail
    // closed deterministically BEFORE spawning a subprocess.
    let verifier = Slot01SubprocessVerifier::new(
        tmp.0.join("nonexistent-verifier-bin"),
        sidecar_dir.clone(),
        *b"REGT",
    );

    let (mut chain, _) = build_chain(8);
    let vk_hash = keccak256(b"vk-sidecar-neg");
    let vk_hex = encode_hex(&vk_hash);
    let create_frame = ZkVaultCreatePayload {
        property_id: 1,
        amount: 5_000,
        slot_id: SLOT01_ID,
        vk_hash,
    }
    .encode_frame();
    let res = apply_block(
        &mut chain,
        1,
        vec![zk_row(0, 20, "issuer", 0, &create_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::Applied);
    let hash_locked = compute_consensus_main_hash(chain.state(), &tickers());

    let payouts = vec![Slot01Payout {
        address: acct("payee_a"),
        property_id: prop(1),
        amount: 100,
    }];
    let payout_commit = compute_payout_commitment(&payouts).unwrap();

    // A) Missing `.proof` file.
    let ph_missing = keccak256(b"missing-blob");
    let settle_missing = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(1),
        nonce: 1,
        proof_hash: ph_missing,
        payout_commitment: payout_commit,
    }
    .encode_frame();
    let res = apply_block(
        &mut chain,
        2,
        vec![zk_row(0, 21, "relayer", 0, &settle_missing)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(
        res[0].1,
        slot01_reason_rejected(Slot01Reject::MissingProofBlob)
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_locked
    );

    // B) `.proof` exists, but bytes do not hash to `proof_hash`.
    let expected_ph = keccak256(b"good-proof-bytes");
    let expected_ph_hex = encode_hex(&expected_ph);
    fs::write(
        sidecar_dir.join(format!("{expected_ph_hex}.proof")),
        b"corrupted-proof-bytes",
    )
    .unwrap();
    let settle_frame = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(1),
        nonce: 1,
        proof_hash: expected_ph,
        payout_commitment: payout_commit,
    }
    .encode_frame();
    let res = apply_block(
        &mut chain,
        3,
        vec![zk_row(0, 22, "relayer", 0, &settle_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(
        res[0].1,
        slot01_reason_rejected(Slot01Reject::ProofHashMismatch)
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_locked
    );

    // C) `.proof` hash matches, but `.manifest.json` is missing.
    fs::write(
        sidecar_dir.join(format!("{expected_ph_hex}.proof")),
        b"good-proof-bytes",
    )
    .unwrap();
    let res = apply_block(
        &mut chain,
        4,
        vec![zk_row(0, 23, "relayer", 0, &settle_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(
        res[0].1,
        slot01_reason_rejected(Slot01Reject::MissingManifest)
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_locked
    );

    // D) Valid minimal `.manifest.json` (no witness_size/linear_form!), missing `<vk_hash>.policy.json`.
    let manifest_json = r#"{"payouts":[{"address":"payee_a","property_id":1,"amount":100}],"claimed_eval":42}"#;
    fs::write(
        sidecar_dir.join(format!("{expected_ph_hex}.manifest.json")),
        manifest_json,
    )
    .unwrap();
    let res = apply_block(
        &mut chain,
        5,
        vec![zk_row(0, 24, "relayer", 0, &settle_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(
        res[0].1,
        slot01_reason_rejected(Slot01Reject::MissingPolicy)
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_locked
    );

    // E) Malformed `<vk_hash>.policy.json` (missing `linear_form_hash`).
    fs::write(
        sidecar_dir.join(format!("{vk_hex}.policy.json")),
        format!(r#"{{"vk_hash":"{vk_hex}"}}"#),
    )
    .unwrap();
    let res = apply_block(
        &mut chain,
        6,
        vec![zk_row(0, 25, "relayer", 0, &settle_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(
        res[0].1,
        slot01_reason_rejected(Slot01Reject::MalformedPolicy)
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_locked
    );

    // F) Valid `<vk_hash>.policy.json`, missing `<lf_hash>.lf.json`.
    let lf_hash = keccak256(b"missing-lf");
    let lf_hex = encode_hex(&lf_hash);
    fs::write(
        sidecar_dir.join(format!("{vk_hex}.policy.json")),
        format!(r#"{{"vk_hash":"{vk_hex}","linear_form_hash":"{lf_hex}"}}"#),
    )
    .unwrap();
    let res = apply_block(
        &mut chain,
        7,
        vec![zk_row(0, 26, "relayer", 0, &settle_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(
        res[0].1,
        slot01_reason_rejected(Slot01Reject::MissingLinearForm)
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_locked
    );
}

// ---------------------------------------------------------------------------
// REAL `tl-whir-slot01` Binary Hardened Integration Helpers
// ---------------------------------------------------------------------------

fn locate_real_slot01_binary() -> Option<PathBuf> {
    if let Some(env_bin) = std::env::var_os(SLOT01_BIN_ENV).filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return Some(p);
        }
    }
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        manifest_dir.join("../tl-whir-slot01/target/release/tl-whir-slot01"),
        manifest_dir.join("../tl-whir-slot01/target/release/tl-whir-slot01.exe"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn binary_is_executable_here(bin: &Path) -> bool {
    Command::new(bin)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

struct CommittedBundle {
    vk_hash: [u8; 32],
    vk_hex: String,
    lf_hex: String,
    pinned_root_hex: String,
    policy_path: PathBuf,
    lf_path: PathBuf,
    state_path: PathBuf,
    eval_c0: u64,
}

fn build_witness_and_weights(n: usize) -> (Vec<u64>, Vec<u64>, u64) {
    let witness: Vec<u64> = (0..n as u64).map(|i| (i * 17 + 5) % 500).collect();
    let weights: Vec<u64> = (0..n as u64).map(|i| (i * 31 + 7) % 1_000).collect();
    let eval: u64 = witness
        .iter()
        .zip(weights.iter())
        .map(|(&a, &b)| a * b)
        .sum();
    (witness, weights, eval)
}

fn write_witness_json(path: &Path, witness: &[u64], weights: &[u64]) {
    let w_csv: Vec<String> = witness.iter().map(u64::to_string).collect();
    let c_csv: Vec<String> = weights.iter().map(u64::to_string).collect();
    let body = format!(
        r#"{{"witness":[{}],"linear_form":{{"kind":"covector","weights":[{}]}}}}"#,
        w_csv.join(","),
        c_csv.join(",")
    );
    fs::write(path, body).unwrap();
}

fn run_slot01_commit(
    bin: &Path,
    work_dir: &Path,
    tag: &str,
    witness: &[u64],
    weights: &[u64],
    predicate_json: &str,
) -> CommittedBundle {
    let witness_path = work_dir.join(format!("{tag}_witness.json"));
    let policy_path = work_dir.join(format!("{tag}_policy.json"));
    let lf_path = work_dir.join(format!("{tag}_lf.json"));
    let state_path = work_dir.join(format!("{tag}_state.bin"));
    write_witness_json(&witness_path, witness, weights);

    let out = Command::new(bin)
        .args([
            "commit",
            "--witness",
            witness_path.to_str().unwrap(),
            "--predicate",
            predicate_json,
            "--pow-bits",
            "10",
            "--rate",
            "4",
            "--out-policy",
            policy_path.to_str().unwrap(),
            "--out-linear-form",
            lf_path.to_str().unwrap(),
            "--out-prover-state",
            state_path.to_str().unwrap(),
        ])
        .output()
        .expect("run tl-whir-slot01 commit");
    assert!(
        out.status.success(),
        "tl-whir-slot01 commit failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed = parse_json(core::str::from_utf8(&out.stdout).unwrap()).unwrap();
    let vk_hex = parsed
        .field("vk_hash")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    let lf_hex = parsed
        .field("linear_form_hash")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    let pinned_root_hex = parsed
        .field("pinned_commitment_root")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    let eval_c0 = parsed
        .field("eval_preview_limbs")
        .and_then(JsonValue::as_array)
        .unwrap()[0]
        .as_u64()
        .unwrap();
    let vk_hash = decode_hex_fixed::<32>(&vk_hex).unwrap();
    CommittedBundle {
        vk_hash,
        vk_hex,
        lf_hex,
        pinned_root_hex,
        policy_path,
        lf_path,
        state_path,
        eval_c0,
    }
}

fn stage_policy_and_lf(sidecar_dir: &Path, bundle: &CommittedBundle) {
    fs::copy(
        &bundle.policy_path,
        sidecar_dir.join(format!("{}.policy.json", bundle.vk_hex)),
    )
    .unwrap();
    fs::copy(
        &bundle.lf_path,
        sidecar_dir.join(format!("{}.lf.json", bundle.lf_hex)),
    )
    .unwrap();
}

struct ProvedSettlement {
    proof_hash: [u8; 32],
    proof_hash_hex: String,
    payout_commitment: [u8; 32],
    claimed_eval_hex: String,
    proof_path: PathBuf,
    resolved_pi_path: PathBuf,
}

fn payouts_to_json_array(payouts: &[Slot01Payout]) -> String {
    let items: Vec<String> = payouts
        .iter()
        .map(|p| {
            format!(
                r#"{{"address":"{}","property_id":{},"amount":{}}}"#,
                p.address.as_str(),
                p.property_id.get(),
                p.amount
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

fn run_slot01_prove(
    bin: &Path,
    work_dir: &Path,
    tag: &str,
    bundle: &CommittedBundle,
    vault_id: &[u8; 32],
    nonce: u64,
    payouts: &[Slot01Payout],
) -> ProvedSettlement {
    let payout_commitment = compute_payout_commitment(payouts).unwrap();
    let pi_in_path = work_dir.join(format!("{tag}_pi_in.json"));
    let proof_path = work_dir.join(format!("{tag}.proof"));
    let meta_path = work_dir.join(format!("{tag}_meta.json"));
    let resolved_pi_path = work_dir.join(format!("{tag}_pi_resolved.json"));

    let pi_in_str = format!(
        r#"{{"version":1,"slot_id":1,"chain_id":"REGT","vault_id":"{}","nonce":{},"vk_hash":"{}","payouts":{},"payout_commitment":"{}"}}"#,
        encode_hex(vault_id),
        nonce,
        bundle.vk_hex,
        payouts_to_json_array(payouts),
        encode_hex(&payout_commitment),
    );
    fs::write(&pi_in_path, &pi_in_str).unwrap();

    let out = Command::new(bin)
        .args([
            "prove",
            "--policy",
            bundle.policy_path.to_str().unwrap(),
            "--linear-form",
            bundle.lf_path.to_str().unwrap(),
            "--prover-state",
            bundle.state_path.to_str().unwrap(),
            "--public-inputs",
            pi_in_path.to_str().unwrap(),
            "--out-proof",
            proof_path.to_str().unwrap(),
            "--out-meta",
            meta_path.to_str().unwrap(),
            "--out-public-inputs",
            resolved_pi_path.to_str().unwrap(),
        ])
        .output()
        .expect("run tl-whir-slot01 prove");
    assert!(
        out.status.success(),
        "tl-whir-slot01 prove failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let meta_text = fs::read_to_string(&meta_path).unwrap();
    let meta = parse_json(&meta_text).unwrap();
    let proof_hash_hex = meta
        .field("proof_hash")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    let claimed_eval_hex = meta
        .field("claimed_eval_hex")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned();
    let proof_hash = decode_hex_fixed::<32>(&proof_hash_hex).unwrap();
    assert_eq!(keccak256(&fs::read(&proof_path).unwrap()), proof_hash);

    ProvedSettlement {
        proof_hash,
        proof_hash_hex,
        payout_commitment,
        claimed_eval_hex,
        proof_path,
        resolved_pi_path,
    }
}

/// Stages `<proof_hash>.proof` and a minimal `<proof_hash>.manifest.json` carrying ONLY
/// `payouts` + `claimed_eval` (exercising the hardened contract where neither `witness_size`,
/// `linear_form`, `vk_hash`, nor `vault_id` need appear in the manifest).
fn stage_minimal_proof_and_manifest(
    sidecar_dir: &Path,
    proof_path: &Path,
    proof_hash_hex: &str,
    payouts: &[Slot01Payout],
    claimed_eval_json_literal: &str,
) {
    fs::copy(proof_path, sidecar_dir.join(format!("{proof_hash_hex}.proof"))).unwrap();
    let manifest = format!(
        r#"{{"payouts":{},"claimed_eval":{}}}"#,
        payouts_to_json_array(payouts),
        claimed_eval_json_literal,
    );
    fs::write(
        sidecar_dir.join(format!("{proof_hash_hex}.manifest.json")),
        manifest,
    )
    .unwrap();
}

// ---------------------------------------------------------------------------
// REAL `tl-whir-slot01` Hardened Suite: Scenarios 1, 2, 3a, 3b + Tamper/Replay
// ---------------------------------------------------------------------------

#[test]
fn real_whir_slot01_hardened_compact_full_rogue_witness_rogue_lf_and_predicate() {
    let Some(bin) = locate_real_slot01_binary() else {
        eprintln!("SKIP real_whir_slot01_hardened: tl-whir-slot01 binary not found");
        return;
    };
    if !binary_is_executable_here(&bin) {
        eprintln!(
            "SKIP real_whir_slot01_hardened: {} is not runnable on this OS target",
            bin.display()
        );
        return;
    }

    let tmp = TempDirGuard(unique_temp_dir("real_whir_hardened"));
    let work_dir = tmp.0.join("work");
    let sidecar_dir = tmp.0.join("sidecar");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&work_dir).unwrap();
    fs::create_dir_all(&sidecar_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    // 1. Commit real witness + fixed covector + SignedBaseFieldRange predicate around `eval`.
    let (witness, weights, eval) = build_witness_and_weights(64);
    let pred_json = format!(
        r#"{{"kind":"signed_base_field_range","min_i64":{},"max_i64":{}}}"#,
        (eval as i64) - 10,
        (eval as i64) + 10
    );
    let bundle = run_slot01_commit(&bin, &work_dir, "real", &witness, &weights, &pred_json);
    assert_eq!(bundle.eval_c0, eval);
    stage_policy_and_lf(&sidecar_dir, &bundle);

    let (mem_chain, config) = build_chain(16);
    let verifier = Slot01SubprocessVerifier::new(bin.clone(), sidecar_dir.clone(), *b"REGT")
        .with_timeout(Duration::from_secs(10));
    let mut chain =
        DurableEconomicChain::initialize(&journal_dir, mem_chain, anchor()).unwrap();

    // Create Vault 1 (seq_id = 1) locking 10,000 atoms bound to hardened `vk_hash`.
    let create_frame = ZkVaultCreatePayload {
        property_id: 1,
        amount: 10_000,
        slot_id: SLOT01_ID,
        vk_hash: bundle.vk_hash,
    }
    .encode_frame();
    let res = apply_durable_block(
        &mut chain,
        1,
        vec![zk_row(0, 1, "issuer", 0, &create_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::Applied);
    let vault_id = compute_vault_id(txid(1), 0, &acct("issuer"), prop(1));
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .seq_id,
        1
    );
    let hash_after_create = compute_consensus_main_hash(durable_state(&chain), &tickers());

    // -----------------------------------------------------------------------
    // SCENARIO 1A: Compact 79-byte ZK_SETTLE(SeqId(1), nonce = 1) -> 3 payees
    // -----------------------------------------------------------------------
    let payouts_1 = vec![
        Slot01Payout {
            address: acct("payee_alpha"),
            property_id: prop(1),
            amount: 500,
        },
        Slot01Payout {
            address: acct("payee_beta"),
            property_id: prop(1),
            amount: 300,
        },
        Slot01Payout {
            address: acct("payee_gamma"),
            property_id: prop(1),
            amount: 200,
        },
    ];
    let proved_1 = run_slot01_prove(
        &bin, &work_dir, "n1", &bundle, &vault_id, 1, &payouts_1,
    );
    stage_minimal_proof_and_manifest(
        &sidecar_dir,
        &proved_1.proof_path,
        &proved_1.proof_hash_hex,
        &payouts_1,
        &format!(r#""{}""#, proved_1.claimed_eval_hex),
    );
    let settle_compact_n1 = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(1),
        nonce: 1,
        proof_hash: proved_1.proof_hash,
        payout_commitment: proved_1.payout_commitment,
    }
    .encode_frame();
    assert_eq!(settle_compact_n1.len(), 79);

    let res = apply_durable_block(
        &mut chain,
        2,
        vec![zk_row(0, 2, "relayer", 0, &settle_compact_n1)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::Applied, "reason: {}", res[0].1);
    assert_eq!(
        durable_state(&chain)
            .ledger()
            .available_atoms(prop(1), &acct("payee_alpha")),
        500
    );
    assert_eq!(
        durable_state(&chain)
            .ledger()
            .available_atoms(prop(1), &acct("payee_beta")),
        300
    );
    assert_eq!(
        durable_state(&chain)
            .ledger()
            .available_atoms(prop(1), &acct("payee_gamma")),
        200
    );
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .balance,
        9_000
    );
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .nonce,
        1
    );
    let hash_after_n1 = compute_consensus_main_hash(durable_state(&chain), &tickers());
    assert_ne!(hash_after_n1, hash_after_create);

    // -----------------------------------------------------------------------
    // SCENARIO 1B: Full 107-byte ZK_SETTLE(Full(vault_id), nonce = 2)
    // Reusing the SAME pinned commitment root (`bundle`) across nonces!
    // -----------------------------------------------------------------------
    let payouts_2 = vec![
        Slot01Payout {
            address: acct("payee_alpha"),
            property_id: prop(1),
            amount: 250,
        },
        Slot01Payout {
            address: acct("payee_delta"),
            property_id: prop(1),
            amount: 150,
        },
    ];
    let proved_2 = run_slot01_prove(
        &bin, &work_dir, "n2", &bundle, &vault_id, 2, &payouts_2,
    );
    stage_minimal_proof_and_manifest(
        &sidecar_dir,
        &proved_2.proof_path,
        &proved_2.proof_hash_hex,
        &payouts_2,
        &format!(r#""{}""#, proved_2.claimed_eval_hex),
    );
    let settle_full_n2 = ZkSettlePayload {
        vault_id: VaultIdRef::Full(vault_id),
        nonce: 2,
        proof_hash: proved_2.proof_hash,
        payout_commitment: proved_2.payout_commitment,
    }
    .encode_frame();
    assert_eq!(settle_full_n2.len(), 107);

    let res = apply_durable_block(
        &mut chain,
        3,
        vec![zk_row(0, 3, "relayer", 0, &settle_full_n2)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::Applied, "reason: {}", res[0].1);
    assert_eq!(
        durable_state(&chain)
            .ledger()
            .available_atoms(prop(1), &acct("payee_alpha")),
        750
    );
    assert_eq!(
        durable_state(&chain)
            .ledger()
            .available_atoms(prop(1), &acct("payee_delta")),
        150
    );
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .balance,
        8_600
    );
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .nonce,
        2
    );
    let hash_after_n2 = compute_consensus_main_hash(durable_state(&chain), &tickers());
    assert_ne!(hash_after_n2, hash_after_n1);

    // Nonce replay check: re-submitting nonce=1 rejected cleanly with zero mutation.
    let res = apply_durable_block(
        &mut chain,
        4,
        vec![zk_row(0, 4, "relayer", 0, &settle_compact_n1)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert!(res[0].1.contains("InvalidZkVaultNonce"));
    assert_eq!(
        compute_consensus_main_hash(durable_state(&chain), &tickers()),
        hash_after_n2
    );

    // -----------------------------------------------------------------------
    // SCENARIO 2: Rogue dummy-witness proof (cryptographically valid WHIR proof
    // for a DIFFERENT witness that STILL satisfies the exact predicate!)
    // -----------------------------------------------------------------------
    // weights[0] = 7, weights[1] = 38; witness[1] = 22 >= 7.
    // Perturb witness[0] += 38 and witness[1] -= 7 => IDENTICAL inner product `eval`, DIFFERENT witness!
    let mut dummy_witness = witness.clone();
    dummy_witness[0] += weights[1];
    dummy_witness[1] -= weights[0];
    assert_ne!(dummy_witness, witness);

    let rogue_bundle = run_slot01_commit(
        &bin,
        &work_dir,
        "rogue_dummy",
        &dummy_witness,
        &weights,
        &pred_json,
    );
    assert_eq!(rogue_bundle.eval_c0, eval);
    assert_ne!(rogue_bundle.pinned_root_hex, bundle.pinned_root_hex);
    assert_ne!(rogue_bundle.vk_hash, bundle.vk_hash);

    let payouts_3 = vec![Slot01Payout {
        address: acct("payee_rogue_test"),
        property_id: prop(1),
        amount: 333,
    }];
    let rogue_proved = run_slot01_prove(
        &bin,
        &work_dir,
        "rogue_n3",
        &rogue_bundle,
        &vault_id,
        3,
        &payouts_3,
    );
    // Stage the rogue proof with a minimal manifest (no vk_hash field so it reaches real
    // `tl-whir-slot01 verify` with Vault 1's on-chain `bundle.vk_hash` & pinned policy!).
    stage_minimal_proof_and_manifest(
        &sidecar_dir,
        &rogue_proved.proof_path,
        &rogue_proved.proof_hash_hex,
        &payouts_3,
        &format!(r#""{}""#, rogue_proved.claimed_eval_hex),
    );
    let settle_rogue_n3 = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(1),
        nonce: 3,
        proof_hash: rogue_proved.proof_hash,
        payout_commitment: rogue_proved.payout_commitment,
    }
    .encode_frame();
    let res = apply_durable_block(
        &mut chain,
        5,
        vec![zk_row(0, 5, "attacker", 0, &settle_rogue_n3)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(res[0].1, slot01_reason_rejected(Slot01Reject::InvalidProof));
    assert_eq!(
        durable_state(&chain)
            .ledger()
            .available_atoms(prop(1), &acct("payee_rogue_test")),
        0
    );
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .nonce,
        2
    );
    assert_eq!(
        compute_consensus_main_hash(durable_state(&chain), &tickers()),
        hash_after_n2
    );

    // -----------------------------------------------------------------------
    // SCENARIO 3A: Rogue LinearForm (1 weight altered in `<lf_hash>.lf.json`)
    // -----------------------------------------------------------------------
    let good_n3 = run_slot01_prove(
        &bin, &work_dir, "good_n3", &bundle, &vault_id, 3, &payouts_3,
    );
    stage_minimal_proof_and_manifest(
        &sidecar_dir,
        &good_n3.proof_path,
        &good_n3.proof_hash_hex,
        &payouts_3,
        &format!(r#""{}""#, good_n3.claimed_eval_hex),
    );
    let settle_good_n3 = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(1),
        nonce: 3,
        proof_hash: good_n3.proof_hash,
        payout_commitment: good_n3.payout_commitment,
    }
    .encode_frame();

    // Mutate 1 weight in `<lf_hash>.lf.json` on disk (weights[0]: 7 -> 8).
    let lf_sidecar_path = sidecar_dir.join(format!("{}.lf.json", bundle.lf_hex));
    let original_lf_bytes = fs::read(&lf_sidecar_path).unwrap();
    let original_lf_str = String::from_utf8(original_lf_bytes.clone()).unwrap();
    let mutated_lf_str = original_lf_str.replacen("[7,", "[8,", 1);
    assert_ne!(mutated_lf_str, original_lf_str);
    fs::write(&lf_sidecar_path, mutated_lf_str.as_bytes()).unwrap();

    let res = apply_durable_block(
        &mut chain,
        6,
        vec![zk_row(0, 6, "relayer", 0, &settle_good_n3)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(res[0].1, slot01_reason_rejected(Slot01Reject::InvalidProof));
    assert_eq!(
        durable_state(&chain)
            .ledger()
            .available_atoms(prop(1), &acct("payee_rogue_test")),
        0
    );
    assert_eq!(
        compute_consensus_main_hash(durable_state(&chain), &tickers()),
        hash_after_n2
    );

    // Restore original `<lf_hash>.lf.json`.
    fs::write(&lf_sidecar_path, &original_lf_bytes).unwrap();

    // -----------------------------------------------------------------------
    // SCENARIO 3B: Out-of-range predicate rejected with zero state change
    // -----------------------------------------------------------------------
    // (i) Claim an out-of-range `claimed_eval` (`eval + 1000`, outside `[eval-10, eval+10]`) in
    //     `<proof_hash>.manifest.json` -> `tl-whir-slot01 verify` rejects on predicate check!
    let manifest_n3_path = sidecar_dir.join(format!("{}.manifest.json", good_n3.proof_hash_hex));
    let original_manifest_n3 = fs::read(&manifest_n3_path).unwrap();
    stage_minimal_proof_and_manifest(
        &sidecar_dir,
        &good_n3.proof_path,
        &good_n3.proof_hash_hex,
        &payouts_3,
        &(eval + 1_000).to_string(),
    );
    let res = apply_durable_block(
        &mut chain,
        7,
        vec![zk_row(0, 7, "relayer", 0, &settle_good_n3)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(res[0].1, slot01_reason_rejected(Slot01Reject::InvalidProof));
    assert_eq!(
        durable_state(&chain)
            .ledger()
            .available_atoms(prop(1), &acct("payee_rogue_test")),
        0
    );
    assert_eq!(
        compute_consensus_main_hash(durable_state(&chain), &tickers()),
        hash_after_n2
    );

    // (ii) Commit a second vault (seq_id = 2) with a tight predicate `[0, 10]` that excludes `eval`:
    //      prove fails closed locally AND submitting a proof claiming `eval` on Vault 2 rejects!
    let tight_pred = r#"{"kind":"signed_base_field_range","min_i64":0,"max_i64":10}"#;
    let tight_bundle = run_slot01_commit(&bin, &work_dir, "tight", &witness, &weights, tight_pred);
    stage_policy_and_lf(&sidecar_dir, &tight_bundle);
    let create_v2 = ZkVaultCreatePayload {
        property_id: 1,
        amount: 1_000,
        slot_id: SLOT01_ID,
        vk_hash: tight_bundle.vk_hash,
    }
    .encode_frame();
    let res = apply_durable_block(
        &mut chain,
        8,
        vec![zk_row(0, 8, "issuer", 0, &create_v2)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::Applied);
    let vault_id_2 = compute_vault_id(txid(8), 0, &acct("issuer"), prop(1));
    let hash_after_v2 = compute_consensus_main_hash(durable_state(&chain), &tickers());

    // Confirm `tl-whir-slot01 prove` itself refuses to prove an out-of-range predicate.
    let tight_pi_path = work_dir.join("tight_pi_in.json");
    fs::write(
        &tight_pi_path,
        format!(
            r#"{{"version":1,"slot_id":1,"chain_id":"REGT","vault_id":"{}","nonce":1,"vk_hash":"{}","payouts":{},"payout_commitment":"{}"}}"#,
            encode_hex(&vault_id_2),
            tight_bundle.vk_hex,
            payouts_to_json_array(&payouts_3),
            encode_hex(&good_n3.payout_commitment),
        ),
    )
    .unwrap();
    let tight_prove_out = Command::new(&bin)
        .args([
            "prove",
            "--policy",
            tight_bundle.policy_path.to_str().unwrap(),
            "--linear-form",
            tight_bundle.lf_path.to_str().unwrap(),
            "--prover-state",
            tight_bundle.state_path.to_str().unwrap(),
            "--public-inputs",
            tight_pi_path.to_str().unwrap(),
            "--out-proof",
            work_dir.join("tight_should_fail.proof").to_str().unwrap(),
            "--out-meta",
            work_dir.join("tight_should_fail.meta.json").to_str().unwrap(),
        ])
        .output()
        .expect("run tl-whir-slot01 prove on tight predicate");
    assert!(
        !tight_prove_out.status.success(),
        "prove must reject witness whose eval violates pinned predicate"
    );

    // Restore Vault 1's valid `good_n3` manifest (which claims `eval`, outside `[0, 10]`) and try
    // to settle Vault 2 (`seq_id = 2`) with it -> rejected by tight predicate!
    fs::write(&manifest_n3_path, &original_manifest_n3).unwrap();
    let settle_tight_v2 = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(2),
        nonce: 1,
        proof_hash: good_n3.proof_hash,
        payout_commitment: good_n3.payout_commitment,
    }
    .encode_frame();
    let res = apply_durable_block(
        &mut chain,
        9,
        vec![zk_row(0, 9, "relayer", 0, &settle_tight_v2)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(res[0].1, slot01_reason_rejected(Slot01Reject::InvalidProof));
    assert_eq!(
        compute_consensus_main_hash(durable_state(&chain), &tickers()),
        hash_after_v2
    );

    // (iii) Now submit the restored genuine `good_n3` settlement on Vault 1 (`seq_id = 1`, `nonce = 3`):
    //       MUST succeed now that `<lf_hash>.lf.json` and `<ph>.manifest.json` are intact!
    let res = apply_durable_block(
        &mut chain,
        10,
        vec![zk_row(0, 10, "relayer", 0, &settle_good_n3)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::Applied, "reason: {}", res[0].1);
    assert_eq!(
        durable_state(&chain)
            .ledger()
            .available_atoms(prop(1), &acct("payee_rogue_test")),
        333
    );
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .nonce,
        3
    );

    // Tampered payout recipient on Vault 1 (`nonce = 4`): swap recipient in manifest & commitment
    // while reusing `good_n3.proof` -> WHIR transcript rejects with zero state change.
    let hash_after_n3 = compute_consensus_main_hash(durable_state(&chain), &tickers());
    let tampered_payouts = vec![Slot01Payout {
        address: acct("attacker_evil"),
        property_id: prop(1),
        amount: 333,
    }];
    let tampered_commit = compute_payout_commitment(&tampered_payouts).unwrap();
    stage_minimal_proof_and_manifest(
        &sidecar_dir,
        &good_n3.proof_path,
        &good_n3.proof_hash_hex,
        &tampered_payouts,
        &format!(r#""{}""#, good_n3.claimed_eval_hex),
    );
    let settle_tampered = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(1),
        nonce: 4,
        proof_hash: good_n3.proof_hash,
        payout_commitment: tampered_commit,
    }
    .encode_frame();
    let res = apply_durable_block(
        &mut chain,
        11,
        vec![zk_row(0, 11, "attacker", 0, &settle_tampered)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(res[0].1, slot01_reason_rejected(Slot01Reject::InvalidProof));
    assert_eq!(
        durable_state(&chain)
            .ledger()
            .available_atoms(prop(1), &acct("attacker_evil")),
        0
    );
    assert_eq!(
        compute_consensus_main_hash(durable_state(&chain), &tickers()),
        hash_after_n3
    );

    // Durable journal recovery preserves both vaults, seq_ids, next_vault_seq_id = 3, and main_hash.
    let expected_head = chain.head().unwrap();
    let expected_state = durable_state(&chain).clone();
    drop(chain);
    let (reopened, _report) = DurableEconomicChain::load(
        &journal_dir,
        config,
        expected_head,
        Recovery::RejectIncompleteTail,
    )
    .unwrap();
    assert_eq!(durable_state(&reopened), &expected_state);
    assert_eq!(
        durable_state(&reopened)
            .joint()
            .registry()
            .next_zk_slot01_vault_seq_id(),
        3
    );
    assert_eq!(
        compute_consensus_main_hash(durable_state(&reopened), &tickers()),
        hash_after_n3
    );
}

// ---------------------------------------------------------------------------
// REAL `tl-whir-slot01` Scenario 4: Reorg Rollback & `seq_id` Reassignment Safety
// ---------------------------------------------------------------------------

#[test]
fn real_whir_slot01_reorg_rollback_seq_id_reassignment_safety() {
    let Some(bin) = locate_real_slot01_binary() else {
        eprintln!("SKIP real_whir_slot01_reorg: tl-whir-slot01 binary not found");
        return;
    };
    if !binary_is_executable_here(&bin) {
        eprintln!(
            "SKIP real_whir_slot01_reorg: {} is not runnable on this OS target",
            bin.display()
        );
        return;
    }

    let tmp = TempDirGuard(unique_temp_dir("real_whir_reorg"));
    let work_dir = tmp.0.join("work");
    let sidecar_dir = tmp.0.join("sidecar");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&work_dir).unwrap();
    fs::create_dir_all(&sidecar_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    let (witness, weights, eval) = build_witness_and_weights(64);
    let pred_json = format!(
        r#"{{"kind":"signed_base_field_range","min_i64":{},"max_i64":{}}}"#,
        (eval as i64) - 10,
        (eval as i64) + 10
    );
    let bundle = run_slot01_commit(&bin, &work_dir, "reorg", &witness, &weights, &pred_json);
    stage_policy_and_lf(&sidecar_dir, &bundle);

    let (mem_chain, config) = build_chain(16);
    let verifier = Slot01SubprocessVerifier::new(bin.clone(), sidecar_dir.clone(), *b"REGT")
        .with_timeout(Duration::from_secs(10));
    let mut chain =
        DurableEconomicChain::initialize(&journal_dir, mem_chain, anchor()).unwrap();

    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .next_zk_slot01_vault_seq_id(),
        1
    );
    let hash_at_anchor = compute_consensus_main_hash(durable_state(&chain), &tickers());

    // Fork A, Block 101A: Create Vault A (txid(201), seq_id = 1).
    let create_frame = ZkVaultCreatePayload {
        property_id: 1,
        amount: 5_000,
        slot_id: SLOT01_ID,
        vk_hash: bundle.vk_hash,
    }
    .encode_frame();
    let res = apply_durable_block(
        &mut chain,
        0xA1,
        vec![zk_row(0, 201, "issuer", 0, &create_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::Applied);
    let vault_id_a = compute_vault_id(txid(201), 0, &acct("issuer"), prop(1));
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id_a)
            .unwrap()
            .seq_id,
        1
    );
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .next_zk_slot01_vault_seq_id(),
        2
    );

    // Prove a real settlement for Vault A (`vault_id_a`, `nonce = 1`).
    let payouts = vec![Slot01Payout {
        address: acct("payee_reorg"),
        property_id: prop(1),
        amount: 500,
    }];
    let proved_a = run_slot01_prove(
        &bin,
        &work_dir,
        "vault_a_n1",
        &bundle,
        &vault_id_a,
        1,
        &payouts,
    );
    // Stage Vault A's proof with minimal manifest (no `vault_id` field) so the verifier
    // is forced to pass Vault B's full 32-byte `vault_id_b` into `tl-whir-slot01 verify`!
    stage_minimal_proof_and_manifest(
        &sidecar_dir,
        &proved_a.proof_path,
        &proved_a.proof_hash_hex,
        &payouts,
        &format!(r#""{}""#, proved_a.claimed_eval_hex),
    );
    let vault_a_compact_settle = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(1),
        nonce: 1,
        proof_hash: proved_a.proof_hash,
        payout_commitment: proved_a.payout_commitment,
    }
    .encode_frame();
    assert_eq!(vault_a_compact_settle.len(), 79);

    // REORG: Roll back Block 101A to anchor (height 100)!
    let head_before_reorg = chain.head().unwrap();
    let rolled_head = chain.rollback_to(head_before_reorg, anchor()).unwrap();
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .zk_slot01_vault_count(),
        0
    );
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .next_zk_slot01_vault_seq_id(),
        1
    );
    assert_eq!(
        compute_consensus_main_hash(durable_state(&chain), &tickers()),
        hash_at_anchor
    );

    // Reopen durable chain from disk to prove durable rollback restored `next_vault_seq_id = 1`.
    drop(chain);
    let (mut chain, _report) = DurableEconomicChain::load(
        &journal_dir,
        config,
        rolled_head,
        Recovery::RejectIncompleteTail,
    )
    .unwrap();
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .next_zk_slot01_vault_seq_id(),
        1
    );

    // Fork B, Block 101B: Create DIFFERENT Vault B (txid(202), same vk_hash!) -> gets seq_id = 1!
    let res = apply_durable_block(
        &mut chain,
        0xB1,
        vec![zk_row(0, 202, "issuer", 0, &create_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::Applied);
    let vault_id_b = compute_vault_id(txid(202), 0, &acct("issuer"), prop(1));
    assert_ne!(vault_id_a, vault_id_b);
    let vault_b = durable_state(&chain)
        .joint()
        .registry()
        .zk_slot01_vault_by_seq_id(1)
        .expect("Vault B assigned seq_id = 1 on competing fork");
    assert_eq!(vault_b.vault_id, vault_id_b);
    assert_eq!(vault_b.seq_id, 1);
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .next_zk_slot01_vault_seq_id(),
        2
    );
    let hash_fork_b_before = compute_consensus_main_hash(durable_state(&chain), &tickers());

    // Fork B, Block 102B: Replay Vault A's compact 79-byte `ZK_SETTLE(seq_id = 1)` against Vault B!
    // MUST REJECT in `tl-whir-slot01 verify` because `Slot01PublicInputs.vault_id` carries
    // Vault B's FULL 32-byte `vault_id_b`, which breaks WHIR transcript binding for Vault A's proof!
    let res = apply_durable_block(
        &mut chain,
        0xB2,
        vec![zk_row(0, 203, "attacker_reorg_replay", 0, &vault_a_compact_settle)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(res[0].1, slot01_reason_rejected(Slot01Reject::InvalidProof));
    assert_eq!(
        durable_state(&chain)
            .ledger()
            .available_atoms(prop(1), &acct("payee_reorg")),
        0
    );
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id_b)
            .unwrap()
            .balance,
        5_000
    );
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id_b)
            .unwrap()
            .nonce,
        0
    );
    assert_eq!(
        compute_consensus_main_hash(durable_state(&chain), &tickers()),
        hash_fork_b_before
    );

    // Also verify that if Vault A's full resolved public-inputs JSON (carrying `vault_id_a`) is
    // placed as the manifest, the manifest cross-check rejects it even earlier (`ManifestFieldMismatch`).
    fs::copy(
        &proved_a.resolved_pi_path,
        sidecar_dir.join(format!("{}.manifest.json", proved_a.proof_hash_hex)),
    )
    .unwrap();
    let res = apply_durable_block(
        &mut chain,
        0xB3,
        vec![zk_row(0, 204, "attacker_reorg_replay", 0, &vault_a_compact_settle)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(
        res[0].1,
        slot01_reason_rejected(Slot01Reject::ManifestFieldMismatch)
    );
    assert_eq!(
        compute_consensus_main_hash(durable_state(&chain), &tickers()),
        hash_fork_b_before
    );

    // Sanity check: a genuine proof bound to Vault B's full 32-byte `vault_id_b` settles cleanly
    // via compact 79-byte `ZK_SETTLE(seq_id = 1)`!
    let proved_b = run_slot01_prove(
        &bin,
        &work_dir,
        "vault_b_n1",
        &bundle,
        &vault_id_b,
        1,
        &payouts,
    );
    stage_minimal_proof_and_manifest(
        &sidecar_dir,
        &proved_b.proof_path,
        &proved_b.proof_hash_hex,
        &payouts,
        &format!(r#""{}""#, proved_b.claimed_eval_hex),
    );
    let vault_b_compact_settle = ZkSettlePayload {
        vault_id: VaultIdRef::SeqId(1),
        nonce: 1,
        proof_hash: proved_b.proof_hash,
        payout_commitment: proved_b.payout_commitment,
    }
    .encode_frame();
    let res = apply_durable_block(
        &mut chain,
        0xB4,
        vec![zk_row(0, 205, "relayer", 0, &vault_b_compact_settle)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::Applied, "reason: {}", res[0].1);
    assert_eq!(
        durable_state(&chain)
            .ledger()
            .available_atoms(prop(1), &acct("payee_reorg")),
        500
    );
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id_b)
            .unwrap()
            .balance,
        4_500
    );
    assert_eq!(
        durable_state(&chain)
            .joint()
            .registry()
            .zk_slot01_vault(&vault_id_b)
            .unwrap()
            .nonce,
        1
    );
}
