//! `tradelayer-whir-infer`: Pure-Rust TradeLayer Slot 0x03 (`tl-whir-infer-v1`) live Bitcoin
//! regtest/Testnet4 indexer, multi-node replay/rollback CLI, and offline Testnet4 transaction
//! preparation tool.
//!
//! Zero third-party crates, `#![forbid(unsafe_code)]`, Rust 1.90.0 offline compliant.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use tradelayer_core::admission::{
    AdmissionContext, AdmissionNetwork, ParentOutpoint, ParentOutput, ParentOutputSource,
    ParentSourceError,
};
use tradelayer_core::admission_rpc::RpcPrevoutSource;
use tradelayer_core::bitcoin_inclusion::BitcoinPowProfile;
use tradelayer_core::bitcoin_witness_binding::BitcoinWitnessRules;
use tradelayer_core::chain::{BlockHeader, BlockId, Tip};
use tradelayer_core::client::{RpcAuth, RpcClient, RpcValue};
use tradelayer_core::consensus_source::{
    SourceBlockMode, SourceConsensusConfig, SourceConsensusPolicy, SourceDisposition,
    UnverifiedSourceBlock,
};
use tradelayer_core::economic::{EconomicConfig, EconomicState, SettlementPolicy};
use tradelayer_core::economic_chain::{
    DurableEconomicChain, EconomicChain, EconomicChainConfig, EconomicHead,
};
use tradelayer_core::joint::JointProtocolState;
use tradelayer_core::ledger::{AccountId, Ledger, Operation, PropertyId, PropertyKind, TxId};
use tradelayer_core::network_profile::TradeLayerMainnet;
use tradelayer_core::node_ingest::admit_raw_block_source_transactions;
use tradelayer_core::runtime::{block_id_text, parse_block_id};
use tradelayer_core::storage::Recovery;
use tradelayer_core::tally::FeeRoute;
use tradelayer_core::wire::{self, ParsedTransaction};
use tradelayer_core::zk_slot01::{decode_hex_fixed, encode_hex};
use tradelayer_core::zk_slot02::{
    build_merkle_tree, compute_prompt_hash, compute_prompt_leaf, compute_slot02_main_hash,
    decode_hex, derive_escrow_id, escrow_account, EscrowIdRef, ServeEscrowCreatePayload,
    ServeSettlePayload, SLOT03_ID,
};
use tradelayer_core::zk_slot03::{
    parse_network_id, slot03_double_sha256 as double_sha256, SubprocessWhirInferVerifier,
    WhirInferVerifierConfig, DEFAULT_SLOT03_VERIFY_TIMEOUT_MS, SLOT03_MODEL_PATH_ENV,
    SLOT03_SIDECAR_DIR_ENV, SLOT03_TOKENIZER_PATH_ENV, SLOT03_VERIFIER_BIN_ENV,
    SLOT03_VERIFIER_SHA256_ENV,
};
use tradelayer_core::zk_verify::ZkFeePolicy;

const ROLLBACK_LIMIT: usize = 64;
const META_FILE: &str = "slot03_meta.json";
const JOURNAL_SUBDIR: &str = "journal";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }
    let result = match args[0].as_str() {
        "sync" => cmd_sync(&args[1..]),
        "state" => cmd_state(&args[1..]),
        "encode-escrow-create" => cmd_encode_escrow_create(&args[1..]),
        "encode-settle" => cmd_encode_settle(&args[1..]),
        "build-prompt-tree" => cmd_build_prompt_tree(&args[1..]),
        "derive-escrow-id" => cmd_derive_escrow_id(&args[1..]),
        "prepare-testnet4" => cmd_prepare_testnet4(&args[1..]),
        other => Err(format!("unknown subcommand '{other}'")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("tradelayer-whir-infer error: {err}");
            ExitCode::from(1)
        }
    }
}

fn print_usage() {
    println!(
        "\
tradelayer-whir-infer — TradeLayer Slot 0x03 (tl-whir-infer-v1) WHIR-Infer Node & CLI

SUBCOMMANDS:
  sync                  Sync regtest/testnet4 blocks from bitcoind and verify Slot 0x03 proofs
  state                 Print current balances, Slot 0x03 escrows, and consensus main_hash
  encode-escrow-create  Encode 48-byte SERVE_ESCROW_CREATE (0x29, slot_id=3) OP_RETURN frame
  encode-settle         Encode 47-byte compact or 75-byte full SERVE_SETTLE (0x2a) frame
  build-prompt-tree     Build SHA-256 Merkle root & per-prompt proofs for authorized prompts
  derive-escrow-id      Compute deterministic 32-byte escrow_id = keccak256(txid||vout||sender||prop)
  prepare-testnet4      Prepare offline unsigned Testnet4 escrow/settle raw txs (NO broadcast)"
    );
}

// ---------------------------------------------------------------------------
// Minimal CLI Flag Parser & JSON Serializer/Parser (Zero External Crates)
// ---------------------------------------------------------------------------

struct FlagMap {
    values: BTreeMap<String, String>,
    bools: BTreeSet<String>,
}

impl FlagMap {
    fn parse(args: &[String], bool_flags: &[&str]) -> Result<Self, String> {
        let mut values = BTreeMap::new();
        let mut bools = BTreeSet::new();
        let mut i = 0usize;
        while i < args.len() {
            let arg = &args[i];
            if !arg.starts_with("--") {
                return Err(format!("unexpected positional argument '{arg}'"));
            }
            if let Some((k, v)) = arg.split_once('=') {
                values.insert(k.to_owned(), v.to_owned());
                i += 1;
            } else if bool_flags.contains(&arg.as_str()) {
                bools.insert(arg.clone());
                i += 1;
            } else {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| format!("missing value for option '{arg}'"))?;
                values.insert(arg.clone(), val.clone());
                i += 2;
            }
        }
        Ok(Self { values, bools })
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    fn get_any(&self, keys: &[&str]) -> Option<&str> {
        keys.iter().find_map(|k| self.get(k))
    }

    #[allow(dead_code)]
    fn has(&self, key: &str) -> bool {
        self.bools.contains(key)
    }
}

#[derive(Debug, Clone)]
enum JsonVal {
    Null,
    Bool(bool),
    Number(String),
    Str(String),
    Array(Vec<JsonVal>),
    Object(Vec<(String, JsonVal)>),
}

impl JsonVal {
    fn to_json_string(&self) -> String {
        let mut out = String::new();
        self.write_to(&mut out);
        out
    }

    fn write_to(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Number(n) => out.push_str(n),
            Self::Str(s) => write_json_str(out, s),
            Self::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_to(out);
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
                    v.write_to(out);
                }
                out.push('}');
            }
        }
    }

    fn field(&self, name: &str) -> Option<&Self> {
        match self {
            Self::Object(entries) => entries.iter().find(|(k, _)| k == name).map(|(_, v)| v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) => n.parse::<u64>().ok(),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let code = c as u32;
                out.push_str(&format!("\\u{code:04x}"));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct MiniJsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

fn parse_json(text: &str) -> Result<JsonVal, String> {
    let mut p = MiniJsonParser {
        bytes: text.as_bytes(),
        pos: 0,
    };
    let val = p.parse_val(0)?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return Err("trailing characters in JSON".into());
    }
    Ok(val)
}

impl MiniJsonParser<'_> {
    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_val(&mut self, depth: usize) -> Result<JsonVal, String> {
        if depth > 64 {
            return Err("JSON nesting too deep".into());
        }
        self.skip_ws();
        let &b = self.bytes.get(self.pos).ok_or("unexpected EOF")?;
        match b {
            b'{' => self.parse_obj(depth + 1),
            b'[' => self.parse_arr(depth + 1),
            b'"' => self.parse_str().map(JsonVal::Str),
            b't' => self.expect(b"true").map(|()| JsonVal::Bool(true)),
            b'f' => self.expect(b"false").map(|()| JsonVal::Bool(false)),
            b'n' => self.expect(b"null").map(|()| JsonVal::Null),
            b'-' | b'0'..=b'9' => self.parse_num(),
            _ => Err(format!("unexpected JSON byte 0x{b:02x}")),
        }
    }

    fn expect(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err("invalid JSON literal".into())
        }
    }

    fn parse_obj(&mut self, depth: usize) -> Result<JsonVal, String> {
        self.pos += 1;
        let mut entries = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Ok(JsonVal::Object(entries));
        }
        loop {
            self.skip_ws();
            let k = self.parse_str()?;
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err("expected ':'".into());
            }
            self.pos += 1;
            let v = self.parse_val(depth)?;
            entries.push((k, v));
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Object(entries));
                }
                _ => return Err("expected ',' or '}'".into()),
            }
        }
    }

    fn parse_arr(&mut self, depth: usize) -> Result<JsonVal, String> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return Ok(JsonVal::Array(items));
        }
        loop {
            items.push(self.parse_val(depth)?);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Array(items));
                }
                _ => return Err("expected ',' or ']'".into()),
            }
        }
    }

    fn parse_str(&mut self) -> Result<String, String> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err("expected '\"'".into());
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let &esc = self.bytes.get(self.pos).ok_or("truncated escape")?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        _ => return Err("unsupported escape".into()),
                    }
                }
                c => out.push(c as char),
            }
        }
        Err("unterminated string".into())
    }

    fn parse_num(&mut self) -> Result<JsonVal, String> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let s = core::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid UTF-8 in number")?;
        Ok(JsonVal::Number(s.to_owned()))
    }
}

// ---------------------------------------------------------------------------
// Subcommands: Wire Encoding, Prompt Tree, Escrow ID Derivation
// ---------------------------------------------------------------------------

fn encode_op_return_script(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() > 255 {
        return Err("OP_RETURN payload exceeds 255 bytes".into());
    }
    let mut out = Vec::with_capacity(data.len() + 3);
    out.push(0x6a); // OP_RETURN
    if data.len() <= 75 {
        out.push(data.len() as u8);
    } else {
        out.push(0x4c); // OP_PUSHDATA1
        out.push(data.len() as u8);
    }
    out.extend_from_slice(data);
    Ok(out)
}

fn cmd_encode_escrow_create(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let prop_u32: u32 = flags
        .get("--property-id")
        .ok_or("missing --property-id")?
        .parse()
        .map_err(|_| "invalid --property-id")?;
    let property_id = PropertyId::try_from(prop_u32).map_err(|_| "property_id must be >= 1")?;
    let amount: u64 = flags
        .get("--amount")
        .ok_or("missing --amount")?
        .parse()
        .map_err(|_| "invalid --amount")?;
    if amount == 0 {
        return Err("--amount must be > 0".into());
    }
    let policy_hex = flags.get("--policy-hash").ok_or("missing --policy-hash")?;
    let policy_hash =
        decode_hex_fixed::<32>(policy_hex).ok_or("invalid --policy-hash (expected 64 hex)")?;

    let payload = ServeEscrowCreatePayload {
        property_id,
        amount,
        slot_id: SLOT03_ID,
        policy_hash,
    };
    let frame = payload.encode_frame();
    let script = encode_op_return_script(&frame)?;
    let out = JsonVal::Object(vec![
        ("tx_type".into(), JsonVal::Number("41".into())),
        ("slot_id".into(), JsonVal::Number(SLOT03_ID.to_string())),
        ("frame_len".into(), JsonVal::Number(frame.len().to_string())),
        ("frame_hex".into(), JsonVal::Str(encode_hex(&frame))),
        (
            "op_return_script_hex".into(),
            JsonVal::Str(encode_hex(&script)),
        ),
    ]);
    println!("{}", out.to_json_string());
    Ok(())
}

fn cmd_encode_settle(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let escrow_id = match (flags.get("--escrow-seq-id"), flags.get("--escrow-id")) {
        (Some(seq_s), None) => {
            let seq: u32 = seq_s.parse().map_err(|_| "invalid --escrow-seq-id")?;
            if seq == 0 {
                return Err("--escrow-seq-id must be >= 1".into());
            }
            EscrowIdRef::SeqId(seq)
        }
        (None, Some(id_hex)) => {
            let id =
                decode_hex_fixed::<32>(id_hex).ok_or("invalid --escrow-id (expected 64 hex)")?;
            EscrowIdRef::Full(id)
        }
        _ => return Err("provide exactly one of --escrow-seq-id or --escrow-id".into()),
    };
    let nonce: u64 = flags
        .get("--nonce")
        .ok_or("missing --nonce")?
        .parse()
        .map_err(|_| "invalid --nonce")?;
    if nonce == 0 {
        return Err("--nonce must be >= 1".into());
    }
    let bundle_hex = flags.get("--bundle-hash").ok_or("missing --bundle-hash")?;
    let bundle_hash =
        decode_hex_fixed::<32>(bundle_hex).ok_or("invalid --bundle-hash (expected 64 hex)")?;

    let payload = ServeSettlePayload {
        escrow_id,
        nonce,
        bundle_hash,
    };
    let frame = payload.encode_frame();
    let script = encode_op_return_script(&frame)?;
    let out = JsonVal::Object(vec![
        ("tx_type".into(), JsonVal::Number("42".into())),
        ("frame_len".into(), JsonVal::Number(frame.len().to_string())),
        ("frame_hex".into(), JsonVal::Str(encode_hex(&frame))),
        (
            "op_return_script_hex".into(),
            JsonVal::Str(encode_hex(&script)),
        ),
    ]);
    println!("{}", out.to_json_string());
    Ok(())
}

fn cmd_build_prompt_tree(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let raw = flags.get("--prompts").ok_or("missing --prompts")?;
    let mut prompts: Vec<Vec<u32>> = Vec::new();
    let mut leaves: Vec<[u8; 32]> = Vec::new();
    for entry in raw.split(';') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let tokens: Vec<u32> = trimmed
            .split(',')
            .map(|t| {
                t.trim()
                    .parse::<u32>()
                    .map_err(|_| format!("invalid token '{t}'"))
            })
            .collect::<Result<_, _>>()?;
        if tokens.is_empty() {
            return Err("empty prompt in --prompts".into());
        }
        let ph = compute_prompt_hash(&tokens);
        let leaf = compute_prompt_leaf(&ph, None);
        prompts.push(tokens);
        leaves.push(leaf);
    }
    let (root, proofs) = build_merkle_tree(&leaves).ok_or("no prompts provided")?;
    let mut entries = Vec::with_capacity(prompts.len());
    for (idx, tokens) in prompts.iter().enumerate() {
        let proof_json: Vec<JsonVal> = proofs[idx]
            .iter()
            .map(|step| {
                JsonVal::Object(vec![
                    ("sibling".into(), JsonVal::Str(encode_hex(&step.sibling))),
                    ("is_right".into(), JsonVal::Bool(step.is_right)),
                ])
            })
            .collect();
        entries.push(JsonVal::Object(vec![
            (
                "prompt".into(),
                JsonVal::Array(
                    tokens
                        .iter()
                        .map(|t| JsonVal::Number(t.to_string()))
                        .collect(),
                ),
            ),
            (
                "prompt_hash".into(),
                JsonVal::Str(encode_hex(&compute_prompt_hash(tokens))),
            ),
            ("leaf".into(), JsonVal::Str(encode_hex(&leaves[idx]))),
            ("merkle_proof".into(), JsonVal::Array(proof_json)),
        ]));
    }
    let out = JsonVal::Object(vec![
        (
            "authorized_prompt_root".into(),
            JsonVal::Str(encode_hex(&root)),
        ),
        ("entries".into(), JsonVal::Array(entries)),
    ]);
    println!("{}", out.to_json_string());
    Ok(())
}

fn cmd_derive_escrow_id(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let txid_hex = flags.get("--txid").ok_or("missing --txid")?;
    let txid_bytes =
        decode_hex_fixed::<32>(txid_hex).ok_or("invalid --txid (expected 64 hex display order)")?;
    let vout: u32 = flags
        .get("--vout")
        .unwrap_or("0")
        .parse()
        .map_err(|_| "invalid --vout")?;
    let sender_str = flags.get("--sender").ok_or("missing --sender")?;
    let sender = AccountId::try_from(sender_str).map_err(|_| "invalid --sender")?;
    let prop_u32: u32 = flags
        .get("--property-id")
        .ok_or("missing --property-id")?
        .parse()
        .map_err(|_| "invalid --property-id")?;
    let prop = PropertyId::try_from(prop_u32).map_err(|_| "invalid --property-id")?;
    let eid = derive_escrow_id(TxId::from_bytes(txid_bytes), vout, &sender, prop);
    let acc = escrow_account(&eid).map_err(|e| format!("escrow_account: {e}"))?;
    let out = JsonVal::Object(vec![
        ("escrow_id".into(), JsonVal::Str(encode_hex(&eid))),
        (
            "escrow_account".into(),
            JsonVal::Str(acc.as_str().to_owned()),
        ),
    ]);
    println!("{}", out.to_json_string());
    Ok(())
}

// ---------------------------------------------------------------------------
// Offline Testnet4 Raw Transaction Preparation (NO Broadcast!)
// ---------------------------------------------------------------------------

/// Decodes a BIP-173 Bech32 P2WPKH address (`tb1q...` or `bcrt1q...`) into its 22-byte
/// `OP_0 <20-byte-hash>` scriptPubKey.
fn decode_bech32_p2wpkh_script(addr: &str, expected_hrp: &str) -> Result<Vec<u8>, String> {
    const CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
    let lower = addr.to_ascii_lowercase();
    let sep = lower
        .rfind('1')
        .ok_or_else(|| format!("invalid bech32 address '{addr}'"))?;
    let hrp = &lower[..sep];
    if hrp != expected_hrp {
        return Err(format!(
            "address '{addr}' has HRP '{hrp}', expected '{expected_hrp}'"
        ));
    }
    let data_part = &lower[sep + 1..];
    if data_part.len() < 7 {
        return Err("bech32 data part too short".into());
    }
    let mut vals = Vec::with_capacity(data_part.len());
    for b in data_part.bytes() {
        let idx = CHARSET
            .iter()
            .position(|&c| c == b)
            .ok_or_else(|| format!("invalid bech32 char '{}'", b as char))?;
        vals.push(idx as u8);
    }
    // Verify Bech32 polymod checksum == 1 (SegWit v0)
    let mut chk: u32 = 1;
    let polymod_step = |c: &mut u32, v: u8| {
        let b = *c >> 25;
        *c = ((*c & 0x01ff_ffff) << 5) ^ u32::from(v);
        const GEN: [u32; 5] = [
            0x3b6a_57b2,
            0x2650_8e6d,
            0x1ea1_19fa,
            0x3d42_33dd,
            0x2a14_62b3,
        ];
        for (i, &g) in GEN.iter().enumerate() {
            if (b >> i) & 1 != 0 {
                *c ^= g;
            }
        }
    };
    for b in hrp.bytes() {
        polymod_step(&mut chk, b >> 5);
    }
    polymod_step(&mut chk, 0);
    for b in hrp.bytes() {
        polymod_step(&mut chk, b & 31);
    }
    for &v in &vals {
        polymod_step(&mut chk, v);
    }
    if chk != 1 {
        return Err(format!("bech32 checksum mismatch for '{addr}'"));
    }
    if vals[0] != 0 {
        return Err(format!("expected witness v0 for P2WPKH, got v{}", vals[0]));
    }
    let payload_5bit = &vals[1..vals.len() - 6];
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let mut prog = Vec::with_capacity(20);
    for &v in payload_5bit {
        acc = (acc << 5) | u32::from(v);
        bits += 5;
        while bits >= 8 {
            bits -= 8;
            prog.push(((acc >> bits) & 0xff) as u8);
        }
    }
    if bits >= 5 || ((acc << (8 - bits)) & 0xff) != 0 || prog.len() != 20 {
        return Err(format!("invalid P2WPKH witness program in '{addr}'"));
    }
    let mut spk = Vec::with_capacity(22);
    spk.push(0x00);
    spk.push(0x14);
    spk.extend_from_slice(&prog);
    Ok(spk)
}

fn push_varint(out: &mut Vec<u8>, n: usize) {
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

/// Builds a canonical unsigned Bitcoin v2 non-witness raw transaction with 1 P2WPKH input,
/// 1 OP_RETURN carrier output (vout 0), and 1 P2WPKH change output (vout 1).
/// Because SegWit v0 txids commit only to the non-witness serialization (BIP-141),
/// the returned display-order `txid` is exact even prior to signing!
fn build_unsigned_op_return_tx(
    prev_txid_display: [u8; 32],
    prev_vout: u32,
    op_return_payload: &[u8],
    change_spk: &[u8],
    change_sats: u64,
) -> Result<(Vec<u8>, [u8; 32], usize), String> {
    let op_ret_spk = encode_op_return_script(op_return_payload)?;
    let mut raw = Vec::with_capacity(160);
    raw.extend_from_slice(&2i32.to_le_bytes()); // nVersion = 2
    push_varint(&mut raw, 1); // vin count = 1
    let mut prev_internal = prev_txid_display;
    prev_internal.reverse();
    raw.extend_from_slice(&prev_internal);
    raw.extend_from_slice(&prev_vout.to_le_bytes());
    push_varint(&mut raw, 0); // empty scriptSig (P2WPKH witness added at sign time)
    raw.extend_from_slice(&0xffff_fffdu32.to_le_bytes()); // nSequence (RBF-capable)

    push_varint(&mut raw, 2); // vout count = 2 (vout 0 = OP_RETURN, vout 1 = change)
    raw.extend_from_slice(&0u64.to_le_bytes());
    push_varint(&mut raw, op_ret_spk.len());
    raw.extend_from_slice(&op_ret_spk);

    raw.extend_from_slice(&change_sats.to_le_bytes());
    push_varint(&mut raw, change_spk.len());
    raw.extend_from_slice(change_spk);

    raw.extend_from_slice(&0u32.to_le_bytes()); // nLockTime = 0

    let mut txid = double_sha256(&raw);
    txid.reverse(); // display byte order

    // Exact signed P2WPKH 1-in-2-out virtual size:
    // base_bytes = raw.len(), witness_bytes = 2 (marker+flag) + 1 (stack items) + 1 + 72 (sig) + 1 + 33 (pubkey) = 110 B.
    // weight = 4 * base_bytes + 110; vsize = ceil(weight / 4).
    let est_signed_vbytes = (4 * raw.len() + 110).div_ceil(4);
    Ok((raw, txid, est_signed_vbytes))
}

fn cmd_prepare_testnet4(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let buyer_addr = flags
        .get("--buyer-address")
        .ok_or("missing --buyer-address")?;
    let provider_addr = flags
        .get("--provider-address")
        .ok_or("missing --provider-address")?;
    let relayer_addr = flags
        .get("--relayer-address")
        .ok_or("missing --relayer-address")?;
    let buyer_utxo_txid = decode_hex_fixed::<32>(
        flags
            .get("--buyer-utxo-txid")
            .ok_or("missing --buyer-utxo-txid")?,
    )
    .ok_or("invalid --buyer-utxo-txid")?;
    let buyer_utxo_vout: u32 = flags
        .get("--buyer-utxo-vout")
        .unwrap_or("0")
        .parse()
        .map_err(|_| "invalid --buyer-utxo-vout")?;
    let buyer_utxo_sats: u64 = flags
        .get("--buyer-utxo-sats")
        .unwrap_or("100000")
        .parse()
        .map_err(|_| "invalid --buyer-utxo-sats")?;
    let relayer_utxo_txid = decode_hex_fixed::<32>(
        flags
            .get("--relayer-utxo-txid")
            .ok_or("missing --relayer-utxo-txid")?,
    )
    .ok_or("invalid --relayer-utxo-txid")?;
    let relayer_utxo_vout: u32 = flags
        .get("--relayer-utxo-vout")
        .unwrap_or("0")
        .parse()
        .map_err(|_| "invalid --relayer-utxo-vout")?;
    let relayer_utxo_sats: u64 = flags
        .get("--relayer-utxo-sats")
        .unwrap_or("50000")
        .parse()
        .map_err(|_| "invalid --relayer-utxo-sats")?;
    let fee_sats: u64 = flags
        .get("--fee-sats")
        .unwrap_or("300")
        .parse()
        .map_err(|_| "invalid --fee-sats")?;
    let property_id_u32: u32 = flags
        .get("--property-id")
        .unwrap_or("1")
        .parse()
        .map_err(|_| "invalid --property-id")?;
    let property_id = PropertyId::try_from(property_id_u32).map_err(|_| "invalid --property-id")?;
    let escrow_amount: u64 = flags
        .get("--escrow-amount")
        .unwrap_or("10000")
        .parse()
        .map_err(|_| "invalid --escrow-amount")?;
    let policy_hash =
        decode_hex_fixed::<32>(flags.get("--policy-hash").ok_or("missing --policy-hash")?)
            .ok_or("invalid --policy-hash")?;
    let bundle_hash_opt = flags
        .get("--bundle-hash")
        .map(|h| decode_hex_fixed::<32>(h).ok_or("invalid --bundle-hash"))
        .transpose()?;
    let escrow_seq_id: u32 = flags
        .get("--escrow-seq-id")
        .unwrap_or("1")
        .parse()
        .map_err(|_| "invalid --escrow-seq-id")?;
    let nonce: u64 = flags
        .get("--nonce")
        .unwrap_or("1")
        .parse()
        .map_err(|_| "invalid --nonce")?;

    let buyer_spk = decode_bech32_p2wpkh_script(buyer_addr, "tb")?;
    let _provider_spk = decode_bech32_p2wpkh_script(provider_addr, "tb")?;
    let relayer_spk = decode_bech32_p2wpkh_script(relayer_addr, "tb")?;
    let buyer_acct = AccountId::try_from(buyer_addr).map_err(|_| "invalid buyer address")?;

    // TX 1: Issue 1,000,000 TLUSD test asset on Testnet4 (Type 1 TradeLayer issuance, base-36 "lfls" = 1_000_000)
    let issue_change = buyer_utxo_sats
        .checked_sub(fee_sats)
        .filter(|&c| c >= 546)
        .ok_or("buyer_utxo_sats too small for issue tx fee + dust")?;
    let issue_payload = b"tl1lfls,TLUSD,0,0,0,0,0,0";
    let (issue_raw, issue_txid, issue_vbytes) = build_unsigned_op_return_tx(
        buyer_utxo_txid,
        buyer_utxo_vout,
        issue_payload,
        &buyer_spk,
        issue_change,
    )?;

    // TX 2: SERVE_ESCROW_CREATE (0x29, 48 B, slot_id=3) spending TX 1's vout 1 change
    let escrow_change = issue_change
        .checked_sub(fee_sats)
        .filter(|&c| c >= 546)
        .ok_or("buyer_utxo_sats too small for escrow tx fee + dust")?;
    let create_frame = ServeEscrowCreatePayload {
        property_id,
        amount: escrow_amount,
        slot_id: SLOT03_ID,
        policy_hash,
    }
    .encode_frame();
    let (create_raw, create_txid, create_vbytes) =
        build_unsigned_op_return_tx(issue_txid, 1, &create_frame, &buyer_spk, escrow_change)?;

    // Exact deterministic 32-byte Testnet4 escrow_id (vout 0 is the OP_RETURN carrier!).
    let derived_escrow_id =
        derive_escrow_id(TxId::from_bytes(create_txid), 0, &buyer_acct, property_id);
    let derived_escrow_acct =
        escrow_account(&derived_escrow_id).map_err(|e| format!("escrow_account: {e}"))?;

    let mut root_fields = vec![
        (
            "schema".into(),
            JsonVal::Str("tl-whir-infer-testnet4-prep-v1".into()),
        ),
        ("network".into(), JsonVal::Str("testnet4".into())),
        ("network_id".into(), JsonVal::Str("TST4".into())),
        (
            "testnet4_genesis".into(),
            JsonVal::Str("00000000da84f2bafbbc53dee25a72ae507ff4914b867c565be350b0da8bf043".into()),
        ),
        (
            "broadcast_status".into(),
            JsonVal::Str("NOT_BROADCAST_AWAITING_OPERATOR_APPROVAL".into()),
        ),
        ("buyer_address".into(), JsonVal::Str(buyer_addr.to_owned())),
        (
            "provider_address".into(),
            JsonVal::Str(provider_addr.to_owned()),
        ),
        (
            "relayer_address".into(),
            JsonVal::Str(relayer_addr.to_owned()),
        ),
        (
            "property_id".into(),
            JsonVal::Number(property_id.get().to_string()),
        ),
        (
            "escrow_amount".into(),
            JsonVal::Number(escrow_amount.to_string()),
        ),
        ("slot_id".into(), JsonVal::Number(SLOT03_ID.to_string())),
        ("policy_hash".into(), JsonVal::Str(encode_hex(&policy_hash))),
        (
            "derived_escrow_id".into(),
            JsonVal::Str(encode_hex(&derived_escrow_id)),
        ),
        (
            "derived_escrow_account".into(),
            JsonVal::Str(derived_escrow_acct.as_str().to_owned()),
        ),
        (
            "tx_issue_tlusd".into(),
            JsonVal::Object(vec![
                ("txid_bip141".into(), JsonVal::Str(encode_hex(&issue_txid))),
                (
                    "op_return_bytes".into(),
                    JsonVal::Number(issue_payload.len().to_string()),
                ),
                (
                    "unsigned_raw_bytes".into(),
                    JsonVal::Number(issue_raw.len().to_string()),
                ),
                (
                    "est_signed_vbytes".into(),
                    JsonVal::Number(issue_vbytes.to_string()),
                ),
                (
                    "unsigned_raw_hex".into(),
                    JsonVal::Str(encode_hex(&issue_raw)),
                ),
            ]),
        ),
        (
            "tx_serve_escrow_create".into(),
            JsonVal::Object(vec![
                ("txid_bip141".into(), JsonVal::Str(encode_hex(&create_txid))),
                (
                    "op_return_bytes".into(),
                    JsonVal::Number(create_frame.len().to_string()),
                ),
                (
                    "op_return_hex".into(),
                    JsonVal::Str(encode_hex(&create_frame)),
                ),
                (
                    "unsigned_raw_bytes".into(),
                    JsonVal::Number(create_raw.len().to_string()),
                ),
                (
                    "est_signed_vbytes".into(),
                    JsonVal::Number(create_vbytes.to_string()),
                ),
                (
                    "unsigned_raw_hex".into(),
                    JsonVal::Str(encode_hex(&create_raw)),
                ),
            ]),
        ),
    ];

    // TX 3 (optional until Testnet4 proof bundle is generated for derived_escrow_id): SERVE_SETTLE (0x2a, 47 B compact + 75 B full)
    if let Some(bundle_hash) = bundle_hash_opt {
        let relayer_change = relayer_utxo_sats
            .checked_sub(fee_sats)
            .filter(|&c| c >= 546)
            .ok_or("relayer_utxo_sats too small for settle tx fee + dust")?;
        let compact_frame = ServeSettlePayload {
            escrow_id: EscrowIdRef::SeqId(escrow_seq_id),
            nonce,
            bundle_hash,
        }
        .encode_frame();
        let (settle_raw, settle_txid, settle_vbytes) = build_unsigned_op_return_tx(
            relayer_utxo_txid,
            relayer_utxo_vout,
            &compact_frame,
            &relayer_spk,
            relayer_change,
        )?;
        let full_frame = ServeSettlePayload {
            escrow_id: EscrowIdRef::Full(derived_escrow_id),
            nonce,
            bundle_hash,
        }
        .encode_frame();
        let (settle_full_raw, settle_full_txid, settle_full_vbytes) = build_unsigned_op_return_tx(
            relayer_utxo_txid,
            relayer_utxo_vout,
            &full_frame,
            &relayer_spk,
            relayer_change,
        )?;
        root_fields.push(("bundle_hash".into(), JsonVal::Str(encode_hex(&bundle_hash))));
        root_fields.push((
            "tx_serve_settle_compact".into(),
            JsonVal::Object(vec![
                ("txid_bip141".into(), JsonVal::Str(encode_hex(&settle_txid))),
                (
                    "escrow_seq_id".into(),
                    JsonVal::Number(escrow_seq_id.to_string()),
                ),
                ("nonce".into(), JsonVal::Number(nonce.to_string())),
                (
                    "op_return_bytes".into(),
                    JsonVal::Number(compact_frame.len().to_string()),
                ),
                (
                    "op_return_hex".into(),
                    JsonVal::Str(encode_hex(&compact_frame)),
                ),
                (
                    "unsigned_raw_bytes".into(),
                    JsonVal::Number(settle_raw.len().to_string()),
                ),
                (
                    "est_signed_vbytes".into(),
                    JsonVal::Number(settle_vbytes.to_string()),
                ),
                (
                    "unsigned_raw_hex".into(),
                    JsonVal::Str(encode_hex(&settle_raw)),
                ),
            ]),
        ));
        root_fields.push((
            "tx_serve_settle_full_id".into(),
            JsonVal::Object(vec![
                (
                    "txid_bip141".into(),
                    JsonVal::Str(encode_hex(&settle_full_txid)),
                ),
                (
                    "op_return_bytes".into(),
                    JsonVal::Number(full_frame.len().to_string()),
                ),
                (
                    "op_return_hex".into(),
                    JsonVal::Str(encode_hex(&full_frame)),
                ),
                (
                    "unsigned_raw_bytes".into(),
                    JsonVal::Number(settle_full_raw.len().to_string()),
                ),
                (
                    "est_signed_vbytes".into(),
                    JsonVal::Number(settle_full_vbytes.to_string()),
                ),
                (
                    "unsigned_raw_hex".into(),
                    JsonVal::Str(encode_hex(&settle_full_raw)),
                ),
            ]),
        ));
    }

    println!("{}", JsonVal::Object(root_fields).to_json_string());
    Ok(())
}

// ---------------------------------------------------------------------------
// Persisted Node State & Live Sync / Replay / Rollback
// ---------------------------------------------------------------------------

struct PersistedMeta {
    chain_id: String,
    last_scanned_height: u64,
    initialized: bool,
    anchor_height: u64,
    anchor_hash: BlockId,
    admin: AccountId,
    collateral_property: u32,
    bootstrap_commitment: [u8; 32],
    head_sequence: u64,
    head_height: u64,
    head_hash: BlockId,
    head_commitment: [u8; 32],
    properties: BTreeMap<String, u32>,
}

impl PersistedMeta {
    fn uninitialized(chain_id: String) -> Self {
        Self {
            chain_id,
            last_scanned_height: 0,
            initialized: false,
            anchor_height: 0,
            anchor_hash: BlockId([0; 32]),
            admin: AccountId::try_from("admin").expect("valid"),
            collateral_property: 1,
            bootstrap_commitment: [0; 32],
            head_sequence: 0,
            head_height: 0,
            head_hash: BlockId([0; 32]),
            head_commitment: [0; 32],
            properties: BTreeMap::new(),
        }
    }

    fn update_head(&mut self, head: EconomicHead) {
        self.head_sequence = head.sequence;
        self.head_height = head.tip.height;
        self.head_hash = head.tip.id;
        self.head_commitment = head.commitment;
        self.last_scanned_height = head.tip.height;
    }

    fn expected_head(&self) -> EconomicHead {
        EconomicHead {
            sequence: self.head_sequence,
            tip: Tip {
                height: self.head_height,
                id: self.head_hash,
            },
            commitment: self.head_commitment,
        }
    }

    fn economic_chain_config(&self) -> Result<EconomicChainConfig, String> {
        let collateral = PropertyId::try_from(self.collateral_property)
            .map_err(|_| "invalid collateral prop")?;
        let fee = ZkFeePolicy {
            property: collateral,
            amount_atoms: 0,
            sink: self.admin.clone(),
        };
        let economics = EconomicConfig {
            native_entitlements: None,
            insurance: None,
            network: TradeLayerMainnet::Bitcoin,
            anchor: Tip {
                height: self.anchor_height,
                id: self.anchor_hash,
            },
            contract: 1.try_into().map_err(|_| "contract id")?,
            collateral,
            inverse: false,
            notional: "1".parse().map_err(|_| "notional")?,
            initial_margin_per_contract: "1".parse().map_err(|_| "margin")?,
            fee_route: FeeRoute::Native(1),
            policy: SettlementPolicy::ConservingV1,
            funding: None,
            marking: None,
            liquidation: None,
            amm: None,
            contract_binding: None,
            source_consensus: Some(SourceConsensusConfig {
                zk_verify: Some(fee),
                bootstrap_commitment: self.bootstrap_commitment,
                catalog_bootstrap_commitment: None,
                policy: SourceConsensusPolicy::ConservingSequentialV1,
            }),
        };
        Ok(EconomicChainConfig {
            economics,
            admin: self.admin.clone(),
            permitted_spot_properties: BTreeSet::new(),
            rollback_limit: ROLLBACK_LIMIT,
        })
    }

    fn save(&self, state_dir: &Path) -> Result<(), String> {
        fs::create_dir_all(state_dir).map_err(|e| format!("create state-dir: {e}"))?;
        let props: Vec<(String, JsonVal)> = self
            .properties
            .iter()
            .map(|(k, v)| (k.clone(), JsonVal::Number(v.to_string())))
            .collect();
        let json = JsonVal::Object(vec![
            ("chain_id".into(), JsonVal::Str(self.chain_id.clone())),
            (
                "last_scanned_height".into(),
                JsonVal::Number(self.last_scanned_height.to_string()),
            ),
            ("initialized".into(), JsonVal::Bool(self.initialized)),
            (
                "anchor_height".into(),
                JsonVal::Number(self.anchor_height.to_string()),
            ),
            (
                "anchor_hash".into(),
                JsonVal::Str(block_id_text(self.anchor_hash)),
            ),
            ("admin".into(), JsonVal::Str(self.admin.as_str().to_owned())),
            (
                "collateral_property".into(),
                JsonVal::Number(self.collateral_property.to_string()),
            ),
            (
                "bootstrap_commitment".into(),
                JsonVal::Str(encode_hex(&self.bootstrap_commitment)),
            ),
            (
                "head_sequence".into(),
                JsonVal::Number(self.head_sequence.to_string()),
            ),
            (
                "head_height".into(),
                JsonVal::Number(self.head_height.to_string()),
            ),
            (
                "head_hash".into(),
                JsonVal::Str(block_id_text(self.head_hash)),
            ),
            (
                "head_commitment".into(),
                JsonVal::Str(encode_hex(&self.head_commitment)),
            ),
            ("properties".into(), JsonVal::Object(props)),
        ]);
        let dst = state_dir.join(META_FILE);
        let tmp = state_dir.join(format!("{META_FILE}.tmp"));
        fs::write(&tmp, json.to_json_string()).map_err(|e| format!("write meta tmp: {e}"))?;
        fs::rename(&tmp, &dst).map_err(|e| format!("rename meta: {e}"))?;
        Ok(())
    }

    fn load(state_dir: &Path) -> Result<Option<Self>, String> {
        let path = state_dir.join(META_FILE);
        if !path.is_file() {
            return Ok(None);
        }
        let text = fs::read_to_string(&path).map_err(|e| format!("read meta: {e}"))?;
        let root = parse_json(&text).map_err(|e| format!("parse meta JSON: {e}"))?;
        let str_field = |name: &str| -> Result<String, String> {
            root.field(name)
                .and_then(JsonVal::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("missing string field '{name}' in meta"))
        };
        let u64_field = |name: &str| -> Result<u64, String> {
            root.field(name)
                .and_then(JsonVal::as_u64)
                .ok_or_else(|| format!("missing u64 field '{name}' in meta"))
        };
        let chain_id = str_field("chain_id")?;
        let last_scanned_height = u64_field("last_scanned_height")?;
        let initialized = root
            .field("initialized")
            .and_then(JsonVal::as_bool)
            .ok_or("missing 'initialized' in meta")?;
        let anchor_height = u64_field("anchor_height")?;
        let anchor_hash =
            parse_block_id(&str_field("anchor_hash")?).map_err(|_| "invalid anchor_hash")?;
        let admin = AccountId::try_from(str_field("admin")?.as_str())
            .map_err(|_| "invalid admin in meta")?;
        let collateral_property = u32::try_from(u64_field("collateral_property")?)
            .map_err(|_| "invalid collateral_property")?;
        let bootstrap_commitment = decode_hex_fixed::<32>(&str_field("bootstrap_commitment")?)
            .ok_or("invalid bootstrap_commitment")?;
        let head_sequence = u64_field("head_sequence")?;
        let head_height = u64_field("head_height")?;
        let head_hash =
            parse_block_id(&str_field("head_hash")?).map_err(|_| "invalid head_hash")?;
        let head_commitment = decode_hex_fixed::<32>(&str_field("head_commitment")?)
            .ok_or("invalid head_commitment")?;
        let mut properties = BTreeMap::new();
        if let Some(JsonVal::Object(entries)) = root.field("properties") {
            for (k, v) in entries {
                let id = u32::try_from(v.as_u64().ok_or("invalid property id")?)
                    .map_err(|_| "property id overflow")?;
                properties.insert(k.clone(), id);
            }
        }
        Ok(Some(Self {
            chain_id,
            last_scanned_height,
            initialized,
            anchor_height,
            anchor_hash,
            admin,
            collateral_property,
            bootstrap_commitment,
            head_sequence,
            head_height,
            head_hash,
            head_commitment,
            properties,
        }))
    }
}

fn parse_rpc_endpoint(url_or_addr: &str) -> Result<SocketAddr, String> {
    let trimmed = url_or_addr.trim();
    let without_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);
    let host_port = without_scheme.split('/').next().unwrap_or(without_scheme);
    let normalized = if let Some(rest) = host_port.strip_prefix("localhost:") {
        format!("127.0.0.1:{rest}")
    } else {
        host_port.to_owned()
    };
    normalized
        .parse::<SocketAddr>()
        .map_err(|e| format!("invalid RPC endpoint '{url_or_addr}': {e}"))
}

fn rpc_block_count(client: &mut RpcClient) -> Result<u64, String> {
    client
        .call("getblockcount", &[], false)
        .map_err(|e| format!("getblockcount failed: {e}"))?
        .as_u64()
        .map_err(|_| "getblockcount returned non-integer".into())
}

fn rpc_block_hash(client: &mut RpcClient, height: u64) -> Result<BlockId, String> {
    let val = client
        .call("getblockhash", &[RpcValue::unsigned(height)], false)
        .map_err(|e| format!("getblockhash({height}) failed: {e}"))?
        .as_string()
        .map_err(|_| "getblockhash returned non-string")?;
    parse_block_id(&val).map_err(|_| format!("invalid block hash '{val}'"))
}

fn rpc_raw_block(client: &mut RpcClient, hash: BlockId) -> Result<Vec<u8>, String> {
    let hex = client
        .call(
            "getblock",
            &[
                RpcValue::string(&block_id_text(hash)).map_err(|e| e.to_string())?,
                RpcValue::unsigned(0),
            ],
            false,
        )
        .map_err(|e| format!("getblock({}, 0) failed: {e}", block_id_text(hash)))?
        .as_string()
        .map_err(|_| "getblock(0) returned non-string")?;
    decode_hex(&hex).ok_or_else(|| "invalid raw block hex".into())
}

fn parse_parent_hash_from_raw_block(raw_block: &[u8]) -> Result<BlockId, String> {
    if raw_block.len() < 80 {
        return Err("raw block shorter than 80-byte header".into());
    }
    let mut prev = [0u8; 32];
    prev.copy_from_slice(&raw_block[4..36]);
    prev.reverse();
    Ok(BlockId(prev))
}

struct LazyRpcPrevouts<'a> {
    client: &'a mut RpcClient,
    block: BlockId,
    loaded: Option<RpcPrevoutSource>,
    error: Option<String>,
}

impl ParentOutputSource for LazyRpcPrevouts<'_> {
    fn parent_output(
        &mut self,
        outpoint: &ParentOutpoint,
    ) -> Result<Option<ParentOutput>, ParentSourceError> {
        if self.error.is_some() {
            return Err(ParentSourceError::Unavailable);
        }
        if self.loaded.is_none() {
            match RpcPrevoutSource::fetch(self.client, self.block) {
                Ok(src) => self.loaded = Some(src),
                Err(err) => {
                    self.error = Some(err.to_string());
                    return Err(ParentSourceError::Unavailable);
                }
            }
        }
        self.loaded
            .as_mut()
            .expect("loaded")
            .parent_output(outpoint)
    }
}

fn build_state_json(
    meta: &PersistedMeta,
    durable: Option<&DurableEconomicChain>,
    applied_blocks: Option<Vec<JsonVal>>,
) -> Result<JsonVal, String> {
    let props_entries: Vec<(String, JsonVal)> = meta
        .properties
        .iter()
        .map(|(k, v)| (k.clone(), JsonVal::Number(v.to_string())))
        .collect();

    let (
        tip_height,
        tip_hash,
        main_hash_hex,
        chain_head_hex,
        next_escrow_seq_id,
        balances_json,
        escrows_json,
    ) = if let Some(durable) = durable {
        let chain = durable.chain().map_err(|e| format!("chain read: {e}"))?;
        let head = durable.head().map_err(|e| format!("head read: {e}"))?;
        let state = chain.state();
        let main_hash = compute_slot02_main_hash(state, &meta.properties);
        let next_seq = state.joint().registry().next_zk_slot02_escrow_seq_id();

        let mut per_addr: BTreeMap<String, BTreeMap<u32, u128>> = BTreeMap::new();
        for (prop_id, _) in state.ledger().properties() {
            for (account, atoms) in state.ledger().holders_of(prop_id) {
                if account.as_str().starts_with('~') {
                    continue;
                }
                per_addr
                    .entry(account.as_str().to_owned())
                    .or_default()
                    .insert(prop_id.get(), atoms);
            }
        }
        let balances_entries: Vec<(String, JsonVal)> = per_addr
            .into_iter()
            .map(|(addr, by_prop)| {
                let inner: Vec<(String, JsonVal)> = by_prop
                    .into_iter()
                    .map(|(pid, atoms)| (pid.to_string(), JsonVal::Number(atoms.to_string())))
                    .collect();
                (addr, JsonVal::Object(inner))
            })
            .collect();

        let escrows_entries: Vec<(String, JsonVal)> = state
            .joint()
            .registry()
            .zk_slot02_escrows()
            .values()
            .map(|e| {
                let eid_hex = encode_hex(&e.escrow_id);
                let acc = escrow_account(&e.escrow_id)
                    .map(|a| a.as_str().to_owned())
                    .unwrap_or_default();
                let obj = JsonVal::Object(vec![
                    ("seq_id".into(), JsonVal::Number(e.seq_id.to_string())),
                    ("escrow_id".into(), JsonVal::Str(eid_hex.clone())),
                    (
                        "creator".into(),
                        JsonVal::Str(e.creator.as_str().to_owned()),
                    ),
                    (
                        "property_id".into(),
                        JsonVal::Number(e.property_id.get().to_string()),
                    ),
                    ("balance".into(), JsonVal::Number(e.balance.to_string())),
                    ("nonce".into(), JsonVal::Number(e.nonce.to_string())),
                    ("slot_id".into(), JsonVal::Number(e.slot_id.to_string())),
                    (
                        "policy_hash".into(),
                        JsonVal::Str(encode_hex(&e.policy_hash)),
                    ),
                    (
                        "total_tokens_served".into(),
                        JsonVal::Number(e.total_tokens_served.to_string()),
                    ),
                    (
                        "spent_request_count".into(),
                        JsonVal::Number(e.spent_request_hashes.len().to_string()),
                    ),
                    ("escrow_account".into(), JsonVal::Str(acc)),
                ]);
                (eid_hex, obj)
            })
            .collect();

        (
            head.tip.height,
            block_id_text(head.tip.id),
            encode_hex(&main_hash),
            encode_hex(&head.commitment),
            next_seq,
            JsonVal::Object(balances_entries),
            JsonVal::Object(escrows_entries),
        )
    } else {
        (
            meta.last_scanned_height,
            block_id_text(BlockId([0; 32])),
            encode_hex(&[0u8; 32]),
            encode_hex(&[0u8; 32]),
            1u32,
            JsonVal::Object(Vec::new()),
            JsonVal::Object(Vec::new()),
        )
    };

    let mut fields = vec![
        ("chain_id".into(), JsonVal::Str(meta.chain_id.clone())),
        ("tip_height".into(), JsonVal::Number(tip_height.to_string())),
        ("tip_hash".into(), JsonVal::Str(tip_hash)),
        ("main_hash".into(), JsonVal::Str(main_hash_hex)),
        ("chain_head_commitment".into(), JsonVal::Str(chain_head_hex)),
        (
            "next_escrow_seq_id".into(),
            JsonVal::Number(next_escrow_seq_id.to_string()),
        ),
        ("properties".into(), JsonVal::Object(props_entries)),
        ("balances".into(), balances_json),
        ("escrows".into(), escrows_json),
    ];
    if let Some(blocks) = applied_blocks {
        fields.push(("applied_blocks".into(), JsonVal::Array(blocks)));
    }
    Ok(JsonVal::Object(fields))
}

fn cmd_state(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let state_dir = PathBuf::from(
        flags
            .get_any(&["--state-dir", "--data-dir"])
            .ok_or("missing required option '--state-dir'")?,
    );
    let meta = PersistedMeta::load(&state_dir)?
        .ok_or("state directory not initialized (run `sync` first)")?;
    let durable = if meta.initialized {
        let cfg = meta.economic_chain_config()?;
        let (chain, _) = DurableEconomicChain::load(
            &state_dir.join(JOURNAL_SUBDIR),
            cfg,
            meta.expected_head(),
            Recovery::RejectIncompleteTail,
        )
        .map_err(|e| format!("failed to load durable chain: {e}"))?;
        Some(chain)
    } else {
        None
    };
    let json = build_state_json(&meta, durable.as_ref(), None)?;
    println!("{}", json.to_json_string());
    Ok(())
}

fn cmd_sync(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let rpc_str = flags
        .get_any(&["--rpc-url", "--rpc-addr"])
        .unwrap_or("http://127.0.0.1:18443/");
    let endpoint = parse_rpc_endpoint(rpc_str)?;

    let auth = if let Some(cookie) = flags.get("--cookie-file") {
        RpcAuth::Cookie(PathBuf::from(cookie))
    } else {
        let user = flags
            .get("--rpc-user")
            .map(str::to_owned)
            .or_else(|| env::var("RPC_USER").ok())
            .ok_or("missing --rpc-user or --cookie-file")?;
        let password = flags
            .get("--rpc-password")
            .map(str::to_owned)
            .or_else(|| env::var("RPC_PASS").ok())
            .ok_or("missing --rpc-password or --cookie-file")?;
        RpcAuth::Basic {
            username: user,
            password,
        }
    };

    let state_dir = PathBuf::from(
        flags
            .get_any(&["--state-dir", "--data-dir"])
            .ok_or("missing required option '--state-dir'")?,
    );
    let sidecar_dir = flags
        .get("--sidecar-dir")
        .map(PathBuf::from)
        .or_else(|| env::var_os(SLOT03_SIDECAR_DIR_ENV).map(PathBuf::from))
        .ok_or("missing --sidecar-dir (or TL_SLOT03_SIDECAR_DIR)")?;
    let verifier_bin = flags
        .get("--verifier-bin")
        .map(PathBuf::from)
        .or_else(|| env::var_os(SLOT03_VERIFIER_BIN_ENV).map(PathBuf::from))
        .ok_or("missing --verifier-bin (or TL_WHIR_INFER_BIN)")?;
    let trusted_model_path = flags
        .get("--model")
        .map(PathBuf::from)
        .or_else(|| env::var_os(SLOT03_MODEL_PATH_ENV).map(PathBuf::from))
        .ok_or("missing --model (or TL_WHIR_INFER_MODEL)")?;
    let trusted_tokenizer_path = flags
        .get("--tokenizer")
        .map(PathBuf::from)
        .or_else(|| env::var_os(SLOT03_TOKENIZER_PATH_ENV).map(PathBuf::from))
        .ok_or("missing --tokenizer (or TL_WHIR_INFER_TOKENIZER)")?;
    let expected_verifier_sha256 = flags
        .get("--expected-verifier-sha256")
        .map(str::to_owned)
        .or_else(|| env::var(SLOT03_VERIFIER_SHA256_ENV).ok())
        .filter(|s| !s.trim().is_empty())
        .map(|s| {
            decode_hex_fixed::<32>(&s)
                .ok_or_else(|| "invalid --expected-verifier-sha256".to_owned())
        })
        .transpose()?;
    let timeout_ms: u64 = flags
        .get("--verify-timeout-ms")
        .map(|s| s.parse::<u64>().map_err(|_| "invalid --verify-timeout-ms"))
        .transpose()?
        .unwrap_or(DEFAULT_SLOT03_VERIFY_TIMEOUT_MS);

    let net_mode = flags.get("--network").unwrap_or("regtest");
    let (admission_net, pow_profile, default_net_id) = match net_mode {
        "regtest" => (
            AdmissionNetwork::Regtest,
            BitcoinPowProfile::RegtestLike,
            "REGT",
        ),
        "testnet4" => (
            AdmissionNetwork::Testnet,
            BitcoinPowProfile::MainnetLike,
            "TST4",
        ),
        other => {
            return Err(format!(
                "unsupported --network '{other}' (expected regtest or testnet4)"
            ))
        }
    };
    let chain_id_str = flags.get("--chain-id").unwrap_or(default_net_id);
    let expected_network_id = parse_network_id(chain_id_str)
        .map_err(|_| "invalid --chain-id (expected 4 ASCII chars)")?;

    let verifier = SubprocessWhirInferVerifier::new(WhirInferVerifierConfig {
        verifier_bin,
        expected_verifier_sha256,
        trusted_model_path,
        trusted_tokenizer_path,
        sidecar_dir,
        expected_network_id,
        timeout_ms,
    });

    let mut client = RpcClient::new(
        endpoint,
        auth,
        None,
        Duration::from_secs(30),
        TradeLayerMainnet::Bitcoin,
    )
    .map_err(|e| format!("invalid RPC client config: {e}"))?;

    let mut meta = PersistedMeta::load(&state_dir)?
        .unwrap_or_else(|| PersistedMeta::uninitialized(chain_id_str.to_owned()));
    let journal_root = state_dir.join(JOURNAL_SUBDIR);

    let mut durable: Option<DurableEconomicChain> = if meta.initialized {
        let cfg = meta.economic_chain_config()?;
        let (chain, _) = DurableEconomicChain::load(
            &journal_root,
            cfg,
            meta.expected_head(),
            Recovery::RejectIncompleteTail,
        )
        .map_err(|e| format!("failed to load durable chain: {e}"))?;
        Some(chain)
    } else {
        None
    };

    if let Some(rb_str) = flags.get("--rollback-to-height") {
        let target_height: u64 = rb_str.parse().map_err(|_| "invalid --rollback-to-height")?;
        let d = durable
            .as_mut()
            .ok_or("cannot rollback an uninitialized chain")?;
        let target_hash = rpc_block_hash(&mut client, target_height)?;
        let head = d.head().map_err(|e| format!("head: {e}"))?;
        let new_head = d
            .rollback_to(
                head,
                Tip {
                    height: target_height,
                    id: target_hash,
                },
            )
            .map_err(|e| format!("rollback failed: {e}"))?;
        meta.update_head(new_head);
        meta.save(&state_dir)?;
        let json = build_state_json(&meta, durable.as_ref(), Some(Vec::new()))?;
        println!("{}", json.to_json_string());
        return Ok(());
    }

    let best_height = match flags.get("--end-height") {
        Some(s) => s.parse::<u64>().map_err(|_| "invalid --end-height")?,
        None => rpc_block_count(&mut client)?,
    };

    let start_height = if let Some(d) = durable.as_ref() {
        d.chain().map_err(|e| format!("chain: {e}"))?.tip().height + 1
    } else {
        meta.last_scanned_height + 1
    };

    let mut applied_blocks = Vec::new();
    for height in start_height..=best_height {
        let block_id = rpc_block_hash(&mut client, height)?;
        let raw_block = rpc_raw_block(&mut client, block_id)?;
        let parent_id = parse_parent_hash_from_raw_block(&raw_block)?;

        let admission_ctx = AdmissionContext {
            height,
            block: block_id,
            parent: parent_id,
            pow: pow_profile,
            rules: BitcoinWitnessRules::SegwitActive,
            network: admission_net,
        };
        let mut prevouts = LazyRpcPrevouts {
            client: &mut client,
            block: block_id,
            loaded: None,
            error: None,
        };
        let (rows, outcomes) =
            admit_raw_block_source_transactions(&raw_block, &admission_ctx, &mut prevouts, true)
                .map_err(|e| format!("admission failed at height {height}: {e}"))?;
        if let Some(err) = prevouts.error {
            return Err(format!("prevout fetch failed at height {height}: {err}"));
        }

        if durable.is_none() {
            let mut issued: Vec<(TxId, AccountId, String, u128, PropertyKind)> = Vec::new();
            for row in &rows {
                if row
                    .payload
                    .starts_with(tradelayer_core::zk_verify::ZK_ROW_PREFIX)
                {
                    continue;
                }
                let raw_tl = format!("tl{}", row.payload);
                if let Ok(ParsedTransaction::Issue {
                    initial_tokens,
                    ticker,
                    managed,
                    ..
                }) = wire::parse_typed(&raw_tl)
                {
                    if let tradelayer_core::validity_source::SourceValue::String(addr) = &row.sender
                    {
                        if let Ok(issuer) = AccountId::try_from(addr.as_str()) {
                            if initial_tokens > 0 && !ticker.is_empty() {
                                let kind = if managed {
                                    PropertyKind::Managed
                                } else {
                                    PropertyKind::Fixed
                                };
                                issued.push((row.txid, issuer, ticker, initial_tokens, kind));
                            }
                        }
                    }
                }
            }
            if issued.is_empty() {
                meta.last_scanned_height = height;
                continue;
            }
            let mut ledger = Ledger::new();
            let mut next_prop: u32 = 1;
            let first_admin = issued[0].1.clone();
            for (txid, issuer, ticker, initial_atoms, kind) in &issued {
                let prop_id =
                    PropertyId::try_from(next_prop).map_err(|_| "property id overflow")?;
                ledger
                    .apply(
                        *txid,
                        Operation::CreateProperty {
                            id: prop_id,
                            issuer: issuer.clone(),
                            kind: *kind,
                            initial_atoms: *initial_atoms,
                        },
                    )
                    .map_err(|e| format!("bootstrap CreateProperty failed: {e}"))?;
                meta.properties.insert(ticker.clone(), next_prop);
                next_prop += 1;
            }
            let joint = JointProtocolState::from_bootstrap_unverified(
                TradeLayerMainnet::Bitcoin,
                first_admin.clone(),
                ledger.clone(),
                BTreeSet::new(),
            )
            .map_err(|e| format!("bootstrap joint failed: {e}"))?;
            let bootstrap_commitment = EconomicState::source_bootstrap_commitment(&joint)
                .map_err(|e| format!("bootstrap commitment failed: {e}"))?;
            meta.initialized = true;
            meta.anchor_height = height;
            meta.anchor_hash = block_id;
            meta.admin = first_admin;
            meta.collateral_property = 1;
            meta.bootstrap_commitment = bootstrap_commitment;

            let cfg = meta.economic_chain_config()?;
            let economic_chain = EconomicChain::new_unverified(cfg, ledger)
                .map_err(|e| format!("bootstrap EconomicChain failed: {e}"))?;
            fs::create_dir_all(&journal_root).map_err(|e| format!("mkdir journal: {e}"))?;
            let d = DurableEconomicChain::initialize(
                &journal_root,
                economic_chain,
                Tip {
                    height,
                    id: block_id,
                },
            )
            .map_err(|e| format!("DurableEconomicChain::initialize failed: {e}"))?;
            let head = d.head().map_err(|e| format!("head: {e}"))?;
            meta.update_head(head);
            meta.save(&state_dir)?;
            applied_blocks.push(JsonVal::Object(vec![
                ("height".into(), JsonVal::Number(height.to_string())),
                ("hash".into(), JsonVal::Str(block_id_text(block_id))),
                (
                    "bootstrap_issuances".into(),
                    JsonVal::Number(issued.len().to_string()),
                ),
            ]));
            durable = Some(d);
            continue;
        }

        let d = durable.as_mut().expect("initialized");
        let head = d.head().map_err(|e| format!("head: {e}"))?;
        let block = UnverifiedSourceBlock {
            network: TradeLayerMainnet::Bitcoin,
            header: BlockHeader {
                height,
                id: block_id,
                parent: parent_id,
            },
            mode: SourceBlockMode::Realtime,
            transactions: rows,
        };
        let t0 = Instant::now();
        let (new_head, report) = d
            .apply_source_zk_unverified_block(head, &block, &verifier)
            .map_err(|e| format!("apply block {height} failed: {e}"))?;
        let elapsed_ms = t0.elapsed().as_millis();
        meta.update_head(new_head);
        meta.save(&state_dir)?;

        let receipts_json: Vec<JsonVal> = report
            .receipts
            .iter()
            .map(|r| {
                let disp = match r.disposition {
                    SourceDisposition::Applied => "applied",
                    SourceDisposition::Invalid => "invalid",
                    SourceDisposition::ReturnedError => "returned_error",
                    SourceDisposition::Thrown => "thrown",
                    SourceDisposition::UnsupportedMapping => "unsupported_mapping",
                    SourceDisposition::EconomicRejected => "economic_rejected",
                    SourceDisposition::AlreadyProcessed => "already_processed",
                    SourceDisposition::DependencyUnavailable => "dependency_unavailable",
                };
                JsonVal::Object(vec![
                    ("txid".into(), JsonVal::Str(encode_hex(&r.txid.as_bytes()))),
                    ("position".into(), JsonVal::Number(r.position.to_string())),
                    ("disposition".into(), JsonVal::Str(disp.into())),
                    ("reason".into(), JsonVal::Str(r.reason.clone())),
                ])
            })
            .collect();
        let refused_count = outcomes.iter().filter(|o| !o.is_authenticated()).count();
        applied_blocks.push(JsonVal::Object(vec![
            ("height".into(), JsonVal::Number(height.to_string())),
            ("hash".into(), JsonVal::Str(block_id_text(block_id))),
            ("apply_ms".into(), JsonVal::Number(elapsed_ms.to_string())),
            (
                "accepted".into(),
                JsonVal::Number(report.accepted.to_string()),
            ),
            (
                "rejected".into(),
                JsonVal::Number(report.rejected.to_string()),
            ),
            (
                "refused_admission".into(),
                JsonVal::Number(refused_count.to_string()),
            ),
            ("receipts".into(), JsonVal::Array(receipts_json)),
        ]));
    }

    if durable.is_none() {
        meta.save(&state_dir)?;
    }
    let json = build_state_json(&meta, durable.as_ref(), Some(applied_blocks))?;
    println!("{}", json.to_json_string());
    Ok(())
}
