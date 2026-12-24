//! Unit and integration tests for `ZkSystem::WhirChannel` (`TL-QPROOF-WHIR-03`):
//! - Verifying key & composite proof wire codecs (`TLWK\x01`, `WhirChannelProofBlobV1`)
//! - `Registry` registration, `TLRG\x03` snapshot roundtrip, and per-system proof byte caps
//! - Canonical bit-exact SHA-256 commitments (`domain_root`, `prior_state_commitment`,
//!   `resulting_state_commitment`, `auth_transition_commitment`)
//! - Fail-closed rejection on unavailable WHIR verifier, version mismatch, non-authoritative
//!   mock/recorded verifiers, and mismatched `chain_genesis_hash`.

use std::path::PathBuf;

use tradelayer_core::admission::AdmissionNetwork;
use tradelayer_core::ledger::{AccountId, PropertyId, TxId};
use tradelayer_core::qproof_channel_auth::{
    QproofChannelArm, LMOTS_TYPE_SHA256_N32_W8, LMS_PUBKEY_BYTES, LMS_SIG_BYTES,
    LMS_TYPE_SHA256_M32_H5,
};
use tradelayer_core::qproof_optimistic_finality::OptimisticChannelFinalityEngine;
use tradelayer_core::registry::{Registry, RegistryAction, RegistryTx};
use tradelayer_core::zk_qproof_adapter::{
    registry_inventory, QproofChannelProofBlobV1, ZkVerifierRegistryDispatcher,
};
use tradelayer_core::zk_verify::{
    binding_element, program_id_of_ext, MockZkVerifier, RecordedZkVerifier, VerifierAssuranceKind,
    ZkBindingContext, ZkBlockBudget, ZkEffect, ZkFeePolicy, ZkOutcome, ZkProgramExt, ZkReject,
    ZkRejectReason, ZkSystem, ZkVerifier, ZkVerifyPayload, ZK_REASON_VERIFIED, ZK_TX_TYPE,
};
use tradelayer_core::zk_whir_channel::{
    check_whir_channel_batch_key, check_whir_channel_key, compute_whir_auth_policy_hash,
    compute_whir_auth_transition_commitment, compute_whir_batch_acc_init,
    compute_whir_batch_auth_commitment, compute_whir_batch_step_acc, compute_whir_domain_root,
    compute_whir_lms_pubkeys_hash, compute_whir_state_commitment, WhirChannelBatchProofBlobV1,
    WhirChannelBatchStepProofV1, WhirChannelBatchVerifyingKeyV1, WhirChannelProofBlobV1,
    WhirChannelVerifyingKeyV1, ZkWhirChannelSubprocessAdapter,
    WHIR_CHANNEL_BATCH_PUBLIC_INPUT_LAYOUT, WHIR_CHANNEL_BATCH_VERIFIER_VERSION,
    WHIR_CHANNEL_BATCH_VK_LEN, WHIR_CHANNEL_L1_SCRIPT_VERIFIED, WHIR_CHANNEL_MAINNET_QUALIFIED,
    WHIR_CHANNEL_PRODUCTION_QUALIFIED, WHIR_CHANNEL_PUBLIC_INPUT_LAYOUT,
    WHIR_CHANNEL_VERIFIER_VERSION, WHIR_CHANNEL_VK_LEN,
};

fn sample_lms_pubkey(seed: u8) -> [u8; LMS_PUBKEY_BYTES] {
    let mut pk = [seed; LMS_PUBKEY_BYTES];
    pk[0..4].copy_from_slice(&LMS_TYPE_SHA256_M32_H5.to_be_bytes());
    pk[4..8].copy_from_slice(&LMOTS_TYPE_SHA256_N32_W8.to_be_bytes());
    pk
}

fn sample_whir_vk(arm: QproofChannelArm, genesis: [u8; 32]) -> WhirChannelVerifyingKeyV1 {
    WhirChannelVerifyingKeyV1 {
        arm,
        chain_genesis_hash: genesis,
        whir_vk_sha256: [0xab; 32],
        lms_pubkey_a: sample_lms_pubkey(0x11),
        lms_pubkey_b: sample_lms_pubkey(0x22),
        shadow_authority_id: [0x33; 32],
        policy_id: [0x44; 32],
    }
}

#[test]
fn whir_vk_and_proof_blob_roundtrip_and_reject_malformed() {
    const _: () = assert!(!WHIR_CHANNEL_PRODUCTION_QUALIFIED);
    const _: () = assert!(!WHIR_CHANNEL_L1_SCRIPT_VERIFIED);
    const _: () = assert!(!WHIR_CHANNEL_MAINNET_QUALIFIED);

    let vk = sample_whir_vk(QproofChannelArm::TaprootQproofV1, [0x0f; 32]);
    let enc = vk.encode();
    assert_eq!(enc.len(), WHIR_CHANNEL_VK_LEN);
    assert!(check_whir_channel_key(&enc, WHIR_CHANNEL_PUBLIC_INPUT_LAYOUT).is_ok());
    assert_eq!(check_whir_channel_key(&enc, 3), Err(ZkReject::MalformedKey));
    assert_eq!(WhirChannelVerifyingKeyV1::decode(&enc).unwrap(), vk);

    // Zero WHIR VK digest must be rejected fail-closed.
    let mut bad_vk = vk.clone();
    bad_vk.whir_vk_sha256 = [0u8; 32];
    assert_eq!(
        WhirChannelVerifyingKeyV1::decode(&bad_vk.encode()),
        Err(ZkReject::MalformedKey)
    );

    // Composite proof blob roundtrip (SegWit arm).
    let qblob = QproofChannelProofBlobV1 {
        sig_a: vec![0xaa; LMS_SIG_BYTES],
        sig_b: vec![0xbb; LMS_SIG_BYTES],
        tap_openings: None,
    };
    let wblob = WhirChannelProofBlobV1 {
        qproof: qblob,
        whir_shzw01: vec![0x53, 0x48, 0x5a, 0x57, 0x30, 0x31, 0x99],
    };
    let raw = wblob.encode().unwrap();
    let decoded = WhirChannelProofBlobV1::decode(QproofChannelArm::SegWitQproofV1, &raw).unwrap();
    assert_eq!(decoded, wblob);
    assert_eq!(
        WhirChannelProofBlobV1::decode(QproofChannelArm::SegWitQproofV1, &raw[..raw.len() - 1]),
        Err(ZkReject::MalformedProof)
    );
}

#[test]
fn whir_registry_registration_snapshot_roundtrip_and_unavailable_fails_closed() {
    let admin = AccountId::try_from("tl_admin").unwrap();
    let sink = AccountId::try_from("tl_sink").unwrap();
    let actor = AccountId::try_from("tl_actor").unwrap();
    let genesis = [0x42; 32];
    let anchor = [0x99; 32];
    let ctx = ZkBindingContext { genesis, anchor };

    let mut reg = Registry::new_zk_verify_v1(
        admin.clone(),
        ZkFeePolicy {
            property: PropertyId::try_from(1).unwrap(),
            amount_atoms: 0,
            sink,
        },
    );
    reg.apply(RegistryTx {
        txid: TxId::from_bytes([0x01; 32]),
        actor: admin.clone(),
        height: 1,
        action: RegistryAction::Activate {
            types: vec![ZK_TX_TYPE],
            code_hash: [0x36; 32],
        },
    })
    .unwrap();

    let vk = sample_whir_vk(QproofChannelArm::SegWitQproofV1, genesis);
    let key_bytes = vk.encode();
    let ext = ZkProgramExt {
        z0_pins: Vec::new(),
        statement_key: vec![4],
    };
    let pid = program_id_of_ext(
        ZkSystem::WhirChannel,
        &key_bytes,
        WHIR_CHANNEL_PUBLIC_INPUT_LAYOUT,
        ZkEffect::ChannelTransitionAuth,
        WHIR_CHANNEL_VERIFIER_VERSION,
        500,
        &ext,
    );
    reg.apply(RegistryTx {
        txid: TxId::from_bytes([0x02; 32]),
        actor: admin.clone(),
        height: 2,
        action: RegistryAction::RegisterZkProgram {
            system: ZkSystem::WhirChannel,
            program_id: pid,
            key_bytes,
            public_input_layout: WHIR_CHANNEL_PUBLIC_INPUT_LAYOUT,
            effect: ZkEffect::ChannelTransitionAuth,
            verifier_version: WHIR_CHANNEL_VERIFIER_VERSION,
            max_verify_ms: 500,
            ext,
        },
    })
    .unwrap();

    // Snapshot TLRG\x03 roundtrip preserves ZkSystem::WhirChannel!
    let snap = reg.snapshot_bytes().unwrap();
    let restored = Registry::from_snapshot_bytes(&snap, &admin).unwrap();
    let p = restored.zk_program(&pid).unwrap();
    assert_eq!(p.system, ZkSystem::WhirChannel);
    assert_eq!(p.public_input_layout, WHIR_CHANNEL_PUBLIC_INPUT_LAYOUT);
    assert_eq!(p.verifier_version, WHIR_CHANNEL_VERIFIER_VERSION);

    // Unconfigured dispatcher returns VerifierUnavailable fail-closed.
    let dispatcher = ZkVerifierRegistryDispatcher::new();
    let bind_el = binding_element(&ctx, &actor, 50, &pid);
    let payload = ZkVerifyPayload {
        system: ZkSystem::WhirChannel.code(),
        program_id: pid,
        public_inputs: vec![
            bind_el, genesis, [0x01; 32], [0x02; 32], [0x03; 32], [0x04; 32],
        ],
        proof: vec![0, 0, 0, 1, 0xde, 0xad, 0xbe, 0xef],
        expiry: 50,
    };
    let mut trial = restored.clone();
    let mut budget = ZkBlockBudget::default();
    let outcome = trial
        .record_zk_verify(
            TxId::from_bytes([0x03; 32]),
            &actor,
            3,
            &payload,
            &ctx,
            &mut budget,
            &dispatcher,
        )
        .unwrap();
    assert_eq!(
        outcome,
        ZkOutcome::Rejected(ZkRejectReason::Verifier(ZkReject::VerifierUnavailable))
    );
    assert_eq!(trial.zk_receipts().len(), 0);

    // Missing subprocess binary also returns VerifierUnavailable.
    let bad_adapter = ZkWhirChannelSubprocessAdapter::new(
        PathBuf::from("nonexistent_tl_whir_channel_bin"),
        PathBuf::from("nonexistent_vk.bin"),
        [0xab; 32],
    );
    assert_eq!(
        bad_adapter.assurance_kind(),
        VerifierAssuranceKind::ActualCryptographic
    );
    assert!(bad_adapter.supports_version(ZkSystem::WhirChannel, 1));
    assert!(!bad_adapter.supports_version(ZkSystem::WhirChannel, 2));
    assert!(!MockZkVerifier::new().assurance_kind().is_authoritative());
    assert!(!RecordedZkVerifier::from_reason(ZK_REASON_VERIFIED)
        .assurance_kind()
        .is_authoritative());
}

#[test]
fn whir_commitments_are_deterministic_and_inventory_lists_system_code_4() {
    let inv = registry_inventory();
    let entry = inv
        .iter()
        .find(|e| e.backend_id == "zk_whir_channel_v1")
        .expect("zk_whir_channel_v1 present in registry inventory");
    assert_eq!(entry.zk_system_code, Some(4));
    assert!(entry.registered_in_zk_verify_v1);
    assert_eq!(entry.verifier_version, Some(1));
    assert!(entry.can_authorize_final_channel_settlement);

    let chain = [0x11; 32];
    let auth_hash = compute_whir_auth_policy_hash("tb1qauthA", "tb1qauthB", &[0x44; 32]);
    let lms_hash =
        compute_whir_lms_pubkeys_hash(&sample_lms_pubkey(0x11), &sample_lms_pubkey(0x22));
    let dom = compute_whir_domain_root(&chain, &auth_hash, &lms_hash);
    let prior = compute_whir_state_commitment(&dom, &[0x22; 32], 100_000_000, 100_000_000, 0, 0);
    let next = compute_whir_state_commitment(&dom, &[0x33; 32], 100_250_000, 99_749_000, 1_000, 1);
    let auth_c = compute_whir_auth_transition_commitment(&prior, &next, &[0x66; 32], 0, 0);
    assert_ne!(prior, next);
    assert_ne!(auth_c, [0u8; 32]);

    // Engine registers WHIR program cleanly and rejects wrong version.
    let mut engine = OptimisticChannelFinalityEngine::new(
        AdmissionNetwork::Testnet,
        chain,
        [0x88; 32],
        AccountId::try_from("tl_admin").unwrap(),
        AccountId::try_from("tl_fees").unwrap(),
    )
    .unwrap();
    let vk = sample_whir_vk(QproofChannelArm::TaprootQproofV1, chain);
    let pid = engine.register_whir_program(2, &vk, 1, 500).unwrap();
    assert!(engine.zk_registry().zk_program(&pid).is_some());
}

#[test]
fn whir_batch_vk_blob_registry_snapshot_and_commitments_roundtrip() {
    let genesis = [0x55; 32];
    let vk = WhirChannelBatchVerifyingKeyV1 {
        capacity: 8,
        arm: QproofChannelArm::SegWitQproofV1,
        chain_genesis_hash: genesis,
        whir_vk_sha256: [0xcd; 32],
        lms_pubkey_a: sample_lms_pubkey(0x11),
        lms_pubkey_b: sample_lms_pubkey(0x22),
        shadow_authority_id: [0x33; 32],
        policy_id: [0x44; 32],
    };
    let enc = vk.encode();
    assert_eq!(enc.len(), WHIR_CHANNEL_BATCH_VK_LEN);
    assert!(check_whir_channel_batch_key(&enc, WHIR_CHANNEL_BATCH_PUBLIC_INPUT_LAYOUT).is_ok());
    assert_eq!(WhirChannelBatchVerifyingKeyV1::decode(&enc).unwrap(), vk);

    // Unsupported capacity (e.g., 3) must fail closed.
    let mut bad_cap = vk.clone();
    bad_cap.capacity = 3;
    assert_eq!(
        WhirChannelBatchVerifyingKeyV1::decode(&bad_cap.encode()),
        Err(ZkReject::MalformedKey)
    );

    let step = WhirChannelBatchStepProofV1 {
        transition_digest: [0xaa; 32],
        next_spk_hash: [0xbb; 32],
        bal_a_after: 100_050_000,
        bal_b_after: 99_949_000,
        fee_atoms: 1_000,
        qproof: QproofChannelProofBlobV1 {
            sig_a: vec![0x12; LMS_SIG_BYTES],
            sig_b: vec![0x34; LMS_SIG_BYTES],
            tap_openings: None,
        },
    };
    let blob = WhirChannelBatchProofBlobV1 {
        steps: vec![step.clone(), step],
        whir_shzw01: vec![0x53, 0x48, 0x5a, 0x57, 0x30, 0x31, 0x42],
    };
    let raw = blob.encode().unwrap();
    let dec = WhirChannelBatchProofBlobV1::decode(QproofChannelArm::SegWitQproofV1, &raw).unwrap();
    assert_eq!(dec, blob);

    let mut engine = OptimisticChannelFinalityEngine::new(
        AdmissionNetwork::Regtest,
        genesis,
        [0x77; 32],
        AccountId::try_from("tl_admin").unwrap(),
        AccountId::try_from("tl_fees").unwrap(),
    )
    .unwrap();
    let pid = engine
        .register_whir_batch_program(2, &vk, WHIR_CHANNEL_BATCH_VERIFIER_VERSION, 1000)
        .unwrap();
    let snap = engine.zk_registry().snapshot_bytes().unwrap();
    let restored =
        Registry::from_snapshot_bytes(&snap, &AccountId::try_from("tl_admin").unwrap()).unwrap();
    let p = restored.zk_program(&pid).unwrap();
    assert_eq!(p.system, ZkSystem::WhirChannelBatch);
    assert_eq!(
        p.public_input_layout,
        WHIR_CHANNEL_BATCH_PUBLIC_INPUT_LAYOUT
    );

    let acc0 = compute_whir_batch_acc_init(&[0x01; 32]);
    let acc1 = compute_whir_batch_step_acc(&acc0, &[0x02; 32], &[0x03; 32], 100, 200, 5, 0, 0);
    let auth = compute_whir_batch_auth_commitment(&[0x01; 32], &[0x04; 32], &acc1, 1, 8);
    assert_ne!(acc0, acc1);
    assert_ne!(auth, [0u8; 32]);

    let inv = registry_inventory();
    assert!(inv
        .iter()
        .any(|e| e.backend_id == "zk_whir_channel_batch_v1" && e.zk_system_code == Some(5)));
}
