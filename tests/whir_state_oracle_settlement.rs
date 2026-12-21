//! Integration tests for canonical `TradeLayer-Rust` state roots, incorporated
//! State Oracle checkpoints, ZK WHIR settlement statements, standard SegWit PQSB
//! (`p2wsh_tags`) inspection, and timelocked unwind standardness guardrails.

use tradelayer_core::admission::AdmissionNetwork;
use tradelayer_core::ledger::{AccountId, PropertyId};
use tradelayer_core::pqsb_channel_rollover::{PqsbChannelBook, RolloverError};
use tradelayer_core::pqsb_vault::{
    bech32_v0_program_address, inspect_segwit_pqsb_tags_with_p2wsh,
    inspect_segwit_pqsb_tags_witness_script, validate_pqsb_unwind_destination, PqsbScriptError,
    PqsbSegwitVaultId, PqsbVaultProfile, MAX_SEGWIT_P2WSH_SCRIPT_OPS,
    MAX_SEGWIT_P2WSH_STANDARD_WITNESS_SCRIPT_BYTES,
};
use tradelayer_core::whir_state_oracle_settlement::{
    compute_ordered_payout_vector_hash_v2, CanonicalTradeLayerStateRootV1,
    SettlementPayoutOutputV1, StateOracleCheckpointV1, StateOracleMode,
    WhirOracleSettlementStatementV1, WhirSettlementError, WhirSoundnessRegime,
    QUALIFICATION_BITVM3_ONCHAIN_VERIFIED, QUALIFICATION_CONSENSUS_READY,
    QUALIFICATION_CUSTODY_AUTHORIZED, QUALIFICATION_FULL_REFERENCE_PARITY,
    QUALIFICATION_TRANSITION_PROOF_COMPLETE,
};

/// Builds a structurally canonical Espresso `p2wsh_tags` witnessScript matching
/// Level 64/72/80/88 (`n=113` commitments, `h=8` positions, 3 tag groups `AllBlCllllf` / `422`,
/// `2,686 B`, `201` Bitcoin Core counted ops) for deterministic Rust unit testing.
fn build_canonical_p2wsh_tags_witness_script(seed_byte: u8) -> Vec<u8> {
    let mut s = Vec::with_capacity(2_686);
    // 113 x 20-byte commitment pushes (each 21 bytes = 2,373 bytes, 0 counted ops)
    for i in 0u8..113 {
        s.push(20u8);
        let mut com = [seed_byte; 20];
        com[0] = i;
        com[19] = i.wrapping_mul(7).wrapping_add(seed_byte);
        s.extend_from_slice(&com);
    }

    let push_num = |out: &mut Vec<u8>, v: u16| {
        if v == 0 {
            out.push(0x00);
        } else if v <= 16 {
            out.push(0x50 + v as u8);
        } else if v <= 0x7f {
            out.push(1);
            out.push(v as u8);
        } else if v <= 0x7fff {
            out.push(2);
            out.extend_from_slice(&v.to_le_bytes());
        } else {
            panic!("num out of test range");
        }
    };

    // 3 tag checks (joins '4','2','2': 3+2+2 group index rolls + joins + tag commit roll + tag roll + RIPEMD160 + EQUALVERIFY)
    // Group A (size 3, join '4': OP_3DUP, OP_SUB, OP_SUB)
    for idx in [150u16, 145, 140] {
        push_num(&mut s, idx);
        s.push(0x7a); // OP_ROLL
    }
    s.extend_from_slice(&[0x6f, 0x94, 0x94, 0x7a]); // OP_3DUP OP_SUB OP_SUB OP_ROLL
    push_num(&mut s, 120);
    s.extend_from_slice(&[0x7a, 0xa6, 0x88]); // OP_ROLL OP_RIPEMD160 OP_EQUALVERIFY

    // 2 lookups for group A
    for h_depth in [138u16, 134] {
        s.push(0x7a); // OP_ROLL
        push_num(&mut s, h_depth);
        s.extend_from_slice(&[0x79, 0xa9, 0x88]); // OP_PICK OP_HASH160 OP_EQUALVERIFY
    }

    // Group B (size 2, join '2': OP_2DUP, OP_SUB, OP_ABS)
    for idx in [130u16, 126] {
        push_num(&mut s, idx);
        s.push(0x7a);
    }
    s.extend_from_slice(&[0x6e, 0x94, 0x90, 0x7a]); // OP_2DUP OP_SUB OP_ABS OP_ROLL
    push_num(&mut s, 118);
    s.extend_from_slice(&[0x7a, 0xa6, 0x88]);

    // 1 lookup for group B
    s.push(0x7a);
    push_num(&mut s, 124);
    s.extend_from_slice(&[0x79, 0xa9, 0x88]);

    // Group C (size 2, join '2')
    for idx in [122u16, 118] {
        push_num(&mut s, idx);
        s.push(0x7a);
    }
    s.extend_from_slice(&[0x6e, 0x94, 0x90, 0x7a]);
    push_num(&mut s, 114);
    s.extend_from_slice(&[0x7a, 0xa6, 0x88]);

    // 4 group lookups (remaining C, B, A)
    for h_depth in [116u16, 112, 108, 104] {
        s.push(0x7a);
        push_num(&mut s, h_depth);
        s.extend_from_slice(&[0x79, 0xa9, 0x88]);
    }

    // 1 free lookup ('f')
    push_num(&mut s, 100);
    s.extend_from_slice(&[0x7a, 0x7a]);
    push_num(&mut s, 98);
    s.extend_from_slice(&[0x79, 0xa9, 0x88]);

    // Drop remaining 113 - 3 - 8 = 102 pool commitments -> 51 x OP_2DROP
    s.extend(core::iter::repeat_n(0x6d, 51)); // OP_2DROP

    // 8 position gates (each: OP_OVER 3 OP_PICK OP_CHECKSIGVERIFY 3 OP_PICK OP_SIZE <limit> OP_EQUALVERIFY OP_OVER OP_CHECKSIGVERIFY OP_CODESEPARATOR OP_CHECKSIGVERIFY OP_CHECKSIGVERIFY)
    for i in 0..8usize {
        let lim = if i == 0 { 56u16 } else { 59u16 };
        s.extend_from_slice(&[0x78, 0x53, 0x79, 0xad]);
        s.extend_from_slice(&[0x53, 0x79, 0x82]);
        push_num(&mut s, lim);
        s.extend_from_slice(&[0x88, 0x78, 0xad, 0xab, 0xad, 0xad]);
    }

    // Trailing 33-byte compressed pubkey + OP_CHECKSIG
    s.push(33u8);
    let mut pubkey = [0x22u8; 33];
    pubkey[0] = 0x02;
    pubkey[32] = seed_byte;
    s.extend_from_slice(&pubkey);
    s.push(0xac); // OP_CHECKSIG
    s
}

fn sample_statement(
    state_root_prev: [u8; 32],
    state_root_next: [u8; 32],
    residual_vault_id: String,
    residual_profile: PqsbVaultProfile,
    timelocked_unwind: bool,
) -> WhirOracleSettlementStatementV1 {
    let payouts = vec![
        SettlementPayoutOutputV1 {
            amount_sats: 300_000,
            script_pubkey: [vec![0x00, 0x14], vec![0x11; 20]].concat(),
        },
        SettlementPayoutOutputV1 {
            amount_sats: 200_000,
            script_pubkey: [vec![0x00, 0x14], vec![0x22; 20]].concat(),
        },
    ];
    let ordered_payout_vector_hash_v2 = compute_ordered_payout_vector_hash_v2(&payouts);
    WhirOracleSettlementStatementV1 {
        state_oracle_checkpoint: StateOracleCheckpointV1 {
            oracle_epoch: 1,
            state_root_prev,
            state_root_next,
            oracle_mode: StateOracleMode::MultiAttestorQuorum,
            oracle_quorum_id: "tl-oracle-quorum-2of3-v1".to_owned(),
            attestation_root: [0x55; 32],
            checkpoint_height: 200,
            freshness_max_blocks: 6,
            fraud_halted: false,
        },
        funding_set_root: [0x77; 32],
        funding_total_sats: 1_000_000,
        payouts,
        ordered_payout_vector_hash_v2,
        residual_vault_id,
        residual_profile,
        residual_sats: 497_500,
        fee_sats: 2_500,
        expiry_height: 210,
        timelocked_unwind,
        whir_program_id: "shz/espresso-release-pqgc05/v1".to_owned(),
        soundness_regime: WhirSoundnessRegime::JohnsonBound,
    }
}

#[test]
fn segwit_p2wsh_tags_inspection_and_timelock_policy_guardrail() {
    let ws = build_canonical_p2wsh_tags_witness_script(0x42);
    assert!(ws.len() <= MAX_SEGWIT_P2WSH_STANDARD_WITNESS_SCRIPT_BYTES);

    let info = inspect_segwit_pqsb_tags_witness_script(&ws).expect("valid p2wsh_tags script");
    assert_eq!(info.profile, PqsbVaultProfile::SegWitP2wshTagsV1);
    assert!(info.mempool_standard);
    assert!(info.allowed_on_timelocked_unwind);
    assert_eq!(info.op_count, MAX_SEGWIT_P2WSH_SCRIPT_OPS);
    assert_eq!(info.commitment_count, 113);
    assert_eq!(info.tag_check_count, 3);
    assert_eq!(info.lookup_count, 8);
    assert_eq!(info.separator_count, 8);
    assert!(info.vault_id.starts_with("pqsbw1_"));
    assert!(PqsbSegwitVaultId::is_valid_str(&info.vault_id));

    let addr = info.bech32_address(AdmissionNetwork::Regtest);
    assert!(addr.starts_with("bcrt1q"));
    assert_eq!(
        Some(addr.clone()),
        bech32_v0_program_address(AdmissionNetwork::Regtest, &info.witness_program)
    );

    // P2WSH commitment matching check passes for exact scriptPubKey and fails for mutated one.
    let info2 = inspect_segwit_pqsb_tags_with_p2wsh(&ws, &info.p2wsh_script_pubkey)
        .expect("matching p2wsh commitment");
    assert_eq!(info2.vault_id, info.vault_id);
    let mut bad_spk = info.p2wsh_script_pubkey;
    bad_spk[2] ^= 0xff;
    assert_eq!(
        inspect_segwit_pqsb_tags_with_p2wsh(&ws, &bad_spk),
        Err(PqsbScriptError::P2wshCommitmentMismatch)
    );

    // Oversized witnessScript (> 3,600 B) fails standardness check.
    let mut oversized = ws.clone();
    oversized.resize(MAX_SEGWIT_P2WSH_STANDARD_WITNESS_SCRIPT_BYTES + 1, 0x61);
    assert!(matches!(
        inspect_segwit_pqsb_tags_witness_script(&oversized),
        Err(PqsbScriptError::WitnessScriptExceedsStandardLimit { .. })
    ));

    // > 201 ops fails op limit check.
    let mut over_ops = ws.clone();
    over_ops.insert(over_ops.len() - 1, 0x61); // extra OP_NOP pushes op count to 202
    assert_eq!(
        inspect_segwit_pqsb_tags_witness_script(&over_ops),
        Err(PqsbScriptError::OpLimitExceeded { ops: 202 })
    );

    // Policy guardrail: SegWitP2wshTagsV1 passes timelocked unwinds; LegacyBareV1 is rejected fail-closed!
    assert!(validate_pqsb_unwind_destination(PqsbVaultProfile::SegWitP2wshTagsV1, true).is_ok());
    assert!(validate_pqsb_unwind_destination(PqsbVaultProfile::LegacyBareV1, false).is_ok());
    assert_eq!(
        validate_pqsb_unwind_destination(PqsbVaultProfile::LegacyBareV1, true),
        Err(PqsbScriptError::TimelockedLegRequiresStandardProfile {
            profile: PqsbVaultProfile::LegacyBareV1
        })
    );

    let book = PqsbChannelBook::new();
    assert!(book
        .validate_unwind_destination(PqsbVaultProfile::SegWitP2wshTagsV1, true)
        .is_ok());
    assert_eq!(
        book.validate_unwind_destination(PqsbVaultProfile::LegacyBareV1, true),
        Err(RolloverError::TimelockedLegRequiresStandardProfile {
            profile: PqsbVaultProfile::LegacyBareV1
        })
    );
}

#[test]
fn canonical_state_root_is_deterministic_and_sensitive_to_book_and_receipts() {
    let mut book = PqsbChannelBook::new();
    let alice = AccountId::try_from("bcrt1qalice0000000000000000000000000000000").unwrap();
    let bob = AccountId::try_from("bcrt1qbob000000000000000000000000000000000").unwrap();
    let prop = PropertyId::try_from(1).unwrap();
    book.credit_available(alice, prop, 500_000).unwrap();
    book.credit_available(bob.clone(), prop, 300_000).unwrap();

    let genesis = [0x06; 32];
    let blk_hash = [0xab; 32];
    let dep_a = [0x11; 32];
    let dep_b = [0x22; 32];

    let r1 = CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
        &book,
        AdmissionNetwork::Regtest,
        genesis,
        200,
        blk_hash,
        &[dep_a, dep_b],
    )
    .expect("state root r1");
    // Order-invariant over deposit_receipt_hashes (canonically sorted)
    let r2 = CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
        &book,
        AdmissionNetwork::Regtest,
        genesis,
        200,
        blk_hash,
        &[dep_b, dep_a],
    )
    .expect("state root r2");
    assert_eq!(r1.state_root(), r2.state_root());
    assert_eq!(r1.deposit_receipts_root, r2.deposit_receipts_root);

    // Duplicate deposit receipt hash refused fail-closed
    assert_eq!(
        CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
            &book,
            AdmissionNetwork::Regtest,
            genesis,
            200,
            blk_hash,
            &[dep_a, dep_a],
        ),
        Err(WhirSettlementError::DuplicateDepositReceipt(dep_a))
    );

    // Balance mutation changes balances_root and state_root
    book.credit_available(bob, prop, 1).unwrap();
    let r3 = CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
        &book,
        AdmissionNetwork::Regtest,
        genesis,
        200,
        blk_hash,
        &[dep_a, dep_b],
    )
    .expect("state root r3");
    assert_ne!(r1.balances_root, r3.balances_root);
    assert_ne!(r1.state_root(), r3.state_root());
    assert_eq!(r1.channels_root, r3.channels_root);
}

#[test]
fn whir_settlement_statement_validates_honest_and_rejects_adversarial_controls() {
    // Qualification flags must all remain explicitly false (verified at compile time).
    const {
        assert!(!QUALIFICATION_FULL_REFERENCE_PARITY);
        assert!(!QUALIFICATION_TRANSITION_PROOF_COMPLETE);
        assert!(!QUALIFICATION_CONSENSUS_READY);
        assert!(!QUALIFICATION_CUSTODY_AUTHORIZED);
        assert!(!QUALIFICATION_BITVM3_ONCHAIN_VERIFIED);
    }

    let prev = [0x10; 32];
    let next = [0x20; 32];
    let segwit_vid =
        PqsbSegwitVaultId::from_witness_script(&build_canonical_p2wsh_tags_witness_script(0x99))
            .unwrap();

    // 1. Honest statement passes with deterministic 32-byte digest.
    let honest = sample_statement(
        prev,
        next,
        segwit_vid.as_str().to_owned(),
        PqsbVaultProfile::SegWitP2wshTagsV1,
        true,
    );
    let d1 = honest
        .validate(203, Some(prev), Some(next))
        .expect("honest statement must validate");
    let d2 = honest
        .validate(203, Some(prev), Some(next))
        .expect("deterministic repeat");
    assert_eq!(d1, d2);
    assert_eq!(d1, honest.statement_digest());

    // 2. Fraud-halted State Oracle checkpoint rejected fail-closed.
    let mut halted = honest.clone();
    halted.state_oracle_checkpoint.fraud_halted = true;
    assert_eq!(
        halted.validate(203, Some(prev), Some(next)),
        Err(WhirSettlementError::OracleFraudHalted { oracle_epoch: 1 })
    );

    // 3. Stale State Oracle checkpoint rejected fail-closed (207 - 200 = 7 > 6).
    assert_eq!(
        honest.validate(207, Some(prev), Some(next)),
        Err(WhirSettlementError::StaleOracleCheckpoint {
            checkpoint_height: 200,
            current_height: 207,
            freshness_max_blocks: 6,
        })
    );

    // 4. Continuity mismatch on state_root_prev rejected fail-closed.
    assert!(matches!(
        honest.validate(203, Some([0x99; 32]), Some(next)),
        Err(WhirSettlementError::StateRootContinuityMismatch { .. })
    ));

    // 5. Bare Legacy PQSB (`LegacyBareV1`) rejected on timelocked unwind!
    let legacy_vid = format!("pqsb1_{}", "aa".repeat(32));
    let legacy_timelocked = sample_statement(
        prev,
        next,
        legacy_vid.clone(),
        PqsbVaultProfile::LegacyBareV1,
        true,
    );
    assert_eq!(
        legacy_timelocked.validate(203, Some(prev), Some(next)),
        Err(WhirSettlementError::TimelockedLegRequiresStandardProfile {
            profile: PqsbVaultProfile::LegacyBareV1
        })
    );
    // Non-timelocked cold sweep to LegacyBareV1 is permitted when explicitly non-timelocked.
    let legacy_cold = sample_statement(
        prev,
        next,
        legacy_vid,
        PqsbVaultProfile::LegacyBareV1,
        false,
    );
    assert!(legacy_cold.validate(203, Some(prev), Some(next)).is_ok());

    // 6. Conservation violation rejected fail-closed.
    let mut bad_cons = honest.clone();
    bad_cons.residual_sats += 1;
    assert!(matches!(
        bad_cons.validate(203, Some(prev), Some(next)),
        Err(WhirSettlementError::ConservationMismatch { .. })
    ));

    // 7. Tampered payout vector rejected via ordered_payout_vector_hash_v2 mismatch.
    let mut bad_payout = honest.clone();
    bad_payout.payouts[0].amount_sats -= 1;
    bad_payout.fee_sats += 1;
    assert!(matches!(
        bad_payout.validate(203, Some(prev), Some(next)),
        Err(WhirSettlementError::PayoutVectorHashMismatch { .. })
    ));

    // 8. Unproved CapacityBound WHIR soundness regime rejected fail-closed.
    let mut bad_regime = honest.clone();
    bad_regime.soundness_regime = WhirSoundnessRegime::CapacityBound;
    assert_eq!(
        bad_regime.validate(203, Some(prev), Some(next)),
        Err(WhirSettlementError::UnprovedSoundnessRegime)
    );
    // UniqueDecoding theorem-backed regime is accepted.
    let mut unique_regime = honest;
    unique_regime.soundness_regime = WhirSoundnessRegime::UniqueDecoding;
    assert!(unique_regime.validate(203, Some(prev), Some(next)).is_ok());
}

#[test]
fn private_signet_pays_the_full_redeemed_receipt_once() {
    use tradelayer_core::whir_state_oracle_settlement::{
        CustodyInput, PrivateSignetReceipt, RegtestSpendV2,
    };
    let mut destination = [0x11; 22];
    destination[..2].copy_from_slice(&[0, 20]);
    let input = |i: u8, sats| {
        let mut script_pubkey = [i; 34];
        script_pubkey[..2].copy_from_slice(&[0, 32]);
        CustodyInput {
            txid: [9; 32],
            vout: u32::from(i),
            sats,
            script_pubkey,
        }
    };
    let spend = RegtestSpendV2 {
        inputs: [input(1, 990_000), input(2, 10_000)],
        residual: PqsbSegwitVaultId::from_witness_script(
            &build_canonical_p2wsh_tags_witness_script(0x42),
        )
        .unwrap(),
        lock_time: 500_000_001,
        checkpoint_block: [7; 32],
    };
    let issued =
        PrivateSignetReceipt::issue(spend.inputs[0].clone(), destination, 199, [6; 32]).unwrap();
    let prev = issued.state().state_root();
    assert_eq!((issued.available(), issued.supply()), (990_000, 990_000));
    let mut redeemed = issued.clone();
    assert!(redeemed.redeem([0; 32], 200, [7; 32]).is_err());
    assert_eq!(redeemed.state().state_root(), prev);
    redeemed.redeem(issued.id(), 200, [7; 32]).unwrap();
    let next = redeemed.state().state_root();
    assert_eq!((redeemed.available(), redeemed.supply()), (0, 0));
    assert_ne!(issued.state().balances_root, redeemed.state().balances_root);
    assert_ne!(
        issued.state().deposit_receipts_root,
        redeemed.state().deposit_receipts_root
    );
    assert!(redeemed.redeem(issued.id(), 200, [7; 32]).is_err());
    assert_eq!(redeemed.state().state_root(), next);
    let mut stmt = sample_statement(
        prev,
        next,
        spend.residual.as_str().into(),
        PqsbVaultProfile::SegWitP2wshTagsV1,
        true,
    );
    stmt.payouts[0].amount_sats = 990_000;
    stmt.payouts[1] = SettlementPayoutOutputV1 {
        amount_sats: 1,
        script_pubkey: [vec![0x6a, 0x61, 0x20], issued.id().to_vec()].concat(),
    };
    stmt.residual_sats = 7499;
    stmt.ordered_payout_vector_hash_v2 = compute_ordered_payout_vector_hash_v2(&stmt.payouts);
    stmt.funding_set_root = spend.private_signet_funding_root();
    let raw = spend.unsigned_transaction(&stmt);
    let check = |r: &PrivateSignetReceipt, s: &WhirOracleSettlementStatementV1| {
        r.bind_withdrawal(&spend, s, 200, (prev, next), &spend.unsigned_transaction(s))
    };
    assert_eq!(
        check(&issued, &stmt),
        Err(WhirSettlementError::InvalidReceipt)
    );
    assert!(check(&redeemed, &stmt).is_ok());
    assert_eq!(
        spend.bind(&stmt, 200, prev, next, &raw),
        Err(WhirSettlementError::FundingMismatch)
    );
    stmt.payouts[0].amount_sats -= 1;
    stmt.residual_sats += 1;
    stmt.ordered_payout_vector_hash_v2 = compute_ordered_payout_vector_hash_v2(&stmt.payouts);
    assert_eq!(
        check(&redeemed, &stmt),
        Err(WhirSettlementError::InvalidReceipt)
    );
}

#[test]
fn custody_digest_requires_exact_unsigned_bytes_and_confirmed_prevouts() {
    use tradelayer_core::whir_state_oracle_settlement::{CustodyInput, RegtestSpendV2};
    let residual =
        PqsbSegwitVaultId::from_witness_script(&build_canonical_p2wsh_tags_witness_script(0x42))
            .unwrap();
    let mut stmt = sample_statement(
        [1; 32],
        [2; 32],
        residual.as_str().into(),
        PqsbVaultProfile::SegWitP2wshTagsV1,
        true,
    );
    let prevout = |index| {
        let mut script_pubkey = [index; 34];
        script_pubkey[..2].copy_from_slice(&[0, 32]);
        CustodyInput {
            txid: [index; 32],
            vout: u32::from(index),
            sats: 500_000,
            script_pubkey,
        }
    };
    let mut spend = RegtestSpendV2 {
        inputs: [prevout(3), prevout(4)],
        residual,
        checkpoint_block: [7; 32],
        lock_time: 500_000_001,
    };
    stmt.funding_set_root = spend.funding_root();
    let raw = spend.unsigned_transaction(&stmt);
    let check = |spend: &RegtestSpendV2, stmt: &WhirOracleSettlementStatementV1, bytes: &[u8]| {
        spend.bind(stmt, 206, [1; 32], [2; 32], bytes)
    };
    let digest = check(&spend, &stmt, &raw).unwrap();
    for i in 0..raw.len() {
        let mut altered = raw.clone();
        altered[i] ^= 1;
        assert_eq!(
            check(&spend, &stmt, &altered),
            Err(WhirSettlementError::TransactionMismatch)
        );
    }
    spend.lock_time += 1;
    assert_ne!(
        digest,
        check(&spend, &stmt, &spend.unsigned_transaction(&stmt)).unwrap()
    );
    spend.lock_time -= 1;
    spend.checkpoint_block[0] ^= 1;
    assert_ne!(digest, check(&spend, &stmt, &raw).unwrap());
    spend.inputs[0].sats += 1;
    spend.inputs[1].sats -= 1;
    assert_eq!(
        check(&spend, &stmt, &raw),
        Err(WhirSettlementError::FundingMismatch)
    );
    stmt.funding_set_root = spend.funding_root();
    assert_ne!(digest, check(&spend, &stmt, &raw).unwrap());
    stmt.state_oracle_checkpoint.oracle_mode = StateOracleMode::SingleAttestorTransitional;
    assert_eq!(
        check(&spend, &stmt, &raw),
        Err(WhirSettlementError::InvalidCustodyPolicy)
    );
}

#[test]
fn general_signet_multi_holder_block_and_partial_withdrawal_conservation() {
    use tradelayer_core::whir_state_oracle_settlement::{
        compute_block_tx_batch_digest, compute_redemption_event_v2, CustodyInput, GeneralBlockTx,
        GeneralSignetTxOp, PrivateSignetGeneralBook, RegtestSpendV2,
    };

    let make_p2wpkh = |tag: u8| {
        let mut s = [tag; 22];
        s[..2].copy_from_slice(&[0, 20]);
        s
    };
    let alice = make_p2wpkh(0x11);
    let bob = make_p2wpkh(0x22);
    let carol = make_p2wpkh(0x33);
    let input = |i: u8, sats| {
        let mut script_pubkey = [i; 34];
        script_pubkey[..2].copy_from_slice(&[0, 32]);
        CustodyInput {
            txid: [9; 32],
            vout: u32::from(i),
            sats,
            script_pubkey,
        }
    };
    let spend = RegtestSpendV2 {
        inputs: [input(1, 990_000), input(2, 10_000)],
        residual: PqsbSegwitVaultId::from_witness_script(
            &build_canonical_p2wsh_tags_witness_script(0x42),
        )
        .unwrap(),
        lock_time: 500_000_001,
        checkpoint_block: [0x22; 32],
    };

    let mut book =
        PrivateSignetGeneralBook::issue_deposit(spend.inputs[0].clone(), alice, 117, [0x11; 32])
            .expect("issue initial deposit");
    let receipt_id = book.deposit_receipt_id();
    let prev_root = book.state().state_root();
    assert_eq!(book.supply(), 990_000);
    assert_eq!(book.available_for_p2wpkh(&alice), 990_000);
    assert_eq!(book.available_for_p2wpkh(&bob), 0);

    // Block 118: coinbase (non_tl), ordinary BTC tx (non_tl), Alice -> Bob SEND 300k, Alice partial REDEEM 400k.
    let txs = vec![
        GeneralBlockTx {
            txid_display: [0xa0; 32],
            op: GeneralSignetTxOp::NonTl,
        },
        GeneralBlockTx {
            txid_display: [0xa1; 32],
            op: GeneralSignetTxOp::NonTl,
        },
        GeneralBlockTx {
            txid_display: [0xa2; 32],
            op: GeneralSignetTxOp::Send {
                sender: alice,
                recipient: bob,
                amount_sats: 300_000,
            },
        },
        GeneralBlockTx {
            txid_display: [0xa3; 32],
            op: GeneralSignetTxOp::Redeem {
                holder: alice,
                receipt_id,
                amount_sats: 400_000,
            },
        },
    ];
    let expected_batch = compute_block_tx_batch_digest(&txs).unwrap();
    let applied = book
        .apply_general_block(118, [0x22; 32], &txs)
        .expect("apply multi-holder partial-redemption block");
    assert_eq!(applied.block_tx_batch_digest, expected_batch);
    assert_eq!(book.available_for_p2wpkh(&alice), 290_000);
    assert_eq!(book.available_for_p2wpkh(&bob), 300_000);
    assert_eq!(book.available_for_p2wpkh(&carol), 0);
    assert_eq!(book.supply(), 590_000);
    assert_eq!(book.book().available_balances().len(), 2);
    let event = compute_redemption_event_v2(receipt_id, [0xa3; 32], prev_root, 400_000);
    assert_eq!(applied.redemption_event, Some(event));
    assert_eq!(applied.withdrawal_holder, Some(alice));
    assert_eq!(applied.withdrawal_amount_sats, 400_000);

    let next_root = applied.post_state.state_root();
    let mut stmt = sample_statement(
        prev_root,
        next_root,
        spend.residual.as_str().into(),
        PqsbVaultProfile::SegWitP2wshTagsV1,
        true,
    );
    stmt.state_oracle_checkpoint.checkpoint_height = 118;
    stmt.expiry_height = 130;
    // Partial withdrawal: 400,000 sat to Alice + 1 sat event marker + 597,499 sat residual (590,000 backing + 7,499 guardian change) + 2,500 fee = 1,000,000!
    stmt.payouts = vec![
        SettlementPayoutOutputV1 {
            amount_sats: 400_000,
            script_pubkey: alice.to_vec(),
        },
        SettlementPayoutOutputV1 {
            amount_sats: 1,
            script_pubkey: [vec![0x6a, 0x61, 0x20], event.to_vec()].concat(),
        },
    ];
    stmt.residual_sats = 597_499;
    stmt.ordered_payout_vector_hash_v2 = compute_ordered_payout_vector_hash_v2(&stmt.payouts);
    stmt.funding_set_root = spend.private_signet_funding_root();
    let raw = spend.unsigned_transaction(&stmt);

    // Valid within freshness window (live tips 118..=124).
    assert!(book
        .bind_general_withdrawal(&spend, &stmt, 118, (prev_root, next_root), &raw)
        .is_ok());
    assert!(book
        .bind_general_withdrawal(&spend, &stmt, 120, (prev_root, next_root), &raw)
        .is_ok());
    assert!(book
        .bind_general_withdrawal(&spend, &stmt, 124, (prev_root, next_root), &raw)
        .is_ok());

    // Stale live tip (125 - 118 = 7 > 6) refused!
    assert_eq!(
        book.bind_general_withdrawal(&spend, &stmt, 125, (prev_root, next_root), &raw),
        Err(WhirSettlementError::StaleOracleCheckpoint {
            checkpoint_height: 118,
            current_height: 125,
            freshness_max_blocks: 6,
        })
    );

    // Overpaying withdrawal above burned amount refused!
    let mut overpay = stmt.clone();
    overpay.payouts[0].amount_sats = 400_001;
    overpay.residual_sats = 597_498;
    overpay.ordered_payout_vector_hash_v2 = compute_ordered_payout_vector_hash_v2(&overpay.payouts);
    assert_eq!(
        book.bind_general_withdrawal(
            &spend,
            &overpay,
            118,
            (prev_root, next_root),
            &spend.unsigned_transaction(&overpay)
        ),
        Err(WhirSettlementError::InvalidReceipt)
    );

    // Negative block controls: duplicate txid, insufficient balance, fee sink conservation.
    let mut bad_book = book.clone();
    assert!(bad_book
        .apply_general_block(
            119,
            [0x33; 32],
            &[
                GeneralBlockTx {
                    txid_display: [0xb0; 32],
                    op: GeneralSignetTxOp::NonTl,
                },
                GeneralBlockTx {
                    txid_display: [0xb0; 32],
                    op: GeneralSignetTxOp::NonTl,
                },
            ]
        )
        .is_err());
    assert!(bad_book
        .apply_general_block(
            119,
            [0x33; 32],
            &[
                GeneralBlockTx {
                    txid_display: [0xb0; 32],
                    op: GeneralSignetTxOp::NonTl,
                },
                GeneralBlockTx {
                    txid_display: [0xb1; 32],
                    op: GeneralSignetTxOp::Send {
                        sender: alice,
                        recipient: carol,
                        amount_sats: 290_001,
                    },
                },
            ]
        )
        .is_err());

    // Subsequent block with FeeSink + full burn of Bob's balance removes Bob's row cleanly!
    let block119 = book
        .apply_general_block(
            119,
            [0x33; 32],
            &[
                GeneralBlockTx {
                    txid_display: [0xc0; 32],
                    op: GeneralSignetTxOp::NonTl,
                },
                GeneralBlockTx {
                    txid_display: [0xc1; 32],
                    op: GeneralSignetTxOp::FeeSink {
                        sender: alice,
                        amount_sats: 10_000,
                    },
                },
                GeneralBlockTx {
                    txid_display: [0xc2; 32],
                    op: GeneralSignetTxOp::Redeem {
                        holder: bob,
                        receipt_id,
                        amount_sats: 300_000,
                    },
                },
            ],
        )
        .expect("block 119 fee sink + Bob full redeem");
    assert_eq!(book.available_for_p2wpkh(&alice), 280_000);
    assert_eq!(book.available_for_p2wpkh(&bob), 0);
    assert_eq!(book.book().available_balances().len(), 1);
    assert_eq!(book.fee_sink(), 10_000);
    assert_eq!(book.supply(), 290_000);
    assert_eq!(block119.withdrawal_holder, Some(bob));
    assert_eq!(block119.withdrawal_amount_sats, 300_000);
}

#[test]
fn testnet_multi_depositor_clearing_session_pnl_sweep_and_standard_relay_withdrawal() {
    use tradelayer_core::whir_state_oracle_settlement::{
        run_tradelayer_clearing_session, ClearingTradeSpec, CustodyInput, GeneralBlockTx,
        GeneralSignetTxOp, PrivateSignetGeneralBook, RegtestSpendV2,
    };

    let vault =
        PqsbSegwitVaultId::from_witness_script(&build_canonical_p2wsh_tags_witness_script(0x51))
            .unwrap();
    let residual =
        PqsbSegwitVaultId::from_witness_script(&build_canonical_p2wsh_tags_witness_script(0x52))
            .unwrap();
    let deposit = CustodyInput {
        txid: [0x91; 32],
        vout: 0,
        sats: 990_000,
        script_pubkey: vault.p2wsh_script_pubkey(),
    };
    let guardian = CustodyInput {
        txid: [0x91; 32],
        vout: 2,
        sats: 10_000,
        script_pubkey: [0x00, 0x20]
            .into_iter()
            .chain([0x92; 32])
            .collect::<Vec<_>>()
            .try_into()
            .unwrap(),
    };
    let alice: [u8; 22] = [0x00, 0x14]
        .into_iter()
        .chain([0xaa; 20])
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let bob: [u8; 22] = [0x00, 0x14]
        .into_iter()
        .chain([0xbb; 20])
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let carol: [u8; 22] = [0x00, 0x14]
        .into_iter()
        .chain([0xcc; 20])
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();

    // 1. Live simulated 3-depositor TL-BTC UTXO receipts totaling 990,000 sats.
    let depositors = [(alice, 400_000), (bob, 400_000), (carol, 190_000)];
    let mut book = PrivateSignetGeneralBook::issue_multi_depositor(
        deposit.clone(),
        &depositors,
        117,
        [0x11; 32],
    )
    .expect("issue 3-depositor TL-BTC receipts");
    let receipt_id = book.deposit_receipt_id();
    let prev_root = book.state().state_root();
    assert_eq!(book.supply(), 990_000);
    assert_eq!(book.available_for_p2wpkh(&alice), 400_000);
    assert_eq!(book.available_for_p2wpkh(&bob), 400_000);
    assert_eq!(book.available_for_p2wpkh(&carol), 190_000);

    // 2. Execute multi-depositor trading, closing & PnL booking on the REAL TradeLayer EconomicState clearing engine!
    let trades = [
        ClearingTradeSpec {
            contract_id: 1,
            long_holder: alice,
            short_holder: bob,
            open_price: 10,
            close_price: 12,
            qty_contracts: 1,
            notional_sats: 100_000,
        },
        ClearingTradeSpec {
            contract_id: 1,
            long_holder: carol,
            short_holder: bob,
            open_price: 12,
            close_price: 13,
            qty_contracts: 1,
            notional_sats: 100_000,
        },
    ];
    let clearing = run_tradelayer_clearing_session(&depositors, &trades)
        .expect("real EconomicState clearing session");
    assert_eq!(clearing.total_supply_atoms, 990_000);
    assert_eq!(clearing.protocol_fee_atoms, 20_000);
    assert_eq!(clearing.open_positions_after_close, 0);
    assert_eq!(clearing.locked_margin_after_close, 0);
    assert_eq!(clearing.unfunded_loss_atoms, 0);
    assert_eq!(clearing.final_balances[&alice], 595_000);
    assert_eq!(clearing.final_balances[&carol], 285_000);
    assert_eq!(clearing.final_balances[&bob], 90_000);
    assert_eq!(clearing.realized_pnl_by_account[&alice], 195_000);
    assert_eq!(clearing.realized_pnl_by_account[&carol], 95_000);
    assert_eq!(clearing.realized_pnl_by_account[&bob], -310_000);

    // 3. Apply clearing settlements + winner Alice's full PnL-sweeping redemption (595,000 > 400k deposit!).
    let applied = book
        .apply_general_block(
            118,
            [0x22; 32],
            &[
                GeneralBlockTx {
                    txid_display: [0xa0; 32],
                    op: GeneralSignetTxOp::NonTl,
                },
                GeneralBlockTx {
                    txid_display: [0xa1; 32],
                    op: GeneralSignetTxOp::ClearingSettle {
                        contract_id: 1,
                        long_holder: alice,
                        short_holder: bob,
                        open_price: 10,
                        close_price: 12,
                        qty_contracts: 1,
                        notional_sats: 100_000,
                    },
                },
                GeneralBlockTx {
                    txid_display: [0xa2; 32],
                    op: GeneralSignetTxOp::ClearingSettle {
                        contract_id: 1,
                        long_holder: carol,
                        short_holder: bob,
                        open_price: 12,
                        close_price: 13,
                        qty_contracts: 1,
                        notional_sats: 100_000,
                    },
                },
                GeneralBlockTx {
                    txid_display: [0xa3; 32],
                    op: GeneralSignetTxOp::Redeem {
                        holder: alice,
                        receipt_id,
                        amount_sats: 595_000,
                    },
                },
            ],
        )
        .expect("apply clearing settlements + winner PnL sweep");

    // Exact 1-satoshi parity between EconomicState clearing engine and general book post-sweep!
    assert_eq!(book.available_for_p2wpkh(&alice), 0);
    assert_eq!(
        book.available_for_p2wpkh(&carol),
        u128::from(clearing.final_balances[&carol])
    );
    assert_eq!(
        book.available_for_p2wpkh(&bob),
        u128::from(clearing.final_balances[&bob])
    );
    assert_eq!(book.fee_sink(), u128::from(clearing.protocol_fee_atoms));
    assert_eq!(book.supply(), 395_000);
    let event = applied.redemption_event.expect("winner redemption event");
    let next_root = book.state().state_root();

    // 4. Bind mempool-standard 209-byte SegWit withdrawal (0-sat OP_RETURN PUSH32 <event> marker).
    let spend = RegtestSpendV2 {
        inputs: [deposit, guardian],
        residual: residual.clone(),
        checkpoint_block: [0x22; 32],
        lock_time: 500_000_777,
    };
    let mut std_marker = vec![0x6a, 0x20];
    std_marker.extend_from_slice(&event);
    let payouts = vec![
        SettlementPayoutOutputV1 {
            amount_sats: 595_000,
            script_pubkey: alice.to_vec(),
        },
        SettlementPayoutOutputV1 {
            amount_sats: 0,
            script_pubkey: std_marker,
        },
    ];
    let stmt = WhirOracleSettlementStatementV1 {
        state_oracle_checkpoint: StateOracleCheckpointV1 {
            oracle_epoch: 1,
            state_root_prev: prev_root,
            state_root_next: next_root,
            oracle_mode: StateOracleMode::MultiAttestorQuorum,
            oracle_quorum_id: "tl-oracle-quorum-2of3-v1".to_owned(),
            attestation_root: [0x44; 32],
            checkpoint_height: 118,
            freshness_max_blocks: 6,
            fraud_halted: false,
        },
        funding_set_root: spend.private_signet_funding_root(),
        funding_total_sats: 1_000_000,
        ordered_payout_vector_hash_v2: compute_ordered_payout_vector_hash_v2(&payouts),
        payouts,
        residual_vault_id: residual.as_str().to_owned(),
        residual_profile: PqsbVaultProfile::SegWitP2wshTagsV1,
        residual_sats: 402_500,
        fee_sats: 2_500,
        expiry_height: 130,
        timelocked_unwind: true,
        whir_program_id: "shz/espresso-release-pqgc05/v1".to_owned(),
        soundness_regime: WhirSoundnessRegime::JohnsonBound,
    };
    let raw_unsigned = spend.unsigned_transaction(&stmt);
    assert_eq!(raw_unsigned.len(), 209);
    let digest = book
        .bind_standard_relay_withdrawal(&spend, &stmt, 120, (prev_root, next_root), &raw_unsigned)
        .expect("valid standard-relay winner PnL sweep withdrawal");
    assert_ne!(digest, [0; 32]);

    // Refusal control: old non-standard OP_RETURN OP_NOP marker rejected by standard-relay binder!
    let mut nonstd = stmt.clone();
    let mut bad_marker = vec![0x6a, 0x61, 0x20];
    bad_marker.extend_from_slice(&event);
    nonstd.payouts[1] = SettlementPayoutOutputV1 {
        amount_sats: 1,
        script_pubkey: bad_marker,
    };
    nonstd.residual_sats = 402_499;
    nonstd.ordered_payout_vector_hash_v2 = compute_ordered_payout_vector_hash_v2(&nonstd.payouts);
    assert_eq!(
        book.bind_standard_relay_withdrawal(
            &spend,
            &nonstd,
            120,
            (prev_root, next_root),
            &spend.unsigned_transaction(&nonstd)
        ),
        Err(WhirSettlementError::InvalidReceipt)
    );

    // Refusal control: 0-sat non-OP_RETURN payout still strictly rejected!
    let mut zero_p2wpkh = stmt.clone();
    zero_p2wpkh.payouts[0].amount_sats = 0;
    zero_p2wpkh.residual_sats = 997_500;
    zero_p2wpkh.ordered_payout_vector_hash_v2 =
        compute_ordered_payout_vector_hash_v2(&zero_p2wpkh.payouts);
    assert!(matches!(
        zero_p2wpkh.validate(120, Some(prev_root), Some(next_root)),
        Err(WhirSettlementError::InvalidPayoutOutput { index: 0, .. })
    ));
}
