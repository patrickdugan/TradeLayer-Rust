//! TradeLayer Slot 0x02 Regtest Indexer & Wire Helper CLI (`tradelayer-slot02`).
//!
//! Drives the real `TradeLayer-Rust` Bitcoin admission (`admit_raw_block_source_transactions`),
//! `DurableEconomicChain` (OS-synced `Journal`, `Registry` `TLRG\x06`, `Ledger`, rollback window),
//! and `SubprocessFlashProveVerifier` (Anthropic's December 2026 Aeneas-verified `proved/out/fv`)
//! against a live Bitcoin Core regtest JSON-RPC node.
//!
//! Subcommands:
//!   tradelayer-slot02 sync --rpc-url <URL> [--cookie-file <PATH> | --rpc-user <U> --rpc-password <P>]
//!                          --state-dir <DIR> --sidecar-dir <DIR> --fv-bin <BIN>
//!                          --trusted-vk-root <DIR> --trusted-plans-dir <DIR>
//!                          [--expected-fv-sha256 <64-HEX>] [--verify-timeout-ms 30000]
//!                          [--allow-toy-regtest] [--end-height <H>] [--rollback-to-height <H>]
//!   tradelayer-slot02 state --state-dir <DIR>
//!   tradelayer-slot02 encode-escrow-create --property-id <U32> --amount <U64>
//!                                          [--slot-id 2] --policy-hash <64-HEX>
//!   tradelayer-slot02 encode-settle (--escrow-seq-id <U32> | --escrow-id <64-HEX>)
//!                                   --nonce <U64> --bundle-hash <64-HEX>
//!   tradelayer-slot02 vk-digest --vk-dir <DIR> [--plan-file <PATH>]
//!   tradelayer-slot02 build-prompt-tree --prompts <CSV_SEMI_LIST> [--dynamic-providers <CSV>]

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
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
use tradelayer_core::read_only::decode_hex;
use tradelayer_core::runtime::{block_id_text, parse_block_id};
use tradelayer_core::storage::Recovery;
use tradelayer_core::tally::FeeRoute;
use tradelayer_core::wire::{self, ParsedTransaction};
use tradelayer_core::zk_slot01::{decode_hex_fixed, encode_hex, parse_json, JsonValue};
use tradelayer_core::zk_slot02::{
    blake2b_512_first32, build_merkle_tree, compute_prompt_hash, compute_prompt_leaf,
    compute_slot02_main_hash, escrow_account, flashprove_folder_sum, EscrowIdRef,
    FlashProveVerifierConfig, ServeEscrowCreatePayload, ServeSettlePayload,
    SubprocessFlashProveVerifier, DEFAULT_SLOT02_VERIFY_TIMEOUT_MS, SERVE_ESCROW_CREATE_TX_TYPE,
    SERVE_SETTLE_TX_TYPE, SLOT02_FV_BIN_ENV, SLOT02_FV_SHA256_ENV, SLOT02_ID,
    SLOT02_SIDECAR_DIR_ENV, SLOT02_TRUSTED_PLANS_DIR_ENV, SLOT02_TRUSTED_VK_ROOT_ENV,
};
use tradelayer_core::zk_verify::ZkFeePolicy;

const META_FILE: &str = "slot02_meta.json";
const JOURNAL_SUBDIR: &str = "journal";
const ROLLBACK_LIMIT: usize = 64;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("tradelayer-slot02 error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        return Err("missing subcommand".into());
    };
    let rest = &args[1..];
    match cmd {
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        "sync" => cmd_sync(rest),
        "state" | "status" => cmd_state(rest),
        "encode-escrow-create" => cmd_encode_escrow_create(rest),
        "encode-settle" => cmd_encode_settle(rest),
        "vk-digest" => cmd_vk_digest(rest),
        "build-prompt-tree" => cmd_build_prompt_tree(rest),
        other => {
            print_usage();
            Err(format!("unknown subcommand '{other}'"))
        }
    }
}

fn print_usage() {
    eprintln!(
        "Usage:\n  \
         tradelayer-slot02 sync --rpc-url <URL> [--cookie-file <PATH> | --rpc-user <U> --rpc-password <P>] --state-dir <DIR> --sidecar-dir <DIR> --fv-bin <BIN> --trusted-vk-root <DIR> --trusted-plans-dir <DIR> [--expected-fv-sha256 <64-HEX>] [--verify-timeout-ms 30000] [--allow-toy-regtest] [--end-height <H>] [--rollback-to-height <H>]\n  \
         tradelayer-slot02 state --state-dir <DIR>\n  \
         tradelayer-slot02 encode-escrow-create --property-id <U32> --amount <U64> [--slot-id 2] --policy-hash <64-HEX>\n  \
         tradelayer-slot02 encode-settle (--escrow-seq-id <U32> | --escrow-id <64-HEX>) --nonce <U64> --bundle-hash <64-HEX>\n  \
         tradelayer-slot02 vk-digest --vk-dir <DIR> [--plan-file <PATH>]\n  \
         tradelayer-slot02 build-prompt-tree --prompts <5,7,9;5,8,9> [--dynamic-providers <addr0;addr1>]"
    );
}

struct FlagMap(BTreeMap<String, String>);

impl FlagMap {
    fn parse(args: &[String], bool_flags: &[&str]) -> Result<Self, String> {
        let mut map = BTreeMap::new();
        let mut i = 0usize;
        while i < args.len() {
            let key = &args[i];
            if !key.starts_with("--") {
                return Err(format!("unexpected positional argument '{key}'"));
            }
            if bool_flags.contains(&key.as_str()) {
                map.insert(key.clone(), "true".to_owned());
                i += 1;
            } else {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| format!("missing value for flag '{key}'"))?;
                map.insert(key.clone(), val.clone());
                i += 1;
            }
        }
        Ok(Self(map))
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    fn get_any(&self, keys: &[&str]) -> Option<&str> {
        keys.iter().find_map(|k| self.get(k))
    }

    fn has(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    fn required(&self, key: &str) -> Result<&str, String> {
        self.get(key)
            .ok_or_else(|| format!("missing required option '{key}'"))
    }
}

fn op_return_script_hex(payload: &[u8]) -> Result<String, String> {
    let mut script = Vec::with_capacity(payload.len() + 3);
    script.push(0x6a);
    if payload.len() <= 75 {
        script.push(payload.len() as u8);
    } else if payload.len() <= 255 {
        script.push(0x4c);
        script.push(payload.len() as u8);
    } else {
        return Err("OP_RETURN payload exceeds 255 bytes".into());
    }
    script.extend_from_slice(payload);
    Ok(encode_hex(&script))
}

fn cmd_encode_escrow_create(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let prop_raw: u32 = flags
        .required("--property-id")?
        .parse()
        .map_err(|_| "invalid --property-id")?;
    let property_id = PropertyId::try_from(prop_raw).map_err(|_| "property_id must be >= 1")?;
    let amount: u64 = flags
        .required("--amount")?
        .parse()
        .map_err(|_| "invalid --amount")?;
    let slot_id: u8 = flags
        .get("--slot-id")
        .unwrap_or("2")
        .parse()
        .map_err(|_| "invalid --slot-id")?;
    if slot_id != SLOT02_ID {
        return Err(format!("slot_id must be {SLOT02_ID}"));
    }
    let policy_hash = decode_hex_fixed::<32>(flags.required("--policy-hash")?)
        .ok_or("invalid --policy-hash (expected 64 hex chars)")?;
    let payload = ServeEscrowCreatePayload {
        property_id,
        amount,
        slot_id,
        policy_hash,
    };
    let frame = payload.encode_frame();
    let json = JsonValue::Object(vec![
        (
            "tx_type".into(),
            JsonValue::Number(SERVE_ESCROW_CREATE_TX_TYPE.to_string()),
        ),
        (
            "frame_bytes".into(),
            JsonValue::Number(frame.len().to_string()),
        ),
        ("frame_hex".into(), JsonValue::Str(encode_hex(&frame))),
        (
            "op_return_script_hex".into(),
            JsonValue::Str(op_return_script_hex(&frame)?),
        ),
    ]);
    println!("{}", json.to_json_string());
    Ok(())
}

fn cmd_encode_settle(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let escrow_id = if let Some(seq_str) = flags.get("--escrow-seq-id") {
        let seq: u32 = seq_str.parse().map_err(|_| "invalid --escrow-seq-id")?;
        if seq == 0 {
            return Err("--escrow-seq-id must be >= 1".into());
        }
        EscrowIdRef::SeqId(seq)
    } else if let Some(hex) = flags.get("--escrow-id") {
        let id =
            decode_hex_fixed::<32>(hex).ok_or("invalid --escrow-id (expected 64 hex chars)")?;
        EscrowIdRef::Full(id)
    } else {
        return Err("provide --escrow-seq-id or --escrow-id".into());
    };
    let nonce: u64 = flags
        .required("--nonce")?
        .parse()
        .map_err(|_| "invalid --nonce")?;
    let bundle_hash = decode_hex_fixed::<32>(flags.required("--bundle-hash")?)
        .ok_or("invalid --bundle-hash (expected 64 hex chars)")?;
    let payload = ServeSettlePayload {
        escrow_id,
        nonce,
        bundle_hash,
    };
    let frame = payload.encode_frame();
    let json = JsonValue::Object(vec![
        (
            "tx_type".into(),
            JsonValue::Number(SERVE_SETTLE_TX_TYPE.to_string()),
        ),
        (
            "frame_bytes".into(),
            JsonValue::Number(frame.len().to_string()),
        ),
        ("frame_hex".into(), JsonValue::Str(encode_hex(&frame))),
        (
            "op_return_script_hex".into(),
            JsonValue::Str(op_return_script_hex(&frame)?),
        ),
    ]);
    println!("{}", json.to_json_string());
    Ok(())
}

fn cmd_vk_digest(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let vk_dir = PathBuf::from(flags.required("--vk-dir")?);
    let vk = flashprove_folder_sum(&vk_dir).map_err(|e| format!("vk folder_sum failed: {e}"))?;
    let mut fields = vec![("vk".into(), JsonValue::Str(encode_hex(&vk)))];
    if let Some(plan_path) = flags.get("--plan-file") {
        let bytes = fs::read(plan_path).map_err(|e| format!("read plan file: {e}"))?;
        let plan = blake2b_512_first32(&bytes);
        fields.push(("plan".into(), JsonValue::Str(encode_hex(&plan))));
    }
    println!("{}", JsonValue::Object(fields).to_json_string());
    Ok(())
}

fn cmd_build_prompt_tree(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let raw_prompts = flags.required("--prompts")?;
    let prompt_lists: Vec<Vec<u32>> = raw_prompts
        .split(';')
        .filter(|s| !s.trim().is_empty())
        .map(|group| {
            group
                .split(',')
                .map(|tok| {
                    tok.trim()
                        .parse::<u32>()
                        .map_err(|_| format!("invalid prompt token '{tok}'"))
                })
                .collect::<Result<Vec<u32>, String>>()
        })
        .collect::<Result<Vec<_>, String>>()?;
    if prompt_lists.is_empty() {
        return Err("at least one prompt required".into());
    }
    let dyn_providers: Option<Vec<AccountId>> = match flags.get("--dynamic-providers") {
        None => None,
        Some(s) => {
            let list: Vec<AccountId> = s
                .split(';')
                .map(|a| {
                    AccountId::try_from(a.trim()).map_err(|_| format!("invalid provider '{a}'"))
                })
                .collect::<Result<Vec<_>, String>>()?;
            if list.len() != prompt_lists.len() {
                return Err("--dynamic-providers count must match --prompts count".into());
            }
            Some(list)
        }
    };

    let leaves: Vec<[u8; 32]> = prompt_lists
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let ph = compute_prompt_hash(p);
            let prov = dyn_providers.as_ref().map(|v| &v[i]);
            compute_prompt_leaf(&ph, prov)
        })
        .collect();
    let (root, proofs) = build_merkle_tree(&leaves).ok_or("failed to build merkle tree")?;
    let entries_json: Vec<JsonValue> = prompt_lists
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let steps: Vec<JsonValue> = proofs[i]
                .iter()
                .map(|st| {
                    JsonValue::Object(vec![
                        ("sibling".into(), JsonValue::Str(encode_hex(&st.sibling))),
                        ("is_right".into(), JsonValue::Bool(st.is_right)),
                    ])
                })
                .collect();
            let toks: Vec<JsonValue> = p.iter().map(|t| JsonValue::Number(t.to_string())).collect();
            JsonValue::Object(vec![
                ("prompt".into(), JsonValue::Array(toks)),
                (
                    "prompt_hash".into(),
                    JsonValue::Str(encode_hex(&compute_prompt_hash(p))),
                ),
                ("leaf".into(), JsonValue::Str(encode_hex(&leaves[i]))),
                ("merkle_proof".into(), JsonValue::Array(steps)),
            ])
        })
        .collect();
    let json = JsonValue::Object(vec![
        (
            "authorized_prompt_root".into(),
            JsonValue::Str(encode_hex(&root)),
        ),
        ("entries".into(), JsonValue::Array(entries_json)),
    ]);
    println!("{}", json.to_json_string());
    Ok(())
}

// ---------------------------------------------------------------------------
// Persisted Regtest Indexer Metadata & EconomicChain Config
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
            admin: AccountId::try_from("uninitialized").expect("valid"),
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
        let props: Vec<(String, JsonValue)> = self
            .properties
            .iter()
            .map(|(k, v)| (k.clone(), JsonValue::Number(v.to_string())))
            .collect();
        let json = JsonValue::Object(vec![
            ("chain_id".into(), JsonValue::Str(self.chain_id.clone())),
            (
                "last_scanned_height".into(),
                JsonValue::Number(self.last_scanned_height.to_string()),
            ),
            ("initialized".into(), JsonValue::Bool(self.initialized)),
            (
                "anchor_height".into(),
                JsonValue::Number(self.anchor_height.to_string()),
            ),
            (
                "anchor_hash".into(),
                JsonValue::Str(block_id_text(self.anchor_hash)),
            ),
            (
                "admin".into(),
                JsonValue::Str(self.admin.as_str().to_owned()),
            ),
            (
                "collateral_property".into(),
                JsonValue::Number(self.collateral_property.to_string()),
            ),
            (
                "bootstrap_commitment".into(),
                JsonValue::Str(encode_hex(&self.bootstrap_commitment)),
            ),
            (
                "head_sequence".into(),
                JsonValue::Number(self.head_sequence.to_string()),
            ),
            (
                "head_height".into(),
                JsonValue::Number(self.head_height.to_string()),
            ),
            (
                "head_hash".into(),
                JsonValue::Str(block_id_text(self.head_hash)),
            ),
            (
                "head_commitment".into(),
                JsonValue::Str(encode_hex(&self.head_commitment)),
            ),
            ("properties".into(), JsonValue::Object(props)),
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
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("missing string field '{name}' in meta"))
        };
        let u64_field = |name: &str| -> Result<u64, String> {
            root.field(name)
                .and_then(JsonValue::as_u64)
                .ok_or_else(|| format!("missing u64 field '{name}' in meta"))
        };
        let chain_id = str_field("chain_id")?;
        let last_scanned_height = u64_field("last_scanned_height")?;
        let initialized = root
            .field("initialized")
            .and_then(JsonValue::as_bool)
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
        if let Some(obj) = root.field("properties").and_then(JsonValue::as_object) {
            for (k, v) in obj {
                let id = v
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or("invalid property id in meta")?;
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
    let trimmed = url_or_addr
        .trim()
        .strip_prefix("http://")
        .unwrap_or(url_or_addr.trim());
    let host_port = trimmed.split('/').next().unwrap_or(trimmed);
    if let Ok(sock) = host_port.parse::<SocketAddr>() {
        return Ok(sock);
    }
    if let Some((host, port_str)) = host_port.rsplit_once(':') {
        if host.eq_ignore_ascii_case("localhost") {
            let port: u16 = port_str.parse().map_err(|_| "invalid RPC port")?;
            return Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
        }
    }
    Err(format!("invalid RPC address '{url_or_addr}'"))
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
    decode_hex(&hex).map_err(|_| "invalid raw block hex".into())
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
    applied_blocks: Option<Vec<JsonValue>>,
) -> Result<JsonValue, String> {
    let props_entries: Vec<(String, JsonValue)> = meta
        .properties
        .iter()
        .map(|(k, v)| (k.clone(), JsonValue::Number(v.to_string())))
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
        let balances_entries: Vec<(String, JsonValue)> = per_addr
            .into_iter()
            .map(|(addr, by_prop)| {
                let inner: Vec<(String, JsonValue)> = by_prop
                    .into_iter()
                    .map(|(pid, atoms)| (pid.to_string(), JsonValue::Number(atoms.to_string())))
                    .collect();
                (addr, JsonValue::Object(inner))
            })
            .collect();

        let escrows_entries: Vec<(String, JsonValue)> = state
            .joint()
            .registry()
            .zk_slot02_escrows()
            .values()
            .map(|e| {
                let eid_hex = encode_hex(&e.escrow_id);
                let acc = escrow_account(&e.escrow_id)
                    .map(|a| a.as_str().to_owned())
                    .unwrap_or_default();
                let obj = JsonValue::Object(vec![
                    ("seq_id".into(), JsonValue::Number(e.seq_id.to_string())),
                    ("escrow_id".into(), JsonValue::Str(eid_hex.clone())),
                    (
                        "creator".into(),
                        JsonValue::Str(e.creator.as_str().to_owned()),
                    ),
                    (
                        "property_id".into(),
                        JsonValue::Number(e.property_id.get().to_string()),
                    ),
                    ("balance".into(), JsonValue::Number(e.balance.to_string())),
                    ("nonce".into(), JsonValue::Number(e.nonce.to_string())),
                    ("slot_id".into(), JsonValue::Number(e.slot_id.to_string())),
                    (
                        "policy_hash".into(),
                        JsonValue::Str(encode_hex(&e.policy_hash)),
                    ),
                    (
                        "total_tokens_served".into(),
                        JsonValue::Number(e.total_tokens_served.to_string()),
                    ),
                    (
                        "spent_request_count".into(),
                        JsonValue::Number(e.spent_request_hashes.len().to_string()),
                    ),
                    ("escrow_account".into(), JsonValue::Str(acc)),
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
            JsonValue::Object(balances_entries),
            JsonValue::Object(escrows_entries),
        )
    } else {
        (
            meta.last_scanned_height,
            block_id_text(BlockId([0; 32])),
            encode_hex(&[0u8; 32]),
            encode_hex(&[0u8; 32]),
            1u32,
            JsonValue::Object(Vec::new()),
            JsonValue::Object(Vec::new()),
        )
    };

    let mut fields = vec![
        ("chain_id".into(), JsonValue::Str(meta.chain_id.clone())),
        (
            "tip_height".into(),
            JsonValue::Number(tip_height.to_string()),
        ),
        ("tip_hash".into(), JsonValue::Str(tip_hash)),
        ("main_hash".into(), JsonValue::Str(main_hash_hex)),
        (
            "chain_head_commitment".into(),
            JsonValue::Str(chain_head_hex),
        ),
        (
            "next_escrow_seq_id".into(),
            JsonValue::Number(next_escrow_seq_id.to_string()),
        ),
        ("properties".into(), JsonValue::Object(props_entries)),
        ("balances".into(), balances_json),
        ("escrows".into(), escrows_json),
    ];
    if let Some(blocks) = applied_blocks {
        fields.push(("applied_blocks".into(), JsonValue::Array(blocks)));
    }
    Ok(JsonValue::Object(fields))
}

fn cmd_state(args: &[String]) -> Result<(), String> {
    let flags = FlagMap::parse(args, &[])?;
    let state_dir = PathBuf::from(
        flags
            .get_any(&["--state-dir", "--data-dir"])
            .ok_or("missing required option '--state-dir'")?,
    );
    let Some(meta) = PersistedMeta::load(&state_dir)? else {
        return Err(format!(
            "state directory '{}' is not initialized (run `sync` first)",
            state_dir.display()
        ));
    };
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
    let flags = FlagMap::parse(args, &["--allow-toy-regtest"])?;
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
            .or_else(|| std::env::var("RPC_USER").ok())
            .ok_or("missing --rpc-user or --cookie-file")?;
        let password = flags
            .get("--rpc-password")
            .map(str::to_owned)
            .or_else(|| std::env::var("RPC_PASS").ok())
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
        .or_else(|| std::env::var_os(SLOT02_SIDECAR_DIR_ENV).map(PathBuf::from))
        .ok_or("missing --sidecar-dir (or TL_SLOT02_SIDECAR_DIR)")?;
    let fv_bin = flags
        .get("--fv-bin")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os(SLOT02_FV_BIN_ENV).map(PathBuf::from))
        .ok_or("missing --fv-bin (or TL_FLASHPROVE_FV_BIN)")?;
    let trusted_vk_root = flags
        .get("--trusted-vk-root")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os(SLOT02_TRUSTED_VK_ROOT_ENV).map(PathBuf::from))
        .ok_or("missing --trusted-vk-root (or TL_FLASHPROVE_TRUSTED_VK_ROOT)")?;
    let trusted_plans_dir = flags
        .get("--trusted-plans-dir")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os(SLOT02_TRUSTED_PLANS_DIR_ENV).map(PathBuf::from))
        .ok_or("missing --trusted-plans-dir (or TL_FLASHPROVE_TRUSTED_PLANS_DIR)")?;
    let expected_fv_sha256 = flags
        .get("--expected-fv-sha256")
        .map(str::to_owned)
        .or_else(|| std::env::var(SLOT02_FV_SHA256_ENV).ok())
        .filter(|s| !s.trim().is_empty())
        .map(|s| {
            decode_hex_fixed::<32>(&s)
                .ok_or_else(|| "invalid --expected-fv-sha256 (expected 64 hex chars)".to_owned())
        })
        .transpose()?;
    let timeout_ms: u64 = flags
        .get("--verify-timeout-ms")
        .map(|s| s.parse::<u64>().map_err(|_| "invalid --verify-timeout-ms"))
        .transpose()?
        .unwrap_or(DEFAULT_SLOT02_VERIFY_TIMEOUT_MS);
    let allow_toy_regtest = flags.has("--allow-toy-regtest");
    let chain_id_str = flags.get("--chain-id").unwrap_or("REGT");

    let verifier = SubprocessFlashProveVerifier::new(FlashProveVerifierConfig {
        fv_bin,
        expected_fv_sha256,
        trusted_vk_root,
        trusted_plans_dir,
        sidecar_dir,
        timeout_ms,
        allow_toy_regtest,
        enforce_plain_no_symlinks: true,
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
            pow: BitcoinPowProfile::RegtestLike,
            rules: BitcoinWitnessRules::SegwitActive,
            network: AdmissionNetwork::Regtest,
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
            applied_blocks.push(JsonValue::Object(vec![
                ("height".into(), JsonValue::Number(height.to_string())),
                ("hash".into(), JsonValue::Str(block_id_text(block_id))),
                (
                    "bootstrap_issuances".into(),
                    JsonValue::Number(issued.len().to_string()),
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

        let receipts_json: Vec<JsonValue> = report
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
                JsonValue::Object(vec![
                    (
                        "txid".into(),
                        JsonValue::Str(encode_hex(&r.txid.as_bytes())),
                    ),
                    ("position".into(), JsonValue::Number(r.position.to_string())),
                    ("disposition".into(), JsonValue::Str(disp.into())),
                    ("reason".into(), JsonValue::Str(r.reason.clone())),
                ])
            })
            .collect();
        let refused_count = outcomes.iter().filter(|o| !o.is_authenticated()).count();
        applied_blocks.push(JsonValue::Object(vec![
            ("height".into(), JsonValue::Number(height.to_string())),
            ("hash".into(), JsonValue::Str(block_id_text(block_id))),
            ("apply_ms".into(), JsonValue::Number(elapsed_ms.to_string())),
            (
                "accepted".into(),
                JsonValue::Number(report.accepted.to_string()),
            ),
            (
                "rejected".into(),
                JsonValue::Number(report.rejected.to_string()),
            ),
            (
                "refused_admission".into(),
                JsonValue::Number(refused_count.to_string()),
            ),
            ("receipts".into(), JsonValue::Array(receipts_json)),
        ]));
    }

    if durable.is_none() {
        meta.save(&state_dir)?;
    }

    let json = build_state_json(&meta, durable.as_ref(), Some(applied_blocks))?;
    println!("{}", json.to_json_string());
    Ok(())
}
