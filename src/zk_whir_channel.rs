//! `ZkVerifyV1` verifier adapter and canonical statement/commitment codec for
//! `ZkSystem::WhirChannel` (`TL-QPROOF-WHIR-03`).
//!
//! Integrates a version-pinned, deterministic, pure-CPU Spartan-WHIR SPARK verifier
//! (`tl-whir-channel serve-verifier`, pinned `ethereum/spartan-whir` + Plonky3 `p3-whir`,
//! `#![forbid(unsafe_code)]`, zero CUDA) into TradeLayer's consensus validation path while
//! keeping `tradelayer-core` strictly zero-dependency.
//!
//! # Security Layer Separation
//! 1. **Proof-System Soundness (Spartan-WHIR SPARK, `116`-bit `JohnsonBound` / `UniqueDecoding`):**
//!    Proves inside R1CS (`tl/qproof-channel-transition-whir/v1`, 8 SHA-256 blocks + exact
//!    51-bit arithmetic) that `chain_genesis_hash`, `prior_state_commitment`,
//!    `resulting_state_commitment`, `qproof_transition_digest`, and `auth_transition_commitment`
//!    satisfy exact balance conservation, cumulative fee-sink accounting, monotonic sequence
//!    progression, single-use channel non-reuse (`prev_spk_hash != next_spk_hash`), withdrawal
//!    authority invariance, and OTS slot bounds (`< 32`).
//! 2. **Application Authorization (`RFC 8554 LMS-SHA256-M32-H5` + `QPVM-TAP-01`):**
//!    Verified natively in pure Rust inside [`ZkWhirChannelSubprocessAdapter`] against both
//!    registered LMS pubkeys, Taproot adjunct openings, and single-use OTS slot tracking.
//! 3. **Bitcoin L1 Custody:**
//!    Classical BIP-340/341 Taproot key-path 2-of-2 MuSig2 spend (`-acceptnonstdtxn=0`);
//!    Bitcoin L1 script does NOT verify WHIR proofs or LMS signatures.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Instant;

use crate::bitcoin_p2tr_verify::verify_qpvm_tap_adjunct;
use crate::hash256::sha256;
use crate::pqsb_vault::hex_lower;
use crate::qproof_channel_auth::{
    verify_lms_sha256_m32_h5, QproofChannelArm, LMOTS_TYPE_SHA256_N32_W8, LMS_PUBKEY_BYTES,
    LMS_TYPE_SHA256_M32_H5,
};
use crate::zk_qproof_adapter::QproofChannelProofBlobV1;
use crate::zk_verify::{
    public_inputs_hash, VerifiedStatement, VerifierAssuranceKind, ZkReject, ZkSystem, ZkVerifier,
    MAX_WHIR_TX_PROOF_BYTES,
};

/// Current pinned verifier version for `ZkSystem::WhirChannel`.
pub const WHIR_CHANNEL_VERIFIER_VERSION: u32 = 1;
/// Exact public-input lane count for `ZkSystem::WhirChannel`:
/// - `[0]` `ZkVerifyV1 binding_element`
/// - `[1]` `chain_genesis_hash`
/// - `[2]` `prior_state_commitment`
/// - `[3]` `resulting_state_commitment`
/// - `[4]` `qproof_transition_digest` (also `statement_key = [4]` single-use nullifier)
/// - `[5]` `auth_transition_commitment`
pub const WHIR_CHANNEL_PUBLIC_INPUT_LAYOUT: u32 = 6;
/// Canonical magic prefix for `WhirChannelVerifyingKeyV1`.
pub const WHIR_CHANNEL_VK_MAGIC: &[u8; 5] = b"TLWK\x01";
/// Fixed serialized length of `WhirChannelVerifyingKeyV1`:
/// `5 (magic) + 1 (arm) + 32 (chain_genesis) + 32 (whir_vk_sha256) + 56 (lms_a) + 56 (lms_b) + 32 (shadow_auth) + 32 (policy_id)`.
pub const WHIR_CHANNEL_VK_LEN: usize = 246;
/// Canonical relation identifier enforced on every `SHZW01` WHIR envelope.
pub const WHIR_CHANNEL_RELATION_ID: &str = "tl/qproof-channel-transition-whir/v1";

/// Explicit non-production qualification constants (must remain `false`).
pub const WHIR_CHANNEL_PRODUCTION_QUALIFIED: bool = false;
pub const WHIR_CHANNEL_L1_SCRIPT_VERIFIED: bool = false;
pub const WHIR_CHANNEL_MAINNET_QUALIFIED: bool = false;

/// Official Bitcoin Testnet4 genesis block hash (display big-endian hex bytes).
pub const BITCOIN_TESTNET4_GENESIS_HEX: &str =
    "00000000da84f2bafbbc53dee25a72ae507ff4914b867c565be350b0da8bf043";

// ---------------------------------------------------------------------------
// Canonical Bit-Exact SHA-256 Commitment Functions (match `tl_qproof_channel.rs`)
// ---------------------------------------------------------------------------

pub fn compute_whir_auth_policy_hash(
    withdraw_authority_a: &str,
    withdraw_authority_b: &str,
    policy_id: &[u8; 32],
) -> [u8; 32] {
    let mut buf =
        Vec::with_capacity(16 + withdraw_authority_a.len() + withdraw_authority_b.len() + 32);
    buf.extend_from_slice(b"TLQPW3AP|");
    buf.extend_from_slice(withdraw_authority_a.as_bytes());
    buf.push(b'|');
    buf.extend_from_slice(withdraw_authority_b.as_bytes());
    buf.push(b'|');
    buf.extend_from_slice(policy_id);
    sha256(&buf)
}

pub fn compute_whir_lms_pubkeys_hash(
    lms_pubkey_a: &[u8; LMS_PUBKEY_BYTES],
    lms_pubkey_b: &[u8; LMS_PUBKEY_BYTES],
) -> [u8; 32] {
    let mut buf = [0u8; LMS_PUBKEY_BYTES * 2];
    buf[..LMS_PUBKEY_BYTES].copy_from_slice(lms_pubkey_a);
    buf[LMS_PUBKEY_BYTES..].copy_from_slice(lms_pubkey_b);
    sha256(&buf)
}

pub fn compute_whir_domain_root(
    chain_genesis_hash: &[u8; 32],
    auth_policy_hash: &[u8; 32],
    lms_pubkeys_hash: &[u8; 32],
) -> [u8; 32] {
    let mut buf = [0u8; 8 + 32 + 32 + 32];
    buf[0..8].copy_from_slice(b"TLQPW3DM");
    buf[8..40].copy_from_slice(chain_genesis_hash);
    buf[40..72].copy_from_slice(auth_policy_hash);
    buf[72..104].copy_from_slice(lms_pubkeys_hash);
    sha256(&buf)
}

pub fn compute_whir_state_commitment(
    domain_root: &[u8; 32],
    spk_hash: &[u8; 32],
    bal_a: u64,
    bal_b: u64,
    fee_sink: u64,
    rollover_seq: u64,
) -> [u8; 32] {
    let mut buf = [0u8; 8 + 32 + 32 + 8 + 8 + 8 + 8];
    buf[0..8].copy_from_slice(b"TLQPW3ST");
    buf[8..40].copy_from_slice(domain_root);
    buf[40..72].copy_from_slice(spk_hash);
    buf[72..80].copy_from_slice(&bal_a.to_le_bytes());
    buf[80..88].copy_from_slice(&bal_b.to_le_bytes());
    buf[88..96].copy_from_slice(&fee_sink.to_le_bytes());
    buf[96..104].copy_from_slice(&rollover_seq.to_le_bytes());
    sha256(&buf)
}

pub fn compute_whir_auth_transition_commitment(
    prior_state_commitment: &[u8; 32],
    resulting_state_commitment: &[u8; 32],
    qproof_transition_digest: &[u8; 32],
    lms_slot_a: u32,
    lms_slot_b: u32,
) -> [u8; 32] {
    let mut buf = [0u8; 8 + 32 + 32 + 32 + 4 + 4];
    buf[0..8].copy_from_slice(b"TLQPW3AT");
    buf[8..40].copy_from_slice(prior_state_commitment);
    buf[40..72].copy_from_slice(resulting_state_commitment);
    buf[72..104].copy_from_slice(qproof_transition_digest);
    buf[104..108].copy_from_slice(&lms_slot_a.to_le_bytes());
    buf[108..112].copy_from_slice(&lms_slot_b.to_le_bytes());
    sha256(&buf)
}

// ---------------------------------------------------------------------------
// Verifying Key & Proof Wire Codecs
// ---------------------------------------------------------------------------

fn validate_lms_header(pubkey: &[u8; LMS_PUBKEY_BYTES]) -> Result<(), ZkReject> {
    let lms_type = u32::from_be_bytes(pubkey[0..4].try_into().expect("4B"));
    let ots_type = u32::from_be_bytes(pubkey[4..8].try_into().expect("4B"));
    if lms_type != LMS_TYPE_SHA256_M32_H5 || ots_type != LMOTS_TYPE_SHA256_N32_W8 {
        return Err(ZkReject::MalformedKey);
    }
    Ok(())
}

/// Immutable verifying key registered in `Registry` under `ZkSystem::WhirChannel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhirChannelVerifyingKeyV1 {
    pub arm: QproofChannelArm,
    pub chain_genesis_hash: [u8; 32],
    pub whir_vk_sha256: [u8; 32],
    pub lms_pubkey_a: [u8; LMS_PUBKEY_BYTES],
    pub lms_pubkey_b: [u8; LMS_PUBKEY_BYTES],
    pub shadow_authority_id: [u8; 32],
    pub policy_id: [u8; 32],
}

impl WhirChannelVerifyingKeyV1 {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(WHIR_CHANNEL_VK_LEN);
        out.extend_from_slice(WHIR_CHANNEL_VK_MAGIC);
        out.push(match self.arm {
            QproofChannelArm::SegWitQproofV1 => 1,
            QproofChannelArm::TaprootQproofV1 => 2,
        });
        out.extend_from_slice(&self.chain_genesis_hash);
        out.extend_from_slice(&self.whir_vk_sha256);
        out.extend_from_slice(&self.lms_pubkey_a);
        out.extend_from_slice(&self.lms_pubkey_b);
        out.extend_from_slice(&self.shadow_authority_id);
        out.extend_from_slice(&self.policy_id);
        debug_assert_eq!(out.len(), WHIR_CHANNEL_VK_LEN);
        out
    }

    pub fn decode(raw: &[u8]) -> Result<Self, ZkReject> {
        if raw.len() != WHIR_CHANNEL_VK_LEN || &raw[0..5] != WHIR_CHANNEL_VK_MAGIC {
            return Err(ZkReject::MalformedKey);
        }
        let arm = match raw[5] {
            1 => QproofChannelArm::SegWitQproofV1,
            2 => QproofChannelArm::TaprootQproofV1,
            _ => return Err(ZkReject::MalformedKey),
        };
        let chain_genesis_hash: [u8; 32] =
            raw[6..38].try_into().map_err(|_| ZkReject::MalformedKey)?;
        let whir_vk_sha256: [u8; 32] =
            raw[38..70].try_into().map_err(|_| ZkReject::MalformedKey)?;
        if whir_vk_sha256 == [0u8; 32] {
            return Err(ZkReject::MalformedKey);
        }
        let lms_pubkey_a: [u8; LMS_PUBKEY_BYTES] = raw[70..126]
            .try_into()
            .map_err(|_| ZkReject::MalformedKey)?;
        let lms_pubkey_b: [u8; LMS_PUBKEY_BYTES] = raw[126..182]
            .try_into()
            .map_err(|_| ZkReject::MalformedKey)?;
        validate_lms_header(&lms_pubkey_a)?;
        validate_lms_header(&lms_pubkey_b)?;
        let shadow_authority_id: [u8; 32] = raw[182..214]
            .try_into()
            .map_err(|_| ZkReject::MalformedKey)?;
        let policy_id: [u8; 32] = raw[214..246]
            .try_into()
            .map_err(|_| ZkReject::MalformedKey)?;
        Ok(Self {
            arm,
            chain_genesis_hash,
            whir_vk_sha256,
            lms_pubkey_a,
            lms_pubkey_b,
            shadow_authority_id,
            policy_id,
        })
    }
}

/// Registration-time key & layout validation invoked by `Registry::register_zk_program`.
pub fn check_whir_channel_key(key_bytes: &[u8], public_input_layout: u32) -> Result<(), ZkReject> {
    if public_input_layout != WHIR_CHANNEL_PUBLIC_INPUT_LAYOUT {
        return Err(ZkReject::MalformedKey);
    }
    let _ = WhirChannelVerifyingKeyV1::decode(key_bytes)?;
    Ok(())
}

/// Composite wire proof payload verified by `ZkWhirChannelSubprocessAdapter`:
/// `4B qproof_len (BE) || QproofChannelProofBlobV1 || 4B whir_len (BE) || SHZW01 envelope bytes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhirChannelProofBlobV1 {
    pub qproof: QproofChannelProofBlobV1,
    pub whir_shzw01: Vec<u8>,
}

impl WhirChannelProofBlobV1 {
    pub fn encode(&self) -> Result<Vec<u8>, ZkReject> {
        let qbytes = self.qproof.encode()?;
        if self.whir_shzw01.is_empty()
            || self.whir_shzw01.len() + qbytes.len() + 12 > MAX_WHIR_TX_PROOF_BYTES
        {
            return Err(ZkReject::MalformedProof);
        }
        let mut out = Vec::with_capacity(8 + qbytes.len() + self.whir_shzw01.len());
        out.extend_from_slice(&(qbytes.len() as u32).to_be_bytes());
        out.extend_from_slice(&qbytes);
        out.extend_from_slice(&(self.whir_shzw01.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.whir_shzw01);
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
        if raw.len() < 12 || raw.len() > MAX_WHIR_TX_PROOF_BYTES {
            return Err(ZkReject::MalformedProof);
        }
        let qlen = u32::from_be_bytes(raw[0..4].try_into().map_err(|_| ZkReject::MalformedProof)?)
            as usize;
        let qend = 4usize.checked_add(qlen).ok_or(ZkReject::MalformedProof)?;
        if qend + 4 > raw.len() {
            return Err(ZkReject::MalformedProof);
        }
        let qproof = QproofChannelProofBlobV1::decode(arm, &raw[4..qend])?;
        let wlen = u32::from_be_bytes(
            raw[qend..qend + 4]
                .try_into()
                .map_err(|_| ZkReject::MalformedProof)?,
        ) as usize;
        let wend = (qend + 4)
            .checked_add(wlen)
            .ok_or(ZkReject::MalformedProof)?;
        if wlen == 0 || wend != raw.len() {
            return Err(ZkReject::MalformedProof);
        }
        Ok(Self {
            qproof,
            whir_shzw01: raw[qend + 4..wend].to_vec(),
        })
    }
}

// ---------------------------------------------------------------------------
// Deterministic Pure-CPU Subprocess Verifier Adapter (`tl-whir-channel`)
// ---------------------------------------------------------------------------

struct WarmWhirProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    vk_sha256_hex: String,
}

impl Drop for WarmWhirProcess {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "{{\"op\":\"shutdown\"}}");
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Version-pinned, deterministic `ZkVerifier` for `ZkSystem::WhirChannel` (`v1`).
///
/// Enforces BOTH:
/// 1. Native pure-Rust RFC 8554 `LMS-SHA256-M32-H5` + `QPVM-TAP-01` application authorization, AND
/// 2. Independent cryptographic Spartan-WHIR SPARK proof verification via a persistent warm
///    pure-CPU `tl-whir-channel serve-verifier` process with strict `vk_sha256` & `SHZW01` pinning.
pub struct ZkWhirChannelSubprocessAdapter {
    pub binary_path: PathBuf,
    pub vk_path: PathBuf,
    pub expected_vk_sha256: [u8; 32],
    process: RefCell<Option<WarmWhirProcess>>,
    last_whir_verify_us: Cell<u128>,
    last_whir_ipc_us: Cell<u128>,
    last_native_auth_us: Cell<u128>,
}

impl std::fmt::Debug for ZkWhirChannelSubprocessAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZkWhirChannelSubprocessAdapter")
            .field("binary_path", &self.binary_path)
            .field("vk_path", &self.vk_path)
            .field("expected_vk_sha256", &hex_lower(&self.expected_vk_sha256))
            .finish()
    }
}

impl Clone for ZkWhirChannelSubprocessAdapter {
    fn clone(&self) -> Self {
        Self::new(
            self.binary_path.clone(),
            self.vk_path.clone(),
            self.expected_vk_sha256,
        )
    }
}

fn parse_json_u128_field(line: &str, key: &str) -> Option<u128> {
    let needle = format!("\"{key}\":");
    let start = line.find(&needle)? + needle.len();
    let rest = line[start..].trim_start();
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    rest[..digits_len].parse::<u128>().ok()
}

fn parse_json_str_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":\"");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

impl ZkWhirChannelSubprocessAdapter {
    pub fn new(binary_path: PathBuf, vk_path: PathBuf, expected_vk_sha256: [u8; 32]) -> Self {
        Self {
            binary_path,
            vk_path,
            expected_vk_sha256,
            process: RefCell::new(None),
            last_whir_verify_us: Cell::new(0),
            last_whir_ipc_us: Cell::new(0),
            last_native_auth_us: Cell::new(0),
        }
    }

    pub fn last_timings_us(&self) -> (u128, u128, u128) {
        (
            self.last_native_auth_us.get(),
            self.last_whir_verify_us.get(),
            self.last_whir_ipc_us.get(),
        )
    }

    fn ensure_started(&self) -> Result<(), ZkReject> {
        let mut slot = self.process.borrow_mut();
        if let Some(proc_ref) = slot.as_mut() {
            if matches!(proc_ref.child.try_wait(), Ok(None)) {
                return Ok(());
            }
            *slot = None;
        }

        if !self.binary_path.is_file() || !self.vk_path.is_file() {
            return Err(ZkReject::VerifierUnavailable);
        }
        let pin_hex = hex_lower(&self.expected_vk_sha256);
        let mut cmd = Command::new(&self.binary_path);
        cmd.arg("serve-verifier")
            .arg("--vk")
            .arg(&self.vk_path)
            .arg("--expected-vk-sha256")
            .arg(&pin_hex)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|_| ZkReject::VerifierUnavailable)?;
        let stdin = child.stdin.take().ok_or(ZkReject::VerifierUnavailable)?;
        let stdout_raw = child.stdout.take().ok_or(ZkReject::VerifierUnavailable)?;
        let mut stdout = BufReader::new(stdout_raw);

        // Read mandatory ready banner and verify exact VK SHA-256 pin + ready=true!
        let mut banner = String::new();
        let n = stdout
            .read_line(&mut banner)
            .map_err(|_| ZkReject::VerifierUnavailable)?;
        if n == 0 || !banner.contains("\"ok\":true") || !banner.contains("\"ready\":true") {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ZkReject::VerifierUnavailable);
        }
        let loaded_vk =
            parse_json_str_field(&banner, "vk_sha256").ok_or(ZkReject::VerifierUnavailable)?;
        if !loaded_vk.eq_ignore_ascii_case(&pin_hex) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ZkReject::InvalidProof);
        }
        *slot = Some(WarmWhirProcess {
            child,
            stdin,
            stdout,
            vk_sha256_hex: pin_hex,
        });
        Ok(())
    }

    fn call_whir_verify(
        &self,
        vk_sha256_hex: &str,
        authoritative_public_bytes: &[u8; 160],
        shzw01_bytes: &[u8],
    ) -> Result<(), ZkReject> {
        self.ensure_started()?;
        let t_ipc = Instant::now();
        let req = format!(
            "{{\"op\":\"verify\",\"expected_vk_sha256\":\"{}\",\"public_bytes_hex\":\"{}\",\"envelope_hex\":\"{}\"}}\n",
            vk_sha256_hex,
            hex_lower(authoritative_public_bytes),
            hex_lower(shzw01_bytes),
        );
        let mut slot = self.process.borrow_mut();
        let proc_ref = slot.as_mut().ok_or(ZkReject::VerifierUnavailable)?;
        if !proc_ref.vk_sha256_hex.eq_ignore_ascii_case(vk_sha256_hex) {
            return Err(ZkReject::InvalidProof);
        }
        if proc_ref.stdin.write_all(req.as_bytes()).is_err() || proc_ref.stdin.flush().is_err() {
            *slot = None;
            return Err(ZkReject::VerifierUnavailable);
        }
        let mut resp = String::new();
        let read_res = proc_ref.stdout.read_line(&mut resp);
        let ipc_total_us = t_ipc.elapsed().as_micros();
        match read_res {
            Ok(0) | Err(_) => {
                *slot = None;
                return Err(ZkReject::VerifierUnavailable);
            }
            Ok(_) => {}
        }
        let verify_us = parse_json_u128_field(&resp, "verify_us").unwrap_or(0);
        self.last_whir_verify_us.set(verify_us);
        self.last_whir_ipc_us
            .set(ipc_total_us.saturating_sub(verify_us));

        let status = parse_json_str_field(&resp, "status").unwrap_or("unknown");
        let exit_code = parse_json_u128_field(&resp, "exit_code").unwrap_or(99);
        if resp.contains("\"ok\":true") && status == "accepted" && exit_code == 0 {
            let resp_vk = parse_json_str_field(&resp, "vk_sha256").unwrap_or("");
            if !resp_vk.eq_ignore_ascii_case(vk_sha256_hex) {
                return Err(ZkReject::InvalidProof);
            }
            Ok(())
        } else if status == "parser_rejected" || exit_code == 2 {
            Err(ZkReject::MalformedProof)
        } else {
            Err(ZkReject::InvalidProof)
        }
    }
}

impl ZkVerifier for ZkWhirChannelSubprocessAdapter {
    fn assurance_kind(&self) -> VerifierAssuranceKind {
        VerifierAssuranceKind::ActualCryptographic
    }

    fn supports_version(&self, system: ZkSystem, verifier_version: u32) -> bool {
        system == ZkSystem::WhirChannel && verifier_version == WHIR_CHANNEL_VERIFIER_VERSION
    }

    fn verify(
        &self,
        system: ZkSystem,
        key_bytes: &[u8],
        num_steps: u32,
        public_inputs: &[[u8; 32]],
        proof: &[u8],
    ) -> Result<VerifiedStatement, ZkReject> {
        if system != ZkSystem::WhirChannel {
            return Err(ZkReject::UnsupportedSystem);
        }
        if num_steps != 1 || public_inputs.len() != WHIR_CHANNEL_PUBLIC_INPUT_LAYOUT as usize {
            return Err(ZkReject::MalformedProof);
        }

        let t_native = Instant::now();
        let vk = WhirChannelVerifyingKeyV1::decode(key_bytes)?;
        if vk.whir_vk_sha256 != self.expected_vk_sha256 {
            return Err(ZkReject::InvalidProof);
        }
        let chain_genesis = &public_inputs[1];
        let prior_state = &public_inputs[2];
        let resulting_state = &public_inputs[3];
        let qproof_td = &public_inputs[4];
        let auth_transition = &public_inputs[5];

        if chain_genesis != &vk.chain_genesis_hash {
            return Err(ZkReject::InvalidProof);
        }
        let blob = WhirChannelProofBlobV1::decode(vk.arm, proof)?;

        // Layer 2: Native RFC 8554 LMS + QPVM-TAP-01 application authorization check.
        if vk.arm == QproofChannelArm::TaprootQproofV1 {
            let Some((prev, next)) = &blob.qproof.tap_openings else {
                return Err(ZkReject::MalformedProof);
            };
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
        }
        let slot_a = verify_lms_sha256_m32_h5(&vk.lms_pubkey_a, qproof_td, &blob.qproof.sig_a)
            .map_err(|_| ZkReject::InvalidProof)?;
        let slot_b = verify_lms_sha256_m32_h5(&vk.lms_pubkey_b, qproof_td, &blob.qproof.sig_b)
            .map_err(|_| ZkReject::InvalidProof)?;

        let expected_auth_commit = compute_whir_auth_transition_commitment(
            prior_state,
            resulting_state,
            qproof_td,
            slot_a,
            slot_b,
        );
        if &expected_auth_commit != auth_transition {
            return Err(ZkReject::InvalidProof);
        }
        self.last_native_auth_us.set(t_native.elapsed().as_micros());

        // Layer 1: Independent cryptographic Spartan-WHIR SPARK proof verification!
        let mut pub_160 = [0u8; 160];
        pub_160[0..32].copy_from_slice(chain_genesis);
        pub_160[32..64].copy_from_slice(prior_state);
        pub_160[64..96].copy_from_slice(resulting_state);
        pub_160[96..128].copy_from_slice(qproof_td);
        pub_160[128..160].copy_from_slice(auth_transition);

        let vk_pin_hex = hex_lower(&vk.whir_vk_sha256);
        self.call_whir_verify(&vk_pin_hex, &pub_160, &blob.whir_shzw01)?;

        Ok(VerifiedStatement {
            public_inputs_hash: public_inputs_hash(public_inputs),
        })
    }
}

// ---------------------------------------------------------------------------
// Batched WHIR Channel Verification (`ZkSystem::WhirChannelBatch = 5`, TL-QPROOF-WHIR-04)
// ---------------------------------------------------------------------------

/// Supported fixed Spartan-WHIR batch circuit capacities (`K in {1, 2, 4, 8, 16}`).
pub const SUPPORTED_WHIR_BATCH_CAPACITIES: [u32; 5] = [1, 2, 4, 8, 16];
/// Pinned verifier version for `ZkSystem::WhirChannelBatch`.
pub const WHIR_CHANNEL_BATCH_VERIFIER_VERSION: u32 = 1;
/// Exact public-input lane count for `ZkSystem::WhirChannelBatch`:
/// - `[0]` `ZkVerifyV1 binding_element`
/// - `[1]` `chain_genesis_hash`
/// - `[2]` `batch_prior_state_commitment`
/// - `[3]` `batch_resulting_state_commitment`
/// - `[4]` `batch_transitions_commitment` (also `statement_key = [4]` single-use nullifier)
/// - `[5]` `batch_auth_commitment`
pub const WHIR_CHANNEL_BATCH_PUBLIC_INPUT_LAYOUT: u32 = 6;
/// Canonical magic prefix for `WhirChannelBatchVerifyingKeyV1`.
pub const WHIR_CHANNEL_BATCH_VK_MAGIC: &[u8; 5] = b"TLWB\x01";
/// Fixed serialized length of `WhirChannelBatchVerifyingKeyV1`: `246 B + 4 B capacity`.
pub const WHIR_CHANNEL_BATCH_VK_LEN: usize = 250;

pub fn is_supported_whir_batch_capacity(k: u32) -> bool {
    SUPPORTED_WHIR_BATCH_CAPACITIES.contains(&k)
}

/// Initial batch transitions accumulator (`40 B` = 1 SHA-256 block):
/// `SHA256("TLQPW4B0" || batch_prior_state_commitment[32])`.
pub fn compute_whir_batch_acc_init(batch_prior_state_commitment: &[u8; 32]) -> [u8; 32] {
    let mut buf = [0u8; 40];
    buf[0..8].copy_from_slice(b"TLQPW4B0");
    buf[8..40].copy_from_slice(batch_prior_state_commitment);
    sha256(&buf)
}

/// Per-transition chained accumulator fold (`119 B` = 2 SHA-256 blocks, matches `tl_qproof_channel_batch.rs`).
#[allow(clippy::too_many_arguments)]
pub fn compute_whir_batch_step_acc(
    acc_prev: &[u8; 32],
    qproof_transition_digest: &[u8; 32],
    next_spk_hash: &[u8; 32],
    bal_a_after: u64,
    bal_b_after: u64,
    fee_atoms: u64,
    lms_slot_a: u32,
    lms_slot_b: u32,
) -> [u8; 32] {
    let mut buf = [0u8; 119];
    buf[0..32].copy_from_slice(acc_prev);
    buf[32..64].copy_from_slice(qproof_transition_digest);
    buf[64..96].copy_from_slice(next_spk_hash);
    buf[96..103].copy_from_slice(&bal_a_after.to_le_bytes()[..7]);
    buf[103..110].copy_from_slice(&bal_b_after.to_le_bytes()[..7]);
    buf[110..117].copy_from_slice(&fee_atoms.to_le_bytes()[..7]);
    buf[117] = lms_slot_a as u8;
    buf[118] = lms_slot_b as u8;
    sha256(&buf)
}

/// Batch authorization & cardinality commitment (`112 B` = 2 SHA-256 blocks):
/// `SHA256("TLQPW4BT" || prior[32] || resulting[32] || transitions_acc[32] || active_count_le4 || capacity_le4)`.
pub fn compute_whir_batch_auth_commitment(
    batch_prior_state_commitment: &[u8; 32],
    batch_resulting_state_commitment: &[u8; 32],
    batch_transitions_commitment: &[u8; 32],
    active_count: u32,
    capacity: u32,
) -> [u8; 32] {
    let mut buf = [0u8; 112];
    buf[0..8].copy_from_slice(b"TLQPW4BT");
    buf[8..40].copy_from_slice(batch_prior_state_commitment);
    buf[40..72].copy_from_slice(batch_resulting_state_commitment);
    buf[72..104].copy_from_slice(batch_transitions_commitment);
    buf[104..108].copy_from_slice(&active_count.to_le_bytes());
    buf[108..112].copy_from_slice(&capacity.to_le_bytes());
    sha256(&buf)
}

/// Immutable verifying key registered in `Registry` under `ZkSystem::WhirChannelBatch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhirChannelBatchVerifyingKeyV1 {
    pub capacity: u32,
    pub arm: QproofChannelArm,
    pub chain_genesis_hash: [u8; 32],
    pub whir_vk_sha256: [u8; 32],
    pub lms_pubkey_a: [u8; LMS_PUBKEY_BYTES],
    pub lms_pubkey_b: [u8; LMS_PUBKEY_BYTES],
    pub shadow_authority_id: [u8; 32],
    pub policy_id: [u8; 32],
}

impl WhirChannelBatchVerifyingKeyV1 {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(WHIR_CHANNEL_BATCH_VK_LEN);
        out.extend_from_slice(WHIR_CHANNEL_BATCH_VK_MAGIC);
        out.extend_from_slice(&self.capacity.to_be_bytes());
        out.push(match self.arm {
            QproofChannelArm::SegWitQproofV1 => 1,
            QproofChannelArm::TaprootQproofV1 => 2,
        });
        out.extend_from_slice(&self.chain_genesis_hash);
        out.extend_from_slice(&self.whir_vk_sha256);
        out.extend_from_slice(&self.lms_pubkey_a);
        out.extend_from_slice(&self.lms_pubkey_b);
        out.extend_from_slice(&self.shadow_authority_id);
        out.extend_from_slice(&self.policy_id);
        debug_assert_eq!(out.len(), WHIR_CHANNEL_BATCH_VK_LEN);
        out
    }

    pub fn decode(raw: &[u8]) -> Result<Self, ZkReject> {
        if raw.len() != WHIR_CHANNEL_BATCH_VK_LEN || &raw[0..5] != WHIR_CHANNEL_BATCH_VK_MAGIC {
            return Err(ZkReject::MalformedKey);
        }
        let capacity =
            u32::from_be_bytes(raw[5..9].try_into().map_err(|_| ZkReject::MalformedKey)?);
        if !is_supported_whir_batch_capacity(capacity) {
            return Err(ZkReject::MalformedKey);
        }
        let arm = match raw[9] {
            1 => QproofChannelArm::SegWitQproofV1,
            2 => QproofChannelArm::TaprootQproofV1,
            _ => return Err(ZkReject::MalformedKey),
        };
        let chain_genesis_hash: [u8; 32] =
            raw[10..42].try_into().map_err(|_| ZkReject::MalformedKey)?;
        let whir_vk_sha256: [u8; 32] =
            raw[42..74].try_into().map_err(|_| ZkReject::MalformedKey)?;
        if whir_vk_sha256 == [0u8; 32] {
            return Err(ZkReject::MalformedKey);
        }
        let lms_pubkey_a: [u8; LMS_PUBKEY_BYTES] = raw[74..130]
            .try_into()
            .map_err(|_| ZkReject::MalformedKey)?;
        let lms_pubkey_b: [u8; LMS_PUBKEY_BYTES] = raw[130..186]
            .try_into()
            .map_err(|_| ZkReject::MalformedKey)?;
        validate_lms_header(&lms_pubkey_a)?;
        validate_lms_header(&lms_pubkey_b)?;
        let shadow_authority_id: [u8; 32] = raw[186..218]
            .try_into()
            .map_err(|_| ZkReject::MalformedKey)?;
        let policy_id: [u8; 32] = raw[218..250]
            .try_into()
            .map_err(|_| ZkReject::MalformedKey)?;
        Ok(Self {
            capacity,
            arm,
            chain_genesis_hash,
            whir_vk_sha256,
            lms_pubkey_a,
            lms_pubkey_b,
            shadow_authority_id,
            policy_id,
        })
    }
}

/// Registration-time key & layout check invoked by `Registry::register_zk_program`.
pub fn check_whir_channel_batch_key(
    key_bytes: &[u8],
    public_input_layout: u32,
) -> Result<(), ZkReject> {
    if public_input_layout != WHIR_CHANNEL_BATCH_PUBLIC_INPUT_LAYOUT {
        return Err(ZkReject::MalformedKey);
    }
    let _ = WhirChannelBatchVerifyingKeyV1::decode(key_bytes)?;
    Ok(())
}

/// Per-trade authorization & accounting payload bundled inside `WhirChannelBatchProofBlobV1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhirChannelBatchStepProofV1 {
    pub transition_digest: [u8; 32],
    pub next_spk_hash: [u8; 32],
    pub bal_a_after: u64,
    pub bal_b_after: u64,
    pub fee_atoms: u64,
    pub qproof: QproofChannelProofBlobV1,
}

/// Composite batched wire proof payload verified by `ZkWhirChannelBatchSubprocessAdapter`:
/// `4B step_count || [32B td || 32B next_spk || 8B bal_a || 8B bal_b || 8B fee || 4B qlen || qproof]* || 4B whir_len || SHZW01`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhirChannelBatchProofBlobV1 {
    pub steps: Vec<WhirChannelBatchStepProofV1>,
    pub whir_shzw01: Vec<u8>,
}

impl WhirChannelBatchProofBlobV1 {
    pub fn encode(&self) -> Result<Vec<u8>, ZkReject> {
        if self.steps.is_empty() || self.steps.len() > 16 || self.whir_shzw01.is_empty() {
            return Err(ZkReject::MalformedProof);
        }
        let mut out = Vec::with_capacity(8 + self.steps.len() * 3300 + self.whir_shzw01.len());
        out.extend_from_slice(&(self.steps.len() as u32).to_be_bytes());
        for st in &self.steps {
            let qb = st.qproof.encode()?;
            out.extend_from_slice(&st.transition_digest);
            out.extend_from_slice(&st.next_spk_hash);
            out.extend_from_slice(&st.bal_a_after.to_be_bytes());
            out.extend_from_slice(&st.bal_b_after.to_be_bytes());
            out.extend_from_slice(&st.fee_atoms.to_be_bytes());
            out.extend_from_slice(&(qb.len() as u32).to_be_bytes());
            out.extend_from_slice(&qb);
        }
        out.extend_from_slice(&(self.whir_shzw01.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.whir_shzw01);
        if out.len() + 4 > MAX_WHIR_TX_PROOF_BYTES {
            return Err(ZkReject::MalformedProof);
        }
        Ok(out)
    }

    pub fn encode_zk_envelope(&self) -> Result<Vec<u8>, ZkReject> {
        let body = self.encode()?;
        let mut out = Vec::with_capacity(4 + body.len());
        out.extend_from_slice(&(self.steps.len() as u32).to_be_bytes());
        out.extend_from_slice(&body);
        Ok(out)
    }

    pub fn decode(arm: QproofChannelArm, raw: &[u8]) -> Result<Self, ZkReject> {
        if raw.len() < 16 || raw.len() > MAX_WHIR_TX_PROOF_BYTES {
            return Err(ZkReject::MalformedProof);
        }
        let count = u32::from_be_bytes(raw[0..4].try_into().map_err(|_| ZkReject::MalformedProof)?)
            as usize;
        if count == 0 || count > 16 {
            return Err(ZkReject::MalformedProof);
        }
        let mut at = 4usize;
        let mut steps = Vec::with_capacity(count);
        for _ in 0..count {
            if at + 92 > raw.len() {
                return Err(ZkReject::MalformedProof);
            }
            let transition_digest: [u8; 32] = raw[at..at + 32]
                .try_into()
                .map_err(|_| ZkReject::MalformedProof)?;
            let next_spk_hash: [u8; 32] = raw[at + 32..at + 64]
                .try_into()
                .map_err(|_| ZkReject::MalformedProof)?;
            let bal_a_after = u64::from_be_bytes(
                raw[at + 64..at + 72]
                    .try_into()
                    .map_err(|_| ZkReject::MalformedProof)?,
            );
            let bal_b_after = u64::from_be_bytes(
                raw[at + 72..at + 80]
                    .try_into()
                    .map_err(|_| ZkReject::MalformedProof)?,
            );
            let fee_atoms = u64::from_be_bytes(
                raw[at + 80..at + 88]
                    .try_into()
                    .map_err(|_| ZkReject::MalformedProof)?,
            );
            let qlen = u32::from_be_bytes(
                raw[at + 88..at + 92]
                    .try_into()
                    .map_err(|_| ZkReject::MalformedProof)?,
            ) as usize;
            at += 92;
            let qend = at.checked_add(qlen).ok_or(ZkReject::MalformedProof)?;
            if qend > raw.len() {
                return Err(ZkReject::MalformedProof);
            }
            let qproof = QproofChannelProofBlobV1::decode(arm, &raw[at..qend])?;
            at = qend;
            steps.push(WhirChannelBatchStepProofV1 {
                transition_digest,
                next_spk_hash,
                bal_a_after,
                bal_b_after,
                fee_atoms,
                qproof,
            });
        }
        if at + 4 > raw.len() {
            return Err(ZkReject::MalformedProof);
        }
        let wlen = u32::from_be_bytes(
            raw[at..at + 4]
                .try_into()
                .map_err(|_| ZkReject::MalformedProof)?,
        ) as usize;
        at += 4;
        let wend = at.checked_add(wlen).ok_or(ZkReject::MalformedProof)?;
        if wlen == 0 || wend != raw.len() {
            return Err(ZkReject::MalformedProof);
        }
        Ok(Self {
            steps,
            whir_shzw01: raw[at..wend].to_vec(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct WhirBatchVerifierSlotConfig {
    pub binary_path: PathBuf,
    pub vk_path: PathBuf,
    pub expected_vk_sha256: [u8; 32],
}

/// Multi-capacity warm-VK pure-CPU subprocess verifier for `ZkSystem::WhirChannelBatch = 5`.
///
/// Enforces per-trade RFC 8554 LMS + `QPVM-TAP-01` verification + intra-batch OTS uniqueness
/// across ALL `m` included transitions, PLUS one cryptographic Spartan-WHIR batch proof via
/// `tl-whir-channel-batch serve-verifier --capacity <K>`.
pub struct ZkWhirChannelBatchSubprocessAdapter {
    slots: BTreeMap<u32, WhirBatchVerifierSlotConfig>,
    processes: RefCell<BTreeMap<u32, WarmWhirProcess>>,
    last_native_auth_us: Cell<u128>,
    last_whir_verify_us: Cell<u128>,
    last_whir_ipc_us: Cell<u128>,
}

impl std::fmt::Debug for ZkWhirChannelBatchSubprocessAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZkWhirChannelBatchSubprocessAdapter")
            .field("capacities", &self.slots.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Clone for ZkWhirChannelBatchSubprocessAdapter {
    fn clone(&self) -> Self {
        Self {
            slots: self.slots.clone(),
            processes: RefCell::new(BTreeMap::new()),
            last_native_auth_us: Cell::new(0),
            last_whir_verify_us: Cell::new(0),
            last_whir_ipc_us: Cell::new(0),
        }
    }
}

impl Default for ZkWhirChannelBatchSubprocessAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl ZkWhirChannelBatchSubprocessAdapter {
    pub fn new() -> Self {
        Self {
            slots: BTreeMap::new(),
            processes: RefCell::new(BTreeMap::new()),
            last_native_auth_us: Cell::new(0),
            last_whir_verify_us: Cell::new(0),
            last_whir_ipc_us: Cell::new(0),
        }
    }

    pub fn configure_capacity(
        &mut self,
        capacity: u32,
        binary_path: PathBuf,
        vk_path: PathBuf,
        expected_vk_sha256: [u8; 32],
    ) {
        self.processes.borrow_mut().remove(&capacity);
        self.slots.insert(
            capacity,
            WhirBatchVerifierSlotConfig {
                binary_path,
                vk_path,
                expected_vk_sha256,
            },
        );
    }

    pub fn last_timings_us(&self) -> (u128, u128, u128) {
        (
            self.last_native_auth_us.get(),
            self.last_whir_verify_us.get(),
            self.last_whir_ipc_us.get(),
        )
    }

    fn ensure_started(&self, capacity: u32) -> Result<String, ZkReject> {
        let Some(cfg) = self.slots.get(&capacity) else {
            return Err(ZkReject::VerifierUnavailable);
        };
        let pin_hex = hex_lower(&cfg.expected_vk_sha256);
        let mut procs = self.processes.borrow_mut();
        if let Some(p) = procs.get_mut(&capacity) {
            if matches!(p.child.try_wait(), Ok(None)) {
                return Ok(pin_hex);
            }
            procs.remove(&capacity);
        }
        if !cfg.binary_path.is_file() || !cfg.vk_path.is_file() {
            return Err(ZkReject::VerifierUnavailable);
        }
        let mut cmd = Command::new(&cfg.binary_path);
        cmd.arg("serve-verifier")
            .arg("--capacity")
            .arg(capacity.to_string())
            .arg("--vk")
            .arg(&cfg.vk_path)
            .arg("--expected-vk-sha256")
            .arg(&pin_hex)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|_| ZkReject::VerifierUnavailable)?;
        let stdin = child.stdin.take().ok_or(ZkReject::VerifierUnavailable)?;
        let stdout_raw = child.stdout.take().ok_or(ZkReject::VerifierUnavailable)?;
        let mut stdout = BufReader::new(stdout_raw);

        let mut banner = String::new();
        let n = stdout
            .read_line(&mut banner)
            .map_err(|_| ZkReject::VerifierUnavailable)?;
        if n == 0 || !banner.contains("\"ok\":true") || !banner.contains("\"ready\":true") {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ZkReject::VerifierUnavailable);
        }
        let loaded_vk =
            parse_json_str_field(&banner, "vk_sha256").ok_or(ZkReject::VerifierUnavailable)?;
        if !loaded_vk.eq_ignore_ascii_case(&pin_hex) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ZkReject::InvalidProof);
        }
        procs.insert(
            capacity,
            WarmWhirProcess {
                child,
                stdin,
                stdout,
                vk_sha256_hex: pin_hex.clone(),
            },
        );
        Ok(pin_hex)
    }

    fn call_batch_whir_verify(
        &self,
        capacity: u32,
        vk_sha256_hex: &str,
        authoritative_public_bytes: &[u8; 160],
        shzw01_bytes: &[u8],
    ) -> Result<(), ZkReject> {
        let loaded_pin = self.ensure_started(capacity)?;
        if !loaded_pin.eq_ignore_ascii_case(vk_sha256_hex) {
            return Err(ZkReject::InvalidProof);
        }
        let t_ipc = Instant::now();
        let req = format!(
            "{{\"op\":\"verify\",\"capacity\":{},\"expected_vk_sha256\":\"{}\",\"public_bytes_hex\":\"{}\",\"envelope_hex\":\"{}\"}}\n",
            capacity,
            vk_sha256_hex,
            hex_lower(authoritative_public_bytes),
            hex_lower(shzw01_bytes),
        );
        let mut procs = self.processes.borrow_mut();
        let proc_ref = procs
            .get_mut(&capacity)
            .ok_or(ZkReject::VerifierUnavailable)?;
        if proc_ref.stdin.write_all(req.as_bytes()).is_err() || proc_ref.stdin.flush().is_err() {
            procs.remove(&capacity);
            return Err(ZkReject::VerifierUnavailable);
        }
        let mut resp = String::new();
        let read_res = proc_ref.stdout.read_line(&mut resp);
        let ipc_total_us = t_ipc.elapsed().as_micros();
        match read_res {
            Ok(0) | Err(_) => {
                procs.remove(&capacity);
                return Err(ZkReject::VerifierUnavailable);
            }
            Ok(_) => {}
        }
        let verify_us = parse_json_u128_field(&resp, "verify_us").unwrap_or(0);
        self.last_whir_verify_us.set(verify_us);
        self.last_whir_ipc_us
            .set(ipc_total_us.saturating_sub(verify_us));

        let status = parse_json_str_field(&resp, "status").unwrap_or("unknown");
        let exit_code = parse_json_u128_field(&resp, "exit_code").unwrap_or(99);
        if resp.contains("\"ok\":true") && status == "accepted" && exit_code == 0 {
            let resp_vk = parse_json_str_field(&resp, "vk_sha256").unwrap_or("");
            if !resp_vk.eq_ignore_ascii_case(vk_sha256_hex) {
                return Err(ZkReject::InvalidProof);
            }
            Ok(())
        } else if status == "parser_rejected" || exit_code == 2 {
            Err(ZkReject::MalformedProof)
        } else {
            Err(ZkReject::InvalidProof)
        }
    }
}

impl ZkVerifier for ZkWhirChannelBatchSubprocessAdapter {
    fn assurance_kind(&self) -> VerifierAssuranceKind {
        VerifierAssuranceKind::ActualCryptographic
    }

    fn supports_version(&self, system: ZkSystem, verifier_version: u32) -> bool {
        system == ZkSystem::WhirChannelBatch
            && verifier_version == WHIR_CHANNEL_BATCH_VERIFIER_VERSION
    }

    fn verify(
        &self,
        system: ZkSystem,
        key_bytes: &[u8],
        num_steps: u32,
        public_inputs: &[[u8; 32]],
        proof: &[u8],
    ) -> Result<VerifiedStatement, ZkReject> {
        if system != ZkSystem::WhirChannelBatch {
            return Err(ZkReject::UnsupportedSystem);
        }
        if public_inputs.len() != WHIR_CHANNEL_BATCH_PUBLIC_INPUT_LAYOUT as usize {
            return Err(ZkReject::MalformedProof);
        }
        let t_native = Instant::now();
        let vk = WhirChannelBatchVerifyingKeyV1::decode(key_bytes)?;
        if num_steps == 0 || num_steps > vk.capacity {
            return Err(ZkReject::MalformedProof);
        }
        let Some(cfg) = self.slots.get(&vk.capacity) else {
            return Err(ZkReject::VerifierUnavailable);
        };
        if vk.whir_vk_sha256 != cfg.expected_vk_sha256 {
            return Err(ZkReject::InvalidProof);
        }

        let chain_genesis = &public_inputs[1];
        let batch_prior = &public_inputs[2];
        let batch_resulting = &public_inputs[3];
        let batch_transitions = &public_inputs[4];
        let batch_auth = &public_inputs[5];
        if chain_genesis != &vk.chain_genesis_hash {
            return Err(ZkReject::InvalidProof);
        }

        let blob = WhirChannelBatchProofBlobV1::decode(vk.arm, proof)?;
        if blob.steps.len() != num_steps as usize {
            return Err(ZkReject::MalformedProof);
        }

        // Layer 2: Per-trade RFC 8554 LMS + QPVM-TAP-01 authorization + intra-batch OTS uniqueness!
        let mut seen_slots_a = BTreeSet::new();
        let mut seen_slots_b = BTreeSet::new();
        let mut acc = compute_whir_batch_acc_init(batch_prior);
        for st in &blob.steps {
            if vk.arm == QproofChannelArm::TaprootQproofV1 {
                let Some((prev, next)) = &st.qproof.tap_openings else {
                    return Err(ZkReject::MalformedProof);
                };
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
            }
            let slot_a =
                verify_lms_sha256_m32_h5(&vk.lms_pubkey_a, &st.transition_digest, &st.qproof.sig_a)
                    .map_err(|_| ZkReject::InvalidProof)?;
            let slot_b =
                verify_lms_sha256_m32_h5(&vk.lms_pubkey_b, &st.transition_digest, &st.qproof.sig_b)
                    .map_err(|_| ZkReject::InvalidProof)?;
            if !seen_slots_a.insert(slot_a) || !seen_slots_b.insert(slot_b) {
                return Err(ZkReject::InvalidProof);
            }
            acc = compute_whir_batch_step_acc(
                &acc,
                &st.transition_digest,
                &st.next_spk_hash,
                st.bal_a_after,
                st.bal_b_after,
                st.fee_atoms,
                slot_a,
                slot_b,
            );
        }
        if &acc != batch_transitions {
            return Err(ZkReject::InvalidProof);
        }
        let expected_auth = compute_whir_batch_auth_commitment(
            batch_prior,
            batch_resulting,
            &acc,
            num_steps,
            vk.capacity,
        );
        if &expected_auth != batch_auth {
            return Err(ZkReject::InvalidProof);
        }
        self.last_native_auth_us.set(t_native.elapsed().as_micros());

        // Layer 1: Independent cryptographic Spartan-WHIR SPARK batch proof verification!
        let mut pub_160 = [0u8; 160];
        pub_160[0..32].copy_from_slice(chain_genesis);
        pub_160[32..64].copy_from_slice(batch_prior);
        pub_160[64..96].copy_from_slice(batch_resulting);
        pub_160[96..128].copy_from_slice(batch_transitions);
        pub_160[128..160].copy_from_slice(batch_auth);
        let vk_pin_hex = hex_lower(&vk.whir_vk_sha256);
        self.call_batch_whir_verify(vk.capacity, &vk_pin_hex, &pub_160, &blob.whir_shzw01)?;

        Ok(VerifiedStatement {
            public_inputs_hash: public_inputs_hash(public_inputs),
        })
    }
}
