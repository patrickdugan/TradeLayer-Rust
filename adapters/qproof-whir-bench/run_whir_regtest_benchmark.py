"""TL-QPROOF-WHIR-03 — Isolated Regtest Benchmark & Fail-Closed Qualification Suite
for Actual WHIR-Gated TradeLayer Channel Consensus (`ZkSystem::WhirChannel = 4`).

Compares three live modes on identical synthetic channel balances (100M / 100M atoms
Property 1, N = 10 consecutive Taproot 2-of-2 MuSig2 rollovers with deterministic deltas +
fee sink conservation, plus 7-block withdrawal settlement) on isolated Bitcoin Core v31.1.0
regtest (`-acceptnonstdtxn=0 -listen=0 -connect=0`):

  Mode A (`native_qproof_optimistic`): Reference comparator (`ZkSystem::QproofChannel = 3`,
          optimistic provisional -> native RFC 8554 LMS + QPVM-TAP-01 verification).
  Mode B (`whir_channel_sync`): Actual Spartan-WHIR SPARK proof (`ZkSystem::WhirChannel = 4`,
          pure-CPU, `#![forbid(unsafe_code)]`, `r1_f6_4_p16` `JohnsonBound` 116-bit soundness),
          synchronous end-to-end verification before acknowledgment.
  Mode C (`whir_channel_optimistic`): Actual Spartan-WHIR SPARK proof (`ZkSystem::WhirChannel = 4`),
          immediate `ProvisionalAck` after L1 co-sign + staging while background prover computes
          LMS + Spartan-WHIR `SHZW01` proof -> transports -> dispatches through `ZkVerifyV1`
          Registry -> independently verifies -> atomically commits finality.

Also qualifies 7 live fail-closed and replay gates (`W_REPLAY`, `W1..W6`):
  - `W_REPLAY`: Independent cold-process TradeLayer + cold `tl-whir-channel serve-verifier`
                replaying all 10 Mode C transitions -> bit-identical `finalizedStateRoot`,
                `priorStateCommitment`, `resultingStateCommitment`, `authTransitionCommitment`,
                and accounting parity across Modes A, B, and C.
  - `W1`: Missing WHIR proof -> stays `Pending`, withdrawal rejected (`ProvisionalValueLocked`),
          expires cleanly (`Expired`) with zero final settlement effects.
  - `W2`: Tampered WHIR `SHZW01` proof (1-bit flip) -> rejected (`InvalidProof`), status `Rejected`,
          `finalizedStateRoot` unchanged, and atomic recovery allows a fresh valid WHIR proof.
  - `W3`: Mutated state commitment / wrong `chain_genesis_hash` -> rejected fail-closed with
          zero final settlement effects.
  - `W4`: Unavailable WHIR verifier (disabled in dispatcher AND missing binary) -> rejected
          (`VerifierUnavailable`), stays `Pending` (zero silent finality), recovers cleanly.
  - `W5`: Wrong verifier version (`v2`), `MockZkVerifier`, `RecordedZkVerifier`, and LMS OTS
          slot reuse -> ALL rejected fail-closed with zero final settlement effects.
  - `W6`: Bitcoin Core `verifychain 4 0 == true`.

Strictly separates Bitcoin regtest confirmation time from TradeLayer computation.
Research-only isolated regtest; no mainnet, no real funds, no production claims.
"""

from __future__ import annotations

import concurrent.futures
import json
import os
import platform
import shutil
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
    VERIFIER_VERSION,
    build_signed_rollover_tx,
    build_withdraw_tx,
    compute_provisional_hook_digest,
    derive_taproot_channel,
    encode_taproot_proof_envelope,
    format_qproof_hook,
    fund_and_commit_channel,
    init_lms_pair,
    prove_lms_pair,
)
from run_qproof_channel_benchmark import (  # noqa: E402
    BITCOIND_BIN,
    CHANNEL_START_SATS,
    DELTA_SCHEDULE,
    DISPUTE_WINDOW_BLOCKS,
    INITIAL_BALANCE_ATOMS,
    NODE_BIN,
    PROPERTY_ID,
    ROLLOVER_FEE_SATS,
    JsonLineProcess,
    RegtestBitcoind,
    compute_hook_digest,
    compute_transition_digest,
    encode_rollover_op_return,
    summarize_samples,
)
from taproot_crypto import P2A_DEFAULT_SATS, sha256  # noqa: E402
from whir_wire import (  # noqa: E402
    WHIR_CHANNEL_PROFILE,
    WHIR_CHANNEL_RELATION_ID,
    WHIR_CHANNEL_VERIFIER_VERSION,
    WhirProverClient,
    compute_whir_auth_policy_hash,
    compute_whir_auth_transition_commitment,
    compute_whir_domain_root,
    compute_whir_lms_pubkeys_hash,
    compute_whir_state_commitment,
    encode_whir_taproot_proof_envelope,
    resolve_whir_channel_bin,
)

N_WHIR_ROLLOVERS = int(os.environ.get("TL_WHIR_BENCH_N", "10"))
BENCH_DELTAS = DELTA_SCHEDULE[:N_WHIR_ROLLOVERS]
RECEIPT_PATH = ROOT / "fixtures" / "tl_qproof_whir_03_regtest_receipt.json"


# ------------------------------------------------------------------ Comparator: Native Qproof (Mode A)


def run_native_qproof_comparator(
    node: RegtestBitcoind,
    seed_prefix: int,
) -> Dict[str, Any]:
    """Reference comparator: `ZkSystem::QproofChannel = 3` (optimistic provisional -> native LMS + Taproot)."""
    tl = JsonLineProcess([str(TL_BIN)])
    worker = JsonLineProcess([NODE_BIN, str(LMS_WORKER)])
    pool = concurrent.futures.ThreadPoolExecutor(max_workers=1)
    try:
        mode_id = "mode_a_native_qproof_optimistic"
        tree_a, tree_b, lms_pub_a, lms_pub_b, keygen_ms = init_lms_pair(worker, mode_id)
        policy_id = sha256(f"TL-QPROOF-WHIR-03/policy/{mode_id}".encode("ascii"))
        anchor = sha256(f"TL-QPROOF-WHIR-03/anchor/{mode_id}".encode("ascii"))

        setup = fund_and_commit_channel(
            node=node,
            seed_prefix=seed_prefix,
            label=mode_id,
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
        reg = tl.call(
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
        assert reg["ok"], reg
        program_id_hex = reg["programId"]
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
        fee_total = 0

        cosign_ms_l: List[float] = []
        lms_prove_ms_l: List[float] = []
        stage_ms_l: List[float] = []
        transport_ms_l: List[float] = []
        dispatch_ms_l: List[float] = []
        verify_ms_l: List[float] = []
        commit_ms_l: List[float] = []
        ack_ms_l: List[float] = []
        finality_ms_l: List[float] = []
        mine_ms_l: List[float] = []
        vsize_l: List[int] = []
        wit_l: List[int] = []
        proof_bytes_l: List[int] = []

        for seq, (da, db, fee) in enumerate(BENCH_DELTAS, start=1):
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

            td = compute_transition_digest(
                network="regtest",
                arm_str=ARM_STR,
                prev_txid_display=curr_txid,
                prev_vout=0,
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
            hook_digest = compute_provisional_hook_digest(td, next_ch["manifest_commitment"])
            hook_str = format_qproof_hook(hook_digest)

            fut = pool.submit(prove_lms_pair, worker, tree_a, tree_b, slot, td, mode_id)

            t0 = time.perf_counter_ns()
            opret = encode_rollover_op_return(seq, PROPERTY_ID, da, db, fee, hook=hook_str)
            tx = build_signed_rollover_tx(
                in_txid=curr_txid,
                in_vout=0,
                in_sats=curr_sats,
                prev_ch=curr_ch,
                next_spk=next_ch["script_pubkey"],
                next_sats=next_sats,
                op_return_payload=opret,
                nonce_salt=f"{mode_id}:{seq}".encode(),
            )
            raw_hex = tx.serialize().hex()
            cosign_ms = (time.perf_counter_ns() - t0) / 1e6

            tm0 = time.perf_counter_ns()
            acc = node.rpc.call("testmempoolaccept", [raw_hex])[0]
            assert acc["allowed"] is True, acc
            txid = node.rpc.call("sendrawtransaction", raw_hex)
            blk_hash = node.mine(1)[0]
            blk_h = node.height()
            mine_ms = (time.perf_counter_ns() - tm0) / 1e6

            ts0 = time.perf_counter_ns()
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
                    "expiry_height": blk_h + EXPIRY_WINDOW_BLOCKS,
                    "property_id": PROPERTY_ID,
                    "tap_manifest_next_commitment_hex": next_ch["manifest_commitment"].hex(),
                }
            )
            stage_ms = (time.perf_counter_ns() - ts0) / 1e6
            assert ack["ok"] and ack["status"] == "Pending", ack

            perceived_ack_ms = cosign_ms + stage_ms
            sig_a, sig_b, lms_node_ms, lms_ipc_ms = fut.result()

            tf0 = time.perf_counter_ns()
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
                    "transition_digest_hex": td.hex(),
                    "hook_digest_hex": hook_digest.hex(),
                    "proof_envelope_hex": proof_env.hex(),
                    "verifier_mode": "registry_dispatcher",
                }
            )
            fin_rt_ms = (time.perf_counter_ns() - tf0) / 1e6
            assert fin["ok"] and fin["status"] == "Finalized", fin

            dispatch_ms = fin["dispatchUs"] / 1000.0
            verify_ms = fin["verifyUs"] / 1000.0
            commit_ms = fin["commitUs"] / 1000.0
            transport_ms = max(0.0, fin_rt_ms - (dispatch_ms + verify_ms + commit_ms))
            finality_ms = max(perceived_ack_ms, lms_ipc_ms) + fin_rt_ms

            cosign_ms_l.append(cosign_ms)
            lms_prove_ms_l.append(lms_ipc_ms)
            stage_ms_l.append(stage_ms)
            transport_ms_l.append(transport_ms)
            dispatch_ms_l.append(dispatch_ms)
            verify_ms_l.append(verify_ms)
            commit_ms_l.append(commit_ms)
            ack_ms_l.append(perceived_ack_ms)
            finality_ms_l.append(finality_ms)
            mine_ms_l.append(mine_ms)
            vsize_l.append(int(acc["vsize"]))
            wit_l.append(tx.witness_bytes())
            proof_bytes_l.append(len(proof_env))

            bal_a = bal_a_after
            bal_b = bal_b_after
            fee_total += fee
            curr_ch = next_ch
            curr_txid = txid
            curr_sats = next_sats

        wa_txid, wa_hex, wa_sats, wa_spk, _ = build_withdraw_tx(node, setup["priv_col_a"], 0x410001, 0)
        assert tl.call({"cmd": "opt_apply_withdraw", "block_height": node.height(), "raw_tx_hex": wa_hex, "parent_satoshis": wa_sats, "parent_script_hex": wa_spk.hex()})["ok"]
        wb_txid, wb_hex, wb_sats, wb_spk, _ = build_withdraw_tx(node, setup["priv_col_b"], 0x410002, 1)
        assert tl.call({"cmd": "opt_apply_withdraw", "block_height": node.height(), "raw_tx_hex": wb_hex, "parent_satoshis": wb_sats, "parent_script_hex": wb_spk.hex()})["ok"]
        node.mine(DISPUTE_WINDOW_BLOCKS)
        stl = tl.call({"cmd": "opt_settle_withdrawals", "block_height": node.height()})
        assert stl["ok"] and stl["settledCount"] == 2
        ba = tl.call({"cmd": "opt_balance", "account": setup["auth_col_a"], "property_id": PROPERTY_ID})
        bb = tl.call({"cmd": "opt_balance", "account": setup["auth_col_b"], "property_id": PROPERTY_ID})
        assert int(ba["availableAtoms"]) == bal_a and int(bb["availableAtoms"]) == bal_b
        assert int(ba["feeSinkAtoms"]) == fee_total

        tl_m = tl.close()
        w_m = worker.close()
        ack_s = sum(ack_ms_l) / 1000.0
        fin_s = sum(finality_ms_l) / 1000.0
        return {
            "mode_id": mode_id,
            "label": "Comparator (Native Qproof Optimistic, ZkSystem::QproofChannel = 3)",
            "verifier_system": "ZkSystem::QproofChannel (code=3)",
            "whir_proof_verified": False,
            "optimistic_provisional": True,
            "verifier_version": VERIFIER_VERSION,
            "assurance_kind": "actual_cryptographic",
            "n_transitions": N_WHIR_ROLLOVERS,
            "lms_tree_keygen_ms": round(keygen_ms, 3),
            "final_accounting": {
                "col_a_atoms": bal_a,
                "col_b_atoms": bal_b,
                "fee_sink_atoms": fee_total,
                "total_conserved_atoms": bal_a + bal_b + fee_total,
                "withdraw_txids": [wa_txid, wb_txid],
            },
            "bytes": {
                "tx_vsize_vbytes": summarize_samples([float(x) for x in vsize_l]),
                "witness_bytes": summarize_samples([float(x) for x in wit_l]),
                "qproof_blob_bytes": 3170,
                "whir_shzw01_bytes": 0,
                "total_proof_envelope_bytes": int(proof_bytes_l[0]),
            },
            "tradelayer_compute_latency_ms": {
                "perceived_initial_ack": summarize_samples(ack_ms_l),
                "total_time_to_finality": summarize_samples(finality_ms_l),
                "components": {
                    "cosign": summarize_samples(cosign_ms_l),
                    "lms_prove": summarize_samples(lms_prove_ms_l),
                    "whir_prove": summarize_samples([0.0] * N_WHIR_ROLLOVERS),
                    "stage_provisional": summarize_samples(stage_ms_l),
                    "transport_ipc": summarize_samples(transport_ms_l),
                    "verifier_dispatch": summarize_samples(dispatch_ms_l),
                    "native_auth_verify": summarize_samples(verify_ms_l),
                    "whir_verify": summarize_samples([0.0] * N_WHIR_ROLLOVERS),
                    "settlement_commit": summarize_samples(commit_ms_l),
                },
            },
            "bitcoin_regtest_confirmation_ms": summarize_samples(mine_ms_l),
            "throughput_tx_per_sec": {
                "perceived_ack_tradelayer_only": round(N_WHIR_ROLLOVERS / ack_s, 2),
                "finalized_tradelayer_only": round(N_WHIR_ROLLOVERS / fin_s, 3),
            },
            "rust_process_metrics": tl_m,
            "lms_worker_metrics": w_m,
        }
    finally:
        pool.shutdown(wait=True)
        if worker.proc.poll() is None:
            worker.close()
        if tl.proc.poll() is None:
            tl.close()


# ------------------------------------------------------------------ WHIR Modes (Sync & Optimistic)


def _prove_lms_and_whir_bundle(
    *,
    lms_worker: JsonLineProcess,
    whir_prover: WhirProverClient,
    tree_a: str,
    tree_b: str,
    slot: int,
    td: bytes,
    salt: str,
    chain_genesis_hash: bytes,
    auth_policy_hash: bytes,
    lms_pubkeys_hash: bytes,
    prev_spk: bytes,
    next_spk: bytes,
    bal_a_before: int,
    bal_b_before: int,
    fee_sink_before: int,
    seq_before: int,
    bal_a_after: int,
    bal_b_after: int,
    fee_sink_after: int,
    seq_after: int,
    fee_atoms: int,
) -> Dict[str, Any]:
    sig_a, sig_b, lms_node_ms, lms_ipc_ms = prove_lms_pair(
        lms_worker, tree_a, tree_b, slot, td, salt
    )
    shzw01, whir_resp, whir_wall_ms = whir_prover.prove(
        chain_genesis_hash=chain_genesis_hash,
        auth_policy_hash=auth_policy_hash,
        lms_pubkeys_hash=lms_pubkeys_hash,
        prev_spk=prev_spk,
        next_spk=next_spk,
        bal_a_before=bal_a_before,
        bal_b_before=bal_b_before,
        fee_sink_before=fee_sink_before,
        seq_before=seq_before,
        bal_a_after=bal_a_after,
        bal_b_after=bal_b_after,
        fee_sink_after=fee_sink_after,
        seq_after=seq_after,
        fee_atoms=fee_atoms,
        qproof_transition_digest=td,
        lms_slot_a=slot,
        lms_slot_b=slot,
    )
    return {
        "sig_a": sig_a,
        "sig_b": sig_b,
        "lms_node_ms": lms_node_ms,
        "lms_ipc_ms": lms_ipc_ms,
        "shzw01": shzw01,
        "whir_resp": whir_resp,
        "whir_synth_ms": whir_resp["synth_us"] / 1000.0,
        "whir_prove_ms": whir_resp["prove_us"] / 1000.0,
        "whir_wall_ms": whir_wall_ms,
        "total_prove_ms": lms_ipc_ms + whir_wall_ms,
    }


def run_whir_channel_mode(
    *,
    mode_id: str,
    label: str,
    optimistic: bool,
    seed_prefix: int,
    node: RegtestBitcoind,
    whir_bin: Path,
    vk_path: Path,
    whir_prover: WhirProverClient,
) -> Tuple[Dict[str, Any], Dict[str, Any]]:
    """Runs actual WHIR-gated TradeLayer consensus (`ZkSystem::WhirChannel = 4`) in
    either synchronous (`Mode B`) or optimistic provisional (`Mode C`) mode."""
    tl = JsonLineProcess([str(TL_BIN)])
    worker = JsonLineProcess([NODE_BIN, str(LMS_WORKER)])
    pool = concurrent.futures.ThreadPoolExecutor(max_workers=1) if optimistic else None
    try:
        tree_a, tree_b, lms_pub_a, lms_pub_b, keygen_ms = init_lms_pair(worker, mode_id)
        policy_id = sha256(f"TL-QPROOF-WHIR-03/policy/{mode_id}".encode("ascii"))
        anchor = sha256(f"TL-QPROOF-WHIR-03/anchor/{mode_id}".encode("ascii"))
        genesis_bytes = bytes.fromhex(node.genesis_hash)

        setup = fund_and_commit_channel(
            node=node,
            seed_prefix=seed_prefix,
            label=mode_id,
            lms_pub_a=lms_pub_a,
            lms_pub_b=lms_pub_b,
            policy_id=policy_id,
        )
        auth_policy_hash = compute_whir_auth_policy_hash(
            setup["auth_col_a"], setup["auth_col_b"], policy_id
        )
        lms_pubkeys_hash = compute_whir_lms_pubkeys_hash(lms_pub_a, lms_pub_b)
        domain_root = compute_whir_domain_root(genesis_bytes, auth_policy_hash, lms_pubkeys_hash)

        assert tl.call(
            {
                "cmd": "opt_init",
                "network": "regtest",
                "genesis_hash": node.genesis_hash,
                "anchor": anchor.hex(),
                "require_actual_verification": True,
            }
        )["ok"]
        cfg = tl.call(
            {
                "cmd": "opt_configure_whir_verifier",
                "binary_path": str(whir_bin),
                "vk_path": str(vk_path),
                "expected_vk_sha256": whir_prover.vk_sha256,
            }
        )
        assert cfg["ok"], cfg

        reg = tl.call(
            {
                "cmd": "opt_register_whir_program",
                "height": 2,
                "arm": ARM_STR,
                "chain_genesis_hash_hex": node.genesis_hash,
                "whir_vk_sha256_hex": whir_prover.vk_sha256,
                "lms_pubkey_a_hex": lms_pub_a.hex(),
                "lms_pubkey_b_hex": lms_pub_b.hex(),
                "shadow_authority_id_hex": setup["shadow_auth_id"].hex(),
                "policy_id_hex": policy_id.hex(),
                "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                "max_verify_ms": "500",
            }
        )
        assert reg["ok"], reg
        program_id_hex = reg["programId"]
        vk_bytes_len = int(reg["vkBytes"])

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
        fee_total = 0

        cosign_ms_l: List[float] = []
        lms_prove_ms_l: List[float] = []
        whir_synth_ms_l: List[float] = []
        whir_prove_ms_l: List[float] = []
        whir_prove_wall_ms_l: List[float] = []
        stage_ms_l: List[float] = []
        transport_ms_l: List[float] = []
        dispatch_ms_l: List[float] = []
        native_auth_ms_l: List[float] = []
        whir_verify_ms_l: List[float] = []
        whir_ipc_ms_l: List[float] = []
        total_verify_ms_l: List[float] = []
        commit_ms_l: List[float] = []
        ack_ms_l: List[float] = []
        finality_ms_l: List[float] = []
        mine_ms_l: List[float] = []
        vsize_l: List[int] = []
        wit_l: List[int] = []
        shzw01_bytes_l: List[int] = []
        whir_raw_proof_bytes_l: List[int] = []
        total_env_bytes_l: List[int] = []
        replay_records: List[Dict[str, Any]] = []

        for seq, (da, db, fee) in enumerate(BENCH_DELTAS, start=1):
            slot = seq - 1
            seq_before = seq - 1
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
            fee_after = fee_total + fee

            td = compute_transition_digest(
                network="regtest",
                arm_str=ARM_STR,
                prev_txid_display=curr_txid,
                prev_vout=0,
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
            exp_prior_c = compute_whir_state_commitment(
                domain_root, sha256(curr_ch["script_pubkey"]), bal_a, bal_b, fee_total, seq_before
            )
            exp_next_c = compute_whir_state_commitment(
                domain_root, sha256(next_ch["script_pubkey"]), bal_a_after, bal_b_after, fee_after, seq
            )
            exp_auth_c = compute_whir_auth_transition_commitment(
                exp_prior_c, exp_next_c, td, slot, slot
            )

            prove_kwargs = dict(
                lms_worker=worker,
                whir_prover=whir_prover,
                tree_a=tree_a,
                tree_b=tree_b,
                slot=slot,
                td=td,
                salt=mode_id,
                chain_genesis_hash=genesis_bytes,
                auth_policy_hash=auth_policy_hash,
                lms_pubkeys_hash=lms_pubkeys_hash,
                prev_spk=curr_ch["script_pubkey"],
                next_spk=next_ch["script_pubkey"],
                bal_a_before=bal_a,
                bal_b_before=bal_b,
                fee_sink_before=fee_total,
                seq_before=seq_before,
                bal_a_after=bal_a_after,
                bal_b_after=bal_b_after,
                fee_sink_after=fee_after,
                seq_after=seq,
                fee_atoms=fee,
            )

            if not optimistic:
                # --- MODE B: SYNCHRONOUS WHIR ---
                pb = _prove_lms_and_whir_bundle(**prove_kwargs)
                hook_digest = compute_hook_digest(
                    td, pb["sig_a"], pb["sig_b"], next_ch["manifest_commitment"]
                )
                hook_str = format_qproof_hook(hook_digest)

                t_cs0 = time.perf_counter_ns()
                opret = encode_rollover_op_return(seq, PROPERTY_ID, da, db, fee, hook=hook_str)
                tx = build_signed_rollover_tx(
                    in_txid=curr_txid,
                    in_vout=0,
                    in_sats=curr_sats,
                    prev_ch=curr_ch,
                    next_spk=next_ch["script_pubkey"],
                    next_sats=next_sats,
                    op_return_payload=opret,
                    nonce_salt=f"{mode_id}:{seq}".encode(),
                )
                raw_hex = tx.serialize().hex()
                cosign_ms = (time.perf_counter_ns() - t_cs0) / 1e6

                tm0 = time.perf_counter_ns()
                acc = node.rpc.call("testmempoolaccept", [raw_hex])[0]
                assert acc["allowed"] is True, acc
                txid = node.rpc.call("sendrawtransaction", raw_hex)
                blk_hash = node.mine(1)[0]
                blk_h = node.height()
                mine_ms = (time.perf_counter_ns() - tm0) / 1e6

                expiry_h = blk_h + EXPIRY_WINDOW_BLOCKS
                ts0 = time.perf_counter_ns()
                ack = tl.call(
                    {
                        "cmd": "opt_submit_provisional",
                        "block_height": blk_h,
                        "block_hash": blk_hash,
                        "raw_tx_hex": raw_hex,
                        "parent_satoshis": curr_sats,
                        "parent_script_hex": curr_ch["script_pubkey"].hex(),
                        "program_id_hex": program_id_hex,
                        "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                        "expiry_height": expiry_h,
                        "property_id": PROPERTY_ID,
                        "tap_manifest_next_commitment_hex": next_ch["manifest_commitment"].hex(),
                    }
                )
                stage_ms = (time.perf_counter_ns() - ts0) / 1e6
                assert ack["ok"] and ack["status"] == "Pending", ack
                assert ack["priorStateCommitment"] == exp_prior_c.hex()
                assert ack["resultingStateCommitment"] == exp_next_c.hex()

                tf0 = time.perf_counter_ns()
                proof_env = encode_whir_taproot_proof_envelope(
                    pb["sig_a"], pb["sig_b"], curr_ch, next_ch, pb["shzw01"]
                )
                proof_txid = sha256(f"proof_tx:{mode_id}:{seq}:{txid}".encode()).hex()
                fin = tl.call(
                    {
                        "cmd": "opt_finalize_with_proof",
                        "transition_txid": txid,
                        "proof_txid": proof_txid,
                        "actor": setup["auth_col_a"],
                        "current_height": blk_h,
                        "block_hash": blk_hash,
                        "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                        "transition_digest_hex": td.hex(),
                        "hook_digest_hex": hook_digest.hex(),
                        "proof_envelope_hex": proof_env.hex(),
                        "verifier_mode": "registry_dispatcher",
                    }
                )
                fin_rt_ms = (time.perf_counter_ns() - tf0) / 1e6
                assert fin["ok"] and fin["status"] == "Finalized", fin
                assert fin["systemCode"] == 4
                assert fin["assuranceKind"] == "actual_cryptographic"
                assert fin["priorStateCommitment"] == exp_prior_c.hex()
                assert fin["resultingStateCommitment"] == exp_next_c.hex()
                assert fin["authTransitionCommitment"] == exp_auth_c.hex()

                dispatch_ms = fin["dispatchUs"] / 1000.0
                total_verify_ms = fin["verifyUs"] / 1000.0
                native_auth_ms = fin["nativeAuthUs"] / 1000.0
                whir_verify_ms = fin["whirVerifyUs"] / 1000.0
                whir_ipc_ms = fin["whirIpcUs"] / 1000.0
                commit_ms = fin["commitUs"] / 1000.0
                transport_ms = max(0.0, fin_rt_ms - (dispatch_ms + total_verify_ms + commit_ms))

                finality_ms = pb["total_prove_ms"] + cosign_ms + stage_ms + fin_rt_ms
                perceived_ack_ms = finality_ms  # Synchronous waits for full WHIR finality!
            else:
                # --- MODE C: OPTIMISTIC PROVISIONAL -> ASYNC WHIR FINALITY ---
                hook_digest = compute_provisional_hook_digest(td, next_ch["manifest_commitment"])
                hook_str = format_qproof_hook(hook_digest)

                assert pool is not None
                fut = pool.submit(_prove_lms_and_whir_bundle, **prove_kwargs)

                t_cs0 = time.perf_counter_ns()
                opret = encode_rollover_op_return(seq, PROPERTY_ID, da, db, fee, hook=hook_str)
                tx = build_signed_rollover_tx(
                    in_txid=curr_txid,
                    in_vout=0,
                    in_sats=curr_sats,
                    prev_ch=curr_ch,
                    next_spk=next_ch["script_pubkey"],
                    next_sats=next_sats,
                    op_return_payload=opret,
                    nonce_salt=f"{mode_id}:{seq}".encode(),
                )
                raw_hex = tx.serialize().hex()
                cosign_ms = (time.perf_counter_ns() - t_cs0) / 1e6

                tm0 = time.perf_counter_ns()
                acc = node.rpc.call("testmempoolaccept", [raw_hex])[0]
                assert acc["allowed"] is True, acc
                txid = node.rpc.call("sendrawtransaction", raw_hex)
                blk_hash = node.mine(1)[0]
                blk_h = node.height()
                mine_ms = (time.perf_counter_ns() - tm0) / 1e6

                expiry_h = blk_h + EXPIRY_WINDOW_BLOCKS
                ts0 = time.perf_counter_ns()
                ack = tl.call(
                    {
                        "cmd": "opt_submit_provisional",
                        "block_height": blk_h,
                        "block_hash": blk_hash,
                        "raw_tx_hex": raw_hex,
                        "parent_satoshis": curr_sats,
                        "parent_script_hex": curr_ch["script_pubkey"].hex(),
                        "program_id_hex": program_id_hex,
                        "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                        "expiry_height": expiry_h,
                        "property_id": PROPERTY_ID,
                        "tap_manifest_next_commitment_hex": next_ch["manifest_commitment"].hex(),
                    }
                )
                stage_ms = (time.perf_counter_ns() - ts0) / 1e6
                assert ack["ok"] and ack["status"] == "Pending", ack
                assert ack["priorStateCommitment"] == exp_prior_c.hex()
                assert ack["resultingStateCommitment"] == exp_next_c.hex()

                perceived_ack_ms = cosign_ms + stage_ms

                # Verify provisional isolation: finalized_book still holds C_{seq-1} unretired!
                if seq == 1 or seq == N_WHIR_ROLLOVERS:
                    cp = tl.call({"cmd": "opt_channel_balances", "channel": curr_ch["address"]})
                    assert cp["ok"] and cp["retired"] is False, cp
                    cn = tl.call({"cmd": "opt_channel_balances", "channel": next_ch["address"]})
                    assert cn["ok"] is False

                pb = fut.result()

                tf0 = time.perf_counter_ns()
                proof_env = encode_whir_taproot_proof_envelope(
                    pb["sig_a"], pb["sig_b"], curr_ch, next_ch, pb["shzw01"]
                )
                proof_txid = sha256(f"proof_tx:{mode_id}:{seq}:{txid}".encode()).hex()
                fin = tl.call(
                    {
                        "cmd": "opt_finalize_with_proof",
                        "transition_txid": txid,
                        "proof_txid": proof_txid,
                        "actor": setup["auth_col_a"],
                        "current_height": blk_h,
                        "block_hash": blk_hash,
                        "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                        "transition_digest_hex": td.hex(),
                        "hook_digest_hex": hook_digest.hex(),
                        "proof_envelope_hex": proof_env.hex(),
                        "verifier_mode": "registry_dispatcher",
                    }
                )
                fin_rt_ms = (time.perf_counter_ns() - tf0) / 1e6
                assert fin["ok"] and fin["status"] == "Finalized", fin
                assert fin["systemCode"] == 4
                assert fin["assuranceKind"] == "actual_cryptographic"
                assert fin["priorStateCommitment"] == exp_prior_c.hex()
                assert fin["resultingStateCommitment"] == exp_next_c.hex()
                assert fin["authTransitionCommitment"] == exp_auth_c.hex()

                dispatch_ms = fin["dispatchUs"] / 1000.0
                total_verify_ms = fin["verifyUs"] / 1000.0
                native_auth_ms = fin["nativeAuthUs"] / 1000.0
                whir_verify_ms = fin["whirVerifyUs"] / 1000.0
                whir_ipc_ms = fin["whirIpcUs"] / 1000.0
                commit_ms = fin["commitUs"] / 1000.0
                transport_ms = max(0.0, fin_rt_ms - (dispatch_ms + total_verify_ms + commit_ms))
                finality_ms = max(perceived_ack_ms, pb["total_prove_ms"]) + fin_rt_ms

            cosign_ms_l.append(cosign_ms)
            lms_prove_ms_l.append(pb["lms_ipc_ms"])
            whir_synth_ms_l.append(pb["whir_synth_ms"])
            whir_prove_ms_l.append(pb["whir_prove_ms"])
            whir_prove_wall_ms_l.append(pb["whir_wall_ms"])
            stage_ms_l.append(stage_ms)
            transport_ms_l.append(transport_ms)
            dispatch_ms_l.append(dispatch_ms)
            native_auth_ms_l.append(native_auth_ms)
            whir_verify_ms_l.append(whir_verify_ms)
            whir_ipc_ms_l.append(whir_ipc_ms)
            total_verify_ms_l.append(total_verify_ms)
            commit_ms_l.append(commit_ms)
            ack_ms_l.append(perceived_ack_ms)
            finality_ms_l.append(finality_ms)
            mine_ms_l.append(mine_ms)
            vsize_l.append(int(acc["vsize"]))
            wit_l.append(tx.witness_bytes())
            shzw01_bytes_l.append(len(pb["shzw01"]))
            whir_raw_proof_bytes_l.append(int(pb["whir_resp"]["proof_bytes"]))
            total_env_bytes_l.append(len(proof_env))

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
                    "transition_digest_hex": td.hex(),
                    "hook_digest_hex": hook_digest.hex(),
                    "prior_state_commitment": exp_prior_c.hex(),
                    "resulting_state_commitment": exp_next_c.hex(),
                    "auth_transition_commitment": exp_auth_c.hex(),
                    "proof_envelope_hex": proof_env.hex(),
                }
            )

            bal_a = bal_a_after
            bal_b = bal_b_after
            fee_total = fee_after
            curr_ch = next_ch
            curr_txid = txid
            curr_sats = next_sats

        tip_h = node.height()
        tip_hash = node.rpc.call("getblockhash", tip_h)
        snap = tl.call({"cmd": "opt_snapshot", "block_height": tip_h, "block_hash": tip_hash})
        assert snap["ok"] and snap["pendingCount"] == 0 and snap["finalizedCount"] == N_WHIR_ROLLOVERS
        assert snap["zkReceiptCount"] == N_WHIR_ROLLOVERS and snap["spentLmsSlotCount"] == 2 * N_WHIR_ROLLOVERS

        # Final 7-block withdrawal settlement
        wa_txid, wa_hex, wa_sats, wa_spk, _ = build_withdraw_tx(node, setup["priv_col_a"], 0x420000 + seed_prefix * 10 + 1, 0)
        assert tl.call({"cmd": "opt_apply_withdraw", "block_height": node.height(), "raw_tx_hex": wa_hex, "parent_satoshis": wa_sats, "parent_script_hex": wa_spk.hex()})["ok"]
        wb_txid, wb_hex, wb_sats, wb_spk, _ = build_withdraw_tx(node, setup["priv_col_b"], 0x420000 + seed_prefix * 10 + 2, 1)
        assert tl.call({"cmd": "opt_apply_withdraw", "block_height": node.height(), "raw_tx_hex": wb_hex, "parent_satoshis": wb_sats, "parent_script_hex": wb_spk.hex()})["ok"]
        node.mine(DISPUTE_WINDOW_BLOCKS)
        stl = tl.call({"cmd": "opt_settle_withdrawals", "block_height": node.height()})
        assert stl["ok"] and stl["settledCount"] == 2
        ba = tl.call({"cmd": "opt_balance", "account": setup["auth_col_a"], "property_id": PROPERTY_ID})
        bb = tl.call({"cmd": "opt_balance", "account": setup["auth_col_b"], "property_id": PROPERTY_ID})
        assert int(ba["availableAtoms"]) == bal_a and int(bb["availableAtoms"]) == bal_b
        assert int(ba["feeSinkAtoms"]) == fee_total
        assert int(ba["availableAtoms"]) + int(bb["availableAtoms"]) + int(ba["feeSinkAtoms"]) == 2 * INITIAL_BALANCE_ATOMS

        tl_m = tl.close()
        w_m = worker.close()
        ack_s = sum(ack_ms_l) / 1000.0
        fin_s = sum(finality_ms_l) / 1000.0

        report = {
            "mode_id": mode_id,
            "label": label,
            "verifier_system": "ZkSystem::WhirChannel (code=4)",
            "whir_proof_verified": True,
            "whir_relation_id": WHIR_CHANNEL_RELATION_ID,
            "whir_profile_id": WHIR_CHANNEL_PROFILE,
            "whir_vk_sha256": whir_prover.vk_sha256,
            "optimistic_provisional": optimistic,
            "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
            "assurance_kind": "actual_cryptographic",
            "program_id": program_id_hex,
            "vk_bytes": vk_bytes_len,
            "lms_tree_keygen_ms": round(keygen_ms, 3),
            "n_transitions": N_WHIR_ROLLOVERS,
            "pre_withdraw_snapshot": snap,
            "final_accounting": {
                "col_a_atoms": bal_a,
                "col_b_atoms": bal_b,
                "fee_sink_atoms": fee_total,
                "total_conserved_atoms": bal_a + bal_b + fee_total,
                "withdraw_txids": [wa_txid, wb_txid],
            },
            "bytes": {
                "tx_vsize_vbytes": summarize_samples([float(x) for x in vsize_l]),
                "witness_bytes": summarize_samples([float(x) for x in wit_l]),
                "qproof_blob_bytes": 3170,
                "whir_raw_proof_bytes": summarize_samples([float(x) for x in whir_raw_proof_bytes_l]),
                "whir_shzw01_bytes": summarize_samples([float(x) for x in shzw01_bytes_l]),
                "total_proof_envelope_bytes": summarize_samples([float(x) for x in total_env_bytes_l]),
            },
            "tradelayer_compute_latency_ms": {
                "perceived_initial_ack": summarize_samples(ack_ms_l),
                "total_time_to_finality": summarize_samples(finality_ms_l),
                "components": {
                    "cosign": summarize_samples(cosign_ms_l),
                    "lms_prove": summarize_samples(lms_prove_ms_l),
                    "whir_r1cs_synth": summarize_samples(whir_synth_ms_l),
                    "whir_prove": summarize_samples(whir_prove_ms_l),
                    "whir_prove_with_ipc": summarize_samples(whir_prove_wall_ms_l),
                    "stage_provisional": summarize_samples(stage_ms_l),
                    "transport_ipc": summarize_samples(transport_ms_l),
                    "verifier_dispatch": summarize_samples(dispatch_ms_l),
                    "native_auth_verify": summarize_samples(native_auth_ms_l),
                    "whir_verify": summarize_samples(whir_verify_ms_l),
                    "whir_verifier_ipc": summarize_samples(whir_ipc_ms_l),
                    "total_verify_in_registry": summarize_samples(total_verify_ms_l),
                    "settlement_commit": summarize_samples(commit_ms_l),
                },
            },
            "bitcoin_regtest_confirmation_ms": summarize_samples(mine_ms_l),
            "throughput_tx_per_sec": {
                "perceived_ack_tradelayer_only": round(N_WHIR_ROLLOVERS / ack_s, 2),
                "finalized_tradelayer_only": round(N_WHIR_ROLLOVERS / fin_s, 3),
            },
            "rust_process_metrics": tl_m,
            "lms_worker_metrics": w_m,
            "sample_txids": [replay_records[0]["txid"], replay_records[-1]["txid"]],
        }
        replay_bundle = {
            "genesis_hash": node.genesis_hash,
            "anchor_hex": anchor.hex(),
            "whir_vk_sha256": whir_prover.vk_sha256,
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
            "expected_state_root": snap["finalizedStateRoot"],
            "expected_final_channel": curr_ch["address"],
            "expected_col_a": bal_a,
            "expected_col_b": bal_b,
            "expected_fee_sink": fee_total,
        }
        return report, replay_bundle
    finally:
        if pool is not None:
            pool.shutdown(wait=True)
        if worker.proc.poll() is None:
            worker.close()
        if tl.proc.poll() is None:
            tl.close()


# ------------------------------------------------------------------ Cold Independent Replay (W_REPLAY)


def run_independent_whir_cold_replay(
    bundle: Dict[str, Any],
    whir_bin: Path,
    vk_path: Path,
) -> Dict[str, Any]:
    """Spawns a brand-new isolated `tradelayer-pqsb-rollover` + brand-new `tl-whir-channel serve-verifier`
    and independently replays all Mode C WHIR-backed transitions from raw Bitcoin txs + proofs."""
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
        assert tl.call(
            {
                "cmd": "opt_configure_whir_verifier",
                "binary_path": str(whir_bin),
                "vk_path": str(vk_path),
                "expected_vk_sha256": bundle["whir_vk_sha256"],
            }
        )["ok"]
        reg = tl.call(
            {
                "cmd": "opt_register_whir_program",
                "height": 2,
                "arm": ARM_STR,
                "chain_genesis_hash_hex": bundle["genesis_hash"],
                "whir_vk_sha256_hex": bundle["whir_vk_sha256"],
                "lms_pubkey_a_hex": bundle["lms_pubkey_a_hex"],
                "lms_pubkey_b_hex": bundle["lms_pubkey_b_hex"],
                "shadow_authority_id_hex": bundle["shadow_authority_id_hex"],
                "policy_id_hex": bundle["policy_id_hex"],
                "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                "max_verify_ms": "500",
            }
        )
        assert reg["ok"] and reg["programId"] == bundle["program_id_hex"]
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
                    "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                    "expiry_height": rec["expiry_height"],
                    "property_id": PROPERTY_ID,
                    "tap_manifest_next_commitment_hex": rec["tap_manifest_next_commitment_hex"],
                }
            )
            assert ack["ok"] and ack["priorStateCommitment"] == rec["prior_state_commitment"]
            assert ack["resultingStateCommitment"] == rec["resulting_state_commitment"]
            fin = tl.call(
                {
                    "cmd": "opt_finalize_with_proof",
                    "transition_txid": rec["txid"],
                    "proof_txid": rec["proof_txid"],
                    "actor": bundle["auth_col_a"],
                    "current_height": rec["block_height"],
                    "block_hash": rec["block_hash"],
                    "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                    "transition_digest_hex": rec["transition_digest_hex"],
                    "hook_digest_hex": rec["hook_digest_hex"],
                    "proof_envelope_hex": rec["proof_envelope_hex"],
                    "verifier_mode": "registry_dispatcher",
                }
            )
            assert fin["ok"] and fin["status"] == "Finalized", fin
            assert fin["authTransitionCommitment"] == rec["auth_transition_commitment"]
        replay_ms = (time.perf_counter_ns() - t0) / 1e6

        snap = tl.call({"cmd": "opt_snapshot", "block_height": bundle["tip_height"], "block_hash": bundle["tip_hash"]})
        ch = tl.call({"cmd": "opt_channel_balances", "channel": bundle["expected_final_channel"]})
        bal = tl.call({"cmd": "opt_balance", "account": bundle["alice_addr"], "property_id": PROPERTY_ID})
        tl.close()

        ok = (
            snap["finalizedStateRoot"] == bundle["expected_state_root"]
            and int(ch["A"]["1"]) == bundle["expected_col_a"]
            and int(ch["B"]["1"]) == bundle["expected_col_b"]
            and int(bal["feeSinkAtoms"]) == bundle["expected_fee_sink"]
            and snap["finalizedCount"] == len(bundle["records"])
            and snap["zkReceiptCount"] == len(bundle["records"])
        )
        assert ok, (snap, ch, bal)
        return {
            "gate": "W_REPLAY",
            "passed": True,
            "replayed_transitions": len(bundle["records"]),
            "replay_wall_ms": round(replay_ms, 2),
            "replayed_state_root": snap["finalizedStateRoot"],
            "matches_primary_state_root": True,
        }
    finally:
        if tl.proc.poll() is None:
            tl.close()


# ------------------------------------------------------------------ Fail-Closed WHIR Gates (W1..W5)


def run_whir_fail_closed_gates(
    node: RegtestBitcoind,
    whir_bin: Path,
    vk_path: Path,
    whir_prover: WhirProverClient,
) -> Dict[str, Any]:
    """Qualifies missing, tampered, wrong-chain, unavailable, wrong-version, mock/recorded,
    and OTS-reuse WHIR proofs on isolated regtest with exact atomic recovery checks."""
    tl = JsonLineProcess([str(TL_BIN)])
    worker = JsonLineProcess([NODE_BIN, str(LMS_WORKER)])
    gates: Dict[str, Any] = {}
    try:
        label = "whir_fail_closed_gates"
        tree_a, tree_b, lms_pub_a, lms_pub_b, _ = init_lms_pair(worker, label)
        policy_id = sha256(b"TL-QPROOF-WHIR-03/policy/fail_closed")
        anchor = sha256(b"TL-QPROOF-WHIR-03/anchor/fail_closed")
        genesis_bytes = bytes.fromhex(node.genesis_hash)

        setup = fund_and_commit_channel(
            node=node,
            seed_prefix=77,
            label=label,
            lms_pub_a=lms_pub_a,
            lms_pub_b=lms_pub_b,
            policy_id=policy_id,
        )
        auth_policy_hash = compute_whir_auth_policy_hash(
            setup["auth_col_a"], setup["auth_col_b"], policy_id
        )
        lms_pubkeys_hash = compute_whir_lms_pubkeys_hash(lms_pub_a, lms_pub_b)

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
                "binary_path": str(whir_bin),
                "vk_path": str(vk_path),
                "expected_vk_sha256": whir_prover.vk_sha256,
            }
        )["ok"]
        reg = tl.call(
            {
                "cmd": "opt_register_whir_program",
                "height": 2,
                "arm": ARM_STR,
                "chain_genesis_hash_hex": node.genesis_hash,
                "whir_vk_sha256_hex": whir_prover.vk_sha256,
                "lms_pubkey_a_hex": lms_pub_a.hex(),
                "lms_pubkey_b_hex": lms_pub_b.hex(),
                "shadow_authority_id_hex": setup["shadow_auth_id"].hex(),
                "policy_id_hex": policy_id.hex(),
                "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                "max_verify_ms": "500",
            }
        )
        assert reg["ok"], reg
        pid = reg["programId"]
        for acct in (setup["alice_addr"], setup["bob_addr"]):
            assert tl.call({"cmd": "opt_credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})["ok"]
        for ckey in ("commit_a", "commit_b"):
            cm = setup[ckey]
            assert tl.call({"cmd": "opt_apply_commit", "block_height": cm["height"], "raw_tx_hex": cm["raw_tx_hex"], "parent_satoshis": cm["parent_satoshis"], "parent_script_hex": cm["parent_script_hex"]})["ok"]

        c0 = setup["c0"]
        c0_txid = setup["commit_a"]["txid"]
        c0_sats = CHANNEL_START_SATS
        h0 = node.height()
        bh0 = node.rpc.call("getblockhash", h0)
        root_before = tl.call({"cmd": "opt_snapshot", "block_height": h0, "block_hash": bh0})["finalizedStateRoot"]

        def make_candidate(epoch_idx: int, da: int, db: int, fee: int, salt_tag: str):
            nxt = derive_taproot_channel(
                seed_prefix=77,
                epoch_idx=epoch_idx,
                label=f"{label}_{salt_tag}",
                network_id=setup["network_id"],
                shadow_auth_id=setup["shadow_auth_id"],
                policy_id=policy_id,
            )
            td = compute_transition_digest(
                network="regtest",
                arm_str=ARM_STR,
                prev_txid_display=c0_txid,
                prev_vout=0,
                prev_channel_spk=c0["script_pubkey"],
                next_channel_spk=nxt["script_pubkey"],
                rollover_seq=1,
                property_id=PROPERTY_ID,
                balance_a_before=INITIAL_BALANCE_ATOMS,
                balance_b_before=INITIAL_BALANCE_ATOMS,
                delta_a=da,
                delta_b=db,
                fee_sink=fee,
                balance_a_after=INITIAL_BALANCE_ATOMS + da,
                balance_b_after=INITIAL_BALANCE_ATOMS + db,
                withdraw_authority_a=setup["auth_col_a"],
                withdraw_authority_b=setup["auth_col_b"],
                lms_pubkey_a=lms_pub_a,
                lms_pubkey_b=lms_pub_b,
                tap_manifest_next_commitment=nxt["manifest_commitment"],
            )
            hd = compute_provisional_hook_digest(td, nxt["manifest_commitment"])
            opret = encode_rollover_op_return(1, PROPERTY_ID, da, db, fee, hook=format_qproof_hook(hd))
            tx = build_signed_rollover_tx(
                in_txid=c0_txid,
                in_vout=0,
                in_sats=c0_sats,
                prev_ch=c0,
                next_spk=nxt["script_pubkey"],
                next_sats=c0_sats - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS,
                op_return_payload=opret,
                nonce_salt=f"fc:{salt_tag}:{epoch_idx}".encode(),
            )
            return nxt, td, hd, tx.serialize().hex(), tx.txid()

        # W1: Missing WHIR proof -> stays Pending, withdrawal locked, expires cleanly
        nxt1, td1, hd1, raw1, txid1 = make_candidate(1, 50_000, -51_000, 1_000, "w1_missing")
        ack1 = tl.call(
            {
                "cmd": "opt_submit_provisional",
                "block_height": h0,
                "block_hash": bh0,
                "raw_tx_hex": raw1,
                "parent_satoshis": c0_sats,
                "parent_script_hex": c0["script_pubkey"].hex(),
                "program_id_hex": pid,
                "verifier_version": 1,
                "expiry_height": h0 + 2,
                "property_id": PROPERTY_ID,
                "tap_manifest_next_commitment_hex": nxt1["manifest_commitment"].hex(),
            }
        )
        assert ack1["ok"] and ack1["status"] == "Pending"
        _, wa_hex, wa_sats, wa_spk, _ = build_withdraw_tx(node, setup["priv_col_a"], 0x450001, 0)
        w_locked = tl.call({"cmd": "opt_apply_withdraw", "block_height": h0, "raw_tx_hex": wa_hex, "parent_satoshis": wa_sats, "parent_script_hex": wa_spk.hex()})
        assert not w_locked["ok"] and "ProvisionalValueLocked" in w_locked["error"], w_locked
        exp = tl.call({"cmd": "opt_expire_pending", "current_height": h0 + 3})
        assert exp["ok"] and txid1 in exp["expiredTxids"] and exp["pendingCount"] == 0
        st1 = tl.call({"cmd": "opt_audit_status", "transition_txid": txid1})
        root_after_w1 = tl.call({"cmd": "opt_snapshot", "block_height": h0, "block_hash": bh0})["finalizedStateRoot"]
        assert st1["status"] == "Expired" and root_after_w1 == root_before
        gates["W1_missing_proof_locked_and_expired"] = {
            "passed": True,
            "withdraw_error": w_locked["error"],
            "final_status": st1["status"],
            "state_root_unchanged": True,
        }

        # W2: Tampered WHIR SHZW01 proof (1-bit flip) -> rejected fail-closed, state unchanged
        nxt2, td2, hd2, raw2, txid2 = make_candidate(2, 60_000, -61_000, 1_000, "w2_tamper")
        ack2 = tl.call(
            {
                "cmd": "opt_submit_provisional",
                "block_height": h0,
                "block_hash": bh0,
                "raw_tx_hex": raw2,
                "parent_satoshis": c0_sats,
                "parent_script_hex": c0["script_pubkey"].hex(),
                "program_id_hex": pid,
                "verifier_version": 1,
                "expiry_height": h0 + 20,
                "property_id": PROPERTY_ID,
                "tap_manifest_next_commitment_hex": nxt2["manifest_commitment"].hex(),
            }
        )
        assert ack2["ok"]
        pb2 = _prove_lms_and_whir_bundle(
            lms_worker=worker,
            whir_prover=whir_prover,
            tree_a=tree_a,
            tree_b=tree_b,
            slot=0,
            td=td2,
            salt="w2",
            chain_genesis_hash=genesis_bytes,
            auth_policy_hash=auth_policy_hash,
            lms_pubkeys_hash=lms_pubkeys_hash,
            prev_spk=c0["script_pubkey"],
            next_spk=nxt2["script_pubkey"],
            bal_a_before=INITIAL_BALANCE_ATOMS,
            bal_b_before=INITIAL_BALANCE_ATOMS,
            fee_sink_before=0,
            seq_before=0,
            bal_a_after=INITIAL_BALANCE_ATOMS + 60_000,
            bal_b_after=INITIAL_BALANCE_ATOMS - 61_000,
            fee_sink_after=1_000,
            seq_after=1,
            fee_atoms=1_000,
        )
        tampered_shzw = bytearray(pb2["shzw01"])
        tampered_shzw[-100] ^= 0x01  # 1-bit flip inside Spartan-WHIR proof bytes!
        env2_bad = encode_whir_taproot_proof_envelope(
            pb2["sig_a"], pb2["sig_b"], c0, nxt2, bytes(tampered_shzw)
        )
        rej2 = tl.call(
            {
                "cmd": "opt_finalize_with_proof",
                "transition_txid": txid2,
                "proof_txid": sha256(b"w2_bad").hex(),
                "actor": setup["auth_col_a"],
                "current_height": h0,
                "block_hash": bh0,
                "verifier_version": 1,
                "transition_digest_hex": td2.hex(),
                "hook_digest_hex": hd2.hex(),
                "proof_envelope_hex": env2_bad.hex(),
                "verifier_mode": "registry_dispatcher",
            }
        )
        st2 = tl.call({"cmd": "opt_audit_status", "transition_txid": txid2})
        root_after_w2 = tl.call({"cmd": "opt_snapshot", "block_height": h0, "block_hash": bh0})["finalizedStateRoot"]
        assert not rej2["ok"] and st2["status"] == "Rejected" and root_after_w2 == root_before, (rej2, st2)
        gates["W2_tampered_whir_proof_rejected"] = {
            "passed": True,
            "error": rej2["error"],
            "final_status": st2["status"],
            "state_root_unchanged": True,
        }

        # W3: Wrong chain_genesis_hash in VK registration + mutated state proof rejected
        wrong_gen = sha256(b"wrong_chain_genesis_not_regtest")
        reg_wrong = tl.call(
            {
                "cmd": "opt_register_whir_program",
                "height": 3,
                "arm": ARM_STR,
                "chain_genesis_hash_hex": wrong_gen.hex(),
                "whir_vk_sha256_hex": whir_prover.vk_sha256,
                "lms_pubkey_a_hex": lms_pub_a.hex(),
                "lms_pubkey_b_hex": lms_pub_b.hex(),
                "shadow_authority_id_hex": setup["shadow_auth_id"].hex(),
                "policy_id_hex": policy_id.hex(),
                "verifier_version": 1,
                "max_verify_ms": "500",
            }
        )
        assert reg_wrong["ok"]
        nxt3, td3, hd3, raw3, txid3 = make_candidate(3, 70_000, -71_000, 1_000, "w3_wrong_chain")
        rej_chain = tl.call(
            {
                "cmd": "opt_submit_provisional",
                "block_height": h0,
                "block_hash": bh0,
                "raw_tx_hex": raw3,
                "parent_satoshis": c0_sats,
                "parent_script_hex": c0["script_pubkey"].hex(),
                "program_id_hex": reg_wrong["programId"],
                "verifier_version": 1,
                "expiry_height": h0 + 20,
                "property_id": PROPERTY_ID,
                "tap_manifest_next_commitment_hex": nxt3["manifest_commitment"].hex(),
            }
        )
        assert not rej_chain["ok"] and "chain_genesis_hash" in rej_chain["error"], rej_chain
        # Also test cross-transition WHIR proof swap (valid WHIR proof for nxt2 submitted for nxt3!)
        ack3 = tl.call(
            {
                "cmd": "opt_submit_provisional",
                "block_height": h0,
                "block_hash": bh0,
                "raw_tx_hex": raw3,
                "parent_satoshis": c0_sats,
                "parent_script_hex": c0["script_pubkey"].hex(),
                "program_id_hex": pid,
                "verifier_version": 1,
                "expiry_height": h0 + 20,
                "property_id": PROPERTY_ID,
                "tap_manifest_next_commitment_hex": nxt3["manifest_commitment"].hex(),
            }
        )
        assert ack3["ok"]
        sig3a, sig3b, _, _ = prove_lms_pair(worker, tree_a, tree_b, 1, td3, "w3_swap")
        # Valid LMS sigs for nxt3, but mismatched WHIR proof from nxt2 -> must fail WHIR statement check!
        env3_swapped = encode_whir_taproot_proof_envelope(sig3a, sig3b, c0, nxt3, pb2["shzw01"])
        rej_swap = tl.call(
            {
                "cmd": "opt_finalize_with_proof",
                "transition_txid": txid3,
                "proof_txid": sha256(b"w3_swap").hex(),
                "actor": setup["auth_col_a"],
                "current_height": h0,
                "block_hash": bh0,
                "verifier_version": 1,
                "transition_digest_hex": td3.hex(),
                "hook_digest_hex": hd3.hex(),
                "proof_envelope_hex": env3_swapped.hex(),
                "verifier_mode": "registry_dispatcher",
            }
        )
        root_after_w3 = tl.call({"cmd": "opt_snapshot", "block_height": h0, "block_hash": bh0})["finalizedStateRoot"]
        assert not rej_swap["ok"] and root_after_w3 == root_before, rej_swap
        gates["W3_wrong_chain_and_swapped_state_proof_rejected"] = {
            "passed": True,
            "wrong_chain_error": rej_chain["error"],
            "swapped_whir_proof_error": rej_swap["error"],
            "state_root_unchanged": True,
        }

        # W4: Unavailable WHIR verifier -> stays Pending (zero silent finality!), recovers cleanly when re-enabled!
        nxt4, td4, hd4, raw4, txid4 = make_candidate(4, 80_000, -81_000, 1_000, "w4_unavail")
        assert tl.call(
            {
                "cmd": "opt_submit_provisional",
                "block_height": h0,
                "block_hash": bh0,
                "raw_tx_hex": raw4,
                "parent_satoshis": c0_sats,
                "parent_script_hex": c0["script_pubkey"].hex(),
                "program_id_hex": pid,
                "verifier_version": 1,
                "expiry_height": h0 + 20,
                "property_id": PROPERTY_ID,
                "tap_manifest_next_commitment_hex": nxt4["manifest_commitment"].hex(),
            }
        )["ok"]
        pb4 = _prove_lms_and_whir_bundle(
            lms_worker=worker,
            whir_prover=whir_prover,
            tree_a=tree_a,
            tree_b=tree_b,
            slot=2,
            td=td4,
            salt="w4",
            chain_genesis_hash=genesis_bytes,
            auth_policy_hash=auth_policy_hash,
            lms_pubkeys_hash=lms_pubkeys_hash,
            prev_spk=c0["script_pubkey"],
            next_spk=nxt4["script_pubkey"],
            bal_a_before=INITIAL_BALANCE_ATOMS,
            bal_b_before=INITIAL_BALANCE_ATOMS,
            fee_sink_before=0,
            seq_before=0,
            bal_a_after=INITIAL_BALANCE_ATOMS + 80_000,
            bal_b_after=INITIAL_BALANCE_ATOMS - 81_000,
            fee_sink_after=1_000,
            seq_after=1,
            fee_atoms=1_000,
        )
        env4 = encode_whir_taproot_proof_envelope(pb4["sig_a"], pb4["sig_b"], c0, nxt4, pb4["shzw01"])
        assert tl.call({"cmd": "opt_set_whir_verifier_enabled", "enabled": False})["ok"]
        unavail = tl.call(
            {
                "cmd": "opt_finalize_with_proof",
                "transition_txid": txid4,
                "proof_txid": sha256(b"w4_try1").hex(),
                "actor": setup["auth_col_a"],
                "current_height": h0,
                "block_hash": bh0,
                "verifier_version": 1,
                "transition_digest_hex": td4.hex(),
                "hook_digest_hex": hd4.hex(),
                "proof_envelope_hex": env4.hex(),
                "verifier_mode": "registry_dispatcher",
            }
        )
        assert not unavail["ok"] and "VerifierUnavailable" in unavail["error"], unavail
        st4_mid = tl.call({"cmd": "opt_audit_status", "transition_txid": txid4})
        root_mid = tl.call({"cmd": "opt_snapshot", "block_height": h0, "block_hash": bh0})["finalizedStateRoot"]
        assert st4_mid["status"] == "Pending" and root_mid == root_before
        # Re-enable WHIR verifier and verify atomic recovery succeeds!
        assert tl.call({"cmd": "opt_set_whir_verifier_enabled", "enabled": True})["ok"]
        fin4 = tl.call(
            {
                "cmd": "opt_finalize_with_proof",
                "transition_txid": txid4,
                "proof_txid": sha256(b"w4_try2").hex(),
                "actor": setup["auth_col_a"],
                "current_height": h0,
                "block_hash": bh0,
                "verifier_version": 1,
                "transition_digest_hex": td4.hex(),
                "hook_digest_hex": hd4.hex(),
                "proof_envelope_hex": env4.hex(),
                "verifier_mode": "registry_dispatcher",
            }
        )
        assert fin4["ok"] and fin4["status"] == "Finalized" and fin4["stateRootAfter"] != root_before, fin4
        gates["W4_unavailable_verifier_blocks_then_recovers"] = {
            "passed": True,
            "unavailable_error": unavail["error"],
            "status_while_unavailable": st4_mid["status"],
            "recovered_status": fin4["status"],
            "recovered_state_root": fin4["stateRootAfter"],
        }

        # W5: Wrong verifier version (v2), MockZkVerifier, RecordedZkVerifier, and OTS slot reuse -> ALL rejected!
        nxt5 = derive_taproot_channel(
            seed_prefix=77,
            epoch_idx=5,
            label="w5_neg",
            network_id=setup["network_id"],
            shadow_auth_id=setup["shadow_auth_id"],
            policy_id=policy_id,
        )
        c1_sats = c0_sats - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS
        td5 = compute_transition_digest(
            network="regtest",
            arm_str=ARM_STR,
            prev_txid_display=txid4,
            prev_vout=0,
            prev_channel_spk=nxt4["script_pubkey"],
            next_channel_spk=nxt5["script_pubkey"],
            rollover_seq=2,
            property_id=PROPERTY_ID,
            balance_a_before=INITIAL_BALANCE_ATOMS + 80_000,
            balance_b_before=INITIAL_BALANCE_ATOMS - 81_000,
            delta_a=-20_000,
            delta_b=19_000,
            fee_sink=1_000,
            balance_a_after=INITIAL_BALANCE_ATOMS + 60_000,
            balance_b_after=INITIAL_BALANCE_ATOMS - 62_000,
            withdraw_authority_a=setup["auth_col_a"],
            withdraw_authority_b=setup["auth_col_b"],
            lms_pubkey_a=lms_pub_a,
            lms_pubkey_b=lms_pub_b,
            tap_manifest_next_commitment=nxt5["manifest_commitment"],
        )
        hd5 = compute_provisional_hook_digest(td5, nxt5["manifest_commitment"])
        tx5 = build_signed_rollover_tx(
            in_txid=txid4,
            in_vout=0,
            in_sats=c1_sats,
            prev_ch=nxt4,
            next_spk=nxt5["script_pubkey"],
            next_sats=c1_sats - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS,
            op_return_payload=encode_rollover_op_return(2, PROPERTY_ID, -20_000, 19_000, 1_000, hook=format_qproof_hook(hd5)),
            nonce_salt=b"w5_neg",
        )
        raw5 = tx5.serialize().hex()
        txid5 = tx5.txid()
        # 5a: Wrong version v2 at staging
        bad_ver = tl.call(
            {
                "cmd": "opt_submit_provisional",
                "block_height": h0,
                "block_hash": bh0,
                "raw_tx_hex": raw5,
                "parent_satoshis": c1_sats,
                "parent_script_hex": nxt4["script_pubkey"].hex(),
                "program_id_hex": pid,
                "verifier_version": 2,
                "expiry_height": h0 + 20,
                "property_id": PROPERTY_ID,
                "tap_manifest_next_commitment_hex": nxt5["manifest_commitment"].hex(),
            }
        )
        assert not bad_ver["ok"] and "VerifierVersionMismatch" in bad_ver["error"], bad_ver
        # 5b: MockZkVerifier rejected
        assert tl.call(
            {
                "cmd": "opt_submit_provisional",
                "block_height": h0,
                "block_hash": bh0,
                "raw_tx_hex": raw5,
                "parent_satoshis": c1_sats,
                "parent_script_hex": nxt4["script_pubkey"].hex(),
                "program_id_hex": pid,
                "verifier_version": 1,
                "expiry_height": h0 + 20,
                "property_id": PROPERTY_ID,
                "tap_manifest_next_commitment_hex": nxt5["manifest_commitment"].hex(),
            }
        )["ok"]
        rej_mock = tl.call(
            {
                "cmd": "opt_finalize_with_proof",
                "transition_txid": txid5,
                "proof_txid": sha256(b"w5_mock").hex(),
                "actor": setup["auth_col_a"],
                "current_height": h0,
                "block_hash": bh0,
                "verifier_version": 1,
                "transition_digest_hex": td5.hex(),
                "hook_digest_hex": hd5.hex(),
                "proof_envelope_hex": env4.hex(),
                "verifier_mode": "mock",
            }
        )
        assert not rej_mock["ok"] and "NonAuthoritativeVerifier" in rej_mock["error"], rej_mock
        # 5c: RecordedZkVerifier rejected on a fresh candidate
        nxt5b = derive_taproot_channel(
            seed_prefix=77,
            epoch_idx=6,
            label="w5_rec",
            network_id=setup["network_id"],
            shadow_auth_id=setup["shadow_auth_id"],
            policy_id=policy_id,
        )
        td5b = compute_transition_digest(
            network="regtest",
            arm_str=ARM_STR,
            prev_txid_display=txid4,
            prev_vout=0,
            prev_channel_spk=nxt4["script_pubkey"],
            next_channel_spk=nxt5b["script_pubkey"],
            rollover_seq=2,
            property_id=PROPERTY_ID,
            balance_a_before=INITIAL_BALANCE_ATOMS + 80_000,
            balance_b_before=INITIAL_BALANCE_ATOMS - 81_000,
            delta_a=-25_000,
            delta_b=24_000,
            fee_sink=1_000,
            balance_a_after=INITIAL_BALANCE_ATOMS + 55_000,
            balance_b_after=INITIAL_BALANCE_ATOMS - 57_000,
            withdraw_authority_a=setup["auth_col_a"],
            withdraw_authority_b=setup["auth_col_b"],
            lms_pubkey_a=lms_pub_a,
            lms_pubkey_b=lms_pub_b,
            tap_manifest_next_commitment=nxt5b["manifest_commitment"],
        )
        hd5b = compute_provisional_hook_digest(td5b, nxt5b["manifest_commitment"])
        tx5b = build_signed_rollover_tx(
            in_txid=txid4,
            in_vout=0,
            in_sats=c1_sats,
            prev_ch=nxt4,
            next_spk=nxt5b["script_pubkey"],
            next_sats=c1_sats - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS,
            op_return_payload=encode_rollover_op_return(2, PROPERTY_ID, -25_000, 24_000, 1_000, hook=format_qproof_hook(hd5b)),
            nonce_salt=b"w5_rec",
        )
        assert tl.call(
            {
                "cmd": "opt_submit_provisional",
                "block_height": h0,
                "block_hash": bh0,
                "raw_tx_hex": tx5b.serialize().hex(),
                "parent_satoshis": c1_sats,
                "parent_script_hex": nxt4["script_pubkey"].hex(),
                "program_id_hex": pid,
                "verifier_version": 1,
                "expiry_height": h0 + 20,
                "property_id": PROPERTY_ID,
                "tap_manifest_next_commitment_hex": nxt5b["manifest_commitment"].hex(),
            }
        )["ok"]
        rej_rec = tl.call(
            {
                "cmd": "opt_finalize_with_proof",
                "transition_txid": tx5b.txid(),
                "proof_txid": sha256(b"w5_rec").hex(),
                "actor": setup["auth_col_a"],
                "current_height": h0,
                "block_hash": bh0,
                "verifier_version": 1,
                "transition_digest_hex": td5b.hex(),
                "hook_digest_hex": hd5b.hex(),
                "proof_envelope_hex": env4.hex(),
                "verifier_mode": "recorded",
            }
        )
        assert not rej_rec["ok"] and "NonAuthoritativeVerifier" in rej_rec["error"], rej_rec
        # 5d: OTS slot reuse (slot 2 was consumed in W4!) with a valid WHIR proof -> rejected fail-closed!
        nxt5c = derive_taproot_channel(
            seed_prefix=77,
            epoch_idx=7,
            label="w5_ots",
            network_id=setup["network_id"],
            shadow_auth_id=setup["shadow_auth_id"],
            policy_id=policy_id,
        )
        td5c = compute_transition_digest(
            network="regtest",
            arm_str=ARM_STR,
            prev_txid_display=txid4,
            prev_vout=0,
            prev_channel_spk=nxt4["script_pubkey"],
            next_channel_spk=nxt5c["script_pubkey"],
            rollover_seq=2,
            property_id=PROPERTY_ID,
            balance_a_before=INITIAL_BALANCE_ATOMS + 80_000,
            balance_b_before=INITIAL_BALANCE_ATOMS - 81_000,
            delta_a=-30_000,
            delta_b=29_000,
            fee_sink=1_000,
            balance_a_after=INITIAL_BALANCE_ATOMS + 50_000,
            balance_b_after=INITIAL_BALANCE_ATOMS - 52_000,
            withdraw_authority_a=setup["auth_col_a"],
            withdraw_authority_b=setup["auth_col_b"],
            lms_pubkey_a=lms_pub_a,
            lms_pubkey_b=lms_pub_b,
            tap_manifest_next_commitment=nxt5c["manifest_commitment"],
        )
        hd5c = compute_provisional_hook_digest(td5c, nxt5c["manifest_commitment"])
        tx5c = build_signed_rollover_tx(
            in_txid=txid4,
            in_vout=0,
            in_sats=c1_sats,
            prev_ch=nxt4,
            next_spk=nxt5c["script_pubkey"],
            next_sats=c1_sats - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS,
            op_return_payload=encode_rollover_op_return(2, PROPERTY_ID, -30_000, 29_000, 1_000, hook=format_qproof_hook(hd5c)),
            nonce_salt=b"w5_ots",
        )
        assert tl.call(
            {
                "cmd": "opt_submit_provisional",
                "block_height": h0,
                "block_hash": bh0,
                "raw_tx_hex": tx5c.serialize().hex(),
                "parent_satoshis": c1_sats,
                "parent_script_hex": nxt4["script_pubkey"].hex(),
                "program_id_hex": pid,
                "verifier_version": 1,
                "expiry_height": h0 + 20,
                "property_id": PROPERTY_ID,
                "tap_manifest_next_commitment_hex": nxt5c["manifest_commitment"].hex(),
            }
        )["ok"]
        sa_dup, sb_dup, _, _ = prove_lms_pair(worker, tree_a, tree_b, 2, td5c, "w5_ots", unsafe_reuse=True)
        shzw_dup, _, _ = whir_prover.prove(
            chain_genesis_hash=genesis_bytes,
            auth_policy_hash=auth_policy_hash,
            lms_pubkeys_hash=lms_pubkeys_hash,
            prev_spk=nxt4["script_pubkey"],
            next_spk=nxt5c["script_pubkey"],
            bal_a_before=INITIAL_BALANCE_ATOMS + 80_000,
            bal_b_before=INITIAL_BALANCE_ATOMS - 81_000,
            fee_sink_before=1_000,
            seq_before=1,
            bal_a_after=INITIAL_BALANCE_ATOMS + 50_000,
            bal_b_after=INITIAL_BALANCE_ATOMS - 52_000,
            fee_sink_after=2_000,
            seq_after=2,
            fee_atoms=1_000,
            qproof_transition_digest=td5c,
            lms_slot_a=2,
            lms_slot_b=2,
        )
        env5c = encode_whir_taproot_proof_envelope(sa_dup, sb_dup, nxt4, nxt5c, shzw_dup)
        rej_ots = tl.call(
            {
                "cmd": "opt_finalize_with_proof",
                "transition_txid": tx5c.txid(),
                "proof_txid": sha256(b"w5_ots").hex(),
                "actor": setup["auth_col_a"],
                "current_height": h0,
                "block_hash": bh0,
                "verifier_version": 1,
                "transition_digest_hex": td5c.hex(),
                "hook_digest_hex": hd5c.hex(),
                "proof_envelope_hex": env5c.hex(),
                "verifier_mode": "registry_dispatcher",
            }
        )
        root_final = tl.call({"cmd": "opt_snapshot", "block_height": h0, "block_hash": bh0})["finalizedStateRoot"]
        assert not rej_ots["ok"] and "OtsSlotAlreadyUsed" in rej_ots["error"] and root_final == fin4["stateRootAfter"], rej_ots
        gates["W5_version_mock_recorded_and_ots_reuse_rejected"] = {
            "passed": True,
            "wrong_version_error": bad_ver["error"],
            "mock_verifier_error": rej_mock["error"],
            "recorded_verifier_error": rej_rec["error"],
            "ots_reuse_error": rej_ots["error"],
            "state_root_preserved_after_all_rejections": True,
        }

        tl.close()
        worker.close()
        return gates
    finally:
        if worker.proc.poll() is None:
            worker.close()
        if tl.proc.poll() is None:
            tl.close()


# ------------------------------------------------------------------ Main


def main() -> None:
    if not TL_BIN.is_file():
        raise FileNotFoundError(f"TradeLayer binary not found: {TL_BIN}")
    whir_bin = resolve_whir_channel_bin()

    tmp_dir = Path(tempfile.mkdtemp(prefix="tl_whir_03_regtest_"))
    vk_path = tmp_dir / "tl_qproof_channel_v1.vk.bin"
    key_cache = Path(os.environ.get("TL_WHIR_KEY_CACHE", str(tmp_dir / "key_cache")))
    key_cache.mkdir(parents=True, exist_ok=True)

    whir_prover: Optional[WhirProverClient] = None
    node: Optional[RegtestBitcoind] = None
    try:
        whir_prover = WhirProverClient(
            binary=whir_bin,
            vk_out=vk_path,
            key_cache=key_cache,
            profile=WHIR_CHANNEL_PROFILE,
        )
        setup_meta_clean = {
            k: v for k, v in whir_prover.setup_meta.items() if k != "vk_path"
        }
        node = RegtestBitcoind()
        node.start(initial_blocks=110)
        if True:
            net_info = node.rpc.call("getnetworkinfo")
            chain_info = node.rpc.call("getblockchaininfo")

            # Fetch updated registry inventory (verifying ZkSystem::WhirChannel = 4!)
            inv_tl = JsonLineProcess([str(TL_BIN)])
            inventory = inv_tl.call({"cmd": "opt_inventory"})["inventory"]
            inv_tl.close()

            print("[1/5] Running Mode A (Native Qproof Optimistic comparator, ZkSystem=3)...", flush=True)
            mode_a = run_native_qproof_comparator(node, seed_prefix=11)

            print("[2/5] Running Mode B (WHIR Synchronous, ZkSystem=4)...", flush=True)
            mode_b, _ = run_whir_channel_mode(
                mode_id="mode_b_whir_sync",
                label="WHIR-Backed Synchronous (ZkSystem::WhirChannel = 4)",
                optimistic=False,
                seed_prefix=22,
                node=node,
                whir_bin=whir_bin,
                vk_path=vk_path,
                whir_prover=whir_prover,
            )

            print("[3/5] Running Mode C (WHIR Optimistic Provisional -> Async Finality, ZkSystem=4)...", flush=True)
            mode_c, replay_bundle_c = run_whir_channel_mode(
                mode_id="mode_c_whir_optimistic",
                label="WHIR-Backed Optimistic Provisional -> Async Verified Finality (ZkSystem::WhirChannel = 4)",
                optimistic=True,
                seed_prefix=33,
                node=node,
                whir_bin=whir_bin,
                vk_path=vk_path,
                whir_prover=whir_prover,
            )

            # Verify exact accounting equivalence across all 3 modes!
            for m in (mode_b, mode_c):
                assert m["final_accounting"]["col_a_atoms"] == mode_a["final_accounting"]["col_a_atoms"]
                assert m["final_accounting"]["col_b_atoms"] == mode_a["final_accounting"]["col_b_atoms"]
                assert m["final_accounting"]["fee_sink_atoms"] == mode_a["final_accounting"]["fee_sink_atoms"]

            print("[4/5] Running Independent Cold-Process WHIR Replay (W_REPLAY)...", flush=True)
            replay_gate = run_independent_whir_cold_replay(replay_bundle_c, whir_bin, vk_path)

            print("[5/5] Running Fail-Closed WHIR Acceptance Gates (W1..W6)...", flush=True)
            fc_gates = run_whir_fail_closed_gates(node, whir_bin, vk_path, whir_prover)
            vc_ok = bool(node.rpc.call("verifychain", 4, 0))
            assert vc_ok is True
            fc_gates["W6_bitcoin_core_verifychain"] = {
                "passed": True,
                "verifychain_4_0": vc_ok,
                "regtest_height": node.height(),
            }

            prover_metrics = whir_prover.close()
            whir_prover = None

            receipt = {
                "schema_version": "tl-qproof-whir-03-regtest-receipt/v1",
                "environment": {
                    "os": platform.system(),
                    "arch": platform.machine(),
                    "bitcoin_core_subversion": net_info["subversion"],
                    "bitcoin_core_version": net_info["version"],
                    "bitcoin_chain": chain_info["chain"],
                    "regtest_genesis_hash": node.genesis_hash,
                    "standard_policy_enforced": True,
                    "pure_cpu_zero_cuda": True,
                },
                "whir_setup": setup_meta_clean,
                "whir_prover_process_metrics": prover_metrics,
                "registry_inventory": inventory,
                "accounting_equivalence_across_modes": True,
                "modes": {
                    "mode_a_native_qproof_optimistic": mode_a,
                    "mode_b_whir_sync": mode_b,
                    "mode_c_whir_optimistic": mode_c,
                },
                "gates": {
                    "W_REPLAY_independent_cold_replay": replay_gate,
                    **fc_gates,
                },
                "qualification": {
                    "productionQualified": False,
                    "mainnetQualified": False,
                    "l1ScriptPqVerified": False,
                    "regtestQualified": True,
                    "publicTestnet4Qualified": False,
                },
            }
            RECEIPT_PATH.parent.mkdir(parents=True, exist_ok=True)
            RECEIPT_PATH.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
            print(f"Wrote scrubbed regtest receipt: {RECEIPT_PATH.name}", flush=True)
            print(
                json.dumps(
                    {
                        "ok": True,
                        "n_rollovers": N_WHIR_ROLLOVERS,
                        "vk_sha256": mode_c["whir_vk_sha256"],
                        "mode_a_ack_p50_ms": mode_a["tradelayer_compute_latency_ms"]["perceived_initial_ack"]["p50"],
                        "mode_a_fin_p50_ms": mode_a["tradelayer_compute_latency_ms"]["total_time_to_finality"]["p50"],
                        "mode_b_ack_p50_ms": mode_b["tradelayer_compute_latency_ms"]["perceived_initial_ack"]["p50"],
                        "mode_b_fin_p50_ms": mode_b["tradelayer_compute_latency_ms"]["total_time_to_finality"]["p50"],
                        "mode_c_ack_p50_ms": mode_c["tradelayer_compute_latency_ms"]["perceived_initial_ack"]["p50"],
                        "mode_c_fin_p50_ms": mode_c["tradelayer_compute_latency_ms"]["total_time_to_finality"]["p50"],
                        "whir_prove_p50_ms": mode_c["tradelayer_compute_latency_ms"]["components"]["whir_prove"]["p50"],
                        "whir_verify_p50_ms": mode_c["tradelayer_compute_latency_ms"]["components"]["whir_verify"]["p50"],
                        "all_gates_passed": True,
                    },
                    indent=2,
                ),
                flush=True,
            )
    finally:
        if node is not None:
            try:
                node.stop()
            except Exception:
                pass
        if whir_prover is not None and whir_prover.proc.poll() is None:
            whir_prover.close()
        shutil.rmtree(tmp_dir, ignore_errors=True)


if __name__ == "__main__":
    main()
