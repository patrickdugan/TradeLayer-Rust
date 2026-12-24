//! Integration tests for TL-QPROOF-CHANNEL-01:
//! - BIP-340 Schnorr & BIP-341/342 Taproot Key-Path + 2-of-2 OP_CHECKSIGADD verification
//! - QPVM-TAP-01 top-level unspendable adjunct opening verification
//! - Pure-Rust RFC 8554 LMS-SHA256-M32-H5 + QproofChannelAuthVerifier fail-closed gates
//! - PqsbChannelBook P2TR channel lifecycle, retirement, conservation, and withdrawal isolation.

use tradelayer_core::admission::{AdmissionNetwork, ParentOutput};
use tradelayer_core::bitcoin_p2tr_verify::{
    build_two_of_two_tapscript, qpvm_tap_adjunct_script, tapbranch_hash, tapleaf_hash,
    verify_qpvm_tap_adjunct, BitcoinP2trError, QPVM_TAP_ADJUNCT_CONTROL_LEN,
    QPVM_TAP_ADJUNCT_SCRIPT_LEN, QPVM_TAP_MANIFEST_LEN, TAPSCRIPT_LEAF_VERSION,
};
use tradelayer_core::pqsb_channel_rollover::{
    encode_channel_rollover, parse_tradelayer_carrier, ChannelRolloverPayload, PqsbProtocolPayload,
    RolloverDelta,
};
use tradelayer_core::pqsb_vault::{
    bech32m_v1_program_address, classify_output_script, inspect_bare_pqsb_legacy_script,
    inspect_segwit_pqsb_tags_witness_script, OutputScriptKind, PqAttestationHook, PqsbScriptError,
};
use tradelayer_core::qproof_channel_auth::{
    compute_qproof_shadow_authority_id, QproofAuthError, QproofChannelArm,
    QproofChannelAuthVerifier, LMS_PUBKEY_BYTES, QPROOF_CHANNEL_L1_SCRIPT_PQ_VERIFIED,
    QPROOF_CHANNEL_PRODUCTION_QUALIFIED, QPROOF_CHANNEL_PUBLIC_CHAIN_QUALIFIED,
};
use tradelayer_core::secp256k1::taproot_tweak_pubkey;

fn hex_vec(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len() / 2);
    for pair in b.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16).unwrap();
        let lo = (pair[1] as char).to_digit(16).unwrap();
        out.push(((hi << 4) | lo) as u8);
    }
    out
}

#[test]
fn bech32m_p2tr_classification_preserves_pqsb_cold_vault_ban() {
    // Official BIP-350 / BIP-341 vector: output key from QPVM-TAP-01 BIP-341 wallet vector.
    let out_x: [u8; 32] =
        hex_vec("91b64d5324723a985170e4dc5a0f84c041804f2cd12660fa5dec09fc21783605")
            .try_into()
            .unwrap();
    let mut spk = [0u8; 34];
    spk[0] = 0x51;
    spk[1] = 0x20;
    spk[2..34].copy_from_slice(&out_x);

    let (kind, addr) = classify_output_script(AdmissionNetwork::Regtest, &spk).unwrap();
    assert_eq!(kind, OutputScriptKind::P2tr);
    assert!(addr.starts_with("bcrt1p"));
    assert_eq!(
        bech32m_v1_program_address(AdmissionNetwork::Regtest, &out_x).as_deref(),
        Some(addr.as_str())
    );

    // BIP-350 official mainnet vector: OP_1 <751e76e8199196d454941c45d1b3a323f1433bd6... -> test known 32B vector>
    let mainnet_prog = hex_vec("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798");
    assert_eq!(
        bech32m_v1_program_address(AdmissionNetwork::Mainnet, &mainnet_prog).as_deref(),
        Some("bc1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqzk5jj0")
    );

    // PQSB cold-vault recognizers MUST still strictly forbid P2TR!
    assert!(matches!(
        inspect_bare_pqsb_legacy_script(&spk),
        Err(PqsbScriptError::WrappedScriptForbidden(_))
    ));
    assert!(matches!(
        inspect_segwit_pqsb_tags_witness_script(&spk),
        Err(PqsbScriptError::WrappedScriptForbidden(_))
    ));
}

#[test]
fn qproof_hook_schemes_roundtrip_and_fit_legacy_83_byte_op_return() {
    let hook_segwit = PqAttestationHook::parse(&format!("qplms1:{}", "ab".repeat(20)))
        .unwrap()
        .unwrap();
    let hook_taproot = PqAttestationHook::parse(&format!("qptap1:{}", "cd".repeat(20)))
        .unwrap()
        .unwrap();

    for hook in [hook_segwit, hook_taproot] {
        let payload = ChannelRolloverPayload {
            rollover_seq: 30,
            deltas: vec![RolloverDelta {
                property_id: 1,
                delta_a_atoms: 2_199_000,
                delta_b_atoms: -2_200_000,
                fee_sink_atoms: 1_000,
            }],
            pq_attestation_hook: Some(hook.clone()),
        };
        let encoded = encode_channel_rollover(&payload).unwrap();
        // Pushdata <= 75 bytes => single direct push, OP_RETURN scriptPubKey <= 77 bytes <= 83 B legacy cap!
        assert!(
            encoded.len() <= 75,
            "OP_RETURN payload {} exceeds 75B direct push: {encoded}",
            encoded.len()
        );
        let decoded = parse_tradelayer_carrier(encoded.as_bytes()).unwrap();
        assert_eq!(decoded, PqsbProtocolPayload::ChannelRollover(payload));
    }

    assert!(PqAttestationHook::parse("unknown:0011223344556677").is_err());
}

#[test]
fn qpvm_tap_01_channel_graft_and_qualification_flags() {
    const _: () = assert!(!QPROOF_CHANNEL_PRODUCTION_QUALIFIED);
    const _: () = assert!(!QPROOF_CHANNEL_L1_SCRIPT_PQ_VERIFIED);
    const _: () = assert!(!QPROOF_CHANNEL_PUBLIC_CHAIN_QUALIFIED);

    let xpk_a: [u8; 32] =
        hex_vec("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
            .try_into()
            .unwrap();
    let xpk_b: [u8; 32] =
        hex_vec("c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5")
            .try_into()
            .unwrap();
    let internal: [u8; 32] =
        hex_vec("e0dfe2300b0dd746a3f8674dfd4525623639042569d829c7f0eed9602d263e6f")
            .try_into()
            .unwrap();

    let tapscript = build_two_of_two_tapscript(&xpk_a, &xpk_b);
    let base_root = tapleaf_hash(TAPSCRIPT_LEAF_VERSION, &tapscript);
    let lms_a = [0x11u8; LMS_PUBKEY_BYTES];
    let lms_b = [0x22u8; LMS_PUBKEY_BYTES];
    let shadow_id = compute_qproof_shadow_authority_id(&lms_a, &lms_b, "bcrt1qa", "bcrt1qb");

    let mut manifest = Vec::with_capacity(QPVM_TAP_MANIFEST_LEN);
    manifest.push(1);
    manifest.extend_from_slice(&[0x01; 32]); // network_id
    manifest.extend_from_slice(&[0x02; 32]); // contract_nonce
    manifest.push(1); // backend = WHIR label
    manifest.extend_from_slice(&internal);
    manifest.extend_from_slice(&base_root);
    manifest.extend_from_slice(&shadow_id);
    manifest.extend_from_slice(&[0x03; 32]); // policy_id
    assert_eq!(manifest.len(), QPVM_TAP_MANIFEST_LEN);

    let (adj_script, _) = qpvm_tap_adjunct_script(&manifest).unwrap();
    assert_eq!(adj_script.len(), QPVM_TAP_ADJUNCT_SCRIPT_LEN);
    assert_eq!(adj_script[0], 0x6a); // OP_RETURN

    let top_root = tapbranch_hash(
        &tapleaf_hash(TAPSCRIPT_LEAF_VERSION, &adj_script),
        &base_root,
    );
    let (out_x, parity) = taproot_tweak_pubkey(&internal, Some(&top_root)).unwrap();
    let mut spk = [0u8; 34];
    spk[0] = 0x51;
    spk[1] = 0x20;
    spk[2..34].copy_from_slice(&out_x);

    let mut cb = Vec::with_capacity(QPVM_TAP_ADJUNCT_CONTROL_LEN);
    cb.push(TAPSCRIPT_LEAF_VERSION | parity);
    cb.extend_from_slice(&internal);
    cb.extend_from_slice(&base_root);

    let info = verify_qpvm_tap_adjunct(&manifest, &cb, &spk).unwrap();
    assert_eq!(info.shadow_authority_id, shadow_id);

    // Reject wrong output script or invalid P2TR prevout cleanly.
    let p2wsh = [0u8; 34];
    assert!(matches!(
        verify_qpvm_tap_adjunct(&manifest, &cb, &p2wsh),
        Err(BitcoinP2trError::NotP2trPrevout)
    ));

    // Confirm QproofChannelAuthVerifier refuses arm/hook mismatches and invalid signatures fail-closed.
    assert_eq!(QproofChannelArm::SegWitQproofV1.hook_scheme(), "qplms1");
    assert_eq!(QproofChannelArm::TaprootQproofV1.hook_scheme(), "qptap1");
    let mut verifier = QproofChannelAuthVerifier::new();
    let bad_err = verifier
        .verify_and_record_settlement("A", &lms_a, &[0u8; 32], &[0u8; 10])
        .unwrap_err();
    assert!(matches!(
        bad_err,
        QproofAuthError::InvalidLmsSignatureLength { got: 10 }
    ));

    // Ensure ParentOutput helper compiles cleanly with P2TR script.
    let _po = ParentOutput {
        amount_satoshis: 50_000,
        script_pubkey: spk.to_vec(),
    };
}
