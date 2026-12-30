//! `tradelayer-rsi-challenge`: Pure-Rust TradeLayer Slot 0x05 (`tl-rsi-challenge-v1`) CLI
//! for CompactRSI Task-Graph & D>=3-Dimensional Local Maxima / Pareto ZK Research Payouts.
//!
//! Zero third-party crates, `#![forbid(unsafe_code)]`, Rust 1.90.0 offline compliant.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::env;
use std::process::ExitCode;

use tradelayer_core::ledger::{AccountId, PropertyId, TxId};
use tradelayer_core::zk_slot01::{decode_hex_fixed, encode_hex};
use tradelayer_core::zk_slot05::{
    compute_rsi_job_nullifier, derive_rsi_challenge_id, rsi_challenge_account, ChallengeIdRef,
    RsiChallengeClosePayload, RsiChallengeCreatePayload, RsiJobClaimPayload, RsiJobSettlePayload,
    SLOT05_ID,
};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }
    let res = match args[0].as_str() {
        "encode-create" => cmd_encode_create(&args[1..]),
        "encode-claim" => cmd_encode_claim(&args[1..]),
        "encode-settle" => cmd_encode_settle(&args[1..]),
        "encode-close" => cmd_encode_close(&args[1..]),
        "derive-challenge-id" => cmd_derive_id(&args[1..]),
        "derive-nullifier" => cmd_derive_nullifier(&args[1..]),
        other => Err(format!("unknown subcommand '{other}'")),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tradelayer-rsi-challenge error: {e}");
            ExitCode::from(1)
        }
    }
}

fn print_usage() {
    println!(
        "\
tradelayer-rsi-challenge — TradeLayer Slot 0x05 (tl-rsi-challenge-v1) CompactRSI ZK Payout CLI

SUBCOMMANDS:
  encode-create       Encode 71-byte RSI_CHALLENGE_CREATE (0x30) OP_RETURN frame
  encode-claim        Encode 39-byte compact or 67-byte full RSI_JOB_CLAIM (0x31) frame
  encode-settle       Encode 71-byte compact or 99-byte full RSI_JOB_SETTLE (0x32) frame
  encode-close        Encode 7-byte compact or 35-byte full RSI_CHALLENGE_CLOSE (0x33) frame
  derive-challenge-id Compute deterministic 32-byte challenge_id and ~zkr: custody account
  derive-nullifier    Compute peak job_nullifier from challenge_id and D-dim coordinates"
    );
}

fn parse_flags(args: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        let k = &args[i];
        if !k.starts_with("--") {
            return Err(format!("unexpected arg '{k}'"));
        }
        if let Some((a, b)) = k.split_once('=') {
            map.insert(a.to_owned(), b.to_owned());
            i += 1;
        } else {
            let v = args.get(i + 1).ok_or_else(|| format!("missing value for {k}"))?;
            map.insert(k.clone(), v.clone());
            i += 2;
        }
    }
    Ok(map)
}

fn req<'a>(m: &'a BTreeMap<String, String>, k: &str) -> Result<&'a str, String> {
    m.get(k).map(String::as_str).ok_or_else(|| format!("missing {k}"))
}

fn parse_ref(m: &BTreeMap<String, String>) -> Result<ChallengeIdRef, String> {
    if let Some(s) = m.get("--challenge-seq-id") {
        let seq: u32 = s.parse().map_err(|_| "invalid --challenge-seq-id".to_owned())?;
        return Ok(ChallengeIdRef::SeqId(seq));
    }
    if let Some(h) = m.get("--challenge-id") {
        let id = decode_hex_fixed::<32>(h).ok_or("invalid --challenge-id (64 hex)")?;
        return Ok(ChallengeIdRef::Full(id));
    }
    Err("specify --challenge-seq-id or --challenge-id".into())
}

fn cmd_encode_create(args: &[String]) -> Result<(), String> {
    let m = parse_flags(args)?;
    let payload = RsiChallengeCreatePayload {
        bounty_property_id: PropertyId::try_from(
            req(&m, "--bounty-prop")?.parse::<u32>().map_err(|_| "bad --bounty-prop")?,
        )
        .map_err(|_| "bad property id")?,
        bounty_amount: req(&m, "--bounty-amount")?.parse().map_err(|_| "bad --bounty-amount")?,
        bond_property_id: PropertyId::try_from(
            req(&m, "--bond-prop")?.parse::<u32>().map_err(|_| "bad --bond-prop")?,
        )
        .map_err(|_| "bad bond property id")?,
        worker_bond_amount: req(&m, "--worker-bond")?.parse().map_err(|_| "bad --worker-bond")?,
        expiry_height: req(&m, "--expiry-height")?.parse().map_err(|_| "bad --expiry-height")?,
        max_claims: req(&m, "--max-claims")?.parse().map_err(|_| "bad --max-claims")?,
        benchmark_dim: req(&m, "--dim")?.parse().map_err(|_| "bad --dim")?,
        slot_id: SLOT05_ID,
        policy_hash: decode_hex_fixed::<32>(req(&m, "--policy-hash")?)
            .ok_or("bad --policy-hash")?,
    };
    let raw = payload.encode_frame();
    println!(
        "{{\"frame_type\":\"RSI_CHALLENGE_CREATE\",\"frame_byte\":\"0x30\",\"bytes\":{},\"hex\":\"{}\"}}",
        raw.len(),
        encode_hex(&raw)
    );
    Ok(())
}

fn cmd_encode_claim(args: &[String]) -> Result<(), String> {
    let m = parse_flags(args)?;
    let payload = RsiJobClaimPayload {
        challenge_id: parse_ref(&m)?,
        job_commitment: decode_hex_fixed::<32>(req(&m, "--job-commitment")?)
            .ok_or("bad --job-commitment")?,
    };
    let raw = payload.encode_frame();
    println!(
        "{{\"frame_type\":\"RSI_JOB_CLAIM\",\"frame_byte\":\"0x31\",\"bytes\":{},\"hex\":\"{}\"}}",
        raw.len(),
        encode_hex(&raw)
    );
    Ok(())
}

fn cmd_encode_settle(args: &[String]) -> Result<(), String> {
    let m = parse_flags(args)?;
    let payload = RsiJobSettlePayload {
        challenge_id: parse_ref(&m)?,
        job_nullifier: decode_hex_fixed::<32>(req(&m, "--job-nullifier")?)
            .ok_or("bad --job-nullifier")?,
        bundle_hash: decode_hex_fixed::<32>(req(&m, "--bundle-hash")?)
            .ok_or("bad --bundle-hash")?,
    };
    let raw = payload.encode_frame();
    println!(
        "{{\"frame_type\":\"RSI_JOB_SETTLE\",\"frame_byte\":\"0x32\",\"bytes\":{},\"hex\":\"{}\"}}",
        raw.len(),
        encode_hex(&raw)
    );
    Ok(())
}

fn cmd_encode_close(args: &[String]) -> Result<(), String> {
    let m = parse_flags(args)?;
    let payload = RsiChallengeClosePayload {
        challenge_id: parse_ref(&m)?,
    };
    let raw = payload.encode_frame();
    println!(
        "{{\"frame_type\":\"RSI_CHALLENGE_CLOSE\",\"frame_byte\":\"0x33\",\"bytes\":{},\"hex\":\"{}\"}}",
        raw.len(),
        encode_hex(&raw)
    );
    Ok(())
}

fn cmd_derive_id(args: &[String]) -> Result<(), String> {
    let m = parse_flags(args)?;
    let txid = TxId::from_bytes(
        decode_hex_fixed::<32>(req(&m, "--txid")?).ok_or("bad --txid")?,
    );
    let vout: u32 = req(&m, "--vout")?.parse().map_err(|_| "bad --vout")?;
    let sponsor = AccountId::try_from(req(&m, "--sponsor")?).map_err(|_| "bad --sponsor")?;
    let bounty_prop = PropertyId::try_from(
        req(&m, "--bounty-prop")?.parse::<u32>().map_err(|_| "bad --bounty-prop")?,
    )
    .map_err(|_| "bad prop")?;
    let bond_prop = PropertyId::try_from(
        req(&m, "--bond-prop")?.parse::<u32>().map_err(|_| "bad --bond-prop")?,
    )
    .map_err(|_| "bad bond prop")?;
    let id = derive_rsi_challenge_id(txid, vout, &sponsor, bounty_prop, bond_prop);
    let acc = rsi_challenge_account(&id).map_err(|e| format!("{e:?}"))?;
    println!(
        "{{\"challenge_id\":\"{}\",\"custody_account\":\"{}\"}}",
        encode_hex(&id),
        acc.as_str()
    );
    Ok(())
}

fn cmd_derive_nullifier(args: &[String]) -> Result<(), String> {
    let m = parse_flags(args)?;
    let cid = decode_hex_fixed::<32>(req(&m, "--challenge-id")?).ok_or("bad --challenge-id")?;
    let coords: Result<Vec<u8>, _> = req(&m, "--coords")?
        .split(',')
        .map(|s| s.trim().parse::<u8>())
        .collect();
    let coords = coords.map_err(|_| "bad --coords (comma-separated u8)")?;
    let n = compute_rsi_job_nullifier(&cid, &coords);
    println!("{{\"job_nullifier\":\"{}\"}}", encode_hex(&n));
    Ok(())
}
