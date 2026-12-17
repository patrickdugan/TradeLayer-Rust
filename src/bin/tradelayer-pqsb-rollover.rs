//! Zero-dependency line-delimited JSON stdin/stdout harness for the canonical
//! TradeLayer-Rust PQSB-Legacy custody & bilateral Channel Rollover engine.
//!
//! Used by the live Bitcoin Core regtest verification suite to feed real mined
//! raw Bitcoin transactions and prevouts directly into `PqsbChannelBook`.

#![forbid(unsafe_code)]

use std::io::{self, BufRead, Write};

use tradelayer_core::admission::{AdmissionNetwork, ParentOutput};
use tradelayer_core::client::RpcValue;
use tradelayer_core::ledger::{AccountId, ChannelSide, PropertyId};
use tradelayer_core::pqsb_channel_rollover::{
    AppliedPqsbTx, OffChainChannelTrade, PqsbChannelBook,
};
use tradelayer_core::pqsb_vault::{hex_lower, inspect_bare_pqsb_legacy_script, PqsbVaultId};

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

fn parse_network(s: &str) -> AdmissionNetwork {
    match s {
        "main" | "mainnet" => AdmissionNetwork::Mainnet,
        "test" | "testnet" | "signet" => AdmissionNetwork::Testnet,
        _ => AdmissionNetwork::Regtest,
    }
}

fn handle_cmd(book: &mut PqsbChannelBook, line: &str) -> Result<String, String> {
    let req = RpcValue::parse(line).map_err(|e| format!("invalid json: {e:?}"))?;
    let cmd = field_string(&req, "cmd")?;
    match cmd.as_str() {
        "inspect_script" => {
            let script = decode_hex(&field_string(&req, "script_hex")?)?;
            let info = inspect_bare_pqsb_legacy_script(&script).map_err(|e| e.to_string())?;
            let vid = PqsbVaultId::from_bare_script(&script).map_err(|e| e.to_string())?;
            Ok(format!(
                "{{\"ok\":true,\"vaultId\":{},\"scriptLen\":{},\"opCount\":{},\"expectedItems\":{},\"cosigPubkey\":{}}}",
                json_escape(vid.as_str()),
                info.script_len,
                info.op_count,
                info.expected_scriptsig_items,
                json_escape(&hex_lower(&info.cosig_pubkey))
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
        other => Err(format!("unknown cmd: {other}")),
    }
}

fn main() {
    let mut book = PqsbChannelBook::new();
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
        let reply = match handle_cmd(&mut book, trimmed) {
            Ok(ok) => ok,
            Err(err) => format!("{{\"ok\":false,\"error\":{}}}", json_escape(&err)),
        };
        let _ = writeln!(stdout, "{reply}");
        let _ = stdout.flush();
    }
}
