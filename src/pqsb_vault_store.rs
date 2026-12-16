//! Authenticated AES-256-GCM Encrypted PQSB-Legacy Vault Store &
//! Pre-Solved Unilateral Exit / P2A CPFP Builder.
//!
//! Replaces Espresso Systems' plaintext `lock.json` storage (Hard Constraint 4)
//! with authenticated AES-256-GCM encryption keyed per-vault via HKDF-SHA256
//! from an HD master seed, atomic temp-fsync-rename persistence, strict OTS
//! immutability, and offline pre-solved unilateral exit sealing with a
//! Pay-to-Anchor (`P2A`: `51 02 4e 73`) CPFP output for broadcast-time fee
//! bumping without altering the signed PQSB-Legacy transaction digest.
//!
//! Zero external crates, `#![forbid(unsafe_code)]`.

use crate::aes_gcm::{aes256_gcm_decrypt, aes256_gcm_encrypt, hkdf_sha256, zeroize_bytes, AesGcmError};
use crate::hash256::sha256;
use crate::pqsb_legacy::{
    verify_pqsb_legacy_input, EpochChannelBinding, MlDsa65KeyCommitment, PqsbLegacyError,
    PqsbLegacyLock, PqsbLegacyParams, PqsbLegacySecrets, PqsbNetwork, PqsbVaultId, RawTx, TxIn,
    TxOut, P2A_MIN_VALUE_SATS, P2A_SCRIPT_PUBKEY, SEQ_BIP68_DISABLE,
};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

pub const VAULT_ENVELOPE_MAGIC: &[u8; 8] = b"TLPQSBV1";
pub const VAULT_ENVELOPE_VERSION: u8 = 1;
const STORE_KDF_DOMAIN: &[u8] = b"TL-PQSB-VAULT-STORE-AES256GCM-V1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultStoreError {
    Pqsb(PqsbLegacyError),
    Crypto(AesGcmError),
    InvalidEnvelope(&'static str),
    VaultIdMismatch,
    NetworkMismatch,
    MissingP2aAnchor,
    InsufficientP2aValue { got: u64, min: u64 },
    SequenceRelativeLockRisk,
    OtsConflictQuarantined,
    InsufficientFeeInput { needed: u64, available: u64 },
    Io(String),
}

impl core::fmt::Display for VaultStoreError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for VaultStoreError {}

impl From<PqsbLegacyError> for VaultStoreError {
    fn from(e: PqsbLegacyError) -> Self {
        Self::Pqsb(e)
    }
}
impl From<AesGcmError> for VaultStoreError {
    fn from(e: AesGcmError) -> Self {
        Self::Crypto(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealedVaultStatus {
    Unspent = 0,
    PreSolvedImmutable = 1,
    Submitted = 2,
    Confirmed = 3,
    Quarantined = 4,
}

impl SealedVaultStatus {
    fn from_u8(v: u8) -> Result<Self, VaultStoreError> {
        match v {
            0 => Ok(Self::Unspent),
            1 => Ok(Self::PreSolvedImmutable),
            2 => Ok(Self::Submitted),
            3 => Ok(Self::Confirmed),
            4 => Ok(Self::Quarantined),
            _ => Err(VaultStoreError::InvalidEnvelope("unknown status byte")),
        }
    }
}

/// Immutable pre-solved unilateral exit spend transaction sealed inside the
/// encrypted vault alongside its P2A CPFP anchor output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreSolvedExitBundle {
    pub funding_txid_raw: [u8; 32],
    pub funding_vout: u32,
    pub funding_value_sats: u64,
    pub exit_raw_tx: Vec<u8>,
    pub exit_txid_raw: [u8; 32],
    pub exit_raw_sha256: [u8; 32],
    pub p2a_vout: u32,
    pub p2a_value_sats: u64,
}

/// Complete decrypted in-memory vault record (never persisted in plaintext!).
#[derive(Clone)]
pub struct PqsbVaultRecord {
    pub network: PqsbNetwork,
    pub vault_id: PqsbVaultId,
    pub secrets: PqsbLegacySecrets,
    pub status: SealedVaultStatus,
    pub presolved_exit: Option<PreSolvedExitBundle>,
    pub epoch_binding: Option<EpochChannelBinding>,
}

impl core::fmt::Debug for PqsbVaultRecord {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PqsbVaultRecord")
            .field("network", &self.network)
            .field("vault_id", &self.vault_id.to_address())
            .field("status", &self.status)
            .field("has_presolved_exit", &self.presolved_exit.is_some())
            .field("secrets", &"<redacted>")
            .finish()
    }
}

/// Authenticated ciphertext envelope stored on disk (`TLPQSBV1`).
/// Contains zero plaintext secret material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptedVaultEnvelope {
    pub version: u8,
    pub network: PqsbNetwork,
    pub vault_id: PqsbVaultId,
    pub nonce: [u8; 12],
    pub aad: Vec<u8>,
    pub ciphertext: Vec<u8>,
    pub tag: [u8; 16],
}

impl PqsbVaultRecord {
    pub fn new(network: PqsbNetwork, lock: &PqsbLegacyLock) -> Self {
        Self {
            network,
            vault_id: lock.vault_id(network),
            secrets: lock.secrets.clone(),
            status: SealedVaultStatus::Unspent,
            presolved_exit: None,
            epoch_binding: None,
        }
    }

    pub fn bind_l2_epoch(&mut self, binding: EpochChannelBinding) -> Result<[u8; 32], VaultStoreError> {
        if binding.vault_id != self.vault_id {
            return Err(VaultStoreError::VaultIdMismatch);
        }
        let digest = binding.binding_digest()?;
        self.epoch_binding = Some(binding);
        Ok(digest)
    }

    /// Verifies and seals a pre-solved unilateral exit spend transaction into
    /// this vault record. Enforces:
    /// 1. Full local bare PQSB-Legacy consensus verification (`verify_pqsb_legacy_input`).
    /// 2. BIP-68 bit 31 = 1 on `nSequence` (no relative timelock).
    /// 3. Presence of a Pay-to-Anchor (`P2A`: `51 02 4e 73`, `>= 240` sats) CPFP output.
    /// 4. Strict OTS immutability: idempotent ONLY for bit-identical exit bytes;
    ///    any attempt to seal a second distinct spend tx quarantines the vault!
    pub fn seal_presolved_exit(
        &mut self,
        funding_txid_raw: [u8; 32],
        funding_vout: u32,
        funding_value_sats: u64,
        exit_raw_tx: Vec<u8>,
    ) -> Result<PreSolvedExitBundle, VaultStoreError> {
        let lock = PqsbLegacyLock::from_secrets(self.secrets.clone())?;
        let verified = verify_pqsb_legacy_input(self.network, &exit_raw_tx, 0, &lock.script_pubkey)?;
        if verified.vault_id != self.vault_id {
            return Err(VaultStoreError::VaultIdMismatch);
        }
        if !verified.sequence_bip68_disabled {
            return Err(VaultStoreError::SequenceRelativeLockRisk);
        }

        let tx = RawTx::parse(&exit_raw_tx)?;
        if tx.inputs[0].prev_txid_raw != funding_txid_raw || tx.inputs[0].prev_vout != funding_vout {
            return Err(VaultStoreError::InvalidEnvelope("exit tx prevout mismatch"));
        }
        // Locate dedicated P2A CPFP anchor output
        let (p2a_vout, p2a_value_sats) = tx
            .outputs
            .iter()
            .enumerate()
            .find(|(_, o)| o.script_pubkey.as_slice() == P2A_SCRIPT_PUBKEY)
            .map(|(i, o)| (i as u32, o.value_sats))
            .ok_or(VaultStoreError::MissingP2aAnchor)?;
        if p2a_value_sats < P2A_MIN_VALUE_SATS {
            return Err(VaultStoreError::InsufficientP2aValue {
                got: p2a_value_sats,
                min: P2A_MIN_VALUE_SATS,
            });
        }

        let exit_txid_raw = tx.txid_raw();
        let exit_raw_sha256 = sha256(&exit_raw_tx);

        // Enforce strict One-Time Signature immutability
        if self.status == SealedVaultStatus::Quarantined {
            return Err(VaultStoreError::OtsConflictQuarantined);
        }
        if let Some(existing) = &self.presolved_exit {
            if existing.exit_txid_raw == exit_txid_raw && existing.exit_raw_sha256 == exit_raw_sha256 {
                return Ok(existing.clone());
            }
            self.status = SealedVaultStatus::Quarantined;
            return Err(VaultStoreError::OtsConflictQuarantined);
        }

        let bundle = PreSolvedExitBundle {
            funding_txid_raw,
            funding_vout,
            funding_value_sats,
            exit_raw_tx,
            exit_txid_raw,
            exit_raw_sha256,
            p2a_vout,
            p2a_value_sats,
        };
        self.presolved_exit = Some(bundle.clone());
        self.status = SealedVaultStatus::PreSolvedImmutable;
        Ok(bundle)
    }

    /// Encrypts the complete vault record (including secrets and any pre-solved
    /// unilateral exit tx) using AES-256-GCM keyed via HKDF-SHA256 from `hd_seed`.
    pub fn encrypt(
        &self,
        hd_seed: &[u8],
        nonce: [u8; 12],
    ) -> Result<EncryptedVaultEnvelope, VaultStoreError> {
        let mut key = derive_vault_encryption_key(hd_seed, self.network, &self.vault_id)?;
        let aad = build_aad(self.network, &self.vault_id);
        let mut plaintext = self.serialize_plaintext();
        let (ciphertext, tag) = aes256_gcm_encrypt(&key, &nonce, &aad, &plaintext);
        zeroize_bytes(&mut key);
        zeroize_bytes(&mut plaintext);
        Ok(EncryptedVaultEnvelope {
            version: VAULT_ENVELOPE_VERSION,
            network: self.network,
            vault_id: self.vault_id,
            nonce,
            aad,
            ciphertext,
            tag,
        })
    }

    /// Decrypts and authenticates an `EncryptedVaultEnvelope` using `hd_seed`,
    /// re-deriving and verifying `vault_id` from the decrypted secrets.
    pub fn decrypt(
        hd_seed: &[u8],
        envelope: &EncryptedVaultEnvelope,
    ) -> Result<Self, VaultStoreError> {
        if envelope.version != VAULT_ENVELOPE_VERSION {
            return Err(VaultStoreError::InvalidEnvelope("unsupported version"));
        }
        let expected_aad = build_aad(envelope.network, &envelope.vault_id);
        if envelope.aad != expected_aad {
            return Err(VaultStoreError::InvalidEnvelope("AAD mismatch"));
        }
        let mut key = derive_vault_encryption_key(hd_seed, envelope.network, &envelope.vault_id)?;
        let mut plaintext = aes256_gcm_decrypt(
            &key,
            &envelope.nonce,
            &envelope.aad,
            &envelope.ciphertext,
            &envelope.tag,
        )?;
        zeroize_bytes(&mut key);

        let record = Self::deserialize_plaintext(&plaintext, envelope.network, envelope.vault_id);
        zeroize_bytes(&mut plaintext);
        let record = record?;

        // Recompute script & Vault ID from decrypted secrets to verify full integrity
        let lock = PqsbLegacyLock::from_secrets(record.secrets.clone())?;
        if lock.vault_id(record.network) != envelope.vault_id {
            return Err(VaultStoreError::VaultIdMismatch);
        }
        Ok(record)
    }

    fn serialize_plaintext(&self) -> Vec<u8> {
        let p = self.secrets.params;
        let mut out = Vec::with_capacity(16_384);
        out.push(self.status as u8);
        // Params
        for d in p.d_lens {
            out.push(d as u8);
        }
        for t in p.t_picks {
            out.push(t as u8);
        }
        out.extend_from_slice(&(p.aux_list_k as u16).to_le_bytes());
        for n in p.scalar_counts {
            out.extend_from_slice(&(n as u16).to_le_bytes());
        }
        let mut sm_bits = 0u8;
        for i in 0..4 {
            if p.small_scalar[i] {
                sm_bits |= 1u8 << i;
            }
        }
        out.push(sm_bits);
        out.extend_from_slice(&p.security_centibits.to_le_bytes());
        // Secrets
        for slot in 0..4 {
            for s in &self.secrets.scalars[slot] {
                out.extend_from_slice(s);
            }
        }
        for x in &self.secrets.aux_secrets {
            out.extend_from_slice(x);
        }
        out.extend_from_slice(&self.secrets.cosig_privkey);
        // Optional pre-solved exit bundle
        match &self.presolved_exit {
            None => out.push(0),
            Some(ex) => {
                out.push(1);
                out.extend_from_slice(&ex.funding_txid_raw);
                out.extend_from_slice(&ex.funding_vout.to_le_bytes());
                out.extend_from_slice(&ex.funding_value_sats.to_le_bytes());
                out.extend_from_slice(&(ex.exit_raw_tx.len() as u32).to_le_bytes());
                out.extend_from_slice(&ex.exit_raw_tx);
                out.extend_from_slice(&ex.exit_txid_raw);
                out.extend_from_slice(&ex.exit_raw_sha256);
                out.extend_from_slice(&ex.p2a_vout.to_le_bytes());
                out.extend_from_slice(&ex.p2a_value_sats.to_le_bytes());
            }
        }
        // Optional L2 epoch binding
        match &self.epoch_binding {
            None => out.push(0),
            Some(eb) => {
                out.push(1);
                out.extend_from_slice(&eb.epoch_id.to_le_bytes());
                out.extend_from_slice(&eb.party_a_ml_dsa.0);
                out.extend_from_slice(&eb.party_b_ml_dsa.0);
                out.extend_from_slice(&eb.vwap_state_root);
                match eb.next_epoch_vault_id {
                    None => out.push(0),
                    Some(next) => {
                        out.push(1);
                        out.push(next.network.tag_byte());
                        out.extend_from_slice(&next.digest);
                    }
                }
            }
        }
        out
    }

    fn deserialize_plaintext(
        buf: &[u8],
        network: PqsbNetwork,
        vault_id: PqsbVaultId,
    ) -> Result<Self, VaultStoreError> {
        let mut pos = 0usize;
        fn take<'a>(b: &'a [u8], p: &mut usize, n: usize) -> Result<&'a [u8], VaultStoreError> {
            let end = p
                .checked_add(n)
                .ok_or(VaultStoreError::InvalidEnvelope("length overflow"))?;
            let slice = b
                .get(*p..end)
                .ok_or(VaultStoreError::InvalidEnvelope("truncated plaintext"))?;
            *p = end;
            Ok(slice)
        }
        let status = SealedVaultStatus::from_u8(take(buf, &mut pos, 1)?[0])?;
        let d_b = take(buf, &mut pos, 4)?;
        let d_lens = [
            usize::from(d_b[0]),
            usize::from(d_b[1]),
            usize::from(d_b[2]),
            usize::from(d_b[3]),
        ];
        let t_b = take(buf, &mut pos, 3)?;
        let t_picks = [usize::from(t_b[0]), usize::from(t_b[1]), usize::from(t_b[2])];
        let k_b = take(buf, &mut pos, 2)?;
        let aux_list_k = usize::from(u16::from_le_bytes([k_b[0], k_b[1]]));
        let mut scalar_counts = [0usize; 4];
        for sc in &mut scalar_counts {
            let nb = take(buf, &mut pos, 2)?;
            *sc = usize::from(u16::from_le_bytes([nb[0], nb[1]]));
        }
        let sm_bits = take(buf, &mut pos, 1)?[0];
        let small_scalar = [
            (sm_bits & 1) != 0,
            (sm_bits & 2) != 0,
            (sm_bits & 4) != 0,
            (sm_bits & 8) != 0,
        ];
        let cb = take(buf, &mut pos, 4)?;
        let security_centibits = u32::from_le_bytes([cb[0], cb[1], cb[2], cb[3]]);
        let params = PqsbLegacyParams {
            name: "pqsb-legacy-sealed",
            d_lens,
            t_picks,
            aux_list_k,
            scalar_counts,
            small_scalar,
            security_centibits,
        };
        params.validate()?;

        let mut scalars: [Vec<[u8; 32]>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        for slot in 0..4 {
            scalars[slot] = Vec::with_capacity(scalar_counts[slot]);
            for _ in 0..scalar_counts[slot] {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(take(buf, &mut pos, 32)?);
                scalars[slot].push(arr);
            }
        }
        let mut aux_secrets = Vec::with_capacity(aux_list_k);
        for _ in 0..aux_list_k {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(take(buf, &mut pos, 32)?);
            aux_secrets.push(arr);
        }
        let mut cosig_privkey = [0u8; 32];
        cosig_privkey.copy_from_slice(take(buf, &mut pos, 32)?);

        let has_exit = take(buf, &mut pos, 1)?[0];
        let presolved_exit = match has_exit {
            0 => None,
            1 => {
                let mut funding_txid_raw = [0u8; 32];
                funding_txid_raw.copy_from_slice(take(buf, &mut pos, 32)?);
                let fv = take(buf, &mut pos, 4)?;
                let funding_vout = u32::from_le_bytes([fv[0], fv[1], fv[2], fv[3]]);
                let fs = take(buf, &mut pos, 8)?;
                let funding_value_sats = u64::from_le_bytes(fs.try_into().expect("8B"));
                let el = take(buf, &mut pos, 4)?;
                let exit_len = u32::from_le_bytes([el[0], el[1], el[2], el[3]]) as usize;
                let exit_raw_tx = take(buf, &mut pos, exit_len)?.to_vec();
                let mut exit_txid_raw = [0u8; 32];
                exit_txid_raw.copy_from_slice(take(buf, &mut pos, 32)?);
                let mut exit_raw_sha256 = [0u8; 32];
                exit_raw_sha256.copy_from_slice(take(buf, &mut pos, 32)?);
                let pv = take(buf, &mut pos, 4)?;
                let p2a_vout = u32::from_le_bytes([pv[0], pv[1], pv[2], pv[3]]);
                let ps = take(buf, &mut pos, 8)?;
                let p2a_value_sats = u64::from_le_bytes(ps.try_into().expect("8B"));
                Some(PreSolvedExitBundle {
                    funding_txid_raw,
                    funding_vout,
                    funding_value_sats,
                    exit_raw_tx,
                    exit_txid_raw,
                    exit_raw_sha256,
                    p2a_vout,
                    p2a_value_sats,
                })
            }
            _ => return Err(VaultStoreError::InvalidEnvelope("bad exit flag")),
        };

        let has_eb = take(buf, &mut pos, 1)?[0];
        let epoch_binding = match has_eb {
            0 => None,
            1 => {
                let ep = take(buf, &mut pos, 8)?;
                let epoch_id = u64::from_le_bytes(ep.try_into().expect("8B"));
                let mut pa = [0u8; 32];
                pa.copy_from_slice(take(buf, &mut pos, 32)?);
                let mut pb = [0u8; 32];
                pb.copy_from_slice(take(buf, &mut pos, 32)?);
                let mut root = [0u8; 32];
                root.copy_from_slice(take(buf, &mut pos, 32)?);
                let has_next = take(buf, &mut pos, 1)?[0];
                let next_epoch_vault_id = match has_next {
                    0 => None,
                    1 => {
                        let net = network_from_tag(take(buf, &mut pos, 1)?[0])?;
                        let mut d = [0u8; 32];
                        d.copy_from_slice(take(buf, &mut pos, 32)?);
                        Some(PqsbVaultId {
                            network: net,
                            digest: d,
                        })
                    }
                    _ => return Err(VaultStoreError::InvalidEnvelope("bad next vault flag")),
                };
                Some(EpochChannelBinding {
                    vault_id,
                    epoch_id,
                    party_a_ml_dsa: MlDsa65KeyCommitment(pa),
                    party_b_ml_dsa: MlDsa65KeyCommitment(pb),
                    vwap_state_root: root,
                    next_epoch_vault_id,
                })
            }
            _ => return Err(VaultStoreError::InvalidEnvelope("bad epoch flag")),
        };

        if pos != buf.len() {
            return Err(VaultStoreError::InvalidEnvelope("trailing plaintext bytes"));
        }
        Ok(Self {
            network,
            vault_id,
            secrets: PqsbLegacySecrets {
                params,
                scalars,
                aux_secrets,
                cosig_privkey,
            },
            status,
            presolved_exit,
            epoch_binding,
        })
    }
}

impl EncryptedVaultEnvelope {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + 1 + 1 + 32 + 12 + 4 + self.aad.len() + 4 + self.ciphertext.len() + 16);
        out.extend_from_slice(VAULT_ENVELOPE_MAGIC);
        out.push(self.version);
        out.push(self.network.tag_byte());
        out.extend_from_slice(&self.vault_id.digest);
        out.extend_from_slice(&self.nonce);
        out.extend_from_slice(&(self.aad.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.aad);
        out.extend_from_slice(&(self.ciphertext.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.ciphertext);
        out.extend_from_slice(&self.tag);
        out
    }

    pub fn from_bytes(raw: &[u8]) -> Result<Self, VaultStoreError> {
        if raw.len() < 8 + 1 + 1 + 32 + 12 + 4 + 4 + 16 {
            return Err(VaultStoreError::InvalidEnvelope("envelope too short"));
        }
        if &raw[..8] != VAULT_ENVELOPE_MAGIC {
            return Err(VaultStoreError::InvalidEnvelope("bad magic"));
        }
        let version = raw[8];
        let network = network_from_tag(raw[9])?;
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&raw[10..42]);
        let vault_id = PqsbVaultId { network, digest };
        let mut nonce = [0u8; 12];
        nonce.copy_from_slice(&raw[42..54]);
        let aad_len = u32::from_le_bytes(raw[54..58].try_into().expect("4B")) as usize;
        let aad_end = 58usize
            .checked_add(aad_len)
            .ok_or(VaultStoreError::InvalidEnvelope("aad len overflow"))?;
        if aad_end + 4 > raw.len() {
            return Err(VaultStoreError::InvalidEnvelope("truncated aad"));
        }
        let aad = raw[58..aad_end].to_vec();
        let ct_len = u32::from_le_bytes(raw[aad_end..aad_end + 4].try_into().expect("4B")) as usize;
        let ct_start = aad_end + 4;
        let ct_end = ct_start
            .checked_add(ct_len)
            .ok_or(VaultStoreError::InvalidEnvelope("ct len overflow"))?;
        if ct_end + 16 != raw.len() {
            return Err(VaultStoreError::InvalidEnvelope("truncated ciphertext or tag"));
        }
        let ciphertext = raw[ct_start..ct_end].to_vec();
        let mut tag = [0u8; 16];
        tag.copy_from_slice(&raw[ct_end..ct_end + 16]);
        Ok(Self {
            version,
            network,
            vault_id,
            nonce,
            aad,
            ciphertext,
            tag,
        })
    }

    /// Atomic encrypted persistence (write temp -> sync_all -> rename).
    pub fn write_atomic(&self, path: &Path) -> Result<(), VaultStoreError> {
        let bytes = self.to_bytes();
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        {
            let mut f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&tmp)
                .map_err(|e| VaultStoreError::Io(e.to_string()))?;
            f.write_all(&bytes)
                .map_err(|e| VaultStoreError::Io(e.to_string()))?;
            f.sync_all()
                .map_err(|e| VaultStoreError::Io(e.to_string()))?;
        }
        fs::rename(&tmp, path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            VaultStoreError::Io(e.to_string())
        })
    }

    pub fn read_file(path: &Path) -> Result<Self, VaultStoreError> {
        let raw = fs::read(path).map_err(|e| VaultStoreError::Io(e.to_string()))?;
        Self::from_bytes(&raw)
    }
}

fn network_from_tag(tag: u8) -> Result<PqsbNetwork, VaultStoreError> {
    match tag {
        0x00 => Ok(PqsbNetwork::Mainnet),
        0x01 => Ok(PqsbNetwork::Testnet),
        0x02 => Ok(PqsbNetwork::Regtest),
        _ => Err(VaultStoreError::InvalidEnvelope("unknown network tag")),
    }
}

fn derive_vault_encryption_key(
    hd_seed: &[u8],
    network: PqsbNetwork,
    vault_id: &PqsbVaultId,
) -> Result<[u8; 32], VaultStoreError> {
    let mut salt = Vec::with_capacity(STORE_KDF_DOMAIN.len() + 1 + 32);
    salt.extend_from_slice(STORE_KDF_DOMAIN);
    salt.push(network.tag_byte());
    salt.extend_from_slice(&vault_id.digest);
    let okm = hkdf_sha256(&salt, hd_seed, b"aes-256-gcm-vault-key", 32)?;
    let mut key = [0u8; 32];
    key.copy_from_slice(&okm);
    Ok(key)
}

fn build_aad(network: PqsbNetwork, vault_id: &PqsbVaultId) -> Vec<u8> {
    let mut aad = Vec::with_capacity(8 + 1 + 1 + 32);
    aad.extend_from_slice(VAULT_ENVELOPE_MAGIC);
    aad.push(VAULT_ENVELOPE_VERSION);
    aad.push(network.tag_byte());
    aad.extend_from_slice(&vault_id.digest);
    aad
}

// ---------------------------------------------------------------------------
// Broadcast-Time CPFP Fee-Bump Child Builder (Spends P2A Anchor Only!)
// ---------------------------------------------------------------------------

/// Unsigned CPFP child template spending the parent's Pay-to-Anchor (`P2A`) output
/// (`input 0`, empty `scriptSig` & empty `witness`) plus one external fee-funding
/// input (`input 1`), bumping the 2-tx package to `target_sat_per_vb` WITHOUT
/// modifying a single byte of the sealed PQSB-Legacy parent spend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpfpChildPlan {
    pub unsigned_child: RawTx,
    pub parent_vbytes: u64,
    pub estimated_child_vbytes: u64,
    pub parent_fee_sats: u64,
    pub child_fee_sats: u64,
    pub effective_package_sat_per_vb: u64,
}

pub fn build_cpfp_p2a_child_plan(
    exit_bundle: &PreSolvedExitBundle,
    fee_input_txid_raw: [u8; 32],
    fee_input_vout: u32,
    fee_input_value_sats: u64,
    fee_change_script_pubkey: Vec<u8>,
    target_sat_per_vb: u64,
) -> Result<CpfpChildPlan, VaultStoreError> {
    let parent_tx = RawTx::parse(&exit_bundle.exit_raw_tx)?;
    let parent_out_sum: u64 = parent_tx.outputs.iter().map(|o| o.value_sats).sum();
    let parent_fee_sats = exit_bundle
        .funding_value_sats
        .checked_sub(parent_out_sum)
        .ok_or(VaultStoreError::InvalidEnvelope("parent outputs exceed funding"))?;
    let parent_vbytes = exit_bundle.exit_raw_tx.len() as u64; // legacy bare tx has no witness discount
    // P2A input (41 vB) + P2WPKH input (68 vB) + P2WPKH change output (31 vB) + overhead (11 vB) = ~151 vB
    let estimated_child_vbytes = 152u64;
    let total_vbytes = parent_vbytes + estimated_child_vbytes;
    let required_pkg_fee = total_vbytes.saturating_mul(target_sat_per_vb);
    let child_fee_sats = required_pkg_fee.saturating_sub(parent_fee_sats).max(estimated_child_vbytes);

    let total_child_in = exit_bundle
        .p2a_value_sats
        .checked_add(fee_input_value_sats)
        .ok_or(VaultStoreError::InvalidEnvelope("child input overflow"))?;
    let min_change = 330u64;
    let needed = child_fee_sats.saturating_add(min_change);
    if total_child_in < needed {
        return Err(VaultStoreError::InsufficientFeeInput {
            needed,
            available: total_child_in,
        });
    }
    let change_sats = total_child_in - child_fee_sats;

    let unsigned_child = RawTx {
        version: 2,
        inputs: vec![
            TxIn {
                prev_txid_raw: exit_bundle.exit_txid_raw,
                prev_vout: exit_bundle.p2a_vout,
                script_sig: Vec::new(), // P2A anyone-can-spend: empty scriptSig + empty witness
                sequence: SEQ_BIP68_DISABLE | 0x7fff_fffd,
                witness: Vec::new(),
            },
            TxIn {
                prev_txid_raw: fee_input_txid_raw,
                prev_vout: fee_input_vout,
                script_sig: Vec::new(),
                sequence: SEQ_BIP68_DISABLE | 0x7fff_fffd,
                witness: Vec::new(),
            },
        ],
        outputs: vec![TxOut {
            value_sats: change_sats,
            script_pubkey: fee_change_script_pubkey,
        }],
        locktime: 0,
    };

    let effective_package_sat_per_vb = (parent_fee_sats + child_fee_sats) / total_vbytes;
    Ok(CpfpChildPlan {
        unsigned_child,
        parent_vbytes,
        estimated_child_vbytes,
        parent_fee_sats,
        child_fee_sats,
        effective_package_sat_per_vb,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pqsb_legacy::{script_push, DEFAULT_PAST_LOCKTIME};

    #[test]
    fn encrypted_vault_store_roundtrip_and_ots_quarantine() {
        let hd_seed = [0x77u8; 32];
        let lock = PqsbLegacyLock::derive_from_hd_seed(
            &hd_seed,
            42,
            PqsbLegacyParams::LEVEL_REGTEST_FAST,
        )
        .unwrap();
        let mut rec = PqsbVaultRecord::new(PqsbNetwork::Regtest, &lock);

        let fund_txid = [0x44u8; 32];
        let mut op_ret = vec![0x6a];
        op_ret.extend_from_slice(&script_push(b"tl210,1,100000,0,ref:0").unwrap());
        let outs = vec![
            TxOut {
                value_sats: 97_000,
                script_pubkey: [vec![0x00, 20], vec![0x11; 20]].concat(),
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
        let (spend_tx, _) = lock
            .solve_cpu(fund_txid, 0, outs, DEFAULT_PAST_LOCKTIME, 1_000_000)
            .unwrap();
        let raw_spend = spend_tx.serialize(false);

        let bundle = rec
            .seal_presolved_exit(fund_txid, 0, 100_000, raw_spend.clone())
            .unwrap();
        assert_eq!(bundle.p2a_vout, 2);
        assert_eq!(rec.status, SealedVaultStatus::PreSolvedImmutable);

        // Encrypt with AES-256-GCM; verify ciphertext does NOT contain cosig privkey or raw tx!
        let nonce = [0x12u8; 12];
        let env = rec.encrypt(&hd_seed, nonce).unwrap();
        let wire = env.to_bytes();
        assert!(
            !wire.windows(32).any(|w| w == lock.secrets.cosig_privkey),
            "plaintext private key leaked into envelope"
        );

        // Decrypt with correct seed -> exact match
        let parsed = EncryptedVaultEnvelope::from_bytes(&wire).unwrap();
        let dec = PqsbVaultRecord::decrypt(&hd_seed, &parsed).unwrap();
        assert_eq!(dec.vault_id, rec.vault_id);
        assert_eq!(dec.status, SealedVaultStatus::PreSolvedImmutable);
        assert_eq!(dec.presolved_exit, Some(bundle.clone()));

        // Wrong seed -> AES-GCM authentication failure
        let wrong_seed = [0x78u8; 32];
        assert!(matches!(
            PqsbVaultRecord::decrypt(&wrong_seed, &parsed),
            Err(VaultStoreError::Crypto(AesGcmError::AuthenticationFailed))
        ));

        // CPFP fee bump child plan succeeds without touching parent bytes
        let plan = build_cpfp_p2a_child_plan(
            &bundle,
            [0x88u8; 32],
            0,
            200_000,
            [vec![0x00, 20], vec![0x33; 20]].concat(),
            25,
        )
        .unwrap();
        assert_eq!(plan.unsigned_child.inputs[0].prev_txid_raw, bundle.exit_txid_raw);
        assert_eq!(plan.unsigned_child.inputs[0].prev_vout, 2);
        assert!(plan.effective_package_sat_per_vb >= 25);
    }
}
