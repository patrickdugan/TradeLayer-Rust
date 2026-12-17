//! End-to-end tests for TradeLayer's native Slot 0x01 Keccak-WHIR settlement flow
//! (`ZK_VAULT_CREATE` type 39 / `0x27` and `ZK_SETTLE` type 40 / `0x28`).
//!
//! Covers all 5 required cases (deterministic mock + real `tl-whir-slot01` binary when available),
//! plus 80-byte OP_RETURN wire bounds, `TLRG\x04` snapshot round-trip, and `DurableEconomicChain`
//! reorg rollback.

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

fn tickers() -> BTreeMap<String, u32> {
    BTreeMap::from([("MLSETTLE".to_owned(), 1)])
}

fn unique_temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tl_slot01_test_{label}_{}_{}",
        std::process::id(),
        seq
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// Wire Frame Bounds (<= 80-Byte Bitcoin OP_RETURN Policy)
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
        vault_id: VaultIdRef::prefix_of(&vault_id),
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

    let settle_full = ZkSettlePayload {
        vault_id: VaultIdRef::Full(vault_id),
        nonce: 2,
        proof_hash,
        payout_commitment,
    };
    let full_frame = settle_full.encode_frame();
    assert_eq!(full_frame.len(), ZK_SETTLE_FULL_FRAME_LEN);
    assert_eq!(
        ZkNodeFrame::decode(&full_frame).unwrap(),
        ZkNodeFrame::Settle(settle_full)
    );
}

// ---------------------------------------------------------------------------
// Required Case 1: Vault Creation & Balance Deduction
// ---------------------------------------------------------------------------

#[test]
fn case1_vault_creation_and_balance_deduction() {
    let (mut chain, config) = build_chain(8);
    let verifier = MockSlot01Verifier::new();
    let vk_hash = keccak256(b"slot01-test-vk-v1");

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
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_before
    );

    // Valid ZK_VAULT_CREATE locking 10,000 units into Slot 0x01.
    let valid_create = ZkVaultCreatePayload {
        property_id: 1,
        amount: 10_000,
        slot_id: SLOT01_ID,
        vk_hash,
    }
    .encode_frame();
    let res = apply_block(
        &mut chain,
        2,
        vec![zk_row(0, 12, "issuer", 0, &valid_create)],
        &verifier,
    );
    let expected_vid = compute_vault_id(txid(12), 0, &acct("issuer"), prop(1));
    assert_eq!(res[0].0, SourceDisposition::Applied);
    assert_eq!(res[0].1, slot01_reason_vault_created(&expected_vid));

    // Exact balance deduction & escrow reconciliation.
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct("issuer")),
        990_000
    );
    let escrow = vault_escrow_account(&expected_vid).unwrap();
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &escrow),
        10_000
    );
    let vault = chain
        .state()
        .joint().registry()
        .zk_slot01_vault(&expected_vid)
        .expect("vault persisted in registry");
    assert_eq!(vault.creator, acct("issuer"));
    assert_eq!(vault.property_id, prop(1));
    assert_eq!(vault.balance, 10_000);
    assert_eq!(vault.nonce, 0);
    assert_eq!(vault.slot_id, SLOT01_ID);
    assert_eq!(vault.vk_hash, vk_hash);

    // Main hash mutated and full TLRG\x04 checkpoint round-trips cleanly.
    let hash_after = compute_consensus_main_hash(chain.state(), &tickers());
    assert_ne!(hash_after, hash_before);
    let checkpoint = chain.checkpoint_bytes().unwrap();
    let restored =
        EconomicChain::from_checkpoint_bytes(&checkpoint, config, chain.tip()).unwrap();
    assert_eq!(restored, chain);
}

// ---------------------------------------------------------------------------
// Required Cases 2, 3, 4, 5 + Rollback (Deterministic Mock Verifier)
// ---------------------------------------------------------------------------

#[test]
fn cases_2_3_4_5_settle_3_payees_replay_missing_blob_tamper_and_rollback() {
    let (mut chain, config) = build_chain(16);
    let mut verifier = MockSlot01Verifier::new();
    let vk_hash = keccak256(b"slot01-test-vk-v1");

    // 1. Create vault (10,000 units locked by issuer).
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
    let tip_before_settle = chain.tip();
    let hash_before_settle = compute_consensus_main_hash(chain.state(), &tickers());

    // 2. CASE 2: Valid ZK_SETTLE releasing tokens to 3 dynamic payees in one batch (submitted by unprivileged relayer).
    let payouts = vec![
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
            payouts,
        )
        .unwrap();
    let settle_n1_frame = ZkSettlePayload {
        vault_id: VaultIdRef::prefix_of(&vault_id),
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

    // Check exact balances & vault state after 3-payee settlement.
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
    let vault = chain.state().joint().registry().zk_slot01_vault(&vault_id).unwrap();
    assert_eq!(vault.balance, 9_000);
    assert_eq!(vault.nonce, 1);
    let hash_after_settle = compute_consensus_main_hash(chain.state(), &tickers());
    assert_ne!(hash_after_settle, hash_before_settle);

    // 3. CASE 3: Replayed nonce=1 rejected with ZERO balance change and verifier NOT even invoked.
    let calls_before_replay = verifier.calls();
    let res = apply_block(
        &mut chain,
        3,
        vec![zk_row(0, 3, "unprivileged_relayer", 0, &settle_n1_frame)],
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
        chain.state().joint().registry().zk_slot01_vault(&vault_id).unwrap().balance,
        9_000
    );
    assert_eq!(
        chain.state().joint().registry().zk_slot01_vault(&vault_id).unwrap().nonce,
        1
    );
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct("payee_a")),
        500
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_after_settle
    );

    // 4. CASE 4: Missing sidecar proof blob rejected cleanly as a deterministic no-op.
    let missing_proof_hash = keccak256(b"this-proof-blob-does-not-exist-in-sidecar");
    let settle_missing_frame = ZkSettlePayload {
        vault_id: VaultIdRef::prefix_of(&vault_id),
        nonce: 2,
        proof_hash: missing_proof_hash,
        payout_commitment: payout_commit_1,
    }
    .encode_frame();
    let res = apply_block(
        &mut chain,
        4,
        vec![zk_row(0, 4, "unprivileged_relayer", 0, &settle_missing_frame)],
        &verifier,
    );
    assert_eq!(res[0].0, SourceDisposition::EconomicRejected);
    assert_eq!(
        res[0].1,
        slot01_reason_rejected(Slot01Reject::MissingProofBlob)
    );
    assert_eq!(
        chain.state().joint().registry().zk_slot01_vault(&vault_id).unwrap().balance,
        9_000
    );
    assert_eq!(
        chain.state().joint().registry().zk_slot01_vault(&vault_id).unwrap().nonce,
        1
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_after_settle
    );

    // 5. CASE 5: Tampered payout recipient rejected because payout_commitment fails WHIR transcript verification.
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
    // Register proof whose WHIR transcript commits to the ORIGINAL payees (`payout_commit_1`),
    // while attacker supplies `tampered_payouts` + `tampered_commitment` on-chain!
    verifier.register_entry(
        tampered_proof_hash,
        MockSlot01ProofEntry {
            proof_bytes: tampered_proof_bytes,
            payouts: tampered_payouts,
            transcript_payout_commitment: payout_commit_1,
            transcript_vault_id: vault_id,
            transcript_nonce: 2,
            transcript_vk_hash: vk_hash,
        },
    );
    let settle_tampered_frame = ZkSettlePayload {
        vault_id: VaultIdRef::prefix_of(&vault_id),
        nonce: 2,
        proof_hash: tampered_proof_hash,
        payout_commitment: tampered_commitment,
    }
    .encode_frame();
    let res = apply_block(
        &mut chain,
        5,
        vec![zk_row(0, 5, "unprivileged_relayer", 0, &settle_tampered_frame)],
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
        chain.state().joint().registry().zk_slot01_vault(&vault_id).unwrap().balance,
        9_000
    );
    assert_eq!(
        chain.state().joint().registry().zk_slot01_vault(&vault_id).unwrap().nonce,
        1
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_after_settle
    );

    // 6. Checkpoint round-trip & Reorg rollback back to before settlement!
    let checkpoint = chain.checkpoint_bytes().unwrap();
    let restored =
        EconomicChain::from_checkpoint_bytes(&checkpoint, config, chain.tip()).unwrap();
    assert_eq!(restored, chain);

    chain.rollback_to_tip(tip_before_settle).unwrap();
    assert_eq!(
        chain.state().joint().registry().zk_slot01_vault(&vault_id).unwrap().balance,
        10_000
    );
    assert_eq!(
        chain.state().joint().registry().zk_slot01_vault(&vault_id).unwrap().nonce,
        0
    );
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct("payee_a")),
        0
    );
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct("payee_b")),
        0
    );
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct("payee_c")),
        0
    );
    assert_eq!(
        compute_consensus_main_hash(chain.state(), &tickers()),
        hash_before_settle
    );
}

// ---------------------------------------------------------------------------
// Missing Sidecar Files & Corrupted Proof Hash via Real Slot01SubprocessVerifier
// ---------------------------------------------------------------------------

#[test]
fn subprocess_verifier_rejects_missing_sidecar_and_corrupted_proof_deterministically() {
    let tmp = TempDirGuard(unique_temp_dir("sidecar_neg"));
    let sidecar_dir = tmp.0.join("sidecar");
    fs::create_dir_all(&sidecar_dir).unwrap();

    // Even with a nonexistent binary path, missing proof blob / bad proof hash / missing manifest
    // must fail closed BEFORE attempting to spawn the subprocess.
    let verifier = Slot01SubprocessVerifier::new(
        tmp.0.join("nonexistent-verifier-bin"),
        sidecar_dir.clone(),
        *b"REGT",
    );

    let (mut chain, _) = build_chain(8);
    let vk_hash = keccak256(b"vk-sidecar-neg");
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
    let vault_id = compute_vault_id(txid(20), 0, &acct("issuer"), prop(1));
    let hash_locked = compute_consensus_main_hash(chain.state(), &tickers());

    // A) Missing `.proof` file.
    let ph_missing = keccak256(b"missing-blob");
    let settle_missing = ZkSettlePayload {
        vault_id: VaultIdRef::prefix_of(&vault_id),
        nonce: 1,
        proof_hash: ph_missing,
        payout_commitment: [0x11; 32],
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

    // B) `.proof` exists, but bytes do not hash to `proof_hash` (corrupted sidecar blob).
    let expected_ph = keccak256(b"good-proof-bytes");
    fs::write(
        sidecar_dir.join(format!("{}.proof", encode_hex(&expected_ph))),
        b"corrupted-proof-bytes",
    )
    .unwrap();
    let settle_corrupt = ZkSettlePayload {
        vault_id: VaultIdRef::prefix_of(&vault_id),
        nonce: 1,
        proof_hash: expected_ph,
        payout_commitment: [0x11; 32],
    }
    .encode_frame();
    let res = apply_block(
        &mut chain,
        3,
        vec![zk_row(0, 22, "relayer", 0, &settle_corrupt)],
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
        sidecar_dir.join(format!("{}.proof", encode_hex(&expected_ph))),
        b"good-proof-bytes",
    )
    .unwrap();
    let res = apply_block(
        &mut chain,
        4,
        vec![zk_row(0, 23, "relayer", 0, &settle_corrupt)],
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
}

// ---------------------------------------------------------------------------
// REAL `tl-whir-slot01` Binary End-to-End Integration Test (All 5 Cases + Durable Rollback)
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

#[test]
fn real_whir_slot01_binary_end_to_end_all_5_cases_and_durable_rollback() {
    let Some(bin) = locate_real_slot01_binary() else {
        eprintln!("SKIP real_whir_slot01_binary_end_to_end: tl-whir-slot01 binary not found");
        return;
    };
    if !binary_is_executable_here(&bin) {
        eprintln!(
            "SKIP real_whir_slot01_binary_end_to_end: {} is not runnable on this OS target",
            bin.display()
        );
        return;
    }

    let tmp = TempDirGuard(unique_temp_dir("real_whir_e2e"));
    let sidecar_dir = tmp.0.join("sidecar");
    let journal_dir = tmp.0.join("journal");
    fs::create_dir_all(&sidecar_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();

    // 1. Derive deterministic Slot 0x01 Keccak-WHIR vk_hash from real `tl-whir-slot01 vk-hash`.
    let vk_out = Command::new(&bin)
        .args([
            "vk-hash",
            "--witness-size",
            "64",
            "--layer-dims",
            "8,8",
            "--pow-bits",
            "10",
            "--rate",
            "4",
        ])
        .output()
        .expect("run tl-whir-slot01 vk-hash");
    assert!(
        vk_out.status.success(),
        "vk-hash failed: {}",
        String::from_utf8_lossy(&vk_out.stderr)
    );
    let vk_json = parse_json(core::str::from_utf8(&vk_out.stdout).unwrap().trim()).unwrap();
    let vk_hash_hex = vk_json.field("vk_hash").unwrap().as_str().unwrap();
    let vk_hash = decode_hex_fixed::<32>(vk_hash_hex).unwrap();

    // 2. Initialize real DurableEconomicChain + Slot01SubprocessVerifier (env_clear + 2000ms timeout).
    let (chain, config) = build_chain(16);
    let mut durable =
        DurableEconomicChain::initialize(&journal_dir, chain, anchor()).unwrap();
    let verifier = Slot01SubprocessVerifier::new(bin.clone(), sidecar_dir.clone(), *b"REGT")
        .with_timeout(Duration::from_millis(DEFAULT_SLOT01_VERIFY_TIMEOUT_MS));

    // CASE 1: Create Slot 0x01 vault locking 10,000 units.
    let create_frame = ZkVaultCreatePayload {
        property_id: 1,
        amount: 10_000,
        slot_id: SLOT01_ID,
        vk_hash,
    }
    .encode_frame();
    let head = durable.head().unwrap();
    let blk1 = next_block(
        durable.chain().unwrap(),
        1,
        vec![zk_row(0, 101, "issuer", 0, &create_frame)],
    );
    let (head, rep1) = durable
        .apply_source_zk_unverified_block(head, &blk1, &verifier)
        .unwrap();
    assert_eq!(rep1.receipts[0].disposition, SourceDisposition::Applied);
    let vault_id = compute_vault_id(txid(101), 0, &acct("issuer"), prop(1));
    let tip_locked = head.tip;
    let hash_locked = compute_consensus_main_hash(durable.chain().unwrap().state(), &tickers());
    assert_eq!(
        durable
            .chain()
            .unwrap()
            .state()
            .ledger()
            .available_atoms(prop(1), &acct("issuer")),
        990_000
    );

    // 3. Prove a real 3-payee Keccak-WHIR (Johnson, 128-bit) proof using `tl-whir-slot01 prove`.
    let witness_path = tmp.0.join("witness.json");
    let pi_pre_path = tmp.0.join("pi_pre.json");
    let proof_out_path = tmp.0.join("n1.proof");
    let meta_out_path = tmp.0.join("n1.meta.json");
    let pi_resolved_path = tmp.0.join("n1.resolved.json");

    let witness_vals: Vec<String> = (0..64u64).map(|i| ((i * 37 + 13) % 1024).to_string()).collect();
    let seed_hex = encode_hex(&keccak256(b"tl-slot01-test-covector-seed"));
    fs::write(
        &witness_path,
        format!(
            "{{\"witness\":[{}],\"layer_dims\":[8,8],\"linear_form\":{{\"kind\":\"seeded_covector\",\"seed_hex\":\"{seed_hex}\",\"size\":64}}}}",
            witness_vals.join(",")
        ),
    )
    .unwrap();
    fs::write(
        &pi_pre_path,
        format!(
            "{{\"version\":1,\"slot_id\":1,\"chain_id\":\"REGT\",\"vault_id\":\"{}\",\"nonce\":1,\"vk_hash\":\"{vk_hash_hex}\",\"payouts\":[{{\"address\":\"payee_a\",\"property_id\":1,\"amount\":500}},{{\"address\":\"payee_b\",\"property_id\":1,\"amount\":300}},{{\"address\":\"payee_c\",\"property_id\":1,\"amount\":200}}],\"witness_size\":64,\"layer_dims\":[8,8],\"pow_bits\":10,\"starting_rate\":4,\"zk\":false}}",
            encode_hex(&vault_id),
        ),
    )
    .unwrap();

    let prove_out = Command::new(&bin)
        .args([
            "prove",
            "--witness",
            witness_path.to_str().unwrap(),
            "--public-inputs",
            pi_pre_path.to_str().unwrap(),
            "--out-proof",
            proof_out_path.to_str().unwrap(),
            "--out-meta",
            meta_out_path.to_str().unwrap(),
            "--out-public-inputs",
            pi_resolved_path.to_str().unwrap(),
            "--pow-bits",
            "10",
            "--rate",
            "4",
        ])
        .output()
        .expect("run tl-whir-slot01 prove");
    assert!(
        prove_out.status.success(),
        "tl-whir-slot01 prove failed: {}",
        String::from_utf8_lossy(&prove_out.stderr)
    );

    let meta_json = parse_json(&fs::read_to_string(&meta_out_path).unwrap()).unwrap();
    let proof_hash_hex = meta_json.field("proof_hash").unwrap().as_str().unwrap();
    let payout_commit_hex = meta_json
        .field("payout_commitment")
        .unwrap()
        .as_str()
        .unwrap();
    let proof_hash = decode_hex_fixed::<32>(proof_hash_hex).unwrap();
    let payout_commit = decode_hex_fixed::<32>(payout_commit_hex).unwrap();

    // Cross-check our zero-dep Rust payout_commitment matches `tl-whir-slot01` byte-for-byte!
    let expected_commit = compute_payout_commitment(&[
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
    ])
    .unwrap();
    assert_eq!(
        payout_commit, expected_commit,
        "TradeLayer-Rust and tl-whir-slot01 payout_commitment must match byte-for-byte"
    );

    // Stage content-addressed sidecar files keyed by proof_hash.
    fs::copy(&proof_out_path, sidecar_dir.join(format!("{proof_hash_hex}.proof"))).unwrap();
    fs::copy(
        &pi_resolved_path,
        sidecar_dir.join(format!("{proof_hash_hex}.manifest.json")),
    )
    .unwrap();

    // CASE 2: Keyless 3-payee ZK_SETTLE verified by REAL `tl-whir-slot01 verify` (`env_clear()` + 2000ms).
    let settle_frame = ZkSettlePayload {
        vault_id: VaultIdRef::prefix_of(&vault_id),
        nonce: 1,
        proof_hash,
        payout_commitment: payout_commit,
    }
    .encode_frame();
    assert_eq!(settle_frame.len(), 79);
    let blk2 = next_block(
        durable.chain().unwrap(),
        2,
        vec![zk_row(0, 102, "unprivileged_relayer", 0, &settle_frame)],
    );
    let (head, rep2) = durable
        .apply_source_zk_unverified_block(head, &blk2, &verifier)
        .unwrap();
    assert_eq!(
        rep2.receipts[0].disposition,
        SourceDisposition::Applied,
        "real WHIR settlement rejected: {}",
        rep2.receipts[0].reason
    );

    let state = durable.chain().unwrap().state();
    assert_eq!(state.ledger().available_atoms(prop(1), &acct("payee_a")), 500);
    assert_eq!(state.ledger().available_atoms(prop(1), &acct("payee_b")), 300);
    assert_eq!(state.ledger().available_atoms(prop(1), &acct("payee_c")), 200);
    assert_eq!(state.joint().registry().zk_slot01_vault(&vault_id).unwrap().balance, 9_000);
    assert_eq!(state.joint().registry().zk_slot01_vault(&vault_id).unwrap().nonce, 1);
    let hash_settled = compute_consensus_main_hash(state, &tickers());
    assert_ne!(hash_settled, hash_locked);

    // CASE 3: Replayed nonce=1 rejected with zero balance change.
    let blk3 = next_block(
        durable.chain().unwrap(),
        3,
        vec![zk_row(0, 103, "unprivileged_relayer", 0, &settle_frame)],
    );
    let (head, rep3) = durable
        .apply_source_zk_unverified_block(head, &blk3, &verifier)
        .unwrap();
    assert_eq!(rep3.receipts[0].disposition, SourceDisposition::EconomicRejected);
    assert_eq!(
        compute_consensus_main_hash(durable.chain().unwrap().state(), &tickers()),
        hash_settled
    );

    // CASE 4: Missing sidecar proof blob rejected cleanly as a deterministic no-op.
    let missing_frame = ZkSettlePayload {
        vault_id: VaultIdRef::prefix_of(&vault_id),
        nonce: 2,
        proof_hash: keccak256(b"missing-real-proof"),
        payout_commitment: payout_commit,
    }
    .encode_frame();
    let blk4 = next_block(
        durable.chain().unwrap(),
        4,
        vec![zk_row(0, 104, "unprivileged_relayer", 0, &missing_frame)],
    );
    let (head, rep4) = durable
        .apply_source_zk_unverified_block(head, &blk4, &verifier)
        .unwrap();
    assert_eq!(rep4.receipts[0].disposition, SourceDisposition::EconomicRejected);
    assert_eq!(
        rep4.receipts[0].reason,
        slot01_reason_rejected(Slot01Reject::MissingProofBlob)
    );
    assert_eq!(
        compute_consensus_main_hash(durable.chain().unwrap().state(), &tickers()),
        hash_settled
    );

    // CASE 5: Tampered payout recipient WITH matching tampered manifest & on-chain payout_commitment,
    // reusing the REAL proof blob -> REAL `tl-whir-slot01 verify` MUST reject WHIR transcript!
    let tampered_payouts = vec![
        Slot01Payout {
            address: acct("evil_recipient"),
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
    let tampered_commit = compute_payout_commitment(&tampered_payouts).unwrap();
    let tampered_manifest_text = fs::read_to_string(&pi_resolved_path)
        .unwrap()
        .replace("\"payee_a\"", "\"evil_recipient\"")
        .replace("\"nonce\": 1", "\"nonce\": 2")
        .replace(payout_commit_hex, &encode_hex(&tampered_commit));
    fs::write(
        sidecar_dir.join(format!("{proof_hash_hex}.manifest.json")),
        tampered_manifest_text,
    )
    .unwrap();

    let tampered_frame = ZkSettlePayload {
        vault_id: VaultIdRef::prefix_of(&vault_id),
        nonce: 2,
        proof_hash,
        payout_commitment: tampered_commit,
    }
    .encode_frame();
    let blk5 = next_block(
        durable.chain().unwrap(),
        5,
        vec![zk_row(0, 105, "unprivileged_relayer", 0, &tampered_frame)],
    );
    let (head, rep5) = durable
        .apply_source_zk_unverified_block(head, &blk5, &verifier)
        .unwrap();
    assert_eq!(rep5.receipts[0].disposition, SourceDisposition::EconomicRejected);
    assert_eq!(
        rep5.receipts[0].reason,
        slot01_reason_rejected(Slot01Reject::InvalidProof),
        "REAL tl-whir-slot01 verifier must reject tampered payout recipient via WHIR transcript"
    );
    assert_eq!(
        durable
            .chain()
            .unwrap()
            .state()
            .ledger()
            .available_atoms(prop(1), &acct("evil_recipient")),
        0
    );
    assert_eq!(
        compute_consensus_main_hash(durable.chain().unwrap().state(), &tickers()),
        hash_settled
    );

    // Durable journal reload + rollback back to before settlement!
    drop(durable);
    let (mut reloaded, _) = DurableEconomicChain::load(
        &journal_dir,
        config,
        head,
        Recovery::RejectIncompleteTail,
    )
    .unwrap();
    assert_eq!(
        compute_consensus_main_hash(reloaded.chain().unwrap().state(), &tickers()),
        hash_settled
    );
    reloaded.rollback_to(head, tip_locked).unwrap();
    assert_eq!(
        reloaded
            .chain()
            .unwrap()
            .state()
            .joint().registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .balance,
        10_000
    );
    assert_eq!(
        reloaded
            .chain()
            .unwrap()
            .state()
            .joint().registry()
            .zk_slot01_vault(&vault_id)
            .unwrap()
            .nonce,
        0
    );
    assert_eq!(
        compute_consensus_main_hash(reloaded.chain().unwrap().state(), &tickers()),
        hash_locked
    );
}
