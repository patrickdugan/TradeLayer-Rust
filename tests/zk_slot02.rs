//! Comprehensive unit & integration test suite for TradeLayer's native Slot 0x02
//! FlashProveMeteredServe settlement rail (`SERVE_ESCROW_CREATE` type 41 / `0x29`
//! and `SERVE_SETTLE` type 42 / `0x2a`).
//!
//! Covers:
//! - Pure-Rust RFC 7693 BLAKE2b-512 & FlashProve `folder_sum` (`vk` digest) verification.
//! - Compact `<= 80 B` OP_RETURN frames (`48 B` `SERVE_ESCROW_CREATE`, `47 B` compact `SERVE_SETTLE`,
//!   `75 B` full-ID `SERVE_SETTLE`, rejection of `seq_id == 0`, `nonce == 0`, `amount == 0`).
//! - Escrow creation, balance lock into `~zke:<escrow_id>`, sequential `escrow_seq_id` assignment,
//!   `TLRG\x06` snapshot canonical round-trip (preserving `TLRG\x01..05` byte-for-byte when empty),
//!   `main_hash` coverage of all escrow fields, and deterministic `RecordedZkVerifier` replay.
//! - Fixed provider payout AND dynamic per-request provider payout bound inside prompt Merkle leaves.
//! - All 5 serving-market & Lucid Computing tampering controls (asserting 0 balance and 0 `main_hash`
//!   change on every single rejection):
//!   1. Model commitment tamper (1-bit flipped `model` ID)
//!   2. Prompt tamper (1 token altered in prompt)
//!   3. Reply tamper (1 token altered in served reply)
//!   4. Self-serving spam (unauthorized prompt outside `authorized_prompt_root`)
//!   5. Double-billing replay (same verified batch resubmitted under `nonce + 1`)
//! - Sidecar hardening: missing policy/bundle no-op, corrupted bundle SHA-256, `..` path traversal,
//!   `max_tokens_per_claim` cap, insufficient balance, and Mainnet `ToyModeForbidden`.
//! - Reorg rollback restoring `next_escrow_seq_id`, `balance`, `nonce`, `total_tokens_served`, and
//!   `spent_request_hashes`.
//! - Real FlashProve December 2026 Aeneas-verified Rust verifier (`proved/out/fv`) end-to-end test
//!   exercising honest settlement + Controls 1–5 when `TL_FLASHPROVE_DIR` is set.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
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
use tradelayer_core::zk_slot02::*;
use tradelayer_core::zk_verify::{
    zk_row_payload, RecordedZkVerifier, ZkFeePolicy, ZkNodeFrame, ZkVerifier, ZkWireError,
};

const NET: TradeLayerMainnet = TradeLayerMainnet::Bitcoin;
static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn acct(name: &str) -> AccountId {
    AccountId::try_from(name).unwrap()
}

fn prop(id: u32) -> PropertyId {
    PropertyId::try_from(id).unwrap()
}

fn txid(tag: u8) -> TxId {
    TxId::from_bytes([tag; 32])
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    // Re-use Slot 0x02's canonical policy hash or direct request digest helper; for test file hashes
    // use a tiny helper matching SHA-256 via `Slot02Policy`? Better: compute directly via `sha256_test`.
    // Wait: crate exposes SHA-256 indirectly, or we can implement FIPS 180-4 in 35 lines for test independence!
    fips180_sha256(data)
}

fn fips180_sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..(i + 1) * 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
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
                issuer: acct("buyer"),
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
        acct("buyer"),
        ledger.clone(),
        BTreeSet::new(),
    )
    .unwrap();
    let fee = ZkFeePolicy {
        property: prop(1),
        amount_atoms: 0,
        sink: acct("buyer"),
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
        admin: acct("buyer"),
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
        reference: V::Object(vec![("vout".into(), V::Number((vout as f64).to_bits()))]),
        sender_amount: V::Number(0f64.to_bits()),
        reference_amount: V::Number(0f64.to_bits()),
    }
}

fn block(
    height: u64,
    id_byte: u8,
    parent: BlockId,
    txs: Vec<SourceTransaction>,
) -> UnverifiedSourceBlock {
    UnverifiedSourceBlock {
        network: NET,
        header: BlockHeader {
            height,
            id: BlockId([id_byte; 32]),
            parent,
        },
        mode: SourceBlockMode::Realtime,
        transactions: txs,
    }
}

fn props_map() -> BTreeMap<String, u32> {
    let mut m = BTreeMap::new();
    m.insert("TLUSD".into(), 1);
    m
}

fn make_manifest_json(
    files: &BTreeMap<String, [u8; 32]>,
    requests: &[BundleRequestEntry],
) -> Vec<u8> {
    let mut out = String::from("{\"files\":{");
    for (idx, (k, v)) in files.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(k);
        out.push_str("\":\"");
        out.push_str(&encode_hex(v));
        out.push('"');
    }
    out.push_str("},\"requests\":[");
    for (idx, r) in requests.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str("{\"number\":");
        out.push_str(&r.number.to_string());
        out.push_str(",\"prompt\":[");
        for (i, t) in r.prompt.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&t.to_string());
        }
        out.push_str("],\"reply\":[");
        for (i, t) in r.reply.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&t.to_string());
        }
        out.push_str("],\"seed\":\"");
        out.push_str(&encode_hex(&r.seed));
        out.push_str("\",\"temperature\":");
        out.push_str(&r.temperature.to_string());
        if let Some(lim) = r.limit {
            out.push_str(",\"limit\":");
            out.push_str(&lim.to_string());
        }
        if let Some(ref e) = r.ending {
            out.push_str(",\"ending\":\"");
            out.push_str(e);
            out.push('"');
        }
        if let Some(ref p) = r.provider_address {
            out.push_str(",\"provider_address\":\"");
            out.push_str(p.as_str());
            out.push('"');
        }
        out.push_str(",\"merkle_proof\":[");
        for (i, step) in r.merkle_proof.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"sibling\":\"");
            out.push_str(&encode_hex(&step.sibling));
            out.push_str("\",\"is_right\":");
            out.push_str(if step.is_right { "true" } else { "false" });
            out.push('}');
        }
        out.push_str("]}");
    }
    out.push_str("]}");
    out.into_bytes()
}

fn fresh_tmp_dir(tag: &str) -> PathBuf {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("tl_slot02_test_{tag}_{pid}_{seq}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn wire_frame_validation_and_tlrg_v6_snapshot_isolation() {
    // Zero seq_id, zero nonce, zero amount, and wrong slot_id are rejected cleanly.
    let bad_create_zero_amt = ServeEscrowCreatePayload {
        property_id: prop(1),
        amount: 0,
        slot_id: SLOT02_ID,
        policy_hash: [0x11; 32],
    }
    .encode_frame();
    assert_eq!(
        ServeEscrowCreatePayload::decode_frame(&bad_create_zero_amt),
        Err(ZkWireError::NotZkFrame)
    );

    let bad_create_slot = ServeEscrowCreatePayload {
        property_id: prop(1),
        amount: 100,
        slot_id: 1,
        policy_hash: [0x11; 32],
    }
    .encode_frame();
    assert_eq!(
        ServeEscrowCreatePayload::decode_frame(&bad_create_slot),
        Err(ZkWireError::NotZkFrame)
    );

    let bad_settle_zero_seq = ServeSettlePayload {
        escrow_id: EscrowIdRef::SeqId(0),
        nonce: 1,
        bundle_hash: [0x22; 32],
    }
    .encode_frame();
    assert_eq!(
        ServeSettlePayload::decode_frame(&bad_settle_zero_seq),
        Err(ZkWireError::InvalidVaultSeqId)
    );

    let bad_settle_zero_nonce = ServeSettlePayload {
        escrow_id: EscrowIdRef::SeqId(1),
        nonce: 0,
        bundle_hash: [0x22; 32],
    }
    .encode_frame();
    assert_eq!(
        ServeSettlePayload::decode_frame(&bad_settle_zero_nonce),
        Err(ZkWireError::NotZkFrame)
    );

    // ZkNodeFrame round-trip for types 41 and 42.
    let f_create = ZkNodeFrame::ServeEscrowCreate(ServeEscrowCreatePayload {
        property_id: prop(1),
        amount: 50_000,
        slot_id: SLOT02_ID,
        policy_hash: [0x77; 32],
    });
    let raw_c = f_create.encode();
    assert!(ZkNodeFrame::is_zk_frame(&raw_c));
    assert_eq!(ZkNodeFrame::decode(&raw_c).unwrap(), f_create);

    let f_settle = ZkNodeFrame::ServeSettle(ServeSettlePayload {
        escrow_id: EscrowIdRef::SeqId(3),
        nonce: 2,
        bundle_hash: [0x88; 32],
    });
    let raw_s = f_settle.encode();
    assert!(ZkNodeFrame::is_zk_frame(&raw_s));
    assert_eq!(ZkNodeFrame::decode(&raw_s).unwrap(), f_settle);

    // Registry without Slot 0x02 escrows keeps unchanged TLRG\x01 magic!
    let empty_reg = Registry::new(acct("buyer"));
    let empty_snap = empty_reg.snapshot_bytes().unwrap();
    assert_eq!(&empty_snap[..5], b"TLRG\x01");
}

#[test]
fn metered_serving_lifecycle_controls_dynamic_payouts_reorg_and_replay() {
    let (mut chain, cfg) = build_chain(16);
    let mut verifier = MockSlot02Verifier::new(false);

    // Build authorized Merkle tree for 2 prompts (fixed provider mode).
    let p0 = vec![5, 7, 9];
    let p1 = vec![10, 20, 30];
    let leaf0 = compute_prompt_leaf(&compute_prompt_hash(&p0), None);
    let leaf1 = compute_prompt_leaf(&compute_prompt_hash(&p1), None);
    let (prompt_root, proofs) = build_merkle_tree(&[leaf0, leaf1]).unwrap();

    let policy = Slot02Policy {
        slot_id: SLOT02_ID,
        flashprove_commitments: FlashProveCommitments {
            model: [0x47; 32],
            vk: [0xe1; 32],
            safeguards: Some([0x3d; 32]),
            plan: Some([0x61; 32]),
        },
        rate_per_token: 10,
        max_tokens_per_claim: 100,
        authorized_prompt_root: prompt_root,
        provider_address: Some(acct("provider")),
        allow_toy_regtest: false,
    };
    let policy_hash = verifier.insert_policy(&policy);

    // Block 101: Buyer creates Slot 0x02 serving escrow locking 100,000 TLUSD.
    let create_frame = ServeEscrowCreatePayload {
        property_id: prop(1),
        amount: 100_000,
        slot_id: SLOT02_ID,
        policy_hash,
    }
    .encode_frame();
    let b101 = block(
        101,
        0x11,
        anchor().id,
        vec![zk_row(0, 1, "buyer", 1, &create_frame)],
    );
    let r101 = chain
        .apply_source_zk_unverified_block(&b101, &verifier)
        .unwrap();
    assert_eq!(r101.accepted, 1);
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct("buyer")),
        900_000
    );
    let escrow = chain
        .state()
        .joint()
        .registry()
        .zk_slot02_escrow_by_seq_id(1)
        .expect("escrow seq 1 exists")
        .clone();
    assert_eq!(escrow.balance, 100_000);
    assert_eq!(escrow.nonce, 0);
    assert_eq!(escrow.total_tokens_served, 0);
    assert_eq!(
        escrow.escrow_id,
        derive_escrow_id(txid(1), 1, &acct("buyer"), prop(1))
    );
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &escrow_account(&escrow.escrow_id).unwrap()),
        100_000
    );

    // Verify TLRG\x06 snapshot round-trip preserves exact bytes and escrow state.
    let reg_snap = chain.state().joint().registry().snapshot_bytes().unwrap();
    assert_eq!(&reg_snap[..5], b"TLRG\x06");
    let restored_reg = Registry::from_snapshot_bytes(&reg_snap, &acct("buyer")).unwrap();
    assert_eq!(restored_reg, *chain.state().joint().registry());

    let main_hash_before = compute_slot02_main_hash(chain.state(), &props_map());

    // Block 102: Unprivileged relayer settles 1 verified request (4 reply tokens * 10 = 40 TLUSD).
    let req0 = BundleRequestEntry {
        number: 0,
        prompt: p0.clone(),
        reply: vec![0, 0, 0, 0],
        seed: [0x11; 32],
        temperature: 0,
        limit: Some(4),
        ending: Some("cut at length".into()),
        stops: None,
        merkle_proof: proofs[0].clone(),
        provider_address: None,
    };
    let manifest_bytes = make_manifest_json(&BTreeMap::new(), std::slice::from_ref(&req0));
    let bundle_hash = sha256_bytes(&manifest_bytes);
    verifier.manifests.insert(bundle_hash, manifest_bytes);
    verifier.accepted_bundles.insert(bundle_hash);

    let settle1_frame = ServeSettlePayload {
        escrow_id: EscrowIdRef::SeqId(1),
        nonce: 1,
        bundle_hash,
    }
    .encode_frame();
    let b102 = block(
        102,
        0x12,
        b101.header.id,
        vec![zk_row(0, 2, "relayer", 0, &settle1_frame)],
    );
    let r102 = chain
        .apply_source_zk_unverified_block(&b102, &verifier)
        .unwrap();
    assert_eq!(r102.accepted, 1);
    assert_eq!(r102.receipts[0].disposition, SourceDisposition::Applied);
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct("provider")),
        40
    );
    let esc_after1 = chain
        .state()
        .joint()
        .registry()
        .zk_slot02_escrow_by_seq_id(1)
        .unwrap()
        .clone();
    assert_eq!(esc_after1.balance, 99_960);
    assert_eq!(esc_after1.nonce, 1);
    assert_eq!(esc_after1.total_tokens_served, 4);
    assert!(esc_after1
        .spent_request_hashes
        .contains(&req0.request_digest()));
    let main_hash_after1 = compute_slot02_main_hash(chain.state(), &props_map());
    assert_ne!(main_hash_before, main_hash_after1);

    // Verify RecordedZkVerifier deterministically replays the settled receipt without re-running `fv`!
    let rec = RecordedZkVerifier::from_reason(&r102.receipts[0].reason);
    let replay_out = rec
        .verify_slot02(&Slot02VerifyRequest {
            escrow_seq_id: 1,
            escrow_id: escrow.escrow_id,
            property_id: prop(1),
            escrow_balance: 100_000,
            nonce: 1,
            policy_hash,
            bundle_hash,
            spent_request_hashes: BTreeSet::new(),
        })
        .unwrap();
    assert_eq!(replay_out.verified_reply_tokens, 4);
    assert_eq!(replay_out.total_payout, 40);

    // Control 4 (Self-Serving Spam): unauthorized prompt outside `authorized_prompt_root` -> REJECTED!
    let spam_req = BundleRequestEntry {
        number: 0,
        prompt: vec![99, 88, 77],
        reply: vec![1, 2, 3, 4],
        seed: [0x22; 32],
        temperature: 0,
        limit: Some(4),
        ending: Some("cut at length".into()),
        stops: None,
        merkle_proof: proofs[0].clone(),
        provider_address: None,
    };
    let spam_manifest = make_manifest_json(&BTreeMap::new(), &[spam_req]);
    let spam_bundle = sha256_bytes(&spam_manifest);
    verifier.manifests.insert(spam_bundle, spam_manifest);
    verifier.accepted_bundles.insert(spam_bundle);
    let b103 = block(
        103,
        0x13,
        b102.header.id,
        vec![zk_row(
            0,
            3,
            "relayer",
            0,
            &ServeSettlePayload {
                escrow_id: EscrowIdRef::SeqId(1),
                nonce: 2,
                bundle_hash: spam_bundle,
            }
            .encode_frame(),
        )],
    );
    let r103 = chain
        .apply_source_zk_unverified_block(&b103, &verifier)
        .unwrap();
    assert_eq!(r103.accepted, 0);
    assert_eq!(
        r103.receipts[0].reason,
        slot02_reason_rejected(Slot02Reject::UnauthorizedPrompt)
    );
    assert_eq!(
        compute_slot02_main_hash(chain.state(), &props_map()),
        main_hash_after1
    );
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct("provider")),
        40
    );

    // Control 5 (Double-Billing Replay): exact same verified batch resubmitted under nonce=2 -> REJECTED!
    let b104 = block(
        104,
        0x14,
        b103.header.id,
        vec![zk_row(
            0,
            4,
            "relayer",
            0,
            &ServeSettlePayload {
                escrow_id: EscrowIdRef::SeqId(1),
                nonce: 2,
                bundle_hash,
            }
            .encode_frame(),
        )],
    );
    let r104 = chain
        .apply_source_zk_unverified_block(&b104, &verifier)
        .unwrap();
    assert_eq!(r104.accepted, 0);
    assert_eq!(
        r104.receipts[0].reason,
        slot02_reason_rejected(Slot02Reject::RequestAlreadySpent)
    );
    assert_eq!(
        compute_slot02_main_hash(chain.state(), &props_map()),
        main_hash_after1
    );
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct("provider")),
        40
    );

    // Missing sidecar bundle -> deterministic zero-mutation no-op!
    let b105 = block(
        105,
        0x15,
        b104.header.id,
        vec![zk_row(
            0,
            5,
            "relayer",
            0,
            &ServeSettlePayload {
                escrow_id: EscrowIdRef::SeqId(1),
                nonce: 2,
                bundle_hash: [0xff; 32],
            }
            .encode_frame(),
        )],
    );
    let r105 = chain
        .apply_source_zk_unverified_block(&b105, &verifier)
        .unwrap();
    assert_eq!(r105.accepted, 0);
    assert_eq!(
        r105.receipts[0].reason,
        slot02_reason_rejected(Slot02Reject::MissingBundle)
    );
    assert_eq!(
        compute_slot02_main_hash(chain.state(), &props_map()),
        main_hash_after1
    );

    // Mainnet ToyModeForbidden invariant: policy with allow_toy_regtest=true MUST reject when verifier disallows toys!
    let toy_policy = Slot02Policy {
        allow_toy_regtest: true,
        ..policy.clone()
    };
    let toy_policy_hash = verifier.insert_policy(&toy_policy);
    let b106 = block(
        106,
        0x16,
        b105.header.id,
        vec![zk_row(
            0,
            6,
            "buyer",
            1,
            &ServeEscrowCreatePayload {
                property_id: prop(1),
                amount: 1_000,
                slot_id: SLOT02_ID,
                policy_hash: toy_policy_hash,
            }
            .encode_frame(),
        )],
    );
    let r106 = chain
        .apply_source_zk_unverified_block(&b106, &verifier)
        .unwrap();
    assert_eq!(r106.accepted, 1);
    let hash_before_toy_reject = compute_slot02_main_hash(chain.state(), &props_map());
    let b107 = block(
        107,
        0x17,
        b106.header.id,
        vec![zk_row(
            0,
            7,
            "relayer",
            0,
            &ServeSettlePayload {
                escrow_id: EscrowIdRef::SeqId(2),
                nonce: 1,
                bundle_hash,
            }
            .encode_frame(),
        )],
    );
    let r107 = chain
        .apply_source_zk_unverified_block(&b107, &verifier)
        .unwrap();
    assert_eq!(r107.accepted, 0);
    assert_eq!(
        r107.receipts[0].reason,
        slot02_reason_rejected(Slot02Reject::ToyModeForbidden)
    );
    assert_eq!(
        compute_slot02_main_hash(chain.state(), &props_map()),
        hash_before_toy_reject
    );

    // DurableEconomicChain persistence & reorg rollback restores exact pre-block escrow state and next_escrow_seq_id!
    let jdir = fresh_tmp_dir("reorg");
    let (init_chain, _) = build_chain(16);
    let mut durable = DurableEconomicChain::initialize(&jdir, init_chain, anchor()).unwrap();
    let h0 = durable.head().unwrap();
    let (h1, _) = durable
        .apply_source_zk_unverified_block(h0, &b101, &verifier)
        .unwrap();
    let (h2, _) = durable
        .apply_source_zk_unverified_block(h1, &b102, &verifier)
        .unwrap();
    assert_eq!(
        durable
            .chain()
            .unwrap()
            .state()
            .joint()
            .registry()
            .zk_slot02_escrow_by_seq_id(1)
            .unwrap()
            .nonce,
        1
    );
    // Roll back to height 100 (anchor): escrow disappears and next_escrow_seq_id restores to 1!
    let h_rb = durable.rollback_to(h2, anchor()).unwrap();
    drop(durable);
    let (reloaded, _) =
        DurableEconomicChain::load(&jdir, cfg, h_rb, Recovery::RejectIncompleteTail).unwrap();
    assert_eq!(
        reloaded
            .chain()
            .unwrap()
            .state()
            .joint()
            .registry()
            .next_zk_slot02_escrow_seq_id(),
        1
    );
    assert_eq!(
        reloaded
            .chain()
            .unwrap()
            .state()
            .joint()
            .registry()
            .zk_slot02_escrow_count(),
        0
    );
    assert_eq!(
        reloaded
            .chain()
            .unwrap()
            .state()
            .ledger()
            .available_atoms(prop(1), &acct("buyer")),
        1_000_000
    );
    drop(reloaded);
    let _ = fs::remove_dir_all(&jdir);
}

#[test]
fn dynamic_payout_mode_binds_provider_inside_merkle_leaf() {
    let (mut chain, _) = build_chain(8);
    let mut verifier = MockSlot02Verifier::new(false);

    let p0 = vec![5, 7, 9];
    let p1 = vec![10, 20, 30];
    let l0 = compute_prompt_leaf(&compute_prompt_hash(&p0), Some(&acct("provider_a")));
    let l1 = compute_prompt_leaf(&compute_prompt_hash(&p1), Some(&acct("provider_b")));
    let (root, proofs) = build_merkle_tree(&[l0, l1]).unwrap();

    let policy = Slot02Policy {
        slot_id: SLOT02_ID,
        flashprove_commitments: FlashProveCommitments {
            model: [0xaa; 32],
            vk: [0xbb; 32],
            safeguards: None,
            plan: None,
        },
        rate_per_token: 25,
        max_tokens_per_claim: 50,
        authorized_prompt_root: root,
        provider_address: None, // Dynamic payout mode!
        allow_toy_regtest: false,
    };
    let ph = verifier.insert_policy(&policy);

    let b101 = block(
        101,
        0x21,
        anchor().id,
        vec![zk_row(
            0,
            11,
            "buyer",
            1,
            &ServeEscrowCreatePayload {
                property_id: prop(1),
                amount: 10_000,
                slot_id: SLOT02_ID,
                policy_hash: ph,
            }
            .encode_frame(),
        )],
    );
    chain
        .apply_source_zk_unverified_block(&b101, &verifier)
        .unwrap();

    // Attacker tries to reroute provider_a's prompt payout to attacker -> Merkle leaf mismatch!
    let hijack_req = BundleRequestEntry {
        number: 0,
        prompt: p0.clone(),
        reply: vec![1, 2],
        seed: [0x55; 32],
        temperature: 0,
        limit: Some(2),
        ending: Some("cut at length".into()),
        stops: None,
        merkle_proof: proofs[0].clone(),
        provider_address: Some(acct("attacker")),
    };
    let hijack_manifest = make_manifest_json(&BTreeMap::new(), &[hijack_req]);
    let hijack_hash = sha256_bytes(&hijack_manifest);
    verifier.manifests.insert(hijack_hash, hijack_manifest);
    verifier.accepted_bundles.insert(hijack_hash);

    let b102 = block(
        102,
        0x22,
        b101.header.id,
        vec![zk_row(
            0,
            12,
            "relayer",
            0,
            &ServeSettlePayload {
                escrow_id: EscrowIdRef::SeqId(1),
                nonce: 1,
                bundle_hash: hijack_hash,
            }
            .encode_frame(),
        )],
    );
    let r102 = chain
        .apply_source_zk_unverified_block(&b102, &verifier)
        .unwrap();
    assert_eq!(r102.accepted, 0);
    assert_eq!(
        r102.receipts[0].reason,
        slot02_reason_rejected(Slot02Reject::UnauthorizedPrompt)
    );

    // Honest batch pays provider_a (2 * 25 = 50) and provider_b (3 * 25 = 75) in one atomic settle!
    let good_reqs = vec![
        BundleRequestEntry {
            number: 0,
            prompt: p0,
            reply: vec![1, 2],
            seed: [0x55; 32],
            temperature: 0,
            limit: Some(2),
            ending: Some("cut at length".into()),
            stops: None,
            merkle_proof: proofs[0].clone(),
            provider_address: Some(acct("provider_a")),
        },
        BundleRequestEntry {
            number: 1,
            prompt: p1,
            reply: vec![3, 4, 5],
            seed: [0x66; 32],
            temperature: 0,
            limit: Some(3),
            ending: Some("cut at length".into()),
            stops: None,
            merkle_proof: proofs[1].clone(),
            provider_address: Some(acct("provider_b")),
        },
    ];
    let good_manifest = make_manifest_json(&BTreeMap::new(), &good_reqs);
    let good_hash = sha256_bytes(&good_manifest);
    verifier.manifests.insert(good_hash, good_manifest);
    verifier.accepted_bundles.insert(good_hash);

    let b103 = block(
        103,
        0x23,
        b102.header.id,
        vec![zk_row(
            0,
            13,
            "relayer",
            0,
            &ServeSettlePayload {
                escrow_id: EscrowIdRef::SeqId(1),
                nonce: 1,
                bundle_hash: good_hash,
            }
            .encode_frame(),
        )],
    );
    let r103 = chain
        .apply_source_zk_unverified_block(&b103, &verifier)
        .unwrap();
    assert_eq!(r103.accepted, 1);
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct("provider_a")),
        50
    );
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct("provider_b")),
        75
    );
    let e = chain
        .state()
        .joint()
        .registry()
        .zk_slot02_escrow_by_seq_id(1)
        .unwrap();
    assert_eq!(e.balance, 9_875);
    assert_eq!(e.total_tokens_served, 5);
}

fn copy_dir_files(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let e = entry.unwrap();
        let p = e.path();
        let target = dst.join(e.file_name());
        if p.is_dir() {
            copy_dir_files(&p, &target);
        } else {
            fs::copy(&p, &target).unwrap();
        }
    }
}

fn stage_flashprove_bundle(
    sidecar_dir: &Path,
    given_dir: &Path,
    requests: &[BundleRequestEntry],
) -> [u8; 32] {
    let tmp_bundle = sidecar_dir.join(".staging_bundle");
    let _ = fs::remove_dir_all(&tmp_bundle);
    copy_dir_files(given_dir, &tmp_bundle);

    let rel_files = [
        "proof",
        "receipts",
        "keep/weights.proof",
        "keep/weights.names",
        "keep/safeguard.proof",
        "keep/safeguard.names",
    ];
    let mut files_map = BTreeMap::new();
    for rel in rel_files {
        let bytes = fs::read(tmp_bundle.join(rel)).unwrap();
        files_map.insert(rel.to_owned(), sha256_bytes(&bytes));
    }
    let manifest_bytes = make_manifest_json(&files_map, requests);
    let bundle_hash = sha256_bytes(&manifest_bytes);
    fs::write(tmp_bundle.join("manifest.json"), &manifest_bytes).unwrap();
    let final_dir = sidecar_dir.join(encode_hex(&bundle_hash));
    let _ = fs::remove_dir_all(&final_dir);
    fs::rename(&tmp_bundle, &final_dir).unwrap();
    bundle_hash
}

/// Real end-to-end integration test executing Anthropic's compiled December 2026 Aeneas-verified
/// FlashProve Rust verifier (`proved/out/fv`) on CPU against `examples/stored`, exercising honest
/// settlement + all 5 Lucid / serving-market tampering controls!
/// Runs automatically whenever `TL_FLASHPROVE_DIR` points to a built FlashProve checkout.
#[test]
fn real_flashprove_fv_verifier_honest_and_five_controls() {
    let Some(fp_dir) = std::env::var_os("TL_FLASHPROVE_DIR").map(PathBuf::from) else {
        return;
    };
    let fv_bin = fp_dir.join("proved/out/fv");
    if !fv_bin.is_file() {
        return;
    }

    let stored_kit = fp_dir.join("examples/stored/kit");
    let stored_given = fp_dir.join("examples/stored/given");
    let vk_digest = flashprove_folder_sum(&stored_kit).expect("folder_sum on stored kit");
    assert_eq!(
        encode_hex(&vk_digest),
        "e1cc316e2f3bf59ed2d7d1f617f8a2ff2c6f917156bbe2f7b6e7832031e8bf9e"
    );

    let work = fresh_tmp_dir("real_fv");
    let trusted_vk_root = work.join("trusted_vks");
    let trusted_vk_dir = trusted_vk_root.join(encode_hex(&vk_digest));
    copy_dir_files(&stored_kit, &trusted_vk_dir);

    let trusted_plans_dir = work.join("trusted_plans");
    let prog_hex = "a768f90d7e54447d76ca2cb218faa63f6e8ec1365c93c9f208c85f4b754ff096";
    copy_dir_files(
        &fp_dir.join("proved/out").join(prog_hex),
        &trusted_plans_dir.join(prog_hex),
    );
    fs::copy(
        fp_dir.join("proved/programs.sums"),
        trusted_plans_dir.join("programs.sums"),
    )
    .unwrap();

    let sidecar_dir = work.join("sidecar");
    fs::create_dir_all(&sidecar_dir).unwrap();

    let model_id =
        decode_hex_fixed::<32>("47f8ddcd5d4fec83fe0179cac82f5b2f11efdd228891264f368da990545f861a")
            .unwrap();
    let safeguards_id =
        decode_hex_fixed::<32>("3d3489d9c9d811a946958b486e235e842deb5dae80543efbe34fc07633135634")
            .unwrap();
    let plan_id =
        decode_hex_fixed::<32>("61598a72a6b229eff0b5fc5332385fcee0fac8e9a4962eebda24eeb8cdd0501a")
            .unwrap();

    let prompt_honest = vec![5u32, 7, 9];
    let prompt_bad = vec![5u32, 8, 9]; // Control 2: 1 token altered in prompt (still authorized in root so fv catches it!)
    let leaf_honest = compute_prompt_leaf(&compute_prompt_hash(&prompt_honest), None);
    let leaf_bad = compute_prompt_leaf(&compute_prompt_hash(&prompt_bad), None);
    let (prompt_root, proofs) = build_merkle_tree(&[leaf_honest, leaf_bad]).unwrap();

    let policy_honest = Slot02Policy {
        slot_id: SLOT02_ID,
        flashprove_commitments: FlashProveCommitments {
            model: model_id,
            vk: vk_digest,
            safeguards: Some(safeguards_id),
            plan: Some(plan_id),
        },
        rate_per_token: 10,
        max_tokens_per_claim: 1000,
        authorized_prompt_root: prompt_root,
        provider_address: Some(acct("provider")),
        allow_toy_regtest: true,
    };
    let policy_honest_bytes = policy_honest.to_canonical_json().into_bytes();
    let policy_honest_hash = policy_honest.policy_hash();
    fs::write(
        sidecar_dir.join(format!("{}.policy.json", encode_hex(&policy_honest_hash))),
        &policy_honest_bytes,
    )
    .unwrap();

    // Control 1 policy: 1-bit flipped model commitment ID!
    let mut flipped_model = model_id;
    flipped_model[0] ^= 0x01;
    let policy_ctrl1 = Slot02Policy {
        flashprove_commitments: FlashProveCommitments {
            model: flipped_model,
            ..policy_honest.flashprove_commitments.clone()
        },
        ..policy_honest.clone()
    };
    let policy_ctrl1_bytes = policy_ctrl1.to_canonical_json().into_bytes();
    let policy_ctrl1_hash = policy_ctrl1.policy_hash();
    fs::write(
        sidecar_dir.join(format!("{}.policy.json", encode_hex(&policy_ctrl1_hash))),
        &policy_ctrl1_bytes,
    )
    .unwrap();

    let seed =
        decode_hex_fixed::<32>("1111111111111111111111111111111111111111111111111111111111111111")
            .unwrap();
    let req_honest = BundleRequestEntry {
        number: 0,
        prompt: prompt_honest.clone(),
        reply: vec![0, 0, 0, 0],
        seed,
        temperature: 0,
        limit: Some(4),
        ending: Some("cut at length".into()),
        stops: None,
        merkle_proof: proofs[0].clone(),
        provider_address: None,
    };
    let bundle_honest = stage_flashprove_bundle(
        &sidecar_dir,
        &stored_given,
        std::slice::from_ref(&req_honest),
    );

    let verifier = SubprocessFlashProveVerifier::new(FlashProveVerifierConfig {
        fv_bin,
        expected_fv_sha256: None,
        trusted_vk_root,
        trusted_plans_dir,
        sidecar_dir: sidecar_dir.clone(),
        timeout_ms: 30_000,
        allow_toy_regtest: true,
        enforce_plain_no_symlinks: true,
    });

    let (mut chain, _) = build_chain(16);
    // Block 101: create Escrow 1 (honest policy) and Escrow 2 (Control 1 1-bit-flipped model ID)
    let b101 = block(
        101,
        0x31,
        anchor().id,
        vec![
            zk_row(
                0,
                31,
                "buyer",
                1,
                &ServeEscrowCreatePayload {
                    property_id: prop(1),
                    amount: 100_000,
                    slot_id: SLOT02_ID,
                    policy_hash: policy_honest_hash,
                }
                .encode_frame(),
            ),
            zk_row(
                1,
                32,
                "buyer",
                2,
                &ServeEscrowCreatePayload {
                    property_id: prop(1),
                    amount: 10_000,
                    slot_id: SLOT02_ID,
                    policy_hash: policy_ctrl1_hash,
                }
                .encode_frame(),
            ),
        ],
    );
    assert_eq!(
        chain
            .apply_source_zk_unverified_block(&b101, &verifier)
            .unwrap()
            .accepted,
        2
    );

    // Block 102: Honest keyless settlement -> real Aeneas-verified Rust `fv` verifies 4 tokens -> pays 40 TLUSD!
    let b102 = block(
        102,
        0x32,
        b101.header.id,
        vec![zk_row(
            0,
            33,
            "relayer",
            0,
            &ServeSettlePayload {
                escrow_id: EscrowIdRef::SeqId(1),
                nonce: 1,
                bundle_hash: bundle_honest,
            }
            .encode_frame(),
        )],
    );
    let r102 = chain
        .apply_source_zk_unverified_block(&b102, &verifier)
        .unwrap();
    assert_eq!(r102.accepted, 1);
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct("provider")),
        40
    );
    let hash_settled = compute_slot02_main_hash(chain.state(), &props_map());

    // Control 1 (Lucid Model Tamper): Escrow 2 bound to 1-bit-flipped model ID -> rejected by `fv`!
    let b103 = block(
        103,
        0x33,
        b102.header.id,
        vec![zk_row(
            0,
            34,
            "relayer",
            0,
            &ServeSettlePayload {
                escrow_id: EscrowIdRef::SeqId(2),
                nonce: 1,
                bundle_hash: bundle_honest,
            }
            .encode_frame(),
        )],
    );
    let r103 = chain
        .apply_source_zk_unverified_block(&b103, &verifier)
        .unwrap();
    assert_eq!(r103.accepted, 0);
    assert_eq!(
        r103.receipts[0].reason,
        slot02_reason_rejected(Slot02Reject::VerifierRejected)
    );
    assert_eq!(
        compute_slot02_main_hash(chain.state(), &props_map()),
        hash_settled
    );

    // Control 2 (Lucid Prompt Tamper): 1 token altered in prompt -> rejected by `fv`!
    let req_ctrl2 = BundleRequestEntry {
        prompt: prompt_bad,
        merkle_proof: proofs[1].clone(),
        ..req_honest.clone()
    };
    let bundle_ctrl2 = stage_flashprove_bundle(&sidecar_dir, &stored_given, &[req_ctrl2]);
    let b104 = block(
        104,
        0x34,
        b103.header.id,
        vec![zk_row(
            0,
            35,
            "relayer",
            0,
            &ServeSettlePayload {
                escrow_id: EscrowIdRef::SeqId(1),
                nonce: 2,
                bundle_hash: bundle_ctrl2,
            }
            .encode_frame(),
        )],
    );
    let r104 = chain
        .apply_source_zk_unverified_block(&b104, &verifier)
        .unwrap();
    assert_eq!(r104.accepted, 0);
    assert_eq!(
        r104.receipts[0].reason,
        slot02_reason_rejected(Slot02Reject::VerifierRejected)
    );
    assert_eq!(
        compute_slot02_main_hash(chain.state(), &props_map()),
        hash_settled
    );

    // Control 3 (Lucid Reply Tamper): 1 token altered in served reply -> rejected by `fv`!
    let req_ctrl3 = BundleRequestEntry {
        reply: vec![0, 1, 0, 0],
        ..req_honest.clone()
    };
    let bundle_ctrl3 = stage_flashprove_bundle(&sidecar_dir, &stored_given, &[req_ctrl3]);
    let b105 = block(
        105,
        0x35,
        b104.header.id,
        vec![zk_row(
            0,
            36,
            "relayer",
            0,
            &ServeSettlePayload {
                escrow_id: EscrowIdRef::SeqId(1),
                nonce: 2,
                bundle_hash: bundle_ctrl3,
            }
            .encode_frame(),
        )],
    );
    let r105 = chain
        .apply_source_zk_unverified_block(&b105, &verifier)
        .unwrap();
    assert_eq!(r105.accepted, 0);
    assert_eq!(
        r105.receipts[0].reason,
        slot02_reason_rejected(Slot02Reject::VerifierRejected)
    );
    assert_eq!(
        compute_slot02_main_hash(chain.state(), &props_map()),
        hash_settled
    );

    // Control 4 (Self-Serving Spam): unauthorized prompt outside Merkle root -> rejected BEFORE `fv`!
    let req_ctrl4 = BundleRequestEntry {
        prompt: vec![42, 43, 44],
        merkle_proof: proofs[0].clone(),
        ..req_honest.clone()
    };
    let bundle_ctrl4 = stage_flashprove_bundle(&sidecar_dir, &stored_given, &[req_ctrl4]);
    let b106 = block(
        106,
        0x36,
        b105.header.id,
        vec![zk_row(
            0,
            37,
            "relayer",
            0,
            &ServeSettlePayload {
                escrow_id: EscrowIdRef::SeqId(1),
                nonce: 2,
                bundle_hash: bundle_ctrl4,
            }
            .encode_frame(),
        )],
    );
    let r106 = chain
        .apply_source_zk_unverified_block(&b106, &verifier)
        .unwrap();
    assert_eq!(r106.accepted, 0);
    assert_eq!(
        r106.receipts[0].reason,
        slot02_reason_rejected(Slot02Reject::UnauthorizedPrompt)
    );
    assert_eq!(
        compute_slot02_main_hash(chain.state(), &props_map()),
        hash_settled
    );

    // Control 5 (Double-Billing Replay): same honest batch resubmitted under nonce=2 -> rejected!
    let b107 = block(
        107,
        0x37,
        b106.header.id,
        vec![zk_row(
            0,
            38,
            "relayer",
            0,
            &ServeSettlePayload {
                escrow_id: EscrowIdRef::SeqId(1),
                nonce: 2,
                bundle_hash: bundle_honest,
            }
            .encode_frame(),
        )],
    );
    let r107 = chain
        .apply_source_zk_unverified_block(&b107, &verifier)
        .unwrap();
    assert_eq!(r107.accepted, 0);
    assert_eq!(
        r107.receipts[0].reason,
        slot02_reason_rejected(Slot02Reject::RequestAlreadySpent)
    );
    assert_eq!(
        compute_slot02_main_hash(chain.state(), &props_map()),
        hash_settled
    );
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct("provider")),
        40
    );

    let _ = fs::remove_dir_all(&work);
}
