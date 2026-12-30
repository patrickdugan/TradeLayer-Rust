//! W6 + W7 + Native zero-crate Rust `NEARHEAD01`, `NEARPAY01`, `TLSTATE01`, and `TLEXIT01`.
//!
//! Pure-Rust, zero external crates, `#![forbid(unsafe_code)]`, `wasm32`-compatible:
//! - RFC 8032 Ed25519 signature verification (and deterministic test signer) over Edwards25519
//!   with FIPS 180-4 SHA-512.
//! - `TLSTMT02` (576 bytes) / `TLBRDG02` (40 bytes) Statement ABI v2 and 34-element Nova V2
//!   public-input vector codec (`NOVA_STATEMENT_V2.md` §2, Audit Finding H6).
//! - `NEARHEAD01` stateful NEAR light client with exact nearcore Borsh serialization for
//!   `BlockHeaderInnerLite`, `ValidatorStakeV1`/`V2`, `PublicKey`, `ApprovalInner::Endorsement`,
//!   >2/3 stake verification (u128 checked), multi-epoch producer hand-off, and equivocation freeze.
//! - `NEARPAY01` execution-outcome Merkle + NEP-141 3-outcome/DataReceipt graph verifier bound
//!   strictly to an authenticated `NearLightClient` head (never a caller-supplied root).
//! - `TLSTATE01` + `TLEXIT01` complete-replay bridge state engine wrapping `tradelayer_core::ledger::Ledger`,
//!   enforcing per-block transaction Merkle completeness, depth-16 ordered deposit/exit trees,
//!   `TLEXIT01` exit inclusion proofs, rollback/reorg recovery, and independent complete replay.

use core::fmt;
use std::collections::{BTreeMap, BTreeSet};

use crate::hash256::sha256;
use crate::ledger::{AccountId, Ledger, LedgerError, Operation, PropertyId, PropertyKind, TxId};
use crate::zk_bridge_domain::{
    derive_candidate_id, derive_deposit_id, is_valid_near_account, named_account_hash,
    tagged_sha256, BridgeDomainError, BridgeDomainState,
};
use crate::zk_nova::field::Fq;
use crate::zk_verify::{assert_recorded_verdict_policy, ZkInputPin, ZkRejectReason, ZkVerifier};

// ============================================================================
// Constants & Errors
// ============================================================================

pub const TLSTMT02_MAGIC: &[u8; 8] = b"TLSTMT02";
pub const TLBRDG02_MAGIC: &[u8; 8] = b"TLBRDG02";
pub const TLSTMT02_LEN: usize = 8 + 15 * 32 + 11 * 8; // 576 bytes
pub const TLBRDG02_LEN: usize = 8 + 32; // 40 bytes

pub const NOVA_V2_ARITY: usize = 17;
pub const NOVA_V2_PUBLIC_INPUT_COUNT: usize = 34;
pub const NOVA_V2_Z0_PIN_INDICES: [u32; 10] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 16];

pub const MERKLE_DEPTH: usize = 16;
pub const MERKLE_CAPACITY: usize = 1 << MERKLE_DEPTH;

pub const MAX_NEAR_OUTCOME_CHILDREN: usize = 32;
pub const MAX_NEAR_OUTCOME_LOGS: usize = 32;
pub const MAX_NEAR_LOG_BYTES: usize = 4096;
pub const MAX_NEAR_MERKLE_PATH: usize = 64;
pub const MAX_NEAR_PRODUCERS: usize = 256;

const BRIDGE_ISSUER_ACCOUNT: &str = "~bridge-vault-issuer";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NearBridgeError {
    Domain(BridgeDomainError),
    Ledger(LedgerError),
    RecordedVerdictDisallowed(ZkRejectReason),
    InvalidStatementLength {
        expected: usize,
        got: usize,
    },
    InvalidStatementMagic,
    InvalidStatementInvariant(&'static str),
    InvalidNovaPublicInputs(&'static str),
    InvalidProducerSet(&'static str),
    LightClientFrozen,
    InvalidHeight,
    HeightRegression,
    InvalidEpochTransition,
    NextBpHashChangedInEpoch,
    MissingNextEpochProducers,
    NextBpHashMismatch,
    InvalidProducerIndex,
    DuplicateApproval,
    UnsupportedKeyType,
    InvalidApprovalSignature,
    InsufficientFinalityStake {
        signed: u128,
        total: u128,
    },
    EquivocationDetected {
        height: u64,
        first_block_hash: [u8; 32],
        conflicting_block_hash: [u8; 32],
    },
    UnauthenticatedHead,
    InvalidOutcome(&'static str),
    InvalidMerklePath(&'static str),
    BlockHashMismatch,
    OutcomeRootMismatch,
    HeadAncestryMismatch,
    InvalidDepositGraph(&'static str),
    NothingRetained,
    MerkleCapacityExceeded,
    InvalidExitProof(&'static str),
    DuplicateExitId,
    UnknownExitId,
    OverpaidExit,
    EmptyBlockRange,
    BlockHeightContinuity,
    BlockParentMismatch,
    BlockTxMerkleMismatch,
    ReplayStatementMismatch,
    UnknownRollbackHeight,
    ArithmeticOverflow,
}

impl fmt::Display for NearBridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for NearBridgeError {}

impl From<BridgeDomainError> for NearBridgeError {
    fn from(value: BridgeDomainError) -> Self {
        Self::Domain(value)
    }
}

impl From<LedgerError> for NearBridgeError {
    fn from(value: LedgerError) -> Self {
        Self::Ledger(value)
    }
}

// ============================================================================
// FIPS 180-4 SHA-512 (zero-dependency)
// ============================================================================

const SHA512_H0: [u64; 8] = [
    0x6a09_e667_f3bc_c908,
    0xbb67_ae85_84ca_a73b,
    0x3c6e_f372_fe94_f82b,
    0xa54f_f53a_5f1d_36f1,
    0x510e_527f_ade6_82d1,
    0x9b05_688c_2b3e_6c1f,
    0x1f83_d9ab_fb41_bd6b,
    0x5be0_cd19_137e_2179,
];

const SHA512_K: [u64; 80] = [
    0x428a_2f98_d728_ae22,
    0x7137_4491_23ef_65cd,
    0xb5c0_fbcf_ec4d_3b2f,
    0xe9b5_dba5_8189_dbbc,
    0x3956_c25b_f348_b538,
    0x59f1_11f1_b605_d019,
    0x923f_82a4_af19_4f9b,
    0xab1c_5ed5_da6d_8118,
    0xd807_aa98_a303_0242,
    0x1283_5b01_4570_6fbe,
    0x2431_85be_4ee4_b28c,
    0x550c_7dc3_d5ff_b4e2,
    0x72be_5d74_f27b_896f,
    0x80de_b1fe_3b16_96b1,
    0x9bdc_06a7_25c7_1235,
    0xc19b_f174_cf69_2694,
    0xe49b_69c1_9ef1_4ad2,
    0xefbe_4786_384f_25e3,
    0x0fc1_9dc6_8b8c_d5b5,
    0x240c_a1cc_77ac_9c65,
    0x2de9_2c6f_592b_0275,
    0x4a74_84aa_6ea6_e483,
    0x5cb0_a9dc_bd41_fbd4,
    0x76f9_88da_8311_53b5,
    0x983e_5152_ee66_dfab,
    0xa831_c66d_2db4_3210,
    0xb003_27c8_98fb_213f,
    0xbf59_7fc7_beef_0ee4,
    0xc6e0_0bf3_3da8_8fc2,
    0xd5a7_9147_930a_a725,
    0x06ca_6351_e003_826f,
    0x1429_2967_0a0e_6e70,
    0x27b7_0a85_46d2_2ffc,
    0x2e1b_2138_5c26_c926,
    0x4d2c_6dfc_5ac4_2aed,
    0x5338_0d13_9d95_b3df,
    0x650a_7354_8baf_63de,
    0x766a_0abb_3c77_b2a8,
    0x81c2_c92e_47ed_aee6,
    0x9272_2c85_1482_353b,
    0xa2bf_e8a1_4cf1_0364,
    0xa81a_664b_bc42_3001,
    0xc24b_8b70_d0f8_9791,
    0xc76c_51a3_0654_be30,
    0xd192_e819_d6ef_5218,
    0xd699_0624_5565_a910,
    0xf40e_3585_5771_202a,
    0x106a_a070_32bb_d1b8,
    0x19a4_c116_b8d2_d0c8,
    0x1e37_6c08_5141_ab53,
    0x2748_774c_df8e_eb99,
    0x34b0_bcb5_e19b_48a8,
    0x391c_0cb3_c5c9_5a63,
    0x4ed8_aa4a_e341_8acb,
    0x5b9c_ca4f_7763_e373,
    0x682e_6ff3_d6b2_b8a3,
    0x748f_82ee_5def_b2fc,
    0x78a5_636f_4317_2f60,
    0x84c8_7814_a1f0_ab72,
    0x8cc7_0208_1a64_39ec,
    0x90be_fffa_2363_1e28,
    0xa450_6ceb_de82_bde9,
    0xbef9_a3f7_b2c6_7915,
    0xc671_78f2_e372_532b,
    0xca27_3ece_ea26_619c,
    0xd186_b8c7_21c0_c207,
    0xeada_7dd6_cde0_eb1e,
    0xf57d_4f7f_ee6e_d178,
    0x06f0_67aa_7217_6fba,
    0x0a63_7dc5_a2c8_98a6,
    0x113f_9804_bef9_0dae,
    0x1b71_0b35_131c_471b,
    0x28db_77f5_2304_7d84,
    0x32ca_ab7b_40c7_2493,
    0x3c9e_be0a_15c9_bebc,
    0x431d_67c4_9c10_0d4c,
    0x4cc5_d4be_cb3e_42b6,
    0x597f_299c_fc65_7e2a,
    0x5fcb_6fab_3ad6_faec,
    0x6c44_198c_4a47_5817,
];

fn sha512_compress(state: &mut [u64; 8], block: &[u8; 128]) {
    let mut w = [0u64; 80];
    for (idx, chunk) in block.chunks_exact(8).enumerate() {
        w[idx] = u64::from_be_bytes(chunk.try_into().expect("8-byte word"));
    }
    for i in 16..80 {
        let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
        let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..80 {
        let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA512_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    for (slot, val) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *slot = slot.wrapping_add(val);
    }
}

/// Stand-alone FIPS 180-4 SHA-512 over concatenated byte slices.
pub fn sha512_parts(parts: &[&[u8]]) -> [u8; 64] {
    let mut state = SHA512_H0;
    let mut pending = [0u8; 128];
    let mut filled = 0usize;
    let mut total_bytes = 0u128;
    for &part in parts {
        total_bytes = total_bytes.wrapping_add(part.len() as u128);
        let mut rem = part;
        if filled != 0 {
            let take = (128 - filled).min(rem.len());
            pending[filled..filled + take].copy_from_slice(&rem[..take]);
            filled += take;
            rem = &rem[take..];
            if filled < 128 {
                continue;
            }
            sha512_compress(&mut state, &pending);
        }
        let mut blocks = rem.chunks_exact(128);
        for blk in &mut blocks {
            sha512_compress(&mut state, blk.try_into().expect("128-byte block"));
        }
        let tail = blocks.remainder();
        pending[..tail.len()].copy_from_slice(tail);
        filled = tail.len();
    }
    let mut pad = [0u8; 256];
    pad[..filled].copy_from_slice(&pending[..filled]);
    pad[filled] = 0x80;
    let padded_len = if filled >= 112 { 256 } else { 128 };
    let bit_len = total_bytes.wrapping_mul(8);
    pad[padded_len - 16..padded_len].copy_from_slice(&bit_len.to_be_bytes());
    for blk in pad[..padded_len].chunks_exact(128) {
        sha512_compress(&mut state, blk.try_into().expect("128-byte block"));
    }
    let mut out = [0u8; 64];
    for (chunk, word) in out.chunks_exact_mut(8).zip(state) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Stand-alone FIPS 180-4 SHA-512.
pub fn sha512(input: &[u8]) -> [u8; 64] {
    sha512_parts(&[input])
}

// ============================================================================
// Pure-Rust RFC 8032 Ed25519 (Edwards25519 over GF(2^255 - 19))
// ============================================================================

const MASK51: u64 = (1u64 << 51) - 1;
const MASK51_128: u128 = (1u128 << 51) - 1;

/// Element of GF(2^255 - 19) in 5 radix-2^51 limbs.
#[derive(Debug, Clone, Copy)]
struct Fe([u64; 5]);

impl Fe {
    const ZERO: Self = Self([0, 0, 0, 0, 0]);
    const ONE: Self = Self([1, 0, 0, 0, 0]);

    const fn from_u64(v: u64) -> Self {
        Self([v & MASK51, v >> 51, 0, 0, 0])
    }

    fn from_le_bytes_masked(b: &[u8; 32]) -> Self {
        let w0 = u64::from_le_bytes(b[0..8].try_into().expect("8 bytes"));
        let w1 = u64::from_le_bytes(b[6..14].try_into().expect("8 bytes"));
        let w2 = u64::from_le_bytes(b[12..20].try_into().expect("8 bytes"));
        let w3 = u64::from_le_bytes(b[19..27].try_into().expect("8 bytes"));
        let w4 = u64::from_le_bytes(b[24..32].try_into().expect("8 bytes"));
        Self([
            w0 & MASK51,
            (w1 >> 3) & MASK51,
            (w2 >> 6) & MASK51,
            (w3 >> 1) & MASK51,
            (w4 >> 12) & MASK51,
        ])
    }

    fn is_canonical_le_masked(b: &[u8; 32]) -> bool {
        !((b[31] & 0x7f) == 0x7f && b[1..31] == [0xff; 30] && b[0] >= 0xed)
    }

    fn reduce_u128(mut t: [u128; 5]) -> Self {
        for _ in 0..2 {
            let c0 = t[0] >> 51;
            t[0] &= MASK51_128;
            t[1] += c0;
            let c1 = t[1] >> 51;
            t[1] &= MASK51_128;
            t[2] += c1;
            let c2 = t[2] >> 51;
            t[2] &= MASK51_128;
            t[3] += c2;
            let c3 = t[3] >> 51;
            t[3] &= MASK51_128;
            t[4] += c3;
            let c4 = t[4] >> 51;
            t[4] &= MASK51_128;
            t[0] += c4 * 19;
        }
        let c0 = t[0] >> 51;
        t[0] &= MASK51_128;
        t[1] += c0;
        let c1 = t[1] >> 51;
        t[1] &= MASK51_128;
        t[2] += c1;
        let c2 = t[2] >> 51;
        t[2] &= MASK51_128;
        t[3] += c2;
        let c3 = t[3] >> 51;
        t[3] &= MASK51_128;
        t[4] += c3;
        let c4 = t[4] >> 51;
        t[4] &= MASK51_128;
        t[0] += c4 * 19;
        Self([
            t[0] as u64,
            t[1] as u64,
            t[2] as u64,
            t[3] as u64,
            t[4] as u64,
        ])
    }

    fn add(self, rhs: Self) -> Self {
        Self::reduce_u128([
            u128::from(self.0[0]) + u128::from(rhs.0[0]),
            u128::from(self.0[1]) + u128::from(rhs.0[1]),
            u128::from(self.0[2]) + u128::from(rhs.0[2]),
            u128::from(self.0[3]) + u128::from(rhs.0[3]),
            u128::from(self.0[4]) + u128::from(rhs.0[4]),
        ])
    }

    fn sub(self, rhs: Self) -> Self {
        // Add 2 * p so every limb difference stays strictly non-negative.
        const P2_0: u128 = 2 * ((1u128 << 51) - 19);
        const P2_I: u128 = 2 * ((1u128 << 51) - 1);
        Self::reduce_u128([
            u128::from(self.0[0]) + P2_0 - u128::from(rhs.0[0]),
            u128::from(self.0[1]) + P2_I - u128::from(rhs.0[1]),
            u128::from(self.0[2]) + P2_I - u128::from(rhs.0[2]),
            u128::from(self.0[3]) + P2_I - u128::from(rhs.0[3]),
            u128::from(self.0[4]) + P2_I - u128::from(rhs.0[4]),
        ])
    }

    fn neg(self) -> Self {
        Self::ZERO.sub(self)
    }

    fn mul(self, rhs: Self) -> Self {
        let a = [
            u128::from(self.0[0]),
            u128::from(self.0[1]),
            u128::from(self.0[2]),
            u128::from(self.0[3]),
            u128::from(self.0[4]),
        ];
        let b = [
            u128::from(rhs.0[0]),
            u128::from(rhs.0[1]),
            u128::from(rhs.0[2]),
            u128::from(rhs.0[3]),
            u128::from(rhs.0[4]),
        ];
        let b19 = [b[0], b[1] * 19, b[2] * 19, b[3] * 19, b[4] * 19];
        let t0 = a[0] * b[0] + a[1] * b19[4] + a[2] * b19[3] + a[3] * b19[2] + a[4] * b19[1];
        let t1 = a[0] * b[1] + a[1] * b[0] + a[2] * b19[4] + a[3] * b19[3] + a[4] * b19[2];
        let t2 = a[0] * b[2] + a[1] * b[1] + a[2] * b[0] + a[3] * b19[4] + a[4] * b19[3];
        let t3 = a[0] * b[3] + a[1] * b[2] + a[2] * b[1] + a[3] * b[0] + a[4] * b19[4];
        let t4 = a[0] * b[4] + a[1] * b[3] + a[2] * b[2] + a[3] * b[1] + a[4] * b[0];
        Self::reduce_u128([t0, t1, t2, t3, t4])
    }

    fn sq(self) -> Self {
        self.mul(self)
    }

    fn pow_bytes_le(self, exp: &[u8; 32]) -> Self {
        let mut acc = Self::ONE;
        let mut base = self;
        for &byte in exp {
            for bit in 0..8 {
                if (byte >> bit) & 1 == 1 {
                    acc = acc.mul(base);
                }
                base = base.sq();
            }
        }
        acc
    }

    fn inv(self) -> Self {
        // p - 2 = 2^255 - 21
        let mut exp = [0xffu8; 32];
        exp[0] = 0xeb;
        exp[31] = 0x7f;
        self.pow_bytes_le(&exp)
    }

    fn pow_p_minus_5_div_8(self) -> Self {
        // (p - 5) / 8 = 2^252 - 3
        let mut exp = [0xffu8; 32];
        exp[0] = 0xfd;
        exp[31] = 0x0f;
        self.pow_bytes_le(&exp)
    }

    fn to_bytes(self) -> [u8; 32] {
        let r = Self::reduce_u128([
            u128::from(self.0[0]),
            u128::from(self.0[1]),
            u128::from(self.0[2]),
            u128::from(self.0[3]),
            u128::from(self.0[4]),
        ]);
        let mut l = r.0;
        // Canonical reduction mod p = 2^255 - 19: q = 1 iff l >= p.
        let mut q = (l[0] + 19) >> 51;
        q = (l[1] + q) >> 51;
        q = (l[2] + q) >> 51;
        q = (l[3] + q) >> 51;
        q = (l[4] + q) >> 51;

        l[0] += 19 * q;
        let c0 = l[0] >> 51;
        l[0] &= MASK51;
        l[1] += c0;
        let c1 = l[1] >> 51;
        l[1] &= MASK51;
        l[2] += c1;
        let c2 = l[2] >> 51;
        l[2] &= MASK51;
        l[3] += c2;
        let c3 = l[3] >> 51;
        l[3] &= MASK51;
        l[4] += c3;
        l[4] &= MASK51;

        let w0 = l[0] | (l[1] << 51);
        let w1 = (l[1] >> 13) | (l[2] << 38);
        let w2 = (l[2] >> 26) | (l[3] << 25);
        let w3 = (l[3] >> 39) | (l[4] << 12);
        let mut out = [0u8; 32];
        out[0..8].copy_from_slice(&w0.to_le_bytes());
        out[8..16].copy_from_slice(&w1.to_le_bytes());
        out[16..24].copy_from_slice(&w2.to_le_bytes());
        out[24..32].copy_from_slice(&w3.to_le_bytes());
        out
    }

    fn ct_eq(self, rhs: Self) -> bool {
        self.to_bytes() == rhs.to_bytes()
    }

    fn is_zero(self) -> bool {
        self.to_bytes() == [0u8; 32]
    }
}

/// Edwards25519 curve constant `d = -121665 / 121666 mod p`.
fn ed_d() -> Fe {
    Fe::from_u64(121_665).neg().mul(Fe::from_u64(121_666).inv())
}

/// `sqrt(-1) = 2^((p - 1) / 4) mod p`.
fn ed_sqrt_m1() -> Fe {
    // (p - 1) / 4 = 2^253 - 5
    let mut exp = [0xffu8; 32];
    exp[0] = 0xfb;
    exp[31] = 0x1f;
    Fe::from_u64(2).pow_bytes_le(&exp)
}

/// Extended twisted Edwards point `(X : Y : Z : T)` on `-x^2 + y^2 = 1 + d*x^2*y^2`.
#[derive(Debug, Clone, Copy)]
struct EdPoint {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

impl EdPoint {
    const IDENTITY: Self = Self {
        x: Fe::ZERO,
        y: Fe::ONE,
        z: Fe::ONE,
        t: Fe::ZERO,
    };

    fn base_point() -> Self {
        // y = 4 / 5 mod p, x positive (even LSB).
        let y = Fe::from_u64(4).mul(Fe::from_u64(5).inv());
        let y_bytes = y.to_bytes();
        Self::decompress(&y_bytes).expect("Edwards25519 base point is valid")
    }

    /// Complete unified addition formula (Hisil-Wong-Carter-Dawson 2008, a = -1).
    fn add(self, rhs: Self, two_d: Fe) -> Self {
        let a = self.y.sub(self.x).mul(rhs.y.sub(rhs.x));
        let b = self.y.add(self.x).mul(rhs.y.add(rhs.x));
        let c = self.t.mul(two_d).mul(rhs.t);
        let d = self.z.add(self.z).mul(rhs.z);
        let e = b.sub(a);
        let f = d.sub(c);
        let g = d.add(c);
        let h = b.add(a);
        Self {
            x: e.mul(f),
            y: g.mul(h),
            z: f.mul(g),
            t: e.mul(h),
        }
    }

    fn scalar_mul(self, scalar_le: &[u8; 32]) -> Self {
        let d = ed_d();
        let two_d = d.add(d);
        let mut acc = Self::IDENTITY;
        let mut addend = self;
        for &byte in scalar_le {
            for bit in 0..8 {
                if (byte >> bit) & 1 == 1 {
                    acc = acc.add(addend, two_d);
                }
                addend = addend.add(addend, two_d);
            }
        }
        acc
    }

    fn compress(self) -> [u8; 32] {
        let z_inv = self.z.inv();
        let x = self.x.mul(z_inv);
        let y = self.y.mul(z_inv);
        let mut out = y.to_bytes();
        let x_bytes = x.to_bytes();
        out[31] |= (x_bytes[0] & 1) << 7;
        out
    }

    fn decompress(bytes: &[u8; 32]) -> Option<Self> {
        if !Fe::is_canonical_le_masked(bytes) {
            return None;
        }
        let sign = (bytes[31] >> 7) & 1;
        let y = Fe::from_le_bytes_masked(bytes);
        let y2 = y.sq();
        let d = ed_d();
        let u = y2.sub(Fe::ONE);
        let v = d.mul(y2).add(Fe::ONE);
        let v3 = v.sq().mul(v);
        let v7 = v3.sq().mul(v);
        let mut x = u.mul(v3).mul(u.mul(v7).pow_p_minus_5_div_8());
        let vx2 = v.mul(x.sq());
        if !vx2.ct_eq(u) {
            if vx2.ct_eq(u.neg()) {
                x = x.mul(ed_sqrt_m1());
            } else {
                return None;
            }
        }
        if x.is_zero() && sign == 1 {
            // RFC 8032 §5.1.3 rejects non-canonical negative zero.
            return None;
        }
        if (x.to_bytes()[0] & 1) != sign {
            x = x.neg();
        }
        Some(Self {
            x,
            y,
            z: Fe::ONE,
            t: x.mul(y),
        })
    }

    fn eq_point(self, rhs: Self) -> bool {
        self.x.mul(rhs.z).ct_eq(rhs.x.mul(self.z)) && self.y.mul(rhs.z).ct_eq(rhs.y.mul(self.z))
    }
}

/// Group order L = 2^252 + 27742317777372353535851937790883648493 in 4 x u64 LE limbs.
const ED25519_L: [u64; 4] = [
    0x5812_631a_5cf5_d3ed,
    0x14de_f9de_a2f7_9cd6,
    0x0000_0000_0000_0000,
    0x1000_0000_0000_0000,
];

fn u256_cmp(a: &[u64; 4], b: &[u64; 4]) -> core::cmp::Ordering {
    for i in (0..4).rev() {
        match a[i].cmp(&b[i]) {
            core::cmp::Ordering::Equal => continue,
            ord => return ord,
        }
    }
    core::cmp::Ordering::Equal
}

fn u256_sub(a: &[u64; 4], b: &[u64; 4]) -> [u64; 4] {
    let mut out = [0u64; 4];
    let mut borrow = 0u128;
    for i in 0..4 {
        let lhs = u128::from(a[i]);
        let rhs = u128::from(b[i]) + borrow;
        if lhs >= rhs {
            out[i] = (lhs - rhs) as u64;
            borrow = 0;
        } else {
            out[i] = ((1u128 << 64) + lhs - rhs) as u64;
            borrow = 1;
        }
    }
    out
}

fn scalar_from_le_bytes(b: &[u8; 32]) -> [u64; 4] {
    [
        u64::from_le_bytes(b[0..8].try_into().expect("8")),
        u64::from_le_bytes(b[8..16].try_into().expect("8")),
        u64::from_le_bytes(b[16..24].try_into().expect("8")),
        u64::from_le_bytes(b[24..32].try_into().expect("8")),
    ]
}

fn scalar_to_le_bytes(w: &[u64; 4]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[0..8].copy_from_slice(&w[0].to_le_bytes());
    out[8..16].copy_from_slice(&w[1].to_le_bytes());
    out[16..24].copy_from_slice(&w[2].to_le_bytes());
    out[24..32].copy_from_slice(&w[3].to_le_bytes());
    out
}

fn scalar_is_canonical(s: &[u8; 32]) -> bool {
    u256_cmp(&scalar_from_le_bytes(s), &ED25519_L) == core::cmp::Ordering::Less
}

/// Reduces a 64-byte little-endian integer modulo L. Because L < 2^253, `2*L < 2^254 < 2^256`,
/// so bit-by-bit doubling and conditional subtraction never overflows `[u64; 4]`.
fn scalar_reduce_512(bytes: &[u8; 64]) -> [u8; 32] {
    let mut rem = [0u64; 4];
    for byte_idx in (0..64).rev() {
        let byte = bytes[byte_idx];
        for bit_idx in (0..8).rev() {
            let bit = u64::from((byte >> bit_idx) & 1);
            let c0 = rem[0] >> 63;
            let c1 = rem[1] >> 63;
            let c2 = rem[2] >> 63;
            rem[0] = (rem[0] << 1) | bit;
            rem[1] = (rem[1] << 1) | c0;
            rem[2] = (rem[2] << 1) | c1;
            rem[3] = (rem[3] << 1) | c2;
            if u256_cmp(&rem, &ED25519_L) != core::cmp::Ordering::Less {
                rem = u256_sub(&rem, &ED25519_L);
            }
        }
    }
    scalar_to_le_bytes(&rem)
}

fn scalar_mul_add_mod_l(k_le: &[u8; 32], a_le: &[u8; 32], r_le: &[u8; 32]) -> [u8; 32] {
    let k = scalar_from_le_bytes(k_le);
    let a = scalar_from_le_bytes(a_le);
    let r = scalar_from_le_bytes(r_le);
    let mut prod = [0u64; 8];
    for i in 0..4 {
        let mut carry = 0u128;
        for j in 0..4 {
            let sum = u128::from(prod[i + j]) + u128::from(k[i]) * u128::from(a[j]) + carry;
            prod[i + j] = sum as u64;
            carry = sum >> 64;
        }
        prod[i + 4] = prod[i + 4].wrapping_add(carry as u64);
    }
    let mut carry = 0u128;
    for i in 0..4 {
        let sum = u128::from(prod[i]) + u128::from(r[i]) + carry;
        prod[i] = sum as u64;
        carry = sum >> 64;
    }
    for slot in prod.iter_mut().skip(4) {
        let sum = u128::from(*slot) + carry;
        *slot = sum as u64;
        carry = sum >> 64;
    }
    let mut wide = [0u8; 64];
    for (i, w) in prod.iter().enumerate() {
        wide[i * 8..(i + 1) * 8].copy_from_slice(&w.to_le_bytes());
    }
    scalar_reduce_512(&wide)
}

/// Derives the RFC 8032 Ed25519 compressed public key from a 32-byte seed.
pub fn ed25519_public_key_from_seed(seed: &[u8; 32]) -> [u8; 32] {
    let h = sha512(seed);
    let mut a = [0u8; 32];
    a.copy_from_slice(&h[0..32]);
    a[0] &= 248;
    a[31] &= 127;
    a[31] |= 64;
    EdPoint::base_point().scalar_mul(&a).compress()
}

/// Produces a deterministic RFC 8032 Ed25519 signature over `msg` from a 32-byte seed.
pub fn ed25519_sign(seed: &[u8; 32], msg: &[u8]) -> [u8; 64] {
    let h = sha512(seed);
    let mut a = [0u8; 32];
    a.copy_from_slice(&h[0..32]);
    a[0] &= 248;
    a[31] &= 127;
    a[31] |= 64;
    let prefix = &h[32..64];
    let base = EdPoint::base_point();
    let pk = base.scalar_mul(&a).compress();
    let r = scalar_reduce_512(&sha512_parts(&[prefix, msg]));
    let r_enc = base.scalar_mul(&r).compress();
    let k = scalar_reduce_512(&sha512_parts(&[&r_enc, &pk, msg]));
    let s = scalar_mul_add_mod_l(&k, &a, &r);
    let mut sig = [0u8; 64];
    sig[0..32].copy_from_slice(&r_enc);
    sig[32..64].copy_from_slice(&s);
    sig
}

/// Strict RFC 8032 Ed25519 signature verifier: enforces canonical `S < L`, canonical point
/// encodings for `public_key` and `R`, and `[S]B == R + [k]A`.
pub fn ed25519_verify(public_key: &[u8; 32], msg: &[u8], signature: &[u8; 64]) -> bool {
    let r_bytes: [u8; 32] = signature[0..32].try_into().expect("32");
    let s_bytes: [u8; 32] = signature[32..64].try_into().expect("32");
    if !scalar_is_canonical(&s_bytes) {
        return false;
    }
    let Some(a_point) = EdPoint::decompress(public_key) else {
        return false;
    };
    let Some(r_point) = EdPoint::decompress(&r_bytes) else {
        return false;
    };
    let k = scalar_reduce_512(&sha512_parts(&[&r_bytes, public_key, msg]));
    let base = EdPoint::base_point();
    let lhs = base.scalar_mul(&s_bytes);
    let d = ed_d();
    let two_d = d.add(d);
    let rhs = r_point.add(a_point.scalar_mul(&k), two_d);
    lhs.eq_point(rhs)
}

// ============================================================================
// W6: Statement ABI v2 (`TLSTMT02` / `TLBRDG02` / Nova V2 34-element inputs)
// ============================================================================

/// Splits a 32-byte digest into two big-endian `u128` limbs (no modular reduction).
pub fn digest_to_be_u128_limbs(digest: &[u8; 32]) -> [u128; 2] {
    let hi = u128::from_be_bytes(digest[0..16].try_into().expect("16"));
    let lo = u128::from_be_bytes(digest[16..32].try_into().expect("16"));
    [hi, lo]
}

/// Reconstructs a 32-byte digest from two big-endian `u128` limbs.
pub fn be_u128_limbs_to_digest(limbs: [u128; 2]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[0..16].copy_from_slice(&limbs[0].to_be_bytes());
    out[16..32].copy_from_slice(&limbs[1].to_be_bytes());
    out
}

/// Encodes a `u128` value as a canonical 32-byte little-endian Pallas scalar (`< 2^128 < Fq::MODULUS`).
pub fn u128_to_pallas_scalar(v: u128) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[0..16].copy_from_slice(&v.to_le_bytes());
    out
}

/// Decodes a 32-byte little-endian Pallas scalar back to `u128`, rejecting any non-zero upper 16 bytes.
pub fn pallas_scalar_to_u128(bytes: &[u8; 32]) -> Result<u128, NearBridgeError> {
    if bytes[16..32] != [0u8; 16] {
        return Err(NearBridgeError::InvalidNovaPublicInputs(
            "u128 limb upper bytes non-zero",
        ));
    }
    Ok(u128::from_le_bytes(bytes[0..16].try_into().expect("16")))
}

/// Encodes a `u64` value as a canonical 32-byte little-endian Pallas scalar.
pub fn u64_to_pallas_scalar(v: u64) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[0..8].copy_from_slice(&v.to_le_bytes());
    out
}

/// Decodes a 32-byte little-endian Pallas scalar back to `u64`, rejecting any non-zero upper 24 bytes.
pub fn pallas_scalar_to_u64(bytes: &[u8; 32]) -> Result<u64, NearBridgeError> {
    if bytes[8..32] != [0u8; 24] {
        return Err(NearBridgeError::InvalidNovaPublicInputs(
            "u64 scalar upper bytes non-zero",
        ));
    }
    Ok(u64::from_le_bytes(bytes[0..8].try_into().expect("8")))
}

/// Encodes a 32-byte digest into two canonical 32-byte little-endian Pallas scalars `[hi, lo]`.
pub fn digest_to_pallas_limbs(digest: &[u8; 32]) -> [[u8; 32]; 2] {
    let [hi, lo] = digest_to_be_u128_limbs(digest);
    [u128_to_pallas_scalar(hi), u128_to_pallas_scalar(lo)]
}

/// Decodes two canonical Pallas scalar limbs `[hi, lo]` back to the exact 32-byte digest.
pub fn pallas_limbs_to_digest(hi: &[u8; 32], lo: &[u8; 32]) -> Result<[u8; 32], NearBridgeError> {
    Ok(be_u128_limbs_to_digest([
        pallas_scalar_to_u128(hi)?,
        pallas_scalar_to_u128(lo)?,
    ]))
}

/// Empty deposit-list accumulator commitment (`NOVA_STATEMENT_V2.md` §2 index 14..15).
pub fn deposit_list_acc_empty() -> [u8; 32] {
    tagged_sha256("TLBRIDGE/DEPOSIT-LIST-EMPTY/V1", &[])
}

/// One step of the deposit-list hash chain accumulator (`NOVA_STATEMENT_V2.md` §3 step P7).
pub fn deposit_list_acc_step(
    acc: &[u8; 32],
    deposit_id: &[u8; 32],
    candidate_id: &[u8; 32],
    recipient_script_hash: &[u8; 32],
    amount: u64,
) -> [u8; 32] {
    let amt_le = amount.to_le_bytes();
    tagged_sha256(
        "TLBRIDGE/DEPOSIT-LIST-STEP/V1",
        &[
            acc,
            deposit_id,
            candidate_id,
            recipient_script_hash,
            &amt_le,
        ],
    )
}

/// Canonical Statement ABI v2 (`TLSTMT02`, 576 bytes; `NOVA_STATEMENT_V2.md` & Audit H6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlStatementV2 {
    // 15 x 32-byte digests (480 bytes)
    pub domain: [u8; 32],
    pub program: [u8; 32],
    pub prev_program: [u8; 32],
    pub key: [u8; 32],
    pub previous_root: [u8; 32],
    pub next_root: [u8; 32],
    pub parent_block: [u8; 32],
    pub tip_block: [u8; 32],
    pub near_final_block: [u8; 32],
    pub lc_epoch_id: [u8; 32],
    pub lc_bp_hash: [u8; 32],
    pub nullifier_root_in: [u8; 32],
    pub nullifier_root_out: [u8; 32],
    pub deposit_root: [u8; 32],
    pub exit_root: [u8; 32],
    // 11 x u64le integers (88 bytes)
    pub epoch: u64,
    pub verifier_epoch: u64,
    pub lc_height: u64,
    pub first_height: u64,
    pub last_height: u64,
    pub deposit_count: u64,
    pub exit_count: u64,
    pub deposited: u64,
    pub minted: u64,
    pub burned: u64,
    pub paid: u64,
}

impl TlStatementV2 {
    /// Checks all syntactic, interval, continuity, and supply inequalities.
    pub fn validate(&self) -> Result<(), NearBridgeError> {
        if self.epoch == 0 {
            return Err(NearBridgeError::InvalidStatementInvariant(
                "epoch must be >= 1",
            ));
        }
        if self.verifier_epoch == 0 {
            return Err(NearBridgeError::InvalidStatementInvariant(
                "verifier_epoch must be >= 1",
            ));
        }
        if self.program == [0; 32] {
            return Err(NearBridgeError::InvalidStatementInvariant(
                "program must be non-zero",
            ));
        }
        let is_zero_prev = self.prev_program == [0; 32];
        if (self.verifier_epoch == 1) != is_zero_prev {
            return Err(NearBridgeError::InvalidStatementInvariant(
                "prev_program must be all-zero iff verifier_epoch == 1",
            ));
        }
        if self.prev_program == self.program {
            return Err(NearBridgeError::InvalidStatementInvariant(
                "prev_program must differ from program",
            ));
        }
        if self.previous_root == self.next_root {
            return Err(NearBridgeError::InvalidStatementInvariant(
                "previous_root must differ from next_root",
            ));
        }
        if self.first_height > self.last_height {
            return Err(NearBridgeError::InvalidStatementInvariant(
                "first_height must be <= last_height",
            ));
        }
        if !(self.deposited >= self.minted
            && self.minted >= self.burned
            && self.burned >= self.paid)
        {
            return Err(NearBridgeError::InvalidStatementInvariant(
                "supply invariant D >= M >= B >= R violated",
            ));
        }
        Ok(())
    }

    /// Encodes into the exact 576-byte `TLSTMT02` binary wire format.
    pub fn encode(&self) -> Result<[u8; TLSTMT02_LEN], NearBridgeError> {
        self.validate()?;
        let mut out = [0u8; TLSTMT02_LEN];
        out[0..8].copy_from_slice(TLSTMT02_MAGIC);
        let digests: [&[u8; 32]; 15] = [
            &self.domain,
            &self.program,
            &self.prev_program,
            &self.key,
            &self.previous_root,
            &self.next_root,
            &self.parent_block,
            &self.tip_block,
            &self.near_final_block,
            &self.lc_epoch_id,
            &self.lc_bp_hash,
            &self.nullifier_root_in,
            &self.nullifier_root_out,
            &self.deposit_root,
            &self.exit_root,
        ];
        let mut p = 8usize;
        for d in digests {
            out[p..p + 32].copy_from_slice(d);
            p += 32;
        }
        let nums: [u64; 11] = [
            self.epoch,
            self.verifier_epoch,
            self.lc_height,
            self.first_height,
            self.last_height,
            self.deposit_count,
            self.exit_count,
            self.deposited,
            self.minted,
            self.burned,
            self.paid,
        ];
        for n in nums {
            out[p..p + 8].copy_from_slice(&n.to_le_bytes());
            p += 8;
        }
        debug_assert_eq!(p, TLSTMT02_LEN);
        Ok(out)
    }

    /// Decodes from an exact 576-byte `TLSTMT02` buffer and validates all invariants.
    pub fn decode(raw: &[u8]) -> Result<Self, NearBridgeError> {
        if raw.len() != TLSTMT02_LEN {
            return Err(NearBridgeError::InvalidStatementLength {
                expected: TLSTMT02_LEN,
                got: raw.len(),
            });
        }
        if &raw[0..8] != TLSTMT02_MAGIC {
            return Err(NearBridgeError::InvalidStatementMagic);
        }
        let d = |idx: usize| -> [u8; 32] {
            let start = 8 + idx * 32;
            raw[start..start + 32].try_into().expect("32")
        };
        let n = |idx: usize| -> u64 {
            let start = 8 + 15 * 32 + idx * 8;
            u64::from_le_bytes(raw[start..start + 8].try_into().expect("8"))
        };
        let stmt = Self {
            domain: d(0),
            program: d(1),
            prev_program: d(2),
            key: d(3),
            previous_root: d(4),
            next_root: d(5),
            parent_block: d(6),
            tip_block: d(7),
            near_final_block: d(8),
            lc_epoch_id: d(9),
            lc_bp_hash: d(10),
            nullifier_root_in: d(11),
            nullifier_root_out: d(12),
            deposit_root: d(13),
            exit_root: d(14),
            epoch: n(0),
            verifier_epoch: n(1),
            lc_height: n(2),
            first_height: n(3),
            last_height: n(4),
            deposit_count: n(5),
            exit_count: n(6),
            deposited: n(7),
            minted: n(8),
            burned: n(9),
            paid: n(10),
        };
        stmt.validate()?;
        Ok(stmt)
    }

    /// SHA-256 digest of the canonical 576-byte wire encoding.
    pub fn digest(&self) -> Result<[u8; 32], NearBridgeError> {
        Ok(sha256(&self.encode()?))
    }

    /// 40-byte Bitcoin anchor OP_RETURN packet: `"TLBRDG02" || SHA-256(wire)`.
    pub fn bitcoin_packet(&self) -> Result<[u8; TLBRDG02_LEN], NearBridgeError> {
        let digest = self.digest()?;
        let mut out = [0u8; TLBRDG02_LEN];
        out[0..8].copy_from_slice(TLBRDG02_MAGIC);
        out[8..40].copy_from_slice(&digest);
        Ok(out)
    }
}

/// 34-element Nova V2 public input vector (`z0 || zn`, arity 17; `NOVA_STATEMENT_V2.md` §2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NovaV2PublicInputs {
    pub binding: [u8; 32],
    pub domain: [u8; 32],
    pub checkpoint_head_hash: [u8; 32],
    pub checkpoint_epoch_id: [u8; 32],
    pub checkpoint_bp_hash: [u8; 32],
    pub checkpoint_height: u64,
    pub final_head_hash: [u8; 32],
    pub final_epoch_id: [u8; 32],
    pub final_bp_hash: [u8; 32],
    pub final_height: u64,
    pub nullifier_root_in: [u8; 32],
    pub nullifier_root_out: [u8; 32],
    pub deposit_count: u64,
    pub retained_sum: u64,
    pub deposit_list_acc_out: [u8; 32],
    pub statement_version: u64,
}

impl NovaV2PublicInputs {
    pub fn validate(&self) -> Result<(), NearBridgeError> {
        if Fq::from_repr(&self.binding).is_err() {
            return Err(NearBridgeError::InvalidNovaPublicInputs(
                "binding element is not a canonical Pallas scalar",
            ));
        }
        if self.final_height < self.checkpoint_height {
            return Err(NearBridgeError::InvalidNovaPublicInputs(
                "final_height < checkpoint_height",
            ));
        }
        if self.statement_version < 2 {
            return Err(NearBridgeError::InvalidNovaPublicInputs(
                "statement_version must be >= 2",
            ));
        }
        Ok(())
    }

    /// Encodes into the exact 34-element `z0 || zn` Pallas scalar array (`arity = 17`).
    pub fn encode(&self) -> Result<[[u8; 32]; NOVA_V2_PUBLIC_INPUT_COUNT], NearBridgeError> {
        self.validate()?;
        let mut out = [[0u8; 32]; NOVA_V2_PUBLIC_INPUT_COUNT];
        let dom = digest_to_pallas_limbs(&self.domain);
        let cp_head = digest_to_pallas_limbs(&self.checkpoint_head_hash);
        let cp_epoch = digest_to_pallas_limbs(&self.checkpoint_epoch_id);
        let cp_bp = digest_to_pallas_limbs(&self.checkpoint_bp_hash);
        let fn_head = digest_to_pallas_limbs(&self.final_head_hash);
        let fn_epoch = digest_to_pallas_limbs(&self.final_epoch_id);
        let fn_bp = digest_to_pallas_limbs(&self.final_bp_hash);
        let nul_in = digest_to_pallas_limbs(&self.nullifier_root_in);
        let nul_out = digest_to_pallas_limbs(&self.nullifier_root_out);
        let list_empty = digest_to_pallas_limbs(&deposit_list_acc_empty());
        let list_out = digest_to_pallas_limbs(&self.deposit_list_acc_out);
        let ver = u64_to_pallas_scalar(self.statement_version);

        // z0 (indices 0..17)
        out[0] = self.binding;
        out[1] = dom[0];
        out[2] = dom[1];
        out[3] = cp_head[0];
        out[4] = cp_head[1];
        out[5] = cp_epoch[0];
        out[6] = cp_epoch[1];
        out[7] = cp_bp[0];
        out[8] = cp_bp[1];
        out[9] = u64_to_pallas_scalar(self.checkpoint_height);
        out[10] = nul_in[0];
        out[11] = nul_in[1];
        out[12] = u64_to_pallas_scalar(0);
        out[13] = u64_to_pallas_scalar(0);
        out[14] = list_empty[0];
        out[15] = list_empty[1];
        out[16] = ver;

        // zn (indices 17..34)
        out[17] = self.binding;
        out[18] = dom[0];
        out[19] = dom[1];
        out[20] = fn_head[0];
        out[21] = fn_head[1];
        out[22] = fn_epoch[0];
        out[23] = fn_epoch[1];
        out[24] = fn_bp[0];
        out[25] = fn_bp[1];
        out[26] = u64_to_pallas_scalar(self.final_height);
        out[27] = nul_out[0];
        out[28] = nul_out[1];
        out[29] = u64_to_pallas_scalar(self.deposit_count);
        out[30] = u64_to_pallas_scalar(self.retained_sum);
        out[31] = list_out[0];
        out[32] = list_out[1];
        out[33] = ver;
        Ok(out)
    }

    /// Decodes a 34-element `z0 || zn` vector and enforces all copied-lane and initial-zero rules.
    pub fn decode(inputs: &[[u8; 32]]) -> Result<Self, NearBridgeError> {
        if inputs.len() != NOVA_V2_PUBLIC_INPUT_COUNT {
            return Err(NearBridgeError::InvalidNovaPublicInputs(
                "expected 34 public inputs (arity 17)",
            ));
        }
        if inputs[0] != inputs[17] {
            return Err(NearBridgeError::InvalidNovaPublicInputs(
                "binding lane not preserved",
            ));
        }
        if inputs[1] != inputs[18] || inputs[2] != inputs[19] {
            return Err(NearBridgeError::InvalidNovaPublicInputs(
                "domain lanes not preserved",
            ));
        }
        if pallas_scalar_to_u64(&inputs[12])? != 0 || pallas_scalar_to_u64(&inputs[13])? != 0 {
            return Err(NearBridgeError::InvalidNovaPublicInputs(
                "z0 counters k and sum must be 0",
            ));
        }
        let expected_empty = deposit_list_acc_empty();
        if pallas_limbs_to_digest(&inputs[14], &inputs[15])? != expected_empty {
            return Err(NearBridgeError::InvalidNovaPublicInputs(
                "z0 deposit list accumulator must equal empty accumulator",
            ));
        }
        if inputs[16] != inputs[33] {
            return Err(NearBridgeError::InvalidNovaPublicInputs(
                "statement_version lane not preserved",
            ));
        }
        let out = Self {
            binding: inputs[0],
            domain: pallas_limbs_to_digest(&inputs[1], &inputs[2])?,
            checkpoint_head_hash: pallas_limbs_to_digest(&inputs[3], &inputs[4])?,
            checkpoint_epoch_id: pallas_limbs_to_digest(&inputs[5], &inputs[6])?,
            checkpoint_bp_hash: pallas_limbs_to_digest(&inputs[7], &inputs[8])?,
            checkpoint_height: pallas_scalar_to_u64(&inputs[9])?,
            final_head_hash: pallas_limbs_to_digest(&inputs[20], &inputs[21])?,
            final_epoch_id: pallas_limbs_to_digest(&inputs[22], &inputs[23])?,
            final_bp_hash: pallas_limbs_to_digest(&inputs[24], &inputs[25])?,
            final_height: pallas_scalar_to_u64(&inputs[26])?,
            nullifier_root_in: pallas_limbs_to_digest(&inputs[10], &inputs[11])?,
            nullifier_root_out: pallas_limbs_to_digest(&inputs[27], &inputs[28])?,
            deposit_count: pallas_scalar_to_u64(&inputs[29])?,
            retained_sum: pallas_scalar_to_u64(&inputs[30])?,
            deposit_list_acc_out: pallas_limbs_to_digest(&inputs[31], &inputs[32])?,
            statement_version: pallas_scalar_to_u64(&inputs[16])?,
        };
        out.validate()?;
        Ok(out)
    }

    /// Produces the 10 `ZkProgramExt::z0_pins` (`indices [1..=9, 16]`) pinning this domain's
    /// checkpoint start state and statement version for `RegisterZkProgram`.
    pub fn z0_pins(&self) -> Result<Vec<ZkInputPin>, NearBridgeError> {
        let encoded = self.encode()?;
        Ok(NOVA_V2_Z0_PIN_INDICES
            .into_iter()
            .map(|index| ZkInputPin {
                index,
                value: encoded[index as usize],
            })
            .collect())
    }
}

// ============================================================================
// NEARHEAD01: Exact nearcore Borsh serialization & stateful light client
// ============================================================================

/// nearcore `near_crypto::PublicKey` Borsh encoding (`0 = ED25519`, `1 = SECP256K1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NearPublicKey {
    Ed25519([u8; 32]),
    Secp256k1([u8; 64]),
}

impl NearPublicKey {
    pub fn borsh_encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Self::Ed25519(pk) => {
                out.push(0u8);
                out.extend_from_slice(pk);
            }
            Self::Secp256k1(pk) => {
                out.push(1u8);
                out.extend_from_slice(pk);
            }
        }
    }

    pub fn borsh_encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(65);
        self.borsh_encode_into(&mut out);
        out
    }
}

/// nearcore `ValidatorStake` Borsh encoding:
/// - `V1`: untagged `ValidatorStakeV1` (`account_id || public_key || u128le(stake)`)
/// - `V2`: versioned `ValidatorStake` enum (`0u8 || account_id || public_key || u128le(stake)`)
///   used by nearcore `BlockHeaderV3+` `compute_bp_hash`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NearValidatorStake {
    V1 {
        account_id: String,
        public_key: NearPublicKey,
        stake: u128,
    },
    V2 {
        account_id: String,
        public_key: NearPublicKey,
        stake: u128,
    },
}

impl NearValidatorStake {
    pub fn account_id(&self) -> &str {
        match self {
            Self::V1 { account_id, .. } | Self::V2 { account_id, .. } => account_id,
        }
    }

    pub fn public_key(&self) -> NearPublicKey {
        match self {
            Self::V1 { public_key, .. } | Self::V2 { public_key, .. } => *public_key,
        }
    }

    pub fn stake(&self) -> u128 {
        match self {
            Self::V1 { stake, .. } | Self::V2 { stake, .. } => *stake,
        }
    }

    pub fn borsh_encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Self::V1 {
                account_id,
                public_key,
                stake,
            } => {
                out.extend_from_slice(&(account_id.len() as u32).to_le_bytes());
                out.extend_from_slice(account_id.as_bytes());
                public_key.borsh_encode_into(out);
                out.extend_from_slice(&stake.to_le_bytes());
            }
            Self::V2 {
                account_id,
                public_key,
                stake,
            } => {
                out.push(0u8); // ValidatorStake::V1 enum discriminant in BlockHeaderV3+
                out.extend_from_slice(&(account_id.len() as u32).to_le_bytes());
                out.extend_from_slice(account_id.as_bytes());
                public_key.borsh_encode_into(out);
                out.extend_from_slice(&stake.to_le_bytes());
            }
        }
    }

    pub fn borsh_encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(96);
        self.borsh_encode_into(&mut out);
        out
    }
}

/// Exact nearcore `compute_bp_hash`: `SHA256(u32le(len) || borsh(bp_0) || ... || borsh(bp_{n-1}))`.
pub fn compute_next_bp_hash(bps: &[NearValidatorStake]) -> [u8; 32] {
    let mut buf = Vec::with_capacity(4 + bps.len() * 80);
    buf.extend_from_slice(&(bps.len() as u32).to_le_bytes());
    for bp in bps {
        bp.borsh_encode_into(&mut buf);
    }
    sha256(&buf)
}

/// Exact nearcore `BlockHeaderInnerLite` (208-byte canonical Borsh serialization).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NearBlockHeaderInnerLite {
    pub height: u64,
    pub epoch_id: [u8; 32],
    pub next_epoch_id: [u8; 32],
    pub prev_state_root: [u8; 32],
    pub outcome_root: [u8; 32],
    pub timestamp: u64,
    pub next_bp_hash: [u8; 32],
    pub block_merkle_root: [u8; 32],
}

impl NearBlockHeaderInnerLite {
    pub const BORSH_LEN: usize = 208;

    pub fn borsh_encode(&self) -> [u8; Self::BORSH_LEN] {
        let mut out = [0u8; Self::BORSH_LEN];
        out[0..8].copy_from_slice(&self.height.to_le_bytes());
        out[8..40].copy_from_slice(&self.epoch_id);
        out[40..72].copy_from_slice(&self.next_epoch_id);
        out[72..104].copy_from_slice(&self.prev_state_root);
        out[104..136].copy_from_slice(&self.outcome_root);
        out[136..144].copy_from_slice(&self.timestamp.to_le_bytes());
        out[144..176].copy_from_slice(&self.next_bp_hash);
        out[176..208].copy_from_slice(&self.block_merkle_root);
        out
    }

    pub fn hash(&self) -> [u8; 32] {
        sha256(&self.borsh_encode())
    }
}

/// Exact nearcore `combine_hash(a, b) = SHA256(a || b)`.
pub fn near_combine_hash(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    let mut buf = [0u8; 64];
    buf[0..32].copy_from_slice(a);
    buf[32..64].copy_from_slice(b);
    sha256(&buf)
}

/// Exact nearcore block hash:
/// `SHA256(SHA256(SHA256(borsh(inner_lite)) || inner_rest_hash) || prev_block_hash)`.
pub fn near_block_hash(
    inner_lite: &NearBlockHeaderInnerLite,
    inner_rest_hash: &[u8; 32],
    prev_block_hash: &[u8; 32],
) -> [u8; 32] {
    let inner_lite_hash = inner_lite.hash();
    let inner_hash = near_combine_hash(&inner_lite_hash, inner_rest_hash);
    near_combine_hash(&inner_hash, prev_block_hash)
}

/// Exact nearcore `ApprovalInner` + `Approval::get_data_for_sig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NearApprovalInner {
    Endorsement([u8; 32]),
    Skip(u64),
}

impl NearApprovalInner {
    pub fn encode_data_for_sig(&self, target_height: u64) -> Vec<u8> {
        match self {
            Self::Endorsement(parent_hash) => {
                let mut out = Vec::with_capacity(41);
                out.push(0u8);
                out.extend_from_slice(parent_hash);
                out.extend_from_slice(&target_height.to_le_bytes());
                out
            }
            Self::Skip(parent_height) => {
                let mut out = Vec::with_capacity(17);
                out.push(1u8);
                out.extend_from_slice(&parent_height.to_le_bytes());
                out.extend_from_slice(&target_height.to_le_bytes());
                out
            }
        }
    }
}

/// Exact 41-byte `ApprovalInner::Endorsement(block_hash) || u64le(target_height)` payload.
pub fn encode_approval_endorsement_msg(block_hash: &[u8; 32], target_height: u64) -> [u8; 41] {
    let mut out = [0u8; 41];
    out[0] = 0u8;
    out[1..33].copy_from_slice(block_hash);
    out[33..41].copy_from_slice(&target_height.to_le_bytes());
    out
}

/// One producer approval signature in a NEAR light-client block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NearApproval {
    pub producer_index: usize,
    pub signature: [u8; 64],
}

/// NEAR light-client update block matching nearcore `LightClientBlockView`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearLightClientBlock {
    pub prev_block_hash: [u8; 32],
    pub next_block_inner_hash: [u8; 32],
    pub inner_lite: NearBlockHeaderInnerLite,
    pub inner_rest_hash: [u8; 32],
    /// Optional producer set for `inner_lite.next_epoch_id` (verified against `inner_lite.next_bp_hash`).
    pub next_bps: Option<Vec<NearValidatorStake>>,
    /// Optional reveal of the current block's epoch producer set when entering `next_epoch_id`
    /// without a prior pre-reveal (verified against the client's committed `next_bps_hash`).
    pub current_epoch_bps_reveal: Option<Vec<NearValidatorStake>>,
    /// Target height signed in `Approval::get_data_for_sig` (`>= inner_lite.height + 2`).
    pub approval_target_height: u64,
    pub approvals: Vec<NearApproval>,
}

impl NearLightClientBlock {
    pub fn compute_block_hash(&self) -> [u8; 32] {
        near_block_hash(
            &self.inner_lite,
            &self.inner_rest_hash,
            &self.prev_block_hash,
        )
    }

    pub fn compute_next_block_hash(&self, current_block_hash: &[u8; 32]) -> [u8; 32] {
        near_combine_hash(&self.next_block_inner_hash, current_block_hash)
    }
}

/// Authenticated NEAR header retained by `NearLightClient`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthenticatedNearHeader {
    pub block_hash: [u8; 32],
    pub height: u64,
    pub epoch_id: [u8; 32],
    pub next_epoch_id: [u8; 32],
    pub outcome_root: [u8; 32],
    pub block_merkle_root: [u8; 32],
    pub bp_hash: [u8; 32],
    pub next_bp_hash: [u8; 32],
}

/// Slashable equivocation evidence recorded when two distinct >2/3-signed headers appear
/// at the same height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EquivocationEvidence {
    pub height: u64,
    pub first_block_hash: [u8; 32],
    pub conflicting_block_hash: [u8; 32],
}

fn validate_producer_set(bps: &[NearValidatorStake]) -> Result<u128, NearBridgeError> {
    if bps.is_empty() || bps.len() > MAX_NEAR_PRODUCERS {
        return Err(NearBridgeError::InvalidProducerSet(
            "producer set empty or exceeds cap",
        ));
    }
    let mut total = 0u128;
    for bp in bps {
        if !is_valid_near_account(bp.account_id()) {
            return Err(NearBridgeError::InvalidProducerSet(
                "invalid validator account id",
            ));
        }
        if bp.stake() == 0 {
            return Err(NearBridgeError::InvalidProducerSet(
                "validator stake must be positive",
            ));
        }
        total = total
            .checked_add(bp.stake())
            .ok_or(NearBridgeError::ArithmeticOverflow)?;
    }
    Ok(total)
}

/// Stateful `NEARHEAD01` light client initialized from a pinned genesis/checkpoint.
/// Relayers, admins, and RPCs can only submit signed headers; no arbitrary head setter exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearLightClient {
    head_hash: [u8; 32],
    head_height: u64,
    epoch_id: [u8; 32],
    next_epoch_id: [u8; 32],
    current_bps: Vec<NearValidatorStake>,
    current_bp_hash: [u8; 32],
    next_bps_hash: [u8; 32],
    next_bps: Option<Vec<NearValidatorStake>>,
    finalized_headers: BTreeMap<[u8; 32], AuthenticatedNearHeader>,
    by_height: BTreeMap<u64, [u8; 32]>,
    frozen: bool,
    equivocation_evidence: Vec<EquivocationEvidence>,
}

impl NearLightClient {
    /// Creates a light client pinned to a trusted genesis or checkpoint header.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        head_hash: [u8; 32],
        epoch_id: [u8; 32],
        next_epoch_id: [u8; 32],
        height: u64,
        outcome_root: [u8; 32],
        block_merkle_root: [u8; 32],
        current_bps: Vec<NearValidatorStake>,
        next_bps_hash: [u8; 32],
    ) -> Result<Self, NearBridgeError> {
        validate_producer_set(&current_bps)?;
        let current_bp_hash = compute_next_bp_hash(&current_bps);
        let initial = AuthenticatedNearHeader {
            block_hash: head_hash,
            height,
            epoch_id,
            next_epoch_id,
            outcome_root,
            block_merkle_root,
            bp_hash: current_bp_hash,
            next_bp_hash: next_bps_hash,
        };
        let mut finalized_headers = BTreeMap::new();
        finalized_headers.insert(head_hash, initial);
        let mut by_height = BTreeMap::new();
        by_height.insert(height, head_hash);
        Ok(Self {
            head_hash,
            head_height: height,
            epoch_id,
            next_epoch_id,
            current_bps,
            current_bp_hash,
            next_bps_hash,
            next_bps: None,
            finalized_headers,
            by_height,
            frozen: false,
            equivocation_evidence: Vec::new(),
        })
    }

    pub fn head_hash(&self) -> [u8; 32] {
        self.head_hash
    }

    pub fn head_height(&self) -> u64 {
        self.head_height
    }

    pub fn epoch_id(&self) -> [u8; 32] {
        self.epoch_id
    }

    pub fn next_epoch_id(&self) -> [u8; 32] {
        self.next_epoch_id
    }

    pub fn current_bp_hash(&self) -> [u8; 32] {
        self.current_bp_hash
    }

    pub fn next_bps_hash(&self) -> [u8; 32] {
        self.next_bps_hash
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    pub fn equivocation_evidence(&self) -> &[EquivocationEvidence] {
        &self.equivocation_evidence
    }

    pub fn finalized_header(&self, block_hash: &[u8; 32]) -> Option<&AuthenticatedNearHeader> {
        self.finalized_headers.get(block_hash)
    }

    /// Verifies and applies one NEAR light-client block update, checking:
    /// 1. Client is not frozen from prior equivocation.
    /// 2. Valid positive height and `approval_target_height >= height + 2`.
    /// 3. Epoch continuity (same epoch or `next_epoch_id`) and committed `next_bp_hash`.
    /// 4. Distinct producer indices, Ed25519 signature verification over exact nearcore
    ///    `ApprovalInner::Endorsement(next_block_hash) || target_height_le`, and
    ///    checked u128 `3 * signed_stake > 2 * total_stake`.
    /// 5. Equivocation detection at same height -> immediate permanent freeze + evidence.
    /// 6. Strictly monotonic height advancement.
    pub fn verify_and_apply_header(
        &mut self,
        block: &NearLightClientBlock,
    ) -> Result<AuthenticatedNearHeader, NearBridgeError> {
        if self.frozen {
            return Err(NearBridgeError::LightClientFrozen);
        }
        if block.inner_lite.height == 0 {
            return Err(NearBridgeError::InvalidHeight);
        }
        let min_target = block
            .inner_lite
            .height
            .checked_add(2)
            .ok_or(NearBridgeError::ArithmeticOverflow)?;
        if block.approval_target_height < min_target {
            return Err(NearBridgeError::InvalidHeight);
        }

        let block_hash = block.compute_block_hash();
        let next_block_hash = block.compute_next_block_hash(&block_hash);

        let is_epoch_transition = if block.inner_lite.epoch_id == self.epoch_id {
            if block.inner_lite.next_epoch_id != self.next_epoch_id
                || block.inner_lite.next_bp_hash != self.next_bps_hash
            {
                return Err(NearBridgeError::NextBpHashChangedInEpoch);
            }
            false
        } else if block.inner_lite.epoch_id == self.next_epoch_id {
            true
        } else {
            return Err(NearBridgeError::InvalidEpochTransition);
        };

        let (active_bps, active_bp_hash): (Vec<NearValidatorStake>, [u8; 32]) =
            if !is_epoch_transition {
                (self.current_bps.clone(), self.current_bp_hash)
            } else if let Some(ref pre) = self.next_bps {
                (pre.clone(), self.next_bps_hash)
            } else if let Some(ref revealed) = block.current_epoch_bps_reveal {
                validate_producer_set(revealed)?;
                if compute_next_bp_hash(revealed) != self.next_bps_hash {
                    return Err(NearBridgeError::NextBpHashMismatch);
                }
                (revealed.clone(), self.next_bps_hash)
            } else {
                return Err(NearBridgeError::MissingNextEpochProducers);
            };

        if let Some(ref revealed_next) = block.next_bps {
            validate_producer_set(revealed_next)?;
            if compute_next_bp_hash(revealed_next) != block.inner_lite.next_bp_hash {
                return Err(NearBridgeError::NextBpHashMismatch);
            }
        }

        let total_stake = validate_producer_set(&active_bps)?;
        let approval_msg =
            encode_approval_endorsement_msg(&next_block_hash, block.approval_target_height);

        let mut seen = BTreeSet::new();
        let mut signed_stake = 0u128;
        for approval in &block.approvals {
            let bp = active_bps
                .get(approval.producer_index)
                .ok_or(NearBridgeError::InvalidProducerIndex)?;
            if !seen.insert(approval.producer_index) {
                return Err(NearBridgeError::DuplicateApproval);
            }
            let NearPublicKey::Ed25519(pk) = bp.public_key() else {
                return Err(NearBridgeError::UnsupportedKeyType);
            };
            if !ed25519_verify(&pk, &approval_msg, &approval.signature) {
                return Err(NearBridgeError::InvalidApprovalSignature);
            }
            signed_stake = signed_stake
                .checked_add(bp.stake())
                .ok_or(NearBridgeError::ArithmeticOverflow)?;
        }

        let lhs = signed_stake
            .checked_mul(3)
            .ok_or(NearBridgeError::ArithmeticOverflow)?;
        let rhs = total_stake
            .checked_mul(2)
            .ok_or(NearBridgeError::ArithmeticOverflow)?;
        if lhs <= rhs {
            return Err(NearBridgeError::InsufficientFinalityStake {
                signed: signed_stake,
                total: total_stake,
            });
        }

        // Equivocation check runs BEFORE height regression so conflicting >2/3 checkpoints
        // at an already-finalized height freeze the client and record slashable evidence.
        if let Some(&prior_hash) = self.by_height.get(&block.inner_lite.height) {
            if prior_hash != block_hash {
                self.frozen = true;
                self.equivocation_evidence.push(EquivocationEvidence {
                    height: block.inner_lite.height,
                    first_block_hash: prior_hash,
                    conflicting_block_hash: block_hash,
                });
                return Err(NearBridgeError::EquivocationDetected {
                    height: block.inner_lite.height,
                    first_block_hash: prior_hash,
                    conflicting_block_hash: block_hash,
                });
            }
        }

        if block.inner_lite.height <= self.head_height {
            return Err(NearBridgeError::HeightRegression);
        }

        let authenticated = AuthenticatedNearHeader {
            block_hash,
            height: block.inner_lite.height,
            epoch_id: block.inner_lite.epoch_id,
            next_epoch_id: block.inner_lite.next_epoch_id,
            outcome_root: block.inner_lite.outcome_root,
            block_merkle_root: block.inner_lite.block_merkle_root,
            bp_hash: active_bp_hash,
            next_bp_hash: block.inner_lite.next_bp_hash,
        };

        self.head_hash = block_hash;
        self.head_height = block.inner_lite.height;
        if is_epoch_transition {
            self.epoch_id = block.inner_lite.epoch_id;
            self.next_epoch_id = block.inner_lite.next_epoch_id;
            self.current_bps = active_bps;
            self.current_bp_hash = active_bp_hash;
            self.next_bps_hash = block.inner_lite.next_bp_hash;
            self.next_bps = block.next_bps.clone();
        } else if let Some(ref revealed_next) = block.next_bps {
            self.next_bps = Some(revealed_next.clone());
        }
        self.finalized_headers.insert(block_hash, authenticated);
        self.by_height.insert(block.inner_lite.height, block_hash);
        Ok(authenticated)
    }
}

// ============================================================================
// NEARPAY01: Execution outcome Merkle + NEP-141 3-outcome/DataReceipt verifier
// ============================================================================

/// Sibling placement in a NEAR Merkle path (`Left` = sibling on left, `Right` = sibling on right).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MerkleDirection {
    Left = 0,
    Right = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MerkleStep {
    pub direction: MerkleDirection,
    pub sibling: [u8; 32],
}

pub fn fold_near_merkle_path(
    leaf: [u8; 32],
    path: &[MerkleStep],
) -> Result<[u8; 32], NearBridgeError> {
    if path.len() > MAX_NEAR_MERKLE_PATH {
        return Err(NearBridgeError::InvalidMerklePath("path exceeds bound"));
    }
    let mut cur = leaf;
    for step in path {
        cur = match step.direction {
            MerkleDirection::Left => near_combine_hash(&step.sibling, &cur),
            MerkleDirection::Right => near_combine_hash(&cur, &step.sibling),
        };
    }
    Ok(cur)
}

/// Narrow success-only NEAR execution outcome status profile (`nearpay01/reference.mjs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NearOutcomeStatus {
    SuccessValue(Vec<u8>),
    SuccessReceiptId([u8; 32]),
    Failure,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearExecutionOutcome {
    pub id: [u8; 32],
    pub executor: String,
    pub children: Vec<[u8; 32]>,
    pub gas_burnt: u64,
    pub tokens_burnt: u128,
    pub status: NearOutcomeStatus,
    pub logs: Vec<String>,
}

impl NearExecutionOutcome {
    /// Exact NEAR execution outcome hash matching `nearpay01/reference.mjs:19-27` byte-for-byte.
    pub fn outcome_hash(&self) -> Result<[u8; 32], NearBridgeError> {
        if self.children.len() > MAX_NEAR_OUTCOME_CHILDREN {
            return Err(NearBridgeError::InvalidOutcome("too many child receipts"));
        }
        let unique_children: BTreeSet<[u8; 32]> = self.children.iter().copied().collect();
        if unique_children.len() != self.children.len() {
            return Err(NearBridgeError::InvalidOutcome("duplicate child receipt"));
        }
        if self.logs.len() > MAX_NEAR_OUTCOME_LOGS {
            return Err(NearBridgeError::InvalidOutcome("too many logs"));
        }
        if !is_valid_near_account(&self.executor) {
            return Err(NearBridgeError::InvalidOutcome("invalid executor account"));
        }
        let mut status_bytes = Vec::new();
        match &self.status {
            NearOutcomeStatus::SuccessValue(val) => {
                if !val.iter().all(|&b| (0x20..=0x7e).contains(&b)) {
                    return Err(NearBridgeError::InvalidOutcome("non-ASCII return value"));
                }
                status_bytes.push(2u8);
                status_bytes.extend_from_slice(&(val.len() as u32).to_le_bytes());
                status_bytes.extend_from_slice(val);
            }
            NearOutcomeStatus::SuccessReceiptId(rid) => {
                status_bytes.push(3u8);
                status_bytes.extend_from_slice(rid);
            }
            NearOutcomeStatus::Failure => {
                return Err(NearBridgeError::InvalidOutcome("failure status refused"));
            }
        }
        let mut partial_buf = Vec::with_capacity(
            4 + self.children.len() * 32 + 8 + 16 + 4 + self.executor.len() + status_bytes.len(),
        );
        partial_buf.extend_from_slice(&(self.children.len() as u32).to_le_bytes());
        for child in &self.children {
            partial_buf.extend_from_slice(child);
        }
        partial_buf.extend_from_slice(&self.gas_burnt.to_le_bytes());
        partial_buf.extend_from_slice(&self.tokens_burnt.to_le_bytes());
        partial_buf.extend_from_slice(&(self.executor.len() as u32).to_le_bytes());
        partial_buf.extend_from_slice(self.executor.as_bytes());
        partial_buf.extend_from_slice(&status_bytes);
        let partial_hash = sha256(&partial_buf);

        let item_count = 2 + self.logs.len();
        let mut items_buf = Vec::with_capacity(4 + item_count * 32);
        items_buf.extend_from_slice(&(item_count as u32).to_le_bytes());
        items_buf.extend_from_slice(&self.id);
        items_buf.extend_from_slice(&partial_hash);
        for log in &self.logs {
            if log.len() > MAX_NEAR_LOG_BYTES
                || !log.as_bytes().iter().all(|&b| (0x20..=0x7e).contains(&b))
            {
                return Err(NearBridgeError::InvalidOutcome("invalid log entry"));
            }
            items_buf.extend_from_slice(&sha256(log.as_bytes()));
        }
        Ok(sha256(&items_buf))
    }
}

/// Header fields needed to link an outcome root to its block hash and authenticated head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NearOutcomeBlockHeader {
    pub prev_block_hash: [u8; 32],
    pub inner_lite: NearBlockHeaderInnerLite,
    pub inner_rest_hash: [u8; 32],
}

impl NearOutcomeBlockHeader {
    pub fn compute_block_hash(&self) -> [u8; 32] {
        near_block_hash(
            &self.inner_lite,
            &self.inner_rest_hash,
            &self.prev_block_hash,
        )
    }
}

/// Execution outcome inclusion proof rooted in a block committed to an authenticated head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearOutcomeProof {
    pub outcome: NearExecutionOutcome,
    pub outcome_path: Vec<MerkleStep>,
    pub shard_path: Vec<MerkleStep>,
    pub header: NearOutcomeBlockHeader,
    pub block_hash: [u8; 32],
    pub block_path: Vec<MerkleStep>,
}

/// DataReceipt passing the `ft_on_transfer` return value from vault back to token resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearDataReceipt {
    pub id: [u8; 32],
    pub predecessor: String,
    pub receiver: String,
    pub data_id: [u8; 32],
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearTransferAction {
    pub id: [u8; 32],
    pub method: String,
    pub predecessor: String,
    pub receiver: String,
    pub sender: String,
    pub vault: String,
    pub amount: u64,
    pub recipient_script_hash: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearReceiveAction {
    pub id: [u8; 32],
    pub method: String,
    pub predecessor: String,
    pub receiver: String,
    pub sender: String,
    pub amount: u64,
    pub recipient_script_hash: [u8; 32],
    pub sequence: u64,
    pub output_data_id: [u8; 32],
    pub output_data_receiver: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearResolveAction {
    pub id: [u8; 32],
    pub method: String,
    pub predecessor: String,
    pub receiver: String,
    pub sender: String,
    pub vault: String,
    pub amount: u64,
    pub recipient_script_hash: [u8; 32],
    pub input_data_id: [u8; 32],
}

/// Complete NEP-141 `ft_transfer_call` -> `ft_on_transfer` -> `DataReceipt` -> `ft_resolve_transfer`
/// deposit proof checked against an authenticated `NearLightClient` head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearPay01DepositProof {
    pub authenticated_head_hash: [u8; 32],
    pub transfer: NearOutcomeProof,
    pub receiver: NearOutcomeProof,
    pub resolver: NearOutcomeProof,
    pub transfer_action: NearTransferAction,
    pub receive_action: NearReceiveAction,
    pub resolve_action: NearResolveAction,
    pub data_receipt: NearDataReceipt,
}

/// Verified NEP-141 deposit extracted from an authenticated NEAR light-client head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedNearDeposit {
    pub domain_id: [u8; 32],
    pub authenticated_head_hash: [u8; 32],
    pub resolver_receipt_id: [u8; 32],
    pub sequence: u64,
    pub deposit_id: [u8; 32],
    pub candidate_id: [u8; 32],
    pub sender: String,
    pub recipient_script_hash: [u8; 32],
    pub requested_amount: u64,
    pub unused_amount: u64,
    pub retained_amount: u64,
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    out
}

fn parse_canonical_quoted_u64(bytes: &[u8]) -> Result<u64, NearBridgeError> {
    let text = core::str::from_utf8(bytes)
        .map_err(|_| NearBridgeError::InvalidDepositGraph("non-utf8 json return"))?;
    let inner = text
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or(NearBridgeError::InvalidDepositGraph(
            "expected quoted decimal u128 string",
        ))?;
    if inner.is_empty() || inner.len() > 20 || !inner.bytes().all(|b| b.is_ascii_digit()) {
        return Err(NearBridgeError::InvalidDepositGraph(
            "invalid decimal digits",
        ));
    }
    if inner.len() > 1 && inner.starts_with('0') {
        return Err(NearBridgeError::InvalidDepositGraph(
            "non-canonical leading zero",
        ));
    }
    inner
        .parse::<u64>()
        .map_err(|_| NearBridgeError::InvalidDepositGraph("amount exceeds u64"))
}

fn expected_nep141_transfer_log(from: &str, to: &str, amount: u64, memo: Option<&str>) -> String {
    match memo {
        None => format!(
            "EVENT_JSON:{{\"standard\":\"nep141\",\"version\":\"1.0.0\",\"event\":\"ft_transfer\",\"data\":[{{\"old_owner_id\":\"{from}\",\"new_owner_id\":\"{to}\",\"amount\":\"{amount}\"}}]}}"
        ),
        Some(m) => format!(
            "EVENT_JSON:{{\"standard\":\"nep141\",\"version\":\"1.0.0\",\"event\":\"ft_transfer\",\"data\":[{{\"old_owner_id\":\"{from}\",\"new_owner_id\":\"{to}\",\"amount\":\"{amount}\",\"memo\":\"{m}\"}}]}}"
        ),
    }
}

/// Verifies one NEAR execution outcome proof strictly against an authenticated `NearLightClient`
/// header (NEVER against a caller-supplied unauthenticated root).
pub fn prove_near_outcome<'a>(
    lc: &NearLightClient,
    authenticated_head_hash: &[u8; 32],
    proof: &'a NearOutcomeProof,
) -> Result<&'a NearExecutionOutcome, NearBridgeError> {
    if lc.is_frozen() {
        return Err(NearBridgeError::LightClientFrozen);
    }
    let auth_head = lc
        .finalized_header(authenticated_head_hash)
        .ok_or(NearBridgeError::UnauthenticatedHead)?;
    let leaf = proof.outcome.outcome_hash()?;
    let shard = fold_near_merkle_path(leaf, &proof.outcome_path)?;
    let block_outcome_root = fold_near_merkle_path(sha256(&shard), &proof.shard_path)?;
    if block_outcome_root != proof.header.inner_lite.outcome_root {
        return Err(NearBridgeError::OutcomeRootMismatch);
    }
    let bh = proof.header.compute_block_hash();
    if bh != proof.block_hash {
        return Err(NearBridgeError::BlockHashMismatch);
    }
    let ancestry_ok = if proof.block_path.is_empty() {
        (bh == auth_head.block_hash
            && proof.header.inner_lite.outcome_root == auth_head.outcome_root)
            || bh == auth_head.block_merkle_root
    } else {
        fold_near_merkle_path(bh, &proof.block_path)? == auth_head.block_merkle_root
    };
    if !ancestry_ok {
        return Err(NearBridgeError::HeadAncestryMismatch);
    }
    Ok(&proof.outcome)
}

/// Verifies a complete `NEARPAY01` NEP-141 deposit proof against an authenticated
/// `NearLightClient` head, pinned `domain_id`, pinned `token_account`, and pinned `vault_account`.
pub fn verify_nearpay01_deposit(
    lc: &NearLightClient,
    domain_id: &[u8; 32],
    token_account: &str,
    vault_account: &str,
    proof: &NearPay01DepositProof,
) -> Result<VerifiedNearDeposit, NearBridgeError> {
    if !is_valid_near_account(token_account) || !is_valid_near_account(vault_account) {
        return Err(NearBridgeError::Domain(
            BridgeDomainError::InvalidNearAccount,
        ));
    }
    let t = prove_near_outcome(lc, &proof.authenticated_head_hash, &proof.transfer)?;
    let v = prove_near_outcome(lc, &proof.authenticated_head_hash, &proof.receiver)?;
    let r = prove_near_outcome(lc, &proof.authenticated_head_hash, &proof.resolver)?;

    // Distinct receipt identities across transfer, receiver, resolver, and data receipt.
    let ids = BTreeSet::from([t.id, v.id, r.id, proof.data_receipt.id]);
    if ids.len() != 4 {
        return Err(NearBridgeError::InvalidDepositGraph("duplicate receipt id"));
    }

    // Pinned contract executors.
    if t.executor != token_account || v.executor != vault_account || r.executor != token_account {
        return Err(NearBridgeError::InvalidDepositGraph("executor mismatch"));
    }

    // Promise graph edges.
    if t.status != NearOutcomeStatus::SuccessReceiptId(r.id)
        || !t.children.contains(&v.id)
        || !t.children.contains(&r.id)
    {
        return Err(NearBridgeError::InvalidDepositGraph(
            "promise link mismatch",
        ));
    }
    let NearOutcomeStatus::SuccessValue(ref v_val) = v.status else {
        return Err(NearBridgeError::InvalidDepositGraph(
            "receiver outcome non-value status",
        ));
    };
    let NearOutcomeStatus::SuccessValue(ref r_val) = r.status else {
        return Err(NearBridgeError::InvalidDepositGraph(
            "resolver outcome non-value status",
        ));
    };

    // Action metadata and DataReceipt binding.
    let a = &proof.transfer_action;
    let b = &proof.receive_action;
    let c = &proof.resolve_action;
    let dr = &proof.data_receipt;

    if a.id != t.id || b.id != v.id || c.id != r.id {
        return Err(NearBridgeError::InvalidDepositGraph("action id mismatch"));
    }
    if a.method != "ft_transfer_call"
        || b.method != "ft_on_transfer"
        || c.method != "ft_resolve_transfer"
    {
        return Err(NearBridgeError::InvalidDepositGraph("method mismatch"));
    }
    if !is_valid_near_account(&a.sender) {
        return Err(NearBridgeError::InvalidDepositGraph(
            "invalid sender account",
        ));
    }
    if a.predecessor != a.sender
        || a.receiver != token_account
        || a.vault != vault_account
        || b.predecessor != token_account
        || b.receiver != vault_account
        || c.predecessor != token_account
        || c.receiver != token_account
        || c.vault != vault_account
    {
        return Err(NearBridgeError::InvalidDepositGraph(
            "predecessor/receiver/vault mismatch",
        ));
    }
    if a.sender != b.sender
        || b.sender != c.sender
        || a.amount != b.amount
        || b.amount != c.amount
        || a.recipient_script_hash != b.recipient_script_hash
        || b.recipient_script_hash != c.recipient_script_hash
    {
        return Err(NearBridgeError::InvalidDepositGraph(
            "argument binding mismatch across outcomes",
        ));
    }
    if b.output_data_id != c.input_data_id
        || b.output_data_receiver != token_account
        || dr.predecessor != vault_account
        || dr.receiver != token_account
        || dr.data_id != c.input_data_id
        || dr.data != *v_val
    {
        return Err(NearBridgeError::InvalidDepositGraph(
            "DataReceipt dependency mismatch",
        ));
    }

    // Exact amount conservation: used == requested - unused, used > 0.
    let requested = a.amount;
    let unused = parse_canonical_quoted_u64(v_val)?;
    let used = parse_canonical_quoted_u64(r_val)?;
    if requested == 0 || unused > requested || used != requested - unused {
        return Err(NearBridgeError::InvalidDepositGraph(
            "terminal retained amount mismatch",
        ));
    }
    if used == 0 {
        return Err(NearBridgeError::NothingRetained);
    }

    // Exact NEP-141 EVENT_JSON transfer and refund logs (strict audited log profile).
    let expected_transfer_log =
        expected_nep141_transfer_log(&a.sender, vault_account, requested, None);
    if t.logs.len() != 1 || t.logs[0] != expected_transfer_log {
        return Err(NearBridgeError::InvalidDepositGraph(
            "initial NEP-141 transfer log mismatch",
        ));
    }
    if unused == 0 {
        if !r.logs.is_empty() {
            return Err(NearBridgeError::InvalidDepositGraph(
                "unexpected resolver log on full retain",
            ));
        }
    } else {
        let expected_refund_log =
            expected_nep141_transfer_log(vault_account, &a.sender, unused, Some("refund"));
        if r.logs.len() != 1 || r.logs[0] != expected_refund_log {
            return Err(NearBridgeError::InvalidDepositGraph(
                "NEP-141 refund log mismatch",
            ));
        }
    }

    // Canonical vault candidate log binding domain, sequence, sender, script, requested, unused.
    let expected_candidate_log = format!(
        "ZTB_DEPOSIT_V1:{}:{}:{}:{}:{}:{}",
        hex_lower(domain_id),
        b.sequence,
        a.sender,
        hex_lower(&a.recipient_script_hash),
        requested,
        unused
    );
    if v.logs.len() != 1 || v.logs[0] != expected_candidate_log {
        return Err(NearBridgeError::InvalidDepositGraph(
            "canonical ZTB_DEPOSIT_V1 candidate log mismatch",
        ));
    }

    let deposit_id = derive_deposit_id(domain_id, &r.id, 0);
    let candidate_id = derive_candidate_id(domain_id, b.sequence);
    Ok(VerifiedNearDeposit {
        domain_id: *domain_id,
        authenticated_head_hash: proof.authenticated_head_hash,
        resolver_receipt_id: r.id,
        sequence: b.sequence,
        deposit_id,
        candidate_id,
        sender: a.sender.clone(),
        recipient_script_hash: a.recipient_script_hash,
        requested_amount: requested,
        unused_amount: unused,
        retained_amount: used,
    })
}

// ============================================================================
// Depth-16 Ordered Deposit & Exit Merkle Trees (`codec.mjs` & `TLEXIT01`)
// ============================================================================

type Depth16Tree = (
    [u8; 32],
    Vec<BTreeMap<usize, [u8; 32]>>,
    [[u8; 32]; MERKLE_DEPTH + 1],
);

fn build_depth16_tree(
    empty_tag: &str,
    node_tag: &str,
    root_tag: &str,
    leaves: &[[u8; 32]],
) -> Result<Depth16Tree, NearBridgeError> {
    if leaves.len() > MERKLE_CAPACITY {
        return Err(NearBridgeError::MerkleCapacityExceeded);
    }
    let mut empty = [[0u8; 32]; MERKLE_DEPTH + 1];
    empty[0] = tagged_sha256(empty_tag, &[]);
    for i in 0..MERKLE_DEPTH {
        empty[i + 1] = tagged_sha256(node_tag, &[&empty[i], &empty[i]]);
    }
    let mut levels: Vec<BTreeMap<usize, [u8; 32]>> = Vec::with_capacity(MERKLE_DEPTH + 1);
    let mut level0 = BTreeMap::new();
    for (i, &leaf) in leaves.iter().enumerate() {
        level0.insert(i, leaf);
    }
    levels.push(level0);
    for l in 0..MERKLE_DEPTH {
        let mut next = BTreeMap::new();
        let parents: BTreeSet<usize> = levels[l].keys().map(|i| i / 2).collect();
        for p in parents {
            let left = levels[l].get(&(2 * p)).copied().unwrap_or(empty[l]);
            let right = levels[l].get(&(2 * p + 1)).copied().unwrap_or(empty[l]);
            next.insert(p, tagged_sha256(node_tag, &[&left, &right]));
        }
        levels.push(next);
    }
    let top = levels[MERKLE_DEPTH]
        .get(&0)
        .copied()
        .unwrap_or(empty[MERKLE_DEPTH]);
    let count_le = (leaves.len() as u64).to_le_bytes();
    let root = tagged_sha256(root_tag, &[&count_le, &top]);
    Ok((root, levels, empty))
}

fn extract_depth16_path(
    levels: &[BTreeMap<usize, [u8; 32]>],
    empty: &[[u8; 32]; MERKLE_DEPTH + 1],
    index: usize,
) -> [[u8; 32]; MERKLE_DEPTH] {
    let mut siblings = [[0u8; 32]; MERKLE_DEPTH];
    let mut idx = index;
    for l in 0..MERKLE_DEPTH {
        siblings[l] = levels[l].get(&(idx ^ 1)).copied().unwrap_or(empty[l]);
        idx >>= 1;
    }
    siblings
}

/// Deposit leaf matching `codec.mjs:37-40` and `ztb02_oracle.py:27-30` byte-for-byte.
pub fn compute_deposit_leaf(
    domain_id: &[u8; 32],
    index: u64,
    deposit_id: &[u8; 32],
    sender: &str,
    recipient_script_hash: &[u8; 32],
    amount: u64,
) -> Result<[u8; 32], NearBridgeError> {
    if amount == 0 {
        return Err(NearBridgeError::Domain(BridgeDomainError::ZeroAmount));
    }
    let sender_hash = named_account_hash("TLBRIDGE/SENDER/V1", sender)?;
    let idx_le = index.to_le_bytes();
    let amt_le = amount.to_le_bytes();
    Ok(tagged_sha256(
        "TLBRIDGE/DEPOSIT-LEAF/V1",
        &[
            domain_id,
            &idx_le,
            deposit_id,
            &sender_hash,
            recipient_script_hash,
            &amt_le,
        ],
    ))
}

/// Depth-16 ordered `deposit_root` matching `codec.mjs` and `ztb02_vector.json` byte-for-byte.
pub fn compute_deposit_root(leaves: &[[u8; 32]]) -> Result<[u8; 32], NearBridgeError> {
    let (root, _, _) = build_depth16_tree(
        "TLBRIDGE/DEPOSIT-EMPTY/V1",
        "TLBRIDGE/DEPOSIT-NODE/V1",
        "TLBRIDGE/DEPOSIT-ROOT/V1",
        leaves,
    )?;
    Ok(root)
}

/// Deterministic `TLEXIT01` exit leaf:
/// `H("TLBRIDGE/EXIT-LEAF/V1", dom, exit_id, named("TLBRIDGE/NEAR-DEST/V1", near_dest), u64le(amount))`.
pub fn compute_exit_leaf(
    domain_id: &[u8; 32],
    exit_id: &[u8; 32],
    near_dest: &str,
    amount: u64,
) -> Result<[u8; 32], NearBridgeError> {
    if amount == 0 {
        return Err(NearBridgeError::Domain(BridgeDomainError::ZeroAmount));
    }
    let dest_hash = named_account_hash("TLBRIDGE/NEAR-DEST/V1", near_dest)?;
    let amt_le = amount.to_le_bytes();
    Ok(tagged_sha256(
        "TLBRIDGE/EXIT-LEAF/V1",
        &[domain_id, exit_id, &dest_hash, &amt_le],
    ))
}

pub fn compute_exit_root(leaves: &[[u8; 32]]) -> Result<[u8; 32], NearBridgeError> {
    let (root, _, _) = build_depth16_tree(
        "TLBRIDGE/EXIT-EMPTY/V1",
        "TLBRIDGE/EXIT-NODE/V1",
        "TLBRIDGE/EXIT-ROOT/V1",
        leaves,
    )?;
    Ok(root)
}

/// Depth-16 `TLEXIT01` Merkle inclusion proof for a holder burn exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tlexit01Proof {
    pub exit_index: u64,
    pub exit_count: u64,
    pub exit_id: [u8; 32],
    pub near_dest: String,
    pub amount: u64,
    pub siblings: [[u8; 32]; MERKLE_DEPTH],
    pub exit_root: [u8; 32],
}

/// Verifies a `TLEXIT01` exit Merkle inclusion proof against a `TlStatementV2`.
pub fn verify_tlexit01_proof(
    domain_id: &[u8; 32],
    proof: &Tlexit01Proof,
    statement: &TlStatementV2,
) -> Result<(), NearBridgeError> {
    statement.validate()?;
    if &statement.domain != domain_id {
        return Err(NearBridgeError::InvalidExitProof("domain mismatch"));
    }
    if proof.exit_count == 0
        || proof.exit_count as usize > MERKLE_CAPACITY
        || proof.exit_index >= proof.exit_count
        || proof.exit_count != statement.exit_count
        || proof.exit_root != statement.exit_root
    {
        return Err(NearBridgeError::InvalidExitProof(
            "exit bounds or root mismatch",
        ));
    }
    let mut cur = compute_exit_leaf(domain_id, &proof.exit_id, &proof.near_dest, proof.amount)?;
    let mut idx = proof.exit_index as usize;
    for sib in &proof.siblings {
        cur = if idx & 1 == 1 {
            tagged_sha256("TLBRIDGE/EXIT-NODE/V1", &[sib, &cur])
        } else {
            tagged_sha256("TLBRIDGE/EXIT-NODE/V1", &[&cur, sib])
        };
        idx >>= 1;
    }
    let count_le = proof.exit_count.to_le_bytes();
    let computed_root = tagged_sha256("TLBRIDGE/EXIT-ROOT/V1", &[&count_le, &cur]);
    if computed_root != statement.exit_root {
        return Err(NearBridgeError::InvalidExitProof(
            "exit Merkle root verification failed",
        ));
    }
    Ok(())
}

// ============================================================================
// W7: `TLSTATE01` + `TLEXIT01` Native Complete-Replay Bridge State Engine
// ============================================================================

/// Canonical `AccountId` corresponding to a 32-byte recipient script hash on TradeLayer.
pub fn script_hash_account(script_hash: &[u8; 32]) -> AccountId {
    let text = format!("tl:{}", hex_lower(script_hash));
    AccountId::try_from(text.as_str()).expect("67-byte ASCII account id is valid")
}

/// Deterministic exit identifier derived from the domain and burn transaction id.
pub fn derive_exit_id(domain_id: &[u8; 32], burn_txid: TxId) -> [u8; 32] {
    tagged_sha256("TLBRIDGE/EXIT-ID/V1", &[domain_id, &burn_txid.as_bytes()])
}

/// Ordered deposit record committed in `deposit_root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepositRecord {
    pub index: u64,
    pub deposit_id: [u8; 32],
    pub candidate_id: [u8; 32],
    pub sender: String,
    pub recipient_script_hash: [u8; 32],
    pub amount: u64,
    pub leaf: [u8; 32],
}

/// Ordered exit record committed in `exit_root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitRecord {
    pub index: u64,
    pub exit_id: [u8; 32],
    pub holder: [u8; 32],
    pub near_dest: String,
    pub amount: u64,
    pub leaf: [u8; 32],
}

/// Ordered block transaction in the `TLSTATE01` bridge state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlBridgeTx {
    Deposit {
        txid: TxId,
        program_id: [u8; 32],
        proof: Box<NearPay01DepositProof>,
    },
    Transfer {
        txid: TxId,
        from: [u8; 32],
        to: [u8; 32],
        amount: u64,
    },
    ExitBurn {
        txid: TxId,
        holder: [u8; 32],
        near_dest: String,
        amount: u64,
    },
    RecordPayout {
        txid: TxId,
        exit_id: [u8; 32],
        amount: u64,
    },
}

impl TlBridgeTx {
    /// Canonical domain-tagged transaction commitment used in `block_tx_merkle_root`.
    pub fn canonical_tx_hash(&self, domain_id: &[u8; 32]) -> [u8; 32] {
        match self {
            Self::Deposit {
                txid,
                program_id,
                proof,
            } => {
                let seq_le = proof.receive_action.sequence.to_le_bytes();
                let amt_le = proof.transfer_action.amount.to_le_bytes();
                tagged_sha256(
                    "TLBRIDGE/TX-DEPOSIT/V1",
                    &[
                        domain_id,
                        &txid.as_bytes(),
                        program_id,
                        &proof.authenticated_head_hash,
                        &proof.resolver.outcome.id,
                        &seq_le,
                        &proof.transfer_action.recipient_script_hash,
                        &amt_le,
                    ],
                )
            }
            Self::Transfer {
                txid,
                from,
                to,
                amount,
            } => {
                let amt_le = amount.to_le_bytes();
                tagged_sha256(
                    "TLBRIDGE/TX-TRANSFER/V1",
                    &[domain_id, &txid.as_bytes(), from, to, &amt_le],
                )
            }
            Self::ExitBurn {
                txid,
                holder,
                near_dest,
                amount,
            } => {
                let amt_le = amount.to_le_bytes();
                let dest_len = (near_dest.len() as u32).to_le_bytes();
                tagged_sha256(
                    "TLBRIDGE/TX-EXIT-BURN/V1",
                    &[
                        domain_id,
                        &txid.as_bytes(),
                        holder,
                        &dest_len,
                        near_dest.as_bytes(),
                        &amt_le,
                    ],
                )
            }
            Self::RecordPayout {
                txid,
                exit_id,
                amount,
            } => {
                let amt_le = amount.to_le_bytes();
                tagged_sha256(
                    "TLBRIDGE/TX-RECORD-PAYOUT/V1",
                    &[domain_id, &txid.as_bytes(), exit_id, &amt_le],
                )
            }
        }
    }
}

/// Ordered complete-replay transaction Merkle root for a block. Any omitted burn, omitted
/// transfer, or reordered transaction changes this root.
pub fn compute_block_tx_merkle_root(domain_id: &[u8; 32], txs: &[TlBridgeTx]) -> [u8; 32] {
    if txs.is_empty() {
        return tagged_sha256("TLBRIDGE/BLOCK-TX-EMPTY/V1", &[domain_id]);
    }
    let mut layer: Vec<[u8; 32]> = txs
        .iter()
        .map(|tx| tx.canonical_tx_hash(domain_id))
        .collect();
    while layer.len() > 1 {
        let mut next = Vec::with_capacity(layer.len().div_ceil(2));
        for pair in layer.chunks(2) {
            let left = pair[0];
            let right = if pair.len() == 2 { pair[1] } else { pair[0] };
            next.push(tagged_sha256("TLBRIDGE/BLOCK-TX-NODE/V1", &[&left, &right]));
        }
        layer = next;
    }
    let count_le = (txs.len() as u64).to_le_bytes();
    tagged_sha256(
        "TLBRIDGE/BLOCK-TX-ROOT/V1",
        &[domain_id, &count_le, &layer[0]],
    )
}

/// One ordered TradeLayer block processed by `TlBridgeStateEngine`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlBridgeBlock {
    pub height: u64,
    pub parent_block_hash: [u8; 32],
    pub block_hash: [u8; 32],
    pub tx_merkle_root: [u8; 32],
    pub transactions: Vec<TlBridgeTx>,
}

/// Output of finalizing a block range transition on `TlBridgeStateEngine`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlBlockTransitionOutput {
    pub statement: TlStatementV2,
    pub statement_wire: [u8; TLSTMT02_LEN],
    pub statement_digest: [u8; 32],
    pub bitcoin_packet: [u8; TLBRDG02_LEN],
    pub exit_proofs: Vec<Tlexit01Proof>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TlBridgeSnapshot {
    domain: BridgeDomainState,
    light_client: NearLightClient,
    ledger: Ledger,
    epoch: u64,
    current_root: [u8; 32],
    tip_block_hash: [u8; 32],
    tip_height: u64,
    deposits: Vec<DepositRecord>,
    exits: Vec<ExitRecord>,
    exit_ids: BTreeSet<[u8; 32]>,
    paid_exit_ids: BTreeSet<[u8; 32]>,
    deposited: u64,
    minted: u64,
    burned: u64,
    paid: u64,
    prev_program: [u8; 32],
}

/// Native complete-replay bridge state engine (`TLSTATE01` + `TLEXIT01`) wrapping the
/// conserving `tradelayer_core::ledger::Ledger`, `BridgeDomainState`, and `NearLightClient`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlBridgeStateEngine {
    domain: BridgeDomainState,
    light_client: NearLightClient,
    ledger: Ledger,
    property_id: PropertyId,
    bridge_issuer: AccountId,
    key_digest: [u8; 32],
    epoch: u64,
    current_root: [u8; 32],
    tip_block_hash: [u8; 32],
    tip_height: u64,
    deposits: Vec<DepositRecord>,
    exits: Vec<ExitRecord>,
    exit_ids: BTreeSet<[u8; 32]>,
    paid_exit_ids: BTreeSet<[u8; 32]>,
    deposited: u64,
    minted: u64,
    burned: u64,
    paid: u64,
    prev_program: [u8; 32],
    checkpoints: Vec<TlBridgeSnapshot>,
}

impl TlBridgeStateEngine {
    /// Initializes a fresh complete-replay bridge engine at `activation_height` and
    /// `activation_block_hash` using a managed property in `tradelayer_core::ledger::Ledger`.
    pub fn new(
        domain: BridgeDomainState,
        light_client: NearLightClient,
        key_digest: [u8; 32],
        activation_block_hash: [u8; 32],
        activation_height: u64,
    ) -> Result<Self, NearBridgeError> {
        let property_id = PropertyId::try_from(domain.policy().property)?;
        let bridge_issuer = AccountId::try_from(BRIDGE_ISSUER_ACCOUNT)?;
        let mut ledger = Ledger::new();
        let genesis_tx = TxId::from_bytes(tagged_sha256(
            "TLBRIDGE/GENESIS-PROPERTY/V1",
            &[domain.domain_id()],
        ));
        let genesis_burn_tx = TxId::from_bytes(tagged_sha256(
            "TLBRIDGE/GENESIS-PROPERTY-BURN/V1",
            &[domain.domain_id()],
        ));
        ledger.apply(
            genesis_tx,
            Operation::CreateProperty {
                id: property_id,
                issuer: bridge_issuer.clone(),
                kind: PropertyKind::Managed,
                initial_atoms: 1,
            },
        )?;
        ledger.apply(
            genesis_burn_tx,
            Operation::Burn {
                id: property_id,
                issuer: bridge_issuer.clone(),
                amount_atoms: 1,
            },
        )?;
        let init_root = tagged_sha256(
            "TLBRIDGE/STATE-ROOT-INIT/V2",
            &[
                domain.domain_id(),
                &activation_block_hash,
                &activation_height.to_le_bytes(),
                &domain.nullifier_root(),
            ],
        );
        let mut engine = Self {
            domain,
            light_client,
            ledger,
            property_id,
            bridge_issuer,
            key_digest,
            epoch: 0,
            current_root: init_root,
            tip_block_hash: activation_block_hash,
            tip_height: activation_height,
            deposits: Vec::new(),
            exits: Vec::new(),
            exit_ids: BTreeSet::new(),
            paid_exit_ids: BTreeSet::new(),
            deposited: 0,
            minted: 0,
            burned: 0,
            paid: 0,
            prev_program: [0u8; 32],
            checkpoints: Vec::new(),
        };
        engine.save_checkpoint();
        Ok(engine)
    }

    pub fn domain(&self) -> &BridgeDomainState {
        &self.domain
    }

    pub fn domain_mut(&mut self) -> &mut BridgeDomainState {
        &mut self.domain
    }

    pub fn light_client(&self) -> &NearLightClient {
        &self.light_client
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    pub fn current_root(&self) -> [u8; 32] {
        self.current_root
    }

    pub fn tip_block_hash(&self) -> [u8; 32] {
        self.tip_block_hash
    }

    pub fn tip_height(&self) -> u64 {
        self.tip_height
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn deposited(&self) -> u64 {
        self.deposited
    }

    pub fn minted(&self) -> u64 {
        self.minted
    }

    pub fn burned(&self) -> u64 {
        self.burned
    }

    pub fn paid(&self) -> u64 {
        self.paid
    }

    pub fn deposits(&self) -> &[DepositRecord] {
        &self.deposits
    }

    pub fn exits(&self) -> &[ExitRecord] {
        &self.exits
    }

    pub fn balance_of(&self, script_hash: &[u8; 32]) -> u128 {
        self.ledger
            .available_atoms(self.property_id, &script_hash_account(script_hash))
    }

    /// Advances the embedded NEAR light client and updates the domain's committed LC head.
    pub fn advance_near_header(
        &mut self,
        block: &NearLightClientBlock,
    ) -> Result<AuthenticatedNearHeader, NearBridgeError> {
        let header = self.light_client.verify_and_apply_header(block)?;
        self.domain.advance_lc_head(header.block_hash)?;
        Ok(header)
    }

    /// Activates a queued verifier upgrade on the domain and updates `prev_program` for `TLSTMT02`.
    pub fn activate_domain_upgrade(&mut self, height: u64) -> Result<(), NearBridgeError> {
        let prev = self
            .domain
            .active_program()
            .ok_or(BridgeDomainError::NoActiveProgram)?;
        self.domain.activate_upgrade(height)?;
        self.prev_program = prev;
        Ok(())
    }

    /// Enforces W5 fail-closed recorded-verdict boundary on any verifier gate before custody mint.
    pub fn enforce_live_custody_verifier(verifier: &dyn ZkVerifier) -> Result<(), NearBridgeError> {
        assert_recorded_verdict_policy(true, verifier)
            .map_err(NearBridgeError::RecordedVerdictDisallowed)
    }

    /// Applies one authenticated NEAR deposit (`NEARHEAD01` + `NEARPAY01` + `BridgeDomainState`
    /// + conserving `Ledger::Mint`) atomically.
    pub fn apply_authenticated_deposit(
        &mut self,
        height: u64,
        program_id: [u8; 32],
        txid: TxId,
        proof: &NearPay01DepositProof,
    ) -> Result<VerifiedNearDeposit, NearBridgeError> {
        if self.deposits.len() >= MERKLE_CAPACITY {
            return Err(NearBridgeError::MerkleCapacityExceeded);
        }
        let verified = verify_nearpay01_deposit(
            &self.light_client,
            self.domain.domain_id(),
            &self.domain.policy().token,
            &self.domain.policy().vault,
            proof,
        )?;
        let index = self.deposits.len() as u64;
        let leaf = compute_deposit_leaf(
            self.domain.domain_id(),
            index,
            &verified.deposit_id,
            &verified.sender,
            &verified.recipient_script_hash,
            verified.retained_amount,
        )?;
        let next_d = self
            .deposited
            .checked_add(verified.retained_amount)
            .ok_or(NearBridgeError::ArithmeticOverflow)?;
        let next_m = self
            .minted
            .checked_add(verified.retained_amount)
            .ok_or(NearBridgeError::ArithmeticOverflow)?;

        let mut pending_domain = self.domain.clone();
        pending_domain.admit_deposit(
            height,
            program_id,
            verified.deposit_id,
            verified.candidate_id,
            verified.retained_amount,
        )?;

        let mut pending_ledger = self.ledger.clone();
        pending_ledger.apply(
            txid,
            Operation::Mint {
                id: self.property_id,
                issuer: self.bridge_issuer.clone(),
                to: script_hash_account(&verified.recipient_script_hash),
                amount_atoms: u128::from(verified.retained_amount),
            },
        )?;
        pending_ledger.verify_conservation()?;

        self.domain = pending_domain;
        self.ledger = pending_ledger;
        self.deposited = next_d;
        self.minted = next_m;
        self.deposits.push(DepositRecord {
            index,
            deposit_id: verified.deposit_id,
            candidate_id: verified.candidate_id,
            sender: verified.sender.clone(),
            recipient_script_hash: verified.recipient_script_hash,
            amount: verified.retained_amount,
            leaf,
        });
        Ok(verified)
    }

    /// Applies one conserving transfer between two TradeLayer accounts.
    pub fn apply_transfer(
        &mut self,
        txid: TxId,
        from: &[u8; 32],
        to: &[u8; 32],
        amount: u64,
    ) -> Result<(), NearBridgeError> {
        let mut pending_ledger = self.ledger.clone();
        pending_ledger.apply(
            txid,
            Operation::Transfer {
                id: self.property_id,
                from: script_hash_account(from),
                to: script_hash_account(to),
                amount_atoms: u128::from(amount),
            },
        )?;
        pending_ledger.verify_conservation()?;
        self.ledger = pending_ledger;
        Ok(())
    }

    /// Applies one holder exit burn: atomically debits `holder`'s free balance, burns the atoms
    /// in `Ledger`, increments `B`, and appends the deterministic exit leaf to `exit_root`.
    pub fn apply_exit_burn(
        &mut self,
        txid: TxId,
        holder: &[u8; 32],
        near_dest: &str,
        amount: u64,
    ) -> Result<ExitRecord, NearBridgeError> {
        if self.exits.len() >= MERKLE_CAPACITY {
            return Err(NearBridgeError::MerkleCapacityExceeded);
        }
        if !is_valid_near_account(near_dest) {
            return Err(NearBridgeError::Domain(
                BridgeDomainError::InvalidNearAccount,
            ));
        }
        if amount == 0 {
            return Err(NearBridgeError::Domain(BridgeDomainError::ZeroAmount));
        }
        let exit_id = derive_exit_id(self.domain.domain_id(), txid);
        if self.exit_ids.contains(&exit_id) {
            return Err(NearBridgeError::DuplicateExitId);
        }
        let next_b = self
            .burned
            .checked_add(amount)
            .ok_or(NearBridgeError::ArithmeticOverflow)?;
        if next_b > self.minted {
            return Err(NearBridgeError::InvalidStatementInvariant(
                "burned exceeds minted",
            ));
        }
        let leaf = compute_exit_leaf(self.domain.domain_id(), &exit_id, near_dest, amount)?;

        let transfer_leg_tx = TxId::from_bytes(tagged_sha256(
            "TLBRIDGE/EXIT-BURN-LEG-1/V1",
            &[self.domain.domain_id(), &txid.as_bytes()],
        ));
        let burn_leg_tx = TxId::from_bytes(tagged_sha256(
            "TLBRIDGE/EXIT-BURN-LEG-2/V1",
            &[self.domain.domain_id(), &txid.as_bytes()],
        ));
        let mut pending_ledger = self.ledger.clone();
        pending_ledger.apply_batch([
            (
                transfer_leg_tx,
                Operation::Transfer {
                    id: self.property_id,
                    from: script_hash_account(holder),
                    to: self.bridge_issuer.clone(),
                    amount_atoms: u128::from(amount),
                },
            ),
            (
                burn_leg_tx,
                Operation::Burn {
                    id: self.property_id,
                    issuer: self.bridge_issuer.clone(),
                    amount_atoms: u128::from(amount),
                },
            ),
        ])?;
        pending_ledger.verify_conservation()?;

        let record = ExitRecord {
            index: self.exits.len() as u64,
            exit_id,
            holder: *holder,
            near_dest: near_dest.to_owned(),
            amount,
            leaf,
        };
        self.ledger = pending_ledger;
        self.burned = next_b;
        self.exit_ids.insert(exit_id);
        self.exits.push(record.clone());
        Ok(record)
    }

    /// Records confirmed payout settlement `R += amount` for an existing burned exit (at most once).
    pub fn record_paid_exit(
        &mut self,
        exit_id: &[u8; 32],
        amount: u64,
    ) -> Result<(), NearBridgeError> {
        let exit = self
            .exits
            .iter()
            .find(|e| &e.exit_id == exit_id)
            .ok_or(NearBridgeError::UnknownExitId)?;
        if exit.amount != amount || self.paid_exit_ids.contains(exit_id) {
            return Err(NearBridgeError::OverpaidExit);
        }
        let next_r = self
            .paid
            .checked_add(amount)
            .ok_or(NearBridgeError::ArithmeticOverflow)?;
        if next_r > self.burned {
            return Err(NearBridgeError::OverpaidExit);
        }
        self.paid = next_r;
        self.paid_exit_ids.insert(*exit_id);
        Ok(())
    }

    /// Computes canonical commitment over all non-zero TradeLayer holder balances.
    pub fn accounts_root(&self) -> [u8; 32] {
        let holders = self.ledger.holders_of(self.property_id);
        let mut acc = tagged_sha256("TLBRIDGE/ACCOUNTS-EMPTY/V1", &[self.domain.domain_id()]);
        for (acct, bal) in &holders {
            let len_le = (acct.as_str().len() as u32).to_le_bytes();
            let bal_le = bal.to_le_bytes();
            acc = tagged_sha256(
                "TLBRIDGE/ACCOUNTS-STEP/V1",
                &[&acc, &len_le, acct.as_str().as_bytes(), &bal_le],
            );
        }
        let count_le = (holders.len() as u64).to_le_bytes();
        tagged_sha256(
            "TLBRIDGE/ACCOUNTS-ROOT/V1",
            &[self.domain.domain_id(), &count_le, &acc],
        )
    }

    pub fn deposit_root(&self) -> Result<[u8; 32], NearBridgeError> {
        let leaves: Vec<[u8; 32]> = self.deposits.iter().map(|d| d.leaf).collect();
        compute_deposit_root(&leaves)
    }

    pub fn exit_root(&self) -> Result<[u8; 32], NearBridgeError> {
        let leaves: Vec<[u8; 32]> = self.exits.iter().map(|e| e.leaf).collect();
        compute_exit_root(&leaves)
    }

    /// Builds a `TLEXIT01` depth-16 Merkle inclusion proof for exit at `exit_index`.
    pub fn exit_proof(&self, exit_index: usize) -> Result<Tlexit01Proof, NearBridgeError> {
        let record = self
            .exits
            .get(exit_index)
            .ok_or(NearBridgeError::InvalidExitProof(
                "exit index out of bounds",
            ))?;
        let leaves: Vec<[u8; 32]> = self.exits.iter().map(|e| e.leaf).collect();
        let (root, levels, empty) = build_depth16_tree(
            "TLBRIDGE/EXIT-EMPTY/V1",
            "TLBRIDGE/EXIT-NODE/V1",
            "TLBRIDGE/EXIT-ROOT/V1",
            &leaves,
        )?;
        let siblings = extract_depth16_path(&levels, &empty, exit_index);
        Ok(Tlexit01Proof {
            exit_index: record.index,
            exit_count: self.exits.len() as u64,
            exit_id: record.exit_id,
            near_dest: record.near_dest.clone(),
            amount: record.amount,
            siblings,
            exit_root: root,
        })
    }

    /// Applies an ordered contiguous block range with complete-replay tx Merkle verification,
    /// commits state atomically, and emits canonical `TLSTMT02`, `TLBRDG02`, and `TLEXIT01` proofs.
    pub fn finalize_block_transition(
        &mut self,
        blocks: &[TlBridgeBlock],
    ) -> Result<TlBlockTransitionOutput, NearBridgeError> {
        if blocks.is_empty() {
            return Err(NearBridgeError::EmptyBlockRange);
        }
        let active_program = self
            .domain
            .active_program()
            .ok_or(BridgeDomainError::NoActiveProgram)?;

        // Stage the entire transition on a private clone so any error rolls back atomically.
        let mut staged = self.clone();
        let prev_root = staged.current_root;
        let parent_block = staged.tip_block_hash;
        let nullifier_root_in = staged.domain.nullifier_root();
        let first_height = blocks[0].height;
        let exits_before = staged.exits.len();

        let mut tx_roots_acc = tagged_sha256(
            "TLBRIDGE/BLOCK-RANGE-EMPTY/V1",
            &[staged.domain.domain_id()],
        );

        for block in blocks {
            let expected_height = staged
                .tip_height
                .checked_add(1)
                .ok_or(NearBridgeError::ArithmeticOverflow)?;
            if block.height != expected_height {
                return Err(NearBridgeError::BlockHeightContinuity);
            }
            if block.parent_block_hash != staged.tip_block_hash {
                return Err(NearBridgeError::BlockParentMismatch);
            }
            let expected_tx_root =
                compute_block_tx_merkle_root(staged.domain.domain_id(), &block.transactions);
            if expected_tx_root != block.tx_merkle_root {
                return Err(NearBridgeError::BlockTxMerkleMismatch);
            }
            for tx in &block.transactions {
                match tx {
                    TlBridgeTx::Deposit {
                        txid,
                        program_id,
                        proof,
                    } => {
                        staged.apply_authenticated_deposit(
                            block.height,
                            *program_id,
                            *txid,
                            proof,
                        )?;
                    }
                    TlBridgeTx::Transfer {
                        txid,
                        from,
                        to,
                        amount,
                    } => {
                        staged.apply_transfer(*txid, from, to, *amount)?;
                    }
                    TlBridgeTx::ExitBurn {
                        txid,
                        holder,
                        near_dest,
                        amount,
                    } => {
                        staged.apply_exit_burn(*txid, holder, near_dest, *amount)?;
                    }
                    TlBridgeTx::RecordPayout {
                        txid: _,
                        exit_id,
                        amount,
                    } => {
                        staged.record_paid_exit(exit_id, *amount)?;
                    }
                }
            }
            tx_roots_acc = tagged_sha256(
                "TLBRIDGE/BLOCK-RANGE-STEP/V1",
                &[
                    &tx_roots_acc,
                    &block.height.to_le_bytes(),
                    &block.block_hash,
                    &block.tx_merkle_root,
                ],
            );
            staged.tip_height = block.height;
            staged.tip_block_hash = block.block_hash;
        }

        let last_height = staged.tip_height;
        let tip_block = staged.tip_block_hash;
        let accounts_root = staged.accounts_root();
        let deposit_root = staged.deposit_root()?;
        let exit_root = staged.exit_root()?;
        let nullifier_root_out = staged.domain.nullifier_root();

        let next_root = tagged_sha256(
            "TLBRIDGE/STATE-ROOT/V2",
            &[
                staged.domain.domain_id(),
                &prev_root,
                &tx_roots_acc,
                &accounts_root,
                &deposit_root,
                &exit_root,
                &nullifier_root_out,
                &staged.deposited.to_le_bytes(),
                &staged.minted.to_le_bytes(),
                &staged.burned.to_le_bytes(),
                &staged.paid.to_le_bytes(),
                &last_height.to_le_bytes(),
                &tip_block,
            ],
        );

        let next_epoch = staged
            .epoch
            .checked_add(1)
            .ok_or(NearBridgeError::ArithmeticOverflow)?;
        let statement = TlStatementV2 {
            domain: *staged.domain.domain_id(),
            program: active_program,
            prev_program: staged.prev_program,
            key: staged.key_digest,
            previous_root: prev_root,
            next_root,
            parent_block,
            tip_block,
            near_final_block: staged.light_client.head_hash(),
            lc_epoch_id: staged.light_client.epoch_id(),
            lc_bp_hash: staged.light_client.current_bp_hash(),
            nullifier_root_in,
            nullifier_root_out,
            deposit_root,
            exit_root,
            epoch: next_epoch,
            verifier_epoch: staged.domain.verifier_epoch(),
            lc_height: staged.light_client.head_height(),
            first_height,
            last_height,
            deposit_count: staged.deposits.len() as u64,
            exit_count: staged.exits.len() as u64,
            deposited: staged.deposited,
            minted: staged.minted,
            burned: staged.burned,
            paid: staged.paid,
        };
        let statement_wire = statement.encode()?;
        let statement_digest = sha256(&statement_wire);
        let bitcoin_packet = statement.bitcoin_packet()?;

        let mut exit_proofs = Vec::with_capacity(staged.exits.len() - exits_before);
        for idx in exits_before..staged.exits.len() {
            exit_proofs.push(staged.exit_proof(idx)?);
        }

        staged.epoch = next_epoch;
        staged.current_root = next_root;
        staged.save_checkpoint();
        *self = staged;

        Ok(TlBlockTransitionOutput {
            statement,
            statement_wire,
            statement_digest,
            bitcoin_packet,
            exit_proofs,
        })
    }

    /// Independently replays `blocks` from `initial` without mutating `initial`, verifying
    /// complete ordered execution and exact `TLSTMT02` byte-for-byte identity.
    pub fn verify_complete_replay(
        initial: &Self,
        blocks: &[TlBridgeBlock],
        claimed_statement: &TlStatementV2,
    ) -> Result<Self, NearBridgeError> {
        let claimed_wire = claimed_statement.encode()?;
        if claimed_statement.domain != *initial.domain.domain_id()
            || claimed_statement.previous_root != initial.current_root
            || claimed_statement.parent_block != initial.tip_block_hash
            || claimed_statement.nullifier_root_in != initial.domain.nullifier_root()
        {
            return Err(NearBridgeError::ReplayStatementMismatch);
        }
        let mut replayed = initial.clone();
        let output = replayed.finalize_block_transition(blocks)?;
        if output.statement_wire != claimed_wire {
            return Err(NearBridgeError::ReplayStatementMismatch);
        }
        Ok(replayed)
    }

    /// Rolls back engine state to a previously checkpointed height (for Bitcoin reorg recovery).
    pub fn rollback_to_height(&mut self, target_height: u64) -> Result<(), NearBridgeError> {
        let pos = self
            .checkpoints
            .iter()
            .rposition(|snap| snap.tip_height == target_height)
            .ok_or(NearBridgeError::UnknownRollbackHeight)?;
        let snap = self.checkpoints[pos].clone();
        self.checkpoints.truncate(pos + 1);
        self.domain = snap.domain;
        self.light_client = snap.light_client;
        self.ledger = snap.ledger;
        self.epoch = snap.epoch;
        self.current_root = snap.current_root;
        self.tip_block_hash = snap.tip_block_hash;
        self.tip_height = snap.tip_height;
        self.deposits = snap.deposits;
        self.exits = snap.exits;
        self.exit_ids = snap.exit_ids;
        self.paid_exit_ids = snap.paid_exit_ids;
        self.deposited = snap.deposited;
        self.minted = snap.minted;
        self.burned = snap.burned;
        self.paid = snap.paid;
        self.prev_program = snap.prev_program;
        Ok(())
    }

    fn save_checkpoint(&mut self) {
        self.checkpoints.push(TlBridgeSnapshot {
            domain: self.domain.clone(),
            light_client: self.light_client.clone(),
            ledger: self.ledger.clone(),
            epoch: self.epoch,
            current_root: self.current_root,
            tip_block_hash: self.tip_block_hash,
            tip_height: self.tip_height,
            deposits: self.deposits.clone(),
            exits: self.exits.clone(),
            exit_ids: self.exit_ids.clone(),
            paid_exit_ids: self.paid_exit_ids.clone(),
            deposited: self.deposited,
            minted: self.minted,
            burned: self.burned,
            paid: self.paid,
            prev_program: self.prev_program,
        });
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn sha512_fips_vectors() {
        assert_eq!(
            hex_lower(&sha512(b"")),
            "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce\
             47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"
        );
        assert_eq!(
            hex_lower(&sha512(b"abc")),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
             2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
        assert_eq!(
            hex_lower(&sha512(
                b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmno\
                  ijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
            )),
            "8e959b75dae313da8cf4f72814fc143f8f7779c6eb9f7fa17299aeadb6889018\
             501d289e4900f7e4331b99dec4b5433ac7d329eeb6dd26545e96e55b874be909"
        );
    }

    #[test]
    fn edwards25519_curve_constants_hold() {
        let d = ed_d();
        assert_eq!(
            hex_lower(&d.to_bytes()),
            "a3785913ca4deb75abd841414d0a700098e879777940c78c73fe6f2bee6c0352"
        );
        let sqrt_m1 = ed_sqrt_m1();
        assert_eq!(
            hex_lower(&sqrt_m1.to_bytes()),
            "b0a00e4a271beec478e42fad0618432fa7d7fb3d99004d2b0bdfc14f8024832b"
        );
        assert!(sqrt_m1.sq().ct_eq(Fe::ONE.neg()));
        let b = EdPoint::base_point();
        assert_eq!(
            hex_lower(&b.compress()),
            "5866666666666666666666666666666666666666666666666666666666666666"
        );
    }
}
