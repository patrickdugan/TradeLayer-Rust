//! Zero-dependency line-delimited JSON stdin/stdout harness for the canonical
//! TradeLayer-Rust PQSB-Legacy custody & bilateral Channel Rollover engine.
//!
//! Used by the live Bitcoin Core regtest verification suite to feed real mined
//! raw Bitcoin transactions and prevouts directly into `PqsbChannelBook`.

#![forbid(unsafe_code)]

use std::io::{self, BufRead, Write};
use std::time::Instant;

use tradelayer_core::admission::{AdmissionNetwork, ParentOutpoint, ParentOutput};
use tradelayer_core::bitcoin_p2tr_verify::verify_qpvm_tap_adjunct;
use tradelayer_core::client::RpcValue;
use tradelayer_core::ledger::{AccountId, ChannelSide, PropertyId};
use tradelayer_core::pqsb_channel_rollover::{
    AppliedPqsbTx, OffChainChannelTrade, PqsbChannelBook, RolloverDelta,
};
use tradelayer_core::pqsb_vault::{
    hex_lower, inspect_bare_pqsb_legacy_script, inspect_segwit_pqsb_tags_witness_script,
    PqAttestationHook, PqsbSegwitVaultId, PqsbVaultId, PqsbVaultProfile,
};
use tradelayer_core::qproof_channel_auth::{
    QproofChannelArm, QproofChannelAuthVerifier, QproofChannelTransitionStatement, TapAdjunctPair,
    LMS_PUBKEY_BYTES, QPROOF_CHANNEL_L1_SCRIPT_PQ_VERIFIED, QPROOF_CHANNEL_PRODUCTION_QUALIFIED,
    QPROOF_CHANNEL_PUBLIC_CHAIN_QUALIFIED,
};
use tradelayer_core::qproof_optimistic_finality::{
    FinalizeBatchProofRequest, FinalizeProofRequest, OptimisticChannelFinalityEngine,
    ProvisionalRolloverRequest,
};
use tradelayer_core::whir_state_oracle_settlement::{
    run_thousand_block_clearing_campaign, run_tradelayer_clearing_session,
    CanonicalTradeLayerStateRootV1, ClearingTradeSpec, CustodyInput, GeneralBlockTx,
    GeneralSignetTxOp, PrivateSignetGeneralBook, PrivateSignetReceipt, RegtestSpendV2,
    SettlementPayoutOutputV1, StateOracleCheckpointV1, StateOracleMode,
    ThousandBlockCampaignConfig, WhirOracleSettlementStatementV1, WhirSoundnessRegime,
    QUALIFICATION_BITVM3_ONCHAIN_VERIFIED, QUALIFICATION_CONSENSUS_READY,
    QUALIFICATION_CUSTODY_AUTHORIZED, QUALIFICATION_FULL_REFERENCE_PARITY,
    QUALIFICATION_TRANSITION_PROOF_COMPLETE, SIGNET_GENESIS,
};
use tradelayer_core::zk_qproof_adapter::{
    registry_inventory, QproofChannelVerifyingKeyV1, ZkVerifierRegistryDispatcher,
    QPROOF_CHANNEL_VERIFIER_VERSION,
};
use tradelayer_core::zk_verify::{MockZkVerifier, RecordedZkVerifier, ZK_REASON_VERIFIED};
use tradelayer_core::zk_whir_channel::{
    WhirChannelBatchVerifyingKeyV1, WhirChannelVerifyingKeyV1, ZkWhirChannelSubprocessAdapter,
    WHIR_CHANNEL_BATCH_VERIFIER_VERSION, WHIR_CHANNEL_VERIFIER_VERSION,
};

fn decode_hex(raw: &str) -> Result<Vec<u8>, String> {
    let clean = raw.trim();
    if !clean.len().is_multiple_of(2) {
        return Err("odd hex length".into());
    }
    let bytes = clean.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex char".to_owned())?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex char".to_owned())?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn field_opt_string(val: &RpcValue, key: &str) -> Result<Option<String>, String> {
    let Some(v) = val
        .field(key)
        .map_err(|e| format!("bad field {key}: {e:?}"))?
    else {
        return Ok(None);
    };
    if v.as_json().trim() == "null" {
        return Ok(None);
    }
    v.as_string()
        .map(Some)
        .map_err(|e| format!("bad string field {key}: {e:?}"))
}

fn field_string(val: &RpcValue, key: &str) -> Result<String, String> {
    field_opt_string(val, key)?.ok_or_else(|| format!("missing string field {key}"))
}

fn field_u64(val: &RpcValue, key: &str) -> Result<u64, String> {
    let f = val
        .field(key)
        .map_err(|e| format!("bad field {key}: {e:?}"))?
        .ok_or_else(|| format!("missing integer field {key}"))?;
    if let Ok(s) = f.as_string() {
        return s.parse::<u64>().map_err(|e| format!("bad u64 {key}: {e}"));
    }
    f.as_json()
        .trim()
        .parse::<u64>()
        .map_err(|e| format!("bad u64 {key}: {e}"))
}

fn field_u128(val: &RpcValue, key: &str) -> Result<u128, String> {
    let f = val
        .field(key)
        .map_err(|e| format!("bad field {key}: {e:?}"))?
        .ok_or_else(|| format!("missing integer field {key}"))?;
    if let Ok(s) = f.as_string() {
        return s
            .parse::<u128>()
            .map_err(|e| format!("bad u128 {key}: {e}"));
    }
    f.as_json()
        .trim()
        .parse::<u128>()
        .map_err(|e| format!("bad u128 {key}: {e}"))
}

fn field_i128(val: &RpcValue, key: &str) -> Result<i128, String> {
    let f = val
        .field(key)
        .map_err(|e| format!("bad field {key}: {e:?}"))?
        .ok_or_else(|| format!("missing signed integer field {key}"))?;
    if let Ok(s) = f.as_string() {
        return s
            .parse::<i128>()
            .map_err(|e| format!("bad i128 {key}: {e}"));
    }
    f.as_json()
        .trim()
        .parse::<i128>()
        .map_err(|e| format!("bad i128 {key}: {e}"))
}

fn field_bool(val: &RpcValue, key: &str, default: Option<bool>) -> Result<bool, String> {
    let Some(f) = val
        .field(key)
        .map_err(|e| format!("bad field {key}: {e:?}"))?
    else {
        return default.ok_or_else(|| format!("missing bool field {key}"));
    };
    match f.as_json().trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!("bad bool {key}: {other}")),
    }
}

fn decode_hex32(raw: &str, label: &str) -> Result<[u8; 32], String> {
    let bytes = decode_hex(raw).map_err(|e| format!("bad {label}: {e}"))?;
    bytes
        .try_into()
        .map_err(|v: Vec<u8>| format!("{label} must be 32 bytes, got {}", v.len()))
}

fn parse_network(s: &str) -> AdmissionNetwork {
    match s {
        "main" | "mainnet" => AdmissionNetwork::Mainnet,
        "test" | "testnet" | "testnet4" | "signet" => AdmissionNetwork::Testnet,
        _ => AdmissionNetwork::Regtest,
    }
}

fn custody_input(req: &RpcValue, name: &str) -> Result<CustodyInput, String> {
    let item = req
        .field(name)
        .map_err(|e| format!("{e:?}"))?
        .ok_or("missing prevout")?;
    Ok(CustodyInput {
        txid: decode_hex32(&field_string(&item, "txid")?, "txid")?,
        vout: field_u64(&item, "vout")?
            .try_into()
            .map_err(|_| "invalid vout")?,
        sats: field_u64(&item, "sats")?,
        script_pubkey: decode_hex(&field_string(&item, "script")?)?
            .try_into()
            .map_err(|_| "invalid prevout script")?,
    })
}

fn require_private_signet(req: &RpcValue) -> Result<(), String> {
    if field_string(req, "network")? != "signet"
        || field_string(req, "signet_challenge")? != "51"
        || field_string(req, "genesis_hash")? != hex_lower(&SIGNET_GENESIS)
    {
        return Err("isolated challenge-51 signet required".into());
    }
    Ok(())
}

fn receipt_snapshot(receipt: &PrivateSignetReceipt) -> String {
    let state = receipt.state();
    format!(
        r#"{{"ok":true,"receiptId":"{}","propertyId":164,"availableAtoms":"{}","supplyAtoms":"{}","stateRoot":"{}","balancesRoot":"{}","depositReceiptsRoot":"{}","blockHeight":{},"blockHash":"{}"}}"#,
        hex_lower(&receipt.id()),
        receipt.available(),
        receipt.supply(),
        hex_lower(&state.state_root()),
        hex_lower(&state.balances_root),
        hex_lower(&state.deposit_receipts_root),
        state.block_height,
        hex_lower(&state.block_hash)
    )
}

fn general_book_snapshot(general: &PrivateSignetGeneralBook) -> String {
    let state = general.state();
    let balances: Vec<String> = general
        .book()
        .available_balances()
        .iter()
        .map(|((acct, prop), atoms)| {
            format!(
                r#"{{"account":{},"propertyId":{},"atoms":"{}"}}"#,
                json_escape(acct.as_str()),
                prop.get(),
                atoms
            )
        })
        .collect();
    let receipts: Vec<String> = general
        .receipts()
        .iter()
        .map(|r| json_escape(&hex_lower(r)))
        .collect();
    let last_block = match general.last_block() {
        Some(applied) => format!(
            r#"{{"blockTxBatchDigest":{},"redemptionEvent":{},"withdrawalHolder":{},"withdrawalAmountSats":{},"withdrawalReceiptId":{}}}"#,
            json_escape(&hex_lower(&applied.block_tx_batch_digest)),
            applied
                .redemption_event
                .map_or_else(|| "null".to_owned(), |e| json_escape(&hex_lower(&e))),
            applied
                .withdrawal_holder
                .map_or_else(|| "null".to_owned(), |h| json_escape(&hex_lower(&h))),
            applied.withdrawal_amount_sats,
            applied
                .withdrawal_receipt_id
                .map_or_else(|| "null".to_owned(), |id| json_escape(&hex_lower(&id))),
        ),
        None => "null".to_owned(),
    };
    format!(
        r#"{{"ok":true,"depositReceiptId":"{}","propertyId":164,"supplyAtoms":"{}","feeSinkAtoms":"{}","balances":[{}],"receipts":[{}],"stateRoot":"{}","balancesRoot":"{}","channelsRoot":"{}","pendingWithdrawalsRoot":"{}","depositReceiptsRoot":"{}","feeSinksRoot":"{}","blockHeight":{},"blockHash":"{}","lastBlock":{}}}"#,
        hex_lower(&general.deposit_receipt_id()),
        general.supply(),
        general.fee_sink(),
        balances.join(","),
        receipts.join(","),
        hex_lower(&state.state_root()),
        hex_lower(&state.balances_root),
        hex_lower(&state.channels_root),
        hex_lower(&state.pending_withdrawals_root),
        hex_lower(&state.deposit_receipts_root),
        hex_lower(&state.fee_sinks_root),
        state.block_height,
        hex_lower(&state.block_hash),
        last_block
    )
}

fn decode_hex22(raw: &str, label: &str) -> Result<[u8; 22], String> {
    let bytes = decode_hex(raw).map_err(|e| format!("bad {label}: {e}"))?;
    bytes
        .try_into()
        .map_err(|v: Vec<u8>| format!("{label} must be 22 bytes, got {}", v.len()))
}

fn decode_hex56(raw: &str, label: &str) -> Result<[u8; LMS_PUBKEY_BYTES], String> {
    let bytes = decode_hex(raw).map_err(|e| format!("bad {label}: {e}"))?;
    bytes
        .try_into()
        .map_err(|v: Vec<u8>| format!("{label} must be {LMS_PUBKEY_BYTES} bytes, got {}", v.len()))
}

#[allow(clippy::too_many_arguments)]
fn handle_cmd(
    book: &mut PqsbChannelBook,
    qproof: &mut QproofChannelAuthVerifier,
    opt_engine: &mut Option<OptimisticChannelFinalityEngine>,
    dispatcher: &mut ZkVerifierRegistryDispatcher,
    receipt: &mut Option<PrivateSignetReceipt>,
    general: &mut Option<PrivateSignetGeneralBook>,
    line: &str,
) -> Result<String, String> {
    let req = RpcValue::parse(line).map_err(|e| format!("invalid json: {e:?}"))?;
    let cmd = field_string(&req, "cmd")?;
    match cmd.as_str() {
        "inspect_script" => {
            let script = decode_hex(&field_string(&req, "script_hex")?)?;
            let info = inspect_bare_pqsb_legacy_script(&script).map_err(|e| e.to_string())?;
            let vid = PqsbVaultId::from_bare_script(&script).map_err(|e| e.to_string())?;
            Ok(format!(
                "{{\"ok\":true,\"profile\":{},\"mempoolStandard\":false,\"allowedOnTimelockedUnwind\":false,\"vaultId\":{},\"scriptLen\":{},\"opCount\":{},\"expectedItems\":{},\"cosigPubkey\":{}}}",
                json_escape(PqsbVaultProfile::LegacyBareV1.as_str()),
                json_escape(vid.as_str()),
                info.script_len,
                info.op_count,
                info.expected_scriptsig_items,
                json_escape(&hex_lower(&info.cosig_pubkey))
            ))
        }
        "inspect_segwit_script" => {
            let net_str =
                field_opt_string(&req, "network")?.unwrap_or_else(|| "regtest".to_owned());
            let net = parse_network(&net_str);
            let witness_script = decode_hex(&field_string(&req, "witness_script_hex")?)?;
            let info = inspect_segwit_pqsb_tags_witness_script(&witness_script)
                .map_err(|e| e.to_string())?;
            let addr = info.bech32_address(net);
            Ok(format!(
                "{{\"ok\":true,\"profile\":{},\"mempoolStandard\":{},\"allowedOnTimelockedUnwind\":{},\"vaultId\":{},\"bech32Address\":{},\"p2wshScriptPubkeyHex\":{},\"witnessProgramHex\":{},\"witnessScriptLen\":{},\"opCount\":{},\"commitmentCount\":{},\"tagCheckCount\":{},\"lookupCount\":{},\"separatorCount\":{},\"cosigPubkey\":{}}}",
                json_escape(info.profile.as_str()),
                info.mempool_standard,
                info.allowed_on_timelocked_unwind,
                json_escape(&info.vault_id),
                json_escape(&addr),
                json_escape(&hex_lower(&info.p2wsh_script_pubkey)),
                json_escape(&hex_lower(&info.witness_program)),
                info.witness_script_len,
                info.op_count,
                info.commitment_count,
                info.tag_check_count,
                info.lookup_count,
                info.separator_count,
                json_escape(&hex_lower(&info.cosig_pubkey))
            ))
        }
        "compute_state_root" => {
            let net_str =
                field_opt_string(&req, "network")?.unwrap_or_else(|| "regtest".to_owned());
            let net = parse_network(&net_str);
            let genesis_hash = decode_hex32(&field_string(&req, "genesis_hash")?, "genesis_hash")?;
            let block_height = field_u64(&req, "block_height")?;
            let block_hash = decode_hex32(&field_string(&req, "block_hash")?, "block_hash")?;
            let mut receipts = Vec::new();
            if let Some(arr_val) = req
                .field("deposit_receipt_hashes")
                .map_err(|e| format!("bad deposit_receipt_hashes: {e:?}"))?
            {
                if arr_val.as_json().trim() != "null" {
                    for item in arr_val
                        .as_array()
                        .map_err(|e| format!("deposit_receipt_hashes array: {e:?}"))?
                    {
                        let s = item
                            .as_string()
                            .map_err(|e| format!("deposit receipt hex string: {e:?}"))?;
                        receipts.push(decode_hex32(&s, "deposit_receipt_hash")?);
                    }
                }
            }
            let root = CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
                book,
                net,
                genesis_hash,
                block_height,
                block_hash,
                &receipts,
            )
            .map_err(|e| e.to_string())?;
            let digest = root.state_root();
            Ok(format!(
                "{{\"ok\":true,\"stateRoot\":{},\"blockHeight\":{},\"balancesRoot\":{},\"channelsRoot\":{},\"pendingWithdrawalsRoot\":{},\"depositReceiptsRoot\":{},\"feeSinksRoot\":{}}}",
                json_escape(&hex_lower(&digest)),
                root.block_height,
                json_escape(&hex_lower(&root.balances_root)),
                json_escape(&hex_lower(&root.channels_root)),
                json_escape(&hex_lower(&root.pending_withdrawals_root)),
                json_escape(&hex_lower(&root.deposit_receipts_root)),
                json_escape(&hex_lower(&root.fee_sinks_root))
            ))
        }
        "issue_private_signet_receipt" => {
            require_private_signet(&req)?;
            if receipt.is_some() {
                return Err("deposit already issued".into());
            }
            let issued = PrivateSignetReceipt::issue(
                custody_input(&req, "vault_prevout")?,
                decode_hex(&field_string(&req, "destination")?)?
                    .try_into()
                    .map_err(|_| "invalid destination")?,
                field_u64(&req, "block_height")?,
                decode_hex32(&field_string(&req, "block_hash")?, "block_hash")?,
            )
            .map_err(|e| e.to_string())?;
            Ok(receipt_snapshot(receipt.insert(issued)))
        }
        "redeem_private_signet_receipt" => {
            require_private_signet(&req)?;
            let issued = receipt.as_mut().ok_or("unissued deposit")?;
            issued
                .redeem(
                    decode_hex32(&field_string(&req, "receipt_id")?, "receipt_id")?,
                    field_u64(&req, "block_height")?,
                    decode_hex32(&field_string(&req, "block_hash")?, "block_hash")?,
                )
                .map_err(|e| e.to_string())?;
            Ok(receipt_snapshot(issued))
        }
        "general_issue_deposit" => {
            require_private_signet(&req)?;
            if general.is_some() {
                return Err("general deposit already issued".into());
            }
            let issued = PrivateSignetGeneralBook::issue_deposit(
                custody_input(&req, "vault_prevout")?,
                decode_hex22(&field_string(&req, "destination")?, "destination")?,
                field_u64(&req, "block_height")?,
                decode_hex32(&field_string(&req, "block_hash")?, "block_hash")?,
            )
            .map_err(|e| e.to_string())?;
            Ok(general_book_snapshot(general.insert(issued)))
        }
        "general_issue_multi_depositor" => {
            require_private_signet(&req)?;
            if general.is_some() {
                return Err("general deposit already issued".into());
            }
            let deps_val = req
                .field("depositors")
                .map_err(|e| format!("bad depositors: {e:?}"))?
                .ok_or_else(|| "missing depositors array".to_owned())?;
            let mut depositors = Vec::new();
            for item in deps_val
                .as_array()
                .map_err(|e| format!("depositors array: {e:?}"))?
            {
                depositors.push((
                    decode_hex22(&field_string(&item, "account")?, "account")?,
                    field_u64(&item, "amount_sats")?,
                ));
            }
            let issued = PrivateSignetGeneralBook::issue_multi_depositor(
                custody_input(&req, "vault_prevout")?,
                &depositors,
                field_u64(&req, "block_height")?,
                decode_hex32(&field_string(&req, "block_hash")?, "block_hash")?,
            )
            .map_err(|e| e.to_string())?;
            Ok(general_book_snapshot(general.insert(issued)))
        }
        "run_clearing_session" => {
            let deps_val = req
                .field("depositors")
                .map_err(|e| format!("bad depositors: {e:?}"))?
                .ok_or_else(|| "missing depositors array".to_owned())?;
            let mut depositors = Vec::new();
            for item in deps_val
                .as_array()
                .map_err(|e| format!("depositors array: {e:?}"))?
            {
                depositors.push((
                    decode_hex22(&field_string(&item, "account")?, "account")?,
                    field_u64(&item, "amount_sats")?,
                ));
            }
            let trades_val = req
                .field("trades")
                .map_err(|e| format!("bad trades: {e:?}"))?
                .ok_or_else(|| "missing trades array".to_owned())?;
            let mut trades = Vec::new();
            for item in trades_val
                .as_array()
                .map_err(|e| format!("trades array: {e:?}"))?
            {
                trades.push(ClearingTradeSpec {
                    contract_id: field_u64(&item, "contract_id")?
                        .try_into()
                        .map_err(|_| "invalid contract_id")?,
                    long_holder: decode_hex22(&field_string(&item, "long_holder")?, "long_holder")?,
                    short_holder: decode_hex22(
                        &field_string(&item, "short_holder")?,
                        "short_holder",
                    )?,
                    open_price: field_u64(&item, "open_price")?
                        .try_into()
                        .map_err(|_| "invalid open_price")?,
                    close_price: field_u64(&item, "close_price")?
                        .try_into()
                        .map_err(|_| "invalid close_price")?,
                    qty_contracts: field_u64(&item, "qty_contracts")?
                        .try_into()
                        .map_err(|_| "invalid qty_contracts")?,
                    notional_sats: field_u64(&item, "notional_sats")?,
                });
            }
            let rep =
                run_tradelayer_clearing_session(&depositors, &trades).map_err(|e| e.to_string())?;
            let fmt_u64_map = |m: &std::collections::BTreeMap<[u8; 22], u64>| -> String {
                let items: Vec<String> = m
                    .iter()
                    .map(|(k, v)| format!("{}:{}", json_escape(&hex_lower(k)), v))
                    .collect();
                format!("{{{}}}", items.join(","))
            };
            let fmt_i64_map = |m: &std::collections::BTreeMap<[u8; 22], i64>| -> String {
                let items: Vec<String> = m
                    .iter()
                    .map(|(k, v)| format!("{}:{}", json_escape(&hex_lower(k)), v))
                    .collect();
                format!("{{{}}}", items.join(","))
            };
            let trade_rows: Vec<String> = rep
                .trades
                .iter()
                .map(|t| {
                    format!(
                        "{{\"tradeIndex\":{},\"openHeight\":{},\"closeHeight\":{},\"longHolder\":{},\"shortHolder\":{},\"openPrice\":{},\"closePrice\":{},\"qtyContracts\":{},\"notionalSats\":{},\"realizedPnlSats\":{},\"makerRebateSats\":{},\"protocolFeeSats\":{},\"winner\":{},\"loser\":{}}}",
                        t.trade_index,
                        t.open_height,
                        t.close_height,
                        json_escape(&hex_lower(&t.long_holder)),
                        json_escape(&hex_lower(&t.short_holder)),
                        t.open_price,
                        t.close_price,
                        t.qty_contracts,
                        t.notional_sats,
                        t.realized_pnl_sats,
                        t.maker_rebate_sats,
                        t.protocol_fee_sats,
                        json_escape(&hex_lower(&t.winner)),
                        json_escape(&hex_lower(&t.loser))
                    )
                })
                .collect();
            Ok(format!(
                "{{\"ok\":true,\"propertyId\":{},\"contractId\":{},\"totalSupplyAtoms\":{},\"protocolFeeAtoms\":{},\"tlecSnapshotSha256\":{},\"openPositionsAfterClose\":{},\"lockedMarginAfterClose\":{},\"unfundedLossAtoms\":{},\"conservationVerified\":true,\"initialBalances\":{},\"finalBalances\":{},\"realizedPnlByAccount\":{},\"trades\":[{}],\"qualification\":{{\"fullReferenceParity\":{},\"transitionProofComplete\":{},\"ConsensusReady\":{},\"custody_authorized\":{},\"bitvm3_onchain_verified\":{}}}}}",
                rep.property_id,
                rep.contract_id,
                rep.total_supply_atoms,
                rep.protocol_fee_atoms,
                json_escape(&hex_lower(&rep.tlec_snapshot_sha256)),
                rep.open_positions_after_close,
                rep.locked_margin_after_close,
                rep.unfunded_loss_atoms,
                fmt_u64_map(&rep.initial_balances),
                fmt_u64_map(&rep.final_balances),
                fmt_i64_map(&rep.realized_pnl_by_account),
                trade_rows.join(","),
                QUALIFICATION_FULL_REFERENCE_PARITY,
                QUALIFICATION_TRANSITION_PROOF_COMPLETE,
                QUALIFICATION_CONSENSUS_READY,
                QUALIFICATION_CUSTODY_AUTHORIZED,
                QUALIFICATION_BITVM3_ONCHAIN_VERIFIED
            ))
        }
        "run_thousand_block_clearing_campaign" => {
            let mut cfg = ThousandBlockCampaignConfig::default();
            if let Ok(seed) = field_u64(&req, "seed") {
                cfg.seed = seed;
            }
            if let Ok(blocks) = field_u64(&req, "oracle_blocks") {
                cfg.oracle_blocks = blocks;
            }
            if let Ok(a) = field_u64(&req, "cohort_a_trades") {
                cfg.cohort_a_trades = a as usize;
            }
            if let Ok(b) = field_u64(&req, "cohort_b_trades") {
                cfg.cohort_b_trades = b as usize;
            }
            let rep = run_thousand_block_clearing_campaign(&cfg).map_err(|e| e.to_string())?;
            let liq_rows: Vec<String> = rep
                .liquidation_events
                .iter()
                .map(|ev| {
                    format!(
                        "{{\"height\":{},\"owner\":{},\"status\":{},\"quantityBefore\":{},\"marginBeforeAtoms\":{},\"requiredBeforeAtoms\":{},\"topUpAtoms\":{},\"fillCount\":{},\"chargedFeeAtoms\":{},\"makerRebateAtoms\":{},\"collectedLossAtoms\":{},\"paidClaimAtoms\":{},\"unfundedLossAtoms\":{}}}",
                        ev.height,
                        json_escape(&ev.owner),
                        json_escape(&ev.status),
                        json_escape(&ev.quantity_before),
                        ev.margin_before_atoms,
                        ev.required_before_atoms,
                        ev.top_up_atoms,
                        ev.fill_count,
                        ev.charged_fee_atoms,
                        ev.maker_rebate_atoms,
                        ev.collected_loss_atoms,
                        ev.paid_claim_atoms,
                        ev.unfunded_loss_atoms
                    )
                })
                .collect();
            let bal_rows: Vec<String> = rep
                .final_balances
                .iter()
                .map(|(k, v)| format!("{}:{}", json_escape(k), v))
                .collect();
            let sample_rows: Vec<String> = rep
                .oracle_sample_prices_1e4
                .iter()
                .map(|(s, p)| format!("[{s},{p}]"))
                .collect();
            Ok(format!(
                "{{\"ok\":true,\"seed\":{},\"propertyId\":{},\"contractId\":{},\"totalSupplyAtoms\":{},\"oracleBlocks\":{},\"startPrice1e4\":{},\"minPrice1e4\":{},\"maxPrice1e4\":{},\"endPrice1e4\":{},\"minStepBpsX100\":{},\"maxStepBpsX100\":{},\"upSteps\":{},\"downSteps\":{},\"cohortATradeCount\":{},\"cohortBTradeCount\":{},\"totalMatchedTradeReceipts\":{},\"fundingEpochsSettled\":{},\"fundingPaidEpochs\":{},\"markEpochsSettled\":{},\"liquidationEvents\":[{}],\"openPositionsFinal\":{},\"lockedMarginFinal\":{},\"restingOrdersFinal\":{},\"feeCustodyAtoms\":{},\"insuranceCustodyAtoms\":{},\"insuranceReserveAtoms\":{},\"lossPoolAtoms\":{},\"unfundedLossAtoms\":{},\"oracleSeriesSha256\":{},\"tlecMidpointSha256\":{},\"tlecFinalSha256\":{},\"tlecFinalBytes\":{},\"finalBalances\":{{{}}},\"oracleSamplePrices1e4\":[{}],\"resiliency\":{{\"duplicateTxidRejectedAtomically\":{},\"insufficientMarginRejectedAtomically\":{},\"outOfGuardLiquidationHalted\":{},\"insuranceBackstopCoveredAtoms\":{},\"midpointTlecRoundtripVerified\":{},\"finalTlecRoundtripVerified\":{},\"conservationCheckedBlocks\":{}}},\"qualification\":{{\"fullReferenceParity\":{},\"transitionProofComplete\":{},\"ConsensusReady\":{},\"custody_authorized\":{},\"bitvm3_onchain_verified\":{}}}}}",
                rep.seed,
                rep.property_id,
                rep.contract_id,
                rep.total_supply_atoms,
                rep.oracle_blocks,
                rep.start_price_1e4,
                rep.min_price_1e4,
                rep.max_price_1e4,
                rep.end_price_1e4,
                rep.min_step_bps_x100,
                rep.max_step_bps_x100,
                rep.up_steps,
                rep.down_steps,
                rep.cohort_a_trade_count,
                rep.cohort_b_trade_count,
                rep.total_matched_trade_receipts,
                rep.funding_epochs_settled,
                rep.funding_paid_epochs,
                rep.mark_epochs_settled,
                liq_rows.join(","),
                rep.open_positions_final,
                rep.locked_margin_final,
                rep.resting_orders_final,
                rep.fee_custody_atoms,
                rep.insurance_custody_atoms,
                rep.insurance_reserve_atoms,
                rep.loss_pool_atoms,
                rep.unfunded_loss_atoms,
                json_escape(&hex_lower(&rep.oracle_series_sha256)),
                json_escape(&hex_lower(&rep.tlec_midpoint_sha256)),
                json_escape(&hex_lower(&rep.tlec_final_sha256)),
                rep.tlec_final_bytes,
                bal_rows.join(","),
                sample_rows.join(","),
                rep.resiliency.duplicate_txid_rejected_atomically,
                rep.resiliency.insufficient_margin_rejected_atomically,
                rep.resiliency.out_of_guard_liquidation_halted,
                rep.resiliency.insurance_backstop_covered_atoms,
                rep.resiliency.midpoint_tlec_roundtrip_verified,
                rep.resiliency.final_tlec_roundtrip_verified,
                rep.resiliency.conservation_checked_blocks,
                QUALIFICATION_FULL_REFERENCE_PARITY,
                QUALIFICATION_TRANSITION_PROOF_COMPLETE,
                QUALIFICATION_CONSENSUS_READY,
                QUALIFICATION_CUSTODY_AUTHORIZED,
                QUALIFICATION_BITVM3_ONCHAIN_VERIFIED
            ))
        }
        "general_apply_block" => {
            require_private_signet(&req)?;
            let state = general.as_mut().ok_or("unissued general deposit")?;
            let block_height = field_u64(&req, "block_height")?;
            let block_hash = decode_hex32(&field_string(&req, "block_hash")?, "block_hash")?;
            let txs_val = req
                .field("txs")
                .map_err(|e| format!("bad txs: {e:?}"))?
                .ok_or_else(|| "missing txs array".to_owned())?;
            let mut txs = Vec::new();
            for item in txs_val
                .as_array()
                .map_err(|e| format!("txs array: {e:?}"))?
            {
                let txid_display = decode_hex32(&field_string(&item, "txid")?, "txid")?;
                let op_str = field_string(&item, "op")?;
                let op = match op_str.as_str() {
                    "non_tl" => GeneralSignetTxOp::NonTl,
                    "send" => GeneralSignetTxOp::Send {
                        sender: decode_hex22(&field_string(&item, "sender")?, "sender")?,
                        recipient: decode_hex22(&field_string(&item, "recipient")?, "recipient")?,
                        amount_sats: field_u64(&item, "amount_sats")?,
                    },
                    "redeem" => GeneralSignetTxOp::Redeem {
                        holder: decode_hex22(&field_string(&item, "holder")?, "holder")?,
                        receipt_id: decode_hex32(
                            &field_string(&item, "receipt_id")?,
                            "receipt_id",
                        )?,
                        amount_sats: field_u64(&item, "amount_sats")?,
                    },
                    "fee_sink" => GeneralSignetTxOp::FeeSink {
                        sender: decode_hex22(&field_string(&item, "sender")?, "sender")?,
                        amount_sats: field_u64(&item, "amount_sats")?,
                    },
                    "issue" => GeneralSignetTxOp::Issue {
                        receipt_id: decode_hex32(
                            &field_string(&item, "receipt_id")?,
                            "receipt_id",
                        )?,
                        recipient: decode_hex22(&field_string(&item, "recipient")?, "recipient")?,
                        amount_sats: field_u64(&item, "amount_sats")?,
                    },
                    "clearing_settle" => GeneralSignetTxOp::ClearingSettle {
                        contract_id: field_u64(&item, "contract_id")?
                            .try_into()
                            .map_err(|_| "invalid contract_id")?,
                        long_holder: decode_hex22(
                            &field_string(&item, "long_holder")?,
                            "long_holder",
                        )?,
                        short_holder: decode_hex22(
                            &field_string(&item, "short_holder")?,
                            "short_holder",
                        )?,
                        open_price: field_u64(&item, "open_price")?
                            .try_into()
                            .map_err(|_| "invalid open_price")?,
                        close_price: field_u64(&item, "close_price")?
                            .try_into()
                            .map_err(|_| "invalid close_price")?,
                        qty_contracts: field_u64(&item, "qty_contracts")?
                            .try_into()
                            .map_err(|_| "invalid qty_contracts")?,
                        notional_sats: field_u64(&item, "notional_sats")?,
                    },
                    other => return Err(format!("unknown general tx op: {other}")),
                };
                txs.push(GeneralBlockTx { txid_display, op });
            }
            state
                .apply_general_block(block_height, block_hash, &txs)
                .map_err(|e| e.to_string())?;
            Ok(general_book_snapshot(state))
        }
        "validate_whir_settlement_statement"
        | "validate_private_signet_redemption"
        | "validate_general_signet_withdrawal"
        | "validate_testnet_clearing_withdrawal" => {
            let current_height = field_u64(&req, "current_height")?;
            let signet = cmd == "validate_private_signet_redemption"
                || cmd == "validate_general_signet_withdrawal"
                || cmd == "validate_testnet_clearing_withdrawal";
            let general_mode = cmd == "validate_general_signet_withdrawal";
            let clearing_std_mode = cmd == "validate_testnet_clearing_withdrawal";
            if signet {
                require_private_signet(&req)?;
            } else if field_string(&req, "network")? != "regtest" {
                return Err("regtest only".into());
            }
            let hash = |key: &str| decode_hex32(&field_string(&req, key)?, key);
            let expected_prev = hash("expected_prev_state_root")?;
            let expected_next = hash("expected_next_state_root")?;
            let spend = RegtestSpendV2 {
                inputs: [
                    custody_input(&req, "vault_prevout")?,
                    custody_input(&req, "guardian_prevout")?,
                ],
                residual: PqsbSegwitVaultId::from_witness_script(&decode_hex(&field_string(
                    &req,
                    "residual_witness_script",
                )?)?)
                .map_err(|e| e.to_string())?,
                lock_time: field_u64(&req, "lock_time")?
                    .try_into()
                    .map_err(|_| "invalid lock time")?,
                checkpoint_block: hash("checkpoint_block")?,
            };
            let proposed = decode_hex(&field_string(&req, "unsigned_tx")?)?;
            let oracle_mode_str = field_string(&req, "oracle_mode")?;
            let oracle_mode = StateOracleMode::parse(&oracle_mode_str)
                .ok_or_else(|| format!("unsupported oracle_mode: {oracle_mode_str}"))?;
            let checkpoint = StateOracleCheckpointV1 {
                oracle_epoch: field_u64(&req, "oracle_epoch")?,
                state_root_prev: decode_hex32(
                    &field_string(&req, "state_root_prev")?,
                    "state_root_prev",
                )?,
                state_root_next: decode_hex32(
                    &field_string(&req, "state_root_next")?,
                    "state_root_next",
                )?,
                oracle_mode,
                oracle_quorum_id: field_string(&req, "oracle_quorum_id")?,
                attestation_root: decode_hex32(
                    &field_string(&req, "attestation_root")?,
                    "attestation_root",
                )?,
                checkpoint_height: field_u64(&req, "checkpoint_height")?,
                freshness_max_blocks: field_u64(&req, "freshness_max_blocks")?,
                fraud_halted: field_bool(&req, "fraud_halted", None)?,
            };

            let profile_str = field_string(&req, "residual_profile")?;
            let residual_profile = PqsbVaultProfile::parse(&profile_str)
                .ok_or_else(|| format!("unsupported residual_profile: {profile_str}"))?;
            let regime_str = field_string(&req, "soundness_regime")?;
            let soundness_regime = WhirSoundnessRegime::parse(&regime_str)
                .ok_or_else(|| format!("unsupported soundness_regime: {regime_str}"))?;

            let payouts_val = req
                .field("payouts")
                .map_err(|e| format!("bad payouts: {e:?}"))?
                .ok_or_else(|| "missing payouts array".to_owned())?;
            let mut payouts = Vec::new();
            for item in payouts_val
                .as_array()
                .map_err(|e| format!("payouts array: {e:?}"))?
            {
                let amount_sats = field_u64(&item, "amount_sats")?;
                let script_pubkey = decode_hex(&field_string(&item, "script_pubkey_hex")?)?;
                payouts.push(SettlementPayoutOutputV1 {
                    amount_sats,
                    script_pubkey,
                });
            }
            let ordered_hash = hash("ordered_payout_vector_hash_v2")?;
            let stmt = WhirOracleSettlementStatementV1 {
                state_oracle_checkpoint: checkpoint,
                funding_set_root: decode_hex32(
                    &field_string(&req, "funding_set_root")?,
                    "funding_set_root",
                )?,
                funding_total_sats: field_u128(&req, "funding_total_sats")?,
                payouts,
                ordered_payout_vector_hash_v2: ordered_hash,
                residual_vault_id: field_string(&req, "residual_vault_id")?,
                residual_profile,
                residual_sats: field_u128(&req, "residual_sats")?,
                fee_sats: field_u128(&req, "fee_sats")?,
                expiry_height: field_u64(&req, "expiry_height")?,
                timelocked_unwind: field_bool(&req, "timelocked_unwind", None)?,
                whir_program_id: field_string(&req, "whir_program_id")?,
                soundness_regime,
            };
            let digest = if clearing_std_mode {
                general
                    .as_ref()
                    .ok_or("unissued general deposit")?
                    .bind_standard_relay_withdrawal(
                        &spend,
                        &stmt,
                        current_height,
                        (expected_prev, expected_next),
                        &proposed,
                    )
            } else if general_mode {
                general
                    .as_ref()
                    .ok_or("unissued general deposit")?
                    .bind_general_withdrawal(
                        &spend,
                        &stmt,
                        current_height,
                        (expected_prev, expected_next),
                        &proposed,
                    )
            } else if signet {
                receipt.as_ref().ok_or("unissued deposit")?.bind_withdrawal(
                    &spend,
                    &stmt,
                    current_height,
                    (expected_prev, expected_next),
                    &proposed,
                )
            } else {
                spend.bind(
                    &stmt,
                    current_height,
                    expected_prev,
                    expected_next,
                    &proposed,
                )
            }
            .map_err(|e| e.to_string())?;
            let checkpoint_digest = stmt.state_oracle_checkpoint.checkpoint_digest();
            Ok(format!(
                "{{\"ok\":true,\"statementDigest\":{},\"checkpointDigest\":{},\"orderedPayoutVectorHashV2\":{},\"residualProfile\":{},\"mempoolStandard\":{},\"allowedOnTimelockedUnwind\":{},\"soundnessRegime\":{},\"qualification\":{{\"fullReferenceParity\":{},\"transitionProofComplete\":{},\"ConsensusReady\":{},\"custody_authorized\":{},\"bitvm3_onchain_verified\":{}}}}}",
                json_escape(&hex_lower(&digest)),
                json_escape(&hex_lower(&checkpoint_digest)),
                json_escape(&hex_lower(&stmt.ordered_payout_vector_hash_v2)),
                json_escape(stmt.residual_profile.as_str()),
                (!signet || clearing_std_mode) && stmt.residual_profile.mempool_standard(),
                stmt.residual_profile.allowed_on_timelocked_unwind(),
                json_escape(stmt.soundness_regime.as_str()),
                QUALIFICATION_FULL_REFERENCE_PARITY,
                QUALIFICATION_TRANSITION_PROOF_COMPLETE,
                QUALIFICATION_CONSENSUS_READY,
                QUALIFICATION_CUSTODY_AUTHORIZED,
                QUALIFICATION_BITVM3_ONCHAIN_VERIFIED
            ))
        }
        "credit" => {
            let account = AccountId::try_from(field_string(&req, "account")?.as_str())
                .map_err(|e| format!("invalid account: {e:?}"))?;
            let prop = PropertyId::try_from(field_u64(&req, "property_id")? as u32)
                .map_err(|e| format!("invalid property: {e:?}"))?;
            let atoms = field_u128(&req, "atoms")?;
            book.credit_available(account.clone(), prop, atoms)
                .map_err(|e| e.to_string())?;
            let bal = book.available_atoms(&account, prop);
            Ok(format!("{{\"ok\":true,\"availableAtoms\":\"{bal}\"}}"))
        }
        "apply_tx" => {
            let net_str =
                field_opt_string(&req, "network")?.unwrap_or_else(|| "regtest".to_owned());
            let net = parse_network(&net_str);
            let height = field_u64(&req, "block_height")?;
            let raw_tx = decode_hex(&field_string(&req, "raw_tx_hex")?)?;
            let parent_sats = field_u64(&req, "parent_satoshis")?;
            let parent_spk = decode_hex(&field_string(&req, "parent_script_hex")?)?;
            let parent_funding = match field_opt_string(&req, "raw_parent_tx_hex")? {
                Some(h) if !h.is_empty() => Some(decode_hex(&h)?),
                _ => None,
            };
            let parent = ParentOutput {
                amount_satoshis: parent_sats,
                script_pubkey: parent_spk,
            };
            let applied = book
                .apply_raw_bitcoin_tx(net, height, &raw_tx, &parent, parent_funding.as_deref())
                .map_err(|e| e.to_string())?;
            match applied {
                AppliedPqsbTx::Commit {
                    txid_display,
                    sender,
                    channel,
                    side,
                    withdraw_authority,
                    property_id,
                    amount_atoms,
                } => Ok(format!(
                    "{{\"ok\":true,\"kind\":\"commit\",\"txid\":{},\"sender\":{},\"channel\":{},\"side\":{},\"withdrawAuthority\":{},\"propertyId\":{},\"amountAtoms\":\"{}\"}}",
                    json_escape(&hex_lower(&txid_display)),
                    json_escape(sender.as_str()),
                    json_escape(channel.as_str()),
                    json_escape(if side == ChannelSide::A { "A" } else { "B" }),
                    json_escape(withdraw_authority.as_str()),
                    property_id.get(),
                    amount_atoms
                )),
                AppliedPqsbTx::ChannelRollover {
                    txid_display,
                    from_channel,
                    to_channel,
                    rollover_seq,
                    withdraw_authority_a,
                    withdraw_authority_b,
                    pq_attestation_hook,
                } => Ok(format!(
                    "{{\"ok\":true,\"kind\":\"rollover\",\"txid\":{},\"fromChannel\":{},\"toChannel\":{},\"rolloverSeq\":{},\"withdrawAuthorityA\":{},\"withdrawAuthorityB\":{},\"pqAttestationHook\":{}}}",
                    json_escape(&hex_lower(&txid_display)),
                    json_escape(from_channel.as_str()),
                    json_escape(to_channel.as_str()),
                    rollover_seq,
                    withdraw_authority_a.as_ref().map_or_else(|| "null".to_owned(), |a| json_escape(a.as_str())),
                    withdraw_authority_b.as_ref().map_or_else(|| "null".to_owned(), |a| json_escape(a.as_str())),
                    pq_attestation_hook.as_ref().map_or_else(|| "null".to_owned(), |h| json_escape(&h.encode()))
                )),
                AppliedPqsbTx::WithdrawQueued {
                    txid_display,
                    channel,
                    side,
                    authority,
                    credit_target,
                    unlock_height,
                    amounts,
                } => {
                    let amt_items: Vec<String> = amounts
                        .iter()
                        .map(|(p, a)| format!("\"{}\":\"{}\"", p.get(), a))
                        .collect();
                    Ok(format!(
                        "{{\"ok\":true,\"kind\":\"withdraw_queued\",\"txid\":{},\"channel\":{},\"side\":{},\"authority\":{},\"creditTarget\":{},\"unlockHeight\":{},\"amounts\":{{{}}}}}",
                        json_escape(&hex_lower(&txid_display)),
                        json_escape(channel.as_str()),
                        json_escape(if side == ChannelSide::A { "A" } else { "B" }),
                        json_escape(authority.as_str()),
                        json_escape(credit_target.as_str()),
                        unlock_height,
                        amt_items.join(",")
                    ))
                }
            }
        }
        "check_trade" => {
            let channel = AccountId::try_from(field_string(&req, "channel")?.as_str())
                .map_err(|e| format!("invalid channel: {e:?}"))?;
            let prop = PropertyId::try_from(field_u64(&req, "property_id")? as u32)
                .map_err(|e| format!("invalid prop: {e:?}"))?;
            let delta_a = field_i128(&req, "delta_a_atoms")?;
            let nonce = field_u64(&req, "trade_nonce")?;
            book.validate_channel_trade(&OffChainChannelTrade {
                channel,
                property_id: prop,
                delta_a_atoms: delta_a,
                trade_nonce: nonce,
            })
            .map_err(|e| e.to_string())?;
            Ok("{\"ok\":true,\"tradeAllowed\":true}".to_owned())
        }
        "settle_withdrawals" => {
            let height = field_u64(&req, "block_height")?;
            let settled = book
                .settle_due_withdrawals(height)
                .map_err(|e| e.to_string())?;
            let rows: Vec<String> = settled
                .iter()
                .map(|s| {
                    let amts: Vec<String> = s
                        .amounts
                        .iter()
                        .map(|(p, a)| format!("\"{}\":\"{}\"", p.get(), a))
                        .collect();
                    format!(
                        "{{\"txid\":{},\"channel\":{},\"creditTarget\":{},\"settledHeight\":{},\"amounts\":{{{}}}}}",
                        json_escape(&hex_lower(&s.txid_display)),
                        json_escape(s.channel.as_str()),
                        json_escape(s.credit_target.as_str()),
                        s.settled_height,
                        amts.join(",")
                    )
                })
                .collect();
            Ok(format!("{{\"ok\":true,\"settled\":[{}]}}", rows.join(",")))
        }
        "channel_column" => {
            let chan = field_string(&req, "channel")?;
            let commit = field_opt_string(&req, "commit_address")?;
            let view = book.channel_column_view_json(&chan, commit.as_deref());
            Ok(format!("{{\"ok\":true,\"view\":{view}}}"))
        }
        "channel_balances" => {
            let chan = AccountId::try_from(field_string(&req, "channel")?.as_str())
                .map_err(|e| format!("invalid channel: {e:?}"))?;
            let rec = book
                .channel(&chan)
                .ok_or_else(|| format!("unknown channel {}", chan.as_str()))?;
            let fmt_map = |m: &std::collections::BTreeMap<PropertyId, u128>| -> String {
                let items: Vec<String> = m
                    .iter()
                    .map(|(p, a)| format!("\"{}\":\"{}\"", p.get(), a))
                    .collect();
                format!("{{{}}}", items.join(","))
            };
            Ok(format!(
                "{{\"ok\":true,\"channel\":{},\"retired\":{},\"rolloverSeq\":{},\"A\":{},\"B\":{}}}",
                json_escape(rec.channel.as_str()),
                rec.retired,
                rec.rollover_seq,
                fmt_map(&rec.balances_a),
                fmt_map(&rec.balances_b)
            ))
        }
        "balance" => {
            let account = AccountId::try_from(field_string(&req, "account")?.as_str())
                .map_err(|e| format!("invalid account: {e:?}"))?;
            let prop = PropertyId::try_from(field_u64(&req, "property_id")? as u32)
                .map_err(|e| format!("invalid prop: {e:?}"))?;
            let bal = book.available_atoms(&account, prop);
            let sink = book.fee_sink_atoms(prop);
            Ok(format!(
                "{{\"ok\":true,\"availableAtoms\":\"{bal}\",\"feeSinkAtoms\":\"{sink}\"}}"
            ))
        }
        "set_require_pq_attestation" => {
            let require = field_bool(&req, "require", None)?;
            book.require_pq_attestation = require;
            Ok(format!(
                "{{\"ok\":true,\"requirePqAttestation\":{require}}}"
            ))
        }
        "verify_p2tr_adjunct" => {
            let t0 = Instant::now();
            let manifest = decode_hex(&field_string(&req, "manifest_hex")?)?;
            let cb = decode_hex(&field_string(&req, "control_block_hex")?)?;
            let spk = decode_hex(&field_string(&req, "script_pubkey_hex")?)?;
            let info = verify_qpvm_tap_adjunct(&manifest, &cb, &spk).map_err(|e| e.to_string())?;
            let elapsed_us = t0.elapsed().as_micros();
            Ok(format!(
                "{{\"ok\":true,\"manifestCommitment\":{},\"adjunctLeafHash\":{},\"outputXonly\":{},\"outputParity\":{},\"shadowAuthorityId\":{},\"verifyUs\":{elapsed_us}}}",
                json_escape(&hex_lower(&info.manifest_commitment)),
                json_escape(&hex_lower(&info.adjunct_leaf_hash)),
                json_escape(&hex_lower(&info.output_xonly)),
                info.output_parity,
                json_escape(&hex_lower(&info.shadow_authority_id))
            ))
        }
        "verify_qproof_transition" => {
            let t0 = Instant::now();
            let network =
                field_opt_string(&req, "network")?.unwrap_or_else(|| "regtest".to_owned());
            let arm_str = field_string(&req, "arm")?;
            let arm = QproofChannelArm::parse(&arm_str)
                .ok_or_else(|| format!("unsupported Qproof arm: {arm_str}"))?;
            let mut prev_txid_raw =
                decode_hex32(&field_string(&req, "prev_txid_display")?, "prev_txid")?;
            prev_txid_raw.reverse();
            let prev_vout = u32::try_from(field_u64(&req, "prev_vout")?)
                .map_err(|_| "invalid prev_vout".to_owned())?;
            let prev_channel_spk = decode_hex(&field_string(&req, "prev_channel_spk_hex")?)?;
            let next_channel_spk = decode_hex(&field_string(&req, "next_channel_spk_hex")?)?;
            let rollover_seq = field_u64(&req, "rollover_seq")?;
            let property_id = u32::try_from(field_u64(&req, "property_id")?)
                .map_err(|_| "invalid property_id".to_owned())?;
            let balance_a_before = field_u128(&req, "balance_a_before")?;
            let balance_b_before = field_u128(&req, "balance_b_before")?;
            let delta_a_atoms = field_i128(&req, "delta_a_atoms")?;
            let delta_b_atoms = field_i128(&req, "delta_b_atoms")?;
            let fee_sink_atoms = field_u128(&req, "fee_sink_atoms")?;
            let balance_a_after = field_u128(&req, "balance_a_after")?;
            let balance_b_after = field_u128(&req, "balance_b_after")?;
            let withdraw_authority_a = field_string(&req, "withdraw_authority_a")?;
            let withdraw_authority_b = field_string(&req, "withdraw_authority_b")?;
            let lms_pubkey_a =
                decode_hex56(&field_string(&req, "lms_pubkey_a_hex")?, "lms_pubkey_a")?;
            let lms_pubkey_b =
                decode_hex56(&field_string(&req, "lms_pubkey_b_hex")?, "lms_pubkey_b")?;
            let sig_a = decode_hex(&field_string(&req, "sig_a_hex")?)?;
            let sig_b = decode_hex(&field_string(&req, "sig_b_hex")?)?;
            let observed_hook = match field_opt_string(&req, "observed_hook")? {
                Some(raw) if !raw.is_empty() => {
                    PqAttestationHook::parse(&raw).map_err(|e| e.to_string())?
                }
                _ => None,
            };
            let tap_manifest_next_commitment =
                match field_opt_string(&req, "tap_manifest_next_commitment_hex")? {
                    Some(h) if !h.is_empty() => {
                        Some(decode_hex32(&h, "tap_manifest_next_commitment")?)
                    }
                    _ => None,
                };
            let tap_prev_manifest = match field_opt_string(&req, "prev_manifest_hex")? {
                Some(h) if !h.is_empty() => Some(decode_hex(&h)?),
                _ => None,
            };
            let tap_prev_cb = match field_opt_string(&req, "prev_control_block_hex")? {
                Some(h) if !h.is_empty() => Some(decode_hex(&h)?),
                _ => None,
            };
            let tap_next_manifest = match field_opt_string(&req, "next_manifest_hex")? {
                Some(h) if !h.is_empty() => Some(decode_hex(&h)?),
                _ => None,
            };
            let tap_next_cb = match field_opt_string(&req, "next_control_block_hex")? {
                Some(h) if !h.is_empty() => Some(decode_hex(&h)?),
                _ => None,
            };
            let pair_owned = match (
                tap_prev_manifest.as_deref(),
                tap_prev_cb.as_deref(),
                tap_next_manifest.as_deref(),
                tap_next_cb.as_deref(),
            ) {
                (Some(pm), Some(pc), Some(nm), Some(nc)) => Some(TapAdjunctPair {
                    prev_manifest: pm,
                    prev_control_block: pc,
                    next_manifest: nm,
                    next_control_block: nc,
                }),
                _ => None,
            };
            let stmt = QproofChannelTransitionStatement {
                network,
                arm,
                prev_outpoint: ParentOutpoint {
                    txid_raw: prev_txid_raw,
                    vout: prev_vout,
                },
                prev_channel_spk,
                next_channel_spk,
                rollover_seq,
                property_id,
                balance_a_before,
                balance_b_before,
                delta: RolloverDelta {
                    property_id,
                    delta_a_atoms,
                    delta_b_atoms,
                    fee_sink_atoms,
                },
                balance_a_after,
                balance_b_after,
                withdraw_authority_a,
                withdraw_authority_b,
                lms_pubkey_a,
                lms_pubkey_b,
                tap_manifest_next_commitment,
            };
            let verified = qproof
                .verify_and_record_transition(
                    &stmt,
                    &sig_a,
                    &sig_b,
                    observed_hook.as_ref(),
                    pair_owned.as_ref(),
                )
                .map_err(|e| e.to_string())?;
            let elapsed_us = t0.elapsed().as_micros();
            Ok(format!(
                "{{\"ok\":true,\"transitionDigest\":{},\"hookDigest\":{},\"expectedHook\":{},\"lmsSlotA\":{},\"lmsSlotB\":{},\"spentSlotCount\":{},\"tapAdjunctVerified\":{},\"verifyUs\":{},\"qualification\":{{\"productionQualified\":{},\"l1ScriptPqVerified\":{},\"publicChainQualified\":{}}}}}",
                json_escape(&hex_lower(&verified.transition_digest)),
                json_escape(&hex_lower(&verified.hook_digest)),
                json_escape(&verified.expected_hook.encode()),
                verified.lms_slot_a,
                verified.lms_slot_b,
                qproof.spent_slot_count(),
                verified.next_tap_adjunct.is_some(),
                elapsed_us,
                QPROOF_CHANNEL_PRODUCTION_QUALIFIED,
                QPROOF_CHANNEL_L1_SCRIPT_PQ_VERIFIED,
                QPROOF_CHANNEL_PUBLIC_CHAIN_QUALIFIED
            ))
        }
        "verify_qproof_settlement" => {
            let t0 = Instant::now();
            let party_str = field_string(&req, "party")?;
            let party: &'static str = match party_str.as_str() {
                "A" => "A",
                "B" => "B",
                _ => return Err(format!("invalid party: {party_str}")),
            };
            let lms_pubkey = decode_hex56(&field_string(&req, "lms_pubkey_hex")?, "lms_pubkey")?;
            let settlement_digest = decode_hex32(
                &field_string(&req, "settlement_digest_hex")?,
                "settlement_digest",
            )?;
            let sig = decode_hex(&field_string(&req, "sig_hex")?)?;
            let slot = qproof
                .verify_and_record_settlement(party, &lms_pubkey, &settlement_digest, &sig)
                .map_err(|e| e.to_string())?;
            let elapsed_us = t0.elapsed().as_micros();
            Ok(format!(
                "{{\"ok\":true,\"party\":{},\"lmsSlot\":{},\"spentSlotCount\":{},\"verifyUs\":{elapsed_us}}}",
                json_escape(party),
                slot,
                qproof.spent_slot_count()
            ))
        }
        "opt_inventory" => {
            let rows: Vec<String> = registry_inventory()
                .iter()
                .map(|e| {
                    format!(
                        "{{\"backendId\":{},\"zkSystemCode\":{},\"registeredInZkVerifyV1\":{},\"verifierVersion\":{},\"implementedInProcess\":{},\"status\":{},\"assuranceKind\":{},\"canAuthorizeFinalChannelSettlement\":{},\"sourceModule\":{},\"notes\":{}}}",
                        json_escape(e.backend_id),
                        e.zk_system_code.map_or_else(|| "null".to_owned(), |c| c.to_string()),
                        e.registered_in_zk_verify_v1,
                        e.verifier_version.map_or_else(|| "null".to_owned(), |v| v.to_string()),
                        e.implemented_in_process,
                        json_escape(e.status),
                        json_escape(e.assurance_kind),
                        e.can_authorize_final_channel_settlement,
                        json_escape(e.source_module),
                        json_escape(e.notes),
                    )
                })
                .collect();
            Ok(format!(
                "{{\"ok\":true,\"inventory\":[{}]}}",
                rows.join(",")
            ))
        }
        "opt_init" => {
            let net_str =
                field_opt_string(&req, "network")?.unwrap_or_else(|| "regtest".to_owned());
            let net = parse_network(&net_str);
            let genesis_hash = decode_hex32(&field_string(&req, "genesis_hash")?, "genesis_hash")?;
            let anchor = decode_hex32(&field_string(&req, "anchor")?, "anchor")?;
            let admin = AccountId::try_from(
                field_opt_string(&req, "admin")?
                    .as_deref()
                    .unwrap_or("tl_zk_admin"),
            )
            .map_err(|e| format!("invalid admin: {e:?}"))?;
            let fee_sink = AccountId::try_from(
                field_opt_string(&req, "fee_sink")?
                    .as_deref()
                    .unwrap_or("tl_zk_fees"),
            )
            .map_err(|e| format!("invalid fee_sink: {e:?}"))?;
            let require_actual = field_bool(&req, "require_actual_verification", Some(true))?;
            let mut engine =
                OptimisticChannelFinalityEngine::new(net, genesis_hash, anchor, admin, fee_sink)
                    .map_err(|e| e.to_string())?;
            engine.require_actual_verification = require_actual;
            *opt_engine = Some(engine);
            dispatcher.nova_enabled = true;
            dispatcher.qproof_channel_enabled = true;
            Ok(format!(
                "{{\"ok\":true,\"requireActualVerification\":{require_actual},\"pinnedVerifierVersion\":{QPROOF_CHANNEL_VERIFIER_VERSION}}}"
            ))
        }
        "opt_set_verifier_enabled" => {
            let enabled = field_bool(&req, "enabled", None)?;
            dispatcher.qproof_channel_enabled = enabled;
            Ok(format!(
                "{{\"ok\":true,\"qproofChannelEnabled\":{enabled}}}"
            ))
        }
        "opt_configure_whir_verifier" => {
            let binary_path = std::path::PathBuf::from(field_string(&req, "binary_path")?);
            let vk_path = std::path::PathBuf::from(field_string(&req, "vk_path")?);
            let expected_vk_sha256 = decode_hex32(
                &field_string(&req, "expected_vk_sha256")?,
                "expected_vk_sha256",
            )?;
            let adapter =
                ZkWhirChannelSubprocessAdapter::new(binary_path, vk_path, expected_vk_sha256);
            dispatcher.configure_whir_channel(adapter);
            Ok(format!(
                "{{\"ok\":true,\"whirChannelEnabled\":true,\"expectedVkSha256\":{},\"pinnedVerifierVersion\":{WHIR_CHANNEL_VERIFIER_VERSION}}}",
                json_escape(&hex_lower(&expected_vk_sha256))
            ))
        }
        "opt_set_whir_verifier_enabled" => {
            let enabled = field_bool(&req, "enabled", None)?;
            dispatcher.whir_channel_enabled = enabled;
            Ok(format!("{{\"ok\":true,\"whirChannelEnabled\":{enabled}}}"))
        }
        "opt_configure_whir_batch_slot" => {
            let capacity = u32::try_from(field_u64(&req, "capacity")?)
                .map_err(|_| "invalid capacity".to_owned())?;
            let binary_path = std::path::PathBuf::from(field_string(&req, "binary_path")?);
            let vk_path = std::path::PathBuf::from(field_string(&req, "vk_path")?);
            let expected_vk_sha256 = decode_hex32(
                &field_string(&req, "expected_vk_sha256")?,
                "expected_vk_sha256",
            )?;
            dispatcher.configure_whir_channel_batch_slot(
                capacity,
                binary_path,
                vk_path,
                expected_vk_sha256,
            );
            Ok(format!(
                "{{\"ok\":true,\"whirChannelBatchEnabled\":true,\"capacity\":{capacity},\"expectedVkSha256\":{},\"pinnedVerifierVersion\":{WHIR_CHANNEL_BATCH_VERIFIER_VERSION}}}",
                json_escape(&hex_lower(&expected_vk_sha256))
            ))
        }
        "opt_set_whir_batch_verifier_enabled" => {
            let enabled = field_bool(&req, "enabled", None)?;
            dispatcher.whir_channel_batch_enabled = enabled;
            Ok(format!(
                "{{\"ok\":true,\"whirChannelBatchEnabled\":{enabled}}}"
            ))
        }
        "opt_register_whir_batch_program" => {
            let engine = opt_engine.as_mut().ok_or("opt_init required")?;
            let height = field_u64(&req, "height")?;
            let capacity = u32::try_from(field_u64(&req, "capacity")?)
                .map_err(|_| "invalid capacity".to_owned())?;
            let arm_str = field_string(&req, "arm")?;
            let arm = QproofChannelArm::parse(&arm_str)
                .ok_or_else(|| format!("unsupported arm: {arm_str}"))?;
            let chain_genesis_hash = decode_hex32(
                &field_string(&req, "chain_genesis_hash_hex")?,
                "chain_genesis_hash",
            )?;
            let whir_vk_sha256 =
                decode_hex32(&field_string(&req, "whir_vk_sha256_hex")?, "whir_vk_sha256")?;
            let lms_pubkey_a =
                decode_hex56(&field_string(&req, "lms_pubkey_a_hex")?, "lms_pubkey_a")?;
            let lms_pubkey_b =
                decode_hex56(&field_string(&req, "lms_pubkey_b_hex")?, "lms_pubkey_b")?;
            let shadow_authority_id = decode_hex32(
                &field_string(&req, "shadow_authority_id_hex")?,
                "shadow_authority_id",
            )?;
            let policy_id = decode_hex32(&field_string(&req, "policy_id_hex")?, "policy_id")?;
            let verifier_version = u32::try_from(field_u64(&req, "verifier_version")?)
                .map_err(|_| "invalid verifier_version".to_owned())?;
            let max_verify_ms = u32::try_from(
                field_opt_string(&req, "max_verify_ms")?
                    .map(|s| s.parse::<u64>().unwrap_or(1000))
                    .unwrap_or(1000),
            )
            .map_err(|_| "invalid max_verify_ms".to_owned())?;
            let vk = WhirChannelBatchVerifyingKeyV1 {
                capacity,
                arm,
                chain_genesis_hash,
                whir_vk_sha256,
                lms_pubkey_a,
                lms_pubkey_b,
                shadow_authority_id,
                policy_id,
            };
            let pid = engine
                .register_whir_batch_program(height, &vk, verifier_version, max_verify_ms)
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "{{\"ok\":true,\"system\":\"whir_channel_batch\",\"capacity\":{capacity},\"programId\":{},\"verifierVersion\":{verifier_version},\"vkBytes\":{}}}",
                json_escape(&hex_lower(&pid)),
                vk.encode().len()
            ))
        }
        "opt_submit_provisional_batch_step" => {
            let engine = opt_engine.as_mut().ok_or("opt_init required")?;
            let height = field_u64(&req, "block_height")?;
            let block_hash = decode_hex32(&field_string(&req, "block_hash")?, "block_hash")?;
            let raw_tx = decode_hex(&field_string(&req, "raw_tx_hex")?)?;
            let parent = ParentOutput {
                amount_satoshis: field_u64(&req, "parent_satoshis")?,
                script_pubkey: decode_hex(&field_string(&req, "parent_script_hex")?)?,
            };
            let parent_funding = match field_opt_string(&req, "raw_parent_tx_hex")? {
                Some(h) if !h.is_empty() => Some(decode_hex(&h)?),
                _ => None,
            };
            let program_id = decode_hex32(&field_string(&req, "program_id_hex")?, "program_id")?;
            let expected_verifier_version = u32::try_from(field_u64(&req, "verifier_version")?)
                .map_err(|_| "invalid verifier_version".to_owned())?;
            let expiry_height = field_u64(&req, "expiry_height")?;
            let property_id = u32::try_from(field_u64(&req, "property_id")?)
                .map_err(|_| "invalid property_id".to_owned())?;
            let tap_next = match field_opt_string(&req, "tap_manifest_next_commitment_hex")? {
                Some(h) if !h.is_empty() => Some(decode_hex32(&h, "tap_next")?),
                _ => None,
            };
            let ack = engine
                .submit_provisional_batch_step(ProvisionalRolloverRequest {
                    block_height: height,
                    block_hash,
                    raw_tx: &raw_tx,
                    parent_vin0: &parent,
                    raw_parent_tx_for_p2wsh: parent_funding.as_deref(),
                    program_id,
                    expected_verifier_version,
                    expiry_height,
                    property_id,
                    tap_manifest_next_commitment: tap_next,
                })
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "{{\"ok\":true,\"transitionTxid\":{},\"status\":{},\"systemCode\":{},\"fromChannel\":{},\"toChannel\":{},\"rolloverSeq\":{},\"programId\":{},\"verifierVersion\":{},\"expiryHeight\":{},\"transitionDigest\":{},\"priorStateCommitment\":{},\"resultingStateCommitment\":{},\"observedHook\":{},\"finalizedStateRootBefore\":{},\"provisionalStateRoot\":{},\"stageUs\":{},\"pendingCount\":{}}}",
                json_escape(&hex_lower(&ack.transition_txid)),
                json_escape(ack.status.as_tag()),
                ack.system.code(),
                json_escape(&ack.from_channel),
                json_escape(&ack.to_channel),
                ack.rollover_seq,
                json_escape(&hex_lower(&ack.program_id)),
                ack.verifier_version,
                ack.expiry_height,
                json_escape(&hex_lower(&ack.transition_digest)),
                json_escape(&hex_lower(&ack.prior_state_commitment)),
                json_escape(&hex_lower(&ack.resulting_state_commitment)),
                json_escape(&ack.observed_hook),
                json_escape(&hex_lower(&ack.finalized_state_root_before)),
                json_escape(&hex_lower(&ack.provisional_state_root)),
                ack.stage_us,
                engine.pending_count()
            ))
        }
        "opt_finalize_batch_with_proof" => {
            let engine = opt_engine.as_mut().ok_or("opt_init required")?;
            let batch_program_id = decode_hex32(
                &field_string(&req, "batch_program_id_hex")?,
                "batch_program_id",
            )?;
            let txids_val = req
                .field("transition_txids")
                .map_err(|e| format!("bad transition_txids: {e:?}"))?
                .ok_or_else(|| "missing transition_txids".to_owned())?;
            let mut transition_txids = Vec::new();
            for item in txids_val
                .as_array()
                .map_err(|e| format!("transition_txids array: {e:?}"))?
            {
                let s = item
                    .as_string()
                    .map_err(|e| format!("transition_txid string: {e:?}"))?;
                transition_txids.push(decode_hex32(&s, "transition_txid")?);
            }
            let hooks_val = req
                .field("hook_digests_hex")
                .map_err(|e| format!("bad hook_digests_hex: {e:?}"))?
                .ok_or_else(|| "missing hook_digests_hex".to_owned())?;
            let mut expected_hook_digests = Vec::new();
            for item in hooks_val
                .as_array()
                .map_err(|e| format!("hook_digests_hex array: {e:?}"))?
            {
                let s = item
                    .as_string()
                    .map_err(|e| format!("hook_digest string: {e:?}"))?;
                expected_hook_digests.push(decode_hex32(&s, "hook_digest")?);
            }
            let proof_txid = decode_hex32(&field_string(&req, "proof_txid")?, "proof_txid")?;
            let actor = AccountId::try_from(field_string(&req, "actor")?.as_str())
                .map_err(|e| format!("invalid actor: {e:?}"))?;
            let current_height = field_u64(&req, "current_height")?;
            let block_hash = decode_hex32(&field_string(&req, "block_hash")?, "block_hash")?;
            let submitted_verifier_version = u32::try_from(field_u64(&req, "verifier_version")?)
                .map_err(|_| "invalid verifier_version".to_owned())?;
            let proof_envelope = decode_hex(&field_string(&req, "proof_envelope_hex")?)?;
            let verifier_mode = field_opt_string(&req, "verifier_mode")?
                .unwrap_or_else(|| "registry_dispatcher".to_owned());

            let fin_req = FinalizeBatchProofRequest {
                batch_program_id,
                transition_txids: &transition_txids,
                proof_txid,
                actor: &actor,
                current_height,
                block_hash,
                submitted_verifier_version,
                expected_hook_digests: &expected_hook_digests,
                proof_envelope: &proof_envelope,
            };
            let mock = MockZkVerifier::new();
            let recorded = RecordedZkVerifier::from_reason(ZK_REASON_VERIFIED);
            let res = match verifier_mode.as_str() {
                "registry_dispatcher" => engine.finalize_batch_with_proof(fin_req, dispatcher),
                "mock" => engine.finalize_batch_with_proof(fin_req, &mock),
                "recorded" => engine.finalize_batch_with_proof(fin_req, &recorded),
                other => return Err(format!("unknown verifier_mode: {other}")),
            }
            .map_err(|e| e.to_string())?;
            let (native_auth_us, whir_verify_us, whir_ipc_us) =
                dispatcher.last_whir_batch_timings_us();
            let slots_a: Vec<String> = res.lms_slots_a.iter().map(|s| s.to_string()).collect();
            let slots_b: Vec<String> = res.lms_slots_b.iter().map(|s| s.to_string()).collect();
            Ok(format!(
                "{{\"ok\":true,\"status\":{},\"systemCode\":5,\"programId\":{},\"capacity\":{},\"activeCount\":{},\"verifierVersion\":{},\"assuranceKind\":{},\"batchPriorStateCommitment\":{},\"batchResultingStateCommitment\":{},\"batchTransitionsCommitment\":{},\"batchAuthCommitment\":{},\"lmsSlotsA\":[{}],\"lmsSlotsB\":[{}],\"stateRootBefore\":{},\"stateRootAfter\":{},\"finalizedHeight\":{},\"dispatchUs\":{},\"verifyUs\":{},\"commitUs\":{},\"nativeAuthUs\":{},\"whirVerifyUs\":{},\"whirIpcUs\":{}}}",
                json_escape(res.status.as_tag()),
                json_escape(&hex_lower(&res.program_id)),
                res.capacity,
                res.active_count,
                res.verifier_version,
                json_escape(res.assurance_kind.as_str()),
                json_escape(&hex_lower(&res.batch_prior_state_commitment)),
                json_escape(&hex_lower(&res.batch_resulting_state_commitment)),
                json_escape(&hex_lower(&res.batch_transitions_commitment)),
                json_escape(&hex_lower(&res.batch_auth_commitment)),
                slots_a.join(","),
                slots_b.join(","),
                json_escape(&hex_lower(&res.state_root_before)),
                json_escape(&hex_lower(&res.state_root_after)),
                res.finalized_height,
                res.dispatch_us,
                res.verify_us,
                res.commit_us,
                native_auth_us,
                whir_verify_us,
                whir_ipc_us
            ))
        }
        "opt_register_whir_program" => {
            let engine = opt_engine.as_mut().ok_or("opt_init required")?;
            let height = field_u64(&req, "height")?;
            let arm_str = field_string(&req, "arm")?;
            let arm = QproofChannelArm::parse(&arm_str)
                .ok_or_else(|| format!("unsupported arm: {arm_str}"))?;
            let chain_genesis_hash = decode_hex32(
                &field_string(&req, "chain_genesis_hash_hex")?,
                "chain_genesis_hash",
            )?;
            let whir_vk_sha256 =
                decode_hex32(&field_string(&req, "whir_vk_sha256_hex")?, "whir_vk_sha256")?;
            let lms_pubkey_a =
                decode_hex56(&field_string(&req, "lms_pubkey_a_hex")?, "lms_pubkey_a")?;
            let lms_pubkey_b =
                decode_hex56(&field_string(&req, "lms_pubkey_b_hex")?, "lms_pubkey_b")?;
            let shadow_authority_id = decode_hex32(
                &field_string(&req, "shadow_authority_id_hex")?,
                "shadow_authority_id",
            )?;
            let policy_id = decode_hex32(&field_string(&req, "policy_id_hex")?, "policy_id")?;
            let verifier_version = u32::try_from(field_u64(&req, "verifier_version")?)
                .map_err(|_| "invalid verifier_version".to_owned())?;
            let max_verify_ms = u32::try_from(
                field_opt_string(&req, "max_verify_ms")?
                    .map(|s| s.parse::<u64>().unwrap_or(500))
                    .unwrap_or(500),
            )
            .map_err(|_| "invalid max_verify_ms".to_owned())?;
            let vk = WhirChannelVerifyingKeyV1 {
                arm,
                chain_genesis_hash,
                whir_vk_sha256,
                lms_pubkey_a,
                lms_pubkey_b,
                shadow_authority_id,
                policy_id,
            };
            let pid = engine
                .register_whir_program(height, &vk, verifier_version, max_verify_ms)
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "{{\"ok\":true,\"system\":\"whir_channel\",\"programId\":{},\"verifierVersion\":{verifier_version},\"vkBytes\":{}}}",
                json_escape(&hex_lower(&pid)),
                vk.encode().len()
            ))
        }
        "opt_register_program" => {
            let engine = opt_engine.as_mut().ok_or("opt_init required")?;
            let height = field_u64(&req, "height")?;
            let arm_str = field_string(&req, "arm")?;
            let arm = QproofChannelArm::parse(&arm_str)
                .ok_or_else(|| format!("unsupported arm: {arm_str}"))?;
            let lms_pubkey_a =
                decode_hex56(&field_string(&req, "lms_pubkey_a_hex")?, "lms_pubkey_a")?;
            let lms_pubkey_b =
                decode_hex56(&field_string(&req, "lms_pubkey_b_hex")?, "lms_pubkey_b")?;
            let shadow_authority_id = decode_hex32(
                &field_string(&req, "shadow_authority_id_hex")?,
                "shadow_authority_id",
            )?;
            let policy_id = decode_hex32(&field_string(&req, "policy_id_hex")?, "policy_id")?;
            let verifier_version = u32::try_from(field_u64(&req, "verifier_version")?)
                .map_err(|_| "invalid verifier_version".to_owned())?;
            let max_verify_ms = u32::try_from(
                field_opt_string(&req, "max_verify_ms")?
                    .map(|s| s.parse::<u64>().unwrap_or(50))
                    .unwrap_or(50),
            )
            .map_err(|_| "invalid max_verify_ms".to_owned())?;
            let vk = QproofChannelVerifyingKeyV1 {
                arm,
                lms_pubkey_a,
                lms_pubkey_b,
                shadow_authority_id,
                policy_id,
            };
            let pid = engine
                .register_qproof_program(height, &vk, verifier_version, max_verify_ms)
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "{{\"ok\":true,\"programId\":{},\"verifierVersion\":{verifier_version},\"vkBytes\":{}}}",
                json_escape(&hex_lower(&pid)),
                vk.encode().len()
            ))
        }
        "opt_credit" => {
            let engine = opt_engine.as_mut().ok_or("opt_init required")?;
            let account = AccountId::try_from(field_string(&req, "account")?.as_str())
                .map_err(|e| format!("invalid account: {e:?}"))?;
            let prop = PropertyId::try_from(field_u64(&req, "property_id")? as u32)
                .map_err(|e| format!("invalid prop: {e:?}"))?;
            let atoms = field_u128(&req, "atoms")?;
            engine
                .credit_available(account.clone(), prop, atoms)
                .map_err(|e| e.to_string())?;
            let bal = engine.finalized_book().available_atoms(&account, prop);
            Ok(format!("{{\"ok\":true,\"availableAtoms\":\"{bal}\"}}"))
        }
        "opt_apply_commit" => {
            let engine = opt_engine.as_mut().ok_or("opt_init required")?;
            let height = field_u64(&req, "block_height")?;
            let raw_tx = decode_hex(&field_string(&req, "raw_tx_hex")?)?;
            let parent = ParentOutput {
                amount_satoshis: field_u64(&req, "parent_satoshis")?,
                script_pubkey: decode_hex(&field_string(&req, "parent_script_hex")?)?,
            };
            let applied = engine
                .apply_commit_tx(height, &raw_tx, &parent)
                .map_err(|e| e.to_string())?;
            match applied {
                AppliedPqsbTx::Commit {
                    txid_display,
                    sender,
                    channel,
                    side,
                    withdraw_authority,
                    property_id,
                    amount_atoms,
                } => Ok(format!(
                    "{{\"ok\":true,\"txid\":{},\"sender\":{},\"channel\":{},\"side\":{},\"withdrawAuthority\":{},\"propertyId\":{},\"amountAtoms\":\"{}\"}}",
                    json_escape(&hex_lower(&txid_display)),
                    json_escape(sender.as_str()),
                    json_escape(channel.as_str()),
                    json_escape(if side == ChannelSide::A { "A" } else { "B" }),
                    json_escape(withdraw_authority.as_str()),
                    property_id.get(),
                    amount_atoms
                )),
                _ => Err("expected Commit outcome".into()),
            }
        }
        "opt_submit_provisional" => {
            let engine = opt_engine.as_mut().ok_or("opt_init required")?;
            let height = field_u64(&req, "block_height")?;
            let block_hash = decode_hex32(&field_string(&req, "block_hash")?, "block_hash")?;
            let raw_tx = decode_hex(&field_string(&req, "raw_tx_hex")?)?;
            let parent = ParentOutput {
                amount_satoshis: field_u64(&req, "parent_satoshis")?,
                script_pubkey: decode_hex(&field_string(&req, "parent_script_hex")?)?,
            };
            let parent_funding = match field_opt_string(&req, "raw_parent_tx_hex")? {
                Some(h) if !h.is_empty() => Some(decode_hex(&h)?),
                _ => None,
            };
            let program_id = decode_hex32(&field_string(&req, "program_id_hex")?, "program_id")?;
            let expected_verifier_version = u32::try_from(field_u64(&req, "verifier_version")?)
                .map_err(|_| "invalid verifier_version".to_owned())?;
            let expiry_height = field_u64(&req, "expiry_height")?;
            let property_id = u32::try_from(field_u64(&req, "property_id")?)
                .map_err(|_| "invalid property_id".to_owned())?;
            let tap_next = match field_opt_string(&req, "tap_manifest_next_commitment_hex")? {
                Some(h) if !h.is_empty() => Some(decode_hex32(&h, "tap_next")?),
                _ => None,
            };
            let ack = engine
                .submit_provisional_rollover(ProvisionalRolloverRequest {
                    block_height: height,
                    block_hash,
                    raw_tx: &raw_tx,
                    parent_vin0: &parent,
                    raw_parent_tx_for_p2wsh: parent_funding.as_deref(),
                    program_id,
                    expected_verifier_version,
                    expiry_height,
                    property_id,
                    tap_manifest_next_commitment: tap_next,
                })
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "{{\"ok\":true,\"transitionTxid\":{},\"status\":{},\"systemCode\":{},\"fromChannel\":{},\"toChannel\":{},\"rolloverSeq\":{},\"programId\":{},\"verifierVersion\":{},\"expiryHeight\":{},\"transitionDigest\":{},\"priorStateCommitment\":{},\"resultingStateCommitment\":{},\"observedHook\":{},\"finalizedStateRootBefore\":{},\"provisionalStateRoot\":{},\"stageUs\":{}}}",
                json_escape(&hex_lower(&ack.transition_txid)),
                json_escape(ack.status.as_tag()),
                ack.system.code(),
                json_escape(&ack.from_channel),
                json_escape(&ack.to_channel),
                ack.rollover_seq,
                json_escape(&hex_lower(&ack.program_id)),
                ack.verifier_version,
                ack.expiry_height,
                json_escape(&hex_lower(&ack.transition_digest)),
                json_escape(&hex_lower(&ack.prior_state_commitment)),
                json_escape(&hex_lower(&ack.resulting_state_commitment)),
                json_escape(&ack.observed_hook),
                json_escape(&hex_lower(&ack.finalized_state_root_before)),
                json_escape(&hex_lower(&ack.provisional_state_root)),
                ack.stage_us
            ))
        }
        "opt_finalize_with_proof" => {
            let engine = opt_engine.as_mut().ok_or("opt_init required")?;
            let transition_txid =
                decode_hex32(&field_string(&req, "transition_txid")?, "transition_txid")?;
            let proof_txid = decode_hex32(&field_string(&req, "proof_txid")?, "proof_txid")?;
            let actor = AccountId::try_from(field_string(&req, "actor")?.as_str())
                .map_err(|e| format!("invalid actor: {e:?}"))?;
            let current_height = field_u64(&req, "current_height")?;
            let block_hash = decode_hex32(&field_string(&req, "block_hash")?, "block_hash")?;
            let submitted_verifier_version = u32::try_from(field_u64(&req, "verifier_version")?)
                .map_err(|_| "invalid verifier_version".to_owned())?;
            let submitted_transition_digest = decode_hex32(
                &field_string(&req, "transition_digest_hex")?,
                "transition_digest",
            )?;
            let expected_hook_digest =
                decode_hex32(&field_string(&req, "hook_digest_hex")?, "hook_digest")?;
            let proof_envelope = decode_hex(&field_string(&req, "proof_envelope_hex")?)?;
            let verifier_mode = field_opt_string(&req, "verifier_mode")?
                .unwrap_or_else(|| "registry_dispatcher".to_owned());

            let fin_req = FinalizeProofRequest {
                transition_txid,
                proof_txid,
                actor: &actor,
                current_height,
                block_hash,
                submitted_verifier_version,
                submitted_transition_digest,
                expected_hook_digest,
                proof_envelope: &proof_envelope,
            };
            let mock = MockZkVerifier::new();
            let recorded = RecordedZkVerifier::from_reason(ZK_REASON_VERIFIED);
            let res = match verifier_mode.as_str() {
                "registry_dispatcher" => engine.finalize_with_proof(fin_req, dispatcher),
                "mock" => engine.finalize_with_proof(fin_req, &mock),
                "recorded" => engine.finalize_with_proof(fin_req, &recorded),
                other => return Err(format!("unknown verifier_mode: {other}")),
            }
            .map_err(|e| e.to_string())?;
            let (native_auth_us, whir_verify_us, whir_ipc_us) = dispatcher.last_whir_timings_us();
            Ok(format!(
                "{{\"ok\":true,\"transitionTxid\":{},\"proofTxid\":{},\"status\":{},\"systemCode\":{},\"programId\":{},\"verifierVersion\":{},\"assuranceKind\":{},\"transitionDigest\":{},\"priorStateCommitment\":{},\"resultingStateCommitment\":{},\"authTransitionCommitment\":{},\"hookDigest\":{},\"lmsSlotA\":{},\"lmsSlotB\":{},\"stateRootBefore\":{},\"stateRootAfter\":{},\"finalizedHeight\":{},\"dispatchUs\":{},\"verifyUs\":{},\"commitUs\":{},\"nativeAuthUs\":{},\"whirVerifyUs\":{},\"whirIpcUs\":{}}}",
                json_escape(&hex_lower(&res.transition_txid)),
                json_escape(&hex_lower(&res.proof_txid)),
                json_escape(res.status.as_tag()),
                res.system.code(),
                json_escape(&hex_lower(&res.program_id)),
                res.verifier_version,
                json_escape(res.assurance_kind.as_str()),
                json_escape(&hex_lower(&res.transition_digest)),
                json_escape(&hex_lower(&res.prior_state_commitment)),
                json_escape(&hex_lower(&res.resulting_state_commitment)),
                json_escape(&hex_lower(&res.auth_transition_commitment)),
                json_escape(&hex_lower(&res.hook_digest)),
                res.lms_slot_a,
                res.lms_slot_b,
                json_escape(&hex_lower(&res.state_root_before)),
                json_escape(&hex_lower(&res.state_root_after)),
                res.finalized_height,
                res.dispatch_us,
                res.verify_us,
                res.commit_us,
                native_auth_us,
                whir_verify_us,
                whir_ipc_us
            ))
        }
        "opt_expire_pending" => {
            let engine = opt_engine.as_mut().ok_or("opt_init required")?;
            let current_height = field_u64(&req, "current_height")?;
            let expired = engine.expire_pending(current_height);
            let ids: Vec<String> = expired
                .iter()
                .map(|id| json_escape(&hex_lower(id)))
                .collect();
            Ok(format!(
                "{{\"ok\":true,\"expiredTxids\":[{}],\"pendingCount\":{}}}",
                ids.join(","),
                engine.pending_count()
            ))
        }
        "opt_apply_withdraw" => {
            let engine = opt_engine.as_mut().ok_or("opt_init required")?;
            let height = field_u64(&req, "block_height")?;
            let raw_tx = decode_hex(&field_string(&req, "raw_tx_hex")?)?;
            let parent = ParentOutput {
                amount_satoshis: field_u64(&req, "parent_satoshis")?,
                script_pubkey: decode_hex(&field_string(&req, "parent_script_hex")?)?,
            };
            let applied = engine
                .apply_withdrawal_tx(height, &raw_tx, &parent)
                .map_err(|e| e.to_string())?;
            match applied {
                AppliedPqsbTx::WithdrawQueued {
                    txid_display,
                    channel,
                    unlock_height,
                    ..
                } => Ok(format!(
                    "{{\"ok\":true,\"kind\":\"withdraw_queued\",\"txid\":{},\"channel\":{},\"unlockHeight\":{unlock_height}}}",
                    json_escape(&hex_lower(&txid_display)),
                    json_escape(channel.as_str())
                )),
                _ => Err("expected WithdrawQueued".into()),
            }
        }
        "opt_settle_withdrawals" => {
            let engine = opt_engine.as_mut().ok_or("opt_init required")?;
            let height = field_u64(&req, "block_height")?;
            let settled = engine
                .settle_due_withdrawals(height)
                .map_err(|e| e.to_string())?;
            Ok(format!(
                "{{\"ok\":true,\"settledCount\":{}}}",
                settled.len()
            ))
        }
        "opt_snapshot" => {
            let engine = opt_engine.as_ref().ok_or("opt_init required")?;
            let height = field_u64(&req, "block_height")?;
            let block_hash = decode_hex32(&field_string(&req, "block_hash")?, "block_hash")?;
            engine
                .snapshot_summary_json(height, block_hash)
                .map_err(|e| e.to_string())
        }
        "opt_balance" => {
            let engine = opt_engine.as_ref().ok_or("opt_init required")?;
            let account = AccountId::try_from(field_string(&req, "account")?.as_str())
                .map_err(|e| format!("invalid account: {e:?}"))?;
            let prop = PropertyId::try_from(field_u64(&req, "property_id")? as u32)
                .map_err(|e| format!("invalid prop: {e:?}"))?;
            let bal = engine.finalized_book().available_atoms(&account, prop);
            let sink = engine.finalized_book().fee_sink_atoms(prop);
            Ok(format!(
                "{{\"ok\":true,\"availableAtoms\":\"{bal}\",\"feeSinkAtoms\":\"{sink}\"}}"
            ))
        }
        "opt_channel_balances" => {
            let engine = opt_engine.as_ref().ok_or("opt_init required")?;
            let chan = AccountId::try_from(field_string(&req, "channel")?.as_str())
                .map_err(|e| format!("invalid channel: {e:?}"))?;
            let rec = engine
                .finalized_book()
                .channel(&chan)
                .ok_or_else(|| format!("unknown finalized channel {}", chan.as_str()))?;
            let fmt_map = |m: &std::collections::BTreeMap<PropertyId, u128>| -> String {
                let items: Vec<String> = m
                    .iter()
                    .map(|(p, a)| format!("\"{}\":\"{}\"", p.get(), a))
                    .collect();
                format!("{{{}}}", items.join(","))
            };
            Ok(format!(
                "{{\"ok\":true,\"channel\":{},\"retired\":{},\"rolloverSeq\":{},\"A\":{},\"B\":{}}}",
                json_escape(rec.channel.as_str()),
                rec.retired,
                rec.rollover_seq,
                fmt_map(&rec.balances_a),
                fmt_map(&rec.balances_b)
            ))
        }
        "opt_audit_status" => {
            let engine = opt_engine.as_ref().ok_or("opt_init required")?;
            let txid = decode_hex32(&field_string(&req, "transition_txid")?, "transition_txid")?;
            let entry = engine
                .audit_entry(&txid)
                .ok_or_else(|| "unknown transition_txid".to_owned())?;
            Ok(format!(
                "{{\"ok\":true,\"status\":{},\"systemCode\":{},\"rolloverSeq\":{},\"verifierVersion\":{},\"assuranceKind\":{},\"priorStateCommitment\":{},\"resultingStateCommitment\":{},\"stateRootBefore\":{},\"stateRootAfter\":{}}}",
                json_escape(entry.status.as_tag()),
                entry.system.code(),
                entry.rollover_seq,
                entry.verifier_version,
                entry
                    .assurance_kind
                    .map_or_else(|| "null".to_owned(), |a| json_escape(a.as_str())),
                json_escape(&hex_lower(&entry.prior_state_commitment)),
                json_escape(&hex_lower(&entry.resulting_state_commitment)),
                json_escape(&hex_lower(&entry.state_root_before)),
                entry
                    .state_root_after
                    .map_or_else(|| "null".to_owned(), |r| json_escape(&hex_lower(&r)))
            ))
        }
        other => Err(format!("unknown cmd: {other}")),
    }
}

fn main() {
    let mut book = PqsbChannelBook::new();
    let mut qproof = QproofChannelAuthVerifier::new();
    let mut opt_engine: Option<OptimisticChannelFinalityEngine> = None;
    let mut dispatcher = ZkVerifierRegistryDispatcher::new();
    let mut receipt = None;
    let mut general = None;
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line_res in stdin.lock().lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(e) => {
                let _ = writeln!(
                    stdout,
                    "{{\"ok\":false,\"error\":{}}}",
                    json_escape(&e.to_string())
                );
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let reply = match handle_cmd(
            &mut book,
            &mut qproof,
            &mut opt_engine,
            &mut dispatcher,
            &mut receipt,
            &mut general,
            trimmed,
        ) {
            Ok(ok) => ok,
            Err(err) => format!("{{\"ok\":false,\"error\":{}}}", json_escape(&err)),
        };
        let _ = writeln!(stdout, "{reply}");
        let _ = stdout.flush();
    }
}
