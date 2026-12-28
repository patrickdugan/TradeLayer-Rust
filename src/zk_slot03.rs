//! Native Slot 0x03 (`tl-whir-infer-v1`): WHIR-backed Proof-of-Inference Metered Serving.
//!
//! Combines:
//! - Slot 0x02's compact metered serving escrow & payout rail (`SERVE_ESCROW_CREATE` `0x29` 48 B,
//!   `SERVE_SETTLE` `0x2a` 47 B compact / 75 B full, `~zke:` custody, `TLRG\x06` snapshots,
//!   sequential `escrow_seq_id`, monotonic `nonce`, `spent_request_hashes`, checked payout math,
//!   and consensus `main_hash`), AND
//! - Slot 0x01's Keccak-WHIR (Johnson 128-bit) external subprocess verifier pattern — upgraded to
//!   a distinct versioned policy (`slot_id = 0x03`, `policy_version = "tl-whir-infer-v1"`,
//!   proof magic `TLWI`) that verifies a full Spartan-R1CS forward-pass + tie-broken argmax
//!   inference relation rather than a bare linear form.
//!
//! Security & isolation invariants:
//! - Preserves Slot 0x01 (`0x27`/`0x28`, `TLW1`) and Slot 0x02 (`0x29`/`0x2a` with `slot_id=2`)
//!   completely intact; Slot 0x01 linear-form proofs (`TLW1`) are rejected at multiple layers.
//! - Zero third-party Cargo crates, `#![forbid(unsafe_code)]`, Rust 1.90.0 offline compliant.
//! - Never trusts provider-supplied model weights or tokenizer; loads pinned model & tokenizer
//!   strictly from client/node-controlled paths and binds the statement to network, escrow_id,
//!   nonce, authorized prompt, designated provider, model commitment, tokenizer hash, circuit VK
//!   hash, output commitment, and generated token count.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::hash256::{double_sha256, sha256};
use crate::ledger::AccountId;
use crate::zk_nova::keccak::keccak256;
use crate::zk_slot01::encode_hex;
use crate::zk_slot02::{
    compute_prompt_hash, compute_prompt_leaf, decode_hex_32, encode_slot02_settled_reason,
    parse_json, parse_u32_array, read_bounded_regular_file, validate_safe_rel_path,
    verify_merkle_proof, JsonValue, MerkleProofStep, Slot02Payout, Slot02Reject, Slot02Settlement,
    Slot02VerifyRequest, TempFileGuard, SLOT03_ID,
};
use crate::zk_verify::{VerifiedStatement, ZkNovaAdapter, ZkReject, ZkSystem, ZkVerifier};

/// Distinct versioned inference proof policy identifier for Slot 0x03.
pub const SLOT03_POLICY_VERSION: &str = "tl-whir-infer-v1";
/// Content-addressed sidecar bundle manifest schema for Slot 0x03.
pub const SLOT03_BUNDLE_SCHEMA: &str = "tl-whir-infer-bundle-v1";
/// Required 4-byte proof magic for Slot 0x03 (`TLWI`, strictly distinct from Slot 0x01 `TLW1`).
pub const SLOT03_PROOF_MAGIC: [u8; 4] = *b"TLWI";
/// Pinned quantized model inference semantics identifier.
pub const SLOT03_INFERENCE_SEMANTICS: &str = "rnn-q8-relu-shr6-argmax-lowtie-v1";

pub const SLOT03_VOCAB_SIZE: u32 = 16;
pub const SLOT03_MAX_PROMPT_LEN: usize = 4;
pub const SLOT03_MAX_GEN_LEN: usize = 4;

pub const DEFAULT_SLOT03_VERIFY_TIMEOUT_MS: u64 = 10_000;
pub const MAX_SLOT03_POLICY_BYTES: usize = 64 * 1024;
pub const MAX_SLOT03_MANIFEST_BYTES: usize = 64 * 1024;
pub const MAX_SLOT03_PROOF_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_SLOT03_STDOUT_BYTES: usize = 64 * 1024;

pub const SLOT03_SIDECAR_DIR_ENV: &str = "TL_SLOT03_SIDECAR_DIR";
pub const SLOT03_VERIFIER_BIN_ENV: &str = "TL_WHIR_INFER_BIN";
pub const SLOT03_VERIFIER_SHA256_ENV: &str = "TL_WHIR_INFER_SHA256";
pub const SLOT03_MODEL_PATH_ENV: &str = "TL_WHIR_INFER_MODEL";
pub const SLOT03_TOKENIZER_PATH_ENV: &str = "TL_WHIR_INFER_TOKENIZER";

const SLOT03_OUTPUT_COMMIT_DOMAIN: &[u8] = b"TL_WHIR_INFER_OUTPUT_V1\0";
const SLOT03_REQ_DIGEST_DOMAIN: &[u8] = b"TL-SLOT03-REQ-V1\0";

/// Re-exported SHA-256 helper for Slot 0x03 CLI tools and integration tests.
pub fn slot03_sha256(data: &[u8]) -> [u8; 32] {
    sha256(data)
}

/// Re-exported double-SHA-256 helper (Bitcoin txid) for offline Testnet4 tx preparation.
pub fn slot03_double_sha256(data: &[u8]) -> [u8; 32] {
    double_sha256(data)
}

/// Validates a 4-byte ASCII graphic network identifier (e.g. `"REGT"`, `"TST4"`).
pub fn parse_network_id(s: &str) -> Result<[u8; 4], Slot02Reject> {
    let b = s.as_bytes();
    if b.len() != 4 || !b.iter().all(|c| c.is_ascii_graphic()) {
        return Err(Slot02Reject::MalformedPolicy);
    }
    let mut out = [0u8; 4];
    out.copy_from_slice(b);
    Ok(out)
}

/// Canonical Keccak-256 output commitment matching `tl-whir-infer::model::compute_output_commitment`.
pub fn compute_slot03_output_commitment(output_tokens: &[u32]) -> Result<[u8; 32], Slot02Reject> {
    if output_tokens.is_empty() || output_tokens.len() > SLOT03_MAX_GEN_LEN {
        return Err(Slot02Reject::MalformedManifest);
    }
    for &t in output_tokens {
        if t >= SLOT03_VOCAB_SIZE {
            return Err(Slot02Reject::MalformedManifest);
        }
    }
    let mut buf =
        Vec::with_capacity(SLOT03_OUTPUT_COMMIT_DOMAIN.len() + 4 + output_tokens.len() * 4);
    buf.extend_from_slice(SLOT03_OUTPUT_COMMIT_DOMAIN);
    buf.extend_from_slice(&(output_tokens.len() as u32).to_be_bytes());
    for &t in output_tokens {
        buf.extend_from_slice(&t.to_be_bytes());
    }
    Ok(keccak256(&buf))
}

/// Canonical anti-double-billing request digest recorded in `escrow.spent_request_hashes`.
/// Intentionally omits `nonce` so replaying the exact same `(escrow_id, prompt, max_new_tokens,
/// output_commitment, provider)` under `nonce + 1` is deterministically caught as `RequestAlreadySpent`.
pub fn compute_slot03_request_digest(
    escrow_id: &[u8; 32],
    prompt_tokens: &[u32],
    max_new_tokens: u8,
    output_commitment: &[u8; 32],
    provider_address: &AccountId,
) -> [u8; 32] {
    let mut buf = Vec::with_capacity(
        SLOT03_REQ_DIGEST_DOMAIN.len() + 32 + 4 + prompt_tokens.len() * 4 + 1 + 32 + 96,
    );
    buf.extend_from_slice(SLOT03_REQ_DIGEST_DOMAIN);
    buf.extend_from_slice(escrow_id);
    buf.extend_from_slice(&(prompt_tokens.len() as u32).to_be_bytes());
    for &t in prompt_tokens {
        buf.extend_from_slice(&t.to_be_bytes());
    }
    buf.push(max_new_tokens);
    buf.extend_from_slice(output_commitment);
    buf.extend_from_slice(provider_address.as_str().as_bytes());
    sha256(&buf)
}

/// Canonical Slot 0x03 inference serving policy committed on-chain via
/// `policy_hash = sha256(canonical_policy_json)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot03Policy {
    pub policy_version: String,
    pub slot_id: u8,
    pub network_id: [u8; 4],
    pub model_id: String,
    pub model_commitment: [u8; 32],
    pub tokenizer_id: String,
    pub tokenizer_hash: [u8; 32],
    pub inference_semantics: String,
    pub circuit_vk_hash: [u8; 32],
    pub whir_mode: String,
    pub whir_pow_bits: u32,
    pub whir_starting_rate: u32,
    pub rate_per_token: u64,
    pub max_tokens_per_claim: u64,
    pub authorized_prompt_root: [u8; 32],
    pub provider_address: AccountId,
}

impl Slot03Policy {
    pub fn network_id_str(&self) -> &str {
        core::str::from_utf8(&self.network_id).unwrap_or("????")
    }

    /// Deterministic compact JSON matching `tl-whir-infer::Slot03PolicyJson::to_canonical_json()`.
    pub fn to_canonical_json(&self) -> String {
        let mut out = String::with_capacity(768);
        out.push('{');
        out.push_str("\"policy_version\":\"");
        out.push_str(&self.policy_version);
        out.push_str("\",\"slot_id\":");
        out.push_str(&self.slot_id.to_string());
        out.push_str(",\"network_id\":\"");
        out.push_str(self.network_id_str());
        out.push_str("\",\"model_id\":\"");
        out.push_str(&self.model_id);
        out.push_str("\",\"model_commitment\":\"");
        out.push_str(&encode_hex(&self.model_commitment));
        out.push_str("\",\"tokenizer_id\":\"");
        out.push_str(&self.tokenizer_id);
        out.push_str("\",\"tokenizer_hash\":\"");
        out.push_str(&encode_hex(&self.tokenizer_hash));
        out.push_str("\",\"inference_semantics\":\"");
        out.push_str(&self.inference_semantics);
        out.push_str("\",\"circuit_vk_hash\":\"");
        out.push_str(&encode_hex(&self.circuit_vk_hash));
        out.push_str("\",\"whir_mode\":\"");
        out.push_str(&self.whir_mode);
        out.push_str("\",\"whir_pow_bits\":");
        out.push_str(&self.whir_pow_bits.to_string());
        out.push_str(",\"whir_starting_rate\":");
        out.push_str(&self.whir_starting_rate.to_string());
        out.push_str(",\"rate_per_token\":");
        out.push_str(&self.rate_per_token.to_string());
        out.push_str(",\"max_tokens_per_claim\":");
        out.push_str(&self.max_tokens_per_claim.to_string());
        out.push_str(",\"authorized_prompt_root\":\"");
        out.push_str(&encode_hex(&self.authorized_prompt_root));
        out.push_str("\",\"provider_address\":\"");
        out.push_str(self.provider_address.as_str());
        out.push_str("\"}");
        out
    }

    pub fn policy_hash(&self) -> [u8; 32] {
        sha256(self.to_canonical_json().as_bytes())
    }

    pub fn parse_json(bytes: &[u8]) -> Result<Self, Slot02Reject> {
        let text = core::str::from_utf8(bytes).map_err(|_| Slot02Reject::MalformedPolicy)?;
        let val = parse_json(text).map_err(|_| Slot02Reject::MalformedPolicy)?;
        let obj = val.as_object().ok_or(Slot02Reject::MalformedPolicy)?;

        let policy_version = obj
            .get("policy_version")
            .and_then(JsonValue::as_str)
            .ok_or(Slot02Reject::UnsupportedPolicyVersion)?
            .to_owned();
        if policy_version != SLOT03_POLICY_VERSION {
            return Err(Slot02Reject::UnsupportedPolicyVersion);
        }
        let slot_id_u64 = obj
            .get("slot_id")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot02Reject::MalformedPolicy)?;
        let slot_id = u8::try_from(slot_id_u64).map_err(|_| Slot02Reject::InvalidSlot)?;
        if slot_id != SLOT03_ID {
            return Err(Slot02Reject::InvalidSlot);
        }
        let network_str = obj
            .get("network_id")
            .and_then(JsonValue::as_str)
            .ok_or(Slot02Reject::MalformedPolicy)?;
        let network_id = parse_network_id(network_str)?;

        let get_ident = |k: &str| -> Result<String, Slot02Reject> {
            let s = obj
                .get(k)
                .and_then(JsonValue::as_str)
                .ok_or(Slot02Reject::MalformedPolicy)?;
            if s.is_empty()
                || s.len() > 64
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
            {
                return Err(Slot02Reject::MalformedPolicy);
            }
            Ok(s.to_owned())
        };
        let get_hex32 = |k: &str| -> Result<[u8; 32], Slot02Reject> {
            obj.get(k)
                .and_then(JsonValue::as_str)
                .and_then(decode_hex_32)
                .ok_or(Slot02Reject::MalformedPolicy)
        };

        let model_id = get_ident("model_id")?;
        let model_commitment = get_hex32("model_commitment")?;
        let tokenizer_id = get_ident("tokenizer_id")?;
        let tokenizer_hash = get_hex32("tokenizer_hash")?;
        let inference_semantics = get_ident("inference_semantics")?;
        if inference_semantics != SLOT03_INFERENCE_SEMANTICS {
            return Err(Slot02Reject::UnsupportedPolicyVersion);
        }
        let circuit_vk_hash = get_hex32("circuit_vk_hash")?;
        let whir_mode = get_ident("whir_mode")?;
        if !matches!(whir_mode.as_str(), "Standard" | "ZeroKnowledge") {
            return Err(Slot02Reject::MalformedPolicy);
        }
        let whir_pow_bits = obj
            .get("whir_pow_bits")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(Slot02Reject::MalformedPolicy)?;
        if whir_pow_bits > 28 {
            return Err(Slot02Reject::MalformedPolicy);
        }
        let whir_starting_rate = obj
            .get("whir_starting_rate")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(Slot02Reject::MalformedPolicy)?;
        if whir_starting_rate == 0 || whir_starting_rate > 8 {
            return Err(Slot02Reject::MalformedPolicy);
        }
        let rate_per_token = obj
            .get("rate_per_token")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot02Reject::MalformedPolicy)?;
        let max_tokens_per_claim = obj
            .get("max_tokens_per_claim")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot02Reject::MalformedPolicy)?;
        if rate_per_token == 0
            || max_tokens_per_claim == 0
            || max_tokens_per_claim > SLOT03_MAX_GEN_LEN as u64
        {
            return Err(Slot02Reject::MalformedPolicy);
        }
        let authorized_prompt_root = get_hex32("authorized_prompt_root")?;
        let prov_str = obj
            .get("provider_address")
            .and_then(JsonValue::as_str)
            .ok_or(Slot02Reject::InvalidPayoutAddress)?;
        let provider_address =
            AccountId::try_from(prov_str).map_err(|_| Slot02Reject::InvalidPayoutAddress)?;
        if provider_address.as_str().starts_with('~') {
            return Err(Slot02Reject::InvalidPayoutAddress);
        }

        Ok(Self {
            policy_version,
            slot_id,
            network_id,
            model_id,
            model_commitment,
            tokenizer_id,
            tokenizer_hash,
            inference_semantics,
            circuit_vk_hash,
            whir_mode,
            whir_pow_bits,
            whir_starting_rate,
            rate_per_token,
            max_tokens_per_claim,
            authorized_prompt_root,
            provider_address,
        })
    }
}

/// Content-addressed sidecar bundle manifest (`<SIDECAR_DIR>/<bundle_hash>/manifest.json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot03BundleManifest {
    pub schema: String,
    pub policy_hash: [u8; 32],
    pub network_id: [u8; 4],
    pub escrow_id: [u8; 32],
    pub nonce: u64,
    pub provider_address: AccountId,
    pub prompt_tokens: Vec<u32>,
    pub max_new_tokens: u8,
    pub prompt_merkle_proof: Vec<MerkleProofStep>,
    pub output_tokens: Vec<u32>,
    pub generated_token_count: u8,
    pub output_commitment: [u8; 32],
    pub proof_file: String,
    pub proof_sha256: [u8; 32],
}

impl Slot03BundleManifest {
    pub fn network_id_str(&self) -> &str {
        core::str::from_utf8(&self.network_id).unwrap_or("????")
    }

    pub fn to_canonical_json(&self) -> String {
        let mut out = String::with_capacity(1024);
        out.push('{');
        out.push_str("\"schema\":\"");
        out.push_str(&self.schema);
        out.push_str("\",\"policy_hash\":\"");
        out.push_str(&encode_hex(&self.policy_hash));
        out.push_str("\",\"network_id\":\"");
        out.push_str(self.network_id_str());
        out.push_str("\",\"escrow_id\":\"");
        out.push_str(&encode_hex(&self.escrow_id));
        out.push_str("\",\"nonce\":");
        out.push_str(&self.nonce.to_string());
        out.push_str(",\"provider_address\":\"");
        out.push_str(self.provider_address.as_str());
        out.push_str("\",\"prompt_tokens\":[");
        for (i, t) in self.prompt_tokens.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&t.to_string());
        }
        out.push_str("],\"max_new_tokens\":");
        out.push_str(&self.max_new_tokens.to_string());
        out.push_str(",\"prompt_merkle_proof\":[");
        for (i, step) in self.prompt_merkle_proof.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"sibling\":\"");
            out.push_str(&encode_hex(&step.sibling));
            out.push_str("\",\"is_right\":");
            out.push_str(if step.is_right { "true" } else { "false" });
            out.push('}');
        }
        out.push_str("],\"output_tokens\":[");
        for (i, t) in self.output_tokens.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&t.to_string());
        }
        out.push_str("],\"generated_token_count\":");
        out.push_str(&self.generated_token_count.to_string());
        out.push_str(",\"output_commitment\":\"");
        out.push_str(&encode_hex(&self.output_commitment));
        out.push_str("\",\"proof_file\":\"");
        out.push_str(&self.proof_file);
        out.push_str("\",\"proof_sha256\":\"");
        out.push_str(&encode_hex(&self.proof_sha256));
        out.push_str("\"}");
        out
    }

    pub fn bundle_hash(&self) -> [u8; 32] {
        sha256(self.to_canonical_json().as_bytes())
    }

    pub fn parse_json(bytes: &[u8]) -> Result<Self, Slot02Reject> {
        let text = core::str::from_utf8(bytes).map_err(|_| Slot02Reject::MalformedManifest)?;
        let val = parse_json(text).map_err(|_| Slot02Reject::MalformedManifest)?;
        let obj = val.as_object().ok_or(Slot02Reject::MalformedManifest)?;

        let schema = obj
            .get("schema")
            .and_then(JsonValue::as_str)
            .ok_or(Slot02Reject::MalformedManifest)?
            .to_owned();
        if schema != SLOT03_BUNDLE_SCHEMA {
            return Err(Slot02Reject::MalformedManifest);
        }
        let get_hex32 = |k: &str| -> Result<[u8; 32], Slot02Reject> {
            obj.get(k)
                .and_then(JsonValue::as_str)
                .and_then(decode_hex_32)
                .ok_or(Slot02Reject::MalformedManifest)
        };
        let policy_hash = get_hex32("policy_hash")?;
        let network_str = obj
            .get("network_id")
            .and_then(JsonValue::as_str)
            .ok_or(Slot02Reject::MalformedManifest)?;
        let network_id =
            parse_network_id(network_str).map_err(|_| Slot02Reject::MalformedManifest)?;
        let escrow_id = get_hex32("escrow_id")?;
        let nonce = obj
            .get("nonce")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot02Reject::MalformedManifest)?;
        if nonce == 0 {
            return Err(Slot02Reject::MalformedManifest);
        }
        let prov_str = obj
            .get("provider_address")
            .and_then(JsonValue::as_str)
            .ok_or(Slot02Reject::InvalidPayoutAddress)?;
        let provider_address =
            AccountId::try_from(prov_str).map_err(|_| Slot02Reject::InvalidPayoutAddress)?;
        if provider_address.as_str().starts_with('~') {
            return Err(Slot02Reject::InvalidPayoutAddress);
        }

        let prompt_tokens = parse_u32_array(
            obj.get("prompt_tokens")
                .and_then(JsonValue::as_array)
                .ok_or(Slot02Reject::MalformedManifest)?,
        )?;
        if prompt_tokens.is_empty()
            || prompt_tokens.len() > SLOT03_MAX_PROMPT_LEN
            || prompt_tokens.iter().any(|&t| t >= SLOT03_VOCAB_SIZE)
        {
            return Err(Slot02Reject::MalformedManifest);
        }
        let max_new_u64 = obj
            .get("max_new_tokens")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot02Reject::MalformedManifest)?;
        let max_new_tokens =
            u8::try_from(max_new_u64).map_err(|_| Slot02Reject::MalformedManifest)?;
        if max_new_tokens == 0 || usize::from(max_new_tokens) > SLOT03_MAX_GEN_LEN {
            return Err(Slot02Reject::MalformedManifest);
        }

        let proof_arr = obj
            .get("prompt_merkle_proof")
            .and_then(JsonValue::as_array)
            .ok_or(Slot02Reject::MalformedManifest)?;
        if proof_arr.len() > 32 {
            return Err(Slot02Reject::MalformedManifest);
        }
        let mut prompt_merkle_proof = Vec::with_capacity(proof_arr.len());
        for step_val in proof_arr {
            let so = step_val
                .as_object()
                .ok_or(Slot02Reject::MalformedManifest)?;
            let sibling = so
                .get("sibling")
                .and_then(JsonValue::as_str)
                .and_then(decode_hex_32)
                .ok_or(Slot02Reject::MalformedManifest)?;
            let is_right = so
                .get("is_right")
                .and_then(JsonValue::as_bool)
                .ok_or(Slot02Reject::MalformedManifest)?;
            prompt_merkle_proof.push(MerkleProofStep { sibling, is_right });
        }

        let output_tokens = parse_u32_array(
            obj.get("output_tokens")
                .and_then(JsonValue::as_array)
                .ok_or(Slot02Reject::MalformedManifest)?,
        )?;
        if output_tokens.is_empty()
            || output_tokens.len() > SLOT03_MAX_GEN_LEN
            || output_tokens.iter().any(|&t| t >= SLOT03_VOCAB_SIZE)
        {
            return Err(Slot02Reject::MalformedManifest);
        }
        let gen_cnt_u64 = obj
            .get("generated_token_count")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot02Reject::MalformedManifest)?;
        let generated_token_count =
            u8::try_from(gen_cnt_u64).map_err(|_| Slot02Reject::MalformedManifest)?;
        if generated_token_count == 0
            || usize::from(generated_token_count) != output_tokens.len()
            || generated_token_count > max_new_tokens
        {
            return Err(Slot02Reject::MalformedManifest);
        }

        let output_commitment = get_hex32("output_commitment")?;
        if compute_slot03_output_commitment(&output_tokens)? != output_commitment {
            return Err(Slot02Reject::MalformedManifest);
        }

        let proof_file = obj
            .get("proof_file")
            .and_then(JsonValue::as_str)
            .ok_or(Slot02Reject::MalformedManifest)?
            .to_owned();
        validate_safe_rel_path(&proof_file)?;
        let proof_sha256 = get_hex32("proof_sha256")?;

        Ok(Self {
            schema,
            policy_hash,
            network_id,
            escrow_id,
            nonce,
            provider_address,
            prompt_tokens,
            max_new_tokens,
            prompt_merkle_proof,
            output_tokens,
            generated_token_count,
            output_commitment,
            proof_file,
            proof_sha256,
        })
    }

    pub fn request_digest(&self) -> [u8; 32] {
        compute_slot03_request_digest(
            &self.escrow_id,
            &self.prompt_tokens,
            self.max_new_tokens,
            &self.output_commitment,
            &self.provider_address,
        )
    }
}

/// Configuration for TradeLayer's isolated subprocess Slot 0x03 WHIR inference verifier.
#[derive(Debug, Clone)]
pub struct WhirInferVerifierConfig {
    pub verifier_bin: PathBuf,
    pub expected_verifier_sha256: Option<[u8; 32]>,
    pub trusted_model_path: PathBuf,
    pub trusted_tokenizer_path: PathBuf,
    pub sidecar_dir: PathBuf,
    pub expected_network_id: [u8; 4],
    pub timeout_ms: u64,
}

/// Isolated subprocess verifier for Slot 0x03 (`tl-whir-infer verify`).
/// Enforces network binding, sidecar SHA-256 integrity, Merkle prompt authorization,
/// anti-double-billing, checked payout math, `TLWI` proof framing, and pinned model/tokenizer
/// paths before spawning `tl-whir-infer verify` with `Command::env_clear()`.
#[derive(Debug, Clone)]
pub struct SubprocessWhirInferVerifier {
    config: WhirInferVerifierConfig,
    inner_nova: ZkNovaAdapter,
}

impl SubprocessWhirInferVerifier {
    pub fn new(config: WhirInferVerifierConfig) -> Self {
        Self {
            config,
            inner_nova: ZkNovaAdapter,
        }
    }

    fn build_trusted_statement_json(
        policy: &Slot03Policy,
        manifest: &Slot03BundleManifest,
        req: &Slot02VerifyRequest,
        expected_net: [u8; 4],
    ) -> String {
        let net_str = core::str::from_utf8(&expected_net).unwrap_or("REGT");
        let mut s = String::with_capacity(512);
        s.push('{');
        s.push_str("\"network_id\":\"");
        s.push_str(net_str);
        s.push_str("\",\"escrow_id\":\"");
        s.push_str(&encode_hex(&req.escrow_id));
        s.push_str("\",\"nonce\":");
        s.push_str(&req.nonce.to_string());
        s.push_str(",\"provider_address\":\"");
        s.push_str(policy.provider_address.as_str());
        s.push_str("\",\"model_commitment\":\"");
        s.push_str(&encode_hex(&policy.model_commitment));
        s.push_str("\",\"tokenizer_hash\":\"");
        s.push_str(&encode_hex(&policy.tokenizer_hash));
        s.push_str("\",\"circuit_vk_hash\":\"");
        s.push_str(&encode_hex(&policy.circuit_vk_hash));
        s.push_str("\",\"prompt_tokens\":[");
        for (i, t) in manifest.prompt_tokens.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&t.to_string());
        }
        s.push_str("],\"max_new_tokens\":");
        s.push_str(&manifest.max_new_tokens.to_string());
        s.push_str(",\"output_tokens\":[");
        for (i, t) in manifest.output_tokens.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&t.to_string());
        }
        s.push_str("],\"generated_token_count\":");
        s.push_str(&manifest.generated_token_count.to_string());
        s.push_str(",\"output_commitment\":\"");
        s.push_str(&encode_hex(&manifest.output_commitment));
        s.push_str("\"}");
        s
    }

    fn verify_impl(&self, req: &Slot02VerifyRequest) -> Result<Slot02Settlement, Slot02Reject> {
        let policy_hex = encode_hex(&req.policy_hash);
        let bundle_hex = encode_hex(&req.bundle_hash);

        // 1. Load & hash-verify `<SIDECAR_DIR>/<policy_hash>.policy.json`.
        let policy_path = self
            .config
            .sidecar_dir
            .join(format!("{policy_hex}.policy.json"));
        let policy_bytes = read_bounded_regular_file(&policy_path, MAX_SLOT03_POLICY_BYTES)
            .map_err(|_| Slot02Reject::MissingPolicy)?;
        if sha256(&policy_bytes) != req.policy_hash {
            return Err(Slot02Reject::PolicyHashMismatch);
        }
        let policy = Slot03Policy::parse_json(&policy_bytes)?;
        if policy.network_id != self.config.expected_network_id {
            return Err(Slot02Reject::WrongNetwork);
        }

        // 2. Load & hash-verify `<SIDECAR_DIR>/<bundle_hash>/manifest.json`.
        let bundle_dir = self.config.sidecar_dir.join(&bundle_hex);
        let manifest_path = bundle_dir.join("manifest.json");
        let manifest_bytes = read_bounded_regular_file(&manifest_path, MAX_SLOT03_MANIFEST_BYTES)
            .map_err(|_| Slot02Reject::MissingBundle)?;
        if sha256(&manifest_bytes) != req.bundle_hash {
            return Err(Slot02Reject::BundleHashMismatch);
        }
        let manifest = Slot03BundleManifest::parse_json(&manifest_bytes)?;

        // 3. Enforce strict manifest <-> escrow <-> policy <-> network bindings.
        if manifest.network_id != self.config.expected_network_id {
            return Err(Slot02Reject::WrongNetwork);
        }
        if manifest.policy_hash != req.policy_hash
            || manifest.escrow_id != req.escrow_id
            || manifest.nonce != req.nonce
        {
            return Err(Slot02Reject::MalformedManifest);
        }
        if manifest.provider_address != policy.provider_address {
            return Err(Slot02Reject::InvalidPayoutAddress);
        }
        let verified_tokens = u64::from(manifest.generated_token_count);
        if verified_tokens == 0 {
            return Err(Slot02Reject::ZeroVerifiedTokens);
        }
        if verified_tokens > policy.max_tokens_per_claim {
            return Err(Slot02Reject::TokenLimitExceeded);
        }

        // 4. Verify authorized prompt Merkle proof & anti-double-billing spent_request_hashes.
        let p_hash = compute_prompt_hash(&manifest.prompt_tokens);
        let leaf = compute_prompt_leaf(&p_hash, None);
        if !verify_merkle_proof(
            &leaf,
            &manifest.prompt_merkle_proof,
            &policy.authorized_prompt_root,
        ) {
            return Err(Slot02Reject::UnauthorizedPrompt);
        }
        let req_digest = manifest.request_digest();
        if req.spent_request_hashes.contains(&req_digest) {
            return Err(Slot02Reject::RequestAlreadySpent);
        }

        // 5. Checked payout arithmetic & escrow solvency check before spawning verifier.
        let total_payout = verified_tokens
            .checked_mul(policy.rate_per_token)
            .ok_or(Slot02Reject::PayoutOverflow)?;
        if total_payout == 0 {
            return Err(Slot02Reject::ZeroVerifiedTokens);
        }
        if total_payout > req.escrow_balance {
            return Err(Slot02Reject::InsufficientEscrowBalance);
        }

        // 6. Verify proof blob integrity & distinct `TLWI` magic (rejects Slot 0x01 `TLW1` proofs).
        let proof_path = bundle_dir.join(&manifest.proof_file);
        let proof_bytes = read_bounded_regular_file(&proof_path, MAX_SLOT03_PROOF_BYTES)
            .map_err(|_| Slot02Reject::MissingBundle)?;
        if sha256(&proof_bytes) != manifest.proof_sha256 {
            return Err(Slot02Reject::BundleFileDigestMismatch);
        }
        if proof_bytes.len() < 15 || proof_bytes[..4] != SLOT03_PROOF_MAGIC {
            return Err(Slot02Reject::VerifierRejected);
        }

        // 7. Optional binary SHA-256 pin verification.
        if let Some(expected_bin_sha) = self.config.expected_verifier_sha256 {
            let bin_bytes = read_bounded_regular_file(&self.config.verifier_bin, 64 * 1024 * 1024)
                .map_err(|_| Slot02Reject::VerifierSpawnFailed)?;
            if sha256(&bin_bytes) != expected_bin_sha {
                return Err(Slot02Reject::VerifierBinaryMismatch);
            }
        }

        // 8. Write trusted statement JSON constructed from on-chain state & spawn `tl-whir-infer verify`.
        let stmt_json = Self::build_trusted_statement_json(
            &policy,
            &manifest,
            req,
            self.config.expected_network_id,
        );
        let tmp_stmt = TempFileGuard::create(
            &format!("s03_{}", &bundle_hex[..12]),
            stmt_json.as_bytes(),
            &self.config.sidecar_dir,
        )?;

        let started = Instant::now();
        let mut child = Command::new(&self.config.verifier_bin)
            .env_clear()
            .arg("verify")
            .arg("--model")
            .arg(&self.config.trusted_model_path)
            .arg("--tokenizer")
            .arg(&self.config.trusted_tokenizer_path)
            .arg("--policy")
            .arg(&policy_path)
            .arg("--statement")
            .arg(tmp_stmt.path())
            .arg("--proof")
            .arg(&proof_path)
            .arg("--expected-proof-sha256")
            .arg(encode_hex(&manifest.proof_sha256))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| Slot02Reject::VerifierSpawnFailed)?;

        let timeout = Duration::from_millis(self.config.timeout_ms.max(100));
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if started.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(Slot02Reject::VerifierTimeout);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Slot02Reject::VerifierSpawnFailed);
                }
            }
        };
        let verify_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let mut stdout_buf = Vec::new();
        if let Some(out) = child.stdout.take() {
            let _ = out
                .take((MAX_SLOT03_STDOUT_BYTES + 1) as u64)
                .read_to_end(&mut stdout_buf);
        }
        if stdout_buf.len() > MAX_SLOT03_STDOUT_BYTES {
            return Err(Slot02Reject::VerifierOutputMismatch);
        }
        if !status.success() {
            return Err(Slot02Reject::VerifierRejected);
        }

        // 9. Strictly parse verifier JSON verdict and cross-check every bound field.
        let stdout_str =
            core::str::from_utf8(&stdout_buf).map_err(|_| Slot02Reject::VerifierOutputMismatch)?;
        let parsed =
            parse_json(stdout_str.trim()).map_err(|_| Slot02Reject::VerifierOutputMismatch)?;
        let obj = parsed
            .as_object()
            .ok_or(Slot02Reject::VerifierOutputMismatch)?;
        let valid = obj
            .get("valid")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        if !valid {
            return Err(Slot02Reject::VerifierRejected);
        }
        let ver_policy = obj
            .get("policy_version")
            .and_then(JsonValue::as_str)
            .ok_or(Slot02Reject::VerifierOutputMismatch)?;
        let ver_slot = obj
            .get("slot_id")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot02Reject::VerifierOutputMismatch)?;
        let ver_net = obj
            .get("network_id")
            .and_then(JsonValue::as_str)
            .ok_or(Slot02Reject::VerifierOutputMismatch)?;
        let ver_cnt = obj
            .get("generated_token_count")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot02Reject::VerifierOutputMismatch)?;
        let ver_out_commit = obj
            .get("output_commitment")
            .and_then(JsonValue::as_str)
            .and_then(decode_hex_32)
            .ok_or(Slot02Reject::VerifierOutputMismatch)?;

        if ver_policy != SLOT03_POLICY_VERSION
            || ver_slot != u64::from(SLOT03_ID)
            || ver_net.as_bytes() != self.config.expected_network_id
            || ver_cnt != verified_tokens
            || ver_out_commit != manifest.output_commitment
        {
            return Err(Slot02Reject::VerifierOutputMismatch);
        }

        let settlement = Slot02Settlement {
            verified_reply_tokens: verified_tokens,
            total_payout,
            payouts: vec![Slot02Payout {
                address: policy.provider_address.clone(),
                amount: total_payout,
            }],
            request_digests: vec![req_digest],
            verify_ms,
        };
        let _ = encode_slot02_settled_reason(&settlement)?;
        Ok(settlement)
    }
}

impl ZkVerifier for SubprocessWhirInferVerifier {
    fn verify(
        &self,
        system: ZkSystem,
        key_bytes: &[u8],
        num_steps: u32,
        public_inputs: &[[u8; 32]],
        proof: &[u8],
    ) -> Result<VerifiedStatement, ZkReject> {
        self.inner_nova
            .verify(system, key_bytes, num_steps, public_inputs, proof)
    }

    fn verify_slot03(
        &self,
        request: &Slot02VerifyRequest,
    ) -> Result<Slot02Settlement, Slot02Reject> {
        self.verify_impl(request)
    }
}

/// Deterministic mock Slot 0x03 verifier for unit tests (validates policy hash, network_id,
/// manifest hash, Merkle prompt authorization, anti-double-billing, `TLWI` magic, and checked
/// payout/balance limits without spawning an external binary).
#[derive(Debug, Clone)]
pub struct MockSlot03Verifier {
    pub expected_network_id: [u8; 4],
    pub policies: BTreeMap<[u8; 32], Vec<u8>>,
    pub manifests: BTreeMap<[u8; 32], Vec<u8>>,
    pub proofs: BTreeMap<[u8; 32], Vec<u8>>,
    pub accepted_bundles: BTreeSet<[u8; 32]>,
}

impl MockSlot03Verifier {
    pub fn new(expected_network_id: [u8; 4]) -> Self {
        Self {
            expected_network_id,
            policies: BTreeMap::new(),
            manifests: BTreeMap::new(),
            proofs: BTreeMap::new(),
            accepted_bundles: BTreeSet::new(),
        }
    }

    pub fn insert_policy(&mut self, policy: &Slot03Policy) -> [u8; 32] {
        let bytes = policy.to_canonical_json().into_bytes();
        let hash = sha256(&bytes);
        self.policies.insert(hash, bytes);
        hash
    }
}

impl ZkVerifier for MockSlot03Verifier {
    fn verify(
        &self,
        _system: ZkSystem,
        _key_bytes: &[u8],
        _num_steps: u32,
        _public_inputs: &[[u8; 32]],
        _proof: &[u8],
    ) -> Result<VerifiedStatement, ZkReject> {
        Err(ZkReject::UnsupportedSystem)
    }

    fn verify_slot03(&self, req: &Slot02VerifyRequest) -> Result<Slot02Settlement, Slot02Reject> {
        let policy_bytes = self
            .policies
            .get(&req.policy_hash)
            .ok_or(Slot02Reject::MissingPolicy)?;
        if sha256(policy_bytes) != req.policy_hash {
            return Err(Slot02Reject::PolicyHashMismatch);
        }
        let policy = Slot03Policy::parse_json(policy_bytes)?;
        if policy.network_id != self.expected_network_id {
            return Err(Slot02Reject::WrongNetwork);
        }
        let manifest_bytes = self
            .manifests
            .get(&req.bundle_hash)
            .ok_or(Slot02Reject::MissingBundle)?;
        if sha256(manifest_bytes) != req.bundle_hash {
            return Err(Slot02Reject::BundleHashMismatch);
        }
        let manifest = Slot03BundleManifest::parse_json(manifest_bytes)?;
        if manifest.network_id != self.expected_network_id {
            return Err(Slot02Reject::WrongNetwork);
        }
        if manifest.policy_hash != req.policy_hash
            || manifest.escrow_id != req.escrow_id
            || manifest.nonce != req.nonce
        {
            return Err(Slot02Reject::MalformedManifest);
        }
        if manifest.provider_address != policy.provider_address {
            return Err(Slot02Reject::InvalidPayoutAddress);
        }
        let leaf = compute_prompt_leaf(&compute_prompt_hash(&manifest.prompt_tokens), None);
        if !verify_merkle_proof(
            &leaf,
            &manifest.prompt_merkle_proof,
            &policy.authorized_prompt_root,
        ) {
            return Err(Slot02Reject::UnauthorizedPrompt);
        }
        let req_digest = manifest.request_digest();
        if req.spent_request_hashes.contains(&req_digest) {
            return Err(Slot02Reject::RequestAlreadySpent);
        }
        let verified_tokens = u64::from(manifest.generated_token_count);
        if verified_tokens > policy.max_tokens_per_claim {
            return Err(Slot02Reject::TokenLimitExceeded);
        }
        let total_payout = verified_tokens
            .checked_mul(policy.rate_per_token)
            .ok_or(Slot02Reject::PayoutOverflow)?;
        if total_payout > req.escrow_balance {
            return Err(Slot02Reject::InsufficientEscrowBalance);
        }
        let proof_bytes = self
            .proofs
            .get(&manifest.proof_sha256)
            .ok_or(Slot02Reject::MissingBundle)?;
        if sha256(proof_bytes) != manifest.proof_sha256 {
            return Err(Slot02Reject::BundleFileDigestMismatch);
        }
        if proof_bytes.len() < 15 || proof_bytes[..4] != SLOT03_PROOF_MAGIC {
            return Err(Slot02Reject::VerifierRejected);
        }
        if !self.accepted_bundles.contains(&req.bundle_hash) {
            return Err(Slot02Reject::VerifierRejected);
        }
        let settlement = Slot02Settlement {
            verified_reply_tokens: verified_tokens,
            total_payout,
            payouts: vec![Slot02Payout {
                address: policy.provider_address.clone(),
                amount: total_payout,
            }],
            request_digests: vec![req_digest],
            verify_ms: 1,
        };
        let _ = encode_slot02_settled_reason(&settlement)?;
        Ok(settlement)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zk_slot02::build_merkle_tree;

    #[test]
    fn slot03_policy_and_manifest_canonical_roundtrip() {
        let prompt = vec![0u32, 2, 3, 4];
        let leaf = compute_prompt_leaf(&compute_prompt_hash(&prompt), None);
        let (root, proofs) = build_merkle_tree(&[leaf]).expect("tree");
        let policy = Slot03Policy {
            policy_version: SLOT03_POLICY_VERSION.to_owned(),
            slot_id: SLOT03_ID,
            network_id: *b"TST4",
            model_id: "tl-micro-q8-v1".to_owned(),
            model_commitment: [0x11; 32],
            tokenizer_id: "tl-micro-tok-v1".to_owned(),
            tokenizer_hash: [0x22; 32],
            inference_semantics: SLOT03_INFERENCE_SEMANTICS.to_owned(),
            circuit_vk_hash: [0x33; 32],
            whir_mode: "Standard".to_owned(),
            whir_pow_bits: 20,
            whir_starting_rate: 4,
            rate_per_token: 100,
            max_tokens_per_claim: 4,
            authorized_prompt_root: root,
            provider_address: AccountId::try_from("tb1qprovider00000000000000000000000000001")
                .unwrap(),
        };
        let encoded = policy.to_canonical_json();
        let parsed = Slot03Policy::parse_json(encoded.as_bytes()).expect("parse policy");
        assert_eq!(parsed, policy);
        assert_eq!(parsed.policy_hash(), policy.policy_hash());

        let out_tokens = vec![5u32, 6, 7, 15];
        let out_commit = compute_slot03_output_commitment(&out_tokens).unwrap();
        let manifest = Slot03BundleManifest {
            schema: SLOT03_BUNDLE_SCHEMA.to_owned(),
            policy_hash: policy.policy_hash(),
            network_id: *b"TST4",
            escrow_id: [0x44; 32],
            nonce: 1,
            provider_address: policy.provider_address.clone(),
            prompt_tokens: prompt,
            max_new_tokens: 4,
            prompt_merkle_proof: proofs[0].clone(),
            output_tokens: out_tokens,
            generated_token_count: 4,
            output_commitment: out_commit,
            proof_file: "inference.proof".to_owned(),
            proof_sha256: [0x55; 32],
        };
        let m_enc = manifest.to_canonical_json();
        let m_parsed = Slot03BundleManifest::parse_json(m_enc.as_bytes()).expect("parse manifest");
        assert_eq!(m_parsed, manifest);
    }

    #[test]
    fn slot03_policy_rejects_old_linear_form_version_and_wrong_slot() {
        let bad_ver = r#"{"policy_version":"tl-slot01-v1","slot_id":3}"#;
        assert_eq!(
            Slot03Policy::parse_json(bad_ver.as_bytes()),
            Err(Slot02Reject::UnsupportedPolicyVersion)
        );
        let bad_slot = r#"{"policy_version":"tl-whir-infer-v1","slot_id":1}"#;
        assert_eq!(
            Slot03Policy::parse_json(bad_slot.as_bytes()),
            Err(Slot02Reject::InvalidSlot)
        );
    }
}
