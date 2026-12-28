//! End-to-end integration tests for TradeLayer Slot 0x04 (`tl-btc-pay-v1`):
//! Bonded Pure-BTC Payment Clearing with Spartan-over-WHIR (Keccak + Johnson 128-bit)
//! Zero-Knowledge Proofs of Bitcoin Payment.
//!
//! Covers:
//! - All 5 compact wire frames (`0x2b..=0x2f`, all `<= 71 B` <= Bitcoin Core 80 B OP_RETURN limit)
//!   and preservation of Slots 0x01, 0x02, and 0x03.
//! - Cooperative happy path (`BTC_PAY_COOP_RELEASE`): buyer receives `sale_amount`, seller reclaims
//!   100% of `bond_amount` with zero ZK overhead; seller early cancel while `Locked` rejected.
//! - Unilateral trustless ZK clear (`BTC_PAY_ZK_CLEAR`): broadcast by an unprivileged relayer,
//!   releases `sale_amount` to buyer, enforces Seller Bond slash (`100%`, `50%`, and `0%` within
//!   grace), records globally unique `payment_nullifier`, and supports distinct `bond_property_id`.
//! - All 10 adversarial negative controls (missing bundle, wrong network, wrong buyer, pre-order
//!   BTC payment, insufficient confirmations, forged unanchored block hash, Slot 0x01 `TLW1` and
//!   Slot 0x03 `TLWI` substitution, tampered proof, double-claim same BTC payment nullifier across
//!   orders, and post-expiry clear) asserting 0 payout and 0 `main_hash` drift.
//! - Durable `TLRG\x07` snapshot round-trip, independent multi-node replay, rollback + forward
//!   re-sync identity.
//! - Real `tl-btc-pay` CPU Spartan-over-WHIR prove + verify end-to-end test in BOTH `Standard`
//!   and `ZeroKnowledge` modes when `TL_BTC_PAY_BIN` is set!

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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
use tradelayer_core::zk_slot01::encode_hex;
use tradelayer_core::zk_slot04::{
    btc_order_account, compute_btc_payment_nullifier, compute_slot04_main_hash,
    derive_btc_order_id, slot04_reason_rejected, slot04_sha256 as sha256, BtcOrderStatus,
    BtcPayAcceptPayload, BtcPayCancelOrExpirePayload, BtcPayCoopReleasePayload,
    BtcPayCreatePayload, BtcPayVerifierConfig, BtcPayZkClearPayload, MockSlot04Verifier,
    OrderIdRef, Slot04BundleManifest, Slot04Policy, Slot04Reject, SubprocessBtcPayVerifier,
    BTC_PAY_CREATE_FRAME_LEN, BTC_PAY_ZK_CLEAR_COMPACT_FRAME_LEN, DEFAULT_SLOT04_VERIFY_TIMEOUT_MS,
    SLOT04_BUNDLE_SCHEMA, SLOT04_ID, SLOT04_POLICY_VERSION, SLOT04_PROOF_MAGIC,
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

fn bootstrap_ledger_multi(seller: &str) -> Ledger {
    let mut ledger = Ledger::new();
    ledger
        .apply(
            txid(200),
            Operation::CreateProperty {
                id: prop(1),
                issuer: acct(seller),
                kind: PropertyKind::Fixed,
                initial_atoms: 1_000_000,
            },
        )
        .unwrap();
    ledger
        .apply(
            txid(201),
            Operation::CreateProperty {
                id: prop(2),
                issuer: acct(seller),
                kind: PropertyKind::Fixed,
                initial_atoms: 500_000,
            },
        )
        .unwrap();
    ledger
}

fn build_chain(rollback_limit: usize, seller: &str) -> (EconomicChain, EconomicChainConfig) {
    let ledger = bootstrap_ledger_multi(seller);
    let joint = JointProtocolState::from_bootstrap_unverified(
        NET,
        acct(seller),
        ledger.clone(),
        BTreeSet::new(),
    )
    .unwrap();
    let fee = ZkFeePolicy {
        property: prop(1),
        amount_atoms: 0,
        sink: acct(seller),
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
        admin: acct(seller),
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
    BTreeMap::from([("TLUSD".to_owned(), 1u32), ("TLBOND".to_owned(), 2u32)])
}

fn fresh_tmp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "tl_slot04_test_{}_{}_{}",
        tag,
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).expect("create tmp dir");
    p
}

fn sample_policy(
    network_id: [u8; 4],
    required_sats: u64,
    min_confirmations: u32,
    coop_grace_blocks: u64,
    bond_slash_bps: u16,
    buyer_address: Option<AccountId>,
    whir_mode: &str,
) -> (Slot04Policy, Vec<u8>, [u8; 32]) {
    let mut spk = vec![0x00, 0x14];
    spk.extend_from_slice(&[0xab; 20]);
    let policy = Slot04Policy {
        policy_version: SLOT04_POLICY_VERSION.to_owned(),
        slot_id: SLOT04_ID,
        network_id,
        seller_script_sha256: sha256(&spk),
        seller_script_pubkey: spk,
        required_sats,
        min_confirmations,
        max_tx_sha_blocks: 3,
        max_merkle_depth: 8,
        whir_mode: whir_mode.to_owned(),
        whir_pow_bits: 12,
        whir_starting_rate: 4,
        coop_grace_blocks,
        bond_slash_bps,
        buyer_address,
    };
    let raw = policy.to_canonical_json().into_bytes();
    let hash = sha256(&raw);
    (policy, raw, hash)
}

#[test]
fn slot04_wire_frames_fit_op_return_and_decode_strictly() {
    let create = BtcPayCreatePayload {
        sale_property_id: prop(1),
        sale_amount: 10_000,
        bond_property_id: prop(2),
        bond_amount: 2_000,
        expiry_height: 250,
        slot_id: SLOT04_ID,
        policy_hash: [0x44; 32],
    };
    let raw_create = create.encode_frame();
    assert_eq!(raw_create.len(), BTC_PAY_CREATE_FRAME_LEN);
    assert!(raw_create.len() <= 80);
    assert_eq!(
        ZkNodeFrame::decode(&raw_create).unwrap(),
        ZkNodeFrame::BtcPayCreate(create)
    );

    let accept = BtcPayAcceptPayload {
        order_id: OrderIdRef::SeqId(1),
    };
    assert_eq!(accept.encode_frame().len(), 7);
    assert_eq!(
        ZkNodeFrame::decode(&accept.encode_frame()).unwrap(),
        ZkNodeFrame::BtcPayAccept(accept)
    );

    let coop = BtcPayCoopReleasePayload {
        order_id: OrderIdRef::Full([0x55; 32]),
    };
    assert_eq!(coop.encode_frame().len(), 35);
    assert_eq!(
        ZkNodeFrame::decode(&coop.encode_frame()).unwrap(),
        ZkNodeFrame::BtcPayCoopRelease(coop)
    );

    let clear = BtcPayZkClearPayload {
        order_id: OrderIdRef::SeqId(42),
        payment_nullifier: [0x66; 32],
        bundle_hash: [0x77; 32],
    };
    let raw_clear = clear.encode_frame();
    assert_eq!(raw_clear.len(), BTC_PAY_ZK_CLEAR_COMPACT_FRAME_LEN);
    assert!(raw_clear.len() <= 80);
    assert_eq!(
        ZkNodeFrame::decode(&raw_clear).unwrap(),
        ZkNodeFrame::BtcPayZkClear(clear)
    );

    let cancel = BtcPayCancelOrExpirePayload {
        order_id: OrderIdRef::SeqId(3),
    };
    assert_eq!(cancel.encode_frame().len(), 7);
    assert_eq!(
        ZkNodeFrame::decode(&cancel.encode_frame()).unwrap(),
        ZkNodeFrame::BtcPayCancelOrExpire(cancel)
    );

    // seq_id = 0 MUST be rejected!
    let mut bad_seq = accept.encode_frame();
    bad_seq[3..7].copy_from_slice(&0u32.to_be_bytes());
    assert_eq!(
        ZkNodeFrame::decode(&bad_seq),
        Err(ZkWireError::InvalidVaultSeqId)
    );

    // Trailing byte MUST be rejected!
    let mut trailing = raw_clear.clone();
    trailing.push(0x00);
    assert_eq!(
        ZkNodeFrame::decode(&trailing),
        Err(ZkWireError::TrailingBytes)
    );
}

#[test]
fn slot04_cooperative_happy_path_open_cancel_and_locked_cancel_blocked() {
    let seller = "bcrt1qseller00000000000000000000000000001";
    let buyer = "bcrt1qbuyer000000000000000000000000000001";
    let attacker = "bcrt1qattacker000000000000000000000000001";

    let (mut chain, _) = build_chain(16, seller);
    let verifier = MockSlot04Verifier::new(*b"REGT");
    let (_, _, pol_hash) = sample_policy(*b"REGT", 50_000, 1, 2, 10_000, None, "Standard");

    // Block 101: Seller creates Order #1 (5,000 sale + 1,000 bond) and Order #2 (3,000 + 500).
    let create1 = BtcPayCreatePayload {
        sale_property_id: prop(1),
        sale_amount: 5_000,
        bond_property_id: prop(1),
        bond_amount: 1_000,
        expiry_height: 120,
        slot_id: SLOT04_ID,
        policy_hash: pol_hash,
    };
    let create2 = BtcPayCreatePayload {
        sale_property_id: prop(1),
        sale_amount: 3_000,
        bond_property_id: prop(1),
        bond_amount: 500,
        expiry_height: 120,
        slot_id: SLOT04_ID,
        policy_hash: pol_hash,
    };
    let b1 = block(
        101,
        1,
        anchor().id,
        vec![
            zk_row(1, 10, seller, 0, &create1.encode_frame()),
            zk_row(2, 11, seller, 0, &create2.encode_frame()),
        ],
    );
    let r1 = chain
        .apply_source_zk_unverified_block(&b1, &verifier)
        .unwrap();
    assert_eq!(r1.accepted, 2);
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(seller)),
        1_000_000 - 6_000 - 3_500
    );

    // Block 102: Seller cancels Order #2 while Open -> succeeds, full refund!
    // Buyer locks Order #1 via BTC_PAY_ACCEPT -> Open -> Locked.
    let cancel2 = BtcPayCancelOrExpirePayload {
        order_id: OrderIdRef::SeqId(2),
    };
    let accept1 = BtcPayAcceptPayload {
        order_id: OrderIdRef::SeqId(1),
    };
    let b2 = block(
        102,
        2,
        b1.header.id,
        vec![
            zk_row(1, 12, seller, 0, &cancel2.encode_frame()),
            zk_row(2, 13, buyer, 0, &accept1.encode_frame()),
        ],
    );
    let r2 = chain
        .apply_source_zk_unverified_block(&b2, &verifier)
        .unwrap();
    assert_eq!(r2.accepted, 2);
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(seller)),
        1_000_000 - 6_000
    );
    let o2 = chain
        .state()
        .joint()
        .registry()
        .zk_slot04_order_by_seq_id(2)
        .unwrap();
    assert_eq!(o2.status, BtcOrderStatus::Canceled);

    // Block 103: Seller tries ILLEGAL early cancel on Locked Order #1 (height 103 <= expiry 120),
    // AND attacker tries unauthorized coop_release -> BOTH REJECTED, 0 balance/main_hash drift!
    let hash_before = compute_slot04_main_hash(chain.state(), &props_map());
    let cancel1 = BtcPayCancelOrExpirePayload {
        order_id: OrderIdRef::SeqId(1),
    };
    let coop1 = BtcPayCoopReleasePayload {
        order_id: OrderIdRef::SeqId(1),
    };
    let b3 = block(
        103,
        3,
        b2.header.id,
        vec![
            zk_row(1, 14, seller, 0, &cancel1.encode_frame()),
            zk_row(2, 15, attacker, 0, &coop1.encode_frame()),
        ],
    );
    let r3 = chain
        .apply_source_zk_unverified_block(&b3, &verifier)
        .unwrap();
    assert_eq!(r3.accepted, 0);
    assert_eq!(r3.rejected, 2);
    assert_eq!(
        compute_slot04_main_hash(chain.state(), &props_map()),
        hash_before
    );

    // Block 104: Seller sees Buyer's pure BTC payment and calls BTC_PAY_COOP_RELEASE ->
    // Buyer receives 5,000 sale_amount, Seller reclaims 100% of 1,000 bond_amount!
    let b4 = block(
        104,
        4,
        b3.header.id,
        vec![zk_row(1, 16, seller, 0, &coop1.encode_frame())],
    );
    let r4 = chain
        .apply_source_zk_unverified_block(&b4, &verifier)
        .unwrap();
    assert_eq!(r4.accepted, 1);
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(buyer)),
        5_000
    );
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(seller)),
        1_000_000 - 5_000
    );
    let o1 = chain
        .state()
        .joint()
        .registry()
        .zk_slot04_order_by_seq_id(1)
        .unwrap();
    assert_eq!(o1.status, BtcOrderStatus::SettledCooperative);
    assert_eq!(o1.bond_slashed_atoms, 0);
    let acc1 = btc_order_account(&o1.order_id).unwrap();
    assert_eq!(chain.state().ledger().available_atoms(prop(1), &acc1), 0);
}

#[test]
fn slot04_unilateral_zk_clear_bond_slash_ten_controls_and_distinct_bond_asset() {
    let seller = "bcrt1qseller00000000000000000000000000001";
    let buyer = "bcrt1qbuyer000000000000000000000000000001";
    let relayer = "bcrt1qrelayer0000000000000000000000000001";
    let wrong_buyer = "bcrt1qwrong000000000000000000000000000001";

    let (mut chain, _) = build_chain(32, seller);
    let mut verifier = MockSlot04Verifier::new(*b"REGT");

    // Policy 1: 100% bond slash after 2-block coop grace, min_confirmations = 2.
    let (pol1, pol1_bytes, pol1_hash) =
        sample_policy(*b"REGT", 50_000, 2, 2, 10_000, None, "Standard");
    verifier.insert_policy_bytes(pol1_hash, pol1_bytes);

    // Block 101: Seller creates Order #1 (10,000 Prop 1 sale + 2,000 Prop 2 bond! Distinct bond asset!).
    let create1 = BtcPayCreatePayload {
        sale_property_id: prop(1),
        sale_amount: 10_000,
        bond_property_id: prop(2),
        bond_amount: 2_000,
        expiry_height: 120,
        slot_id: SLOT04_ID,
        policy_hash: pol1_hash,
    };
    let order1_id = derive_btc_order_id(txid(20), 0, &acct(seller), prop(1), prop(2));
    let b1 = block(
        101,
        1,
        anchor().id,
        vec![zk_row(1, 20, seller, 0, &create1.encode_frame())],
    );
    assert_eq!(
        chain
            .apply_source_zk_unverified_block(&b1, &verifier)
            .unwrap()
            .accepted,
        1
    );
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(seller)),
        1_000_000 - 10_000
    );
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(2), &acct(seller)),
        500_000 - 2_000
    );

    // Block 102: Buyer accepts Order #1.
    let accept1 = BtcPayAcceptPayload {
        order_id: OrderIdRef::SeqId(1),
    };
    let b2 = block(
        102,
        2,
        b1.header.id,
        vec![zk_row(1, 21, buyer, 0, &accept1.encode_frame())],
    );
    assert_eq!(
        chain
            .apply_source_zk_unverified_block(&b2, &verifier)
            .unwrap()
            .accepted,
        1
    );

    // Anchor canonical BTC payment block at height 103.
    let pay_block_hash = [0x99u8; 32];
    verifier.insert_canonical_block(103, pay_block_hash);
    verifier.insert_canonical_block(95, [0x95u8; 32]);
    let null1 = compute_btc_payment_nullifier(&[0x77u8; 32], 0);

    let mut valid_proof = SLOT04_PROOF_MAGIC.to_vec();
    valid_proof.extend_from_slice(b"mock-valid-spartan-whir-proof");
    let valid_proof_sha = sha256(&valid_proof);

    let make_manifest = |net: [u8; 4],
                         b_addr: &str,
                         bh_height: u64,
                         bh: [u8; 32],
                         null: [u8; 32],
                         pf: &[u8]|
     -> ([u8; 32], Vec<u8>) {
        let m = Slot04BundleManifest {
            schema: SLOT04_BUNDLE_SCHEMA.to_owned(),
            policy_hash: pol1_hash,
            network_id: net,
            order_id: order1_id,
            buyer_address: acct(b_addr),
            block_height: bh_height,
            block_hash: bh,
            payment_nullifier: null,
            tx_sha_blocks: 2,
            merkle_depth: 1,
            proof_file: "payment.proof".to_owned(),
            proof_sha256: sha256(pf),
        };
        let m_bytes = m.to_canonical_json().into_bytes();
        (sha256(&m_bytes), m_bytes)
    };

    let (bhash_ok, m_ok) = make_manifest(*b"REGT", buyer, 103, pay_block_hash, null1, &valid_proof);
    verifier.insert_bundle(bhash_ok, m_ok, valid_proof.clone());

    // Negative Control 1: Missing bundle (height 103).
    // Negative Control 2: Insufficient confirmations (height 103 -> 1 conf < min_confirmations=2).
    let hash_snap = compute_slot04_main_hash(chain.state(), &props_map());
    let b3 = block(
        103,
        3,
        b2.header.id,
        vec![
            zk_row(
                1,
                30,
                relayer,
                0,
                &BtcPayZkClearPayload {
                    order_id: OrderIdRef::SeqId(1),
                    payment_nullifier: null1,
                    bundle_hash: [0xff; 32],
                }
                .encode_frame(),
            ),
            zk_row(
                2,
                31,
                relayer,
                0,
                &BtcPayZkClearPayload {
                    order_id: OrderIdRef::SeqId(1),
                    payment_nullifier: null1,
                    bundle_hash: bhash_ok,
                }
                .encode_frame(),
            ),
        ],
    );
    let r3 = chain
        .apply_source_zk_unverified_block(&b3, &verifier)
        .unwrap();
    assert_eq!(r3.accepted, 0);
    assert_eq!(
        r3.receipts[0].reason,
        slot04_reason_rejected(Slot04Reject::MissingBundle)
    );
    assert_eq!(
        r3.receipts[1].reason,
        slot04_reason_rejected(Slot04Reject::InsufficientConfirmations)
    );
    assert_eq!(
        compute_slot04_main_hash(chain.state(), &props_map()),
        hash_snap
    );

    // Negative Controls 3..8 at height 104 (2 confs met, grace met):
    // 3. Wrong network (TST4 vs REGT)
    // 4. Wrong buyer address
    // 5. Pre-order BTC payment (height 95 < created_height 101)
    // 6. Unanchored / forged Bitcoin block hash
    // 7. Slot 0x01 TLW1 and Slot 0x03 TLWI proof substitution
    // 8. Tampered proof magic
    let (bh_net, m_net) = make_manifest(*b"TST4", buyer, 103, pay_block_hash, null1, &valid_proof);
    verifier.insert_bundle(bh_net, m_net, valid_proof.clone());

    let (bh_buyer, m_buyer) = make_manifest(
        *b"REGT",
        wrong_buyer,
        103,
        pay_block_hash,
        null1,
        &valid_proof,
    );
    verifier.insert_bundle(bh_buyer, m_buyer, valid_proof.clone());

    let (bh_pre, m_pre) = make_manifest(*b"REGT", buyer, 95, [0x95u8; 32], null1, &valid_proof);
    verifier.insert_bundle(bh_pre, m_pre, valid_proof.clone());

    let (bh_fake, m_fake) = make_manifest(*b"REGT", buyer, 103, [0xdeu8; 32], null1, &valid_proof);
    verifier.insert_bundle(bh_fake, m_fake, valid_proof.clone());

    let mut tlw1 = b"TLW1".to_vec();
    tlw1.extend_from_slice(b"slot01-proof");
    let (bh_tlw1, m_tlw1) = make_manifest(*b"REGT", buyer, 103, pay_block_hash, null1, &tlw1);
    verifier.insert_bundle(bh_tlw1, m_tlw1, tlw1);

    let mut tlwi = b"TLWI".to_vec();
    tlwi.extend_from_slice(b"slot03-proof");
    let (bh_tlwi, m_tlwi) = make_manifest(*b"REGT", buyer, 103, pay_block_hash, null1, &tlwi);
    verifier.insert_bundle(bh_tlwi, m_tlwi, tlwi);

    let b4 = block(
        104,
        4,
        b3.header.id,
        vec![
            zk_row(
                1,
                32,
                relayer,
                0,
                &BtcPayZkClearPayload {
                    order_id: OrderIdRef::SeqId(1),
                    payment_nullifier: null1,
                    bundle_hash: bh_net,
                }
                .encode_frame(),
            ),
            zk_row(
                2,
                33,
                relayer,
                0,
                &BtcPayZkClearPayload {
                    order_id: OrderIdRef::SeqId(1),
                    payment_nullifier: null1,
                    bundle_hash: bh_buyer,
                }
                .encode_frame(),
            ),
            zk_row(
                3,
                34,
                relayer,
                0,
                &BtcPayZkClearPayload {
                    order_id: OrderIdRef::SeqId(1),
                    payment_nullifier: null1,
                    bundle_hash: bh_pre,
                }
                .encode_frame(),
            ),
            zk_row(
                4,
                35,
                relayer,
                0,
                &BtcPayZkClearPayload {
                    order_id: OrderIdRef::SeqId(1),
                    payment_nullifier: null1,
                    bundle_hash: bh_fake,
                }
                .encode_frame(),
            ),
            zk_row(
                5,
                36,
                relayer,
                0,
                &BtcPayZkClearPayload {
                    order_id: OrderIdRef::SeqId(1),
                    payment_nullifier: null1,
                    bundle_hash: bh_tlw1,
                }
                .encode_frame(),
            ),
            zk_row(
                6,
                37,
                relayer,
                0,
                &BtcPayZkClearPayload {
                    order_id: OrderIdRef::SeqId(1),
                    payment_nullifier: null1,
                    bundle_hash: bh_tlwi,
                }
                .encode_frame(),
            ),
        ],
    );
    let r4 = chain
        .apply_source_zk_unverified_block(&b4, &verifier)
        .unwrap();
    assert_eq!(r4.accepted, 0);
    assert_eq!(r4.rejected, 6);
    assert_eq!(
        r4.receipts[0].reason,
        slot04_reason_rejected(Slot04Reject::WrongNetwork)
    );
    assert_eq!(
        r4.receipts[1].reason,
        slot04_reason_rejected(Slot04Reject::InvalidBuyerAddress)
    );
    assert_eq!(
        r4.receipts[2].reason,
        slot04_reason_rejected(Slot04Reject::PaymentBeforeOrderCreation)
    );
    assert_eq!(
        r4.receipts[3].reason,
        slot04_reason_rejected(Slot04Reject::UnanchoredBlockHash)
    );
    assert_eq!(
        r4.receipts[4].reason,
        slot04_reason_rejected(Slot04Reject::VerifierRejected)
    );
    assert_eq!(
        r4.receipts[5].reason,
        slot04_reason_rejected(Slot04Reject::VerifierRejected)
    );
    assert_eq!(
        compute_slot04_main_hash(chain.state(), &props_map()),
        hash_snap
    );

    // Block 105: Unprivileged Relayer broadcasts VALID compact 71 B BTC_PAY_ZK_CLEAR!
    // Seller stalled past coop_grace_blocks (102 + 2 = 104 <= 105), so 100% of Prop 2 bond (2,000)
    // is SLASHED to Buyer alongside the 10,000 Prop 1 sale!
    let _ = (pol1, valid_proof_sha);
    let b5 = block(
        105,
        5,
        b4.header.id,
        vec![zk_row(
            1,
            38,
            relayer,
            0,
            &BtcPayZkClearPayload {
                order_id: OrderIdRef::SeqId(1),
                payment_nullifier: null1,
                bundle_hash: bhash_ok,
            }
            .encode_frame(),
        )],
    );
    let r5 = chain
        .apply_source_zk_unverified_block(&b5, &verifier)
        .unwrap();
    assert_eq!(r5.accepted, 1);
    assert_eq!(r5.receipts[0].disposition, SourceDisposition::Applied);
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(buyer)),
        10_000
    );
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(2), &acct(buyer)),
        2_000
    );
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(relayer)),
        0
    );
    assert!(chain
        .state()
        .joint()
        .registry()
        .zk_slot04_nullifier_consumed(&null1));
    let o1 = chain
        .state()
        .joint()
        .registry()
        .zk_slot04_order_by_seq_id(1)
        .unwrap();
    assert_eq!(o1.status, BtcOrderStatus::SettledZkProof);
    assert_eq!(o1.bond_slashed_atoms, 2_000);

    // Block 106: Seller creates Order #2 (50% slash policy, expiry 108) & Order #3 (50% slash, grace 10).
    let (_, pol_half_bytes, pol_half_hash) =
        sample_policy(*b"REGT", 50_000, 1, 0, 5_000, None, "Standard");
    verifier.insert_policy_bytes(pol_half_hash, pol_half_bytes);
    let (_, pol_grace_bytes, pol_grace_hash) =
        sample_policy(*b"REGT", 50_000, 1, 10, 10_000, None, "Standard");
    verifier.insert_policy_bytes(pol_grace_hash, pol_grace_bytes);

    let create2 = BtcPayCreatePayload {
        sale_property_id: prop(1),
        sale_amount: 4_000,
        bond_property_id: prop(1),
        bond_amount: 1_000,
        expiry_height: 108,
        slot_id: SLOT04_ID,
        policy_hash: pol_half_hash,
    };
    let create3 = BtcPayCreatePayload {
        sale_property_id: prop(1),
        sale_amount: 2_000,
        bond_property_id: prop(1),
        bond_amount: 600,
        expiry_height: 130,
        slot_id: SLOT04_ID,
        policy_hash: pol_grace_hash,
    };
    let order3_id = derive_btc_order_id(txid(41), 0, &acct(seller), prop(1), prop(1));
    let b6 = block(
        106,
        6,
        b5.header.id,
        vec![
            zk_row(1, 40, seller, 0, &create2.encode_frame()),
            zk_row(2, 41, seller, 0, &create3.encode_frame()),
        ],
    );
    assert_eq!(
        chain
            .apply_source_zk_unverified_block(&b6, &verifier)
            .unwrap()
            .accepted,
        2
    );

    // Block 107: Buyer accepts Order #2 and Order #3.
    let b7 = block(
        107,
        7,
        b6.header.id,
        vec![
            zk_row(
                1,
                42,
                buyer,
                0,
                &BtcPayAcceptPayload {
                    order_id: OrderIdRef::SeqId(2),
                }
                .encode_frame(),
            ),
            zk_row(
                2,
                43,
                buyer,
                0,
                &BtcPayAcceptPayload {
                    order_id: OrderIdRef::SeqId(3),
                }
                .encode_frame(),
            ),
        ],
    );
    assert_eq!(
        chain
            .apply_source_zk_unverified_block(&b7, &verifier)
            .unwrap()
            .accepted,
        2
    );

    // Block 108:
    // - Negative Control 9 (Double-Claim Same BTC Payment): Relayer tries reusing `null1` on Order #2 -> REJECTED (`NullifierAlreadyConsumed`)!
    // - Positive test: Order #3 clears BEFORE grace window expires (107 + 10 = 117 > 108) ->
    //   Buyer gets 2,000 sale + 0 bond slash; Seller gets 100% (600) bond back!
    verifier.insert_canonical_block(107, [0x7au8; 32]);
    let null3 = compute_btc_payment_nullifier(&[0x88u8; 32], 1);
    let m3 = Slot04BundleManifest {
        schema: SLOT04_BUNDLE_SCHEMA.to_owned(),
        policy_hash: pol_grace_hash,
        network_id: *b"REGT",
        order_id: order3_id,
        buyer_address: acct(buyer),
        block_height: 107,
        block_hash: [0x7au8; 32],
        payment_nullifier: null3,
        tx_sha_blocks: 2,
        merkle_depth: 1,
        proof_file: "payment.proof".to_owned(),
        proof_sha256: sha256(&valid_proof),
    };
    let m3_bytes = m3.to_canonical_json().into_bytes();
    let bh3 = sha256(&m3_bytes);
    verifier.insert_bundle(bh3, m3_bytes, valid_proof.clone());

    let b8 = block(
        108,
        8,
        b7.header.id,
        vec![
            zk_row(
                1,
                44,
                relayer,
                0,
                &BtcPayZkClearPayload {
                    order_id: OrderIdRef::SeqId(2),
                    payment_nullifier: null1,
                    bundle_hash: bhash_ok,
                }
                .encode_frame(),
            ),
            zk_row(
                2,
                45,
                relayer,
                0,
                &BtcPayZkClearPayload {
                    order_id: OrderIdRef::SeqId(3),
                    payment_nullifier: null3,
                    bundle_hash: bh3,
                }
                .encode_frame(),
            ),
        ],
    );
    let r8 = chain
        .apply_source_zk_unverified_block(&b8, &verifier)
        .unwrap();
    assert_eq!(r8.accepted, 1);
    assert_eq!(r8.rejected, 1);
    assert_eq!(
        r8.receipts[0].reason,
        slot04_reason_rejected(Slot04Reject::NullifierAlreadyConsumed)
    );
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(buyer)),
        12_000
    );
    let o3 = chain
        .state()
        .joint()
        .registry()
        .zk_slot04_order_by_seq_id(3)
        .unwrap();
    assert_eq!(o3.status, BtcOrderStatus::SettledZkProof);
    assert_eq!(o3.bond_slashed_atoms, 0);

    // Block 109: Order #2 is now PAST expiry_height (109 > 108):
    // - Negative Control 10: ZK clear on expired Order #2 -> REJECTED (`OrderExpired`)!
    // - Seller calls BTC_PAY_CANCEL_OR_EXPIRE -> SUCCEEDS (`Expired`), Seller reclaims 4,000 + 1,000!
    let null2 = compute_btc_payment_nullifier(&[0x66u8; 32], 0);
    let b9 = block(
        109,
        9,
        b8.header.id,
        vec![
            zk_row(
                1,
                46,
                relayer,
                0,
                &BtcPayZkClearPayload {
                    order_id: OrderIdRef::SeqId(2),
                    payment_nullifier: null2,
                    bundle_hash: bh3,
                }
                .encode_frame(),
            ),
            zk_row(
                2,
                47,
                seller,
                0,
                &BtcPayCancelOrExpirePayload {
                    order_id: OrderIdRef::SeqId(2),
                }
                .encode_frame(),
            ),
        ],
    );
    let r9 = chain
        .apply_source_zk_unverified_block(&b9, &verifier)
        .unwrap();
    assert_eq!(r9.accepted, 1);
    assert_eq!(r9.rejected, 1);
    assert_eq!(
        r9.receipts[0].reason,
        slot04_reason_rejected(Slot04Reject::OrderExpired)
    );
    let o2 = chain
        .state()
        .joint()
        .registry()
        .zk_slot04_order_by_seq_id(2)
        .unwrap();
    assert_eq!(o2.status, BtcOrderStatus::Expired);
    // Seller total Prop 1 balance: 1_000_000 - 10_000 (order1) - 2_000 (order3) = 988_000!
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(seller)),
        988_000
    );
    // Seller Prop 2 balance: 500_000 - 2_000 (slashed bond on order1) = 498_000!
    assert_eq!(
        chain
            .state()
            .ledger()
            .available_atoms(prop(2), &acct(seller)),
        498_000
    );
}

#[test]
fn slot04_multinode_replay_tlrg_v7_snapshot_and_durable_rollback() {
    let seller = "bcrt1qseller00000000000000000000000000001";
    let buyer = "bcrt1qbuyer000000000000000000000000000001";
    let relayer = "bcrt1qrelayer0000000000000000000000000001";

    let (chain_a, cfg_a) = build_chain(16, seller);
    let (chain_b, cfg_b) = build_chain(16, seller);
    let dir_a = fresh_tmp_dir("node_a");
    let dir_b = fresh_tmp_dir("node_b");
    let mut dur_a = DurableEconomicChain::initialize(&dir_a, chain_a, anchor()).unwrap();
    let mut dur_b = DurableEconomicChain::initialize(&dir_b, chain_b, anchor()).unwrap();

    let mut verifier = MockSlot04Verifier::new(*b"REGT");
    // 50% partial bond slash!
    let (_, pol_bytes, pol_hash) = sample_policy(*b"REGT", 50_000, 1, 1, 5_000, None, "Standard");
    verifier.insert_policy_bytes(pol_hash, pol_bytes);
    verifier.insert_canonical_block(103, [0xaau8; 32]);

    let create = BtcPayCreatePayload {
        sale_property_id: prop(1),
        sale_amount: 8_000,
        bond_property_id: prop(1),
        bond_amount: 2_000,
        expiry_height: 120,
        slot_id: SLOT04_ID,
        policy_hash: pol_hash,
    };
    let order_id = derive_btc_order_id(txid(60), 0, &acct(seller), prop(1), prop(1));
    let null = compute_btc_payment_nullifier(&[0xbbu8; 32], 0);
    let mut pf = SLOT04_PROOF_MAGIC.to_vec();
    pf.extend_from_slice(b"durable-replay-proof");
    let manifest = Slot04BundleManifest {
        schema: SLOT04_BUNDLE_SCHEMA.to_owned(),
        policy_hash: pol_hash,
        network_id: *b"REGT",
        order_id,
        buyer_address: acct(buyer),
        block_height: 103,
        block_hash: [0xaau8; 32],
        payment_nullifier: null,
        tx_sha_blocks: 2,
        merkle_depth: 1,
        proof_file: "payment.proof".to_owned(),
        proof_sha256: sha256(&pf),
    };
    let m_bytes = manifest.to_canonical_json().into_bytes();
    let bhash = sha256(&m_bytes);
    verifier.insert_bundle(bhash, m_bytes, pf);

    let b1 = block(
        101,
        1,
        anchor().id,
        vec![zk_row(1, 60, seller, 0, &create.encode_frame())],
    );
    let b2 = block(
        102,
        2,
        b1.header.id,
        vec![zk_row(
            1,
            61,
            buyer,
            0,
            &BtcPayAcceptPayload {
                order_id: OrderIdRef::SeqId(1),
            }
            .encode_frame(),
        )],
    );
    let b3 = block(
        103,
        3,
        b2.header.id,
        vec![zk_row(
            1,
            62,
            relayer,
            0,
            &BtcPayZkClearPayload {
                order_id: OrderIdRef::SeqId(1),
                payment_nullifier: null,
                bundle_hash: bhash,
            }
            .encode_frame(),
        )],
    );

    let mut head_a = dur_a.head().unwrap();
    let mut head_b = dur_b.head().unwrap();
    for blk in [&b1, &b2, &b3] {
        head_a = dur_a
            .apply_source_zk_unverified_block(head_a, blk, &verifier)
            .unwrap()
            .0;
        head_b = dur_b
            .apply_source_zk_unverified_block(head_b, blk, &verifier)
            .unwrap()
            .0;
    }
    assert_eq!(head_a, head_b);
    let state_a = dur_a.chain().unwrap();
    let hash_a = compute_slot04_main_hash(state_a.state(), &props_map());
    let hash_b = compute_slot04_main_hash(dur_b.chain().unwrap().state(), &props_map());
    assert_eq!(hash_a, hash_b);

    // 50% slash of 2,000 bond => Buyer gets 8,000 + 1,000 = 9,000; Seller gets 1,000 bond back!
    assert_eq!(
        state_a
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(buyer)),
        9_000
    );
    assert_eq!(
        state_a
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(seller)),
        1_000_000 - 9_000
    );

    // Verify TLRG\x07 snapshot round-trip directly!
    let snap = state_a.state().joint().registry().snapshot_bytes().unwrap();
    assert_eq!(&snap[..5], b"TLRG\x07");
    let restored = Registry::from_snapshot_bytes(&snap, &acct(seller)).unwrap();
    assert_eq!(&restored, state_a.state().joint().registry());

    // Roll back Node B to height 102 (pre-ZK-clear), reload from disk, assert pre-clear state,
    // then replay Block 103 and assert exact identity with Node A!
    let tip_102 = Tip {
        height: 102,
        id: b2.header.id,
    };
    let head_b_rb = dur_b.rollback_to(head_b, tip_102).unwrap();
    drop(dur_b);
    let (mut dur_b_reloaded, _) =
        DurableEconomicChain::load(&dir_b, cfg_b, head_b_rb, Recovery::RejectIncompleteTail)
            .unwrap();
    let st_rb = dur_b_reloaded.chain().unwrap();
    assert_eq!(
        st_rb
            .state()
            .ledger()
            .available_atoms(prop(1), &acct(buyer)),
        0
    );
    assert!(!st_rb
        .state()
        .joint()
        .registry()
        .zk_slot04_nullifier_consumed(&null));
    let head_b_resync = dur_b_reloaded
        .apply_source_zk_unverified_block(head_b_rb, &b3, &verifier)
        .unwrap()
        .0;
    assert_eq!(head_b_resync.tip, head_a.tip);
    assert_eq!(head_b_resync.commitment, head_a.commitment);
    assert_eq!(
        compute_slot04_main_hash(dur_b_reloaded.chain().unwrap().state(), &props_map()),
        hash_a
    );

    let _ = (
        cfg_a,
        fs::remove_dir_all(&dir_a),
        fs::remove_dir_all(&dir_b),
    );
}

#[test]
fn slot04_real_tl_btc_pay_binary_end_to_end_standard_and_zk() {
    let Ok(bin_str) = std::env::var("TL_BTC_PAY_BIN") else {
        return;
    };
    let bin = PathBuf::from(&bin_str);
    assert!(bin.is_file(), "TL_BTC_PAY_BIN not found: {bin_str}");
    let bin_sha = sha256(&fs::read(&bin).unwrap());

    let seller = "bcrt1qseller00000000000000000000000000001";
    let buyer = "bcrt1qbuyer000000000000000000000000000001";
    let relayer = "bcrt1qrelayer0000000000000000000000000001";

    for (mode_idx, mode) in ["Standard", "ZeroKnowledge"].into_iter().enumerate() {
        let tmp = fresh_tmp_dir(&format!("real_bin_{mode}"));
        let sidecar = tmp.join("sidecar");
        fs::create_dir_all(&sidecar).unwrap();

        let (mut chain, _) = build_chain(16, seller);
        let (policy, pol_bytes, pol_hash) =
            sample_policy(*b"REGT", 50_000, 1, 2, 10_000, Some(acct(buyer)), mode);
        let pol_path = sidecar.join(format!("{}.policy.json", encode_hex(&pol_hash)));
        fs::write(&pol_path, &pol_bytes).unwrap();

        // Build a real 1-in 2-out BIP-141 SegWit payment tx (zero OP_RETURN!) paying 55,000 sats
        // to seller's P2WPKH scriptPubKey.
        let mut raw_tx = Vec::new();
        raw_tx.extend_from_slice(&2u32.to_le_bytes());
        raw_tx.extend_from_slice(&[0x00, 0x01, 0x01]);
        raw_tx.extend_from_slice(&[0x70u8 + (mode_idx as u8); 32]);
        raw_tx.extend_from_slice(&0u32.to_le_bytes());
        raw_tx.push(0x00);
        raw_tx.extend_from_slice(&0xffff_fffdu32.to_le_bytes());
        raw_tx.push(2);
        raw_tx.extend_from_slice(&55_000u64.to_le_bytes());
        raw_tx.push(policy.seller_script_pubkey.len() as u8);
        raw_tx.extend_from_slice(&policy.seller_script_pubkey);
        raw_tx.extend_from_slice(&44_000u64.to_le_bytes());
        raw_tx.push(22);
        raw_tx.extend_from_slice(&[0x00, 0x14]);
        raw_tx.extend_from_slice(&[0xcdu8; 20]);
        raw_tx.extend_from_slice(&[2, 71]);
        raw_tx.extend_from_slice(&[0x30; 71]);
        raw_tx.push(33);
        raw_tx.extend_from_slice(&[0x02; 33]);
        raw_tx.extend_from_slice(&0u32.to_le_bytes());

        // Compute non-witness bytes & txid_internal = SHA256d(non_witness_tx)
        let mut nw = Vec::new();
        nw.extend_from_slice(&raw_tx[0..4]);
        nw.extend_from_slice(&raw_tx[6..4 + 2 + 1 + 32 + 4 + 1 + 4 + 1 + 8 + 1 + 22 + 8 + 1 + 22]);
        nw.extend_from_slice(&raw_tx[raw_tx.len() - 4..]);
        let txid_internal = sha256(&sha256(&nw));
        let nullifier = compute_btc_payment_nullifier(&txid_internal, 0);

        // 2-tx block: [coinbase, payment_tx] -> merkle_root = SHA256d(coinbase || txid_internal)
        let coinbase_txid = [0x11u8; 32];
        let mut pair = [0u8; 64];
        pair[0..32].copy_from_slice(&coinbase_txid);
        pair[32..64].copy_from_slice(&txid_internal);
        let merkle_root = sha256(&sha256(&pair));

        let mut header = [0u8; 80];
        header[0..4].copy_from_slice(&0x2000_0000u32.to_le_bytes());
        header[4..36].copy_from_slice(&[0x22u8; 32]);
        header[36..68].copy_from_slice(&merkle_root);
        header[68..72].copy_from_slice(&1_735_000_000u32.to_le_bytes());
        header[72..76].copy_from_slice(&0x207f_ffffu32.to_le_bytes());
        header[76..80].copy_from_slice(&(mode_idx as u32 + 1).to_le_bytes());
        let mut block_hash_display = sha256(&sha256(&header));
        block_hash_display.reverse();

        let create = BtcPayCreatePayload {
            sale_property_id: prop(1),
            sale_amount: 10_000,
            bond_property_id: prop(1),
            bond_amount: 2_000,
            expiry_height: 120,
            slot_id: SLOT04_ID,
            policy_hash: pol_hash,
        };
        let order_id = derive_btc_order_id(txid(70), 0, &acct(seller), prop(1), prop(1));

        let stmt_json = format!(
            "{{\"network_id\":\"REGT\",\"order_id\":\"{}\",\"buyer_address\":\"{}\",\"seller_script_sha256\":\"{}\",\"required_sats\":50000,\"block_height\":103,\"block_hash\":\"{}\",\"payment_nullifier\":\"{}\",\"tx_sha_blocks\":2,\"merkle_depth\":1}}",
            encode_hex(&order_id),
            buyer,
            encode_hex(&policy.seller_script_sha256),
            encode_hex(&block_hash_display),
            encode_hex(&nullifier),
        );
        let stmt_path = tmp.join("statement.json");
        fs::write(&stmt_path, &stmt_json).unwrap();

        let wit_json = format!(
            "{{\"block_header_hex\":\"{}\",\"raw_tx_hex\":\"{}\",\"vout\":0,\"merkle_path\":[{{\"sibling\":\"{}\",\"is_right\":true}}]}}",
            encode_hex(&header),
            encode_hex(&raw_tx),
            encode_hex(&coinbase_txid),
        );
        let wit_path = tmp.join("witness.json");
        fs::write(&wit_path, &wit_json).unwrap();

        let proof_path = tmp.join("payment.proof");
        let meta_path = tmp.join("prove_meta.json");
        let status = Command::new(&bin)
            .args([
                "prove",
                "--policy",
                pol_path.to_str().unwrap(),
                "--statement",
                stmt_path.to_str().unwrap(),
                "--witness",
                wit_path.to_str().unwrap(),
                "--out-proof",
                proof_path.to_str().unwrap(),
                "--out-meta",
                meta_path.to_str().unwrap(),
            ])
            .status()
            .expect("spawn tl-btc-pay prove");
        assert!(status.success(), "tl-btc-pay prove failed for {mode}");

        let proof_bytes = fs::read(&proof_path).unwrap();
        assert_eq!(&proof_bytes[..4], &SLOT04_PROOF_MAGIC);

        let manifest = Slot04BundleManifest {
            schema: SLOT04_BUNDLE_SCHEMA.to_owned(),
            policy_hash: pol_hash,
            network_id: *b"REGT",
            order_id,
            buyer_address: acct(buyer),
            block_height: 103,
            block_hash: block_hash_display,
            payment_nullifier: nullifier,
            tx_sha_blocks: 2,
            merkle_depth: 1,
            proof_file: "payment.proof".to_owned(),
            proof_sha256: sha256(&proof_bytes),
        };
        let manifest_bytes = manifest.to_canonical_json().into_bytes();
        let bundle_hash = sha256(&manifest_bytes);
        let bundle_dir = sidecar.join(encode_hex(&bundle_hash));
        fs::create_dir_all(&bundle_dir).unwrap();
        fs::write(bundle_dir.join("manifest.json"), &manifest_bytes).unwrap();
        fs::write(bundle_dir.join("payment.proof"), &proof_bytes).unwrap();

        let verifier = SubprocessBtcPayVerifier::new(
            BtcPayVerifierConfig {
                verifier_bin: bin.clone(),
                expected_verifier_sha256: Some(bin_sha),
                sidecar_dir: sidecar.clone(),
                expected_network_id: *b"REGT",
                timeout_ms: DEFAULT_SLOT04_VERIFY_TIMEOUT_MS,
            },
            Arc::new(Mutex::new(BTreeMap::new())),
        );
        verifier.record_canonical_block(103, block_hash_display);

        // Apply Order Create (101) -> Accept (102) -> BTC payment in block 103 -> Relayer ZK clear (104, past 2-block grace!).
        let b1 = block(
            101,
            1,
            anchor().id,
            vec![zk_row(1, 70, seller, 0, &create.encode_frame())],
        );
        let b2 = block(
            102,
            2,
            b1.header.id,
            vec![zk_row(
                1,
                71,
                buyer,
                0,
                &BtcPayAcceptPayload {
                    order_id: OrderIdRef::SeqId(1),
                }
                .encode_frame(),
            )],
        );
        let b3 = block(103, 3, b2.header.id, vec![]);
        let b4 = block(
            104,
            4,
            b3.header.id,
            vec![zk_row(
                1,
                72,
                relayer,
                0,
                &BtcPayZkClearPayload {
                    order_id: OrderIdRef::SeqId(1),
                    payment_nullifier: nullifier,
                    bundle_hash,
                }
                .encode_frame(),
            )],
        );
        assert_eq!(
            chain
                .apply_source_zk_unverified_block(&b1, &verifier)
                .unwrap()
                .accepted,
            1
        );
        assert_eq!(
            chain
                .apply_source_zk_unverified_block(&b2, &verifier)
                .unwrap()
                .accepted,
            1
        );
        assert_eq!(
            chain
                .apply_source_zk_unverified_block(&b3, &verifier)
                .unwrap()
                .accepted,
            0
        );
        let r4 = chain
            .apply_source_zk_unverified_block(&b4, &verifier)
            .unwrap();
        assert_eq!(
            r4.accepted, 1,
            "real {mode} verify failed: {:?}",
            r4.receipts
        );
        assert_eq!(
            chain
                .state()
                .ledger()
                .available_atoms(prop(1), &acct(buyer)),
            12_000
        );
        assert_eq!(
            chain
                .state()
                .ledger()
                .available_atoms(prop(1), &acct(seller)),
            1_000_000 - 12_000
        );

        let _ = fs::remove_dir_all(Path::new(&tmp));
    }
}
