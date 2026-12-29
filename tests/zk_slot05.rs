//! End-to-end integration tests for TradeLayer Slot 0x05 (`tl-rsi-challenge-v1`):
//! CompactRSI DAG task graphs, 3D/4D local maxima + Pareto benchmarks, bonded researcher
//! claims, keyless ZK-proofed token payouts, TLRG\x08 snapshots, durable rollback & independent
//! multi-node replay via `RecordedZkVerifier`, and adversarial negative controls against the
//! real compiled `tl-rsi-challenge` Spartan-over-WHIR binary.

#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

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
use tradelayer_core::zk_slot01::{decode_hex_fixed, encode_hex};
use tradelayer_core::zk_slot05::{
    compute_slot05_main_hash, derive_rsi_challenge_id, rsi_challenge_account,
    slot05_reason_rejected, slot05_sha256, ChallengeIdRef, RsiChallengeClosePayload,
    RsiChallengeCreatePayload, RsiChallengeStatus, RsiChallengeVerifierConfig, RsiJobClaimPayload,
    RsiJobSettlePayload, Slot05Reject, SubprocessRsiChallengeVerifier,
    DEFAULT_SLOT05_VERIFY_TIMEOUT_MS, RSI_CHALLENGE_CREATE_FRAME_LEN,
    RSI_JOB_SETTLE_COMPACT_FRAME_LEN, SLOT05_BUNDLE_SCHEMA, SLOT05_ID,
};
use tradelayer_core::zk_verify::{
    zk_row_payload, RecordedZkVerifier, ZkFeePolicy, ZkNodeFrame, ZkWireError,
};

const NET: TradeLayerMainnet = TradeLayerMainnet::Bitcoin;

const ADMIN: &str = "bcrt1qadmin0000000000000000000000000000001";
const SPONSOR: &str = "bcrt1qsponsor00000000000000000000000000001";
const WORKER_A: &str = "bcrt1qworkera00000000000000000000000000001";
const WORKER_B: &str = "bcrt1qworkerb00000000000000000000000000001";
const RELAYER: &str = "bcrt1qrelayer00000000000000000000000000001";

fn acct(s: &str) -> AccountId {
    AccountId::try_from(s).unwrap()
}

fn prop(id: u32) -> PropertyId {
    PropertyId::try_from(id).unwrap()
}

fn txid_from(tag: &str) -> TxId {
    TxId::from_bytes(slot05_sha256(tag.as_bytes()))
}

fn anchor() -> Tip {
    Tip {
        height: 100,
        id: BlockId([0xaa; 32]),
    }
}

fn fresh_tmp_dir(label: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tl_slot05_{label}_{}_{}",
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create tmp dir");
    dir
}

fn find_tl_rsi_challenge_bin() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("TL_RSI_CHALLENGE_BIN") {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Some(dir) = manifest_dir
        .parent()
        .map(|p| p.join("tl-rsi-challenge").join("target").join("release"))
    {
        for name in ["tl-rsi-challenge.exe", "tl-rsi-challenge"] {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn bootstrap_ledger() -> Ledger {
    let mut ledger = Ledger::new();
    ledger
        .apply(
            txid_from("issue_rsitok"),
            Operation::CreateProperty {
                id: prop(1),
                issuer: acct(ADMIN),
                kind: PropertyKind::Fixed,
                initial_atoms: 1_000_000,
            },
        )
        .unwrap();
    for (tag, to, amt) in [
        ("fund_sponsor", SPONSOR, 100_000u128),
        ("fund_worker_a", WORKER_A, 5_000u128),
        ("fund_worker_b", WORKER_B, 5_000u128),
    ] {
        ledger
            .apply(
                txid_from(tag),
                Operation::Transfer {
                    id: prop(1),
                    from: acct(ADMIN),
                    to: acct(to),
                    amount_atoms: amt,
                },
            )
            .unwrap();
    }
    ledger
}

fn build_chain(rollback_limit: usize) -> (EconomicChain, EconomicChainConfig) {
    let ledger = bootstrap_ledger();
    let joint = JointProtocolState::from_bootstrap_unverified(
        NET,
        acct(ADMIN),
        ledger.clone(),
        BTreeSet::new(),
    )
    .unwrap();
    let fee = ZkFeePolicy {
        property: prop(1),
        amount_atoms: 0,
        sink: acct(ADMIN),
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
        admin: acct(ADMIN),
        permitted_spot_properties: BTreeSet::new(),
        rollback_limit,
    };
    let chain = EconomicChain::new_unverified(config.clone(), ledger).unwrap();
    (chain, config)
}

fn zk_row(position: u32, tag: &str, sender: &str, vout: u32, frame: &[u8]) -> SourceTransaction {
    SourceTransaction {
        position,
        txid: txid_from(tag),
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
    tag: &str,
    parent: BlockId,
    rows: Vec<SourceTransaction>,
) -> UnverifiedSourceBlock {
    UnverifiedSourceBlock {
        network: NET,
        header: BlockHeader {
            height,
            id: BlockId(slot05_sha256(tag.as_bytes())),
            parent,
        },
        mode: SourceBlockMode::Realtime,
        transactions: rows,
    }
}

fn json_str_field(json: &str, key: &str) -> String {
    let needle = format!("\"{key}\"");
    let start = json
        .find(&needle)
        .unwrap_or_else(|| panic!("missing JSON key {key} in {json}"))
        + needle.len();
    let rest = &json[start..];
    let colon = rest.find(':').unwrap();
    let after_colon = rest[colon + 1..].trim_start();
    let after_quote = after_colon
        .strip_prefix('"')
        .unwrap_or_else(|| panic!("expected string for {key}"));
    let end = after_quote.find('"').unwrap();
    after_quote[..end].to_owned()
}

fn json_u64_field(json: &str, key: &str) -> u64 {
    let needle = format!("\"{key}\"");
    let start = json
        .find(&needle)
        .unwrap_or_else(|| panic!("missing JSON key {key} in {json}"))
        + needle.len();
    let rest = &json[start..];
    let colon = rest.find(':').unwrap();
    let after_colon = rest[colon + 1..].trim_start();
    let digits: String = after_colon
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits
        .parse::<u64>()
        .unwrap_or_else(|e| panic!("bad u64 for {key}: {e}"))
}

#[allow(clippy::too_many_arguments)]
fn stage_real_job_bundle(
    bin: &Path,
    sidecar: &Path,
    policy_path: &Path,
    policy_hash: [u8; 32],
    challenge_id: [u8; 32],
    worker: &str,
    peak_rank: usize,
    tamper_worker: Option<&str>,
    tamper_dag_root: bool,
) -> ([u8; 32], [u8; 32], u64, u64) {
    let tag = format!(
        "work_{}_{}_{}",
        &encode_hex(&challenge_id)[..8],
        peak_rank,
        if tamper_worker.is_some() {
            "tw"
        } else if tamper_dag_root {
            "td"
        } else {
            "ok"
        }
    );
    let work = sidecar.join(tag);
    fs::create_dir_all(&work).unwrap();
    let witness_path = work.join("witness.json");
    let stmt_path = work.join("statement.json");
    let proof_path = work.join("proof.tlrc");
    let meta_path = work.join("meta.json");

    let prep = Command::new(bin)
        .args([
            "prepare-job",
            "--policy",
            policy_path.to_str().unwrap(),
            "--challenge-id",
            &encode_hex(&challenge_id),
            "--worker-address",
            worker,
            "--peak-rank",
            &peak_rank.to_string(),
            "--out-witness",
            witness_path.to_str().unwrap(),
            "--out-statement",
            stmt_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        prep.status.success(),
        "prepare-job failed: {}",
        String::from_utf8_lossy(&prep.stdout)
    );

    let prov = Command::new(bin)
        .args([
            "prove",
            "--policy",
            policy_path.to_str().unwrap(),
            "--witness",
            witness_path.to_str().unwrap(),
            "--statement",
            stmt_path.to_str().unwrap(),
            "--out-proof",
            proof_path.to_str().unwrap(),
            "--out-meta",
            meta_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        prov.status.success(),
        "prove failed: {}",
        String::from_utf8_lossy(&prov.stdout)
    );

    let stmt_raw = fs::read_to_string(&stmt_path).unwrap();
    let dag_spec_hash = json_str_field(&stmt_raw, "dag_spec_hash");
    let mut task_graph_root = json_str_field(&stmt_raw, "task_graph_root");
    if tamper_dag_root {
        let mut rb = decode_hex_fixed::<32>(&task_graph_root).unwrap();
        rb[0] ^= 0xff;
        task_graph_root = encode_hex(&rb);
    }
    let job_nullifier_hex = json_str_field(&stmt_raw, "job_nullifier");
    let job_nullifier = decode_hex_fixed::<32>(&job_nullifier_hex).unwrap();
    let dim = json_u64_field(&stmt_raw, "benchmark_dim");
    let num_nodes = json_u64_field(&stmt_raw, "num_nodes");
    let num_neighbors = json_u64_field(&stmt_raw, "num_neighbors");
    let peak_score = json_u64_field(&stmt_raw, "claimed_peak_score");
    let payout_atoms = json_u64_field(&stmt_raw, "claimed_payout_atoms");

    let proof_bytes = fs::read(&proof_path).unwrap();
    let proof_sha = encode_hex(&slot05_sha256(&proof_bytes));
    let manifest_worker = tamper_worker.unwrap_or(worker);

    let manifest_json = format!(
        "{{\"schema\":\"{SLOT05_BUNDLE_SCHEMA}\",\"network_id\":\"REGT\",\"challenge_id\":\"{}\",\"policy_hash\":\"{}\",\"dag_spec_hash\":\"{dag_spec_hash}\",\"task_graph_root\":\"{task_graph_root}\",\"job_nullifier\":\"{job_nullifier_hex}\",\"worker_address\":\"{manifest_worker}\",\"benchmark_dim\":{dim},\"num_nodes\":{num_nodes},\"num_neighbors\":{num_neighbors},\"claimed_peak_score\":{peak_score},\"claimed_payout_atoms\":{payout_atoms},\"proof_file\":\"proof.tlrc\",\"proof_sha256\":\"{proof_sha}\"}}",
        encode_hex(&challenge_id),
        encode_hex(&policy_hash),
    );
    let bundle_hash = slot05_sha256(manifest_json.as_bytes());
    let bundle_dir = sidecar.join(encode_hex(&bundle_hash));
    fs::create_dir_all(&bundle_dir).unwrap();
    fs::write(bundle_dir.join("manifest.json"), manifest_json.as_bytes()).unwrap();
    fs::write(bundle_dir.join("proof.tlrc"), &proof_bytes).unwrap();
    (job_nullifier, bundle_hash, peak_score, payout_atoms)
}

#[test]
fn slot05_wire_frames_fit_op_return_and_decode_strictly() {
    let create = RsiChallengeCreatePayload {
        bounty_property_id: prop(1),
        bounty_amount: 40_000,
        bond_property_id: prop(1),
        worker_bond_amount: 500,
        expiry_height: 220,
        max_claims: 4,
        benchmark_dim: 4,
        slot_id: SLOT05_ID,
        policy_hash: [0x11; 32],
    };
    let raw_create = create.encode_frame();
    assert_eq!(raw_create.len(), RSI_CHALLENGE_CREATE_FRAME_LEN);
    assert!(raw_create.len() <= 80);
    assert_eq!(
        ZkNodeFrame::decode(&raw_create).unwrap(),
        ZkNodeFrame::RsiChallengeCreate(create)
    );

    let claim = RsiJobClaimPayload {
        challenge_id: ChallengeIdRef::SeqId(1),
        job_commitment: [0x22; 32],
    };
    assert_eq!(claim.encode_frame().len(), 39);
    assert_eq!(
        ZkNodeFrame::decode(&claim.encode_frame()).unwrap(),
        ZkNodeFrame::RsiJobClaim(claim)
    );

    let settle = RsiJobSettlePayload {
        challenge_id: ChallengeIdRef::SeqId(1),
        job_nullifier: [0x33; 32],
        bundle_hash: [0x44; 32],
    };
    let raw_settle = settle.encode_frame();
    assert_eq!(raw_settle.len(), RSI_JOB_SETTLE_COMPACT_FRAME_LEN);
    assert!(raw_settle.len() <= 80);
    assert_eq!(
        ZkNodeFrame::decode(&raw_settle).unwrap(),
        ZkNodeFrame::RsiJobSettle(settle)
    );

    let close = RsiChallengeClosePayload {
        challenge_id: ChallengeIdRef::SeqId(1),
    };
    assert_eq!(close.encode_frame().len(), 7);
    assert_eq!(
        ZkNodeFrame::decode(&close.encode_frame()).unwrap(),
        ZkNodeFrame::RsiChallengeClose(close)
    );

    // Reject seq_id = 0
    let mut bad_seq = close.encode_frame();
    bad_seq[3..7].copy_from_slice(&0u32.to_be_bytes());
    assert_eq!(
        ZkNodeFrame::decode(&bad_seq),
        Err(ZkWireError::InvalidVaultSeqId)
    );

    // Reject trailing bytes
    let mut trailing = raw_settle;
    trailing.push(0x00);
    assert_eq!(
        ZkNodeFrame::decode(&trailing),
        Err(ZkWireError::TrailingBytes)
    );
}

#[test]
fn slot05_real_binary_4d_zk_payouts_bonds_adversarial_controls_tlrg8_and_rollback() {
    let Some(bin) = find_tl_rsi_challenge_bin() else {
        panic!("compiled tl-rsi-challenge binary not found; build ../tl-rsi-challenge --release first");
    };
    let bin_sha = slot05_sha256(&fs::read(&bin).unwrap());
    let sidecar = fresh_tmp_dir("real_4d_e2e");

    // 1. Emit real 4D Moore-80 --zk policy JSON into content-addressed sidecar.
    let tmp_policy = sidecar.join("tmp_4d.json");
    let init = Command::new(&bin)
        .args([
            "init-preset",
            "--dim",
            "4",
            "--zk",
            "--network",
            "REGT",
            "--out-policy",
            tmp_policy.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "init-preset failed: {}",
        String::from_utf8_lossy(&init.stdout)
    );
    let policy_bytes = fs::read(&tmp_policy).unwrap();
    let policy_hash = slot05_sha256(&policy_bytes);
    let policy_path = sidecar.join(format!("{}.policy.json", encode_hex(&policy_hash)));
    fs::write(&policy_path, &policy_bytes).unwrap();

    let verifier = SubprocessRsiChallengeVerifier::new(RsiChallengeVerifierConfig {
        verifier_bin: bin.clone(),
        expected_verifier_sha256: Some(bin_sha),
        sidecar_dir: sidecar.clone(),
        expected_network_id: *b"REGT",
        timeout_ms: DEFAULT_SLOT05_VERIFY_TIMEOUT_MS,
    });

    let (mut chain, _) = build_chain(32);

    // Block 101: Sponsor creates a 4D Moore-80 --zk challenge locking 20,000 RSITOK, 500 bond, max 3 claims, expiry 106.
    let create_payload = RsiChallengeCreatePayload {
        bounty_property_id: prop(1),
        bounty_amount: 20_000,
        bond_property_id: prop(1),
        worker_bond_amount: 500,
        expiry_height: 106,
        max_claims: 3,
        benchmark_dim: 4,
        slot_id: SLOT05_ID,
        policy_hash,
    };
    let create_tx = zk_row(1, "create_4d", SPONSOR, 0, &create_payload.encode_frame());
    let challenge_id = derive_rsi_challenge_id(
        create_tx.txid,
        0,
        &acct(SPONSOR),
        prop(1),
        prop(1),
    );
    let b1 = block(101, "b101", anchor().id, vec![create_tx.clone()]);
    let r1 = chain
        .apply_source_zk_unverified_block(&b1, &verifier)
        .unwrap();
    assert_eq!(r1.accepted, 1);
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct(SPONSOR)),
        80_000
    );
    let custody = rsi_challenge_account(&challenge_id).unwrap();
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &custody),
        20_000
    );

    // Block 102: Worker A stakes 500 bond via RSI_JOB_CLAIM; Sponsor attempts premature close -> REJECTED!
    let claim_a = RsiJobClaimPayload {
        challenge_id: ChallengeIdRef::SeqId(1),
        job_commitment: slot05_sha256(b"commit_a"),
    };
    let premature_close = RsiChallengeClosePayload {
        challenge_id: ChallengeIdRef::SeqId(1),
    };
    let b2 = block(
        102,
        "b102",
        b1.header.id,
        vec![
            zk_row(1, "claim_a", WORKER_A, 0, &claim_a.encode_frame()),
            zk_row(
                2,
                "premature_close",
                SPONSOR,
                0,
                &premature_close.encode_frame(),
            ),
        ],
    );
    let r2 = chain
        .apply_source_zk_unverified_block(&b2, &verifier)
        .unwrap();
    assert_eq!(r2.accepted, 1);
    assert_eq!(r2.rejected, 1);
    assert!(
        r2.receipts[1].reason.contains("ZkRsiChallengeActiveClaims"),
        "unexpected premature close reason: {}",
        r2.receipts[1].reason
    );
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct(WORKER_A)),
        4_500
    );
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &custody),
        20_500
    );

    // Generate REAL 4D Moore-80 --zk Spartan-over-WHIR proofs for Peak #0 (Worker A) and Peak #1 (Worker B).
    let (null0, bundle0, peak0, payout0) = stage_real_job_bundle(
        &bin,
        &sidecar,
        &policy_path,
        policy_hash,
        challenge_id,
        WORKER_A,
        0,
        None,
        false,
    );
    let (null1, bundle1, _peak1, payout1) = stage_real_job_bundle(
        &bin,
        &sidecar,
        &policy_path,
        policy_hash,
        challenge_id,
        WORKER_B,
        1,
        None,
        false,
    );
    assert_ne!(null0, null1);

    // Adversarial bundles: hijacked worker_address & tampered task_graph_root!
    let (_null_hj, bundle_hijack, _, _) = stage_real_job_bundle(
        &bin,
        &sidecar,
        &policy_path,
        policy_hash,
        challenge_id,
        WORKER_A,
        0,
        Some(WORKER_B),
        false,
    );
    let (_null_dg, bundle_bad_dag, _, _) = stage_real_job_bundle(
        &bin,
        &sidecar,
        &policy_path,
        policy_hash,
        challenge_id,
        WORKER_A,
        0,
        None,
        true,
    );

    // Block 103: Unprivileged relayer broadcasts compact 71 B RSI_JOB_SETTLE for Peak #0 ->
    // Worker A receives bounty payout + 500 bond refund! Relayer gets 0.
    let settle0 = RsiJobSettlePayload {
        challenge_id: ChallengeIdRef::SeqId(1),
        job_nullifier: null0,
        bundle_hash: bundle0,
    };
    let b3 = block(
        103,
        "b103",
        b2.header.id,
        vec![zk_row(1, "settle0", RELAYER, 0, &settle0.encode_frame())],
    );
    let r3 = chain
        .apply_source_zk_unverified_block(&b3, &verifier)
        .unwrap();
    assert_eq!(r3.accepted, 1, "settle0 rejected: {:?}", r3.receipts);
    assert_eq!(r3.receipts[0].disposition, SourceDisposition::Applied);
    let settle0_reason = r3.receipts[0].reason.clone();
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct(WORKER_A)),
        5_000 + u128::from(payout0)
    );
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct(RELAYER)),
        0
    );
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &custody),
        20_000 - u128::from(payout0)
    );
    let ch_after_p0 = chain
        .state()
        .joint()
        .registry()
        .zk_slot05_challenge(&challenge_id)
        .unwrap();
    assert_eq!(ch_after_p0.completed_jobs, 1);
    assert_eq!(ch_after_p0.best_peak_score, peak0);

    // Block 104: 4 Adversarial Negative Controls -> ALL rejected with ZERO balance / main_hash drift!
    let hash_before_adv = compute_slot05_main_hash(chain.state());
    let b4 = block(
        104,
        "b104",
        b3.header.id,
        vec![
            // 1. Duplicate peak nullifier replay
            zk_row(1, "adv_replay", RELAYER, 0, &settle0.encode_frame()),
            // 2. Relayer/miner payout hijack (manifest worker != proof Fiat-Shamir worker)
            zk_row(
                2,
                "adv_hijack",
                RELAYER,
                0,
                &RsiJobSettlePayload {
                    challenge_id: ChallengeIdRef::SeqId(1),
                    job_nullifier: slot05_sha256(b"hijack_null"),
                    bundle_hash: bundle_hijack,
                }
                .encode_frame(),
            ),
            // 3. Tampered 4-node DAG root
            zk_row(
                3,
                "adv_bad_dag",
                RELAYER,
                0,
                &RsiJobSettlePayload {
                    challenge_id: ChallengeIdRef::SeqId(1),
                    job_nullifier: slot05_sha256(b"bad_dag_null"),
                    bundle_hash: bundle_bad_dag,
                }
                .encode_frame(),
            ),
            // 4. Missing sidecar bundle (deterministic no-op)
            zk_row(
                4,
                "adv_missing",
                RELAYER,
                0,
                &RsiJobSettlePayload {
                    challenge_id: ChallengeIdRef::SeqId(1),
                    job_nullifier: slot05_sha256(b"missing_null"),
                    bundle_hash: [0xee; 32],
                }
                .encode_frame(),
            ),
        ],
    );
    let r4 = chain
        .apply_source_zk_unverified_block(&b4, &verifier)
        .unwrap();
    assert_eq!(r4.accepted, 0);
    assert_eq!(r4.rejected, 4);
    assert_eq!(
        r4.receipts[0].reason,
        slot05_reason_rejected(Slot05Reject::NullifierAlreadyConsumed)
    );
    assert_eq!(
        r4.receipts[3].reason,
        slot05_reason_rejected(Slot05Reject::MissingBundle)
    );
    assert_eq!(compute_slot05_main_hash(chain.state()), hash_before_adv);

    // Block 105: Worker B settles DISTINCT Peak #1 using full 32-byte ChallengeIdRef::Full!
    let settle1 = RsiJobSettlePayload {
        challenge_id: ChallengeIdRef::Full(challenge_id),
        job_nullifier: null1,
        bundle_hash: bundle1,
    };
    let b5 = block(
        105,
        "b105",
        b4.header.id,
        vec![zk_row(1, "settle1", RELAYER, 0, &settle1.encode_frame())],
    );
    let r5 = chain
        .apply_source_zk_unverified_block(&b5, &verifier)
        .unwrap();
    assert_eq!(r5.accepted, 1, "settle1 rejected: {:?}", r5.receipts);
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct(WORKER_B)),
        5_000 + u128::from(payout1)
    );
    assert_eq!(
        chain
            .state()
            .joint()
            .registry()
            .zk_slot05_consumed_nullifiers()
            .len(),
        2
    );

    // Verify TLRG\x08 registry snapshot round-trip!
    let reg_snap = chain.state().joint().registry().snapshot_bytes().unwrap();
    assert_eq!(&reg_snap[..5], b"TLRG\x08");
    let restored_reg = Registry::from_snapshot_bytes(&reg_snap, &acct(ADMIN)).unwrap();
    assert_eq!(&restored_reg, chain.state().joint().registry());

    // Block 106: Worker B stakes a 500 bond on an abandoned claim.
    // Block 131 (past expiry 130): Sponsor closes challenge -> slashes abandoned 500 bond + refunds unspent bounty!
    let b6 = block(
        106,
        "b106",
        b5.header.id,
        vec![zk_row(
            1,
            "claim_b_abandon",
            WORKER_B,
            0,
            &RsiJobClaimPayload {
                challenge_id: ChallengeIdRef::SeqId(1),
                job_commitment: slot05_sha256(b"abandoned_b"),
            }
            .encode_frame(),
        )],
    );
    assert_eq!(
        chain
            .apply_source_zk_unverified_block(&b6, &verifier)
            .unwrap()
            .accepted,
        1
    );

    let b107 = block(
        107,
        "b107",
        b6.header.id,
        vec![zk_row(
            1,
            "close_after_expiry",
            SPONSOR,
            0,
            &RsiChallengeClosePayload {
                challenge_id: ChallengeIdRef::SeqId(1),
            }
            .encode_frame(),
        )],
    );
    let r107 = chain
        .apply_source_zk_unverified_block(&b107, &verifier)
        .unwrap();
    assert_eq!(r107.accepted, 1, "close failed: {:?}", r107.receipts);
    assert_eq!(chain.state().ledger().available_atoms(prop(1), &custody), 0);
    let expected_sponsor =
        80_000 + (20_000 - u128::from(payout0) - u128::from(payout1)) + 500;
    assert_eq!(
        chain.state().ledger().available_atoms(prop(1), &acct(SPONSOR)),
        expected_sponsor
    );
    let ch_closed = chain
        .state()
        .joint()
        .registry()
        .zk_slot05_challenge(&challenge_id)
        .unwrap();
    assert_eq!(ch_closed.status, RsiChallengeStatus::Closed);
    assert_eq!(ch_closed.total_bonds_slashed, 500);

    // Durable multi-node replay + RecordedZkVerifier (proof-free replay) + disk rollback!
    let (chain_a, _) = build_chain(16);
    let (chain_b, cfg_b) = build_chain(16);
    let dir_a = fresh_tmp_dir("dur_a");
    let dir_b = fresh_tmp_dir("dur_b");
    let mut dur_a = DurableEconomicChain::initialize(&dir_a, chain_a, anchor()).unwrap();
    let mut dur_b = DurableEconomicChain::initialize(&dir_b, chain_b, anchor()).unwrap();

    let rec_verifier = RecordedZkVerifier::from_reason(&settle0_reason);
    let mut head_a = dur_a.head().unwrap();
    let mut head_b = dur_b.head().unwrap();
    for blk in [&b1, &b2] {
        head_a = dur_a
            .apply_source_zk_unverified_block(head_a, blk, &verifier)
            .unwrap()
            .0;
        head_b = dur_b
            .apply_source_zk_unverified_block(head_b, blk, &rec_verifier)
            .unwrap()
            .0;
    }
    let hash_b2 = compute_slot05_main_hash(dur_a.chain().unwrap().state());
    head_a = dur_a
        .apply_source_zk_unverified_block(head_a, &b3, &verifier)
        .unwrap()
        .0;
    head_b = dur_b
        .apply_source_zk_unverified_block(head_b, &b3, &rec_verifier)
        .unwrap()
        .0;
    assert_eq!(head_a, head_b);
    let hash_b3 = compute_slot05_main_hash(dur_a.chain().unwrap().state());
    assert_eq!(
        compute_slot05_main_hash(dur_b.chain().unwrap().state()),
        hash_b3
    );

    // Roll back Node B to height 102, reload from disk, confirm pre-settlement state, then re-sync!
    let head_b_rb = dur_b
        .rollback_to(
            head_b,
            Tip {
                height: 102,
                id: b2.header.id,
            },
        )
        .unwrap();
    drop(dur_b);
    let (mut dur_b_reloaded, _) =
        DurableEconomicChain::load(&dir_b, cfg_b, head_b_rb, Recovery::RejectIncompleteTail)
            .unwrap();
    assert_eq!(
        compute_slot05_main_hash(dur_b_reloaded.chain().unwrap().state()),
        hash_b2
    );
    assert!(dur_b_reloaded
        .chain()
        .unwrap()
        .state()
        .joint()
        .registry()
        .zk_slot05_consumed_nullifiers()
        .is_empty());
    let head_b_resync = dur_b_reloaded
        .apply_source_zk_unverified_block(head_b_rb, &b3, &rec_verifier)
        .unwrap()
        .0;
    assert_eq!(head_b_resync.tip, head_a.tip);
    assert_eq!(head_b_resync.commitment, head_a.commitment);
    assert_eq!(
        compute_slot05_main_hash(dur_b_reloaded.chain().unwrap().state()),
        hash_b3
    );

    let _ = (
        fs::remove_dir_all(&sidecar),
        fs::remove_dir_all(&dir_a),
        fs::remove_dir_all(&dir_b),
    );
}
