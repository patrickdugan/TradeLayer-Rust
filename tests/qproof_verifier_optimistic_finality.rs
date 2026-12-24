//! Integration tests for TL-QPROOF-VERIFIER-02:
//! - Registry integration of `ZkSystem::QproofChannel` (v1) alongside existing `ZkSystem::Nova`
//! - Pinned `verifier_version` dispatch enforcement (`ZkVerifier::verify_versioned`)
//! - Explicit distinction between `ActualCryptographic`, `MockOnly`, and `ReceiptReplayOnly`
//! - `ZkVerifierRegistryDispatcher` fail-closed availability gating (`VerifierUnavailable`)
//! - `OptimisticChannelFinalityEngine` registration, snapshot roundtrip, and fail-closed invariants.

use tradelayer_core::admission::AdmissionNetwork;
use tradelayer_core::ledger::{AccountId, PropertyId, TxId};
use tradelayer_core::qproof_channel_auth::{
    QproofChannelArm, LMOTS_TYPE_SHA256_N32_W8, LMS_PUBKEY_BYTES, LMS_TYPE_SHA256_M32_H5,
};
use tradelayer_core::qproof_optimistic_finality::{
    OptimisticChannelFinalityEngine, OptimisticFinalityError,
    OPTIMISTIC_FINALITY_PRODUCTION_QUALIFIED, OPTIMISTIC_FINALITY_PUBLIC_CHAIN_QUALIFIED,
};
use tradelayer_core::registry::{Registry, RegistryAction, RegistryError, RegistryTx};
use tradelayer_core::zk_qproof_adapter::{
    check_qproof_channel_key, registry_inventory, QproofChannelProofBlobV1,
    QproofChannelVerifyingKeyV1, ZkQproofChannelAdapter, ZkVerifierRegistryDispatcher,
    QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT, QPROOF_CHANNEL_VERIFIER_VERSION, QPROOF_CHANNEL_VK_LEN,
};
use tradelayer_core::zk_verify::{
    binding_element, program_id_of_ext, MockZkVerifier, RecordedZkVerifier, VerifierAssuranceKind,
    ZkBindingContext, ZkBlockBudget, ZkEffect, ZkFeePolicy, ZkNovaAdapter, ZkOutcome, ZkProgramExt,
    ZkReject, ZkRejectReason, ZkSystem, ZkVerifier, ZkVerifyPayload, ZK_REASON_VERIFIED,
    ZK_TX_TYPE,
};

fn acc(s: &str) -> AccountId {
    AccountId::try_from(s).expect("account")
}

fn txid(b: u8) -> TxId {
    TxId::from_bytes([b; 32])
}

fn sample_lms_pubkey(seed: u8) -> [u8; LMS_PUBKEY_BYTES] {
    let mut pk = [seed; LMS_PUBKEY_BYTES];
    pk[0..4].copy_from_slice(&LMS_TYPE_SHA256_M32_H5.to_be_bytes());
    pk[4..8].copy_from_slice(&LMOTS_TYPE_SHA256_N32_W8.to_be_bytes());
    pk
}

fn sample_vk(arm: QproofChannelArm) -> QproofChannelVerifyingKeyV1 {
    QproofChannelVerifyingKeyV1 {
        arm,
        lms_pubkey_a: sample_lms_pubkey(0x11),
        lms_pubkey_b: sample_lms_pubkey(0x22),
        shadow_authority_id: [0x33; 32],
        policy_id: [0x44; 32],
    }
}

fn fresh_zk_registry() -> Registry {
    let admin = acc("tl_admin");
    let sink = acc("tl_sink");
    let mut reg = Registry::new_zk_verify_v1(
        admin.clone(),
        ZkFeePolicy {
            property: PropertyId::try_from(1).unwrap(),
            amount_atoms: 0,
            sink,
        },
    );
    reg.apply(RegistryTx {
        txid: txid(1),
        actor: admin,
        height: 1,
        action: RegistryAction::Activate {
            types: vec![ZK_TX_TYPE],
            code_hash: [0x36; 32],
        },
    })
    .unwrap();
    reg
}

#[test]
fn qproof_channel_vk_validation_and_registry_snapshot_roundtrip() {
    const _: () = assert!(!OPTIMISTIC_FINALITY_PRODUCTION_QUALIFIED);
    const _: () = assert!(!OPTIMISTIC_FINALITY_PUBLIC_CHAIN_QUALIFIED);

    let vk = sample_vk(QproofChannelArm::TaprootQproofV1);
    let raw = vk.encode();
    assert_eq!(raw.len(), QPROOF_CHANNEL_VK_LEN);
    assert_eq!(QproofChannelVerifyingKeyV1::decode(&raw).unwrap(), vk);
    assert!(check_qproof_channel_key(&raw, QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT).is_ok());

    // Wrong layout or corrupted magic / LMS header MUST fail closed.
    assert_eq!(
        check_qproof_channel_key(&raw, 2),
        Err(ZkReject::MalformedKey)
    );
    let mut bad_magic = raw.clone();
    bad_magic[0] = b'X';
    assert_eq!(
        QproofChannelVerifyingKeyV1::decode(&bad_magic),
        Err(ZkReject::MalformedKey)
    );
    let mut bad_lms = raw.clone();
    bad_lms[9] = 0xff;
    assert_eq!(
        QproofChannelVerifyingKeyV1::decode(&bad_lms),
        Err(ZkReject::MalformedKey)
    );

    // Register in Registry, confirm Stark remains reserved, and verify snapshot roundtrip!
    let mut reg = fresh_zk_registry();
    let ext = ZkProgramExt {
        z0_pins: Vec::new(),
        statement_key: vec![1],
    };
    let pid = program_id_of_ext(
        ZkSystem::QproofChannel,
        &raw,
        QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT,
        ZkEffect::ChannelTransitionAuth,
        QPROOF_CHANNEL_VERIFIER_VERSION,
        50,
        &ext,
    );
    reg.apply(RegistryTx {
        txid: txid(2),
        actor: acc("tl_admin"),
        height: 2,
        action: RegistryAction::RegisterZkProgram {
            system: ZkSystem::QproofChannel,
            program_id: pid,
            key_bytes: raw.clone(),
            public_input_layout: QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT,
            effect: ZkEffect::ChannelTransitionAuth,
            verifier_version: QPROOF_CHANNEL_VERIFIER_VERSION,
            max_verify_ms: 50,
            ext: ext.clone(),
        },
    })
    .unwrap();

    // Stark MUST still be rejected as ZkSystemReserved.
    let stark_err = reg
        .apply(RegistryTx {
            txid: txid(3),
            actor: acc("tl_admin"),
            height: 2,
            action: RegistryAction::RegisterZkProgram {
                system: ZkSystem::Stark,
                program_id: [0x99; 32],
                key_bytes: vec![1, 2, 3],
                public_input_layout: 2,
                effect: ZkEffect::StatementReceipt,
                verifier_version: 1,
                max_verify_ms: 10,
                ext: ZkProgramExt::default(),
            },
        })
        .unwrap_err();
    assert!(matches!(stark_err, RegistryError::ZkSystemReserved));

    // Snapshot encode + decode preserves QproofChannel program & ChannelTransitionAuth effect.
    let snap = reg.snapshot_bytes().unwrap();
    let restored = Registry::from_snapshot_bytes(&snap, &acc("tl_admin")).unwrap();
    let prog = restored.zk_program(&pid).expect("restored qproof program");
    assert_eq!(prog.system, ZkSystem::QproofChannel);
    assert_eq!(prog.effect, ZkEffect::ChannelTransitionAuth);
    assert_eq!(prog.verifier_version, QPROOF_CHANNEL_VERIFIER_VERSION);
    assert_eq!(prog.key_bytes, raw);
    assert_eq!(prog.ext, ext);
}

#[test]
fn registry_enforces_verifier_version_and_availability_fail_closed() {
    let mut reg = fresh_zk_registry();
    let vk = sample_vk(QproofChannelArm::SegWitQproofV1);
    let raw_vk = vk.encode();
    let ext = ZkProgramExt {
        z0_pins: Vec::new(),
        statement_key: vec![1],
    };

    // Register a v2 program (which v1 ZkQproofChannelAdapter does NOT support).
    let pid_v2 = program_id_of_ext(
        ZkSystem::QproofChannel,
        &raw_vk,
        QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT,
        ZkEffect::ChannelTransitionAuth,
        2,
        50,
        &ext,
    );
    reg.apply(RegistryTx {
        txid: txid(10),
        actor: acc("tl_admin"),
        height: 2,
        action: RegistryAction::RegisterZkProgram {
            system: ZkSystem::QproofChannel,
            program_id: pid_v2,
            key_bytes: raw_vk.clone(),
            public_input_layout: QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT,
            effect: ZkEffect::ChannelTransitionAuth,
            verifier_version: 2,
            max_verify_ms: 50,
            ext: ext.clone(),
        },
    })
    .unwrap();

    // Also register a valid v1 program to test VerifierUnavailable.
    let pid_v1 = program_id_of_ext(
        ZkSystem::QproofChannel,
        &raw_vk,
        QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT,
        ZkEffect::ChannelTransitionAuth,
        1,
        50,
        &ext,
    );
    reg.apply(RegistryTx {
        txid: txid(11),
        actor: acc("tl_admin"),
        height: 2,
        action: RegistryAction::RegisterZkProgram {
            system: ZkSystem::QproofChannel,
            program_id: pid_v1,
            key_bytes: raw_vk,
            public_input_layout: QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT,
            effect: ZkEffect::ChannelTransitionAuth,
            verifier_version: 1,
            max_verify_ms: 50,
            ext,
        },
    })
    .unwrap();

    let ctx = ZkBindingContext {
        genesis: [0x55; 32],
        anchor: [0x66; 32],
    };
    let actor = acc("tl_alice");
    let dummy_blob = QproofChannelProofBlobV1 {
        sig_a: vec![0u8; 1292],
        sig_b: vec![0u8; 1292],
        tap_openings: None,
    }
    .encode_zk_envelope()
    .unwrap();

    let mut dispatcher = ZkVerifierRegistryDispatcher::new();
    let mut budget = ZkBlockBudget::default();

    // Wrong verifier version (v2 dispatched against v1 adapter) -> UnsupportedVersion!
    let bind_v2 = binding_element(&ctx, &actor, 100, &pid_v2);
    let out_v2 = reg
        .record_zk_verify(
            txid(12),
            &actor,
            5,
            &ZkVerifyPayload {
                system: ZkSystem::QproofChannel.code(),
                program_id: pid_v2,
                public_inputs: vec![bind_v2, [0xaa; 32], [0xbb; 32]],
                proof: dummy_blob.clone(),
                expiry: 100,
            },
            &ctx,
            &mut budget,
            &dispatcher,
        )
        .unwrap();
    assert_eq!(
        out_v2,
        ZkOutcome::Rejected(ZkRejectReason::Verifier(ZkReject::UnsupportedVersion))
    );

    // Unavailable verifier -> VerifierUnavailable!
    dispatcher.qproof_channel_enabled = false;
    let bind_v1 = binding_element(&ctx, &actor, 100, &pid_v1);
    let out_unavail = reg
        .record_zk_verify(
            txid(13),
            &actor,
            5,
            &ZkVerifyPayload {
                system: ZkSystem::QproofChannel.code(),
                program_id: pid_v1,
                public_inputs: vec![bind_v1, [0xaa; 32], [0xbb; 32]],
                proof: dummy_blob.clone(),
                expiry: 100,
            },
            &ctx,
            &mut budget,
            &dispatcher,
        )
        .unwrap();
    assert_eq!(
        out_unavail,
        ZkOutcome::Rejected(ZkRejectReason::Verifier(ZkReject::VerifierUnavailable))
    );

    // Re-enabled verifier -> executes actual LMS crypto & rejects bogus all-zero proof!
    dispatcher.qproof_channel_enabled = true;
    let out_invalid = reg
        .record_zk_verify(
            txid(14),
            &actor,
            5,
            &ZkVerifyPayload {
                system: ZkSystem::QproofChannel.code(),
                program_id: pid_v1,
                public_inputs: vec![bind_v1, [0xaa; 32], [0xbb; 32]],
                proof: dummy_blob,
                expiry: 100,
            },
            &ctx,
            &mut budget,
            &dispatcher,
        )
        .unwrap();
    assert_eq!(
        out_invalid,
        ZkOutcome::Rejected(ZkRejectReason::Verifier(ZkReject::InvalidProof))
    );
    assert_eq!(reg.zk_receipts().len(), 0);
}

#[test]
fn assurance_kind_distinguishes_actual_vs_mock_vs_receipt_replay_and_inventory() {
    assert_eq!(
        ZkNovaAdapter.assurance_kind(),
        VerifierAssuranceKind::ActualCryptographic
    );
    assert_eq!(
        ZkQproofChannelAdapter.assurance_kind(),
        VerifierAssuranceKind::ActualCryptographic
    );
    assert_eq!(
        ZkVerifierRegistryDispatcher::new().assurance_kind(),
        VerifierAssuranceKind::ActualCryptographic
    );
    assert_eq!(
        MockZkVerifier::new().assurance_kind(),
        VerifierAssuranceKind::MockOnly
    );
    assert_eq!(
        RecordedZkVerifier::from_reason(ZK_REASON_VERIFIED).assurance_kind(),
        VerifierAssuranceKind::ReceiptReplayOnly
    );
    assert!(VerifierAssuranceKind::ActualCryptographic.is_authoritative());
    assert!(!VerifierAssuranceKind::MockOnly.is_authoritative());
    assert!(!VerifierAssuranceKind::ReceiptReplayOnly.is_authoritative());

    let inv = registry_inventory();
    assert!(inv.len() >= 8);
    let authorized: Vec<&str> = inv
        .iter()
        .filter(|e| e.can_authorize_final_channel_settlement)
        .map(|e| e.backend_id)
        .collect();
    assert_eq!(
        authorized,
        vec![
            "zk_qproof_channel_v1",
            "zk_whir_channel_v1",
            "zk_whir_channel_batch_v1"
        ]
    );

    // Engine initializes cleanly and rejects unknown transition finalization cleanly.
    let mut engine = OptimisticChannelFinalityEngine::new(
        AdmissionNetwork::Regtest,
        [0x01; 32],
        [0x02; 32],
        acc("tl_admin"),
        acc("tl_fees"),
    )
    .unwrap();
    let pid = engine
        .register_qproof_program(
            2,
            &sample_vk(QproofChannelArm::TaprootQproofV1),
            QPROOF_CHANNEL_VERIFIER_VERSION,
            50,
        )
        .unwrap();
    assert!(engine.zk_registry().zk_program(&pid).is_some());
    assert_eq!(engine.pending_count(), 0);
    assert_eq!(engine.status_counts(), (0, 0, 0, 0));

    let err = engine
        .finalize_with_proof(
            tradelayer_core::qproof_optimistic_finality::FinalizeProofRequest {
                transition_txid: [0x77; 32],
                proof_txid: [0x88; 32],
                actor: &acc("tl_alice"),
                current_height: 10,
                block_hash: [0x03; 32],
                submitted_verifier_version: 1,
                submitted_transition_digest: [0xaa; 32],
                expected_hook_digest: [0xbb; 32],
                proof_envelope: &[],
            },
            &ZkVerifierRegistryDispatcher::new(),
        )
        .unwrap_err();
    assert!(matches!(
        err,
        OptimisticFinalityError::TransitionNotFound(_)
    ));
}
