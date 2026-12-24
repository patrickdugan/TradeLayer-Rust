//! Bounded zero-dependency BIP-341/BIP-342 Taproot verification for TradeLayer
//! channels (Key-Path Schnorr and 2-of-2 Tapscript `OP_CHECKSIGADD`), plus
//! exact `QPVM-TAP-01` top-level unspendable adjunct opening verification.
//!
//! Explicitly separates Bitcoin L1 spending validation from TradeLayer token
//! authorization and from active-chain inclusion. Passing these checks does NOT
//! prove active-chain inclusion, UTXO unspentness, or post-quantum L1 custody.

use crate::admission::ParentOutput;
use crate::channel_witness_audit::Cursor;
use crate::hash256::sha256;
use crate::pqsb_vault::push_varint;
use crate::read_only::{inspect_transaction, ScanError, MAX_IO_COUNT, MAX_RAW_TRANSACTION};
use crate::secp256k1::{tagged_hash_parts, taproot_tweak_pubkey, verify_schnorr_bip340, SecpError};

/// BIP-342 Tapscript leaf version.
pub const TAPSCRIPT_LEAF_VERSION: u8 = 0xc0;
/// `QPVM-TAP-01` fixed-width v1 manifest byte length.
pub const QPVM_TAP_MANIFEST_LEN: usize = 194;
/// `QPVM-TAP-01` unspendable adjunct leaf script byte length (`OP_RETURN PUSH32 <32B>`).
pub const QPVM_TAP_ADJUNCT_SCRIPT_LEN: usize = 34;
/// `QPVM-TAP-01` top-level depth-1 adjunct control block byte length.
pub const QPVM_TAP_ADJUNCT_CONTROL_LEN: usize = 65;
/// Exact length of the canonical 2-of-2 BIP-342 Tapscript:
/// `<32B xpk_A> OP_CHECKSIG <32B xpk_B> OP_CHECKSIGADD OP_2 OP_EQUAL`.
pub const TAPSCRIPT_2OF2_LEN: usize = 70;

const OP_RETURN: u8 = 0x6a;
const OP_2: u8 = 0x52;
const OP_EQUAL: u8 = 0x87;
const OP_CHECKSIG: u8 = 0xac;
const OP_CHECKSIGADD: u8 = 0xba;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitcoinP2trError {
    MalformedTransaction(ScanError),
    PrevoutCountMismatch { expected: usize, got: usize },
    MissingInput { vin: usize },
    NotP2trPrevout,
    UnsupportedWitnessStack { items: usize },
    AnnexNotSupported,
    InvalidSignatureLength { len: usize },
    UnsupportedSighashType { sighash: u8 },
    InvalidSchnorrSignature { slot: usize },
    UnspendableOpReturnLeaf,
    UnsupportedTapscriptTemplate,
    InvalidControlBlock(&'static str),
    ControlBlockCommitmentMismatch,
    InvalidAdjunctManifest(&'static str),
    AdjunctCommitmentMismatch,
    Cryptography(SecpError),
}

impl From<ScanError> for BitcoinP2trError {
    fn from(value: ScanError) -> Self {
        Self::MalformedTransaction(value)
    }
}

impl From<SecpError> for BitcoinP2trError {
    fn from(value: SecpError) -> Self {
        Self::Cryptography(value)
    }
}

impl core::fmt::Display for BitcoinP2trError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for BitcoinP2trError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitcoinP2trTrustError {
    FundingInclusionAndUnspentnessUnauthenticated,
    BitcoinSpendDoesNotConferTradeLayerTokenAuth,
    ClassicalTaprootKeyPathNotPostQuantum,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum P2trSpendPath {
    KeyPath {
        output_xonly: [u8; 32],
        sighash: [u8; 32],
    },
    ScriptPathTwoOfTwo {
        internal_xonly: [u8; 32],
        output_xonly: [u8; 32],
        tapscript_keys: [[u8; 32]; 2],
        tapleaf_hash: [u8; 32],
        control_block_len: usize,
        merkle_depth: usize,
        sighash_a: [u8; 32],
        sighash_b: [u8; 32],
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedBitcoinP2trInput {
    pub spending_vin: usize,
    pub path: P2trSpendPath,
}

impl CheckedBitcoinP2trInput {
    pub const fn require_authenticated_parent_utxo(&self) -> Result<(), BitcoinP2trTrustError> {
        Err(BitcoinP2trTrustError::FundingInclusionAndUnspentnessUnauthenticated)
    }

    pub const fn require_tradelayer_token_authorization(
        &self,
    ) -> Result<(), BitcoinP2trTrustError> {
        Err(BitcoinP2trTrustError::BitcoinSpendDoesNotConferTradeLayerTokenAuth)
    }

    pub const fn require_post_quantum_l1_spend(&self) -> Result<(), BitcoinP2trTrustError> {
        Err(BitcoinP2trTrustError::ClassicalTaprootKeyPathNotPostQuantum)
    }
}

/// Verified `QPVM-TAP-01` top-level unspendable adjunct opening.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QpvmTapAdjunctInfo {
    pub version: u8,
    pub network_id: [u8; 32],
    pub contract_nonce: [u8; 32],
    pub backend_id: u8,
    pub internal_key: [u8; 32],
    pub base_tree_root: [u8; 32],
    pub shadow_authority_id: [u8; 32],
    pub policy_id: [u8; 32],
    pub manifest_commitment: [u8; 32],
    pub adjunct_script: [u8; QPVM_TAP_ADJUNCT_SCRIPT_LEN],
    pub adjunct_leaf_hash: [u8; 32],
    pub output_xonly: [u8; 32],
    pub output_parity: u8,
}

/// Computes BIP-341 `TapLeaf` tagged hash: `TaggedHash("TapLeaf", leaf_ver || compact(len) || script)`.
pub fn tapleaf_hash(leaf_version: u8, script: &[u8]) -> [u8; 32] {
    let mut len_buf = Vec::with_capacity(9);
    push_varint(&mut len_buf, script.len());
    let ver = [leaf_version];
    tagged_hash_parts("TapLeaf", &[&ver, &len_buf, script])
}

/// Computes BIP-341 `TapBranch` tagged hash over lexicographically ordered children.
pub fn tapbranch_hash(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    if a <= b {
        tagged_hash_parts("TapBranch", &[a, b])
    } else {
        tagged_hash_parts("TapBranch", &[b, a])
    }
}

/// Builds the canonical 70-byte 2-of-2 BIP-342 Tapscript:
/// `<32B xpk_A> OP_CHECKSIG <32B xpk_B> OP_CHECKSIGADD OP_2 OP_EQUAL`.
pub fn build_two_of_two_tapscript(xpk_a: &[u8; 32], xpk_b: &[u8; 32]) -> [u8; TAPSCRIPT_2OF2_LEN] {
    let mut out = [0u8; TAPSCRIPT_2OF2_LEN];
    out[0] = 0x20;
    out[1..33].copy_from_slice(xpk_a);
    out[33] = OP_CHECKSIG;
    out[34] = 0x20;
    out[35..67].copy_from_slice(xpk_b);
    out[67] = OP_CHECKSIGADD;
    out[68] = OP_2;
    out[69] = OP_EQUAL;
    out
}

/// Builds the exact `QPVM-TAP-01` 34-byte unspendable adjunct leaf script:
/// `OP_RETURN PUSH32 TaggedHash("QPVM/TAP/manifest/v1", manifest)`.
pub fn qpvm_tap_adjunct_script(
    manifest: &[u8],
) -> Result<([u8; QPVM_TAP_ADJUNCT_SCRIPT_LEN], [u8; 32]), BitcoinP2trError> {
    if manifest.len() != QPVM_TAP_MANIFEST_LEN {
        return Err(BitcoinP2trError::InvalidAdjunctManifest(
            "manifest must be exactly 194 bytes",
        ));
    }
    if manifest[0] != 1 {
        return Err(BitcoinP2trError::InvalidAdjunctManifest(
            "manifest version must be 1",
        ));
    }
    if manifest[65] != 1 && manifest[65] != 2 {
        return Err(BitcoinP2trError::InvalidAdjunctManifest(
            "manifest backend_id must be 1 (WHIR) or 2 (Flock)",
        ));
    }
    let commitment = tagged_hash_parts("QPVM/TAP/manifest/v1", &[manifest]);
    let mut script = [0u8; QPVM_TAP_ADJUNCT_SCRIPT_LEN];
    script[0] = OP_RETURN;
    script[1] = 0x20;
    script[2..34].copy_from_slice(&commitment);
    Ok((script, commitment))
}

/// Verifies a `QPVM-TAP-01` top-level depth-1 adjunct opening against a 34-byte P2TR
/// `scriptPubKey`. Byte-for-byte compatible with `QproofVM/research/qpvm-tap-01/tap_adjunct.py`.
pub fn verify_qpvm_tap_adjunct(
    manifest: &[u8],
    control_block: &[u8],
    p2tr_script_pubkey: &[u8],
) -> Result<QpvmTapAdjunctInfo, BitcoinP2trError> {
    if p2tr_script_pubkey.len() != 34
        || p2tr_script_pubkey[0] != 0x51
        || p2tr_script_pubkey[1] != 0x20
    {
        return Err(BitcoinP2trError::NotP2trPrevout);
    }
    let (adjunct_script, manifest_commitment) = qpvm_tap_adjunct_script(manifest)?;
    if control_block.len() != QPVM_TAP_ADJUNCT_CONTROL_LEN {
        return Err(BitcoinP2trError::InvalidControlBlock(
            "QPVM-TAP-01 top-level adjunct control block must be exactly 65 bytes",
        ));
    }
    if control_block[0] != TAPSCRIPT_LEAF_VERSION
        && control_block[0] != (TAPSCRIPT_LEAF_VERSION | 1)
    {
        return Err(BitcoinP2trError::InvalidControlBlock(
            "unsupported leaf version in adjunct control block",
        ));
    }
    let internal_key: [u8; 32] = manifest[66..98].try_into().expect("32B internal key");
    let base_tree_root: [u8; 32] = manifest[98..130].try_into().expect("32B base tree root");
    if control_block[1..33] != internal_key || control_block[33..65] != base_tree_root {
        return Err(BitcoinP2trError::AdjunctCommitmentMismatch);
    }
    let adjunct_leaf_hash = tapleaf_hash(TAPSCRIPT_LEAF_VERSION, &adjunct_script);
    let top_root = tapbranch_hash(&adjunct_leaf_hash, &base_tree_root);
    let (output_xonly, output_parity) = taproot_tweak_pubkey(&internal_key, Some(&top_root))?;
    if output_xonly.as_slice() != &p2tr_script_pubkey[2..34]
        || output_parity != (control_block[0] & 1)
    {
        return Err(BitcoinP2trError::AdjunctCommitmentMismatch);
    }

    Ok(QpvmTapAdjunctInfo {
        version: manifest[0],
        network_id: manifest[1..33].try_into().expect("32B network_id"),
        contract_nonce: manifest[33..65].try_into().expect("32B contract_nonce"),
        backend_id: manifest[65],
        internal_key,
        base_tree_root,
        shadow_authority_id: manifest[130..162]
            .try_into()
            .expect("32B shadow_authority_id"),
        policy_id: manifest[162..194].try_into().expect("32B policy_id"),
        manifest_commitment,
        adjunct_script,
        adjunct_leaf_hash,
        output_xonly,
        output_parity,
    })
}

type ParsedTapInput<'a> = (&'a [u8], &'a [u8], Vec<&'a [u8]>);

struct ParsedTapTx<'a> {
    version: &'a [u8],
    inputs: Vec<ParsedTapInput<'a>>, // (outpoint36, seq4, witness)
    outputs_serial: Vec<&'a [u8]>,
    locktime: &'a [u8],
}

fn parse_tap_tx(raw: &[u8]) -> Result<ParsedTapTx<'_>, BitcoinP2trError> {
    if raw.len() > MAX_RAW_TRANSACTION {
        return Err(ScanError::TooLong.into());
    }
    let obs = inspect_transaction(raw)?;
    if !obs.has_witness {
        return Err(BitcoinP2trError::UnsupportedWitnessStack { items: 0 });
    }
    let mut c = Cursor::new(raw);
    let version = c.take(4)?;
    if c.take(2)? != [0, 1] {
        return Err(BitcoinP2trError::InvalidControlBlock(
            "invalid SegWit witness marker",
        ));
    }
    let in_count = c.count()?;
    let mut inputs = Vec::with_capacity(in_count);
    for _ in 0..in_count {
        let outpoint = c.take(36)?;
        let script_sig = c.data()?;
        if !script_sig.is_empty() {
            return Err(BitcoinP2trError::InvalidControlBlock(
                "Taproot input must have empty scriptSig",
            ));
        }
        let seq = c.take(4)?;
        inputs.push((outpoint, seq, Vec::new()));
    }
    let out_count = c.count()?;
    let mut outputs_serial = Vec::with_capacity(out_count);
    for _ in 0..out_count {
        let start = c.offset();
        let _amount = c.take(8)?;
        let _script = c.data()?;
        outputs_serial.push(&raw[start..c.offset()]);
    }
    for input in &mut inputs {
        let items = c.compact()?;
        if items > MAX_IO_COUNT {
            return Err(ScanError::TooLong.into());
        }
        for _ in 0..items {
            input.2.push(c.data()?);
        }
    }
    let locktime = c.take(4)?;
    if c.offset() != raw.len() {
        return Err(ScanError::TrailingBytes.into());
    }
    Ok(ParsedTapTx {
        version,
        inputs,
        outputs_serial,
        locktime,
    })
}

fn parse_taproot_sig(item: &[u8]) -> Result<([u8; 64], u8), BitcoinP2trError> {
    match item.len() {
        64 => {
            let mut sig = [0u8; 64];
            sig.copy_from_slice(item);
            Ok((sig, 0x00))
        }
        65 => {
            let sighash = item[64];
            if sighash != 0x01 {
                return Err(BitcoinP2trError::UnsupportedSighashType { sighash });
            }
            let mut sig = [0u8; 64];
            sig.copy_from_slice(&item[..64]);
            Ok((sig, sighash))
        }
        len => Err(BitcoinP2trError::InvalidSignatureLength { len }),
    }
}

/// Computes exact BIP-341 Taproot signature hash (`epoch = 0x00`, `hash_type in {0x00, 0x01}`,
/// no annex) for key-path (`tapleaf = None`) or Tapscript script-path (`tapleaf = Some(hash)`).
fn taproot_sighash_v0(
    tx: &ParsedTapTx<'_>,
    all_prevouts: &[ParentOutput],
    vin: usize,
    hash_type: u8,
    tapleaf: Option<[u8; 32]>,
) -> Result<[u8; 32], BitcoinP2trError> {
    if hash_type != 0x00 && hash_type != 0x01 {
        return Err(BitcoinP2trError::UnsupportedSighashType { sighash: hash_type });
    }
    if all_prevouts.len() != tx.inputs.len() {
        return Err(BitcoinP2trError::PrevoutCountMismatch {
            expected: tx.inputs.len(),
            got: all_prevouts.len(),
        });
    }

    let mut prevouts_buf = Vec::with_capacity(tx.inputs.len() * 36);
    let mut amounts_buf = Vec::with_capacity(tx.inputs.len() * 8);
    let mut spks_buf = Vec::new();
    let mut seqs_buf = Vec::with_capacity(tx.inputs.len() * 4);
    for (idx, (outpoint, seq, _)) in tx.inputs.iter().enumerate() {
        prevouts_buf.extend_from_slice(outpoint);
        amounts_buf.extend_from_slice(&all_prevouts[idx].amount_satoshis.to_le_bytes());
        push_varint(&mut spks_buf, all_prevouts[idx].script_pubkey.len());
        spks_buf.extend_from_slice(&all_prevouts[idx].script_pubkey);
        seqs_buf.extend_from_slice(seq);
    }
    let mut outputs_buf = Vec::new();
    for serial in &tx.outputs_serial {
        outputs_buf.extend_from_slice(serial);
    }

    let sha_prevouts = sha256(&prevouts_buf);
    let sha_amounts = sha256(&amounts_buf);
    let sha_scriptpubkeys = sha256(&spks_buf);
    let sha_sequences = sha256(&seqs_buf);
    let sha_outputs = sha256(&outputs_buf);

    let spend_type: u8 = if tapleaf.is_some() { 0x02 } else { 0x00 };
    let mut msg = Vec::with_capacity(220);
    msg.push(0x00); // epoch 0
    msg.push(hash_type);
    msg.extend_from_slice(tx.version);
    msg.extend_from_slice(tx.locktime);
    msg.extend_from_slice(&sha_prevouts);
    msg.extend_from_slice(&sha_amounts);
    msg.extend_from_slice(&sha_scriptpubkeys);
    msg.extend_from_slice(&sha_sequences);
    msg.extend_from_slice(&sha_outputs);
    msg.push(spend_type);
    msg.extend_from_slice(&(vin as u32).to_le_bytes());
    if let Some(leaf_hash) = tapleaf {
        msg.extend_from_slice(&leaf_hash);
        msg.push(0x00); // key_version = 0
        msg.extend_from_slice(&u32::MAX.to_le_bytes()); // codesep_pos = 0xffffffff
    }
    Ok(tagged_hash_parts("TapSighash", &[&msg]))
}

/// Verifies a bounded native Bitcoin P2TR input spend (`vin`) against `all_prevouts`:
/// - Key-path spend (`witness.len() == 1`): BIP-340 Schnorr against `Q` in `prevout.scriptPubKey`.
/// - Script-path 2-of-2 Tapscript spend (`witness.len() == 4`): verifies control block Merkle
///   inclusion into `Q`, rejects `OP_RETURN` leaves, validates the canonical 70-byte 2-of-2
///   `OP_CHECKSIG`/`OP_CHECKSIGADD` script, and verifies both BIP-340 Schnorr signatures.
pub fn verify_bitcoin_native_p2tr_input(
    raw_tx: &[u8],
    vin: usize,
    all_prevouts: &[ParentOutput],
) -> Result<CheckedBitcoinP2trInput, BitcoinP2trError> {
    let tx = parse_tap_tx(raw_tx)?;
    if all_prevouts.len() != tx.inputs.len() {
        return Err(BitcoinP2trError::PrevoutCountMismatch {
            expected: tx.inputs.len(),
            got: all_prevouts.len(),
        });
    }
    let (_, _, witness) = tx
        .inputs
        .get(vin)
        .ok_or(BitcoinP2trError::MissingInput { vin })?;
    let prevout = &all_prevouts[vin];
    if prevout.script_pubkey.len() != 34
        || prevout.script_pubkey[0] != 0x51
        || prevout.script_pubkey[1] != 0x20
    {
        return Err(BitcoinP2trError::NotP2trPrevout);
    }
    let output_xonly: [u8; 32] = prevout.script_pubkey[2..34]
        .try_into()
        .expect("32B P2TR output x-only key");

    // Refuse Taproot annex (BIP-341: last witness element starting with 0x50 when stack >= 2).
    if witness.len() >= 2 && witness.last().and_then(|w| w.first()) == Some(&0x50) {
        return Err(BitcoinP2trError::AnnexNotSupported);
    }

    match witness.len() {
        1 => {
            let (sig, hash_type) = parse_taproot_sig(witness[0])?;
            let sighash = taproot_sighash_v0(&tx, all_prevouts, vin, hash_type, None)?;
            if !verify_schnorr_bip340(&sighash, &output_xonly, &sig)? {
                return Err(BitcoinP2trError::InvalidSchnorrSignature { slot: 0 });
            }
            Ok(CheckedBitcoinP2trInput {
                spending_vin: vin,
                path: P2trSpendPath::KeyPath {
                    output_xonly,
                    sighash,
                },
            })
        }
        4 => {
            let sig_b_raw = witness[0];
            let sig_a_raw = witness[1];
            let tapscript = witness[2];
            let control_block = witness[3];

            if tapscript.first() == Some(&OP_RETURN) {
                return Err(BitcoinP2trError::UnspendableOpReturnLeaf);
            }
            if tapscript.len() != TAPSCRIPT_2OF2_LEN
                || tapscript[0] != 0x20
                || tapscript[33] != OP_CHECKSIG
                || tapscript[34] != 0x20
                || tapscript[67] != OP_CHECKSIGADD
                || tapscript[68] != OP_2
                || tapscript[69] != OP_EQUAL
            {
                return Err(BitcoinP2trError::UnsupportedTapscriptTemplate);
            }
            if control_block.len() < 33 || !(control_block.len() - 33).is_multiple_of(32) {
                return Err(BitcoinP2trError::InvalidControlBlock(
                    "control block length must be 33 + 32*m",
                ));
            }
            let merkle_depth = (control_block.len() - 33) / 32;
            if merkle_depth > 128 {
                return Err(BitcoinP2trError::InvalidControlBlock(
                    "control block depth exceeds BIP-341 limit 128",
                ));
            }
            let leaf_version = control_block[0] & 0xfe;
            if leaf_version != TAPSCRIPT_LEAF_VERSION {
                return Err(BitcoinP2trError::InvalidControlBlock(
                    "unsupported Tapscript leaf version",
                ));
            }
            let internal_xonly: [u8; 32] = control_block[1..33]
                .try_into()
                .expect("32B internal x-only pubkey");
            let leaf_hash = tapleaf_hash(leaf_version, tapscript);
            let mut root = leaf_hash;
            for chunk in control_block[33..].chunks_exact(32) {
                let sib: [u8; 32] = chunk.try_into().expect("32B sibling");
                root = tapbranch_hash(&root, &sib);
            }
            let (derived_output, derived_parity) =
                taproot_tweak_pubkey(&internal_xonly, Some(&root))?;
            if derived_output != output_xonly || derived_parity != (control_block[0] & 1) {
                return Err(BitcoinP2trError::ControlBlockCommitmentMismatch);
            }

            let xpk_a: [u8; 32] = tapscript[1..33].try_into().expect("32B xpk_a");
            let xpk_b: [u8; 32] = tapscript[35..67].try_into().expect("32B xpk_b");
            let (sig_a, ht_a) = parse_taproot_sig(sig_a_raw)?;
            let (sig_b, ht_b) = parse_taproot_sig(sig_b_raw)?;
            let sighash_a = taproot_sighash_v0(&tx, all_prevouts, vin, ht_a, Some(leaf_hash))?;
            let sighash_b = taproot_sighash_v0(&tx, all_prevouts, vin, ht_b, Some(leaf_hash))?;
            if !verify_schnorr_bip340(&sighash_a, &xpk_a, &sig_a)? {
                return Err(BitcoinP2trError::InvalidSchnorrSignature { slot: 0 });
            }
            if !verify_schnorr_bip340(&sighash_b, &xpk_b, &sig_b)? {
                return Err(BitcoinP2trError::InvalidSchnorrSignature { slot: 1 });
            }
            Ok(CheckedBitcoinP2trInput {
                spending_vin: vin,
                path: P2trSpendPath::ScriptPathTwoOfTwo {
                    internal_xonly,
                    output_xonly,
                    tapscript_keys: [xpk_a, xpk_b],
                    tapleaf_hash: leaf_hash,
                    control_block_len: control_block.len(),
                    merkle_depth,
                    sighash_a,
                    sighash_b,
                },
            })
        }
        items => Err(BitcoinP2trError::UnsupportedWitnessStack { items }),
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
    fn qpvm_tap_01_official_bip341_vector_and_mutations() {
        let internal: [u8; 32] =
            hex_vec("e0dfe2300b0dd746a3f8674dfd4525623639042569d829c7f0eed9602d263e6f")
                .try_into()
                .unwrap();
        let s1 = hex_vec("2072ea6adcf1d371dea8fba1035a09f3d24ed5a059799bae114084130ee5898e69ac");
        let s2 = hex_vec("202352d137f2f3ab38d1eaa976758873377fa5ebb817372c71e2c542313d4abda8ac");
        let s3 = hex_vec("207337c0dd4253cb86f2c43a2351aadd82cccb12a172cd120452b9bb8324f2186aac");
        let base = tapbranch_hash(
            &tapleaf_hash(0xc0, &s1),
            &tapbranch_hash(&tapleaf_hash(0xc0, &s2), &tapleaf_hash(0xc0, &s3)),
        );
        assert_eq!(
            base.as_slice(),
            hex_vec("ccbd66c6f7e8fdab47b3a486f59d28262be857f30d4773f2d5ea47f7761ce0e2").as_slice()
        );

        let mut manifest = Vec::with_capacity(194);
        manifest.push(1);
        manifest.extend_from_slice(&sha256(b"synthetic-network"));
        manifest.extend_from_slice(&sha256(b"contract-nonce"));
        manifest.push(1); // WHIR backend label
        manifest.extend_from_slice(&internal);
        manifest.extend_from_slice(&base);
        manifest.extend_from_slice(&sha256(b"synthetic-shadow-id"));
        manifest.extend_from_slice(&sha256(b"policy"));
        assert_eq!(manifest.len(), 194);

        let (adj_script, _) = qpvm_tap_adjunct_script(&manifest).unwrap();
        let adj_leaf = tapleaf_hash(0xc0, &adj_script);
        let top_root = tapbranch_hash(&adj_leaf, &base);
        let (out_x, parity) = taproot_tweak_pubkey(&internal, Some(&top_root)).unwrap();
        let mut spk = [0u8; 34];
        spk[0] = 0x51;
        spk[1] = 0x20;
        spk[2..34].copy_from_slice(&out_x);

        let mut cb = Vec::with_capacity(65);
        cb.push(0xc0 | parity);
        cb.extend_from_slice(&internal);
        cb.extend_from_slice(&base);

        let info = verify_qpvm_tap_adjunct(&manifest, &cb, &spk).unwrap();
        assert_eq!(info.output_xonly, out_x);
        assert_eq!(info.output_parity, parity);

        // Mutations must fail closed.
        for pos in [0, 1, 33, 65, 66, 98, 130, 162] {
            let mut bad_m = manifest.clone();
            bad_m[pos] ^= 1;
            assert!(verify_qpvm_tap_adjunct(&bad_m, &cb, &spk).is_err());
        }
        for pos in [0, 1, 33, 64] {
            let mut bad_cb = cb.clone();
            bad_cb[pos] ^= 1;
            assert!(verify_qpvm_tap_adjunct(&manifest, &bad_cb, &spk).is_err());
        }
        let mut bad_spk = spk;
        bad_spk[33] ^= 1;
        assert!(verify_qpvm_tap_adjunct(&manifest, &cb, &bad_spk).is_err());
    }
}
