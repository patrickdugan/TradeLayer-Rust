//! Native TradeLayer Slot 0x05 (`tl-rsi-challenge-v1`): CompactRSI Verifiable Research
//! Challenges with DAG Task Graphs, D>=3-Dimensional Local Maxima & Pareto Skyline Benchmarks,
//! Bonded Research Claims, and Spartan-over-WHIR (Keccak + Johnson 128-bit) Token Payouts.
//!
//! Zero external crates, `#![forbid(unsafe_code)]`, Rust 1.90.0 offline compliant.
//! Preserves Slots 0x01 (`TLW1`), 0x02 (FlashProve), 0x03 (`TLWI`), and 0x04 (`TLBP`) intact.
//!
//! ## Protocol Flow (`0x30..=0x33`, Types 48..=51; all compact frames <= 71 B OP_RETURN)
//! 1. `RSI_CHALLENGE_CREATE` (`0x30`, Type 48, **71 B** `<= 80 B` OP_RETURN):
//!    Sponsor locks `bounty_amount` of `bounty_property_id` into synthetic custody
//!    `~zkr:<challenge_id_hex>`, committing `bond_property_id`, `worker_bond_amount`,
//!    `expiry_height`, `max_claims`, `benchmark_dim (3..=8)`, `slot_id = 5`, and
//!    `policy_hash = SHA256(canonical_policy_json)`.
//! 2. `RSI_JOB_CLAIM` (`0x31`, Type 49, **39 B compact** / **67 B full**):
//!    Researcher optionally stakes `worker_bond_amount` of `bond_property_id` into
//!    `~zkr:<challenge_id_hex>` committing `job_commitment` (preventing front-running or spam).
//!    Active claims lock a challenge against premature Sponsor close until `claim_expiry_height`.
//! 3. `RSI_JOB_SETTLE` (`0x32`, Type 50, **71 B compact** / **99 B full**):
//!    Broadcastable by Researcher or ANY unprivileged Relayer (keyless token payout!).
//!    Verifies a `TLRC` Spartan-over-WHIR proof proving:
//!      - Exact 2-block SHA-256 topological execution of every node in the pinned DAG task graph,
//!        with every node clearing its pinned minimum score gate (`score_q[v] >= min_score_q[v]`).
//!      - Exact in-circuit evaluation of the pinned D-dimensional multi-modal coupled benchmark
//!        surface (`D >= 3`) proving `x*` is a strict D-dim local maximum across ALL hard-wired
//!        neighbors (`26` Moore in 3D, `80` in 4D, `242` in 5D, or `AxialPlusPair` in 6..8D).
//!      - Exact D-dimensional Pareto skyline non-dominance across all pinned baselines + convex-hull
//!        scalarization lift.
//!      - In-circuit peak nullifier `SHA256("TL_RSI_NULL_V1\0" || challenge_id || coords_8B)`
//!        preventing any duplicate payout for the same peak (even under `--zk` coordinate hiding!).
//!      - Strict binding of `worker_address` into the WHIR Fiat-Shamir transcript so no relayer
//!        or miner can hijack token payouts.
//!
//!    Atomically records `job_nullifier` in `Registry::zk_slot05_consumed_nullifiers`, transfers
//!    deterministic `payout_atoms` from `~zkr:<challenge_id>` -> `worker_address`, releases any
//!    active worker bond back to `worker_address`, and updates `bounty_remaining` / `best_peak_score`.
//! 4. `RSI_CHALLENGE_CLOSE` (`0x33`, Type 51, **7 B compact** / **35 B full**):
//!    Sweeps expired unfulfilled worker claim bonds to Sponsor, and (once expired or with zero
//!    active claims/jobs) refunds unspent `bounty_remaining` back to Sponsor cleanly.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::economic::EconomicState;
use crate::hash256::sha256;
use crate::ledger::{AccountId, PropertyId, TxId};
use crate::zk_nova::keccak::keccak256;
use crate::zk_slot01::{decode_hex_fixed, encode_hex};
use crate::zk_slot02::{
    parse_json, read_bounded_regular_file, validate_safe_rel_path, JsonValue, TempFileGuard,
};
use crate::zk_verify::{
    VerifiedStatement, ZkNovaAdapter, ZkReject, ZkSystem, ZkVerifier, ZkWireError,
    MAX_ZK_FRAME_BYTES,
};

pub const SLOT05_ID: u8 = 5;
pub const SLOT05_POLICY_VERSION: &str = "tl-rsi-challenge-v1";
pub const SLOT05_BUNDLE_SCHEMA: &str = "tl-rsi-challenge-bundle-v1";
pub const SLOT05_PROOF_MAGIC: [u8; 4] = *b"TLRC";

/// Synthetic custody account prefix for Slot 0x05 research challenge pools (`~zkr:<64-hex>`).
pub const ZK_RSI_CHALLENGE_ACCOUNT_PREFIX: &str = "~zkr:";

/// Transaction type IDs & frame selector bytes (`0x30..=0x33`, Types 48..=51).
pub const RSI_CHALLENGE_CREATE_TX_TYPE: u8 = 48;
pub const RSI_CHALLENGE_CREATE_FRAME_BYTE: u8 = 0x30;

pub const RSI_JOB_CLAIM_TX_TYPE: u8 = 49;
pub const RSI_JOB_CLAIM_FRAME_BYTE: u8 = 0x31;

pub const RSI_JOB_SETTLE_TX_TYPE: u8 = 50;
pub const RSI_JOB_SETTLE_FRAME_BYTE: u8 = 0x32;

pub const RSI_CHALLENGE_CLOSE_TX_TYPE: u8 = 51;
pub const RSI_CHALLENGE_CLOSE_FRAME_BYTE: u8 = 0x33;

/// Exact frame lengths (all compact frames <= 71 B Bitcoin Core standard OP_RETURN limit!).
pub const RSI_CHALLENGE_CREATE_FRAME_LEN: usize = 71;
pub const RSI_JOB_CLAIM_COMPACT_FRAME_LEN: usize = 39;
pub const RSI_JOB_CLAIM_FULL_FRAME_LEN: usize = 67;
pub const RSI_JOB_SETTLE_COMPACT_FRAME_LEN: usize = 71;
pub const RSI_JOB_SETTLE_FULL_FRAME_LEN: usize = 99;
pub const RSI_CHALLENGE_CLOSE_COMPACT_FRAME_LEN: usize = 7;
pub const RSI_CHALLENGE_CLOSE_FULL_FRAME_LEN: usize = 35;

pub const MIN_RSI_BENCHMARK_DIM: u8 = 3;
pub const MAX_RSI_BENCHMARK_DIM: u8 = 8;
pub const DEFAULT_RSI_CLAIM_WINDOW_BLOCKS: u64 = 12;

pub const MAX_SLOT05_CHALLENGES: usize = 10_000;
pub const MAX_SLOT05_CLAIMS: usize = 20_000;
pub const MAX_SLOT05_NULLIFIERS: usize = 100_000;
pub const MAX_SLOT05_POLICY_BYTES: usize = 64 * 1024;
pub const MAX_SLOT05_MANIFEST_BYTES: usize = 32 * 1024;
pub const MAX_SLOT05_PROOF_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_SLOT05_STDOUT_BYTES: usize = 16 * 1024;
pub const DEFAULT_SLOT05_VERIFY_TIMEOUT_MS: u64 = 15_000;
const MAX_SOURCE_REASON_BYTES: usize = 512;

pub const SLOT05_SIDECAR_DIR_ENV: &str = "TL_SLOT05_SIDECAR_DIR";
pub const SLOT05_VERIFIER_BIN_ENV: &str = "TL_RSI_CHALLENGE_BIN";
pub const SLOT05_VERIFIER_SHA256_ENV: &str = "TL_RSI_CHALLENGE_SHA256";

pub const ZK_SLOT05_CREATED_PREFIX: &str = "zk:slot05:created:";
pub const ZK_SLOT05_CLAIMED_PREFIX: &str = "zk:slot05:claimed:";
pub const ZK_SLOT05_SETTLED_PREFIX: &str = "zk:slot05:settled:";
pub const ZK_SLOT05_CLOSED_PREFIX: &str = "zk:slot05:closed:";
pub const ZK_SLOT05_REJECTED_PREFIX: &str = "zk:slot05:rejected:";

const CHALLENGE_ID_DOMAIN: &[u8] = b"TL_RSI_CHALLENGE_ID_V1\0";
const JOB_NULLIFIER_DOMAIN: &[u8; 15] = b"TL_RSI_NULL_V1\0";

pub fn slot05_sha256(data: &[u8]) -> [u8; 32] {
    sha256(data)
}

/// Computes `job_nullifier = SHA256(b"TL_RSI_NULL_V1\0" || challenge_id(32) || coords_padded_8B)`.
pub fn compute_rsi_job_nullifier(challenge_id: &[u8; 32], coords: &[u8]) -> [u8; 32] {
    let mut preimage = [0u8; 55];
    preimage[0..15].copy_from_slice(JOB_NULLIFIER_DOMAIN);
    preimage[15..47].copy_from_slice(challenge_id);
    for (i, &c) in coords.iter().take(8).enumerate() {
        preimage[47 + i] = c;
    }
    sha256(&preimage)
}

/// Deterministic 32-byte CompactRSI challenge ID:
/// `keccak256("TL_RSI_CHALLENGE_ID_V1\0" || txid || vout_be4 || sponsor_len_be4 || sponsor || bounty_prop_be4 || bond_prop_be4)`.
pub fn derive_rsi_challenge_id(
    txid: TxId,
    vout: u32,
    sponsor: &AccountId,
    bounty_property_id: PropertyId,
    bond_property_id: PropertyId,
) -> [u8; 32] {
    let mut buf =
        Vec::with_capacity(CHALLENGE_ID_DOMAIN.len() + 32 + 4 + 4 + sponsor.as_str().len() + 8);
    buf.extend_from_slice(CHALLENGE_ID_DOMAIN);
    buf.extend_from_slice(&txid.as_bytes());
    buf.extend_from_slice(&vout.to_be_bytes());
    buf.extend_from_slice(&(sponsor.as_str().len() as u32).to_be_bytes());
    buf.extend_from_slice(sponsor.as_str().as_bytes());
    buf.extend_from_slice(&bounty_property_id.get().to_be_bytes());
    buf.extend_from_slice(&bond_property_id.get().to_be_bytes());
    keccak256(&buf)
}

/// Synthetic custody account for a Slot 0x05 challenge (`~zkr:<64-hex>`).
pub fn rsi_challenge_account(
    challenge_id: &[u8; 32],
) -> Result<AccountId, crate::ledger::LedgerError> {
    let mut s = String::with_capacity(ZK_RSI_CHALLENGE_ACCOUNT_PREFIX.len() + 64);
    s.push_str(ZK_RSI_CHALLENGE_ACCOUNT_PREFIX);
    s.push_str(&encode_hex(challenge_id));
    AccountId::try_from(s.as_str())
}

// ---------------------------------------------------------------------------
// Wire Frames (`0x30..=0x33`, Compact <= 71 B, Full <= 99 B)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChallengeIdRef {
    SeqId(u32),
    Full([u8; 32]),
}

/// `RSI_CHALLENGE_CREATE` (`0x30`, Type 48, **71 bytes**):
/// `"tl" || 0x30 || bounty_prop_id(4 BE) || bounty_amount(8 BE) || bond_prop_id(4 BE)
///  || worker_bond_amount(8 BE) || expiry_height(8 BE) || max_claims(2 BE)
///  || benchmark_dim(1) || slot_id(1 == 0x05) || policy_hash(32)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RsiChallengeCreatePayload {
    pub bounty_property_id: PropertyId,
    pub bounty_amount: u64,
    pub bond_property_id: PropertyId,
    pub worker_bond_amount: u64,
    pub expiry_height: u64,
    pub max_claims: u16,
    pub benchmark_dim: u8,
    pub slot_id: u8,
    pub policy_hash: [u8; 32],
}

impl RsiChallengeCreatePayload {
    pub fn encode_frame(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(RSI_CHALLENGE_CREATE_FRAME_LEN);
        out.extend_from_slice(&[b't', b'l', RSI_CHALLENGE_CREATE_FRAME_BYTE]);
        out.extend_from_slice(&self.bounty_property_id.get().to_be_bytes());
        out.extend_from_slice(&self.bounty_amount.to_be_bytes());
        out.extend_from_slice(&self.bond_property_id.get().to_be_bytes());
        out.extend_from_slice(&self.worker_bond_amount.to_be_bytes());
        out.extend_from_slice(&self.expiry_height.to_be_bytes());
        out.extend_from_slice(&self.max_claims.to_be_bytes());
        out.push(self.benchmark_dim);
        out.push(self.slot_id);
        out.extend_from_slice(&self.policy_hash);
        out
    }

    pub fn decode_frame(raw: &[u8]) -> Result<Self, ZkWireError> {
        if raw.len() > MAX_ZK_FRAME_BYTES {
            return Err(ZkWireError::TooLong);
        }
        if raw.len() < 3 || &raw[..2] != b"tl" || raw[2] != RSI_CHALLENGE_CREATE_FRAME_BYTE {
            return Err(ZkWireError::NotZkFrame);
        }
        if raw.len() < RSI_CHALLENGE_CREATE_FRAME_LEN {
            return Err(ZkWireError::Truncated);
        }
        if raw.len() > RSI_CHALLENGE_CREATE_FRAME_LEN {
            return Err(ZkWireError::TrailingBytes);
        }
        let bounty_prop_raw = u32::from_be_bytes(raw[3..7].try_into().expect("4B"));
        let bounty_property_id =
            PropertyId::try_from(bounty_prop_raw).map_err(|_| ZkWireError::NotZkFrame)?;
        let bounty_amount = u64::from_be_bytes(raw[7..15].try_into().expect("8B"));
        let bond_prop_raw = u32::from_be_bytes(raw[15..19].try_into().expect("4B"));
        let bond_property_id =
            PropertyId::try_from(bond_prop_raw).map_err(|_| ZkWireError::NotZkFrame)?;
        let worker_bond_amount = u64::from_be_bytes(raw[19..27].try_into().expect("8B"));
        let expiry_height = u64::from_be_bytes(raw[27..35].try_into().expect("8B"));
        let max_claims = u16::from_be_bytes(raw[35..37].try_into().expect("2B"));
        let benchmark_dim = raw[37];
        let slot_id = raw[38];
        let mut policy_hash = [0u8; 32];
        policy_hash.copy_from_slice(&raw[39..71]);
        Ok(Self {
            bounty_property_id,
            bounty_amount,
            bond_property_id,
            worker_bond_amount,
            expiry_height,
            max_claims,
            benchmark_dim,
            slot_id,
            policy_hash,
        })
    }
}

/// `RSI_JOB_CLAIM` (`0x31`, Type 49, **39 B compact** / **67 B full**):
/// `"tl" || 0x31 || (challenge_seq_id(4 BE) | challenge_id(32)) || job_commitment(32)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RsiJobClaimPayload {
    pub challenge_id: ChallengeIdRef,
    pub job_commitment: [u8; 32],
}

impl RsiJobClaimPayload {
    pub fn encode_frame(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(RSI_JOB_CLAIM_FULL_FRAME_LEN);
        out.extend_from_slice(&[b't', b'l', RSI_JOB_CLAIM_FRAME_BYTE]);
        match self.challenge_id {
            ChallengeIdRef::SeqId(seq) => out.extend_from_slice(&seq.to_be_bytes()),
            ChallengeIdRef::Full(id) => out.extend_from_slice(&id),
        }
        out.extend_from_slice(&self.job_commitment);
        out
    }

    pub fn decode_frame(raw: &[u8]) -> Result<Self, ZkWireError> {
        if raw.len() > MAX_ZK_FRAME_BYTES {
            return Err(ZkWireError::TooLong);
        }
        if raw.len() < 3 || &raw[..2] != b"tl" || raw[2] != RSI_JOB_CLAIM_FRAME_BYTE {
            return Err(ZkWireError::NotZkFrame);
        }
        let (challenge_id, rest) = match raw.len() {
            RSI_JOB_CLAIM_COMPACT_FRAME_LEN => {
                let seq = u32::from_be_bytes(raw[3..7].try_into().expect("4B"));
                if seq == 0 {
                    return Err(ZkWireError::InvalidVaultSeqId);
                }
                (ChallengeIdRef::SeqId(seq), &raw[7..39])
            }
            RSI_JOB_CLAIM_FULL_FRAME_LEN => {
                let mut id = [0u8; 32];
                id.copy_from_slice(&raw[3..35]);
                (ChallengeIdRef::Full(id), &raw[35..67])
            }
            n if n < RSI_JOB_CLAIM_COMPACT_FRAME_LEN => return Err(ZkWireError::Truncated),
            _ => return Err(ZkWireError::TrailingBytes),
        };
        let mut job_commitment = [0u8; 32];
        job_commitment.copy_from_slice(rest);
        Ok(Self {
            challenge_id,
            job_commitment,
        })
    }
}

/// `RSI_JOB_SETTLE` (`0x32`, Type 50, **71 B compact** / **99 B full**):
/// `"tl" || 0x32 || (challenge_seq_id(4 BE) | challenge_id(32)) || job_nullifier(32) || bundle_hash(32)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RsiJobSettlePayload {
    pub challenge_id: ChallengeIdRef,
    pub job_nullifier: [u8; 32],
    pub bundle_hash: [u8; 32],
}

impl RsiJobSettlePayload {
    pub fn encode_frame(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(RSI_JOB_SETTLE_FULL_FRAME_LEN);
        out.extend_from_slice(&[b't', b'l', RSI_JOB_SETTLE_FRAME_BYTE]);
        match self.challenge_id {
            ChallengeIdRef::SeqId(seq) => out.extend_from_slice(&seq.to_be_bytes()),
            ChallengeIdRef::Full(id) => out.extend_from_slice(&id),
        }
        out.extend_from_slice(&self.job_nullifier);
        out.extend_from_slice(&self.bundle_hash);
        out
    }

    pub fn decode_frame(raw: &[u8]) -> Result<Self, ZkWireError> {
        if raw.len() > MAX_ZK_FRAME_BYTES {
            return Err(ZkWireError::TooLong);
        }
        if raw.len() < 3 || &raw[..2] != b"tl" || raw[2] != RSI_JOB_SETTLE_FRAME_BYTE {
            return Err(ZkWireError::NotZkFrame);
        }
        let (challenge_id, rest) = match raw.len() {
            RSI_JOB_SETTLE_COMPACT_FRAME_LEN => {
                let seq = u32::from_be_bytes(raw[3..7].try_into().expect("4B"));
                if seq == 0 {
                    return Err(ZkWireError::InvalidVaultSeqId);
                }
                (ChallengeIdRef::SeqId(seq), &raw[7..71])
            }
            RSI_JOB_SETTLE_FULL_FRAME_LEN => {
                let mut id = [0u8; 32];
                id.copy_from_slice(&raw[3..35]);
                (ChallengeIdRef::Full(id), &raw[35..99])
            }
            n if n < RSI_JOB_SETTLE_COMPACT_FRAME_LEN => return Err(ZkWireError::Truncated),
            _ => return Err(ZkWireError::TrailingBytes),
        };
        let mut job_nullifier = [0u8; 32];
        job_nullifier.copy_from_slice(&rest[0..32]);
        let mut bundle_hash = [0u8; 32];
        bundle_hash.copy_from_slice(&rest[32..64]);
        Ok(Self {
            challenge_id,
            job_nullifier,
            bundle_hash,
        })
    }
}

/// `RSI_CHALLENGE_CLOSE` (`0x33`, Type 51, **7 B compact** / **35 B full**).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RsiChallengeClosePayload {
    pub challenge_id: ChallengeIdRef,
}

impl RsiChallengeClosePayload {
    pub fn encode_frame(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(RSI_CHALLENGE_CLOSE_FULL_FRAME_LEN);
        out.extend_from_slice(&[b't', b'l', RSI_CHALLENGE_CLOSE_FRAME_BYTE]);
        match self.challenge_id {
            ChallengeIdRef::SeqId(seq) => out.extend_from_slice(&seq.to_be_bytes()),
            ChallengeIdRef::Full(id) => out.extend_from_slice(&id),
        }
        out
    }

    pub fn decode_frame(raw: &[u8]) -> Result<Self, ZkWireError> {
        if raw.len() > MAX_ZK_FRAME_BYTES {
            return Err(ZkWireError::TooLong);
        }
        if raw.len() < 3 || &raw[..2] != b"tl" || raw[2] != RSI_CHALLENGE_CLOSE_FRAME_BYTE {
            return Err(ZkWireError::NotZkFrame);
        }
        match raw.len() {
            RSI_CHALLENGE_CLOSE_COMPACT_FRAME_LEN => {
                let seq = u32::from_be_bytes(raw[3..7].try_into().expect("4B"));
                if seq == 0 {
                    return Err(ZkWireError::InvalidVaultSeqId);
                }
                Ok(Self {
                    challenge_id: ChallengeIdRef::SeqId(seq),
                })
            }
            RSI_CHALLENGE_CLOSE_FULL_FRAME_LEN => {
                let mut id = [0u8; 32];
                id.copy_from_slice(&raw[3..35]);
                Ok(Self {
                    challenge_id: ChallengeIdRef::Full(id),
                })
            }
            n if n < RSI_CHALLENGE_CLOSE_COMPACT_FRAME_LEN => Err(ZkWireError::Truncated),
            _ => Err(ZkWireError::TrailingBytes),
        }
    }
}

// ---------------------------------------------------------------------------
// Consensus State & Snapshot Model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum RsiChallengeStatus {
    Open = 0,
    Completed = 1,
    Closed = 2,
}

impl RsiChallengeStatus {
    pub const fn code(self) -> u8 {
        self as u8
    }

    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Open),
            1 => Some(Self::Completed),
            2 => Some(Self::Closed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZkSlot05RsiChallenge {
    pub seq_id: u32,
    pub challenge_id: [u8; 32],
    pub sponsor: AccountId,
    pub bounty_property_id: PropertyId,
    pub bounty_total: u64,
    pub bounty_remaining: u64,
    pub bond_property_id: PropertyId,
    pub worker_bond_amount: u64,
    pub expiry_height: u64,
    pub max_claims: u16,
    pub completed_jobs: u16,
    pub benchmark_dim: u8,
    pub slot_id: u8,
    pub policy_hash: [u8; 32],
    pub status: RsiChallengeStatus,
    pub created_height: u64,
    pub closed_height: Option<u64>,
    pub best_peak_score: u64,
    pub total_payout_atoms: u64,
    pub total_bonds_slashed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZkSlot05WorkerClaim {
    pub challenge_id: [u8; 32],
    pub worker: AccountId,
    pub job_commitment: [u8; 32],
    pub bond_amount: u64,
    pub claimed_height: u64,
    pub claim_expiry_height: u64,
}

// ---------------------------------------------------------------------------
// Bundle Manifest, Policy Checks & Subprocess Verifier Boundary
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot05BundleManifest {
    pub schema: String,
    pub network_id: [u8; 4],
    pub challenge_id: [u8; 32],
    pub policy_hash: [u8; 32],
    pub dag_spec_hash: [u8; 32],
    pub task_graph_root: [u8; 32],
    pub job_nullifier: [u8; 32],
    pub worker_address: AccountId,
    pub benchmark_dim: u8,
    pub num_nodes: u8,
    pub num_neighbors: u16,
    pub claimed_peak_score: u64,
    pub claimed_payout_atoms: u64,
    pub proof_file: String,
    pub proof_sha256: [u8; 32],
}

impl Slot05BundleManifest {
    pub fn parse_json(raw: &[u8]) -> Result<Self, Slot05Reject> {
        let text = core::str::from_utf8(raw).map_err(|_| Slot05Reject::MalformedManifest)?;
        let root = parse_json(text).map_err(|_| Slot05Reject::MalformedManifest)?;
        let obj = root.as_object().ok_or(Slot05Reject::MalformedManifest)?;

        let get_str = |k: &str| -> Result<&str, Slot05Reject> {
            obj.get(k)
                .and_then(JsonValue::as_str)
                .ok_or(Slot05Reject::MalformedManifest)
        };
        let get_u64 = |k: &str| -> Result<u64, Slot05Reject> {
            obj.get(k)
                .and_then(JsonValue::as_u64)
                .ok_or(Slot05Reject::MalformedManifest)
        };
        let get_hex32 = |k: &str| -> Result<[u8; 32], Slot05Reject> {
            decode_hex_fixed::<32>(get_str(k)?).ok_or(Slot05Reject::MalformedManifest)
        };

        let schema = get_str("schema")?.to_owned();
        if schema != SLOT05_BUNDLE_SCHEMA {
            return Err(Slot05Reject::MalformedManifest);
        }
        let net_s = get_str("network_id")?;
        if net_s.len() != 4 || !net_s.is_ascii() {
            return Err(Slot05Reject::MalformedManifest);
        }
        let mut network_id = [0u8; 4];
        network_id.copy_from_slice(net_s.as_bytes());

        let challenge_id = get_hex32("challenge_id")?;
        let policy_hash = get_hex32("policy_hash")?;
        let dag_spec_hash = get_hex32("dag_spec_hash")?;
        let task_graph_root = get_hex32("task_graph_root")?;
        let job_nullifier = get_hex32("job_nullifier")?;
        let worker_address = AccountId::try_from(get_str("worker_address")?)
            .map_err(|_| Slot05Reject::InvalidWorkerAddress)?;
        if worker_address.as_str().starts_with('~') {
            return Err(Slot05Reject::InvalidWorkerAddress);
        }
        let benchmark_dim =
            u8::try_from(get_u64("benchmark_dim")?).map_err(|_| Slot05Reject::MalformedManifest)?;
        let num_nodes =
            u8::try_from(get_u64("num_nodes")?).map_err(|_| Slot05Reject::MalformedManifest)?;
        let num_neighbors = u16::try_from(get_u64("num_neighbors")?)
            .map_err(|_| Slot05Reject::MalformedManifest)?;
        let claimed_peak_score = get_u64("claimed_peak_score")?;
        let claimed_payout_atoms = get_u64("claimed_payout_atoms")?;
        let proof_file = get_str("proof_file")?.to_owned();
        validate_safe_rel_path(&proof_file).map_err(|_| Slot05Reject::MalformedManifest)?;
        let proof_sha256 = get_hex32("proof_sha256")?;

        Ok(Self {
            schema,
            network_id,
            challenge_id,
            policy_hash,
            dag_spec_hash,
            task_graph_root,
            job_nullifier,
            worker_address,
            benchmark_dim,
            num_nodes,
            num_neighbors,
            claimed_peak_score,
            claimed_payout_atoms,
            proof_file,
            proof_sha256,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot05VerifyRequest {
    pub challenge_seq_id: u32,
    pub challenge_id: [u8; 32],
    pub sponsor: AccountId,
    pub bounty_property_id: PropertyId,
    pub bounty_remaining: u64,
    pub bond_property_id: PropertyId,
    pub worker_bond_amount: u64,
    pub benchmark_dim: u8,
    pub expiry_height: u64,
    pub current_height: u64,
    pub policy_hash: [u8; 32],
    pub job_nullifier: [u8; 32],
    pub bundle_hash: [u8; 32],
    pub consumed_nullifiers: BTreeSet<[u8; 32]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot05JobSettlement {
    pub worker: AccountId,
    pub payout_atoms: u64,
    pub claimed_peak_score: u64,
    pub benchmark_dim: u8,
    pub num_nodes: u8,
    pub num_neighbors: u16,
    pub job_nullifier: [u8; 32],
    pub task_graph_root: [u8; 32],
    pub verify_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot05Reject {
    VerifierUnavailable,
    MissingPolicy,
    PolicyHashMismatch,
    MalformedPolicy,
    WrongNetwork,
    MissingBundle,
    BundleHashMismatch,
    MalformedManifest,
    BundleFileDigestMismatch,
    InvalidWorkerAddress,
    DimMismatch,
    NullifierMismatch,
    NullifierAlreadyConsumed,
    ChallengeExpired,
    InsufficientBounty,
    VerifierBinaryMismatch,
    VerifierSpawnFailed,
    VerifierTimeout,
    VerifierRejected,
    VerifierOutputMismatch,
    ReceiptTooLarge,
}

impl Slot05Reject {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::VerifierUnavailable => "verifier_unavailable",
            Self::MissingPolicy => "missing_policy",
            Self::PolicyHashMismatch => "policy_hash_mismatch",
            Self::MalformedPolicy => "malformed_policy",
            Self::WrongNetwork => "wrong_network",
            Self::MissingBundle => "missing_bundle",
            Self::BundleHashMismatch => "bundle_hash_mismatch",
            Self::MalformedManifest => "malformed_manifest",
            Self::BundleFileDigestMismatch => "bundle_file_digest_mismatch",
            Self::InvalidWorkerAddress => "invalid_worker_address",
            Self::DimMismatch => "dim_mismatch",
            Self::NullifierMismatch => "nullifier_mismatch",
            Self::NullifierAlreadyConsumed => "nullifier_already_consumed",
            Self::ChallengeExpired => "challenge_expired",
            Self::InsufficientBounty => "insufficient_bounty",
            Self::VerifierBinaryMismatch => "verifier_binary_mismatch",
            Self::VerifierSpawnFailed => "verifier_spawn_failed",
            Self::VerifierTimeout => "verifier_timeout",
            Self::VerifierRejected => "verifier_rejected",
            Self::VerifierOutputMismatch => "verifier_output_mismatch",
            Self::ReceiptTooLarge => "receipt_too_large",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        const ALL: [Slot05Reject; 21] = [
            Slot05Reject::VerifierUnavailable,
            Slot05Reject::MissingPolicy,
            Slot05Reject::PolicyHashMismatch,
            Slot05Reject::MalformedPolicy,
            Slot05Reject::WrongNetwork,
            Slot05Reject::MissingBundle,
            Slot05Reject::BundleHashMismatch,
            Slot05Reject::MalformedManifest,
            Slot05Reject::BundleFileDigestMismatch,
            Slot05Reject::InvalidWorkerAddress,
            Slot05Reject::DimMismatch,
            Slot05Reject::NullifierMismatch,
            Slot05Reject::NullifierAlreadyConsumed,
            Slot05Reject::ChallengeExpired,
            Slot05Reject::InsufficientBounty,
            Slot05Reject::VerifierBinaryMismatch,
            Slot05Reject::VerifierSpawnFailed,
            Slot05Reject::VerifierTimeout,
            Slot05Reject::VerifierRejected,
            Slot05Reject::VerifierOutputMismatch,
            Slot05Reject::ReceiptTooLarge,
        ];
        ALL.into_iter().find(|r| r.tag() == tag)
    }
}

pub fn slot05_reason_created(challenge_id: &[u8; 32]) -> String {
    format!("{ZK_SLOT05_CREATED_PREFIX}{}", encode_hex(challenge_id))
}

pub fn slot05_reason_claimed(challenge_id: &[u8; 32]) -> String {
    format!("{ZK_SLOT05_CLAIMED_PREFIX}{}", encode_hex(challenge_id))
}

pub fn slot05_reason_closed(challenge_id: &[u8; 32]) -> String {
    format!("{ZK_SLOT05_CLOSED_PREFIX}{}", encode_hex(challenge_id))
}

pub fn slot05_reason_rejected(reject: Slot05Reject) -> String {
    format!("{ZK_SLOT05_REJECTED_PREFIX}{}", reject.tag())
}

pub fn encode_slot05_settled_reason(s: &Slot05JobSettlement) -> Result<String, Slot05Reject> {
    let w = s.worker.as_str();
    let out = format!(
        "{ZK_SLOT05_SETTLED_PREFIX}{}:{w};{};{};{};{};{};{};{}",
        w.len(),
        s.payout_atoms,
        s.claimed_peak_score,
        s.benchmark_dim,
        s.num_nodes,
        s.num_neighbors,
        encode_hex(&s.job_nullifier),
        encode_hex(&s.task_graph_root),
    );
    if out.len() > MAX_SOURCE_REASON_BYTES {
        return Err(Slot05Reject::ReceiptTooLarge);
    }
    Ok(out)
}

pub fn decode_slot05_settled_reason(reason: &str) -> Option<Slot05JobSettlement> {
    let body = reason.strip_prefix(ZK_SLOT05_SETTLED_PREFIX)?;
    let (len_str, rest) = body.split_once(':')?;
    let wlen: usize = len_str.parse().ok()?;
    let wstr = rest.get(..wlen)?;
    let worker = AccountId::try_from(wstr).ok()?;
    if worker.as_str().starts_with('~') {
        return None;
    }
    let after = rest.get(wlen..)?.strip_prefix(';')?;
    let parts: Vec<&str> = after.split(';').collect();
    if parts.len() != 7 {
        return None;
    }
    Some(Slot05JobSettlement {
        worker,
        payout_atoms: parts[0].parse::<u64>().ok()?,
        claimed_peak_score: parts[1].parse::<u64>().ok()?,
        benchmark_dim: parts[2].parse::<u8>().ok()?,
        num_nodes: parts[3].parse::<u8>().ok()?,
        num_neighbors: parts[4].parse::<u16>().ok()?,
        job_nullifier: decode_hex_fixed::<32>(parts[5])?,
        task_graph_root: decode_hex_fixed::<32>(parts[6])?,
        verify_ms: 0,
    })
}

// ---------------------------------------------------------------------------
// Isolated Subprocess Verifier (`tl-rsi-challenge verify`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RsiChallengeVerifierConfig {
    pub verifier_bin: PathBuf,
    pub expected_verifier_sha256: Option<[u8; 32]>,
    pub sidecar_dir: PathBuf,
    pub expected_network_id: [u8; 4],
    pub timeout_ms: u64,
}

#[derive(Debug, Clone)]
pub struct SubprocessRsiChallengeVerifier {
    config: RsiChallengeVerifierConfig,
    inner_nova: ZkNovaAdapter,
}

impl SubprocessRsiChallengeVerifier {
    pub fn new(config: RsiChallengeVerifierConfig) -> Self {
        Self {
            config,
            inner_nova: ZkNovaAdapter,
        }
    }

    fn build_trusted_statement_json(
        manifest: &Slot05BundleManifest,
        req: &Slot05VerifyRequest,
        expected_net: [u8; 4],
    ) -> String {
        let net_str = core::str::from_utf8(&expected_net).unwrap_or("REGT");
        format!(
            "{{\"network_id\":\"{net_str}\",\"challenge_id\":\"{}\",\"policy_hash\":\"{}\",\"dag_spec_hash\":\"{}\",\"task_graph_root\":\"{}\",\"job_nullifier\":\"{}\",\"worker_address\":\"{}\",\"benchmark_dim\":{},\"num_nodes\":{},\"num_neighbors\":{},\"claimed_peak_score\":{},\"claimed_payout_atoms\":{}}}",
            encode_hex(&req.challenge_id),
            encode_hex(&req.policy_hash),
            encode_hex(&manifest.dag_spec_hash),
            encode_hex(&manifest.task_graph_root),
            encode_hex(&req.job_nullifier),
            manifest.worker_address.as_str(),
            req.benchmark_dim,
            manifest.num_nodes,
            manifest.num_neighbors,
            manifest.claimed_peak_score,
            manifest.claimed_payout_atoms,
        )
    }

    fn verify_impl(
        &self,
        req: &Slot05VerifyRequest,
    ) -> Result<Slot05JobSettlement, Slot05Reject> {
        if req.current_height > req.expiry_height {
            return Err(Slot05Reject::ChallengeExpired);
        }
        if req.consumed_nullifiers.contains(&req.job_nullifier) {
            return Err(Slot05Reject::NullifierAlreadyConsumed);
        }

        let policy_hex = encode_hex(&req.policy_hash);
        let bundle_hex = encode_hex(&req.bundle_hash);

        // 1. Load & SHA-256 verify `<SIDECAR_DIR>/<policy_hash>.policy.json`.
        let policy_path = self
            .config
            .sidecar_dir
            .join(format!("{policy_hex}.policy.json"));
        let policy_bytes = read_bounded_regular_file(&policy_path, MAX_SLOT05_POLICY_BYTES)
            .map_err(|_| Slot05Reject::MissingPolicy)?;
        if sha256(&policy_bytes) != req.policy_hash {
            return Err(Slot05Reject::PolicyHashMismatch);
        }
        // Quick structural pre-check on policy JSON (version, slot_id, network_id).
        let policy_text =
            core::str::from_utf8(&policy_bytes).map_err(|_| Slot05Reject::MalformedPolicy)?;
        let policy_root =
            parse_json(policy_text).map_err(|_| Slot05Reject::MalformedPolicy)?;
        let policy_obj = policy_root
            .as_object()
            .ok_or(Slot05Reject::MalformedPolicy)?;
        if policy_obj
            .get("policy_version")
            .and_then(JsonValue::as_str)
            != Some(SLOT05_POLICY_VERSION)
            || policy_obj.get("slot_id").and_then(JsonValue::as_u64) != Some(u64::from(SLOT05_ID))
        {
            return Err(Slot05Reject::MalformedPolicy);
        }
        let policy_net = policy_obj
            .get("network_id")
            .and_then(JsonValue::as_str)
            .ok_or(Slot05Reject::MalformedPolicy)?;
        if policy_net.as_bytes() != self.config.expected_network_id {
            return Err(Slot05Reject::WrongNetwork);
        }

        // 2. Load & SHA-256 verify `<SIDECAR_DIR>/<bundle_hash>/manifest.json`.
        let bundle_dir = self.config.sidecar_dir.join(&bundle_hex);
        let manifest_path = bundle_dir.join("manifest.json");
        let manifest_bytes = read_bounded_regular_file(&manifest_path, MAX_SLOT05_MANIFEST_BYTES)
            .map_err(|_| Slot05Reject::MissingBundle)?;
        if sha256(&manifest_bytes) != req.bundle_hash {
            return Err(Slot05Reject::BundleHashMismatch);
        }
        let manifest = Slot05BundleManifest::parse_json(&manifest_bytes)?;

        // 3. Enforce strict manifest <-> challenge <-> policy <-> dim <-> nullifier bindings.
        if manifest.network_id != self.config.expected_network_id {
            return Err(Slot05Reject::WrongNetwork);
        }
        if manifest.policy_hash != req.policy_hash || manifest.challenge_id != req.challenge_id {
            return Err(Slot05Reject::MalformedManifest);
        }
        if manifest.benchmark_dim != req.benchmark_dim
            || manifest.benchmark_dim < MIN_RSI_BENCHMARK_DIM
            || manifest.benchmark_dim > MAX_RSI_BENCHMARK_DIM
        {
            return Err(Slot05Reject::DimMismatch);
        }
        if manifest.job_nullifier != req.job_nullifier {
            return Err(Slot05Reject::NullifierMismatch);
        }
        if manifest.worker_address == req.sponsor
            || manifest.worker_address.as_str().starts_with('~')
        {
            return Err(Slot05Reject::InvalidWorkerAddress);
        }
        if manifest.claimed_payout_atoms == 0
            || manifest.claimed_payout_atoms > req.bounty_remaining
        {
            return Err(Slot05Reject::InsufficientBounty);
        }

        // 4. Verify proof blob digest & `TLRC` magic (rejects Slot 0x01/0x03/0x04 proofs).
        let proof_path = bundle_dir.join(&manifest.proof_file);
        let proof_bytes = read_bounded_regular_file(&proof_path, MAX_SLOT05_PROOF_BYTES)
            .map_err(|_| Slot05Reject::MissingBundle)?;
        if sha256(&proof_bytes) != manifest.proof_sha256 {
            return Err(Slot05Reject::BundleFileDigestMismatch);
        }
        if proof_bytes.len() < 19 || proof_bytes[..4] != SLOT05_PROOF_MAGIC {
            return Err(Slot05Reject::VerifierRejected);
        }

        // 5. Optional verifier binary SHA-256 pin check.
        if let Some(expected_bin_sha) = self.config.expected_verifier_sha256 {
            let bin_bytes = read_bounded_regular_file(&self.config.verifier_bin, 64 * 1024 * 1024)
                .map_err(|_| Slot05Reject::VerifierSpawnFailed)?;
            if sha256(&bin_bytes) != expected_bin_sha {
                return Err(Slot05Reject::VerifierBinaryMismatch);
            }
        }

        // 6. Construct trusted statement JSON & spawn isolated `tl-rsi-challenge verify`.
        let stmt_json =
            Self::build_trusted_statement_json(&manifest, req, self.config.expected_network_id);
        let tmp_stmt = TempFileGuard::create(
            &format!("s05_{}", &bundle_hex[..12]),
            stmt_json.as_bytes(),
            &self.config.sidecar_dir,
        )
        .map_err(|_| Slot05Reject::VerifierSpawnFailed)?;

        let started = Instant::now();
        let mut child = Command::new(&self.config.verifier_bin)
            .env_clear()
            .arg("verify")
            .arg("--policy")
            .arg(&policy_path)
            .arg("--statement")
            .arg(tmp_stmt.path())
            .arg("--proof")
            .arg(&proof_path)
            .arg("--expected-policy-hash")
            .arg(&policy_hex)
            .arg("--expected-proof-sha256")
            .arg(encode_hex(&manifest.proof_sha256))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| Slot05Reject::VerifierSpawnFailed)?;

        let timeout = Duration::from_millis(self.config.timeout_ms.max(200));
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if started.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(Slot05Reject::VerifierTimeout);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Slot05Reject::VerifierSpawnFailed);
                }
            }
        };
        let verify_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let mut stdout_buf = Vec::new();
        if let Some(out) = child.stdout.take() {
            let _ = out
                .take((MAX_SLOT05_STDOUT_BYTES + 1) as u64)
                .read_to_end(&mut stdout_buf);
        }
        if stdout_buf.len() > MAX_SLOT05_STDOUT_BYTES {
            return Err(Slot05Reject::VerifierOutputMismatch);
        }
        if !status.success() {
            return Err(Slot05Reject::VerifierRejected);
        }

        // 7. Strictly parse JSON verdict & cross-check every bound field.
        let stdout_str =
            core::str::from_utf8(&stdout_buf).map_err(|_| Slot05Reject::VerifierOutputMismatch)?;
        let parsed =
            parse_json(stdout_str.trim()).map_err(|_| Slot05Reject::VerifierOutputMismatch)?;
        let obj = parsed
            .as_object()
            .ok_or(Slot05Reject::VerifierOutputMismatch)?;
        if !obj
            .get("valid")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
        {
            return Err(Slot05Reject::VerifierRejected);
        }
        if obj.get("policy_version").and_then(JsonValue::as_str) != Some(SLOT05_POLICY_VERSION)
            || obj.get("slot_id").and_then(JsonValue::as_u64) != Some(u64::from(SLOT05_ID))
        {
            return Err(Slot05Reject::VerifierOutputMismatch);
        }
        let ver_dim = obj
            .get("benchmark_dim")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot05Reject::VerifierOutputMismatch)?;
        let ver_peak = obj
            .get("claimed_peak_score")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot05Reject::VerifierOutputMismatch)?;
        let ver_payout = obj
            .get("claimed_payout_atoms")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot05Reject::VerifierOutputMismatch)?;
        let ver_null = obj
            .get("job_nullifier")
            .and_then(JsonValue::as_str)
            .and_then(decode_hex_fixed::<32>)
            .ok_or(Slot05Reject::VerifierOutputMismatch)?;
        let ver_root = obj
            .get("task_graph_root")
            .and_then(JsonValue::as_str)
            .and_then(decode_hex_fixed::<32>)
            .ok_or(Slot05Reject::VerifierOutputMismatch)?;
        if ver_dim != u64::from(req.benchmark_dim)
            || ver_peak != manifest.claimed_peak_score
            || ver_payout != manifest.claimed_payout_atoms
            || ver_null != req.job_nullifier
            || ver_root != manifest.task_graph_root
        {
            return Err(Slot05Reject::VerifierOutputMismatch);
        }

        Ok(Slot05JobSettlement {
            worker: manifest.worker_address,
            payout_atoms: ver_payout,
            claimed_peak_score: ver_peak,
            benchmark_dim: manifest.benchmark_dim,
            num_nodes: manifest.num_nodes,
            num_neighbors: manifest.num_neighbors,
            job_nullifier: req.job_nullifier,
            task_graph_root: manifest.task_graph_root,
            verify_ms,
        })
    }
}

impl ZkVerifier for SubprocessRsiChallengeVerifier {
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

    fn verify_slot05_rsi_challenge(
        &self,
        request: &Slot05VerifyRequest,
    ) -> Result<Slot05JobSettlement, Slot05Reject> {
        self.verify_impl(request)
    }
}

/// Computes deterministic consensus `main_hash` folding full Ledger + Slot 0x05 challenge state.
pub fn compute_slot05_main_hash(state: &EconomicState) -> [u8; 32] {
    let mut pre = Vec::with_capacity(1024);
    pre.extend_from_slice(b"TradeLayer/Slot05MainHash/v1\0");
    if let Ok(snap) = state.joint().snapshot_bytes() {
        pre.extend_from_slice(&sha256(&snap));
    }
    let reg = state.joint().registry();
    pre.extend_from_slice(&reg.next_rsi_challenge_seq_id().to_be_bytes());
    for ch in reg.zk_slot05_challenges().values() {
        pre.extend_from_slice(&ch.seq_id.to_be_bytes());
        pre.extend_from_slice(&ch.challenge_id);
        pre.extend_from_slice(&ch.bounty_remaining.to_be_bytes());
        pre.extend_from_slice(&ch.completed_jobs.to_be_bytes());
        pre.extend_from_slice(&ch.best_peak_score.to_be_bytes());
        pre.push(ch.status.code());
    }
    for n in reg.zk_slot05_consumed_nullifiers() {
        pre.extend_from_slice(n);
    }
    sha256(&pre)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot05_wire_frames_roundtrip_and_fit_op_return() {
        let create = RsiChallengeCreatePayload {
            bounty_property_id: PropertyId::try_from(1).unwrap(),
            bounty_amount: 25_000,
            bond_property_id: PropertyId::try_from(1).unwrap(),
            worker_bond_amount: 500,
            expiry_height: 200,
            max_claims: 5,
            benchmark_dim: 4,
            slot_id: SLOT05_ID,
            policy_hash: [0x11; 32],
        };
        let enc_c = create.encode_frame();
        assert_eq!(enc_c.len(), 71);
        assert!(enc_c.len() <= 80);
        assert_eq!(RsiChallengeCreatePayload::decode_frame(&enc_c).unwrap(), create);

        let claim = RsiJobClaimPayload {
            challenge_id: ChallengeIdRef::SeqId(7),
            job_commitment: [0x22; 32],
        };
        let enc_cl = claim.encode_frame();
        assert_eq!(enc_cl.len(), 39);
        assert_eq!(RsiJobClaimPayload::decode_frame(&enc_cl).unwrap(), claim);

        let settle = RsiJobSettlePayload {
            challenge_id: ChallengeIdRef::SeqId(7),
            job_nullifier: [0x33; 32],
            bundle_hash: [0x44; 32],
        };
        let enc_s = settle.encode_frame();
        assert_eq!(enc_s.len(), 71);
        assert!(enc_s.len() <= 80);
        assert_eq!(RsiJobSettlePayload::decode_frame(&enc_s).unwrap(), settle);

        let close = RsiChallengeClosePayload {
            challenge_id: ChallengeIdRef::SeqId(7),
        };
        let enc_x = close.encode_frame();
        assert_eq!(enc_x.len(), 7);
        assert_eq!(RsiChallengeClosePayload::decode_frame(&enc_x).unwrap(), close);
    }
}
