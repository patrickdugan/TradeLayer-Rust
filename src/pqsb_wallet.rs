//! Pure-Rust HD PQSB-Legacy Vault Queue, Audited AES-256-GCM Encrypted Vault
//! Storage, Atomic OTS Anti-Double-Spend Lock, BIP-69-Disabled Positional Tx
//! Builder, Pure-Rust BIP-143 ECDSA Co-Signer, and Unmodified Upstream Espresso
//! PQSB-Legacy Black-Box Driver.
//!
//! Zero external crates, `#![forbid(unsafe_code)]`.
//!
//! Hard invariants enforced:
//! - Strictly invokes unmodified upstream `EspressoSystems/PQSB` (`qsb2.legacy_four`,
//!   Level 124 / 132 bare ~9,987–10,000 B Legacy script, 199/201 ops) as a black box.
//!   Zero plaintext `LOCK.json` files are written to disk; decrypted lock JSON is
//!   streamed solely over a private stdin pipe and zeroized immediately.
//! - Remediates every finding from our audit of Espresso PR #16 (`qsb2/vault.py`):
//!   refuses plaintext vaults, binds `vault_id`/`network`/`derivation_index`/`kind`
//!   in AES-256-GCM AAD, eliminates global passphrase caching, strips passphrase
//!   env vars via `Command::env_clear()`, and maintains an external atomic
//!   `OtsSpendLock` immune to vault-backup restoration.
//! - BIP-69 sorting is explicitly DISABLED: `vin[0]` pins authority UTXOs, optional
//!   `vin[1]` pins extra fee UTXOs, `vout[0]` pins `C_1` (Commit) or `V_3` (Withdraw),
//!   `vout[1]` pins minimal `~31,000`-sat `V_2` anchor (Commit), and excess BTC change
//!   always lands at `vout[2]` (keyed P2WPKH for CPFP) — NEVER trapping excess BTC
//!   inside `V_2`.
//! - Bare PQSB-Legacy Commit and Withdraw ALWAYS use `nVersion = 2` (never TRUC v3,
//!   never P2A). Compact 2-of-2 P2WSH `C_i -> C_{i+1}` rollovers ALWAYS use TRUC
//!   `nVersion = 3` with a tail BIP-433 P2A (`0x51024e73`, `240` sats) anchor.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::admission::{AdmissionNetwork, ParentOutpoint};
use crate::aes_gcm::{
    aes256_gcm_decrypt, aes256_gcm_encrypt, hkdf_sha256, pbkdf2_hmac_sha256_32, zeroize_bytes,
    AesGcmError,
};
use crate::bitcoin_p2wsh_verify::{
    verify_bitcoin_native_two_of_two_input, BITCOIN_TWO_OF_TWO_FLAGS,
};
use crate::client::RpcValue;
use crate::hash160::hash160;
use crate::hash256::{double_sha256, sha256};
use crate::ledger::ChannelSide;
use crate::pqsb_channel_rollover::{
    encode_channel_rollover, encode_positional_commit, encode_positional_withdrawal,
    ChannelRolloverPayload, PQSB_CUSTODY_TX_VERSION, ROLLOVER_TRUC_TX_VERSION,
};
use crate::pqsb_vault::{
    hex_lower, inspect_bare_pqsb_legacy_script_for_network,
    verify_bare_pqsb_legacy_cosig_for_network, PqsbScriptError, PqsbVaultId, P2A_SCRIPT_PUBKEY,
    SEQ_BIP68_DISABLE, SIGHASH_ALL,
};
use crate::secp256k1::{scalar_mul_g_compressed, sign_ecdsa_rfc6979_low_s, SecpError};

/// Minimal satoshi anchor funded into rotated PQSB-Legacy `V_2` at `vout[1]` on Commit
/// (covers future ~11.8 kB Withdraw fee + dust without trapping excess BTC).
pub const DEFAULT_PQSB_ANCHOR_SATS: u64 = 31_000;
/// Standard BIP-433 Pay-to-Anchor value (sats) on compact TRUC v3 channel rollovers.
pub const DEFAULT_P2A_ANCHOR_SATS: u64 = 240;
/// Minimum P2WPKH change output value (sats) to avoid dust rejection.
pub const P2WPKH_DUST_THRESHOLD_SATS: u64 = 546;
/// Minimum passphrase length enforced by hardened `TLPQSB_VAULT_V2` encryption.
pub const MIN_PASSPHRASE_BYTES: usize = 12;
/// Production default PBKDF2-HMAC-SHA256 iterations for vault encryption.
pub const DEFAULT_PBKDF2_ITERS: u32 = 100_000;
/// Minimum PBKDF2-HMAC-SHA256 iterations allowed for production vault files.
pub const MIN_PRODUCTION_PBKDF2_ITERS: u32 = 10_000;
/// Magic prefix for binary `TLPQSB_VAULT_V2` encrypted vault envelopes.
pub const VAULT_V2_MAGIC: [u8; 8] = *b"TLPQV002";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalletError {
    Io(String),
    Crypto(AesGcmError),
    Secp(SecpError),
    Script(PqsbScriptError),
    PassphraseTooShort { min: usize, got: usize },
    PlaintextVaultRefused,
    VaultEnvelopeInvalid(&'static str),
    VaultBindingMismatch(&'static str),
    OtsViolation(String),
    InsufficientFunds { available: u64, required: u64 },
    InvalidLayout(&'static str),
    DriverFailed(String),
    LocalVerificationFailed(String),
}

impl core::fmt::Display for WalletError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for WalletError {}

impl From<AesGcmError> for WalletError {
    fn from(e: AesGcmError) -> Self {
        Self::Crypto(e)
    }
}
impl From<SecpError> for WalletError {
    fn from(e: SecpError) -> Self {
        Self::Secp(e)
    }
}
impl From<PqsbScriptError> for WalletError {
    fn from(e: PqsbScriptError) -> Self {
        Self::Script(e)
    }
}

/// Zeroizing wrapper for secret byte buffers (keys, seeds, decrypted lock JSON).
#[derive(Clone)]
pub struct ZeroizingBytes(Vec<u8>);

impl ZeroizingBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for ZeroizingBytes {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

impl core::fmt::Debug for ZeroizingBytes {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("ZeroizingBytes(<redacted>)")
    }
}

// ---------------------------------------------------------------------------
// Espresso `--encrypt` (PR #16 `qsb2/vault.py`) Audit Helper
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EspressoVaultAudit {
    /// Upstream `main` plaintext `LOCK.json`: REFUSED by TL-Rust encrypted-only policy.
    PlaintextUnencrypted { findings: Vec<&'static str> },
    /// Upstream PR #16 (`qsb2/vault.py`, `vault: 1`): scrypt + ChaCha20-Poly1305,
    /// missing vault_id/network AAD binding and external OTS spend ledger.
    EspressoPr16V1 { findings: Vec<&'static str> },
    /// Hardened TL-Rust `TLPQV002` AES-256-GCM envelope with full AAD binding.
    HardenedV2,
}

/// Audits a vault file payload against Espresso PR #16 (`--encrypt`) security findings.
pub fn audit_espresso_vault_bytes(raw: &[u8]) -> EspressoVaultAudit {
    if raw.starts_with(&VAULT_V2_MAGIC) {
        return EspressoVaultAudit::HardenedV2;
    }
    let text = core::str::from_utf8(raw).unwrap_or("");
    if text.contains("\"vault\"") && text.contains("\"chacha20poly1305\"") {
        return EspressoVaultAudit::EspressoPr16V1 {
            findings: vec![
                "PR#16 vault:1 omits vault_id/network/derivation_index from AEAD AAD",
                "PR#16 vault.read() silently falls back to plaintext JSON on non-sealed files",
                "PR#16 caches passphrases indefinitely in module-global _OPEN dict",
                "PR#16 stores spent_by inside LOCK.json only (vulnerable to backup-restore OTS reuse)",
                "PR#16 leaves solver .jobs/*.qsbjob secret files on crash without zero-overwrite",
            ],
        };
    }
    EspressoVaultAudit::PlaintextUnencrypted {
        findings: vec![
            "upstream Espresso main writes LOCK.json secrets in plaintext",
            "mode 0600 is a no-op on Windows NTFS without explicit ACL hardening",
            "refused under TradeLayer-Rust encrypted-only custody storage policy",
        ],
    }
}

// ---------------------------------------------------------------------------
// Hardened AES-256-GCM Encrypted Vault Storage (`TLPQV002`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultBinding {
    pub network: AdmissionNetwork,
    pub vault_id: String,
    pub derivation_index: u32,
    pub kind: String,
}

impl VaultBinding {
    fn aad_bytes(&self, salt: &[u8; 16], nonce: &[u8; 12], iterations: u32) -> Vec<u8> {
        let net_str = network_label(self.network);
        let mut aad = Vec::new();
        aad.extend_from_slice(b"TL-PQSB-VAULT-V2|");
        aad.extend_from_slice(net_str.as_bytes());
        aad.push(b'|');
        aad.extend_from_slice(self.vault_id.as_bytes());
        aad.push(b'|');
        aad.extend_from_slice(&self.derivation_index.to_be_bytes());
        aad.push(b'|');
        aad.extend_from_slice(self.kind.as_bytes());
        aad.push(b'|');
        aad.extend_from_slice(salt);
        aad.extend_from_slice(nonce);
        aad.extend_from_slice(&iterations.to_be_bytes());
        aad
    }
}

/// Seals secret bytes under PBKDF2-HMAC-SHA256 + AES-256-GCM with full binding AAD.
/// Uses deterministic `salt`/`nonce` supplied by caller (or CSPRNG via `random_bytes`).
pub fn seal_vault_v2(
    plaintext: &[u8],
    passphrase: &[u8],
    binding: &VaultBinding,
    salt: [u8; 16],
    nonce: [u8; 12],
    pbkdf2_iters: u32,
) -> Result<Vec<u8>, WalletError> {
    if passphrase.len() < MIN_PASSPHRASE_BYTES {
        return Err(WalletError::PassphraseTooShort {
            min: MIN_PASSPHRASE_BYTES,
            got: passphrase.len(),
        });
    }
    if pbkdf2_iters == 0 {
        return Err(WalletError::VaultEnvelopeInvalid("zero KDF iterations"));
    }
    let mut key = pbkdf2_hmac_sha256_32(passphrase, &salt, pbkdf2_iters)?;
    let aad = binding.aad_bytes(&salt, &nonce, pbkdf2_iters);
    let (ct, tag) = aes256_gcm_encrypt(&key, &nonce, &aad, plaintext);
    zeroize_bytes(&mut key);

    let net_tag = network_tag(binding.network);
    let mut out = Vec::with_capacity(64 + binding.vault_id.len() + binding.kind.len() + ct.len());
    out.extend_from_slice(&VAULT_V2_MAGIC);
    out.push(net_tag);
    out.extend_from_slice(&binding.derivation_index.to_le_bytes());
    out.extend_from_slice(&pbkdf2_iters.to_le_bytes());
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&(binding.vault_id.len() as u16).to_le_bytes());
    out.extend_from_slice(binding.vault_id.as_bytes());
    out.extend_from_slice(&(binding.kind.len() as u16).to_le_bytes());
    out.extend_from_slice(binding.kind.as_bytes());
    out.extend_from_slice(&(ct.len() as u32).to_le_bytes());
    out.extend_from_slice(&ct);
    out.extend_from_slice(&tag);
    Ok(out)
}

/// Unseals a `TLPQV002` AES-256-GCM envelope. Refuses plaintext files and verifies
/// `expected_network` / `expected_vault_id` against the authenticated AAD binding.
pub fn unseal_vault_v2(
    envelope: &[u8],
    passphrase: &[u8],
    expected_network: Option<AdmissionNetwork>,
    expected_vault_id: Option<&str>,
    min_pbkdf2_iters: u32,
) -> Result<(VaultBinding, ZeroizingBytes), WalletError> {
    if !envelope.starts_with(&VAULT_V2_MAGIC) {
        if envelope.first() == Some(&b'{') {
            return Err(WalletError::PlaintextVaultRefused);
        }
        return Err(WalletError::VaultEnvelopeInvalid("bad vault magic"));
    }
    let mut at = VAULT_V2_MAGIC.len();
    let take = |at: &mut usize, n: usize| -> Result<&[u8], WalletError> {
        let end = at
            .checked_add(n)
            .ok_or(WalletError::VaultEnvelopeInvalid("offset overflow"))?;
        let s = envelope
            .get(*at..end)
            .ok_or(WalletError::VaultEnvelopeInvalid("truncated vault"))?;
        *at = end;
        Ok(s)
    };
    let net = network_from_tag(take(&mut at, 1)?[0])?;
    let derivation_index = u32::from_le_bytes(take(&mut at, 4)?.try_into().expect("4 bytes"));
    let pbkdf2_iters = u32::from_le_bytes(take(&mut at, 4)?.try_into().expect("4 bytes"));
    if pbkdf2_iters < min_pbkdf2_iters {
        return Err(WalletError::VaultEnvelopeInvalid(
            "KDF iterations below floor",
        ));
    }
    let salt: [u8; 16] = take(&mut at, 16)?.try_into().expect("16 bytes");
    let nonce: [u8; 12] = take(&mut at, 12)?.try_into().expect("12 bytes");
    let vid_len = u16::from_le_bytes(take(&mut at, 2)?.try_into().expect("2 bytes")) as usize;
    let vault_id = core::str::from_utf8(take(&mut at, vid_len)?)
        .map_err(|_| WalletError::VaultEnvelopeInvalid("bad utf8 vault_id"))?
        .to_owned();
    let kind_len = u16::from_le_bytes(take(&mut at, 2)?.try_into().expect("2 bytes")) as usize;
    let kind = core::str::from_utf8(take(&mut at, kind_len)?)
        .map_err(|_| WalletError::VaultEnvelopeInvalid("bad utf8 kind"))?
        .to_owned();
    let ct_len = u32::from_le_bytes(take(&mut at, 4)?.try_into().expect("4 bytes")) as usize;
    let ct = take(&mut at, ct_len)?;
    let tag: [u8; 16] = take(&mut at, 16)?.try_into().expect("16 bytes");
    if at != envelope.len() {
        return Err(WalletError::VaultEnvelopeInvalid("trailing bytes"));
    }
    if let Some(exp_net) = expected_network {
        if net != exp_net {
            return Err(WalletError::VaultBindingMismatch("network mismatch"));
        }
    }
    if let Some(exp_vid) = expected_vault_id {
        if vault_id != exp_vid {
            return Err(WalletError::VaultBindingMismatch("vault_id mismatch"));
        }
    }
    let binding = VaultBinding {
        network: net,
        vault_id,
        derivation_index,
        kind,
    };
    let mut key = pbkdf2_hmac_sha256_32(passphrase, &salt, pbkdf2_iters)?;
    let aad = binding.aad_bytes(&salt, &nonce, pbkdf2_iters);
    let plain = aes256_gcm_decrypt(&key, &nonce, &aad, ct, &tag);
    zeroize_bytes(&mut key);
    Ok((binding, ZeroizingBytes::new(plain?)))
}

// ---------------------------------------------------------------------------
// External Atomic OTS Anti-Double-Spend Lock
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OtsLockStatus {
    ReservedBeforeSolve {
        purpose: String,
        destination_digest: [u8; 32],
    },
    Signed {
        purpose: String,
        txid_display: [u8; 32],
        raw_tx_sha256: [u8; 32],
    },
    Submitted {
        purpose: String,
        txid_display: [u8; 32],
        raw_tx_sha256: [u8; 32],
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtsLockRecord {
    pub vault_digest: [u8; 32],
    pub outpoint: ParentOutpoint,
    pub status: OtsLockStatus,
}

/// Persistent, atomic one-time-signature anti-double-spend guard keyed by BOTH
/// `vault_digest: [u8; 32]` AND `outpoint: ParentOutpoint`.
///
/// Stored independently from individual encrypted vault files so restoring a
/// pre-spend vault backup STILL hard-refuses any second witness generation!
#[derive(Debug, Clone)]
pub struct OtsSpendLock {
    path: Option<PathBuf>,
    by_vault: BTreeMap<[u8; 32], OtsLockRecord>,
    by_outpoint: BTreeMap<ParentOutpoint, [u8; 32]>,
}

impl OtsSpendLock {
    pub fn in_memory() -> Self {
        Self {
            path: None,
            by_vault: BTreeMap::new(),
            by_outpoint: BTreeMap::new(),
        }
    }

    pub fn open(path: PathBuf) -> Result<Self, WalletError> {
        let mut lock = Self {
            path: Some(path.clone()),
            by_vault: BTreeMap::new(),
            by_outpoint: BTreeMap::new(),
        };
        if path.exists() {
            let text = fs::read_to_string(&path).map_err(|e| WalletError::Io(e.to_string()))?;
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let parts: Vec<&str> = line.split('|').collect();
                if parts.len() < 6 {
                    return Err(WalletError::VaultEnvelopeInvalid("malformed OTS lock row"));
                }
                let vault_digest = parse_hex32(parts[0])?;
                let txid_raw = parse_hex32(parts[1])?;
                let vout: u32 = parts[2]
                    .parse()
                    .map_err(|_| WalletError::VaultEnvelopeInvalid("bad OTS vout"))?;
                let outpoint = ParentOutpoint { txid_raw, vout };
                let purpose = parts[4].to_owned();
                let status = match parts[3] {
                    "RESERVED" => OtsLockStatus::ReservedBeforeSolve {
                        purpose,
                        destination_digest: parse_hex32(parts[5])?,
                    },
                    "SIGNED" => {
                        if parts.len() < 7 {
                            return Err(WalletError::VaultEnvelopeInvalid("short SIGNED OTS row"));
                        }
                        OtsLockStatus::Signed {
                            purpose,
                            txid_display: parse_hex32(parts[5])?,
                            raw_tx_sha256: parse_hex32(parts[6])?,
                        }
                    }
                    "SUBMITTED" => {
                        if parts.len() < 7 {
                            return Err(WalletError::VaultEnvelopeInvalid(
                                "short SUBMITTED OTS row",
                            ));
                        }
                        OtsLockStatus::Submitted {
                            purpose,
                            txid_display: parse_hex32(parts[5])?,
                            raw_tx_sha256: parse_hex32(parts[6])?,
                        }
                    }
                    _ => return Err(WalletError::VaultEnvelopeInvalid("unknown OTS status")),
                };
                lock.by_outpoint.insert(outpoint, vault_digest);
                lock.by_vault.insert(
                    vault_digest,
                    OtsLockRecord {
                        vault_digest,
                        outpoint,
                        status,
                    },
                );
            }
        } else {
            lock.persist()?;
        }
        Ok(lock)
    }

    pub fn is_vault_consumed(&self, vault_digest: &[u8; 32]) -> bool {
        self.by_vault.contains_key(vault_digest)
    }

    pub fn is_outpoint_consumed(&self, outpoint: &ParentOutpoint) -> bool {
        self.by_outpoint.contains_key(outpoint)
    }

    pub fn record(&self, vault_digest: &[u8; 32]) -> Option<&OtsLockRecord> {
        self.by_vault.get(vault_digest)
    }

    /// Atomically burns the OTS slot BEFORE invoking the PQSB-Legacy solver.
    pub fn reserve_before_solve(
        &mut self,
        vault_digest: [u8; 32],
        outpoint: ParentOutpoint,
        purpose: &str,
        destination_digest: [u8; 32],
    ) -> Result<(), WalletError> {
        if let Some(prev) = self.by_vault.get(&vault_digest) {
            return Err(WalletError::OtsViolation(format!(
                "PQSB vault pqsb1_{} already consumed ({:?}); refusing second witness generation",
                hex_lower(&vault_digest),
                prev.status
            )));
        }
        if let Some(prev_vid) = self.by_outpoint.get(&outpoint) {
            return Err(WalletError::OtsViolation(format!(
                "outpoint already reserved/spent by vault pqsb1_{}; refusing second spend",
                hex_lower(prev_vid)
            )));
        }
        let rec = OtsLockRecord {
            vault_digest,
            outpoint,
            status: OtsLockStatus::ReservedBeforeSolve {
                purpose: purpose.to_owned(),
                destination_digest,
            },
        };
        self.by_vault.insert(vault_digest, rec);
        self.by_outpoint.insert(outpoint, vault_digest);
        self.persist()
    }

    pub fn mark_signed(
        &mut self,
        vault_digest: [u8; 32],
        outpoint: ParentOutpoint,
        txid_display: [u8; 32],
        raw_tx_sha256: [u8; 32],
    ) -> Result<(), WalletError> {
        let Some(rec) = self.by_vault.get_mut(&vault_digest) else {
            return Err(WalletError::OtsViolation(
                "cannot mark_signed without prior reserve_before_solve".into(),
            ));
        };
        if rec.outpoint != outpoint {
            return Err(WalletError::OtsViolation(
                "outpoint mismatch in OTS lock".into(),
            ));
        }
        let purpose = match &rec.status {
            OtsLockStatus::ReservedBeforeSolve { purpose, .. } => purpose.clone(),
            other => {
                return Err(WalletError::OtsViolation(format!(
                    "cannot transition OTS state {other:?} -> Signed"
                )))
            }
        };
        rec.status = OtsLockStatus::Signed {
            purpose,
            txid_display,
            raw_tx_sha256,
        };
        self.persist()
    }

    pub fn mark_submitted(
        &mut self,
        vault_digest: [u8; 32],
        txid_display: [u8; 32],
        raw_tx_sha256: [u8; 32],
    ) -> Result<(), WalletError> {
        let Some(rec) = self.by_vault.get_mut(&vault_digest) else {
            return Err(WalletError::OtsViolation(
                "cannot mark_submitted for unknown vault".into(),
            ));
        };
        match &rec.status {
            OtsLockStatus::Signed {
                purpose,
                txid_display: signed_txid,
                raw_tx_sha256: signed_sha,
            }
            | OtsLockStatus::Submitted {
                purpose,
                txid_display: signed_txid,
                raw_tx_sha256: signed_sha,
            } => {
                if *signed_txid != txid_display || *signed_sha != raw_tx_sha256 {
                    return Err(WalletError::OtsViolation(
                        "conflicting txid/digest on OTS submit (RBF forbidden)".into(),
                    ));
                }
                rec.status = OtsLockStatus::Submitted {
                    purpose: purpose.clone(),
                    txid_display,
                    raw_tx_sha256,
                };
            }
            OtsLockStatus::ReservedBeforeSolve { .. } => {
                return Err(WalletError::OtsViolation(
                    "vault reserved but not yet signed".into(),
                ));
            }
        }
        self.persist()
    }

    fn persist(&self) -> Result<(), WalletError> {
        let Some(ref path) = self.path else {
            return Ok(());
        };
        let mut content = String::from("# TL-PQSB-OTS-LOCK-V1\n");
        for rec in self.by_vault.values() {
            let vid = hex_lower(&rec.vault_digest);
            let op_txid = hex_lower(&rec.outpoint.txid_raw);
            let op_vout = rec.outpoint.vout;
            match &rec.status {
                OtsLockStatus::ReservedBeforeSolve {
                    purpose,
                    destination_digest,
                } => {
                    content.push_str(&format!(
                        "{vid}|{op_txid}|{op_vout}|RESERVED|{purpose}|{}\n",
                        hex_lower(destination_digest)
                    ));
                }
                OtsLockStatus::Signed {
                    purpose,
                    txid_display,
                    raw_tx_sha256,
                } => {
                    content.push_str(&format!(
                        "{vid}|{op_txid}|{op_vout}|SIGNED|{purpose}|{}|{}\n",
                        hex_lower(txid_display),
                        hex_lower(raw_tx_sha256)
                    ));
                }
                OtsLockStatus::Submitted {
                    purpose,
                    txid_display,
                    raw_tx_sha256,
                } => {
                    content.push_str(&format!(
                        "{vid}|{op_txid}|{op_vout}|SUBMITTED|{purpose}|{}|{}\n",
                        hex_lower(txid_display),
                        hex_lower(raw_tx_sha256)
                    ));
                }
            }
        }
        atomic_write_private(path, content.as_bytes())
    }
}

// ---------------------------------------------------------------------------
// Minimal Bitcoin Tx Builder (BIP-69 DISABLED) & Pure-Rust BIP-143 Signer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletTxIn {
    pub prev_txid_raw: [u8; 32],
    pub prev_vout: u32,
    pub script_sig: Vec<u8>,
    pub sequence: u32,
    pub witness: Vec<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletTxOut {
    pub value_sats: u64,
    pub script_pubkey: Vec<u8>,
}

/// Positional Bitcoin transaction preserving exact `vin`/`vout` order (BIP-69 DISABLED).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletRawTx {
    pub version: i32,
    pub inputs: Vec<WalletTxIn>,
    pub outputs: Vec<WalletTxOut>,
    pub locktime: u32,
}

impl WalletRawTx {
    pub fn serialize(&self, include_witness: bool) -> Vec<u8> {
        let wit = include_witness && self.inputs.iter().any(|i| !i.witness.is_empty());
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(&self.version.to_le_bytes());
        if wit {
            out.extend_from_slice(&[0x00, 0x01]);
        }
        push_varint(&mut out, self.inputs.len());
        for inp in &self.inputs {
            out.extend_from_slice(&inp.prev_txid_raw);
            out.extend_from_slice(&inp.prev_vout.to_le_bytes());
            push_varint(&mut out, inp.script_sig.len());
            out.extend_from_slice(&inp.script_sig);
            out.extend_from_slice(&inp.sequence.to_le_bytes());
        }
        push_varint(&mut out, self.outputs.len());
        for txo in &self.outputs {
            out.extend_from_slice(&txo.value_sats.to_le_bytes());
            push_varint(&mut out, txo.script_pubkey.len());
            out.extend_from_slice(&txo.script_pubkey);
        }
        if wit {
            for inp in &self.inputs {
                push_varint(&mut out, inp.witness.len());
                for item in &inp.witness {
                    push_varint(&mut out, item.len());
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

    pub fn txid_display(&self) -> [u8; 32] {
        let mut d = self.txid_raw();
        d.reverse();
        d
    }

    pub fn txid_display_hex(&self) -> String {
        hex_lower(&self.txid_display())
    }

    pub fn bip143_sighash_all(&self, vin: usize, script_code: &[u8], amount_sats: u64) -> [u8; 32] {
        let mut prevouts = Vec::with_capacity(self.inputs.len() * 36);
        let mut sequences = Vec::with_capacity(self.inputs.len() * 4);
        for inp in &self.inputs {
            prevouts.extend_from_slice(&inp.prev_txid_raw);
            prevouts.extend_from_slice(&inp.prev_vout.to_le_bytes());
            sequences.extend_from_slice(&inp.sequence.to_le_bytes());
        }
        let mut outs = Vec::new();
        for txo in &self.outputs {
            outs.extend_from_slice(&txo.value_sats.to_le_bytes());
            push_varint(&mut outs, txo.script_pubkey.len());
            outs.extend_from_slice(&txo.script_pubkey);
        }
        let hash_prevouts = double_sha256(&prevouts);
        let hash_sequence = double_sha256(&sequences);
        let hash_outputs = double_sha256(&outs);

        let inp = &self.inputs[vin];
        let mut pre = Vec::with_capacity(180 + script_code.len());
        pre.extend_from_slice(&self.version.to_le_bytes());
        pre.extend_from_slice(&hash_prevouts);
        pre.extend_from_slice(&hash_sequence);
        pre.extend_from_slice(&inp.prev_txid_raw);
        pre.extend_from_slice(&inp.prev_vout.to_le_bytes());
        push_varint(&mut pre, script_code.len());
        pre.extend_from_slice(script_code);
        pre.extend_from_slice(&amount_sats.to_le_bytes());
        pre.extend_from_slice(&inp.sequence.to_le_bytes());
        pre.extend_from_slice(&hash_outputs);
        pre.extend_from_slice(&self.locktime.to_le_bytes());
        pre.extend_from_slice(&u32::from(SIGHASH_ALL).to_le_bytes());
        double_sha256(&pre)
    }
}

pub fn build_op_return_script(payload: &[u8]) -> Result<Vec<u8>, WalletError> {
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.push(0x6a);
    if payload.len() < 76 {
        out.push(payload.len() as u8);
    } else if payload.len() <= 0xff {
        out.push(0x4c);
        out.push(payload.len() as u8);
    } else if payload.len() <= 0xffff {
        out.push(0x4d);
        out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    } else {
        return Err(WalletError::InvalidLayout("OP_RETURN exceeds 65535 bytes"));
    }
    out.extend_from_slice(payload);
    Ok(out)
}

pub fn build_p2wpkh_script_pubkey(pubkey33: &[u8; 33]) -> Vec<u8> {
    let h = hash160(pubkey33);
    let mut spk = Vec::with_capacity(22);
    spk.push(0x00);
    spk.push(20);
    spk.extend_from_slice(&h);
    spk
}

/// Derives the 33-byte compressed secp256k1 public key for a 32-byte private scalar.
pub fn derive_compressed_pubkey(privkey32: &[u8; 32]) -> Result<[u8; 33], WalletError> {
    Ok(scalar_mul_g_compressed(privkey32)?)
}

/// Signs a 32-byte sighash digest using deterministic RFC 6979 low-S ECDSA (`DER || SIGHASH_ALL`).
pub fn sign_digest_rfc6979_der_all(
    privkey32: &[u8; 32],
    digest32: &[u8; 32],
) -> Result<Vec<u8>, WalletError> {
    Ok(sign_ecdsa_rfc6979_low_s(privkey32, digest32)?)
}

pub fn build_p2wpkh_script_code(pubkey33: &[u8; 33]) -> [u8; 25] {
    let h = hash160(pubkey33);
    let mut code = [0u8; 25];
    code[0] = 0x76;
    code[1] = 0xa9;
    code[2] = 20;
    code[3..23].copy_from_slice(&h);
    code[23] = 0x88;
    code[24] = 0xac;
    code
}

/// Builds a canonical 2-of-2 P2WSH `(witness_script, script_pubkey)`.
pub fn build_2of2_p2wsh_scripts(pubkey_a: &[u8; 33], pubkey_b: &[u8; 33]) -> (Vec<u8>, Vec<u8>) {
    let mut ws = Vec::with_capacity(71);
    ws.push(0x52); // OP_2
    ws.push(33);
    ws.extend_from_slice(pubkey_a);
    ws.push(33);
    ws.extend_from_slice(pubkey_b);
    ws.push(0x52); // OP_2
    ws.push(0xae); // OP_CHECKMULTISIG
    let wsh = sha256(&ws);
    let mut spk = Vec::with_capacity(34);
    spk.push(0x00);
    spk.push(32);
    spk.extend_from_slice(&wsh);
    (ws, spk)
}

/// Signs a P2WPKH input (`vin`) using deterministic RFC 6979 low-S ECDSA (BIP-143).
pub fn sign_p2wpkh_input_bip143(
    tx: &mut WalletRawTx,
    vin: usize,
    privkey32: &[u8; 32],
    amount_sats: u64,
) -> Result<(), WalletError> {
    let pubkey = scalar_mul_g_compressed(privkey32)?;
    let script_code = build_p2wpkh_script_code(&pubkey);
    let digest = tx.bip143_sighash_all(vin, &script_code, amount_sats);
    let der_sig = sign_ecdsa_rfc6979_low_s(privkey32, &digest)?;
    tx.inputs[vin].script_sig.clear();
    tx.inputs[vin].witness = vec![der_sig, pubkey.to_vec()];
    Ok(())
}

/// Bilaterally co-signs a 2-of-2 P2WSH input (`vin`) using RFC 6979 low-S ECDSA (BIP-143).
pub fn sign_p2wsh_2of2_input_bip143(
    tx: &mut WalletRawTx,
    vin: usize,
    priv_a: &[u8; 32],
    priv_b: &[u8; 32],
    witness_script: &[u8],
    amount_sats: u64,
) -> Result<(), WalletError> {
    let digest = tx.bip143_sighash_all(vin, witness_script, amount_sats);
    let sig_a = sign_ecdsa_rfc6979_low_s(priv_a, &digest)?;
    let sig_b = sign_ecdsa_rfc6979_low_s(priv_b, &digest)?;
    tx.inputs[vin].script_sig.clear();
    tx.inputs[vin].witness = vec![Vec::new(), sig_a, sig_b, witness_script.to_vec()];
    Ok(())
}

/// Optional extra P2WPKH fee-funding input pinned strictly at `vin[1]`.
#[derive(Debug, Clone)]
pub struct ExtraFeeInput {
    pub outpoint: ParentOutpoint,
    pub amount_sats: u64,
    pub privkey32: [u8; 32],
}

/// Parameters for building a positional bare PQSB-Legacy `Commit` (`nVersion = 2`).
#[derive(Debug, Clone)]
pub struct PqsbCommitBuildSpec {
    pub v1_outpoint: ParentOutpoint,
    pub v1_sats: u64,
    pub extra_fee_input: Option<ExtraFeeInput>,
    pub channel_c1_p2wsh_script: Vec<u8>,
    pub channel_c1_sats: u64,
    pub v2_script_pubkey: Vec<u8>,
    /// Minimal anchor funded into `V_2` (defaults to `DEFAULT_PQSB_ANCHOR_SATS = 31_000`).
    pub v2_anchor_sats: u64,
    /// Keyed P2WPKH change script landing at `vout[2]` for excess BTC / CPFP.
    pub change_p2wpkh_script: Vec<u8>,
    pub fee_sats: u64,
    pub property_id: u32,
    pub amount_atoms: u128,
    pub pay_enabled: bool,
}

/// Builds an unsigned bare PQSB-Legacy `Commit` skeleton (`nVersion = 2`, BIP-69 DISABLED):
/// - `vin[0]` = authority UTXO `V_1` (`sequence = 0x80000000`, BIP-68 disabled)
/// - `vin[1]` = optional extra fee-funding UTXO
/// - `vout[0]` = `C_1` (2-of-2 P2WSH)
/// - `vout[1]` = fresh `V_2` bare PQSB-Legacy minimal `~31,000`-sat anchor
/// - `vout[2]` = keyed P2WPKH excess BTC change (when >= 546 sats) for CPFP
/// - tail `OP_RETURN` (`tl4...` minimal positional Commit, zero addresses, ZERO P2A!)
pub fn build_pqsb_commit_skeleton(
    spec: &PqsbCommitBuildSpec,
    v1_script_pubkey: &[u8],
) -> Result<(WalletRawTx, Option<u32>), WalletError> {
    if spec.channel_c1_p2wsh_script.len() != 34 || spec.channel_c1_p2wsh_script[..2] != [0x00, 32] {
        return Err(WalletError::InvalidLayout(
            "Commit vout[0] must be a 34-byte P2WSH scriptPubKey",
        ));
    }
    if spec.v2_script_pubkey == v1_script_pubkey {
        return Err(WalletError::OtsViolation(
            "Commit vout[1] V_2 must be distinct from vin[0] V_1".into(),
        ));
    }
    let total_in = spec
        .v1_sats
        .checked_add(spec.extra_fee_input.as_ref().map_or(0, |f| f.amount_sats))
        .ok_or(WalletError::InvalidLayout("input sum overflow"))?;
    let required = spec
        .channel_c1_sats
        .checked_add(spec.v2_anchor_sats)
        .and_then(|v| v.checked_add(spec.fee_sats))
        .ok_or(WalletError::InvalidLayout("output sum overflow"))?;
    if total_in < required {
        return Err(WalletError::InsufficientFunds {
            available: total_in,
            required,
        });
    }
    let change_sats = total_in - required;

    let mut inputs = vec![WalletTxIn {
        prev_txid_raw: spec.v1_outpoint.txid_raw,
        prev_vout: spec.v1_outpoint.vout,
        script_sig: Vec::new(),
        sequence: SEQ_BIP68_DISABLE,
        witness: Vec::new(),
    }];
    if let Some(ref fee_in) = spec.extra_fee_input {
        inputs.push(WalletTxIn {
            prev_txid_raw: fee_in.outpoint.txid_raw,
            prev_vout: fee_in.outpoint.vout,
            script_sig: Vec::new(),
            sequence: 0xffff_fffd,
            witness: Vec::new(),
        });
    }

    // BIP-69 sorting EXPLICITLY DISABLED: positional vout[0]=C_1, vout[1]=V_2, vout[2]=change.
    let mut outputs = vec![
        WalletTxOut {
            value_sats: spec.channel_c1_sats,
            script_pubkey: spec.channel_c1_p2wsh_script.clone(),
        },
        WalletTxOut {
            value_sats: spec.v2_anchor_sats,
            script_pubkey: spec.v2_script_pubkey.clone(),
        },
    ];
    let change_vout = if change_sats >= P2WPKH_DUST_THRESHOLD_SATS {
        let idx = outputs.len() as u32;
        outputs.push(WalletTxOut {
            value_sats: change_sats,
            script_pubkey: spec.change_p2wpkh_script.clone(),
        });
        Some(idx)
    } else {
        None
    };

    let op_ret_ascii =
        encode_positional_commit(spec.property_id, spec.amount_atoms, spec.pay_enabled);
    outputs.push(WalletTxOut {
        value_sats: 0,
        script_pubkey: build_op_return_script(op_ret_ascii.as_bytes())?,
    });

    Ok((
        WalletRawTx {
            version: PQSB_CUSTODY_TX_VERSION,
            inputs,
            outputs,
            locktime: 500_000_000,
        },
        change_vout,
    ))
}

/// Parameters for building a positional bare PQSB-Legacy `Withdraw` (`nVersion = 2`).
#[derive(Debug, Clone)]
pub struct PqsbWithdrawBuildSpec {
    pub v2_outpoint: ParentOutpoint,
    pub v2_sats: u64,
    pub extra_fee_input: Option<ExtraFeeInput>,
    pub v3_script_pubkey: Vec<u8>,
    pub v3_sats: u64,
    pub change_p2wpkh_script: Option<Vec<u8>>,
    pub fee_sats: u64,
    pub withdraw_all: bool,
    pub property_id: u32,
    pub amount_atoms: u128,
    pub column: ChannelSide,
}

/// Builds an unsigned bare PQSB-Legacy `Withdraw` skeleton (`nVersion = 2`, BIP-69 DISABLED):
/// - `vin[0]` = `column.withdraw_authority` (`V_2`, `sequence = 0x80000000`)
/// - `vin[1]` = optional extra fee-funding UTXO
/// - `vout[0]` = fresh bare PQSB-Legacy destination vault `V_3 != V_2`
/// - `vout[1]` = optional keyed P2WPKH change for CPFP
/// - tail `OP_RETURN` (`tll...` minimal positional Withdraw, zero addresses, ZERO P2A!)
pub fn build_pqsb_withdraw_skeleton(
    spec: &PqsbWithdrawBuildSpec,
    v2_script_pubkey: &[u8],
) -> Result<(WalletRawTx, Option<u32>), WalletError> {
    if spec.v3_script_pubkey == v2_script_pubkey {
        return Err(WalletError::OtsViolation(
            "Withdraw vout[0] V_3 must be distinct from vin[0] V_2".into(),
        ));
    }
    let total_in = spec
        .v2_sats
        .checked_add(spec.extra_fee_input.as_ref().map_or(0, |f| f.amount_sats))
        .ok_or(WalletError::InvalidLayout("input sum overflow"))?;
    let required = spec
        .v3_sats
        .checked_add(spec.fee_sats)
        .ok_or(WalletError::InvalidLayout("output sum overflow"))?;
    if total_in < required {
        return Err(WalletError::InsufficientFunds {
            available: total_in,
            required,
        });
    }
    let change_sats = total_in - required;

    let mut inputs = vec![WalletTxIn {
        prev_txid_raw: spec.v2_outpoint.txid_raw,
        prev_vout: spec.v2_outpoint.vout,
        script_sig: Vec::new(),
        sequence: SEQ_BIP68_DISABLE,
        witness: Vec::new(),
    }];
    if let Some(ref fee_in) = spec.extra_fee_input {
        inputs.push(WalletTxIn {
            prev_txid_raw: fee_in.outpoint.txid_raw,
            prev_vout: fee_in.outpoint.vout,
            script_sig: Vec::new(),
            sequence: 0xffff_fffd,
            witness: Vec::new(),
        });
    }

    let mut outputs = vec![WalletTxOut {
        value_sats: spec.v3_sats,
        script_pubkey: spec.v3_script_pubkey.clone(),
    }];
    let change_vout = match &spec.change_p2wpkh_script {
        Some(spk) if change_sats >= P2WPKH_DUST_THRESHOLD_SATS => {
            let idx = outputs.len() as u32;
            outputs.push(WalletTxOut {
                value_sats: change_sats,
                script_pubkey: spk.clone(),
            });
            Some(idx)
        }
        _ => None,
    };

    let op_ret_ascii = encode_positional_withdrawal(
        spec.withdraw_all,
        spec.property_id,
        spec.amount_atoms,
        spec.column,
    );
    outputs.push(WalletTxOut {
        value_sats: 0,
        script_pubkey: build_op_return_script(op_ret_ascii.as_bytes())?,
    });

    Ok((
        WalletRawTx {
            version: PQSB_CUSTODY_TX_VERSION,
            inputs,
            outputs,
            locktime: 500_000_000,
        },
        change_vout,
    ))
}

/// Builds and bilaterally co-signs a compact TRUC `nVersion = 3` 2-of-2 P2WSH
/// `C_i -> C_{i+1}` rollover with a tail BIP-433 P2A (`0x51024e73`) output.
/// Immediately self-verifies the signed transaction via `verify_bitcoin_native_two_of_two_input`.
#[allow(clippy::too_many_arguments)]
pub fn build_and_sign_truc_rollover_tx(
    funding_outpoint: ParentOutpoint,
    funding_sats: u64,
    raw_funding_tx: Option<&[u8]>,
    current_witness_script: &[u8],
    priv_a_current: &[u8; 32],
    priv_b_current: &[u8; 32],
    next_p2wsh_script_pubkey: &[u8],
    payload: &ChannelRolloverPayload,
    p2a_sats: u64,
    fee_sats: u64,
) -> Result<(WalletRawTx, Option<u32>), WalletError> {
    if next_p2wsh_script_pubkey.len() != 34 || next_p2wsh_script_pubkey[..2] != [0x00, 32] {
        return Err(WalletError::InvalidLayout(
            "Rollover vout[0] must be a 34-byte P2WSH scriptPubKey",
        ));
    }
    let deduct = p2a_sats
        .checked_add(fee_sats)
        .ok_or(WalletError::InvalidLayout("rollover fee overflow"))?;
    if funding_sats < deduct + P2WPKH_DUST_THRESHOLD_SATS {
        return Err(WalletError::InsufficientFunds {
            available: funding_sats,
            required: deduct + P2WPKH_DUST_THRESHOLD_SATS,
        });
    }
    let next_sats = funding_sats - deduct;
    let op_ret_ascii = encode_channel_rollover(payload)
        .map_err(|_| WalletError::InvalidLayout("invalid channel rollover payload"))?;

    let mut outputs = vec![
        WalletTxOut {
            value_sats: next_sats,
            script_pubkey: next_p2wsh_script_pubkey.to_vec(),
        },
        WalletTxOut {
            value_sats: 0,
            script_pubkey: build_op_return_script(op_ret_ascii.as_bytes())?,
        },
    ];
    let p2a_vout = if p2a_sats > 0 {
        let idx = outputs.len() as u32;
        outputs.push(WalletTxOut {
            value_sats: p2a_sats,
            script_pubkey: P2A_SCRIPT_PUBKEY.to_vec(),
        });
        Some(idx)
    } else {
        // Even 0-sat BIP-433 P2A is valid under Bitcoin Core v28+/v31 TRUC policy.
        let idx = outputs.len() as u32;
        outputs.push(WalletTxOut {
            value_sats: 0,
            script_pubkey: P2A_SCRIPT_PUBKEY.to_vec(),
        });
        Some(idx)
    };

    let mut tx = WalletRawTx {
        version: ROLLOVER_TRUC_TX_VERSION,
        inputs: vec![WalletTxIn {
            prev_txid_raw: funding_outpoint.txid_raw,
            prev_vout: funding_outpoint.vout,
            script_sig: Vec::new(),
            sequence: 0xffff_fffd,
            witness: Vec::new(),
        }],
        outputs,
        locktime: 0,
    };
    sign_p2wsh_2of2_input_bip143(
        &mut tx,
        0,
        priv_a_current,
        priv_b_current,
        current_witness_script,
        funding_sats,
    )?;

    if let Some(funding_bytes) = raw_funding_tx {
        let raw_signed = tx.serialize(true);
        verify_bitcoin_native_two_of_two_input(
            BITCOIN_TWO_OF_TWO_FLAGS,
            funding_bytes,
            funding_outpoint.vout,
            &raw_signed,
            0,
        )
        .map_err(|e| WalletError::LocalVerificationFailed(format!("P2WSH self-check: {e}")))?;
    }
    Ok((tx, p2a_vout))
}

/// Builds and signs an `nVersion = 2` CPFP child spending the keyed P2WPKH change
/// output (`vout[2]`) of a bare PQSB-Legacy Commit or Withdraw transaction.
pub fn build_and_sign_p2wpkh_cpfp_child(
    parent_change_outpoint: ParentOutpoint,
    parent_change_sats: u64,
    change_privkey32: &[u8; 32],
    sweep_script_pubkey: Vec<u8>,
    child_fee_sats: u64,
) -> Result<WalletRawTx, WalletError> {
    if parent_change_sats < child_fee_sats + P2WPKH_DUST_THRESHOLD_SATS {
        return Err(WalletError::InsufficientFunds {
            available: parent_change_sats,
            required: child_fee_sats + P2WPKH_DUST_THRESHOLD_SATS,
        });
    }
    let mut tx = WalletRawTx {
        version: PQSB_CUSTODY_TX_VERSION,
        inputs: vec![WalletTxIn {
            prev_txid_raw: parent_change_outpoint.txid_raw,
            prev_vout: parent_change_outpoint.vout,
            script_sig: Vec::new(),
            sequence: 0xffff_fffd,
            witness: Vec::new(),
        }],
        outputs: vec![WalletTxOut {
            value_sats: parent_change_sats - child_fee_sats,
            script_pubkey: sweep_script_pubkey,
        }],
        locktime: 0,
    };
    sign_p2wpkh_input_bip143(&mut tx, 0, change_privkey32, parent_change_sats)?;
    Ok(tx)
}

/// Builds and signs a TRUC `nVersion = 3` 1P1C CPFP child spending a rollover's
/// tail BIP-433 P2A (`0x51024e73`) output (anyone-can-spend empty witness!) plus
/// one P2WPKH fee input.
pub fn build_and_sign_truc_p2a_cpfp_child(
    p2a_outpoint: ParentOutpoint,
    p2a_sats: u64,
    fee_input: &ExtraFeeInput,
    change_script_pubkey: Vec<u8>,
    child_fee_sats: u64,
) -> Result<WalletRawTx, WalletError> {
    let total_in = p2a_sats
        .checked_add(fee_input.amount_sats)
        .ok_or(WalletError::InvalidLayout("P2A child input overflow"))?;
    if total_in < child_fee_sats + P2WPKH_DUST_THRESHOLD_SATS {
        return Err(WalletError::InsufficientFunds {
            available: total_in,
            required: child_fee_sats + P2WPKH_DUST_THRESHOLD_SATS,
        });
    }
    let mut tx = WalletRawTx {
        version: ROLLOVER_TRUC_TX_VERSION,
        inputs: vec![
            WalletTxIn {
                prev_txid_raw: p2a_outpoint.txid_raw,
                prev_vout: p2a_outpoint.vout,
                script_sig: Vec::new(),
                sequence: 0xffff_fffd,
                witness: Vec::new(), // P2A witness is empty
            },
            WalletTxIn {
                prev_txid_raw: fee_input.outpoint.txid_raw,
                prev_vout: fee_input.outpoint.vout,
                script_sig: Vec::new(),
                sequence: 0xffff_fffd,
                witness: Vec::new(),
            },
        ],
        outputs: vec![WalletTxOut {
            value_sats: total_in - child_fee_sats,
            script_pubkey: change_script_pubkey,
        }],
        locktime: 0,
    };
    sign_p2wpkh_input_bip143(&mut tx, 1, &fee_input.privkey32, fee_input.amount_sats)?;
    Ok(tx)
}

// ---------------------------------------------------------------------------
// Black-Box Espresso PQSB-Legacy Driver & HD Vault Queue
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedPqsbVault {
    pub index: u32,
    pub level: u16,
    pub d_lengths: [u8; 4],
    pub vault_id: PqsbVaultId,
    pub script_pubkey: Vec<u8>,
    pub cosig_pubkey: [u8; 33],
    pub op_count: usize,
    pub vault_file: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolvedPqsbWitness {
    pub sequence: u32,
    pub locktime: u32,
    pub script_sig: Vec<u8>,
    pub model_verdict: String,
    pub nonce_tries: u64,
    pub subset_tries: [u64; 3],
}

/// Abstract black-box driver for unmodified upstream `EspressoSystems/PQSB`
/// (`qsb2.legacy_four`).
pub trait PqsbBlackBoxDriver {
    fn derive_lock(
        &self,
        network: AdmissionNetwork,
        level: u16,
        d_override: Option<[u8; 4]>,
        seed_bytes: &[u8; 32],
        index: u32,
    ) -> Result<(Vec<u8>, Vec<u8>), WalletError>;

    fn solve_spend(
        &self,
        lock_secret_json: &[u8],
        unsigned_tx: &WalletRawTx,
    ) -> Result<SolvedPqsbWitness, WalletError>;
}

/// Production black-box subprocess driver invoking unmodified upstream
/// `EspressoSystems/PQSB` (`pqai-btc-everything/implementation-app/qsb2`) with
/// `Command::env_clear()` and stdin/stdout piping (ZERO plaintext `LOCK.json`
/// ever written to disk).
#[derive(Debug, Clone)]
pub struct EspressoSubprocessDriver {
    pub python_bin: String,
    pub pqsb_implementation_app_dir: PathBuf,
}

impl EspressoSubprocessDriver {
    pub fn new(python_bin: impl Into<String>, pqsb_implementation_app_dir: PathBuf) -> Self {
        Self {
            python_bin: python_bin.into(),
            pqsb_implementation_app_dir,
        }
    }

    fn run_bridge(&self, stdin_json: &str) -> Result<RpcValue, WalletError> {
        let mut cmd = Command::new(&self.python_bin);
        cmd.arg("-u")
            .arg("-c")
            .arg(ESPRESSO_BLACKBOX_BRIDGE_PY)
            .env_clear()
            .env("PYTHONPATH", &self.pqsb_implementation_app_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Forward ONLY safe runtime env vars; explicitly NEVER forward passphrases.
        for key in ["PATH", "SYSTEMROOT", "WINDIR", "TMPDIR", "TEMP", "TMP"] {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| WalletError::DriverFailed(format!("spawn python3 failed: {e}")))?;
        {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| WalletError::DriverFailed("missing child stdin".into()))?;
            stdin
                .write_all(stdin_json.as_bytes())
                .map_err(|e| WalletError::DriverFailed(format!("write stdin failed: {e}")))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|e| WalletError::DriverFailed(format!("wait child failed: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(WalletError::DriverFailed(format!(
                "upstream Espresso qsb2 bridge exited {}: {}",
                output.status,
                stderr.trim()
            )));
        }
        let stdout = core::str::from_utf8(&output.stdout).map_err(|_| {
            WalletError::DriverFailed("non-UTF8 stdout from Espresso bridge".into())
        })?;
        let line = stdout
            .lines()
            .rev()
            .find(|l| l.trim_start().starts_with('{'))
            .ok_or_else(|| WalletError::DriverFailed(format!("no JSON in stdout: {stdout}")))?;
        RpcValue::parse(line)
            .map_err(|e| WalletError::DriverFailed(format!("invalid JSON from bridge: {e:?}")))
    }
}

impl PqsbBlackBoxDriver for EspressoSubprocessDriver {
    fn derive_lock(
        &self,
        network: AdmissionNetwork,
        level: u16,
        d_override: Option<[u8; 4]>,
        seed_bytes: &[u8; 32],
        index: u32,
    ) -> Result<(Vec<u8>, Vec<u8>), WalletError> {
        let net_name = match network {
            AdmissionNetwork::Mainnet => "main",
            AdmissionNetwork::Testnet => "test",
            AdmissionNetwork::Regtest => "regtest",
        };
        let d_json = match d_override {
            Some([d0, d1, d2, d3]) => format!("[{d0},{d1},{d2},{d3}]"),
            None => "null".to_owned(),
        };
        let req = format!(
            "{{\"op\":\"derive\",\"network\":\"{net_name}\",\"level\":{level},\"d_override\":{d_json},\"seed_hex\":\"{}\",\"index\":{index}}}",
            hex_lower(seed_bytes)
        );
        let resp = self.run_bridge(&req)?;
        let script_hex = resp
            .field("script_hex")
            .map_err(|_| WalletError::DriverFailed("missing script_hex".into()))?
            .ok_or_else(|| WalletError::DriverFailed("null script_hex".into()))?
            .as_string()
            .map_err(|_| WalletError::DriverFailed("bad script_hex".into()))?;
        let lock_val = resp
            .field("lock")
            .map_err(|_| WalletError::DriverFailed("missing lock".into()))?
            .ok_or_else(|| WalletError::DriverFailed("null lock".into()))?;
        let script_bytes = decode_hex(&script_hex)?;
        let lock_json_bytes = lock_val.as_json().as_bytes().to_vec();
        Ok((script_bytes, lock_json_bytes))
    }

    fn solve_spend(
        &self,
        lock_secret_json: &[u8],
        unsigned_tx: &WalletRawTx,
    ) -> Result<SolvedPqsbWitness, WalletError> {
        let lock_str = core::str::from_utf8(lock_secret_json)
            .map_err(|_| WalletError::DriverFailed("lock JSON is not UTF-8".into()))?;
        let unsigned_hex = hex_lower(&unsigned_tx.serialize(false));
        let req = format!(
            "{{\"op\":\"solve\",\"lock\":{lock_str},\"unsigned_tx_hex\":\"{unsigned_hex}\"}}"
        );
        let resp = self.run_bridge(&req)?;
        let seq = json_u64(&resp, "sequence")? as u32;
        let locktime = json_u64(&resp, "locktime")? as u32;
        let script_sig_hex = resp
            .field("script_sig_hex")
            .map_err(|_| WalletError::DriverFailed("missing script_sig_hex".into()))?
            .ok_or_else(|| WalletError::DriverFailed("null script_sig_hex".into()))?
            .as_string()
            .map_err(|_| WalletError::DriverFailed("bad script_sig_hex".into()))?;
        let model_verdict = resp
            .field("model_verdict")
            .map_err(|_| WalletError::DriverFailed("missing model_verdict".into()))?
            .ok_or_else(|| WalletError::DriverFailed("null model_verdict".into()))?
            .as_string()
            .map_err(|_| WalletError::DriverFailed("bad model_verdict".into()))?;
        let nonce_tries = json_u64(&resp, "nonce_tries").unwrap_or(0);
        let sub0 = json_u64(&resp, "subset_tries_0").unwrap_or(0);
        let sub1 = json_u64(&resp, "subset_tries_1").unwrap_or(0);
        let sub2 = json_u64(&resp, "subset_tries_2").unwrap_or(0);
        Ok(SolvedPqsbWitness {
            sequence: seq,
            locktime,
            script_sig: decode_hex(&script_sig_hex)?,
            model_verdict,
            nonce_tries,
            subset_tries: [sub0, sub1, sub2],
        })
    }
}

/// Read-only Python bridge invoking unmodified upstream `qsb2.legacy_four`,
/// `qsb2.legacy`, `qsb2.tx`, and `qsb2.model` over stdin/stdout (zero plaintext files on disk).
const ESPRESSO_BLACKBOX_BRIDGE_PY: &str = r#"
import hashlib, hmac, json, multiprocessing, os, struct, sys, time
from qsb2 import ecc, legacy as ls, legacy_four, model, predicate as pr, script as sc, tx as qtx

class _DetStream:
    def __init__(self, seed, info):
        prk = hmac.new(b"TL-PQSB-HD-VAULT-SALT-V1", seed, hashlib.sha256).digest()
        self._key = hmac.new(prk, info + b"\x01", hashlib.sha256).digest()
        self._ctr = 0
        self._buf = bytearray()
    def _refill(self):
        self._ctr += 1
        self._buf.extend(hmac.new(self._key, self._ctr.to_bytes(8, "big"), hashlib.sha256).digest())
    def read(self, n):
        while len(self._buf) < n:
            self._refill()
        out = bytes(self._buf[:n])
        del self._buf[:n]
        return out
    def randbelow(self, upper):
        nb = (upper.bit_length() + 7) // 8
        mask = (1 << upper.bit_length()) - 1
        while True:
            cand = int.from_bytes(self.read(nb), "big") & mask
            if cand < upper:
                return cand
    def shuffle(self, seq):
        for i in range(len(seq) - 1, 0, -1):
            j = self.randbelow(i + 1)
            seq[i], seq[j] = seq[j], seq[i]

class _V2Pre:
    """Exact Bitcoin Legacy SIGHASH_ALL preimage supporting nVersion=2 and optional extra inputs."""
    def __init__(self, tx_obj):
        self.head = struct.pack("<i", tx_obj.version) + qtx.varint(len(tx_obj.inputs)) + tx_obj.inputs[0].outpoint()
        extra_ins = b"".join(inp.outpoint() + b"\x00" + struct.pack("<I", inp.sequence) for inp in tx_obj.inputs[1:])
        self.outs = extra_ins + qtx.varint(len(tx_obj.outputs)) + tx_obj.outputs_bytes()
    def prefix(self, code_len):
        return self.head + qtx.varint(code_len)
    def state(self, code_len):
        return hashlib.sha256(self.prefix(code_len))
    def tail(self, seq, locktime):
        return struct.pack("<I", seq) + self.outs + struct.pack("<II", locktime, 1)

def do_derive(req):
    net = req["network"]
    level = int(req["level"])
    d_ovr = req.get("d_override")
    seed = bytes.fromhex(req["seed_hex"])
    idx = int(req["index"])
    default_d, t, K, Ns = legacy_four.LEVELS[level]
    D = tuple(d_ovr) if d_ovr is not None else default_d
    if net == "main" and D != default_d:
        raise ValueError("custom D forbidden on mainnet")
    info = f"TL-PQSB-LEGACY-FOUR-V1|{net}|level={level}|D={','.join(map(str,D))}|idx={idx}".encode("ascii")
    st = _DetStream(seed, info)
    L = pr.bounds(max(D))[1]
    lo, hi = L + 1, (ecc.N - 1) // 2 - L
    seen, vectors = set(), []
    for n_cnt in Ns:
        width = (hi - lo + 1) // n_cnt
        cells = list(range(n_cnt))
        st.shuffle(cells)
        vec = []
        for c in cells:
            while True:
                s = lo + c * width + st.randbelow(width - 2 * L - 1)
                h = hashlib.sha1(ecc.der(pr.r, s)).digest()
                if not sc.is_strict_der(h) and h not in seen:
                    break
            seen.add(h)
            vec.append(s)
        vectors.append(vec)
    xs = []
    while len(xs) < K:
        x = st.read(32)
        c = sc.hash160(hashlib.sha256(x).digest())
        if not sc.is_strict_der(c) and c not in seen:
            xs.append(x)
            seen.add(c)
    cosig_key = 1 + st.randbelow(ecc.N - 1)
    lock = legacy_four.Lock(D, t, vectors, xs, cosig_key)
    doc = legacy_four.to_json(lock, net)
    print(json.dumps({"script_hex": lock.script.hex(), "lock": doc}))

def do_solve(req):
    lock = legacy_four.from_json(req["lock"])
    tx_obj = qtx.parse_tx(bytes.fromhex(req["unsigned_tx_hex"]))
    if tx_obj.version != 2:
        raise ValueError(f"bare PQSB spend requires nVersion=2, got {tx_obj.version}")
    pre = _V2Pre(tx_obj)
    codeX = sc.strip_separators(lock.script)
    codeY = sc.strip_separators(lock.script[lock.seps[0][1]:])
    hX = pre.prefix(len(codeX)) + codeX
    hY = pre.prefix(len(codeY)) + codeY
    keys, meta = lock.table(0)
    workers = max(1, min(os.cpu_count() or 1, 8))
    chunk = legacy_four.nonce_round(lock, workers)
    ctx = multiprocessing.get_context("fork" if "fork" in multiprocessing.get_all_start_methods() else "spawn")
    seq0 = qtx.SEQ_NO_RELATIVE
    locktime = tx_obj.locktime or 500_000_000
    nonce_tries = 0
    sub_tries = [0, 0, 0]
    nonce_pool = ctx.Pool(workers, ls._init, ({"hX": hX, "hY": hY, "D0": lock.D[0], "outs": pre.outs, "keys": keys, "meta": meta},))
    try:
        while True:
            best = None
            while best is None:
                for sq, hit, tries in nonce_pool.map(ls._search_nonce, [(seq0 + w, workers, chunk, locktime) for w in range(workers)]):
                    nonce_tries += tries
                    if sq is not None and (best is None or sq < best[0]):
                        best = (sq, hit)
                seq0 += workers * chunk
                if seq0 >= 0xfffffff0:
                    seq0, locktime = qtx.SEQ_NO_RELATIVE, locktime + 1
            seq, (j0, _) = best
            tl = pre.tail(seq, locktime)
            picks, subs, taken = [j0], [], set()
            for i in (1, 2, 3):
                q = legacy_four._subset_state(lock, i, pre, tl, taken)
                found = None
                with ctx.Pool(workers, ls._init, ({"sub": {i: q}},)) as pool:
                    for got, tries in pool.imap_unordered(ls._search_subset, [(i, c0) for c0 in range(len(q["pos"]) - q["picks"] + 1)]):
                        sub_tries[i - 1] += tries
                        if got and found is None:
                            found = got
                            pool.terminate()
                            break
                if found is None:
                    break
                subs.append(sorted(found[0]))
                picks.append(found[1][0])
                taken |= set(found[0])
            if len(subs) == 3:
                break
            seq0 = seq + 1
    finally:
        nonce_pool.terminate()
    tx_obj.locktime = locktime
    tx_obj.inputs[0].sequence = seq
    sol = {"pick": picks, "subs": subs}
    script_sig = lock.script_sig(tx_obj, sol)
    tx_obj.inputs[0].script_sig = script_sig
    stack = [sc.push_value(o, it) for o, it in sc.parse(script_sig)]
    ok, why, _peak = model.run(lock.script, stack, tx_obj, 0)
    if not ok:
        raise RuntimeError(f"upstream qsb2.model rejected spend: {why}")
    print(json.dumps({
        "sequence": seq,
        "locktime": locktime,
        "script_sig_hex": script_sig.hex(),
        "model_verdict": why,
        "nonce_tries": nonce_tries,
        "subset_tries_0": sub_tries[0],
        "subset_tries_1": sub_tries[1],
        "subset_tries_2": sub_tries[2],
    }))

req = json.loads(sys.stdin.read())
if req["op"] == "derive":
    do_derive(req)
elif req["op"] == "solve":
    do_solve(req)
else:
    raise ValueError("unknown op")
"#;

/// Pure-Rust HD PQSB-Legacy Vault Queue managing encrypted vault derivation,
/// pre-derived reserve vaults (`V_1, V_2, V_3, ...`), and OTS-locked black-box
/// Espresso signing.
pub struct PqsbHdVaultQueue<D: PqsbBlackBoxDriver> {
    vault_dir: PathBuf,
    network: AdmissionNetwork,
    level: u16,
    d_override: Option<[u8; 4]>,
    pbkdf2_iters: u32,
    driver: D,
    ots_lock: OtsSpendLock,
    allocated_vaults: BTreeSet<[u8; 32]>,
    derived: BTreeMap<u32, DerivedPqsbVault>,
    next_index: u32,
    nonce_counter: u64,
}

impl<D: PqsbBlackBoxDriver> PqsbHdVaultQueue<D> {
    pub fn new(
        vault_dir: PathBuf,
        network: AdmissionNetwork,
        level: u16,
        d_override: Option<[u8; 4]>,
        pbkdf2_iters: u32,
        driver: D,
    ) -> Result<Self, WalletError> {
        if level != 124 && level != 132 {
            return Err(WalletError::InvalidLayout(
                "only unmodified Espresso PQSB-Legacy Level 124 or 132 is supported",
            ));
        }
        if network == AdmissionNetwork::Mainnet && d_override.is_some() {
            return Err(WalletError::InvalidLayout(
                "custom D lengths are prohibited on Bitcoin Mainnet",
            ));
        }
        fs::create_dir_all(&vault_dir).map_err(|e| WalletError::Io(e.to_string()))?;
        let ots_lock = OtsSpendLock::open(vault_dir.join("ots_spend_lock.ledger"))?;
        let alloc_path = vault_dir.join("allocated_vaults.ledger");
        let mut allocated_vaults = BTreeSet::new();
        if alloc_path.exists() {
            let raw =
                fs::read_to_string(&alloc_path).map_err(|e| WalletError::Io(e.to_string()))?;
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                allocated_vaults.insert(parse_hex32(trimmed)?);
            }
        }
        Ok(Self {
            vault_dir,
            network,
            level,
            d_override,
            pbkdf2_iters,
            driver,
            ots_lock,
            allocated_vaults,
            derived: BTreeMap::new(),
            next_index: 0,
            nonce_counter: 1,
        })
    }

    fn allocated_ledger_path(&self) -> PathBuf {
        self.vault_dir.join("allocated_vaults.ledger")
    }

    /// Marks a vault digest as allocated as a receiving address (persisted atomically)
    /// so `next_fresh_vault` never assigns the same single-use OTS scriptPubKey twice.
    pub fn mark_vault_allocated(&mut self, vault_digest: [u8; 32]) -> Result<(), WalletError> {
        if self.allocated_vaults.insert(vault_digest) {
            let mut out = String::new();
            for d in &self.allocated_vaults {
                out.push_str(&hex_lower(d));
                out.push('\n');
            }
            atomic_write_private(&self.allocated_ledger_path(), out.as_bytes())?;
        }
        Ok(())
    }

    pub fn is_vault_allocated(&self, vault_digest: &[u8; 32]) -> bool {
        self.allocated_vaults.contains(vault_digest)
    }

    pub fn ots_lock(&self) -> &OtsSpendLock {
        &self.ots_lock
    }

    pub fn ots_lock_mut(&mut self) -> &mut OtsSpendLock {
        &mut self.ots_lock
    }

    fn seed_path(&self) -> PathBuf {
        self.vault_dir.join("hd_master_seed.tlpqv2")
    }

    fn vault_path(&self, index: u32) -> PathBuf {
        self.vault_dir.join(format!("v{index:04}.tlpqv2"))
    }

    fn next_salt_nonce(&mut self, domain: &[u8]) -> ([u8; 16], [u8; 12]) {
        self.nonce_counter = self.nonce_counter.wrapping_add(1);
        let mut material = Vec::with_capacity(domain.len() + 24);
        material.extend_from_slice(domain);
        material.extend_from_slice(&self.nonce_counter.to_le_bytes());
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0u128, |d| d.as_nanos());
        material.extend_from_slice(&nanos.to_le_bytes());
        let digest = sha256(&material);
        let mut salt = [0u8; 16];
        let mut nonce = [0u8; 12];
        salt.copy_from_slice(&digest[..16]);
        nonce.copy_from_slice(&digest[16..28]);
        (salt, nonce)
    }

    /// Initializes and encrypts the 32-byte HD master seed at rest (`TLPQV002`).
    pub fn initialize_seed(
        &mut self,
        master_seed: [u8; 32],
        passphrase: &[u8],
    ) -> Result<PathBuf, WalletError> {
        let path = self.seed_path();
        if path.exists() {
            return Err(WalletError::VaultEnvelopeInvalid(
                "HD master seed already exists",
            ));
        }
        let fp = sha256(&[b"TL-PQSB-SEED-FP".as_slice(), &master_seed].concat());
        let binding = VaultBinding {
            network: self.network,
            vault_id: format!("hdseed_{}", hex_lower(&fp)),
            derivation_index: 0,
            kind: "pqsb-hd-seed".to_owned(),
        };
        let (salt, nonce) = self.next_salt_nonce(b"seed-init");
        let sealed = seal_vault_v2(
            &master_seed,
            passphrase,
            &binding,
            salt,
            nonce,
            self.pbkdf2_iters,
        )?;
        atomic_write_private(&path, &sealed)?;
        Ok(path)
    }

    fn load_master_seed(&self, passphrase: &[u8]) -> Result<ZeroizingBytes, WalletError> {
        let raw = fs::read(self.seed_path()).map_err(|e| WalletError::Io(e.to_string()))?;
        let (_binding, plain) = unseal_vault_v2(
            &raw,
            passphrase,
            Some(self.network),
            None,
            self.pbkdf2_iters.min(MIN_PRODUCTION_PBKDF2_ITERS),
        )?;
        if plain.as_slice().len() != 32 {
            return Err(WalletError::VaultEnvelopeInvalid("seed length != 32"));
        }
        Ok(plain)
    }

    /// Deterministically derives vault `V_{index}` via unmodified Espresso `qsb2`
    /// and seals its secret lock JSON immediately into an encrypted `TLPQV002` file.
    pub fn derive_vault(
        &mut self,
        index: u32,
        passphrase: &[u8],
    ) -> Result<DerivedPqsbVault, WalletError> {
        let seed_buf = self.load_master_seed(passphrase)?;
        let info = format!(
            "TL-PQSB-HD-V1|{}|level={}|idx={index}",
            network_label(self.network),
            self.level
        );
        let child_vec = hkdf_sha256(
            b"TL-PQSB-CHILD-SALT",
            seed_buf.as_slice(),
            info.as_bytes(),
            32,
        )?;
        drop(seed_buf);
        let mut child_seed: [u8; 32] = child_vec.try_into().expect("32-byte child seed");
        let res = self.driver.derive_lock(
            self.network,
            self.level,
            self.d_override,
            &child_seed,
            index,
        );
        zeroize_bytes(&mut child_seed);
        let (script_pubkey, mut lock_json_bytes) = res?;

        let script_info =
            inspect_bare_pqsb_legacy_script_for_network(self.network, &script_pubkey)?;
        let vault_id = PqsbVaultId::from_bare_script_for_network(self.network, &script_pubkey)?;

        let binding = VaultBinding {
            network: self.network,
            vault_id: vault_id.as_str().to_owned(),
            derivation_index: index,
            kind: "pqsb-legacy-vault".to_owned(),
        };
        let (salt, nonce) = self.next_salt_nonce(vault_id.as_str().as_bytes());
        let sealed = seal_vault_v2(
            &lock_json_bytes,
            passphrase,
            &binding,
            salt,
            nonce,
            self.pbkdf2_iters,
        )?;
        zeroize_bytes(&mut lock_json_bytes);

        let vpath = self.vault_path(index);
        atomic_write_private(&vpath, &sealed)?;

        let record = DerivedPqsbVault {
            index,
            level: self.level,
            d_lengths: script_info.d_lengths,
            vault_id,
            script_pubkey,
            cosig_pubkey: script_info.cosig_pubkey,
            op_count: script_info.op_count,
            vault_file: vpath,
        };
        self.derived.insert(index, record.clone());
        if index >= self.next_index {
            self.next_index = index.saturating_add(1);
        }
        Ok(record)
    }

    /// Pre-derives at least `min_ready` fresh unallocated & unconsumed PQSB-Legacy vaults in the queue.
    pub fn ensure_pre_derived_reserve(
        &mut self,
        passphrase: &[u8],
        min_ready: usize,
    ) -> Result<Vec<DerivedPqsbVault>, WalletError> {
        let mut ready: Vec<DerivedPqsbVault> = self
            .derived
            .values()
            .filter(|v| {
                let d = v.vault_id.digest();
                !self.ots_lock.is_vault_consumed(&d) && !self.allocated_vaults.contains(&d)
            })
            .cloned()
            .collect();
        while ready.len() < min_ready {
            let idx = self.next_index;
            let v = self.derive_vault(idx, passphrase)?;
            let d = v.vault_id.digest();
            if !self.ots_lock.is_vault_consumed(&d) && !self.allocated_vaults.contains(&d) {
                ready.push(v);
            }
        }
        Ok(ready)
    }

    /// Pulls and permanently allocates the next fresh unconsumed vault excluding
    /// `exclude_digests`, replenishing the reserve queue so no OTS vault is ever
    /// handed out twice as a receiving destination.
    pub fn next_fresh_vault(
        &mut self,
        passphrase: &[u8],
        exclude_digests: &[[u8; 32]],
    ) -> Result<DerivedPqsbVault, WalletError> {
        let ready = self.ensure_pre_derived_reserve(passphrase, exclude_digests.len() + 2)?;
        for v in ready {
            let d = v.vault_id.digest();
            if !exclude_digests.contains(&d)
                && !self.ots_lock.is_vault_consumed(&d)
                && !self.allocated_vaults.contains(&d)
            {
                self.mark_vault_allocated(d)?;
                return Ok(v);
            }
        }
        let idx = self.next_index;
        let v = self.derive_vault(idx, passphrase)?;
        self.mark_vault_allocated(v.vault_id.digest())?;
        Ok(v)
    }

    /// Signs a single-use bare PQSB-Legacy transaction (`nVersion = 2`) by:
    /// 1. Verifying no output reuses the spent vault's scriptPubKey (`V_2 != V_1`, `V_3 != V_2`).
    /// 2. Atomically reserving the OTS slot in `self.ots_lock` BEFORE invoking the solver.
    /// 3. Decrypting the vault in memory (zeroized on drop) and piping it over stdin to the
    ///    unmodified upstream Espresso black-box driver (zero plaintext disk files).
    /// 4. Signing optional extra P2WPKH fee input `vin[1]` in pure Rust (BIP-143).
    /// 5. Verifying `nVersion == 2`, `sequence & 0x80000000 != 0`, and `verify_bare_pqsb_legacy_cosig`.
    /// 6. Recording `Signed` in `self.ots_lock`.
    pub fn sign_single_use_pqsb_tx(
        &mut self,
        vault: &DerivedPqsbVault,
        mut unsigned_tx: WalletRawTx,
        extra_fee_input: Option<&ExtraFeeInput>,
        passphrase: &[u8],
        purpose: &str,
    ) -> Result<(WalletRawTx, SolvedPqsbWitness), WalletError> {
        if unsigned_tx.version != PQSB_CUSTODY_TX_VERSION {
            return Err(WalletError::InvalidLayout(
                "bare PQSB-Legacy spend MUST use nVersion = 2",
            ));
        }
        if unsigned_tx.inputs.is_empty() {
            return Err(WalletError::InvalidLayout("spend has no inputs"));
        }
        for txo in &unsigned_tx.outputs {
            if txo.script_pubkey == vault.script_pubkey {
                return Err(WalletError::OtsViolation(format!(
                    "output reuses spent PQSB vault {}",
                    vault.vault_id.as_str()
                )));
            }
        }
        let outpoint = ParentOutpoint {
            txid_raw: unsigned_tx.inputs[0].prev_txid_raw,
            vout: unsigned_tx.inputs[0].prev_vout,
        };
        let mut dest_bytes = Vec::new();
        for txo in &unsigned_tx.outputs {
            dest_bytes.extend_from_slice(&txo.value_sats.to_le_bytes());
            dest_bytes.extend_from_slice(&txo.script_pubkey);
        }
        let dest_digest = sha256(&dest_bytes);

        // ATOMIC OTS LOCK RESERVATION BEFORE SOLVER INVOCATION
        self.mark_vault_allocated(vault.vault_id.digest())?;
        self.ots_lock.reserve_before_solve(
            vault.vault_id.digest(),
            outpoint,
            purpose,
            dest_digest,
        )?;

        let sealed = fs::read(&vault.vault_file).map_err(|e| WalletError::Io(e.to_string()))?;
        let (_binding, lock_plain) = unseal_vault_v2(
            &sealed,
            passphrase,
            Some(self.network),
            Some(vault.vault_id.as_str()),
            self.pbkdf2_iters.min(MIN_PRODUCTION_PBKDF2_ITERS),
        )?;

        let solved = self
            .driver
            .solve_spend(lock_plain.as_slice(), &unsigned_tx)?;
        drop(lock_plain);

        if (solved.sequence & SEQ_BIP68_DISABLE) == 0 {
            return Err(WalletError::LocalVerificationFailed(
                "solver returned nSequence without BIP-68 disable bit 31".into(),
            ));
        }
        unsigned_tx.inputs[0].sequence = solved.sequence;
        unsigned_tx.inputs[0].script_sig = solved.script_sig.clone();
        unsigned_tx.locktime = solved.locktime;

        // If an extra P2WPKH fee input is pinned at vin[1], sign it now via BIP-143.
        // Its SegWit witness does NOT affect vin[0]'s legacy SIGHASH_ALL digest.
        if let Some(fee_in) = extra_fee_input {
            if unsigned_tx.inputs.len() < 2 {
                return Err(WalletError::InvalidLayout(
                    "extra_fee_input supplied but tx has no vin[1]",
                ));
            }
            sign_p2wpkh_input_bip143(&mut unsigned_tx, 1, &fee_in.privkey32, fee_in.amount_sats)?;
        }

        let raw_final = unsigned_tx.serialize(true);
        let verified = verify_bare_pqsb_legacy_cosig_for_network(
            self.network,
            &raw_final,
            0,
            &vault.script_pubkey,
        )?;
        if verified.vault_id != vault.vault_id {
            return Err(WalletError::LocalVerificationFailed(
                "verified cosig vault_id mismatch".into(),
            ));
        }

        self.ots_lock.mark_signed(
            vault.vault_id.digest(),
            outpoint,
            unsigned_tx.txid_display(),
            sha256(&raw_final),
        )?;
        Ok((unsigned_tx, solved))
    }
}

// ---------------------------------------------------------------------------
// Utility Helpers
// ---------------------------------------------------------------------------

fn network_label(network: AdmissionNetwork) -> &'static str {
    match network {
        AdmissionNetwork::Mainnet => "mainnet",
        AdmissionNetwork::Testnet => "testnet",
        AdmissionNetwork::Regtest => "regtest",
    }
}

fn network_tag(network: AdmissionNetwork) -> u8 {
    match network {
        AdmissionNetwork::Mainnet => 1,
        AdmissionNetwork::Testnet => 2,
        AdmissionNetwork::Regtest => 3,
    }
}

fn network_from_tag(tag: u8) -> Result<AdmissionNetwork, WalletError> {
    match tag {
        1 => Ok(AdmissionNetwork::Mainnet),
        2 => Ok(AdmissionNetwork::Testnet),
        3 => Ok(AdmissionNetwork::Regtest),
        _ => Err(WalletError::VaultEnvelopeInvalid("invalid network tag")),
    }
}

fn push_varint(out: &mut Vec<u8>, value: usize) {
    if value < 0xfd {
        out.push(value as u8);
    } else if value <= 0xffff {
        out.push(0xfd);
        out.extend_from_slice(&(value as u16).to_le_bytes());
    } else {
        out.push(0xfe);
        out.extend_from_slice(&(value as u32).to_le_bytes());
    }
}

fn decode_hex(s: &str) -> Result<Vec<u8>, WalletError> {
    let clean = s.trim();
    if !clean.len().is_multiple_of(2) {
        return Err(WalletError::DriverFailed("odd hex string".into()));
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for pair in clean.as_bytes().chunks_exact(2) {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| WalletError::DriverFailed("bad hex char".into()))?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| WalletError::DriverFailed("bad hex char".into()))?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

fn parse_hex32(s: &str) -> Result<[u8; 32], WalletError> {
    let bytes = decode_hex(s)?;
    bytes
        .try_into()
        .map_err(|_| WalletError::VaultEnvelopeInvalid("expected 32-byte hex"))
}

fn json_u64(val: &RpcValue, key: &str) -> Result<u64, WalletError> {
    let f = val
        .field(key)
        .map_err(|_| WalletError::DriverFailed(format!("bad json field {key}")))?
        .ok_or_else(|| WalletError::DriverFailed(format!("missing json field {key}")))?;
    f.as_json()
        .trim()
        .parse::<u64>()
        .map_err(|_| WalletError::DriverFailed(format!("non-u64 field {key}")))
}

fn atomic_write_private(path: &Path, bytes: &[u8]) -> Result<(), WalletError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| WalletError::Io(e.to_string()))?;
    }
    let tmp_name = format!(
        ".{}.tmp",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("vault")
    );
    let tmp_path = path.with_file_name(tmp_name);
    {
        let mut f = fs::File::create(&tmp_path).map_err(|e| WalletError::Io(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        f.write_all(bytes)
            .map_err(|e| WalletError::Io(e.to_string()))?;
        f.sync_all().map_err(|e| WalletError::Io(e.to_string()))?;
    }
    fs::rename(&tmp_path, path).map_err(|e| WalletError::Io(e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}
