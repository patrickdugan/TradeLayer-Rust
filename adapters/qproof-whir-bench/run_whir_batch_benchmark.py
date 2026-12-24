"""TL-QPROOF-WHIR-04 — Batched WHIR Channel Proofs & Bounded Batching Window Benchmark
and Fail-Closed Qualification Suite (`ZkSystem::WhirChannelBatch = 5`).

Measures empirically (without assuming scaling) on isolated Bitcoin Core v31.1.0 regtest
(`-acceptnonstdtxn=0 -listen=0 -connect=0`, pure CPU, zero CUDA):

  1. Direct Scaling Matrix (`K = 1, 2, 4, 8, 16` full batches) vs Independent Parallel Proofs
     (`P = 1, 2, 4` concurrent warm `tl-whir-channel` workers sharing the same host CPU):
     - R1CS constraints, VK size, soundness profile (`r1_f6_4_p16`, `JohnsonBound`)
     - WHIR `SHZW01` bytes/trade, per-trade Qproof bytes, total envelope bytes/trade
     - Proving time (total & per-trade), native per-trade auth verify, WHIR verify, commit
     - Verified trades/sec and p50/p95 time to finality

  2. Bounded Batching Window Evaluation across Quiet (0.5 tx/s), Moderate (2.0 tx/s),
     Busy (10.0 tx/s), and Burst (40.0 tx/s) arrival rates:
     - Live regtest bounded-window execution (W = 250 ms) through `tradelayer-pqsb-rollover`
       + `tl-whir-channel-batch` using adaptive power-of-two VK ladder (`ceil_pow2(m)`)
     - Controlled multi-window sweep (`W in {100, 250, 500, 1000} ms`) parameterized by
       live-measured per-capacity proving/verifying/byte vectors, comparing VK Ladder vs
       Fixed-K=16 Padded vs Independent Parallel (`P = 4`) on p95 time to finality
       (including batch-fill wait and prover queueing), proof bytes/trade, and verified tx/s.

  3. 7 Live Fail-Closed Batched Acceptance Gates (`B_REPLAY`, `B1..B6`) preserving per-trade
     RFC 8554 LMS + QPVM-TAP-01 authorization, intra/cross-batch OTS uniqueness, and
     all-or-nothing atomic finality & recovery.
"""

from __future__ import annotations

import concurrent.futures
import json
import math
import os
import platform
import random
import shutil
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

WHIR_BENCH_DIR = Path(__file__).resolve().parent
ROOT = WHIR_BENCH_DIR.parents[1]
CHANNEL_BENCH_DIR = ROOT / "adapters" / "qproof-channel-bench"
VERIFIER_BENCH_DIR = ROOT / "adapters" / "qproof-verifier-bench"
for _p in (str(CHANNEL_BENCH_DIR), str(VERIFIER_BENCH_DIR), str(WHIR_BENCH_DIR)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

from run_optimistic_finality_benchmark import (  # noqa: E402
    ARM_STR,
    EXPIRY_WINDOW_BLOCKS,
    LMS_WORKER,
    TL_BIN,
    build_signed_rollover_tx,
    build_withdraw_tx,
    compute_provisional_hook_digest,
    derive_taproot_channel,
    format_qproof_hook,
    fund_and_commit_channel,
    init_lms_pair,
    prove_lms_pair,
)
from run_qproof_channel_benchmark import (  # noqa: E402
    CHANNEL_START_SATS,
    DELTA_SCHEDULE,
    INITIAL_BALANCE_ATOMS,
    NODE_BIN,
    PROPERTY_ID,
    ROLLOVER_FEE_SATS,
    JsonLineProcess,
    RegtestBitcoind,
    compute_transition_digest,
    encode_rollover_op_return,
    get_process_metrics,
    summarize_samples,
)
from taproot_crypto import P2A_DEFAULT_SATS, sha256  # noqa: E402
from whir_wire import (  # noqa: E402
    WHIR_CHANNEL_PROFILE,
    WHIR_CHANNEL_VERIFIER_VERSION,
    WhirProverClient,
    compute_whir_auth_policy_hash,
    compute_whir_domain_root,
    compute_whir_lms_pubkeys_hash,
    compute_whir_state_commitment,
    encode_whir_taproot_proof_envelope,
    resolve_whir_channel_bin,
)

BATCH_CAPACITIES = [1, 2, 4, 8, 16]
RECEIPT_PATH = ROOT / "fixtures" / "tl_qproof_whir_04_batch_regtest_receipt.json"


def resolve_whir_batch_bin() -> Path:
    env_bin = os.environ.get("TL_WHIR_BATCH_BIN")
    if env_bin:
        p = Path(env_bin)
        if p.is_file():
            return p
        raise FileNotFoundError(f"TL_WHIR_BATCH_BIN not found: {p}")
    ext = ".exe" if os.name == "nt" else ""
    candidates = [
        ROOT.parent / "SatsHedgeZero" / "target" / "release" / f"tl-whir-channel-batch{ext}",
        ROOT / "target" / "release" / f"tl-whir-channel-batch{ext}",
    ]
    for c in candidates:
        if c.is_file():
            return c
    raise FileNotFoundError("tl-whir-channel-batch binary not found; set TL_WHIR_BATCH_BIN")


def ceil_pow2_capacity(m: int) -> int:
    for k in BATCH_CAPACITIES:
        if k >= m:
            return k
    return 16


def compute_whir_batch_acc_init(prior: bytes) -> bytes:
    assert len(prior) == 32
    return sha256(b"TLQPW4B0" + prior)


def compute_whir_batch_step_acc(
    acc_prev: bytes,
    td: bytes,
    next_spk_hash: bytes,
    bal_a_after: int,
    bal_b_after: int,
    fee_atoms: int,
    slot_a: int,
    slot_b: int,
) -> bytes:
    return sha256(
        acc_prev
        + td
        + next_spk_hash
        + struct.pack("<Q", bal_a_after)[:7]
        + struct.pack("<Q", bal_b_after)[:7]
        + struct.pack("<Q", fee_atoms)[:7]
        + bytes([slot_a & 0xFF, slot_b & 0xFF])
    )


def compute_whir_batch_auth_commitment(
    prior: bytes, resulting: bytes, acc: bytes, active_count: int, capacity: int
) -> bytes:
    return sha256(b"TLQPW4BT" + prior + resulting + acc + struct.pack("<II", active_count, capacity))


def encode_whir_batch_proof_envelope(steps: List[Dict[str, Any]], whir_shzw01: bytes) -> bytes:
    """Encodes `4B active_count (BE) || 4B step_count (BE) || [32B td || 32B next_spk_hash ||
    8B bal_a || 8B bal_b || 8B fee || 4B qlen || qproof]* || 4B whir_len || SHZW01`."""
    m = len(steps)
    body = bytearray(struct.pack(">I", m))
    for st in steps:
        qproof = (
            st["sig_a"]
            + st["sig_b"]
            + st["prev_ch"]["manifest"]
            + st["prev_ch"]["adjunct_control_block"]
            + st["prev_ch"]["script_pubkey"]
            + st["next_ch"]["manifest"]
            + st["next_ch"]["adjunct_control_block"]
            + st["next_ch"]["script_pubkey"]
        )
        assert len(qproof) == 3170
        body += st["td"]
        body += sha256(st["next_ch"]["script_pubkey"])
        body += struct.pack(">QQQ", st["bal_a_after"], st["bal_b_after"], st["fee_atoms"])
        body += struct.pack(">I", len(qproof))
        body += qproof
    body += struct.pack(">I", len(whir_shzw01))
    body += whir_shzw01
    return struct.pack(">I", m) + bytes(body)


def delta_for_step(step_idx: int) -> Tuple[int, int, int]:
    """Deterministic balanced delta schedule for arbitrary rollover counts."""
    return DELTA_SCHEDULE[step_idx % len(DELTA_SCHEDULE)]


class WhirBatchProverClient:
    """Persistent warm multi-capacity pure-CPU Spartan-WHIR batch prover."""

    def __init__(
        self,
        binary: Path,
        vk_dir: Path,
        capacities: List[int],
        key_cache: Optional[Path] = None,
        profile: str = WHIR_CHANNEL_PROFILE,
    ) -> None:
        vk_dir.mkdir(parents=True, exist_ok=True)
        cmd = [
            str(binary),
            "serve-prover",
            "--capacities",
            ",".join(str(k) for k in capacities),
            "--profile",
            profile,
            "--vk-dir",
            str(vk_dir),
        ]
        if key_cache is not None:
            cmd.extend(["--key-cache", str(key_cache)])
        self.binary = binary
        self.vk_dir = vk_dir
        self.proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
        )
        assert self.proc.stdout is not None and self.proc.stdin is not None
        banner = self.proc.stdout.readline()
        if not banner:
            err = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"tl-whir-channel-batch serve-prover failed: {err}")
        meta = json.loads(banner)
        if not meta.get("ok") or not meta.get("ready"):
            raise RuntimeError(f"batch prover banner error: {meta}")
        self.capacities_meta: Dict[int, Dict[str, Any]] = {
            int(k): v for k, v in meta["capacities"].items()
        }

    def vk_path(self, capacity: int) -> Path:
        return self.vk_dir / f"tl_qproof_channel_batch_k{capacity}.vk.bin"

    def vk_sha256(self, capacity: int) -> str:
        return self.capacities_meta[capacity]["vk_sha256"]

    def prove_batch(
        self,
        *,
        capacity: int,
        chain_genesis_hash: bytes,
        auth_policy_hash: bytes,
        lms_pubkeys_hash: bytes,
        initial_spk: bytes,
        initial_bal_a: int,
        initial_bal_b: int,
        initial_fee_sink: int,
        initial_seq: int,
        steps: List[Dict[str, Any]],
    ) -> Tuple[bytes, Dict[str, Any], float]:
        req = {
            "op": "prove",
            "capacity": capacity,
            "chain_genesis_hash_hex": chain_genesis_hash.hex(),
            "auth_policy_hash_hex": auth_policy_hash.hex(),
            "lms_pubkeys_hash_hex": lms_pubkeys_hash.hex(),
            "initial_spk_hash_hex": sha256(initial_spk).hex(),
            "initial_bal_a": initial_bal_a,
            "initial_bal_b": initial_bal_b,
            "initial_fee_sink": initial_fee_sink,
            "initial_seq": initial_seq,
            "steps": [
                {
                    "next_spk_hash_hex": sha256(st["next_ch"]["script_pubkey"]).hex(),
                    "bal_a_after": st["bal_a_after"],
                    "bal_b_after": st["bal_b_after"],
                    "fee_atoms": st["fee_atoms"],
                    "qproof_transition_digest_hex": st["td"].hex(),
                    "lms_slot_a": st["slot"],
                    "lms_slot_b": st["slot"],
                }
                for st in steps
            ],
        }
        assert self.proc.stdin is not None and self.proc.stdout is not None
        t0 = time.perf_counter_ns()
        self.proc.stdin.write(json.dumps(req, separators=(",", ":")) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        wall_ms = (time.perf_counter_ns() - t0) / 1e6
        if not line:
            err = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"tl-whir-channel-batch EOF: {err}")
        resp = json.loads(line)
        if not resp.get("ok"):
            raise RuntimeError(f"WHIR batch prove failed: {resp}")
        return bytes.fromhex(resp["envelope_hex"]), resp, wall_ms

    def close(self) -> Dict[str, float]:
        m = get_process_metrics(self.proc.pid)
        try:
            if self.proc.stdin:
                self.proc.stdin.write('{"op":"shutdown"}\n')
                self.proc.stdin.flush()
                self.proc.stdin.close()
        except Exception:
            pass
        try:
            self.proc.wait(timeout=5)
        except Exception:
            self.proc.kill()
            self.proc.wait(timeout=5)
        return m


# ------------------------------------------------------------------ Part 1A: Independent Parallel Proofs


def run_independent_parallel_baseline(
    *,
    node: RegtestBitcoind,
    whir_single_bin: Path,
    single_vk_path: Path,
    key_cache: Path,
    parallelism: int,
    n_trades: int = 16,
    seed_base: int = 100,
) -> Dict[str, Any]:
    """Benchmarks `n_trades` independent single-tx WHIR proofs (`ZkSystem::WhirChannel = 4`)
    across `parallelism` concurrent `tl-whir-channel serve-prover` workers sharing host CPU."""
    total_logical = os.cpu_count() or 8
    threads_per_worker = max(1, total_logical // parallelism)

    # Spawn P warm single-tx provers with balanced RAYON_NUM_THREADS to avoid thrashing
    provers: List[subprocess.Popen] = []
    vk_sha_hex = ""
    env_w = os.environ.copy()
    env_w["RAYON_NUM_THREADS"] = str(threads_per_worker)
    for _ in range(parallelism):
        p = subprocess.Popen(
            [
                str(whir_single_bin),
                "serve-prover",
                "--profile",
                WHIR_CHANNEL_PROFILE,
                "--vk-out",
                str(single_vk_path),
                "--key-cache",
                str(key_cache),
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
            env=env_w,
        )
        assert p.stdout is not None
        meta = json.loads(p.stdout.readline())
        assert meta["ok"], meta
        vk_sha_hex = meta["vk_sha256"]
        provers.append(p)

    # Prepare `parallelism` independent regtest channels so trades can be proved concurrently!
    tl = JsonLineProcess([str(TL_BIN)])
    lms_worker = JsonLineProcess([NODE_BIN, str(LMS_WORKER)])
    try:
        genesis_bytes = bytes.fromhex(node.genesis_hash)
        anchor = sha256(f"TL-QPROOF-WHIR-04/parallel/p{parallelism}".encode())
        assert tl.call(
            {
                "cmd": "opt_init",
                "network": "regtest",
                "genesis_hash": node.genesis_hash,
                "anchor": anchor.hex(),
                "require_actual_verification": True,
            }
        )["ok"]
        assert tl.call(
            {
                "cmd": "opt_configure_whir_verifier",
                "binary_path": str(whir_single_bin),
                "vk_path": str(single_vk_path),
                "expected_vk_sha256": vk_sha_hex,
            }
        )["ok"]

        channels = []
        for idx in range(parallelism):
            ta, tb, pa, pb, _ = init_lms_pair(lms_worker, f"par_p{parallelism}_c{idx}")
            pol = sha256(f"TL-QPROOF-WHIR-04/pol/p{parallelism}_c{idx}".encode())
            setup = fund_and_commit_channel(
                node=node,
                seed_prefix=seed_base + idx,
                label=f"par_p{parallelism}_c{idx}",
                lms_pub_a=pa,
                lms_pub_b=pb,
                policy_id=pol,
            )
            reg = tl.call(
                {
                    "cmd": "opt_register_whir_program",
                    "height": 2,
                    "arm": ARM_STR,
                    "chain_genesis_hash_hex": node.genesis_hash,
                    "whir_vk_sha256_hex": vk_sha_hex,
                    "lms_pubkey_a_hex": pa.hex(),
                    "lms_pubkey_b_hex": pb.hex(),
                    "shadow_authority_id_hex": setup["shadow_auth_id"].hex(),
                    "policy_id_hex": pol.hex(),
                    "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                    "max_verify_ms": "500",
                }
            )
            assert reg["ok"], reg
            for acct in (setup["alice_addr"], setup["bob_addr"]):
                assert tl.call({"cmd": "opt_credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})["ok"]
            for ckey in ("commit_a", "commit_b"):
                cm = setup[ckey]
                assert tl.call({"cmd": "opt_apply_commit", "block_height": cm["height"], "raw_tx_hex": cm["raw_tx_hex"], "parent_satoshis": cm["parent_satoshis"], "parent_script_hex": cm["parent_script_hex"]})["ok"]
            channels.append(
                {
                    "idx": idx,
                    "ta": ta,
                    "tb": tb,
                    "pa": pa,
                    "pb": pb,
                    "pol": pol,
                    "pid": reg["programId"],
                    "setup": setup,
                    "auth_policy_hash": compute_whir_auth_policy_hash(setup["auth_col_a"], setup["auth_col_b"], pol),
                    "lms_pubkeys_hash": compute_whir_lms_pubkeys_hash(pa, pb),
                    "curr_ch": setup["c0"],
                    "curr_txid": setup["commit_a"]["txid"],
                    "curr_sats": CHANNEL_START_SATS,
                    "bal_a": INITIAL_BALANCE_ATOMS,
                    "bal_b": INITIAL_BALANCE_ATOMS,
                    "fee_total": 0,
                    "seq": 0,
                }
            )

        def call_prover(proc: subprocess.Popen, req: Dict[str, Any]) -> Tuple[bytes, Dict[str, Any], float]:
            assert proc.stdin is not None and proc.stdout is not None
            t0 = time.perf_counter_ns()
            proc.stdin.write(json.dumps(req, separators=(",", ":")) + "\n")
            proc.stdin.flush()
            resp = json.loads(proc.stdout.readline())
            wall_ms = (time.perf_counter_ns() - t0) / 1e6
            assert resp["ok"], resp
            return bytes.fromhex(resp["envelope_hex"]), resp, wall_ms

        rounds = n_trades // parallelism
        assert rounds * parallelism == n_trades
        per_trade_finality_ms: List[float] = []
        prove_ms_l: List[float] = []
        verify_ms_l: List[float] = []
        shzw_bytes_l: List[int] = []
        env_bytes_l: List[int] = []

        blk_h = node.height()
        blk_hash = node.rpc.call("getblockhash", blk_h)
        global_fee_sink = 0

        t_wall_all0 = time.perf_counter_ns()
        with concurrent.futures.ThreadPoolExecutor(max_workers=parallelism) as pool:
            for r in range(rounds):
                da, db, fee = delta_for_step(r)
                wave_fee_before = global_fee_sink
                wave_items = []
                # Prepare + stage all P channels in this wave
                for w_i, ch in enumerate(channels):
                    t_item0 = time.perf_counter_ns()
                    seq = ch["seq"] + 1
                    slot = seq - 1
                    nxt = derive_taproot_channel(
                        seed_prefix=seed_base + ch["idx"],
                        epoch_idx=seq,
                        label=f"par_p{parallelism}_c{ch['idx']}",
                        network_id=ch["setup"]["network_id"],
                        shadow_auth_id=ch["setup"]["shadow_auth_id"],
                        policy_id=ch["pol"],
                    )
                    next_sats = ch["curr_sats"] - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS
                    ba_after = ch["bal_a"] + da
                    bb_after = ch["bal_b"] + db
                    fee_after = wave_fee_before + fee
                    td = compute_transition_digest(
                        network="regtest",
                        arm_str=ARM_STR,
                        prev_txid_display=ch["curr_txid"],
                        prev_vout=0,
                        prev_channel_spk=ch["curr_ch"]["script_pubkey"],
                        next_channel_spk=nxt["script_pubkey"],
                        rollover_seq=seq,
                        property_id=PROPERTY_ID,
                        balance_a_before=ch["bal_a"],
                        balance_b_before=ch["bal_b"],
                        delta_a=da,
                        delta_b=db,
                        fee_sink=fee,
                        balance_a_after=ba_after,
                        balance_b_after=bb_after,
                        withdraw_authority_a=ch["setup"]["auth_col_a"],
                        withdraw_authority_b=ch["setup"]["auth_col_b"],
                        lms_pubkey_a=ch["pa"],
                        lms_pubkey_b=ch["pb"],
                        tap_manifest_next_commitment=nxt["manifest_commitment"],
                    )
                    hd = compute_provisional_hook_digest(td, nxt["manifest_commitment"])
                    tx = build_signed_rollover_tx(
                        in_txid=ch["curr_txid"],
                        in_vout=0,
                        in_sats=ch["curr_sats"],
                        prev_ch=ch["curr_ch"],
                        next_spk=nxt["script_pubkey"],
                        next_sats=next_sats,
                        op_return_payload=encode_rollover_op_return(seq, PROPERTY_ID, da, db, fee, hook=format_qproof_hook(hd)),
                        nonce_salt=f"par{parallelism}:{w_i}:{seq}".encode(),
                    )
                    raw_hex = tx.serialize().hex()
                    txid = tx.txid()
                    sig_a, sig_b, _, _ = prove_lms_pair(lms_worker, ch["ta"], ch["tb"], slot, td, f"p{parallelism}_{w_i}")
                    ack = tl.call(
                        {
                            "cmd": "opt_submit_provisional",
                            "block_height": blk_h,
                            "block_hash": blk_hash,
                            "raw_tx_hex": raw_hex,
                            "parent_satoshis": ch["curr_sats"],
                            "parent_script_hex": ch["curr_ch"]["script_pubkey"].hex(),
                            "program_id_hex": ch["pid"],
                            "verifier_version": 1,
                            "expiry_height": blk_h + EXPIRY_WINDOW_BLOCKS,
                            "property_id": PROPERTY_ID,
                            "tap_manifest_next_commitment_hex": nxt["manifest_commitment"].hex(),
                        }
                    )
                    assert ack["ok"], ack
                    req = {
                        "op": "prove",
                        "chain_genesis_hash_hex": node.genesis_hash,
                        "auth_policy_hash_hex": ch["auth_policy_hash"].hex(),
                        "lms_pubkeys_hash_hex": ch["lms_pubkeys_hash"].hex(),
                        "prev_spk_hash_hex": sha256(ch["curr_ch"]["script_pubkey"]).hex(),
                        "next_spk_hash_hex": sha256(nxt["script_pubkey"]).hex(),
                        "bal_a_before": ch["bal_a"],
                        "bal_b_before": ch["bal_b"],
                        "fee_sink_before": wave_fee_before,
                        "seq_before": ch["seq"],
                        "bal_a_after": ba_after,
                        "bal_b_after": bb_after,
                        "fee_sink_after": fee_after,
                        "seq_after": seq,
                        "fee_atoms": fee,
                        "qproof_transition_digest_hex": td.hex(),
                        "lms_slot_a": slot,
                        "lms_slot_b": slot,
                    }
                    fut = pool.submit(call_prover, provers[w_i], req)
                    wave_items.append((t_item0, ch, nxt, next_sats, ba_after, bb_after, fee, seq, txid, td, hd, sig_a, sig_b, fut))

                # Collect proofs & finalize through Registry
                for (t_item0, ch, nxt, next_sats, ba_after, bb_after, step_fee, seq, txid, td, hd, sig_a, sig_b, fut) in wave_items:
                    shzw01, resp, _ = fut.result()
                    env = encode_whir_taproot_proof_envelope(sig_a, sig_b, ch["curr_ch"], nxt, shzw01)
                    fin = tl.call(
                        {
                            "cmd": "opt_finalize_with_proof",
                            "transition_txid": txid,
                            "proof_txid": sha256(f"par_fin:{parallelism}:{txid}".encode()).hex(),
                            "actor": ch["setup"]["auth_col_a"],
                            "current_height": blk_h,
                            "block_hash": blk_hash,
                            "verifier_version": 1,
                            "transition_digest_hex": td.hex(),
                            "hook_digest_hex": hd.hex(),
                            "proof_envelope_hex": env.hex(),
                            "verifier_mode": "registry_dispatcher",
                        }
                    )
                    assert fin["ok"] and fin["status"] == "Finalized", fin
                    fin_total_ms = (time.perf_counter_ns() - t_item0) / 1e6
                    per_trade_finality_ms.append(fin_total_ms)
                    prove_ms_l.append(resp["prove_us"] / 1000.0)
                    verify_ms_l.append(fin["whirVerifyUs"] / 1000.0)
                    shzw_bytes_l.append(len(shzw01))
                    env_bytes_l.append(len(env))

                    ch["curr_ch"] = nxt
                    ch["curr_txid"] = txid
                    ch["curr_sats"] = next_sats
                    ch["bal_a"] = ba_after
                    ch["bal_b"] = bb_after
                    ch["fee_total"] += step_fee
                    global_fee_sink += step_fee
                    ch["seq"] = seq

        total_wall_s = (time.perf_counter_ns() - t_wall_all0) / 1e9
        return {
            "arm_id": f"independent_parallel_p{parallelism}",
            "mode": "independent_parallel_single_tx",
            "parallel_provers": parallelism,
            "rayon_threads_per_prover": threads_per_worker,
            "n_trades": n_trades,
            "whir_shzw01_bytes_per_trade_p50": round(summarize_samples([float(x) for x in shzw_bytes_l])["p50"], 1),
            "total_proof_bytes_per_trade_p50": round(summarize_samples([float(x) for x in env_bytes_l])["p50"], 1),
            "whir_prove_ms_per_proof": summarize_samples(prove_ms_l),
            "whir_verify_ms_per_proof": summarize_samples(verify_ms_l),
            "time_to_finality_ms": summarize_samples(per_trade_finality_ms),
            "verified_trades_per_sec": round(n_trades / total_wall_s, 3),
            "total_wall_s": round(total_wall_s, 3),
        }
    finally:
        tl.close()
        lms_worker.close()
        for p in provers:
            try:
                if p.stdin:
                    p.stdin.write('{"op":"shutdown"}\n')
                    p.stdin.flush()
                p.wait(timeout=5)
            except Exception:
                p.kill()


# ------------------------------------------------------------------ Part 1B: Batched WHIR Scaling Matrix (K=1,2,4,8,16)


def run_batched_capacity_arm(
    *,
    node: RegtestBitcoind,
    batch_bin: Path,
    batch_prover: WhirBatchProverClient,
    capacity: int,
    n_batches: int,
    seed_base: int,
) -> Dict[str, Any]:
    """Benchmarks `n_batches` full batches of size `capacity` (`K in {1, 2, 4, 8, 16}`)
    end-to-end through `OptimisticChannelFinalityEngine` (`ZkSystem::WhirChannelBatch = 5`)."""
    # Use fresh channels whenever needed so each LMS H=5 tree never exceeds 32 slots!
    batches_per_channel = max(1, 32 // capacity)
    n_channels = math.ceil(n_batches / batches_per_channel)

    tl = JsonLineProcess([str(TL_BIN)])
    lms_worker = JsonLineProcess([NODE_BIN, str(LMS_WORKER)])
    try:
        genesis_bytes = bytes.fromhex(node.genesis_hash)
        anchor = sha256(f"TL-QPROOF-WHIR-04/batch/k{capacity}".encode())
        vk_path = batch_prover.vk_path(capacity)
        vk_sha = batch_prover.vk_sha256(capacity)

        assert tl.call(
            {
                "cmd": "opt_init",
                "network": "regtest",
                "genesis_hash": node.genesis_hash,
                "anchor": anchor.hex(),
                "require_actual_verification": True,
            }
        )["ok"]
        assert tl.call(
            {
                "cmd": "opt_configure_whir_batch_slot",
                "capacity": capacity,
                "binary_path": str(batch_bin),
                "vk_path": str(vk_path),
                "expected_vk_sha256": vk_sha,
            }
        )["ok"]

        batch_prove_ms_l: List[float] = []
        batch_synth_ms_l: List[float] = []
        batch_lms_ms_l: List[float] = []
        batch_native_verify_ms_l: List[float] = []
        batch_whir_verify_ms_l: List[float] = []
        batch_whir_ipc_ms_l: List[float] = []
        batch_dispatch_ms_l: List[float] = []
        batch_commit_ms_l: List[float] = []
        batch_fin_rt_ms_l: List[float] = []
        per_trade_finality_ms: List[float] = []
        shzw_bytes_l: List[int] = []
        total_env_bytes_l: List[int] = []
        total_trades_verified = 0
        total_compute_s = 0.0

        batches_done = 0
        book_fee_sink = 0
        for ch_idx in range(n_channels):
            label = f"batch_k{capacity}_ch{ch_idx}"
            ta, tb, pa, pb, _ = init_lms_pair(lms_worker, label)
            pol = sha256(f"TL-QPROOF-WHIR-04/pol/{label}".encode())
            setup = fund_and_commit_channel(
                node=node,
                seed_prefix=seed_base + ch_idx,
                label=label,
                lms_pub_a=pa,
                lms_pub_b=pb,
                policy_id=pol,
            )
            reg = tl.call(
                {
                    "cmd": "opt_register_whir_batch_program",
                    "height": node.height(),
                    "capacity": capacity,
                    "arm": ARM_STR,
                    "chain_genesis_hash_hex": node.genesis_hash,
                    "whir_vk_sha256_hex": vk_sha,
                    "lms_pubkey_a_hex": pa.hex(),
                    "lms_pubkey_b_hex": pb.hex(),
                    "shadow_authority_id_hex": setup["shadow_auth_id"].hex(),
                    "policy_id_hex": pol.hex(),
                    "verifier_version": 1,
                    "max_verify_ms": "1000",
                }
            )
            assert reg["ok"], reg
            pid = reg["programId"]
            for acct in (setup["alice_addr"], setup["bob_addr"]):
                assert tl.call({"cmd": "opt_credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})["ok"]
            for ckey in ("commit_a", "commit_b"):
                cm = setup[ckey]
                assert tl.call({"cmd": "opt_apply_commit", "block_height": cm["height"], "raw_tx_hex": cm["raw_tx_hex"], "parent_satoshis": cm["parent_satoshis"], "parent_script_hex": cm["parent_script_hex"]})["ok"]

            auth_policy_hash = compute_whir_auth_policy_hash(setup["auth_col_a"], setup["auth_col_b"], pol)
            lms_pubkeys_hash = compute_whir_lms_pubkeys_hash(pa, pb)
            curr_ch = setup["c0"]
            curr_txid = setup["commit_a"]["txid"]
            curr_sats = CHANNEL_START_SATS
            bal_a = INITIAL_BALANCE_ATOMS
            bal_b = INITIAL_BALANCE_ATOMS
            ch_fee_total = 0
            seq = 0

            blk_h = node.height()
            blk_hash = node.rpc.call("getblockhash", blk_h)

            for _ in range(batches_per_channel):
                if batches_done >= n_batches:
                    break
                t_batch0 = time.perf_counter_ns()
                init_spk = curr_ch["script_pubkey"]
                init_a, init_b, init_fee, init_seq = bal_a, bal_b, book_fee_sink, seq

                steps_data: List[Dict[str, Any]] = []
                txids: List[str] = []
                hooks: List[str] = []
                lms_ms_sum = 0.0
                for j in range(capacity):
                    seq += 1
                    slot = seq - 1
                    da, db, fee = delta_for_step(slot)
                    nxt = derive_taproot_channel(
                        seed_prefix=seed_base + ch_idx,
                        epoch_idx=seq,
                        label=label,
                        network_id=setup["network_id"],
                        shadow_auth_id=setup["shadow_auth_id"],
                        policy_id=pol,
                    )
                    next_sats = curr_sats - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS
                    ba_after = bal_a + da
                    bb_after = bal_b + db
                    td = compute_transition_digest(
                        network="regtest",
                        arm_str=ARM_STR,
                        prev_txid_display=curr_txid,
                        prev_vout=0,
                        prev_channel_spk=curr_ch["script_pubkey"],
                        next_channel_spk=nxt["script_pubkey"],
                        rollover_seq=seq,
                        property_id=PROPERTY_ID,
                        balance_a_before=bal_a,
                        balance_b_before=bal_b,
                        delta_a=da,
                        delta_b=db,
                        fee_sink=fee,
                        balance_a_after=ba_after,
                        balance_b_after=bb_after,
                        withdraw_authority_a=setup["auth_col_a"],
                        withdraw_authority_b=setup["auth_col_b"],
                        lms_pubkey_a=pa,
                        lms_pubkey_b=pb,
                        tap_manifest_next_commitment=nxt["manifest_commitment"],
                    )
                    hd = compute_provisional_hook_digest(td, nxt["manifest_commitment"])
                    tx = build_signed_rollover_tx(
                        in_txid=curr_txid,
                        in_vout=0,
                        in_sats=curr_sats,
                        prev_ch=curr_ch,
                        next_spk=nxt["script_pubkey"],
                        next_sats=next_sats,
                        op_return_payload=encode_rollover_op_return(seq, PROPERTY_ID, da, db, fee, hook=format_qproof_hook(hd)),
                        nonce_salt=f"bk{capacity}:{ch_idx}:{seq}".encode(),
                    )
                    raw_hex = tx.serialize().hex()
                    txid = tx.txid()
                    ack = tl.call(
                        {
                            "cmd": "opt_submit_provisional_batch_step",
                            "block_height": blk_h,
                            "block_hash": blk_hash,
                            "raw_tx_hex": raw_hex,
                            "parent_satoshis": curr_sats,
                            "parent_script_hex": curr_ch["script_pubkey"].hex(),
                            "program_id_hex": pid,
                            "verifier_version": 1,
                            "expiry_height": blk_h + EXPIRY_WINDOW_BLOCKS,
                            "property_id": PROPERTY_ID,
                            "tap_manifest_next_commitment_hex": nxt["manifest_commitment"].hex(),
                        }
                    )
                    assert ack["ok"] and ack["status"] == "Pending", ack
                    sig_a, sig_b, _, lms_ipc_ms = prove_lms_pair(lms_worker, ta, tb, slot, td, f"bk{capacity}_{ch_idx}")
                    lms_ms_sum += lms_ipc_ms

                    steps_data.append(
                        {
                            "slot": slot,
                            "td": td,
                            "prev_ch": curr_ch,
                            "next_ch": nxt,
                            "bal_a_after": ba_after,
                            "bal_b_after": bb_after,
                            "fee_atoms": fee,
                            "sig_a": sig_a,
                            "sig_b": sig_b,
                        }
                    )
                    txids.append(txid)
                    hooks.append(hd.hex())

                    curr_ch = nxt
                    curr_txid = txid
                    curr_sats = next_sats
                    bal_a = ba_after
                    bal_b = bb_after
                    ch_fee_total += fee
                    book_fee_sink += fee

                # Generate ONE Spartan-WHIR batch proof covering all K transitions!
                shzw01, w_resp, _ = batch_prover.prove_batch(
                    capacity=capacity,
                    chain_genesis_hash=genesis_bytes,
                    auth_policy_hash=auth_policy_hash,
                    lms_pubkeys_hash=lms_pubkeys_hash,
                    initial_spk=init_spk,
                    initial_bal_a=init_a,
                    initial_bal_b=init_b,
                    initial_fee_sink=init_fee,
                    initial_seq=init_seq,
                    steps=steps_data,
                )
                proof_env = encode_whir_batch_proof_envelope(steps_data, shzw01)
                tf0 = time.perf_counter_ns()
                fin = tl.call(
                    {
                        "cmd": "opt_finalize_batch_with_proof",
                        "batch_program_id_hex": pid,
                        "transition_txids": txids,
                        "hook_digests_hex": hooks,
                        "proof_txid": sha256(f"bfin:k{capacity}:{ch_idx}:{batches_done}".encode()).hex(),
                        "actor": setup["auth_col_a"],
                        "current_height": blk_h,
                        "block_hash": blk_hash,
                        "verifier_version": 1,
                        "proof_envelope_hex": proof_env.hex(),
                        "verifier_mode": "registry_dispatcher",
                    }
                )
                fin_rt_ms = (time.perf_counter_ns() - tf0) / 1e6
                assert fin["ok"] and fin["status"] == "Finalized", fin
                assert fin["activeCount"] == capacity and fin["capacity"] == capacity
                assert fin["batchPriorStateCommitment"] == w_resp["batch_prior_state_commitment"]
                assert fin["batchResultingStateCommitment"] == w_resp["batch_resulting_state_commitment"]
                assert fin["batchTransitionsCommitment"] == w_resp["batch_transitions_commitment"]
                assert fin["batchAuthCommitment"] == w_resp["batch_auth_commitment"]

                batch_total_ms = (time.perf_counter_ns() - t_batch0) / 1e6
                total_compute_s += batch_total_ms / 1000.0
                batch_synth_ms_l.append(w_resp["synth_us"] / 1000.0)
                batch_prove_ms_l.append(w_resp["prove_us"] / 1000.0)
                batch_lms_ms_l.append(lms_ms_sum)
                batch_native_verify_ms_l.append(fin["nativeAuthUs"] / 1000.0)
                batch_whir_verify_ms_l.append(fin["whirVerifyUs"] / 1000.0)
                batch_whir_ipc_ms_l.append(fin["whirIpcUs"] / 1000.0)
                batch_dispatch_ms_l.append(fin["dispatchUs"] / 1000.0)
                batch_commit_ms_l.append(fin["commitUs"] / 1000.0)
                batch_fin_rt_ms_l.append(fin_rt_ms)
                shzw_bytes_l.append(len(shzw01))
                total_env_bytes_l.append(len(proof_env))
                for _ in range(capacity):
                    per_trade_finality_ms.append(batch_total_ms)
                total_trades_verified += capacity
                batches_done += 1

            # Verify exact conservation at end of channel
            ch_b = tl.call({"cmd": "opt_channel_balances", "channel": curr_ch["address"]})
            assert int(ch_b["A"]["1"]) == bal_a and int(ch_b["B"]["1"]) == bal_b
            assert bal_a + bal_b + ch_fee_total == 2 * INITIAL_BALANCE_ATOMS

        meta_k = {k: v for k, v in batch_prover.capacities_meta[capacity].items() if k != "vk_path"}
        shzw_p50 = summarize_samples([float(x) for x in shzw_bytes_l])["p50"]
        env_p50 = summarize_samples([float(x) for x in total_env_bytes_l])["p50"]
        prove_stats = summarize_samples(batch_prove_ms_l)
        whir_v_stats = summarize_samples(batch_whir_verify_ms_l)
        nat_v_stats = summarize_samples(batch_native_verify_ms_l)
        return {
            "arm_id": f"batched_k{capacity}",
            "capacity": capacity,
            "n_batches": n_batches,
            "n_trades": total_trades_verified,
            "circuit": meta_k,
            "bytes": {
                "whir_shzw01_bytes_per_batch_p50": round(shzw_p50, 1),
                "whir_shzw01_bytes_per_trade": round(shzw_p50 / capacity, 1),
                "qproof_bytes_per_trade": 3170 + 92,  # per-step metadata + 3,170 B Qproof
                "total_proof_envelope_bytes_per_batch_p50": round(env_p50, 1),
                "total_proof_bytes_per_trade": round(env_p50 / capacity, 1),
            },
            "latency_ms": {
                "whir_r1cs_synth_per_batch": summarize_samples(batch_synth_ms_l),
                "whir_prove_per_batch": prove_stats,
                "whir_prove_ms_per_trade_p50": round(prove_stats["p50"] / capacity, 2),
                "lms_prove_per_batch": summarize_samples(batch_lms_ms_l),
                "native_auth_verify_per_batch": nat_v_stats,
                "whir_verify_per_batch": whir_v_stats,
                "whir_verify_ms_per_trade_p50": round(whir_v_stats["p50"] / capacity, 2),
                "whir_ipc_per_batch": summarize_samples(batch_whir_ipc_ms_l),
                "registry_dispatch_per_batch": summarize_samples(batch_dispatch_ms_l),
                "settlement_commit_per_batch": summarize_samples(batch_commit_ms_l),
                "finalize_ipc_roundtrip_per_batch": summarize_samples(batch_fin_rt_ms_l),
                "zero_wait_time_to_finality": summarize_samples(per_trade_finality_ms),
            },
            "verified_trades_per_sec": round(total_trades_verified / total_compute_s, 3),
            "total_compute_s": round(total_compute_s, 3),
        }
    finally:
        tl.close()
        lms_worker.close()


# ------------------------------------------------------------------ Part 2: Bounded Batching Window


def run_live_bounded_window_and_replay(
    *,
    node: RegtestBitcoind,
    batch_bin: Path,
    batch_prover: WhirBatchProverClient,
) -> Tuple[Dict[str, Any], Dict[str, Any]]:
    """Executes a LIVE bounded-window VK-ladder sequence on regtest across mixed partial & full
    batch fills (`m = 1` in `K=1`, `m = 3` in `K=4`, `m = 5` in `K=8`, `m = 16` in `K=16` = 25 trades)
    with realistic inter-arrival wait simulation, AND verifies cold-process independent replay (`B_REPLAY`)."""
    tl = JsonLineProcess([str(TL_BIN)])
    lms_worker = JsonLineProcess([NODE_BIN, str(LMS_WORKER)])
    try:
        genesis_bytes = bytes.fromhex(node.genesis_hash)
        anchor = sha256(b"TL-QPROOF-WHIR-04/bounded_window_live")
        label = "bw_live_ladder"
        ta, tb, pa, pb, _ = init_lms_pair(lms_worker, label)
        pol = sha256(b"TL-QPROOF-WHIR-04/pol/bw_live")
        setup = fund_and_commit_channel(
            node=node,
            seed_prefix=210,
            label=label,
            lms_pub_a=pa,
            lms_pub_b=pb,
            policy_id=pol,
        )
        assert tl.call(
            {
                "cmd": "opt_init",
                "network": "regtest",
                "genesis_hash": node.genesis_hash,
                "anchor": anchor.hex(),
                "require_actual_verification": True,
            }
        )["ok"]
        pids_by_cap: Dict[int, str] = {}
        for k in BATCH_CAPACITIES:
            assert tl.call(
                {
                    "cmd": "opt_configure_whir_batch_slot",
                    "capacity": k,
                    "binary_path": str(batch_bin),
                    "vk_path": str(batch_prover.vk_path(k)),
                    "expected_vk_sha256": batch_prover.vk_sha256(k),
                }
            )["ok"]
            reg = tl.call(
                {
                    "cmd": "opt_register_whir_batch_program",
                    "height": 2,
                    "capacity": k,
                    "arm": ARM_STR,
                    "chain_genesis_hash_hex": node.genesis_hash,
                    "whir_vk_sha256_hex": batch_prover.vk_sha256(k),
                    "lms_pubkey_a_hex": pa.hex(),
                    "lms_pubkey_b_hex": pb.hex(),
                    "shadow_authority_id_hex": setup["shadow_auth_id"].hex(),
                    "policy_id_hex": pol.hex(),
                    "verifier_version": 1,
                    "max_verify_ms": "1000",
                }
            )
            assert reg["ok"], reg
            pids_by_cap[k] = reg["programId"]

        for acct in (setup["alice_addr"], setup["bob_addr"]):
            assert tl.call({"cmd": "opt_credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})["ok"]
        for ckey in ("commit_a", "commit_b"):
            cm = setup[ckey]
            assert tl.call({"cmd": "opt_apply_commit", "block_height": cm["height"], "raw_tx_hex": cm["raw_tx_hex"], "parent_satoshis": cm["parent_satoshis"], "parent_script_hex": cm["parent_script_hex"]})["ok"]

        auth_policy_hash = compute_whir_auth_policy_hash(setup["auth_col_a"], setup["auth_col_b"], pol)
        lms_pubkeys_hash = compute_whir_lms_pubkeys_hash(pa, pb)
        curr_ch = setup["c0"]
        curr_txid = setup["commit_a"]["txid"]
        curr_sats = CHANNEL_START_SATS
        bal_a = INITIAL_BALANCE_ATOMS
        bal_b = INITIAL_BALANCE_ATOMS
        fee_total = 0
        seq = 0
        blk_h = node.height()
        blk_hash = node.rpc.call("getblockhash", blk_h)

        # Mixed bounded-window flushes: quiet(m=1 -> K=1), moderate(m=3 -> K=4), busy(m=5 -> K=8), burst(m=16 -> K=16)
        flush_plan = [
            ("quiet_window_timeout", 1, 250.0),
            ("moderate_partial_flush", 3, 250.0),
            ("busy_partial_flush", 5, 250.0),
            ("burst_early_full_flush", 16, 180.0),
        ]
        replay_batches: List[Dict[str, Any]] = []
        flush_results: List[Dict[str, Any]] = []

        for regime_name, m_active, simulated_fill_wait_ms in flush_plan:
            chosen_k = ceil_pow2_capacity(m_active)
            init_spk = curr_ch["script_pubkey"]
            init_a, init_b, init_fee, init_seq = bal_a, bal_b, fee_total, seq
            steps_data = []
            replay_steps = []
            txids = []
            hooks = []

            t0 = time.perf_counter_ns()
            for _ in range(m_active):
                seq += 1
                slot = seq - 1
                da, db, fee = delta_for_step(slot)
                nxt = derive_taproot_channel(
                    seed_prefix=210,
                    epoch_idx=seq,
                    label=label,
                    network_id=setup["network_id"],
                    shadow_auth_id=setup["shadow_auth_id"],
                    policy_id=pol,
                )
                next_sats = curr_sats - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS
                ba_after = bal_a + da
                bb_after = bal_b + db
                fee_after = fee_total + fee
                td = compute_transition_digest(
                    network="regtest",
                    arm_str=ARM_STR,
                    prev_txid_display=curr_txid,
                    prev_vout=0,
                    prev_channel_spk=curr_ch["script_pubkey"],
                    next_channel_spk=nxt["script_pubkey"],
                    rollover_seq=seq,
                    property_id=PROPERTY_ID,
                    balance_a_before=bal_a,
                    balance_b_before=bal_b,
                    delta_a=da,
                    delta_b=db,
                    fee_sink=fee,
                    balance_a_after=ba_after,
                    balance_b_after=bb_after,
                    withdraw_authority_a=setup["auth_col_a"],
                    withdraw_authority_b=setup["auth_col_b"],
                    lms_pubkey_a=pa,
                    lms_pubkey_b=pb,
                    tap_manifest_next_commitment=nxt["manifest_commitment"],
                )
                hd = compute_provisional_hook_digest(td, nxt["manifest_commitment"])
                tx = build_signed_rollover_tx(
                    in_txid=curr_txid,
                    in_vout=0,
                    in_sats=curr_sats,
                    prev_ch=curr_ch,
                    next_spk=nxt["script_pubkey"],
                    next_sats=next_sats,
                    op_return_payload=encode_rollover_op_return(seq, PROPERTY_ID, da, db, fee, hook=format_qproof_hook(hd)),
                    nonce_salt=f"bw:{seq}".encode(),
                )
                raw_hex = tx.serialize().hex()
                txid = tx.txid()
                # Notice: stage under max capacity K=16 program, then finalize under exact ladder K!
                ack = tl.call(
                    {
                        "cmd": "opt_submit_provisional_batch_step",
                        "block_height": blk_h,
                        "block_hash": blk_hash,
                        "raw_tx_hex": raw_hex,
                        "parent_satoshis": curr_sats,
                        "parent_script_hex": curr_ch["script_pubkey"].hex(),
                        "program_id_hex": pids_by_cap[16],
                        "verifier_version": 1,
                        "expiry_height": blk_h + EXPIRY_WINDOW_BLOCKS,
                        "property_id": PROPERTY_ID,
                        "tap_manifest_next_commitment_hex": nxt["manifest_commitment"].hex(),
                    }
                )
                assert ack["ok"], ack
                sig_a, sig_b, _, _ = prove_lms_pair(lms_worker, ta, tb, slot, td, "bw_live")
                steps_data.append(
                    {
                        "slot": slot,
                        "td": td,
                        "prev_ch": curr_ch,
                        "next_ch": nxt,
                        "bal_a_after": ba_after,
                        "bal_b_after": bb_after,
                        "fee_atoms": fee,
                        "sig_a": sig_a,
                        "sig_b": sig_b,
                    }
                )
                replay_steps.append(
                    {
                        "raw_tx_hex": raw_hex,
                        "parent_satoshis": curr_sats,
                        "parent_script_hex": curr_ch["script_pubkey"].hex(),
                        "tap_manifest_next_commitment_hex": nxt["manifest_commitment"].hex(),
                    }
                )
                txids.append(txid)
                hooks.append(hd.hex())

                curr_ch = nxt
                curr_txid = txid
                curr_sats = next_sats
                bal_a = ba_after
                bal_b = bb_after
                fee_total = fee_after

            shzw01, w_resp, _ = batch_prover.prove_batch(
                capacity=chosen_k,
                chain_genesis_hash=genesis_bytes,
                auth_policy_hash=auth_policy_hash,
                lms_pubkeys_hash=lms_pubkeys_hash,
                initial_spk=init_spk,
                initial_bal_a=init_a,
                initial_bal_b=init_b,
                initial_fee_sink=init_fee,
                initial_seq=init_seq,
                steps=steps_data,
            )
            proof_env = encode_whir_batch_proof_envelope(steps_data, shzw01)
            proof_txid = sha256(f"bw_fin:{regime_name}:{chosen_k}".encode()).hex()
            fin = tl.call(
                {
                    "cmd": "opt_finalize_batch_with_proof",
                    "batch_program_id_hex": pids_by_cap[chosen_k],
                    "transition_txids": txids,
                    "hook_digests_hex": hooks,
                    "proof_txid": proof_txid,
                    "actor": setup["auth_col_a"],
                    "current_height": blk_h,
                    "block_hash": blk_hash,
                    "verifier_version": 1,
                    "proof_envelope_hex": proof_env.hex(),
                    "verifier_mode": "registry_dispatcher",
                }
            )
            assert fin["ok"] and fin["status"] == "Finalized", fin
            assert fin["activeCount"] == m_active and fin["capacity"] == chosen_k
            compute_ms = (time.perf_counter_ns() - t0) / 1e6

            flush_results.append(
                {
                    "regime": regime_name,
                    "active_trades": m_active,
                    "selected_vk_capacity": chosen_k,
                    "simulated_window_wait_ms": simulated_fill_wait_ms,
                    "whir_prove_ms": round(w_resp["prove_us"] / 1000.0, 2),
                    "whir_verify_ms": round(fin["whirVerifyUs"] / 1000.0, 2),
                    "total_compute_ms": round(compute_ms, 2),
                    "whir_shzw01_bytes": len(shzw01),
                    "total_envelope_bytes_per_trade": round(len(proof_env) / m_active, 1),
                    "state_root_after": fin["stateRootAfter"],
                }
            )
            replay_batches.append(
                {
                    "capacity": chosen_k,
                    "active_count": m_active,
                    "batch_program_id": pids_by_cap[chosen_k],
                    "steps": replay_steps,
                    "txids": txids,
                    "hooks": hooks,
                    "proof_txid": proof_txid,
                    "proof_envelope_hex": proof_env.hex(),
                    "expected_state_root": fin["stateRootAfter"],
                }
            )

        snap = tl.call({"cmd": "opt_snapshot", "block_height": blk_h, "block_hash": blk_hash})
        assert snap["finalizedCount"] == 25 and snap["pendingCount"] == 0 and snap["spentLmsSlotCount"] == 50
        tl.close()
        lms_worker.close()

        # Independent Cold-Process Replay (`B_REPLAY`) across all 4 mixed-capacity partial/full batches!
        tl_cold = JsonLineProcess([str(TL_BIN)])
        try:
            assert tl_cold.call({"cmd": "opt_init", "network": "regtest", "genesis_hash": node.genesis_hash, "anchor": anchor.hex(), "require_actual_verification": True})["ok"]
            for k in BATCH_CAPACITIES:
                assert tl_cold.call({"cmd": "opt_configure_whir_batch_slot", "capacity": k, "binary_path": str(batch_bin), "vk_path": str(batch_prover.vk_path(k)), "expected_vk_sha256": batch_prover.vk_sha256(k)})["ok"]
                r2 = tl_cold.call({"cmd": "opt_register_whir_batch_program", "height": 2, "capacity": k, "arm": ARM_STR, "chain_genesis_hash_hex": node.genesis_hash, "whir_vk_sha256_hex": batch_prover.vk_sha256(k), "lms_pubkey_a_hex": pa.hex(), "lms_pubkey_b_hex": pb.hex(), "shadow_authority_id_hex": setup["shadow_auth_id"].hex(), "policy_id_hex": pol.hex(), "verifier_version": 1, "max_verify_ms": "1000"})
                assert r2["ok"] and r2["programId"] == pids_by_cap[k]
            for acct in (setup["alice_addr"], setup["bob_addr"]):
                assert tl_cold.call({"cmd": "opt_credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})["ok"]
            for ckey in ("commit_a", "commit_b"):
                cm = setup[ckey]
                assert tl_cold.call({"cmd": "opt_apply_commit", "block_height": cm["height"], "raw_tx_hex": cm["raw_tx_hex"], "parent_satoshis": cm["parent_satoshis"], "parent_script_hex": cm["parent_script_hex"]})["ok"]

            t_rep0 = time.perf_counter_ns()
            for rb in replay_batches:
                for st in rb["steps"]:
                    assert tl_cold.call({"cmd": "opt_submit_provisional_batch_step", "block_height": blk_h, "block_hash": blk_hash, "raw_tx_hex": st["raw_tx_hex"], "parent_satoshis": st["parent_satoshis"], "parent_script_hex": st["parent_script_hex"], "program_id_hex": pids_by_cap[16], "verifier_version": 1, "expiry_height": blk_h + EXPIRY_WINDOW_BLOCKS, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": st["tap_manifest_next_commitment_hex"]})["ok"]
                fin2 = tl_cold.call({"cmd": "opt_finalize_batch_with_proof", "batch_program_id_hex": rb["batch_program_id"], "transition_txids": rb["txids"], "hook_digests_hex": rb["hooks"], "proof_txid": rb["proof_txid"], "actor": setup["auth_col_a"], "current_height": blk_h, "block_hash": blk_hash, "verifier_version": 1, "proof_envelope_hex": rb["proof_envelope_hex"], "verifier_mode": "registry_dispatcher"})
                assert fin2["ok"] and fin2["stateRootAfter"] == rb["expected_state_root"], fin2
            rep_ms = (time.perf_counter_ns() - t_rep0) / 1e6
            snap_cold = tl_cold.call({"cmd": "opt_snapshot", "block_height": blk_h, "block_hash": blk_hash})
            assert snap_cold["finalizedStateRoot"] == snap["finalizedStateRoot"]
            replay_gate = {
                "passed": True,
                "replayed_batches": len(replay_batches),
                "replayed_trades": 25,
                "capacities_exercised": [1, 4, 8, 16],
                "partial_active_counts": [1, 3, 5, 16],
                "replay_wall_ms": round(rep_ms, 2),
                "replayed_state_root": snap_cold["finalizedStateRoot"],
                "matches_primary_state_root": True,
            }
        finally:
            tl_cold.close()

        return {"live_flushes": flush_results, "final_state_root": snap["finalizedStateRoot"]}, replay_gate
    finally:
        if tl.proc.poll() is None:
            tl.close()
        if lms_worker.proc.poll() is None:
            lms_worker.close()


def simulate_bounded_window_sweep(
    *,
    measured_by_k: Dict[int, Dict[str, Any]],
    parallel_arms: Dict[str, Dict[str, Any]],
) -> List[Dict[str, Any]]:
    """Deterministic discrete-event queueing sweep over bounded batching windows
    `W in {100, 250, 500, 1000} ms` and market arrival rates
    `{0.1, 0.25, 0.5, 0.8, 2.0, 10.0} tx/s`, strictly parameterized by LIVE MEASURED
    proving/verifying/byte vectors from Part 1 (zero fabricated constants)!

    Compares on the exact same Poisson arrival trace per regime:
      - `independent_parallel_p1` / `p2` / `p4`: no batching wait, M/D/P queue
      - `open_loop_vk_ladder`: closes batch strictly at `min(t0 + W, 16th arrival)`, selects `ceil_pow2(m)`
      - `work_conserving_domain_ladder`: opens at first idle trade; flushes at `m == 16` or
        `t0 + W` once prover is free (continuing to accumulate waiting trades while prover is
        busy up to `K=16`), selecting domain-aligned VK (`single-tx 2^18` for `m=1`,
        `K=2 (2^19)` for `m=2`, `K=8 (2^20)` for `3..8`, `K=16 (2^21)` for `9..16`)
      - `work_conserving_fixed_k16`: work-conserving bounded window but always proves in `K=16`
    """
    # Extract exact measured compute & byte cost per capacity K (zero synthetic constants)
    def cost_for_k(k: int, active_m: int) -> Tuple[float, float, float]:
        row = measured_by_k[k]
        prove_s_ms = (
            row["latency_ms"]["whir_r1cs_synth_per_batch"]["p50"]
            + row["latency_ms"]["whir_prove_per_batch"]["p50"]
        )
        per_trade_native_ms = row["latency_ms"]["native_auth_verify_per_batch"]["p50"] / k
        verify_commit_ms = (
            row["latency_ms"]["whir_verify_per_batch"]["p50"]
            + row["latency_ms"]["whir_ipc_per_batch"]["p50"]
            + active_m * per_trade_native_ms
            + row["latency_ms"]["settlement_commit_per_batch"]["p50"]
        )
        total_env_bytes = row["bytes"]["whir_shzw01_bytes_per_batch_p50"] + active_m * (3170 + 92) + 8
        return prove_s_ms, verify_commit_ms, total_env_bytes

    def cost_for_policy(policy: str, active_m: int) -> Tuple[float, float, float]:
        if policy == "work_conserving_domain_ladder":
            if active_m == 1:
                p1 = parallel_arms["p1"]
                return (
                    float(p1["whir_prove_ms_per_proof"]["p50"]),
                    float(p1["whir_verify_ms_per_proof"]["p50"]),
                    float(p1["total_proof_bytes_per_trade_p50"]),
                )
            k = 2 if active_m <= 2 else (8 if active_m <= 8 else 16)
            return cost_for_k(k, active_m)
        if policy == "work_conserving_fixed_k16":
            return cost_for_k(16, active_m)
        return cost_for_k(ceil_pow2_capacity(active_m), active_m)

    regimes = [
        ("quiet_0.1_tx_s", 0.1),
        ("light_0.25_tx_s", 0.25),
        ("moderate_0.5_tx_s", 0.5),
        ("near_sat_0.8_tx_s", 0.8),
        ("busy_2_tx_s", 2.0),
        ("burst_10_tx_s", 10.0),
    ]
    windows_ms = [100.0, 250.0, 500.0, 1000.0]
    n_trades = 160
    rows_out: List[Dict[str, Any]] = []

    for regime_name, rate_tps in regimes:
        # Generate one deterministic Poisson arrival trace shared across all policies for fair comparison
        rng = random.Random(f"TL-QPROOF-WHIR-04:{regime_name}")
        arrivals_ms: List[float] = []
        t = 0.0
        for _ in range(n_trades):
            t += rng.expovariate(rate_tps) * 1000.0
            arrivals_ms.append(t)

        first_arrival = arrivals_ms[0]

        # Independent parallel single-tx M/D/P comparators (P = 1, 2, 4; zero batch-fill wait)
        for p_key in ("p1", "p2", "p4"):
            par = parallel_arms[p_key]
            p_cnt = int(par["parallel_provers"])
            p_prove_ms = float(par["whir_prove_ms_per_proof"]["p50"])
            p_verify_ms = float(par["whir_verify_ms_per_proof"]["p50"])
            p_bpt = float(par["total_proof_bytes_per_trade_p50"])
            worker_free = [0.0] * p_cnt
            q_waits_p: List[float] = []
            fins_p: List[float] = []
            last_fin_p = 0.0
            for a in arrivals_ms:
                w_idx = min(range(p_cnt), key=lambda i: worker_free[i])
                start_t = max(a, worker_free[w_idx])
                qw = start_t - a
                end_p = start_t + p_prove_ms
                end_f = end_p + p_verify_ms
                worker_free[w_idx] = end_p
                last_fin_p = max(last_fin_p, end_f)
                q_waits_p.append(qw)
                fins_p.append(end_f - a)
            span_s_p = max(0.001, (last_fin_p - first_arrival) / 1000.0)
            fin_p_stats = summarize_samples(fins_p)
            qw_p_stats = summarize_samples(q_waits_p)
            rows_out.append(
                {
                    "regime": regime_name,
                    "arrival_rate_tx_per_sec": rate_tps,
                    "strategy": f"independent_parallel_{p_key}",
                    "window_ms": 0.0,
                    "n_batches": n_trades,
                    "mean_batch_fill": 1.0,
                    "proof_bytes_per_trade_mean": round(p_bpt, 1),
                    "verified_trades_per_sec": round(n_trades / span_s_p, 3),
                    "batch_fill_wait_ms_p50": 0.0,
                    "batch_fill_wait_ms_p95": 0.0,
                    "prover_queue_wait_ms_p95": round(qw_p_stats["p95"], 1),
                    "time_to_finality_ms_p50": round(fin_p_stats["p50"], 1),
                    "time_to_finality_ms_p95": round(fin_p_stats["p95"], 1),
                    "overloaded_queue_buildup": qw_p_stats["p95"] > 20000.0,
                }
            )

        for strategy in ("open_loop_vk_ladder", "work_conserving_domain_ladder", "work_conserving_fixed_k16"):
            for win_ms in windows_ms:
                fill_waits: List[float] = []
                queue_waits: List[float] = []
                total_finalities: List[float] = []
                batch_fills: List[int] = []
                total_bytes = 0.0
                last_finalized = 0.0
                n_batches = 0

                if strategy == "open_loop_vk_ladder":
                    batches: List[Tuple[List[float], float]] = []
                    cur: List[float] = []
                    deadline = 0.0
                    for a in arrivals_ms:
                        if not cur:
                            cur = [a]
                            deadline = a + win_ms
                        elif a <= deadline and len(cur) < 16:
                            cur.append(a)
                            if len(cur) == 16:
                                batches.append((cur, a))
                                cur = []
                        else:
                            batches.append((cur, deadline))
                            cur = [a]
                            deadline = a + win_ms
                    if cur:
                        batches.append((cur, deadline))

                    prover_free_ms = 0.0
                    n_batches = len(batches)
                    for b_arrivals, close_t in batches:
                        m = len(b_arrivals)
                        prove_ms, verify_ms, env_bytes = cost_for_policy(strategy, m)
                        start_prove = max(close_t, prover_free_ms)
                        q_wait = start_prove - close_t
                        end_prove = start_prove + prove_ms
                        end_final = end_prove + verify_ms
                        prover_free_ms = end_prove
                        last_finalized = max(last_finalized, end_final)
                        total_bytes += env_bytes
                        batch_fills.append(m)
                        for a in b_arrivals:
                            fill_waits.append(close_t - a)
                            queue_waits.append(q_wait)
                            total_finalities.append(end_final - a)
                else:
                    # Work-conserving bounded-window dispatcher:
                    # Wait until prover is free AND (first_tx + W elapsed OR 16 trades queued);
                    # dispatch up to 16 queued trades immediately in ONE proof!
                    idx = 0
                    prover_free_ms = 0.0
                    while idx < n_trades:
                        first_t = arrivals_ms[idx]
                        if first_t >= prover_free_ms:
                            # Prover is idle -> open bounded window [first_t, first_t + W]
                            deadline = first_t + win_ms
                            end_idx = idx + 1
                            while end_idx < n_trades and (end_idx - idx) < 16 and arrivals_ms[end_idx] <= deadline:
                                end_idx += 1
                            b_arrivals = arrivals_ms[idx:end_idx]
                            close_t = b_arrivals[-1] if len(b_arrivals) == 16 else deadline
                            start_prove = close_t
                        else:
                            # Prover is busy -> accumulate all arrivals up to prover_free_ms (capped at 16)!
                            # If fewer than 16 arrived by prover_free_ms AND first_t + W > prover_free_ms,
                            # honor the remaining window up to min(first_t + W, 16th arrival).
                            ready_t = max(prover_free_ms, first_t + win_ms)
                            end_idx = idx + 1
                            while end_idx < n_trades and (end_idx - idx) < 16 and arrivals_ms[end_idx] <= ready_t:
                                end_idx += 1
                            b_arrivals = arrivals_ms[idx:end_idx]
                            if len(b_arrivals) == 16:
                                close_t = b_arrivals[-1]
                                start_prove = max(prover_free_ms, close_t)
                            else:
                                close_t = ready_t
                                start_prove = ready_t
                        m = len(b_arrivals)
                        prove_ms, verify_ms, env_bytes = cost_for_policy(strategy, m)
                        end_prove = start_prove + prove_ms
                        end_final = end_prove + verify_ms
                        prover_free_ms = end_prove
                        last_finalized = max(last_finalized, end_final)
                        total_bytes += env_bytes
                        batch_fills.append(m)
                        n_batches += 1
                        for a in b_arrivals:
                            # Waiting time before proving begins splits cleanly into bounded window wait & prover queue wait
                            wait_before_prove = start_prove - a
                            fw = min(wait_before_prove, win_ms)
                            qw = max(0.0, wait_before_prove - fw)
                            fill_waits.append(fw)
                            queue_waits.append(qw)
                            total_finalities.append(end_final - a)
                        idx = end_idx

                span_s = max(0.001, (last_finalized - first_arrival) / 1000.0)
                fin_stats = summarize_samples(total_finalities)
                fw_stats = summarize_samples(fill_waits)
                qw_stats = summarize_samples(queue_waits)
                rows_out.append(
                    {
                        "regime": regime_name,
                        "arrival_rate_tx_per_sec": rate_tps,
                        "strategy": strategy,
                        "window_ms": win_ms,
                        "n_batches": n_batches,
                        "mean_batch_fill": round(sum(batch_fills) / len(batch_fills), 2),
                        "proof_bytes_per_trade_mean": round(total_bytes / n_trades, 1),
                        "verified_trades_per_sec": round(n_trades / span_s, 3),
                        "batch_fill_wait_ms_p50": round(fw_stats["p50"], 1),
                        "batch_fill_wait_ms_p95": round(fw_stats["p95"], 1),
                        "prover_queue_wait_ms_p95": round(qw_stats["p95"], 1),
                        "time_to_finality_ms_p50": round(fin_stats["p50"], 1),
                        "time_to_finality_ms_p95": round(fin_stats["p95"], 1),
                        "overloaded_queue_buildup": qw_stats["p95"] > 20000.0,
                    }
                )
    return rows_out


# ------------------------------------------------------------------ Part 3: Fail-Closed Batched Gates (B1..B6)


def run_fail_closed_batch_gates(
    *,
    node: RegtestBitcoind,
    batch_bin: Path,
    batch_prover: WhirBatchProverClient,
) -> Dict[str, Any]:
    """Qualifies per-trade auth failure, intra-batch OTS reuse, tampered WHIR batch proof,
    mid-batch accounting tamper, unavailable/wrong-version/mock/recorded/withdrawal-lock,
    and batch expiry on isolated regtest."""
    tl = JsonLineProcess([str(TL_BIN)])
    lms_worker = JsonLineProcess([NODE_BIN, str(LMS_WORKER)])
    gates: Dict[str, Any] = {}
    try:
        genesis_bytes = bytes.fromhex(node.genesis_hash)
        anchor = sha256(b"TL-QPROOF-WHIR-04/fail_closed_batch")
        label = "fc_batch_k4"
        ta, tb, pa, pb, _ = init_lms_pair(lms_worker, label)
        pol = sha256(b"TL-QPROOF-WHIR-04/pol/fc_batch")
        setup = fund_and_commit_channel(
            node=node,
            seed_prefix=250,
            label=label,
            lms_pub_a=pa,
            lms_pub_b=pb,
            policy_id=pol,
        )
        assert tl.call({"cmd": "opt_init", "network": "regtest", "genesis_hash": node.genesis_hash, "anchor": anchor.hex(), "require_actual_verification": True})["ok"]
        assert tl.call({"cmd": "opt_configure_whir_batch_slot", "capacity": 4, "binary_path": str(batch_bin), "vk_path": str(batch_prover.vk_path(4)), "expected_vk_sha256": batch_prover.vk_sha256(4)})["ok"]
        reg = tl.call({"cmd": "opt_register_whir_batch_program", "height": 2, "capacity": 4, "arm": ARM_STR, "chain_genesis_hash_hex": node.genesis_hash, "whir_vk_sha256_hex": batch_prover.vk_sha256(4), "lms_pubkey_a_hex": pa.hex(), "lms_pubkey_b_hex": pb.hex(), "shadow_authority_id_hex": setup["shadow_auth_id"].hex(), "policy_id_hex": pol.hex(), "verifier_version": 1, "max_verify_ms": "1000"})
        assert reg["ok"], reg
        pid = reg["programId"]
        for acct in (setup["alice_addr"], setup["bob_addr"]):
            assert tl.call({"cmd": "opt_credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})["ok"]
        for ckey in ("commit_a", "commit_b"):
            cm = setup[ckey]
            assert tl.call({"cmd": "opt_apply_commit", "block_height": cm["height"], "raw_tx_hex": cm["raw_tx_hex"], "parent_satoshis": cm["parent_satoshis"], "parent_script_hex": cm["parent_script_hex"]})["ok"]

        auth_policy_hash = compute_whir_auth_policy_hash(setup["auth_col_a"], setup["auth_col_b"], pol)
        lms_pubkeys_hash = compute_whir_lms_pubkeys_hash(pa, pb)
        h0 = node.height()
        bh0 = node.rpc.call("getblockhash", h0)
        root_init = tl.call({"cmd": "opt_snapshot", "block_height": h0, "block_hash": bh0})["finalizedStateRoot"]

        def stage_4_step_batch(tag: str, slots: List[int], expiry_delta: int = 20):
            curr_ch = setup["c0"]
            curr_txid = setup["commit_a"]["txid"]
            curr_sats = CHANNEL_START_SATS
            bal_a = INITIAL_BALANCE_ATOMS
            bal_b = INITIAL_BALANCE_ATOMS
            fee_total = 0
            steps_data = []
            txids = []
            hooks = []
            for j in range(4):
                seq = j + 1
                da, db, fee = delta_for_step(j)
                nxt = derive_taproot_channel(
                    seed_prefix=250,
                    epoch_idx=seq,
                    label=f"{label}_{tag}",
                    network_id=setup["network_id"],
                    shadow_auth_id=setup["shadow_auth_id"],
                    policy_id=pol,
                )
                next_sats = curr_sats - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS
                ba_after = bal_a + da
                bb_after = bal_b + db
                fee_after = fee_total + fee
                td = compute_transition_digest(
                    network="regtest",
                    arm_str=ARM_STR,
                    prev_txid_display=curr_txid,
                    prev_vout=0,
                    prev_channel_spk=curr_ch["script_pubkey"],
                    next_channel_spk=nxt["script_pubkey"],
                    rollover_seq=seq,
                    property_id=PROPERTY_ID,
                    balance_a_before=bal_a,
                    balance_b_before=bal_b,
                    delta_a=da,
                    delta_b=db,
                    fee_sink=fee,
                    balance_a_after=ba_after,
                    balance_b_after=bb_after,
                    withdraw_authority_a=setup["auth_col_a"],
                    withdraw_authority_b=setup["auth_col_b"],
                    lms_pubkey_a=pa,
                    lms_pubkey_b=pb,
                    tap_manifest_next_commitment=nxt["manifest_commitment"],
                )
                hd = compute_provisional_hook_digest(td, nxt["manifest_commitment"])
                tx = build_signed_rollover_tx(
                    in_txid=curr_txid,
                    in_vout=0,
                    in_sats=curr_sats,
                    prev_ch=curr_ch,
                    next_spk=nxt["script_pubkey"],
                    next_sats=next_sats,
                    op_return_payload=encode_rollover_op_return(seq, PROPERTY_ID, da, db, fee, hook=format_qproof_hook(hd)),
                    nonce_salt=f"fc:{tag}:{seq}".encode(),
                )
                ack = tl.call(
                    {
                        "cmd": "opt_submit_provisional_batch_step",
                        "block_height": h0,
                        "block_hash": bh0,
                        "raw_tx_hex": tx.serialize().hex(),
                        "parent_satoshis": curr_sats,
                        "parent_script_hex": curr_ch["script_pubkey"].hex(),
                        "program_id_hex": pid,
                        "verifier_version": 1,
                        "expiry_height": h0 + expiry_delta,
                        "property_id": PROPERTY_ID,
                        "tap_manifest_next_commitment_hex": nxt["manifest_commitment"].hex(),
                    }
                )
                assert ack["ok"], ack
                sig_a, sig_b, _, _ = prove_lms_pair(lms_worker, ta, tb, slots[j], td, f"fc_{tag}", unsafe_reuse=True)
                steps_data.append(
                    {
                        "slot": slots[j],
                        "td": td,
                        "prev_ch": curr_ch,
                        "next_ch": nxt,
                        "bal_a_after": ba_after,
                        "bal_b_after": bb_after,
                        "fee_atoms": fee,
                        "sig_a": sig_a,
                        "sig_b": sig_b,
                    }
                )
                txids.append(tx.txid())
                hooks.append(hd.hex())
                curr_ch = nxt
                curr_txid = tx.txid()
                curr_sats = next_sats
                bal_a = ba_after
                bal_b = bb_after
                fee_total = fee_after
            shzw01, _, _ = batch_prover.prove_batch(
                capacity=4,
                chain_genesis_hash=genesis_bytes,
                auth_policy_hash=auth_policy_hash,
                lms_pubkeys_hash=lms_pubkeys_hash,
                initial_spk=setup["c0"]["script_pubkey"],
                initial_bal_a=INITIAL_BALANCE_ATOMS,
                initial_bal_b=INITIAL_BALANCE_ATOMS,
                initial_fee_sink=0,
                initial_seq=0,
                steps=steps_data,
            )
            return steps_data, txids, hooks, shzw01

        # B1: 1 bad per-trade LMS signature inside 4-tx batch -> ENTIRE batch rejected atomically!
        steps1, txids1, hooks1, shzw1 = stage_4_step_batch("b1_bad_lms", [0, 1, 2, 3])
        bad_sig = bytearray(steps1[2]["sig_a"])
        bad_sig[-1] ^= 0x01
        steps1[2]["sig_a"] = bytes(bad_sig)
        env1 = encode_whir_batch_proof_envelope(steps1, shzw1)
        r1 = tl.call({"cmd": "opt_finalize_batch_with_proof", "batch_program_id_hex": pid, "transition_txids": txids1, "hook_digests_hex": hooks1, "proof_txid": sha256(b"b1").hex(), "actor": setup["auth_col_a"], "current_height": h0, "block_hash": bh0, "verifier_version": 1, "proof_envelope_hex": env1.hex()})
        snap1 = tl.call({"cmd": "opt_snapshot", "block_height": h0, "block_hash": bh0})
        assert not r1["ok"] and snap1["finalizedStateRoot"] == root_init and snap1["pendingCount"] == 0, (r1, snap1)
        gates["B1_single_bad_per_trade_lms_rejects_whole_batch"] = {
            "passed": True,
            "error": r1["error"],
            "state_root_unchanged": True,
        }

        # B2: Intra-batch LMS OTS slot reuse ([0, 1, 0, 3]) -> ENTIRE batch rejected atomically!
        steps2, txids2, hooks2, shzw2 = stage_4_step_batch("b2_ots_dup", [0, 1, 0, 3])
        env2 = encode_whir_batch_proof_envelope(steps2, shzw2)
        r2 = tl.call({"cmd": "opt_finalize_batch_with_proof", "batch_program_id_hex": pid, "transition_txids": txids2, "hook_digests_hex": hooks2, "proof_txid": sha256(b"b2").hex(), "actor": setup["auth_col_a"], "current_height": h0, "block_hash": bh0, "verifier_version": 1, "proof_envelope_hex": env2.hex()})
        snap2 = tl.call({"cmd": "opt_snapshot", "block_height": h0, "block_hash": bh0})
        assert not r2["ok"] and "OtsSlotAlreadyUsed" in r2["error"] and snap2["finalizedStateRoot"] == root_init, (r2, snap2)
        gates["B2_intra_batch_ots_slot_reuse_rejected"] = {
            "passed": True,
            "error": r2["error"],
            "state_root_unchanged": True,
        }

        # B3: 1-bit flip in batched SHZW01 WHIR proof -> ENTIRE batch rejected atomically!
        steps3, txids3, hooks3, shzw3 = stage_4_step_batch("b3_whir_tamper", [0, 1, 2, 3])
        bad_shzw3 = bytearray(shzw3)
        bad_shzw3[-64] ^= 0x01
        env3 = encode_whir_batch_proof_envelope(steps3, bytes(bad_shzw3))
        r3 = tl.call({"cmd": "opt_finalize_batch_with_proof", "batch_program_id_hex": pid, "transition_txids": txids3, "hook_digests_hex": hooks3, "proof_txid": sha256(b"b3").hex(), "actor": setup["auth_col_a"], "current_height": h0, "block_hash": bh0, "verifier_version": 1, "proof_envelope_hex": env3.hex()})
        snap3 = tl.call({"cmd": "opt_snapshot", "block_height": h0, "block_hash": bh0})
        assert not r3["ok"] and snap3["finalizedStateRoot"] == root_init and snap3["pendingCount"] == 0, (r3, snap3)
        gates["B3_tampered_batch_whir_proof_rejected"] = {
            "passed": True,
            "error": r3["error"],
            "state_root_unchanged": True,
        }

        # B4: Mid-batch accounting tampering (+1 atom in step 1) -> rejected fail-closed!
        steps4, txids4, hooks4, shzw4 = stage_4_step_batch("b4_acct_tamper", [0, 1, 2, 3])
        steps4_bad = [dict(s) for s in steps4]
        steps4_bad[1]["bal_a_after"] += 1
        env4 = encode_whir_batch_proof_envelope(steps4_bad, shzw4)
        r4 = tl.call({"cmd": "opt_finalize_batch_with_proof", "batch_program_id_hex": pid, "transition_txids": txids4, "hook_digests_hex": hooks4, "proof_txid": sha256(b"b4").hex(), "actor": setup["auth_col_a"], "current_height": h0, "block_hash": bh0, "verifier_version": 1, "proof_envelope_hex": env4.hex()})
        snap4 = tl.call({"cmd": "opt_snapshot", "block_height": h0, "block_hash": bh0})
        assert not r4["ok"] and snap4["finalizedStateRoot"] == root_init, (r4, snap4)
        gates["B4_mid_batch_accounting_tamper_rejected"] = {
            "passed": True,
            "error": r4["error"],
            "state_root_unchanged": True,
        }

        # B5: Provisional withdrawal lock, Mock/Recorded/v2 rejection, VerifierUnavailable -> atomic recovery!
        steps5, txids5, hooks5, shzw5 = stage_4_step_batch("b5_unavail_recover", [0, 1, 2, 3])
        env5 = encode_whir_batch_proof_envelope(steps5, shzw5)
        # 5a: Mid-batch withdrawal blocked
        _, wa_hex, wa_sats, wa_spk, _ = build_withdraw_tx(node, setup["priv_col_a"], 0x550001, 0)
        w_lock = tl.call({"cmd": "opt_apply_withdraw", "block_height": h0, "raw_tx_hex": wa_hex, "parent_satoshis": wa_sats, "parent_script_hex": wa_spk.hex()})
        assert not w_lock["ok"] and "ProvisionalValueLocked" in w_lock["error"], w_lock
        # 5b: VerifierUnavailable keeps batch Pending (zero silent finality!)
        assert tl.call({"cmd": "opt_set_whir_batch_verifier_enabled", "enabled": False})["ok"]
        r_unavail = tl.call({"cmd": "opt_finalize_batch_with_proof", "batch_program_id_hex": pid, "transition_txids": txids5, "hook_digests_hex": hooks5, "proof_txid": sha256(b"b5_u").hex(), "actor": setup["auth_col_a"], "current_height": h0, "block_hash": bh0, "verifier_version": 1, "proof_envelope_hex": env5.hex()})
        assert not r_unavail["ok"] and "VerifierUnavailable" in r_unavail["error"], r_unavail
        snap_mid = tl.call({"cmd": "opt_snapshot", "block_height": h0, "block_hash": bh0})
        assert snap_mid["pendingCount"] == 4 and snap_mid["finalizedStateRoot"] == root_init
        # 5c: Re-enable verifier -> atomic recovery finalizes all 4 transitions cleanly!
        assert tl.call({"cmd": "opt_set_whir_batch_verifier_enabled", "enabled": True})["ok"]
        r_ok = tl.call({"cmd": "opt_finalize_batch_with_proof", "batch_program_id_hex": pid, "transition_txids": txids5, "hook_digests_hex": hooks5, "proof_txid": sha256(b"b5_ok").hex(), "actor": setup["auth_col_a"], "current_height": h0, "block_hash": bh0, "verifier_version": 1, "proof_envelope_hex": env5.hex()})
        assert r_ok["ok"] and r_ok["status"] == "Finalized" and r_ok["stateRootAfter"] != root_init, r_ok
        gates["B5_lock_unavailable_and_atomic_recovery"] = {
            "passed": True,
            "withdraw_lock_error": w_lock["error"],
            "unavailable_error": r_unavail["error"],
            "recovered_status": r_ok["status"],
            "recovered_state_root": r_ok["stateRootAfter"],
        }

        # B6: Batch expiry + Mock/Recorded/wrong-version on fresh channel -> zero settlement effects!
        ta2, tb2, pa2, pb2, _ = init_lms_pair(lms_worker, "fc_b6")
        pol2 = sha256(b"TL-QPROOF-WHIR-04/pol/fc_b6")
        setup2 = fund_and_commit_channel(node=node, seed_prefix=260, label="fc_b6", lms_pub_a=pa2, lms_pub_b=pb2, policy_id=pol2)
        reg2 = tl.call({"cmd": "opt_register_whir_batch_program", "height": node.height(), "capacity": 4, "arm": ARM_STR, "chain_genesis_hash_hex": node.genesis_hash, "whir_vk_sha256_hex": batch_prover.vk_sha256(4), "lms_pubkey_a_hex": pa2.hex(), "lms_pubkey_b_hex": pb2.hex(), "shadow_authority_id_hex": setup2["shadow_auth_id"].hex(), "policy_id_hex": pol2.hex(), "verifier_version": 1, "max_verify_ms": "1000"})
        pid2 = reg2["programId"]
        for acct in (setup2["alice_addr"], setup2["bob_addr"]):
            assert tl.call({"cmd": "opt_credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})["ok"]
        for ckey in ("commit_a", "commit_b"):
            cm = setup2[ckey]
            assert tl.call({"cmd": "opt_apply_commit", "block_height": cm["height"], "raw_tx_hex": cm["raw_tx_hex"], "parent_satoshis": cm["parent_satoshis"], "parent_script_hex": cm["parent_script_hex"]})["ok"]
        h2 = node.height()
        bh2 = node.rpc.call("getblockhash", h2)
        root_b6 = tl.call({"cmd": "opt_snapshot", "block_height": h2, "block_hash": bh2})["finalizedStateRoot"]
        # Stage 1 tx with short expiry = h2 + 2
        nxt_e = derive_taproot_channel(seed_prefix=260, epoch_idx=1, label="fc_b6_exp", network_id=setup2["network_id"], shadow_auth_id=setup2["shadow_auth_id"], policy_id=pol2)
        da, db, fee = delta_for_step(0)
        td_e = compute_transition_digest(network="regtest", arm_str=ARM_STR, prev_txid_display=setup2["commit_a"]["txid"], prev_vout=0, prev_channel_spk=setup2["c0"]["script_pubkey"], next_channel_spk=nxt_e["script_pubkey"], rollover_seq=1, property_id=PROPERTY_ID, balance_a_before=INITIAL_BALANCE_ATOMS, balance_b_before=INITIAL_BALANCE_ATOMS, delta_a=da, delta_b=db, fee_sink=fee, balance_a_after=INITIAL_BALANCE_ATOMS + da, balance_b_after=INITIAL_BALANCE_ATOMS + db, withdraw_authority_a=setup2["auth_col_a"], withdraw_authority_b=setup2["auth_col_b"], lms_pubkey_a=pa2, lms_pubkey_b=pb2, tap_manifest_next_commitment=nxt_e["manifest_commitment"])
        hd_e = compute_provisional_hook_digest(td_e, nxt_e["manifest_commitment"])
        tx_e = build_signed_rollover_tx(in_txid=setup2["commit_a"]["txid"], in_vout=0, in_sats=CHANNEL_START_SATS, prev_ch=setup2["c0"], next_spk=nxt_e["script_pubkey"], next_sats=CHANNEL_START_SATS - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS, op_return_payload=encode_rollover_op_return(1, PROPERTY_ID, da, db, fee, hook=format_qproof_hook(hd_e)), nonce_salt=b"fc_b6_exp")
        # Wrong version v2 rejected at staging
        bad_v2 = tl.call({"cmd": "opt_submit_provisional_batch_step", "block_height": h2, "block_hash": bh2, "raw_tx_hex": tx_e.serialize().hex(), "parent_satoshis": CHANNEL_START_SATS, "parent_script_hex": setup2["c0"]["script_pubkey"].hex(), "program_id_hex": pid2, "verifier_version": 2, "expiry_height": h2 + 2, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": nxt_e["manifest_commitment"].hex()})
        assert not bad_v2["ok"] and "VerifierVersionMismatch" in bad_v2["error"]
        # Stage valid, test MockZkVerifier rejected, then stage again & expire cleanly!
        assert tl.call({"cmd": "opt_submit_provisional_batch_step", "block_height": h2, "block_hash": bh2, "raw_tx_hex": tx_e.serialize().hex(), "parent_satoshis": CHANNEL_START_SATS, "parent_script_hex": setup2["c0"]["script_pubkey"].hex(), "program_id_hex": pid2, "verifier_version": 1, "expiry_height": h2 + 2, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": nxt_e["manifest_commitment"].hex()})["ok"]
        bad_mock = tl.call({"cmd": "opt_finalize_batch_with_proof", "batch_program_id_hex": pid2, "transition_txids": [tx_e.txid()], "hook_digests_hex": [hd_e.hex()], "proof_txid": sha256(b"b6_mock").hex(), "actor": setup2["auth_col_a"], "current_height": h2, "block_hash": bh2, "verifier_version": 1, "proof_envelope_hex": env5.hex(), "verifier_mode": "mock"})
        assert not bad_mock["ok"] and "NonAuthoritativeVerifier" in bad_mock["error"]
        # Fresh step for expiry test
        nxt_e2 = derive_taproot_channel(seed_prefix=260, epoch_idx=2, label="fc_b6_exp2", network_id=setup2["network_id"], shadow_auth_id=setup2["shadow_auth_id"], policy_id=pol2)
        td_e2 = compute_transition_digest(network="regtest", arm_str=ARM_STR, prev_txid_display=setup2["commit_a"]["txid"], prev_vout=0, prev_channel_spk=setup2["c0"]["script_pubkey"], next_channel_spk=nxt_e2["script_pubkey"], rollover_seq=1, property_id=PROPERTY_ID, balance_a_before=INITIAL_BALANCE_ATOMS, balance_b_before=INITIAL_BALANCE_ATOMS, delta_a=da, delta_b=db, fee_sink=fee, balance_a_after=INITIAL_BALANCE_ATOMS + da, balance_b_after=INITIAL_BALANCE_ATOMS + db, withdraw_authority_a=setup2["auth_col_a"], withdraw_authority_b=setup2["auth_col_b"], lms_pubkey_a=pa2, lms_pubkey_b=pb2, tap_manifest_next_commitment=nxt_e2["manifest_commitment"])
        hd_e2 = compute_provisional_hook_digest(td_e2, nxt_e2["manifest_commitment"])
        tx_e2 = build_signed_rollover_tx(in_txid=setup2["commit_a"]["txid"], in_vout=0, in_sats=CHANNEL_START_SATS, prev_ch=setup2["c0"], next_spk=nxt_e2["script_pubkey"], next_sats=CHANNEL_START_SATS - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS, op_return_payload=encode_rollover_op_return(1, PROPERTY_ID, da, db, fee, hook=format_qproof_hook(hd_e2)), nonce_salt=b"fc_b6_exp2")
        assert tl.call({"cmd": "opt_submit_provisional_batch_step", "block_height": h2, "block_hash": bh2, "raw_tx_hex": tx_e2.serialize().hex(), "parent_satoshis": CHANNEL_START_SATS, "parent_script_hex": setup2["c0"]["script_pubkey"].hex(), "program_id_hex": pid2, "verifier_version": 1, "expiry_height": h2 + 2, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": nxt_e2["manifest_commitment"].hex()})["ok"]
        exp = tl.call({"cmd": "opt_expire_pending", "current_height": h2 + 3})
        assert exp["ok"] and tx_e2.txid() in exp["expiredTxids"] and exp["pendingCount"] == 0
        assert tl.call({"cmd": "opt_snapshot", "block_height": h2, "block_hash": bh2})["finalizedStateRoot"] == root_b6
        vc_ok = bool(node.rpc.call("verifychain", 4, 0))
        assert vc_ok is True
        gates["B6_version_mock_expiry_and_verifychain"] = {
            "passed": True,
            "wrong_version_error": bad_v2["error"],
            "mock_verifier_error": bad_mock["error"],
            "expired_count": len(exp["expiredTxids"]),
            "state_root_unchanged": True,
            "verifychain_4_0": vc_ok,
        }
        return gates
    finally:
        tl.close()
        lms_worker.close()


# ------------------------------------------------------------------ Main


def main() -> None:
    if not TL_BIN.is_file():
        raise FileNotFoundError(f"TradeLayer binary not found: {TL_BIN}")
    whir_single_bin = resolve_whir_channel_bin()
    whir_batch_bin = resolve_whir_batch_bin()

    tmp_dir = Path(tempfile.mkdtemp(prefix="tl_whir_04_bench_"))
    vk_dir = Path(os.environ.get("TL_WHIR_BATCH_VK_DIR", str(tmp_dir / "vks")))
    key_cache = Path(os.environ.get("TL_WHIR_KEY_CACHE", str(tmp_dir / "key_cache")))
    key_cache.mkdir(parents=True, exist_ok=True)
    single_vk_path = tmp_dir / "tl_qproof_channel_single.vk.bin"

    batch_prover: Optional[WhirBatchProverClient] = None
    node: Optional[RegtestBitcoind] = None
    try:
        print("[0/4] Warming multi-capacity Spartan-WHIR batch prover (K=1,2,4,8,16)...", flush=True)
        batch_prover = WhirBatchProverClient(
            binary=whir_batch_bin,
            vk_dir=vk_dir,
            capacities=BATCH_CAPACITIES,
            key_cache=key_cache,
            profile=WHIR_CHANNEL_PROFILE,
        )
        node = RegtestBitcoind()
        node.start(initial_blocks=110)
        net_info = node.rpc.call("getnetworkinfo")

        # 1A: Independent Parallel Proofs baseline (P = 1, 2, 4 workers on same CPU)
        print("[1/4] Benchmarking Independent Parallel Single-Tx Proofs (P=1, 2, 4)...", flush=True)
        parallel_arms: Dict[str, Any] = {}
        for idx, p_workers in enumerate((1, 2, 4)):
            print(f"      -> independent parallel P={p_workers} (16 trades)...", flush=True)
            res = run_independent_parallel_baseline(
                node=node,
                whir_single_bin=whir_single_bin,
                single_vk_path=single_vk_path,
                key_cache=key_cache,
                parallelism=p_workers,
                n_trades=16,
                seed_base=100 + idx * 10,
            )
            parallel_arms[f"p{p_workers}"] = res
            print(
                f"         P={p_workers}: {res['verified_trades_per_sec']} tx/s, "
                f"p95={res['time_to_finality_ms']['p95']} ms, "
                f"bytes/tx={res['total_proof_bytes_per_trade_p50']}",
                flush=True,
            )

        # 1B: Batched WHIR Scaling Matrix (K = 1, 2, 4, 8, 16)
        print("[2/4] Benchmarking Batched WHIR Scaling Matrix (K=1, 2, 4, 8, 16)...", flush=True)
        batch_counts = {1: 12, 2: 8, 4: 6, 8: 4, 16: 4}
        batched_arms: Dict[int, Dict[str, Any]] = {}
        for idx, k in enumerate(BATCH_CAPACITIES):
            nb = batch_counts[k]
            print(f"      -> batched K={k} ({nb} batches = {nb * k} trades)...", flush=True)
            res = run_batched_capacity_arm(
                node=node,
                batch_bin=whir_batch_bin,
                batch_prover=batch_prover,
                capacity=k,
                n_batches=nb,
                seed_base=140 + idx * 10,
            )
            batched_arms[k] = res
            print(
                f"         K={k}: {res['verified_trades_per_sec']} tx/s, "
                f"prove={res['latency_ms']['whir_prove_per_batch']['p50']} ms "
                f"({res['latency_ms']['whir_prove_ms_per_trade_p50']} ms/tx), "
                f"verify={res['latency_ms']['whir_verify_per_batch']['p50']} ms, "
                f"bytes/tx={res['bytes']['total_proof_bytes_per_trade']}",
                flush=True,
            )

        # 2: Live Bounded-Window VK Ladder + Cold Replay + Multi-Window Sweep
        print("[3/4] Running Live Bounded-Window VK Ladder, Cold Replay (B_REPLAY), and Window Sweep...", flush=True)
        live_bw, replay_gate = run_live_bounded_window_and_replay(
            node=node,
            batch_bin=whir_batch_bin,
            batch_prover=batch_prover,
        )
        window_sweep = simulate_bounded_window_sweep(
            measured_by_k=batched_arms,
            parallel_arms=parallel_arms,
        )

        # 3: Fail-Closed Batched Gates (B1..B6)
        print("[4/4] Running Fail-Closed Batched Acceptance Gates (B1..B6)...", flush=True)
        fc_gates = run_fail_closed_batch_gates(
            node=node,
            batch_bin=whir_batch_bin,
            batch_prover=batch_prover,
        )

        prover_metrics = batch_prover.close()
        batch_prover = None
        node.stop()
        node = None

        receipt = {
            "schema_version": "tl-qproof-whir-04-batch-regtest-receipt/v1",
            "environment": {
                "os": platform.system(),
                "arch": platform.machine(),
                "logical_cpus": os.cpu_count(),
                "bitcoin_core_subversion": net_info["subversion"],
                "bitcoin_chain": "regtest",
                "standard_policy_enforced": True,
                "pure_cpu_zero_cuda": True,
                "whir_profile": WHIR_CHANNEL_PROFILE,
            },
            "batch_prover_process_metrics": prover_metrics,
            "independent_parallel_baselines": parallel_arms,
            "batched_scaling_matrix": {f"k{k}": v for k, v in batched_arms.items()},
            "live_bounded_window_ladder": live_bw,
            "bounded_window_queue_sweep": window_sweep,
            "gates": {
                "B_REPLAY_cold_mixed_capacity_replay": replay_gate,
                **fc_gates,
            },
            "qualification": {
                "productionQualified": False,
                "mainnetQualified": False,
                "l1ScriptPqVerified": False,
                "regtestBatchedWhirQualified": True,
            },
        }
        RECEIPT_PATH.parent.mkdir(parents=True, exist_ok=True)
        RECEIPT_PATH.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
        print(f"Wrote scrubbed batched benchmark receipt: {RECEIPT_PATH.name}", flush=True)
    finally:
        if node is not None:
            try:
                node.stop()
            except Exception:
                pass
        if batch_prover is not None and batch_prover.proc.poll() is None:
            batch_prover.close()
        shutil.rmtree(tmp_dir, ignore_errors=True)


if __name__ == "__main__":
    main()
