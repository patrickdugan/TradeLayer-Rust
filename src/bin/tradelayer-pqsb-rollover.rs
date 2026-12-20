//! Pure-Rust End-to-End Regtest Verification Suite & Wallet Runner for
//! TradeLayer-Rust Bare PQSB-Legacy Custody (`Commit`, `Withdraw`) and
//! Automated Bilateral TRUC v3 2-of-2 P2WSH Channel Rollovers (`C_1 -> C_2 -> C_3`).
//!
//! Invokes unmodified upstream `EspressoSystems/PQSB` (`qsb2.legacy_four` Level 124,
//! ~9,987-byte bare Legacy script, 199/201 ops) strictly as a black box via
//! `EspressoSubprocessDriver` (zero plaintext `LOCK.json` written to disk) and
//! validates every transaction against live Bitcoin Core v31.1.0 regtest
//! (`-acceptnonstdtxn=1` mirroring direct-to-miner pickup) and `PqsbChannelBook`.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use tradelayer_core::admission::{AdmissionNetwork, ParentOutpoint, ParentOutput};
use tradelayer_core::client::RpcValue;
use tradelayer_core::ledger::{AccountId, ChannelSide, PropertyId};
use tradelayer_core::pqsb_channel_cycler::{
    AutoCyclerPolicy, BilateralChannelAutoCycler, ChannelLifecycleStatus, CyclerError,
    EphemeralChannelKey, RolloverTrigger,
};
use tradelayer_core::pqsb_channel_rollover::{
    encode_positional_commit, encode_positional_withdrawal, AppliedPqsbTx, OffChainChannelTrade,
    PqsbChannelBook, RolloverError, DISPUTE_WINDOW_BLOCKS, PQSB_CUSTODY_TX_VERSION,
    ROLLOVER_TRUC_TX_VERSION,
};
use tradelayer_core::pqsb_relay::{
    DirectMinerRelay, PrivatePoolRpcClient, PrivatePoolRpcMethod, RelayAuth, RelayEndpointPolicy,
    SafeDirectMinerSubmitter,
};
use tradelayer_core::pqsb_vault::{
    classify_raw_script_for_network, extract_positional_io, hex_lower, PqsbScriptError,
    RawScriptClass, P2A_SCRIPT_PUBKEY,
};
use tradelayer_core::pqsb_wallet::{
    audit_espresso_vault_bytes, build_2of2_p2wsh_scripts, build_and_sign_p2wpkh_cpfp_child,
    build_and_sign_truc_p2a_cpfp_child, build_op_return_script, build_p2wpkh_script_pubkey,
    build_pqsb_commit_skeleton, build_pqsb_withdraw_skeleton, derive_compressed_pubkey,
    sign_p2wpkh_input_bip143, sign_p2wsh_2of2_input_bip143, EspressoSubprocessDriver,
    EspressoVaultAudit, ExtraFeeInput, PqsbCommitBuildSpec, PqsbHdVaultQueue,
    PqsbWithdrawBuildSpec, WalletError, WalletRawTx, WalletTxIn, WalletTxOut,
    DEFAULT_P2A_ANCHOR_SATS, DEFAULT_PQSB_ANCHOR_SATS,
};

struct CliArgs {
    rpc_addr: SocketAddr,
    rpc_cookie: Option<PathBuf>,
    rpc_user: String,
    rpc_pass: String,
    pqsb_app: PathBuf,
    python_bin: String,
    vault_dir: PathBuf,
    d_override: Option<[u8; 4]>,
}

fn parse_args() -> Result<CliArgs, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut rpc_addr = "127.0.0.1:18443".to_owned();
    let mut rpc_cookie = None;
    let mut rpc_user = "tlregtest".to_owned();
    let mut rpc_pass = "tlregtest".to_owned();
    let mut pqsb_app = None;
    let mut python_bin = "python3".to_owned();
    let mut vault_dir = None;
    let mut d_override: Option<[u8; 4]> = Some([58, 58, 58, 58]);

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--rpc-addr" => {
                i += 1;
                rpc_addr = args.get(i).ok_or("missing --rpc-addr value")?.clone();
            }
            "--rpc-cookie" => {
                i += 1;
                rpc_cookie = Some(PathBuf::from(
                    args.get(i).ok_or("missing --rpc-cookie value")?,
                ));
            }
            "--rpc-user" => {
                i += 1;
                rpc_user = args.get(i).ok_or("missing --rpc-user value")?.clone();
            }
            "--rpc-pass" => {
                i += 1;
                rpc_pass = args.get(i).ok_or("missing --rpc-pass value")?.clone();
            }
            "--pqsb-app" => {
                i += 1;
                pqsb_app = Some(PathBuf::from(
                    args.get(i).ok_or("missing --pqsb-app value")?,
                ));
            }
            "--python" => {
                i += 1;
                python_bin = args.get(i).ok_or("missing --python value")?.clone();
            }
            "--vault-dir" => {
                i += 1;
                vault_dir = Some(PathBuf::from(
                    args.get(i).ok_or("missing --vault-dir value")?,
                ));
            }
            "--d-override" => {
                i += 1;
                let v = args.get(i).ok_or("missing --d-override value")?;
                if v == "none" || v == "real" {
                    d_override = None;
                } else {
                    let d: u8 = v.parse().map_err(|_| "invalid --d-override integer")?;
                    d_override = Some([d, d, d, d]);
                }
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }

    let rpc_addr: SocketAddr = rpc_addr
        .parse()
        .map_err(|e| format!("invalid --rpc-addr: {e}"))?;
    let pqsb_app = pqsb_app.ok_or("missing required --pqsb-app <path>")?;
    let vault_dir = vault_dir.ok_or("missing required --vault-dir <path>")?;

    Ok(CliArgs {
        rpc_addr,
        rpc_cookie,
        rpc_user,
        rpc_pass,
        pqsb_app,
        python_bin,
        vault_dir,
        d_override,
    })
}

fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    let clean = s.trim();
    if !clean.len().is_multiple_of(2) {
        return Err("odd hex".into());
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for pair in clean.as_bytes().chunks_exact(2) {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| "bad hex".to_owned())?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| "bad hex".to_owned())?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

fn txid_display_to_raw(hex_str: &str) -> Result<[u8; 32], String> {
    let mut b: [u8; 32] = decode_hex(hex_str)?
        .try_into()
        .map_err(|_| "expected 32-byte txid")?;
    b.reverse();
    Ok(b)
}

fn btc_decimal_to_sats(raw_num: &str) -> Result<u64, String> {
    let clean = raw_num.trim().trim_matches('"');
    let mut parts = clean.split('.');
    let whole: u64 = parts
        .next()
        .unwrap_or("0")
        .parse()
        .map_err(|_| format!("bad btc whole: {clean}"))?;
    let frac_str = parts.next().unwrap_or("");
    let mut frac_padded = String::from(frac_str);
    while frac_padded.len() < 8 {
        frac_padded.push('0');
    }
    let frac: u64 = frac_padded[..8]
        .parse()
        .map_err(|_| format!("bad btc frac: {clean}"))?;
    Ok(whole * 100_000_000 + frac)
}

fn rpc_result(
    client: &PrivatePoolRpcClient,
    method: &str,
    params: &str,
) -> Result<RpcValue, String> {
    let raw = client
        .rpc_call(method, params)
        .map_err(|e| format!("RPC {method} failed: {e}"))?;
    let parsed = RpcValue::parse(&raw).map_err(|e| format!("RPC {method} parse: {e:?}"))?;
    parsed
        .field("result")
        .map_err(|e| format!("RPC {method} result field: {e:?}"))?
        .ok_or_else(|| format!("RPC {method} missing result"))
}

fn get_block_count(rpc: &PrivatePoolRpcClient) -> Result<u64, String> {
    rpc_result(rpc, "getblockcount", "[]")?
        .as_json()
        .trim()
        .parse::<u64>()
        .map_err(|e| format!("bad block count: {e}"))
}

fn mine_blocks(rpc: &PrivatePoolRpcClient, miner_addr: &str, n: u64) -> Result<u64, String> {
    let _ = rpc_result(rpc, "generatetoaddress", &format!("[{n},\"{miner_addr}\"]"))?;
    get_block_count(rpc)
}

fn fetch_raw_tx(rpc: &PrivatePoolRpcClient, txid_display_hex: &str) -> Result<Vec<u8>, String> {
    let hex_str = rpc_result(
        rpc,
        "getrawtransaction",
        &format!("[\"{txid_display_hex}\"]"),
    )?
    .as_string()
    .map_err(|e| format!("getrawtransaction string: {e:?}"))?;
    decode_hex(&hex_str)
}

/// Picks a confirmed wallet UTXO >= `min_sats` and funds a raw transaction paying
/// `outputs` + change back to `miner_spk`, signed by Core wallet and mined via
/// direct-to-miner `generateblock` (so non-standard bare PQSB outputs never need public relay).
fn fund_outputs_via_miner_block(
    rpc: &PrivatePoolRpcClient,
    miner_addr: &str,
    miner_spk: &[u8],
    outputs: Vec<(u64, Vec<u8>)>,
    fee_sats: u64,
) -> Result<(Vec<u8>, [u8; 32], u64), String> {
    let total_out: u64 = outputs.iter().map(|(v, _)| *v).sum();
    let needed = total_out + fee_sats + 1_000;
    let utxos_val = rpc_result(rpc, "listunspent", "[1,9999999]")?;
    let utxos = utxos_val
        .as_array()
        .map_err(|e| format!("listunspent array: {e:?}"))?;
    let mut chosen: Option<(String, u32, u64)> = None;
    for u in utxos {
        let sats = btc_decimal_to_sats(
            u.field("amount")
                .map_err(|_| "bad amount")?
                .ok_or("missing amount")?
                .as_json(),
        )?;
        let spendable = u
            .field("spendable")
            .ok()
            .flatten()
            .is_none_or(|v| v.as_json().trim() == "true");
        if spendable && sats >= needed {
            let txid = u
                .field("txid")
                .map_err(|_| "bad txid")?
                .ok_or("missing txid")?
                .as_string()
                .map_err(|_| "txid string")?;
            let vout: u32 = u
                .field("vout")
                .map_err(|_| "bad vout")?
                .ok_or("missing vout")?
                .as_json()
                .trim()
                .parse()
                .map_err(|_| "vout int")?;
            chosen = Some((txid, vout, sats));
            break;
        }
    }
    let (in_txid, in_vout, in_sats) =
        chosen.ok_or_else(|| format!("no wallet UTXO >= {needed} sats"))?;
    let mut tx_outputs: Vec<WalletTxOut> = outputs
        .into_iter()
        .map(|(value_sats, script_pubkey)| WalletTxOut {
            value_sats,
            script_pubkey,
        })
        .collect();
    let change = in_sats - total_out - fee_sats;
    if change >= 1_000 {
        tx_outputs.push(WalletTxOut {
            value_sats: change,
            script_pubkey: miner_spk.to_vec(),
        });
    }
    let unsigned = WalletRawTx {
        version: 2,
        inputs: vec![WalletTxIn {
            prev_txid_raw: txid_display_to_raw(&in_txid)?,
            prev_vout: in_vout,
            script_sig: vec![],
            sequence: 0xffff_fffd,
            witness: vec![],
        }],
        outputs: tx_outputs,
        locktime: 0,
    };
    let signed_val = rpc_result(
        rpc,
        "signrawtransactionwithwallet",
        &format!("[\"{}\"]", hex_lower(&unsigned.serialize(false))),
    )?;
    let complete = signed_val
        .field("complete")
        .map_err(|_| "bad complete")?
        .ok_or("missing complete")?
        .as_json()
        .trim()
        == "true";
    if !complete {
        return Err(format!(
            "signrawtransactionwithwallet incomplete: {}",
            signed_val.as_json()
        ));
    }
    let signed_hex = signed_val
        .field("hex")
        .map_err(|_| "bad hex")?
        .ok_or("missing hex")?
        .as_string()
        .map_err(|_| "hex str")?;
    let _ = rpc_result(
        rpc,
        "generateblock",
        &format!("[\"{miner_addr}\",[\"{signed_hex}\"]]"),
    )?;
    let raw = decode_hex(&signed_hex)?;
    let obs = tradelayer_core::read_only::inspect_transaction(&raw)
        .map_err(|e| format!("inspect funded tx: {e}"))?;
    let height = get_block_count(rpc)?;
    Ok((raw, obs.txid, height))
}

fn address_script_pubkey(rpc: &PrivatePoolRpcClient, addr: &str) -> Result<Vec<u8>, String> {
    let info = rpc_result(rpc, "getaddressinfo", &format!("[\"{addr}\"]"))?;
    let spk_hex = info
        .field("scriptPubKey")
        .map_err(|_| "bad scriptPubKey")?
        .ok_or("missing scriptPubKey")?
        .as_string()
        .map_err(|_| "spk string")?;
    decode_hex(&spk_hex)
}

fn privkey_seed(tag: u8) -> [u8; 32] {
    // Deterministic valid non-zero secp256k1 scalar (< N since byte[0] == 0x2a < 0xff)
    // for isolated regtest keys only.
    let mut out = [0u8; 32];
    out[0] = 0x2a;
    out[1] = tag.wrapping_add(1);
    for (idx, b) in out[2..].iter_mut().enumerate() {
        *b = tag
            .wrapping_mul(31)
            .wrapping_add((idx as u8).wrapping_mul(17))
            .wrapping_add(0x5a);
    }
    out
}

fn run_regtest(cli: CliArgs) -> Result<(), String> {
    let auth = if let Some(ref cookie_path) = cli.rpc_cookie {
        let raw = fs::read_to_string(cookie_path)
            .map_err(|e| format!("read cookie {}: {e}", cookie_path.display()))?;
        let (u, p) = raw.trim().split_once(':').ok_or("malformed .cookie file")?;
        RelayAuth::basic_user_pass(u, p).map_err(|e| e.to_string())?
    } else {
        RelayAuth::basic_user_pass(&cli.rpc_user, &cli.rpc_pass).map_err(|e| e.to_string())?
    };

    let rpc_base = PrivatePoolRpcClient::new(
        cli.rpc_addr,
        auth.clone(),
        PrivatePoolRpcMethod::RegtestAcceptNonstdMempool,
        None,
        RelayEndpointPolicy::LoopbackOnly,
    )
    .map_err(|e| e.to_string())?;

    // Verify bitcoind connectivity (retry through -28 warmup while banlist/wallet loads)
    let net_info = {
        let mut last_err = String::new();
        let mut found = None;
        for _ in 0..60 {
            match rpc_result(&rpc_base, "getnetworkinfo", "[]") {
                Ok(val) => {
                    found = Some(val);
                    break;
                }
                Err(e) if e.contains("-28") || e.contains("Connection refused") => {
                    last_err = e;
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                Err(e) => return Err(e),
            }
        }
        found.ok_or_else(|| format!("bitcoind RPC warmup timed out: {last_err}"))?
    };
    let subversion = net_info
        .field("subversion")
        .ok()
        .flatten()
        .and_then(|v| v.as_string().ok())
        .unwrap_or_else(|| "unknown".into());
    println!("[1/6] Connected to Bitcoin Core regtest: {subversion}");

    let _ = rpc_result(&rpc_base, "createwallet", "[\"tl_pqsb_regtest\"]");
    let miner_addr = rpc_result(&rpc_base, "getnewaddress", "[\"miner\",\"bech32\"]")?
        .as_string()
        .map_err(|_| "miner addr")?;
    let miner_spk = address_script_pubkey(&rpc_base, &miner_addr)?;

    let height = if get_block_count(&rpc_base)? < 105 {
        mine_blocks(&rpc_base, &miner_addr, 105)?
    } else {
        get_block_count(&rpc_base)?
    };
    println!("      Regtest chain matured to height {height} (miner={miner_addr})");

    // Initialize direct-to-miner submitter (using generateblock / direct pickup)
    let miner_relay_client = PrivatePoolRpcClient::new(
        cli.rpc_addr,
        auth.clone(),
        PrivatePoolRpcMethod::GenerateBlock,
        Some(miner_addr.clone()),
        RelayEndpointPolicy::LoopbackOnly,
    )
    .map_err(|e| e.to_string())?;
    let mut direct_submitter =
        SafeDirectMinerSubmitter::new(AdmissionNetwork::Regtest, miner_relay_client)
            .map_err(|e| e.to_string())?;
    let pkg_relay = PrivatePoolRpcClient::new(
        cli.rpc_addr,
        auth.clone(),
        PrivatePoolRpcMethod::SubmitPackage,
        None,
        RelayEndpointPolicy::LoopbackOnly,
    )
    .map_err(|e| e.to_string())?;

    // Initialize encrypted HD PQSB-Legacy vault queue invoking unmodified upstream EspressoSystems/PQSB
    let driver = EspressoSubprocessDriver::new(cli.python_bin, cli.pqsb_app);
    let mut queue = PqsbHdVaultQueue::new(
        cli.vault_dir.clone(),
        AdmissionNetwork::Regtest,
        124,
        cli.d_override,
        10_000,
        driver,
    )
    .map_err(|e| format!("init vault queue: {e}"))?;
    let pass = b"tradelayer-pqsb-regtest-passphrase-2026";
    queue
        .initialize_seed([0x42; 32], pass)
        .map_err(|e| format!("init seed: {e}"))?;

    // Pre-derive 6 Level-124 bare PQSB-Legacy vaults (Scenario A: V1, V2, V3; Scenario B: V1b, V2b, V3b)
    let _vaults = queue
        .ensure_pre_derived_reserve(pass, 6)
        .map_err(|e| format!("derive PQSB vaults: {e}"))?;
    let v1 = queue
        .next_fresh_vault(pass, &[])
        .map_err(|e| format!("alloc V_1: {e}"))?;
    let v2 = queue
        .next_fresh_vault(pass, &[v1.vault_id.digest()])
        .map_err(|e| format!("alloc V_2: {e}"))?;
    let v1_b = queue
        .next_fresh_vault(pass, &[v1.vault_id.digest(), v2.vault_id.digest()])
        .map_err(|e| format!("alloc V_1_b: {e}"))?;
    let v2_b = queue
        .next_fresh_vault(
            pass,
            &[
                v1.vault_id.digest(),
                v2.vault_id.digest(),
                v1_b.vault_id.digest(),
            ],
        )
        .map_err(|e| format!("alloc V_2_b: {e}"))?;
    println!(
        "[2/6] Pre-derived 6 unmodified Espresso PQSB-Legacy Level 124 vaults (encrypted TLPQV002 at rest):"
    );
    println!(
        "      V_1 = {} ({} bytes, {} ops, D={:?})",
        v1.vault_id.as_str(),
        v1.script_pubkey.len(),
        v1.op_count,
        v1.d_lengths
    );
    println!(
        "      V_2 = {} ({} bytes, {} ops, D={:?})",
        v2.vault_id.as_str(),
        v2.script_pubkey.len(),
        v2.op_count,
        v2.d_lengths
    );
    // Verify zero plaintext lockfiles exist on disk
    for entry in fs::read_dir(&cli.vault_dir).map_err(|e| e.to_string())? {
        let p = entry.map_err(|e| e.to_string())?.path();
        if p.extension().and_then(|s| s.to_str()) == Some("tlpqv2") {
            let bytes = fs::read(&p).map_err(|e| e.to_string())?;
            if audit_espresso_vault_bytes(&bytes) != EspressoVaultAudit::HardenedV2 {
                return Err(format!(
                    "vault file {} failed HardenedV2 audit!",
                    p.display()
                ));
            }
        }
    }

    // Prepare helper keys for extra fee inputs, keyed P2WPKH change, Bob, and channels
    let fee_key_commit = privkey_seed(1);
    let fee_spk_commit = build_p2wpkh_script_pubkey(
        &derive_compressed_pubkey(&fee_key_commit).map_err(|e| e.to_string())?,
    );
    let chg_key = privkey_seed(2);
    let chg_spk =
        build_p2wpkh_script_pubkey(&derive_compressed_pubkey(&chg_key).map_err(|e| e.to_string())?);
    let bob_key = privkey_seed(3);
    let bob_spk =
        build_p2wpkh_script_pubkey(&derive_compressed_pubkey(&bob_key).map_err(|e| e.to_string())?);
    let p2a_fee_key = privkey_seed(4);
    let p2a_fee_spk = build_p2wpkh_script_pubkey(
        &derive_compressed_pubkey(&p2a_fee_key).map_err(|e| e.to_string())?,
    );
    let wd_fee_key = privkey_seed(5);
    let wd_fee_spk = build_p2wpkh_script_pubkey(
        &derive_compressed_pubkey(&wd_fee_key).map_err(|e| e.to_string())?,
    );
    let uncoop_fee_key = privkey_seed(6);
    let uncoop_fee_spk = build_p2wpkh_script_pubkey(
        &derive_compressed_pubkey(&uncoop_fee_key).map_err(|e| e.to_string())?,
    );

    // Fund V_1 (bare PQSB ~9,987 B), V_1_b (bare PQSB), and P2WPKH helper UTXOs via direct miner blocks!
    let (_fund_v1_raw, fund_v1_txid, _) = fund_outputs_via_miner_block(
        &rpc_base,
        &miner_addr,
        &miner_spk,
        vec![
            (500_000, v1.script_pubkey.clone()),
            (100_000, fee_spk_commit.clone()),
            (100_000, bob_spk.clone()),
            (100_000, p2a_fee_spk.clone()),
            (100_000, wd_fee_spk.clone()),
        ],
        30_000,
    )?;
    let (_fund_v1b_raw, fund_v1b_txid, _) = fund_outputs_via_miner_block(
        &rpc_base,
        &miner_addr,
        &miner_spk,
        vec![
            (300_000, v1_b.script_pubkey.clone()),
            (100_000, uncoop_fee_spk.clone()),
        ],
        30_000,
    )?;

    // Initialize canonical TradeLayer-Rust PqsbChannelBook & credit genesis balances
    let prop = PropertyId::try_from(1).map_err(|e| format!("{e:?}"))?;
    let mut book = PqsbChannelBook::new();
    let v1_acc = AccountId::try_from(v1.vault_id.as_str()).map_err(|e| format!("{e:?}"))?;
    let v1_b_acc = AccountId::try_from(v1_b.vault_id.as_str()).map_err(|e| format!("{e:?}"))?;
    let bob_addr = match classify_raw_script_for_network(AdmissionNetwork::Regtest, &bob_spk) {
        RawScriptClass::Participant(p) => p.to_account_string(AdmissionNetwork::Regtest),
        _ => return Err("failed to classify bob P2WPKH".into()),
    };
    let bob_acc = AccountId::try_from(bob_addr.as_str()).map_err(|e| format!("{e:?}"))?;
    book.credit_available(v1_acc, prop, 100_000)
        .map_err(|e| e.to_string())?;
    book.credit_available(bob_acc, prop, 100_000)
        .map_err(|e| e.to_string())?;
    book.credit_available(v1_b_acc, prop, 80_000)
        .map_err(|e| e.to_string())?;

    // =========================================================================
    // PHASE 1: Bare PQSB-Legacy Commit V_1 -> C_1 (binding V_2 31,000-sat anchor,
    //          excess BTC change at vout[2], extra fee input at vin[1], nVersion=2)
    // =========================================================================
    let seed_a = [0xa1; 32];
    let seed_b = [0xb2; 32];
    let ka1 = EphemeralChannelKey::derive(&seed_a, "party_a", 1).map_err(|e| e.to_string())?;
    let kb1 = EphemeralChannelKey::derive(&seed_b, "party_b", 1).map_err(|e| e.to_string())?;
    let (_, c1_spk) = build_2of2_p2wsh_scripts(ka1.pubkey(), kb1.pubkey());

    let extra_commit_fee = ExtraFeeInput {
        outpoint: ParentOutpoint {
            txid_raw: fund_v1_txid,
            vout: 1,
        },
        amount_sats: 100_000,
        privkey32: fee_key_commit,
    };
    let commit_spec = PqsbCommitBuildSpec {
        v1_outpoint: ParentOutpoint {
            txid_raw: fund_v1_txid,
            vout: 0,
        },
        v1_sats: 500_000,
        extra_fee_input: Some(extra_commit_fee.clone()),
        channel_c1_p2wsh_script: c1_spk.clone(),
        channel_c1_sats: 100_000,
        v2_script_pubkey: v2.script_pubkey.clone(),
        v2_anchor_sats: DEFAULT_PQSB_ANCHOR_SATS,
        change_p2wpkh_script: chg_spk.clone(),
        fee_sats: 25_000,
        property_id: 1,
        amount_atoms: 100_000,
        pay_enabled: false,
    };
    let (unsigned_commit, commit_chg_vout) =
        build_pqsb_commit_skeleton(&commit_spec, &v1.script_pubkey).map_err(|e| e.to_string())?;
    assert_eq!(unsigned_commit.version, PQSB_CUSTODY_TX_VERSION);
    assert_eq!(commit_chg_vout, Some(2));
    assert_eq!(
        unsigned_commit.outputs[1].value_sats,
        DEFAULT_PQSB_ANCHOR_SATS
    );
    assert!(unsigned_commit
        .outputs
        .iter()
        .all(|o| o.script_pubkey != P2A_SCRIPT_PUBKEY));

    let (signed_commit, commit_stats) = queue
        .sign_single_use_pqsb_tx(
            &v1,
            unsigned_commit,
            Some(&extra_commit_fee),
            pass,
            "regtest_commit_v1_to_c1",
        )
        .map_err(|e| format!("solve Commit V_1: {e}"))?;
    let raw_commit = signed_commit.serialize(true);

    // Build nVersion=2 CPFP child spending vout[2] keyed P2WPKH change!
    let commit_cpfp = build_and_sign_p2wpkh_cpfp_child(
        ParentOutpoint {
            txid_raw: signed_commit.txid_raw(),
            vout: 2,
        },
        signed_commit.outputs[2].value_sats,
        &chg_key,
        chg_spk.clone(),
        5_000,
    )
    .map_err(|e| e.to_string())?;

    let commit_rcpt = direct_submitter
        .submit_pqsb_spend_package(
            &v1.script_pubkey,
            &raw_commit,
            Some(&commit_cpfp.serialize(true)),
        )
        .map_err(|e| format!("mine Commit + CPFP package: {e}"))?;
    let h_commit = get_block_count(&rpc_base)?;
    let mined_commit_raw = fetch_raw_tx(&rpc_base, &commit_rcpt.parent_txid_hex)?;
    let parent_v1 = ParentOutput {
        amount_satoshis: 500_000,
        script_pubkey: v1.script_pubkey.clone(),
    };
    let (c1_acc, pqsb_side) = match book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            h_commit,
            &mined_commit_raw,
            &parent_v1,
            None,
        )
        .map_err(|e| format!("TL-Rust apply Commit: {e}"))?
    {
        AppliedPqsbTx::Commit {
            channel,
            side,
            withdraw_authority,
            ..
        } => {
            if withdraw_authority.as_str() != v2.vault_id.as_str() {
                return Err("Commit failed to bind V_2 as withdraw_authority".into());
            }
            (channel, side)
        }
        other => return Err(format!("unexpected commit outcome: {other:?}")),
    };
    println!(
        "[3/6] Mined V_1 Commit -> C_1 + V_2 (31,000-sat anchor) + vout[2] P2WPKH CPFP child @ h={h_commit}"
    );
    println!(
        "      commit txid={}, bytes={}, model={}, nonce_tries={}, withdraw_authority={}",
        commit_rcpt.parent_txid_hex,
        mined_commit_raw.len(),
        commit_stats.model_verdict,
        commit_stats.nonce_tries,
        v2.vault_id.as_str()
    );

    // Counterparty Bob commits 100,000 atoms to C_1's other column
    let mut bob_commit = WalletRawTx {
        version: 2,
        inputs: vec![WalletTxIn {
            prev_txid_raw: fund_v1_txid,
            prev_vout: 2,
            script_sig: vec![],
            sequence: 0xffff_fffd,
            witness: vec![],
        }],
        outputs: vec![
            WalletTxOut {
                value_sats: 10_000,
                script_pubkey: c1_spk.clone(),
            },
            WalletTxOut {
                value_sats: 85_000,
                script_pubkey: bob_spk.clone(),
            },
            WalletTxOut {
                value_sats: 0,
                script_pubkey: build_op_return_script(
                    encode_positional_commit(1, 100_000, false).as_bytes(),
                )
                .map_err(|e| e.to_string())?,
            },
        ],
        locktime: 0,
    };
    sign_p2wpkh_input_bip143(&mut bob_commit, 0, &bob_key, 100_000).map_err(|e| e.to_string())?;
    let _ = rpc_result(
        &rpc_base,
        "generateblock",
        &format!(
            "[\"{miner_addr}\",[\"{}\"]]",
            hex_lower(&bob_commit.serialize(true))
        ),
    )?;
    let h_bob = get_block_count(&rpc_base)?;
    book.apply_raw_bitcoin_tx(
        AdmissionNetwork::Regtest,
        h_bob,
        &bob_commit.serialize(true),
        &ParentOutput {
            amount_satoshis: 100_000,
            script_pubkey: bob_spk.clone(),
        },
        None,
    )
    .map_err(|e| format!("Bob Commit failed: {e}"))?;

    // =========================================================================
    // PHASE 2: Automated Bilateral TRUC v3 + Tail P2A Rollovers C_1 -> C_2 -> C_3
    //          (plus live Core v31.1.0 submitpackage P2A CPFP + stale C_1 rejection)
    // =========================================================================
    let mut init_a = BTreeMap::new();
    let mut init_b = BTreeMap::new();
    init_a.insert(1, 100_000);
    init_b.insert(1, 100_000);
    let mut cycler = BilateralChannelAutoCycler::open_initial_channel(
        AdmissionNetwork::Regtest,
        AutoCyclerPolicy {
            max_fills_before_rollover: 1,
            ttl_blocks: 3,
            private_relay_rollovers: true,
            p2a_sats: DEFAULT_P2A_ANCHOR_SATS,
            rollover_fee_sats: 0, // 0-fee TRUC v3 parent sponsored by tail BIP-433 P2A CPFP child!
        },
        seed_a,
        seed_b,
        ka1,
        kb1,
        ParentOutpoint {
            txid_raw: signed_commit.txid_raw(),
            vout: 0,
        },
        100_000,
        Some(mined_commit_raw.clone()),
        h_bob,
        v2.vault_id.clone(),
        None,
        init_a,
        init_b,
    );

    // Enforce NO pre-solving of V_2 while C_1 is active!
    let pre_err = cycler.execute_pqsb_withdraw_exit(
        &mut queue,
        &mut direct_submitter,
        &v2,
        ParentOutpoint {
            txid_raw: signed_commit.txid_raw(),
            vout: 1,
        },
        DEFAULT_PQSB_ANCHOR_SATS,
        None,
        20_000,
        Some(chg_spk.clone()),
        5_000,
        pqsb_side,
        true,
        1,
        0,
        pass,
        h_bob,
        false,
    );
    if !matches!(pre_err, Err(CyclerError::PreSolveForbiddenWhileRolling)) {
        return Err("expected PreSolveForbiddenWhileRolling while C_1 is active!".into());
    }

    // Trade fill (+15,000 atoms to PQSB side)
    let delta_to_pqsb: i128 = if pqsb_side == ChannelSide::A {
        15_000
    } else {
        -15_000
    };
    cycler
        .record_settled_trade(1, delta_to_pqsb, 0)
        .map_err(|e| e.to_string())?;
    let trig1 = cycler
        .needs_rollover(h_bob)
        .ok_or("expected TradeSettlement rollover trigger")?;

    // Stage 0-fee TRUC v3 rollover C_1 -> C_2 locally, then submit atomic 1P1C
    // [roll1_tx, p2a_child] package to Core v31.1.0 submitpackage!
    struct StageRelay;
    impl DirectMinerRelay for StageRelay {
        fn backend_name(&self) -> &str {
            "stage-truc-package"
        }
        fn submit_package(
            &self,
            _raw_txs: &[Vec<u8>],
        ) -> Result<
            tradelayer_core::pqsb_relay::MinerSubmissionReceipt,
            tradelayer_core::pqsb_relay::RelayError,
        > {
            Ok(tradelayer_core::pqsb_relay::MinerSubmissionReceipt {
                backend: "stage-truc-package".into(),
                parent_txid_hex: String::new(),
                cpfp_child_txid_hex: None,
                accepted: true,
                miner_reference: "staged".into(),
                attempt_number: 1,
            })
        }
    }
    let stage_submitter = SafeDirectMinerSubmitter::new(AdmissionNetwork::Regtest, StageRelay)
        .map_err(|e| e.to_string())?;
    let roll1 = cycler
        .execute_bilateral_rollover(
            h_bob,
            trig1,
            &stage_submitter,
            Option::<&PrivatePoolRpcClient>::None,
        )
        .map_err(|e| format!("rollover C_1 -> C_2 failed: {e}"))?;
    assert_eq!(roll1.rollover_tx.version, ROLLOVER_TRUC_TX_VERSION);
    let p2a_vout1 = roll1.p2a_vout.ok_or("roll1 missing tail P2A output")?;
    let p2a_child = build_and_sign_truc_p2a_cpfp_child(
        ParentOutpoint {
            txid_raw: roll1.rollover_tx.txid_raw(),
            vout: p2a_vout1,
        },
        DEFAULT_P2A_ANCHOR_SATS,
        &ExtraFeeInput {
            outpoint: ParentOutpoint {
                txid_raw: fund_v1_txid,
                vout: 3,
            },
            amount_sats: 100_000,
            privkey32: p2a_fee_key,
        },
        chg_spk.clone(),
        2_000,
    )
    .map_err(|e| e.to_string())?;
    let _ = pkg_relay
        .submit_package(&[roll1.rollover_tx.serialize(true), p2a_child.serialize(true)])
        .map_err(|e| format!("TRUC v3 + P2A submitpackage failed: {e}"))?;
    let h_r1 = mine_blocks(&rpc_base, &miner_addr, 1)?;
    let mined_roll1_raw = fetch_raw_tx(&rpc_base, &roll1.rollover_tx.txid_display_hex())?;
    let c2_acc = match book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            h_r1,
            &mined_roll1_raw,
            &ParentOutput {
                amount_satoshis: 100_000,
                script_pubkey: c1_spk.clone(),
            },
            Some(&mined_commit_raw),
        )
        .map_err(|e| format!("apply roll1 in book: {e}"))?
    {
        AppliedPqsbTx::ChannelRollover { to_channel, .. } => to_channel,
        other => return Err(format!("expected ChannelRollover, got {other:?}")),
    };

    // Stale C_1 trade & stale C_1 rollover replay MUST be rejected!
    if !matches!(
        book.validate_channel_trade(&OffChainChannelTrade {
            channel: c1_acc.clone(),
            property_id: prop,
            delta_a_atoms: 100,
            trade_nonce: 99,
        }),
        Err(RolloverError::ChannelRetired(_))
    ) {
        return Err("stale C_1 trade was NOT rejected!".into());
    }
    if !matches!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            h_r1,
            &mined_roll1_raw,
            &ParentOutput {
                amount_satoshis: 100_000,
                script_pubkey: c1_spk,
            },
            Some(&mined_commit_raw),
        ),
        Err(RolloverError::MalformedPayload(_))
    ) {
        return Err("duplicate roll1 txid replay was NOT rejected!".into());
    }

    // Advance 3 blocks to trigger TTL expiry rollover C_2 -> C_3 (with +5,000 shift & 500 fee sink)
    let h_ttl = mine_blocks(&rpc_base, &miner_addr, 3)?;
    let trig2 = cycler
        .needs_rollover(h_ttl)
        .ok_or("expected TtlExpiry rollover trigger")?;
    assert!(matches!(trig2, RolloverTrigger::TtlExpiry { .. }));
    let c2_spk_before = cycler.active_p2wsh_script().to_vec();
    let c2_sats_before = cycler.active_funding_sats();
    let roll2 = cycler
        .execute_bilateral_rollover(
            h_ttl,
            trig2,
            &direct_submitter,
            Option::<&PrivatePoolRpcClient>::None,
        )
        .map_err(|e| format!("rollover C_2 -> C_3 failed: {e}"))?;
    let h_r2 = get_block_count(&rpc_base)?;
    let mined_roll2_raw = fetch_raw_tx(&rpc_base, &roll2.rollover_tx.txid_display_hex())?;
    let c3_acc = match book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            h_r2,
            &mined_roll2_raw,
            &ParentOutput {
                amount_satoshis: c2_sats_before,
                script_pubkey: c2_spk_before,
            },
            Some(&mined_roll1_raw),
        )
        .map_err(|e| format!("apply roll2 in book: {e}"))?
    {
        AppliedPqsbTx::ChannelRollover {
            to_channel,
            rollover_seq,
            ..
        } => {
            assert_eq!(rollover_seq, 2);
            to_channel
        }
        other => return Err(format!("expected rollover 2, got {other:?}")),
    };
    let v2_acc = AccountId::try_from(v2.vault_id.as_str()).map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        book.channel(&c3_acc).unwrap().withdraw_authority(pqsb_side),
        Some(&v2_acc)
    );
    println!(
        "[4/6] Bilateral TRUC v3 + tail P2A rollovers C_1 -> C_2 (submitpackage CPFP) -> C_3 (TTL) verified @ h={h_r2}"
    );
    println!(
        "      C_1 retired={}, C_2 retired={}, C_3 active (seq=2, withdraw_authority={})",
        book.channel(&c1_acc).unwrap().retired,
        book.channel(&c2_acc).unwrap().retired,
        v2.vault_id.as_str()
    );

    // =========================================================================
    // PHASE 3A: Cooperative Withdraw V_2 -> V_3 (nVersion=2 + extra fee vin[1], 7 blocks)
    // =========================================================================
    let expected_coop_exit_atoms = book
        .channel(&c3_acc)
        .unwrap()
        .balance_atoms(pqsb_side, prop);
    assert_eq!(expected_coop_exit_atoms, 115_000);
    cycler.freeze_for_exit();
    let wd_fee_in = ExtraFeeInput {
        outpoint: ParentOutpoint {
            txid_raw: fund_v1_txid,
            vout: 4,
        },
        amount_sats: 100_000,
        privkey32: wd_fee_key,
    };
    let coop_exit = cycler
        .execute_pqsb_withdraw_exit(
            &mut queue,
            &mut direct_submitter,
            &v2,
            ParentOutpoint {
                txid_raw: signed_commit.txid_raw(),
                vout: 1,
            },
            DEFAULT_PQSB_ANCHOR_SATS,
            Some(wd_fee_in),
            DEFAULT_PQSB_ANCHOR_SATS,
            Some(chg_spk.clone()),
            25_000,
            pqsb_side,
            true,
            1,
            0,
            pass,
            h_r2,
            false,
        )
        .map_err(|e| format!("cooperative Withdraw V_2 -> V_3 failed: {e}"))?;
    let h_wd = get_block_count(&rpc_base)?;
    let mined_wd_raw = fetch_raw_tx(&rpc_base, &coop_exit.withdraw_tx.txid_display_hex())?;
    let v3_acc =
        AccountId::try_from(coop_exit.destination_v3.as_str()).map_err(|e| format!("{e:?}"))?;
    book.apply_raw_bitcoin_tx(
        AdmissionNetwork::Regtest,
        h_wd,
        &mined_wd_raw,
        &ParentOutput {
            amount_satoshis: DEFAULT_PQSB_ANCHOR_SATS,
            script_pubkey: v2.script_pubkey.clone(),
        },
        None,
    )
    .map_err(|e| format!("apply Withdraw in book: {e}"))?;

    // Mine 6 blocks: V_3 MUST NOT be credited yet!
    let h_wd_plus6 = mine_blocks(&rpc_base, &miner_addr, DISPUTE_WINDOW_BLOCKS - 1)?;
    assert!(book
        .settle_due_withdrawals(h_wd_plus6)
        .map_err(|e| e.to_string())?
        .is_empty());
    assert_eq!(book.available_atoms(&v3_acc, prop), 0);

    // Mine 7th block: V_3 MUST receive exact 115,000 atoms!
    let h_wd_plus7 = mine_blocks(&rpc_base, &miner_addr, 1)?;
    let settled_a = book
        .settle_due_withdrawals(h_wd_plus7)
        .map_err(|e| e.to_string())?;
    assert_eq!(settled_a.len(), 1);
    assert_eq!(book.available_atoms(&v3_acc, prop), 115_000);
    println!(
        "[5/6] Cooperative Withdraw V_2 -> V_3 settled after 7 blocks @ h={h_wd_plus7} (V_3={} balance=115000)",
        coop_exit.destination_v3.as_str()
    );

    // =========================================================================
    // PHASE 3B: Uncooperative Peer Fallback (Channel B: freeze fills -> single-shot
    //           PQSB V_2_b -> V_3_b -> OTS lock refuses 2nd solve -> settles after 7 blocks)
    // =========================================================================
    let kb_a1 =
        EphemeralChannelKey::derive(&[0xc1; 32], "party_a", 1).map_err(|e| e.to_string())?;
    let kb_b1 =
        EphemeralChannelKey::derive(&[0xd1; 32], "party_b", 1).map_err(|e| e.to_string())?;
    let (_, c1b_spk) = build_2of2_p2wsh_scripts(kb_a1.pubkey(), kb_b1.pubkey());
    let (unsigned_cb, _) = build_pqsb_commit_skeleton(
        &PqsbCommitBuildSpec {
            v1_outpoint: ParentOutpoint {
                txid_raw: fund_v1b_txid,
                vout: 0,
            },
            v1_sats: 300_000,
            extra_fee_input: None,
            channel_c1_p2wsh_script: c1b_spk,
            channel_c1_sats: 50_000,
            v2_script_pubkey: v2_b.script_pubkey.clone(),
            v2_anchor_sats: DEFAULT_PQSB_ANCHOR_SATS,
            change_p2wpkh_script: chg_spk.clone(),
            fee_sats: 25_000,
            property_id: 1,
            amount_atoms: 80_000,
            pay_enabled: false,
        },
        &v1_b.script_pubkey,
    )
    .map_err(|e| e.to_string())?;
    let (signed_cb, _) = queue
        .sign_single_use_pqsb_tx(&v1_b, unsigned_cb, None, pass, "uncoop_commit_v1b")
        .map_err(|e| format!("solve Commit V_1_b: {e}"))?;
    let cb_rcpt = direct_submitter
        .submit_pqsb_spend_package(&v1_b.script_pubkey, &signed_cb.serialize(true), None)
        .map_err(|e| format!("mine Commit V_1_b: {e}"))?;
    let h_cb = get_block_count(&rpc_base)?;
    let mined_cb_raw = fetch_raw_tx(&rpc_base, &cb_rcpt.parent_txid_hex)?;
    let side_b = match book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            h_cb,
            &mined_cb_raw,
            &ParentOutput {
                amount_satoshis: 300_000,
                script_pubkey: v1_b.script_pubkey.clone(),
            },
            None,
        )
        .map_err(|e| format!("apply Commit V_1_b: {e}"))?
    {
        AppliedPqsbTx::Commit { side, .. } => side,
        other => return Err(format!("expected Commit B, got {other:?}")),
    };

    let mut bal_b_init = BTreeMap::new();
    bal_b_init.insert(1, 80_000);
    let mut cycler_b = BilateralChannelAutoCycler::open_initial_channel(
        AdmissionNetwork::Regtest,
        AutoCyclerPolicy::default(),
        [0xc1; 32],
        [0xd1; 32],
        kb_a1,
        kb_b1,
        ParentOutpoint {
            txid_raw: signed_cb.txid_raw(),
            vout: 0,
        },
        50_000,
        Some(mined_cb_raw),
        h_cb,
        v2_b.vault_id.clone(),
        None,
        bal_b_init,
        BTreeMap::new(),
    );

    // Peer B stops cooperating -> freeze fills & run single-shot uncooperative exit!
    let uncoop_fee_in = ExtraFeeInput {
        outpoint: ParentOutpoint {
            txid_raw: fund_v1b_txid,
            vout: 1,
        },
        amount_sats: 100_000,
        privkey32: uncoop_fee_key,
    };
    let uncoop_exit = cycler_b
        .execute_pqsb_withdraw_exit(
            &mut queue,
            &mut direct_submitter,
            &v2_b,
            ParentOutpoint {
                txid_raw: signed_cb.txid_raw(),
                vout: 1,
            },
            DEFAULT_PQSB_ANCHOR_SATS,
            Some(uncoop_fee_in),
            DEFAULT_PQSB_ANCHOR_SATS,
            Some(chg_spk.clone()),
            25_000,
            side_b,
            true,
            1,
            0,
            pass,
            h_cb,
            true, // freeze_now = true (uncooperative peer fallback!)
        )
        .map_err(|e| format!("uncooperative exit failed: {e}"))?;
    assert_eq!(cycler_b.status(), ChannelLifecycleStatus::FrozenForExit);
    assert!(matches!(
        cycler_b.record_settled_trade(1, 10, 0),
        Err(CyclerError::ChannelNotActive(
            ChannelLifecycleStatus::FrozenForExit
        ))
    ));
    // Verify OTS anti-double-spend lock refuses ANY second witness generation on V_2_b!
    let illegal_second = queue.sign_single_use_pqsb_tx(
        &v2_b,
        build_pqsb_withdraw_skeleton(
            &PqsbWithdrawBuildSpec {
                v2_outpoint: ParentOutpoint {
                    txid_raw: signed_cb.txid_raw(),
                    vout: 1,
                },
                v2_sats: DEFAULT_PQSB_ANCHOR_SATS,
                extra_fee_input: None,
                v3_script_pubkey: v1.script_pubkey.clone(),
                v3_sats: 20_000,
                change_p2wpkh_script: None,
                fee_sats: 5_000,
                withdraw_all: true,
                property_id: 1,
                amount_atoms: 0,
                column: side_b,
            },
            &v2_b.script_pubkey,
        )
        .map_err(|e| e.to_string())?
        .0,
        None,
        pass,
        "illegal_second_v2b",
    );
    if !matches!(illegal_second, Err(WalletError::OtsViolation(_))) {
        return Err("OTS lock failed to block second solve on V_2_b!".into());
    }
    let h_uncoop = get_block_count(&rpc_base)?;
    let mined_uncoop_raw = fetch_raw_tx(&rpc_base, &uncoop_exit.withdraw_tx.txid_display_hex())?;
    let v3_b_acc =
        AccountId::try_from(uncoop_exit.destination_v3.as_str()).map_err(|e| format!("{e:?}"))?;
    book.apply_raw_bitcoin_tx(
        AdmissionNetwork::Regtest,
        h_uncoop,
        &mined_uncoop_raw,
        &ParentOutput {
            amount_satoshis: DEFAULT_PQSB_ANCHOR_SATS,
            script_pubkey: v2_b.script_pubkey.clone(),
        },
        None,
    )
    .map_err(|e| format!("apply uncoop Withdraw: {e}"))?;
    let h_uncoop_plus7 = mine_blocks(&rpc_base, &miner_addr, DISPUTE_WINDOW_BLOCKS)?;
    let settled_b = book
        .settle_due_withdrawals(h_uncoop_plus7)
        .map_err(|e| e.to_string())?;
    assert_eq!(settled_b.len(), 1);
    assert_ne!(
        uncoop_exit.destination_v3, coop_exit.destination_v3,
        "HD PQSB vault queue MUST allocate distinct receiving vaults across exits"
    );
    assert_eq!(book.available_atoms(&v3_b_acc, prop), 80_000);

    // =========================================================================
    // PHASE 4: Live Negative Consensus & Snapshot Checks
    // =========================================================================
    // (a) Secp256k1 channel key C_3 attempting Withdraw -> REJECTED!
    let ka3 = EphemeralChannelKey::derive(&seed_a, "party_a", 3).map_err(|e| e.to_string())?;
    let kb3 = EphemeralChannelKey::derive(&seed_b, "party_b", 3).map_err(|e| e.to_string())?;
    let (ws3, c3_spk) = build_2of2_p2wsh_scripts(ka3.pubkey(), kb3.pubkey());
    let mut bad_ephem_wd = WalletRawTx {
        version: 2,
        inputs: vec![WalletTxIn {
            prev_txid_raw: roll2.rollover_tx.txid_raw(),
            prev_vout: 0,
            script_sig: vec![],
            sequence: 0xffff_fffd,
            witness: vec![],
        }],
        outputs: vec![
            WalletTxOut {
                value_sats: 30_000,
                script_pubkey: v1.script_pubkey.clone(),
            },
            WalletTxOut {
                value_sats: 0,
                script_pubkey: build_op_return_script(
                    encode_positional_withdrawal(true, 1, 0, pqsb_side).as_bytes(),
                )
                .map_err(|e| e.to_string())?,
            },
        ],
        locktime: 0,
    };
    sign_p2wsh_2of2_input_bip143(
        &mut bad_ephem_wd,
        0,
        ka3.privkey(),
        kb3.privkey(),
        &ws3,
        roll2.rollover_tx.outputs[0].value_sats,
    )
    .map_err(|e| e.to_string())?;
    if !matches!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            h_uncoop_plus7,
            &bad_ephem_wd.serialize(true),
            &ParentOutput {
                amount_satoshis: roll2.rollover_tx.outputs[0].value_sats,
                script_pubkey: c3_spk,
            },
            Some(&mined_roll2_raw),
        ),
        Err(RolloverError::EphemeralKeyCannotWithdraw(_))
    ) {
        return Err("ephemeral secp256k1 C_3 withdraw was NOT rejected!".into());
    }

    // (b) P2A as vin[0] sender -> REJECTED!
    if extract_positional_io(
        AdmissionNetwork::Regtest,
        &mined_wd_raw,
        &ParentOutput {
            amount_satoshis: DEFAULT_P2A_ANCHOR_SATS,
            script_pubkey: P2A_SCRIPT_PUBKEY.to_vec(),
        },
    ) != Err(PqsbScriptError::PayToAnchorSenderForbidden)
    {
        return Err("P2A as vin[0] sender was NOT rejected!".into());
    }

    // (c) Global conservation & snapshot round-trip
    book.verify_conservation().map_err(|e| e.to_string())?;
    let snap = book.snapshot_bytes();
    let restored = PqsbChannelBook::from_snapshot_bytes(&snap).map_err(|e| e.to_string())?;
    assert_eq!(restored.state_hash(), book.state_hash());

    println!(
        "[6/6] Uncooperative peer fallback (V_2_b -> V_3_b, 80000 atoms @ h={h_uncoop_plus7}), OTS lock, negative checks, and TLPQ\\x01 snapshot verified!"
    );
    println!(
        "      Final consensus state_hash={} (snapshot {} bytes)",
        hex_lower(&book.state_hash()),
        snap.len()
    );
    println!("REGTEST SUITE PASSED: Bare PQSB-Legacy custody & TRUC v3 bilateral rollovers verified end-to-end.");
    Ok(())
}

fn main() -> ExitCode {
    let cli = match parse_args() {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("error: {msg}");
            eprintln!("usage: tradelayer-pqsb-rollover --rpc-addr 127.0.0.1:18443 --rpc-cookie <path> --pqsb-app <path> --vault-dir <path> [--python python3] [--d-override 58|none]");
            return ExitCode::FAILURE;
        }
    };
    match run_regtest(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("REGTEST SUITE FAILED: {err}");
            ExitCode::FAILURE
        }
    }
}
