//! `ZkVerifyV1` verifier adapter and multi-backend dispatcher for
//! `ZkSystem::QproofChannel` (`TL-QPROOF-VERIFIER-02`), reusing the exact
//! RFC 8554 `LMS-SHA256-M32-H5` + `QPVM-TAP-01` cryptography qualified in
//! `TL-QPROOF-CHANNEL-01` (`src/qproof_channel_auth.rs`, `src/bitcoin_p2tr_verify.rs`).
//!
//! Preserves all existing `ZkVerifier` / `ZkNovaAdapter` / `Registry` interfaces
//! with zero external crate dependencies.

use crate::bitcoin_p2tr_verify::{
    verify_qpvm_tap_adjunct, QPVM_TAP_ADJUNCT_CONTROL_LEN, QPVM_TAP_MANIFEST_LEN,
};
use crate::qproof_channel_auth::{
    compute_provisional_hook_digest, compute_qproof_hook_digest, verify_lms_sha256_m32_h5,
    QproofChannelArm, LMOTS_TYPE_SHA256_N32_W8, LMS_PUBKEY_BYTES, LMS_SIG_BYTES,
    LMS_TYPE_SHA256_M32_H5,
};
use crate::zk_verify::{
    public_inputs_hash, VerifiedStatement, VerifierAssuranceKind, ZkNovaAdapter, ZkReject,
    ZkSystem, ZkVerifier,
};
use crate::zk_whir_channel::{
    ZkWhirChannelBatchSubprocessAdapter, ZkWhirChannelSubprocessAdapter,
    WHIR_CHANNEL_BATCH_VERIFIER_VERSION, WHIR_CHANNEL_VERIFIER_VERSION,
};

/// Current pinned verifier version for `ZkSystem::QproofChannel`.
pub const QPROOF_CHANNEL_VERIFIER_VERSION: u32 = 1;
/// Exact public-input lane count for `ZkSystem::QproofChannel`:
/// `[0] = ZkVerifyV1 binding_element`, `[1] = transition_digest`, `[2] = expected_hook_digest`.
pub const QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT: u32 = 3;
/// Canonical magic prefix for `QproofChannelVerifyingKeyV1`.
pub const QPROOF_CHANNEL_VK_MAGIC: &[u8; 5] = b"QPCF\x01";
/// Fixed serialized length of `QproofChannelVerifyingKeyV1`:
/// `5 (magic) + 1 (arm_code) + 56 (lms_a) + 56 (lms_b) + 32 (shadow_auth_id) + 32 (policy_id)`.
pub const QPROOF_CHANNEL_VK_LEN: usize = 182;
/// Serialized proof blob length for SegWit Qproof (`2 x 1,292 B` LMS signatures).
pub const QPROOF_SEGWIT_PROOF_BLOB_LEN: usize = LMS_SIG_BYTES * 2;
/// Serialized Taproot adjunct triple length (`194 B` manifest + `65 B` control block + `34 B` P2TR spk).
pub const QPROOF_TAP_ADJUNCT_OPENING_LEN: usize =
    QPVM_TAP_MANIFEST_LEN + QPVM_TAP_ADJUNCT_CONTROL_LEN + 34;
/// Serialized proof blob length for Taproot Qproof (`2,584 B` LMS + `2 x 293 B` prev/next adjunct openings).
pub const QPROOF_TAPROOT_PROOF_BLOB_LEN: usize =
    QPROOF_SEGWIT_PROOF_BLOB_LEN + QPROOF_TAP_ADJUNCT_OPENING_LEN * 2;

/// Immutable verifying key registered in `Registry` under `ZkSystem::QproofChannel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QproofChannelVerifyingKeyV1 {
    pub arm: QproofChannelArm,
    pub lms_pubkey_a: [u8; LMS_PUBKEY_BYTES],
    pub lms_pubkey_b: [u8; LMS_PUBKEY_BYTES],
    pub shadow_authority_id: [u8; 32],
    pub policy_id: [u8; 32],
}

fn validate_lms_pubkey_header(pubkey: &[u8; LMS_PUBKEY_BYTES]) -> Result<(), ZkReject> {
    let lms_type = u32::from_be_bytes(pubkey[0..4].try_into().expect("4B"));
    let ots_type = u32::from_be_bytes(pubkey[4..8].try_into().expect("4B"));
    if lms_type != LMS_TYPE_SHA256_M32_H5 || ots_type != LMOTS_TYPE_SHA256_N32_W8 {
        return Err(ZkReject::MalformedKey);
    }
    Ok(())
}

impl QproofChannelVerifyingKeyV1 {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(QPROOF_CHANNEL_VK_LEN);
        out.extend_from_slice(QPROOF_CHANNEL_VK_MAGIC);
        out.push(match self.arm {
            QproofChannelArm::SegWitQproofV1 => 1,
            QproofChannelArm::TaprootQproofV1 => 2,
        });
        out.extend_from_slice(&self.lms_pubkey_a);
        out.extend_from_slice(&self.lms_pubkey_b);
        out.extend_from_slice(&self.shadow_authority_id);
        out.extend_from_slice(&self.policy_id);
        out
    }

    pub fn decode(raw: &[u8]) -> Result<Self, ZkReject> {
        if raw.len() != QPROOF_CHANNEL_VK_LEN || &raw[0..5] != QPROOF_CHANNEL_VK_MAGIC {
            return Err(ZkReject::MalformedKey);
        }
        let arm = match raw[5] {
            1 => QproofChannelArm::SegWitQproofV1,
            2 => QproofChannelArm::TaprootQproofV1,
            _ => return Err(ZkReject::MalformedKey),
        };
        let lms_pubkey_a: [u8; LMS_PUBKEY_BYTES] =
            raw[6..62].try_into().map_err(|_| ZkReject::MalformedKey)?;
        let lms_pubkey_b: [u8; LMS_PUBKEY_BYTES] = raw[62..118]
            .try_into()
            .map_err(|_| ZkReject::MalformedKey)?;
        validate_lms_pubkey_header(&lms_pubkey_a)?;
        validate_lms_pubkey_header(&lms_pubkey_b)?;
        let shadow_authority_id: [u8; 32] = raw[118..150]
            .try_into()
            .map_err(|_| ZkReject::MalformedKey)?;
        let policy_id: [u8; 32] = raw[150..182]
            .try_into()
            .map_err(|_| ZkReject::MalformedKey)?;
        Ok(Self {
            arm,
            lms_pubkey_a,
            lms_pubkey_b,
            shadow_authority_id,
            policy_id,
        })
    }
}

/// Registration-time key and layout validation called by `Registry::register_zk_program`.
pub fn check_qproof_channel_key(
    key_bytes: &[u8],
    public_input_layout: u32,
) -> Result<(), ZkReject> {
    if public_input_layout != QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT {
        return Err(ZkReject::MalformedKey);
    }
    let _ = QproofChannelVerifyingKeyV1::decode(key_bytes)?;
    Ok(())
}

/// Canonical `QPVM-TAP-01` opening triple bundled inside Taproot Qproof proofs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QproofTapOpeningBlob {
    pub manifest: [u8; QPVM_TAP_MANIFEST_LEN],
    pub control_block: [u8; QPVM_TAP_ADJUNCT_CONTROL_LEN],
    pub p2tr_script_pubkey: [u8; 34],
}

impl QproofTapOpeningBlob {
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.manifest);
        out.extend_from_slice(&self.control_block);
        out.extend_from_slice(&self.p2tr_script_pubkey);
    }

    pub fn decode(raw: &[u8]) -> Result<Self, ZkReject> {
        if raw.len() != QPROOF_TAP_ADJUNCT_OPENING_LEN {
            return Err(ZkReject::MalformedProof);
        }
        let m_end = QPVM_TAP_MANIFEST_LEN;
        let cb_end = m_end + QPVM_TAP_ADJUNCT_CONTROL_LEN;
        Ok(Self {
            manifest: raw[..m_end]
                .try_into()
                .map_err(|_| ZkReject::MalformedProof)?,
            control_block: raw[m_end..cb_end]
                .try_into()
                .map_err(|_| ZkReject::MalformedProof)?,
            p2tr_script_pubkey: raw[cb_end..]
                .try_into()
                .map_err(|_| ZkReject::MalformedProof)?,
        })
    }
}

/// Wire proof payload verified by `ZkQproofChannelAdapter`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QproofChannelProofBlobV1 {
    pub sig_a: Vec<u8>,
    pub sig_b: Vec<u8>,
    pub tap_openings: Option<(QproofTapOpeningBlob, QproofTapOpeningBlob)>,
}

impl QproofChannelProofBlobV1 {
    pub fn encode(&self) -> Result<Vec<u8>, ZkReject> {
        if self.sig_a.len() != LMS_SIG_BYTES || self.sig_b.len() != LMS_SIG_BYTES {
            return Err(ZkReject::MalformedProof);
        }
        let cap = if self.tap_openings.is_some() {
            QPROOF_TAPROOT_PROOF_BLOB_LEN
        } else {
            QPROOF_SEGWIT_PROOF_BLOB_LEN
        };
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(&self.sig_a);
        out.extend_from_slice(&self.sig_b);
        if let Some((prev, next)) = &self.tap_openings {
            prev.encode_into(&mut out);
            next.encode_into(&mut out);
        }
        Ok(out)
    }

    /// Encodes with the 4-byte `num_steps = 1` prefix expected by `ZkVerifyPayload::proof`.
    pub fn encode_zk_envelope(&self) -> Result<Vec<u8>, ZkReject> {
        let body = self.encode()?;
        let mut out = Vec::with_capacity(4 + body.len());
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&body);
        Ok(out)
    }

    pub fn decode(arm: QproofChannelArm, raw: &[u8]) -> Result<Self, ZkReject> {
        match arm {
            QproofChannelArm::SegWitQproofV1 => {
                if raw.len() != QPROOF_SEGWIT_PROOF_BLOB_LEN {
                    return Err(ZkReject::MalformedProof);
                }
                Ok(Self {
                    sig_a: raw[..LMS_SIG_BYTES].to_vec(),
                    sig_b: raw[LMS_SIG_BYTES..QPROOF_SEGWIT_PROOF_BLOB_LEN].to_vec(),
                    tap_openings: None,
                })
            }
            QproofChannelArm::TaprootQproofV1 => {
                if raw.len() != QPROOF_TAPROOT_PROOF_BLOB_LEN {
                    return Err(ZkReject::MalformedProof);
                }
                let sig_a = raw[..LMS_SIG_BYTES].to_vec();
                let sig_b = raw[LMS_SIG_BYTES..QPROOF_SEGWIT_PROOF_BLOB_LEN].to_vec();
                let prev_start = QPROOF_SEGWIT_PROOF_BLOB_LEN;
                let next_start = prev_start + QPROOF_TAP_ADJUNCT_OPENING_LEN;
                let prev = QproofTapOpeningBlob::decode(&raw[prev_start..next_start])?;
                let next = QproofTapOpeningBlob::decode(&raw[next_start..])?;
                Ok(Self {
                    sig_a,
                    sig_b,
                    tap_openings: Some((prev, next)),
                })
            }
        }
    }

    /// Reads `(slot_a, slot_b)` from the LMS signature headers (after validation).
    pub fn slots(&self) -> Result<(u32, u32), ZkReject> {
        if self.sig_a.len() != LMS_SIG_BYTES || self.sig_b.len() != LMS_SIG_BYTES {
            return Err(ZkReject::MalformedProof);
        }
        let a = u32::from_be_bytes(self.sig_a[0..4].try_into().expect("4B"));
        let b = u32::from_be_bytes(self.sig_b[0..4].try_into().expect("4B"));
        Ok((a, b))
    }
}

/// Actual in-process cryptographic verifier for `ZkSystem::QproofChannel` (v1).
///
/// Verifies both 1,292-byte RFC 8554 `LMS-SHA256-M32-H5` signatures against
/// `public_inputs[1]` (`transition_digest`), verifies both `QPVM-TAP-01` adjunct
/// openings (when `arm == TaprootQproofV1`) against `vk.shadow_authority_id`,
/// and verifies exact equality of `compute_qproof_hook_digest(...) == public_inputs[2]`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ZkQproofChannelAdapter;

impl ZkVerifier for ZkQproofChannelAdapter {
    fn assurance_kind(&self) -> VerifierAssuranceKind {
        VerifierAssuranceKind::ActualCryptographic
    }

    fn supports_version(&self, system: ZkSystem, verifier_version: u32) -> bool {
        system == ZkSystem::QproofChannel && verifier_version == QPROOF_CHANNEL_VERIFIER_VERSION
    }

    fn verify(
        &self,
        system: ZkSystem,
        key_bytes: &[u8],
        num_steps: u32,
        public_inputs: &[[u8; 32]],
        proof: &[u8],
    ) -> Result<VerifiedStatement, ZkReject> {
        if system != ZkSystem::QproofChannel {
            return Err(ZkReject::UnsupportedSystem);
        }
        if num_steps != 1 || public_inputs.len() != QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT as usize {
            return Err(ZkReject::MalformedProof);
        }
        let vk = QproofChannelVerifyingKeyV1::decode(key_bytes)?;
        let blob = QproofChannelProofBlobV1::decode(vk.arm, proof)?;
        let transition_digest = &public_inputs[1];
        let expected_hook_digest = &public_inputs[2];

        let tap_next_commit = match (vk.arm, &blob.tap_openings) {
            (QproofChannelArm::SegWitQproofV1, None) => None,
            (QproofChannelArm::TaprootQproofV1, Some((prev, next))) => {
                let prev_info = verify_qpvm_tap_adjunct(
                    &prev.manifest,
                    &prev.control_block,
                    &prev.p2tr_script_pubkey,
                )
                .map_err(|_| ZkReject::InvalidProof)?;
                let next_info = verify_qpvm_tap_adjunct(
                    &next.manifest,
                    &next.control_block,
                    &next.p2tr_script_pubkey,
                )
                .map_err(|_| ZkReject::InvalidProof)?;
                if prev_info.shadow_authority_id != vk.shadow_authority_id
                    || next_info.shadow_authority_id != vk.shadow_authority_id
                {
                    return Err(ZkReject::InvalidProof);
                }
                Some(next_info.manifest_commitment)
            }
            _ => return Err(ZkReject::MalformedProof),
        };

        verify_lms_sha256_m32_h5(&vk.lms_pubkey_a, transition_digest, &blob.sig_a)
            .map_err(|_| ZkReject::InvalidProof)?;
        verify_lms_sha256_m32_h5(&vk.lms_pubkey_b, transition_digest, &blob.sig_b)
            .map_err(|_| ZkReject::InvalidProof)?;

        let computed_sync_hook = compute_qproof_hook_digest(
            transition_digest,
            &blob.sig_a,
            &blob.sig_b,
            tap_next_commit,
        );
        let computed_opt_hook = compute_provisional_hook_digest(transition_digest, tap_next_commit);
        if expected_hook_digest != &computed_sync_hook && expected_hook_digest != &computed_opt_hook
        {
            return Err(ZkReject::InvalidProof);
        }

        Ok(VerifiedStatement {
            public_inputs_hash: public_inputs_hash(public_inputs),
        })
    }
}

/// Multi-backend `ZkVerifier` dispatcher routing `(ZkSystem, verifier_version)` to
/// registered cryptographic backends with explicit fail-closed availability gating.
#[derive(Debug, Clone)]
pub struct ZkVerifierRegistryDispatcher {
    pub nova_enabled: bool,
    pub qproof_channel_enabled: bool,
    pub whir_channel_enabled: bool,
    pub whir_channel_adapter: Option<ZkWhirChannelSubprocessAdapter>,
    pub whir_channel_batch_enabled: bool,
    pub whir_channel_batch_adapter: Option<ZkWhirChannelBatchSubprocessAdapter>,
}

impl Default for ZkVerifierRegistryDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl ZkVerifierRegistryDispatcher {
    pub const fn new() -> Self {
        Self {
            nova_enabled: true,
            qproof_channel_enabled: true,
            whir_channel_enabled: false,
            whir_channel_adapter: None,
            whir_channel_batch_enabled: false,
            whir_channel_batch_adapter: None,
        }
    }

    pub fn configure_whir_channel(&mut self, adapter: ZkWhirChannelSubprocessAdapter) {
        self.whir_channel_adapter = Some(adapter);
        self.whir_channel_enabled = true;
    }

    pub fn configure_whir_channel_batch_slot(
        &mut self,
        capacity: u32,
        binary_path: std::path::PathBuf,
        vk_path: std::path::PathBuf,
        expected_vk_sha256: [u8; 32],
    ) {
        let adapter = self
            .whir_channel_batch_adapter
            .get_or_insert_with(ZkWhirChannelBatchSubprocessAdapter::new);
        adapter.configure_capacity(capacity, binary_path, vk_path, expected_vk_sha256);
        self.whir_channel_batch_enabled = true;
    }

    pub fn last_whir_timings_us(&self) -> (u128, u128, u128) {
        self.whir_channel_adapter
            .as_ref()
            .map_or((0, 0, 0), |a| a.last_timings_us())
    }

    pub fn last_whir_batch_timings_us(&self) -> (u128, u128, u128) {
        self.whir_channel_batch_adapter
            .as_ref()
            .map_or((0, 0, 0), |a| a.last_timings_us())
    }
}

impl ZkVerifier for ZkVerifierRegistryDispatcher {
    fn assurance_kind(&self) -> VerifierAssuranceKind {
        VerifierAssuranceKind::ActualCryptographic
    }

    fn supports_version(&self, system: ZkSystem, verifier_version: u32) -> bool {
        match system {
            ZkSystem::Stark => false,
            ZkSystem::Nova => ZkNovaAdapter.supports_version(system, verifier_version),
            ZkSystem::QproofChannel => {
                ZkQproofChannelAdapter.supports_version(system, verifier_version)
            }
            ZkSystem::WhirChannel => verifier_version == WHIR_CHANNEL_VERIFIER_VERSION,
            ZkSystem::WhirChannelBatch => verifier_version == WHIR_CHANNEL_BATCH_VERIFIER_VERSION,
        }
    }

    fn verify_versioned(
        &self,
        system: ZkSystem,
        verifier_version: u32,
        key_bytes: &[u8],
        num_steps: u32,
        public_inputs: &[[u8; 32]],
        proof: &[u8],
    ) -> Result<VerifiedStatement, ZkReject> {
        match system {
            ZkSystem::Stark => Err(ZkReject::UnsupportedSystem),
            ZkSystem::Nova => {
                if !self.nova_enabled {
                    return Err(ZkReject::VerifierUnavailable);
                }
                ZkNovaAdapter.verify_versioned(
                    system,
                    verifier_version,
                    key_bytes,
                    num_steps,
                    public_inputs,
                    proof,
                )
            }
            ZkSystem::QproofChannel => {
                if !self.qproof_channel_enabled {
                    return Err(ZkReject::VerifierUnavailable);
                }
                ZkQproofChannelAdapter.verify_versioned(
                    system,
                    verifier_version,
                    key_bytes,
                    num_steps,
                    public_inputs,
                    proof,
                )
            }
            ZkSystem::WhirChannel => {
                if !self.whir_channel_enabled {
                    return Err(ZkReject::VerifierUnavailable);
                }
                let Some(adapter) = self.whir_channel_adapter.as_ref() else {
                    return Err(ZkReject::VerifierUnavailable);
                };
                adapter.verify_versioned(
                    system,
                    verifier_version,
                    key_bytes,
                    num_steps,
                    public_inputs,
                    proof,
                )
            }
            ZkSystem::WhirChannelBatch => {
                if !self.whir_channel_batch_enabled {
                    return Err(ZkReject::VerifierUnavailable);
                }
                let Some(adapter) = self.whir_channel_batch_adapter.as_ref() else {
                    return Err(ZkReject::VerifierUnavailable);
                };
                adapter.verify_versioned(
                    system,
                    verifier_version,
                    key_bytes,
                    num_steps,
                    public_inputs,
                    proof,
                )
            }
        }
    }

    fn verify(
        &self,
        system: ZkSystem,
        key_bytes: &[u8],
        num_steps: u32,
        public_inputs: &[[u8; 32]],
        proof: &[u8],
    ) -> Result<VerifiedStatement, ZkReject> {
        self.verify_versioned(system, 1, key_bytes, num_steps, public_inputs, proof)
    }
}

/// Structured audit inventory row describing each verifier / proof backend in `TradeLayer-Rust`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistryBackendInventoryEntry {
    pub backend_id: &'static str,
    pub zk_system_code: Option<u8>,
    pub registered_in_zk_verify_v1: bool,
    pub verifier_version: Option<u32>,
    pub implemented_in_process: bool,
    pub status: &'static str,
    pub assurance_kind: &'static str,
    pub can_authorize_final_channel_settlement: bool,
    pub source_module: &'static str,
    pub notes: &'static str,
}

/// Honest, factual inventory of every proof/verifier path in `TradeLayer-Rust`.
pub fn registry_inventory() -> &'static [RegistryBackendInventoryEntry] {
    const ENTRIES: &[RegistryBackendInventoryEntry] = &[
        RegistryBackendInventoryEntry {
            backend_id: "zk_stark_reserved",
            zk_system_code: Some(1),
            registered_in_zk_verify_v1: true,
            verifier_version: None,
            implemented_in_process: false,
            status: "STUBBED_RESERVED",
            assurance_kind: "unimplemented",
            can_authorize_final_channel_settlement: false,
            source_module: "src/zk_verify.rs + src/registry_zk.rs",
            notes: "ZkSystem::Stark = 1 unconditionally rejected at registration (RegistryError::ZkSystemReserved); design doc only.",
        },
        RegistryBackendInventoryEntry {
            backend_id: "zk_nova_pallas_vesta",
            zk_system_code: Some(2),
            registered_in_zk_verify_v1: true,
            verifier_version: Some(1),
            implemented_in_process: true,
            status: "IMPLEMENTED_RECEIPT_ONLY",
            assurance_kind: "actual_cryptographic",
            can_authorize_final_channel_settlement: false,
            source_module: "src/zk_nova/ + src/zk_verify.rs (ZkNovaAdapter)",
            notes: "Real zero-dep nova-snark 0.76 CompressedSNARK (ppsnark+IPA) verifier; Phase-1 StatementReceipt only, no balance movement.",
        },
        RegistryBackendInventoryEntry {
            backend_id: "zk_qproof_channel_v1",
            zk_system_code: Some(3),
            registered_in_zk_verify_v1: true,
            verifier_version: Some(1),
            implemented_in_process: true,
            status: "IMPLEMENTED_OPTIMISTIC_FINALITY",
            assurance_kind: "actual_cryptographic",
            can_authorize_final_channel_settlement: true,
            source_module: "src/zk_qproof_adapter.rs + src/qproof_channel_auth.rs + src/qproof_optimistic_finality.rs",
            notes: "Real zero-dep RFC 8554 LMS-SHA256-M32-H5 + QPVM-TAP-01 Taproot adjunct verifier integrated with Registry and optimistic finality gate (reference comparator).",
        },
        RegistryBackendInventoryEntry {
            backend_id: "zk_whir_channel_v1",
            zk_system_code: Some(4),
            registered_in_zk_verify_v1: true,
            verifier_version: Some(1),
            implemented_in_process: false,
            status: "IMPLEMENTED_WHIR_GATED_OPTIMISTIC_FINALITY",
            assurance_kind: "actual_cryptographic",
            can_authorize_final_channel_settlement: true,
            source_module: "src/zk_whir_channel.rs + tl-whir-channel (ethereum/spartan-whir + p3-whir pure-CPU verifier)",
            notes: "Version-pinned Spartan-WHIR SPARK R1CS verifier (tl/qproof-channel-transition-whir/v1, 116-bit JohnsonBound/UniqueDecoding) + native RFC 8554 LMS/QPVM-TAP-01 gated via ZkVerifyV1 Registry.",
        },
        RegistryBackendInventoryEntry {
            backend_id: "zk_whir_channel_batch_v1",
            zk_system_code: Some(5),
            registered_in_zk_verify_v1: true,
            verifier_version: Some(1),
            implemented_in_process: false,
            status: "IMPLEMENTED_WHIR_BATCH_GATED_OPTIMISTIC_FINALITY",
            assurance_kind: "actual_cryptographic",
            can_authorize_final_channel_settlement: true,
            source_module: "src/zk_whir_channel.rs + tl-whir-channel-batch (K=1,2,4,8,16 bounded-window WHIR batch verifier)",
            notes: "Batched Spartan-WHIR SPARK R1CS verifier (tl/qproof-channel-batch-whir/v1/k{K}) enforcing single prior/resulting state commitment, per-trade RFC 8554 LMS/QPVM-TAP-01 auth, and fail-closed all-or-nothing batch finality.",
        },
        RegistryBackendInventoryEntry {
            backend_id: "whir_state_oracle_external",
            zk_system_code: None,
            registered_in_zk_verify_v1: false,
            verifier_version: Some(1),
            implemented_in_process: false,
            status: "EXTERNAL_SUBPROCESS_VERIFIER_STATEMENT_ONLY_IN_CRATE",
            assurance_kind: "external_cryptographic_not_in_zk_registry",
            can_authorize_final_channel_settlement: false,
            source_module: "src/whir_state_oracle_settlement.rs",
            notes: "Canonical state root & WHIR statement builder in Rust; cryptographic WHIR verification runs in external shz-whir-verifier process.",
        },
        RegistryBackendInventoryEntry {
            backend_id: "zktl_cairo_stwo_batch",
            zk_system_code: None,
            registered_in_zk_verify_v1: false,
            verifier_version: None,
            implemented_in_process: false,
            status: "METADATA_INSPECTOR_ONLY_UNVERIFIED",
            assurance_kind: "unverified_claim_parser",
            can_authorize_final_channel_settlement: false,
            source_module: "src/zk_batch.rs + src/bin/tradelayer-zk-inspect.rs",
            notes: "Checks JSON/TSV receipt hash chain consistency only; prints stwo_proof=UNVERIFIED.",
        },
        RegistryBackendInventoryEntry {
            backend_id: "sp1_m16_deposit_attestation",
            zk_system_code: None,
            registered_in_zk_verify_v1: false,
            verifier_version: None,
            implemented_in_process: false,
            status: "PUBLIC_VALUES_PARSER_ONLY_UNVERIFIED",
            assurance_kind: "external_wrap_unverified_in_crate",
            can_authorize_final_channel_settlement: false,
            source_module: "src/zk_deposit.rs",
            notes: "Parses 1,292-byte NHC1+PAY1 committed public values against caller WrapStatement; SP1 wrap proof is verified externally.",
        },
        RegistryBackendInventoryEntry {
            backend_id: "mock_zk_verifier",
            zk_system_code: Some(2),
            registered_in_zk_verify_v1: false,
            verifier_version: Some(1),
            implemented_in_process: true,
            status: "TEST_MOCK_ONLY",
            assurance_kind: "mock_only",
            can_authorize_final_channel_settlement: false,
            source_module: "src/zk_verify.rs (MockZkVerifier)",
            notes: "Accepts literal TL-MOCK-ZK-PROOF/v1 magic bytes for unit tests; explicitly blocked by optimistic finality gate.",
        },
        RegistryBackendInventoryEntry {
            backend_id: "recorded_zk_verifier",
            zk_system_code: None,
            registered_in_zk_verify_v1: false,
            verifier_version: None,
            implemented_in_process: true,
            status: "RECEIPT_REPLAY_ONLY",
            assurance_kind: "receipt_replay_only",
            can_authorize_final_channel_settlement: false,
            source_module: "src/zk_verify.rs (RecordedZkVerifier)",
            notes: "Replays prior block receipt strings during rollback/checkpoint rebuild without running proof math; explicitly blocked by finality gate.",
        },
    ];
    ENTRIES
}
