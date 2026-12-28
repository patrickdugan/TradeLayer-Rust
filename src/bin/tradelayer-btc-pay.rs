//! `tradelayer-btc-pay`: Pure-Rust TradeLayer Slot 0x04 (`tl-btc-pay-v1`) live Bitcoin
//! regtest/Testnet4 indexer, multi-node replay/rollback CLI, and wire frame encoder for
//! Bonded Pure-BTC Payment Clearing with Spartan-over-WHIR ZK Proofs of Payment.
//!
//! Zero third-party crates, `#![forbid(unsafe_code)]`, Rust 1.90.0 offline compliant.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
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
use tradelayer_core::zk_slot02::decode_hex;
use tradelayer_core::zk_slot03::parse_network_id;
use tradelayer_core::zk_slot04::{
    btc_order_account, compute_slot04_main_hash, derive_btc_order_id, BtcOrderStatus,
    BtcPayAcceptPayload, BtcPayCancelOrExpirePayload, BtcPayCoopReleasePayload,
    BtcPayCreatePayload, BtcPayVerifierConfig, BtcPayZkClearPayload, OrderIdRef,
    SubprocessBtcPayVerifier, DEFAULT_SLOT04_VERIFY_TIMEOUT_MS, SLOT04_ID, SLOT04_SIDECAR_DIR_ENV,
    SLOT04_VERIFIER_BIN_ENV, SLOT04_VERIFIER_SHA256_ENV,
};
use tradelayer_core::zk_verify::ZkFeePolicy;

const ROLLBACK_LIMIT: usize = 64;
const META_FILE: &str = "slot04_meta.json";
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
        "encode-create" => cmd_encode_create(&args[1..]),
        "encode-accept" => cmd_encode_order_ref(&args[1..], OrderRefKind::Accept),
        "encode-coop-release" => cmd_encode_order_ref(&args[1..], OrderRefKind::CoopRelease),
        "encode-cancel-or-expire" => cmd_encode_order_ref(&args[1..], OrderRefKind::CancelOrExpire),
        "encode-zk-clear" => cmd_encode_zk_clear(&args[1..]),
        "derive-order-id" => cmd_derive_order_id(&args[1..]),
        other => Err(format!("unknown subcommand '{other}'")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("tradelayer-btc-pay error: {err}");
            ExitCode::from(1)
        }
    }
}

fn print_usage() {
    println!(
        "\
tradelayer-btc-pay — TradeLayer Slot 0x04 (tl-btc-pay-v1) Bonded Pure-BTC Payment Clearing CLI

SUBCOMMANDS:
  sync                    Sync regtest/testnet4 blocks from bitcoind and verify Slot 0x04 proofs
  state                   Print balances, bonded BTC orders, nullifiers, and consensus main_hash
  encode-create           Encode 68-byte BTC_PAY_CREATE (0x2b) OP_RETURN frame
  encode-accept           Encode 7-byte compact or 35-byte full BTC_PAY_ACCEPT (0x2c) frame
  encode-coop-release     Encode 7-byte compact or 35-byte full BTC_PAY_COOP_RELEASE (0x2d) frame
  encode-zk-clear         Encode 71-byte compact or 99-byte full BTC_PAY_ZK_CLEAR (0x2e) frame
  encode-cancel-or-expire Encode 7-byte compact or 35-byte full BTC_PAY_CANCEL_OR_EXPIRE (0x2f) frame
  derive-order-id         Compute deterministic 32-byte order_id and ~zkb: escrow account"
    );
}

// ---------------------------------------------------------------------------
// Minimal CLI Flag Parser & JSON Serializer/Parser (Zero External Crates)
// ---------------------------------------------------------------------------

struct FlagMap {
    values: BTreeMap<String, String>,
}

impl FlagMap {
    fn parse(args: &[String], bool_flags: &[&str]) -> Result<Self, String> {
        let mut values = BTreeMap::new();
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
                values.insert(arg.clone(), "true".to_owned());
                i += 1;
            } else {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| format!("missing value for option '{arg}'"))?;
                values.insert(arg.clone(), val.clone());
                i += 2;
            }
        }
        Ok(Self { values })
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    fn get_any(&self, keys: &[&str]) -> Option<&str> {
        keys.iter().find_map(|k| self.get(k))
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
// Wire Frame Encoders & Order ID Derivation
// ---------------------------------------------------------------------------

fn encode_op_return_script(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() > 255 {
        return Err("OP_RETURN payload exceeds 255 bytes".into());
    }
    let mut out = Vec::with_capacity(data.len() + 3);
    out.push(0x6a);
    if data.len() <= 75 {
        out.push(data.len() as u8);
    } else {
        out.push(0x4c);
        out.push(data.len() as u8);
    }
    out.extend_from_slice(data);
    Ok(out)
}

fn parse_order_id_ref(flags: &FlagMap) -> Result<OrderIdRef, String> {
    if let Some(seq_str) = flags.get("--order-seq-id") {
        let seq: u32 = seq_str.parse().map_err(|_| "invalid --order-seq-id")?;
        if seq == 0 {
            return Err("--order-seq-id must be >= 1".into());
        }
        Ok(OrderIdRef::SeqId(seq))
    } else if let Some(id_hex) = flags.get("--order-id") {
        let id = decode_hex_fixed::<32>(id_hex).ok_or("invalid --order-id (expected 64 hex)")?;
        Ok(OrderIdRef::Full(id))
    } else {
        Err("must specify either --order-seq-id or --order-id".into())
    }
}

fn emit_frame_json(name: &str, frame: &[u8]) -> Result<(), String> {
    let script = encode_op_return_script(frame)?;
    let out = JsonVal::Object(vec![
        ("frame_type".into(), JsonVal::Str(name.to_owned())),
        ("frame_hex".into(), JsonVal::Str(encode_hex(frame))),
        (
            "frame_bytes".into(),
            JsonVal::Number(frame.len().to_string()),
        ),
        (
            "op_return_script_hex".into(),
            JsonVal::Str(encode_hex(&script)),
        ),
        (
            "op_return_script_bytes".into(),
            JsonVal::Number(script.len().to_string()),
        ),
    ]);
    println!("{}", out.to_json_string());
    Ok(())
}

fn cmd_encode_create(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let sale_prop: u32 = flags
        .get("--sale-property-id")
        .ok_or("missing --sale-property-id")?
        .parse()
        .map_err(|_| "invalid --sale-property-id")?;
    let sale_property_id =
        PropertyId::try_from(sale_prop).map_err(|_| "--sale-property-id must be >= 1")?;
    let sale_amount: u64 = flags
        .get("--sale-amount")
        .ok_or("missing --sale-amount")?
        .parse()
        .map_err(|_| "invalid --sale-amount")?;
    let bond_prop: u32 = flags
        .get("--bond-property-id")
        .map(|s| s.parse().map_err(|_| "invalid --bond-property-id"))
        .transpose()?
        .unwrap_or(sale_prop);
    let bond_property_id =
        PropertyId::try_from(bond_prop).map_err(|_| "--bond-property-id must be >= 1")?;
    let bond_amount: u64 = flags
        .get("--bond-amount")
        .ok_or("missing --bond-amount")?
        .parse()
        .map_err(|_| "invalid --bond-amount")?;
    let expiry_height: u64 = flags
        .get("--expiry-height")
        .ok_or("missing --expiry-height")?
        .parse()
        .map_err(|_| "invalid --expiry-height")?;
    let policy_hash =
        decode_hex_fixed::<32>(flags.get("--policy-hash").ok_or("missing --policy-hash")?)
            .ok_or("invalid --policy-hash (expected 64 hex)")?;
    if sale_amount == 0 || bond_amount == 0 {
        return Err("--sale-amount and --bond-amount must be > 0".into());
    }
    let payload = BtcPayCreatePayload {
        sale_property_id,
        sale_amount,
        bond_property_id,
        bond_amount,
        expiry_height,
        slot_id: SLOT04_ID,
        policy_hash,
    };
    emit_frame_json("BTC_PAY_CREATE", &payload.encode_frame())
}

enum OrderRefKind {
    Accept,
    CoopRelease,
    CancelOrExpire,
}

fn cmd_encode_order_ref(args: &[String], kind: OrderRefKind) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let order_id = parse_order_id_ref(&flags)?;
    let (name, frame) = match kind {
        OrderRefKind::Accept => (
            "BTC_PAY_ACCEPT",
            BtcPayAcceptPayload { order_id }.encode_frame(),
        ),
        OrderRefKind::CoopRelease => (
            "BTC_PAY_COOP_RELEASE",
            BtcPayCoopReleasePayload { order_id }.encode_frame(),
        ),
        OrderRefKind::CancelOrExpire => (
            "BTC_PAY_CANCEL_OR_EXPIRE",
            BtcPayCancelOrExpirePayload { order_id }.encode_frame(),
        ),
    };
    emit_frame_json(name, &frame)
}

fn cmd_encode_zk_clear(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let order_id = parse_order_id_ref(&flags)?;
    let payment_nullifier = decode_hex_fixed::<32>(
        flags
            .get("--payment-nullifier")
            .ok_or("missing --payment-nullifier")?,
    )
    .ok_or("invalid --payment-nullifier (expected 64 hex)")?;
    let bundle_hash =
        decode_hex_fixed::<32>(flags.get("--bundle-hash").ok_or("missing --bundle-hash")?)
            .ok_or("invalid --bundle-hash (expected 64 hex)")?;
    let payload = BtcPayZkClearPayload {
        order_id,
        payment_nullifier,
        bundle_hash,
    };
    emit_frame_json("BTC_PAY_ZK_CLEAR", &payload.encode_frame())
}

fn cmd_derive_order_id(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let txid_bytes = decode_hex_fixed::<32>(flags.get("--txid").ok_or("missing --txid")?)
        .ok_or("invalid --txid (expected 64 hex)")?;
    let vout: u32 = flags
        .get("--vout")
        .unwrap_or("0")
        .parse()
        .map_err(|_| "invalid --vout")?;
    let seller_str = flags.get("--seller").ok_or("missing --seller")?;
    let seller = AccountId::try_from(seller_str).map_err(|_| "invalid --seller")?;
    let sale_prop: u32 = flags
        .get("--sale-property-id")
        .ok_or("missing --sale-property-id")?
        .parse()
        .map_err(|_| "invalid --sale-property-id")?;
    let bond_prop: u32 = flags
        .get("--bond-property-id")
        .map(|s| s.parse().map_err(|_| "invalid --bond-property-id"))
        .transpose()?
        .unwrap_or(sale_prop);
    let sale_property_id = PropertyId::try_from(sale_prop).map_err(|_| "invalid sale property")?;
    let bond_property_id = PropertyId::try_from(bond_prop).map_err(|_| "invalid bond property")?;
    let order_id = derive_btc_order_id(
        TxId::from_bytes(txid_bytes),
        vout,
        &seller,
        sale_property_id,
        bond_property_id,
    );
    let acc = btc_order_account(&order_id).map_err(|e| format!("btc_order_account: {e}"))?;
    let out = JsonVal::Object(vec![
        ("order_id".into(), JsonVal::Str(encode_hex(&order_id))),
        (
            "order_account".into(),
            JsonVal::Str(acc.as_str().to_owned()),
        ),
    ]);
    println!("{}", out.to_json_string());
    Ok(())
}

// ---------------------------------------------------------------------------
// Persisted Node State & Live Sync / Canonical Header Anchoring / Rollback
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
    /// Canonical observed Bitcoin block hashes (`height -> block_hash_display_order`).
    /// Pruned cleanly on `--rollback-to-height` so rolled-back blocks can never be verified.
    canonical_blocks: BTreeMap<u64, BlockId>,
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
            canonical_blocks: BTreeMap::new(),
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
        let blocks: Vec<(String, JsonVal)> = self
            .canonical_blocks
            .iter()
            .map(|(h, bid)| (h.to_string(), JsonVal::Str(block_id_text(*bid))))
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
            ("canonical_blocks".into(), JsonVal::Object(blocks)),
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
        let mut canonical_blocks = BTreeMap::new();
        if let Some(JsonVal::Object(entries)) = root.field("canonical_blocks") {
            for (k, v) in entries {
                let h: u64 = k.parse().map_err(|_| "invalid canonical block height")?;
                let bid = parse_block_id(v.as_str().ok_or("invalid canonical block hash")?)
                    .map_err(|_| "invalid canonical block hash")?;
                canonical_blocks.insert(h, bid);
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
            canonical_blocks,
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

fn status_str(status: BtcOrderStatus) -> &'static str {
    match status {
        BtcOrderStatus::Open => "open",
        BtcOrderStatus::Locked => "locked",
        BtcOrderStatus::SettledCooperative => "settled_cooperative",
        BtcOrderStatus::SettledZkProof => "settled_zk_proof",
        BtcOrderStatus::Canceled => "canceled",
        BtcOrderStatus::Expired => "expired",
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
        next_order_seq_id,
        balances_json,
        orders_json,
        nullifiers_json,
    ) = if let Some(durable) = durable {
        let chain = durable.chain().map_err(|e| format!("chain read: {e}"))?;
        let head = durable.head().map_err(|e| format!("head read: {e}"))?;
        let state = chain.state();
        let main_hash = compute_slot04_main_hash(state, &meta.properties);
        let reg = state.joint().registry();
        let next_seq = reg.next_zk_slot04_order_seq_id();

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

        let orders_entries: Vec<(String, JsonVal)> = reg
            .zk_slot04_orders()
            .values()
            .map(|o| {
                let oid_hex = encode_hex(&o.order_id);
                let acc = btc_order_account(&o.order_id)
                    .map(|a| a.as_str().to_owned())
                    .unwrap_or_default();
                let obj = JsonVal::Object(vec![
                    ("seq_id".into(), JsonVal::Number(o.seq_id.to_string())),
                    ("order_id".into(), JsonVal::Str(oid_hex.clone())),
                    ("seller".into(), JsonVal::Str(o.seller.as_str().to_owned())),
                    (
                        "sale_property_id".into(),
                        JsonVal::Number(o.sale_property_id.get().to_string()),
                    ),
                    (
                        "sale_amount".into(),
                        JsonVal::Number(o.sale_amount.to_string()),
                    ),
                    (
                        "bond_property_id".into(),
                        JsonVal::Number(o.bond_property_id.get().to_string()),
                    ),
                    (
                        "bond_amount".into(),
                        JsonVal::Number(o.bond_amount.to_string()),
                    ),
                    (
                        "expiry_height".into(),
                        JsonVal::Number(o.expiry_height.to_string()),
                    ),
                    ("slot_id".into(), JsonVal::Number(o.slot_id.to_string())),
                    (
                        "policy_hash".into(),
                        JsonVal::Str(encode_hex(&o.policy_hash)),
                    ),
                    ("status".into(), JsonVal::Str(status_str(o.status).into())),
                    (
                        "buyer".into(),
                        match &o.buyer {
                            Some(b) => JsonVal::Str(b.as_str().to_owned()),
                            None => JsonVal::Null,
                        },
                    ),
                    (
                        "accepted_height".into(),
                        match o.accepted_height {
                            Some(h) => JsonVal::Number(h.to_string()),
                            None => JsonVal::Null,
                        },
                    ),
                    (
                        "created_height".into(),
                        JsonVal::Number(o.created_height.to_string()),
                    ),
                    (
                        "settled_height".into(),
                        match o.settled_height {
                            Some(h) => JsonVal::Number(h.to_string()),
                            None => JsonVal::Null,
                        },
                    ),
                    (
                        "payment_nullifier".into(),
                        match o.payment_nullifier {
                            Some(n) => JsonVal::Str(encode_hex(&n)),
                            None => JsonVal::Null,
                        },
                    ),
                    (
                        "bond_slashed_atoms".into(),
                        JsonVal::Number(o.bond_slashed_atoms.to_string()),
                    ),
                    ("order_account".into(), JsonVal::Str(acc)),
                ]);
                (oid_hex, obj)
            })
            .collect();

        let nullifiers: Vec<JsonVal> = reg
            .zk_slot04_consumed_nullifiers()
            .iter()
            .map(|n| JsonVal::Str(encode_hex(n)))
            .collect();

        (
            head.tip.height,
            block_id_text(head.tip.id),
            encode_hex(&main_hash),
            encode_hex(&head.commitment),
            next_seq,
            JsonVal::Object(balances_entries),
            JsonVal::Object(orders_entries),
            JsonVal::Array(nullifiers),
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
            JsonVal::Array(Vec::new()),
        )
    };

    let mut fields = vec![
        ("chain_id".into(), JsonVal::Str(meta.chain_id.clone())),
        ("tip_height".into(), JsonVal::Number(tip_height.to_string())),
        ("tip_hash".into(), JsonVal::Str(tip_hash)),
        ("main_hash".into(), JsonVal::Str(main_hash_hex)),
        ("chain_head_commitment".into(), JsonVal::Str(chain_head_hex)),
        (
            "next_btc_order_seq_id".into(),
            JsonVal::Number(next_order_seq_id.to_string()),
        ),
        ("properties".into(), JsonVal::Object(props_entries)),
        ("balances".into(), balances_json),
        ("orders".into(), orders_json),
        ("consumed_nullifiers".into(), nullifiers_json),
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
        .or_else(|| env::var_os(SLOT04_SIDECAR_DIR_ENV).map(PathBuf::from))
        .ok_or("missing --sidecar-dir (or TL_SLOT04_SIDECAR_DIR)")?;
    let verifier_bin = flags
        .get("--verifier-bin")
        .map(PathBuf::from)
        .or_else(|| env::var_os(SLOT04_VERIFIER_BIN_ENV).map(PathBuf::from))
        .ok_or("missing --verifier-bin (or TL_BTC_PAY_BIN)")?;
    let expected_verifier_sha256 = flags
        .get("--expected-verifier-sha256")
        .map(str::to_owned)
        .or_else(|| env::var(SLOT04_VERIFIER_SHA256_ENV).ok())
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
        .unwrap_or(DEFAULT_SLOT04_VERIFY_TIMEOUT_MS);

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

    let verifier = SubprocessBtcPayVerifier::new(
        BtcPayVerifierConfig {
            verifier_bin,
            expected_verifier_sha256,
            sidecar_dir,
            expected_network_id,
            timeout_ms,
        },
        Arc::new(Mutex::new(BTreeMap::new())),
    );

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
    // Hydrate verifier's canonical Bitcoin block anchors from persisted state.
    for (&h, &bid) in &meta.canonical_blocks {
        verifier.record_canonical_block(h, bid.0);
    }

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
        meta.canonical_blocks.retain(|&h, _| h <= target_height);
        verifier.rollback_canonical_blocks_above(target_height);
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

        // Record canonical observed Bitcoin block hash before applying block transactions
        // so `BTC_PAY_ZK_CLEAR` can verify proofs anchored to any confirmed block <= height.
        meta.canonical_blocks.insert(height, block_id);
        verifier.record_canonical_block(height, block_id.0);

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
