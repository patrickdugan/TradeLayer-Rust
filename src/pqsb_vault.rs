//! Canonical bare PQSB-Legacy script recognition, deterministic Vault IDs,
//! positional `vin`/`vout` extraction (skipping `OP_RETURN` and P2A `0x51024e73`),
//! and legacy SIGHASH_ALL co-signature verification for TradeLayer-Rust.
//!
//! Treats upstream `EspressoSystems/PQSB` (`legacy_four`) strictly as a black-box
//! custody signer: no PQSB script rewriting, no pinned-position experiments, and
//! no Mode 7/8 solver kernels live in this module.

use crate::admission::{AdmissionNetwork, ParentOutpoint, ParentOutput};
use crate::channel_witness_audit::{check_der_all, Cursor};
use crate::hash256::{double_sha256, sha256};
use crate::read_only::{inspect_transaction, ScanError, MAX_IO_COUNT, MAX_RAW_TRANSACTION};
use crate::secp256k1::{verify_ecdsa_digest, SecpError};

/// BIP 431 Pay-to-Anchor (`OP_1 <0x4e73>`), always ignored by reference-output extractors.
pub const P2A_SCRIPT_PUBKEY: [u8; 4] = [0x51, 0x02, 0x4e, 0x73];
/// Canonical prefix for bare PQSB-Legacy vault identifiers (`pqsb1_<64 lowercase hex>`).
pub const PQSB_VAULT_ID_PREFIX: &str = "pqsb1_";
/// Bitcoin Legacy consensus script size ceiling.
pub const MAX_LEGACY_SCRIPT_BYTES: usize = 10_000;
/// Bitcoin Legacy consensus non-push opcode ceiling.
pub const MAX_LEGACY_SCRIPT_OPS: usize = 201;
/// Minimum realistic size of an Espresso four-component bare PQSB-Legacy script.
pub const MIN_PQSB_LEGACY_SCRIPT_BYTES: usize = 200;
/// Only SIGHASH_ALL (0x01) is accepted for PQSB-Legacy custody spends.
pub const SIGHASH_ALL: u8 = 0x01;

const OP_0: u8 = 0x00;
const OP_PUSHDATA1: u8 = 0x4c;
const OP_PUSHDATA2: u8 = 0x4d;
const OP_PUSHDATA4: u8 = 0x4e;
const OP_1: u8 = 0x51;
const OP_16: u8 = 0x60;
const OP_RETURN: u8 = 0x6a;
const OP_DEPTH: u8 = 0x74;
const OP_EQUALVERIFY: u8 = 0x88;
const OP_MIN: u8 = 0xa3;
const OP_SHA1: u8 = 0xa7;
const OP_CODESEPARATOR: u8 = 0xab;
const OP_CHECKSIG: u8 = 0xac;
const OP_CHECKSIGVERIFY: u8 = 0xad;
const OP_CHECKMULTISIGVERIFY: u8 = 0xaf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PqsbScriptError {
    WrappedScriptForbidden(&'static str),
    ScriptSizeOutOfBounds { len: usize },
    OpLimitExceeded { ops: usize },
    TruncatedPush,
    NotPqsbLegacyTemplate(&'static str),
    MalformedTransaction(ScanError),
    MissingInput { vin: usize },
    UnexpectedWitness,
    NonPushScriptSig,
    ScriptSigDepthMismatch { expected: usize, got: usize },
    MalformedCosigSignature,
    NonAllSighash { sighash: u8 },
    InvalidCosigSignature,
    Cryptography(SecpError),
    UnsupportedSenderScript,
    InvalidHook(&'static str),
}

impl core::fmt::Display for PqsbScriptError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for PqsbScriptError {}

impl From<ScanError> for PqsbScriptError {
    fn from(value: ScanError) -> Self {
        Self::MalformedTransaction(value)
    }
}

/// Structural metadata extracted from a validated bare PQSB-Legacy scriptPubKey.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PqsbLegacyScriptInfo {
    pub script_len: usize,
    pub op_count: usize,
    pub expected_scriptsig_items: usize,
    pub cosig_pubkey: [u8; 33],
    pub separator_count: usize,
    pub multisig_verify_count: usize,
}

/// Canonical bare PQSB-Legacy vault identifier: `pqsb1_` + lowercase hex `SHA256(scriptPubKey)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PqsbVaultId {
    digest: [u8; 32],
    encoded: String,
}

impl PqsbVaultId {
    pub fn from_bare_script(script_pubkey: &[u8]) -> Result<Self, PqsbScriptError> {
        let _ = inspect_bare_pqsb_legacy_script(script_pubkey)?;
        let digest = sha256(script_pubkey);
        let encoded = format!("{PQSB_VAULT_ID_PREFIX}{}", hex_lower(&digest));
        Ok(Self { digest, encoded })
    }

    pub const fn digest(&self) -> [u8; 32] {
        self.digest
    }

    pub fn as_str(&self) -> &str {
        &self.encoded
    }

    pub fn is_valid_str(value: &str) -> bool {
        let Some(hex_part) = value.strip_prefix(PQSB_VAULT_ID_PREFIX) else {
            return false;
        };
        hex_part.len() == 64
            && hex_part
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }
}

pub fn is_op_return_script(script: &[u8]) -> bool {
    script.first() == Some(&OP_RETURN)
}

pub fn is_p2a_script(script: &[u8]) -> bool {
    script == P2A_SCRIPT_PUBKEY
}

pub fn is_ignored_output_script(script: &[u8]) -> bool {
    is_op_return_script(script) || is_p2a_script(script)
}

pub fn is_p2pkh_script(script: &[u8]) -> bool {
    script.len() == 25 && script[..3] == [0x76, 0xa9, 20] && script[23..] == [0x88, 0xac]
}

pub fn is_p2sh_script(script: &[u8]) -> bool {
    script.len() == 23 && script[..2] == [0xa9, 20] && script[22] == 0x87
}

pub fn is_p2wpkh_script(script: &[u8]) -> bool {
    script.len() == 22 && script[..2] == [0x00, 20]
}

pub fn is_p2wsh_script(script: &[u8]) -> bool {
    script.len() == 34 && script[..2] == [0x00, 32]
}

pub fn is_p2tr_script(script: &[u8]) -> bool {
    script.len() == 34 && script[..2] == [0x51, 32]
}

#[derive(Debug, Clone, Copy)]
enum ScriptToken<'a> {
    Op(u8),
    Push(&'a [u8]),
}

fn parse_script_tokens(script: &[u8]) -> Result<(Vec<ScriptToken<'_>>, usize), PqsbScriptError> {
    let mut tokens = Vec::new();
    let mut ops = 0usize;
    let mut last_small_int: Option<usize> = None;
    let mut i = 0usize;
    while i < script.len() {
        let op = script[i];
        i += 1;
        if (1..OP_PUSHDATA1).contains(&op) {
            let len = usize::from(op);
            let data = script
                .get(i..i.saturating_add(len))
                .ok_or(PqsbScriptError::TruncatedPush)?;
            tokens.push(ScriptToken::Push(data));
            last_small_int = None;
            i += len;
        } else if op == OP_PUSHDATA1 {
            let len = usize::from(*script.get(i).ok_or(PqsbScriptError::TruncatedPush)?);
            i += 1;
            let data = script
                .get(i..i.saturating_add(len))
                .ok_or(PqsbScriptError::TruncatedPush)?;
            tokens.push(ScriptToken::Push(data));
            last_small_int = None;
            i += len;
        } else if op == OP_PUSHDATA2 {
            let len_bytes: [u8; 2] = script
                .get(i..i.saturating_add(2))
                .ok_or(PqsbScriptError::TruncatedPush)?
                .try_into()
                .map_err(|_| PqsbScriptError::TruncatedPush)?;
            let len = usize::from(u16::from_le_bytes(len_bytes));
            i += 2;
            let data = script
                .get(i..i.saturating_add(len))
                .ok_or(PqsbScriptError::TruncatedPush)?;
            tokens.push(ScriptToken::Push(data));
            last_small_int = None;
            i += len;
        } else if op == OP_PUSHDATA4 {
            let len_bytes: [u8; 4] = script
                .get(i..i.saturating_add(4))
                .ok_or(PqsbScriptError::TruncatedPush)?
                .try_into()
                .map_err(|_| PqsbScriptError::TruncatedPush)?;
            let len = usize::try_from(u32::from_le_bytes(len_bytes))
                .map_err(|_| PqsbScriptError::TruncatedPush)?;
            i += 4;
            let data = script
                .get(i..i.saturating_add(len))
                .ok_or(PqsbScriptError::TruncatedPush)?;
            tokens.push(ScriptToken::Push(data));
            last_small_int = None;
            i += len;
        } else {
            if op > OP_16 {
                ops += 1;
            }
            if op == 0xae || op == OP_CHECKMULTISIGVERIFY {
                // Bitcoin Core consensus counts nPubKeys for OP_CHECKMULTISIG(VERIFY).
                ops += last_small_int.unwrap_or(20);
            }
            last_small_int = if (OP_1..=OP_16).contains(&op) {
                Some(usize::from(op - OP_1 + 1))
            } else {
                None
            };
            tokens.push(ScriptToken::Op(op));
        }
    }
    Ok((tokens, ops))
}

fn decode_small_positive_scriptnum(token: ScriptToken<'_>) -> Option<usize> {
    match token {
        ScriptToken::Op(op) if (OP_1..=OP_16).contains(&op) => Some(usize::from(op - OP_1 + 1)),
        ScriptToken::Push([b]) if *b > 0 && (*b & 0x80) == 0 => Some(usize::from(*b)),
        ScriptToken::Push([lo, hi]) if (*hi & 0x80) == 0 => {
            Some(usize::from(u16::from_le_bytes([*lo, *hi])))
        }
        _ => None,
    }
}

/// Inspects a raw `scriptPubKey` and confirms it matches the canonical bare
/// Espresso `legacy_four` PQSB-Legacy lock structure within Bitcoin consensus limits.
pub fn inspect_bare_pqsb_legacy_script(
    script: &[u8],
) -> Result<PqsbLegacyScriptInfo, PqsbScriptError> {
    if is_p2sh_script(script) {
        return Err(PqsbScriptError::WrappedScriptForbidden(
            "P2SH violates 520-byte push cap",
        ));
    }
    if is_p2tr_script(script) {
        return Err(PqsbScriptError::WrappedScriptForbidden(
            "P2TR exposes quantum-vulnerable key-path spend",
        ));
    }
    if is_p2wsh_script(script) {
        return Err(PqsbScriptError::WrappedScriptForbidden(
            "P2WSH wrapper forbidden for bare PQSB-Legacy custody",
        ));
    }
    if is_p2wpkh_script(script)
        || is_p2pkh_script(script)
        || is_p2a_script(script)
        || is_op_return_script(script)
    {
        return Err(PqsbScriptError::NotPqsbLegacyTemplate(
            "standard/anchor/data output is not bare PQSB-Legacy",
        ));
    }
    if !(MIN_PQSB_LEGACY_SCRIPT_BYTES..=MAX_LEGACY_SCRIPT_BYTES).contains(&script.len()) {
        return Err(PqsbScriptError::ScriptSizeOutOfBounds { len: script.len() });
    }

    let (tokens, ops) = parse_script_tokens(script)?;
    if ops > MAX_LEGACY_SCRIPT_OPS {
        return Err(PqsbScriptError::OpLimitExceeded { ops });
    }
    if tokens.len() < 16 {
        return Err(PqsbScriptError::NotPqsbLegacyTemplate("too few tokens"));
    }

    // Prefix: OP_DEPTH <items> OP_EQUALVERIFY <33B compressed pubkey> OP_CHECKSIGVERIFY
    if !matches!(tokens[0], ScriptToken::Op(OP_DEPTH)) {
        return Err(PqsbScriptError::NotPqsbLegacyTemplate("missing OP_DEPTH"));
    }
    let expected_scriptsig_items = decode_small_positive_scriptnum(tokens[1])
        .ok_or(PqsbScriptError::NotPqsbLegacyTemplate("invalid depth push"))?;
    if !matches!(tokens[2], ScriptToken::Op(OP_EQUALVERIFY)) {
        return Err(PqsbScriptError::NotPqsbLegacyTemplate(
            "missing depth OP_EQUALVERIFY",
        ));
    }
    let cosig_pubkey: [u8; 33] = match tokens[3] {
        ScriptToken::Push(bytes) if bytes.len() == 33 && (bytes[0] == 0x02 || bytes[0] == 0x03) => {
            bytes.try_into().expect("33-byte compressed pubkey")
        }
        _ => {
            return Err(PqsbScriptError::NotPqsbLegacyTemplate(
                "missing 33-byte compressed co-sign pubkey",
            ))
        }
    };
    if !matches!(tokens[4], ScriptToken::Op(OP_CHECKSIGVERIFY)) {
        return Err(PqsbScriptError::NotPqsbLegacyTemplate(
            "missing co-sign OP_CHECKSIGVERIFY",
        ));
    }
    if !matches!(tokens.last(), Some(ScriptToken::Op(OP_CHECKSIG))) {
        return Err(PqsbScriptError::NotPqsbLegacyTemplate(
            "missing trailing OP_CHECKSIG",
        ));
    }

    let mut separator_count = 0usize;
    let mut multisig_verify_count = 0usize;
    let mut sha1_count = 0usize;
    let mut min_count = 0usize;
    for tok in &tokens {
        if let ScriptToken::Op(op) = tok {
            match *op {
                OP_CODESEPARATOR => separator_count += 1,
                OP_CHECKMULTISIGVERIFY => multisig_verify_count += 1,
                OP_SHA1 => sha1_count += 1,
                OP_MIN => min_count += 1,
                _ => {}
            }
        }
    }
    if separator_count < 4 || multisig_verify_count < 3 || sha1_count < 4 || min_count < 4 {
        return Err(PqsbScriptError::NotPqsbLegacyTemplate(
            "missing four-component PQSB-Legacy structure",
        ));
    }

    Ok(PqsbLegacyScriptInfo {
        script_len: script.len(),
        op_count: ops,
        expected_scriptsig_items,
        cosig_pubkey,
        separator_count,
        multisig_verify_count,
    })
}

/// Verified bare PQSB-Legacy co-signature and structural depth check on input `vin`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedPqsbCosig {
    pub vault_id: PqsbVaultId,
    pub cosig_pubkey: [u8; 33],
    pub cosig_digest: [u8; 32],
    pub scriptsig_items: usize,
}

fn strip_codeseparators(script: &[u8]) -> Result<Vec<u8>, PqsbScriptError> {
    let mut out = Vec::with_capacity(script.len());
    let mut i = 0usize;
    while i < script.len() {
        let start = i;
        let op = script[i];
        i += 1;
        if (1..OP_PUSHDATA1).contains(&op) {
            let len = usize::from(op);
            let end = i.saturating_add(len);
            if end > script.len() {
                return Err(PqsbScriptError::TruncatedPush);
            }
            out.extend_from_slice(&script[start..end]);
            i = end;
        } else if op == OP_PUSHDATA1 {
            let len = usize::from(*script.get(i).ok_or(PqsbScriptError::TruncatedPush)?);
            i += 1;
            let end = i.saturating_add(len);
            if end > script.len() {
                return Err(PqsbScriptError::TruncatedPush);
            }
            out.extend_from_slice(&script[start..end]);
            i = end;
        } else if op == OP_PUSHDATA2 {
            let len_bytes: [u8; 2] = script
                .get(i..i.saturating_add(2))
                .ok_or(PqsbScriptError::TruncatedPush)?
                .try_into()
                .map_err(|_| PqsbScriptError::TruncatedPush)?;
            i += 2;
            let end = i.saturating_add(usize::from(u16::from_le_bytes(len_bytes)));
            if end > script.len() {
                return Err(PqsbScriptError::TruncatedPush);
            }
            out.extend_from_slice(&script[start..end]);
            i = end;
        } else if op == OP_PUSHDATA4 {
            let len_bytes: [u8; 4] = script
                .get(i..i.saturating_add(4))
                .ok_or(PqsbScriptError::TruncatedPush)?
                .try_into()
                .map_err(|_| PqsbScriptError::TruncatedPush)?;
            i += 4;
            let len = usize::try_from(u32::from_le_bytes(len_bytes))
                .map_err(|_| PqsbScriptError::TruncatedPush)?;
            let end = i.saturating_add(len);
            if end > script.len() {
                return Err(PqsbScriptError::TruncatedPush);
            }
            out.extend_from_slice(&script[start..end]);
            i = end;
        } else if op != OP_CODESEPARATOR {
            out.push(op);
        }
    }
    Ok(out)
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

fn compact_der_sig(item: &[u8]) -> Result<[u8; 64], PqsbScriptError> {
    check_der_all(item).map_err(|_| PqsbScriptError::MalformedCosigSignature)?;
    let r_len = usize::from(item[3]);
    let s_len = usize::from(item[5 + r_len]);
    let mut compact = [0u8; 64];
    for (slot, integer) in [&item[4..4 + r_len], &item[6 + r_len..6 + r_len + s_len]]
        .into_iter()
        .enumerate()
    {
        let integer = if integer.len() > 1 && integer[0] == 0 {
            &integer[1..]
        } else {
            integer
        };
        if integer.len() > 32 {
            return Err(PqsbScriptError::MalformedCosigSignature);
        }
        let end = (slot + 1) * 32;
        compact[end - integer.len()..end].copy_from_slice(integer);
    }
    Ok(compact)
}

fn parse_push_only_scriptsig(script_sig: &[u8]) -> Result<Vec<&[u8]>, PqsbScriptError> {
    let mut items = Vec::new();
    let mut i = 0usize;
    while i < script_sig.len() {
        let op = script_sig[i];
        i += 1;
        if op == OP_0 {
            items.push(&[][..]);
        } else if (1..OP_PUSHDATA1).contains(&op) {
            let len = usize::from(op);
            let data = script_sig
                .get(i..i.saturating_add(len))
                .ok_or(PqsbScriptError::TruncatedPush)?;
            items.push(data);
            i += len;
        } else if op == OP_PUSHDATA1 {
            let len = usize::from(*script_sig.get(i).ok_or(PqsbScriptError::TruncatedPush)?);
            i += 1;
            let data = script_sig
                .get(i..i.saturating_add(len))
                .ok_or(PqsbScriptError::TruncatedPush)?;
            items.push(data);
            i += len;
        } else if op == OP_PUSHDATA2 {
            let len_bytes: [u8; 2] = script_sig
                .get(i..i.saturating_add(2))
                .ok_or(PqsbScriptError::TruncatedPush)?
                .try_into()
                .map_err(|_| PqsbScriptError::TruncatedPush)?;
            i += 2;
            let len = usize::from(u16::from_le_bytes(len_bytes));
            let data = script_sig
                .get(i..i.saturating_add(len))
                .ok_or(PqsbScriptError::TruncatedPush)?;
            items.push(data);
            i += len;
        } else if (OP_1..=OP_16).contains(&op) || op == 0x4f {
            // Small integer push (OP_1..OP_16 / OP_1NEGATE) counts as one stack item.
            items.push(&script_sig[i - 1..i]);
        } else {
            return Err(PqsbScriptError::NonPushScriptSig);
        }
    }
    Ok(items)
}

type ParsedTxInput<'a> = (&'a [u8], &'a [u8], &'a [u8], Vec<&'a [u8]>);

struct ParsedRawTx<'a> {
    version: &'a [u8],
    inputs: Vec<ParsedTxInput<'a>>,
    outputs: Vec<(u64, &'a [u8], &'a [u8])>,
    locktime: &'a [u8],
    txid_raw: [u8; 32],
}

fn parse_raw_tx(raw: &[u8]) -> Result<ParsedRawTx<'_>, PqsbScriptError> {
    if raw.len() > MAX_RAW_TRANSACTION {
        return Err(ScanError::TooLong.into());
    }
    let obs = inspect_transaction(raw)?;
    let mut c = Cursor::new(raw);
    let version = c.take(4)?;
    if obs.has_witness && c.take(2)? != [0, 1] {
        return Err(PqsbScriptError::UnexpectedWitness);
    }
    let in_count = c.count()?;
    let mut inputs = Vec::with_capacity(in_count);
    for _ in 0..in_count {
        let outpoint = c.take(36)?;
        let script = c.data()?;
        let seq = c.take(4)?;
        inputs.push((outpoint, script, seq, Vec::new()));
    }
    let out_count = c.count()?;
    let mut outputs = Vec::with_capacity(out_count);
    for _ in 0..out_count {
        let start = c.offset();
        let amount = u64::from_le_bytes(c.take(8)?.try_into().expect("8-byte amount"));
        let script = c.data()?;
        let serial = &raw[start..c.offset()];
        outputs.push((amount, script, serial));
    }
    if obs.has_witness {
        for input in &mut inputs {
            let items = c.compact()?;
            if items > MAX_IO_COUNT {
                return Err(ScanError::TooLong.into());
            }
            for _ in 0..items {
                input.3.push(c.data()?);
            }
        }
    }
    let locktime = c.take(4)?;
    if c.offset() != raw.len() {
        return Err(ScanError::TrailingBytes.into());
    }
    Ok(ParsedRawTx {
        version,
        inputs,
        outputs,
        locktime,
        txid_raw: obs.txid,
    })
}

/// Verifies bare PQSB-Legacy structural depth (`OP_DEPTH`) and the leading
/// ECDSA co-signature (`SIGHASH_ALL`) at digest `W` against `prev_script_pubkey`.
/// Full 199-opcode Bitcoin Script execution of all four PQSB repetitions is
/// validated by Bitcoin Core consensus on-chain/regtest.
pub fn verify_bare_pqsb_legacy_cosig(
    raw_tx: &[u8],
    vin: usize,
    prev_script_pubkey: &[u8],
) -> Result<VerifiedPqsbCosig, PqsbScriptError> {
    let info = inspect_bare_pqsb_legacy_script(prev_script_pubkey)?;
    let vault_id = PqsbVaultId::from_bare_script(prev_script_pubkey)?;
    let tx = parse_raw_tx(raw_tx)?;
    let (_, script_sig, _, witness) = tx
        .inputs
        .get(vin)
        .ok_or(PqsbScriptError::MissingInput { vin })?;
    if !witness.is_empty() {
        return Err(PqsbScriptError::UnexpectedWitness);
    }
    let items = parse_push_only_scriptsig(script_sig)?;
    if items.len() != info.expected_scriptsig_items {
        return Err(PqsbScriptError::ScriptSigDepthMismatch {
            expected: info.expected_scriptsig_items,
            got: items.len(),
        });
    }
    let cosig_item = *items
        .last()
        .ok_or(PqsbScriptError::MalformedCosigSignature)?;
    let sighash = *cosig_item
        .last()
        .ok_or(PqsbScriptError::MalformedCosigSignature)?;
    if sighash != SIGHASH_ALL {
        return Err(PqsbScriptError::NonAllSighash { sighash });
    }
    let compact_sig = compact_der_sig(cosig_item)?;

    // Build exact Bitcoin Legacy SIGHASH_ALL preimage over strip_codeseparators(prev_script_pubkey).
    let script_code = strip_codeseparators(prev_script_pubkey)?;
    let mut preimage = Vec::with_capacity(raw_tx.len() + script_code.len() + 16);
    preimage.extend_from_slice(tx.version);
    push_varint(&mut preimage, tx.inputs.len());
    for (idx, (outpoint, _, seq, _)) in tx.inputs.iter().enumerate() {
        preimage.extend_from_slice(outpoint);
        if idx == vin {
            push_varint(&mut preimage, script_code.len());
            preimage.extend_from_slice(&script_code);
        } else {
            preimage.push(0);
        }
        preimage.extend_from_slice(seq);
    }
    push_varint(&mut preimage, tx.outputs.len());
    for (_, _, serial) in &tx.outputs {
        preimage.extend_from_slice(serial);
    }
    preimage.extend_from_slice(tx.locktime);
    preimage.extend_from_slice(&u32::from(SIGHASH_ALL).to_le_bytes());

    let digest = double_sha256(&preimage);
    match verify_ecdsa_digest(&digest, &info.cosig_pubkey, &compact_sig) {
        Ok(true) => Ok(VerifiedPqsbCosig {
            vault_id,
            cosig_pubkey: info.cosig_pubkey,
            cosig_digest: digest,
            scriptsig_items: items.len(),
        }),
        Ok(false) | Err(SecpError::InvalidSignature) => Err(PqsbScriptError::InvalidCosigSignature),
        Err(err) => Err(PqsbScriptError::Cryptography(err)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputScriptKind {
    PqsbLegacyBare,
    P2wsh,
    P2wpkh,
    P2pkh,
    P2sh,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PositionalOutput {
    pub raw_vout: u32,
    pub ref_index: usize,
    pub satoshis: u64,
    pub kind: OutputScriptKind,
    pub identifier: String,
    pub script_pubkey: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PositionalTxIo {
    pub txid_raw: [u8; 32],
    pub txid_display: [u8; 32],
    pub vin0_outpoint: ParentOutpoint,
    pub sender_kind: OutputScriptKind,
    pub sender_identifier: String,
    pub sender_satoshis: u64,
    /// Ordered spendable outputs skipping `OP_RETURN` and P2A (`0x51024e73`).
    pub spendable_outputs: Vec<PositionalOutput>,
    /// Raw `(vout, payload)` for each `OP_RETURN` pushdata output.
    pub op_returns: Vec<(u32, Vec<u8>)>,
    /// Raw `vout` indices carrying P2A (`0x51024e73`) fee-bump anchors.
    pub p2a_vouts: Vec<u32>,
}

/// Classifies a spendable `scriptPubKey` into `(kind, canonical_identifier)`.
/// Explicitly returns `None` for `OP_RETURN` and P2A (`0x51024e73`) outputs.
pub fn classify_output_script(
    network: AdmissionNetwork,
    script: &[u8],
) -> Option<(OutputScriptKind, String)> {
    if is_ignored_output_script(script) {
        return None;
    }
    if is_p2pkh_script(script) {
        let hash: [u8; 20] = script[3..23].try_into().ok()?;
        let version = match network {
            AdmissionNetwork::Mainnet => 0x00,
            AdmissionNetwork::Testnet | AdmissionNetwork::Regtest => 0x6f,
        };
        return Some((OutputScriptKind::P2pkh, base58check(version, &hash)));
    }
    if is_p2sh_script(script) {
        let hash: [u8; 20] = script[2..22].try_into().ok()?;
        let version = match network {
            AdmissionNetwork::Mainnet => 0x05,
            AdmissionNetwork::Testnet | AdmissionNetwork::Regtest => 0xc4,
        };
        return Some((OutputScriptKind::P2sh, base58check(version, &hash)));
    }
    if is_p2wpkh_script(script) {
        return Some((
            OutputScriptKind::P2wpkh,
            bech32_v0_program_address(network, &script[2..22])?,
        ));
    }
    if is_p2wsh_script(script) {
        return Some((
            OutputScriptKind::P2wsh,
            bech32_v0_program_address(network, &script[2..34])?,
        ));
    }
    if let Ok(vault_id) = PqsbVaultId::from_bare_script(script) {
        return Some((OutputScriptKind::PqsbLegacyBare, vault_id.encoded));
    }
    None
}

fn extract_op_return_data(script: &[u8]) -> Option<Vec<u8>> {
    if script.first() != Some(&OP_RETURN) {
        return None;
    }
    if script.len() == 1 {
        return Some(Vec::new());
    }
    let op = script[1];
    if (1..OP_PUSHDATA1).contains(&op) {
        let len = usize::from(op);
        return script.get(2..2 + len).map(|s| s.to_vec());
    }
    if op == OP_PUSHDATA1 {
        let len = usize::from(*script.get(2)?);
        return script.get(3..3 + len).map(|s| s.to_vec());
    }
    if op == OP_PUSHDATA2 {
        let len = usize::from(u16::from_le_bytes(script.get(2..4)?.try_into().ok()?));
        return script.get(4..4 + len).map(|s| s.to_vec());
    }
    None
}

/// Extracts canonical positional sender (`vin[0]`) and reference outputs
/// (`spendable_outputs[0]`, `spendable_outputs[1]`, ...) from a raw Bitcoin
/// transaction, explicitly ignoring `OP_RETURN` and P2A (`0x51024e73`) outputs.
pub fn extract_positional_io(
    network: AdmissionNetwork,
    raw_tx: &[u8],
    parent_vin0: &ParentOutput,
) -> Result<PositionalTxIo, PqsbScriptError> {
    let tx = parse_raw_tx(raw_tx)?;
    let (outpoint_bytes, _, _, _) = tx
        .inputs
        .first()
        .ok_or(PqsbScriptError::MissingInput { vin: 0 })?;
    let txid_raw: [u8; 32] = outpoint_bytes[..32].try_into().expect("32-byte prev txid");
    let vout = u32::from_le_bytes(outpoint_bytes[32..36].try_into().expect("4-byte vout"));
    let vin0_outpoint = ParentOutpoint { txid_raw, vout };

    let (sender_kind, sender_identifier) =
        classify_output_script(network, &parent_vin0.script_pubkey)
            .ok_or(PqsbScriptError::UnsupportedSenderScript)?;

    let mut spendable_outputs = Vec::new();
    let mut op_returns = Vec::new();
    let mut p2a_vouts = Vec::new();

    for (raw_idx, (satoshis, script, _)) in tx.outputs.iter().enumerate() {
        let raw_vout = raw_idx as u32;
        if is_p2a_script(script) {
            p2a_vouts.push(raw_vout);
            continue;
        }
        if is_op_return_script(script) {
            if let Some(data) = extract_op_return_data(script) {
                op_returns.push((raw_vout, data));
            }
            continue;
        }
        if let Some((kind, identifier)) = classify_output_script(network, script) {
            let ref_index = spendable_outputs.len();
            spendable_outputs.push(PositionalOutput {
                raw_vout,
                ref_index,
                satoshis: *satoshis,
                kind,
                identifier,
                script_pubkey: script.to_vec(),
            });
        }
    }

    let mut txid_display = tx.txid_raw;
    txid_display.reverse();

    Ok(PositionalTxIo {
        txid_raw: tx.txid_raw,
        txid_display,
        vin0_outpoint,
        sender_kind,
        sender_identifier,
        sender_satoshis: parent_vin0.amount_satoshis,
        spendable_outputs,
        op_returns,
        p2a_vouts,
    })
}

/// Optional reserved post-quantum balance-shift attestation hook (e.g., off-chain
/// ML-DSA-44 signature bound to `withdrawAuthority`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PqAttestationHook {
    pub scheme: String,
    pub digest_hex: String,
}

impl PqAttestationHook {
    pub fn parse(raw: &str) -> Result<Option<Self>, PqsbScriptError> {
        if raw.is_empty() {
            return Ok(None);
        }
        let Some((scheme, digest)) = raw.split_once(':') else {
            return Err(PqsbScriptError::InvalidHook(
                "hook must be <scheme>:<hexDigest>",
            ));
        };
        if !matches!(scheme, "mldsa44" | "mldsa65" | "slhdsa128s") {
            return Err(PqsbScriptError::InvalidHook("unsupported PQ hook scheme"));
        }
        if !(16..=128).contains(&digest.len())
            || !digest.len().is_multiple_of(2)
            || !digest.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(PqsbScriptError::InvalidHook(
                "PQ hook digest must be 8..=64 bytes of hex",
            ));
        }
        Ok(Some(Self {
            scheme: scheme.to_owned(),
            digest_hex: digest.to_ascii_lowercase(),
        }))
    }

    pub fn encode(&self) -> String {
        format!("{}:{}", self.scheme, self.digest_hex)
    }
}

/// Computes the canonical domain-separated SHA-256 commitment for an off-chain
/// ML-DSA-44 balance-shift attestation bound to both `withdrawAuthority` keys.
pub fn compute_pq_balance_shift_digest(
    from_channel: &str,
    to_channel: &str,
    rollover_seq: u64,
    deltas: &[(u32, i128, i128, u128)],
    withdraw_authority_a: &str,
    withdraw_authority_b: &str,
) -> [u8; 32] {
    let mut preimage = Vec::new();
    preimage.extend_from_slice(b"TL-PQSB-ROLLOVER-BALANCE-SHIFT-V1|");
    preimage.extend_from_slice(from_channel.as_bytes());
    preimage.push(b'|');
    preimage.extend_from_slice(to_channel.as_bytes());
    preimage.push(b'|');
    preimage.extend_from_slice(&rollover_seq.to_be_bytes());
    preimage.push(b'|');
    preimage.extend_from_slice(withdraw_authority_a.as_bytes());
    preimage.push(b'|');
    preimage.extend_from_slice(withdraw_authority_b.as_bytes());
    for (prop_id, d_a, d_b, fee) in deltas {
        preimage.push(b'|');
        preimage.extend_from_slice(&prop_id.to_be_bytes());
        preimage.extend_from_slice(&d_a.to_be_bytes());
        preimage.extend_from_slice(&d_b.to_be_bytes());
        preimage.extend_from_slice(&fee.to_be_bytes());
    }
    sha256(&preimage)
}

/// Encodes a SegWit v0 witness program (20-byte P2WPKH or 32-byte P2WSH) as Bech32.
pub fn bech32_v0_program_address(network: AdmissionNetwork, program: &[u8]) -> Option<String> {
    if program.len() != 20 && program.len() != 32 {
        return None;
    }
    let hrp = match network {
        AdmissionNetwork::Mainnet => "bc",
        AdmissionNetwork::Testnet => "tb",
        AdmissionNetwork::Regtest => "bcrt",
    };
    const CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    const GENERATOR: [u32; 5] = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
    let mut data = vec![0u8];
    let (mut acc, mut bits) = (0u32, 0u32);
    for byte in program {
        acc = (acc << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            data.push(((acc >> bits) & 31) as u8);
        }
    }
    if bits > 0 {
        data.push(((acc << (5 - bits)) & 31) as u8);
    }
    let mut values: Vec<u8> = hrp.bytes().map(|b| b >> 5).collect();
    values.push(0);
    values.extend(hrp.bytes().map(|b| b & 31));
    values.extend(&data);
    values.extend([0; 6]);
    let mut checksum = 1u32;
    for value in values {
        let top = checksum >> 25;
        checksum = ((checksum & 0x1ff_ffff) << 5) ^ u32::from(value);
        for (bit, gen) in GENERATOR.iter().enumerate() {
            if (top >> bit) & 1 == 1 {
                checksum ^= gen;
            }
        }
    }
    let polymod = checksum ^ 1;
    let mut out = format!("{hrp}1");
    for value in &data {
        out.push(CHARSET[usize::from(*value)] as char);
    }
    for index in 0..6 {
        out.push(CHARSET[((polymod >> (5 * (5 - index))) & 31) as usize] as char);
    }
    Some(out)
}

fn base58check(version: u8, hash: &[u8; 20]) -> String {
    const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let mut payload = Vec::with_capacity(25);
    payload.push(version);
    payload.extend_from_slice(hash);
    let checksum = double_sha256(&payload);
    payload.extend_from_slice(&checksum[..4]);
    let leading = payload.iter().take_while(|b| **b == 0).count();
    let mut digits = Vec::new();
    for byte in &payload {
        let mut carry = u32::from(*byte);
        for d in &mut digits {
            carry += u32::from(*d) << 8;
            *d = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let mut out = String::new();
    out.extend(core::iter::repeat_n('1', leading));
    out.extend(
        digits
            .iter()
            .rev()
            .map(|d| ALPHABET[usize::from(*d)] as char),
    );
    out
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[usize::from(b >> 4)] as char);
        s.push(HEX[usize::from(b & 0x0f)] as char);
    }
    s
}
