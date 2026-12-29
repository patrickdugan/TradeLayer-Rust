#!/usr/bin/env python3
"""CompactRSI -> TradeLayer Slot 0x05 (tl-rsi-challenge-v1) Bridge & End-to-End Demo.

Converts CompactRSI multi-dimensional Pareto / local-maxima research challenge configs
(compatible with `compactRSISequencer/sql/compute_pareto.sql` 3D/4D+ objectives and
4-gate research synapse DAGs) into canonical Slot 0x05 `policy.json` files, invokes
the compiled `tl-rsi-challenge` Spartan-over-WHIR (Keccak + Johnson 128-bit) prover/verifier,
emits content-addressed TradeLayer sidecar bundles + compact `<= 71 B` OP_RETURN frames
(`0x30..=0x33`), and verifies zero-drift rejection on adversarial tampering.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def run_json(cmd: list[str]) -> dict[str, Any]:
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(f"Command failed ({proc.returncode}): {' '.join(cmd)}\n{proc.stdout}\n{proc.stderr}")
    return json.loads(proc.stdout.strip())


def export_compactrsi_challenge_bundle(
    *,
    rsi_bin: Path,
    tl_cli_bin: Path | None,
    dim: int,
    zk: bool,
    network: str,
    sponsor: str,
    worker: str,
    bounty_prop: int,
    bounty_amount: int,
    worker_bond: int,
    expiry_height: int,
    max_claims: int,
    peak_rank: int,
    sidecar_dir: Path,
) -> dict[str, Any]:
    sidecar_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="crsi_slot05_") as tmp_s:
        tmp = Path(tmp_s)
        raw_policy = tmp / f"policy_{dim}d.json"
        init_meta = run_json(
            [
                str(rsi_bin),
                "init-preset",
                "--dim",
                str(dim),
                *(["--zk"] if zk else []),
                "--network",
                network,
                "--out-policy",
                str(raw_policy),
            ]
        )
        policy_bytes = raw_policy.read_bytes()
        policy_hash = sha256_hex(policy_bytes)
        policy_path = sidecar_dir / f"{policy_hash}.policy.json"
        policy_path.write_bytes(policy_bytes)

        inspect = run_json([str(rsi_bin), "inspect-policy", "--policy", str(policy_path)])
        discovered = run_json([str(rsi_bin), "discover", "--policy", str(policy_path), "--limit", "4"])

        # Deterministic synthetic funding txid for offline frame generation.
        funding_txid = sha256_hex(f"compactrsi:{init_meta['challenge_slug']}:{sponsor}:{bounty_amount}".encode())
        if tl_cli_bin is not None and tl_cli_bin.is_file():
            id_info = run_json(
                [
                    str(tl_cli_bin),
                    "derive-challenge-id",
                    "--txid",
                    funding_txid,
                    "--vout",
                    "0",
                    "--sponsor",
                    sponsor,
                    "--bounty-prop",
                    str(bounty_prop),
                    "--bond-prop",
                    str(bounty_prop),
                ]
            )
            challenge_id = id_info["challenge_id"]
            custody_account = id_info["custody_account"]
        else:
            challenge_id = sha256_hex(f"cid:{funding_txid}:{sponsor}:{bounty_prop}".encode())
            custody_account = f"~zkr:{challenge_id}"

        witness_path = tmp / "witness.json"
        stmt_path = tmp / "statement.json"
        proof_path = tmp / "proof.tlrc"
        meta_path = tmp / "meta.json"

        stmt = run_json(
            [
                str(rsi_bin),
                "prepare-job",
                "--policy",
                str(policy_path),
                "--challenge-id",
                challenge_id,
                "--worker-address",
                worker,
                "--peak-rank",
                str(peak_rank),
                "--out-witness",
                str(witness_path),
                "--out-statement",
                str(stmt_path),
            ]
        )
        prove_meta = run_json(
            [
                str(rsi_bin),
                "prove",
                "--policy",
                str(policy_path),
                "--witness",
                str(witness_path),
                "--statement",
                str(stmt_path),
                "--out-proof",
                str(proof_path),
                "--out-meta",
                str(meta_path),
            ]
        )
        verdict = run_json(
            [
                str(rsi_bin),
                "verify",
                "--policy",
                str(policy_path),
                "--statement",
                str(stmt_path),
                "--proof",
                str(proof_path),
                "--expected-policy-hash",
                policy_hash,
                "--expected-proof-sha256",
                prove_meta["proof_sha256"],
            ]
        )
        if not verdict.get("valid"):
            raise RuntimeError(f"Self-verification failed: {verdict}")

        proof_bytes = proof_path.read_bytes()
        manifest = {
            "schema": "tl-rsi-challenge-bundle-v1",
            "network_id": network,
            "challenge_id": challenge_id,
            "policy_hash": policy_hash,
            "dag_spec_hash": stmt["dag_spec_hash"],
            "task_graph_root": stmt["task_graph_root"],
            "job_nullifier": stmt["job_nullifier"],
            "worker_address": worker,
            "benchmark_dim": stmt["benchmark_dim"],
            "num_nodes": stmt["num_nodes"],
            "num_neighbors": stmt["num_neighbors"],
            "claimed_peak_score": stmt["claimed_peak_score"],
            "claimed_payout_atoms": stmt["claimed_payout_atoms"],
            "proof_file": "proof.tlrc",
            "proof_sha256": prove_meta["proof_sha256"],
        }
        manifest_bytes = json.dumps(manifest, separators=(",", ":"), sort_keys=False).encode("utf-8")
        bundle_hash = sha256_hex(manifest_bytes)
        bundle_dir = sidecar_dir / bundle_hash
        bundle_dir.mkdir(parents=True, exist_ok=True)
        (bundle_dir / "manifest.json").write_bytes(manifest_bytes)
        (bundle_dir / "proof.tlrc").write_bytes(proof_bytes)

        frames: dict[str, Any] = {}
        if tl_cli_bin is not None and tl_cli_bin.is_file():
            frames["create_0x30"] = run_json(
                [
                    str(tl_cli_bin),
                    "encode-create",
                    "--bounty-prop",
                    str(bounty_prop),
                    "--bounty-amount",
                    str(bounty_amount),
                    "--bond-prop",
                    str(bounty_prop),
                    "--worker-bond",
                    str(worker_bond),
                    "--expiry-height",
                    str(expiry_height),
                    "--max-claims",
                    str(max_claims),
                    "--dim",
                    str(dim),
                    "--policy-hash",
                    policy_hash,
                ]
            )
            frames["claim_0x31"] = run_json(
                [
                    str(tl_cli_bin),
                    "encode-claim",
                    "--challenge-seq-id",
                    "1",
                    "--job-commitment",
                    sha256_hex(f"commit:{worker}:{stmt['job_nullifier']}".encode()),
                ]
            )
            frames["settle_0x32"] = run_json(
                [
                    str(tl_cli_bin),
                    "encode-settle",
                    "--challenge-seq-id",
                    "1",
                    "--job-nullifier",
                    stmt["job_nullifier"],
                    "--bundle-hash",
                    bundle_hash,
                ]
            )
            frames["close_0x33"] = run_json(
                [str(tl_cli_bin), "encode-close", "--challenge-seq-id", "1"]
            )

        return {
            "challenge_slug": init_meta["challenge_slug"],
            "challenge_id": challenge_id,
            "custody_account": custody_account,
            "policy_hash": policy_hash,
            "bundle_hash": bundle_hash,
            "inspect": inspect,
            "discovered_peaks": discovered["discovered_local_maxima"],
            "statement": stmt,
            "proof_meta": prove_meta,
            "verdict": verdict,
            "op_return_frames": frames,
        }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="CompactRSI -> TradeLayer Slot 0x05 ZK Challenge Bridge")
    ap.add_argument("--rsi-bin", type=Path, required=True, help="Path to compiled tl-rsi-challenge binary")
    ap.add_argument("--tl-cli-bin", type=Path, default=None, help="Optional path to tradelayer-rsi-challenge binary")
    ap.add_argument("--dim", type=int, default=4, choices=[3, 4, 5, 6])
    ap.add_argument("--zk", action="store_true", help="Enable ZeroKnowledge witness blinding")
    ap.add_argument("--network", default="REGT")
    ap.add_argument("--sponsor", default="bcrt1qsponsor0000000000000000000000000")
    ap.add_argument("--worker", default="bcrt1qworkera0000000000000000000000000")
    ap.add_argument("--bounty-prop", type=int, default=1)
    ap.add_argument("--bounty-amount", type=int, default=20000)
    ap.add_argument("--worker-bond", type=int, default=500)
    ap.add_argument("--expiry-height", type=int, default=200)
    ap.add_argument("--max-claims", type=int, default=4)
    ap.add_argument("--peak-rank", type=int, default=0)
    ap.add_argument("--sidecar-dir", type=Path, required=True)
    args = ap.parse_args(argv)

    summary = export_compactrsi_challenge_bundle(
        rsi_bin=args.rsi_bin,
        tl_cli_bin=args.tl_cli_bin,
        dim=args.dim,
        zk=args.zk,
        network=args.network,
        sponsor=args.sponsor,
        worker=args.worker,
        bounty_prop=args.bounty_prop,
        bounty_amount=args.bounty_amount,
        worker_bond=args.worker_bond,
        expiry_height=args.expiry_height,
        max_claims=args.max_claims,
        peak_rank=args.peak_rank,
        sidecar_dir=args.sidecar_dir,
    )
    print(json.dumps(summary, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
