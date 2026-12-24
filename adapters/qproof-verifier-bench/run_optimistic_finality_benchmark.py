"""TL-QPROOF-VERIFIER-02 — Registry Integration & Optimistic Finality Regtest Benchmark
and Fail-Closed Acceptance Suite.

Builds directly on TL-QPROOF-CHANNEL-01 (`adapters/qproof-channel-bench/{taproot_crypto.py,
lms_worker.cjs, run_qproof_channel_benchmark.py}`) and compiled `TradeLayer-Rust`
(`tradelayer-pqsb-rollover --release`) running on isolated Bitcoin Core v31.1.0 regtest.

Compares three modes across identical synthetic channel balances (100M / 100M atoms
Property 1, 30 consecutive Taproot 2-of-2 MuSig2 rollovers with deterministic deltas +
6,000-atom fee sink = 200M conserved, plus 7-block withdrawal settlement):

  Mode 1 — Existing co-sign baseline (Taproot 2-of-2 MuSig2, no Qproof).
  Mode 2 — Co-sign + Qproof, synchronous verification through `ZkVerifyV1` Registry.
  Mode 3 — Co-sign + Qproof, optimistic provisional update (`Pending`) followed by
           asynchronous background Qproof proving + Registry dispatch + actual
           cryptographic verification + atomic settlement commit (`Finalized`).

Also executes:
  - Multi-channel (K = 4) pipelined optimistic ack vs verified finality throughput test
  - Independent cold-process replay equivalence check across all 30 Mode 3 transitions
  - 9 live fail-closed acceptance gates (A1..A9): missing proof / provisional value lock /
    expiry recovery, expired proof rejection, tampered LMS & QPVM-TAP-01 proof rejection +
    atomic recovery, unavailable verifier blocking finality, wrong verifier version at
    staging/finalization/Registry dispatch, mock & receipt-replay-only verifiers blocked,
    LMS OTS slot reuse blocked, transition identity & hook mismatch blocked, and Bitcoin
    Core `verifychain 4 0`.

Research-only isolated regtest: no deployment, no public-chain txs, no real funds,
no paid compute (`productionQualified: false`, `publicChainQualified: false`).
"""

from __future__ import annotations

import concurrent.futures
import json
import os
import platform
import struct
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

VERIFIER_BENCH_DIR = Path(__file__).resolve().parent
ROOT = VERIFIER_BENCH_DIR.parents[1]
CHANNEL_BENCH_DIR = ROOT / "adapters" / "qproof-channel-bench"
for _p in (str(CHANNEL_BENCH_DIR), str(VERIFIER_BENCH_DIR)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

from run_qproof_channel_benchmark import (  # noqa: E402
    BITCOIND_BIN,
    CHANNEL_START_SATS,
    DELTA_SCHEDULE,
    DISPUTE_WINDOW_BLOCKS,
    INITIAL_BALANCE_ATOMS,
    N_ROLLOVERS,
    NODE_BIN,
    PROPERTY_ID,
    ROLLOVER_FEE_SATS,
    JsonLineProcess,
    RegtestBitcoind,
    compute_hook_digest,
    compute_transition_digest,
    encode_commit_op_return,
    encode_rollover_op_return,
    encode_withdraw_op_return,
    get_process_metrics,
    summarize_samples,
)
from taproot_crypto import (  # noqa: E402
    P2A_DEFAULT_SATS,
    P2A_SCRIPT_PUBKEY,
    compute_qproof_shadow_authority_id,
    make_taproot_qproof_channel,
    op_return_script,
    sha256,
    sign_2of2_p2tr_keypath_rollover,
    sign_p2wpkh_tx,
)

LMS_WORKER = CHANNEL_BENCH_DIR / "lms_worker.cjs"
TL_BIN = Path(
    os.environ.get(
        "TRADELAYER_PQSB_BIN",
        str(
            ROOT
            / "target"
            / "release"
            / ("tradelayer-pqsb-rollover.exe" if os.name == "nt" else "tradelayer-pqsb-rollover")
        ),
    )
)
RECEIPT_PATH = ROOT / "fixtures" / "tl_qproof_verifier_02_regtest_receipt.json"

ARM_STR = "taproot-qproof-v1"
HOOK_SCHEME = "qptap1"
VERIFIER_VERSION = 1
EXPIRY_WINDOW_BLOCKS = 20


# ------------------------------------------------------------------ Wire & Helper Functions


def compute_provisional_hook_digest(
    transition_digest: bytes,
    tap_manifest_next_commitment: Optional[bytes],
) -> bytes:
    """Matches `tradelayer_core::qproof_channel_auth::compute_provisional_hook_digest`."""
    buf = bytearray(b"QPVM/TL-OPT-HOOK/v1|")
    buf += transition_digest
    if tap_manifest_next_commitment is not None:
        buf += b"\x01" + tap_manifest_next_commitment
    else:
        buf += b"\x00"
    return sha256(bytes(buf))


def format_qproof_hook(hook_digest: bytes, scheme: str = HOOK_SCHEME) -> str:
    return f"{scheme}:{hook_digest[:20].hex()}"


def encode_taproot_proof_envelope(
    sig_a: bytes,
    sig_b: bytes,
    prev_ch: Dict[str, Any],
    next_ch: Dict[str, Any],
) -> bytes:
    """Encodes `4B num_steps=1 || QproofChannelProofBlobV1` (4 + 3,170 = 3,174 bytes)."""
    assert len(sig_a) == 1292 and len(sig_b) == 1292
    assert len(prev_ch["manifest"]) == 194 and len(prev_ch["adjunct_control_block"]) == 65
    assert len(prev_ch["script_pubkey"]) == 34
    assert len(next_ch["manifest"]) == 194 and len(next_ch["adjunct_control_block"]) == 65
    assert len(next_ch["script_pubkey"]) == 34
    return (
        struct.pack(">I", 1)
        + sig_a
        + sig_b
        + prev_ch["manifest"]
        + prev_ch["adjunct_control_block"]
        + prev_ch["script_pubkey"]
        + next_ch["manifest"]
        + next_ch["adjunct_control_block"]
        + next_ch["script_pubkey"]
    )


def last_char_side(addr: str) -> str:
    return "A" if addr[-1].upper() in "ACEGIKMOQSUWY13579" else "B"


def build_signed_rollover_tx(
    *,
    in_txid: str,
    in_vout: int,
    in_sats: int,
    prev_ch: Dict[str, Any],
    next_spk: bytes,
    next_sats: int,
    op_return_payload: bytes,
    nonce_salt: bytes,
):
    return sign_2of2_p2tr_keypath_rollover(
        in_txid=in_txid,
        in_vout=in_vout,
        in_sats=in_sats,
        channel=prev_ch,
        outputs=[
            (next_sats, next_spk),
            (0, op_return_script(op_return_payload)),
            (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY),
        ],
        nonce_salt=nonce_salt,
    )


def init_lms_pair(worker: JsonLineProcess, prefix: str) -> Tuple[str, str, bytes, bytes, float]:
    tree_a = f"{prefix}_a"
    tree_b = f"{prefix}_b"
    ra = worker.call(
        {
            "cmd": "init_tree",
            "tree_id": tree_a,
            "I_hex": sha256(f"I:{tree_a}".encode())[:16].hex(),
            "seed_hex": sha256(f"SEED:{tree_a}".encode()).hex(),
        }
    )
    rb = worker.call(
        {
            "cmd": "init_tree",
            "tree_id": tree_b,
            "I_hex": sha256(f"I:{tree_b}".encode())[:16].hex(),
            "seed_hex": sha256(f"SEED:{tree_b}".encode()).hex(),
        }
    )
    assert ra["ok"] and rb["ok"], (ra, rb)
    keygen_ms = (ra["wall_us"] + rb["wall_us"]) / 1000.0
    return tree_a, tree_b, bytes.fromhex(ra["public_key_hex"]), bytes.fromhex(rb["public_key_hex"]), keygen_ms


def prove_lms_pair(
    worker: JsonLineProcess,
    tree_a: str,
    tree_b: str,
    slot: int,
    transition_digest: bytes,
    salt: str,
    unsafe_reuse: bool = False,
) -> Tuple[bytes, bytes, float, float]:
    """Generates both 1,292 B RFC 8554 LMS signatures and returns (sig_a, sig_b, node_wall_ms, wall_with_ipc_ms)."""
    t0 = time.perf_counter_ns()
    sa = worker.call(
        {
            "cmd": "sign",
            "tree_id": tree_a,
            "slot": slot,
            "message_hex": transition_digest.hex(),
            "randomizer_hex": sha256(f"rand_a:{salt}:{slot}".encode()).hex(),
            "unsafe_reuse": unsafe_reuse,
        }
    )
    sb = worker.call(
        {
            "cmd": "sign",
            "tree_id": tree_b,
            "slot": slot,
            "message_hex": transition_digest.hex(),
            "randomizer_hex": sha256(f"rand_b:{salt}:{slot}".encode()).hex(),
            "unsafe_reuse": unsafe_reuse,
        }
    )
    wall_with_ipc_ms = (time.perf_counter_ns() - t0) / 1e6
    assert sa["ok"] and sb["ok"], (sa, sb)
    node_wall_ms = (sa["wall_us"] + sb["wall_us"]) / 1000.0
    return bytes.fromhex(sa["sig_hex"]), bytes.fromhex(sb["sig_hex"]), node_wall_ms, wall_with_ipc_ms


def derive_taproot_channel(
    *,
    seed_prefix: int,
    epoch_idx: int,
    label: str,
    network_id: bytes,
    shadow_auth_id: bytes,
    policy_id: bytes,
) -> Dict[str, Any]:
    ka = 0x700000 + seed_prefix * 10000 + epoch_idx * 2 + 1
    kb = 0x700000 + seed_prefix * 10000 + epoch_idx * 2 + 2
    nonce = sha256(f"{label}:epoch:{epoch_idx}".encode("ascii"))
    return make_taproot_qproof_channel(
        ka,
        kb,
        network_id=network_id,
        contract_nonce=nonce,
        shadow_authority_id=shadow_auth_id,
        policy_id=policy_id,
        backend_id=1,
    )


def fund_and_commit_channel(
    *,
    node: RegtestBitcoind,
    seed_prefix: int,
    label: str,
    lms_pub_a: bytes,
    lms_pub_b: bytes,
    policy_id: bytes,
) -> Dict[str, Any]:
    """Funds Alice & Bob P2WPKH UTXOs and mines two Type-4 Commit txs into Taproot C_0."""
    alice_priv = 0x200000 + seed_prefix * 100 + 1
    bob_priv = 0x200000 + seed_prefix * 100 + 2
    alice_txid, alice_vout, alice_sats, alice_spk, alice_addr = node.fund_p2wpkh(
        alice_priv, CHANNEL_START_SATS + 50_000
    )
    bob_txid, bob_vout, bob_sats, bob_spk, bob_addr = node.fund_p2wpkh(bob_priv, 100_000)

    if last_char_side(alice_addr) == "A":
        auth_col_a, auth_col_b = alice_addr, bob_addr
        priv_col_a, priv_col_b = alice_priv, bob_priv
    else:
        auth_col_a, auth_col_b = bob_addr, alice_addr
        priv_col_a, priv_col_b = bob_priv, alice_priv

    shadow_auth_id = compute_qproof_shadow_authority_id(lms_pub_a, lms_pub_b, auth_col_a, auth_col_b)
    network_id = bytes.fromhex(node.genesis_hash)
    c0 = derive_taproot_channel(
        seed_prefix=seed_prefix,
        epoch_idx=0,
        label=label,
        network_id=network_id,
        shadow_auth_id=shadow_auth_id,
        policy_id=policy_id,
    )

    commit_a_tx = sign_p2wpkh_tx(
        in_txid=alice_txid,
        in_vout=alice_vout,
        in_sats=alice_sats,
        privkey=alice_priv,
        outputs=[
            (CHANNEL_START_SATS, c0["script_pubkey"]),
            (0, op_return_script(encode_commit_op_return(PROPERTY_ID, INITIAL_BALANCE_ATOMS))),
            (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY),
        ],
    )
    commit_a_hex = commit_a_tx.serialize().hex()
    assert node.rpc.call("testmempoolaccept", [commit_a_hex])[0]["allowed"] is True
    commit_a_txid = node.rpc.call("sendrawtransaction", commit_a_hex)
    node.mine(1)
    h_commit_a = node.height()

    commit_b_tx = sign_p2wpkh_tx(
        in_txid=bob_txid,
        in_vout=bob_vout,
        in_sats=bob_sats,
        privkey=bob_priv,
        outputs=[
            (50_000, c0["script_pubkey"]),
            (0, op_return_script(encode_commit_op_return(PROPERTY_ID, INITIAL_BALANCE_ATOMS))),
            (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY),
        ],
    )
    commit_b_hex = commit_b_tx.serialize().hex()
    assert node.rpc.call("testmempoolaccept", [commit_b_hex])[0]["allowed"] is True
    commit_b_txid = node.rpc.call("sendrawtransaction", commit_b_hex)
    node.mine(1)
    h_commit_b = node.height()

    return {
        "alice_addr": alice_addr,
        "bob_addr": bob_addr,
        "auth_col_a": auth_col_a,
        "auth_col_b": auth_col_b,
        "priv_col_a": priv_col_a,
        "priv_col_b": priv_col_b,
        "shadow_auth_id": shadow_auth_id,
        "network_id": network_id,
        "policy_id": policy_id,
        "c0": c0,
        "commit_a": {
            "txid": commit_a_txid,
            "height": h_commit_a,
            "raw_tx_hex": commit_a_hex,
            "parent_satoshis": alice_sats,
            "parent_script_hex": alice_spk.hex(),
        },
        "commit_b": {
            "txid": commit_b_txid,
            "height": h_commit_b,
            "raw_tx_hex": commit_b_hex,
            "parent_satoshis": bob_sats,
            "parent_script_hex": bob_spk.hex(),
        },
    }


def build_withdraw_tx(
    node: RegtestBitcoind,
    priv_auth: int,
    dest_priv: int,
    col_bit: int,
) -> Tuple[str, str, int, bytes, str]:
    """Funds a fresh P2WPKH UTXO for `priv_auth` and signs a Type-21 Withdraw tx to `dest_priv`."""
    w_txid, w_vout, w_sats, w_spk, _ = node.fund_p2wpkh(priv_auth, 20_000)
    _, _, _, dest_spk, dest_addr = node.fund_p2wpkh(dest_priv, 10_000)
    w_tx = sign_p2wpkh_tx(
        in_txid=w_txid,
        in_vout=w_vout,
        in_sats=w_sats,
        privkey=priv_auth,
        outputs=[
            (w_sats - 1_000 - P2A_DEFAULT_SATS, dest_spk),
            (0, op_return_script(encode_withdraw_op_return(True, PROPERTY_ID, 0, col_bit))),
            (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY),
        ],
    )
    w_hex = w_tx.serialize().hex()
    assert node.rpc.call("testmempoolaccept", [w_hex])[0]["allowed"] is True
    txid = node.rpc.call("sendrawtransaction", w_hex)
    node.mine(1)
    return txid, w_hex, w_sats, w_spk, dest_addr


# ------------------------------------------------------------------ Mode 1: Co-Sign Baseline


def run_mode1_cosign_baseline(node: RegtestBitcoind, lms_worker: JsonLineProcess) -> Dict[str, Any]:
    tl = JsonLineProcess([str(TL_BIN)])
    try:
        # Use same channel geometry (Taproot 2-of-2 MuSig2) without Qproof OP_RETURN hook or verification.
        _, _, dummy_pub_a, dummy_pub_b, _ = init_lms_pair(lms_worker, "mode1_geom")
        policy_id = sha256(b"TL-QPROOF-VERIFIER-02/policy/mode1_baseline")
        setup = fund_and_commit_channel(
            node=node,
            seed_prefix=11,
            label="mode1_cosign_baseline",
            lms_pub_a=dummy_pub_a,
            lms_pub_b=dummy_pub_b,
            policy_id=policy_id,
        )
        for acct in (setup["alice_addr"], setup["bob_addr"]):
            assert tl.call({"cmd": "credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})["ok"]
        for ckey in ("commit_a", "commit_b"):
            cm = setup[ckey]
            r = tl.call(
                {
                    "cmd": "apply_tx",
                    "network": "regtest",
                    "block_height": cm["height"],
                    "raw_tx_hex": cm["raw_tx_hex"],
                    "parent_satoshis": cm["parent_satoshis"],
                    "parent_script_hex": cm["parent_script_hex"],
                }
            )
            assert r["ok"], r

        curr_ch = setup["c0"]
        curr_txid = setup["commit_a"]["txid"]
        curr_vout = 0
        curr_sats = CHANNEL_START_SATS
        bal_a = INITIAL_BALANCE_ATOMS
        bal_b = INITIAL_BALANCE_ATOMS
        fee_total = 0

        cosign_ms_list: List[float] = []
        commit_ms_list: List[float] = []
        ack_ms_list: List[float] = []
        finality_ms_list: List[float] = []
        wall_mine_ms_list: List[float] = []
        vsize_list: List[int] = []
        witness_list: List[int] = []
        txids: List[str] = []

        t_batch_start = time.perf_counter_ns()
        for seq, (da, db, fee) in enumerate(DELTA_SCHEDULE, start=1):
            next_ch = derive_taproot_channel(
                seed_prefix=11,
                epoch_idx=seq,
                label="mode1_cosign_baseline",
                network_id=setup["network_id"],
                shadow_auth_id=setup["shadow_auth_id"],
                policy_id=policy_id,
            )
            next_sats = curr_sats - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS

            t0 = time.perf_counter_ns()
            opret = encode_rollover_op_return(seq, PROPERTY_ID, da, db, fee, hook=None)
            tx = build_signed_rollover_tx(
                in_txid=curr_txid,
                in_vout=curr_vout,
                in_sats=curr_sats,
                prev_ch=curr_ch,
                next_spk=next_ch["script_pubkey"],
                next_sats=next_sats,
                op_return_payload=opret,
                nonce_salt=f"m1:{seq}".encode(),
            )
            raw_hex = tx.serialize().hex()
            t_cosign_ms = (time.perf_counter_ns() - t0) / 1e6

            t_mine0 = time.perf_counter_ns()
            acc = node.rpc.call("testmempoolaccept", [raw_hex])[0]
            assert acc["allowed"] is True, acc
            txid = node.rpc.call("sendrawtransaction", raw_hex)
            node.mine(1)
            t_mine_ms = (time.perf_counter_ns() - t_mine0) / 1e6

            t_c0 = time.perf_counter_ns()
            res = tl.call(
                {
                    "cmd": "apply_tx",
                    "network": "regtest",
                    "block_height": node.height(),
                    "raw_tx_hex": raw_hex,
                    "parent_satoshis": curr_sats,
                    "parent_script_hex": curr_ch["script_pubkey"].hex(),
                }
            )
            t_commit_ms = (time.perf_counter_ns() - t_c0) / 1e6
            assert res["ok"] is True, res

            ack_ms = t_cosign_ms + t_commit_ms
            cosign_ms_list.append(t_cosign_ms)
            commit_ms_list.append(t_commit_ms)
            ack_ms_list.append(ack_ms)
            finality_ms_list.append(ack_ms)
            wall_mine_ms_list.append(ack_ms + t_mine_ms)
            vsize_list.append(int(acc["vsize"]))
            witness_list.append(tx.witness_bytes())
            txids.append(txid)

            bal_a += da
            bal_b += db
            fee_total += fee
            curr_ch = next_ch
            curr_txid = txid
            curr_sats = next_sats

        batch_proto_s = sum(finality_ms_list) / 1000.0
        batch_wall_s = (time.perf_counter_ns() - t_batch_start) / 1e9

        ch_bal = tl.call({"cmd": "channel_balances", "channel": curr_ch["address"]})
        assert int(ch_bal["A"]["1"]) == bal_a and int(ch_bal["B"]["1"]) == bal_b, ch_bal

        # Final 7-block withdrawal settlement for both columns
        wa_txid, wa_hex, wa_sats, wa_spk, dest_a = build_withdraw_tx(node, setup["priv_col_a"], 0x310001, 0)
        assert tl.call({"cmd": "apply_tx", "network": "regtest", "block_height": node.height(), "raw_tx_hex": wa_hex, "parent_satoshis": wa_sats, "parent_script_hex": wa_spk.hex()})["ok"]
        wb_txid, wb_hex, wb_sats, wb_spk, dest_b = build_withdraw_tx(node, setup["priv_col_b"], 0x310002, 1)
        assert tl.call({"cmd": "apply_tx", "network": "regtest", "block_height": node.height(), "raw_tx_hex": wb_hex, "parent_satoshis": wb_sats, "parent_script_hex": wb_spk.hex()})["ok"]
        node.mine(DISPUTE_WINDOW_BLOCKS)
        stl = tl.call({"cmd": "settle_withdrawals", "block_height": node.height()})
        assert stl["ok"] and len(stl["settled"]) == 2, stl
        ba = tl.call({"cmd": "balance", "account": setup["auth_col_a"], "property_id": PROPERTY_ID})
        bb = tl.call({"cmd": "balance", "account": setup["auth_col_b"], "property_id": PROPERTY_ID})
        assert int(ba["availableAtoms"]) == bal_a, (ba, bal_a)
        assert int(bb["availableAtoms"]) == bal_b, (bb, bal_b)
        assert int(ba["feeSinkAtoms"]) == fee_total
        assert int(ba["availableAtoms"]) + int(bb["availableAtoms"]) + int(ba["feeSinkAtoms"]) == 2 * INITIAL_BALANCE_ATOMS

        tl_metrics = tl.close()
        return {
            "mode_id": "mode1_cosign_baseline",
            "label": "Mode 1: Existing Co-Sign Baseline (Taproot 2-of-2 MuSig2, No Qproof)",
            "qproof_enabled": False,
            "optimistic_provisional": False,
            "verifier_system": None,
            "verifier_version": None,
            "assurance_kind": "classical_l1_cosign_only",
            "n_transitions": N_ROLLOVERS,
            "final_channel": curr_ch["address"],
            "final_accounting": {
                "col_a_atoms": bal_a,
                "col_b_atoms": bal_b,
                "fee_sink_atoms": fee_total,
                "total_conserved_atoms": bal_a + bal_b + fee_total,
                "settled_dest_a_atoms": int(ba["availableAtoms"]),
                "settled_dest_b_atoms": int(bb["availableAtoms"]),
                "withdraw_txids": [wa_txid, wb_txid],
            },
            "bytes": {
                "tx_vsize_vbytes": summarize_samples([float(x) for x in vsize_list]),
                "witness_bytes": summarize_samples([float(x) for x in witness_list]),
                "proof_blob_bytes": 0,
                "proof_envelope_bytes": 0,
            },
            "latency_ms": {
                "perceived_initial_ack": summarize_samples(ack_ms_list),
                "total_time_to_finality": summarize_samples(finality_ms_list),
                "components": {
                    "cosign": summarize_samples(cosign_ms_list),
                    "qproof_prove_node": summarize_samples([0.0] * N_ROLLOVERS),
                    "stage_provisional": summarize_samples([0.0] * N_ROLLOVERS),
                    "transport_ipc": summarize_samples([0.0] * N_ROLLOVERS),
                    "verifier_dispatch": summarize_samples([0.0] * N_ROLLOVERS),
                    "cryptographic_verify": summarize_samples([0.0] * N_ROLLOVERS),
                    "settlement_commit": summarize_samples(commit_ms_list),
                },
                "end_to_end_with_regtest_mine": summarize_samples(wall_mine_ms_list),
            },
            "throughput_tx_per_sec": {
                "perceived_ack_protocol": round(N_ROLLOVERS / batch_proto_s, 2),
                "verified_finality_protocol": round(N_ROLLOVERS / batch_proto_s, 2),
                "wall_including_regtest_mining": round(N_ROLLOVERS / batch_wall_s, 2),
            },
            "rust_process_metrics": tl_metrics,
            "sample_txids": [txids[0], txids[-1]],
        }
    finally:
        if tl.proc.poll() is None:
            tl.close()


# ------------------------------------------------------------------ Mode 2 & Mode 3 Shared Engine


def run_qproof_mode(
    *,
    mode_id: str,
    label: str,
    optimistic: bool,
    seed_prefix: int,
    node: RegtestBitcoind,
    lms_worker: JsonLineProcess,
) -> Tuple[Dict[str, Any], Dict[str, Any]]:
    """Runs Mode 2 (synchronous Qproof verification) or Mode 3 (optimistic provisional ->
    async verified finalization) on isolated Bitcoin Core regtest through `OptimisticChannelFinalityEngine`
    and `ZkVerifyV1` `Registry`."""
    tl = JsonLineProcess([str(TL_BIN)])
    async_worker = JsonLineProcess([NODE_BIN, str(LMS_WORKER)]) if optimistic else None
    executor = concurrent.futures.ThreadPoolExecutor(max_workers=1) if optimistic else None
    try:
        active_worker = async_worker if async_worker is not None else lms_worker
        tree_a, tree_b, lms_pub_a, lms_pub_b, keygen_ms = init_lms_pair(active_worker, mode_id)
        policy_id = sha256(f"TL-QPROOF-VERIFIER-02/policy/{mode_id}".encode("ascii"))
        anchor = sha256(f"TL-QPROOF-VERIFIER-02/anchor/{mode_id}".encode("ascii"))

        setup = fund_and_commit_channel(
            node=node,
            seed_prefix=seed_prefix,
            label=mode_id,
            lms_pub_a=lms_pub_a,
            lms_pub_b=lms_pub_b,
            policy_id=policy_id,
        )

        # Initialize OptimisticChannelFinalityEngine + register ZkSystem::QproofChannel (v1)
        r_init = tl.call(
            {
                "cmd": "opt_init",
                "network": "regtest",
                "genesis_hash": node.genesis_hash,
                "anchor": anchor.hex(),
                "require_actual_verification": True,
            }
        )
        assert r_init["ok"], r_init

        r_reg = tl.call(
            {
                "cmd": "opt_register_program",
                "height": 2,
                "arm": ARM_STR,
                "lms_pubkey_a_hex": lms_pub_a.hex(),
                "lms_pubkey_b_hex": lms_pub_b.hex(),
                "shadow_authority_id_hex": setup["shadow_auth_id"].hex(),
                "policy_id_hex": policy_id.hex(),
                "verifier_version": VERIFIER_VERSION,
                "max_verify_ms": "50",
            }
        )
        assert r_reg["ok"], r_reg
        program_id_hex = r_reg["programId"]
        vk_bytes = int(r_reg["vkBytes"])

        for acct in (setup["alice_addr"], setup["bob_addr"]):
            assert tl.call({"cmd": "opt_credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})["ok"]
        for ckey in ("commit_a", "commit_b"):
            cm = setup[ckey]
            r = tl.call(
                {
                    "cmd": "opt_apply_commit",
                    "block_height": cm["height"],
                    "raw_tx_hex": cm["raw_tx_hex"],
                    "parent_satoshis": cm["parent_satoshis"],
                    "parent_script_hex": cm["parent_script_hex"],
                }
            )
            assert r["ok"], r

        curr_ch = setup["c0"]
        curr_txid = setup["commit_a"]["txid"]
        curr_vout = 0
        curr_sats = CHANNEL_START_SATS
        bal_a = INITIAL_BALANCE_ATOMS
        bal_b = INITIAL_BALANCE_ATOMS
        fee_total = 0

        cosign_ms_list: List[float] = []
        prove_node_ms_list: List[float] = []
        prove_ipc_ms_list: List[float] = []
        stage_ms_list: List[float] = []
        transport_ms_list: List[float] = []
        dispatch_ms_list: List[float] = []
        verify_ms_list: List[float] = []
        commit_ms_list: List[float] = []
        ack_ms_list: List[float] = []
        finality_ms_list: List[float] = []
        ack_to_finality_gap_ms_list: List[float] = []
        wall_mine_ms_list: List[float] = []
        vsize_list: List[int] = []
        witness_list: List[int] = []
        proof_env_bytes_list: List[int] = []
        replay_records: List[Dict[str, Any]] = []

        t_batch_start = time.perf_counter_ns()
        for seq, (da, db, fee) in enumerate(DELTA_SCHEDULE, start=1):
            slot = seq - 1
            next_ch = derive_taproot_channel(
                seed_prefix=seed_prefix,
                epoch_idx=seq,
                label=mode_id,
                network_id=setup["network_id"],
                shadow_auth_id=setup["shadow_auth_id"],
                policy_id=policy_id,
            )
            next_sats = curr_sats - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS
            bal_a_after = bal_a + da
            bal_b_after = bal_b + db

            transition_digest = compute_transition_digest(
                network="regtest",
                arm_str=ARM_STR,
                prev_txid_display=curr_txid,
                prev_vout=curr_vout,
                prev_channel_spk=curr_ch["script_pubkey"],
                next_channel_spk=next_ch["script_pubkey"],
                rollover_seq=seq,
                property_id=PROPERTY_ID,
                balance_a_before=bal_a,
                balance_b_before=bal_b,
                delta_a=da,
                delta_b=db,
                fee_sink=fee,
                balance_a_after=bal_a_after,
                balance_b_after=bal_b_after,
                withdraw_authority_a=setup["auth_col_a"],
                withdraw_authority_b=setup["auth_col_b"],
                lms_pubkey_a=lms_pub_a,
                lms_pubkey_b=lms_pub_b,
                tap_manifest_next_commitment=next_ch["manifest_commitment"],
            )

            if not optimistic:
                # ---------------- MODE 2: SYNCHRONOUS ----------------
                # Prover must finish BEFORE L1 co-sign/hook & BEFORE returning ack.
                t_start_proto = time.perf_counter_ns()
                sig_a, sig_b, prove_node_ms, prove_ipc_ms = prove_lms_pair(
                    active_worker, tree_a, tree_b, slot, transition_digest, mode_id
                )
                hook_digest = compute_hook_digest(
                    transition_digest, sig_a, sig_b, next_ch["manifest_commitment"]
                )
                hook_str = format_qproof_hook(hook_digest)

                t_cs0 = time.perf_counter_ns()
                opret = encode_rollover_op_return(seq, PROPERTY_ID, da, db, fee, hook=hook_str)
                tx = build_signed_rollover_tx(
                    in_txid=curr_txid,
                    in_vout=curr_vout,
                    in_sats=curr_sats,
                    prev_ch=curr_ch,
                    next_spk=next_ch["script_pubkey"],
                    next_sats=next_sats,
                    op_return_payload=opret,
                    nonce_salt=f"{mode_id}:{seq}".encode(),
                )
                raw_hex = tx.serialize().hex()
                cosign_ms = (time.perf_counter_ns() - t_cs0) / 1e6

                t_mine0 = time.perf_counter_ns()
                acc = node.rpc.call("testmempoolaccept", [raw_hex])[0]
                assert acc["allowed"] is True, acc
                txid = node.rpc.call("sendrawtransaction", raw_hex)
                blk_hashes = node.mine(1)
                blk_h = node.height()
                blk_hash = blk_hashes[0]
                t_mine_ms = (time.perf_counter_ns() - t_mine0) / 1e6

                expiry_h = blk_h + EXPIRY_WINDOW_BLOCKS
                t_st0 = time.perf_counter_ns()
                ack = tl.call(
                    {
                        "cmd": "opt_submit_provisional",
                        "block_height": blk_h,
                        "block_hash": blk_hash,
                        "raw_tx_hex": raw_hex,
                        "parent_satoshis": curr_sats,
                        "parent_script_hex": curr_ch["script_pubkey"].hex(),
                        "program_id_hex": program_id_hex,
                        "verifier_version": VERIFIER_VERSION,
                        "expiry_height": expiry_h,
                        "property_id": PROPERTY_ID,
                        "tap_manifest_next_commitment_hex": next_ch["manifest_commitment"].hex(),
                    }
                )
                stage_ms = (time.perf_counter_ns() - t_st0) / 1e6
                assert ack["ok"] and ack["status"] == "Pending", ack

                t_fin0 = time.perf_counter_ns()
                proof_env = encode_taproot_proof_envelope(sig_a, sig_b, curr_ch, next_ch)
                proof_txid = sha256(f"proof_tx:{mode_id}:{seq}:{txid}".encode()).hex()
                fin = tl.call(
                    {
                        "cmd": "opt_finalize_with_proof",
                        "transition_txid": txid,
                        "proof_txid": proof_txid,
                        "actor": setup["auth_col_a"],
                        "current_height": blk_h,
                        "block_hash": blk_hash,
                        "verifier_version": VERIFIER_VERSION,
                        "transition_digest_hex": transition_digest.hex(),
                        "hook_digest_hex": hook_digest.hex(),
                        "proof_envelope_hex": proof_env.hex(),
                        "verifier_mode": "registry_dispatcher",
                    }
                )
                fin_rt_ms = (time.perf_counter_ns() - t_fin0) / 1e6
                assert fin["ok"] and fin["status"] == "Finalized", fin
                assert fin["assuranceKind"] == "actual_cryptographic"
                assert fin["verifierVersion"] == VERIFIER_VERSION
                assert fin["lmsSlotA"] == slot and fin["lmsSlotB"] == slot

                dispatch_ms = fin["dispatchUs"] / 1000.0
                verify_ms = fin["verifyUs"] / 1000.0
                commit_ms = fin["commitUs"] / 1000.0
                transport_ms = max(0.0, fin_rt_ms - (dispatch_ms + verify_ms + commit_ms))

                proto_total_ms = prove_ipc_ms + cosign_ms + stage_ms + fin_rt_ms
                perceived_ack_ms = proto_total_ms  # Synchronous mode: ack waits for full finality!
                finality_ms = proto_total_ms
                ack_gap_ms = 0.0
                wall_mine_ms = (time.perf_counter_ns() - t_start_proto) / 1e6

            else:
                # ---------------- MODE 3: OPTIMISTIC PROVISIONAL -> ASYNC FINALITY ----------------
                # Deterministic statement-bound hook requires ZERO LMS signatures before L1 co-sign!
                t_start_proto = time.perf_counter_ns()
                hook_digest = compute_provisional_hook_digest(
                    transition_digest, next_ch["manifest_commitment"]
                )
                hook_str = format_qproof_hook(hook_digest)

                # Launch async background Qproof generation immediately in parallel!
                assert executor is not None
                prove_future = executor.submit(
                    prove_lms_pair,
                    active_worker,
                    tree_a,
                    tree_b,
                    slot,
                    transition_digest,
                    mode_id,
                )

                # Phase 1: Immediate L1 co-sign + provisional staging -> fast ProvisionalAck!
                t_cs0 = time.perf_counter_ns()
                opret = encode_rollover_op_return(seq, PROPERTY_ID, da, db, fee, hook=hook_str)
                tx = build_signed_rollover_tx(
                    in_txid=curr_txid,
                    in_vout=curr_vout,
                    in_sats=curr_sats,
                    prev_ch=curr_ch,
                    next_spk=next_ch["script_pubkey"],
                    next_sats=next_sats,
                    op_return_payload=opret,
                    nonce_salt=f"{mode_id}:{seq}".encode(),
                )
                raw_hex = tx.serialize().hex()
                cosign_ms = (time.perf_counter_ns() - t_cs0) / 1e6

                t_mine0 = time.perf_counter_ns()
                acc = node.rpc.call("testmempoolaccept", [raw_hex])[0]
                assert acc["allowed"] is True, acc
                txid = node.rpc.call("sendrawtransaction", raw_hex)
                blk_hashes = node.mine(1)
                blk_h = node.height()
                blk_hash = blk_hashes[0]
                t_mine_ms = (time.perf_counter_ns() - t_mine0) / 1e6

                expiry_h = blk_h + EXPIRY_WINDOW_BLOCKS
                t_st0 = time.perf_counter_ns()
                ack = tl.call(
                    {
                        "cmd": "opt_submit_provisional",
                        "block_height": blk_h,
                        "block_hash": blk_hash,
                        "raw_tx_hex": raw_hex,
                        "parent_satoshis": curr_sats,
                        "parent_script_hex": curr_ch["script_pubkey"].hex(),
                        "program_id_hex": program_id_hex,
                        "verifier_version": VERIFIER_VERSION,
                        "expiry_height": expiry_h,
                        "property_id": PROPERTY_ID,
                        "tap_manifest_next_commitment_hex": next_ch["manifest_commitment"].hex(),
                    }
                )
                stage_ms = (time.perf_counter_ns() - t_st0) / 1e6
                assert ack["ok"] and ack["status"] == "Pending", ack

                # Perceived initial acknowledgment latency (excludes regtest mining):
                # ONLY classical co-sign + provisional staging (NO Qproof prove/verify wait!).
                perceived_ack_ms = cosign_ms + stage_ms

                # Verify provisional isolation: finalized_book still holds C_{seq-1} unretired!
                if seq == 1 or seq == N_ROLLOVERS:
                    check_prev = tl.call({"cmd": "opt_channel_balances", "channel": curr_ch["address"]})
                    assert check_prev["ok"] and check_prev["retired"] is False, check_prev
                    check_next = tl.call({"cmd": "opt_channel_balances", "channel": next_ch["address"]})
                    assert check_next["ok"] is False, "provisional destination must not exist in finalized_book!"

                # Phase 2: Await background Qproof prover, transport proof envelope, dispatch, verify & commit!
                sig_a, sig_b, prove_node_ms, prove_ipc_ms = prove_future.result()

                t_fin0 = time.perf_counter_ns()
                proof_env = encode_taproot_proof_envelope(sig_a, sig_b, curr_ch, next_ch)
                proof_txid = sha256(f"proof_tx:{mode_id}:{seq}:{txid}".encode()).hex()
                fin = tl.call(
                    {
                        "cmd": "opt_finalize_with_proof",
                        "transition_txid": txid,
                        "proof_txid": proof_txid,
                        "actor": setup["auth_col_a"],
                        "current_height": blk_h,
                        "block_hash": blk_hash,
                        "verifier_version": VERIFIER_VERSION,
                        "transition_digest_hex": transition_digest.hex(),
                        "hook_digest_hex": hook_digest.hex(),
                        "proof_envelope_hex": proof_env.hex(),
                        "verifier_mode": "registry_dispatcher",
                    }
                )
                fin_rt_ms = (time.perf_counter_ns() - t_fin0) / 1e6
                assert fin["ok"] and fin["status"] == "Finalized", fin
                assert fin["assuranceKind"] == "actual_cryptographic"
                assert fin["verifierVersion"] == VERIFIER_VERSION
                assert fin["lmsSlotA"] == slot and fin["lmsSlotB"] == slot

                dispatch_ms = fin["dispatchUs"] / 1000.0
                verify_ms = fin["verifyUs"] / 1000.0
                commit_ms = fin["commitUs"] / 1000.0
                transport_ms = max(0.0, fin_rt_ms - (dispatch_ms + verify_ms + commit_ms))

                # Total protocol time to finality reflects true overlap between cosign+stage and async prove:
                # max(cosign + stage, prove_ipc) + transport + dispatch + verify + commit.
                finality_ms = max(perceived_ack_ms, prove_ipc_ms) + fin_rt_ms
                ack_gap_ms = max(0.0, finality_ms - perceived_ack_ms)
                wall_mine_ms = (time.perf_counter_ns() - t_start_proto) / 1e6

            cosign_ms_list.append(cosign_ms)
            prove_node_ms_list.append(prove_node_ms)
            prove_ipc_ms_list.append(prove_ipc_ms)
            stage_ms_list.append(stage_ms)
            transport_ms_list.append(transport_ms)
            dispatch_ms_list.append(dispatch_ms)
            verify_ms_list.append(verify_ms)
            commit_ms_list.append(commit_ms)
            ack_ms_list.append(perceived_ack_ms)
            finality_ms_list.append(finality_ms)
            ack_to_finality_gap_ms_list.append(ack_gap_ms)
            wall_mine_ms_list.append(wall_mine_ms)
            vsize_list.append(int(acc["vsize"]))
            witness_list.append(tx.witness_bytes())
            proof_env_bytes_list.append(len(proof_env))

            replay_records.append(
                {
                    "seq": seq,
                    "txid": txid,
                    "proof_txid": proof_txid,
                    "block_height": blk_h,
                    "block_hash": blk_hash,
                    "expiry_height": expiry_h,
                    "raw_tx_hex": raw_hex,
                    "parent_satoshis": curr_sats,
                    "parent_script_hex": curr_ch["script_pubkey"].hex(),
                    "tap_manifest_next_commitment_hex": next_ch["manifest_commitment"].hex(),
                    "transition_digest_hex": transition_digest.hex(),
                    "hook_digest_hex": hook_digest.hex(),
                    "proof_envelope_hex": proof_env.hex(),
                }
            )

            bal_a = bal_a_after
            bal_b = bal_b_after
            fee_total += fee
            curr_ch = next_ch
            curr_txid = txid
            curr_sats = next_sats

        batch_wall_s = (time.perf_counter_ns() - t_batch_start) / 1e9
        tip_h = node.height()
        tip_hash = node.rpc.call("getblockhash", tip_h)
        pre_withdraw_snap = tl.call({"cmd": "opt_snapshot", "block_height": tip_h, "block_hash": tip_hash})
        assert pre_withdraw_snap["ok"]
        assert pre_withdraw_snap["pendingCount"] == 0
        assert pre_withdraw_snap["finalizedCount"] == N_ROLLOVERS
        assert pre_withdraw_snap["zkReceiptCount"] == N_ROLLOVERS
        assert pre_withdraw_snap["zkStatementCount"] == N_ROLLOVERS
        assert pre_withdraw_snap["spentLmsSlotCount"] == 2 * N_ROLLOVERS

        # Final 7-block withdrawal settlement for both columns
        wa_txid, wa_hex, wa_sats, wa_spk, dest_a = build_withdraw_tx(
            node, setup["priv_col_a"], 0x320000 + seed_prefix * 10 + 1, 0
        )
        assert tl.call({"cmd": "opt_apply_withdraw", "block_height": node.height(), "raw_tx_hex": wa_hex, "parent_satoshis": wa_sats, "parent_script_hex": wa_spk.hex()})["ok"]
        wb_txid, wb_hex, wb_sats, wb_spk, dest_b = build_withdraw_tx(
            node, setup["priv_col_b"], 0x320000 + seed_prefix * 10 + 2, 1
        )
        assert tl.call({"cmd": "opt_apply_withdraw", "block_height": node.height(), "raw_tx_hex": wb_hex, "parent_satoshis": wb_sats, "parent_script_hex": wb_spk.hex()})["ok"]
        node.mine(DISPUTE_WINDOW_BLOCKS)
        stl = tl.call({"cmd": "opt_settle_withdrawals", "block_height": node.height()})
        assert stl["ok"] and stl["settledCount"] == 2, stl
        ba = tl.call({"cmd": "opt_balance", "account": setup["auth_col_a"], "property_id": PROPERTY_ID})
        bb = tl.call({"cmd": "opt_balance", "account": setup["auth_col_b"], "property_id": PROPERTY_ID})
        assert int(ba["availableAtoms"]) == bal_a, (ba, bal_a)
        assert int(bb["availableAtoms"]) == bal_b, (bb, bal_b)
        assert int(ba["feeSinkAtoms"]) == fee_total
        assert int(ba["availableAtoms"]) + int(bb["availableAtoms"]) + int(ba["feeSinkAtoms"]) == 2 * INITIAL_BALANCE_ATOMS

        ack_proto_s = sum(ack_ms_list) / 1000.0
        fin_proto_s = sum(finality_ms_list) / 1000.0
        tl_metrics = tl.close()
        worker_metrics = async_worker.close() if async_worker is not None else lms_worker.metrics()

        report = {
            "mode_id": mode_id,
            "label": label,
            "qproof_enabled": True,
            "optimistic_provisional": optimistic,
            "hook_binding_mode": "statement_bound_pre_proof (QPVM/TL-OPT-HOOK/v1)"
            if optimistic
            else "signature_bound_sync (QPVM/TL-HOOK/v1)",
            "verifier_system": "ZkSystem::QproofChannel (code=3)",
            "verifier_effect": "ZkEffect::ChannelTransitionAuth (code=2)",
            "verifier_version": VERIFIER_VERSION,
            "assurance_kind": "actual_cryptographic",
            "program_id": program_id_hex,
            "vk_bytes": vk_bytes,
            "lms_tree_pair_keygen_ms": round(keygen_ms, 3),
            "n_transitions": N_ROLLOVERS,
            "final_channel": curr_ch["address"],
            "pre_withdraw_snapshot": pre_withdraw_snap,
            "final_accounting": {
                "col_a_atoms": bal_a,
                "col_b_atoms": bal_b,
                "fee_sink_atoms": fee_total,
                "total_conserved_atoms": bal_a + bal_b + fee_total,
                "settled_dest_a_atoms": int(ba["availableAtoms"]),
                "settled_dest_b_atoms": int(bb["availableAtoms"]),
                "withdraw_txids": [wa_txid, wb_txid],
            },
            "bytes": {
                "tx_vsize_vbytes": summarize_samples([float(x) for x in vsize_list]),
                "witness_bytes": summarize_samples([float(x) for x in witness_list]),
                "proof_blob_bytes": 3170,
                "proof_envelope_bytes": int(proof_env_bytes_list[0]),
                "proof_breakdown": {
                    "zk_envelope_prefix_bytes": 4,
                    "lms_sig_a_bytes": 1292,
                    "lms_sig_b_bytes": 1292,
                    "tap_prev_opening_bytes": 293,
                    "tap_next_opening_bytes": 293,
                },
            },
            "latency_ms": {
                "perceived_initial_ack": summarize_samples(ack_ms_list),
                "total_time_to_finality": summarize_samples(finality_ms_list),
                "ack_to_finality_gap": summarize_samples(ack_to_finality_gap_ms_list),
                "components": {
                    "cosign": summarize_samples(cosign_ms_list),
                    "qproof_prove_node": summarize_samples(prove_node_ms_list),
                    "qproof_prove_with_ipc": summarize_samples(prove_ipc_ms_list),
                    "stage_provisional": summarize_samples(stage_ms_list),
                    "transport_ipc": summarize_samples(transport_ms_list),
                    "verifier_dispatch": summarize_samples(dispatch_ms_list),
                    "cryptographic_verify": summarize_samples(verify_ms_list),
                    "settlement_commit": summarize_samples(commit_ms_list),
                },
                "end_to_end_with_regtest_mine": summarize_samples(wall_mine_ms_list),
            },
            "throughput_tx_per_sec": {
                "perceived_ack_protocol_single_channel": round(N_ROLLOVERS / ack_proto_s, 2),
                "verified_finality_protocol_single_channel": round(N_ROLLOVERS / fin_proto_s, 2),
                "wall_including_regtest_mining": round(N_ROLLOVERS / batch_wall_s, 2),
            },
            "rust_process_metrics": tl_metrics,
            "prover_worker_metrics": worker_metrics,
            "sample_txids": [replay_records[0]["txid"], replay_records[-1]["txid"]],
        }
        replay_bundle = {
            "genesis_hash": node.genesis_hash,
            "anchor_hex": anchor.hex(),
            "lms_pubkey_a_hex": lms_pub_a.hex(),
            "lms_pubkey_b_hex": lms_pub_b.hex(),
            "shadow_authority_id_hex": setup["shadow_auth_id"].hex(),
            "policy_id_hex": policy_id.hex(),
            "program_id_hex": program_id_hex,
            "alice_addr": setup["alice_addr"],
            "bob_addr": setup["bob_addr"],
            "auth_col_a": setup["auth_col_a"],
            "commit_a": setup["commit_a"],
            "commit_b": setup["commit_b"],
            "records": replay_records,
            "tip_height": tip_h,
            "tip_hash": tip_hash,
            "expected_state_root": pre_withdraw_snap["finalizedStateRoot"],
            "expected_final_channel": curr_ch["address"],
            "expected_col_a": bal_a,
            "expected_col_b": bal_b,
            "expected_fee_sink": fee_total,
        }
        return report, replay_bundle
    finally:
        if executor is not None:
            executor.shutdown(wait=True)
        if async_worker is not None and async_worker.proc.poll() is None:
            async_worker.close()
        if tl.proc.poll() is None:
            tl.close()


# ------------------------------------------------------------------ Multi-Channel Pipelined Throughput


def run_pipelined_multichannel_throughput(node: RegtestBitcoind, k_channels: int = 4, rounds: int = 8) -> Dict[str, Any]:
    """Measures true overlapped multi-channel optimistic throughput across K independent
    channels (K * rounds = 32 transitions) with K parallel Node LMS workers feeding one
    single-core `OptimisticChannelFinalityEngine` Rust verifier."""
    tl = JsonLineProcess([str(TL_BIN)])
    workers = [JsonLineProcess([NODE_BIN, str(LMS_WORKER)]) for _ in range(k_channels)]
    pool = concurrent.futures.ThreadPoolExecutor(max_workers=k_channels)
    try:
        anchor = sha256(b"TL-QPROOF-VERIFIER-02/anchor/pipelined_k4")
        assert tl.call(
            {
                "cmd": "opt_init",
                "network": "regtest",
                "genesis_hash": node.genesis_hash,
                "anchor": anchor.hex(),
                "require_actual_verification": True,
            }
        )["ok"]

        channels = []
        for idx in range(k_channels):
            ta, tb, pa, pb, _ = init_lms_pair(workers[idx], f"pipe_ch{idx}")
            pol = sha256(f"TL-QPROOF-VERIFIER-02/policy/pipe_{idx}".encode())
            setup = fund_and_commit_channel(
                node=node,
                seed_prefix=40 + idx,
                label=f"pipe_ch{idx}",
                lms_pub_a=pa,
                lms_pub_b=pb,
                policy_id=pol,
            )
            reg = tl.call(
                {
                    "cmd": "opt_register_program",
                    "height": 2,
                    "arm": ARM_STR,
                    "lms_pubkey_a_hex": pa.hex(),
                    "lms_pubkey_b_hex": pb.hex(),
                    "shadow_authority_id_hex": setup["shadow_auth_id"].hex(),
                    "policy_id_hex": pol.hex(),
                    "verifier_version": VERIFIER_VERSION,
                    "max_verify_ms": "50",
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
                    "tree_a": ta,
                    "tree_b": tb,
                    "lms_pub_a": pa,
                    "lms_pub_b": pb,
                    "policy_id": pol,
                    "program_id": reg["programId"],
                    "setup": setup,
                    "curr_ch": setup["c0"],
                    "curr_txid": setup["commit_a"]["txid"],
                    "curr_sats": CHANNEL_START_SATS,
                    "bal_a": INITIAL_BALANCE_ATOMS,
                    "bal_b": INITIAL_BALANCE_ATOMS,
                }
            )

        blk_h = node.height()
        blk_hash = node.rpc.call("getblockhash", blk_h)
        ack_ms_samples: List[float] = []
        fin_ms_samples: List[float] = []
        total_txs = k_channels * rounds

        # Measure pure protocol pipelined throughput across K channels x `rounds` epochs
        t_all_start = time.perf_counter_ns()
        for r_idx in range(rounds):
            seq = r_idx + 1
            da, db, fee = DELTA_SCHEDULE[r_idx]
            round_pending = []

            # Wave 1: Co-sign & provisionally acknowledge ALL K channels before awaiting proofs!
            for ch in channels:
                t_tx0 = time.perf_counter_ns()
                next_ch = derive_taproot_channel(
                    seed_prefix=40 + ch["idx"],
                    epoch_idx=seq,
                    label=f"pipe_ch{ch['idx']}",
                    network_id=ch["setup"]["network_id"],
                    shadow_auth_id=ch["setup"]["shadow_auth_id"],
                    policy_id=ch["policy_id"],
                )
                next_sats = ch["curr_sats"] - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS
                bal_a_after = ch["bal_a"] + da
                bal_b_after = ch["bal_b"] + db
                td = compute_transition_digest(
                    network="regtest",
                    arm_str=ARM_STR,
                    prev_txid_display=ch["curr_txid"],
                    prev_vout=0,
                    prev_channel_spk=ch["curr_ch"]["script_pubkey"],
                    next_channel_spk=next_ch["script_pubkey"],
                    rollover_seq=seq,
                    property_id=PROPERTY_ID,
                    balance_a_before=ch["bal_a"],
                    balance_b_before=ch["bal_b"],
                    delta_a=da,
                    delta_b=db,
                    fee_sink=fee,
                    balance_a_after=bal_a_after,
                    balance_b_after=bal_b_after,
                    withdraw_authority_a=ch["setup"]["auth_col_a"],
                    withdraw_authority_b=ch["setup"]["auth_col_b"],
                    lms_pubkey_a=ch["lms_pub_a"],
                    lms_pubkey_b=ch["lms_pub_b"],
                    tap_manifest_next_commitment=next_ch["manifest_commitment"],
                )
                hd = compute_provisional_hook_digest(td, next_ch["manifest_commitment"])
                fut = pool.submit(
                    prove_lms_pair,
                    workers[ch["idx"]],
                    ch["tree_a"],
                    ch["tree_b"],
                    r_idx,
                    td,
                    f"pipe_{ch['idx']}_{seq}",
                )
                opret = encode_rollover_op_return(seq, PROPERTY_ID, da, db, fee, hook=format_qproof_hook(hd))
                tx = build_signed_rollover_tx(
                    in_txid=ch["curr_txid"],
                    in_vout=0,
                    in_sats=ch["curr_sats"],
                    prev_ch=ch["curr_ch"],
                    next_spk=next_ch["script_pubkey"],
                    next_sats=next_sats,
                    op_return_payload=opret,
                    nonce_salt=f"pipe:{ch['idx']}:{seq}".encode(),
                )
                raw_hex = tx.serialize().hex()
                txid = tx.txid()
                ack = tl.call(
                    {
                        "cmd": "opt_submit_provisional",
                        "block_height": blk_h + seq,
                        "block_hash": blk_hash,
                        "raw_tx_hex": raw_hex,
                        "parent_satoshis": ch["curr_sats"],
                        "parent_script_hex": ch["curr_ch"]["script_pubkey"].hex(),
                        "program_id_hex": ch["program_id"],
                        "verifier_version": VERIFIER_VERSION,
                        "expiry_height": blk_h + seq + EXPIRY_WINDOW_BLOCKS,
                        "property_id": PROPERTY_ID,
                        "tap_manifest_next_commitment_hex": next_ch["manifest_commitment"].hex(),
                    }
                )
                assert ack["ok"] and ack["status"] == "Pending", ack
                ack_ms_samples.append((time.perf_counter_ns() - t_tx0) / 1e6)
                round_pending.append((ch, next_ch, next_sats, bal_a_after, bal_b_after, td, hd, txid, fut, t_tx0))

            # Wave 2: Drain all K async proofs and verify/commit in Rust
            for ch, next_ch, next_sats, bal_a_after, bal_b_after, td, hd, txid, fut, t_tx0 in round_pending:
                sig_a, sig_b, _, _ = fut.result()
                env = encode_taproot_proof_envelope(sig_a, sig_b, ch["curr_ch"], next_ch)
                fin = tl.call(
                    {
                        "cmd": "opt_finalize_with_proof",
                        "transition_txid": txid,
                        "proof_txid": sha256(f"pipe_fin:{ch['idx']}:{seq}:{txid}".encode()).hex(),
                        "actor": ch["setup"]["auth_col_a"],
                        "current_height": blk_h + seq,
                        "block_hash": blk_hash,
                        "verifier_version": VERIFIER_VERSION,
                        "transition_digest_hex": td.hex(),
                        "hook_digest_hex": hd.hex(),
                        "proof_envelope_hex": env.hex(),
                        "verifier_mode": "registry_dispatcher",
                    }
                )
                assert fin["ok"] and fin["status"] == "Finalized", fin
                fin_ms_samples.append((time.perf_counter_ns() - t_tx0) / 1e6)
                ch["curr_ch"] = next_ch
                ch["curr_txid"] = txid
                ch["curr_sats"] = next_sats
                ch["bal_a"] = bal_a_after
                ch["bal_b"] = bal_b_after

        total_wall_s = (time.perf_counter_ns() - t_all_start) / 1e9
        ack_sum_s = sum(ack_ms_samples) / 1000.0
        snap = tl.call({"cmd": "opt_snapshot", "block_height": blk_h + rounds, "block_hash": blk_hash})
        assert snap["finalizedCount"] == total_txs and snap["pendingCount"] == 0, snap
        tl_metrics = tl.close()
        return {
            "k_concurrent_channels": k_channels,
            "rounds_per_channel": rounds,
            "total_finalized_transitions": total_txs,
            "perceived_ack_latency_ms": summarize_samples(ack_ms_samples),
            "total_finality_latency_ms": summarize_samples(fin_ms_samples),
            "provisional_ack_burst_tx_per_sec": round(total_txs / ack_sum_s, 2),
            "pipelined_verified_finality_tx_per_sec": round(total_txs / total_wall_s, 2),
            "wall_total_ms": round(total_wall_s * 1000.0, 2),
            "rust_process_metrics": tl_metrics,
        }
    finally:
        pool.shutdown(wait=True)
        for w in workers:
            if w.proc.poll() is None:
                w.close()
        if tl.proc.poll() is None:
            tl.close()


# ------------------------------------------------------------------ Independent Replay Gate


def run_independent_replay_gate(bundle: Dict[str, Any]) -> Dict[str, Any]:
    """Replays all 30 mined Mode 3 transitions + verified Qproof envelopes inside a brand-new
    cold `tradelayer-pqsb-rollover` process and asserts bit-for-bit state-root & accounting parity."""
    tl = JsonLineProcess([str(TL_BIN)])
    try:
        assert tl.call(
            {
                "cmd": "opt_init",
                "network": "regtest",
                "genesis_hash": bundle["genesis_hash"],
                "anchor": bundle["anchor_hex"],
                "require_actual_verification": True,
            }
        )["ok"]
        reg = tl.call(
            {
                "cmd": "opt_register_program",
                "height": 2,
                "arm": ARM_STR,
                "lms_pubkey_a_hex": bundle["lms_pubkey_a_hex"],
                "lms_pubkey_b_hex": bundle["lms_pubkey_b_hex"],
                "shadow_authority_id_hex": bundle["shadow_authority_id_hex"],
                "policy_id_hex": bundle["policy_id_hex"],
                "verifier_version": VERIFIER_VERSION,
                "max_verify_ms": "50",
            }
        )
        assert reg["ok"] and reg["programId"] == bundle["program_id_hex"], reg
        for acct in (bundle["alice_addr"], bundle["bob_addr"]):
            assert tl.call({"cmd": "opt_credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})["ok"]
        for ckey in ("commit_a", "commit_b"):
            cm = bundle[ckey]
            assert tl.call({"cmd": "opt_apply_commit", "block_height": cm["height"], "raw_tx_hex": cm["raw_tx_hex"], "parent_satoshis": cm["parent_satoshis"], "parent_script_hex": cm["parent_script_hex"]})["ok"]

        t0 = time.perf_counter_ns()
        for rec in bundle["records"]:
            ack = tl.call(
                {
                    "cmd": "opt_submit_provisional",
                    "block_height": rec["block_height"],
                    "block_hash": rec["block_hash"],
                    "raw_tx_hex": rec["raw_tx_hex"],
                    "parent_satoshis": rec["parent_satoshis"],
                    "parent_script_hex": rec["parent_script_hex"],
                    "program_id_hex": bundle["program_id_hex"],
                    "verifier_version": VERIFIER_VERSION,
                    "expiry_height": rec["expiry_height"],
                    "property_id": PROPERTY_ID,
                    "tap_manifest_next_commitment_hex": rec["tap_manifest_next_commitment_hex"],
                }
            )
            assert ack["ok"] and ack["status"] == "Pending", ack
            fin = tl.call(
                {
                    "cmd": "opt_finalize_with_proof",
                    "transition_txid": rec["txid"],
                    "proof_txid": rec["proof_txid"],
                    "actor": bundle["auth_col_a"],
                    "current_height": rec["block_height"],
                    "block_hash": rec["block_hash"],
                    "verifier_version": VERIFIER_VERSION,
                    "transition_digest_hex": rec["transition_digest_hex"],
                    "hook_digest_hex": rec["hook_digest_hex"],
                    "proof_envelope_hex": rec["proof_envelope_hex"],
                    "verifier_mode": "registry_dispatcher",
                }
            )
            assert fin["ok"] and fin["status"] == "Finalized", fin
            assert fin["assuranceKind"] == "actual_cryptographic"

        replay_ms = (time.perf_counter_ns() - t0) / 1e6
        snap = tl.call({"cmd": "opt_snapshot", "block_height": bundle["tip_height"], "block_hash": bundle["tip_hash"]})
        ch_bal = tl.call({"cmd": "opt_channel_balances", "channel": bundle["expected_final_channel"]})
        bal_sink = tl.call({"cmd": "opt_balance", "account": bundle["alice_addr"], "property_id": PROPERTY_ID})

        root_match = snap["finalizedStateRoot"] == bundle["expected_state_root"]
        acct_match = (
            int(ch_bal["A"]["1"]) == bundle["expected_col_a"]
            and int(ch_bal["B"]["1"]) == bundle["expected_col_b"]
            and int(bal_sink["feeSinkAtoms"]) == bundle["expected_fee_sink"]
        )
        passed = root_match and acct_match and snap["finalizedCount"] == len(bundle["records"])
        assert passed, (snap, ch_bal, bal_sink)
        tl.close()
        return {
            "gate": "G_REPLAY_EQUIVALENCE",
            "pass": passed,
            "replayed_transitions": len(bundle["records"]),
            "replay_wall_ms": round(replay_ms, 2),
            "expected_state_root": bundle["expected_state_root"],
            "replayed_state_root": snap["finalizedStateRoot"],
            "state_root_bit_identical": root_match,
            "accounting_exact_match": acct_match,
            "col_a_atoms": int(ch_bal["A"]["1"]),
            "col_b_atoms": int(ch_bal["B"]["1"]),
            "fee_sink_atoms": int(bal_sink["feeSinkAtoms"]),
            "zk_receipt_count": snap["zkReceiptCount"],
            "spent_lms_slot_count": snap["spentLmsSlotCount"],
        }
    finally:
        if tl.proc.poll() is None:
            tl.close()


# ------------------------------------------------------------------ Fail-Closed Acceptance Gates (A1..A9)


def run_fail_closed_acceptance_gates(node: RegtestBitcoind, lms_worker: JsonLineProcess) -> List[Dict[str, Any]]:
    """Executes all 9 live fail-closed acceptance gates on isolated regtest."""
    gates: List[Dict[str, Any]] = []
    tl = JsonLineProcess([str(TL_BIN)])
    try:
        tree_a, tree_b, lms_pub_a, lms_pub_b, _ = init_lms_pair(lms_worker, "gates_neg")
        policy_id = sha256(b"TL-QPROOF-VERIFIER-02/policy/gates_neg")
        anchor = sha256(b"TL-QPROOF-VERIFIER-02/anchor/gates_neg")
        setup = fund_and_commit_channel(
            node=node,
            seed_prefix=77,
            label="gates_neg",
            lms_pub_a=lms_pub_a,
            lms_pub_b=lms_pub_b,
            policy_id=policy_id,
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
        reg_v1 = tl.call(
            {
                "cmd": "opt_register_program",
                "height": 2,
                "arm": ARM_STR,
                "lms_pubkey_a_hex": lms_pub_a.hex(),
                "lms_pubkey_b_hex": lms_pub_b.hex(),
                "shadow_authority_id_hex": setup["shadow_auth_id"].hex(),
                "policy_id_hex": policy_id.hex(),
                "verifier_version": 1,
                "max_verify_ms": "50",
            }
        )
        assert reg_v1["ok"], reg_v1
        pid_v1 = reg_v1["programId"]

        reg_v2 = tl.call(
            {
                "cmd": "opt_register_program",
                "height": 2,
                "arm": ARM_STR,
                "lms_pubkey_a_hex": lms_pub_a.hex(),
                "lms_pubkey_b_hex": lms_pub_b.hex(),
                "shadow_authority_id_hex": setup["shadow_auth_id"].hex(),
                "policy_id_hex": policy_id.hex(),
                "verifier_version": 2,
                "max_verify_ms": "50",
            }
        )
        assert reg_v2["ok"], reg_v2
        pid_v2 = reg_v2["programId"]

        for acct in (setup["alice_addr"], setup["bob_addr"]):
            assert tl.call({"cmd": "opt_credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})["ok"]
        for ckey in ("commit_a", "commit_b"):
            cm = setup[ckey]
            assert tl.call({"cmd": "opt_apply_commit", "block_height": cm["height"], "raw_tx_hex": cm["raw_tx_hex"], "parent_satoshis": cm["parent_satoshis"], "parent_script_hex": cm["parent_script_hex"]})["ok"]

        curr_ch = setup["c0"]
        curr_txid = setup["commit_a"]["txid"]
        curr_sats = CHANNEL_START_SATS
        bal_a = INITIAL_BALANCE_ATOMS
        bal_b = INITIAL_BALANCE_ATOMS
        seq_counter = 1
        epoch_nonce = 1

        def build_candidate(
            *,
            salt: str,
            da: int = 100_000,
            db: int = -100_000,
            fee: int = 0,
        ) -> Dict[str, Any]:
            nonlocal epoch_nonce
            epoch_nonce += 1
            nxt = derive_taproot_channel(
                seed_prefix=77,
                epoch_idx=epoch_nonce,
                label=f"gates_{salt}",
                network_id=setup["network_id"],
                shadow_auth_id=setup["shadow_auth_id"],
                policy_id=policy_id,
            )
            next_sats = curr_sats - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS
            td = compute_transition_digest(
                network="regtest",
                arm_str=ARM_STR,
                prev_txid_display=curr_txid,
                prev_vout=0,
                prev_channel_spk=curr_ch["script_pubkey"],
                next_channel_spk=nxt["script_pubkey"],
                rollover_seq=seq_counter,
                property_id=PROPERTY_ID,
                balance_a_before=bal_a,
                balance_b_before=bal_b,
                delta_a=da,
                delta_b=db,
                fee_sink=fee,
                balance_a_after=bal_a + da,
                balance_b_after=bal_b + db,
                withdraw_authority_a=setup["auth_col_a"],
                withdraw_authority_b=setup["auth_col_b"],
                lms_pubkey_a=lms_pub_a,
                lms_pubkey_b=lms_pub_b,
                tap_manifest_next_commitment=nxt["manifest_commitment"],
            )
            hd = compute_provisional_hook_digest(td, nxt["manifest_commitment"])
            opret = encode_rollover_op_return(seq_counter, PROPERTY_ID, da, db, fee, hook=format_qproof_hook(hd))
            tx = build_signed_rollover_tx(
                in_txid=curr_txid,
                in_vout=0,
                in_sats=curr_sats,
                prev_ch=curr_ch,
                next_spk=nxt["script_pubkey"],
                next_sats=next_sats,
                op_return_payload=opret,
                nonce_salt=f"gate:{salt}:{epoch_nonce}".encode(),
            )
            return {
                "next_ch": nxt,
                "next_sats": next_sats,
                "tx": tx,
                "raw_hex": tx.serialize().hex(),
                "txid": tx.txid(),
                "td": td,
                "hd": hd,
                "da": da,
                "db": db,
                "fee": fee,
            }

        def snap_root() -> Tuple[int, str, str]:
            h = node.height()
            bh = node.rpc.call("getblockhash", h)
            s = tl.call({"cmd": "opt_snapshot", "block_height": h, "block_hash": bh})
            return h, bh, s["finalizedStateRoot"]

        # ---------- A1: Missing proof + Provisional value lock + Expiry atomic recovery ----------
        h0, bh0, root0 = snap_root()
        c1 = build_candidate(salt="a1_missing")
        ack1 = tl.call(
            {
                "cmd": "opt_submit_provisional",
                "block_height": h0,
                "block_hash": bh0,
                "raw_tx_hex": c1["raw_hex"],
                "parent_satoshis": curr_sats,
                "parent_script_hex": curr_ch["script_pubkey"].hex(),
                "program_id_hex": pid_v1,
                "verifier_version": 1,
                "expiry_height": h0 + 2,
                "property_id": PROPERTY_ID,
                "tap_manifest_next_commitment_hex": c1["next_ch"]["manifest_commitment"].hex(),
            }
        )
        assert ack1["ok"] and ack1["status"] == "Pending", ack1
        # Attempt withdrawal while Pending -> MUST be rejected (ProvisionalValueLocked)!
        _, w_hex, w_sats, w_spk, _ = build_withdraw_tx(node, setup["priv_col_a"], 0x390001, 0)
        w_res = tl.call({"cmd": "opt_apply_withdraw", "block_height": node.height(), "raw_tx_hex": w_hex, "parent_satoshis": w_sats, "parent_script_hex": w_spk.hex()})
        assert w_res["ok"] is False and "ProvisionalValueLocked" in w_res["error"], w_res
        # Expire pending past expiry_height -> zero final settlement effects!
        exp1 = tl.call({"cmd": "opt_expire_pending", "current_height": h0 + 3})
        assert exp1["ok"] and c1["txid"] in exp1["expiredTxids"] and exp1["pendingCount"] == 0, exp1
        aud1 = tl.call({"cmd": "opt_audit_status", "transition_txid": c1["txid"]})
        root_after_a1 = tl.call({"cmd": "opt_snapshot", "block_height": h0, "block_hash": bh0})["finalizedStateRoot"]
        gates.append(
            {
                "gate": "A1_MISSING_PROOF_VALUE_LOCK_AND_EXPIRY_RECOVERY",
                "pass": (aud1["status"] == "Expired" and root_after_a1 == root0 and "ProvisionalValueLocked" in w_res["error"]),
                "withdraw_blocked_error": w_res["error"],
                "post_expiry_status": aud1["status"],
                "finalized_state_root_unchanged": root_after_a1 == root0,
            }
        )

        # ---------- A2: Cryptographically valid proof submitted AFTER expiry -> ProofExpired ----------
        h2, bh2, root2 = snap_root()
        c2 = build_candidate(salt="a2_expired")
        ack2 = tl.call(
            {
                "cmd": "opt_submit_provisional",
                "block_height": h2,
                "block_hash": bh2,
                "raw_tx_hex": c2["raw_hex"],
                "parent_satoshis": curr_sats,
                "parent_script_hex": curr_ch["script_pubkey"].hex(),
                "program_id_hex": pid_v1,
                "verifier_version": 1,
                "expiry_height": h2 + 1,
                "property_id": PROPERTY_ID,
                "tap_manifest_next_commitment_hex": c2["next_ch"]["manifest_commitment"].hex(),
            }
        )
        assert ack2["ok"], ack2
        sa2, sb2, _, _ = prove_lms_pair(lms_worker, tree_a, tree_b, 0, c2["td"], "a2_exp")
        env2 = encode_taproot_proof_envelope(sa2, sb2, curr_ch, c2["next_ch"])
        fin2 = tl.call(
            {
                "cmd": "opt_finalize_with_proof",
                "transition_txid": c2["txid"],
                "proof_txid": sha256(b"p_a2").hex(),
                "actor": setup["auth_col_a"],
                "current_height": h2 + 2,
                "block_hash": bh2,
                "verifier_version": 1,
                "transition_digest_hex": c2["td"].hex(),
                "hook_digest_hex": c2["hd"].hex(),
                "proof_envelope_hex": env2.hex(),
                "verifier_mode": "registry_dispatcher",
            }
        )
        aud2 = tl.call({"cmd": "opt_audit_status", "transition_txid": c2["txid"]})
        root_after_a2 = tl.call({"cmd": "opt_snapshot", "block_height": h2, "block_hash": bh2})["finalizedStateRoot"]
        gates.append(
            {
                "gate": "A2_EXPIRED_PROOF_REJECTED",
                "pass": (fin2["ok"] is False and "ProofExpired" in fin2["error"] and aud2["status"] == "Expired" and root_after_a2 == root2),
                "error": fin2.get("error"),
                "post_status": aud2["status"],
                "finalized_state_root_unchanged": root_after_a2 == root2,
            }
        )

        # ---------- A3: Tampered LMS signature & Tampered QPVM-TAP-01 adjunct -> Rejected + Atomic Recovery ----------
        h3, bh3, root3 = snap_root()
        c3a = build_candidate(salt="a3_tamper_lms")
        assert tl.call({"cmd": "opt_submit_provisional", "block_height": h3, "block_hash": bh3, "raw_tx_hex": c3a["raw_hex"], "parent_satoshis": curr_sats, "parent_script_hex": curr_ch["script_pubkey"].hex(), "program_id_hex": pid_v1, "verifier_version": 1, "expiry_height": h3 + 10, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": c3a["next_ch"]["manifest_commitment"].hex()})["ok"]
        sa3, sb3, _, _ = prove_lms_pair(lms_worker, tree_a, tree_b, 1, c3a["td"], "a3_lms")
        bad_sa3 = bytearray(sa3)
        bad_sa3[60] ^= 0x01
        env3a = encode_taproot_proof_envelope(bytes(bad_sa3), sb3, curr_ch, c3a["next_ch"])
        fin3a = tl.call({"cmd": "opt_finalize_with_proof", "transition_txid": c3a["txid"], "proof_txid": sha256(b"p_a3a").hex(), "actor": setup["auth_col_a"], "current_height": h3, "block_hash": bh3, "verifier_version": 1, "transition_digest_hex": c3a["td"].hex(), "hook_digest_hex": c3a["hd"].hex(), "proof_envelope_hex": env3a.hex(), "verifier_mode": "registry_dispatcher"})
        aud3a = tl.call({"cmd": "opt_audit_status", "transition_txid": c3a["txid"]})
        root_after_a3a = tl.call({"cmd": "opt_snapshot", "block_height": h3, "block_hash": bh3})["finalizedStateRoot"]

        c3b = build_candidate(salt="a3_tamper_tap")
        assert tl.call({"cmd": "opt_submit_provisional", "block_height": h3, "block_hash": bh3, "raw_tx_hex": c3b["raw_hex"], "parent_satoshis": curr_sats, "parent_script_hex": curr_ch["script_pubkey"].hex(), "program_id_hex": pid_v1, "verifier_version": 1, "expiry_height": h3 + 10, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": c3b["next_ch"]["manifest_commitment"].hex()})["ok"]
        sa3b, sb3b, _, _ = prove_lms_pair(lms_worker, tree_a, tree_b, 2, c3b["td"], "a3_tap")
        env3b = bytearray(encode_taproot_proof_envelope(sa3b, sb3b, curr_ch, c3b["next_ch"]))
        env3b[4 + 2584 + 293 + 10] ^= 0x01  # Flip 1 bit inside next QPVM-TAP-01 manifest
        fin3b = tl.call({"cmd": "opt_finalize_with_proof", "transition_txid": c3b["txid"], "proof_txid": sha256(b"p_a3b").hex(), "actor": setup["auth_col_a"], "current_height": h3, "block_hash": bh3, "verifier_version": 1, "transition_digest_hex": c3b["td"].hex(), "hook_digest_hex": c3b["hd"].hex(), "proof_envelope_hex": bytes(env3b).hex(), "verifier_mode": "registry_dispatcher"})
        aud3b = tl.call({"cmd": "opt_audit_status", "transition_txid": c3b["txid"]})
        root_after_a3b = tl.call({"cmd": "opt_snapshot", "block_height": h3, "block_hash": bh3})["finalizedStateRoot"]

        gates.append(
            {
                "gate": "A3_TAMPERED_PROOF_REJECTED_AND_ATOMIC_RECOVERY",
                "pass": (
                    fin3a["ok"] is False
                    and "InvalidProof" in fin3a["error"]
                    and aud3a["status"] == "Rejected"
                    and root_after_a3a == root3
                    and fin3b["ok"] is False
                    and "InvalidProof" in fin3b["error"]
                    and aud3b["status"] == "Rejected"
                    and root_after_a3b == root3
                ),
                "tampered_lms_error": fin3a.get("error"),
                "tampered_tap_adjunct_error": fin3b.get("error"),
                "finalized_state_root_unchanged": (root_after_a3a == root3 and root_after_a3b == root3),
            }
        )

        # ---------- A4: Unavailable verifier blocks finality, then recovers on re-enable ----------
        h4, bh4, root4 = snap_root()
        c4 = build_candidate(salt="a4_unavail")
        assert tl.call({"cmd": "opt_submit_provisional", "block_height": h4, "block_hash": bh4, "raw_tx_hex": c4["raw_hex"], "parent_satoshis": curr_sats, "parent_script_hex": curr_ch["script_pubkey"].hex(), "program_id_hex": pid_v1, "verifier_version": 1, "expiry_height": h4 + 10, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": c4["next_ch"]["manifest_commitment"].hex()})["ok"]
        sa4, sb4, _, _ = prove_lms_pair(lms_worker, tree_a, tree_b, 3, c4["td"], "a4_unavail")
        env4 = encode_taproot_proof_envelope(sa4, sb4, curr_ch, c4["next_ch"])
        assert tl.call({"cmd": "opt_set_verifier_enabled", "enabled": False})["ok"]
        fin4_down = tl.call({"cmd": "opt_finalize_with_proof", "transition_txid": c4["txid"], "proof_txid": sha256(b"p_a4_down").hex(), "actor": setup["auth_col_a"], "current_height": h4, "block_hash": bh4, "verifier_version": 1, "transition_digest_hex": c4["td"].hex(), "hook_digest_hex": c4["hd"].hex(), "proof_envelope_hex": env4.hex(), "verifier_mode": "registry_dispatcher"})
        snap4_down = tl.call({"cmd": "opt_snapshot", "block_height": h4, "block_hash": bh4})
        assert tl.call({"cmd": "opt_set_verifier_enabled", "enabled": True})["ok"]
        fin4_up = tl.call({"cmd": "opt_finalize_with_proof", "transition_txid": c4["txid"], "proof_txid": sha256(b"p_a4_up").hex(), "actor": setup["auth_col_a"], "current_height": h4, "block_hash": bh4, "verifier_version": 1, "transition_digest_hex": c4["td"].hex(), "hook_digest_hex": c4["hd"].hex(), "proof_envelope_hex": env4.hex(), "verifier_mode": "registry_dispatcher"})
        assert fin4_up["ok"] and fin4_up["status"] == "Finalized", fin4_up
        # Mine c4 on-chain and advance channel pointer (demonstrating full atomic recovery from A1..A4!)
        assert node.rpc.call("testmempoolaccept", [c4["raw_hex"]])[0]["allowed"] is True
        node.rpc.call("sendrawtransaction", c4["raw_hex"])
        node.mine(1)
        curr_ch = c4["next_ch"]
        curr_txid = c4["txid"]
        curr_sats = c4["next_sats"]
        bal_a += c4["da"]
        bal_b += c4["db"]
        seq_counter += 1

        gates.append(
            {
                "gate": "A4_UNAVAILABLE_VERIFIER_BLOCKS_FINALITY_AND_RECOVERS",
                "pass": (
                    fin4_down["ok"] is False
                    and "VerifierUnavailable" in fin4_down["error"]
                    and snap4_down["finalizedStateRoot"] == root4
                    and snap4_down["pendingCount"] == 1
                    and fin4_up["ok"] is True
                    and fin4_up["status"] == "Finalized"
                ),
                "unavailable_error": fin4_down.get("error"),
                "state_root_unchanged_while_down": snap4_down["finalizedStateRoot"] == root4,
                "recovered_finalized_status": fin4_up["status"],
                "consumed_slot_after_recovery": fin4_up["lmsSlotA"],
            }
        )

        # ---------- A5: Wrong verifier version blocked at staging, finalization & Registry dispatch ----------
        h5, bh5, root5 = snap_root()
        c5a = build_candidate(salt="a5_stage_ver")
        ack5a = tl.call({"cmd": "opt_submit_provisional", "block_height": h5, "block_hash": bh5, "raw_tx_hex": c5a["raw_hex"], "parent_satoshis": curr_sats, "parent_script_hex": curr_ch["script_pubkey"].hex(), "program_id_hex": pid_v1, "verifier_version": 2, "expiry_height": h5 + 10, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": c5a["next_ch"]["manifest_commitment"].hex()})

        c5b = build_candidate(salt="a5_fin_ver")
        assert tl.call({"cmd": "opt_submit_provisional", "block_height": h5, "block_hash": bh5, "raw_tx_hex": c5b["raw_hex"], "parent_satoshis": curr_sats, "parent_script_hex": curr_ch["script_pubkey"].hex(), "program_id_hex": pid_v1, "verifier_version": 1, "expiry_height": h5 + 10, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": c5b["next_ch"]["manifest_commitment"].hex()})["ok"]
        sa5b, sb5b, _, _ = prove_lms_pair(lms_worker, tree_a, tree_b, 4, c5b["td"], "a5b")
        env5b = encode_taproot_proof_envelope(sa5b, sb5b, curr_ch, c5b["next_ch"])
        fin5b = tl.call({"cmd": "opt_finalize_with_proof", "transition_txid": c5b["txid"], "proof_txid": sha256(b"p_a5b").hex(), "actor": setup["auth_col_a"], "current_height": h5, "block_hash": bh5, "verifier_version": 2, "transition_digest_hex": c5b["td"].hex(), "hook_digest_hex": c5b["hd"].hex(), "proof_envelope_hex": env5b.hex(), "verifier_mode": "registry_dispatcher"})

        c5c = build_candidate(salt="a5_registry_v2")
        assert tl.call({"cmd": "opt_submit_provisional", "block_height": h5, "block_hash": bh5, "raw_tx_hex": c5c["raw_hex"], "parent_satoshis": curr_sats, "parent_script_hex": curr_ch["script_pubkey"].hex(), "program_id_hex": pid_v2, "verifier_version": 2, "expiry_height": h5 + 10, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": c5c["next_ch"]["manifest_commitment"].hex()})["ok"]
        sa5c, sb5c, _, _ = prove_lms_pair(lms_worker, tree_a, tree_b, 5, c5c["td"], "a5c")
        env5c = encode_taproot_proof_envelope(sa5c, sb5c, curr_ch, c5c["next_ch"])
        fin5c = tl.call({"cmd": "opt_finalize_with_proof", "transition_txid": c5c["txid"], "proof_txid": sha256(b"p_a5c").hex(), "actor": setup["auth_col_a"], "current_height": h5, "block_hash": bh5, "verifier_version": 2, "transition_digest_hex": c5c["td"].hex(), "hook_digest_hex": c5c["hd"].hex(), "proof_envelope_hex": env5c.hex(), "verifier_mode": "registry_dispatcher"})
        root_after_a5 = tl.call({"cmd": "opt_snapshot", "block_height": h5, "block_hash": bh5})["finalizedStateRoot"]
        gates.append(
            {
                "gate": "A5_WRONG_VERIFIER_VERSION_REJECTED",
                "pass": (
                    ack5a["ok"] is False
                    and "VerifierVersionMismatch" in ack5a["error"]
                    and fin5b["ok"] is False
                    and "VerifierVersionMismatch" in fin5b["error"]
                    and fin5c["ok"] is False
                    and "UnsupportedVersion" in fin5c["error"]
                    and root_after_a5 == root5
                ),
                "stage_mismatch_error": ack5a.get("error"),
                "finalize_mismatch_error": fin5b.get("error"),
                "registry_dispatch_v2_error": fin5c.get("error"),
                "finalized_state_root_unchanged": root_after_a5 == root5,
            }
        )

        # ---------- A6: MockZkVerifier & RecordedZkVerifier blocked fail-closed ----------
        h6, bh6, root6 = snap_root()
        c6a = build_candidate(salt="a6_mock")
        assert tl.call({"cmd": "opt_submit_provisional", "block_height": h6, "block_hash": bh6, "raw_tx_hex": c6a["raw_hex"], "parent_satoshis": curr_sats, "parent_script_hex": curr_ch["script_pubkey"].hex(), "program_id_hex": pid_v1, "verifier_version": 1, "expiry_height": h6 + 10, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": c6a["next_ch"]["manifest_commitment"].hex()})["ok"]
        fin6_mock = tl.call({"cmd": "opt_finalize_with_proof", "transition_txid": c6a["txid"], "proof_txid": sha256(b"p_a6_mock").hex(), "actor": setup["auth_col_a"], "current_height": h6, "block_hash": bh6, "verifier_version": 1, "transition_digest_hex": c6a["td"].hex(), "hook_digest_hex": c6a["hd"].hex(), "proof_envelope_hex": "00000001" + b"TL-MOCK-ZK-PROOF/v1".hex(), "verifier_mode": "mock"})

        c6b = build_candidate(salt="a6_recorded")
        assert tl.call({"cmd": "opt_submit_provisional", "block_height": h6, "block_hash": bh6, "raw_tx_hex": c6b["raw_hex"], "parent_satoshis": curr_sats, "parent_script_hex": curr_ch["script_pubkey"].hex(), "program_id_hex": pid_v1, "verifier_version": 1, "expiry_height": h6 + 10, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": c6b["next_ch"]["manifest_commitment"].hex()})["ok"]
        fin6_rec = tl.call({"cmd": "opt_finalize_with_proof", "transition_txid": c6b["txid"], "proof_txid": sha256(b"p_a6_rec").hex(), "actor": setup["auth_col_a"], "current_height": h6, "block_hash": bh6, "verifier_version": 1, "transition_digest_hex": c6b["td"].hex(), "hook_digest_hex": c6b["hd"].hex(), "proof_envelope_hex": "0000000100", "verifier_mode": "recorded"})
        root_after_a6 = tl.call({"cmd": "opt_snapshot", "block_height": h6, "block_hash": bh6})["finalizedStateRoot"]
        gates.append(
            {
                "gate": "A6_MOCK_AND_RECEIPT_ONLY_VERIFIERS_BLOCKED",
                "pass": (
                    fin6_mock["ok"] is False
                    and "NonAuthoritativeVerifier(MockOnly)" in fin6_mock["error"]
                    and fin6_rec["ok"] is False
                    and "NonAuthoritativeVerifier(ReceiptReplayOnly)" in fin6_rec["error"]
                    and root_after_a6 == root6
                ),
                "mock_verifier_error": fin6_mock.get("error"),
                "recorded_verifier_error": fin6_rec.get("error"),
                "finalized_state_root_unchanged": root_after_a6 == root6,
            }
        )

        # ---------- A7: LMS OTS slot reuse blocked (reusing slot 3 consumed in A4!) ----------
        h7, bh7, root7 = snap_root()
        c7 = build_candidate(salt="a7_ots_reuse")
        assert tl.call({"cmd": "opt_submit_provisional", "block_height": h7, "block_hash": bh7, "raw_tx_hex": c7["raw_hex"], "parent_satoshis": curr_sats, "parent_script_hex": curr_ch["script_pubkey"].hex(), "program_id_hex": pid_v1, "verifier_version": 1, "expiry_height": h7 + 10, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": c7["next_ch"]["manifest_commitment"].hex()})["ok"]
        sa7, sb7, _, _ = prove_lms_pair(lms_worker, tree_a, tree_b, 3, c7["td"], "a7_reuse", unsafe_reuse=True)
        env7 = encode_taproot_proof_envelope(sa7, sb7, curr_ch, c7["next_ch"])
        fin7 = tl.call({"cmd": "opt_finalize_with_proof", "transition_txid": c7["txid"], "proof_txid": sha256(b"p_a7").hex(), "actor": setup["auth_col_a"], "current_height": h7, "block_hash": bh7, "verifier_version": 1, "transition_digest_hex": c7["td"].hex(), "hook_digest_hex": c7["hd"].hex(), "proof_envelope_hex": env7.hex(), "verifier_mode": "registry_dispatcher"})
        root_after_a7 = tl.call({"cmd": "opt_snapshot", "block_height": h7, "block_hash": bh7})["finalizedStateRoot"]
        gates.append(
            {
                "gate": "A7_OTS_SLOT_REUSE_BLOCKED",
                "pass": (fin7["ok"] is False and "OtsSlotAlreadyUsed" in fin7["error"] and root_after_a7 == root7),
                "reused_slot": 3,
                "error": fin7.get("error"),
                "finalized_state_root_unchanged": root_after_a7 == root7,
            }
        )

        # ---------- A8: Transition identity & OP_RETURN hook mismatch blocked ----------
        h8, bh8, root8 = snap_root()
        c8a = build_candidate(salt="a8_td_mismatch")
        assert tl.call({"cmd": "opt_submit_provisional", "block_height": h8, "block_hash": bh8, "raw_tx_hex": c8a["raw_hex"], "parent_satoshis": curr_sats, "parent_script_hex": curr_ch["script_pubkey"].hex(), "program_id_hex": pid_v1, "verifier_version": 1, "expiry_height": h8 + 10, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": c8a["next_ch"]["manifest_commitment"].hex()})["ok"]
        wrong_td = sha256(b"wrong-transition-digest")
        fin8a = tl.call({"cmd": "opt_finalize_with_proof", "transition_txid": c8a["txid"], "proof_txid": sha256(b"p_a8a").hex(), "actor": setup["auth_col_a"], "current_height": h8, "block_hash": bh8, "verifier_version": 1, "transition_digest_hex": wrong_td.hex(), "hook_digest_hex": c8a["hd"].hex(), "proof_envelope_hex": env7.hex(), "verifier_mode": "registry_dispatcher"})

        c8b = build_candidate(salt="a8_hook_mismatch")
        assert tl.call({"cmd": "opt_submit_provisional", "block_height": h8, "block_hash": bh8, "raw_tx_hex": c8b["raw_hex"], "parent_satoshis": curr_sats, "parent_script_hex": curr_ch["script_pubkey"].hex(), "program_id_hex": pid_v1, "verifier_version": 1, "expiry_height": h8 + 10, "property_id": PROPERTY_ID, "tap_manifest_next_commitment_hex": c8b["next_ch"]["manifest_commitment"].hex()})["ok"]
        wrong_hd = sha256(b"wrong-hook-digest")
        fin8b = tl.call({"cmd": "opt_finalize_with_proof", "transition_txid": c8b["txid"], "proof_txid": sha256(b"p_a8b").hex(), "actor": setup["auth_col_a"], "current_height": h8, "block_hash": bh8, "verifier_version": 1, "transition_digest_hex": c8b["td"].hex(), "hook_digest_hex": wrong_hd.hex(), "proof_envelope_hex": env7.hex(), "verifier_mode": "registry_dispatcher"})
        root_after_a8 = tl.call({"cmd": "opt_snapshot", "block_height": h8, "block_hash": bh8})["finalizedStateRoot"]
        gates.append(
            {
                "gate": "A8_TRANSITION_IDENTITY_AND_HOOK_MISMATCH_BLOCKED",
                "pass": (
                    fin8a["ok"] is False
                    and "TransitionIdentityMismatch" in fin8a["error"]
                    and fin8b["ok"] is False
                    and "TransitionIdentityMismatch" in fin8b["error"]
                    and root_after_a8 == root8
                ),
                "transition_digest_mismatch_error": fin8a.get("error"),
                "hook_digest_mismatch_error": fin8b.get("error"),
                "finalized_state_root_unchanged": root_after_a8 == root8,
            }
        )

        # ---------- A9: Bitcoin Core verifychain level 4 ----------
        vc = bool(node.rpc.call("verifychain", 4, 0))
        gates.append(
            {
                "gate": "A9_BITCOIN_CORE_VERIFYCHAIN_LEVEL4",
                "pass": vc,
                "regtest_tip_height": node.height(),
                "verifychain_level4": vc,
            }
        )

        tl.close()
        return gates
    finally:
        if tl.proc.poll() is None:
            tl.close()


# ------------------------------------------------------------------ Main Entrypoint


def main() -> None:
    if not TL_BIN.is_file():
        raise FileNotFoundError(f"tradelayer-pqsb-rollover binary not found at {TL_BIN}")
    if not BITCOIND_BIN.is_file():
        raise FileNotFoundError(f"bitcoind not found at {BITCOIND_BIN}")

    # Collect compiled registry inventory directly from TradeLayer-Rust binary
    tl_inv = JsonLineProcess([str(TL_BIN)])
    try:
        inv_resp = tl_inv.call({"cmd": "opt_inventory"})
        assert inv_resp["ok"], inv_resp
        registry_inv = inv_resp["inventory"]
    finally:
        tl_inv.close()

    lms_worker = JsonLineProcess([NODE_BIN, str(LMS_WORKER)])
    node = RegtestBitcoind()
    t_total0 = time.perf_counter_ns()
    try:
        node.start(initial_blocks=110)
        node_info = lms_worker.call({"cmd": "stats"})
        assert node_info["ok"], node_info

        print(f"[TL-QPROOF-VERIFIER-02] bitcoind {node.version} started at height {node.height()}")
        print("[1/6] Running Mode 1: Existing Co-Sign Baseline...")
        m1 = run_mode1_cosign_baseline(node, lms_worker)
        print(
            f"      Mode 1 done: ack=finality p50={m1['latency_ms']['perceived_initial_ack']['p50']} ms, "
            f"vsize={m1['bytes']['tx_vsize_vbytes']['p50']} vB"
        )

        print("[2/6] Running Mode 2: Co-Sign + Qproof Synchronous Verification...")
        m2, _ = run_qproof_mode(
            mode_id="mode2_cosign_qproof_sync",
            label="Mode 2: Co-Sign + Qproof, Synchronous Verification (ZkSystem::QproofChannel v1)",
            optimistic=False,
            seed_prefix=21,
            node=node,
            lms_worker=lms_worker,
        )
        print(
            f"      Mode 2 done: ack=finality p50={m2['latency_ms']['perceived_initial_ack']['p50']} ms "
            f"(prove={m2['latency_ms']['components']['qproof_prove_node']['p50']} ms, "
            f"verify={m2['latency_ms']['components']['cryptographic_verify']['p50']} ms)"
        )

        print("[3/6] Running Mode 3: Co-Sign + Qproof Optimistic Provisional -> Verified Finalization...")
        m3, m3_bundle = run_qproof_mode(
            mode_id="mode3_cosign_qproof_optimistic",
            label="Mode 3: Co-Sign + Qproof, Optimistic Provisional -> Async Verified Finalization",
            optimistic=True,
            seed_prefix=31,
            node=node,
            lms_worker=lms_worker,
        )
        print(
            f"      Mode 3 done: perceived_ack p50={m3['latency_ms']['perceived_initial_ack']['p50']} ms, "
            f"total_finality p50={m3['latency_ms']['total_time_to_finality']['p50']} ms "
            f"(speedup={round(m2['latency_ms']['perceived_initial_ack']['p50'] / max(0.001, m3['latency_ms']['perceived_initial_ack']['p50']), 2)}x)"
        )

        print("[4/6] Running Multi-Channel (K=4) Pipelined Optimistic Throughput Benchmark...")
        pipe = run_pipelined_multichannel_throughput(node, k_channels=4, rounds=8)
        print(
            f"      Pipelined K=4 done: ack_burst={pipe['provisional_ack_burst_tx_per_sec']} tx/s, "
            f"verified_finality={pipe['pipelined_verified_finality_tx_per_sec']} tx/s"
        )

        print("[5/6] Running Independent Cold-Process Replay Equivalence Gate...")
        replay_gate = run_independent_replay_gate(m3_bundle)
        assert replay_gate["pass"] is True, replay_gate
        assert m1["final_accounting"]["col_a_atoms"] == m2["final_accounting"]["col_a_atoms"] == m3["final_accounting"]["col_a_atoms"]
        assert m1["final_accounting"]["col_b_atoms"] == m2["final_accounting"]["col_b_atoms"] == m3["final_accounting"]["col_b_atoms"]
        assert m1["final_accounting"]["fee_sink_atoms"] == m2["final_accounting"]["fee_sink_atoms"] == m3["final_accounting"]["fee_sink_atoms"]
        print(f"      Replay PASS: state_root={replay_gate['replayed_state_root'][:16]}...")

        print("[6/6] Running 9 Live Fail-Closed Acceptance Gates (A1..A9)...")
        neg_gates = run_fail_closed_acceptance_gates(node, lms_worker)
        all_gates = [replay_gate, *neg_gates]
        for g in all_gates:
            print(f"      {g['gate']}: {'PASS' if g['pass'] else 'FAIL'}")
        assert all(g["pass"] for g in all_gates), [g for g in all_gates if not g["pass"]]

        bitcoind_metrics = node.stop()
        worker_metrics = lms_worker.close()
        total_wall_s = round((time.perf_counter_ns() - t_total0) / 1e9, 2)

        git_head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=str(ROOT), text=True).strip()
        receipt = {
            "benchmark_id": "TL-QPROOF-VERIFIER-02",
            "title": "TradeLayer ZK-Verifier Registry Integration & Optimistic Channel Finality Regtest Receipt",
            "environment": {
                "network": "bitcoin-regtest-isolated",
                "bitcoin_core_subversion": node.version,
                "acceptnonstdtxn": 0,
                "node_version": node_info["node_version"],
                "python_version": platform.python_version(),
                "os": platform.system(),
                "arch": platform.machine(),
                "tradelayer_parent_commit": git_head,
                "total_benchmark_wall_seconds": total_wall_s,
            },
            "qualification": {
                "productionQualified": False,
                "publicChainQualified": False,
                "l1ScriptPqVerified": False,
                "actualCryptographicVerificationEnforced": True,
                "mockAndReceiptReplayVerifiersBlocked": True,
            },
            "registry_inventory": registry_inv,
            "workload": {
                "property_id": PROPERTY_ID,
                "initial_balance_per_party_atoms": INITIAL_BALANCE_ATOMS,
                "total_supply_atoms": 2 * INITIAL_BALANCE_ATOMS,
                "n_consecutive_rollovers": N_ROLLOVERS,
                "expected_final_col_a_atoms": m3["final_accounting"]["col_a_atoms"],
                "expected_final_col_b_atoms": m3["final_accounting"]["col_b_atoms"],
                "expected_fee_sink_atoms": m3["final_accounting"]["fee_sink_atoms"],
                "accounting_equivalence_across_all_3_modes": True,
            },
            "modes": {
                "mode1_cosign_baseline": m1,
                "mode2_cosign_qproof_sync": m2,
                "mode3_cosign_qproof_optimistic": m3,
            },
            "summary_deltas": {
                "mode3_vs_mode2_perceived_ack_p50_speedup_x": round(
                    m2["latency_ms"]["perceived_initial_ack"]["p50"]
                    / max(0.001, m3["latency_ms"]["perceived_initial_ack"]["p50"]),
                    2,
                ),
                "mode3_vs_mode2_perceived_ack_p95_speedup_x": round(
                    m2["latency_ms"]["perceived_initial_ack"]["p95"]
                    / max(0.001, m3["latency_ms"]["perceived_initial_ack"]["p95"]),
                    2,
                ),
                "mode3_vs_mode1_perceived_ack_p50_overhead_ms": round(
                    m3["latency_ms"]["perceived_initial_ack"]["p50"]
                    - m1["latency_ms"]["perceived_initial_ack"]["p50"],
                    4,
                ),
                "mode2_vs_mode1_tx_vsize_delta_vbytes": round(
                    m2["bytes"]["tx_vsize_vbytes"]["p50"] - m1["bytes"]["tx_vsize_vbytes"]["p50"], 2
                ),
                "mode3_vs_mode2_tx_vsize_delta_vbytes": round(
                    m3["bytes"]["tx_vsize_vbytes"]["p50"] - m2["bytes"]["tx_vsize_vbytes"]["p50"], 2
                ),
            },
            "pipelined_multichannel_throughput": pipe,
            "acceptance_gates": all_gates,
            "all_gates_passed": all(g["pass"] for g in all_gates),
            "gates_passed_count": sum(1 for g in all_gates if g["pass"]),
            "gates_total_count": len(all_gates),
            "harness_process_metrics": {
                "bitcoind_regtest": bitcoind_metrics,
                "shared_lms_worker": worker_metrics,
            },
        }
        RECEIPT_PATH.parent.mkdir(parents=True, exist_ok=True)
        RECEIPT_PATH.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
        print(f"[TL-QPROOF-VERIFIER-02] ALL {len(all_gates)}/{len(all_gates)} GATES PASSED -> {RECEIPT_PATH.name}")
    finally:
        if node.proc is not None:
            node.stop()
        if lms_worker.proc.poll() is None:
            lms_worker.close()


if __name__ == "__main__":
    main()
