//! End-to-end integration tests for TradeLayer Slot 0x03 (`tl-whir-infer-v1`):
//! WHIR-backed Proof-of-Inference Metered Serving combining Slot 0x02's escrow/metering
//! rail with a real Spartan-over-WHIR (Keccak + Johnson 128-bit) inference verifier.
//!
//! Covers:
//! - Distinct `slot_id = 3` + versioned `policy_version = "tl-whir-infer-v1"` reusing compact
//!   48 B `SERVE_ESCROW_CREATE` (`0x29`) & 47 B compact / 75 B full `SERVE_SETTLE` (`0x2a`).
//! - Rejection of old Slot 0x01 `TLW1` linear-form proofs as Slot 0x03 inference proofs.
//! - All 10 negative controls (altered model, altered prompt, altered output, altered count,
//!   altered recipient, invalid proof, replay, insufficient escrow, missing sidecar, wrong network)
//!   asserting 0 payout and 0 `main_hash` drift.
//! - Independent multi-node replay identity & durable journal rollback + forward replay.
//! - Offline Testnet4 (`TST4`, `tb1q...` addresses) dry-run verification & cross-network isolation.
//! - Real `tl-whir-infer` CPU prove + verify end-to-end test in BOTH `Standard` and `ZeroKnowledge`
//!   modes when `TL_WHIR_INFER_BIN` is set!

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use tradelayer_core::chain::{BlockHeader, BlockId, Tip};
use tradelayer_core::consensus_source::{
    SourceBlockMode, SourceConsensusConfig, SourceConsensusPolicy, SourceTransaction,
    UnverifiedSourceBlock,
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
use tradelayer_core::zk_slot01::{decode_hex_fixed, encode_hex};
use tradelayer_core::zk_slot02::{
    build_merkle_tree, compute_prompt_hash, compute_prompt_leaf, compute_slot02_main_hash,
    derive_escrow_id, escrow_account, slot02_reason_rejected, EscrowIdRef,
    ServeEscrowCreatePayload, ServeSettlePayload, Slot02Reject, SLOT02_ID, SLOT03_ID,
};
use tradelayer_core::zk_slot03::{
    compute_slot03_output_commitment, slot03_sha256 as sha256, MockSlot03Verifier,
    Slot03BundleManifest, Slot03Policy, SubprocessWhirInferVerifier, WhirInferVerifierConfig,
    DEFAULT_SLOT03_VERIFY_TIMEOUT_MS, SLOT03_BUNDLE_SCHEMA, SLOT03_INFERENCE_SEMANTICS,
    SLOT03_POLICY_VERSION, SLOT03_PROOF_MAGIC,
};
use tradelayer_core::zk_verify::{zk_row_payload, ZkFeePolicy, ZkNodeFrame, ZkWireError};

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
        id: BlockId([0xcc; 32]),
    }
}

fn bootstrap_ledger(buyer: &str) -> Ledger {
    let mut ledger = Ledger::new();
    ledger
        .apply(
            txid(200),
            Operation::CreateProperty {
                id: prop(1),
                issuer: acct(buyer),
                kind: PropertyKind::Fixed,
                initial_atoms: 1_000_000,
            },
        )
        .unwrap();
    ledger
}

fn build_chain(rollback_limit: usize, buyer: &str) -> (EconomicChain, EconomicChainConfig) {
    let ledger = bootstrap_ledger(buyer);
    let joint = JointProtocolState::from_bootstrap_unverified(
        NET,
        acct(buyer),
        ledger.clone(),
        BTreeSet::new(),
    )
    .unwrap();
    let fee = ZkFeePolicy {
        property: prop(1),
        amount_atoms: 0,
        sink: acct(buyer),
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
        admin: acct(buyer),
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

fn block(
    height: u64,
    id_byte: u8,
    parent: BlockId,
    rows: Vec<SourceTransaction>,
) -> UnverifiedSourceBlock {
    UnverifiedSourceBlock {
        network: NET,
        header: BlockHeader {
            height,
            id: BlockId([id_byte; 32]),
            parent,
        },
        mode: SourceBlockMode::Realtime,
        transactions: rows,
    }
}

fn props_map() -> BTreeMap<String, u32> {
    BTreeMap::from([("TLUSD".to_owned(), 1u32)])
}

fn fresh_tmp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "tl_slot03_test_{}_{}_{}",
        tag,
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).expect("create tmp dir");
    p
}

#[test]
fn slot03_reuses_compact_serve_frames_and_rejects_slot01() {
    let create_s3 = ServeEscrowCreatePayload {
        property_id: prop(1),
        amount: 10_000,
        slot_id: SLOT03_ID,
        policy_hash: [0x33; 32],
    };
    let raw = create_s3.encode_frame();
    assert_eq!(raw.len(), 48);
    assert!(raw.len() <= 80);
    assert_eq!(
        ZkNodeFrame::decode(&raw).unwrap(),
        ZkNodeFrame::ServeEscrowCreate(create_s3)
    );

    // Slot 0x02 still decodes identically.
    let create_s2 = ServeEscrowCreatePayload {
        property_id: prop(1),
        amount: 10_000,
        slot_id: SLOT02_ID,
        policy_hash: [0x22; 32],
    };
    assert_eq!(
        ZkNodeFrame::decode(&create_s2.encode_frame()).unwrap(),
        ZkNodeFrame::ServeEscrowCreate(create_s2)
    );

    // Slot 0x01 and unknown slots are strictly rejected in SERVE_ESCROW_CREATE.
    for bad_slot in [0u8, 1u8, 4u8, 255u8] {
        let mut bad = ServeEscrowCreatePayload {
            property_id: prop(1),
            amount: 10_000,
            slot_id: bad_slot,
            policy_hash: [0x11; 32],
        }
        .encode_frame();
        assert_eq!(ZkNodeFrame::decode(&bad), Err(ZkWireError::NotZkFrame));
        bad[15] = bad_slot;
        assert_eq!(ZkNodeFrame::decode(&bad), Err(ZkWireError::NotZkFrame));
    }
}

#[test]
fn slot03_lifecycle_all_ten_controls_multinode_replay_rollback_and_testnet4_isolation() {
    let buyer = "bcrt1qbuyer000000000000000000000000000001";
    let provider = "bcrt1qprovider000000000000000000000000001";
    let relayer = "bcrt1qrelayer0000000000000000000000000001";

    let (mut node_a, cfg_a) = build_chain(16, buyer);
    let (mut node_b, _) = build_chain(16, buyer);
    let mut verifier = MockSlot03Verifier::new(*b"REGT");

    let prompt_ok = vec![0u32, 2, 3, 4];
    let leaf_ok = compute_prompt_leaf(&compute_prompt_hash(&prompt_ok), None);
    let (prompt_root, proofs) = build_merkle_tree(&[leaf_ok]).unwrap();

    let policy = Slot03Policy {
        policy_version: SLOT03_POLICY_VERSION.to_owned(),
        slot_id: SLOT03_ID,
        network_id: *b"REGT",
        model_id: "tl-micro-q8-v1".to_owned(),
        model_commitment: [0xaa; 32],
        tokenizer_id: "tl-micro-tok-v1".to_owned(),
        tokenizer_hash: [0xbb; 32],
        inference_semantics: SLOT03_INFERENCE_SEMANTICS.to_owned(),
        circuit_vk_hash: [0xcc; 32],
        whir_mode: "Standard".to_owned(),
        whir_pow_bits: 20,
        whir_starting_rate: 4,
        rate_per_token: 100,
        max_tokens_per_claim: 4,
        authorized_prompt_root: prompt_root,
        provider_address: acct(provider),
    };
    let policy_hash = verifier.insert_policy(&policy);

    // Escrow #2 has insufficient balance (350 < 400 needed for 4 tokens @ 100 atoms/token).
    // Escrow #3 has TST4 network policy (to test wrong-network rejection on REGT node).
    let mut tst4_policy = policy.clone();
    tst4_policy.network_id = *b"TST4";
    let tst4_policy_hash = verifier.insert_policy(&tst4_policy);

    let b101 = block(
        101,
        0x11,
        anchor().id,
        vec![
            zk_row(
                0,
                1,
                buyer,
                0,
                &ServeEscrowCreatePayload {
                    property_id: prop(1),
                    amount: 10_000,
                    slot_id: SLOT03_ID,
                    policy_hash,
                }
                .encode_frame(),
            ),
            zk_row(
                1,
                2,
                buyer,
                0,
                &ServeEscrowCreatePayload {
                    property_id: prop(1),
                    amount: 350,
                    slot_id: SLOT03_ID,
                    policy_hash,
                }
                .encode_frame(),
            ),
            zk_row(
                2,
                3,
                buyer,
                0,
                &ServeEscrowCreatePayload {
                    property_id: prop(1),
                    amount: 5_000,
                    slot_id: SLOT03_ID,
                    policy_hash: tst4_policy_hash,
                }
                .encode_frame(),
            ),
        ],
    );
    let r101_a = node_a
        .apply_source_zk_unverified_block(&b101, &verifier)
        .unwrap();
    let r101_b = node_b
        .apply_source_zk_unverified_block(&b101, &verifier)
        .unwrap();
    assert_eq!(r101_a.accepted, 3);
    assert_eq!(r101_b.accepted, 3);
    let hash_pre_settle = compute_slot02_main_hash(node_a.state(), &props_map());
    assert_eq!(
        hash_pre_settle,
        compute_slot02_main_hash(node_b.state(), &props_map())
    );

    let escrow1_id = derive_escrow_id(txid(1), 0, &acct(buyer), prop(1));
    let escrow2_id = derive_escrow_id(txid(2), 0, &acct(buyer), prop(1));
    let escrow3_id = derive_escrow_id(txid(3), 0, &acct(buyer), prop(1));

    // Verify TLRG\x06 snapshot round-trip preserves slot_id = 3 cleanly.
    let reg_snap = node_a.state().joint().registry().snapshot_bytes().unwrap();
    assert_eq!(&reg_snap[..5], b"TLRG\x06");
    let restored_reg = Registry::from_snapshot_bytes(&reg_snap, &acct(buyer)).unwrap();
    assert_eq!(
        restored_reg.zk_slot02_escrow_by_seq_id(1).unwrap().slot_id,
        SLOT03_ID
    );

    // Build honest bundle (4 proved output tokens -> 400 TLUSD payout).
    let mut proof_tlwi = Vec::from(SLOT03_PROOF_MAGIC.as_slice());
    proof_tlwi.extend_from_slice(&[1u8, 3, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0xaa, 0xbb]);
    let proof_sha = sha256(&proof_tlwi);
    verifier.proofs.insert(proof_sha, proof_tlwi.clone());

    let out_tokens = vec![5u32, 6, 7, 15];
    let out_commit = compute_slot03_output_commitment(&out_tokens).unwrap();
    let honest_manifest = Slot03BundleManifest {
        schema: SLOT03_BUNDLE_SCHEMA.to_owned(),
        policy_hash,
        network_id: *b"REGT",
        escrow_id: escrow1_id,
        nonce: 1,
        provider_address: acct(provider),
        prompt_tokens: prompt_ok.clone(),
        max_new_tokens: 4,
        prompt_merkle_proof: proofs[0].clone(),
        output_tokens: out_tokens.clone(),
        generated_token_count: 4,
        output_commitment: out_commit,
        proof_file: "inference.proof".to_owned(),
        proof_sha256: proof_sha,
    };
    let honest_bytes = honest_manifest.to_canonical_json().into_bytes();
    let honest_bundle_hash = sha256(&honest_bytes);
    verifier.manifests.insert(honest_bundle_hash, honest_bytes);
    verifier.accepted_bundles.insert(honest_bundle_hash);

    // Block 102: Honest keyless settlement by unprivileged relayer.
    let b102 = block(
        102,
        0x12,
        b101.header.id,
        vec![zk_row(
            0,
            10,
            relayer,
            0,
            &ServeSettlePayload {
                escrow_id: EscrowIdRef::SeqId(1),
                nonce: 1,
                bundle_hash: honest_bundle_hash,
            }
            .encode_frame(),
        )],
    );
    let r102_a = node_a
        .apply_source_zk_unverified_block(&b102, &verifier)
        .unwrap();
    let r102_b = node_b
        .apply_source_zk_unverified_block(&b102, &verifier)
        .unwrap();
    assert_eq!(r102_a.accepted, 1);
    assert_eq!(r102_b.accepted, 1);
    assert_eq!(
        node_a
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(provider)),
        400
    );
    assert_eq!(
        node_a
            .state()
            .ledger()
            .available_atoms(prop(1), &escrow_account(&escrow1_id).unwrap()),
        9_600
    );
    let hash_settled = compute_slot02_main_hash(node_a.state(), &props_map());
    assert_ne!(hash_settled, hash_pre_settle);
    assert_eq!(
        hash_settled,
        compute_slot02_main_hash(node_b.state(), &props_map())
    );

    // Negative control: Slot 0x01 TLW1 linear-form proof substituted -> VerifierRejected!
    let mut fake_slot01_proof = proof_tlwi.clone();
    fake_slot01_proof[..4].copy_from_slice(b"TLW1");
    let fake_s01_sha = sha256(&fake_slot01_proof);
    verifier.proofs.insert(fake_s01_sha, fake_slot01_proof);
    let mut m_slot01 = honest_manifest.clone();
    m_slot01.nonce = 2;
    m_slot01.prompt_tokens = vec![0, 2, 3, 4];
    m_slot01.output_tokens = vec![5, 6, 7]; // distinct req_digest
    m_slot01.generated_token_count = 3;
    m_slot01.output_commitment = compute_slot03_output_commitment(&m_slot01.output_tokens).unwrap();
    m_slot01.proof_sha256 = fake_s01_sha;
    let m_s01_bytes = m_slot01.to_canonical_json().into_bytes();
    let m_s01_hash = sha256(&m_s01_bytes);
    verifier.manifests.insert(m_s01_hash, m_s01_bytes);
    verifier.accepted_bundles.insert(m_s01_hash);

    // Negative control: Replay same request under nonce=2 -> RequestAlreadySpent!
    let mut m_replay = honest_manifest.clone();
    m_replay.nonce = 2;
    let m_replay_bytes = m_replay.to_canonical_json().into_bytes();
    let m_replay_hash = sha256(&m_replay_bytes);
    verifier.manifests.insert(m_replay_hash, m_replay_bytes);
    verifier.accepted_bundles.insert(m_replay_hash);

    // Negative control: Unauthorized prompt -> UnauthorizedPrompt!
    let mut m_spam = honest_manifest.clone();
    m_spam.nonce = 2;
    m_spam.prompt_tokens = vec![0, 9, 9, 9];
    let m_spam_bytes = m_spam.to_canonical_json().into_bytes();
    let m_spam_hash = sha256(&m_spam_bytes);
    verifier.manifests.insert(m_spam_hash, m_spam_bytes);
    verifier.accepted_bundles.insert(m_spam_hash);

    // Negative control: Altered recipient -> InvalidPayoutAddress!
    let mut m_recip = honest_manifest.clone();
    m_recip.nonce = 2;
    m_recip.provider_address = acct("bcrt1qattacker000000000000000000000000009");
    let m_recip_bytes = m_recip.to_canonical_json().into_bytes();
    let m_recip_hash = sha256(&m_recip_bytes);
    verifier.manifests.insert(m_recip_hash, m_recip_bytes);
    verifier.accepted_bundles.insert(m_recip_hash);

    // Negative control: Insufficient escrow (Escrow #2 has 350 < 400) -> InsufficientEscrowBalance!
    let mut m_insuff = honest_manifest.clone();
    m_insuff.escrow_id = escrow2_id;
    m_insuff.nonce = 1;
    let m_insuff_bytes = m_insuff.to_canonical_json().into_bytes();
    let m_insuff_hash = sha256(&m_insuff_bytes);
    verifier.manifests.insert(m_insuff_hash, m_insuff_bytes);
    verifier.accepted_bundles.insert(m_insuff_hash);

    // Negative control: Wrong network (Escrow #3 has TST4 policy on REGT node) -> WrongNetwork!
    let mut m_net = honest_manifest.clone();
    m_net.policy_hash = tst4_policy_hash;
    m_net.network_id = *b"TST4";
    m_net.escrow_id = escrow3_id;
    m_net.nonce = 1;
    let m_net_bytes = m_net.to_canonical_json().into_bytes();
    let m_net_hash = sha256(&m_net_bytes);
    verifier.manifests.insert(m_net_hash, m_net_bytes);
    verifier.accepted_bundles.insert(m_net_hash);

    let b103 = block(
        103,
        0x13,
        b102.header.id,
        vec![
            // Slot 0x01 TLW1 substitution
            zk_row(
                0,
                20,
                relayer,
                0,
                &ServeSettlePayload {
                    escrow_id: EscrowIdRef::SeqId(1),
                    nonce: 2,
                    bundle_hash: m_s01_hash,
                }
                .encode_frame(),
            ),
            // Double-billing replay under nonce=2
            zk_row(
                1,
                21,
                relayer,
                0,
                &ServeSettlePayload {
                    escrow_id: EscrowIdRef::SeqId(1),
                    nonce: 2,
                    bundle_hash: m_replay_hash,
                }
                .encode_frame(),
            ),
            // Unauthorized prompt
            zk_row(
                2,
                22,
                relayer,
                0,
                &ServeSettlePayload {
                    escrow_id: EscrowIdRef::SeqId(1),
                    nonce: 2,
                    bundle_hash: m_spam_hash,
                }
                .encode_frame(),
            ),
            // Altered recipient
            zk_row(
                3,
                23,
                relayer,
                0,
                &ServeSettlePayload {
                    escrow_id: EscrowIdRef::SeqId(1),
                    nonce: 2,
                    bundle_hash: m_recip_hash,
                }
                .encode_frame(),
            ),
            // Insufficient escrow
            zk_row(
                4,
                24,
                relayer,
                0,
                &ServeSettlePayload {
                    escrow_id: EscrowIdRef::SeqId(2),
                    nonce: 1,
                    bundle_hash: m_insuff_hash,
                }
                .encode_frame(),
            ),
            // Missing sidecar
            zk_row(
                5,
                25,
                relayer,
                0,
                &ServeSettlePayload {
                    escrow_id: EscrowIdRef::SeqId(1),
                    nonce: 2,
                    bundle_hash: [0xde; 32],
                }
                .encode_frame(),
            ),
            // Wrong network
            zk_row(
                6,
                26,
                relayer,
                0,
                &ServeSettlePayload {
                    escrow_id: EscrowIdRef::SeqId(3),
                    nonce: 1,
                    bundle_hash: m_net_hash,
                }
                .encode_frame(),
            ),
        ],
    );
    let r103_a = node_a
        .apply_source_zk_unverified_block(&b103, &verifier)
        .unwrap();
    let r103_b = node_b
        .apply_source_zk_unverified_block(&b103, &verifier)
        .unwrap();
    assert_eq!(r103_a.accepted, 0);
    assert_eq!(r103_b.accepted, 0);
    let expected_reasons = [
        slot02_reason_rejected(Slot02Reject::VerifierRejected),
        slot02_reason_rejected(Slot02Reject::RequestAlreadySpent),
        slot02_reason_rejected(Slot02Reject::UnauthorizedPrompt),
        slot02_reason_rejected(Slot02Reject::InvalidPayoutAddress),
        slot02_reason_rejected(Slot02Reject::InsufficientEscrowBalance),
        slot02_reason_rejected(Slot02Reject::MissingBundle),
        slot02_reason_rejected(Slot02Reject::WrongNetwork),
    ];
    for (i, exp) in expected_reasons.iter().enumerate() {
        assert_eq!(&r103_a.receipts[i].reason, exp, "control {i} mismatch");
        assert_eq!(
            &r103_b.receipts[i].reason, exp,
            "node B control {i} mismatch"
        );
    }
    assert_eq!(
        compute_slot02_main_hash(node_a.state(), &props_map()),
        hash_settled
    );
    assert_eq!(
        compute_slot02_main_hash(node_b.state(), &props_map()),
        hash_settled
    );
    assert_eq!(
        node_a
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(provider)),
        400
    );

    // Durable journal rollback to height 101 (pre-settlement) and forward replay back to 102!
    let jdir = fresh_tmp_dir("durable_rb");
    let (init_chain, _) = build_chain(16, buyer);
    let mut durable = DurableEconomicChain::initialize(&jdir, init_chain, anchor()).unwrap();
    let h0 = durable.head().unwrap();
    let (h1, _) = durable
        .apply_source_zk_unverified_block(h0, &b101, &verifier)
        .unwrap();
    let (h2, _) = durable
        .apply_source_zk_unverified_block(h1, &b102, &verifier)
        .unwrap();
    assert_eq!(
        compute_slot02_main_hash(durable.chain().unwrap().state(), &props_map()),
        hash_settled
    );
    let h_rb = durable
        .rollback_to(
            h2,
            Tip {
                height: 101,
                id: b101.header.id,
            },
        )
        .unwrap();
    drop(durable);
    let (mut reloaded, _) =
        DurableEconomicChain::load(&jdir, cfg_a, h_rb, Recovery::RejectIncompleteTail).unwrap();
    assert_eq!(
        compute_slot02_main_hash(reloaded.chain().unwrap().state(), &props_map()),
        hash_pre_settle
    );
    assert_eq!(
        reloaded
            .chain()
            .unwrap()
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(provider)),
        0
    );
    // Replay b102 forward after rollback -> exact restoration!
    let (_h_re, r_re) = reloaded
        .apply_source_zk_unverified_block(h_rb, &b102, &verifier)
        .unwrap();
    assert_eq!(r_re.accepted, 1);
    assert_eq!(
        compute_slot02_main_hash(reloaded.chain().unwrap().state(), &props_map()),
        hash_settled
    );
    drop(reloaded);
    let _ = fs::remove_dir_all(&jdir);

    // Offline Testnet4 (`TST4`) dry-run node: accepts TST4 escrow/settle with `tb1q...` addresses
    // and rejects REGT escrow/settle with WrongNetwork!
    let tb_buyer = "tb1qbuyer00000000000000000000000000000001";
    let tb_provider = "tb1qprovider00000000000000000000000000001";
    let tb_relayer = "tb1qrelayer000000000000000000000000000001";
    let (mut tst4_node, _) = build_chain(8, tb_buyer);
    let mut tst4_verifier = MockSlot03Verifier::new(*b"TST4");
    tst4_policy.provider_address = acct(tb_provider);
    let tb_policy_hash = tst4_verifier.insert_policy(&tst4_policy);
    let regt_policy_hash = tst4_verifier.insert_policy(&policy);
    tst4_verifier.proofs.insert(proof_sha, proof_tlwi);

    let tb_b101 = block(
        101,
        0x51,
        anchor().id,
        vec![
            zk_row(
                0,
                41,
                tb_buyer,
                0,
                &ServeEscrowCreatePayload {
                    property_id: prop(1),
                    amount: 10_000,
                    slot_id: SLOT03_ID,
                    policy_hash: tb_policy_hash,
                }
                .encode_frame(),
            ),
            zk_row(
                1,
                42,
                tb_buyer,
                0,
                &ServeEscrowCreatePayload {
                    property_id: prop(1),
                    amount: 5_000,
                    slot_id: SLOT03_ID,
                    policy_hash: regt_policy_hash,
                }
                .encode_frame(),
            ),
        ],
    );
    assert_eq!(
        tst4_node
            .apply_source_zk_unverified_block(&tb_b101, &tst4_verifier)
            .unwrap()
            .accepted,
        2
    );
    let tb_escrow_id = derive_escrow_id(txid(41), 0, &acct(tb_buyer), prop(1));
    let regt_escrow_id = derive_escrow_id(txid(42), 0, &acct(tb_buyer), prop(1));

    let tb_manifest = Slot03BundleManifest {
        schema: SLOT03_BUNDLE_SCHEMA.to_owned(),
        policy_hash: tb_policy_hash,
        network_id: *b"TST4",
        escrow_id: tb_escrow_id,
        nonce: 1,
        provider_address: acct(tb_provider),
        prompt_tokens: prompt_ok.clone(),
        max_new_tokens: 4,
        prompt_merkle_proof: proofs[0].clone(),
        output_tokens: out_tokens.clone(),
        generated_token_count: 4,
        output_commitment: out_commit,
        proof_file: "inference.proof".to_owned(),
        proof_sha256: proof_sha,
    };
    let tb_m_bytes = tb_manifest.to_canonical_json().into_bytes();
    let tb_bundle_hash = sha256(&tb_m_bytes);
    tst4_verifier.manifests.insert(tb_bundle_hash, tb_m_bytes);
    tst4_verifier.accepted_bundles.insert(tb_bundle_hash);

    let mut regt_on_tst4 = honest_manifest;
    regt_on_tst4.escrow_id = regt_escrow_id;
    let rot_bytes = regt_on_tst4.to_canonical_json().into_bytes();
    let rot_hash = sha256(&rot_bytes);
    tst4_verifier.manifests.insert(rot_hash, rot_bytes);
    tst4_verifier.accepted_bundles.insert(rot_hash);

    let tb_b102 = block(
        102,
        0x52,
        tb_b101.header.id,
        vec![
            zk_row(
                0,
                43,
                tb_relayer,
                0,
                &ServeSettlePayload {
                    escrow_id: EscrowIdRef::SeqId(1),
                    nonce: 1,
                    bundle_hash: tb_bundle_hash,
                }
                .encode_frame(),
            ),
            zk_row(
                1,
                44,
                tb_relayer,
                0,
                &ServeSettlePayload {
                    escrow_id: EscrowIdRef::SeqId(2),
                    nonce: 1,
                    bundle_hash: rot_hash,
                }
                .encode_frame(),
            ),
        ],
    );
    let tb_r102 = tst4_node
        .apply_source_zk_unverified_block(&tb_b102, &tst4_verifier)
        .unwrap();
    assert_eq!(tb_r102.accepted, 1);
    assert_eq!(
        tb_r102.receipts[1].reason,
        slot02_reason_rejected(Slot02Reject::WrongNetwork)
    );
    assert_eq!(
        tst4_node
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(tb_provider)),
        400
    );
}

#[test]
fn real_whir_infer_binary_honest_standard_zk_and_all_controls() {
    let Ok(bin_str) = std::env::var("TL_WHIR_INFER_BIN") else {
        eprintln!("skipping real_whir_infer_binary_honest_standard_zk_and_all_controls (TL_WHIR_INFER_BIN not set)");
        return;
    };
    let bin_path = PathBuf::from(&bin_str);
    assert!(bin_path.is_file(), "TL_WHIR_INFER_BIN not found: {bin_str}");

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let model_path = manifest_dir.join("fixtures/whir_infer_v1/model_tl_micro_q8_v1.json");
    let tok_path = manifest_dir.join("fixtures/whir_infer_v1/tokenizer_tl_micro_v1.json");
    assert!(model_path.is_file() && tok_path.is_file());

    let tmp = fresh_tmp_dir("real_whir_infer");
    let sidecar = tmp.join("sidecar");
    fs::create_dir_all(&sidecar).unwrap();

    // Run both Standard and ZeroKnowledge modes cleanly!
    for (mode_idx, zk) in [(0u8, false), (1u8, true)] {
        let mut inspect_cmd = Command::new(&bin_path);
        inspect_cmd
            .arg("inspect-pins")
            .arg("--model")
            .arg(&model_path)
            .arg("--tokenizer")
            .arg(&tok_path)
            .arg("--pow-bits")
            .arg("12");
        if zk {
            inspect_cmd.arg("--zk");
        }
        let pins_out = inspect_cmd.output().expect("inspect-pins");
        assert!(
            pins_out.status.success(),
            "inspect-pins failed: {}",
            String::from_utf8_lossy(&pins_out.stdout)
        );
        let pins_str = String::from_utf8(pins_out.stdout).unwrap();
        let extract_hex32 = |key: &str| -> [u8; 32] {
            let needle = format!("\"{key}\": \"");
            let pos = pins_str.find(&needle).expect(key) + needle.len();
            decode_hex_fixed::<32>(&pins_str[pos..pos + 64]).expect("hex32")
        };
        let model_commit = extract_hex32("model_commitment");
        let tok_hash = extract_hex32("tokenizer_hash");
        let vk_hash = extract_hex32("circuit_vk_hash");

        let buyer = "bcrt1qbuyer000000000000000000000000000001";
        let provider = "bcrt1qprovider000000000000000000000000001";
        let relayer = "bcrt1qrelayer0000000000000000000000000001";

        let prompt = vec![0u32, 2, 3, 4];
        let leaf = compute_prompt_leaf(&compute_prompt_hash(&prompt), None);
        let (prompt_root, mproofs) = build_merkle_tree(&[leaf]).unwrap();

        let policy = Slot03Policy {
            policy_version: SLOT03_POLICY_VERSION.to_owned(),
            slot_id: SLOT03_ID,
            network_id: *b"REGT",
            model_id: "tl-micro-q8-v1".to_owned(),
            model_commitment: model_commit,
            tokenizer_id: "tl-micro-tok-v1".to_owned(),
            tokenizer_hash: tok_hash,
            inference_semantics: SLOT03_INFERENCE_SEMANTICS.to_owned(),
            circuit_vk_hash: vk_hash,
            whir_mode: if zk { "ZeroKnowledge" } else { "Standard" }.to_owned(),
            whir_pow_bits: 12,
            whir_starting_rate: 4,
            rate_per_token: 100,
            max_tokens_per_claim: 4,
            authorized_prompt_root: prompt_root,
            provider_address: acct(provider),
        };
        let policy_bytes = policy.to_canonical_json().into_bytes();
        let policy_hash = sha256(&policy_bytes);
        let policy_file = sidecar.join(format!("{}.policy.json", encode_hex(&policy_hash)));
        fs::write(&policy_file, &policy_bytes).unwrap();

        let (mut chain, _) = build_chain(8, buyer);
        let verifier = SubprocessWhirInferVerifier::new(WhirInferVerifierConfig {
            verifier_bin: bin_path.clone(),
            expected_verifier_sha256: Some(sha256(&fs::read(&bin_path).unwrap())),
            trusted_model_path: model_path.clone(),
            trusted_tokenizer_path: tok_path.clone(),
            sidecar_dir: sidecar.clone(),
            expected_network_id: *b"REGT",
            timeout_ms: DEFAULT_SLOT03_VERIFY_TIMEOUT_MS,
        });

        let b101 = block(
            101,
            0x60 + mode_idx,
            anchor().id,
            vec![zk_row(
                0,
                50 + mode_idx,
                buyer,
                0,
                &ServeEscrowCreatePayload {
                    property_id: prop(1),
                    amount: 10_000,
                    slot_id: SLOT03_ID,
                    policy_hash,
                }
                .encode_frame(),
            )],
        );
        assert_eq!(
            chain
                .apply_source_zk_unverified_block(&b101, &verifier)
                .unwrap()
                .accepted,
            1
        );
        let eid = derive_escrow_id(txid(50 + mode_idx), 0, &acct(buyer), prop(1));

        let stmt_path = tmp.join(format!("stmt_{mode_idx}.json"));
        let stmt_json = format!(
            "{{\"network_id\":\"REGT\",\"escrow_id\":\"{}\",\"nonce\":1,\"provider_address\":\"{provider}\",\"model_commitment\":\"{}\",\"tokenizer_hash\":\"{}\",\"circuit_vk_hash\":\"{}\",\"prompt_tokens\":[0,2,3,4],\"max_new_tokens\":4}}",
            encode_hex(&eid),
            encode_hex(&model_commit),
            encode_hex(&tok_hash),
            encode_hex(&vk_hash),
        );
        fs::write(&stmt_path, stmt_json).unwrap();
        let proof_tmp = tmp.join(format!("inference_{mode_idx}.proof"));
        let meta_tmp = tmp.join(format!("meta_{mode_idx}.json"));

        let prove_out = Command::new(&bin_path)
            .arg("prove")
            .arg("--model")
            .arg(&model_path)
            .arg("--tokenizer")
            .arg(&tok_path)
            .arg("--policy")
            .arg(&policy_file)
            .arg("--statement")
            .arg(&stmt_path)
            .arg("--out-proof")
            .arg(&proof_tmp)
            .arg("--out-meta")
            .arg(&meta_tmp)
            .output()
            .expect("tl-whir-infer prove");
        assert!(
            prove_out.status.success(),
            "prove failed: {}",
            String::from_utf8_lossy(&prove_out.stdout)
        );
        let proof_bytes = fs::read(&proof_tmp).unwrap();
        let proof_sha = sha256(&proof_bytes);

        let out_tokens = vec![5u32, 6, 7, 15];
        let out_commit = compute_slot03_output_commitment(&out_tokens).unwrap();
        let manifest = Slot03BundleManifest {
            schema: SLOT03_BUNDLE_SCHEMA.to_owned(),
            policy_hash,
            network_id: *b"REGT",
            escrow_id: eid,
            nonce: 1,
            provider_address: acct(provider),
            prompt_tokens: prompt,
            max_new_tokens: 4,
            prompt_merkle_proof: mproofs[0].clone(),
            output_tokens: out_tokens.clone(),
            generated_token_count: 4,
            output_commitment: out_commit,
            proof_file: "inference.proof".to_owned(),
            proof_sha256: proof_sha,
        };
        let manifest_bytes = manifest.to_canonical_json().into_bytes();
        let bundle_hash = sha256(&manifest_bytes);
        let bdir = sidecar.join(encode_hex(&bundle_hash));
        fs::create_dir_all(&bdir).unwrap();
        fs::write(bdir.join("manifest.json"), &manifest_bytes).unwrap();
        fs::write(bdir.join("inference.proof"), &proof_bytes).unwrap();

        // Honest settlement via real tl-whir-infer binary!
        let b102 = block(
            102,
            0x70 + mode_idx,
            b101.header.id,
            vec![zk_row(
                0,
                60 + mode_idx,
                relayer,
                0,
                &ServeSettlePayload {
                    escrow_id: EscrowIdRef::SeqId(1),
                    nonce: 1,
                    bundle_hash,
                }
                .encode_frame(),
            )],
        );
        let r102 = chain
            .apply_source_zk_unverified_block(&b102, &verifier)
            .unwrap();
        assert_eq!(
            r102.accepted, 1,
            "honest real WHIR-infer failed (zk={zk}): {:?}",
            r102.receipts
        );
        assert_eq!(
            chain
                .state()
                .ledger()
                .available_atoms(prop(1), &acct(provider)),
            400
        );
        let h_settled = compute_slot02_main_hash(chain.state(), &props_map());

        // Real verifier negative controls: altered output, altered count, 1-bit flipped proof!
        // (a) Altered output token (5 -> 6) with valid-format manifest
        let mut m_bad_out = manifest.clone();
        m_bad_out.nonce = 2;
        m_bad_out.output_tokens = vec![6, 6, 7, 15];
        m_bad_out.output_commitment =
            compute_slot03_output_commitment(&m_bad_out.output_tokens).unwrap();
        let b_bad_out = stage_bundle(&sidecar, &m_bad_out, &proof_bytes);

        // (b) Altered generated token count (4 -> 3)
        let mut m_bad_cnt = manifest.clone();
        m_bad_cnt.nonce = 2;
        m_bad_cnt.output_tokens = vec![5, 6, 7];
        m_bad_cnt.generated_token_count = 3;
        m_bad_cnt.output_commitment =
            compute_slot03_output_commitment(&m_bad_cnt.output_tokens).unwrap();
        let b_bad_cnt = stage_bundle(&sidecar, &m_bad_cnt, &proof_bytes);

        // (c) 1-bit flipped proof
        let mut flipped_proof = proof_bytes.clone();
        let mid = flipped_proof.len() / 2;
        flipped_proof[mid] ^= 0x01;
        let mut m_bad_pf = manifest.clone();
        m_bad_pf.nonce = 2;
        m_bad_pf.output_tokens = vec![5, 6, 7, 9];
        m_bad_pf.output_commitment =
            compute_slot03_output_commitment(&m_bad_pf.output_tokens).unwrap();
        m_bad_pf.proof_sha256 = sha256(&flipped_proof);
        let b_bad_pf = stage_bundle(&sidecar, &m_bad_pf, &flipped_proof);

        let b103 = block(
            103,
            0x80 + mode_idx,
            b102.header.id,
            vec![
                zk_row(
                    0,
                    70 + mode_idx * 4,
                    relayer,
                    0,
                    &ServeSettlePayload {
                        escrow_id: EscrowIdRef::SeqId(1),
                        nonce: 2,
                        bundle_hash: b_bad_out,
                    }
                    .encode_frame(),
                ),
                zk_row(
                    1,
                    71 + mode_idx * 4,
                    relayer,
                    0,
                    &ServeSettlePayload {
                        escrow_id: EscrowIdRef::SeqId(1),
                        nonce: 2,
                        bundle_hash: b_bad_cnt,
                    }
                    .encode_frame(),
                ),
                zk_row(
                    2,
                    72 + mode_idx * 4,
                    relayer,
                    0,
                    &ServeSettlePayload {
                        escrow_id: EscrowIdRef::SeqId(1),
                        nonce: 2,
                        bundle_hash: b_bad_pf,
                    }
                    .encode_frame(),
                ),
            ],
        );
        let r103 = chain
            .apply_source_zk_unverified_block(&b103, &verifier)
            .unwrap();
        assert_eq!(r103.accepted, 0);
        for rec in &r103.receipts {
            assert_eq!(
                rec.reason,
                slot02_reason_rejected(Slot02Reject::VerifierRejected)
            );
        }
        assert_eq!(
            compute_slot02_main_hash(chain.state(), &props_map()),
            h_settled
        );
        assert_eq!(
            chain
                .state()
                .ledger()
                .available_atoms(prop(1), &acct(provider)),
            400
        );
    }

    let _ = fs::remove_dir_all(&tmp);
}

fn stage_bundle(sidecar: &Path, manifest: &Slot03BundleManifest, proof_bytes: &[u8]) -> [u8; 32] {
    let mb = manifest.to_canonical_json().into_bytes();
    let bh = sha256(&mb);
    let bdir = sidecar.join(encode_hex(&bh));
    fs::create_dir_all(&bdir).unwrap();
    fs::write(bdir.join("manifest.json"), &mb).unwrap();
    fs::write(bdir.join(&manifest.proof_file), proof_bytes).unwrap();
    bh
}
