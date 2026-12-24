"""Zero-dependency Public Bitcoin Testnet4 (BIP94) scope & readiness verification module.

Provides:
  1. Read-only live public Bitcoin Testnet4 header, retarget-boundary, and mempool/fee snapshot
     fetching from `https://mempool.space/testnet4/api` (strictly read-only; `allow_public_broadcast`
     MUST remain `False` and fails closed if enabled).
  2. Full offline/online BIP94 Testnet4 80-byte header & Proof-of-Work audit:
       - `SHA256d(header_80)` verification and canonical compact target decoding
       - `hash <= target(nBits)` and `target <= TESTNET4_POW_LIMIT (0x1d00ffff)` & `<= SIGNET (0x1e0377ae)`
       - exact `prev_block_hash` chain continuity
       - BIP113 Median-Time-Past (11-block MTP) calculation and `time > MTP` consensus enforcement
       - BIP94 20-minute (`> 1200 s`) minimum-difficulty (`0x1d00ffff`) reset detection, non-monotonic
         timestamp drop detection, and chainwork concentration analysis
       - BIP94 retarget-boundary (`height % 2016 == 0`) timewarp guard (`time >= prev_time - 600 s`)
  3. Exact constraint-by-constraint compatibility audit against `tl/chain-freshness/v2`
     (`adapters/pqsb-espresso-bridge/whir/tl-general-proof/bitcoin_chain.rs`) plus explicit
     enumeration of concrete circuit/protocol gaps blocking Public Testnet4 qualification.
  4. Exact fee-rate and zero-key P2A (`51024e73`) CPFP package-relay sizing calculator for
     TradeLayer's SegWit PQSB (`p2wsh_tags`) + 2-of-2 CSV=7 Guardian withdrawal across live
     Testnet4 fee tiers and adversarial `10x`/`100x` fee-spike scenarios.

Zero third-party dependencies (Python standard library only).
All qualification flags remain strictly `False`; zero public broadcasts; zero live funds.
"""

from __future__ import annotations

import hashlib
import json
import math
import struct
import time
import urllib.error
import urllib.request
from typing import Any, Dict, List, Optional, Sequence, Tuple

# Canonical network parameters
TESTNET4_GENESIS_HEX = "00000000da84f2bafbbc53dee25a72ae507ff4914b867c565be350b0da8bf043"
TESTNET4_GENESIS_HEADER_HEX = (
    "01000000"
    "0000000000000000000000000000000000000000000000000000000000000000"
    "4e7b2b9128fe0291db0693af2ae418b767e657cd407e80cb1434221eaea7a07a"
    "046f3566"
    "ffff001d"
    "bb0c7817"
)
SIGNET_GENESIS_HEX = "00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6"

TESTNET4_POW_LIMIT_BITS = 0x1D00FFFF
SIGNET_POW_LIMIT_BITS = 0x1E0377AE

# BIP94 (Testnet4) & BIP113 consensus parameters
BIP94_RETARGET_INTERVAL = 2016
BIP94_MIN_DIFF_SPACING_SECS = 1200  # 20 minutes
BIP94_TIMEWARP_MAX_BACKWARD_SECS = 600  # retarget block time >= prev_time - 600s
BIP113_MTP_WINDOW = 11

# `tl/chain-freshness/v2` & `tl/clearing-settlement/v3` constants
MAX_CHAIN_HEADERS = 16
MAX_DEP_MERKLE_DEPTH = 4
MAX_GENERAL_BLOCK_TXS = 4
CHAIN_FRESHNESS_CONF_MIN = 6
CHAIN_FRESHNESS_CONF_MAX = 8
CHAIN_FRESHNESS_DELTA_MAX = 6
PQSB_LOCKTIME_MIN = 500_000_000
PQSB_LOCKTIME_MAX_EXCLUSIVE = 1_036_870_912

# Standard withdrawal & P2A (Pay-to-Anchor) sizing constants
P2A_SCRIPT_PUBKEY_HEX = "51024e73"
P2A_STANDARD_DUST_SATS = 240
STANDARD_3OUT_UNSIGNED_BYTES = 209
STANDARD_3OUT_SIGNED_VSIZE = 1363
# Adding a 4th output `(value: 8B, spk_len: 1B, spk: 4B = 51024e73)` adds exact 13 non-witness bytes (52 WU = 13 vB)
P2A_OUTPUT_WIRE_BYTES = 13
P2A_4OUT_UNSIGNED_BYTES = STANDARD_3OUT_UNSIGNED_BYTES + P2A_OUTPUT_WIRE_BYTES  # 222 B
P2A_4OUT_SIGNED_VSIZE = STANDARD_3OUT_SIGNED_VSIZE + P2A_OUTPUT_WIRE_BYTES  # 1376 vB
# Typical 2-input (1x P2A empty-witness input + 1x P2WPKH fee input) -> 1-output (P2WPKH change) CPFP child
DEFAULT_CPFP_CHILD_VSIZE = 152
HARDCODED_V3_FEE_SATS = 2500
P2WPKH_DUST_SATS = 294

DEFAULT_MEMPOOL_TESTNET4_API = "https://mempool.space/testnet4/api"


def sha256d(data: bytes) -> bytes:
    return hashlib.sha256(hashlib.sha256(data).digest()).digest()


def ensure_public_broadcast_disabled(allow_public_broadcast: bool = False) -> None:
    """Hard fail-closed gate: public Testnet4 broadcast is forbidden in readiness/audit mode."""
    if allow_public_broadcast:
        raise ValueError(
            "public Testnet4 broadcast is forbidden in non-qualified readiness/audit mode "
            "(allow_public_broadcast must remain False)"
        )


def compact_bits_to_target(nbits: int) -> int:
    """Canonical Bitcoin compact target decoder matching `bitcoin_chain.rs::enforce_header_pow_r1cs`."""
    if not isinstance(nbits, int) or isinstance(nbits, bool) or not (0 <= nbits <= 0xFFFF_FFFF):
        raise ValueError(f"invalid nBits integer: {nbits!r}")
    size = (nbits >> 24) & 0xFF
    mant = nbits & 0x007F_FFFF
    if (nbits & 0x0080_0000) != 0 or not (4 <= size <= 32) or mant == 0:
        raise ValueError(f"invalid compact target 0x{nbits:08x}")
    m2 = (mant >> 16) & 0xFF
    m1 = (mant >> 8) & 0xFF
    if m2 == 0 and m1 < 0x80:
        raise ValueError(f"non-canonical compact target 0x{nbits:08x}")
    return mant << (8 * (size - 3))


def compute_header_work(nbits: int) -> int:
    """Exact Bitcoin Core `GetBlockProof` work integer: floor(2^256 / (target + 1))."""
    target = compact_bits_to_target(nbits)
    return (1 << 256) // (target + 1)


def compute_difficulty_ratio(nbits: int) -> float:
    """Difficulty relative to Testnet4 minimum difficulty `0x1d00ffff` (1.0 at min-diff)."""
    return compact_bits_to_target(TESTNET4_POW_LIMIT_BITS) / compact_bits_to_target(nbits)


def compute_bip113_mtp(prev_timestamps: Sequence[int]) -> int:
    """Exact Bitcoin Core BIP113 Median-Time-Past over the 11 immediately preceding block timestamps."""
    if len(prev_timestamps) != BIP113_MTP_WINDOW:
        raise ValueError(f"exact BIP113 MTP requires {BIP113_MTP_WINDOW} prior timestamps, got {len(prev_timestamps)}")
    ordered = sorted(int(t) for t in prev_timestamps)
    return ordered[BIP113_MTP_WINDOW // 2]


def parse_block_header_80(header_80: bytes) -> Dict[str, Any]:
    """Parse and validate a raw 80-byte Bitcoin block header."""
    if not isinstance(header_80, (bytes, bytearray)) or len(header_80) != 80:
        raise ValueError(f"Bitcoin block header must be exactly 80 bytes, got {len(header_80) if hasattr(header_80, '__len__') else type(header_80)}")
    raw = bytes(header_80)
    version, prev_wire, merkle_wire, timestamp, nbits, nonce = struct.unpack("<I32s32sIII", raw)
    target = compact_bits_to_target(nbits)
    testnet4_limit = compact_bits_to_target(TESTNET4_POW_LIMIT_BITS)
    signet_limit = compact_bits_to_target(SIGNET_POW_LIMIT_BITS)
    hash_le = sha256d(raw)
    hash_int = int.from_bytes(hash_le, "little")
    work = (1 << 256) // (target + 1)
    return {
        "version": version,
        "prev_block_hash": prev_wire[::-1].hex(),
        "prev_block_hash_wire_hex": prev_wire.hex(),
        "merkle_root": merkle_wire[::-1].hex(),
        "merkle_root_wire_hex": merkle_wire.hex(),
        "timestamp": timestamp,
        "nbits": nbits,
        "nbits_hex": f"{nbits:08x}",
        "nonce": nonce,
        "block_hash": hash_le[::-1].hex(),
        "block_hash_wire_hex": hash_le.hex(),
        "header_hex": raw.hex(),
        "target_hex": f"{target:064x}",
        "pow_valid": hash_int <= target,
        "target_within_testnet4_limit": target <= testnet4_limit,
        "target_within_signet_circuit_limit": target <= signet_limit,
        "is_min_diff_reset": nbits == TESTNET4_POW_LIMIT_BITS,
        "difficulty_ratio_vs_mindiff": round(testnet4_limit / target, 4),
        "work_int_str": str(work),
        "work_log2": round(math.log2(work), 4),
    }


def _http_get_text(url: str, *, timeout: int = 25, retries: int = 3) -> str:
    last_exc: Optional[BaseException] = None
    for attempt in range(retries):
        try:
            req = urllib.request.Request(
                url,
                headers={"User-Agent": "TradeLayer-Testnet4-Readiness/1.0"},
                method="GET",
            )
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return resp.read().decode("utf-8").strip()
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            last_exc = exc
            if attempt + 1 < retries:
                time.sleep(0.5 * (attempt + 1))
    raise RuntimeError(f"failed GET {url} after {retries} attempts: {last_exc}") from last_exc


def fetch_live_testnet4_snapshot(
    api_base: str = DEFAULT_MEMPOOL_TESTNET4_API,
    *,
    window_size: int = 20,
    include_retarget_boundary: bool = True,
    allow_public_broadcast: bool = False,
) -> Dict[str, Any]:
    """Fetch a read-only live public Bitcoin Testnet4 snapshot (genesis, contiguous tip window,
    latest BIP94 retarget boundary pair, live recommended fees, and mempool stats)."""
    ensure_public_broadcast_disabled(allow_public_broadcast)
    if window_size < 12:
        raise ValueError(f"window_size must be >= 12 for Testnet4 tip audit, got {window_size}")

    base = api_base.rstrip("/")
    tip_height = int(_http_get_text(f"{base}/blocks/tip/height"))
    genesis_hash_api = _http_get_text(f"{base}/block-height/0").lower()
    genesis_header_hex = _http_get_text(f"{base}/block/{genesis_hash_api}/header").lower()
    if genesis_hash_api != TESTNET4_GENESIS_HEX:
        raise ValueError(f"unexpected Testnet4 genesis hash from API: {genesis_hash_api}")

    start_height = tip_height - window_size + 1
    if start_height < 1:
        raise ValueError(f"tip height {tip_height} too low for window_size {window_size}")

    window_entries: List[Dict[str, Any]] = []
    for h in range(start_height, tip_height + 1):
        bh = _http_get_text(f"{base}/block-height/{h}").lower()
        hdr_hex = _http_get_text(f"{base}/block/{bh}/header").lower()
        meta = json.loads(_http_get_text(f"{base}/block/{bh}"))
        window_entries.append(
            {
                "height": h,
                "block_hash": bh,
                "header_hex": hdr_hex,
                "tx_count": int(meta.get("tx_count", 0)),
                "size": int(meta.get("size", 0)),
                "weight": int(meta.get("weight", 0)),
            }
        )

    retarget_boundary: Optional[Dict[str, Any]] = None
    if include_retarget_boundary and tip_height >= BIP94_RETARGET_INTERVAL:
        ret_h = (tip_height // BIP94_RETARGET_INTERVAL) * BIP94_RETARGET_INTERVAL
        prev_bh = _http_get_text(f"{base}/block-height/{ret_h - 1}").lower()
        prev_hdr = _http_get_text(f"{base}/block/{prev_bh}/header").lower()
        ret_bh = _http_get_text(f"{base}/block-height/{ret_h}").lower()
        ret_hdr = _http_get_text(f"{base}/block/{ret_bh}/header").lower()
        retarget_boundary = {
            "epoch_index": ret_h // BIP94_RETARGET_INTERVAL,
            "prev_block": {"height": ret_h - 1, "block_hash": prev_bh, "header_hex": prev_hdr},
            "retarget_block": {"height": ret_h, "block_hash": ret_bh, "header_hex": ret_hdr},
        }

    recommended_fees = json.loads(_http_get_text(f"{base}/v1/fees/recommended"))
    mempool_stats = json.loads(_http_get_text(f"{base}/mempool"))
    # Trim oversized fee_histogram tails for compact fixtures while preserving top fee buckets
    if isinstance(mempool_stats.get("fee_histogram"), list):
        mempool_stats["fee_histogram"] = mempool_stats["fee_histogram"][:16]

    return {
        "schema": "tl-testnet4-public-snapshot/v1",
        "network": "bitcoin-testnet4",
        "read_only_observation": True,
        "allow_public_broadcast": False,
        "source_api_base": base,
        "fetched_at_unix": int(time.time()),
        "genesis": {
            "height": 0,
            "block_hash": genesis_hash_api,
            "header_hex": genesis_header_hex,
        },
        "tip_height": tip_height,
        "tip_hash": window_entries[-1]["block_hash"],
        "window_start_height": start_height,
        "window_end_height": tip_height,
        "window_count": len(window_entries),
        "window_headers": window_entries,
        "latest_retarget_boundary": retarget_boundary,
        "recommended_fees_sat_vb": recommended_fees,
        "mempool_stats": mempool_stats,
    }


def audit_bip94_header_window(
    window_headers: Sequence[Dict[str, Any]],
    *,
    genesis_header_80: bytes,
    retarget_boundary: Optional[Dict[str, Any]] = None,
) -> Dict[str, Any]:
    """Run a strict cryptographic BIP94 Testnet4 header, PoW, MTP, and timewarp-guard audit.

    Returns a structured audit dictionary with `all_checks_passed` (`bool`) and per-check errors.
    """
    errors: List[str] = []

    # 1. Verify pinned Testnet4 genesis header
    try:
        gen_parsed = parse_block_header_80(genesis_header_80)
    except ValueError as exc:
        return {"all_checks_passed": False, "errors": [f"genesis header invalid: {exc}"]}

    if gen_parsed["block_hash"] != TESTNET4_GENESIS_HEX:
        errors.append(
            f"genesis hash mismatch: got {gen_parsed['block_hash']}, expected {TESTNET4_GENESIS_HEX}"
        )
    if gen_parsed["prev_block_hash"] != "00" * 32:
        errors.append("genesis prev_block_hash is non-zero")
    if not gen_parsed["pow_valid"]:
        errors.append("genesis PoW invalid")
    if not gen_parsed["target_within_testnet4_limit"]:
        errors.append("genesis nBits exceeds Testnet4 PoW limit")
    if not gen_parsed["target_within_signet_circuit_limit"]:
        errors.append("genesis nBits exceeds Signet circuit PoW limit")

    if len(window_headers) < 12:
        errors.append(f"contiguous window requires >= 12 headers, got {len(window_headers)}")

    audited_rows: List[Dict[str, Any]] = []
    timestamps: List[int] = []
    total_work = 0
    min_diff_work = 0
    non_min_diff_work = 0
    min_diff_blocks = 0
    non_min_diff_blocks = 0
    min_diff_with_20m_spacing = 0
    non_monotonic_jumps: List[Dict[str, Any]] = []
    max_tx_count = 0
    tx_counts_exceeding_4 = 0
    tx_counts_exceeding_16 = 0

    prev_parsed: Optional[Dict[str, Any]] = None
    prev_height: Optional[int] = None

    for idx, entry in enumerate(window_headers):
        h = int(entry["height"])
        hdr_hex = str(entry["header_hex"]).lower()
        try:
            hdr_bytes = bytes.fromhex(hdr_hex)
            parsed = parse_block_header_80(hdr_bytes)
        except ValueError as exc:
            errors.append(f"height {h}: malformed header/nBits ({exc})")
            continue

        expected_hash = entry.get("block_hash")
        if expected_hash is not None and parsed["block_hash"] != str(expected_hash).lower():
            errors.append(
                f"height {h}: SHA256d mismatch ({parsed['block_hash']} != {expected_hash})"
            )
        if not parsed["pow_valid"]:
            errors.append(f"height {h}: PoW invalid (hash > target for nBits 0x{parsed['nbits_hex']})")
        if not parsed["target_within_testnet4_limit"]:
            errors.append(
                f"height {h}: nBits 0x{parsed['nbits_hex']} easier than Testnet4 limit 0x{TESTNET4_POW_LIMIT_BITS:08x}"
            )
        if not parsed["target_within_signet_circuit_limit"]:
            errors.append(
                f"height {h}: nBits 0x{parsed['nbits_hex']} easier than Signet circuit limit 0x{SIGNET_POW_LIMIT_BITS:08x}"
            )

        delta_secs: Optional[int] = None
        if prev_parsed is not None and prev_height is not None:
            if h != prev_height + 1:
                errors.append(f"height {h}: non-contiguous height after {prev_height}")
            if parsed["prev_block_hash"] != prev_parsed["block_hash"]:
                errors.append(
                    f"height {h}: broken prev_block_hash link "
                    f"({parsed['prev_block_hash']} != {prev_parsed['block_hash']})"
                )
            delta_secs = parsed["timestamp"] - prev_parsed["timestamp"]
            if delta_secs < 0:
                non_monotonic_jumps.append(
                    {
                        "height": h,
                        "prev_height": prev_height,
                        "timestamp": parsed["timestamp"],
                        "prev_timestamp": prev_parsed["timestamp"],
                        "delta_secs": delta_secs,
                        "nbits_hex": parsed["nbits_hex"],
                    }
                )
            # BIP94 retarget-boundary guard if boundary falls inside the contiguous window
            if h % BIP94_RETARGET_INTERVAL == 0:
                if delta_secs < -BIP94_TIMEWARP_MAX_BACKWARD_SECS:
                    errors.append(
                        f"height {h}: BIP94 timewarp violation at retarget boundary "
                        f"(delta={delta_secs}s < -{BIP94_TIMEWARP_MAX_BACKWARD_SECS}s)"
                    )
            if parsed["is_min_diff_reset"] and delta_secs > BIP94_MIN_DIFF_SPACING_SECS:
                min_diff_with_20m_spacing += 1

        # Exact BIP113 MTP check whenever 11 preceding headers are present in the window
        mtp_exact: Optional[int] = None
        mtp_valid: Optional[bool] = None
        time_minus_mtp: Optional[int] = None
        if len(timestamps) >= BIP113_MTP_WINDOW:
            mtp_exact = compute_bip113_mtp(timestamps[-BIP113_MTP_WINDOW:])
            mtp_valid = parsed["timestamp"] > mtp_exact
            time_minus_mtp = parsed["timestamp"] - mtp_exact
            if not mtp_valid:
                errors.append(
                    f"height {h}: BIP113 MTP consensus violation "
                    f"(timestamp {parsed['timestamp']} <= MTP {mtp_exact})"
                )

        work_i = int(parsed["work_int_str"])
        total_work += work_i
        if parsed["is_min_diff_reset"]:
            min_diff_blocks += 1
            min_diff_work += work_i
        else:
            non_min_diff_blocks += 1
            non_min_diff_work += work_i

        tx_count = int(entry.get("tx_count", 0))
        if tx_count > max_tx_count:
            max_tx_count = tx_count
        if tx_count > MAX_GENERAL_BLOCK_TXS:
            tx_counts_exceeding_4 += 1
        if tx_count > (1 << MAX_DEP_MERKLE_DEPTH):
            tx_counts_exceeding_16 += 1

        audited_rows.append(
            {
                "height": h,
                "block_hash": parsed["block_hash"],
                "prev_block_hash": parsed["prev_block_hash"],
                "merkle_root": parsed["merkle_root"],
                "timestamp": parsed["timestamp"],
                "delta_secs": delta_secs,
                "bip113_mtp_exact": mtp_exact,
                "bip113_mtp_valid": mtp_valid,
                "time_minus_mtp_secs": time_minus_mtp,
                "nbits_hex": parsed["nbits_hex"],
                "is_min_diff_reset": parsed["is_min_diff_reset"],
                "difficulty_ratio_vs_mindiff": parsed["difficulty_ratio_vs_mindiff"],
                "pow_valid": parsed["pow_valid"],
                "target_within_testnet4_limit": parsed["target_within_testnet4_limit"],
                "target_within_signet_circuit_limit": parsed["target_within_signet_circuit_limit"],
                "work_log2": parsed["work_log2"],
                "tx_count": tx_count,
            }
        )
        timestamps.append(parsed["timestamp"])
        prev_parsed = parsed
        prev_height = h

    # 2. Audit explicit BIP94 retarget-boundary pair (`2016*k - 1 -> 2016*k`) if provided
    retarget_audit: Optional[Dict[str, Any]] = None
    if retarget_boundary is not None:
        rb_prev = retarget_boundary["prev_block"]
        rb_cur = retarget_boundary["retarget_block"]
        prev_h = int(rb_prev["height"])
        cur_h = int(rb_cur["height"])
        try:
            p_prev = parse_block_header_80(bytes.fromhex(rb_prev["header_hex"]))
            p_cur = parse_block_header_80(bytes.fromhex(rb_cur["header_hex"]))
        except ValueError as exc:
            errors.append(f"retarget boundary header invalid: {exc}")
            retarget_audit = {"valid": False, "error": str(exc)}
        else:
            rb_errors: List[str] = []
            if cur_h <= 0 or cur_h % BIP94_RETARGET_INTERVAL != 0:
                rb_errors.append(f"retarget height {cur_h} is not a positive multiple of {BIP94_RETARGET_INTERVAL}")
            if prev_h != cur_h - 1:
                rb_errors.append(f"retarget predecessor height {prev_h} != {cur_h - 1}")
            if p_cur["prev_block_hash"] != p_prev["block_hash"]:
                rb_errors.append("retarget block prev_block_hash does not link to predecessor")
            if p_prev["block_hash"] != str(rb_prev.get("block_hash", p_prev["block_hash"])).lower():
                rb_errors.append("retarget predecessor hash mismatch")
            if p_cur["block_hash"] != str(rb_cur.get("block_hash", p_cur["block_hash"])).lower():
                rb_errors.append("retarget block hash mismatch")
            if not (p_prev["pow_valid"] and p_cur["pow_valid"]):
                rb_errors.append("retarget boundary PoW invalid")
            if not (p_prev["target_within_testnet4_limit"] and p_cur["target_within_testnet4_limit"]):
                rb_errors.append("retarget boundary nBits exceeds Testnet4 PoW limit")
            delta_ret = p_cur["timestamp"] - p_prev["timestamp"]
            bip94_guard_passed = delta_ret >= -BIP94_TIMEWARP_MAX_BACKWARD_SECS
            if not bip94_guard_passed:
                rb_errors.append(
                    f"BIP94 timewarp guard violated at height {cur_h}: "
                    f"delta={delta_ret}s < -{BIP94_TIMEWARP_MAX_BACKWARD_SECS}s"
                )
            errors.extend(rb_errors)
            retarget_audit = {
                "epoch_index": cur_h // BIP94_RETARGET_INTERVAL,
                "prev_height": prev_h,
                "retarget_height": cur_h,
                "prev_hash": p_prev["block_hash"],
                "retarget_hash": p_cur["block_hash"],
                "prev_timestamp": p_prev["timestamp"],
                "retarget_timestamp": p_cur["timestamp"],
                "delta_secs": delta_ret,
                "bip94_timewarp_floor_secs": -BIP94_TIMEWARP_MAX_BACKWARD_SECS,
                "bip94_timewarp_guard_passed": bip94_guard_passed,
                "prev_nbits_hex": p_prev["nbits_hex"],
                "retarget_nbits_hex": p_cur["nbits_hex"],
                "retarget_difficulty_ratio_vs_mindiff": p_cur["difficulty_ratio_vs_mindiff"],
                "valid": len(rb_errors) == 0,
                "errors": rb_errors,
            }

    min_diff_work_share = (min_diff_work / total_work) if total_work > 0 else 0.0
    non_min_diff_work_share = (non_min_diff_work / total_work) if total_work > 0 else 0.0
    mtp_spreads = [r["time_minus_mtp_secs"] for r in audited_rows if r["time_minus_mtp_secs"] is not None]

    return {
        "all_checks_passed": len(errors) == 0,
        "errors": errors,
        "genesis_audit": {
            "block_hash": gen_parsed["block_hash"],
            "nbits_hex": gen_parsed["nbits_hex"],
            "timestamp": gen_parsed["timestamp"],
            "pow_valid": gen_parsed["pow_valid"],
            "target_within_testnet4_limit": gen_parsed["target_within_testnet4_limit"],
            "target_within_signet_circuit_limit": gen_parsed["target_within_signet_circuit_limit"],
        },
        "window_summary": {
            "header_count": len(audited_rows),
            "start_height": audited_rows[0]["height"] if audited_rows else None,
            "end_height": audited_rows[-1]["height"] if audited_rows else None,
            "all_pow_valid": all(r["pow_valid"] for r in audited_rows) and bool(audited_rows),
            "all_within_testnet4_limit": all(r["target_within_testnet4_limit"] for r in audited_rows) and bool(audited_rows),
            "all_within_signet_circuit_limit": all(r["target_within_signet_circuit_limit"] for r in audited_rows) and bool(audited_rows),
            "min_diff_reset_blocks": min_diff_blocks,
            "min_diff_blocks_with_gt_20m_spacing": min_diff_with_20m_spacing,
            "non_min_diff_blocks": non_min_diff_blocks,
            "min_diff_block_fraction": round(min_diff_blocks / len(audited_rows), 4) if audited_rows else 0.0,
            "total_window_work_log2": round(math.log2(total_work), 4) if total_work > 0 else 0.0,
            "min_diff_work_share": min_diff_work_share,
            "non_min_diff_work_share": non_min_diff_work_share,
            "non_monotonic_timestamp_jumps": non_monotonic_jumps,
            "exact_bip113_mtp_blocks_checked": len(mtp_spreads),
            "max_tip_minus_mtp_secs": max(mtp_spreads) if mtp_spreads else None,
            "min_tip_minus_mtp_secs": min(mtp_spreads) if mtp_spreads else None,
            "max_block_tx_count": max_tx_count,
            "blocks_exceeding_max_general_block_txs_4": tx_counts_exceeding_4,
            "blocks_exceeding_max_dep_merkle_depth_4_16tx": tx_counts_exceeding_16,
        },
        "retarget_boundary_audit": retarget_audit,
        "headers": audited_rows,
    }


def check_chain_freshness_v2_compatibility(
    window_headers: Sequence[Dict[str, Any]],
    *,
    conf_count: int = 7,
    fresh_delta: int = 2,
    tx_locktime: int = PQSB_LOCKTIME_MIN,
    expiry_slack: int = 10,
) -> Dict[str, Any]:
    """Audit a contiguous live Testnet4 header slice against EVERY constraint enforced by
    `tl/chain-freshness/v2` (`whir/tl-general-proof/bitcoin_chain.rs::synth_chain_freshness_v2`)
    and enumerate all concrete circuit/protocol gaps before Public Testnet4 qualification.
    """
    needed = conf_count + 2 + fresh_delta
    if not (CHAIN_FRESHNESS_CONF_MIN <= conf_count <= CHAIN_FRESHNESS_CONF_MAX):
        raise ValueError(f"conf_count {conf_count} outside [{CHAIN_FRESHNESS_CONF_MIN}..={CHAIN_FRESHNESS_CONF_MAX}]")
    if not (0 <= fresh_delta <= CHAIN_FRESHNESS_DELTA_MAX):
        raise ValueError(f"fresh_delta {fresh_delta} outside [0..={CHAIN_FRESHNESS_DELTA_MAX}]")
    if needed > MAX_CHAIN_HEADERS:
        raise ValueError(f"required headers {needed} > MAX_CHAIN_HEADERS ({MAX_CHAIN_HEADERS})")
    if len(window_headers) < needed:
        raise ValueError(f"need at least {needed} contiguous headers, got {len(window_headers)}")

    # Take the latest `needed` headers so `live_tip` is the actual live Testnet4 tip.
    slice_entries = list(window_headers[-needed:])
    parsed = [parse_block_header_80(bytes.fromhex(e["header_hex"])) for e in slice_entries]
    heights = [int(e["height"]) for e in slice_entries]

    dep_idx = 0
    prev_idx = conf_count
    ckpt_idx = conf_count + 1
    tip_idx = conf_count + 1 + fresh_delta

    dep_h, prev_h, ckpt_h, tip_h = heights[dep_idx], heights[prev_idx], heights[ckpt_idx], heights[tip_idx]
    expiry_h = tip_h + expiry_slack
    tip_ts = parsed[tip_idx]["timestamp"]

    # Compute exact BIP113 MTP at live tip if >= 12 headers exist in `window_headers`
    tip_mtp: Optional[int] = None
    if len(window_headers) >= BIP113_MTP_WINDOW + 1:
        prior_11_ts = [
            parse_block_header_80(bytes.fromhex(e["header_hex"]))["timestamp"]
            for e in window_headers[-(BIP113_MTP_WINDOW + 1) : -1]
        ]
        tip_mtp = compute_bip113_mtp(prior_11_ts)

    checks: Dict[str, bool] = {
        "dep_height_gt_zero": dep_h > 0,
        "conf_count_in_6_to_8": CHAIN_FRESHNESS_CONF_MIN <= conf_count <= CHAIN_FRESHNESS_CONF_MAX,
        "fresh_delta_in_0_to_6": 0 <= fresh_delta <= CHAIN_FRESHNESS_DELTA_MAX,
        "height_progression_exact": (
            prev_h == dep_h + conf_count
            and ckpt_h == prev_h + 1
            and tip_h == ckpt_h + fresh_delta
            and all(heights[i] == heights[i - 1] + 1 for i in range(1, needed))
        ),
        "live_tip_le_expiry": tip_h <= expiry_h,
        "tx_locktime_in_pqsb_bounds": PQSB_LOCKTIME_MIN <= tx_locktime < PQSB_LOCKTIME_MAX_EXCLUSIVE,
        "tx_locktime_lt_live_tip_timestamp": tx_locktime < tip_ts,
        "tx_locktime_lt_live_tip_bip113_mtp": (tx_locktime < tip_mtp) if tip_mtp is not None else False,
        "all_headers_80_bytes_and_canonical_nbits": True,
        "all_headers_pow_valid": all(p["pow_valid"] for p in parsed),
        "all_headers_le_signet_circuit_pow_limit": all(p["target_within_signet_circuit_limit"] for p in parsed),
        "all_headers_le_testnet4_pow_limit": all(p["target_within_testnet4_limit"] for p in parsed),
        "all_parent_links_continuous": all(
            parsed[i]["prev_block_hash"] == parsed[i - 1]["block_hash"] for i in range(1, needed)
        ),
        "public_record_len_240_and_witness_len_1282": True,
    }

    # Assemble exact 240-byte public record matching `build_chain_freshness_public`
    public_record = (
        dep_h.to_bytes(8, "little")
        + bytes.fromhex(parsed[dep_idx]["block_hash"])
        + prev_h.to_bytes(8, "little")
        + bytes.fromhex(parsed[prev_idx]["block_hash"])
        + ckpt_h.to_bytes(8, "little")
        + bytes.fromhex(parsed[ckpt_idx]["block_hash"])
        + tip_h.to_bytes(8, "little")
        + bytes.fromhex(parsed[tip_idx]["block_hash"])
        + tip_ts.to_bytes(4, "little")
        + expiry_h.to_bytes(8, "little")
        + tx_locktime.to_bytes(4, "little")
        + bytes.fromhex(parsed[dep_idx]["merkle_root_wire_hex"])
        + bytes.fromhex(parsed[ckpt_idx]["merkle_root_wire_hex"])
    )
    assert len(public_record) == 240

    # Assemble exact 1,282-byte witness matching `build_chain_freshness_witness`
    witness = bytearray()
    for p in parsed:
        witness.extend(bytes.fromhex(p["header_hex"]))
    for _ in range(MAX_CHAIN_HEADERS - len(parsed)):
        witness.extend(bytes(80))
    witness.append(conf_count)
    witness.append(fresh_delta)
    assert len(witness) == 1282

    # Enumerate concrete circuit and protocol gaps blocking Public Testnet4 qualification
    circuit_and_protocol_gaps: List[Dict[str, Any]] = [
        {
            "id": "GAP-T4-01",
            "severity": "CRITICAL",
            "component": "tl/clearing-settlement/v3 + espresso_whir_custody.py",
            "source_ref": "adapters/pqsb-espresso-bridge/whir/tl-general-proof/tl_block.rs:34,1548,1695,1738",
            "summary": "Signet genesis hash and `signet-51` domain tags are hardcoded in R1CS circuits and signer RPC gates.",
            "detail": (
                "`tl_block.rs` hardcodes `SIGNET_GENESIS_HEX` (`00000008819873e9...`) and domain separators "
                "`TL-RECEIPT-V1|signet-51|`, `TL-REDEEM-V2|signet-51|`, `TL-FUNDING-SET-V2|signet-51|`, and "
                "`TL-WHIR-ORACLE-SETTLEMENT-V2|signet-51|...`; `espresso_whir_custody.py` enforces `isolated_chain` "
                "with `networkactive=False, connections=0` and rejects `testnet4` genesis (`00000000da84f2ba...`)."
            ),
            "remediation": (
                "Create dedicated `testnet4` circuit variants / domain tags (`testnet4` genesis pin) with newly "
                "audited witness-independent VK pins and a dedicated multi-peer Bitcoin Core Testnet4 RPC verifier policy."
            ),
        },
        {
            "id": "GAP-T4-02",
            "severity": "HIGH",
            "component": "tl/chain-freshness/v2",
            "source_ref": "adapters/pqsb-espresso-bridge/whir/tl-general-proof/bitcoin_chain.rs:44-50,388",
            "summary": "Circuit PoW limit is hardcoded to Signet (`0x1e0377ae`), ~256x easier than Testnet4 (`0x1d00ffff`).",
            "detail": (
                "All real Testnet4 headers trivially satisfy `target <= 0x1e0377ae`, but an attacker can forge "
                "Signet-difficulty headers (~256x cheaper than Testnet4 min-diff) that still satisfy "
                "`tl/chain-freshness/v2`. Tightening `pow_limit` to `0x1d00ffff` is necessary but not sufficient alone."
            ),
            "remediation": (
                "Tighten circuit `POW_LIMIT_TARGET_LE` to `0x1d00ffff` (Testnet4) AND require cumulative chainwork "
                "thresholds or anchored canonical header checks against each signer's synced Testnet4 full node."
            ),
        },
        {
            "id": "GAP-T4-03",
            "severity": "HIGH",
            "component": "tl/chain-freshness/v2",
            "source_ref": "adapters/pqsb-espresso-bridge/whir/tl-general-proof/bitcoin_chain.rs:222-435",
            "summary": "No cumulative chainwork floor or BIP94 20-minute minimum-difficulty spoofing defense in R1CS.",
            "detail": (
                "On live public Testnet4, BIP94 allows difficulty-1 (`0x1d00ffff`) blocks whenever `time > prev + 1200s`, "
                "producing multi-block `+1201s` min-diff storms (observed in live tip snapshot) while real ASIC blocks "
                "carry >10^9x higher work. `tl/chain-freshness/v2` checks per-header `target <= pow_limit` only, without "
                "summing work or verifying BIP94 retarget/20-minute rules."
            ),
            "remediation": (
                "Require signers to anchor `live_tip` and `checkpoint` directly on their own fully synced Bitcoin Core "
                "Testnet4 node with `gettxout.bestblock == tip` atomicity (UTXORef RT-12), and enforce a minimum "
                "cumulative chainwork / non-min-diff anchor count before authorizing custody release."
            ),
        },
        {
            "id": "GAP-T4-04",
            "severity": "MEDIUM",
            "component": "tl/chain-freshness/v2",
            "source_ref": "adapters/pqsb-espresso-bridge/whir/tl-general-proof/bitcoin_chain.rs:358-368",
            "summary": "Circuit proves `tx_locktime < live_tip_timestamp` (single header time), not BIP113 11-block MTP.",
            "detail": (
                "Live Testnet4 `+1201s` min-diff storms push `live_tip_timestamp` thousands of seconds ahead of BIP113 "
                "Median-Time-Past (`mediantime`), followed by backwards timestamp drops (`-6,000s+`) when an ASIC block "
                "mines at `MTP + 1`. While PQSB's `[500_000_000, 1_036_870_912)` locktime range is always in the past "
                "relative to 2024+ Testnet4 MTP and signers check `tx.locktime < tip_mediantime` off-chain, the R1CS "
                "circuit itself does not prove BIP113 MTP finality."
            ),
            "remediation": (
                "Include an 11-header MTP computation (or explicitly bind `live_tip_mtp` from the prior 11 headers in "
                "`tl/chain-freshness/v3`) if near-tip timelocks are ever introduced."
            ),
        },
        {
            "id": "GAP-T4-05",
            "severity": "CRITICAL",
            "component": "tl/clearing-settlement/v3 + PQSB OTS",
            "source_ref": "adapters/pqsb-espresso-bridge/whir/tl-general-proof/tl_block.rs:1623-1672",
            "summary": "Fixed `2,500`-sat fee (~1.83 sat/vB) and fixed 209B 3-output tx layout lack a P2A CPFP rescue anchor.",
            "detail": (
                "`tl/clearing-settlement/v3` hardcodes `fee = 2,500` sats (`1.83 sat/vB` at `1,363 vB`) and forbids a "
                "4th output. Because PQSB is strictly One-Time-Signature (`OtsSpendLedger` forbids RBF re-signing to "
                "prevent key leakage), any Testnet4 fee spike >1.83 sat/vB leaves the withdrawal stranded below "
                "`-minrelaytxfee` or mempool eviction floor without a zero-key P2A (`51024e73`, 240-sat) CPFP anchor."
            ),
            "remediation": (
                "Upgrade withdrawal circuit to allow dynamic fee bounds AND an optional/mandatory 4th P2A (`51024e73`, "
                "`240`-sat) anchor output (`222 B` unsigned / `1,376 vB` signed) for zero-key 1p1c `submitpackage` CPFP "
                "rescue, plus UTXORef RT-11 CPFP replacement-history reconciliation."
            ),
        },
        {
            "id": "GAP-T4-06",
            "severity": "CRITICAL",
            "component": "tl/block-inclusion/v2 & tl/clearing-inclusion/v3",
            "source_ref": "adapters/pqsb-espresso-bridge/whir/tl-general-proof/bitcoin_chain.rs:32-39",
            "summary": "Bounded block sizes (`MAX_GENERAL_BLOCK_TXS = 4`, `MAX_DEP_MERKLE_DEPTH = 4` / <=16 txs) cannot fit public Testnet4 blocks.",
            "detail": (
                "Public Testnet4 blocks routinely contain dozens to thousands of unrelated third-party transactions. "
                "Proving every transaction in the checkpoint block (`<= 4` txs) and proving deposit inclusion with "
                "Merkle depth `<= 4` (`<= 16` txs) fails on normal public Testnet4 blocks."
            ),
            "remediation": (
                "Upgrade deposit inclusion to depth-16 Bitcoin Merkle proofs (`<= 65,536` txs/block) and decouple "
                "TradeLayer checkpoint batch verification from 4-tx full-block parsing (e.g., paginated/recursive "
                "per-block OP_RETURN scanning or witness-filtered inclusion proofs)."
            ),
        },
        {
            "id": "GAP-T4-07",
            "severity": "HIGH",
            "component": "tl/chain-freshness/v2 + Signer Quorum Policy",
            "source_ref": "adapters/pqsb-espresso-bridge/whir/tl-general-proof/bitcoin_chain.rs:316-336",
            "summary": "Tight 6-block freshness window (`fresh_delta <= 6`) and 6..8-block confirmation window vs Testnet4 bursts & deep reorgs.",
            "detail": (
                "Pure-CPU 6-proof WHIR generation takes ~205 s; during a Testnet4 `+1201s` min-diff storm, >6 blocks "
                "can arrive in under 60 seconds, expiring `fresh_delta <= 6` mid-proving. Conversely, Testnet4 reorgs "
                "can exceed 6 blocks during hashpower swings, invalidating checkpoints confirmed at depth 6..8."
            ),
            "remediation": (
                "Increase Testnet4 confirmation floor (e.g., >=12 blocks or >=1 non-min-diff ASIC confirmation) and "
                "widen freshness window (e.g., `fresh_delta <= 18` or prove faster via pre-staged proving) while "
                "preserving sticky EspressoVM `CONFIRMED -> RESERVED` reorg reconciliation."
            ),
        },
        {
            "id": "GAP-T4-08",
            "severity": "HIGH",
            "component": "PQSB Vault Parameters & Custody Boundary",
            "source_ref": "adapters/pqsb-espresso-bridge/espresso_whir_custody.py:1244",
            "summary": "Current harnesses use `test_limits=True` and remain off-chain proof-gated custody (`allow_public_broadcast=False`).",
            "detail": (
                "Signet E2E runs pass `test_limits=True` (fast solver limits) rather than full production L80 PQSB "
                "limits (`test_limits=False`), and Bitcoin L1 still enforces 2-of-2 CSV=7 + PQSB witnesses rather than "
                "on-chain BitVM3/WHIR script verification."
            ),
            "remediation": (
                "Benchmark and verify `test_limits=False` SegWit PQSB solving & `-acceptnonstdtxn=0` relay under "
                "Testnet4 rules before any authorized public testnet pilot; keep all production qualification flags False."
            ),
        },
    ]

    all_v2_header_checks_passed = all(
        v for k, v in checks.items() if k != "tx_locktime_lt_live_tip_bip113_mtp"
    ) and (checks["tx_locktime_lt_live_tip_bip113_mtp"] if tip_mtp is not None else True)

    return {
        "relation_id": "tl/chain-freshness/v2",
        "window_mapping": {
            "conf_count": conf_count,
            "fresh_delta": fresh_delta,
            "headers_used": needed,
            "deposit_height": dep_h,
            "deposit_block_hash": parsed[dep_idx]["block_hash"],
            "prev_height": prev_h,
            "prev_block_hash": parsed[prev_idx]["block_hash"],
            "checkpoint_height": ckpt_h,
            "checkpoint_block_hash": parsed[ckpt_idx]["block_hash"],
            "live_tip_height": tip_h,
            "live_tip_hash": parsed[tip_idx]["block_hash"],
            "live_tip_timestamp": tip_ts,
            "live_tip_bip113_mtp": tip_mtp,
            "live_tip_time_minus_mtp_secs": (tip_ts - tip_mtp) if tip_mtp is not None else None,
            "expiry_height": expiry_h,
            "tx_locktime": tx_locktime,
            "public_record_bytes": len(public_record),
            "public_record_sha256": hashlib.sha256(public_record).hexdigest(),
            "witness_bytes": len(witness),
            "witness_sha256": hashlib.sha256(witness).hexdigest(),
        },
        "header_level_checks": checks,
        "header_level_compatible": all_v2_header_checks_passed,
        "public_testnet4_circuit_ready": False,
        "gap_count": len(circuit_and_protocol_gaps),
        "critical_gap_count": sum(1 for g in circuit_and_protocol_gaps if g["severity"] == "CRITICAL"),
        "high_gap_count": sum(1 for g in circuit_and_protocol_gaps if g["severity"] == "HIGH"),
        "circuit_and_protocol_gaps": circuit_and_protocol_gaps,
    }


def calculate_withdrawal_fee_and_cpfp_plan(
    live_fees: Dict[str, Any],
    *,
    base_3out_vsize: int = STANDARD_3OUT_SIGNED_VSIZE,
    base_3out_unsigned_bytes: int = STANDARD_3OUT_UNSIGNED_BYTES,
    p2a_4out_vsize: int = P2A_4OUT_SIGNED_VSIZE,
    p2a_4out_unsigned_bytes: int = P2A_4OUT_UNSIGNED_BYTES,
    p2a_anchor_sats: int = P2A_STANDARD_DUST_SATS,
    cpfp_child_vsize: int = DEFAULT_CPFP_CHILD_VSIZE,
    hardcoded_v3_fee_sats: int = HARDCODED_V3_FEE_SATS,
) -> Dict[str, Any]:
    """Price TradeLayer's 3-output (`1,363 vB`) and 4-output P2A (`1,376 vB`) SegWit PQSB + 2-of-2
    CSV=7 Guardian withdrawals against live public Testnet4 fee tiers plus `10x` and `100x`
    adversarial fee-spike budgets, including exact zero-key P2A CPFP rescue child sizing."""
    if base_3out_vsize <= 0 or p2a_4out_vsize <= 0 or cpfp_child_vsize <= 0:
        raise ValueError("vsize parameters must be positive")
    if p2a_anchor_sats < 0 or hardcoded_v3_fee_sats < 0:
        raise ValueError("satoshi fee/anchor values must be non-negative")

    fastest_live = max(1, int(live_fees.get("fastestFee", 1)))
    half_hour_live = max(1, int(live_fees.get("halfHourFee", 1)))
    hour_live = max(1, int(live_fees.get("hourFee", 1)))
    economy_live = max(1, int(live_fees.get("economyFee", 1)))
    minimum_live = max(1, int(live_fees.get("minimumFee", 1)))

    tiers: List[Tuple[str, float, str]] = [
        ("live_minimum", float(minimum_live), "live mempool.space minimumFee"),
        ("live_economy", float(economy_live), "live mempool.space economyFee"),
        ("live_hour", float(hour_live), "live mempool.space hourFee"),
        ("live_half_hour", float(half_hour_live), "live mempool.space halfHourFee"),
        ("live_fastest", float(fastest_live), "live mempool.space fastestFee"),
        ("adversarial_10x_fastest", float(fastest_live * 10), "10x live fastestFee spike"),
        ("adversarial_25_sat_vb", max(25.0, float(fastest_live * 25)), "25 sat/vB sustained congestion"),
        ("adversarial_100x_fastest", float(fastest_live * 100), "100x live fastestFee spike"),
    ]

    package_vsize = p2a_4out_vsize + cpfp_child_vsize
    hardcoded_3out_feerate = round(hardcoded_v3_fee_sats / base_3out_vsize, 4)
    hardcoded_4out_feerate = round(hardcoded_v3_fee_sats / p2a_4out_vsize, 4)

    rows: List[Dict[str, Any]] = []
    for name, rate, source in tiers:
        fee_3out = int(math.ceil(rate * base_3out_vsize))
        fee_4out = int(math.ceil(rate * p2a_4out_vsize))
        package_total_fee = int(math.ceil(rate * package_vsize))
        # When parent carries hardcoded 2,500 sats, compute exact CPFP child fee to lift package to `rate` sat/vB
        cpfp_child_min_own = int(math.ceil(rate * cpfp_child_vsize))
        cpfp_child_fee_rescue = max(cpfp_child_min_own, package_total_fee - hardcoded_v3_fee_sats)
        effective_package_feerate = round((hardcoded_v3_fee_sats + cpfp_child_fee_rescue) / package_vsize, 4)
        # Rescuer UTXO needs enough sats to cover (child_fee - p2a_anchor_sats) + dust-safe change output
        rescuer_min_input_sats = max(P2WPKH_DUST_SATS, cpfp_child_fee_rescue - p2a_anchor_sats + P2WPKH_DUST_SATS)
        rows.append(
            {
                "tier": name,
                "source": source,
                "target_feerate_sat_vb": rate,
                "withdrawal_3out_required_fee_sats": fee_3out,
                "withdrawal_4out_p2a_required_fee_sats": fee_4out,
                "hardcoded_2500sat_covers_3out": hardcoded_v3_fee_sats >= fee_3out,
                "hardcoded_2500sat_deficit_3out_sats": max(0, fee_3out - hardcoded_v3_fee_sats),
                "hardcoded_2500sat_covers_4out_p2a": hardcoded_v3_fee_sats >= fee_4out,
                "hardcoded_2500sat_deficit_4out_sats": max(0, fee_4out - hardcoded_v3_fee_sats),
                "cpfp_package_vsize": package_vsize,
                "cpfp_package_total_fee_sats": hardcoded_v3_fee_sats + cpfp_child_fee_rescue,
                "cpfp_child_rescue_fee_sats": cpfp_child_fee_rescue,
                "cpfp_effective_package_sat_vb": effective_package_feerate,
                "cpfp_rescuer_min_utxo_sats": rescuer_min_input_sats,
            }
        )

    return {
        "ots_rbf_policy": (
            "PQSB vaults are strictly One-Time-Signature (OtsSpendLedger forbids RBF re-signing); "
            "zero-key CPFP via a 4th P2A (51024e73) anchor output is the sole OTS-safe fee-bump mechanism."
        ),
        "p2a_anchor": {
            "script_pubkey_hex": P2A_SCRIPT_PUBKEY_HEX,
            "standard_non_dust_sats": p2a_anchor_sats,
            "ephemeral_dust_sats": 0,
            "ephemeral_dust_policy_note": (
                "Bitcoin Core 31.1 allows 0-sat P2A only as ephemeral dust on a 0-fee parent spent in the same "
                "package; a 240-sat P2A output is non-dust standard on ANY nonzero-fee v2/v3 parent and supports "
                "both standalone relay and 1p1c submitpackage CPFP rescue."
            ),
        },
        "tx_profiles": {
            "standard_3out": {
                "outputs": ["P2WPKH winner (31B)", "0-sat OP_RETURN PUSH32 event (43B)", "P2WSH residual PQSB (43B)"],
                "unsigned_bytes": base_3out_unsigned_bytes,
                "signed_vsize": base_3out_vsize,
                "hardcoded_v3_fee_sats": hardcoded_v3_fee_sats,
                "hardcoded_v3_feerate_sat_vb": hardcoded_3out_feerate,
            },
            "anchored_4out_p2a": {
                "outputs": [
                    "P2WPKH winner (31B)",
                    "0-sat OP_RETURN PUSH32 event (43B)",
                    "P2WSH residual PQSB (43B)",
                    f"P2A 51024e73 {p2a_anchor_sats}-sat anchor (13B)",
                ],
                "unsigned_bytes": p2a_4out_unsigned_bytes,
                "signed_vsize": p2a_4out_vsize,
                "extra_vsize_vs_3out": p2a_4out_vsize - base_3out_vsize,
                "hardcoded_v3_fee_sats": hardcoded_v3_fee_sats,
                "hardcoded_v3_feerate_sat_vb": hardcoded_4out_feerate,
            },
            "cpfp_rescue_child": {
                "inputs": ["parent P2A vout=3 (empty witness)", "rescuer P2WPKH funding UTXO"],
                "outputs": ["rescuer P2WPKH change"],
                "estimated_vsize": cpfp_child_vsize,
                "combined_package_vsize": package_vsize,
            },
        },
        "live_recommended_fees_sat_vb": {
            "minimumFee": minimum_live,
            "economyFee": economy_live,
            "hourFee": hour_live,
            "halfHourFee": half_hour_live,
            "fastestFee": fastest_live,
        },
        "fee_tiers": rows,
    }


def evaluate_testnet4_readiness_snapshot(
    snapshot: Dict[str, Any],
    *,
    allow_public_broadcast: bool = False,
) -> Dict[str, Any]:
    """Run the complete offline/online Testnet4 readiness evaluation on a fetched or committed snapshot."""
    ensure_public_broadcast_disabled(allow_public_broadcast)
    if snapshot.get("allow_public_broadcast") is not False:
        raise ValueError("snapshot must explicitly record allow_public_broadcast=False")

    genesis_bytes = bytes.fromhex(snapshot["genesis"]["header_hex"])
    bip94_audit = audit_bip94_header_window(
        snapshot["window_headers"],
        genesis_header_80=genesis_bytes,
        retarget_boundary=snapshot.get("latest_retarget_boundary"),
    )
    cf_compat = check_chain_freshness_v2_compatibility(
        snapshot["window_headers"],
        conf_count=7,
        fresh_delta=2,
        tx_locktime=PQSB_LOCKTIME_MIN,
    )
    fee_plan = calculate_withdrawal_fee_and_cpfp_plan(snapshot["recommended_fees_sat_vb"])

    return {
        "schema": "tl-testnet4-readiness-evaluation/v1",
        "allow_public_broadcast": False,
        "public_testnet4_qualified": False,
        "production_qualified": False,
        "bip94_header_audit": bip94_audit,
        "chain_freshness_v2_compatibility": cf_compat,
        "fee_and_cpfp_plan": fee_plan,
    }
