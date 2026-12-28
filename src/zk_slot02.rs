//! Native Slot 0x02 Metered Open-Source Model Serving Market powered by
//! Anthropic's December 2026 Aeneas-verified FlashProve Rust verifier
//! (`SERVE_ESCROW_CREATE` & `SERVE_SETTLE`).
//!
//! Protocol invariants:
//! - Transaction type `41` (`0x29`): `SERVE_ESCROW_CREATE` — 48-byte `"tl"` binary frame (`<= 80 B`).
//!   `"tl"(2) || 0x29(1) || property_id(4 BE) || amount(8 BE) || slot_id(1 == 0x02) || policy_hash(32)`.
//! - Transaction type `42` (`0x2a`): `SERVE_SETTLE` — 47-byte compact `"tl"` binary frame (`<= 80 B`)
//!   carrying a collision-free sequential `escrow_seq_id: u32`:
//!   `"tl"(2) || 0x2a(1) || escrow_seq_id(4 BE) || nonce(8 BE) || bundle_hash(32)`,
//!   or 75-byte full-`escrow_id` frame carrying the full 32-byte `escrow_id`.
//! - Trust boundary: TradeLayer NEVER trusts provider-supplied `VK`, lowered plans, or `COMMITMENTS`.
//!   * `policy.json` is committed on-chain via `policy_hash = sha256(canonical_policy_json)`.
//!   * `flashprove_commitments.vk` is verified in pure Rust via FlashProve's BLAKE2b `folder_sum`
//!     against the node's locally configured client-trusted `VK` kit directory.
//!   * Lowered verifier plans (`plan`, `weights.program`, `safeguard.program`, `batch.program`) and
//!     `spec` are loaded strictly from client-trusted paths and verified against `programs.sums` /
//!     pinned `plan` digest.
//!   * Every request in the batch must carry a valid SHA-256 Merkle inclusion proof under
//!     `policy.authorized_prompt_root` (preventing self-serving prompt spam) and a fresh
//!     `req_digest` not in `escrow.spent_request_hashes` (preventing double-billing replay).
//!   * FlashProve's compiled Aeneas-verified Rust verifier (`proved/out/fv`) runs in an isolated
//!     subprocess (`Command::env_clear()`, strict timeout, optional binary SHA-256 pin, zero access
//!     to model weights).
//!   * Toy plans (`toy=yes`, exit code 4) are strictly forbidden unless BOTH the node verifier config
//!     AND the on-chain committed policy explicitly opt into regtest toy mode (NEVER on Mainnet).
//! - Zero external Cargo crates, `#![forbid(unsafe_code)]`, Rust 1.90.0 offline compliant.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::consensus_source::MAX_SOURCE_REASON_BYTES;
use crate::hash256::sha256;
use crate::ledger::{AccountId, LedgerError, PropertyId, TxId};
use crate::zk_nova::keccak::keccak256;
use crate::zk_slot01::{decode_hex_bytes, decode_hex_fixed, encode_hex};

pub(crate) fn decode_hex_32(s: &str) -> Option<[u8; 32]> {
    decode_hex_fixed::<32>(s)
}
use crate::zk_verify::{
    VerifiedStatement, ZkNovaAdapter, ZkReject, ZkSystem, ZkVerifier, ZkWireError,
};

/// Transaction type ID for `SERVE_ESCROW_CREATE` (binary frame `"tl" || 0x29 || ...`).
pub const SERVE_ESCROW_CREATE_TX_TYPE: u8 = 41;
/// Transaction type ID for `SERVE_SETTLE` (binary frame `"tl" || 0x2a || ...`).
pub const SERVE_SETTLE_TX_TYPE: u8 = 42;

/// Wire selector byte for `SERVE_ESCROW_CREATE` following the `"tl"` marker.
pub const SERVE_ESCROW_CREATE_FRAME_BYTE: u8 = 0x29;
/// Wire selector byte for `SERVE_SETTLE` following the `"tl"` marker.
pub const SERVE_SETTLE_FRAME_BYTE: u8 = 0x2a;

/// Native verification slot identifier for FlashProveMeteredServe.
pub const SLOT02_ID: u8 = 0x02;

/// Native verification slot identifier for WHIR-backed Proof-of-Inference metered serving
/// (`tl-whir-infer-v1`, reusing Slot 0x02 escrow custody & metering with a distinct verifier).
pub const SLOT03_ID: u8 = 0x03;

/// Returns `true` for metered serving escrow slot IDs supported by `SERVE_ESCROW_CREATE` / `SERVE_SETTLE`.
pub const fn is_metered_serve_slot(slot_id: u8) -> bool {
    slot_id == SLOT02_ID || slot_id == SLOT03_ID
}

/// Exact byte length of `SERVE_ESCROW_CREATE` OP_RETURN frame (`<= 80 B`).
/// `"tl"(2) || 0x29(1) || property_id(4 BE) || amount(8 BE) || slot_id(1) || policy_hash(32) = 48 B`.
pub const SERVE_ESCROW_CREATE_FRAME_LEN: usize = 48;

/// Exact byte length of compact `SERVE_SETTLE` OP_RETURN frame (`<= 80 B`).
/// `"tl"(2) || 0x2a(1) || escrow_seq_id(4 BE) || nonce(8 BE) || bundle_hash(32) = 47 B`.
pub const SERVE_SETTLE_COMPACT_FRAME_LEN: usize = 47;

/// Exact byte length of full-ID `SERVE_SETTLE` binary frame (`<= 80 B`).
/// `"tl"(2) || 0x2a(1) || escrow_id(32) || nonce(8 BE) || bundle_hash(32) = 75 B`.
pub const SERVE_SETTLE_FULL_FRAME_LEN: usize = 75;

/// Reserved synthetic ledger account prefix holding escrowed Slot 0x02 serving balances:
/// `~zke:<64-lowercase-hex-escrow-id>` (69 bytes `<= MAX_ACCOUNT_BYTES` 90).
pub const ZK_ESCROW_ACCOUNT_PREFIX: &str = "~zke:";

/// Maximum live Slot 0x02 escrows retained in a single Registry snapshot.
pub const MAX_SLOT02_ESCROWS: usize = 65_536;
/// Maximum spent request digests stored per escrow.
pub const MAX_SLOT02_SPENT_REQUESTS_PER_ESCROW: usize = 100_000;
/// Maximum requests allowed in a single `SERVE_SETTLE` batch.
pub const MAX_SLOT02_BATCH_REQUESTS: usize = 1024;
/// Maximum Merkle proof depth for `authorized_prompt_root`.
pub const MAX_SLOT02_MERKLE_DEPTH: usize = 32;
/// Upper bound on sidecar `.policy.json` file size (256 KiB).
pub const MAX_SLOT02_POLICY_BYTES: usize = 256 * 1024;
/// Upper bound on sidecar `manifest.json` file size (2 MiB).
pub const MAX_SLOT02_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound on individual FlashProve proof files (128 MiB).
pub const MAX_SLOT02_PROOF_FILE_BYTES: usize = 128 * 1024 * 1024;
/// Upper bound on subprocess stdout/stderr capture (512 KiB).
const MAX_FV_OUTPUT_BYTES: u64 = 512 * 1024;
/// Maximum JSON nesting depth accepted from policies, manifests, and facts.
const MAX_JSON_DEPTH: usize = 24;

/// Default subprocess timeout for FlashProve `fv verify` (30,000 ms).
pub const DEFAULT_SLOT02_VERIFY_TIMEOUT_MS: u64 = 30_000;

/// Environment variable overrides for Slot 0x02 verifier and trusted client paths.
pub const SLOT02_FV_BIN_ENV: &str = "TL_FLASHPROVE_FV_BIN";
pub const SLOT02_FV_SHA256_ENV: &str = "TL_FLASHPROVE_FV_SHA256";
pub const SLOT02_TRUSTED_VK_ROOT_ENV: &str = "TL_FLASHPROVE_TRUSTED_VK_ROOT";
pub const SLOT02_TRUSTED_PLANS_DIR_ENV: &str = "TL_FLASHPROVE_TRUSTED_PLANS_DIR";
pub const SLOT02_SIDECAR_DIR_ENV: &str = "TL_SLOT02_SIDECAR_DIR";

/// Domain separators for Slot 0x02 canonical hashes and Merkle proofs.
pub const SLOT02_PROMPT_DOMAIN: &[u8] = b"TL-SLOT02-PROMPT-V1\0";
pub const SLOT02_PROMPT_LEAF_DOMAIN: &[u8] = b"TL-SLOT02-PROMPT-LEAF-V1\0";
pub const SLOT02_MERKLE_NODE_DOMAIN: &[u8] = b"TL-SLOT02-NODE-V1\0";
pub const SLOT02_REQUEST_DIGEST_DOMAIN: &[u8] = b"TL-SLOT02-REQ-V1\0";

/// Receipt reason prefixes for Slot 0x02 node-path execution and deterministic replay.
pub const ZK_SLOT02_ESCROW_CREATED_PREFIX: &str = "zk:slot02:escrow_created:";
pub const ZK_SLOT02_SETTLED_PREFIX: &str = "zk:slot02:settled:";
pub const ZK_SLOT02_REJECTED_PREFIX: &str = "zk:slot02:rejected:";

// ---------------------------------------------------------------------------
// Pure-Rust RFC 7693 BLAKE2b-512 & FlashProve Digest Helpers
// ---------------------------------------------------------------------------

const BLAKE2B_IV: [u64; 8] = [
    0x6a09_e667_f3bc_c908,
    0xbb67_ae85_84ca_a73b,
    0x3c6e_f372_fe94_f82b,
    0xa54f_f53a_5f1d_36f1,
    0x510e_527f_ade6_82d1,
    0x9b05_688c_2b3e_6c1f,
    0x1f83_d9ab_fb41_bd6b,
    0x5be0_cd19_137e_2179,
];

const BLAKE2B_SIGMA: [[usize; 16]; 12] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
];

#[inline]
fn blake2b_g(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

fn blake2b_compress(h: &mut [u64; 8], block: &[u8; 128], t: u128, last: bool) {
    let mut m = [0u64; 16];
    for (i, chunk) in block.chunks_exact(8).enumerate() {
        m[i] = u64::from_le_bytes(chunk.try_into().expect("8 bytes"));
    }
    let mut v = [0u64; 16];
    v[..8].copy_from_slice(h);
    v[8..].copy_from_slice(&BLAKE2B_IV);
    v[12] ^= t as u64;
    v[13] ^= (t >> 64) as u64;
    if last {
        v[14] = !v[14];
    }
    for s in &BLAKE2B_SIGMA {
        blake2b_g(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
        blake2b_g(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
        blake2b_g(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
        blake2b_g(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
        blake2b_g(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
        blake2b_g(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
        blake2b_g(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
        blake2b_g(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

/// Computes unkeyed RFC 7693 BLAKE2b-512 digest (64 bytes).
pub fn blake2b_512(data: &[u8]) -> [u8; 64] {
    let mut h = BLAKE2B_IV;
    // Parameter block word 0: digest_len = 64, key_len = 0, fanout = 1, depth = 1 -> 0x0101_0040.
    h[0] ^= 0x0101_0040;
    if data.is_empty() {
        let block = [0u8; 128];
        blake2b_compress(&mut h, &block, 0, true);
    } else {
        let mut offset = 0usize;
        let mut total = 0u128;
        while offset < data.len() {
            let end = (offset + 128).min(data.len());
            let last = end == data.len();
            let mut block = [0u8; 128];
            let slice = &data[offset..end];
            block[..slice.len()].copy_from_slice(slice);
            total += slice.len() as u128;
            blake2b_compress(&mut h, &block, total, last);
            offset = end;
        }
    }
    let mut out = [0u8; 64];
    for (i, word) in h.iter().enumerate() {
        out[i * 8..(i + 1) * 8].copy_from_slice(&word.to_le_bytes());
    }
    out
}

/// First 32 bytes of unkeyed BLAKE2b-512 (exact digest used by FlashProve `fv` for `plan` files).
pub fn blake2b_512_first32(data: &[u8]) -> [u8; 32] {
    let full = blake2b_512(data);
    let mut out = [0u8; 32];
    out.copy_from_slice(&full[..32]);
    out
}

/// FlashProve `H(x; tag)` (`record.py::tagged` and `client/src/road/hash.rs::tagged`):
/// appends `[tag]` when `data.len()` is even or `[0, tag + 128]` when odd, then returns the
/// first 32 bytes of BLAKE2b-512.
pub fn flashprove_tagged_blake2b(data: &[u8], tag: u8) -> [u8; 32] {
    let mut buf = Vec::with_capacity(data.len() + 2);
    buf.extend_from_slice(data);
    if data.len().is_multiple_of(2) {
        buf.push(tag);
    } else {
        buf.push(0);
        buf.push(tag.wrapping_add(128));
    }
    blake2b_512_first32(&buf)
}

/// Computes FlashProve's canonical VK kit folder digest (`record.py::folder_sum`, tag 9).
/// Refuses symlinks, non-regular entries, and empty directories.
pub fn flashprove_folder_sum(dir: &Path) -> Result<[u8; 32], Slot02Reject> {
    let meta = fs::symlink_metadata(dir).map_err(|_| Slot02Reject::MissingTrustedVk)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(Slot02Reject::MissingTrustedVk);
    }
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let rd = fs::read_dir(dir).map_err(|_| Slot02Reject::MissingTrustedVk)?;
    for item in rd {
        let entry = item.map_err(|_| Slot02Reject::MissingTrustedVk)?;
        let path = entry.path();
        let fmeta = fs::symlink_metadata(&path).map_err(|_| Slot02Reject::MissingTrustedVk)?;
        if !fmeta.is_file() || fmeta.file_type().is_symlink() {
            return Err(Slot02Reject::TrustedVkMismatch);
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| Slot02Reject::TrustedVkMismatch)?;
        if name.starts_with('.') {
            return Err(Slot02Reject::TrustedVkMismatch);
        }
        entries.push((name, path));
    }
    if entries.is_empty() {
        return Err(Slot02Reject::MissingTrustedVk);
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut listing = String::new();
    for (name, path) in entries {
        let bytes = read_bounded_regular_file(&path, MAX_SLOT02_PROOF_FILE_BYTES)
            .map_err(|_| Slot02Reject::TrustedVkMismatch)?;
        let file_hash = flashprove_tagged_blake2b(&bytes, 9);
        listing.push_str(&name);
        listing.push(' ');
        listing.push_str(&encode_hex(&file_hash));
        listing.push('\n');
    }
    Ok(flashprove_tagged_blake2b(listing.as_bytes(), 9))
}

// ---------------------------------------------------------------------------
// On-Chain Escrow State & Wire Payloads (Types 41 & 42)
// ---------------------------------------------------------------------------

/// Consensus state of a locked Slot 0x02 FlashProve metered serving escrow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZkSlot02Escrow {
    /// Collision-free sequential escrow ID assigned monotonically by `Registry` (`1..=u32::MAX`).
    pub seq_id: u32,
    /// Deterministic 32-byte escrow ID: `keccak256(txid || vout_u32_be || sender || property_id_u32_be)`.
    pub escrow_id: [u8; 32],
    pub creator: AccountId,
    pub property_id: PropertyId,
    pub balance: u64,
    pub nonce: u64,
    pub slot_id: u8,
    /// `sha256(canonical_policy_json)` committing model/VK/safeguards, pricing, and prompt root.
    pub policy_hash: [u8; 32],
    /// Cumulative verified non-filler reply tokens paid out of this escrow.
    pub total_tokens_served: u64,
    /// Consumed request digests preventing double-billing across batches and nonces.
    pub spent_request_hashes: BTreeSet<[u8; 32]>,
    pub created_height: u64,
    pub last_settle_height: Option<u64>,
}

/// Deterministic `escrow_id = keccak256(txid || vout_u32_be || sender_bytes || property_id_u32_be)`.
pub fn derive_escrow_id(
    txid: TxId,
    vout: u32,
    sender: &AccountId,
    property_id: PropertyId,
) -> [u8; 32] {
    let mut preimage = Vec::with_capacity(32 + 4 + sender.as_str().len() + 4);
    preimage.extend_from_slice(&txid.as_bytes());
    preimage.extend_from_slice(&vout.to_be_bytes());
    preimage.extend_from_slice(sender.as_str().as_bytes());
    preimage.extend_from_slice(&property_id.get().to_be_bytes());
    keccak256(&preimage)
}

/// Synthetic ledger account holding locked Slot 0x02 escrow balances (`~zke:<64-hex>`).
pub fn escrow_account(escrow_id: &[u8; 32]) -> Result<AccountId, LedgerError> {
    let mut s = String::with_capacity(ZK_ESCROW_ACCOUNT_PREFIX.len() + 64);
    s.push_str(ZK_ESCROW_ACCOUNT_PREFIX);
    s.push_str(&encode_hex(escrow_id));
    AccountId::try_from(s.as_str())
}

/// Wire payload of `SERVE_ESCROW_CREATE` (type `41`, frame byte `0x29`, exact length 48 bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeEscrowCreatePayload {
    pub property_id: PropertyId,
    pub amount: u64,
    pub slot_id: u8,
    pub policy_hash: [u8; 32],
}

impl ServeEscrowCreatePayload {
    pub fn encode_frame(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SERVE_ESCROW_CREATE_FRAME_LEN);
        out.extend_from_slice(b"tl");
        out.push(SERVE_ESCROW_CREATE_FRAME_BYTE);
        out.extend_from_slice(&self.property_id.get().to_be_bytes());
        out.extend_from_slice(&self.amount.to_be_bytes());
        out.push(self.slot_id);
        out.extend_from_slice(&self.policy_hash);
        debug_assert_eq!(out.len(), SERVE_ESCROW_CREATE_FRAME_LEN);
        out
    }

    pub fn decode_frame(raw: &[u8]) -> Result<Self, ZkWireError> {
        if raw.len() < 3 || &raw[..2] != b"tl" || raw[2] != SERVE_ESCROW_CREATE_FRAME_BYTE {
            return Err(ZkWireError::NotZkFrame);
        }
        if raw.len() < SERVE_ESCROW_CREATE_FRAME_LEN {
            return Err(ZkWireError::Truncated);
        }
        if raw.len() > SERVE_ESCROW_CREATE_FRAME_LEN {
            return Err(ZkWireError::TrailingBytes);
        }
        let raw_prop = u32::from_be_bytes(raw[3..7].try_into().expect("4 bytes"));
        let property_id = PropertyId::try_from(raw_prop).map_err(|_| ZkWireError::NotZkFrame)?;
        let amount = u64::from_be_bytes(raw[7..15].try_into().expect("8 bytes"));
        let slot_id = raw[15];
        let policy_hash: [u8; 32] = raw[16..48].try_into().expect("32 bytes");
        if amount == 0 || !is_metered_serve_slot(slot_id) {
            return Err(ZkWireError::NotZkFrame);
        }
        Ok(Self {
            property_id,
            amount,
            slot_id,
            policy_hash,
        })
    }
}

/// Reference to a Slot 0x02 escrow carried in `SERVE_SETTLE`:
/// - `SeqId(u32)` in the 47-byte compact frame (`<= 80 B` legacy-safe, collision-free)
/// - `Full([u8; 32])` in the 75-byte full-ID frame (`<= 80 B` legacy-safe)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscrowIdRef {
    SeqId(u32),
    Full([u8; 32]),
}

/// Wire payload of `SERVE_SETTLE` (type `42`, frame byte `0x2a`, 47 B compact / 75 B full).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeSettlePayload {
    pub escrow_id: EscrowIdRef,
    pub nonce: u64,
    pub bundle_hash: [u8; 32],
}

impl ServeSettlePayload {
    pub fn encode_frame(&self) -> Vec<u8> {
        let cap = match self.escrow_id {
            EscrowIdRef::SeqId(_) => SERVE_SETTLE_COMPACT_FRAME_LEN,
            EscrowIdRef::Full(_) => SERVE_SETTLE_FULL_FRAME_LEN,
        };
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(b"tl");
        out.push(SERVE_SETTLE_FRAME_BYTE);
        match self.escrow_id {
            EscrowIdRef::SeqId(seq_id) => out.extend_from_slice(&seq_id.to_be_bytes()),
            EscrowIdRef::Full(full) => out.extend_from_slice(&full),
        }
        out.extend_from_slice(&self.nonce.to_be_bytes());
        out.extend_from_slice(&self.bundle_hash);
        debug_assert_eq!(out.len(), cap);
        out
    }

    pub fn decode_frame(raw: &[u8]) -> Result<Self, ZkWireError> {
        if raw.len() < 3 || &raw[..2] != b"tl" || raw[2] != SERVE_SETTLE_FRAME_BYTE {
            return Err(ZkWireError::NotZkFrame);
        }
        let (escrow_id, off) = match raw.len() {
            SERVE_SETTLE_COMPACT_FRAME_LEN => {
                let seq_id = u32::from_be_bytes(raw[3..7].try_into().expect("4 bytes"));
                if seq_id == 0 {
                    return Err(ZkWireError::InvalidVaultSeqId);
                }
                (EscrowIdRef::SeqId(seq_id), 7usize)
            }
            SERVE_SETTLE_FULL_FRAME_LEN => {
                let full: [u8; 32] = raw[3..35].try_into().expect("32 bytes");
                (EscrowIdRef::Full(full), 35usize)
            }
            len if len < SERVE_SETTLE_COMPACT_FRAME_LEN => return Err(ZkWireError::Truncated),
            _ => return Err(ZkWireError::TrailingBytes),
        };
        let nonce = u64::from_be_bytes(raw[off..off + 8].try_into().expect("8 bytes"));
        let bundle_hash: [u8; 32] = raw[off + 8..off + 40].try_into().expect("32 bytes");
        if nonce == 0 {
            return Err(ZkWireError::NotZkFrame);
        }
        Ok(Self {
            escrow_id,
            nonce,
            bundle_hash,
        })
    }
}

// ---------------------------------------------------------------------------
// Policy, Commitments, Merkle Proofs, & Settlement Result Types
// ---------------------------------------------------------------------------

/// On-chain-committed FlashProve cryptographic commitments inside `policy.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashProveCommitments {
    /// BLAKE2b model weights commitment ID (64 lowercase hex).
    pub model: [u8; 32],
    /// FlashProve `record.folder_sum(vk_kit_dir)` digest (64 lowercase hex).
    pub vk: [u8; 32],
    /// Optional BLAKE2b safeguard commitment ID (64 lowercase hex).
    pub safeguards: Option<[u8; 32]>,
    /// Optional explicit BLAKE2b-512[:32] lowered plan digest (if omitted, verified from trusted `programs.sums`).
    pub plan: Option<[u8; 32]>,
}

/// Canonical serving policy pinned on-chain by `policy_hash = sha256(canonical_policy_json)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot02Policy {
    pub slot_id: u8,
    pub flashprove_commitments: FlashProveCommitments,
    pub rate_per_token: u64,
    pub max_tokens_per_claim: u64,
    pub authorized_prompt_root: [u8; 32],
    /// Fixed payout address (`Some`), or `None` for dynamic per-request payout bound inside the prompt Merkle leaf.
    pub provider_address: Option<AccountId>,
    /// Explicit regtest-only opt-in for FlashProve toy plans (`false` by default; forbidden on Mainnet).
    pub allow_toy_regtest: bool,
}

impl Slot02Policy {
    /// Serializes a deterministic canonical JSON representation whose SHA-256 equals `policy_hash`.
    pub fn to_canonical_json(&self) -> String {
        let mut out = String::from("{");
        out.push_str("\"allow_toy_regtest\":");
        out.push_str(if self.allow_toy_regtest {
            "true"
        } else {
            "false"
        });
        out.push_str(",\"authorized_prompt_root\":\"");
        out.push_str(&encode_hex(&self.authorized_prompt_root));
        out.push_str("\",\"flashprove_commitments\":{\"model\":\"");
        out.push_str(&encode_hex(&self.flashprove_commitments.model));
        out.push('"');
        if let Some(plan) = &self.flashprove_commitments.plan {
            out.push_str(",\"plan\":\"");
            out.push_str(&encode_hex(plan));
            out.push('"');
        }
        if let Some(sg) = &self.flashprove_commitments.safeguards {
            out.push_str(",\"safeguards\":\"");
            out.push_str(&encode_hex(sg));
            out.push('"');
        }
        out.push_str(",\"vk\":\"");
        out.push_str(&encode_hex(&self.flashprove_commitments.vk));
        out.push_str("\"},\"max_tokens_per_claim\":");
        out.push_str(&self.max_tokens_per_claim.to_string());
        out.push_str(",\"provider_address\":");
        match &self.provider_address {
            Some(addr) => {
                out.push('"');
                out.push_str(addr.as_str());
                out.push('"');
            }
            None => out.push_str("null"),
        }
        out.push_str(",\"rate_per_token\":");
        out.push_str(&self.rate_per_token.to_string());
        out.push_str(",\"slot_id\":");
        out.push_str(&self.slot_id.to_string());
        out.push('}');
        out
    }

    pub fn policy_hash(&self) -> [u8; 32] {
        sha256(self.to_canonical_json().as_bytes())
    }

    /// Parses a `policy.json` payload and validates all structural invariants.
    pub fn parse_json(bytes: &[u8]) -> Result<Self, Slot02Reject> {
        let text = core::str::from_utf8(bytes).map_err(|_| Slot02Reject::MalformedPolicy)?;
        let val = parse_json(text).map_err(|_| Slot02Reject::MalformedPolicy)?;
        let obj = val.as_object().ok_or(Slot02Reject::MalformedPolicy)?;

        let slot_id_u64 = obj
            .get("slot_id")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot02Reject::MalformedPolicy)?;
        let slot_id = u8::try_from(slot_id_u64).map_err(|_| Slot02Reject::InvalidSlot)?;
        if slot_id != SLOT02_ID {
            return Err(Slot02Reject::InvalidSlot);
        }

        let rate_per_token = obj
            .get("rate_per_token")
            .and_then(JsonValue::as_u64)
            .filter(|&v| v > 0)
            .ok_or(Slot02Reject::MalformedPolicy)?;
        let max_tokens_per_claim = obj
            .get("max_tokens_per_claim")
            .and_then(JsonValue::as_u64)
            .filter(|&v| v > 0)
            .ok_or(Slot02Reject::MalformedPolicy)?;
        let authorized_prompt_root = obj
            .get("authorized_prompt_root")
            .and_then(JsonValue::as_str)
            .and_then(decode_hex_32)
            .ok_or(Slot02Reject::MalformedPolicy)?;

        let provider_address = match obj.get("provider_address") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => {
                let acc = AccountId::try_from(s.as_str())
                    .map_err(|_| Slot02Reject::InvalidPayoutAddress)?;
                if acc.as_str().starts_with('~') {
                    return Err(Slot02Reject::InvalidPayoutAddress);
                }
                Some(acc)
            }
            Some(_) => return Err(Slot02Reject::MalformedPolicy),
        };

        let allow_toy_regtest = match obj.get("allow_toy_regtest") {
            None => false,
            Some(JsonValue::Bool(b)) => *b,
            Some(_) => return Err(Slot02Reject::MalformedPolicy),
        };

        let comm = obj
            .get("flashprove_commitments")
            .and_then(JsonValue::as_object)
            .ok_or(Slot02Reject::MalformedPolicy)?;
        let model = comm
            .get("model")
            .or_else(|| comm.get("weights"))
            .and_then(JsonValue::as_str)
            .and_then(decode_hex_32)
            .ok_or(Slot02Reject::MalformedPolicy)?;
        let vk = comm
            .get("vk")
            .or_else(|| comm.get("kit"))
            .and_then(JsonValue::as_str)
            .and_then(decode_hex_32)
            .ok_or(Slot02Reject::MalformedPolicy)?;
        let safeguards = match comm.get("safeguards").or_else(|| comm.get("safeguard")) {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => {
                Some(decode_hex_32(s).ok_or(Slot02Reject::MalformedPolicy)?)
            }
            Some(_) => return Err(Slot02Reject::MalformedPolicy),
        };
        let plan = match comm.get("plan") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => {
                Some(decode_hex_32(s).ok_or(Slot02Reject::MalformedPolicy)?)
            }
            Some(_) => return Err(Slot02Reject::MalformedPolicy),
        };

        Ok(Self {
            slot_id,
            flashprove_commitments: FlashProveCommitments {
                model,
                vk,
                safeguards,
                plan,
            },
            rate_per_token,
            max_tokens_per_claim,
            authorized_prompt_root,
            provider_address,
            allow_toy_regtest,
        })
    }
}

/// One sibling step in a SHA-256 Merkle inclusion proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MerkleProofStep {
    pub sibling: [u8; 32],
    /// `true` when `sibling` sits on the right (`H(current || sibling)`), `false` on the left.
    pub is_right: bool,
}

/// Canonical prompt hash: `sha256("TL-SLOT02-PROMPT-V1\0" || len_u32_be || tokens_u32_be...)`.
pub fn compute_prompt_hash(prompt_tokens: &[u32]) -> [u8; 32] {
    let mut buf = Vec::with_capacity(SLOT02_PROMPT_DOMAIN.len() + 4 + prompt_tokens.len() * 4);
    buf.extend_from_slice(SLOT02_PROMPT_DOMAIN);
    buf.extend_from_slice(&(prompt_tokens.len() as u32).to_be_bytes());
    for &t in prompt_tokens {
        buf.extend_from_slice(&t.to_be_bytes());
    }
    sha256(&buf)
}

/// Canonical Merkle leaf for an authorized prompt (optionally binding a dynamic provider address).
pub fn compute_prompt_leaf(
    prompt_hash: &[u8; 32],
    dynamic_provider: Option<&AccountId>,
) -> [u8; 32] {
    let mut buf = Vec::with_capacity(SLOT02_PROMPT_LEAF_DOMAIN.len() + 32 + 96);
    buf.extend_from_slice(SLOT02_PROMPT_LEAF_DOMAIN);
    buf.extend_from_slice(prompt_hash);
    if let Some(addr) = dynamic_provider {
        buf.push(0x00);
        buf.extend_from_slice(addr.as_str().as_bytes());
    }
    sha256(&buf)
}

/// Canonical Merkle parent node: `sha256("TL-SLOT02-NODE-V1\0" || left || right)`.
pub fn compute_merkle_node(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    const N: usize = SLOT02_MERKLE_NODE_DOMAIN.len();
    let mut buf = [0u8; N + 64];
    buf[..N].copy_from_slice(SLOT02_MERKLE_NODE_DOMAIN);
    buf[N..N + 32].copy_from_slice(left);
    buf[N + 32..N + 64].copy_from_slice(right);
    sha256(&buf)
}

/// Builds a binary SHA-256 Merkle root and inclusion proofs for a non-empty leaf slice.
/// Odd levels duplicate the rightmost node deterministically.
pub fn build_merkle_tree(leaves: &[[u8; 32]]) -> Option<([u8; 32], Vec<Vec<MerkleProofStep>>)> {
    if leaves.is_empty() {
        return None;
    }
    let mut levels: Vec<Vec<[u8; 32]>> = vec![leaves.to_vec()];
    while levels.last().expect("nonempty").len() > 1 {
        let cur = levels.last().expect("nonempty");
        let mut next = Vec::with_capacity(cur.len().div_ceil(2));
        let mut i = 0;
        while i < cur.len() {
            let left = cur[i];
            let right = if i + 1 < cur.len() { cur[i + 1] } else { left };
            next.push(compute_merkle_node(&left, &right));
            i += 2;
        }
        levels.push(next);
    }
    let root = levels.last().expect("nonempty")[0];
    let mut proofs = Vec::with_capacity(leaves.len());
    for leaf_idx in 0..leaves.len() {
        let mut proof = Vec::with_capacity(levels.len().saturating_sub(1));
        let mut idx = leaf_idx;
        for level in &levels[..levels.len() - 1] {
            let is_right = idx.is_multiple_of(2);
            let sib_idx = if is_right {
                (idx + 1).min(level.len() - 1)
            } else {
                idx - 1
            };
            proof.push(MerkleProofStep {
                sibling: level[sib_idx],
                is_right,
            });
            idx /= 2;
        }
        proofs.push(proof);
    }
    Some((root, proofs))
}

/// Verifies a SHA-256 Merkle inclusion proof for `leaf` against `expected_root`.
pub fn verify_merkle_proof(
    leaf: &[u8; 32],
    proof: &[MerkleProofStep],
    expected_root: &[u8; 32],
) -> bool {
    if proof.len() > MAX_SLOT02_MERKLE_DEPTH {
        return false;
    }
    let mut cur = *leaf;
    for step in proof {
        cur = if step.is_right {
            compute_merkle_node(&cur, &step.sibling)
        } else {
            compute_merkle_node(&step.sibling, &cur)
        };
    }
    cur == *expected_root
}

/// Deterministic canonical request digest preventing double-billing of a verified request
/// across batches or nonces.
pub fn compute_request_digest(
    number: u64,
    prompt: &[u32],
    reply: &[u32],
    seed: &[u8; 32],
    temperature: u32,
) -> [u8; 32] {
    let mut buf = Vec::with_capacity(
        SLOT02_REQUEST_DIGEST_DOMAIN.len()
            + 8
            + 4
            + prompt.len() * 4
            + 4
            + reply.len() * 4
            + 32
            + 4,
    );
    buf.extend_from_slice(SLOT02_REQUEST_DIGEST_DOMAIN);
    buf.extend_from_slice(&number.to_be_bytes());
    buf.extend_from_slice(&(prompt.len() as u32).to_be_bytes());
    for &t in prompt {
        buf.extend_from_slice(&t.to_be_bytes());
    }
    buf.extend_from_slice(&(reply.len() as u32).to_be_bytes());
    for &t in reply {
        buf.extend_from_slice(&t.to_be_bytes());
    }
    buf.extend_from_slice(seed);
    buf.extend_from_slice(&temperature.to_be_bytes());
    sha256(&buf)
}

/// A single aggregated payout leg resulting from a verified Slot 0x02 settlement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot02Payout {
    pub address: AccountId,
    pub amount: u64,
}

/// Consensus-authoritative request handed to `ZkVerifier::verify_slot02`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot02VerifyRequest {
    pub escrow_seq_id: u32,
    pub escrow_id: [u8; 32],
    pub property_id: PropertyId,
    pub escrow_balance: u64,
    pub nonce: u64,
    pub policy_hash: [u8; 32],
    pub bundle_hash: [u8; 32],
    pub spent_request_hashes: BTreeSet<[u8; 32]>,
}

/// Verified Slot 0x02 settlement outcome returned by `ZkVerifier::verify_slot02`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot02Settlement {
    pub verified_reply_tokens: u64,
    pub total_payout: u64,
    pub payouts: Vec<Slot02Payout>,
    pub request_digests: Vec<[u8; 32]>,
    pub verify_ms: u64,
}

/// Deterministic, typed rejection causes for Slot 0x02 verification.
/// Every failure is a zero-mutation consensus no-op (never panics on untrusted input).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot02Reject {
    VerifierUnavailable,
    MissingPolicy,
    PolicyHashMismatch,
    MalformedPolicy,
    InvalidSlot,
    ToyModeForbidden,
    MissingTrustedVk,
    TrustedVkMismatch,
    MissingTrustedPlan,
    TrustedPlanMismatch,
    MissingBundle,
    BundleHashMismatch,
    MalformedManifest,
    BundleFileDigestMismatch,
    UnsafeBundlePath,
    EmptyBatch,
    BatchTooLarge,
    UnauthorizedPrompt,
    DuplicateRequestInBatch,
    RequestAlreadySpent,
    InvalidPayoutAddress,
    ZeroVerifiedTokens,
    TokenLimitExceeded,
    PayoutOverflow,
    InsufficientEscrowBalance,
    VerifierBinaryMismatch,
    VerifierSpawnFailed,
    VerifierTimeout,
    VerifierRejected,
    VerifierReplyNotPassed,
    VerifierOutputMismatch,
    ReceiptTooLarge,
    WrongNetwork,
    UnsupportedPolicyVersion,
}

impl Slot02Reject {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::VerifierUnavailable => "verifier_unavailable",
            Self::MissingPolicy => "missing_policy",
            Self::PolicyHashMismatch => "policy_hash_mismatch",
            Self::MalformedPolicy => "malformed_policy",
            Self::InvalidSlot => "invalid_slot",
            Self::ToyModeForbidden => "toy_mode_forbidden",
            Self::MissingTrustedVk => "missing_trusted_vk",
            Self::TrustedVkMismatch => "trusted_vk_mismatch",
            Self::MissingTrustedPlan => "missing_trusted_plan",
            Self::TrustedPlanMismatch => "trusted_plan_mismatch",
            Self::MissingBundle => "missing_bundle",
            Self::BundleHashMismatch => "bundle_hash_mismatch",
            Self::MalformedManifest => "malformed_manifest",
            Self::BundleFileDigestMismatch => "bundle_file_digest_mismatch",
            Self::UnsafeBundlePath => "unsafe_bundle_path",
            Self::EmptyBatch => "empty_batch",
            Self::BatchTooLarge => "batch_too_large",
            Self::UnauthorizedPrompt => "unauthorized_prompt",
            Self::DuplicateRequestInBatch => "duplicate_request_in_batch",
            Self::RequestAlreadySpent => "request_already_spent",
            Self::InvalidPayoutAddress => "invalid_payout_address",
            Self::ZeroVerifiedTokens => "zero_verified_tokens",
            Self::TokenLimitExceeded => "token_limit_exceeded",
            Self::PayoutOverflow => "payout_overflow",
            Self::InsufficientEscrowBalance => "insufficient_escrow_balance",
            Self::VerifierBinaryMismatch => "verifier_binary_mismatch",
            Self::VerifierSpawnFailed => "verifier_spawn_failed",
            Self::VerifierTimeout => "verifier_timeout",
            Self::VerifierRejected => "verifier_rejected",
            Self::VerifierReplyNotPassed => "verifier_reply_not_passed",
            Self::VerifierOutputMismatch => "verifier_output_mismatch",
            Self::ReceiptTooLarge => "receipt_too_large",
            Self::WrongNetwork => "wrong_network",
            Self::UnsupportedPolicyVersion => "unsupported_policy_version",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        let all = [
            Self::VerifierUnavailable,
            Self::MissingPolicy,
            Self::PolicyHashMismatch,
            Self::MalformedPolicy,
            Self::InvalidSlot,
            Self::ToyModeForbidden,
            Self::MissingTrustedVk,
            Self::TrustedVkMismatch,
            Self::MissingTrustedPlan,
            Self::TrustedPlanMismatch,
            Self::MissingBundle,
            Self::BundleHashMismatch,
            Self::MalformedManifest,
            Self::BundleFileDigestMismatch,
            Self::UnsafeBundlePath,
            Self::EmptyBatch,
            Self::BatchTooLarge,
            Self::UnauthorizedPrompt,
            Self::DuplicateRequestInBatch,
            Self::RequestAlreadySpent,
            Self::InvalidPayoutAddress,
            Self::ZeroVerifiedTokens,
            Self::TokenLimitExceeded,
            Self::PayoutOverflow,
            Self::InsufficientEscrowBalance,
            Self::VerifierBinaryMismatch,
            Self::VerifierSpawnFailed,
            Self::VerifierTimeout,
            Self::VerifierRejected,
            Self::VerifierReplyNotPassed,
            Self::VerifierOutputMismatch,
            Self::ReceiptTooLarge,
            Self::WrongNetwork,
            Self::UnsupportedPolicyVersion,
        ];
        all.into_iter().find(|r| r.tag() == tag)
    }
}

impl core::fmt::Display for Slot02Reject {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.tag())
    }
}

impl std::error::Error for Slot02Reject {}

/// Formats the canonical receipt reason for `SERVE_ESCROW_CREATE`.
pub fn slot02_reason_escrow_created(escrow_id: &[u8; 32]) -> String {
    let mut s = String::with_capacity(ZK_SLOT02_ESCROW_CREATED_PREFIX.len() + 64);
    s.push_str(ZK_SLOT02_ESCROW_CREATED_PREFIX);
    s.push_str(&encode_hex(escrow_id));
    s
}

/// Formats the canonical receipt reason for a rejected `SERVE_SETTLE`.
pub fn slot02_reason_rejected(reject: Slot02Reject) -> String {
    format!("{ZK_SLOT02_REJECTED_PREFIX}{}", reject.tag())
}

/// Encodes a verified Slot 0x02 settlement into a canonical ASCII receipt reason fitting within
/// `MAX_SOURCE_REASON_BYTES`, enabling zero-cost deterministic replay via `RecordedZkVerifier`.
///
/// Format:
/// `zk:slot02:settled:<tokens>;<total_payout>;<addr_len>:<addr>=<amt>[,...]|<req_hex>[,...]`
pub fn encode_slot02_settled_reason(settlement: &Slot02Settlement) -> Result<String, Slot02Reject> {
    if settlement.verified_reply_tokens == 0
        || settlement.total_payout == 0
        || settlement.payouts.is_empty()
        || settlement.request_digests.is_empty()
    {
        return Err(Slot02Reject::ZeroVerifiedTokens);
    }
    let mut payouts = settlement.payouts.clone();
    payouts.sort_by(|a, b| a.address.as_str().cmp(b.address.as_str()));
    let mut digests = settlement.request_digests.clone();
    digests.sort();
    digests.dedup();
    if digests.len() != settlement.request_digests.len() {
        return Err(Slot02Reject::DuplicateRequestInBatch);
    }

    let mut out = format!(
        "{ZK_SLOT02_SETTLED_PREFIX}{};{};",
        settlement.verified_reply_tokens, settlement.total_payout
    );
    for (idx, p) in payouts.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&p.address.as_str().len().to_string());
        out.push(':');
        out.push_str(p.address.as_str());
        out.push('=');
        out.push_str(&p.amount.to_string());
    }
    out.push('|');
    for (idx, d) in digests.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&encode_hex(d));
    }
    if out.len() > MAX_SOURCE_REASON_BYTES {
        return Err(Slot02Reject::ReceiptTooLarge);
    }
    Ok(out)
}

/// Decodes a canonical `zk:slot02:settled:...` receipt reason for deterministic replay.
pub fn decode_slot02_settled_reason(reason: &str) -> Option<Slot02Settlement> {
    let body = reason.strip_prefix(ZK_SLOT02_SETTLED_PREFIX)?;
    let (head, digests_str) = body.split_once('|')?;
    let mut parts = head.splitn(3, ';');
    let tokens: u64 = parts.next()?.parse().ok()?;
    let total_payout: u64 = parts.next()?.parse().ok()?;
    let payouts_str = parts.next()?;
    if tokens == 0 || total_payout == 0 || payouts_str.is_empty() || digests_str.is_empty() {
        return None;
    }

    let mut payouts = Vec::new();
    let bytes = payouts_str.as_bytes();
    let mut pos = 0usize;
    let mut sum = 0u64;
    while pos < bytes.len() {
        if pos > 0 {
            if bytes[pos] != b',' {
                return None;
            }
            pos += 1;
        }
        let colon_rel = bytes[pos..].iter().position(|&b| b == b':')?;
        let len_str = core::str::from_utf8(&bytes[pos..pos + colon_rel]).ok()?;
        let addr_len: usize = len_str.parse().ok()?;
        pos += colon_rel + 1;
        let addr_end = pos.checked_add(addr_len)?;
        let addr_str = core::str::from_utf8(bytes.get(pos..addr_end)?).ok()?;
        let address = AccountId::try_from(addr_str).ok()?;
        if address.as_str().starts_with('~') {
            return None;
        }
        pos = addr_end;
        if bytes.get(pos) != Some(&b'=') {
            return None;
        }
        pos += 1;
        let amt_end = bytes[pos..]
            .iter()
            .position(|&b| b == b',')
            .map_or(bytes.len(), |rel| pos + rel);
        let amt_str = core::str::from_utf8(&bytes[pos..amt_end]).ok()?;
        let amount: u64 = amt_str.parse().ok()?;
        if amount == 0 {
            return None;
        }
        sum = sum.checked_add(amount)?;
        payouts.push(Slot02Payout { address, amount });
        pos = amt_end;
    }
    if sum != total_payout {
        return None;
    }

    let mut request_digests = Vec::new();
    for item in digests_str.split(',') {
        request_digests.push(decode_hex_32(item)?);
    }
    if request_digests.is_empty() {
        return None;
    }
    Some(Slot02Settlement {
        verified_reply_tokens: tokens,
        total_payout,
        payouts,
        request_digests,
        verify_ms: 0,
    })
}

// ---------------------------------------------------------------------------
// Bundle Manifest Parsing & File Verification
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleRequestEntry {
    pub number: u64,
    pub prompt: Vec<u32>,
    pub reply: Vec<u32>,
    pub seed: [u8; 32],
    pub temperature: u32,
    pub limit: Option<u64>,
    pub ending: Option<String>,
    pub stops: Option<Vec<u32>>,
    pub merkle_proof: Vec<MerkleProofStep>,
    pub provider_address: Option<AccountId>,
}

impl BundleRequestEntry {
    pub fn request_digest(&self) -> [u8; 32] {
        compute_request_digest(
            self.number,
            &self.prompt,
            &self.reply,
            &self.seed,
            self.temperature,
        )
    }

    pub fn prompt_hash(&self) -> [u8; 32] {
        compute_prompt_hash(&self.prompt)
    }

    /// Formats a single JSONL line accepted by FlashProve's `proved/out/fv verify` (`requests=`).
    pub fn to_fv_request_jsonl_line(&self) -> String {
        let mut s = String::from("{");
        s.push_str("\"number\":");
        s.push_str(&self.number.to_string());
        s.push_str(",\"prompt\":[");
        for (i, t) in self.prompt.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&t.to_string());
        }
        s.push_str("],\"reply\":[");
        for (i, t) in self.reply.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&t.to_string());
        }
        s.push_str("],\"seed\":\"");
        s.push_str(&encode_hex(&self.seed));
        s.push_str("\",\"temperature\":");
        s.push_str(&self.temperature.to_string());
        if let Some(lim) = self.limit {
            s.push_str(",\"limit\":");
            s.push_str(&lim.to_string());
        }
        if let Some(ref ending) = self.ending {
            s.push_str(",\"ending\":\"");
            s.push_str(ending);
            s.push('"');
        }
        if let Some(ref stops) = self.stops {
            s.push_str(",\"stops\":[");
            for (i, t) in stops.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                s.push_str(&t.to_string());
            }
            s.push(']');
        }
        s.push('}');
        s
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleManifest {
    pub files: BTreeMap<String, [u8; 32]>,
    pub requests: Vec<BundleRequestEntry>,
}

impl BundleManifest {
    pub fn parse_json(bytes: &[u8]) -> Result<Self, Slot02Reject> {
        let text = core::str::from_utf8(bytes).map_err(|_| Slot02Reject::MalformedManifest)?;
        let val = parse_json(text).map_err(|_| Slot02Reject::MalformedManifest)?;
        let obj = val.as_object().ok_or(Slot02Reject::MalformedManifest)?;

        let files_obj = obj
            .get("files")
            .and_then(JsonValue::as_object)
            .ok_or(Slot02Reject::MalformedManifest)?;
        let mut files = BTreeMap::new();
        for (rel, digest_val) in files_obj {
            validate_safe_rel_path(rel)?;
            let digest = digest_val
                .as_str()
                .and_then(decode_hex_32)
                .ok_or(Slot02Reject::MalformedManifest)?;
            files.insert(rel.clone(), digest);
        }

        let req_arr = obj
            .get("requests")
            .and_then(JsonValue::as_array)
            .ok_or(Slot02Reject::MalformedManifest)?;
        if req_arr.is_empty() {
            return Err(Slot02Reject::EmptyBatch);
        }
        if req_arr.len() > MAX_SLOT02_BATCH_REQUESTS {
            return Err(Slot02Reject::BatchTooLarge);
        }

        let mut requests = Vec::with_capacity(req_arr.len());
        for item in req_arr {
            let r = item.as_object().ok_or(Slot02Reject::MalformedManifest)?;
            let number = r
                .get("number")
                .and_then(JsonValue::as_u64)
                .ok_or(Slot02Reject::MalformedManifest)?;
            let prompt = parse_u32_array(
                r.get("prompt")
                    .and_then(JsonValue::as_array)
                    .ok_or(Slot02Reject::MalformedManifest)?,
            )?;
            let reply = parse_u32_array(
                r.get("reply")
                    .and_then(JsonValue::as_array)
                    .ok_or(Slot02Reject::MalformedManifest)?,
            )?;
            if prompt.is_empty() || reply.is_empty() {
                return Err(Slot02Reject::MalformedManifest);
            }
            let seed = r
                .get("seed")
                .and_then(JsonValue::as_str)
                .and_then(decode_hex_32)
                .ok_or(Slot02Reject::MalformedManifest)?;
            let temp_u64 = r
                .get("temperature")
                .and_then(JsonValue::as_u64)
                .ok_or(Slot02Reject::MalformedManifest)?;
            let temperature =
                u32::try_from(temp_u64).map_err(|_| Slot02Reject::MalformedManifest)?;
            let limit = match r.get("limit") {
                None | Some(JsonValue::Null) => None,
                Some(v) => Some(v.as_u64().ok_or(Slot02Reject::MalformedManifest)?),
            };
            let ending = match r.get("ending") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::String(s)) => {
                    if !matches!(s.as_str(), "finished" | "closed" | "cut at length") {
                        return Err(Slot02Reject::MalformedManifest);
                    }
                    Some(s.clone())
                }
                Some(_) => return Err(Slot02Reject::MalformedManifest),
            };
            let stops = match r.get("stops") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::Array(arr)) => Some(parse_u32_array(arr)?),
                Some(_) => return Err(Slot02Reject::MalformedManifest),
            };
            let mp_arr = r
                .get("merkle_proof")
                .and_then(JsonValue::as_array)
                .ok_or(Slot02Reject::MalformedManifest)?;
            if mp_arr.len() > MAX_SLOT02_MERKLE_DEPTH {
                return Err(Slot02Reject::UnauthorizedPrompt);
            }
            let mut merkle_proof = Vec::with_capacity(mp_arr.len());
            for step in mp_arr {
                let so = step.as_object().ok_or(Slot02Reject::MalformedManifest)?;
                let sibling = so
                    .get("sibling")
                    .and_then(JsonValue::as_str)
                    .and_then(decode_hex_32)
                    .ok_or(Slot02Reject::MalformedManifest)?;
                let is_right = match so.get("is_right") {
                    Some(JsonValue::Bool(b)) => *b,
                    _ => return Err(Slot02Reject::MalformedManifest),
                };
                merkle_proof.push(MerkleProofStep { sibling, is_right });
            }
            let provider_address = match r.get("provider_address") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::String(s)) => {
                    let acc = AccountId::try_from(s.as_str())
                        .map_err(|_| Slot02Reject::InvalidPayoutAddress)?;
                    if acc.as_str().starts_with('~') {
                        return Err(Slot02Reject::InvalidPayoutAddress);
                    }
                    Some(acc)
                }
                Some(_) => return Err(Slot02Reject::MalformedManifest),
            };
            requests.push(BundleRequestEntry {
                number,
                prompt,
                reply,
                seed,
                temperature,
                limit,
                ending,
                stops,
                merkle_proof,
                provider_address,
            });
        }
        Ok(Self { files, requests })
    }
}

pub(crate) fn parse_u32_array(arr: &[JsonValue]) -> Result<Vec<u32>, Slot02Reject> {
    let mut out = Vec::with_capacity(arr.len());
    for v in arr {
        let n = v.as_u64().ok_or(Slot02Reject::MalformedManifest)?;
        out.push(u32::try_from(n).map_err(|_| Slot02Reject::MalformedManifest)?);
    }
    Ok(out)
}

pub(crate) fn validate_safe_rel_path(rel: &str) -> Result<(), Slot02Reject> {
    if rel.is_empty() || rel.len() > 256 || rel.starts_with('/') || rel.contains('\\') {
        return Err(Slot02Reject::UnsafeBundlePath);
    }
    let p = Path::new(rel);
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or(Slot02Reject::UnsafeBundlePath)?;
                if s.is_empty() || s.starts_with('.') {
                    return Err(Slot02Reject::UnsafeBundlePath);
                }
            }
            _ => return Err(Slot02Reject::UnsafeBundlePath),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Trusted FlashProve VK Facts, Plan Resolution, & Output Verdict Parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrustedVkFacts {
    program: [u8; 32],
    filler: Option<FillerSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FillerSpec {
    prompt: Vec<u32>,
    reply: Vec<u32>,
    seed: [u8; 32],
    temperature: u32,
}

impl FillerSpec {
    fn matches_request(&self, req: &BundleRequestEntry) -> bool {
        req.prompt == self.prompt
            && req.reply == self.reply
            && req.seed == self.seed
            && req.temperature == self.temperature
    }
}

fn parse_trusted_vk_facts(facts_bytes: &[u8]) -> Result<TrustedVkFacts, Slot02Reject> {
    let text = core::str::from_utf8(facts_bytes).map_err(|_| Slot02Reject::TrustedVkMismatch)?;
    let val = parse_json(text).map_err(|_| Slot02Reject::TrustedVkMismatch)?;
    let obj = val.as_object().ok_or(Slot02Reject::TrustedVkMismatch)?;
    let program = obj
        .get("program")
        .and_then(JsonValue::as_str)
        .and_then(decode_hex_32)
        .ok_or(Slot02Reject::TrustedVkMismatch)?;
    let filler = match obj.get("filler") {
        None | Some(JsonValue::Null) => None,
        Some(fval) => {
            let fo = fval.as_object().ok_or(Slot02Reject::TrustedVkMismatch)?;
            let prompt = parse_u32_array(
                fo.get("prompt")
                    .and_then(JsonValue::as_array)
                    .ok_or(Slot02Reject::TrustedVkMismatch)?,
            )
            .map_err(|_| Slot02Reject::TrustedVkMismatch)?;
            let reply = parse_u32_array(
                fo.get("reply")
                    .and_then(JsonValue::as_array)
                    .ok_or(Slot02Reject::TrustedVkMismatch)?,
            )
            .map_err(|_| Slot02Reject::TrustedVkMismatch)?;
            let seed = fo
                .get("seed")
                .and_then(JsonValue::as_str)
                .and_then(decode_hex_32)
                .ok_or(Slot02Reject::TrustedVkMismatch)?;
            let temp = u32::try_from(
                fo.get("temperature")
                    .and_then(JsonValue::as_u64)
                    .ok_or(Slot02Reject::TrustedVkMismatch)?,
            )
            .map_err(|_| Slot02Reject::TrustedVkMismatch)?;
            Some(FillerSpec {
                prompt,
                reply,
                seed,
                temperature: temp,
            })
        }
    };
    Ok(TrustedVkFacts { program, filler })
}

/// Resolves the pinned BLAKE2b plan digest for `program_hex` from FlashProve's trusted
/// `programs.sums` file (format: `<plan_hex> plan <name> <room> <program_hex>`).
fn lookup_trusted_plan_in_sums(
    sums_path: &Path,
    program_hex: &str,
) -> Result<[u8; 32], Slot02Reject> {
    let bytes = read_bounded_regular_file(sums_path, MAX_SLOT02_MANIFEST_BYTES)
        .map_err(|_| Slot02Reject::MissingTrustedPlan)?;
    let text = core::str::from_utf8(&bytes).map_err(|_| Slot02Reject::TrustedPlanMismatch)?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = trimmed.split_whitespace().collect();
        if cols.len() >= 5 && cols[1] == "plan" && cols[4] == program_hex {
            return decode_hex_32(cols[0]).ok_or(Slot02Reject::TrustedPlanMismatch);
        }
    }
    Err(Slot02Reject::MissingTrustedPlan)
}

/// Parsed per-request verdict line printed by `proved/out/fv verify`:
/// `slot <u32>: YES, m <u64>, G <u64>, K <u64>, E <u64>, passed|NOT PASSED..., bits <u64>`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FvSlotVerdict {
    pub slot: u64,
    pub reply_tokens: u64,
    pub score_g: u64,
    pub score_k: u64,
    pub score_e: u64,
    pub passed: bool,
    pub bits: u64,
}

/// Parsed summary verdict printed by `proved/out/fv verify`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FvParsedVerdict {
    pub slots: BTreeMap<u64, FvSlotVerdict>,
    pub total_clients: usize,
    pub passed_clients: usize,
    pub veiled_slots: usize,
    pub is_toy: bool,
}

/// Strictly parses `proved/out/fv verify` stdout. Rejects any malformed, missing, or partial output.
pub fn parse_fv_verify_stdout(stdout: &str) -> Result<FvParsedVerdict, Slot02Reject> {
    let mut slots = BTreeMap::new();
    let mut summary: Option<(usize, usize, usize, bool)> = None;

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.starts_with("NO:") {
            return Err(Slot02Reject::VerifierRejected);
        }
        if line.starts_with("NO VERDICT:") {
            return Err(Slot02Reject::VerifierOutputMismatch);
        }
        if let Some(rest) = line.strip_prefix("slot ") {
            let (slot_str, after_colon) = rest
                .split_once(": YES, ")
                .ok_or(Slot02Reject::VerifierOutputMismatch)?;
            let slot: u64 = slot_str
                .parse()
                .map_err(|_| Slot02Reject::VerifierOutputMismatch)?;
            let fields: Vec<&str> = after_colon.split(", ").collect();
            if fields.len() < 6 {
                return Err(Slot02Reject::VerifierOutputMismatch);
            }
            let reply_tokens: u64 = fields[0]
                .strip_prefix("m ")
                .ok_or(Slot02Reject::VerifierOutputMismatch)?
                .parse()
                .map_err(|_| Slot02Reject::VerifierOutputMismatch)?;
            let score_g: u64 = fields[1]
                .strip_prefix("G ")
                .ok_or(Slot02Reject::VerifierOutputMismatch)?
                .parse()
                .map_err(|_| Slot02Reject::VerifierOutputMismatch)?;
            let score_k: u64 = fields[2]
                .strip_prefix("K ")
                .ok_or(Slot02Reject::VerifierOutputMismatch)?
                .parse()
                .map_err(|_| Slot02Reject::VerifierOutputMismatch)?;
            let score_e: u64 = fields[3]
                .strip_prefix("E ")
                .ok_or(Slot02Reject::VerifierOutputMismatch)?
                .parse()
                .map_err(|_| Slot02Reject::VerifierOutputMismatch)?;
            let passed = match fields[4] {
                "passed" => true,
                "NOT PASSED" => false,
                _ => return Err(Slot02Reject::VerifierOutputMismatch),
            };
            let bits_field = fields.last().ok_or(Slot02Reject::VerifierOutputMismatch)?;
            let bits: u64 = bits_field
                .strip_prefix("bits ")
                .ok_or(Slot02Reject::VerifierOutputMismatch)?
                .parse()
                .map_err(|_| Slot02Reject::VerifierOutputMismatch)?;
            if slots
                .insert(
                    slot,
                    FvSlotVerdict {
                        slot,
                        reply_tokens,
                        score_g,
                        score_k,
                        score_e,
                        passed,
                        bits,
                    },
                )
                .is_some()
            {
                return Err(Slot02Reject::VerifierOutputMismatch);
            }
        } else if let Some(rest) = line.strip_prefix("YES: ") {
            // "YES: <N> clients, of which <P> passed, and <V> slots without texts[, on a toy...]. ..."
            let (clients_str, r1) = rest
                .split_once(" clients, of which ")
                .ok_or(Slot02Reject::VerifierOutputMismatch)?;
            let (passed_str, r2) = r1
                .split_once(" passed, and ")
                .ok_or(Slot02Reject::VerifierOutputMismatch)?;
            let (veiled_str, tail) = r2
                .split_once(" slots without texts")
                .ok_or(Slot02Reject::VerifierOutputMismatch)?;
            let total_clients: usize = clients_str
                .parse()
                .map_err(|_| Slot02Reject::VerifierOutputMismatch)?;
            let passed_clients: usize = passed_str
                .parse()
                .map_err(|_| Slot02Reject::VerifierOutputMismatch)?;
            let veiled_slots: usize = veiled_str
                .parse()
                .map_err(|_| Slot02Reject::VerifierOutputMismatch)?;
            let is_toy = tail.contains("on a toy");
            summary = Some((total_clients, passed_clients, veiled_slots, is_toy));
        }
    }

    let (total_clients, passed_clients, veiled_slots, is_toy) =
        summary.ok_or(Slot02Reject::VerifierOutputMismatch)?;
    Ok(FvParsedVerdict {
        slots,
        total_clients,
        passed_clients,
        veiled_slots,
        is_toy,
    })
}

// ---------------------------------------------------------------------------
// Subprocess FlashProve Verifier (Isolated, Env-Cleared, Weight-Free)
// ---------------------------------------------------------------------------

/// Configuration for TradeLayer's native Slot 0x02 Aeneas-verified FlashProve verifier.
#[derive(Debug, Clone)]
pub struct FlashProveVerifierConfig {
    /// Path to compiled `proved/out/fv` binary (never `verifier/` unproved tool).
    pub fv_bin: PathBuf,
    /// Optional SHA-256 pin of `fv_bin` (e.g., matching FlashProve `SUMS`).
    pub expected_fv_sha256: Option<[u8; 32]>,
    /// Client-controlled root containing trusted VK kit directories indexed by `<vk_hex>/`.
    pub trusted_vk_root: PathBuf,
    /// Client-controlled directory containing lowered plans (`<program_hex>/`) and `programs.sums`.
    pub trusted_plans_dir: PathBuf,
    /// Content-addressed sidecar directory containing `<policy_hash>.policy.json` and `<bundle_hash>/`.
    pub sidecar_dir: PathBuf,
    /// Subprocess wall-clock timeout in milliseconds.
    pub timeout_ms: u64,
    /// Regtest/Testnet only: permit FlashProve toy plans when `policy.allow_toy_regtest == true`.
    /// MUST remain `false` on Mainnet!
    pub allow_toy_regtest: bool,
    /// When `true` on Linux, pin `fv` to a single core (`taskset -c 0` is NOT needed since we
    /// measure wall-clock ms directly; kept as metadata flag / future hook without extra binaries).
    pub enforce_plain_no_symlinks: bool,
}

/// Native Slot 0x02 verifier invoking FlashProve's compiled Aeneas-verified Rust verifier
/// (`proved/out/fv`) with `Command::env_clear()`, strict timeout, and client-pinned VK/commitments.
#[derive(Debug, Clone)]
pub struct SubprocessFlashProveVerifier {
    config: FlashProveVerifierConfig,
    inner_nova: ZkNovaAdapter,
}

impl SubprocessFlashProveVerifier {
    pub fn new(config: FlashProveVerifierConfig) -> Self {
        Self {
            config,
            inner_nova: ZkNovaAdapter,
        }
    }

    pub fn config(&self) -> &FlashProveVerifierConfig {
        &self.config
    }

    fn verify_impl(&self, req: &Slot02VerifyRequest) -> Result<Slot02Settlement, Slot02Reject> {
        let policy_hex = encode_hex(&req.policy_hash);
        let bundle_hex = encode_hex(&req.bundle_hash);

        // 1. Load and hash-check canonical policy.json against on-chain escrow.policy_hash.
        let policy_path = self
            .config
            .sidecar_dir
            .join(format!("{policy_hex}.policy.json"));
        let policy_bytes = read_bounded_regular_file(&policy_path, MAX_SLOT02_POLICY_BYTES)
            .map_err(|_| Slot02Reject::MissingPolicy)?;
        if sha256(&policy_bytes) != req.policy_hash {
            return Err(Slot02Reject::PolicyHashMismatch);
        }
        let policy = Slot02Policy::parse_json(&policy_bytes)?;
        if policy.slot_id != SLOT02_ID {
            return Err(Slot02Reject::InvalidSlot);
        }
        if policy.allow_toy_regtest && !self.config.allow_toy_regtest {
            return Err(Slot02Reject::ToyModeForbidden);
        }

        // 2. Verify client-controlled trusted VK kit directory via pure-Rust BLAKE2b folder_sum.
        let vk_hex = encode_hex(&policy.flashprove_commitments.vk);
        let trusted_vk_dir = self.config.trusted_vk_root.join(&vk_hex);
        let computed_vk = flashprove_folder_sum(&trusted_vk_dir)?;
        if computed_vk != policy.flashprove_commitments.vk {
            return Err(Slot02Reject::TrustedVkMismatch);
        }
        let facts_bytes =
            read_bounded_regular_file(&trusted_vk_dir.join("facts"), MAX_SLOT02_MANIFEST_BYTES)
                .map_err(|_| Slot02Reject::TrustedVkMismatch)?;
        let facts = parse_trusted_vk_facts(&facts_bytes)?;
        let spec_path = trusted_vk_dir.join("spec");
        let spec_meta =
            fs::symlink_metadata(&spec_path).map_err(|_| Slot02Reject::TrustedVkMismatch)?;
        if !spec_meta.is_file() || spec_meta.file_type().is_symlink() {
            return Err(Slot02Reject::TrustedVkMismatch);
        }

        // 3. Resolve and digest-verify client-controlled lowered plan directory (NEVER from provider).
        let program_hex = encode_hex(&facts.program);
        let plan_dir = self.config.trusted_plans_dir.join(&program_hex);
        let plan_file = plan_dir.join("plan");
        let plan_bytes = read_bounded_regular_file(&plan_file, MAX_SLOT02_POLICY_BYTES)
            .map_err(|_| Slot02Reject::MissingTrustedPlan)?;
        let actual_plan_digest = blake2b_512_first32(&plan_bytes);
        let expected_plan_digest = match policy.flashprove_commitments.plan {
            Some(explicit) => explicit,
            None => lookup_trusted_plan_in_sums(
                &self.config.trusted_plans_dir.join("programs.sums"),
                &program_hex,
            )?,
        };
        if actual_plan_digest != expected_plan_digest {
            return Err(Slot02Reject::TrustedPlanMismatch);
        }
        let plan_hex = encode_hex(&expected_plan_digest);

        // 4. Load bundle manifest.json, check sha256(manifest) == bundle_hash, and check every bundle file.
        let bundle_dir = self.config.sidecar_dir.join(&bundle_hex);
        let bundle_meta =
            fs::symlink_metadata(&bundle_dir).map_err(|_| Slot02Reject::MissingBundle)?;
        if !bundle_meta.is_dir() || bundle_meta.file_type().is_symlink() {
            return Err(Slot02Reject::MissingBundle);
        }
        let manifest_path = bundle_dir.join("manifest.json");
        let manifest_bytes = read_bounded_regular_file(&manifest_path, MAX_SLOT02_MANIFEST_BYTES)
            .map_err(|_| Slot02Reject::MissingBundle)?;
        if sha256(&manifest_bytes) != req.bundle_hash {
            return Err(Slot02Reject::BundleHashMismatch);
        }
        let manifest = BundleManifest::parse_json(&manifest_bytes)?;

        // Verify required FlashProve batch proof artifacts are listed and match exact SHA-256 digests.
        let required_files: Vec<&str> = if policy.flashprove_commitments.safeguards.is_some() {
            vec![
                "proof",
                "receipts",
                "keep/weights.proof",
                "keep/weights.names",
                "keep/safeguard.proof",
                "keep/safeguard.names",
            ]
        } else {
            vec![
                "proof",
                "receipts",
                "keep/weights.proof",
                "keep/weights.names",
            ]
        };
        for req_rel in &required_files {
            if !manifest.files.contains_key(*req_rel) {
                return Err(Slot02Reject::MalformedManifest);
            }
        }
        for (rel, expected_sha) in &manifest.files {
            let full = bundle_dir.join(rel);
            let fbytes = read_bounded_regular_file(&full, MAX_SLOT02_PROOF_FILE_BYTES)
                .map_err(|_| Slot02Reject::MissingBundle)?;
            if &sha256(&fbytes) != expected_sha {
                return Err(Slot02Reject::BundleFileDigestMismatch);
            }
        }

        // 5. Verify Merkle authorization and anti-double-billing for every request in the batch.
        let mut batch_req_digests = BTreeSet::new();
        let mut batch_slots = BTreeSet::new();
        let mut non_filler_requests: Vec<(&BundleRequestEntry, AccountId, [u8; 32])> = Vec::new();
        let mut fv_requests_jsonl = String::new();

        for entry in &manifest.requests {
            if !batch_slots.insert(entry.number) {
                return Err(Slot02Reject::DuplicateRequestInBatch);
            }
            let rdigest = entry.request_digest();
            if !batch_req_digests.insert(rdigest) {
                return Err(Slot02Reject::DuplicateRequestInBatch);
            }
            if req.spent_request_hashes.contains(&rdigest) {
                return Err(Slot02Reject::RequestAlreadySpent);
            }

            let is_filler = facts
                .filler
                .as_ref()
                .is_some_and(|f| f.matches_request(entry));

            if !is_filler {
                let (payout_addr, leaf_provider) = match &policy.provider_address {
                    Some(fixed) => (fixed.clone(), None),
                    None => {
                        let dyn_addr = entry
                            .provider_address
                            .clone()
                            .ok_or(Slot02Reject::InvalidPayoutAddress)?;
                        (dyn_addr.clone(), Some(dyn_addr))
                    }
                };
                let p_hash = entry.prompt_hash();
                let leaf = compute_prompt_leaf(&p_hash, leaf_provider.as_ref());
                if !verify_merkle_proof(&leaf, &entry.merkle_proof, &policy.authorized_prompt_root)
                {
                    return Err(Slot02Reject::UnauthorizedPrompt);
                }
                non_filler_requests.push((entry, payout_addr, rdigest));
            }
            fv_requests_jsonl.push_str(&entry.to_fv_request_jsonl_line());
            fv_requests_jsonl.push('\n');
        }

        if non_filler_requests.is_empty() {
            return Err(Slot02Reject::ZeroVerifiedTokens);
        }

        // 6. Optional binary SHA-256 verification of the compiled Aeneas-verified `fv` binary.
        if let Some(expected_bin_sha) = self.config.expected_fv_sha256 {
            let bin_bytes =
                read_bounded_regular_file(&self.config.fv_bin, MAX_SLOT02_PROOF_FILE_BYTES)
                    .map_err(|_| Slot02Reject::VerifierSpawnFailed)?;
            if sha256(&bin_bytes) != expected_bin_sha {
                return Err(Slot02Reject::VerifierBinaryMismatch);
            }
        }

        // 7. Write constructed trusted requests file to a guarded private temp file and spawn `fv verify`.
        let tmp_req = TempFileGuard::create(
            &bundle_hex[..12],
            fv_requests_jsonl.as_bytes(),
            &self.config.sidecar_dir,
        )?;

        let mut cmd = Command::new(&self.config.fv_bin);
        cmd.env_clear()
            .arg("verify")
            .arg(&plan_dir)
            .arg(format!("plan={plan_hex}"))
            .arg(format!("spec={}", spec_path.display()));
        if policy.allow_toy_regtest {
            cmd.arg("toy=yes");
        }
        cmd.arg(format!(
            "id={}",
            encode_hex(&policy.flashprove_commitments.model)
        ));
        if let Some(sg) = policy.flashprove_commitments.safeguards {
            cmd.arg(format!("gid={}", encode_hex(&sg)));
        }
        cmd.arg(format!(
            "weights={}",
            bundle_dir.join("keep/weights.proof").display()
        ))
        .arg(format!(
            "names={}",
            bundle_dir.join("keep/weights.names").display()
        ));
        if policy.flashprove_commitments.safeguards.is_some() {
            cmd.arg(format!(
                "gweights={}",
                bundle_dir.join("keep/safeguard.proof").display()
            ))
            .arg(format!(
                "gnames={}",
                bundle_dir.join("keep/safeguard.names").display()
            ));
        }
        cmd.arg(format!("batch={}", bundle_dir.join("proof").display()));
        if manifest.files.contains_key("layout") {
            cmd.arg(format!("packed={}", bundle_dir.join("layout").display()));
        }
        cmd.arg(format!(
            "receipts={}",
            bundle_dir.join("receipts").display()
        ))
        .arg(format!("requests={}", tmp_req.path().display()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        let started = Instant::now();
        let mut child = cmd.spawn().map_err(|_| Slot02Reject::VerifierSpawnFailed)?;
        let timeout = Duration::from_millis(self.config.timeout_ms.max(500));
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
            let _ = out.take(MAX_FV_OUTPUT_BYTES).read_to_end(&mut stdout_buf);
        }
        let stdout_str =
            core::str::from_utf8(&stdout_buf).map_err(|_| Slot02Reject::VerifierOutputMismatch)?;

        // 8. Strictly enforce FlashProve `fv` exit code and stdout verdict (no bypasses!).
        let expected_code = if policy.allow_toy_regtest { 4 } else { 0 };
        let not_passed_code = if policy.allow_toy_regtest { 5 } else { 2 };
        match status.code() {
            Some(c) if c == expected_code => {}
            Some(1) => return Err(Slot02Reject::VerifierRejected),
            Some(c) if c == not_passed_code => return Err(Slot02Reject::VerifierReplyNotPassed),
            _ => return Err(Slot02Reject::VerifierRejected),
        }

        let verdict = parse_fv_verify_stdout(stdout_str)?;
        if verdict.is_toy != policy.allow_toy_regtest {
            return Err(Slot02Reject::ToyModeForbidden);
        }
        if verdict.veiled_slots != 0
            || verdict.total_clients != manifest.requests.len()
            || verdict.passed_clients != manifest.requests.len()
            || verdict.slots.len() != manifest.requests.len()
        {
            return Err(Slot02Reject::VerifierOutputMismatch);
        }

        // 9. Meter exact non-filler verified reply tokens directly from `fv`'s verified output.
        let mut verified_reply_tokens: u64 = 0;
        let mut payout_by_addr: BTreeMap<AccountId, u64> = BTreeMap::new();
        let mut settled_digests: Vec<[u8; 32]> = Vec::with_capacity(non_filler_requests.len());

        for (entry, addr, rdigest) in &non_filler_requests {
            let slot_verdict = verdict
                .slots
                .get(&entry.number)
                .ok_or(Slot02Reject::VerifierOutputMismatch)?;
            if !slot_verdict.passed {
                return Err(Slot02Reject::VerifierReplyNotPassed);
            }
            let expected_m = u64::try_from(entry.reply.len())
                .map_err(|_| Slot02Reject::VerifierOutputMismatch)?;
            if slot_verdict.reply_tokens != expected_m || expected_m == 0 {
                return Err(Slot02Reject::VerifierOutputMismatch);
            }
            verified_reply_tokens = verified_reply_tokens
                .checked_add(slot_verdict.reply_tokens)
                .ok_or(Slot02Reject::PayoutOverflow)?;
            let leg_payout = slot_verdict
                .reply_tokens
                .checked_mul(policy.rate_per_token)
                .ok_or(Slot02Reject::PayoutOverflow)?;
            let acc_entry = payout_by_addr.entry(addr.clone()).or_insert(0);
            *acc_entry = acc_entry
                .checked_add(leg_payout)
                .ok_or(Slot02Reject::PayoutOverflow)?;
            settled_digests.push(*rdigest);
        }

        if verified_reply_tokens == 0 {
            return Err(Slot02Reject::ZeroVerifiedTokens);
        }
        if verified_reply_tokens > policy.max_tokens_per_claim {
            return Err(Slot02Reject::TokenLimitExceeded);
        }
        let total_payout = verified_reply_tokens
            .checked_mul(policy.rate_per_token)
            .ok_or(Slot02Reject::PayoutOverflow)?;
        if total_payout == 0 {
            return Err(Slot02Reject::ZeroVerifiedTokens);
        }
        if total_payout > req.escrow_balance {
            return Err(Slot02Reject::InsufficientEscrowBalance);
        }

        let payouts: Vec<Slot02Payout> = payout_by_addr
            .into_iter()
            .map(|(address, amount)| Slot02Payout { address, amount })
            .collect();
        let sum_legs: u64 = payouts
            .iter()
            .try_fold(0u64, |acc, p| acc.checked_add(p.amount))
            .ok_or(Slot02Reject::PayoutOverflow)?;
        if sum_legs != total_payout {
            return Err(Slot02Reject::PayoutOverflow);
        }

        settled_digests.sort();
        let settlement = Slot02Settlement {
            verified_reply_tokens,
            total_payout,
            payouts,
            request_digests: settled_digests,
            verify_ms,
        };
        let _ = encode_slot02_settled_reason(&settlement)?;
        Ok(settlement)
    }
}

impl ZkVerifier for SubprocessFlashProveVerifier {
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

    fn verify_slot02(
        &self,
        request: &Slot02VerifyRequest,
    ) -> Result<Slot02Settlement, Slot02Reject> {
        self.verify_impl(request)
    }
}

/// Deterministic mock Slot 0x02 verifier for unit tests (enforces policy hash, Merkle root,
/// anti-double-billing, filler exclusion, and token/balance bounds without spawning a binary).
#[derive(Debug, Clone)]
pub struct MockSlot02Verifier {
    pub policies: BTreeMap<[u8; 32], Vec<u8>>,
    pub manifests: BTreeMap<[u8; 32], Vec<u8>>,
    pub accepted_bundles: BTreeSet<[u8; 32]>,
    pub allow_toy_regtest: bool,
}

impl MockSlot02Verifier {
    pub fn new(allow_toy_regtest: bool) -> Self {
        Self {
            policies: BTreeMap::new(),
            manifests: BTreeMap::new(),
            accepted_bundles: BTreeSet::new(),
            allow_toy_regtest,
        }
    }

    pub fn insert_policy(&mut self, policy: &Slot02Policy) -> [u8; 32] {
        let bytes = policy.to_canonical_json().into_bytes();
        let hash = sha256(&bytes);
        self.policies.insert(hash, bytes);
        hash
    }
}

impl ZkVerifier for MockSlot02Verifier {
    fn verify(
        &self,
        _system: ZkSystem,
        _key_bytes: &[u8],
        _num_steps: u32,
        _public_inputs: &[[u8; 32]],
        _proof: &[u8],
    ) -> Result<VerifiedStatement, ZkReject> {
        Err(ZkReject::MalformedProof)
    }

    fn verify_slot02(&self, req: &Slot02VerifyRequest) -> Result<Slot02Settlement, Slot02Reject> {
        let policy_bytes = self
            .policies
            .get(&req.policy_hash)
            .ok_or(Slot02Reject::MissingPolicy)?;
        if sha256(policy_bytes) != req.policy_hash {
            return Err(Slot02Reject::PolicyHashMismatch);
        }
        let policy = Slot02Policy::parse_json(policy_bytes)?;
        if policy.allow_toy_regtest && !self.allow_toy_regtest {
            return Err(Slot02Reject::ToyModeForbidden);
        }
        let manifest_bytes = self
            .manifests
            .get(&req.bundle_hash)
            .ok_or(Slot02Reject::MissingBundle)?;
        if sha256(manifest_bytes) != req.bundle_hash {
            return Err(Slot02Reject::BundleHashMismatch);
        }
        let manifest = BundleManifest::parse_json(manifest_bytes)?;
        let mut batch_digests = BTreeSet::new();
        let mut payout_by_addr: BTreeMap<AccountId, u64> = BTreeMap::new();
        let mut total_tokens = 0u64;
        let mut settled_digests = Vec::new();
        for entry in &manifest.requests {
            let rdigest = entry.request_digest();
            if !batch_digests.insert(rdigest) {
                return Err(Slot02Reject::DuplicateRequestInBatch);
            }
            if req.spent_request_hashes.contains(&rdigest) {
                return Err(Slot02Reject::RequestAlreadySpent);
            }
            let (addr, leaf_prov) = match &policy.provider_address {
                Some(fixed) => (fixed.clone(), None),
                None => {
                    let dyn_addr = entry
                        .provider_address
                        .clone()
                        .ok_or(Slot02Reject::InvalidPayoutAddress)?;
                    (dyn_addr.clone(), Some(dyn_addr))
                }
            };
            let leaf = compute_prompt_leaf(&entry.prompt_hash(), leaf_prov.as_ref());
            if !verify_merkle_proof(&leaf, &entry.merkle_proof, &policy.authorized_prompt_root) {
                return Err(Slot02Reject::UnauthorizedPrompt);
            }
            let m = u64::try_from(entry.reply.len()).map_err(|_| Slot02Reject::PayoutOverflow)?;
            total_tokens = total_tokens
                .checked_add(m)
                .ok_or(Slot02Reject::PayoutOverflow)?;
            let leg = m
                .checked_mul(policy.rate_per_token)
                .ok_or(Slot02Reject::PayoutOverflow)?;
            let slot = payout_by_addr.entry(addr).or_insert(0);
            *slot = slot.checked_add(leg).ok_or(Slot02Reject::PayoutOverflow)?;
            settled_digests.push(rdigest);
        }
        if !self.accepted_bundles.contains(&req.bundle_hash) {
            return Err(Slot02Reject::VerifierRejected);
        }
        if total_tokens == 0 {
            return Err(Slot02Reject::ZeroVerifiedTokens);
        }
        if total_tokens > policy.max_tokens_per_claim {
            return Err(Slot02Reject::TokenLimitExceeded);
        }
        let total_payout = total_tokens
            .checked_mul(policy.rate_per_token)
            .ok_or(Slot02Reject::PayoutOverflow)?;
        if total_payout > req.escrow_balance {
            return Err(Slot02Reject::InsufficientEscrowBalance);
        }
        settled_digests.sort();
        let payouts = payout_by_addr
            .into_iter()
            .map(|(address, amount)| Slot02Payout { address, amount })
            .collect();
        let settlement = Slot02Settlement {
            verified_reply_tokens: total_tokens,
            total_payout,
            payouts,
            request_digests: settled_digests,
            verify_ms: 1,
        };
        let _ = encode_slot02_settled_reason(&settlement)?;
        Ok(settlement)
    }
}

// ---------------------------------------------------------------------------
// File I/O Guards & Minimal Safe JSON Parser (Zero External Crates)
// ---------------------------------------------------------------------------

pub(crate) fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if meta.len() > max_bytes as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds bound",
        ));
    }
    let f = File::open(path)?;
    let mut out = Vec::with_capacity(meta.len() as usize);
    f.take((max_bytes + 1) as u64).read_to_end(&mut out)?;
    if out.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds bound",
        ));
    }
    Ok(out)
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) struct TempFileGuard {
    path: PathBuf,
}

impl TempFileGuard {
    pub(crate) fn create(prefix: &str, bytes: &[u8], dir: &Path) -> Result<Self, Slot02Reject> {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = dir.join(format!(".tl_slot02_{prefix}_{pid}_{seq}.tmp"));
        let mut f = File::create(&path).map_err(|_| Slot02Reject::VerifierSpawnFailed)?;
        f.write_all(bytes)
            .map_err(|_| Slot02Reject::VerifierSpawnFailed)?;
        f.sync_all()
            .map_err(|_| Slot02Reject::VerifierSpawnFailed)?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum JsonValue {
    Null,
    Bool(bool),
    U64(u64),
    I64(i64),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    pub(crate) fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
        match self {
            Self::Object(m) => Some(m),
            _ => None,
        }
    }

    pub(crate) fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(v) => Some(v),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub(crate) fn as_u64(&self) -> Option<u64> {
        match self {
            Self::U64(v) => Some(*v),
            Self::I64(v) if *v >= 0 => Some(*v as u64),
            _ => None,
        }
    }

    pub(crate) fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

pub(crate) fn parse_json(text: &str) -> Result<JsonValue, ()> {
    let mut p = JsonParser {
        bytes: text.as_bytes(),
        pos: 0,
    };
    let val = p.parse_value(0)?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err(());
    }
    Ok(val)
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

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, ()> {
        if depth > MAX_JSON_DEPTH {
            return Err(());
        }
        self.skip_ws();
        let &b = self.bytes.get(self.pos).ok_or(())?;
        match b {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(JsonValue::String),
            b't' => self.expect_bytes(b"true").map(|()| JsonValue::Bool(true)),
            b'f' => self.expect_bytes(b"false").map(|()| JsonValue::Bool(false)),
            b'n' => self.expect_bytes(b"null").map(|()| JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(()),
        }
    }

    fn expect_bytes(&mut self, lit: &[u8]) -> Result<(), ()> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(())
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, ()> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b'"') {
                return Err(());
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err(());
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            if map.insert(key, val).is_some() {
                return Err(()); // Reject duplicate keys deterministically.
            }
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err(()),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, ()> {
        self.pos += 1; // '['
        let mut out = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(out));
        }
        loop {
            out.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(out));
                }
                _ => return Err(()),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, ()> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(());
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let &esc = self.bytes.get(self.pos).ok_or(())?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = self.bytes.get(self.pos..self.pos + 4).ok_or(())?;
                            let hex_str = core::str::from_utf8(hex).map_err(|_| ())?;
                            let code = u32::from_str_radix(hex_str, 16).map_err(|_| ())?;
                            let ch = char::from_u32(code).ok_or(())?;
                            out.push(ch);
                            self.pos += 4;
                        }
                        _ => return Err(()),
                    }
                }
                c if c < 0x20 => return Err(()),
                c if c < 0x80 => out.push(c as char),
                _ => {
                    // Preserve UTF-8 scalar cleanly.
                    let start = self.pos - 1;
                    let mut end = self.pos;
                    while end < self.bytes.len() && (self.bytes[end] & 0xc0) == 0x80 {
                        end += 1;
                    }
                    let s = core::str::from_utf8(&self.bytes[start..end]).map_err(|_| ())?;
                    out.push_str(s);
                    self.pos = end;
                }
            }
        }
        Err(())
    }

    fn parse_number(&mut self) -> Result<JsonValue, ()> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        let digits_start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == digits_start {
            return Err(());
        }
        // Reject fractional / scientific numbers in consensus fields unless parsing non-critical fields.
        if matches!(self.bytes.get(self.pos), Some(b'.' | b'e' | b'E')) {
            while let Some(&b) = self.bytes.get(self.pos) {
                if matches!(b, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            return Ok(JsonValue::Null);
        }
        let s = core::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| ())?;
        if s.starts_with('-') {
            s.parse::<i64>().map(JsonValue::I64).map_err(|_| ())
        } else {
            s.parse::<u64>().map(JsonValue::U64).map_err(|_| ())
        }
    }
}

/// Convenience helper for decoding arbitrary hex (re-exported for CLI/tests).
pub fn decode_hex(s: &str) -> Option<Vec<u8>> {
    decode_hex_bytes(s)
}

/// Computes the deterministic consensus `main_hash` covering all ledger balances, registered
/// tickers, Slot 0x01 vaults, and EVERY Slot 0x02 escrow field (`seq_id`, `escrow_id`, `balance`,
/// `nonce`, `policy_hash`, `total_tokens_served`, and sorted `spent_request_hashes`).
pub fn compute_slot02_main_hash(
    state: &crate::economic::EconomicState,
    property_tickers: &BTreeMap<String, u32>,
) -> [u8; 32] {
    use crate::zk_nova::keccak::Keccak256;
    let base = crate::zk_slot01::compute_consensus_main_hash(state, property_tickers);
    let mut hasher = Keccak256::new();
    hasher.update(b"TradeLayer/Slot02MainHash/v1\0");
    hasher.update(&base);
    let registry = state.joint().registry();
    hasher.update(&registry.next_zk_slot02_escrow_seq_id().to_be_bytes());
    let escrows = registry.zk_slot02_escrows();
    hasher.update(&(escrows.len() as u32).to_be_bytes());
    for e in escrows.values() {
        hasher.update(&e.seq_id.to_be_bytes());
        hasher.update(&e.escrow_id);
        hasher.update(&(e.creator.as_str().len() as u32).to_be_bytes());
        hasher.update(e.creator.as_str().as_bytes());
        hasher.update(&e.property_id.get().to_be_bytes());
        hasher.update(&e.balance.to_be_bytes());
        hasher.update(&e.nonce.to_be_bytes());
        hasher.update(&[e.slot_id]);
        hasher.update(&e.policy_hash);
        hasher.update(&e.total_tokens_served.to_be_bytes());
        hasher.update(&(e.spent_request_hashes.len() as u32).to_be_bytes());
        for d in &e.spent_request_hashes {
            hasher.update(d);
        }
        hasher.update(&e.created_height.to_be_bytes());
        match e.last_settle_height {
            None => hasher.update(&[0]),
            Some(h) => {
                hasher.update(&[1]);
                hasher.update(&h.to_be_bytes());
            }
        }
    }
    hasher.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blake2b_512_matches_rfc7693_and_flashprove_vector() {
        // RFC 7693 Appendix A: BLAKE2b-512("abc")
        let abc = blake2b_512(b"abc");
        assert_eq!(
            encode_hex(&abc),
            "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d1\
             7d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923"
        );
        // Empty input BLAKE2b-512("")
        let empty = blake2b_512(b"");
        assert_eq!(
            encode_hex(&empty),
            "786a02f742015903c6c6fd852552d272912f4740e15847618a86e217f71f5419\
             d25e1031afee585313896444934eb04b903a685b1448b755d56f701afe9be2ce"
        );
        // FlashProve client/src/road/hash.rs::all_short_lengths_hash_alike exact vector!
        let x: Vec<u8> = (0..1025).map(|i: usize| (i * 7 + i / 251) as u8).collect();
        let all: Vec<u8> = (1..=x.len())
            .flat_map(|n| blake2b_512_first32(&x[..n]))
            .collect();
        assert_eq!(
            encode_hex(&blake2b_512_first32(&all)),
            "8e6b16072ac97867dbdde3c3a497a15164f6df8ef2b7825077ce3bfe39e1f5d0"
        );
    }

    #[test]
    fn wire_frames_fit_within_80_bytes_and_roundtrip() {
        let create = ServeEscrowCreatePayload {
            property_id: PropertyId::try_from(1).unwrap(),
            amount: 100_000,
            slot_id: SLOT02_ID,
            policy_hash: [0x11; 32],
        };
        let encoded_c = create.encode_frame();
        assert_eq!(encoded_c.len(), SERVE_ESCROW_CREATE_FRAME_LEN);
        assert!(encoded_c.len() <= 80);
        assert_eq!(
            ServeEscrowCreatePayload::decode_frame(&encoded_c).unwrap(),
            create
        );

        let settle = ServeSettlePayload {
            escrow_id: EscrowIdRef::SeqId(1),
            nonce: 1,
            bundle_hash: [0x22; 32],
        };
        let encoded_s = settle.encode_frame();
        assert_eq!(encoded_s.len(), SERVE_SETTLE_COMPACT_FRAME_LEN);
        assert!(encoded_s.len() <= 80);
        assert_eq!(
            ServeSettlePayload::decode_frame(&encoded_s).unwrap(),
            settle
        );

        let settle_full = ServeSettlePayload {
            escrow_id: EscrowIdRef::Full([0x33; 32]),
            nonce: 2,
            bundle_hash: [0x44; 32],
        };
        let encoded_f = settle_full.encode_frame();
        assert_eq!(encoded_f.len(), SERVE_SETTLE_FULL_FRAME_LEN);
        assert!(encoded_f.len() <= 80);
        assert_eq!(
            ServeSettlePayload::decode_frame(&encoded_f).unwrap(),
            settle_full
        );
    }

    #[test]
    fn merkle_proof_and_fv_stdout_parser_work_strictly() {
        let l0 = compute_prompt_leaf(&compute_prompt_hash(&[5, 7, 9]), None);
        let l1 = compute_prompt_leaf(&compute_prompt_hash(&[1, 2, 3]), None);
        let l2 = compute_prompt_leaf(&compute_prompt_hash(&[42, 99]), None);
        let (root, proofs) = build_merkle_tree(&[l0, l1, l2]).unwrap();
        assert!(verify_merkle_proof(&l0, &proofs[0], &root));
        assert!(verify_merkle_proof(&l1, &proofs[1], &root));
        assert!(verify_merkle_proof(&l2, &proofs[2], &root));
        let rogue = compute_prompt_leaf(&compute_prompt_hash(&[9, 9, 9]), None);
        assert!(!verify_merkle_proof(&rogue, &proofs[0], &root));

        let sample_stdout = "\
fv 0.20.0 for x86_64-v4, with fast/
digest 6bd2b0fe486689a7bfb7e4a3193fa7f0cb85caf82983e8989fed2be212670819
slot 0: YES, m 4, G 0, K 0, E 0, passed, bits 7
YES: 1 clients, of which 1 passed, and 0 slots without texts, on a toy, which proves nothing. Bits of judges and their flag aren't checked here
";
        let parsed = parse_fv_verify_stdout(sample_stdout).unwrap();
        assert_eq!(parsed.total_clients, 1);
        assert_eq!(parsed.passed_clients, 1);
        assert_eq!(parsed.veiled_slots, 0);
        assert!(parsed.is_toy);
        assert_eq!(parsed.slots[&0].reply_tokens, 4);
        assert!(parsed.slots[&0].passed);
        assert_eq!(parsed.slots[&0].bits, 7);

        let rejected = "NO: the proof is about other commitments (src/once_proof.rs:79:5)\n";
        assert_eq!(
            parse_fv_verify_stdout(rejected),
            Err(Slot02Reject::VerifierRejected)
        );
    }
}
