"""Canonical wire codecs, SHA-256 state commitments, and warm-VK Spartan-WHIR
prover client for `ZkSystem::WhirChannel` (`TL-QPROOF-WHIR-03`).

Matches:
- `TradeLayer-Rust/src/zk_whir_channel.rs`
- `SatsHedgeZero/crates/shz-whir/src/tl_qproof_channel.rs`
- `SatsHedgeZero/crates/shz-whir/src/bin/tl_whir_channel.rs`
"""

from __future__ import annotations

import hashlib
import json
import os
import struct
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Dict, Optional, Tuple

WHIR_BENCH_DIR = Path(__file__).resolve().parent
ROOT = WHIR_BENCH_DIR.parents[1]
CHANNEL_BENCH_DIR = ROOT / "adapters" / "qproof-channel-bench"
VERIFIER_BENCH_DIR = ROOT / "adapters" / "qproof-verifier-bench"
for _p in (str(CHANNEL_BENCH_DIR), str(VERIFIER_BENCH_DIR), str(WHIR_BENCH_DIR)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

from run_qproof_channel_benchmark import get_process_metrics  # noqa: E402

BITCOIN_TESTNET4_GENESIS_HEX = "00000000da84f2bafbbc53dee25a72ae507ff4914b867c565be350b0da8bf043"
WHIR_CHANNEL_RELATION_ID = "tl/qproof-channel-transition-whir/v1"
WHIR_CHANNEL_PROFILE = "r1_f6_4_p16"
WHIR_CHANNEL_VERIFIER_VERSION = 1


def sha256(data: bytes) -> bytes:
    return hashlib.sha256(data).digest()


def compute_whir_auth_policy_hash(
    withdraw_authority_a: str,
    withdraw_authority_b: str,
    policy_id: bytes,
) -> bytes:
    assert len(policy_id) == 32
    return sha256(
        b"TLQPW3AP|"
        + withdraw_authority_a.encode("ascii")
        + b"|"
        + withdraw_authority_b.encode("ascii")
        + b"|"
        + policy_id
    )


def compute_whir_lms_pubkeys_hash(lms_pubkey_a: bytes, lms_pubkey_b: bytes) -> bytes:
    assert len(lms_pubkey_a) == 56 and len(lms_pubkey_b) == 56
    return sha256(lms_pubkey_a + lms_pubkey_b)


def compute_whir_domain_root(
    chain_genesis_hash: bytes,
    auth_policy_hash: bytes,
    lms_pubkeys_hash: bytes,
) -> bytes:
    assert len(chain_genesis_hash) == 32
    assert len(auth_policy_hash) == 32
    assert len(lms_pubkeys_hash) == 32
    return sha256(b"TLQPW3DM" + chain_genesis_hash + auth_policy_hash + lms_pubkeys_hash)


def compute_whir_state_commitment(
    domain_root: bytes,
    spk_hash: bytes,
    bal_a: int,
    bal_b: int,
    fee_sink: int,
    rollover_seq: int,
) -> bytes:
    assert len(domain_root) == 32 and len(spk_hash) == 32
    return sha256(
        b"TLQPW3ST"
        + domain_root
        + spk_hash
        + struct.pack("<QQQQ", bal_a, bal_b, fee_sink, rollover_seq)
    )


def compute_whir_auth_transition_commitment(
    prior_state_commitment: bytes,
    resulting_state_commitment: bytes,
    qproof_transition_digest: bytes,
    lms_slot_a: int,
    lms_slot_b: int,
) -> bytes:
    assert len(prior_state_commitment) == 32
    assert len(resulting_state_commitment) == 32
    assert len(qproof_transition_digest) == 32
    return sha256(
        b"TLQPW3AT"
        + prior_state_commitment
        + resulting_state_commitment
        + qproof_transition_digest
        + struct.pack("<II", lms_slot_a, lms_slot_b)
    )


def encode_whir_taproot_proof_envelope(
    sig_a: bytes,
    sig_b: bytes,
    prev_ch: Dict[str, Any],
    next_ch: Dict[str, Any],
    whir_shzw01: bytes,
) -> bytes:
    """Encodes `4B num_steps=1 (BE) || 4B qproof_len (BE) || QproofChannelProofBlobV1 || 4B whir_len (BE) || SHZW01`.

    Matches `WhirChannelProofBlobV1::encode_zk_envelope` in `src/zk_whir_channel.rs`.
    """
    assert len(sig_a) == 1292 and len(sig_b) == 1292
    assert len(prev_ch["manifest"]) == 194 and len(prev_ch["adjunct_control_block"]) == 65
    assert len(prev_ch["script_pubkey"]) == 34
    assert len(next_ch["manifest"]) == 194 and len(next_ch["adjunct_control_block"]) == 65
    assert len(next_ch["script_pubkey"]) == 34
    qproof_body = (
        sig_a
        + sig_b
        + prev_ch["manifest"]
        + prev_ch["adjunct_control_block"]
        + prev_ch["script_pubkey"]
        + next_ch["manifest"]
        + next_ch["adjunct_control_block"]
        + next_ch["script_pubkey"]
    )
    assert len(qproof_body) == 3170
    assert len(whir_shzw01) > 0
    return (
        struct.pack(">I", 1)
        + struct.pack(">I", len(qproof_body))
        + qproof_body
        + struct.pack(">I", len(whir_shzw01))
        + whir_shzw01
    )


def resolve_whir_channel_bin() -> Path:
    env_bin = os.environ.get("TL_WHIR_CHANNEL_BIN")
    if env_bin:
        p = Path(env_bin)
        if p.is_file():
            return p
        raise FileNotFoundError(f"TL_WHIR_CHANNEL_BIN not found: {p}")
    ext = ".exe" if os.name == "nt" else ""
    candidates = [
        ROOT.parent / "SatsHedgeZero" / "target" / "release" / f"tl-whir-channel{ext}",
        ROOT / "target" / "release" / f"tl-whir-channel{ext}",
    ]
    for c in candidates:
        if c.is_file():
            return c
    raise FileNotFoundError(
        "tl-whir-channel binary not found; set TL_WHIR_CHANNEL_BIN or build shz-whir --no-default-features --bin tl-whir-channel"
    )


class WhirProverClient:
    """Persistent warm-VK pure-CPU Spartan-WHIR prover (`tl-whir-channel serve-prover`)."""

    def __init__(
        self,
        binary: Path,
        vk_out: Path,
        key_cache: Optional[Path] = None,
        profile: str = WHIR_CHANNEL_PROFILE,
    ) -> None:
        cmd = [str(binary), "serve-prover", "--profile", profile, "--vk-out", str(vk_out)]
        if key_cache is not None:
            cmd.extend(["--key-cache", str(key_cache)])
        self.binary = binary
        self.vk_path = vk_out
        self.profile = profile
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
        banner_line = self.proc.stdout.readline()
        if not banner_line:
            err = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"tl-whir-channel serve-prover failed to start: {err}")
        self.setup_meta: Dict[str, Any] = json.loads(banner_line)
        if not self.setup_meta.get("ok") or not self.setup_meta.get("soundness_gate_passed"):
            raise RuntimeError(f"WHIR prover setup failed soundness gate: {self.setup_meta}")
        self.vk_sha256: str = self.setup_meta["vk_sha256"]

    def prove(
        self,
        *,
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
        qproof_transition_digest: bytes,
        lms_slot_a: int,
        lms_slot_b: int,
    ) -> Tuple[bytes, Dict[str, Any], float]:
        """Generates a real Spartan-WHIR SPARK proof (`SHZW01` envelope) and returns `(shzw01_bytes, reply_json, wall_ipc_ms)`."""
        req = {
            "op": "prove",
            "chain_genesis_hash_hex": chain_genesis_hash.hex(),
            "auth_policy_hash_hex": auth_policy_hash.hex(),
            "lms_pubkeys_hash_hex": lms_pubkeys_hash.hex(),
            "prev_spk_hash_hex": sha256(prev_spk).hex(),
            "next_spk_hash_hex": sha256(next_spk).hex(),
            "bal_a_before": bal_a_before,
            "bal_b_before": bal_b_before,
            "fee_sink_before": fee_sink_before,
            "seq_before": seq_before,
            "bal_a_after": bal_a_after,
            "bal_b_after": bal_b_after,
            "fee_sink_after": fee_sink_after,
            "seq_after": seq_after,
            "fee_atoms": fee_atoms,
            "qproof_transition_digest_hex": qproof_transition_digest.hex(),
            "lms_slot_a": lms_slot_a,
            "lms_slot_b": lms_slot_b,
        }
        assert self.proc.stdin is not None and self.proc.stdout is not None
        t0 = time.perf_counter_ns()
        self.proc.stdin.write(json.dumps(req, separators=(",", ":")) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        wall_ms = (time.perf_counter_ns() - t0) / 1e6
        if not line:
            err = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"tl-whir-channel serve-prover EOF: {err}")
        resp = json.loads(line)
        if not resp.get("ok"):
            raise RuntimeError(f"WHIR prove failed: {resp}")
        shzw01 = bytes.fromhex(resp["envelope_hex"])
        return shzw01, resp, wall_ms

    def metrics(self) -> Dict[str, float]:
        return get_process_metrics(self.proc.pid)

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
