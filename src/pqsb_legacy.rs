//! Production-hardened integration of Espresso Systems' PQSB-Legacy
//! (Practical Quantum Safe Bitcoin, bare Legacy script variant) for TradeLayer.
//!
//! Hard Bitcoin consensus & security invariants enforced here:
//! 1. **Bare Legacy script only**: `<= 10,000` bytes and `<= 201` counted
//!    non-push opcodes (including `OP_CHECKMULTISIG` key charges). Never
//!    wrapped in P2SH (520-byte redeemScript cap) or P2TR (quantum-vulnerable
//!    key-path spend) or P2WSH.
//! 2. **Strict One-Time Signature (OTS) discipline**: every vault outpoint gets
//!    at most ONE valid spend witness. Fee bumping MUST occur exclusively via
//!    CPFP on a dedicated Pay-to-Anchor (`P2A`: `51 02 4e 73`) or change output
//!    without modifying the signed transaction digest.
//! 3. **Strict BIP-68 Bit-31 nonce grinding**: every spend transaction sets
//!    `nSequence >= 0x8000_0000` (bit 31 = 1, `<= 0xffff_fff0`) and a past
//!    `nLockTime` (`>= 500_000_000`), ensuring no relative or absolute timelock
//!    ever blocks broadcast in Bitcoin Core v2 transactions.
//! 4. **Zero plaintext secrets**: secret structures redact `Debug` and zeroize
//!    on `Drop`; persistence is strictly AES-256-GCM via `pqsb_vault_store`.
//! 5. **Zero external crates**, `#![forbid(unsafe_code)]`.

use crate::aes_gcm::{hkdf_sha256, zeroize_bytes};
use crate::hash160::{hash160, ripemd160};
use crate::hash256::{double_sha256, sha256, Sha256Hasher};
use crate::secp256k1::{
    encode_der_signature, pqsb_distance_items, pqsb_distance_sign, pqsb_double_diff_be,
    pqsb_length_bounds, pqsb_recover_dummy_pubkey, scalar_mul_g_compressed, scalar_neg_mod_n,
    scalar_sub_mod_n, sign_ecdsa_rfc6979_low_s, verify_ecdsa_digest, SecpError, PQSB_FIXED_R_BE,
    SECP256K1_HALF_N_BE, SECP256K1_N_BE,
};
use crate::sha1::sha1;
use core::fmt;
use std::collections::{BTreeMap, BTreeSet};

// ---------------------------------------------------------------------------
// Bitcoin Legacy consensus & PQSB-Legacy protocol constants
// ---------------------------------------------------------------------------

pub const MAX_LEGACY_SCRIPT_BYTES: usize = 10_000;
pub const MAX_LEGACY_SCRIPT_OPS: usize = 201;
pub const MAX_SCRIPT_PUSH_BYTES: usize = 520;
pub const MAX_SCRIPT_STACK_ITEMS: usize = 1_000;
pub const MAX_SCRIPT_NUMBER_BYTES: usize = 4;

/// Bitcoin Core Pay-to-Anchor (P2A, BIP-431) scriptPubKey: `OP_1 <0x4e73>`.
/// Anyone-can-spend witness-v1 2-byte program with standard 240-sat dust floor.
pub const P2A_SCRIPT_PUBKEY: [u8; 4] = [0x51, 0x02, 0x4e, 0x73];
pub const P2A_MIN_VALUE_SATS: u64 = 240;

/// BIP-68 disable flag (bit 31 set): prevents relative timelocks in v2 txs.
pub const SEQ_BIP68_DISABLE: u32 = 0x8000_0000;
/// Highest sequence value searched before rolling `nLockTime` (keeps locktime active).
pub const SEQ_GRIND_END: u32 = 0xffff_fff0;
/// Past Unix timestamp (Nov 1985) always final in any Bitcoin block.
pub const DEFAULT_PAST_LOCKTIME: u32 = 500_000_000;

pub const SIGHASH_ALL: u8 = 0x01;
const FLOOR_BYTE: u8 = 0x42;

/// Domain tag for deterministic canonical PQSB-Legacy Vault ID derivation.
pub const PQSB_VAULT_ID_DOMAIN: &[u8] = b"TL-PQSB-LEGACY-VAULT-V1\0";
/// Domain tag for binding an L2 ML-DSA-65 channel epoch to a single L1 PQSB vault.
pub const PQSB_L2_EPOCH_BIND_DOMAIN: &[u8] = b"TL-PQSB-L2-EPOCH-BIND-V1\0";
/// Domain tag for HD key derivation into PQSB-Legacy secrets.
pub const PQSB_HD_KEYGEN_DOMAIN: &[u8] = b"TL-PQSB-LEGACY-HD-KEYGEN-V1";

// Bitcoin Script opcodes used by PQSB-Legacy
const OP_0: u8 = 0x00;
const OP_PUSHDATA1: u8 = 0x4c;
const OP_PUSHDATA2: u8 = 0x4d;
const OP_PUSHDATA4: u8 = 0x4e;
const OP_1NEGATE: u8 = 0x4f;
const OP_1: u8 = 0x51;
const OP_16: u8 = 0x60;
const OP_2DUP: u8 = 0x6e;
const OP_DEPTH: u8 = 0x74;
const OP_DUP: u8 = 0x76;
const OP_OVER: u8 = 0x78;
const OP_PICK: u8 = 0x79;
const OP_ROLL: u8 = 0x7a;
const OP_SIZE: u8 = 0x82;
const OP_EQUALVERIFY: u8 = 0x88;
const OP_MIN: u8 = 0xa3;
const OP_RIPEMD160: u8 = 0xa6;
const OP_SHA1: u8 = 0xa7;
const OP_SHA256: u8 = 0xa8;
const OP_HASH160: u8 = 0xa9;
const OP_CODESEPARATOR: u8 = 0xab;
const OP_CHECKSIG: u8 = 0xac;
const OP_CHECKSIGVERIFY: u8 = 0xad;
const OP_CHECKMULTISIG: u8 = 0xae;
const OP_CHECKMULTISIGVERIFY: u8 = 0xaf;

/// The 58 integers below 128 that are x-coordinates of points on secp256k1.
/// Used to generate up to `58 * 127 = 7,366` distinct 9-byte dummy signatures.
pub const DUMMY_X: [u8; 58] = [
    1, 2, 3, 4, 6, 8, 12, 13, 14, 16, 20, 22, 25, 27, 32, 33, 38, 39, 43, 44, 45, 47, 48, 52, 56,
    57, 59, 61, 63, 64, 66, 69, 73, 74, 76, 77, 81, 82, 83, 85, 88, 89, 90, 91, 95, 97, 102, 104,
    106, 107, 110, 111, 112, 115, 118, 119, 123, 126,
];

// ---------------------------------------------------------------------------
// Error types & network tags
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PqsbNetwork {
    Mainnet,
    Testnet,
    Regtest,
}

impl PqsbNetwork {
    pub const fn tag_byte(self) -> u8 {
        match self {
            Self::Mainnet => 0x00,
            Self::Testnet => 0x01,
            Self::Regtest => 0x02,
        }
    }

    pub const fn vault_hrp(self) -> &'static str {
        match self {
            Self::Mainnet => "tlpq",
            Self::Testnet => "tltpq",
            Self::Regtest => "tlrpq",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mainnet => "mainnet",
            Self::Testnet => "testnet",
            Self::Regtest => "regtest",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PqsbLegacyError {
    ScriptTooLarge { len: usize },
    TooManyOps { ops: usize },
    PushTooLarge { len: usize },
    StackOverflow { items: usize },
    StackUnderflow,
    ScriptTruncated,
    NonPushScriptSig,
    UnexpectedWitness,
    WrappedScriptForbidden(&'static str),
    NotPqsbLegacyTemplate(&'static str),
    InvalidParameters(&'static str),
    DuplicateCommitment,
    StrictDerCommitmentCollision,
    ScalarWindowOverlap,
    ScalarOutOfRange,
    InvalidScriptNumber,
    EqualVerifyFailed { pc: usize },
    CheckSigFailed { pc: usize },
    CheckMultiSigFailed { pc: usize },
    MalformedDerSignature { pc: usize },
    NonAllSighash { hashtype: u8, pc: usize },
    InvalidNullDummy { pc: usize },
    UnsupportedOpcode { opcode: u8, pc: usize },
    FinalStackFalse,
    TransactionParse(&'static str),
    Crypto(SecpError),
    SolutionInvalid(&'static str),
    SequenceRelativeLockRisk,
    OtsViolation(&'static str),
    ZeroKeyDegenerate,
}

impl fmt::Display for PqsbLegacyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for PqsbLegacyError {}

impl From<SecpError> for PqsbLegacyError {
    fn from(e: SecpError) -> Self {
        Self::Crypto(e)
    }
}

// ---------------------------------------------------------------------------
// Parameter Profiles (Baseline vs TradeLayer GPU-Optimized 124 / 128 / 132)
// ---------------------------------------------------------------------------

/// Parameter set for a 4-component PQSB-Legacy bare locking script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PqsbLegacyParams {
    pub name: &'static str,
    /// Exact short-signature lengths `D_0..D_3` in DER+SIGHASH_ALL bytes.
    pub d_lens: [usize; 4],
    /// Auxiliary openings `t_1..t_3` per subset slot.
    pub t_picks: [usize; 3],
    /// Shared auxiliary list length `K`.
    pub aux_list_k: usize,
    /// Scalar vector lengths `N_0..N_3` (must be `1` for any small-scalar slot).
    pub scalar_counts: [usize; 4],
    /// Whether slot `i` uses a pinned small scalar `s_i = 1` (+1 bit/slot, -3 ops/slot).
    /// All `false` is standard Espresso secret-vector PQSB-Legacy (`VVVV`).
    pub small_scalar: [bool; 4],
    /// Classical per-try forgery resistance in hundredths of a bit (e.g., 12400 = 124.00 bits).
    pub security_centibits: u32,
}

impl PqsbLegacyParams {
    /// Espresso baseline 124-bit (`legacy_four.py` level 124): 9,987 B, 199 ops.
    pub const LEVEL_124_BASELINE: Self = Self {
        name: "pqsb-legacy-124-baseline",
        d_lens: [56, 56, 56, 56],
        t_picks: [4, 4, 4],
        aux_list_k: 206,
        scalar_counts: [30, 37, 40, 43],
        small_scalar: [false, false, false, false],
        security_centibits: 12_400,
    };

    /// TradeLayer GPU-optimized 124-bit: shifts budget from K/N0 to N1..N3 to match
    /// the ~6.5x Mode-7 vs Mode-8 GPU throughput ratio (10,000 B, 199 ops, -20% seq / -31% fused Mode 8 work).
    pub const LEVEL_124_OPTIMIZED: Self = Self {
        name: "pqsb-legacy-124-tl-opt",
        d_lens: [56, 56, 56, 56],
        t_picks: [4, 4, 4],
        aux_list_k: 201,
        scalar_counts: [20, 44, 46, 48],
        small_scalar: [false, false, false, false],
        security_centibits: 12_400,
    };

    /// Exact 128.00-bit small-scalar (`SSSS`, `s_i = 1`, `t=(4,4,5)`, `K=305`, 9,979 B, 196 ops).
    /// Included for completeness; strictly Pareto-dominated in GPU signing time by `LEVEL_132_OPTIMIZED`.
    pub const LEVEL_128_EXACT_SSSS: Self = Self {
        name: "pqsb-legacy-128-exact-ssss",
        d_lens: [56, 56, 56, 56],
        t_picks: [4, 4, 5],
        aux_list_k: 305,
        scalar_counts: [1, 1, 1, 1],
        small_scalar: [true, true, true, true],
        security_centibits: 12_800,
    };

    /// Espresso baseline 132-bit (`legacy_four.py` level 132): 10,000 B, 199 ops.
    pub const LEVEL_132_BASELINE: Self = Self {
        name: "pqsb-legacy-132-baseline",
        d_lens: [55, 56, 56, 56],
        t_picks: [4, 4, 4],
        aux_list_k: 222,
        scalar_counts: [48, 26, 26, 27],
        small_scalar: [false, false, false, false],
        security_centibits: 13_200,
    };

    /// TradeLayer GPU-optimized 132-bit (recommended profile for >=128-bit and 132-bit targets):
    /// 10,000 B, 199 ops, +4 bits safety margin over 128-bit and ~29x faster than exact 128-bit SSSS.
    pub const LEVEL_132_OPTIMIZED: Self = Self {
        name: "pqsb-legacy-132-tl-opt",
        d_lens: [55, 56, 56, 56],
        t_picks: [4, 4, 4],
        aux_list_k: 222,
        scalar_counts: [46, 26, 27, 28],
        small_scalar: [false, false, false, false],
        security_centibits: 13_200,
    };

    /// Fast regtest profile with identical 9,987-byte / 199-opcode bare script structure to
    /// `LEVEL_124_BASELINE` but `D = (58, 58, 58, 58)` (~2^12 trials) for sub-second regtest & fuzz tests.
    pub const LEVEL_REGTEST_FAST: Self = Self {
        name: "pqsb-legacy-regtest-d58",
        d_lens: [58, 58, 58, 58],
        t_picks: [4, 4, 4],
        aux_list_k: 206,
        scalar_counts: [30, 37, 40, 43],
        small_scalar: [false, false, false, false],
        security_centibits: 6_000,
    };

    /// Total scriptSig push items required by this parameter set.
    pub const fn expected_witness_items(&self) -> usize {
        let sum_t = self.t_picks[0] + self.t_picks[1] + self.t_picks[2];
        let small_count = (self.small_scalar[0] as usize)
            + (self.small_scalar[1] as usize)
            + (self.small_scalar[2] as usize)
            + (self.small_scalar[3] as usize);
        21 + 3 * sum_t - small_count
    }

    pub fn validate(&self) -> Result<(), PqsbLegacyError> {
        for &d in &self.d_lens {
            if !(30..=59).contains(&d) {
                return Err(PqsbLegacyError::InvalidParameters("D out of 30..=59"));
            }
        }
        let sum_t: usize = self.t_picks.iter().sum();
        if self.t_picks.contains(&0) || self.aux_list_k <= sum_t + 1 || self.aux_list_k > 400 {
            return Err(PqsbLegacyError::InvalidParameters("invalid t or K"));
        }
        for i in 0..4 {
            if self.small_scalar[i] {
                if self.scalar_counts[i] != 1 {
                    return Err(PqsbLegacyError::InvalidParameters(
                        "small_scalar slot requires N_i == 1",
                    ));
                }
            } else if self.scalar_counts[i] == 0 {
                return Err(PqsbLegacyError::InvalidParameters("N_i must be >= 1"));
            }
        }
        let small_count = self.small_scalar.iter().filter(|&&b| b).count();
        let ops = 87 + 10 * self.t_picks[0] + 9 * self.t_picks[1] + 9 * self.t_picks[2]
            - 3 * small_count;
        if ops > MAX_LEGACY_SCRIPT_OPS {
            return Err(PqsbLegacyError::TooManyOps { ops });
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Canonical PQSB-Legacy Vault ID & Bech32m Address (Workstream 1)
// ---------------------------------------------------------------------------

/// Deterministic canonical identifier for a bare PQSB-Legacy custody output:
/// `SHA256("TL-PQSB-LEGACY-VAULT-V1\0" || network_byte || compact_size(len) || bare_scriptPubKey)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PqsbVaultId {
    pub network: PqsbNetwork,
    pub digest: [u8; 32],
}

impl PqsbVaultId {
    /// Derives the canonical Vault ID from a validated bare PQSB-Legacy scriptPubKey.
    /// Rejects P2SH, P2TR, P2WSH, oversized scripts (> 10,000 B), > 201 ops, or non-PQSB scripts.
    pub fn from_bare_script(
        network: PqsbNetwork,
        bare_script_pubkey: &[u8],
    ) -> Result<Self, PqsbLegacyError> {
        inspect_pqsb_legacy_script(bare_script_pubkey)?;
        Ok(Self::from_checked_script(network, bare_script_pubkey))
    }

    pub(crate) fn from_checked_script(network: PqsbNetwork, script: &[u8]) -> Self {
        let mut preimage = Vec::with_capacity(PQSB_VAULT_ID_DOMAIN.len() + 1 + 3 + script.len());
        preimage.extend_from_slice(PQSB_VAULT_ID_DOMAIN);
        preimage.push(network.tag_byte());
        write_compact_size(&mut preimage, script.len());
        preimage.extend_from_slice(script);
        Self {
            network,
            digest: sha256(&preimage),
        }
    }

    /// Canonical Bech32m TradeLayer PQSB-Legacy Vault Address (`tlpq1...` / `tltpq1...` / `tlrpq1...`).
    pub fn to_address(self) -> String {
        bech32m_encode(self.network.vault_hrp(), &self.digest)
    }

    /// Decodes a canonical Bech32m PQSB-Legacy Vault Address back into `(network, digest)`.
    pub fn from_address(addr: &str) -> Result<Self, PqsbLegacyError> {
        let (hrp, data) = bech32m_decode(addr)
            .ok_or(PqsbLegacyError::InvalidParameters("invalid bech32m vault address"))?;
        let network = match hrp.as_str() {
            "tlpq" => PqsbNetwork::Mainnet,
            "tltpq" => PqsbNetwork::Testnet,
            "tlrpq" => PqsbNetwork::Regtest,
            _ => {
                return Err(PqsbLegacyError::InvalidParameters(
                    "unknown PQSB vault address HRP",
                ))
            }
        };
        if data.len() != 32 {
            return Err(PqsbLegacyError::InvalidParameters(
                "vault id payload must be 32 bytes",
            ));
        }
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&data);
        Ok(Self { network, digest })
    }

    pub fn to_hex(self) -> String {
        hex_encode(&self.digest)
    }
}

impl fmt::Display for PqsbVaultId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_address())
    }
}

// ---------------------------------------------------------------------------
// Script encoding, parsing, FindAndDelete, and BIP-66 DER helpers
// ---------------------------------------------------------------------------

pub(crate) fn write_compact_size(out: &mut Vec<u8>, n: usize) {
    if n < 0xfd {
        out.push(n as u8);
    } else if n <= 0xffff {
        out.push(0xfd);
        out.extend_from_slice(&(n as u16).to_le_bytes());
    } else {
        out.push(0xfe);
        out.extend_from_slice(&(n as u32).to_le_bytes());
    }
}

pub(crate) fn read_compact_size(data: &[u8], pos: &mut usize) -> Result<usize, PqsbLegacyError> {
    let first = *data.get(*pos).ok_or(PqsbLegacyError::TransactionParse("eof varint"))?;
    *pos += 1;
    match first {
        0..=0xfc => Ok(usize::from(first)),
        0xfd => {
            let b = data
                .get(*pos..*pos + 2)
                .ok_or(PqsbLegacyError::TransactionParse("eof varint u16"))?;
            *pos += 2;
            let v = u16::from_le_bytes([b[0], b[1]]);
            if v < 0xfd {
                return Err(PqsbLegacyError::TransactionParse("non-canonical varint"));
            }
            Ok(usize::from(v))
        }
        0xfe => {
            let b = data
                .get(*pos..*pos + 4)
                .ok_or(PqsbLegacyError::TransactionParse("eof varint u32"))?;
            *pos += 4;
            let v = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            if v <= 0xffff {
                return Err(PqsbLegacyError::TransactionParse("non-canonical varint"));
            }
            usize::try_from(v).map_err(|_| PqsbLegacyError::TransactionParse("varint overflow"))
        }
        0xff => Err(PqsbLegacyError::TransactionParse("64-bit varint unsupported")),
    }
}

pub fn script_push(data: &[u8]) -> Result<Vec<u8>, PqsbLegacyError> {
    let n = data.len();
    if n > MAX_SCRIPT_PUSH_BYTES {
        return Err(PqsbLegacyError::PushTooLarge { len: n });
    }
    let mut out = Vec::with_capacity(n + 3);
    if n == 0 {
        out.push(OP_0);
    } else if n <= 75 {
        out.push(n as u8);
        out.extend_from_slice(data);
    } else if n <= 255 {
        out.push(OP_PUSHDATA1);
        out.push(n as u8);
        out.extend_from_slice(data);
    } else {
        out.push(OP_PUSHDATA2);
        out.extend_from_slice(&(n as u16).to_le_bytes());
        out.extend_from_slice(data);
    }
    Ok(out)
}

pub fn encode_script_num(v: i64) -> Vec<u8> {
    if v == 0 {
        return Vec::new();
    }
    let neg = v < 0;
    let mut abs = v.unsigned_abs();
    let mut out = Vec::with_capacity(8);
    while abs > 0 {
        out.push((abs & 0xff) as u8);
        abs >>= 8;
    }
    if out.last().copied().unwrap_or(0) & 0x80 != 0 {
        out.push(if neg { 0x80 } else { 0x00 });
    } else if neg {
        if let Some(last) = out.last_mut() {
            *last |= 0x80;
        }
    }
    out
}

pub fn decode_script_num(bytes: &[u8]) -> Result<i64, PqsbLegacyError> {
    if bytes.len() > MAX_SCRIPT_NUMBER_BYTES {
        return Err(PqsbLegacyError::InvalidScriptNumber);
    }
    if bytes.is_empty() {
        return Ok(0);
    }
    let mut result: i64 = 0;
    for (i, &b) in bytes.iter().enumerate() {
        result |= i64::from(b) << (8 * i);
    }
    let last = *bytes.last().expect("nonempty");
    if last & 0x80 != 0 {
        let sign_bit = 0x80i64 << (8 * (bytes.len() - 1));
        Ok(-(result & !sign_bit))
    } else {
        Ok(result)
    }
}

pub fn script_push_num(v: i64) -> Vec<u8> {
    if v == 0 {
        vec![OP_0]
    } else if (1..=16).contains(&v) {
        vec![OP_1 + (v as u8) - 1]
    } else if v == -1 {
        vec![OP_1NEGATE]
    } else {
        script_push(&encode_script_num(v)).expect("script num <= 9 bytes")
    }
}

/// BIP-66 strict DER signature encoding check (including trailing hash-type byte).
pub fn is_strict_der_signature(sig: &[u8]) -> bool {
    let n = sig.len();
    if !(9..=73).contains(&n) || sig[0] != 0x30 || usize::from(sig[1]) != n - 3 {
        return false;
    }
    if sig[2] != 0x02 {
        return false;
    }
    let lr = usize::from(sig[3]);
    if lr == 0 || 5 + lr >= n || sig[4 + lr] != 0x02 {
        return false;
    }
    let ls = usize::from(sig[5 + lr]);
    if ls == 0 || lr + ls + 7 != n {
        return false;
    }
    if sig[4] & 0x80 != 0 || (lr > 1 && sig[4] == 0x00 && sig[5] & 0x80 == 0) {
        return false;
    }
    if sig[lr + 6] & 0x80 != 0 || (ls > 1 && sig[lr + 6] == 0x00 && sig[lr + 7] & 0x80 == 0) {
        return false;
    }
    true
}

fn parse_der_compact(sig: &[u8]) -> Option<([u8; 64], u8)> {
    if !is_strict_der_signature(sig) {
        return None;
    }
    let lr = usize::from(sig[3]);
    let ls = usize::from(sig[5 + lr]);
    let r_raw = &sig[4..4 + lr];
    let s_raw = &sig[6 + lr..6 + lr + ls];
    let r_trim = if r_raw.len() > 1 && r_raw[0] == 0 {
        &r_raw[1..]
    } else {
        r_raw
    };
    let s_trim = if s_raw.len() > 1 && s_raw[0] == 0 {
        &s_raw[1..]
    } else {
        s_raw
    };
    if r_trim.len() > 32 || s_trim.len() > 32 {
        return None;
    }
    let mut compact = [0u8; 64];
    compact[32 - r_trim.len()..32].copy_from_slice(r_trim);
    compact[64 - s_trim.len()..64].copy_from_slice(s_trim);
    Some((compact, *sig.last().expect("len >= 9")))
}

type ParsedOpcode<'a> = (u8, &'a [u8], Option<&'a [u8]>);

/// Parses one opcode item starting at `*pc`, returning `(opcode, raw_item_slice, pushed_bytes_if_push)`.
fn next_opcode<'a>(script: &'a [u8], pc: &mut usize) -> Result<ParsedOpcode<'a>, PqsbLegacyError> {
    let start = *pc;
    let op = *script.get(start).ok_or(PqsbLegacyError::ScriptTruncated)?;
    let (end, pushed) = match op {
        OP_0 => (start + 1, Some(&script[start + 1..start + 1])),
        1..=75 => {
            let end = start + 1 + usize::from(op);
            if end > script.len() {
                return Err(PqsbLegacyError::ScriptTruncated);
            }
            (end, Some(&script[start + 1..end]))
        }
        OP_PUSHDATA1 => {
            let len = usize::from(*script.get(start + 1).ok_or(PqsbLegacyError::ScriptTruncated)?);
            let end = start + 2 + len;
            if end > script.len() {
                return Err(PqsbLegacyError::ScriptTruncated);
            }
            (end, Some(&script[start + 2..end]))
        }
        OP_PUSHDATA2 => {
            let b = script
                .get(start + 1..start + 3)
                .ok_or(PqsbLegacyError::ScriptTruncated)?;
            let len = usize::from(u16::from_le_bytes([b[0], b[1]]));
            let end = start + 3 + len;
            if end > script.len() {
                return Err(PqsbLegacyError::ScriptTruncated);
            }
            (end, Some(&script[start + 3..end]))
        }
        OP_PUSHDATA4 => {
            let b = script
                .get(start + 1..start + 5)
                .ok_or(PqsbLegacyError::ScriptTruncated)?;
            let len = usize::try_from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .map_err(|_| PqsbLegacyError::ScriptTruncated)?;
            let end = start + 5 + len;
            if end > script.len() {
                return Err(PqsbLegacyError::ScriptTruncated);
            }
            (end, Some(&script[start + 5..end]))
        }
        OP_1NEGATE | OP_1..=OP_16 => (start + 1, None),
        _ => (start + 1, None),
    };
    *pc = end;
    Ok((op, &script[start..end], pushed))
}

/// Evaluates push value for an opcode item, matching Bitcoin Core's `CScript` push semantics.
fn push_item_value(op: u8, pushed: Option<&[u8]>) -> Option<Vec<u8>> {
    if let Some(bytes) = pushed {
        return Some(bytes.to_vec());
    }
    match op {
        OP_1NEGATE => Some(vec![0x81]),
        OP_1..=OP_16 => Some(vec![op - 0x50]),
        _ => None,
    }
}

/// Exact Bitcoin Core `count_ops` (201-opcode consensus rule), including
/// `OP_CHECKMULTISIG[VERIFY]` key charges from the immediately preceding small int.
pub fn count_legacy_ops(script: &[u8]) -> Result<usize, PqsbLegacyError> {
    let mut pc = 0usize;
    let mut ops = 0usize;
    let mut last_small: Option<usize> = None;
    while pc < script.len() {
        let (op, _, _) = next_opcode(script, &mut pc)?;
        if op > OP_16 {
            ops += 1;
        }
        if op == OP_CHECKMULTISIG || op == OP_CHECKMULTISIGVERIFY {
            ops += last_small.unwrap_or(20);
        }
        last_small = if (OP_1..=OP_16).contains(&op) {
            Some(usize::from(op - 0x50))
        } else {
            None
        };
    }
    Ok(ops)
}

/// Removes all `OP_CODESEPARATOR` opcodes at opcode boundaries (for legacy sighash).
pub fn strip_code_separators(script: &[u8]) -> Result<Vec<u8>, PqsbLegacyError> {
    let mut pc = 0usize;
    let mut out = Vec::with_capacity(script.len());
    while pc < script.len() {
        let (op, raw, _) = next_opcode(script, &mut pc)?;
        if op != OP_CODESEPARATOR {
            out.extend_from_slice(raw);
        }
    }
    Ok(out)
}

/// Exact Bitcoin Core `FindAndDelete`: removes canonical push of `sig` wherever
/// it begins at an opcode boundary.
pub fn find_and_delete(script: &[u8], sig: &[u8]) -> Result<Vec<u8>, PqsbLegacyError> {
    let pat = script_push(sig)?;
    let mut pc = 0usize;
    let mut out = Vec::with_capacity(script.len());
    while pc < script.len() {
        while script[pc..].starts_with(&pat) {
            pc += pat.len();
        }
        if pc >= script.len() {
            break;
        }
        let (_, raw, _) = next_opcode(script, &mut pc)?;
        out.extend_from_slice(raw);
    }
    Ok(out)
}

/// Generates `count` distinct 9-byte recoverable dummy signatures `(x, y, SIGHASH_ALL)`.
pub fn dummy_signatures(count: usize) -> Vec<[u8; 9]> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let x = DUMMY_X[i % DUMMY_X.len()];
        let y = (i / DUMMY_X.len() + 1) as u8;
        assert!(y < 0x80, "dummy count exceeds 7,366");
        out.push([0x30, 0x06, 0x02, 0x01, x, 0x02, 0x01, y, SIGHASH_ALL]);
    }
    out
}

// ---------------------------------------------------------------------------
// Bare PQSB-Legacy Script Recognizer & Structural Classification
// ---------------------------------------------------------------------------

/// Structural summary of a validated bare PQSB-Legacy scriptPubKey.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PqsbLegacyScriptSummary {
    pub script_bytes: usize,
    pub counted_ops: usize,
    pub expected_witness_items: usize,
    pub cosig_pubkey: [u8; 33],
    pub d_lens: [usize; 4],
    pub separator_offsets: [usize; 4],
    pub multisig_key_counts: [usize; 3],
}

/// Verifies that `script` is a canonical bare Legacy PQSB script (NOT wrapped in
/// P2SH, P2TR, or P2WSH), within 10,000 bytes and 201 opcodes, and extracts its
/// structural invariants.
pub fn inspect_pqsb_legacy_script(script: &[u8]) -> Result<PqsbLegacyScriptSummary, PqsbLegacyError> {
    if script.len() > MAX_LEGACY_SCRIPT_BYTES {
        return Err(PqsbLegacyError::ScriptTooLarge { len: script.len() });
    }
    // Reject standard wrapped templates explicitly (Hard Constraint 1).
    if script.len() == 23 && script[0] == OP_HASH160 && script[1] == 20 && script[22] == 0x87 {
        return Err(PqsbLegacyError::WrappedScriptForbidden("P2SH"));
    }
    if script.len() == 34 && script[0] == OP_1 && script[1] == 32 {
        return Err(PqsbLegacyError::WrappedScriptForbidden("P2TR"));
    }
    if script.len() == 34 && script[0] == OP_0 && script[1] == 32 {
        return Err(PqsbLegacyError::WrappedScriptForbidden("P2WSH"));
    }
    if script.len() == 22 && script[0] == OP_0 && script[1] == 20 {
        return Err(PqsbLegacyError::WrappedScriptForbidden("P2WPKH"));
    }
    if script.len() == 25 && script[..3] == [OP_DUP, OP_HASH160, 20] && script[23..] == [OP_EQUALVERIFY, OP_CHECKSIG] {
        return Err(PqsbLegacyError::NotPqsbLegacyTemplate("P2PKH"));
    }
    if script.len() < 400 {
        return Err(PqsbLegacyError::NotPqsbLegacyTemplate("script too short for PQSB-Legacy"));
    }

    let counted_ops = count_legacy_ops(script)?;
    if counted_ops > MAX_LEGACY_SCRIPT_OPS {
        return Err(PqsbLegacyError::TooManyOps { ops: counted_ops });
    }

    // Parse prefix: OP_DEPTH <items> OP_EQUALVERIFY <cosig_pub:33> OP_CHECKSIGVERIFY
    let mut pc = 0usize;
    let (op0, _, _) = next_opcode(script, &mut pc)?;
    if op0 != OP_DEPTH {
        return Err(PqsbLegacyError::NotPqsbLegacyTemplate("missing OP_DEPTH preamble"));
    }
    let (op_items, _, p_items) = next_opcode(script, &mut pc)?;
    let items_bytes = push_item_value(op_items, p_items)
        .ok_or(PqsbLegacyError::NotPqsbLegacyTemplate("missing witness item count"))?;
    let expected_items = decode_script_num(&items_bytes)?;
    if !(20..=120).contains(&expected_items) {
        return Err(PqsbLegacyError::NotPqsbLegacyTemplate("witness item count out of range"));
    }
    let (op_eqv, _, _) = next_opcode(script, &mut pc)?;
    if op_eqv != OP_EQUALVERIFY {
        return Err(PqsbLegacyError::NotPqsbLegacyTemplate("missing OP_DEPTH EQUALVERIFY"));
    }
    let (op_pk, _, p_pk) = next_opcode(script, &mut pc)?;
    let pk_bytes = push_item_value(op_pk, p_pk)
        .ok_or(PqsbLegacyError::NotPqsbLegacyTemplate("missing cosig pubkey"))?;
    if pk_bytes.len() != 33 || !matches!(pk_bytes[0], 0x02 | 0x03) {
        return Err(PqsbLegacyError::NotPqsbLegacyTemplate("cosig pubkey must be 33-byte compressed SEC1"));
    }
    let mut cosig_pubkey = [0u8; 33];
    cosig_pubkey.copy_from_slice(&pk_bytes);
    let (op_csig, _, _) = next_opcode(script, &mut pc)?;
    if op_csig != OP_CHECKSIGVERIFY {
        return Err(PqsbLegacyError::NotPqsbLegacyTemplate("missing cosig OP_CHECKSIGVERIFY"));
    }

    // Scan remaining script for structural PQSB-Legacy signature:
    // exactly 4 OP_CODESEPARATORs, 4 OP_SIZE <D_i> OP_EQUALVERIFYs, 3 OP_CHECKMULTISIGVERIFYs,
    // ending with OP_CHECKSIG, using ONLY the PQSB-Legacy opcode allowlist.
    let mut seps = Vec::new();
    let mut d_lens = Vec::new();
    let mut multisigs = Vec::new();
    let mut prev_op = op_csig;
    let mut prev_small: Option<usize> = None;
    let mut prev2_op = 0u8;
    let mut prev_num_val: Option<i64> = None;
    let mut last_op = op_csig;

    while pc < script.len() {
        let (op, _, pushed) = next_opcode(script, &mut pc)?;
        last_op = op;
        if let Some(pv) = push_item_value(op, pushed) {
            if pv.len() > MAX_SCRIPT_PUSH_BYTES {
                return Err(PqsbLegacyError::PushTooLarge { len: pv.len() });
            }
            prev_num_val = decode_script_num(&pv).ok();
            prev_small = if (OP_1..=OP_16).contains(&op) {
                Some(usize::from(op - 0x50))
            } else {
                None
            };
        } else {
            if !matches!(
                op,
                OP_2DUP
                    | OP_DEPTH
                    | OP_DUP
                    | OP_OVER
                    | OP_PICK
                    | OP_ROLL
                    | OP_SIZE
                    | OP_EQUALVERIFY
                    | OP_MIN
                    | OP_RIPEMD160
                    | OP_SHA1
                    | OP_SHA256
                    | OP_HASH160
                    | OP_CODESEPARATOR
                    | OP_CHECKSIG
                    | OP_CHECKSIGVERIFY
                    | OP_CHECKMULTISIGVERIFY
            ) {
                return Err(PqsbLegacyError::NotPqsbLegacyTemplate(
                    "opcode outside bare PQSB-Legacy allowlist",
                ));
            }
            if op == OP_CODESEPARATOR {
                seps.push(pc);
            }
            if op == OP_EQUALVERIFY && prev2_op == OP_SIZE {
                if let Some(d) = prev_num_val {
                    if (30..=59).contains(&d) {
                        d_lens.push(d as usize);
                    }
                }
            }
            if op == OP_CHECKMULTISIGVERIFY {
                let k = prev_small.ok_or(PqsbLegacyError::NotPqsbLegacyTemplate(
                    "multisig missing small-int key count",
                ))?;
                multisigs.push(k);
            }
            prev_small = None;
            prev_num_val = None;
        }
        prev2_op = prev_op;
        prev_op = op;
    }

    if seps.len() != 4 || d_lens.len() != 4 || multisigs.len() != 3 || last_op != OP_CHECKSIG {
        return Err(PqsbLegacyError::NotPqsbLegacyTemplate(
            "expected 4 OP_CODESEPARATORs, 4 OP_SIZE checks, 3 OP_CHECKMULTISIGVERIFYs, trailing OP_CHECKSIG",
        ));
    }

    Ok(PqsbLegacyScriptSummary {
        script_bytes: script.len(),
        counted_ops,
        expected_witness_items: expected_items as usize,
        cosig_pubkey,
        d_lens: [d_lens[0], d_lens[1], d_lens[2], d_lens[3]],
        separator_offsets: [seps[0], seps[1], seps[2], seps[3]],
        multisig_key_counts: [multisigs[0], multisigs[1], multisigs[2]],
    })
}

// ---------------------------------------------------------------------------
// Minimal Raw Bitcoin Transaction Parser & Legacy Sighash
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxIn {
    pub prev_txid_raw: [u8; 32],
    pub prev_vout: u32,
    pub script_sig: Vec<u8>,
    pub sequence: u32,
    pub witness: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxOut {
    pub value_sats: u64,
    pub script_pubkey: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawTx {
    pub version: i32,
    pub inputs: Vec<TxIn>,
    pub outputs: Vec<TxOut>,
    pub locktime: u32,
}

impl RawTx {
    pub fn parse(raw: &[u8]) -> Result<Self, PqsbLegacyError> {
        let mut pos = 0usize;
        let ver_b = raw
            .get(pos..pos + 4)
            .ok_or(PqsbLegacyError::TransactionParse("version"))?;
        pos += 4;
        let version = i32::from_le_bytes([ver_b[0], ver_b[1], ver_b[2], ver_b[3]]);

        let has_witness = raw.get(pos) == Some(&0x00) && raw.get(pos + 1) == Some(&0x01);
        if has_witness {
            pos += 2;
        }

        let in_count = read_compact_size(raw, &mut pos)?;
        if in_count == 0 || in_count > 10_000 {
            return Err(PqsbLegacyError::TransactionParse("invalid input count"));
        }
        let mut inputs = Vec::with_capacity(in_count);
        for _ in 0..in_count {
            let txid_s = raw
                .get(pos..pos + 32)
                .ok_or(PqsbLegacyError::TransactionParse("prevout txid"))?;
            pos += 32;
            let mut prev_txid_raw = [0u8; 32];
            prev_txid_raw.copy_from_slice(txid_s);
            let vout_b = raw
                .get(pos..pos + 4)
                .ok_or(PqsbLegacyError::TransactionParse("prevout vout"))?;
            pos += 4;
            let prev_vout = u32::from_le_bytes([vout_b[0], vout_b[1], vout_b[2], vout_b[3]]);
            let s_len = read_compact_size(raw, &mut pos)?;
            let script_sig = raw
                .get(pos..pos + s_len)
                .ok_or(PqsbLegacyError::TransactionParse("scriptSig"))?
                .to_vec();
            pos += s_len;
            let seq_b = raw
                .get(pos..pos + 4)
                .ok_or(PqsbLegacyError::TransactionParse("sequence"))?;
            pos += 4;
            let sequence = u32::from_le_bytes([seq_b[0], seq_b[1], seq_b[2], seq_b[3]]);
            inputs.push(TxIn {
                prev_txid_raw,
                prev_vout,
                script_sig,
                sequence,
                witness: Vec::new(),
            });
        }

        let out_count = read_compact_size(raw, &mut pos)?;
        if out_count == 0 || out_count > 10_000 {
            return Err(PqsbLegacyError::TransactionParse("invalid output count"));
        }
        let mut outputs = Vec::with_capacity(out_count);
        for _ in 0..out_count {
            let val_b = raw
                .get(pos..pos + 8)
                .ok_or(PqsbLegacyError::TransactionParse("output value"))?;
            pos += 8;
            let value_sats = u64::from_le_bytes(val_b.try_into().expect("8 bytes"));
            let spk_len = read_compact_size(raw, &mut pos)?;
            let script_pubkey = raw
                .get(pos..pos + spk_len)
                .ok_or(PqsbLegacyError::TransactionParse("scriptPubKey"))?
                .to_vec();
            pos += spk_len;
            outputs.push(TxOut {
                value_sats,
                script_pubkey,
            });
        }

        if has_witness {
            let mut any_nonempty = false;
            for inp in &mut inputs {
                let n_wit = read_compact_size(raw, &mut pos)?;
                if n_wit > 0 {
                    any_nonempty = true;
                }
                for _ in 0..n_wit {
                    let ilen = read_compact_size(raw, &mut pos)?;
                    let item = raw
                        .get(pos..pos + ilen)
                        .ok_or(PqsbLegacyError::TransactionParse("witness item"))?
                        .to_vec();
                    pos += ilen;
                    inp.witness.push(item);
                }
            }
            if !any_nonempty {
                return Err(PqsbLegacyError::TransactionParse("empty segwit marker"));
            }
        }

        let lt_b = raw
            .get(pos..pos + 4)
            .ok_or(PqsbLegacyError::TransactionParse("locktime"))?;
        pos += 4;
        if pos != raw.len() {
            return Err(PqsbLegacyError::TransactionParse("trailing bytes"));
        }
        let locktime = u32::from_le_bytes([lt_b[0], lt_b[1], lt_b[2], lt_b[3]]);
        Ok(Self {
            version,
            inputs,
            outputs,
            locktime,
        })
    }

    pub fn serialize(&self, include_witness: bool) -> Vec<u8> {
        let use_wit = include_witness && self.inputs.iter().any(|i| !i.witness.is_empty());
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(&self.version.to_le_bytes());
        if use_wit {
            out.push(0x00);
            out.push(0x01);
        }
        write_compact_size(&mut out, self.inputs.len());
        for inp in &self.inputs {
            out.extend_from_slice(&inp.prev_txid_raw);
            out.extend_from_slice(&inp.prev_vout.to_le_bytes());
            write_compact_size(&mut out, inp.script_sig.len());
            out.extend_from_slice(&inp.script_sig);
            out.extend_from_slice(&inp.sequence.to_le_bytes());
        }
        write_compact_size(&mut out, self.outputs.len());
        for o in &self.outputs {
            out.extend_from_slice(&o.value_sats.to_le_bytes());
            write_compact_size(&mut out, o.script_pubkey.len());
            out.extend_from_slice(&o.script_pubkey);
        }
        if use_wit {
            for inp in &self.inputs {
                write_compact_size(&mut out, inp.witness.len());
                for item in &inp.witness {
                    write_compact_size(&mut out, item.len());
                    out.extend_from_slice(item);
                }
            }
        }
        out.extend_from_slice(&self.locktime.to_le_bytes());
        out
    }

    pub fn txid_raw(&self) -> [u8; 32] {
        double_sha256(&self.serialize(false))
    }

    pub fn txid_display_hex(&self) -> String {
        let mut h = self.txid_raw();
        h.reverse();
        hex_encode(&h)
    }

    pub fn outputs_serialized(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_compact_size(&mut out, self.outputs.len());
        for o in &self.outputs {
            out.extend_from_slice(&o.value_sats.to_le_bytes());
            write_compact_size(&mut out, o.script_pubkey.len());
            out.extend_from_slice(&o.script_pubkey);
        }
        out
    }

    /// Legacy SIGHASH_ALL preimage (`script_code` already has `OP_CODESEPARATOR`
    /// stripped and `FindAndDelete` applied).
    pub fn legacy_sighash_all_digest(&self, vin: usize, script_code: &[u8]) -> [u8; 32] {
        let mut pre = Vec::with_capacity(128 + script_code.len());
        pre.extend_from_slice(&self.version.to_le_bytes());
        write_compact_size(&mut pre, self.inputs.len());
        for (i, inp) in self.inputs.iter().enumerate() {
            pre.extend_from_slice(&inp.prev_txid_raw);
            pre.extend_from_slice(&inp.prev_vout.to_le_bytes());
            if i == vin {
                write_compact_size(&mut pre, script_code.len());
                pre.extend_from_slice(script_code);
            } else {
                pre.push(0x00);
            }
            pre.extend_from_slice(&inp.sequence.to_le_bytes());
        }
        write_compact_size(&mut pre, self.outputs.len());
        for o in &self.outputs {
            pre.extend_from_slice(&o.value_sats.to_le_bytes());
            write_compact_size(&mut pre, o.script_pubkey.len());
            pre.extend_from_slice(&o.script_pubkey);
        }
        pre.extend_from_slice(&self.locktime.to_le_bytes());
        pre.extend_from_slice(&1u32.to_le_bytes()); // SIGHASH_ALL
        double_sha256(&pre)
    }
}

// ---------------------------------------------------------------------------
// Full Consensus-Faithful Bare PQSB-Legacy Script Verifier
// ---------------------------------------------------------------------------

/// Result of verifying a bare PQSB-Legacy input against a raw spending tx.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedPqsbLegacySpend {
    pub vault_id: PqsbVaultId,
    pub vault_address: String,
    pub cosig_pubkey: [u8; 33],
    pub cosig_digest: [u8; 32],
    pub summary: PqsbLegacyScriptSummary,
    pub peak_stack: usize,
    pub ecdsa_checks: usize,
    pub tx_sequence: u32,
    pub tx_locktime: u32,
    pub sequence_bip68_disabled: bool,
}

/// Parses a push-only `scriptSig` into its stack elements (bottom first).
pub fn parse_push_only_script_sig(script_sig: &[u8]) -> Result<Vec<Vec<u8>>, PqsbLegacyError> {
    let mut pc = 0usize;
    let mut items = Vec::new();
    while pc < script_sig.len() {
        let (op, _, pushed) = next_opcode(script_sig, &mut pc)?;
        let val = push_item_value(op, pushed).ok_or(PqsbLegacyError::NonPushScriptSig)?;
        if val.len() > MAX_SCRIPT_PUSH_BYTES {
            return Err(PqsbLegacyError::PushTooLarge { len: val.len() });
        }
        items.push(val);
        if items.len() > MAX_SCRIPT_STACK_ITEMS {
            return Err(PqsbLegacyError::StackOverflow { items: items.len() });
        }
    }
    Ok(items)
}

fn stack_bool(item: &[u8]) -> bool {
    for (i, &b) in item.iter().enumerate() {
        if b != 0 {
            if i == item.len() - 1 && b == 0x80 {
                return false;
            }
            return true;
        }
    }
    false
}

/// Executes full bare PQSB-Legacy consensus verification on `tx.inputs[vin]`
/// against `bare_script_pubkey`, strictly requiring:
/// - canonical bare PQSB-Legacy structure (`<= 10,000 B`, `<= 201` ops)
/// - push-only `scriptSig` and empty SegWit witness
/// - strict BIP-66 DER signatures, `NULLDUMMY`, `OP_CODESEPARATOR`, exact `FindAndDelete`
/// - `SIGHASH_ALL (0x01)` on every checked signature (binds all TradeLayer `OP_RETURN` & P2A outputs)
/// - full secp256k1 ECDSA verification of all 29 checks (co-sig + 4 distance components + 12 dummies).
pub fn verify_pqsb_legacy_input(
    network: PqsbNetwork,
    raw_spending_tx: &[u8],
    vin: usize,
    bare_script_pubkey: &[u8],
) -> Result<VerifiedPqsbLegacySpend, PqsbLegacyError> {
    let summary = inspect_pqsb_legacy_script(bare_script_pubkey)?;
    let tx = RawTx::parse(raw_spending_tx)?;
    let inp = tx
        .inputs
        .get(vin)
        .ok_or(PqsbLegacyError::TransactionParse("vin out of range"))?;
    if !inp.witness.is_empty() {
        return Err(PqsbLegacyError::UnexpectedWitness);
    }

    let mut stack = parse_push_only_script_sig(&inp.script_sig)?;
    let mut peak_stack = stack.len();
    let mut ops = 0usize;
    let mut pc = 0usize;
    let mut codesep_pos = 0usize;
    let mut ecdsa_checks = 0usize;
    let mut cosig_digest = [0u8; 32];

    let mut check_sig = |sig: &[u8],
                         pubk: &[u8],
                         script_code_raw: &[u8],
                         at_pc: usize,
                         checks: &mut usize|
     -> Result<bool, PqsbLegacyError> {
        if sig.is_empty() {
            return Ok(false);
        }
        let (compact, hashtype) =
            parse_der_compact(sig).ok_or(PqsbLegacyError::MalformedDerSignature { pc: at_pc })?;
        if hashtype != SIGHASH_ALL {
            return Err(PqsbLegacyError::NonAllSighash {
                hashtype,
                pc: at_pc,
            });
        }
        let clean = strip_code_separators(script_code_raw)?;
        let digest = tx.legacy_sighash_all_digest(vin, &clean);
        if *checks == 0 {
            cosig_digest = digest;
        }
        *checks += 1;
        match verify_ecdsa_digest(&digest, pubk, &compact) {
            Ok(valid) => Ok(valid),
            Err(SecpError::InvalidPublicKey) | Err(SecpError::InvalidSignature) => Ok(false),
            Err(e) => Err(PqsbLegacyError::Crypto(e)),
        }
    };

    while pc < bare_script_pubkey.len() {
        let here = pc;
        let (op, _, pushed) = next_opcode(bare_script_pubkey, &mut pc)?;
        if op > OP_16 {
            ops += 1;
            if ops > MAX_LEGACY_SCRIPT_OPS {
                return Err(PqsbLegacyError::TooManyOps { ops });
            }
        }
        if let Some(val) = push_item_value(op, pushed) {
            if val.len() > MAX_SCRIPT_PUSH_BYTES {
                return Err(PqsbLegacyError::PushTooLarge { len: val.len() });
            }
            stack.push(val);
        } else {
            match op {
                OP_DEPTH => {
                    stack.push(encode_script_num(stack.len() as i64));
                }
                OP_DUP => {
                    let top = stack.last().ok_or(PqsbLegacyError::StackUnderflow)?.clone();
                    stack.push(top);
                }
                OP_2DUP => {
                    let len = stack.len();
                    if len < 2 {
                        return Err(PqsbLegacyError::StackUnderflow);
                    }
                    let a = stack[len - 2].clone();
                    let b = stack[len - 1].clone();
                    stack.push(a);
                    stack.push(b);
                }
                OP_OVER => {
                    let len = stack.len();
                    if len < 2 {
                        return Err(PqsbLegacyError::StackUnderflow);
                    }
                    let item = stack[len - 2].clone();
                    stack.push(item);
                }
                OP_PICK | OP_ROLL => {
                    let idx_bytes = stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?;
                    let n = decode_script_num(&idx_bytes)?;
                    if n < 0 || (n as usize) >= stack.len() {
                        return Err(PqsbLegacyError::StackUnderflow);
                    }
                    let pos = stack.len() - 1 - (n as usize);
                    let item = if op == OP_PICK {
                        stack[pos].clone()
                    } else {
                        stack.remove(pos)
                    };
                    stack.push(item);
                }
                OP_SIZE => {
                    let len = stack.last().ok_or(PqsbLegacyError::StackUnderflow)?.len();
                    stack.push(encode_script_num(len as i64));
                }
                OP_EQUALVERIFY => {
                    let b = stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?;
                    let a = stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?;
                    if a != b {
                        return Err(PqsbLegacyError::EqualVerifyFailed { pc: here });
                    }
                }
                OP_MIN => {
                    let b = decode_script_num(&stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?)?;
                    let a = decode_script_num(&stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?)?;
                    stack.push(encode_script_num(a.min(b)));
                }
                OP_SHA1 => {
                    let v = stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?;
                    stack.push(sha1(&v).to_vec());
                }
                OP_SHA256 => {
                    let v = stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?;
                    stack.push(sha256(&v).to_vec());
                }
                OP_RIPEMD160 => {
                    let v = stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?;
                    stack.push(ripemd160(&v).to_vec());
                }
                OP_HASH160 => {
                    let v = stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?;
                    stack.push(hash160(&v).to_vec());
                }
                OP_CODESEPARATOR => {
                    codesep_pos = pc;
                }
                OP_CHECKSIG | OP_CHECKSIGVERIFY => {
                    let pubk = stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?;
                    let sig = stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?;
                    let sub = if sig.is_empty() {
                        bare_script_pubkey[codesep_pos..].to_vec()
                    } else {
                        find_and_delete(&bare_script_pubkey[codesep_pos..], &sig)?
                    };
                    let ok = check_sig(&sig, &pubk, &sub, here, &mut ecdsa_checks)?;
                    if op == OP_CHECKSIGVERIFY {
                        if !ok {
                            return Err(PqsbLegacyError::CheckSigFailed { pc: here });
                        }
                    } else {
                        stack.push(if ok { vec![1] } else { Vec::new() });
                    }
                }
                OP_CHECKMULTISIGVERIFY => {
                    let nk = decode_script_num(&stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?)?;
                    if !(0..=20).contains(&nk) {
                        return Err(PqsbLegacyError::CheckMultiSigFailed { pc: here });
                    }
                    let nk = nk as usize;
                    ops += nk;
                    if ops > MAX_LEGACY_SCRIPT_OPS {
                        return Err(PqsbLegacyError::TooManyOps { ops });
                    }
                    let mut keys = Vec::with_capacity(nk);
                    for _ in 0..nk {
                        keys.push(stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?);
                    }
                    let ns = decode_script_num(&stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?)?;
                    if ns < 0 || (ns as usize) > nk {
                        return Err(PqsbLegacyError::CheckMultiSigFailed { pc: here });
                    }
                    let ns = ns as usize;
                    let mut sigs = Vec::with_capacity(ns);
                    for _ in 0..ns {
                        sigs.push(stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?);
                    }
                    let dummy = stack.pop().ok_or(PqsbLegacyError::StackUnderflow)?;
                    if !dummy.is_empty() {
                        return Err(PqsbLegacyError::InvalidNullDummy { pc: here });
                    }
                    let mut sub = bare_script_pubkey[codesep_pos..].to_vec();
                    for sig in &sigs {
                        if !sig.is_empty() {
                            sub = find_and_delete(&sub, sig)?;
                        }
                    }
                    let mut si = 0usize;
                    let mut ki = 0usize;
                    let mut ok = true;
                    while ok && si < sigs.len() {
                        if check_sig(&sigs[si], &keys[ki], &sub, here, &mut ecdsa_checks)? {
                            si += 1;
                        }
                        ki += 1;
                        if sigs.len() - si > keys.len() - ki {
                            ok = false;
                        }
                    }
                    if !ok {
                        return Err(PqsbLegacyError::CheckMultiSigFailed { pc: here });
                    }
                }
                other => {
                    return Err(PqsbLegacyError::UnsupportedOpcode {
                        opcode: other,
                        pc: here,
                    });
                }
            }
        }
        if stack.len() > peak_stack {
            peak_stack = stack.len();
        }
        if stack.len() > MAX_SCRIPT_STACK_ITEMS {
            return Err(PqsbLegacyError::StackOverflow { items: stack.len() });
        }
    }

    let top = stack.last().ok_or(PqsbLegacyError::FinalStackFalse)?;
    if !stack_bool(top) {
        return Err(PqsbLegacyError::FinalStackFalse);
    }

    let vault_id = PqsbVaultId::from_checked_script(network, bare_script_pubkey);
    let vault_address = vault_id.to_address();
    Ok(VerifiedPqsbLegacySpend {
        vault_id,
        vault_address,
        cosig_pubkey: summary.cosig_pubkey,
        cosig_digest,
        summary,
        peak_stack,
        ecdsa_checks,
        tx_sequence: inp.sequence,
        tx_locktime: tx.locktime,
        sequence_bip68_disabled: (inp.sequence & SEQ_BIP68_DISABLE) != 0,
    })
}

// ---------------------------------------------------------------------------
// Secret Key Material & Bare Script Builder (HD-derived, Zeroized on Drop)
// ---------------------------------------------------------------------------

/// Secret material for one single-use PQSB-Legacy vault.
/// Redacts `Debug` and zeroizes all scalar/preimage/key buffers on `Drop`.
#[derive(Clone)]
pub struct PqsbLegacySecrets {
    pub params: PqsbLegacyParams,
    /// Four scalar vectors (`s[i][j]` as 32-byte big-endian scalars).
    pub scalars: [Vec<[u8; 32]>; 4],
    /// Shared auxiliary list of `K` 32-byte preimages `x_e`.
    pub aux_secrets: Vec<[u8; 32]>,
    /// Classical ECDSA co-signing private key.
    pub cosig_privkey: [u8; 32],
}

impl fmt::Debug for PqsbLegacySecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PqsbLegacySecrets")
            .field("params", &self.params.name)
            .field("aux_k", &self.aux_secrets.len())
            .field("secrets", &"<redacted>")
            .finish()
    }
}

impl Drop for PqsbLegacySecrets {
    fn drop(&mut self) {
        for vec in &mut self.scalars {
            for s in vec.iter_mut() {
                zeroize_bytes(s);
            }
        }
        for x in &mut self.aux_secrets {
            zeroize_bytes(x);
        }
        zeroize_bytes(&mut self.cosig_privkey);
    }
}

/// Complete built PQSB-Legacy vault locking script plus precomputed commitments
/// and stack-model layout constants.
#[derive(Clone)]
pub struct PqsbLegacyLock {
    pub secrets: PqsbLegacySecrets,
    pub sigmas: [Vec<Vec<u8>>; 4],
    pub scalar_coms: [Vec<[u8; 20]>; 4],
    pub aux_coms: Vec<[u8; 20]>,
    pub dummy_sigs: Vec<[u8; 9]>,
    pub cosig_pubkey: [u8; 33],
    pub script_pubkey: Vec<u8>,
    /// `(sep_start, sep_end)` byte offsets for components 0..3.
    pub sep_pairs: [(usize, usize); 4],
}

impl fmt::Debug for PqsbLegacyLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PqsbLegacyLock")
            .field("params", &self.secrets.params.name)
            .field("script_bytes", &self.script_pubkey.len())
            .field("cosig_pubkey", &hex_encode(&self.cosig_pubkey))
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StackLabel {
    Mi(usize),
    S(usize),
    T(usize),
    A(usize),
    B(usize),
    Pub(usize, usize),
    Open(usize, usize),
    Idx(usize, usize),
    Cosig,
    Tmp,
    ScalarCom(usize, usize),
    Floor,
    DummyJ(usize),
    AuxC(usize),
    DummyZero(usize),
    ScCopy(usize),
    JSel(usize, usize),
    TcCopy(usize),
    MultisigM(usize),
    AcCopy(usize),
    BcCopy(usize),
    MultisigN(usize),
}

struct StackModel {
    items: Vec<StackLabel>,
}

impl StackModel {
    fn new(init: Vec<StackLabel>) -> Self {
        Self { items: init }
    }
    fn depth(&self, target: &StackLabel) -> usize {
        let idx = self
            .items
            .iter()
            .position(|x| x == target)
            .expect("label present on stack");
        self.items.len() - 1 - idx
    }
    fn push(&mut self, item: StackLabel) {
        self.items.push(item);
    }
    fn roll(&mut self, target: &StackLabel) -> usize {
        let d = self.depth(target);
        let idx = self.items.len() - 1 - d;
        let item = self.items.remove(idx);
        self.items.push(item);
        d
    }
    fn pick(&mut self, target: &StackLabel, copy: StackLabel) -> usize {
        let d = self.depth(target);
        self.items.push(copy);
        d
    }
    fn pop(&mut self, n: usize) {
        let new_len = self.items.len() - n;
        self.items.truncate(new_len);
    }
}

/// A solved PQSB-Legacy spend assignment returned by the CPU or CUDA solver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PqsbLegacySolution {
    pub sequence: u32,
    pub locktime: u32,
    /// Selected scalar index `j_i` in `0..N_i` for components `0..=3`.
    pub scalar_picks: [usize; 4],
    /// Selected 1-based auxiliary list entries `X_1, X_2, X_3` (pairwise disjoint).
    pub aux_subsets: [Vec<usize>; 3],
}

fn be_add_u128(a: &[u8; 32], b: u128) -> [u8; 32] {
    let mut out = *a;
    let mut carry = b;
    for byte in out.iter_mut().rev() {
        let sum = u128::from(*byte) + (carry & 0xff);
        *byte = (sum & 0xff) as u8;
        carry = (carry >> 8) + (sum >> 8);
        if carry == 0 {
            break;
        }
    }
    out
}

fn be_add(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let mut carry = 0u16;
    for i in (0..32).rev() {
        let sum = u16::from(a[i]) + u16::from(b[i]) + carry;
        out[i] = (sum & 0xff) as u8;
        carry = sum >> 8;
    }
    out
}

fn be_sub(a: &[u8; 32], b: &[u8; 32]) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    let mut borrow = 0i16;
    for i in (0..32).rev() {
        let diff = i16::from(a[i]) - i16::from(b[i]) - borrow;
        if diff < 0 {
            out[i] = (diff + 256) as u8;
            borrow = 1;
        } else {
            out[i] = diff as u8;
            borrow = 0;
        }
    }
    if borrow != 0 {
        None
    } else {
        Some(out)
    }
}

fn be_div_u64(a: &[u8; 32], d: u64) -> [u8; 32] {
    let mut q = [0u8; 32];
    let mut rem = 0u128;
    let div = u128::from(d);
    for (i, &byte) in a.iter().enumerate() {
        let cur = (rem << 8) | u128::from(byte);
        q[i] = (cur / div) as u8;
        rem = cur % div;
    }
    q
}

fn be_mul_u64(a: &[u8; 32], m: u64) -> [u8; 32] {
    let mut out = [0u8; 32];
    let mut carry = 0u128;
    let mul = u128::from(m);
    for i in (0..32).rev() {
        let prod = u128::from(a[i]) * mul + carry;
        out[i] = (prod & 0xff) as u8;
        carry = prod >> 8;
    }
    out
}

fn be_mod_below(rand_bytes: &[u8; 32], bound: &[u8; 32]) -> [u8; 32] {
    // Reject-free deterministic masking + conditional subtract for uniform cell offset
    // (cells have width ~ 2^249; clearing top bits above bound's MSB ensures < bound in 1 step).
    let mut msb_byte = 0usize;
    while msb_byte < 32 && bound[msb_byte] == 0 {
        msb_byte += 1;
    }
    if msb_byte == 32 {
        return [0u8; 32];
    }
    let mut v = *rand_bytes;
    for b in &mut v[..msb_byte] {
        *b = 0;
    }
    let top_mask = bound[msb_byte].next_power_of_two().saturating_sub(1);
    v[msb_byte] &= top_mask;
    while v >= *bound {
        v = be_sub(&v, bound).unwrap_or([0u8; 32]);
    }
    v
}

type LayoutBuildResult = (Vec<u8>, [(usize, usize); 4], BTreeMap<(u8, usize, usize), usize>);

impl PqsbLegacyLock {
    /// Deterministically derives a fresh, cryptographically separated PQSB-Legacy vault
    /// from an HD master seed, vault index, and parameter profile via HKDF-SHA256.
    pub fn derive_from_hd_seed(
        hd_seed: &[u8],
        vault_index: u64,
        params: PqsbLegacyParams,
    ) -> Result<Self, PqsbLegacyError> {
        params.validate()?;
        let max_d = *params.d_lens.iter().max().expect("4 slots");
        let (_, l_be) = pqsb_length_bounds(max_d)
            .ok_or(PqsbLegacyError::InvalidParameters("D bounds"))?;
        let lo = be_add_u128(&l_be, 1);
        let hi = be_sub(&SECP256K1_HALF_N_BE, &l_be)
            .ok_or(PqsbLegacyError::InvalidParameters("half_n - L underflow"))?;
        let range = be_add_u128(&be_sub(&hi, &lo).expect("hi > lo"), 1);
        let two_l_plus_1 = be_add_u128(&be_add(&l_be, &l_be), 1);

        let mut salt = Vec::with_capacity(PQSB_HD_KEYGEN_DOMAIN.len() + 8 + params.name.len());
        salt.extend_from_slice(PQSB_HD_KEYGEN_DOMAIN);
        salt.extend_from_slice(&vault_index.to_le_bytes());
        salt.extend_from_slice(params.name.as_bytes());

        let mut seen_coms: BTreeSet<[u8; 20]> = BTreeSet::new();
        let mut scalars: [Vec<[u8; 32]>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];

        for (slot, slot_scalars) in scalars.iter_mut().enumerate() {
            let n = params.scalar_counts[slot];
            if params.small_scalar[slot] {
                let mut one = [0u8; 32];
                one[31] = 1;
                let sig = encode_der_signature(&PQSB_FIXED_R_BE, &one, SIGHASH_ALL);
                let h = sha1(&sig);
                if is_strict_der_signature(&h) {
                    return Err(PqsbLegacyError::StrictDerCommitmentCollision);
                }
                seen_coms.insert(h);
                slot_scalars.push(one);
                continue;
            }
            let width = be_div_u64(&range, n as u64);
            let inner = be_sub(&width, &two_l_plus_1)
                .ok_or(PqsbLegacyError::InvalidParameters("cells too narrow"))?;
            // Fisher-Yates shuffle of cells driven by HKDF
            let mut cells: Vec<usize> = (0..n).collect();
            let shuf_bytes = hkdf_sha256(&salt, hd_seed, format!("shuffle/{slot}").as_bytes(), n * 8)
                .map_err(|_| PqsbLegacyError::InvalidParameters("hkdf shuffle"))?;
            for i in (1..n).rev() {
                let r = u64::from_le_bytes(shuf_bytes[i * 8..(i + 1) * 8].try_into().expect("8B"));
                let j = (r as usize) % (i + 1);
                cells.swap(i, j);
            }
            for (idx, cell) in cells.into_iter().enumerate() {
                let cell_base = be_add(&lo, &be_mul_u64(&width, cell as u64));
                let mut attempt = 0u32;
                let chosen = loop {
                    let info = format!("scalar/{slot}/{idx}/{attempt}");
                    let raw = hkdf_sha256(&salt, hd_seed, info.as_bytes(), 32)
                        .map_err(|_| PqsbLegacyError::InvalidParameters("hkdf scalar"))?;
                    let mut raw_arr = [0u8; 32];
                    raw_arr.copy_from_slice(&raw);
                    let offset = be_mod_below(&raw_arr, &inner);
                    let s = be_add(&cell_base, &offset);
                    let h = sha1(&encode_der_signature(&PQSB_FIXED_R_BE, &s, SIGHASH_ALL));
                    if !is_strict_der_signature(&h) && seen_coms.insert(h) {
                        break s;
                    }
                    attempt = attempt.wrapping_add(1);
                };
                slot_scalars.push(chosen);
            }
        }

        let mut aux_secrets = Vec::with_capacity(params.aux_list_k);
        for e in 0..params.aux_list_k {
            let mut attempt = 0u32;
            let x = loop {
                let info = format!("aux/{e}/{attempt}");
                let raw = hkdf_sha256(&salt, hd_seed, info.as_bytes(), 32)
                    .map_err(|_| PqsbLegacyError::InvalidParameters("hkdf aux"))?;
                let mut x_arr = [0u8; 32];
                x_arr.copy_from_slice(&raw);
                let c = hash160(&sha256(&x_arr));
                if !is_strict_der_signature(&c) && seen_coms.insert(c) {
                    break x_arr;
                }
                attempt = attempt.wrapping_add(1);
            };
            aux_secrets.push(x);
        }

        let mut cosig_privkey = [0u8; 32];
        for attempt in 0u32.. {
            let info = format!("cosig/{attempt}");
            let raw = hkdf_sha256(&salt, hd_seed, info.as_bytes(), 32)
                .map_err(|_| PqsbLegacyError::InvalidParameters("hkdf cosig"))?;
            cosig_privkey.copy_from_slice(&raw);
            if cosig_privkey != [0u8; 32] && cosig_privkey < SECP256K1_N_BE {
                break;
            }
        }

        Self::from_secrets(PqsbLegacySecrets {
            params,
            scalars,
            aux_secrets,
            cosig_privkey,
        })
    }

    /// Constructs and validates the bare PQSB-Legacy scriptPubKey from secret material.
    pub fn from_secrets(secrets: PqsbLegacySecrets) -> Result<Self, PqsbLegacyError> {
        secrets.params.validate()?;
        if secrets.aux_secrets.len() != secrets.params.aux_list_k {
            return Err(PqsbLegacyError::InvalidParameters("aux_secrets length mismatch"));
        }
        for i in 0..4 {
            if secrets.scalars[i].len() != secrets.params.scalar_counts[i] {
                return Err(PqsbLegacyError::InvalidParameters("scalar count mismatch"));
            }
        }

        let mut sigmas: [Vec<Vec<u8>>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        let mut scalar_coms: [Vec<[u8; 20]>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        for i in 0..4 {
            for s in &secrets.scalars[i] {
                let g = encode_der_signature(&PQSB_FIXED_R_BE, s, SIGHASH_ALL);
                scalar_coms[i].push(sha1(&g));
                sigmas[i].push(g);
            }
        }
        let aux_coms: Vec<[u8; 20]> = secrets
            .aux_secrets
            .iter()
            .map(|x| hash160(&sha256(x)))
            .collect();
        let dummy_sigs = dummy_signatures(secrets.params.aux_list_k);
        let cosig_pubkey = scalar_mul_g_compressed(&secrets.cosig_privkey)?;

        let mut lock = Self {
            secrets,
            sigmas,
            scalar_coms,
            aux_coms,
            dummy_sigs,
            cosig_pubkey,
            script_pubkey: Vec::new(),
            sep_pairs: [(0, 0); 4],
        };
        lock.build_and_check()?;
        Ok(lock)
    }

    pub fn vault_id(&self, network: PqsbNetwork) -> PqsbVaultId {
        PqsbVaultId::from_checked_script(network, &self.script_pubkey)
    }

    pub fn params(&self) -> PqsbLegacyParams {
        self.secrets.params
    }

    pub fn counted_ops(&self) -> usize {
        count_legacy_ops(&self.script_pubkey).expect("validated script")
    }

    fn witness_labels(&self) -> Vec<StackLabel> {
        let mut out = Vec::new();
        let p = self.secrets.params;
        for i in [3usize, 2, 1] {
            let t = p.t_picks[i - 1];
            if !p.small_scalar[i] {
                out.push(StackLabel::Mi(i));
            }
            out.push(StackLabel::S(i));
            out.push(StackLabel::T(i));
            out.push(StackLabel::A(i));
            out.push(StackLabel::B(i));
            for k in 0..t {
                out.push(StackLabel::Pub(i, k));
            }
            for k in 0..t {
                out.push(StackLabel::Open(i, k));
            }
            for k in 0..t {
                out.push(StackLabel::Idx(i, k));
            }
        }
        if !p.small_scalar[0] {
            out.push(StackLabel::Mi(0));
        }
        out.push(StackLabel::S(0));
        out.push(StackLabel::B(0));
        out.push(StackLabel::T(0));
        out.push(StackLabel::A(0));
        out.push(StackLabel::Cosig);
        out
    }

    fn build_layout(
        &self,
        picks: &[usize; 4],
        subs: &[Vec<usize>; 3],
    ) -> Result<LayoutBuildResult, PqsbLegacyError> {
        let p = self.secrets.params;
        let labels = self.witness_labels();
        let mut st = StackModel::new(labels.clone());
        let mut s = Vec::with_capacity(10_000);
        let mut honest: BTreeMap<(u8, usize, usize), usize> = BTreeMap::new();

        // Preamble: OP_DEPTH <items> OP_EQUALVERIFY <P_co> OP_CHECKSIGVERIFY
        s.push(OP_DEPTH);
        s.extend_from_slice(&script_push_num(labels.len() as i64));
        s.push(OP_EQUALVERIFY);
        s.extend_from_slice(&script_push(&self.cosig_pubkey)?);
        s.push(OP_CHECKSIGVERIFY);
        st.pop(1);

        // Repetition 0: 4 checks and size of T_0
        let d_s0 = st.pick(&StackLabel::S(0), StackLabel::Tmp);
        s.extend_from_slice(&script_push_num(d_s0 as i64));
        s.push(OP_PICK);
        s.push(OP_OVER);
        st.push(StackLabel::Tmp);
        s.push(OP_CHECKSIGVERIFY);
        st.pop(2);

        s.push(OP_OVER);
        s.push(OP_SIZE);
        s.extend_from_slice(&script_push_num(p.d_lens[0] as i64));
        s.push(OP_EQUALVERIFY);
        st.push(StackLabel::Tmp);
        let d_b0 = st.pick(&StackLabel::B(0), StackLabel::Tmp);
        s.extend_from_slice(&script_push_num(d_b0 as i64));
        s.push(OP_PICK);
        s.push(OP_CHECKSIGVERIFY);
        st.pop(2);

        s.push(OP_CODESEPARATOR);
        let v0 = s.len();
        s.push(OP_CHECKSIGVERIFY);
        st.pop(2);
        s.push(OP_2DUP);
        s.push(OP_CHECKSIGVERIFY);

        // Repetition 0 scalar commitment(s) & selection
        if p.small_scalar[0] {
            let d_s = st.pick(&StackLabel::S(0), StackLabel::Tmp);
            s.extend_from_slice(&script_push_num(d_s as i64));
            s.push(OP_PICK);
            s.push(OP_SHA1);
            s.extend_from_slice(&script_push(&self.scalar_coms[0][0])?);
            s.push(OP_EQUALVERIFY);
            st.pop(1);
        } else {
            for j in (0..p.scalar_counts[0]).rev() {
                s.extend_from_slice(&script_push(&self.scalar_coms[0][j])?);
                st.push(StackLabel::ScalarCom(0, j));
            }
            self.emit_select_scalar(0, picks[0], &mut s, &mut st, &mut honest);
        }

        // Scalar commitments of reps 3, 2, 1 (for secret-vector slots), floor, and auxiliary list
        for i in [3usize, 2, 1] {
            if !p.small_scalar[i] {
                for j in (0..p.scalar_counts[i]).rev() {
                    s.extend_from_slice(&script_push(&self.scalar_coms[i][j])?);
                    st.push(StackLabel::ScalarCom(i, j));
                }
            }
        }
        s.extend_from_slice(&script_push(&[FLOOR_BYTE])?);
        st.push(StackLabel::Floor);
        for e in (1..=p.aux_list_k).rev() {
            s.extend_from_slice(&script_push(&self.dummy_sigs[e - 1])?);
            st.push(StackLabel::DummyJ(e));
            s.extend_from_slice(&script_push(&self.aux_coms[e - 1])?);
            st.push(StackLabel::AuxC(e));
        }

        // Repetitions 1, 2, 3
        for i in 1..=3usize {
            let t = p.t_picks[i - 1];
            if p.small_scalar[i] {
                let d_s = st.pick(&StackLabel::S(i), StackLabel::Tmp);
                s.extend_from_slice(&script_push_num(d_s as i64));
                s.push(OP_PICK);
                s.push(OP_SHA1);
                s.extend_from_slice(&script_push(&self.scalar_coms[i][0])?);
                s.push(OP_EQUALVERIFY);
                st.pop(1);
            } else {
                self.emit_select_scalar(i, picks[i], &mut s, &mut st, &mut honest);
            }

            s.push(OP_0);
            st.push(StackLabel::DummyZero(i));
            let d_sc = st.pick(&StackLabel::S(i), StackLabel::ScCopy(i));
            s.extend_from_slice(&script_push_num(d_sc as i64));
            s.push(OP_PICK);

            for k in 0..t {
                let e = subs[i - 1][k];
                let d_idx = st.roll(&StackLabel::Idx(i, k));
                s.extend_from_slice(&script_push_num(d_idx as i64));
                s.push(OP_ROLL);
                let honest_idx = st.depth(&StackLabel::AuxC(e));
                honest.insert((1, i, k), honest_idx);
                s.push(OP_DUP);
                s.push(OP_PICK);
                st.push(StackLabel::Tmp);
                let d_open = st.roll(&StackLabel::Open(i, k));
                s.extend_from_slice(&script_push_num(d_open as i64));
                s.push(OP_ROLL);
                match i {
                    1 => {
                        s.push(OP_SHA256);
                        s.push(OP_HASH160);
                    }
                    2 => s.push(OP_HASH160),
                    3 => s.push(OP_RIPEMD160),
                    _ => unreachable!(),
                }
                s.push(OP_EQUALVERIFY);
                st.pop(2);
                s.push(OP_ROLL);
                st.pop(1);
                debug_assert_eq!(st.depth(&StackLabel::DummyJ(e)), honest_idx);
                st.roll(&StackLabel::DummyJ(e));
                *st.items.last_mut().expect("nonempty") = StackLabel::JSel(i, e);
            }

            let d_t = st.pick(&StackLabel::T(i), StackLabel::TcCopy(i));
            s.extend_from_slice(&script_push_num(d_t as i64));
            s.push(OP_PICK);
            s.push(OP_SIZE);
            s.extend_from_slice(&script_push_num(p.d_lens[i] as i64));
            s.push(OP_EQUALVERIFY);

            s.extend_from_slice(&script_push_num((t + 2) as i64));
            st.push(StackLabel::MultisigM(i));
            let d_a = st.pick(&StackLabel::A(i), StackLabel::AcCopy(i));
            s.extend_from_slice(&script_push_num(d_a as i64));
            s.push(OP_PICK);
            for k in 0..t {
                let d_pub = st.roll(&StackLabel::Pub(i, k));
                s.extend_from_slice(&script_push_num(d_pub as i64));
                s.push(OP_ROLL);
            }
            let d_b = st.pick(&StackLabel::B(i), StackLabel::BcCopy(i));
            s.extend_from_slice(&script_push_num(d_b as i64));
            s.push(OP_PICK);
            s.extend_from_slice(&script_push_num((t + 2) as i64));
            s.push(OP_CHECKMULTISIGVERIFY);
            st.push(StackLabel::MultisigN(i));
            let pop_count = 2 * (t + 2) + 3;
            st.pop(pop_count);
        }

        // Deferred crossed-check blocks behind their own separators Y_1, Y_2, Y_3
        let mut seps = [(0usize, v0); 4];
        for (i, sep) in seps.iter_mut().enumerate().skip(1) {
            s.push(OP_CODESEPARATOR);
            let b = s.len();
            for target in [
                StackLabel::T(i),
                StackLabel::A(i),
                StackLabel::S(i),
                StackLabel::B(i),
            ] {
                let d = st.roll(&target);
                s.extend_from_slice(&script_push_num(d as i64));
                s.push(OP_ROLL);
            }
            s.push(OP_CHECKSIGVERIFY);
            s.push(if i == 3 { OP_CHECKSIG } else { OP_CHECKSIGVERIFY });
            st.pop(4);
            *sep = (v0, b);
        }

        Ok((s, seps, honest))
    }

    fn emit_select_scalar(
        &self,
        slot: usize,
        pick_j: usize,
        s: &mut Vec<u8>,
        st: &mut StackModel,
        honest: &mut BTreeMap<(u8, usize, usize), usize>,
    ) {
        let d_mi = st.roll(&StackLabel::Mi(slot));
        s.extend_from_slice(&script_push_num(d_mi as i64));
        s.push(OP_ROLL);
        let below = &st.items[..st.items.len() - 1];
        let first = below
            .iter()
            .position(|x| matches!(x, StackLabel::ScalarCom(sl, _) if *sl == slot))
            .expect("scalar commitments on stack");
        let clamp = below.len() - 1 - first;
        s.extend_from_slice(&script_push_num(clamp as i64));
        s.push(OP_MIN);
        st.pop(1);
        let honest_mi = st.depth(&StackLabel::ScalarCom(slot, pick_j));
        honest.insert((0, slot, 0), honest_mi);
        s.push(OP_ROLL);
        st.roll(&StackLabel::ScalarCom(slot, pick_j));
        let d_s = st.pick(&StackLabel::S(slot), StackLabel::Tmp);
        s.extend_from_slice(&script_push_num(d_s as i64));
        s.push(OP_PICK);
        s.push(OP_SHA1);
        s.push(OP_EQUALVERIFY);
        st.pop(2);
    }

    fn build_and_check(&mut self) -> Result<(), PqsbLegacyError> {
        let p = self.secrets.params;
        // Validate scalar ranges & non-overlapping acceptance windows
        let max_d = *p.d_lens.iter().max().expect("4 slots");
        let (_, l_be) = pqsb_length_bounds(max_d)
            .ok_or(PqsbLegacyError::InvalidParameters("D bounds"))?;
        let two_l = be_add(&l_be, &l_be);
        let hi_limit = be_sub(&SECP256K1_HALF_N_BE, &l_be)
            .ok_or(PqsbLegacyError::ScalarOutOfRange)?;

        for i in 0..4 {
            if p.small_scalar[i] {
                continue;
            }
            let mut signed = Vec::with_capacity(self.secrets.scalars[i].len() * 2);
            for s in &self.secrets.scalars[i] {
                if *s <= l_be || *s > hi_limit {
                    return Err(PqsbLegacyError::ScalarOutOfRange);
                }
                signed.push(*s);
                signed.push(scalar_neg_mod_n(s));
            }
            signed.sort();
            for w in signed.windows(2) {
                let gap = scalar_sub_mod_n(&w[1], &w[0]);
                if gap <= two_l {
                    return Err(PqsbLegacyError::ScalarWindowOverlap);
                }
            }
            let wrap_gap = scalar_sub_mod_n(&signed[0], &signed[signed.len() - 1]);
            if wrap_gap <= two_l {
                return Err(PqsbLegacyError::ScalarWindowOverlap);
            }
        }

        // Validate distinctness and non-DER property of all commitments
        let mut seen: BTreeSet<[u8; 20]> = BTreeSet::new();
        for i in 0..4 {
            for &c in &self.scalar_coms[i] {
                if is_strict_der_signature(&c) {
                    return Err(PqsbLegacyError::StrictDerCommitmentCollision);
                }
                // Allow identical s=1 across multiple small_scalar slots ONLY when small_scalar is enabled;
                // for secret-vector slots all commitments must be globally distinct.
                if !p.small_scalar[i] && !seen.insert(c) {
                    return Err(PqsbLegacyError::DuplicateCommitment);
                }
            }
        }
        for &c in &self.aux_coms {
            if is_strict_der_signature(&c) {
                return Err(PqsbLegacyError::StrictDerCommitmentCollision);
            }
            if !seen.insert(c) {
                return Err(PqsbLegacyError::DuplicateCommitment);
            }
        }

        let [t1, t2, t3] = p.t_picks;
        let first_subs = [
            (1..=t1).collect(),
            (t1 + 1..=t1 + t2).collect(),
            (t1 + t2 + 1..=t1 + t2 + t3).collect(),
        ];
        let (script, seps, _) = self.build_layout(&[0, 0, 0, 0], &first_subs)?;
        // Verify script bytes are choice-independent across extreme selections
        let k = p.aux_list_k;
        let other_picks = [
            p.scalar_counts[0] - 1,
            p.scalar_counts[1] - 1,
            p.scalar_counts[2] - 1,
            p.scalar_counts[3] - 1,
        ];
        let other_subs = [
            (k - t1 + 1..=k).rev().collect(),
            (k - t1 - t2 + 1..=k - t1).rev().collect(),
            (k - t1 - t2 - t3 + 1..=k - t1 - t2).rev().collect(),
        ];
        let (other_script, _, _) = self.build_layout(&other_picks, &other_subs)?;
        if script != other_script {
            return Err(PqsbLegacyError::InvalidParameters(
                "script depth depended on witness choice",
            ));
        }
        if script.len() > MAX_LEGACY_SCRIPT_BYTES {
            return Err(PqsbLegacyError::ScriptTooLarge { len: script.len() });
        }
        let ops = count_legacy_ops(&script)?;
        if ops > MAX_LEGACY_SCRIPT_OPS {
            return Err(PqsbLegacyError::TooManyOps { ops });
        }
        self.script_pubkey = script;
        self.sep_pairs = seps;
        Ok(())
    }

    /// Computes the auxiliary opening for repetition `slot` (`1, 2, or 3`) and 1-based entry `e`.
    fn aux_opening(&self, slot: usize, e: usize) -> [u8; 32] {
        let x = self.secrets.aux_secrets[e - 1];
        match slot {
            1 => x,
            2 => sha256(&x),
            3 => sha256(&sha256(&x)),
            _ => unreachable!(),
        }
    }

    /// Assembles the complete push-only `scriptSig` for a solved spend transaction.
    /// Enforces BIP-68 bit 31 = 1 on `tx.inputs[vin].sequence`.
    pub fn build_script_sig(
        &self,
        tx: &RawTx,
        vin: usize,
        sol: &PqsbLegacySolution,
    ) -> Result<Vec<u8>, PqsbLegacyError> {
        let inp = tx
            .inputs
            .get(vin)
            .ok_or(PqsbLegacyError::TransactionParse("vin out of range"))?;
        if (inp.sequence & SEQ_BIP68_DISABLE) == 0 && tx.version >= 2 {
            return Err(PqsbLegacyError::SequenceRelativeLockRisk);
        }
        let p = self.secrets.params;
        // Ensure pairwise-disjoint auxiliary subsets
        let mut used_aux = BTreeSet::new();
        for i in 0..3 {
            if sol.aux_subsets[i].len() != p.t_picks[i] {
                return Err(PqsbLegacyError::SolutionInvalid("subset length mismatch"));
            }
            for &e in &sol.aux_subsets[i] {
                if e == 0 || e > p.aux_list_k || !used_aux.insert(e) {
                    return Err(PqsbLegacyError::SolutionInvalid(
                        "duplicate or out-of-range auxiliary entry",
                    ));
                }
            }
        }

        // Enforce anti-malleability guard: never pick the OP_MIN clamp boundary scalar
        // `j_i == N_i - 1` (when N_i > 1), because `min(mi, clamp) == clamp` for all
        // `mi >= clamp` would allow third-party TXID malleability breaking P2A CPFP outpoints.
        for slot in 0..4usize {
            if !p.small_scalar[slot]
                && p.scalar_counts[slot] > 1
                && sol.scalar_picks[slot] >= p.scalar_counts[slot] - 1
            {
                return Err(PqsbLegacyError::SolutionInvalid(
                    "scalar pick hits OP_MIN clamp boundary (TXID malleability guard)",
                ));
            }
        }

        let (_, _, honest) = self.build_layout(&sol.scalar_picks, &sol.aux_subsets)?;
        let sc = &self.script_pubkey;
        let digest_at = |at: usize, del_entries: &[usize]| -> Result<[u8; 32], PqsbLegacyError> {
            let mut sub = sc[at..].to_vec();
            for &e in del_entries {
                sub = find_and_delete(&sub, &self.dummy_sigs[e - 1])?;
            }
            let clean = strip_code_separators(&sub)?;
            Ok(tx.legacy_sighash_all_digest(vin, &clean))
        };

        let mut vals: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
        let labels = self.witness_labels();
        let set_val = |map: &mut BTreeMap<usize, Vec<u8>>, lbl: &StackLabel, val: Vec<u8>| {
            let pos = labels.iter().position(|x| x == lbl).expect("label exists");
            map.insert(pos, val);
        };

        for slot in 0..4usize {
            let (a_off, b_off) = self.sep_pairs[slot];
            let del: &[usize] = if slot == 0 {
                &[]
            } else {
                &sol.aux_subsets[slot - 1]
            };
            let z1 = digest_at(a_off, del)?;
            let z0 = digest_at(b_off, &[])?;
            let j = sol.scalar_picks[slot];
            let s = &self.secrets.scalars[slot][j];
            let sign = pqsb_distance_sign(&z0, &z1, s, p.d_lens[slot])
                .ok_or(PqsbLegacyError::SolutionInvalid("distance check failed"))?;
            let (sig_t, pub_a, pub_b) = pqsb_distance_items(&z0, &z1, s, sign)?
                .ok_or(PqsbLegacyError::ZeroKeyDegenerate)?;

            set_val(&mut vals, &StackLabel::T(slot), sig_t);
            set_val(&mut vals, &StackLabel::A(slot), pub_a.to_vec());
            set_val(&mut vals, &StackLabel::B(slot), pub_b.to_vec());
            set_val(&mut vals, &StackLabel::S(slot), self.sigmas[slot][j].clone());
            if !p.small_scalar[slot] {
                let mi = honest[&(0, slot, 0)];
                set_val(&mut vals, &StackLabel::Mi(slot), encode_script_num(mi as i64));
            }
            if slot > 0 {
                for (k, &ent) in sol.aux_subsets[slot - 1].iter().enumerate() {
                    let dummy = self.dummy_sigs[ent - 1];
                    let pk = pqsb_recover_dummy_pubkey(dummy[4], dummy[7], &z1)?;
                    set_val(&mut vals, &StackLabel::Pub(slot, k), pk.to_vec());
                    set_val(
                        &mut vals,
                        &StackLabel::Open(slot, k),
                        self.aux_opening(slot, ent).to_vec(),
                    );
                    let idx_val = honest[&(1, slot, k)];
                    set_val(
                        &mut vals,
                        &StackLabel::Idx(slot, k),
                        encode_script_num(idx_val as i64),
                    );
                }
            }
        }

        let z_cosig = digest_at(0, &[])?;
        let cosig = sign_ecdsa_rfc6979_low_s(&self.secrets.cosig_privkey, &z_cosig)?;
        set_val(&mut vals, &StackLabel::Cosig, cosig);

        let mut script_sig = Vec::with_capacity(1800);
        for (idx, lbl) in labels.iter().enumerate() {
            let v = vals.get(&idx).expect("every witness label populated");
            match lbl {
                StackLabel::Mi(_) | StackLabel::Idx(_, _) => {
                    let num = decode_script_num(v)?;
                    script_sig.extend_from_slice(&script_push_num(num));
                }
                _ => script_sig.extend_from_slice(&script_push(v)?),
            }
        }
        Ok(script_sig)
    }

    /// Sorted signed scalar table `((e * s mod n), j, e)` for component `slot`.
    /// Omits the boundary scalar `j == N_i - 1` (when `N_i > 1` and not small-scalar)
    /// so `honest_mi < clamp` strictly holds and `OP_MIN` cannot be malleated to alter TXID.
    pub fn sorted_scalar_table(&self, slot: usize) -> Vec<([u8; 32], usize, i8)> {
        let len = self.secrets.scalars[slot].len();
        let usable = if !self.secrets.params.small_scalar[slot] && len > 1 {
            len - 1
        } else {
            len
        };
        let mut rows = Vec::with_capacity(usable * 2);
        for (j, s) in self.secrets.scalars[slot].iter().take(usable).enumerate() {
            rows.push((*s, j, 1i8));
            rows.push((scalar_neg_mod_n(s), j, -1i8));
        }
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    /// Pure-Rust CPU solver for regtest/testing & fallback (grinds `nSequence` with
    /// bit 31 = `0x8000_0000` strictly set so no BIP-68 relative timelock triggers).
    pub fn solve_cpu(
        &self,
        prev_txid_raw: [u8; 32],
        prev_vout: u32,
        outputs: Vec<TxOut>,
        start_locktime: u32,
        max_nonce_tries: u64,
    ) -> Result<(RawTx, PqsbLegacySolution), PqsbLegacyError> {
        let p = self.secrets.params;
        let code_w = strip_code_separators(&self.script_pubkey)?;
        let code_v = strip_code_separators(&self.script_pubkey[self.sep_pairs[0].1..])?;
        let tables: [Vec<([u8; 32], usize, i8)>; 4] = [
            self.sorted_scalar_table(0),
            self.sorted_scalar_table(1),
            self.sorted_scalar_table(2),
            self.sorted_scalar_table(3),
        ];
        let bounds: [([u8; 32], [u8; 32]); 4] = [
            pqsb_length_bounds(p.d_lens[0]).unwrap(),
            pqsb_length_bounds(p.d_lens[1]).unwrap(),
            pqsb_length_bounds(p.d_lens[2]).unwrap(),
            pqsb_length_bounds(p.d_lens[3]).unwrap(),
        ];

        let mut seq = SEQ_BIP68_DISABLE;
        let mut locktime = start_locktime;
        let mut tries = 0u64;

        let mut tx = RawTx {
            version: 2,
            inputs: vec![TxIn {
                prev_txid_raw,
                prev_vout,
                script_sig: Vec::new(),
                sequence: seq,
                witness: Vec::new(),
            }],
            outputs,
            locktime,
        };

        // Precompute invariant SHA-256 midstates for Mode 7 (`code_w`, `code_v`)
        let outputs_ser = tx.outputs_serialized();
        let make_prefix_hasher = |code: &[u8]| -> Sha256Hasher {
            let mut h = Sha256Hasher::new();
            h.update(&tx.version.to_le_bytes());
            h.update(&[1u8]);
            h.update(&prev_txid_raw);
            h.update(&prev_vout.to_le_bytes());
            let mut len_buf = Vec::with_capacity(5);
            write_compact_size(&mut len_buf, code.len());
            h.update(&len_buf);
            h.update(code);
            h
        };
        let mid_w = make_prefix_hasher(&code_w);
        let mid_v = make_prefix_hasher(&code_v);
        let mut tail = Vec::with_capacity(4 + outputs_ser.len() + 8);

        while tries < max_nonce_tries {
            tx.inputs[0].sequence = seq;
            tx.locktime = locktime;
            tail.clear();
            tail.extend_from_slice(&seq.to_le_bytes());
            tail.extend_from_slice(&outputs_ser);
            tail.extend_from_slice(&locktime.to_le_bytes());
            tail.extend_from_slice(&1u32.to_le_bytes());
            let mut hw = mid_w.clone();
            hw.update(&tail);
            let z1 = hw.finalize_double();
            let mut hv = mid_v.clone();
            hv.update(&tail);
            let z0 = hv.finalize_double();
            tries += 1;

            if let Some((j0, _)) = lookup_scalar(&tables[0], &z0, &z1, &bounds[0]) {
                // Nonce passed component 0; search subset components 1, 2, 3
                let mut picks = [j0, 0, 0, 0];
                let mut subs: [Vec<usize>; 3] = [Vec::new(), Vec::new(), Vec::new()];
                let mut taken = BTreeSet::new();
                let mut all_ok = true;

                for slot in 1..=3usize {
                    let code_y = strip_code_separators(&self.script_pubkey[self.sep_pairs[slot].1..])?;
                    let z0_i = tx.legacy_sighash_all_digest(0, &code_y);
                    let mut free_pos: Vec<(usize, usize)> = Vec::new();
                    for e in 1..=p.aux_list_k {
                        if !taken.contains(&e) {
                            let pat = script_push(&self.dummy_sigs[e - 1])?;
                            let pos = find_subslice(&code_v, &pat)
                                .ok_or(PqsbLegacyError::SolutionInvalid("dummy push missing"))?;
                            free_pos.push((pos, e));
                        }
                    }
                    free_pos.sort_by_key(|x| x.0);
                    if let Some((chosen_entries, ji)) = search_subset_cpu(
                        &tx,
                        &code_v,
                        &tail,
                        &free_pos,
                        p.t_picks[slot - 1],
                        &z0_i,
                        &tables[slot],
                        &bounds[slot],
                    ) {
                        for &e in &chosen_entries {
                            taken.insert(e);
                        }
                        picks[slot] = ji;
                        subs[slot - 1] = chosen_entries;
                    } else {
                        all_ok = false;
                        break;
                    }
                }

                if all_ok {
                    let sol = PqsbLegacySolution {
                        sequence: seq,
                        locktime,
                        scalar_picks: picks,
                        aux_subsets: subs,
                    };
                    let script_sig = self.build_script_sig(&tx, 0, &sol)?;
                    tx.inputs[0].script_sig = script_sig;
                    return Ok((tx, sol));
                }
            }

            if seq >= SEQ_GRIND_END {
                seq = SEQ_BIP68_DISABLE;
                locktime = locktime.wrapping_add(1);
            } else {
                seq += 1;
            }
        }
        Err(PqsbLegacyError::SolutionInvalid(
            "CPU solver exhausted max_nonce_tries",
        ))
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn lookup_scalar(
    table: &[([u8; 32], usize, i8)],
    z0: &[u8; 32],
    z1: &[u8; 32],
    bounds: &([u8; 32], [u8; 32]),
) -> Option<(usize, i8)> {
    let d = pqsb_double_diff_be(z0, z1);
    let x = scalar_neg_mod_n(&d);
    let idx = table.partition_point(|row| row.0 < x);
    let n = table.len();
    let candidates = [if idx == 0 { n - 1 } else { idx - 1 }, if idx == n { 0 } else { idx }];
    for ci in candidates {
        let (key, j, e) = table[ci];
        let u = scalar_sub_mod_n(&key, &x);
        let neg_u = scalar_neg_mod_n(&u);
        let folded = if u <= neg_u { u } else { neg_u };
        if folded >= bounds.0 && folded <= bounds.1 {
            return Some((j, e));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn search_subset_cpu(
    tx: &RawTx,
    code_v: &[u8],
    tail: &[u8],
    free_pos: &[(usize, usize)],
    t: usize,
    z0: &[u8; 32],
    table: &[([u8; 32], usize, i8)],
    bounds: &([u8; 32], [u8; 32]),
) -> Option<(Vec<usize>, usize)> {
    let n = free_pos.len();
    if n < t || code_v.len() < 10 * t {
        return None;
    }
    let trimmed_len = code_v.len() - 10 * t;
    let mut base = Sha256Hasher::new();
    base.update(&tx.version.to_le_bytes());
    base.update(&[1u8]);
    base.update(&tx.inputs[0].prev_txid_raw);
    base.update(&tx.inputs[0].prev_vout.to_le_bytes());
    let mut len_buf = Vec::with_capacity(5);
    write_compact_size(&mut len_buf, trimmed_len);
    base.update(&len_buf);

    #[allow(clippy::too_many_arguments)]
    fn dfs(
        code_v: &[u8],
        tail: &[u8],
        free_pos: &[(usize, usize)],
        z0: &[u8; 32],
        table: &[([u8; 32], usize, i8)],
        bounds: &([u8; 32], [u8; 32]),
        start_idx: usize,
        remaining: usize,
        cursor: usize,
        hasher: &Sha256Hasher,
        chosen: &mut Vec<usize>,
    ) -> Option<(Vec<usize>, usize)> {
        if remaining == 0 {
            let mut h = hasher.clone();
            h.update(&code_v[cursor..]);
            h.update(tail);
            let z1 = h.finalize_double();
            if let Some((j, _)) = lookup_scalar(table, z0, &z1, bounds) {
                let mut entries = chosen.clone();
                entries.sort_unstable();
                return Some((entries, j));
            }
            return None;
        }
        let limit = free_pos.len() - remaining;
        for idx in start_idx..=limit {
            let (p, ent) = free_pos[idx];
            let mut next_h = hasher.clone();
            next_h.update(&code_v[cursor..p]);
            chosen.push(ent);
            if let Some(hit) = dfs(
                code_v,
                tail,
                free_pos,
                z0,
                table,
                bounds,
                idx + 1,
                remaining - 1,
                p + 10,
                &next_h,
                chosen,
            ) {
                return Some(hit);
            }
            chosen.pop();
        }
        None
    }

    let mut chosen = Vec::with_capacity(t);
    dfs(
        code_v, tail, free_pos, z0, table, bounds, 0, t, 0, &base, &mut chosen,
    )
}

// ---------------------------------------------------------------------------
// TradeLayer L1/L2 Boundary: ML-DSA-65 Epoch Binding & Strict OTS Discipline
// ---------------------------------------------------------------------------

/// Commitment to an L2 execution channel's multi-use ML-DSA-65 public key
/// (FIPS 204 ML-DSA-65 public key is 1,952 bytes -> anchored on L1 as SHA-256).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MlDsa65KeyCommitment(pub [u8; 32]);

impl MlDsa65KeyCommitment {
    pub const ML_DSA_65_PUBKEY_BYTES: usize = 1_952;

    pub fn from_pubkey_bytes(pk: &[u8]) -> Result<Self, PqsbLegacyError> {
        if pk.len() != Self::ML_DSA_65_PUBKEY_BYTES {
            return Err(PqsbLegacyError::InvalidParameters(
                "ML-DSA-65 public key must be 1,952 bytes (FIPS 204)",
            ));
        }
        Ok(Self(sha256(pk)))
    }
}

/// Deterministic binding between a single-use PQSB-Legacy L1 vault and a fast
/// off-chain TradeLayer L2 channel epoch (settled against endogenous spot VWAP).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpochChannelBinding {
    pub vault_id: PqsbVaultId,
    pub epoch_id: u64,
    pub party_a_ml_dsa: MlDsa65KeyCommitment,
    pub party_b_ml_dsa: MlDsa65KeyCommitment,
    /// Commitment to TradeLayer's endogenous fee-bearing spot VWAP snapshot & channel state.
    pub vwap_state_root: [u8; 32],
    /// Fresh disjoint rollover PQSB-Legacy Vault ID for the next epoch (strictly != `vault_id`).
    pub next_epoch_vault_id: Option<PqsbVaultId>,
}

impl EpochChannelBinding {
    pub fn binding_digest(&self) -> Result<[u8; 32], PqsbLegacyError> {
        if let Some(next) = self.next_epoch_vault_id {
            if next == self.vault_id {
                return Err(PqsbLegacyError::OtsViolation(
                    "rollover vault must be disjoint from spent PQSB-Legacy vault",
                ));
            }
        }
        let mut pre = Vec::with_capacity(192);
        pre.extend_from_slice(PQSB_L2_EPOCH_BIND_DOMAIN);
        pre.push(self.vault_id.network.tag_byte());
        pre.extend_from_slice(&self.vault_id.digest);
        pre.extend_from_slice(&self.epoch_id.to_le_bytes());
        pre.extend_from_slice(&self.party_a_ml_dsa.0);
        pre.extend_from_slice(&self.party_b_ml_dsa.0);
        pre.extend_from_slice(&self.vwap_state_root);
        if let Some(next) = self.next_epoch_vault_id {
            pre.push(1);
            pre.extend_from_slice(&next.digest);
        } else {
            pre.push(0);
        }
        Ok(sha256(&pre))
    }

    /// Encodes a compact TradeLayer `OP_RETURN` epoch-checkpoint anchor payload
    /// (`tlv<epoch>,<binding_prefix_hex>`, base-36 selector `'v'` = type 31) fitting inside 80 bytes.
    pub fn to_op_return_script(&self) -> Result<Vec<u8>, PqsbLegacyError> {
        let digest = self.binding_digest()?;
        let payload = format!("tlv{},{:}", self.epoch_id, hex_encode(&digest[..20]));
        let bytes = payload.as_bytes();
        let mut spk = Vec::with_capacity(2 + bytes.len());
        spk.push(0x6a); // OP_RETURN
        spk.extend_from_slice(&script_push(bytes)?);
        Ok(spk)
    }
}

/// Strict One-Time Signature (OTS) lifecycle state for a single PQSB-Legacy UTXO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PqsbOtsState {
    /// Vault created and funded; zero spend witnesses ever solved.
    Unspent,
    /// Exactly ONE spend witness has been solved (immutable `txid` and `raw_tx_sha256`).
    /// Re-solving or RBF is permanently forbidden; fee bumping is CPFP-only via P2A.
    SolvedImmutable {
        spend_txid_raw: [u8; 32],
        raw_tx_sha256: [u8; 32],
        p2a_vout: Option<u32>,
    },
    /// Broadcast / submitted directly to miner and confirmed on L1.
    Confirmed {
        spend_txid_raw: [u8; 32],
        block_height: u64,
    },
    /// Conflicting spend witness attempted for this OTS vault — permanently quarantined.
    QuarantinedConflict {
        original_txid_raw: [u8; 32],
        conflicting_txid_raw: [u8; 32],
    },
}

/// Enforces OTS discipline across all tracked PQSB-Legacy custody outpoints.
#[derive(Debug, Clone, Default)]
pub struct PqsbOtsGuard {
    by_outpoint: BTreeMap<([u8; 32], u32), (PqsbVaultId, PqsbOtsState)>,
    used_vault_ids: BTreeSet<PqsbVaultId>,
}

impl PqsbOtsGuard {
    pub fn register_funded_vault(
        &mut self,
        outpoint: ([u8; 32], u32),
        vault_id: PqsbVaultId,
    ) -> Result<(), PqsbLegacyError> {
        if !self.used_vault_ids.insert(vault_id) {
            return Err(PqsbLegacyError::OtsViolation(
                "PQSB-Legacy Vault ID reuse forbidden: each UTXO requires fresh secrets",
            ));
        }
        self.by_outpoint
            .insert(outpoint, (vault_id, PqsbOtsState::Unspent));
        Ok(())
    }

    /// Records the single immutable spend witness for `outpoint`.
    /// Idempotent ONLY for bit-identical transaction bytes; quarantines on any mutation.
    pub fn record_solved_spend(
        &mut self,
        outpoint: ([u8; 32], u32),
        raw_spend_tx: &[u8],
        p2a_vout: Option<u32>,
    ) -> Result<[u8; 32], PqsbLegacyError> {
        let tx = RawTx::parse(raw_spend_tx)?;
        let txid_raw = tx.txid_raw();
        let raw_hash = sha256(raw_spend_tx);
        let (_, state) = self
            .by_outpoint
            .get_mut(&outpoint)
            .ok_or(PqsbLegacyError::OtsViolation("unregistered vault outpoint"))?;

        match state.clone() {
            PqsbOtsState::Unspent => {
                *state = PqsbOtsState::SolvedImmutable {
                    spend_txid_raw: txid_raw,
                    raw_tx_sha256: raw_hash,
                    p2a_vout,
                };
                Ok(txid_raw)
            }
            PqsbOtsState::SolvedImmutable {
                spend_txid_raw,
                raw_tx_sha256,
                ..
            } => {
                if spend_txid_raw == txid_raw && raw_tx_sha256 == raw_hash {
                    Ok(txid_raw) // Exact idempotent retry
                } else {
                    *state = PqsbOtsState::QuarantinedConflict {
                        original_txid_raw: spend_txid_raw,
                        conflicting_txid_raw: txid_raw,
                    };
                    Err(PqsbLegacyError::OtsViolation(
                        "RBF / re-solve refused: conflicting spend digest quarantined",
                    ))
                }
            }
            PqsbOtsState::Confirmed { spend_txid_raw, .. } => {
                if spend_txid_raw == txid_raw {
                    Ok(txid_raw)
                } else {
                    Err(PqsbLegacyError::OtsViolation(
                        "vault already confirmed spent by different txid",
                    ))
                }
            }
            PqsbOtsState::QuarantinedConflict { .. } => Err(PqsbLegacyError::OtsViolation(
                "vault is permanently quarantined due to prior OTS conflict",
            )),
        }
    }

    pub fn mark_confirmed(
        &mut self,
        outpoint: ([u8; 32], u32),
        spend_txid_raw: [u8; 32],
        block_height: u64,
    ) -> Result<(), PqsbLegacyError> {
        let (_, state) = self
            .by_outpoint
            .get_mut(&outpoint)
            .ok_or(PqsbLegacyError::OtsViolation("unregistered vault outpoint"))?;
        match *state {
            PqsbOtsState::SolvedImmutable {
                spend_txid_raw: expected,
                ..
            } if expected == spend_txid_raw => {
                *state = PqsbOtsState::Confirmed {
                    spend_txid_raw,
                    block_height,
                };
                Ok(())
            }
            PqsbOtsState::Confirmed {
                spend_txid_raw: expected,
                ..
            } if expected == spend_txid_raw => Ok(()),
            _ => Err(PqsbLegacyError::OtsViolation(
                "cannot confirm unknown or conflicting spend txid",
            )),
        }
    }

    pub fn state(&self, outpoint: &([u8; 32], u32)) -> Option<&PqsbOtsState> {
        self.by_outpoint.get(outpoint).map(|(_, s)| s)
    }
}

// ---------------------------------------------------------------------------
// Bech32m encoding (BIP-350 constant 0x2bc830a3) & Hex utilities
// ---------------------------------------------------------------------------

const BECH32_CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const BECH32M_CONST: u32 = 0x2bc8_30a3;

fn bech32_polymod(values: &[u8]) -> u32 {
    const GEN: [u32; 5] = [0x3b6a_57b2, 0x2650_8e6d, 0x1ea1_19fa, 0x3d42_33dd, 0x2a14_62b3];
    let mut chk = 1u32;
    for &v in values {
        let top = chk >> 25;
        chk = ((chk & 0x01ff_ffff) << 5) ^ u32::from(v);
        for (i, &g) in GEN.iter().enumerate() {
            if (top >> i) & 1 != 0 {
                chk ^= g;
            }
        }
    }
    chk
}

fn bech32_hrp_expand(hrp: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(hrp.len() * 2 + 1);
    for b in hrp.bytes() {
        out.push(b >> 5);
    }
    out.push(0);
    for b in hrp.bytes() {
        out.push(b & 31);
    }
    out
}

fn convert_bits(data: &[u8], from_bits: u32, to_bits: u32, pad: bool) -> Option<Vec<u8>> {
    let mut acc = 0u32;
    let mut bits = 0u32;
    let maxv = (1u32 << to_bits) - 1;
    let mut out = Vec::new();
    for &v in data {
        let val = u32::from(v);
        if (val >> from_bits) != 0 {
            return None;
        }
        acc = (acc << from_bits) | val;
        bits += from_bits;
        while bits >= to_bits {
            bits -= to_bits;
            out.push(((acc >> bits) & maxv) as u8);
        }
    }
    if pad {
        if bits > 0 {
            out.push(((acc << (to_bits - bits)) & maxv) as u8);
        }
    } else if bits >= from_bits || ((acc << (to_bits - bits)) & maxv) != 0 {
        return None;
    }
    Some(out)
}

pub(crate) fn bech32m_encode(hrp: &str, payload: &[u8]) -> String {
    let data = convert_bits(payload, 8, 5, true).expect("valid 8->5 conversion");
    let mut values = bech32_hrp_expand(hrp);
    values.extend_from_slice(&data);
    values.extend_from_slice(&[0u8; 6]);
    let polymod = bech32_polymod(&values) ^ BECH32M_CONST;
    let mut out = String::with_capacity(hrp.len() + 1 + data.len() + 6);
    out.push_str(hrp);
    out.push('1');
    for d in data {
        out.push(BECH32_CHARSET[usize::from(d)] as char);
    }
    for i in 0..6 {
        let c = ((polymod >> (5 * (5 - i))) & 31) as usize;
        out.push(BECH32_CHARSET[c] as char);
    }
    out
}

pub(crate) fn bech32m_decode(addr: &str) -> Option<(String, Vec<u8>)> {
    if !(14..=120).contains(&addr.len()) {
        return None;
    }
    let has_lower = addr.bytes().any(|b| b.is_ascii_lowercase());
    let has_upper = addr.bytes().any(|b| b.is_ascii_uppercase());
    if has_lower && has_upper {
        return None;
    }
    let lower = addr.to_ascii_lowercase();
    let sep = lower.rfind('1')?;
    if sep == 0 || sep + 7 > lower.len() {
        return None;
    }
    let hrp = &lower[..sep];
    let mut data = Vec::with_capacity(lower.len() - sep - 1);
    for b in lower[sep + 1..].bytes() {
        let idx = BECH32_CHARSET.iter().position(|&c| c == b)? as u8;
        data.push(idx);
    }
    let mut check = bech32_hrp_expand(hrp);
    check.extend_from_slice(&data);
    if bech32_polymod(&check) != BECH32M_CONST {
        return None;
    }
    let payload = convert_bits(&data[..data.len() - 6], 5, 8, false)?;
    Some((hrp.to_owned(), payload))
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use core::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let trimmed = text.trim();
    if !trimmed.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(trimmed.len() / 2);
    for pair in trimmed.as_bytes().chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_profiles_fit_within_consensus_ceilings() {
        let seed = [0x42u8; 32];
        for (idx, profile) in [
            PqsbLegacyParams::LEVEL_124_BASELINE,
            PqsbLegacyParams::LEVEL_124_OPTIMIZED,
            PqsbLegacyParams::LEVEL_128_EXACT_SSSS,
            PqsbLegacyParams::LEVEL_132_BASELINE,
            PqsbLegacyParams::LEVEL_132_OPTIMIZED,
            PqsbLegacyParams::LEVEL_REGTEST_FAST,
        ]
        .into_iter()
        .enumerate()
        {
            let lock = PqsbLegacyLock::derive_from_hd_seed(&seed, idx as u64, profile).unwrap();
            let len = lock.script_pubkey.len();
            let ops = lock.counted_ops();
            assert!(
                len <= MAX_LEGACY_SCRIPT_BYTES,
                "{}: {len} > 10000",
                profile.name
            );
            assert!(ops <= MAX_LEGACY_SCRIPT_OPS, "{}: {ops} > 201", profile.name);
            let summary = inspect_pqsb_legacy_script(&lock.script_pubkey).unwrap();
            assert_eq!(summary.script_bytes, len);
            assert_eq!(summary.counted_ops, ops);
            assert_eq!(summary.d_lens, profile.d_lens);
            let vid = lock.vault_id(PqsbNetwork::Mainnet);
            let addr = vid.to_address();
            assert!(addr.starts_with("tlpq1"));
            assert_eq!(PqsbVaultId::from_address(&addr).unwrap(), vid);
        }
    }

    #[test]
    fn exact_baseline_sizes_match_espresso_reference() {
        let seed = [0x11u8; 32];
        let l124 =
            PqsbLegacyLock::derive_from_hd_seed(&seed, 0, PqsbLegacyParams::LEVEL_124_BASELINE)
                .unwrap();
        assert_eq!(l124.script_pubkey.len(), 9_987);
        assert_eq!(l124.counted_ops(), 199);

        let l124_opt =
            PqsbLegacyLock::derive_from_hd_seed(&seed, 1, PqsbLegacyParams::LEVEL_124_OPTIMIZED)
                .unwrap();
        assert_eq!(l124_opt.script_pubkey.len(), 10_000);
        assert_eq!(l124_opt.counted_ops(), 199);

        let l132 =
            PqsbLegacyLock::derive_from_hd_seed(&seed, 2, PqsbLegacyParams::LEVEL_132_BASELINE)
                .unwrap();
        assert_eq!(l132.script_pubkey.len(), 10_000);
        assert_eq!(l132.counted_ops(), 199);

        let l132_opt =
            PqsbLegacyLock::derive_from_hd_seed(&seed, 3, PqsbLegacyParams::LEVEL_132_OPTIMIZED)
                .unwrap();
        assert_eq!(l132_opt.script_pubkey.len(), 10_000);
        assert_eq!(l132_opt.counted_ops(), 199);

        let l128 =
            PqsbLegacyLock::derive_from_hd_seed(&seed, 4, PqsbLegacyParams::LEVEL_128_EXACT_SSSS)
                .unwrap();
        assert!(l128.script_pubkey.len() <= 10_000);
        assert_eq!(l128.counted_ops(), 196);
    }

    #[test]
    fn rejects_wrapped_p2sh_p2tr_p2wsh_outputs() {
        let p2sh = [vec![0xa9, 20], vec![0xaa; 20], vec![0x87]].concat();
        assert!(matches!(
            PqsbVaultId::from_bare_script(PqsbNetwork::Mainnet, &p2sh),
            Err(PqsbLegacyError::WrappedScriptForbidden("P2SH"))
        ));
        let p2tr = [vec![0x51, 32], vec![0xbb; 32]].concat();
        assert!(matches!(
            PqsbVaultId::from_bare_script(PqsbNetwork::Mainnet, &p2tr),
            Err(PqsbLegacyError::WrappedScriptForbidden("P2TR"))
        ));
        let p2wsh = [vec![0x00, 32], vec![0xcc; 32]].concat();
        assert!(matches!(
            PqsbVaultId::from_bare_script(PqsbNetwork::Mainnet, &p2wsh),
            Err(PqsbLegacyError::WrappedScriptForbidden("P2WSH"))
        ));
    }

    #[test]
    fn solve_and_verify_regtest_spend_with_op_return_and_p2a_anchor() {
        let seed = [0x99u8; 32];
        let lock =
            PqsbLegacyLock::derive_from_hd_seed(&seed, 7, PqsbLegacyParams::LEVEL_REGTEST_FAST)
                .unwrap();
        let prev_txid = [0x55u8; 32];
        let tl_payload = b"tl211,1000,0,ref:0";
        let mut op_ret = vec![0x6a];
        op_ret.extend_from_slice(&script_push(tl_payload).unwrap());
        let outputs = vec![
            TxOut {
                value_sats: 45_000,
                script_pubkey: [vec![0x00, 20], vec![0x22; 20]].concat(),
            },
            TxOut {
                value_sats: 0,
                script_pubkey: op_ret,
            },
            TxOut {
                value_sats: P2A_MIN_VALUE_SATS,
                script_pubkey: P2A_SCRIPT_PUBKEY.to_vec(),
            },
        ];

        let (spend_tx, sol) = lock
            .solve_cpu(prev_txid, 0, outputs, DEFAULT_PAST_LOCKTIME, 1_000_000)
            .expect("d=58 solve should succeed quickly");
        assert!(sol.sequence >= SEQ_BIP68_DISABLE);
        assert!(sol.sequence <= SEQ_GRIND_END);
        let raw_spend = spend_tx.serialize(false);

        let verified = verify_pqsb_legacy_input(
            PqsbNetwork::Regtest,
            &raw_spend,
            0,
            &lock.script_pubkey,
        )
        .expect("full bare PQSB-Legacy verification must pass");
        assert_eq!(verified.vault_id, lock.vault_id(PqsbNetwork::Regtest));
        assert_eq!(verified.ecdsa_checks, 29);
        assert!(verified.sequence_bip68_disabled);
        assert!(verified.peak_stack <= MAX_SCRIPT_STACK_ITEMS);

        // Tamper 1 satoshi -> MUST fail verification!
        let mut tampered = spend_tx.clone();
        tampered.outputs[0].value_sats -= 1;
        let raw_tampered = tampered.serialize(false);
        assert!(
            verify_pqsb_legacy_input(PqsbNetwork::Regtest, &raw_tampered, 0, &lock.script_pubkey)
                .is_err()
        );
    }

    #[test]
    fn ots_guard_permits_exact_retry_and_quarantines_rbf_mutation() {
        let seed = [0x33u8; 32];
        let lock =
            PqsbLegacyLock::derive_from_hd_seed(&seed, 1, PqsbLegacyParams::LEVEL_REGTEST_FAST)
                .unwrap();
        let vid = lock.vault_id(PqsbNetwork::Regtest);
        let outpoint = ([0x12u8; 32], 0);
        let mut guard = PqsbOtsGuard::default();
        guard.register_funded_vault(outpoint, vid).unwrap();

        // Reuse of same vault_id on another outpoint MUST be refused
        assert!(matches!(
            guard.register_funded_vault(([0x13u8; 32], 0), vid),
            Err(PqsbLegacyError::OtsViolation(_))
        ));

        let tx1 = RawTx {
            version: 2,
            inputs: vec![TxIn {
                prev_txid_raw: outpoint.0,
                prev_vout: 0,
                script_sig: vec![0x51],
                sequence: SEQ_BIP68_DISABLE,
                witness: vec![],
            }],
            outputs: vec![TxOut {
                value_sats: 10_000,
                script_pubkey: P2A_SCRIPT_PUBKEY.to_vec(),
            }],
            locktime: DEFAULT_PAST_LOCKTIME,
        };
        let raw1 = tx1.serialize(false);
        let txid1 = guard.record_solved_spend(outpoint, &raw1, Some(0)).unwrap();
        // Exact retry is idempotent
        assert_eq!(
            guard.record_solved_spend(outpoint, &raw1, Some(0)).unwrap(),
            txid1
        );

        // Mutated fee (RBF attempt) MUST be refused and quarantine the vault
        let mut tx2 = tx1.clone();
        tx2.outputs[0].value_sats = 9_500;
        let raw2 = tx2.serialize(false);
        assert!(matches!(
            guard.record_solved_spend(outpoint, &raw2, Some(0)),
            Err(PqsbLegacyError::OtsViolation(_))
        ));
        assert!(matches!(
            guard.state(&outpoint),
            Some(PqsbOtsState::QuarantinedConflict { .. })
        ));
    }
}
