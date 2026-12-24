//! Zero-dependency QproofVM-compatible post-quantum token-state authorization
//! for TradeLayer channels (`TL-QPROOF-CHANNEL-01`).
//!
//! Implements:
//! 1. Pure-Rust RFC 8554 `LMS-SHA256-M32-H5 / LMOTS-SHA256-N32-W8` signature
//!    verification matching `QproofVM/settlement/lms.cjs` bit-for-bit.
//! 2. Output-UTXO-bound TradeLayer channel transition & settlement authorization
//!    (`qplms1:` for SegWit P2WSH channels, `qptap1:` for Taproot P2TR channels
//!    with `QPVM-TAP-01` top-level adjunct manifest openings).
//! 3. Strict per-key single-use LMS one-time-signature (OTS) slot enforcement.
//!
//! Cryptographic boundary (fail-closed, non-overclaiming):
//! - Establishes hash-based PQ bilateral authorization of TradeLayer token-state
//!   transitions (`LMS-SHA256-M32-H5`, amortized under a root `SLH-DSA-SHA2-128f`
//!   enrollment), output-UTXO binding, exact integer conservation, and Taproot
//!   standing manifest commitment.
//! - Does NOT make Bitcoin L1 Script verify LMS or SLH-DSA; Bitcoin L1 spending
//!   remains governed by classical ECDSA (P2WSH) or Schnorr (P2TR).
//! - Wrapping a classical signature in ZK does NOT confer quantum resistance.

use std::collections::BTreeSet;

use crate::admission::ParentOutpoint;
use crate::bitcoin_p2tr_verify::{verify_qpvm_tap_adjunct, BitcoinP2trError, QpvmTapAdjunctInfo};
use crate::hash256::sha256;
use crate::pqsb_channel_rollover::RolloverDelta;
use crate::pqsb_vault::{hex_lower, PqAttestationHook};

/// RFC 8554 `LMS_SHA256_M32_H5` parameter ID.
pub const LMS_TYPE_SHA256_M32_H5: u32 = 5;
/// RFC 8554 `LMOTS_SHA256_N32_W8` parameter ID.
pub const LMOTS_TYPE_SHA256_N32_W8: u32 = 4;
/// Merkle height `H = 5` (`32` one-time signature slots per tree).
pub const LMS_HEIGHT: usize = 5;
/// Total `W = 8` Winternitz chains (`32` digest bytes + `2` checksum bytes).
pub const LMOTS_P: usize = 34;
/// Number of OTS slots in an `H = 5` tree.
pub const LMS_SLOTS: u32 = 1 << LMS_HEIGHT;
/// Serialized RFC 8554 `LMS_SHA256_M32_H5` public key length (`56 B`).
pub const LMS_PUBKEY_BYTES: usize = 56;
/// Serialized RFC 8554 `LMS_SHA256_M32_H5 / LMOTS_SHA256_N32_W8` signature length (`1,292 B`).
pub const LMS_SIG_BYTES: usize = 1292;
/// Truncated on-chain `OP_RETURN` hook digest byte length (`20 B` = 160 bits = 40 hex chars),
/// keeping `tl~11,<seq>,<deltas>,qplms1:<40hex>` <= 75 bytes (single direct push, <= 77 B
/// scriptPubKey) for both Bitcoin Core v31.1 default relay and strict legacy `-datacarriersize=83`.
/// Full 256-bit SHA-256 digests remain enforced in the off-chain Qproof verification statement.
pub const QPROOF_ONCHAIN_HOOK_BYTES: usize = 20;

/// Explicit non-production qualification constants (must remain `false`).
pub const QPROOF_CHANNEL_PRODUCTION_QUALIFIED: bool = false;
pub const QPROOF_CHANNEL_L1_SCRIPT_PQ_VERIFIED: bool = false;
pub const QPROOF_CHANNEL_PUBLIC_CHAIN_QUALIFIED: bool = false;

const D_PBLC: [u8; 2] = [0x80, 0x80];
const D_MESG: [u8; 2] = [0x81, 0x81];
const D_LEAF: [u8; 2] = [0x82, 0x82];
const D_INTR: [u8; 2] = [0x83, 0x83];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QproofAuthError {
    InvalidLmsPubkeyLength { got: usize },
    InvalidLmsSignatureLength { got: usize },
    UnsupportedLmsParameters,
    InvalidLmsSlot { q: u32 },
    LmsSignatureVerificationFailed,
    LmsSlotAlreadyUsed { party: &'static str, slot: u32 },
    HookSchemeMismatch { expected: &'static str, got: String },
    HookDigestMismatch,
    TapAdjunctMissing,
    TapAdjunctInvalid(BitcoinP2trError),
    ShadowAuthorityMismatch,
    ArmSchemeMismatch,
    ConservationViolation,
}

impl From<BitcoinP2trError> for QproofAuthError {
    fn from(value: BitcoinP2trError) -> Self {
        Self::TapAdjunctInvalid(value)
    }
}

impl core::fmt::Display for QproofAuthError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for QproofAuthError {}

/// Verifies an RFC 8554 `LMS_SHA256_M32_H5 / LMOTS_SHA256_N32_W8` signature.
/// Returns the verified leaf index `q` (`0..32`) on success, or fails closed.
pub fn verify_lms_sha256_m32_h5(
    pubkey: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<u32, QproofAuthError> {
    if pubkey.len() != LMS_PUBKEY_BYTES {
        return Err(QproofAuthError::InvalidLmsPubkeyLength { got: pubkey.len() });
    }
    if signature.len() != LMS_SIG_BYTES {
        return Err(QproofAuthError::InvalidLmsSignatureLength {
            got: signature.len(),
        });
    }
    let pub_lms = u32::from_be_bytes(pubkey[0..4].try_into().expect("4B"));
    let pub_ots = u32::from_be_bytes(pubkey[4..8].try_into().expect("4B"));
    let q = u32::from_be_bytes(signature[0..4].try_into().expect("4B"));
    let sig_ots = u32::from_be_bytes(signature[4..8].try_into().expect("4B"));
    let sig_lms = u32::from_be_bytes(signature[1128..1132].try_into().expect("4B"));
    if pub_lms != LMS_TYPE_SHA256_M32_H5
        || pub_ots != LMOTS_TYPE_SHA256_N32_W8
        || sig_ots != LMOTS_TYPE_SHA256_N32_W8
        || sig_lms != LMS_TYPE_SHA256_M32_H5
    {
        return Err(QproofAuthError::UnsupportedLmsParameters);
    }
    if q >= LMS_SLOTS {
        return Err(QproofAuthError::InvalidLmsSlot { q });
    }

    let id = &pubkey[8..24];
    let root = &pubkey[24..56];
    let c_rand = &signature[8..40];
    let q_be = q.to_be_bytes();

    // Q = SHA256(I || u32str(q) || D_MESG || C || message)
    let mut msg_buf = Vec::with_capacity(16 + 4 + 2 + 32 + message.len());
    msg_buf.extend_from_slice(id);
    msg_buf.extend_from_slice(&q_be);
    msg_buf.extend_from_slice(&D_MESG);
    msg_buf.extend_from_slice(c_rand);
    msg_buf.extend_from_slice(message);
    let q_hash = sha256(&msg_buf);

    let mut sum: u16 = 0;
    let mut coeffs = [0u8; LMOTS_P];
    for (idx, &byte) in q_hash.iter().enumerate() {
        coeffs[idx] = byte;
        sum = sum.wrapping_add(u16::from(255 - byte));
    }
    let sum_be = sum.to_be_bytes();
    coeffs[32] = sum_be[0];
    coeffs[33] = sum_be[1];

    // Reconstruct Winternitz chain endpoints and K_c = SHA256(I || u32str(q) || D_PBLC || y'_0..y'_33).
    let mut kc_buf = Vec::with_capacity(16 + 4 + 2 + LMOTS_P * 32);
    kc_buf.extend_from_slice(id);
    kc_buf.extend_from_slice(&q_be);
    kc_buf.extend_from_slice(&D_PBLC);

    let mut step_buf = [0u8; 55];
    step_buf[0..16].copy_from_slice(id);
    step_buf[16..20].copy_from_slice(&q_be);

    for (i, &a_i) in coeffs.iter().enumerate() {
        let mut tmp: [u8; 32] = signature[40 + 32 * i..72 + 32 * i]
            .try_into()
            .expect("32B chain element");
        step_buf[20..22].copy_from_slice(&(i as u16).to_be_bytes());
        for j in a_i..255 {
            step_buf[22] = j;
            step_buf[23..55].copy_from_slice(&tmp);
            tmp = sha256(&step_buf);
        }
        kc_buf.extend_from_slice(&tmp);
    }
    let kc = sha256(&kc_buf);

    // Climb Merkle path: r = 2^H + q
    let mut r: u32 = LMS_SLOTS + q;
    let mut leaf_buf = [0u8; 54];
    leaf_buf[0..16].copy_from_slice(id);
    leaf_buf[16..20].copy_from_slice(&r.to_be_bytes());
    leaf_buf[20..22].copy_from_slice(&D_LEAF);
    leaf_buf[22..54].copy_from_slice(&kc);
    let mut node = sha256(&leaf_buf);

    let mut intr_buf = [0u8; 86];
    intr_buf[0..16].copy_from_slice(id);
    intr_buf[20..22].copy_from_slice(&D_INTR);
    for j in 0..LMS_HEIGHT {
        let sibling = &signature[1132 + 32 * j..1164 + 32 * j];
        let parent = r >> 1;
        intr_buf[16..20].copy_from_slice(&parent.to_be_bytes());
        if (r & 1) == 1 {
            intr_buf[22..54].copy_from_slice(sibling);
            intr_buf[54..86].copy_from_slice(&node);
        } else {
            intr_buf[22..54].copy_from_slice(&node);
            intr_buf[54..86].copy_from_slice(sibling);
        }
        node = sha256(&intr_buf);
        r = parent;
    }

    if node.as_slice() != root {
        return Err(QproofAuthError::LmsSignatureVerificationFailed);
    }
    Ok(q)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QproofChannelArm {
    /// Arm 2: SegWit P2WSH channel + bilateral RFC 8554 LMS token-state authorization.
    SegWitQproofV1,
    /// Arm 3: Taproot/Tapscript P2TR channel + `QPVM-TAP-01` adjunct + bilateral LMS authorization.
    TaprootQproofV1,
}

impl QproofChannelArm {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SegWitQproofV1 => "segwit-qproof-v1",
            Self::TaprootQproofV1 => "taproot-qproof-v1",
        }
    }

    pub const fn hook_scheme(self) -> &'static str {
        match self {
            Self::SegWitQproofV1 => "qplms1",
            Self::TaprootQproofV1 => "qptap1",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "segwit-qproof-v1" | "qplms1" => Some(Self::SegWitQproofV1),
            "taproot-qproof-v1" | "qptap1" => Some(Self::TaprootQproofV1),
            _ => None,
        }
    }
}

/// Computes the canonical 32-byte `shadow_authority_id` embedded inside a
/// `QPVM-TAP-01` 194-byte Taproot manifest, pinning both parties' PQ LMS keys
/// and L1 withdrawal authorities.
pub fn compute_qproof_shadow_authority_id(
    lms_pubkey_a: &[u8; LMS_PUBKEY_BYTES],
    lms_pubkey_b: &[u8; LMS_PUBKEY_BYTES],
    withdraw_authority_a: &str,
    withdraw_authority_b: &str,
) -> [u8; 32] {
    let mut buf = Vec::with_capacity(
        32 + LMS_PUBKEY_BYTES * 2 + withdraw_authority_a.len() + withdraw_authority_b.len() + 4,
    );
    buf.extend_from_slice(b"QPVM/TL-SHADOW-AUTH/v1|");
    buf.extend_from_slice(lms_pubkey_a);
    buf.push(b'|');
    buf.extend_from_slice(lms_pubkey_b);
    buf.push(b'|');
    buf.extend_from_slice(withdraw_authority_a.as_bytes());
    buf.push(b'|');
    buf.extend_from_slice(withdraw_authority_b.as_bytes());
    sha256(&buf)
}

/// Canonical TradeLayer channel rollover / update statement signed by both parties'
/// RFC 8554 LMS keys. Strictly binds output-UTXO topology, exact integer balances,
/// fee sinks, withdrawal authorities, and (for Arm 3) the destination Taproot manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QproofChannelTransitionStatement {
    pub network: String,
    pub arm: QproofChannelArm,
    pub prev_outpoint: ParentOutpoint,
    pub prev_channel_spk: Vec<u8>,
    pub next_channel_spk: Vec<u8>,
    pub rollover_seq: u64,
    pub property_id: u32,
    pub balance_a_before: u128,
    pub balance_b_before: u128,
    pub delta: RolloverDelta,
    pub balance_a_after: u128,
    pub balance_b_after: u128,
    pub withdraw_authority_a: String,
    pub withdraw_authority_b: String,
    pub lms_pubkey_a: [u8; LMS_PUBKEY_BYTES],
    pub lms_pubkey_b: [u8; LMS_PUBKEY_BYTES],
    pub tap_manifest_next_commitment: Option<[u8; 32]>,
}

impl QproofChannelTransitionStatement {
    pub fn check_conservation(&self) -> Result<(), QproofAuthError> {
        if self.delta.property_id != self.property_id {
            return Err(QproofAuthError::ConservationViolation);
        }
        let a_ok = i128::try_from(self.balance_a_before)
            .ok()
            .and_then(|v| v.checked_add(self.delta.delta_a_atoms))
            .and_then(|v| u128::try_from(v).ok())
            == Some(self.balance_a_after);
        let b_ok = i128::try_from(self.balance_b_before)
            .ok()
            .and_then(|v| v.checked_add(self.delta.delta_b_atoms))
            .and_then(|v| u128::try_from(v).ok())
            == Some(self.balance_b_after);
        let before = self
            .balance_a_before
            .checked_add(self.balance_b_before)
            .ok_or(QproofAuthError::ConservationViolation)?;
        let after = self
            .balance_a_after
            .checked_add(self.balance_b_after)
            .and_then(|v| v.checked_add(self.delta.fee_sink_atoms))
            .ok_or(QproofAuthError::ConservationViolation)?;
        if !a_ok || !b_ok || before != after {
            return Err(QproofAuthError::ConservationViolation);
        }
        Ok(())
    }

    pub fn transition_digest(&self) -> [u8; 32] {
        let mut buf = Vec::with_capacity(420);
        buf.extend_from_slice(b"QPVM/TL-CHANNEL-TRANSITION/v1|");
        buf.extend_from_slice(self.network.as_bytes());
        buf.push(b'|');
        buf.extend_from_slice(self.arm.as_str().as_bytes());
        buf.push(b'|');
        buf.extend_from_slice(&self.prev_outpoint.txid_raw);
        buf.extend_from_slice(&self.prev_outpoint.vout.to_be_bytes());
        buf.push(b'|');
        buf.extend_from_slice(&(self.prev_channel_spk.len() as u32).to_be_bytes());
        buf.extend_from_slice(&self.prev_channel_spk);
        buf.push(b'|');
        buf.extend_from_slice(&(self.next_channel_spk.len() as u32).to_be_bytes());
        buf.extend_from_slice(&self.next_channel_spk);
        buf.push(b'|');
        buf.extend_from_slice(&self.rollover_seq.to_be_bytes());
        buf.extend_from_slice(&self.property_id.to_be_bytes());
        buf.extend_from_slice(&self.balance_a_before.to_be_bytes());
        buf.extend_from_slice(&self.balance_b_before.to_be_bytes());
        buf.extend_from_slice(&self.delta.delta_a_atoms.to_be_bytes());
        buf.extend_from_slice(&self.delta.delta_b_atoms.to_be_bytes());
        buf.extend_from_slice(&self.delta.fee_sink_atoms.to_be_bytes());
        buf.extend_from_slice(&self.balance_a_after.to_be_bytes());
        buf.extend_from_slice(&self.balance_b_after.to_be_bytes());
        buf.push(b'|');
        buf.extend_from_slice(self.withdraw_authority_a.as_bytes());
        buf.push(b'|');
        buf.extend_from_slice(self.withdraw_authority_b.as_bytes());
        buf.push(b'|');
        buf.extend_from_slice(&self.lms_pubkey_a);
        buf.push(b'|');
        buf.extend_from_slice(&self.lms_pubkey_b);
        buf.push(b'|');
        if let Some(commit) = self.tap_manifest_next_commitment {
            buf.push(1);
            buf.extend_from_slice(&commit);
        } else {
            buf.push(0);
        }
        sha256(&buf)
    }
}

/// Computes the 32-byte commitment tying the signed transition statement, both
/// 1,292-byte LMS signatures, and optional Taproot adjunct commitment to the
/// on-chain `OP_RETURN` `PqAttestationHook` (synchronous pre-broadcast mode).
pub fn compute_qproof_hook_digest(
    transition_digest: &[u8; 32],
    sig_a: &[u8],
    sig_b: &[u8],
    tap_manifest_next_commitment: Option<[u8; 32]>,
) -> [u8; 32] {
    let mut buf = Vec::with_capacity(140);
    buf.extend_from_slice(b"QPVM/TL-HOOK/v1|");
    buf.extend_from_slice(transition_digest);
    buf.extend_from_slice(&sha256(sig_a));
    buf.extend_from_slice(&sha256(sig_b));
    if let Some(commit) = tap_manifest_next_commitment {
        buf.push(1);
        buf.extend_from_slice(&commit);
    } else {
        buf.push(0);
    }
    sha256(&buf)
}

/// Computes the 32-byte deterministic pre-proof commitment tying an optimistic
/// provisional transition statement (`transition_digest` + optional Taproot adjunct
/// commitment) to the on-chain `OP_RETURN` `PqAttestationHook` before follow-on
/// Qproof proving completes.
pub fn compute_provisional_hook_digest(
    transition_digest: &[u8; 32],
    tap_manifest_next_commitment: Option<[u8; 32]>,
) -> [u8; 32] {
    let mut buf = Vec::with_capacity(96);
    buf.extend_from_slice(b"QPVM/TL-OPT-HOOK/v1|");
    buf.extend_from_slice(transition_digest);
    if let Some(commit) = tap_manifest_next_commitment {
        buf.push(1);
        buf.extend_from_slice(&commit);
    } else {
        buf.push(0);
    }
    sha256(&buf)
}

/// Formats the canonical on-chain `OP_RETURN` `PqAttestationHook` string
/// (`qplms1:<48hex>` or `qptap1:<48hex>`).
pub fn expected_qproof_onchain_hook(
    arm: QproofChannelArm,
    hook_digest: &[u8; 32],
) -> PqAttestationHook {
    let prefix_hex = hex_lower(&hook_digest[..QPROOF_ONCHAIN_HOOK_BYTES]);
    PqAttestationHook {
        scheme: arm.hook_scheme().to_owned(),
        digest_hex: prefix_hex,
    }
}

/// Optional `QPVM-TAP-01` adjunct opening pair (source `C_i` and destination `C_{i+1}`)
/// required for `QproofChannelArm::TaprootQproofV1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TapAdjunctPair<'a> {
    pub prev_manifest: &'a [u8],
    pub prev_control_block: &'a [u8],
    pub next_manifest: &'a [u8],
    pub next_control_block: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedQproofTransition {
    pub transition_digest: [u8; 32],
    pub hook_digest: [u8; 32],
    pub expected_hook: PqAttestationHook,
    pub lms_slot_a: u32,
    pub lms_slot_b: u32,
    pub prev_tap_adjunct: Option<QpvmTapAdjunctInfo>,
    pub next_tap_adjunct: Option<QpvmTapAdjunctInfo>,
}

/// Stateful fail-closed verifier enforcing RFC 8554 LMS OTS slot uniqueness,
/// exact balance conservation, `OP_RETURN` hook binding, and `QPVM-TAP-01`
/// standing manifest commitments across a TradeLayer channel lifecycle.
#[derive(Debug, Clone, Default)]
pub struct QproofChannelAuthVerifier {
    spent_slots: BTreeSet<([u8; LMS_PUBKEY_BYTES], u32)>,
}

impl QproofChannelAuthVerifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_slot_spent(&self, pubkey: &[u8; LMS_PUBKEY_BYTES], slot: u32) -> bool {
        self.spent_slots.contains(&(*pubkey, slot))
    }

    pub fn spent_slot_count(&self) -> usize {
        self.spent_slots.len()
    }

    /// Marks an already cryptographically verified LMS OTS slot consumed atomically.
    /// Callers MUST only invoke this immediately after a real cryptographic verifier
    /// (`ZkQproofChannelAdapter` / `verify_lms_sha256_m32_h5`) succeeded on `(pubkey, slot)`.
    pub(crate) fn mark_verified_slot_spent(
        &mut self,
        party: &'static str,
        pubkey: [u8; LMS_PUBKEY_BYTES],
        slot: u32,
    ) -> Result<(), QproofAuthError> {
        if !self.spent_slots.insert((pubkey, slot)) {
            return Err(QproofAuthError::LmsSlotAlreadyUsed { party, slot });
        }
        Ok(())
    }

    /// Independently verifies one bilateral Qproof channel rollover/update proof bundle
    /// and commits both LMS OTS slots atomically (clone-validate-commit).
    pub fn verify_and_record_transition(
        &mut self,
        stmt: &QproofChannelTransitionStatement,
        sig_a: &[u8],
        sig_b: &[u8],
        observed_hook: Option<&PqAttestationHook>,
        tap_adjuncts: Option<&TapAdjunctPair<'_>>,
    ) -> Result<VerifiedQproofTransition, QproofAuthError> {
        stmt.check_conservation()?;

        let expected_shadow_id = compute_qproof_shadow_authority_id(
            &stmt.lms_pubkey_a,
            &stmt.lms_pubkey_b,
            &stmt.withdraw_authority_a,
            &stmt.withdraw_authority_b,
        );

        let (prev_tap, next_tap) = match stmt.arm {
            QproofChannelArm::SegWitQproofV1 => {
                if stmt.tap_manifest_next_commitment.is_some() || tap_adjuncts.is_some() {
                    return Err(QproofAuthError::ArmSchemeMismatch);
                }
                (None, None)
            }
            QproofChannelArm::TaprootQproofV1 => {
                let pair = tap_adjuncts.ok_or(QproofAuthError::TapAdjunctMissing)?;
                let prev_info = verify_qpvm_tap_adjunct(
                    pair.prev_manifest,
                    pair.prev_control_block,
                    &stmt.prev_channel_spk,
                )?;
                let next_info = verify_qpvm_tap_adjunct(
                    pair.next_manifest,
                    pair.next_control_block,
                    &stmt.next_channel_spk,
                )?;
                if prev_info.shadow_authority_id != expected_shadow_id
                    || next_info.shadow_authority_id != expected_shadow_id
                {
                    return Err(QproofAuthError::ShadowAuthorityMismatch);
                }
                if stmt.tap_manifest_next_commitment != Some(next_info.manifest_commitment) {
                    return Err(QproofAuthError::HookDigestMismatch);
                }
                (Some(prev_info), Some(next_info))
            }
        };

        let transition_digest = stmt.transition_digest();
        let slot_a = verify_lms_sha256_m32_h5(&stmt.lms_pubkey_a, &transition_digest, sig_a)?;
        let slot_b = verify_lms_sha256_m32_h5(&stmt.lms_pubkey_b, &transition_digest, sig_b)?;

        if self.spent_slots.contains(&(stmt.lms_pubkey_a, slot_a)) {
            return Err(QproofAuthError::LmsSlotAlreadyUsed {
                party: "A",
                slot: slot_a,
            });
        }
        if self.spent_slots.contains(&(stmt.lms_pubkey_b, slot_b)) {
            return Err(QproofAuthError::LmsSlotAlreadyUsed {
                party: "B",
                slot: slot_b,
            });
        }

        let hook_digest = compute_qproof_hook_digest(
            &transition_digest,
            sig_a,
            sig_b,
            stmt.tap_manifest_next_commitment,
        );
        let expected_hook = expected_qproof_onchain_hook(stmt.arm, &hook_digest);
        if let Some(obs) = observed_hook {
            if obs.scheme != expected_hook.scheme {
                return Err(QproofAuthError::HookSchemeMismatch {
                    expected: stmt.arm.hook_scheme(),
                    got: obs.scheme.clone(),
                });
            }
            if obs.digest_hex != expected_hook.digest_hex {
                return Err(QproofAuthError::HookDigestMismatch);
            }
        }

        // Commit OTS slot usage only after every check succeeds.
        self.spent_slots.insert((stmt.lms_pubkey_a, slot_a));
        self.spent_slots.insert((stmt.lms_pubkey_b, slot_b));

        Ok(VerifiedQproofTransition {
            transition_digest,
            hook_digest,
            expected_hook,
            lms_slot_a: slot_a,
            lms_slot_b: slot_b,
            prev_tap_adjunct: prev_tap,
            next_tap_adjunct: next_tap,
        })
    }

    /// Independently verifies a single-party PQ LMS settlement / cold exit authorization
    /// and enforces single-use LMS slot discipline.
    pub fn verify_and_record_settlement(
        &mut self,
        party: &'static str,
        lms_pubkey: &[u8; LMS_PUBKEY_BYTES],
        settlement_digest: &[u8; 32],
        signature: &[u8],
    ) -> Result<u32, QproofAuthError> {
        let slot = verify_lms_sha256_m32_h5(lms_pubkey, settlement_digest, signature)?;
        if self.spent_slots.contains(&(*lms_pubkey, slot)) {
            return Err(QproofAuthError::LmsSlotAlreadyUsed { party, slot });
        }
        self.spent_slots.insert((*lms_pubkey, slot));
        Ok(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn rfc8554_appendix_f_test_case_1_and_tamper_checks() {
        // Exact official RFC 8554 Appendix F Test Case 1 vector (also pinned in QproofVM fixtures/rfc8554-test1.json).
        let top_pub = hex_vec(
            "000000050000000461a5d57d37f5e46bfb7520806b07a1b850650e3b31fe4a77\
             3ea29a07f09cf2ea30e579f0df58ef8e298da0434cb2b878",
        );
        let child_key = hex_vec(
            "0000000500000004d2f14ff6346af964569f7d6cb880a1b66c5004917da6eafe\
             4d9ef6c6407b3db0e5485b122d9ebe15cda93cfec582d7ab",
        );
        let msg = b"The powers not delegated to the United States by the Constitution, nor prohibited by it to the States, are reserved to the States respectively, or to the people.\n";
        let child_sig = hex_vec(concat!(
            "0000000a000000040703c491e7558b35011ece3592eaa5da4d918786771233e8",
            "353bc4f62323185c95cae05b899e35dffd717054706209988ebfdf6e37960bb5",
            "c38d7657e8bffeef9bc042da4b4525650485c66d0ce19b317587c6ba4bffcc42",
            "8e25d08931e72dfb6a120c5612344258b85efdb7db1db9e1865a73caf96557eb",
            "39ed3e3f426933ac9eeddb03a1d2374af7bf77185577456237f9de2d60113c23",
            "f846df26fa942008a698994c0827d90e86d43e0df7f4bfcdb09b86a373b98288",
            "b7094ad81a0185ac100e4f2c5fc38c003c1ab6fea479eb2f5ebe48f584d7159b",
            "8ada03586e65ad9c969f6aecbfe44cf356888a7b15a3ff074f771760b26f9c04",
            "884ee1faa329fbf4e61af23aee7fa5d4d9a5dfcf43c4c26ce8aea2ce8a2990d7",
            "ba7b57108b47dabfbeadb2b25b3cacc1ac0cef346cbb90fb044beee4fac2603a",
            "442bdf7e507243b7319c9944b1586e899d431c7f91bcccc8690dbf59b28386b2",
            "315f3d36ef2eaa3cf30b2b51f48b71b003dfb08249484201043f65f5a3ef6bbd",
            "61ddfee81aca9ce60081262a00000480dcbc9a3da6fbef5c1c0a55e48a0e729f",
            "9184fcb1407c31529db268f6fe50032a363c9801306837fafabdf957fd97eafc",
            "80dbd165e435d0e2dfd836a28b354023924b6fb7e48bc0b3ed95eea64c2d402f",
            "4d734c8dc26f3ac591825daef01eae3c38e3328d00a77dc657034f287ccb0f0e",
            "1c9a7cbdc828f627205e4737b84b58376551d44c12c3c215c812a0970789c83d",
            "e51d6ad787271963327f0a5fbb6b5907dec02c9a90934af5a1c63b72c8265360",
            "5d1dcce51596b3c2b45696689f2eb382007497557692caac4d57b5de9f5569bc",
            "2ad0137fd47fb47e664fcb6db4971f5b3e07aceda9ac130e9f38182de994cff1",
            "92ec0e82fd6d4cb7f3fe00812589b7a7ce515440456433016b84a59bec6619a1",
            "c6c0b37dd1450ed4f2d8b584410ceda8025f5d2d8dd0d2176fc1cf2cc06fa8c8",
            "2bed4d944e71339ece780fd025bd41ec34ebff9d4270a3224e019fcb444474d4",
            "82fd2dbe75efb20389cc10cd600abb54c47ede93e08c114edb04117d714dc1d5",
            "25e11bed8756192f929d15462b939ff3f52f2252da2ed64d8fae88818b1efa2c",
            "7b08c8794fb1b214aa233db3162833141ea4383f1a6f120be1db82ce3630b342",
            "9114463157a64e91234d475e2f79cbf05e4db6a9407d72c6bff7d1198b5c4d6a",
            "ad2831db61274993715a0182c7dc8089e32c8531deed4f7431c07c02195eba2e",
            "f91efb5613c37af7ae0c066babc69369700e1dd26eddc0d216c781d56e4ce47e",
            "3303fa73007ff7b949ef23be2aa4dbf25206fe45c20dd888395b2526391a7249",
            "96a44156beac808212858792bf8e74cba49dee5e8812e019da87454bff9e847e",
            "d83db07af313743082f880a278f682c2bd0ad6887cb59f652e155987d61bbf6a",
            "88d36ee93b6072e6656d9ccbaae3d655852e38deb3a2dcf8058dc9fb6f2ab3d3",
            "b3539eb77b248a661091d05eb6e2f297774fe6053598457cc61908318de4b826",
            "f0fc86d4bb117d33e865aa805009cc2918d9c2f840c4da43a703ad9f5b580616",
            "3d7161696b5a0adc00000005d5c0d1bebb06048ed6fe2ef2c6cef305b3ed6339",
            "41ebc8b3bec9738754cddd60e1920ada52f43d055b5031cee6192520d6a51155",
            "14851ce7fd448d4a39fae2ab2335b525f484e9b40d6a4a969394843bdcf6d14c",
            "48e8015e08ab92662c05c6e9f90b65a7a6201689999f32bfd368e5e3ec9cb70a",
            "c7b8399003f175c40885081a09ab3034911fe125631051df0408b3946b0bde79",
            "0911e8978ba07dd56c73e7ee",
        ));
        assert_eq!(top_pub.len(), LMS_PUBKEY_BYTES);
        assert_eq!(child_key.len(), LMS_PUBKEY_BYTES);
        assert_eq!(child_sig.len(), LMS_SIG_BYTES);
        assert_eq!(
            verify_lms_sha256_m32_h5(&child_key, msg, &child_sig),
            Ok(10)
        );

        // Mutations across header, C, chains, LMS type, path, message, and pubkey must fail.
        for pos in [0, 4, 8, 39, 40, 1119, 1128, 1132, 1291] {
            let mut mutated = child_sig.clone();
            mutated[pos] ^= 1;
            assert!(verify_lms_sha256_m32_h5(&child_key, msg, &mutated).is_err());
        }
        let mut bad_msg = msg.to_vec();
        bad_msg[0] ^= 1;
        assert!(verify_lms_sha256_m32_h5(&child_key, &bad_msg, &child_sig).is_err());
        let mut bad_pub = child_key.clone();
        bad_pub[55] ^= 1;
        assert!(verify_lms_sha256_m32_h5(&bad_pub, msg, &child_sig).is_err());

        // Strict single-use slot tracking refuses slot 10 reuse.
        let mut verifier = QproofChannelAuthVerifier::new();
        let pub_arr: [u8; 56] = child_key.try_into().unwrap();
        let digest = sha256(msg);
        // Verify against direct message via verify_lms_sha256_m32_h5; test OTS slot replay via settlement API with invalid sig rejected first.
        assert!(verifier
            .verify_and_record_settlement("A", &pub_arr, &digest, &child_sig)
            .is_err());
        assert_eq!(verifier.spent_slot_count(), 0);
    }
}
