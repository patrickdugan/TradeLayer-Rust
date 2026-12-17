//! Native Slot 0x01 Hardened Keccak-WHIR settlement support (`ZK_VAULT_CREATE` & `ZK_SETTLE`).
//!
//! Protocol invariants:
//! - Transaction type `39` (`0x27`): `ZK_VAULT_CREATE` — 48-byte `"tl"` binary frame (`<= 80 B`).
//! - Transaction type `40` (`0x28`): `ZK_SETTLE` — 79-byte compact `"tl"` binary frame (`<= 80 B`)
//!   carrying a collision-free sequential `vault_seq_id: u32` (nonzero, assigned monotonically by
//!   `Registry`), or 107-byte full-`vault_id` frame carrying the full 32-byte `vault_id`.
//! - Reorg safety: regardless of whether `ZK_SETTLE` references a vault by `seq_id` or full 32-byte
//!   `vault_id`, consensus ALWAYS binds the resolved vault's FULL 32-byte deterministic `vault_id`
//!   (`keccak256(txid || vout_u32_be || sender_bytes || property_id_u32_be)`) into
//!   `Slot01VerifyRequest` / `Slot01PublicInputs` before invoking `tl-whir-slot01 verify`.
//! - Hardened policy-pinned sidecar resolution in `<SIDECAR_DIR>`:
//!   - `<proof_hash_hex>.proof` (`keccak256(bytes) == proof_hash`)
//!   - `<proof_hash_hex>.manifest.json` (`payouts`, `claimed_eval`, `payout_commitment` verified)
//!   - `<vk_hash_hex>.policy.json` (contains `linear_form_hash` & pinned commitment root/predicate)
//!   - `<linear_form_hash_hex>.lf.json` (fixed `LinearForm` verified strictly by `tl-whir-slot01`)
//! - Zero WASM runtime, zero unsafe code, zero external Cargo dependencies.
//! - Subprocess verifier invokes `tl-whir-slot01 verify` with `Command::env_clear()` and strict timeout.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::consensus_source::MAX_SOURCE_REASON_BYTES;
use crate::ledger::{AccountId, LedgerError, PropertyId, TxId};
use crate::zk_nova::keccak::{keccak256, Keccak256};
use crate::zk_verify::{
    VerifiedStatement, ZkNovaAdapter, ZkReject, ZkSystem, ZkVerifier, ZkWireError,
};

/// Transaction type ID for `ZK_VAULT_CREATE` (binary frame `"tl" || 0x27 || ...`).
pub const ZK_VAULT_CREATE_TX_TYPE: u8 = 39;
/// Transaction type ID for `ZK_SETTLE` (binary frame `"tl" || 0x28 || ...`).
pub const ZK_SETTLE_TX_TYPE: u8 = 40;

/// Wire selector byte for `ZK_VAULT_CREATE` following the `"tl"` marker.
pub const ZK_VAULT_CREATE_FRAME_BYTE: u8 = 0x27;
/// Wire selector byte for `ZK_SETTLE` following the `"tl"` marker.
pub const ZK_SETTLE_FRAME_BYTE: u8 = 0x28;

/// Protocol version and native verification slot identifier for Keccak-WHIR (Johnson, 128-bit).
pub const SLOT01_VERSION: u8 = 0x01;
pub const SLOT01_ID: u8 = 0x01;

/// Exact byte length of a `ZK_VAULT_CREATE` OP_RETURN frame (`<= 80` bytes).
/// `"tl"(2) || 0x27(1) || property_id(4) || amount(8) || slot_id(1) || vk_hash(32) = 48 B`.
pub const ZK_VAULT_CREATE_FRAME_LEN: usize = 48;

/// Exact byte length of a compact `ZK_SETTLE` OP_RETURN frame (`<= 80` bytes).
/// `"tl"(2) || 0x28(1) || vault_seq_id(4) || nonce(8) || proof_hash(32) || payout_commitment(32) = 79 B`.
pub const ZK_SETTLE_COMPACT_FRAME_LEN: usize = 79;

/// Exact byte length of a full-ID `ZK_SETTLE` binary frame.
/// `"tl"(2) || 0x28(1) || vault_id(32) || nonce(8) || proof_hash(32) || payout_commitment(32) = 107 B`.
pub const ZK_SETTLE_FULL_FRAME_LEN: usize = 107;

/// Reserved synthetic ledger account prefix holding escrowed Slot 0x01 vault balances:
/// `~zkv:<64-lowercase-hex-vault-id>` (69 bytes `<= MAX_ACCOUNT_BYTES` 90).
pub const ZK_VAULT_ACCOUNT_PREFIX: &str = "~zkv:";

/// Maximum live Slot 0x01 vaults retained in a single Registry snapshot.
pub const MAX_SLOT01_VAULTS: usize = 65_536;
/// Maximum dynamic payees in a single `ZK_SETTLE` batch.
pub const MAX_SLOT01_PAYOUTS: usize = 1024;
/// Upper bound on sidecar `.proof` file size (512 KiB).
pub const MAX_SLOT01_PROOF_BYTES: usize = 512 * 1024;
/// Upper bound on sidecar `.manifest.json` file size (512 KiB).
pub const MAX_SLOT01_MANIFEST_BYTES: usize = 512 * 1024;
/// Upper bound on sidecar `.policy.json` file size (256 KiB).
pub const MAX_SLOT01_POLICY_BYTES: usize = 256 * 1024;
/// Upper bound on sidecar `.lf.json` fixed linear-form file size (2 MiB).
pub const MAX_SLOT01_LINEAR_FORM_BYTES: usize = 2 * 1024 * 1024;
/// Maximum subprocess stdout/stderr capture size (64 KiB).
const MAX_VERIFIER_OUTPUT_BYTES: u64 = 64 * 1024;
/// Maximum JSON nesting depth accepted from manifests, policies, and verifier output.
const MAX_JSON_DEPTH: usize = 24;

/// Default subprocess timeout for `tl-whir-slot01 verify` (2000 ms).
pub const DEFAULT_SLOT01_VERIFY_TIMEOUT_MS: u64 = 2_000;

/// Environment variable overriding the `tl-whir-slot01` binary path.
pub const SLOT01_BIN_ENV: &str = "TL_WHIR_SLOT01_BIN";
/// Environment variable overriding the content-addressed sidecar directory.
pub const SLOT01_SIDECAR_DIR_ENV: &str = "TL_SLOT01_SIDECAR_DIR";

/// Domain separator for canonical Slot 0x01 payout commitments (must match `tl-whir-slot01`).
pub const PAYOUT_COMMIT_DOMAIN: &[u8] = b"TL-SLOT01-PAYOUTS-V1\0";

/// Receipt reason prefixes for Slot 0x01 node-path execution and deterministic replay.
pub const ZK_SLOT01_VAULT_CREATED_PREFIX: &str = "zk:slot01:vault_created:";
pub const ZK_SLOT01_SETTLED_PREFIX: &str = "zk:slot01:settled:";
pub const ZK_SLOT01_REJECTED_PREFIX: &str = "zk:slot01:rejected:";

// ---------------------------------------------------------------------------
// Hex Encoding / Decoding Helpers
// ---------------------------------------------------------------------------

pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

pub fn decode_hex_bytes(text: &str) -> Option<Vec<u8>> {
    let trimmed = text.trim();
    let stripped = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    let raw = stripped.as_bytes();
    if raw.len() % 2 != 0 {
        return None;
    }
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    raw.chunks_exact(2)
        .map(|pair| Some((nibble(pair[0])? << 4) | nibble(pair[1])?))
        .collect()
}

pub fn decode_hex_fixed<const N: usize>(text: &str) -> Option<[u8; N]> {
    let bytes = decode_hex_bytes(text)?;
    if bytes.len() != N {
        return None;
    }
    let mut out = [0u8; N];
    out.copy_from_slice(&bytes);
    Some(out)
}

// ---------------------------------------------------------------------------
// Wire Frames (0x27 ZK_VAULT_CREATE & 0x28 ZK_SETTLE)
// ---------------------------------------------------------------------------

/// Decoded `ZK_VAULT_CREATE` payload (type 39, `"tl" || 0x27`, 48 bytes total).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZkVaultCreatePayload {
    pub property_id: u32,
    pub amount: u64,
    pub slot_id: u8,
    pub vk_hash: [u8; 32],
}

impl ZkVaultCreatePayload {
    /// Encodes `"tl" 0x27 | property_id u32 BE | amount u64 BE | slot_id u8 | vk_hash 32 B`
    /// (48 bytes total, fits strictly inside Bitcoin's 80-byte OP_RETURN limit).
    pub fn encode_frame(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(ZK_VAULT_CREATE_FRAME_LEN);
        out.extend_from_slice(b"tl");
        out.push(ZK_VAULT_CREATE_FRAME_BYTE);
        out.extend_from_slice(&self.property_id.to_be_bytes());
        out.extend_from_slice(&self.amount.to_be_bytes());
        out.push(self.slot_id);
        out.extend_from_slice(&self.vk_hash);
        out
    }

    pub fn decode_frame(raw: &[u8]) -> Result<Self, ZkWireError> {
        if raw.len() < 3 || &raw[..2] != b"tl" || raw[2] != ZK_VAULT_CREATE_FRAME_BYTE {
            return Err(ZkWireError::NotZkFrame);
        }
        if raw.len() < ZK_VAULT_CREATE_FRAME_LEN {
            return Err(ZkWireError::Truncated);
        }
        if raw.len() > ZK_VAULT_CREATE_FRAME_LEN {
            return Err(ZkWireError::TrailingBytes);
        }
        let property_id = u32::from_be_bytes(raw[3..7].try_into().expect("4 bytes"));
        let amount = u64::from_be_bytes(raw[7..15].try_into().expect("8 bytes"));
        let slot_id = raw[15];
        let vk_hash: [u8; 32] = raw[16..48].try_into().expect("32 bytes");
        Ok(Self {
            property_id,
            amount,
            slot_id,
            vk_hash,
        })
    }
}

/// Reference to a vault inside a `ZK_SETTLE` frame: either a collision-free sequential
/// `vault_seq_id: u32` (keeping the OP_RETURN frame at 79 bytes `<= 80 B`) or the full
/// 32-byte deterministic `vault_id` (107 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VaultIdRef {
    /// Nonzero monotonically assigned consensus vault sequence ID (`1..=u32::MAX`).
    SeqId(u32),
    /// Full 32-byte deterministic `vault_id`.
    Full([u8; 32]),
}

/// Decoded `ZK_SETTLE` payload (type 40, `"tl" || 0x28`, 79 bytes compact or 107 bytes full).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZkSettlePayload {
    pub vault_id: VaultIdRef,
    pub nonce: u64,
    pub proof_hash: [u8; 32],
    pub payout_commitment: [u8; 32],
}

impl ZkSettlePayload {
    /// Encodes `"tl" 0x28 | vault_ref (4 B seq_id BE or 32 B vault_id) | nonce u64 BE | proof_hash 32 B | payout_commitment 32 B`.
    /// Compact `SeqId` mode produces 79 bytes (`<= 80 B` standard Bitcoin Core OP_RETURN policy).
    pub fn encode_frame(&self) -> Vec<u8> {
        let cap = match self.vault_id {
            VaultIdRef::SeqId(_) => ZK_SETTLE_COMPACT_FRAME_LEN,
            VaultIdRef::Full(_) => ZK_SETTLE_FULL_FRAME_LEN,
        };
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(b"tl");
        out.push(ZK_SETTLE_FRAME_BYTE);
        match &self.vault_id {
            VaultIdRef::SeqId(seq_id) => out.extend_from_slice(&seq_id.to_be_bytes()),
            VaultIdRef::Full(full) => out.extend_from_slice(full),
        }
        out.extend_from_slice(&self.nonce.to_be_bytes());
        out.extend_from_slice(&self.proof_hash);
        out.extend_from_slice(&self.payout_commitment);
        out
    }

    pub fn decode_frame(raw: &[u8]) -> Result<Self, ZkWireError> {
        if raw.len() < 3 || &raw[..2] != b"tl" || raw[2] != ZK_SETTLE_FRAME_BYTE {
            return Err(ZkWireError::NotZkFrame);
        }
        let (vault_id, offset) = match raw.len() {
            ZK_SETTLE_COMPACT_FRAME_LEN => {
                let seq_id = u32::from_be_bytes(raw[3..7].try_into().expect("4 bytes"));
                if seq_id == 0 {
                    return Err(ZkWireError::InvalidVaultSeqId);
                }
                (VaultIdRef::SeqId(seq_id), 7usize)
            }
            ZK_SETTLE_FULL_FRAME_LEN => (
                VaultIdRef::Full(raw[3..35].try_into().expect("32 bytes")),
                35usize,
            ),
            len if len < ZK_SETTLE_COMPACT_FRAME_LEN => return Err(ZkWireError::Truncated),
            _ => return Err(ZkWireError::TrailingBytes),
        };
        let nonce = u64::from_be_bytes(raw[offset..offset + 8].try_into().expect("8 bytes"));
        let proof_hash: [u8; 32] = raw[offset + 8..offset + 40].try_into().expect("32 bytes");
        let payout_commitment: [u8; 32] =
            raw[offset + 40..offset + 72].try_into().expect("32 bytes");
        Ok(Self {
            vault_id,
            nonce,
            proof_hash,
            payout_commitment,
        })
    }
}

// ---------------------------------------------------------------------------
// Consensus Vault State, Deterministic IDs, and Payout Commitment
// ---------------------------------------------------------------------------

/// Persistent consensus record for one Slot 0x01 Keccak-WHIR vault.
/// Stored in `Registry` and committed into `TLRG\x05` snapshots and `DurableEconomicChain` heads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZkSlot01Vault {
    pub seq_id: u32,
    pub vault_id: [u8; 32],
    pub creator: AccountId,
    pub property_id: PropertyId,
    pub balance: u64,
    pub nonce: u64,
    pub slot_id: u8,
    pub vk_hash: [u8; 32],
    pub created_height: u64,
    pub last_settle_height: Option<u64>,
}

/// Computes deterministic `vault_id = keccak256(txid || vout_u32_be || sender_bytes || property_id_u32_be)`.
pub fn compute_vault_id(
    txid: TxId,
    vout: u32,
    sender: &AccountId,
    property_id: PropertyId,
) -> [u8; 32] {
    let mut hasher = Keccak256::new();
    hasher.update(&txid.as_bytes());
    hasher.update(&vout.to_be_bytes());
    hasher.update(sender.as_str().as_bytes());
    hasher.update(&property_id.get().to_be_bytes());
    hasher.finalize()
}

/// Derives the synthetic ledger escrow account `~zkv:<64-hex-vault-id>` (69 bytes).
pub fn vault_escrow_account(vault_id: &[u8; 32]) -> Result<AccountId, LedgerError> {
    let mut name = String::with_capacity(ZK_VAULT_ACCOUNT_PREFIX.len() + 64);
    name.push_str(ZK_VAULT_ACCOUNT_PREFIX);
    name.push_str(&encode_hex(vault_id));
    AccountId::try_from(name.as_str())
}

/// One validated dynamic recipient payout entry in a Slot 0x01 settlement batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot01Payout {
    pub address: AccountId,
    pub property_id: PropertyId,
    pub amount: u64,
}

/// Sorts payouts into canonical lexicographical order `(address.as_bytes(), property_id, amount)`.
pub fn canonical_sort_payouts(payouts: &mut [Slot01Payout]) {
    payouts.sort_by(|a, b| {
        a.address
            .as_str()
            .as_bytes()
            .cmp(b.address.as_str().as_bytes())
            .then_with(|| a.property_id.get().cmp(&b.property_id.get()))
            .then_with(|| a.amount.cmp(&b.amount))
    });
}

/// Computes canonical `payout_commitment` matching `tl-whir-slot01` byte-for-byte:
/// `keccak256("TL-SLOT01-PAYOUTS-V1\0" || count(u32 BE) || sorted entries)`
/// where each entry is `(addr_len u32 BE) || addr_bytes || property_id(u32 BE) || amount(u64 BE)`.
pub fn compute_payout_commitment(payouts: &[Slot01Payout]) -> Result<[u8; 32], Slot01Reject> {
    if payouts.is_empty() {
        return Err(Slot01Reject::EmptyPayouts);
    }
    if payouts.len() > MAX_SLOT01_PAYOUTS {
        return Err(Slot01Reject::TooManyPayouts);
    }
    let mut sorted: Vec<&Slot01Payout> = payouts.iter().collect();
    for p in &sorted {
        if p.address.as_str().starts_with('~') {
            return Err(Slot01Reject::InvalidPayoutAccount);
        }
        if p.amount == 0 {
            return Err(Slot01Reject::ZeroPayoutAmount);
        }
    }
    sorted.sort_by(|a, b| {
        a.address
            .as_str()
            .as_bytes()
            .cmp(b.address.as_str().as_bytes())
            .then_with(|| a.property_id.get().cmp(&b.property_id.get()))
            .then_with(|| a.amount.cmp(&b.amount))
    });
    let mut hasher = Keccak256::new();
    hasher.update(PAYOUT_COMMIT_DOMAIN);
    hasher.update(&(sorted.len() as u32).to_be_bytes());
    for p in sorted {
        let addr_bytes = p.address.as_str().as_bytes();
        hasher.update(&(addr_bytes.len() as u32).to_be_bytes());
        hasher.update(addr_bytes);
        hasher.update(&p.property_id.get().to_be_bytes());
        hasher.update(&p.amount.to_be_bytes());
    }
    Ok(hasher.finalize())
}

/// Sums payout amounts with checked arithmetic and enforces `sum <= vault_balance`,
/// all amounts `> 0`, non-reserved recipient accounts, and `property_id == expected_property`.
pub fn checked_payout_total(
    payouts: &[Slot01Payout],
    expected_property: PropertyId,
    vault_balance: u64,
) -> Result<u64, Slot01Reject> {
    if payouts.is_empty() {
        return Err(Slot01Reject::EmptyPayouts);
    }
    if payouts.len() > MAX_SLOT01_PAYOUTS {
        return Err(Slot01Reject::TooManyPayouts);
    }
    let mut total = 0u64;
    for p in payouts {
        if p.address.as_str().starts_with('~') {
            return Err(Slot01Reject::InvalidPayoutAccount);
        }
        if p.property_id != expected_property {
            return Err(Slot01Reject::PropertyMismatch);
        }
        if p.amount == 0 {
            return Err(Slot01Reject::ZeroPayoutAmount);
        }
        total = total
            .checked_add(p.amount)
            .ok_or(Slot01Reject::PayoutOverflow)?;
    }
    if total > vault_balance {
        return Err(Slot01Reject::InsufficientVaultBalance);
    }
    Ok(total)
}

// ---------------------------------------------------------------------------
// Verifier Boundary, Rejection Codes & Deterministic Replay Encoding
// ---------------------------------------------------------------------------

/// Consensus-authoritative inputs supplied to a Slot 0x01 verifier on `ZK_SETTLE`.
/// `vault_id` is ALWAYS the resolved vault's FULL 32-byte deterministic ID (even for compact
/// `SeqId` settlements), preventing cross-fork replay after reorgs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot01VerifyRequest {
    pub vault_id: [u8; 32],
    pub property_id: PropertyId,
    pub vault_balance: u64,
    pub nonce: u64,
    pub vk_hash: [u8; 32],
    pub proof_hash: [u8; 32],
    pub payout_commitment: [u8; 32],
}

/// Typed, panic-free rejection reasons for Slot 0x01 settlement verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot01Reject {
    VerifierUnavailable,
    MissingProofBlob,
    MissingManifest,
    MissingPolicy,
    MissingLinearForm,
    ProofTooLarge,
    ManifestTooLarge,
    PolicyTooLarge,
    LinearFormTooLarge,
    ProofHashMismatch,
    MalformedManifest,
    MalformedPolicy,
    EmptyPayouts,
    TooManyPayouts,
    InvalidPayoutAccount,
    ZeroPayoutAmount,
    PropertyMismatch,
    PayoutOverflow,
    InsufficientVaultBalance,
    PayoutCommitmentMismatch,
    ManifestFieldMismatch,
    VerifierSpawnFailed,
    VerifierTimeout,
    InvalidProof,
    ReceiptTooLong,
}

impl Slot01Reject {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::VerifierUnavailable => "verifier_unavailable",
            Self::MissingProofBlob => "missing_proof_blob",
            Self::MissingManifest => "missing_manifest",
            Self::MissingPolicy => "missing_policy",
            Self::MissingLinearForm => "missing_linear_form",
            Self::ProofTooLarge => "proof_too_large",
            Self::ManifestTooLarge => "manifest_too_large",
            Self::PolicyTooLarge => "policy_too_large",
            Self::LinearFormTooLarge => "linear_form_too_large",
            Self::ProofHashMismatch => "proof_hash_mismatch",
            Self::MalformedManifest => "malformed_manifest",
            Self::MalformedPolicy => "malformed_policy",
            Self::EmptyPayouts => "empty_payouts",
            Self::TooManyPayouts => "too_many_payouts",
            Self::InvalidPayoutAccount => "invalid_payout_account",
            Self::ZeroPayoutAmount => "zero_payout_amount",
            Self::PropertyMismatch => "property_mismatch",
            Self::PayoutOverflow => "payout_overflow",
            Self::InsufficientVaultBalance => "insufficient_vault_balance",
            Self::PayoutCommitmentMismatch => "payout_commitment_mismatch",
            Self::ManifestFieldMismatch => "manifest_field_mismatch",
            Self::VerifierSpawnFailed => "verifier_spawn_failed",
            Self::VerifierTimeout => "verifier_timeout",
            Self::InvalidProof => "invalid_proof",
            Self::ReceiptTooLong => "receipt_too_long",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "verifier_unavailable" => Some(Self::VerifierUnavailable),
            "missing_proof_blob" => Some(Self::MissingProofBlob),
            "missing_manifest" => Some(Self::MissingManifest),
            "missing_policy" => Some(Self::MissingPolicy),
            "missing_linear_form" => Some(Self::MissingLinearForm),
            "proof_too_large" => Some(Self::ProofTooLarge),
            "manifest_too_large" => Some(Self::ManifestTooLarge),
            "policy_too_large" => Some(Self::PolicyTooLarge),
            "linear_form_too_large" => Some(Self::LinearFormTooLarge),
            "proof_hash_mismatch" => Some(Self::ProofHashMismatch),
            "malformed_manifest" => Some(Self::MalformedManifest),
            "malformed_policy" => Some(Self::MalformedPolicy),
            "empty_payouts" => Some(Self::EmptyPayouts),
            "too_many_payouts" => Some(Self::TooManyPayouts),
            "invalid_payout_account" => Some(Self::InvalidPayoutAccount),
            "zero_payout_amount" => Some(Self::ZeroPayoutAmount),
            "property_mismatch" => Some(Self::PropertyMismatch),
            "payout_overflow" => Some(Self::PayoutOverflow),
            "insufficient_vault_balance" => Some(Self::InsufficientVaultBalance),
            "payout_commitment_mismatch" => Some(Self::PayoutCommitmentMismatch),
            "manifest_field_mismatch" => Some(Self::ManifestFieldMismatch),
            "verifier_spawn_failed" => Some(Self::VerifierSpawnFailed),
            "verifier_timeout" => Some(Self::VerifierTimeout),
            "invalid_proof" => Some(Self::InvalidProof),
            "receipt_too_long" => Some(Self::ReceiptTooLong),
            _ => None,
        }
    }
}

pub fn slot01_reason_rejected(reason: Slot01Reject) -> String {
    format!("{ZK_SLOT01_REJECTED_PREFIX}{}", reason.tag())
}

pub fn slot01_reason_vault_created(vault_id: &[u8; 32]) -> String {
    format!("{ZK_SLOT01_VAULT_CREATED_PREFIX}{}", encode_hex(vault_id))
}

/// Encodes canonical sorted payouts into a bounded ASCII receipt reason so `EconomicChain`
/// rollbacks and checkpoint rebuilds can deterministically replay `ZK_SETTLE` without invoking
/// external binaries or reading sidecar files, while re-checking `payout_commitment` on replay.
///
/// Format: `"zk:slot01:settled:<len>:<addr>=<amount>;..."`
pub fn encode_settled_reason(payouts: &[Slot01Payout]) -> Result<String, Slot01Reject> {
    if payouts.is_empty() {
        return Err(Slot01Reject::EmptyPayouts);
    }
    let mut sorted = payouts.to_vec();
    canonical_sort_payouts(&mut sorted);
    let mut out = String::from(ZK_SLOT01_SETTLED_PREFIX);
    for (idx, entry) in sorted.iter().enumerate() {
        if idx > 0 {
            out.push(';');
        }
        let addr = entry.address.as_str();
        out.push_str(&format!("{}:{}={}", addr.len(), addr, entry.amount));
        if out.len() > MAX_SOURCE_REASON_BYTES {
            return Err(Slot01Reject::ReceiptTooLong);
        }
    }
    Ok(out)
}

/// Decodes a canonical `zk:slot01:settled:...` receipt reason back into `Slot01Payout` entries.
pub fn decode_settled_reason(reason: &str, property_id: PropertyId) -> Option<Vec<Slot01Payout>> {
    let body = reason.strip_prefix(ZK_SLOT01_SETTLED_PREFIX)?;
    if body.is_empty() {
        return None;
    }
    let bytes = body.as_bytes();
    let mut pos = 0usize;
    let mut payouts = Vec::new();
    while pos < bytes.len() {
        if payouts.len() >= MAX_SLOT01_PAYOUTS {
            return None;
        }
        let colon_rel = bytes[pos..].iter().position(|&b| b == b':')?;
        let len_str = core::str::from_utf8(&bytes[pos..pos + colon_rel]).ok()?;
        if len_str.is_empty() || !len_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let addr_len: usize = len_str.parse().ok()?;
        pos += colon_rel + 1;
        let addr_end = pos.checked_add(addr_len)?;
        let addr_str = core::str::from_utf8(bytes.get(pos..addr_end)?).ok()?;
        let address = AccountId::try_from(addr_str).ok()?;
        if address.as_str().starts_with('~') {
            return None;
        }
        pos = addr_end;
        if bytes.get(pos).copied() != Some(b'=') {
            return None;
        }
        pos += 1;
        let amt_end = bytes[pos..]
            .iter()
            .position(|&b| b == b';')
            .map_or(bytes.len(), |rel| pos + rel);
        let amt_str = core::str::from_utf8(&bytes[pos..amt_end]).ok()?;
        if amt_str.is_empty() || !amt_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let amount: u64 = amt_str.parse().ok()?;
        if amount == 0 {
            return None;
        }
        payouts.push(Slot01Payout {
            address,
            property_id,
            amount,
        });
        pos = amt_end;
        if pos < bytes.len() {
            if bytes[pos] != b';' {
                return None;
            }
            pos += 1;
            if pos == bytes.len() {
                return None;
            }
        }
    }
    if payouts.is_empty() {
        return None;
    }
    Some(payouts)
}

// ---------------------------------------------------------------------------
// Zero-Dependency Strict JSON Parser & Canonical Serializer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(String),
    Str(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    pub fn as_object(&self) -> Option<&[(String, JsonValue)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    pub fn field(&self, name: &str) -> Option<&JsonValue> {
        self.as_object()?
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(raw) => {
                if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                raw.parse::<u64>().ok()
            }
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn to_json_string(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }

    fn write_json(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(true) => out.push_str("true"),
            Self::Bool(false) => out.push_str("false"),
            Self::Number(raw) => out.push_str(raw),
            Self::Str(s) => write_json_str(out, s),
            Self::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            Self::Object(entries) => {
                out.push('{');
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_str(out, k);
                    out.push(':');
                    v.write_json(out);
                }
                out.push('}');
            }
        }
    }
}

pub fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn parse_json(input: &str) -> Result<JsonValue, &'static str> {
    let mut parser = JsonParser {
        bytes: input.as_bytes(),
        pos: 0,
    };
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err("trailing JSON bytes");
    }
    Ok(val)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next_byte(&mut self) -> Result<u8, &'static str> {
        let b = self.peek().ok_or("unexpected EOF")?;
        self.pos += 1;
        Ok(b)
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, &'static str> {
        if depth > MAX_JSON_DEPTH {
            return Err("JSON nesting too deep");
        }
        self.skip_ws();
        match self.peek().ok_or("empty JSON value")? {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(JsonValue::Str),
            b't' => self.expect_literal(b"true").map(|()| JsonValue::Bool(true)),
            b'f' => self
                .expect_literal(b"false")
                .map(|()| JsonValue::Bool(false)),
            b'n' => self.expect_literal(b"null").map(|()| JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number().map(JsonValue::Number),
            _ => Err("unexpected JSON token"),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), &'static str> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err("invalid JSON literal")
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, &'static str> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err("expected object key");
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.next_byte()? != b':' {
                return Err("expected ':'");
            }
            let value = self.parse_value(depth)?;
            entries.push((key, value));
            self.skip_ws();
            match self.next_byte()? {
                b',' => continue,
                b'}' => return Ok(JsonValue::Object(entries)),
                _ => return Err("expected ',' or '}'"),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, &'static str> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.next_byte()? {
                b',' => continue,
                b']' => return Ok(JsonValue::Array(items)),
                _ => return Err("expected ',' or ']'"),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, &'static str> {
        if self.next_byte()? != b'"' {
            return Err("expected '\"'");
        }
        let mut out = String::new();
        loop {
            let b = self.next_byte()?;
            match b {
                b'"' => return Ok(out),
                b'\\' => match self.next_byte()? {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        let ch = if (0xD800..=0xDBFF).contains(&code) {
                            if self.next_byte()? != b'\\' || self.next_byte()? != b'u' {
                                return Err("invalid surrogate pair");
                            }
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err("invalid low surrogate");
                            }
                            let combined = 0x10000
                                + ((u32::from(code) - 0xD800) << 10)
                                + (u32::from(low) - 0xDC00);
                            char::from_u32(combined).ok_or("invalid unicode scalar")?
                        } else {
                            char::from_u32(u32::from(code)).ok_or("invalid unicode scalar")?
                        };
                        out.push(ch);
                    }
                    _ => return Err("invalid JSON escape"),
                },
                0x00..=0x1f => return Err("unescaped control char in JSON string"),
                first if first < 0x80 => out.push(first as char),
                _ => {
                    let start = self.pos - 1;
                    let width = match b {
                        0xC2..=0xDF => 2,
                        0xE0..=0xEF => 3,
                        0xF0..=0xF4 => 4,
                        _ => return Err("invalid UTF-8 lead byte"),
                    };
                    let end = start + width;
                    let slice = self.bytes.get(start..end).ok_or("truncated UTF-8")?;
                    let s = core::str::from_utf8(slice).map_err(|_| "invalid UTF-8")?;
                    out.push_str(s);
                    self.pos = end;
                }
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, &'static str> {
        let mut val = 0u16;
        for _ in 0..4 {
            let b = self.next_byte()?;
            let d = match b {
                b'0'..=b'9' => u16::from(b - b'0'),
                b'a'..=b'f' => u16::from(b - b'a' + 10),
                b'A'..=b'F' => u16::from(b - b'A' + 10),
                _ => return Err("invalid hex in \\u escape"),
            };
            val = (val << 4) | d;
        }
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<String, &'static str> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.next_byte()? {
            b'0' => {}
            b'1'..=b'9' => {
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return Err("invalid JSON number"),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return Err("expected digit after '.'");
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return Err("expected exponent digits");
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        let s = core::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| "utf8")?;
        Ok(s.to_owned())
    }
}

// ---------------------------------------------------------------------------
// Manifest & Policy Parsing + Consensus PublicInputsJson Construction
// ---------------------------------------------------------------------------

/// Parsed sidecar manifest `<SIDECAR_DIR>/<proof_hash_hex>.manifest.json`.
/// Only carries dynamic payout details and `claimed_eval`; WHIR config, pinned commitment root,
/// linear form, and predicate live strictly in `<vk_hash_hex>.policy.json` and `<lf_hash>.lf.json`.
#[derive(Debug, Clone)]
pub struct Slot01Manifest {
    pub payouts: Vec<Slot01Payout>,
    pub claimed_eval: JsonValue,
}

impl Slot01Manifest {
    /// Parses a manifest JSON string and cross-checks all consensus-authoritative fields against `req`.
    pub fn parse_and_validate(
        text: &str,
        req: &Slot01VerifyRequest,
        expected_chain_id: [u8; 4],
    ) -> Result<Self, Slot01Reject> {
        let root = parse_json(text).map_err(|_| Slot01Reject::MalformedManifest)?;
        if root.as_object().is_none() {
            return Err(Slot01Reject::MalformedManifest);
        }

        if let Some(v) = root.field("version") {
            if v.as_u64() != Some(u64::from(SLOT01_VERSION)) {
                return Err(Slot01Reject::ManifestFieldMismatch);
            }
        }
        if let Some(s) = root.field("slot_id") {
            if s.as_u64() != Some(u64::from(SLOT01_ID)) {
                return Err(Slot01Reject::ManifestFieldMismatch);
            }
        }
        if let Some(c) = root.field("chain_id") {
            let s = c.as_str().ok_or(Slot01Reject::MalformedManifest)?;
            if s.as_bytes() != expected_chain_id {
                return Err(Slot01Reject::ManifestFieldMismatch);
            }
        }
        if let Some(vid) = root.field("vault_id") {
            let s = vid.as_str().ok_or(Slot01Reject::MalformedManifest)?;
            let parsed = decode_hex_fixed::<32>(s).ok_or(Slot01Reject::MalformedManifest)?;
            if parsed != req.vault_id {
                return Err(Slot01Reject::ManifestFieldMismatch);
            }
        }
        if let Some(n) = root.field("nonce") {
            if n.as_u64() != Some(req.nonce) {
                return Err(Slot01Reject::ManifestFieldMismatch);
            }
        }
        if let Some(vk) = root.field("vk_hash") {
            if !matches!(vk, JsonValue::Null) {
                let s = vk.as_str().ok_or(Slot01Reject::MalformedManifest)?;
                let parsed = decode_hex_fixed::<32>(s).ok_or(Slot01Reject::MalformedManifest)?;
                if parsed != req.vk_hash {
                    return Err(Slot01Reject::ManifestFieldMismatch);
                }
            }
        }
        if let Some(pc) = root.field("payout_commitment") {
            if !matches!(pc, JsonValue::Null) {
                let s = pc.as_str().ok_or(Slot01Reject::MalformedManifest)?;
                let parsed = decode_hex_fixed::<32>(s).ok_or(Slot01Reject::MalformedManifest)?;
                if parsed != req.payout_commitment {
                    return Err(Slot01Reject::PayoutCommitmentMismatch);
                }
            }
        }

        let payouts_arr = root
            .field("payouts")
            .and_then(JsonValue::as_array)
            .ok_or(Slot01Reject::MalformedManifest)?;
        if payouts_arr.is_empty() {
            return Err(Slot01Reject::EmptyPayouts);
        }
        if payouts_arr.len() > MAX_SLOT01_PAYOUTS {
            return Err(Slot01Reject::TooManyPayouts);
        }

        let mut payouts = Vec::with_capacity(payouts_arr.len());
        for item in payouts_arr {
            let addr_str = item
                .field("address")
                .and_then(JsonValue::as_str)
                .ok_or(Slot01Reject::MalformedManifest)?;
            let address =
                AccountId::try_from(addr_str).map_err(|_| Slot01Reject::InvalidPayoutAccount)?;
            if address.as_str().starts_with('~') {
                return Err(Slot01Reject::InvalidPayoutAccount);
            }
            let prop_raw = item
                .field("property_id")
                .and_then(JsonValue::as_u64)
                .ok_or(Slot01Reject::MalformedManifest)?;
            let prop_u32 = u32::try_from(prop_raw).map_err(|_| Slot01Reject::MalformedManifest)?;
            let property_id =
                PropertyId::try_from(prop_u32).map_err(|_| Slot01Reject::PropertyMismatch)?;
            let amount = item
                .field("amount")
                .and_then(JsonValue::as_u64)
                .ok_or(Slot01Reject::MalformedManifest)?;
            if amount == 0 {
                return Err(Slot01Reject::ZeroPayoutAmount);
            }
            payouts.push(Slot01Payout {
                address,
                property_id,
                amount,
            });
        }

        checked_payout_total(&payouts, req.property_id, req.vault_balance)?;
        let computed_commitment = compute_payout_commitment(&payouts)?;
        if computed_commitment != req.payout_commitment {
            return Err(Slot01Reject::PayoutCommitmentMismatch);
        }
        canonical_sort_payouts(&mut payouts);

        let claimed_eval = root
            .field("claimed_eval")
            .cloned()
            .filter(|v| !matches!(v, JsonValue::Null))
            .ok_or(Slot01Reject::MalformedManifest)?;

        Ok(Self {
            payouts,
            claimed_eval,
        })
    }

    /// Serializes ONLY consensus-authoritative `PublicInputsJson` fields for
    /// `tl-whir-slot01 verify --public-inputs <path>`.
    /// (`tl-whir-slot01 verify` reads `policy` and `linear_form` strictly from `--policy` and `--linear-form`.)
    pub fn to_canonical_public_inputs_json(
        &self,
        req: &Slot01VerifyRequest,
        chain_id: [u8; 4],
    ) -> Result<String, Slot01Reject> {
        let chain_str =
            core::str::from_utf8(&chain_id).map_err(|_| Slot01Reject::ManifestFieldMismatch)?;
        let payouts_json: Vec<JsonValue> = self
            .payouts
            .iter()
            .map(|p| {
                JsonValue::Object(vec![
                    (
                        "address".to_owned(),
                        JsonValue::Str(p.address.as_str().to_owned()),
                    ),
                    (
                        "property_id".to_owned(),
                        JsonValue::Number(p.property_id.get().to_string()),
                    ),
                    ("amount".to_owned(), JsonValue::Number(p.amount.to_string())),
                ])
            })
            .collect();

        let fields = vec![
            (
                "version".to_owned(),
                JsonValue::Number(SLOT01_VERSION.to_string()),
            ),
            (
                "slot_id".to_owned(),
                JsonValue::Number(SLOT01_ID.to_string()),
            ),
            ("chain_id".to_owned(), JsonValue::Str(chain_str.to_owned())),
            (
                "vault_id".to_owned(),
                JsonValue::Str(encode_hex(&req.vault_id)),
            ),
            ("nonce".to_owned(), JsonValue::Number(req.nonce.to_string())),
            (
                "vk_hash".to_owned(),
                JsonValue::Str(encode_hex(&req.vk_hash)),
            ),
            ("payouts".to_owned(), JsonValue::Array(payouts_json)),
            (
                "payout_commitment".to_owned(),
                JsonValue::Str(encode_hex(&req.payout_commitment)),
            ),
            ("claimed_eval".to_owned(), self.claimed_eval.clone()),
        ];
        Ok(JsonValue::Object(fields).to_json_string())
    }
}

/// Parses `<vk_hash_hex>.policy.json`, verifies its `vk_hash` field (if present) equals `expected_vk_hash`,
/// and returns the canonical lowercase 64-hex `linear_form_hash` referencing `<lf_hash>.lf.json`.
fn parse_policy_linear_form_hash(
    policy_text: &str,
    expected_vk_hash: &[u8; 32],
) -> Result<[u8; 32], Slot01Reject> {
    let root = parse_json(policy_text).map_err(|_| Slot01Reject::MalformedPolicy)?;
    if root.as_object().is_none() {
        return Err(Slot01Reject::MalformedPolicy);
    }
    if let Some(vk) = root.field("vk_hash") {
        let s = vk.as_str().ok_or(Slot01Reject::MalformedPolicy)?;
        let parsed = decode_hex_fixed::<32>(s).ok_or(Slot01Reject::MalformedPolicy)?;
        if &parsed != expected_vk_hash {
            return Err(Slot01Reject::MalformedPolicy);
        }
    }
    let lf_hex = root
        .field("linear_form_hash")
        .and_then(JsonValue::as_str)
        .ok_or(Slot01Reject::MalformedPolicy)?;
    decode_hex_fixed::<32>(lf_hex).ok_or(Slot01Reject::MalformedPolicy)
}

/// Parses a payout list from a manifest JSON file (helper for CLI tooling and tests).
pub fn parse_payouts_from_manifest_str(text: &str) -> Result<Vec<Slot01Payout>, Slot01Reject> {
    let root = parse_json(text).map_err(|_| Slot01Reject::MalformedManifest)?;
    let arr = root
        .field("payouts")
        .and_then(JsonValue::as_array)
        .ok_or(Slot01Reject::MalformedManifest)?;
    if arr.is_empty() {
        return Err(Slot01Reject::EmptyPayouts);
    }
    if arr.len() > MAX_SLOT01_PAYOUTS {
        return Err(Slot01Reject::TooManyPayouts);
    }
    let mut payouts = Vec::with_capacity(arr.len());
    for item in arr {
        let addr_str = item
            .field("address")
            .and_then(JsonValue::as_str)
            .ok_or(Slot01Reject::MalformedManifest)?;
        let address =
            AccountId::try_from(addr_str).map_err(|_| Slot01Reject::InvalidPayoutAccount)?;
        if address.as_str().starts_with('~') {
            return Err(Slot01Reject::InvalidPayoutAccount);
        }
        let prop_u32 = item
            .field("property_id")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(Slot01Reject::MalformedManifest)?;
        let property_id =
            PropertyId::try_from(prop_u32).map_err(|_| Slot01Reject::PropertyMismatch)?;
        let amount = item
            .field("amount")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot01Reject::MalformedManifest)?;
        if amount == 0 {
            return Err(Slot01Reject::ZeroPayoutAmount);
        }
        payouts.push(Slot01Payout {
            address,
            property_id,
            amount,
        });
    }
    canonical_sort_payouts(&mut payouts);
    Ok(payouts)
}

// ---------------------------------------------------------------------------
// Production Subprocess Verifier (`tl-whir-slot01 verify`)
// ---------------------------------------------------------------------------

struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    fn create(prefix: &str, contents: &[u8], fallback_dir: &Path) -> Result<Self, Slot01Reject> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let filename = format!(".tl_slot01_{prefix}_{pid}_{id}.tmp.json");
        let candidates = [std::env::temp_dir(), fallback_dir.to_path_buf()];
        for dir in candidates {
            let path = dir.join(&filename);
            if let Ok(mut file) = File::create(&path) {
                if file.write_all(contents).is_ok() && file.flush().is_ok() {
                    return Ok(Self { path });
                }
                let _ = fs::remove_file(&path);
            }
        }
        Err(Slot01Reject::VerifierSpawnFailed)
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn read_bounded_file(
    path: &Path,
    max_bytes: usize,
    missing_err: Slot01Reject,
    too_large_err: Slot01Reject,
) -> Result<Vec<u8>, Slot01Reject> {
    let meta = fs::metadata(path).map_err(|_| missing_err)?;
    if !meta.is_file() {
        return Err(missing_err);
    }
    if meta.len() > max_bytes as u64 {
        return Err(too_large_err);
    }
    let file = File::open(path).map_err(|_| missing_err)?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| missing_err)?;
    if buf.len() > max_bytes {
        return Err(too_large_err);
    }
    Ok(buf)
}

fn check_bounded_file_exists(
    path: &Path,
    max_bytes: usize,
    missing_err: Slot01Reject,
    too_large_err: Slot01Reject,
) -> Result<(), Slot01Reject> {
    let meta = fs::metadata(path).map_err(|_| missing_err)?;
    if !meta.is_file() {
        return Err(missing_err);
    }
    if meta.len() > max_bytes as u64 {
        return Err(too_large_err);
    }
    Ok(())
}

/// Production verifier adapter for hardened Slot 0x01 (`ZK_SETTLE`) and Phase-1 Nova (`ZkVerifyV1`).
///
/// For `ZK_SETTLE`:
/// 1. Loads `<sidecar_dir>/<proof_hash_hex>.proof` and verifies `keccak256(proof_bytes) == proof_hash`.
/// 2. Loads `<sidecar_dir>/<proof_hash_hex>.manifest.json`, checks payouts against `vault_balance`
///    and `property_id`, and verifies `compute_payout_commitment(payouts) == payout_commitment`.
/// 3. Loads `<sidecar_dir>/<vk_hash_hex>.policy.json`, extracts `linear_form_hash`, and verifies
///    `<sidecar_dir>/<linear_form_hash_hex>.lf.json` exists within size bounds.
/// 4. Materializes consensus-authoritative `PublicInputsJson` (always carrying the full 32-byte
///    `vault_id`) and spawns `tl-whir-slot01 verify --vk-hash ... --policy ... --linear-form ...
///    --public-inputs ... --proof ... --expected-proof-hash ...` with `Command::env_clear()` and
///    strict timeout (default 2000 ms).
/// 5. Accepts ONLY when the verifier exits with code 0 and prints `{"valid": true, ...}`.
#[derive(Debug, Clone)]
pub struct Slot01SubprocessVerifier {
    bin_path: PathBuf,
    sidecar_dir: PathBuf,
    chain_id: [u8; 4],
    timeout: Duration,
}

impl Slot01SubprocessVerifier {
    pub fn new(bin_path: PathBuf, sidecar_dir: PathBuf, chain_id: [u8; 4]) -> Self {
        Self {
            bin_path,
            sidecar_dir,
            chain_id,
            timeout: Duration::from_millis(DEFAULT_SLOT01_VERIFY_TIMEOUT_MS),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn bin_path(&self) -> &Path {
        &self.bin_path
    }

    pub fn sidecar_dir(&self) -> &Path {
        &self.sidecar_dir
    }

    pub fn chain_id(&self) -> [u8; 4] {
        self.chain_id
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Resolves `TL_WHIR_SLOT01_BIN` (or falls back to `default_bin`) and builds the verifier.
    pub fn from_env_or(default_bin: PathBuf, sidecar_dir: PathBuf, chain_id: [u8; 4]) -> Self {
        let bin_path = std::env::var_os(SLOT01_BIN_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or(default_bin);
        Self::new(bin_path, sidecar_dir, chain_id)
    }

    fn verify_via_subprocess(
        &self,
        req: &Slot01VerifyRequest,
    ) -> Result<Vec<Slot01Payout>, Slot01Reject> {
        let proof_hash_hex = encode_hex(&req.proof_hash);
        let vk_hash_hex = encode_hex(&req.vk_hash);

        // 1. Read & content-address check the proof blob.
        let proof_path = self.sidecar_dir.join(format!("{proof_hash_hex}.proof"));
        let proof_bytes = read_bounded_file(
            &proof_path,
            MAX_SLOT01_PROOF_BYTES,
            Slot01Reject::MissingProofBlob,
            Slot01Reject::ProofTooLarge,
        )?;
        if keccak256(&proof_bytes) != req.proof_hash {
            return Err(Slot01Reject::ProofHashMismatch);
        }

        // 2. Read & validate the sidecar manifest and payout commitment.
        let manifest_path = self
            .sidecar_dir
            .join(format!("{proof_hash_hex}.manifest.json"));
        let manifest_bytes = read_bounded_file(
            &manifest_path,
            MAX_SLOT01_MANIFEST_BYTES,
            Slot01Reject::MissingManifest,
            Slot01Reject::ManifestTooLarge,
        )?;
        let manifest_str =
            core::str::from_utf8(&manifest_bytes).map_err(|_| Slot01Reject::MalformedManifest)?;
        let manifest = Slot01Manifest::parse_and_validate(manifest_str, req, self.chain_id)?;

        // 3. Resolve & validate `<vk_hash_hex>.policy.json` and `<linear_form_hash_hex>.lf.json`.
        let policy_path = self.sidecar_dir.join(format!("{vk_hash_hex}.policy.json"));
        let policy_bytes = read_bounded_file(
            &policy_path,
            MAX_SLOT01_POLICY_BYTES,
            Slot01Reject::MissingPolicy,
            Slot01Reject::PolicyTooLarge,
        )?;
        let policy_str =
            core::str::from_utf8(&policy_bytes).map_err(|_| Slot01Reject::MalformedPolicy)?;
        let lf_hash = parse_policy_linear_form_hash(policy_str, &req.vk_hash)?;
        let lf_hash_hex = encode_hex(&lf_hash);

        let lf_path = self.sidecar_dir.join(format!("{lf_hash_hex}.lf.json"));
        check_bounded_file_exists(
            &lf_path,
            MAX_SLOT01_LINEAR_FORM_BYTES,
            Slot01Reject::MissingLinearForm,
            Slot01Reject::LinearFormTooLarge,
        )?;

        // Ensure canonical settlement receipt fits inside MAX_SOURCE_REASON_BYTES before invoking binary.
        let _ = encode_settled_reason(&manifest.payouts)?;

        // 4. Materialize consensus-authoritative PublicInputsJson (full 32-byte vault_id) into a guarded temp file.
        let pi_json = manifest.to_canonical_public_inputs_json(req, self.chain_id)?;
        let tmp_pi = TempFileGuard::create(
            &proof_hash_hex[..12],
            pi_json.as_bytes(),
            &self.sidecar_dir,
        )?;

        // 5. Spawn isolated `tl-whir-slot01 verify` with `env_clear()` and strict timeout.
        let mut child = Command::new(&self.bin_path)
            .env_clear()
            .arg("verify")
            .arg("--vk-hash")
            .arg(&vk_hash_hex)
            .arg("--policy")
            .arg(&policy_path)
            .arg("--linear-form")
            .arg(&lf_path)
            .arg("--public-inputs")
            .arg(tmp_pi.path())
            .arg("--proof")
            .arg(&proof_path)
            .arg("--expected-proof-hash")
            .arg(&proof_hash_hex)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| Slot01Reject::VerifierSpawnFailed)?;

        // Drain stdout & stderr on bounded helper threads to prevent pipe backpressure deadlocks.
        let stdout_handle = child.stdout.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe
                    .by_ref()
                    .take(MAX_VERIFIER_OUTPUT_BYTES)
                    .read_to_end(&mut buf);
                buf
            })
        });
        let stderr_handle = child.stderr.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe
                    .by_ref()
                    .take(MAX_VERIFIER_OUTPUT_BYTES)
                    .read_to_end(&mut buf);
                buf
            })
        });

        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        if let Some(h) = stdout_handle {
                            let _ = h.join();
                        }
                        if let Some(h) = stderr_handle {
                            let _ = h.join();
                        }
                        return Err(Slot01Reject::VerifierTimeout);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Slot01Reject::VerifierSpawnFailed);
                }
            }
        };

        let stdout_bytes = stdout_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        if let Some(h) = stderr_handle {
            let _ = h.join();
        }

        if !status.success() {
            return Err(Slot01Reject::InvalidProof);
        }

        let stdout_text =
            core::str::from_utf8(&stdout_bytes).map_err(|_| Slot01Reject::InvalidProof)?;
        let parsed = parse_json(stdout_text.trim()).map_err(|_| Slot01Reject::InvalidProof)?;
        if parsed.field("valid").and_then(JsonValue::as_bool) != Some(true) {
            return Err(Slot01Reject::InvalidProof);
        }

        Ok(manifest.payouts)
    }
}

impl ZkVerifier for Slot01SubprocessVerifier {
    fn verify(
        &self,
        system: ZkSystem,
        key_bytes: &[u8],
        num_steps: u32,
        public_inputs: &[[u8; 32]],
        proof: &[u8],
    ) -> Result<VerifiedStatement, ZkReject> {
        ZkNovaAdapter.verify(system, key_bytes, num_steps, public_inputs, proof)
    }

    fn verify_slot01(
        &self,
        request: &Slot01VerifyRequest,
    ) -> Result<Vec<Slot01Payout>, Slot01Reject> {
        self.verify_via_subprocess(request)
    }
}

// ---------------------------------------------------------------------------
// Deterministic In-Memory Mock Verifier for Unit Tests
// ---------------------------------------------------------------------------

/// One registered Slot 0x01 proof entry inside [`MockSlot01Verifier`].
#[derive(Debug, Clone)]
pub struct MockSlot01ProofEntry {
    pub proof_bytes: Vec<u8>,
    pub payouts: Vec<Slot01Payout>,
    /// The `payout_commitment` bound into the simulated WHIR transcript at proving time.
    pub transcript_payout_commitment: [u8; 32],
    pub transcript_vault_id: [u8; 32],
    pub transcript_nonce: u64,
    pub transcript_vk_hash: [u8; 32],
}

/// Deterministic in-memory verifier simulating the sidecar store + WHIR transcript checks.
/// Tracks verification call count so tests can prove rejected pre-checks never reach verification.
#[derive(Debug, Default)]
pub struct MockSlot01Verifier {
    entries: BTreeMap<[u8; 32], MockSlot01ProofEntry>,
    calls: AtomicUsize,
}

impl MockSlot01Verifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// Registers a valid proof entry keyed by `keccak256(&proof_bytes)` and returns `(proof_hash, payout_commitment)`.
    pub fn register_valid(
        &mut self,
        proof_bytes: Vec<u8>,
        vault_id: [u8; 32],
        nonce: u64,
        vk_hash: [u8; 32],
        mut payouts: Vec<Slot01Payout>,
    ) -> Result<([u8; 32], [u8; 32]), Slot01Reject> {
        let proof_hash = keccak256(&proof_bytes);
        let commitment = compute_payout_commitment(&payouts)?;
        canonical_sort_payouts(&mut payouts);
        self.entries.insert(
            proof_hash,
            MockSlot01ProofEntry {
                proof_bytes,
                payouts,
                transcript_payout_commitment: commitment,
                transcript_vault_id: vault_id,
                transcript_nonce: nonce,
                transcript_vk_hash: vk_hash,
            },
        );
        Ok((proof_hash, commitment))
    }

    /// Registers an arbitrary entry (e.g., with tampered payouts vs transcript commitment) for negative tests.
    pub fn register_entry(&mut self, proof_hash: [u8; 32], entry: MockSlot01ProofEntry) {
        self.entries.insert(proof_hash, entry);
    }
}

/// Computes TradeLayer's deterministic Keccak-256 consensus state hash (`main_hash`) over the
/// canonical economic state: registered property tickers, all Ledger properties & nonzero account
/// balances (including `~zkv:` escrows), `next_vault_seq_id`, and all Registry Slot 0x01 vaults
/// (`seq_id`, `vault_id`, `creator`, `property_id`, `balance`, `nonce`, `slot_id`, `vk_hash`).
///
/// Crucially, rejected/no-op transactions do not mutate economic balances or vaults, so `main_hash`
/// remains strictly unchanged across rejected blocks and strictly mutates on every accepted token
/// issuance, transfer, vault creation, or settlement.
pub fn compute_consensus_main_hash(
    state: &crate::economic::EconomicState,
    property_tickers: &BTreeMap<String, u32>,
) -> [u8; 32] {
    let mut hasher = Keccak256::new();
    hasher.update(b"TradeLayer/Slot01MainHash/v2\0");

    // 1. Registered ticker -> property_id map (BTreeMap canonical order).
    hasher.update(&(property_tickers.len() as u32).to_be_bytes());
    for (ticker, &prop_id) in property_tickers {
        hasher.update(&(ticker.len() as u32).to_be_bytes());
        hasher.update(ticker.as_bytes());
        hasher.update(&prop_id.to_be_bytes());
    }

    // 2. Ledger properties and all nonzero holder balances (including ~zkv: escrows).
    let ledger = state.ledger();
    let props: Vec<_> = ledger.properties().collect();
    hasher.update(&(props.len() as u32).to_be_bytes());
    for (prop_id, prop) in props {
        hasher.update(&prop_id.get().to_be_bytes());
        hasher.update(&(prop.issuer.as_str().len() as u32).to_be_bytes());
        hasher.update(prop.issuer.as_str().as_bytes());
        hasher.update(&[match prop.kind {
            crate::ledger::PropertyKind::Fixed => 0,
            crate::ledger::PropertyKind::Managed => 1,
        }]);
        hasher.update(&prop.total_supply_atoms.to_be_bytes());

        let mut holders = ledger.holders_of(prop_id);
        holders.sort_by(|a, b| a.0.as_str().as_bytes().cmp(b.0.as_str().as_bytes()));
        hasher.update(&(holders.len() as u32).to_be_bytes());
        for (account, atoms) in holders {
            hasher.update(&(account.as_str().len() as u32).to_be_bytes());
            hasher.update(account.as_str().as_bytes());
            hasher.update(&atoms.to_be_bytes());
        }
    }

    // 3. Registry Slot 0x01 next_vault_seq_id + vaults (canonical BTreeMap order by vault_id).
    let registry = state.joint().registry();
    hasher.update(&registry.next_zk_slot01_vault_seq_id().to_be_bytes());
    let vaults = registry.zk_slot01_vaults();
    hasher.update(&(vaults.len() as u32).to_be_bytes());
    for vault in vaults.values() {
        hasher.update(&vault.seq_id.to_be_bytes());
        hasher.update(&vault.vault_id);
        hasher.update(&(vault.creator.as_str().len() as u32).to_be_bytes());
        hasher.update(vault.creator.as_str().as_bytes());
        hasher.update(&vault.property_id.get().to_be_bytes());
        hasher.update(&vault.balance.to_be_bytes());
        hasher.update(&vault.nonce.to_be_bytes());
        hasher.update(&[vault.slot_id]);
        hasher.update(&vault.vk_hash);
    }

    hasher.finalize()
}

impl ZkVerifier for MockSlot01Verifier {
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

    fn verify_slot01(
        &self,
        req: &Slot01VerifyRequest,
    ) -> Result<Vec<Slot01Payout>, Slot01Reject> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let entry = self
            .entries
            .get(&req.proof_hash)
            .ok_or(Slot01Reject::MissingProofBlob)?;
        if keccak256(&entry.proof_bytes) != req.proof_hash {
            return Err(Slot01Reject::ProofHashMismatch);
        }
        checked_payout_total(&entry.payouts, req.property_id, req.vault_balance)?;
        let computed = compute_payout_commitment(&entry.payouts)?;
        if computed != req.payout_commitment {
            return Err(Slot01Reject::PayoutCommitmentMismatch);
        }
        // Simulated WHIR transcript binding check (binds FULL 32-byte vault_id!).
        if entry.transcript_vault_id != req.vault_id
            || entry.transcript_nonce != req.nonce
            || entry.transcript_vk_hash != req.vk_hash
            || entry.transcript_payout_commitment != req.payout_commitment
        {
            return Err(Slot01Reject::InvalidProof);
        }
        let mut sorted = entry.payouts.clone();
        canonical_sort_payouts(&mut sorted);
        let _ = encode_settled_reason(&sorted)?;
        Ok(sorted)
    }
}
