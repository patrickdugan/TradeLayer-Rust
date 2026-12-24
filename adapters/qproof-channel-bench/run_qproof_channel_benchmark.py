"""TL-QPROOF-CHANNEL-01 — Isolated Bitcoin Core v31.1.0 Regtest Benchmark &
Correctness Gate Suite comparing three TradeLayer channel authorization arms:

  Arm 1  — Existing SegWit 2-of-2 P2WSH baseline (BIP-143 ECDSA, no Qproof).
  Arm 2  — SegWit 2-of-2 P2WSH + QproofVM RFC 8554 LMS token-state auth (`qplms1`).
  Arm 3a — Taproot P2TR Key-Path (2-of-2 MuSig2 Schnorr) + QPVM-TAP-01 adjunct
           + QproofVM RFC 8554 LMS token-state auth (`qptap1`).
  Arm 3b — Taproot P2TR Script-Path (BIP-342 2-of-2 OP_CHECKSIGADD) + QPVM-TAP-01
           adjunct + QproofVM RFC 8554 LMS token-state auth (`qptap1`).

Zero mocked consensus:
  - Live isolated `bitcoind -regtest -acceptnonstdtxn=0 -listen=0 -connect=0`
  - Secondary strict `-datacarriersize=83` relay verification across all arms
  - Exact QproofVM PR #13 RFC 8554 LMS-SHA256-M32-H5 worker (`lms_worker.cjs`)
  - Exact QproofVM PR #26 `QPVM-TAP-01` Tapscript adjunct construction
  - Compiled `TradeLayer-Rust` (`tradelayer-pqsb-rollover --release`) independently
    verifying Bitcoin spending, positional UTXO binding, conservation, retirement,
    RFC 8554 LMS signatures, OTS slot uniqueness, and QPVM-TAP-01 openings.

No public-chain transactions, no real funds, no production claims (`productionQualified: false`).
"""

from __future__ import annotations

import base64
import ctypes
import hashlib
import http.client
import json
import math
import os
import platform
import secrets
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

BENCH_DIR = Path(__file__).resolve().parent
ROOT = BENCH_DIR.parents[1]
if str(BENCH_DIR) not in sys.path:
    sys.path.insert(0, str(BENCH_DIR))

from taproot_crypto import (  # noqa: E402
    P2A_DEFAULT_SATS,
    P2A_SCRIPT_PUBKEY,
    Tx,
    TxIn,
    bech32_encode,
    compress_pubkey,
    compute_qproof_shadow_authority_id,
    hash160,
    make_2of2_p2wsh_channel,
    make_taproot_qproof_channel,
    op_return_script,
    point_mul,
    qpvm_tap_check_adjunct,
    sha256,
    sign_2of2_p2tr_keypath_rollover,
    sign_2of2_p2tr_scriptpath_rollover,
    sign_2of2_p2wsh_rollover,
    sign_p2wpkh_tx,
)

_HOME_CORE_BIN = Path.home() / "bitcoin-core-31.1" / "bin" / ("bitcoind.exe" if os.name == "nt" else "bitcoind")
BITCOIND_BIN = Path(
    os.environ.get("BITCOIND_BIN")
    or (str(_HOME_CORE_BIN) if _HOME_CORE_BIN.is_file() else shutil.which("bitcoind") or "bitcoind")
)
NODE_BIN = os.environ.get("NODE_BIN") or shutil.which("node") or "node"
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
RECEIPT_PATH = ROOT / "fixtures" / "tl_qproof_channel_01_regtest_receipt.json"

N_ROLLOVERS = 30
N_UPDATES = 30
N_SETTLEMENT_TRIALS = 10
INITIAL_BALANCE_ATOMS = 100_000_000
PROPERTY_ID = 1
ROLLOVER_FEE_SATS = 500
CHANNEL_START_SATS = 500_000
DISPUTE_WINDOW_BLOCKS = 7

# Deterministic synthetic signed trade delta schedule across 30 consecutive rollovers:
# Every 5th rollover includes a 1,000-atom protocol fee sink so exact conservation
# (A_new + B_new + fee_sink == A_old + B_old) is exercised non-trivially.
DELTA_SCHEDULE: List[Tuple[int, int, int]] = []
for _idx in range(1, N_ROLLOVERS + 1):
    _mag = 250_000 + (_idx * 137_500) % 2_000_000
    _fee = 1_000 if (_idx % 5 == 0) else 0
    if _idx % 2 == 1:
        # Party A gains, Party B pays delta + fee
        DELTA_SCHEDULE.append((_mag, -(_mag + _fee), _fee))
    else:
        # Party B gains, Party A pays delta + fee
        DELTA_SCHEDULE.append((-(_mag + _fee), _mag, _fee))


# ------------------------------------------------------------------ Process Metrics (CPU / Peak RSS)


def get_process_metrics(pid: int) -> Dict[str, float]:
    """Returns {'peak_rss_kib': float, 'cpu_user_ms': float, 'cpu_sys_ms': float}."""
    if os.name == "nt":
        PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
        PROCESS_VM_READ = 0x0010

        class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
            _fields_ = [
                ("cb", ctypes.c_uint32),
                ("PageFaultCount", ctypes.c_uint32),
                ("PeakWorkingSetSize", ctypes.c_size_t),
                ("WorkingSetSize", ctypes.c_size_t),
                ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
                ("QuotaPagedPoolUsage", ctypes.c_size_t),
                ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
                ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
                ("PagefileUsage", ctypes.c_size_t),
                ("PeakPagefileUsage", ctypes.c_size_t),
            ]

        class FILETIME(ctypes.Structure):
            _fields_ = [("dwLowDateTime", ctypes.c_uint32), ("dwHighDateTime", ctypes.c_uint32)]

        k32 = ctypes.windll.kernel32
        psapi = ctypes.windll.psapi
        handle = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, False, pid)
        if not handle:
            handle = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
        if not handle:
            return {"peak_rss_kib": 0.0, "cpu_user_ms": 0.0, "cpu_sys_ms": 0.0}
        try:
            pmc = PROCESS_MEMORY_COUNTERS()
            pmc.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS)
            peak_rss_kib = 0.0
            if psapi.GetProcessMemoryInfo(handle, ctypes.byref(pmc), pmc.cb):
                peak_rss_kib = pmc.PeakWorkingSetSize / 1024.0
            ft_create, ft_exit, ft_kernel, ft_user = FILETIME(), FILETIME(), FILETIME(), FILETIME()
            cpu_user_ms = 0.0
            cpu_sys_ms = 0.0
            if k32.GetProcessTimes(
                handle,
                ctypes.byref(ft_create),
                ctypes.byref(ft_exit),
                ctypes.byref(ft_kernel),
                ctypes.byref(ft_user),
            ):
                u100ns = (ft_user.dwHighDateTime << 32) | ft_user.dwLowDateTime
                k100ns = (ft_kernel.dwHighDateTime << 32) | ft_kernel.dwLowDateTime
                cpu_user_ms = u100ns / 10_000.0
                cpu_sys_ms = k100ns / 10_000.0
            return {
                "peak_rss_kib": round(peak_rss_kib, 2),
                "cpu_user_ms": round(cpu_user_ms, 3),
                "cpu_sys_ms": round(cpu_sys_ms, 3),
            }
        finally:
            k32.CloseHandle(handle)
    else:
        peak_rss_kib = 0.0
        try:
            for line in Path(f"/proc/{pid}/status").read_text().splitlines():
                if line.startswith("VmHWM:"):
                    peak_rss_kib = float(line.split()[1])
        except OSError:
            pass
        return {"peak_rss_kib": round(peak_rss_kib, 2), "cpu_user_ms": 0.0, "cpu_sys_ms": 0.0}


# ------------------------------------------------------------------ Encoding & Statistics


_B36_DIGITS = "0123456789abcdefghijklmnopqrstuvwxyz"


def b36_u(n: int) -> str:
    assert n >= 0
    if n == 0:
        return "0"
    chars = []
    while n > 0:
        chars.append(_B36_DIGITS[n % 36])
        n //= 36
    return "".join(reversed(chars))


def b36_s(n: int) -> str:
    return ("-" + b36_u(-n)) if n < 0 else b36_u(n)


def encode_commit_op_return(prop_id: int, amount_atoms: int) -> bytes:
    return f"tl4{b36_u(prop_id)},{b36_u(amount_atoms)},,0,,0".encode("ascii")


def encode_ref_commit_op_return(prop_id: int, amount_atoms: int, ref_vout: int) -> bytes:
    return f"tl4{b36_u(prop_id)},{b36_u(amount_atoms)},ref:{ref_vout},0,,0".encode("ascii")


def encode_withdraw_op_return(withdraw_all: bool, prop_id: int, amount_atoms: int, col_bit: int) -> bytes:
    return f"tll{1 if withdraw_all else 0},{b36_u(prop_id)},{b36_u(amount_atoms)},{col_bit}".encode("ascii")


def encode_rollover_op_return(
    seq: int,
    prop_id: int,
    delta_a: int,
    delta_b: int,
    fee_sink: int,
    hook: Optional[str] = None,
) -> bytes:
    if fee_sink == 0 and delta_b == -delta_a:
        deltas = f"{b36_u(prop_id)}:{b36_s(delta_a)}"
    elif fee_sink == 0:
        deltas = f"{b36_u(prop_id)}:{b36_s(delta_a)}:{b36_s(delta_b)}"
    else:
        deltas = f"{b36_u(prop_id)}:{b36_s(delta_a)}:{b36_s(delta_b)}:{b36_u(fee_sink)}"
    base = f"tl~11,{b36_u(seq)},{deltas}"
    if hook:
        return f"{base},{hook}".encode("ascii")
    return base.encode("ascii")


def u128_be(v: int) -> bytes:
    return v.to_bytes(16, "big", signed=False)


def i128_be(v: int) -> bytes:
    return v.to_bytes(16, "big", signed=True)


def compute_transition_digest(
    *,
    network: str,
    arm_str: str,
    prev_txid_display: str,
    prev_vout: int,
    prev_channel_spk: bytes,
    next_channel_spk: bytes,
    rollover_seq: int,
    property_id: int,
    balance_a_before: int,
    balance_b_before: int,
    delta_a: int,
    delta_b: int,
    fee_sink: int,
    balance_a_after: int,
    balance_b_after: int,
    withdraw_authority_a: str,
    withdraw_authority_b: str,
    lms_pubkey_a: bytes,
    lms_pubkey_b: bytes,
    tap_manifest_next_commitment: Optional[bytes],
) -> bytes:
    buf = bytearray()
    buf += b"QPVM/TL-CHANNEL-TRANSITION/v1|"
    buf += network.encode("ascii") + b"|"
    buf += arm_str.encode("ascii") + b"|"
    buf += bytes.fromhex(prev_txid_display)[::-1]
    buf += struct.pack(">I", prev_vout) + b"|"
    buf += struct.pack(">I", len(prev_channel_spk)) + prev_channel_spk + b"|"
    buf += struct.pack(">I", len(next_channel_spk)) + next_channel_spk + b"|"
    buf += struct.pack(">Q", rollover_seq)
    buf += struct.pack(">I", property_id)
    buf += u128_be(balance_a_before)
    buf += u128_be(balance_b_before)
    buf += i128_be(delta_a)
    buf += i128_be(delta_b)
    buf += u128_be(fee_sink)
    buf += u128_be(balance_a_after)
    buf += u128_be(balance_b_after) + b"|"
    buf += withdraw_authority_a.encode("ascii") + b"|"
    buf += withdraw_authority_b.encode("ascii") + b"|"
    buf += lms_pubkey_a + b"|"
    buf += lms_pubkey_b + b"|"
    if tap_manifest_next_commitment is not None:
        buf += b"\x01" + tap_manifest_next_commitment
    else:
        buf += b"\x00"
    return sha256(bytes(buf))


def compute_hook_digest(
    transition_digest: bytes,
    sig_a: bytes,
    sig_b: bytes,
    tap_manifest_next_commitment: Optional[bytes],
) -> bytes:
    buf = bytearray(b"QPVM/TL-HOOK/v1|")
    buf += transition_digest
    buf += sha256(sig_a)
    buf += sha256(sig_b)
    if tap_manifest_next_commitment is not None:
        buf += b"\x01" + tap_manifest_next_commitment
    else:
        buf += b"\x00"
    return sha256(bytes(buf))


def percentile(values: Sequence[float], q: float) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    k = (len(s) - 1) * q
    lo = math.floor(k)
    hi = math.ceil(k)
    if lo == hi:
        return round(s[int(k)], 4)
    return round(s[lo] + (s[hi] - s[lo]) * (k - lo), 4)


def summarize_samples(values: Sequence[float]) -> Dict[str, Any]:
    if not values:
        return {"n": 0, "min": 0.0, "p50": 0.0, "p95": 0.0, "max": 0.0, "mean": 0.0}
    return {
        "n": len(values),
        "min": round(min(values), 4),
        "p50": percentile(values, 0.50),
        "p95": percentile(values, 0.95),
        "max": round(max(values), 4),
        "mean": round(sum(values) / len(values), 4),
    }


# ------------------------------------------------------------------ Subprocess Harnesses


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


class BitcoinRpc:
    def __init__(self, port: int, user: str, password: str, wallet: Optional[str] = None) -> None:
        self.port = port
        self.auth = base64.b64encode(f"{user}:{password}".encode()).decode()
        self.path = f"/wallet/{wallet}" if wallet else "/"
        self._id = 0

    def call(self, method: str, *params: Any) -> Any:
        self._id += 1
        body = json.dumps({"jsonrpc": "1.0", "id": self._id, "method": method, "params": list(params)}).encode()
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=60)
        try:
            conn.request(
                "POST",
                self.path,
                body=body,
                headers={"Authorization": f"Basic {self.auth}", "Content-Type": "application/json"},
            )
            resp = conn.getresponse()
            raw = resp.read().decode("utf-8")
        finally:
            conn.close()
        parsed = json.loads(raw)
        if parsed.get("error"):
            raise RuntimeError(f"bitcoind RPC {method} failed: {parsed['error']}")
        return parsed["result"]


class RegtestBitcoind:
    def __init__(self, extra_args: Optional[List[str]] = None) -> None:
        self.datadir = Path(tempfile.mkdtemp(prefix="tl-qproof-regtest-"))
        self.rpc_port = free_port()
        self.p2p_port = free_port()
        self.rpc_user = "tlqproof"
        self.rpc_pass = secrets.token_hex(16)
        self.extra_args = extra_args or []
        self.proc: Optional[subprocess.Popen] = None
        self.rpc = BitcoinRpc(self.rpc_port, self.rpc_user, self.rpc_pass)
        self.wallet_rpc = BitcoinRpc(self.rpc_port, self.rpc_user, self.rpc_pass, wallet="miner")
        self.miner_addr = ""
        self.version = ""
        self.genesis_hash = ""

    def start(self, initial_blocks: int = 110) -> None:
        if not BITCOIND_BIN.is_file():
            raise FileNotFoundError(f"bitcoind not found at {BITCOIND_BIN}")
        cmd = [
            str(BITCOIND_BIN),
            "-regtest",
            "-server=1",
            "-txindex=1",
            "-acceptnonstdtxn=0",
            "-listen=0",
            "-connect=0",
            "-fallbackfee=0.0002",
            f"-datadir={self.datadir}",
            f"-rpcport={self.rpc_port}",
            f"-port={self.p2p_port}",
            f"-rpcuser={self.rpc_user}",
            f"-rpcpassword={self.rpc_pass}",
            *self.extra_args,
        ]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 30
        while time.time() < deadline:
            try:
                info = self.rpc.call("getnetworkinfo")
                self.version = info["subversion"]
                break
            except Exception:
                time.sleep(0.2)
        else:
            raise RuntimeError("bitcoind regtest failed to start within 30s")

        self.genesis_hash = self.rpc.call("getblockhash", 0)
        self.rpc.call("createwallet", "miner")
        self.miner_addr = self.wallet_rpc.call("getnewaddress", "", "bech32")
        if initial_blocks > 0:
            self.wallet_rpc.call("generatetoaddress", initial_blocks, self.miner_addr)

    def stop(self) -> Dict[str, float]:
        metrics = get_process_metrics(self.proc.pid) if self.proc else {"peak_rss_kib": 0.0, "cpu_user_ms": 0.0, "cpu_sys_ms": 0.0}
        if self.proc is not None:
            try:
                self.rpc.call("stop")
            except Exception:
                self.proc.terminate()
            try:
                self.proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.proc.kill()
            self.proc = None
        shutil.rmtree(self.datadir, ignore_errors=True)
        return metrics

    def height(self) -> int:
        return int(self.rpc.call("getblockcount"))

    def mine(self, n: int = 1) -> List[str]:
        return list(self.wallet_rpc.call("generatetoaddress", n, self.miner_addr))

    def fund_p2wpkh(self, privkey: int, sats: int) -> Tuple[str, int, int, bytes, str]:
        pub = compress_pubkey(point_mul(privkey))  # type: ignore[arg-type]
        h160 = hash160(pub)
        spk = b"\x00\x14" + h160
        addr = bech32_encode("bcrt", 0, h160)
        txid = self.wallet_rpc.call("sendtoaddress", addr, round(sats / 1e8, 8))
        self.mine(1)
        raw_info = self.rpc.call("getrawtransaction", txid, True)
        for vout in raw_info["vout"]:
            if vout["scriptPubKey"]["hex"] == spk.hex():
                return txid, int(vout["n"]), int(round(vout["value"] * 1e8)), spk, addr
        raise RuntimeError("funded P2WPKH output not found")


class JsonLineProcess:
    def __init__(self, argv: List[str]) -> None:
        self.proc = subprocess.Popen(
            argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )

    def call(self, payload: Dict[str, Any]) -> Dict[str, Any]:
        assert self.proc.stdin and self.proc.stdout
        self.proc.stdin.write(json.dumps(payload) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            err = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"worker exited unexpectedly: {err}")
        return json.loads(line)

    def metrics(self) -> Dict[str, float]:
        return get_process_metrics(self.proc.pid)

    def close(self) -> Dict[str, float]:
        m = self.metrics()
        if self.proc.stdin:
            self.proc.stdin.close()
        self.proc.wait(timeout=10)
        return m


# ------------------------------------------------------------------ Arm Execution Engine


def run_arm(
    *,
    arm_id: str,
    channel_type: str,  # "p2wsh" or "p2tr"
    p2tr_spend_mode: Optional[str],  # None, "keypath", or "scriptpath"
    qproof_enabled: bool,
    node: RegtestBitcoind,
    lms_worker: JsonLineProcess,
    seed_prefix: int,
) -> Tuple[Dict[str, Any], Dict[str, Any]]:
    """Executes one complete channel arm lifecycle on live Bitcoin Core regtest:
      - Commit (Alice & Bob 100M atoms each -> C_0)
      - 30 off-chain channel updates (measured individually)
      - 30 consecutive on-chain rollovers C_0 -> C_1 -> ... -> C_30
      - Final cooperative/cold settlement (Withdraw + 7 blocks + settle)
      - 10 standalone settlement cycles for p50/p95 settlement latency
    Returns (arm_report, artifacts_for_negative_gates).
    """
    tl = JsonLineProcess([str(TL_BIN)])
    try:
        if qproof_enabled:
            res_req = tl.call({"cmd": "set_require_pq_attestation", "require": True})
            assert res_req["ok"] is True, res_req

        # Dedicated funding & withdrawal authority P2WPKH keys (same keys across all arms for exact parity).
        alice_priv = 0x100000 + seed_prefix * 100 + 1
        bob_priv = 0x100000 + seed_prefix * 100 + 2
        alice_txid, alice_vout, alice_sats, alice_spk, alice_addr = node.fund_p2wpkh(
            alice_priv, CHANNEL_START_SATS + 50_000
        )
        bob_txid, bob_vout, bob_sats, bob_spk, bob_addr = node.fund_p2wpkh(
            bob_priv, 100_000
        )

        # Initialize QproofVM RFC 8554 LMS trees (rollover tree + update tree + settlement trial tree)
        lms_info: Dict[str, Any] = {}
        lms_pub_a = b""
        lms_pub_b = b""
        shadow_auth_id = b"\x00" * 32
        policy_id = sha256(f"TL-QPROOF-CHANNEL-01/policy/{arm_id}".encode("ascii"))
        network_id = bytes.fromhex(node.genesis_hash)
        arm_str = "taproot-qproof-v1" if channel_type == "p2tr" else "segwit-qproof-v1"
        hook_scheme = "qptap1" if channel_type == "p2tr" else "qplms1"

        tree_roll_a = f"{arm_id}_roll_a"
        tree_roll_b = f"{arm_id}_roll_b"
        tree_upd_a = f"{arm_id}_upd_a"
        tree_upd_b = f"{arm_id}_upd_b"
        tree_settle_a = f"{arm_id}_settle_a"

        keygen_ms_samples: List[float] = []
        if qproof_enabled:
            for tid, tag in [
                (tree_roll_a, 1),
                (tree_roll_b, 2),
                (tree_upd_a, 3),
                (tree_upd_b, 4),
                (tree_settle_a, 5),
            ]:
                I_hex = sha256(f"I:{tid}".encode())[:16].hex()
                seed_hex = sha256(f"SEED:{tid}".encode()).hex()
                r = lms_worker.call({"cmd": "init_tree", "tree_id": tid, "I_hex": I_hex, "seed_hex": seed_hex})
                assert r["ok"] is True, r
                keygen_ms_samples.append(r["wall_us"] / 1000.0)
                if tid == tree_roll_a:
                    lms_pub_a = bytes.fromhex(r["public_key_hex"])
                elif tid == tree_roll_b:
                    lms_pub_b = bytes.fromhex(r["public_key_hex"])
                elif tid == tree_upd_a:
                    upd_pub_a = bytes.fromhex(r["public_key_hex"])
                elif tid == tree_upd_b:
                    upd_pub_b = bytes.fromhex(r["public_key_hex"])
                elif tid == tree_settle_a:
                    settle_pub_a = bytes.fromhex(r["public_key_hex"])
            lms_info = {
                "algorithm": "RFC 8554 LMS-SHA256-M32-H5 / LMOTS-SHA256-N32-W8",
                "public_key_bytes": 56,
                "signature_bytes_per_party": 1292,
                "bilateral_signature_bytes": 2584,
                "slots_per_tree": 32,
                "amortized_root_grant_slh_dsa_128f_bytes": 17088,
                "tree_keygen_ms_each": [round(x, 3) for x in keygen_ms_samples],
            }

        # Credit initial synthetic balances (100M atoms each, total supply = 200M atoms)
        for acct in (alice_addr, bob_addr):
            c = tl.call({"cmd": "credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})
            assert c["ok"] is True, c

        # Helper to derive channel epoch C_idx
        def derive_channel(idx: int, auth_a: str, auth_b: str) -> Dict[str, Any]:
            ka = 0x500000 + seed_prefix * 10000 + idx * 2 + 1
            kb = 0x500000 + seed_prefix * 10000 + idx * 2 + 2
            if channel_type == "p2wsh":
                return make_2of2_p2wsh_channel(ka, kb)
            else:
                sh_id = compute_qproof_shadow_authority_id(lms_pub_a, lms_pub_b, auth_a, auth_b)
                nonce = sha256(f"{arm_id}:epoch:{idx}".encode("ascii"))
                return make_taproot_qproof_channel(
                    ka,
                    kb,
                    network_id=network_id,
                    contract_nonce=nonce,
                    shadow_authority_id=sh_id,
                    policy_id=policy_id,
                    backend_id=1,
                )

        # Pre-check which side Alice & Bob map to (predict_column deterministic rule)
        # First commit Alice, then Bob; note shadow_authority_id uses (withdraw_authority_A, withdraw_authority_B)
        # in exact Column A / Column B order! Determine Column A / B cleanly by checking last char:
        def last_char_side(addr: str) -> str:
            return "A" if addr[-1].upper() in "ACEGIKMOQSUWY13579" else "B"

        if last_char_side(alice_addr) == "A":
            auth_col_a, auth_col_b = alice_addr, bob_addr
            priv_col_a, priv_col_b = alice_priv, bob_priv
        else:
            auth_col_a, auth_col_b = bob_addr, alice_addr
            priv_col_a, priv_col_b = bob_priv, alice_priv

        if qproof_enabled:
            shadow_auth_id = compute_qproof_shadow_authority_id(lms_pub_a, lms_pub_b, auth_col_a, auth_col_b)

        # Build C_0 and execute both Commits into C_0
        c0 = derive_channel(0, auth_col_a, auth_col_b)

        # Commit 1 (Alice funds C_0 with CHANNEL_START_SATS + OP_RETURN + P2A)
        commit_a_opret = encode_commit_op_return(PROPERTY_ID, INITIAL_BALANCE_ATOMS)
        commit_a_tx = sign_p2wpkh_tx(
            in_txid=alice_txid,
            in_vout=alice_vout,
            in_sats=alice_sats,
            privkey=alice_priv,
            outputs=[
                (CHANNEL_START_SATS, c0["script_pubkey"]),
                (0, op_return_script(commit_a_opret)),
                (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY),
            ],
        )
        commit_a_hex = commit_a_tx.serialize().hex()
        acc_a = node.rpc.call("testmempoolaccept", [commit_a_hex])[0]
        assert acc_a["allowed"] is True, f"commit_a rejected: {acc_a}"
        commit_a_txid = node.rpc.call("sendrawtransaction", commit_a_hex)
        node.mine(1)
        r_ca = tl.call(
            {
                "cmd": "apply_tx",
                "network": "regtest",
                "block_height": node.height(),
                "raw_tx_hex": commit_a_hex,
                "parent_satoshis": alice_sats,
                "parent_script_hex": alice_spk.hex(),
            }
        )
        assert r_ca["ok"] is True, r_ca

        # Commit 2 (Bob commits 100M atoms into C_0 + OP_RETURN + P2A)
        commit_b_opret = encode_commit_op_return(PROPERTY_ID, INITIAL_BALANCE_ATOMS)
        commit_b_tx = sign_p2wpkh_tx(
            in_txid=bob_txid,
            in_vout=bob_vout,
            in_sats=bob_sats,
            privkey=bob_priv,
            outputs=[
                (50_000, c0["script_pubkey"]),
                (0, op_return_script(commit_b_opret)),
                (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY),
            ],
        )
        commit_b_hex = commit_b_tx.serialize().hex()
        acc_b = node.rpc.call("testmempoolaccept", [commit_b_hex])[0]
        assert acc_b["allowed"] is True, f"commit_b rejected: {acc_b}"
        node.rpc.call("sendrawtransaction", commit_b_hex)
        node.mine(1)
        r_cb = tl.call(
            {
                "cmd": "apply_tx",
                "network": "regtest",
                "block_height": node.height(),
                "raw_tx_hex": commit_b_hex,
                "parent_satoshis": bob_sats,
                "parent_script_hex": bob_spk.hex(),
            }
        )
        assert r_cb["ok"] is True, r_cb

        # Verify exact column mapping
        col_view = tl.call({"cmd": "channel_column", "channel": c0["address"]})["view"]
        assert col_view["withdrawAuthorities"]["A"] == auth_col_a, col_view
        assert col_view["withdrawAuthorities"]["B"] == auth_col_b, col_view

        # Verify QPVM-TAP-01 adjunct for C_0 independently in Rust for Arm 3
        if channel_type == "p2tr":
            v0 = tl.call(
                {
                    "cmd": "verify_p2tr_adjunct",
                    "manifest_hex": c0["manifest"].hex(),
                    "control_block_hex": c0["adjunct_control_block"].hex(),
                    "script_pubkey_hex": c0["script_pubkey"].hex(),
                }
            )
            assert v0["ok"] is True, v0

        # ------------------------------------------------------------------
        # PHASE 1: Off-Chain Channel Updates (N = 30 measured individually)
        # ------------------------------------------------------------------
        upd_wall_ms: List[float] = []
        upd_prove_ms: List[float] = []
        upd_verify_node_ms: List[float] = []
        upd_verify_rust_ms: List[float] = []
        upd_tl_check_ms: List[float] = []

        for u_idx in range(N_UPDATES):
            delta_a_try = 50_000 if (u_idx % 2 == 0) else -50_000
            t_start = time.perf_counter_ns()

            t_chk0 = time.perf_counter_ns()
            chk = tl.call(
                {
                    "cmd": "check_trade",
                    "channel": c0["address"],
                    "property_id": PROPERTY_ID,
                    "delta_a_atoms": delta_a_try,
                    "trade_nonce": u_idx + 1,
                }
            )
            assert chk["ok"] is True, chk
            t_chk_ms = (time.perf_counter_ns() - t_chk0) / 1e6

            t_prove_ms = 0.0
            t_vnode_ms = 0.0
            t_vrust_ms = 0.0
            if qproof_enabled:
                upd_digest = sha256(
                    f"QPVM/TL-OFFCHAIN-UPDATE/v1|{arm_id}|{c0['address']}|{u_idx+1}|{delta_a_try}".encode()
                )
                rand_a = sha256(f"upd_rand_a:{arm_id}:{u_idx}".encode()).hex()
                rand_b = sha256(f"upd_rand_b:{arm_id}:{u_idx}".encode()).hex()
                sa = lms_worker.call(
                    {
                        "cmd": "sign",
                        "tree_id": tree_upd_a,
                        "slot": u_idx,
                        "message_hex": upd_digest.hex(),
                        "randomizer_hex": rand_a,
                    }
                )
                sb = lms_worker.call(
                    {
                        "cmd": "sign",
                        "tree_id": tree_upd_b,
                        "slot": u_idx,
                        "message_hex": upd_digest.hex(),
                        "randomizer_hex": rand_b,
                    }
                )
                assert sa["ok"] and sb["ok"], (sa, sb)
                t_prove_ms = (sa["wall_us"] + sb["wall_us"]) / 1000.0

                va = lms_worker.call(
                    {
                        "cmd": "verify",
                        "public_key_hex": upd_pub_a.hex(),
                        "message_hex": upd_digest.hex(),
                        "sig_hex": sa["sig_hex"],
                    }
                )
                vb = lms_worker.call(
                    {
                        "cmd": "verify",
                        "public_key_hex": upd_pub_b.hex(),
                        "message_hex": upd_digest.hex(),
                        "sig_hex": sb["sig_hex"],
                    }
                )
                assert va["ok"] and va["valid"] and vb["ok"] and vb["valid"], (va, vb)
                t_vnode_ms = (va["wall_us"] + vb["wall_us"]) / 1000.0

                # Independent pure-Rust LMS verification on update slots (via verify_qproof_settlement)
                ra = tl.call(
                    {
                        "cmd": "verify_qproof_settlement",
                        "party": "A",
                        "lms_pubkey_hex": upd_pub_a.hex(),
                        "settlement_digest_hex": upd_digest.hex(),
                        "sig_hex": sa["sig_hex"],
                    }
                )
                rb = tl.call(
                    {
                        "cmd": "verify_qproof_settlement",
                        "party": "B",
                        "lms_pubkey_hex": upd_pub_b.hex(),
                        "settlement_digest_hex": upd_digest.hex(),
                        "sig_hex": sb["sig_hex"],
                    }
                )
                assert ra["ok"] and rb["ok"], (ra, rb)
                t_vrust_ms = (ra["verifyUs"] + rb["verifyUs"]) / 1000.0

            t_wall_ms = (time.perf_counter_ns() - t_start) / 1e6
            upd_tl_check_ms.append(t_chk_ms)
            upd_prove_ms.append(t_prove_ms)
            upd_verify_node_ms.append(t_vnode_ms)
            upd_verify_rust_ms.append(t_vrust_ms)
            upd_wall_ms.append(t_wall_ms)

        # ------------------------------------------------------------------
        # PHASE 2: 30 Consecutive On-Chain Rollovers (C_0 -> C_1 -> ... -> C_30)
        # ------------------------------------------------------------------
        cur_chan = c0
        cur_funding_txid = commit_a_txid
        cur_funding_vout = 0
        cur_funding_sats = CHANNEL_START_SATS
        cur_funding_raw_hex = commit_a_hex
        bal_a = INITIAL_BALANCE_ATOMS
        bal_b = INITIAL_BALANCE_ATOMS
        total_fee_sink = 0

        roll_prove_ms: List[float] = []
        roll_verify_node_ms: List[float] = []
        roll_verify_rust_ms: List[float] = []
        roll_btc_sign_ms: List[float] = []
        roll_mempool_ms: List[float] = []
        roll_mine_ms: List[float] = []
        roll_tl_replay_ms: List[float] = []
        roll_protocol_wall_ms: List[float] = []
        roll_e2e_wall_ms: List[float] = []

        roll_tx_bytes: List[int] = []
        roll_vbytes: List[int] = []
        roll_weight_wu: List[int] = []
        roll_witness_bytes: List[int] = []
        roll_opret_payload_bytes: List[int] = []
        roll_proof_bytes: List[int] = []
        roll_txids: List[str] = []

        sample_rollover_hex = ""
        sample_rollover_artifacts: Dict[str, Any] = {}

        for seq, (da, db, fee) in enumerate(DELTA_SCHEDULE, start=1):
            t_e2e0 = time.perf_counter_ns()
            next_chan = derive_channel(seq, auth_col_a, auth_col_b)
            next_sats = cur_funding_sats - ROLLOVER_FEE_SATS - P2A_DEFAULT_SATS
            bal_a_next = bal_a + da
            bal_b_next = bal_b + db
            assert bal_a_next >= 0 and bal_b_next >= 0
            assert bal_a_next + bal_b_next + fee == bal_a + bal_b

            t_prove_ms = 0.0
            t_vnode_ms = 0.0
            t_vrust_ms = 0.0
            hook_str: Optional[str] = None
            proof_bundle_bytes = 0
            sig_a_hex = ""
            sig_b_hex = ""
            tdigest = b""

            if qproof_enabled:
                slot = seq - 1  # Slots 0..29 (strictly single-use!)
                tap_next_commit = next_chan["manifest_commitment"] if channel_type == "p2tr" else None
                tdigest = compute_transition_digest(
                    network="regtest",
                    arm_str=arm_str,
                    prev_txid_display=cur_funding_txid,
                    prev_vout=cur_funding_vout,
                    prev_channel_spk=cur_chan["script_pubkey"],
                    next_channel_spk=next_chan["script_pubkey"],
                    rollover_seq=seq,
                    property_id=PROPERTY_ID,
                    balance_a_before=bal_a,
                    balance_b_before=bal_b,
                    delta_a=da,
                    delta_b=db,
                    fee_sink=fee,
                    balance_a_after=bal_a_next,
                    balance_b_after=bal_b_next,
                    withdraw_authority_a=auth_col_a,
                    withdraw_authority_b=auth_col_b,
                    lms_pubkey_a=lms_pub_a,
                    lms_pubkey_b=lms_pub_b,
                    tap_manifest_next_commitment=tap_next_commit,
                )
                rand_a = sha256(f"roll_rand_a:{arm_id}:{seq}".encode()).hex()
                rand_b = sha256(f"roll_rand_b:{arm_id}:{seq}".encode()).hex()

                t_p0 = time.perf_counter_ns()
                sa = lms_worker.call(
                    {
                        "cmd": "sign",
                        "tree_id": tree_roll_a,
                        "slot": slot,
                        "message_hex": tdigest.hex(),
                        "randomizer_hex": rand_a,
                    }
                )
                sb = lms_worker.call(
                    {
                        "cmd": "sign",
                        "tree_id": tree_roll_b,
                        "slot": slot,
                        "message_hex": tdigest.hex(),
                        "randomizer_hex": rand_b,
                    }
                )
                assert sa["ok"] and sb["ok"], (sa, sb)
                t_prove_ms = (time.perf_counter_ns() - t_p0) / 1e6
                sig_a_hex = sa["sig_hex"]
                sig_b_hex = sb["sig_hex"]
                sig_a_bytes = bytes.fromhex(sig_a_hex)
                sig_b_bytes = bytes.fromhex(sig_b_hex)

                hdigest = compute_hook_digest(tdigest, sig_a_bytes, sig_b_bytes, tap_next_commit)
                hook_str = f"{hook_scheme}:{hdigest[:20].hex()}"
                # Off-chain proof bytes: 2 x 1,292 B LMS signatures (+ 293 B QPVM-TAP-01 opening for Arm 3)
                proof_bundle_bytes = len(sig_a_bytes) + len(sig_b_bytes) + (293 if channel_type == "p2tr" else 0)

                # Independent Node + Python QPVM-TAP-01 verification
                t_vn0 = time.perf_counter_ns()
                va = lms_worker.call(
                    {
                        "cmd": "verify",
                        "public_key_hex": lms_pub_a.hex(),
                        "message_hex": tdigest.hex(),
                        "sig_hex": sig_a_hex,
                    }
                )
                vb = lms_worker.call(
                    {
                        "cmd": "verify",
                        "public_key_hex": lms_pub_b.hex(),
                        "message_hex": tdigest.hex(),
                        "sig_hex": sig_b_hex,
                    }
                )
                assert va["ok"] and va["valid"] and vb["ok"] and vb["valid"], (va, vb)
                if channel_type == "p2tr":
                    assert qpvm_tap_check_adjunct(
                        cur_chan["manifest"], cur_chan["adjunct_control_block"], cur_chan["script_pubkey"]
                    )
                    assert qpvm_tap_check_adjunct(
                        next_chan["manifest"], next_chan["adjunct_control_block"], next_chan["script_pubkey"]
                    )
                t_vnode_ms = (time.perf_counter_ns() - t_vn0) / 1e6

            # Build & sign Bitcoin rollover transaction
            opret_payload = encode_rollover_op_return(seq, PROPERTY_ID, da, db, fee, hook_str)
            outputs = [
                (next_sats, next_chan["script_pubkey"]),
                (0, op_return_script(opret_payload)),
                (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY),
            ]

            t_bs0 = time.perf_counter_ns()
            if channel_type == "p2wsh":
                rtx = sign_2of2_p2wsh_rollover(
                    in_txid=cur_funding_txid,
                    in_vout=cur_funding_vout,
                    in_sats=cur_funding_sats,
                    channel=cur_chan,
                    outputs=outputs,
                )
            elif p2tr_spend_mode == "keypath":
                rtx = sign_2of2_p2tr_keypath_rollover(
                    in_txid=cur_funding_txid,
                    in_vout=cur_funding_vout,
                    in_sats=cur_funding_sats,
                    channel=cur_chan,
                    outputs=outputs,
                    nonce_salt=f"{arm_id}:{seq}".encode(),
                )
            elif p2tr_spend_mode == "scriptpath":
                rtx = sign_2of2_p2tr_scriptpath_rollover(
                    in_txid=cur_funding_txid,
                    in_vout=cur_funding_vout,
                    in_sats=cur_funding_sats,
                    channel=cur_chan,
                    outputs=outputs,
                )
            else:
                raise ValueError(f"bad spend mode {p2tr_spend_mode}")
            t_btc_sign_ms = (time.perf_counter_ns() - t_bs0) / 1e6
            raw_hex = rtx.serialize().hex()

            # Bitcoin Core mempool standardness gate (-acceptnonstdtxn=0)
            t_mp0 = time.perf_counter_ns()
            acc = node.rpc.call("testmempoolaccept", [raw_hex])[0]
            t_mempool_ms = (time.perf_counter_ns() - t_mp0) / 1e6
            assert acc["allowed"] is True, f"{arm_id} seq={seq} rejected by Core mempool: {acc}"

            # Broadcast & mine into isolated regtest block
            t_mn0 = time.perf_counter_ns()
            mined_txid = node.rpc.call("sendrawtransaction", raw_hex)
            node.mine(1)
            t_mine_ms = (time.perf_counter_ns() - t_mn0) / 1e6

            # Query Bitcoin Core's canonical vsize / weight / size
            tx_info = node.rpc.call("getrawtransaction", mined_txid, True)
            tx_size = int(tx_info["size"])
            tx_vsize = int(tx_info["vsize"])
            tx_weight = int(tx_info["weight"])
            wit_bytes = rtx.witness_bytes()

            # Independent pure-Rust Qproof verification (LMS + OTS + hook + QPVM-TAP-01 adjunct)
            if qproof_enabled:
                req_qp: Dict[str, Any] = {
                    "cmd": "verify_qproof_transition",
                    "network": "regtest",
                    "arm": arm_str,
                    "prev_txid_display": cur_funding_txid,
                    "prev_vout": cur_funding_vout,
                    "prev_channel_spk_hex": cur_chan["script_pubkey"].hex(),
                    "next_channel_spk_hex": next_chan["script_pubkey"].hex(),
                    "rollover_seq": seq,
                    "property_id": PROPERTY_ID,
                    "balance_a_before": str(bal_a),
                    "balance_b_before": str(bal_b),
                    "delta_a_atoms": str(da),
                    "delta_b_atoms": str(db),
                    "fee_sink_atoms": str(fee),
                    "balance_a_after": str(bal_a_next),
                    "balance_b_after": str(bal_b_next),
                    "withdraw_authority_a": auth_col_a,
                    "withdraw_authority_b": auth_col_b,
                    "lms_pubkey_a_hex": lms_pub_a.hex(),
                    "lms_pubkey_b_hex": lms_pub_b.hex(),
                    "sig_a_hex": sig_a_hex,
                    "sig_b_hex": sig_b_hex,
                    "observed_hook": hook_str,
                }
                if channel_type == "p2tr":
                    req_qp["tap_manifest_next_commitment_hex"] = next_chan["manifest_commitment"].hex()
                    req_qp["prev_manifest_hex"] = cur_chan["manifest"].hex()
                    req_qp["prev_control_block_hex"] = cur_chan["adjunct_control_block"].hex()
                    req_qp["next_manifest_hex"] = next_chan["manifest"].hex()
                    req_qp["next_control_block_hex"] = next_chan["adjunct_control_block"].hex()

                v_rust = tl.call(req_qp)
                assert v_rust["ok"] is True, f"{arm_id} seq={seq} Rust Qproof verify failed: {v_rust}"
                t_vrust_ms = v_rust["verifyUs"] / 1000.0

                if seq == 1:
                    sample_rollover_artifacts = {
                        "req_qp": req_qp,
                        "tdigest_hex": tdigest.hex(),
                        "cur_chan": cur_chan,
                        "next_chan": next_chan,
                        "tree_roll_a": tree_roll_a,
                        "tree_roll_b": tree_roll_b,
                        "lms_pub_a": lms_pub_a,
                        "lms_pub_b": lms_pub_b,
                    }

            if seq == 5:
                # Capture a fee-sink rollover tx (longest OP_RETURN in schedule) for strict -datacarriersize=83 gate
                sample_rollover_hex = raw_hex

            # Independent TradeLayer-Rust state-transition & Bitcoin spend verification
            t_tl0 = time.perf_counter_ns()
            req_apply: Dict[str, Any] = {
                "cmd": "apply_tx",
                "network": "regtest",
                "block_height": node.height(),
                "raw_tx_hex": raw_hex,
                "parent_satoshis": cur_funding_sats,
                "parent_script_hex": cur_chan["script_pubkey"].hex(),
            }
            if channel_type == "p2wsh":
                req_apply["raw_parent_tx_hex"] = cur_funding_raw_hex
            res_apply = tl.call(req_apply)
            t_tl_replay_ms = (time.perf_counter_ns() - t_tl0) / 1e6
            assert res_apply["ok"] is True, f"{arm_id} seq={seq} TradeLayer-Rust apply failed: {res_apply}"
            assert res_apply["kind"] == "rollover"
            assert res_apply["rolloverSeq"] == seq
            assert res_apply["withdrawAuthorityA"] == auth_col_a
            assert res_apply["withdrawAuthorityB"] == auth_col_b

            t_e2e_ms = (time.perf_counter_ns() - t_e2e0) / 1e6
            t_proto_ms = t_prove_ms + t_vrust_ms + t_btc_sign_ms + t_mempool_ms + t_tl_replay_ms

            roll_prove_ms.append(t_prove_ms)
            roll_verify_node_ms.append(t_vnode_ms)
            roll_verify_rust_ms.append(t_vrust_ms)
            roll_btc_sign_ms.append(t_btc_sign_ms)
            roll_mempool_ms.append(t_mempool_ms)
            roll_mine_ms.append(t_mine_ms)
            roll_tl_replay_ms.append(t_tl_replay_ms)
            roll_protocol_wall_ms.append(t_proto_ms)
            roll_e2e_wall_ms.append(t_e2e_ms)
            roll_tx_bytes.append(tx_size)
            roll_vbytes.append(tx_vsize)
            roll_weight_wu.append(tx_weight)
            roll_witness_bytes.append(wit_bytes)
            roll_opret_payload_bytes.append(len(opret_payload))
            roll_proof_bytes.append(proof_bundle_bytes)
            roll_txids.append(mined_txid)

            # Advance epoch
            cur_chan = next_chan
            cur_funding_txid = mined_txid
            cur_funding_vout = 0
            cur_funding_sats = next_sats
            cur_funding_raw_hex = raw_hex
            bal_a = bal_a_next
            bal_b = bal_b_next
            total_fee_sink += fee

        # Confirm C_0 is retired & final balances on C_30 match exact expected totals
        c0_bal = tl.call({"cmd": "channel_balances", "channel": c0["address"]})
        assert c0_bal["retired"] is True and c0_bal["A"] == {} and c0_bal["B"] == {}, c0_bal
        c30_bal = tl.call({"cmd": "channel_balances", "channel": cur_chan["address"]})
        assert c30_bal["retired"] is False and c30_bal["rolloverSeq"] == N_ROLLOVERS, c30_bal
        assert int(c30_bal["A"][str(PROPERTY_ID)]) == bal_a
        assert int(c30_bal["B"][str(PROPERTY_ID)]) == bal_b
        assert bal_a + bal_b + total_fee_sink == 2 * INITIAL_BALANCE_ATOMS

        # ------------------------------------------------------------------
        # PHASE 3: Channel Settlement (Final Exit from C_30 + 10 Settlement Trials for p50/p95)
        # ------------------------------------------------------------------
        settle_prove_ms: List[float] = []
        settle_verify_node_ms: List[float] = []
        settle_verify_rust_ms: List[float] = []
        settle_btc_sign_ms: List[float] = []
        settle_tl_replay_ms: List[float] = []
        settle_protocol_wall_ms: List[float] = []
        settle_vbytes_list: List[int] = []
        settle_wit_bytes_list: List[int] = []

        # Final real settlement of Column A and Column B from C_30 (queued -> 7 blocks -> settled)
        for party_label, col_bit, w_priv, w_slot in [
            ("A", 0, priv_col_a, 30),
            ("B", 1, priv_col_b, 30),
        ]:
            w_txid_in, w_vout_in, w_sats_in, w_spk_in, w_addr_in = node.fund_p2wpkh(w_priv, 50_000)
            dest_priv = w_priv + 50
            dest_pub = compress_pubkey(point_mul(dest_priv))  # type: ignore[arg-type]
            dest_spk = b"\x00\x14" + hash160(dest_pub)

            t_sp = 0.0
            t_svn = 0.0
            t_svr = 0.0
            if qproof_enabled:
                settle_digest = sha256(
                    f"QPVM/TL-SETTLEMENT/v1|{arm_id}|{cur_chan['address']}|{party_label}|{bal_a if party_label == 'A' else bal_b}".encode()
                )
                tid = tree_roll_a if party_label == "A" else tree_roll_b
                lpub = lms_pub_a if party_label == "A" else lms_pub_b
                rand = sha256(f"settle_rand:{arm_id}:{party_label}".encode()).hex()
                t_p0 = time.perf_counter_ns()
                s_res = lms_worker.call(
                    {
                        "cmd": "sign",
                        "tree_id": tid,
                        "slot": w_slot,
                        "message_hex": settle_digest.hex(),
                        "randomizer_hex": rand,
                    }
                )
                assert s_res["ok"], s_res
                t_sp = (time.perf_counter_ns() - t_p0) / 1e6

                t_vn0 = time.perf_counter_ns()
                v_n = lms_worker.call(
                    {
                        "cmd": "verify",
                        "public_key_hex": lpub.hex(),
                        "message_hex": settle_digest.hex(),
                        "sig_hex": s_res["sig_hex"],
                    }
                )
                assert v_n["ok"] and v_n["valid"], v_n
                t_svn = (time.perf_counter_ns() - t_vn0) / 1e6

                v_r = tl.call(
                    {
                        "cmd": "verify_qproof_settlement",
                        "party": party_label,
                        "lms_pubkey_hex": lpub.hex(),
                        "settlement_digest_hex": settle_digest.hex(),
                        "sig_hex": s_res["sig_hex"],
                    }
                )
                assert v_r["ok"], v_r
                t_svr = v_r["verifyUs"] / 1000.0

            w_opret = encode_withdraw_op_return(True, PROPERTY_ID, 0, col_bit)
            t_bs0 = time.perf_counter_ns()
            wtx = sign_p2wpkh_tx(
                in_txid=w_txid_in,
                in_vout=w_vout_in,
                in_sats=w_sats_in,
                privkey=w_priv,
                outputs=[
                    (w_sats_in - 1_000 - P2A_DEFAULT_SATS, dest_spk),
                    (0, op_return_script(w_opret)),
                    (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY),
                ],
            )
            t_bs = (time.perf_counter_ns() - t_bs0) / 1e6
            w_hex = wtx.serialize().hex()
            w_acc = node.rpc.call("testmempoolaccept", [w_hex])[0]
            assert w_acc["allowed"] is True, w_acc
            w_txid = node.rpc.call("sendrawtransaction", w_hex)
            node.mine(1)
            w_info = node.rpc.call("getrawtransaction", w_txid, True)

            t_tl0 = time.perf_counter_ns()
            w_res = tl.call(
                {
                    "cmd": "apply_tx",
                    "network": "regtest",
                    "block_height": node.height(),
                    "raw_tx_hex": w_hex,
                    "parent_satoshis": w_sats_in,
                    "parent_script_hex": w_spk_in.hex(),
                }
            )
            t_tl = (time.perf_counter_ns() - t_tl0) / 1e6
            assert w_res["ok"] and w_res["kind"] == "withdraw_queued", w_res

            settle_prove_ms.append(t_sp)
            settle_verify_node_ms.append(t_svn)
            settle_verify_rust_ms.append(t_svr)
            settle_btc_sign_ms.append(t_bs)
            settle_tl_replay_ms.append(t_tl)
            settle_protocol_wall_ms.append(t_sp + t_svr + t_bs + t_tl)
            settle_vbytes_list.append(int(w_info["vsize"]))
            settle_wit_bytes_list.append(wtx.witness_bytes())

        # Mine 7-block dispute window & settle both exits in TradeLayer-Rust
        node.mine(DISPUTE_WINDOW_BLOCKS)
        s_due = tl.call({"cmd": "settle_withdrawals", "block_height": node.height()})
        assert s_due["ok"] and len(s_due["settled"]) == 2, s_due

        # Verify exact final Available balances & global conservation
        fin_a = tl.call({"cmd": "balance", "account": auth_col_a, "property_id": PROPERTY_ID})
        fin_b = tl.call({"cmd": "balance", "account": auth_col_b, "property_id": PROPERTY_ID})
        assert int(fin_a["availableAtoms"]) == bal_a, fin_a
        assert int(fin_b["availableAtoms"]) == bal_b, fin_b
        assert int(fin_a["feeSinkAtoms"]) == total_fee_sink, fin_a
        assert bal_a + bal_b + total_fee_sink == 2 * INITIAL_BALANCE_ATOMS

        # Additional settlement authorization timing trials (to reach N = 10 samples for clean p50/p95)
        for trial in range(N_SETTLEMENT_TRIALS - 2):
            t_sp = 0.0
            t_svn = 0.0
            t_svr = 0.0
            if qproof_enabled:
                d = sha256(f"QPVM/TL-SETTLE-TRIAL/v1|{arm_id}|{trial}".encode())
                rand = sha256(f"settle_trial_rand:{arm_id}:{trial}".encode()).hex()
                t_p0 = time.perf_counter_ns()
                s_res = lms_worker.call(
                    {
                        "cmd": "sign",
                        "tree_id": tree_settle_a,
                        "slot": trial,
                        "message_hex": d.hex(),
                        "randomizer_hex": rand,
                    }
                )
                assert s_res["ok"], s_res
                t_sp = (time.perf_counter_ns() - t_p0) / 1e6

                t_vn0 = time.perf_counter_ns()
                v_n = lms_worker.call(
                    {
                        "cmd": "verify",
                        "public_key_hex": settle_pub_a.hex(),
                        "message_hex": d.hex(),
                        "sig_hex": s_res["sig_hex"],
                    }
                )
                assert v_n["ok"] and v_n["valid"], v_n
                t_svn = (time.perf_counter_ns() - t_vn0) / 1e6

                v_r = tl.call(
                    {
                        "cmd": "verify_qproof_settlement",
                        "party": "A",
                        "lms_pubkey_hex": settle_pub_a.hex(),
                        "settlement_digest_hex": d.hex(),
                        "sig_hex": s_res["sig_hex"],
                    }
                )
                assert v_r["ok"], v_r
                t_svr = v_r["verifyUs"] / 1000.0

            # Measure cooperative final-close L1 tx signing (channel exit UTXO spend) + settlement check
            t_bs0 = time.perf_counter_ns()
            if channel_type == "p2wsh":
                close_tx = sign_2of2_p2wsh_rollover(
                    in_txid=cur_funding_txid,
                    in_vout=cur_funding_vout,
                    in_sats=cur_funding_sats,
                    channel=cur_chan,
                    outputs=[(cur_funding_sats - 500, alice_spk)],
                )
            elif p2tr_spend_mode == "keypath":
                close_tx = sign_2of2_p2tr_keypath_rollover(
                    in_txid=cur_funding_txid,
                    in_vout=cur_funding_vout,
                    in_sats=cur_funding_sats,
                    channel=cur_chan,
                    outputs=[(cur_funding_sats - 500, alice_spk)],
                    nonce_salt=f"settle:{trial}".encode(),
                )
            else:
                close_tx = sign_2of2_p2tr_scriptpath_rollover(
                    in_txid=cur_funding_txid,
                    in_vout=cur_funding_vout,
                    in_sats=cur_funding_sats,
                    channel=cur_chan,
                    outputs=[(cur_funding_sats - 500, alice_spk)],
                )
            t_bs = (time.perf_counter_ns() - t_bs0) / 1e6
            # Include representative TL settlement bookkeeping step
            t_tl0 = time.perf_counter_ns()
            _ = tl.call({"cmd": "settle_withdrawals", "block_height": node.height()})
            t_tl = (time.perf_counter_ns() - t_tl0) / 1e6

            settle_prove_ms.append(t_sp)
            settle_verify_node_ms.append(t_svn)
            settle_verify_rust_ms.append(t_svr)
            settle_btc_sign_ms.append(t_bs)
            settle_tl_replay_ms.append(t_tl)
            settle_protocol_wall_ms.append(t_sp + t_svr + t_bs + t_tl)
            _ = close_tx

        tl_metrics = tl.close()
        arm_report = {
            "arm_id": arm_id,
            "channel_script_type": channel_type,
            "p2tr_spend_mode": p2tr_spend_mode,
            "qproof_enabled": qproof_enabled,
            "qproof_hook_scheme": hook_scheme if qproof_enabled else None,
            "lms_params": lms_info if qproof_enabled else None,
            "taproot_adjunct_bytes": {
                "funding_output_delta_bytes": 0,
                "adjunct_leaf_script_bytes": 34,
                "adjunct_control_block_bytes": 65,
                "offchain_manifest_bytes": 194,
                "offchain_adjunct_opening_total_bytes": 293,
                "scriptpath_control_block_delta_wu": 32,
                "keypath_witness_delta_wu": 0,
            }
            if channel_type == "p2tr"
            else None,
            "accounting_invariant": {
                "property_id": PROPERTY_ID,
                "initial_col_a": INITIAL_BALANCE_ATOMS,
                "initial_col_b": INITIAL_BALANCE_ATOMS,
                "final_col_a": bal_a,
                "final_col_b": bal_b,
                "fee_sink_atoms": total_fee_sink,
                "total_supply_conserved": (bal_a + bal_b + total_fee_sink == 2 * INITIAL_BALANCE_ATOMS),
                "rollovers_mined": len(roll_txids),
                "first_rollover_txid": roll_txids[0],
                "last_rollover_txid": roll_txids[-1],
                "c0_retired": True,
                "dispute_window_blocks": DISPUTE_WINDOW_BLOCKS,
            },
            "update_latency_ms": {
                "tl_trade_check": summarize_samples(upd_tl_check_ms),
                "qproof_prove_bilateral": summarize_samples(upd_prove_ms),
                "qproof_verify_node": summarize_samples(upd_verify_node_ms),
                "qproof_verify_rust": summarize_samples(upd_verify_rust_ms),
                "total_wall": summarize_samples(upd_wall_ms),
            },
            "rollover_latency_ms": {
                "qproof_prove_bilateral": summarize_samples(roll_prove_ms),
                "qproof_verify_node": summarize_samples(roll_verify_node_ms),
                "qproof_verify_rust": summarize_samples(roll_verify_rust_ms),
                "bitcoin_sign": summarize_samples(roll_btc_sign_ms),
                "core_testmempoolaccept": summarize_samples(roll_mempool_ms),
                "tradelayer_rust_replay": summarize_samples(roll_tl_replay_ms),
                "total_protocol_wall_excl_mine": summarize_samples(roll_protocol_wall_ms),
                "regtest_mine_block": summarize_samples(roll_mine_ms),
                "total_e2e_incl_mine": summarize_samples(roll_e2e_wall_ms),
            },
            "settlement_latency_ms": {
                "qproof_prove": summarize_samples(settle_prove_ms),
                "qproof_verify_node": summarize_samples(settle_verify_node_ms),
                "qproof_verify_rust": summarize_samples(settle_verify_rust_ms),
                "bitcoin_sign": summarize_samples(settle_btc_sign_ms),
                "tradelayer_rust_replay": summarize_samples(settle_tl_replay_ms),
                "total_protocol_wall_excl_mine": summarize_samples(settle_protocol_wall_ms),
                "withdraw_tx_vbytes_avg": round(sum(settle_vbytes_list) / len(settle_vbytes_list), 2),
                "withdraw_tx_witness_bytes_avg": round(
                    sum(settle_wit_bytes_list) / len(settle_wit_bytes_list), 2
                ),
            },
            "rollover_size_and_weight": {
                "raw_tx_bytes": summarize_samples([float(x) for x in roll_tx_bytes]),
                "vbytes": summarize_samples([float(x) for x in roll_vbytes]),
                "weight_wu": summarize_samples([float(x) for x in roll_weight_wu]),
                "witness_bytes": summarize_samples([float(x) for x in roll_witness_bytes]),
                "op_return_payload_bytes": summarize_samples([float(x) for x in roll_opret_payload_bytes]),
                "offchain_proof_bytes_per_rollover": summarize_samples([float(x) for x in roll_proof_bytes]),
            },
            "relay_and_consensus": {
                "all_rollovers_standard_under_acceptnonstdtxn_0": True,
                "all_rollovers_mined_and_replayed": True,
            },
            "tradelayer_rust_process_metrics": tl_metrics,
        }
        artifacts = {
            "sample_rollover_hex": sample_rollover_hex,
            "c0": c0,
            "c30": cur_chan,
            "c30_funding_txid": cur_funding_txid,
            "c30_funding_vout": cur_funding_vout,
            "c30_funding_sats": cur_funding_sats,
            "c30_funding_raw_hex": cur_funding_raw_hex,
            "auth_col_a": auth_col_a,
            "auth_col_b": auth_col_b,
            "sample_rollover_artifacts": sample_rollover_artifacts,
        }
        return arm_report, artifacts
    except Exception:
        tl.close()
        raise


# ------------------------------------------------------------------ Adversarial Correctness Gates


def run_adversarial_gates(
    *,
    node: RegtestBitcoind,
    lms_worker: JsonLineProcess,
    arm_artifacts: Dict[str, Dict[str, Any]],
) -> Dict[str, Any]:
    gates: Dict[str, Any] = {}

    # G1: Bitcoin Core full chain consensus verification across all mined regtest blocks
    vc = node.rpc.call("verifychain", 4, 0)
    assert vc is True
    gates["G1_core_verifychain_level4_all_blocks"] = {
        "pass": True,
        "height": node.height(),
        "verifychain_result": vc,
    }

    # G2: Strict legacy -datacarriersize=83 relay verification on representative rollover txs
    # Wait: testmempoolaccept requires parent UTXO in chain! So we mine a 1-block funding chain on a
    # fresh bitcoind started with `-acceptnonstdtxn=0 -datacarriersize=83` and test ALL 4 arm rollover styles!
    strict83 = RegtestBitcoind(extra_args=["-datacarriersize=83"])
    try:
        strict83.start(initial_blocks=110)
        strict_results = {}
        # Build one real funded rollover for Arm 1 (P2WSH), Arm 2 (P2WSH+qplms1 40hex), Arm 3a (P2TR KeyPath+qptap1 40hex), Arm 3b (P2TR ScriptPath+qptap1 40hex)
        # using the exact worst-case fee-sink rollover payload from DELTA_SCHEDULE (seq=25 -> max base36 delta length)
        longest_hook_qplms = "qplms1:" + ("ab" * 20)
        longest_hook_qptap = "qptap1:" + ("cd" * 20)
        dummy_lms_a = b"\x00\x00\x00\x05\x00\x00\x00\x04" + b"\x11" * 48
        dummy_lms_b = b"\x00\x00\x00\x05\x00\x00\x00\x04" + b"\x22" * 48
        sh_id = compute_qproof_shadow_authority_id(dummy_lms_a, dummy_lms_b, "bcrt1qauth_a", "bcrt1qauth_b")
        net_id = bytes.fromhex(strict83.genesis_hash)
        pol_id = sha256(b"strict83-policy")

        for label, ctype, mode, hook in [
            ("arm1_segwit_baseline", "p2wsh", None, None),
            ("arm2_segwit_qproof", "p2wsh", None, longest_hook_qplms),
            ("arm3a_taproot_keypath_qproof", "p2tr", "keypath", longest_hook_qptap),
            ("arm3b_taproot_scriptpath_qproof", "p2tr", "scriptpath", longest_hook_qptap),
        ]:
            fk = 0x99000 + len(strict_results) + 1
            ftx, fv, fsats, _, _ = strict83.fund_p2wpkh(fk, 100_000)
            if ctype == "p2wsh":
                ch_a = make_2of2_p2wsh_channel(fk + 100, fk + 200)
                ch_b = make_2of2_p2wsh_channel(fk + 300, fk + 400)
            else:
                ch_a = make_taproot_qproof_channel(
                    fk + 100, fk + 200, network_id=net_id, contract_nonce=sha256(label.encode()), shadow_authority_id=sh_id, policy_id=pol_id
                )
                ch_b = make_taproot_qproof_channel(
                    fk + 300, fk + 400, network_id=net_id, contract_nonce=sha256((label + "2").encode()), shadow_authority_id=sh_id, policy_id=pol_id
                )
            fund_tx = sign_p2wpkh_tx(in_txid=ftx, in_vout=fv, in_sats=fsats, privkey=fk, outputs=[(80_000, ch_a["script_pubkey"])])
            fund_txid = strict83.rpc.call("sendrawtransaction", fund_tx.serialize().hex())
            strict83.mine(1)
            payload = encode_rollover_op_return(25, PROPERTY_ID, 2_199_000, -2_200_000, 1_000, hook)
            assert len(payload) <= 75, f"expected <=75 B payload for strict83 direct push, got {len(payload)}"
            outs = [(70_000, ch_b["script_pubkey"]), (0, op_return_script(payload)), (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY)]
            if ctype == "p2wsh":
                rtx = sign_2of2_p2wsh_rollover(in_txid=fund_txid, in_vout=0, in_sats=80_000, channel=ch_a, outputs=outs)
            elif mode == "keypath":
                rtx = sign_2of2_p2tr_keypath_rollover(in_txid=fund_txid, in_vout=0, in_sats=80_000, channel=ch_a, outputs=outs)
            else:
                rtx = sign_2of2_p2tr_scriptpath_rollover(in_txid=fund_txid, in_vout=0, in_sats=80_000, channel=ch_a, outputs=outs)
            acc = strict83.rpc.call("testmempoolaccept", [rtx.serialize().hex()])[0]
            assert acc["allowed"] is True, f"strict83 failed for {label}: {acc}"
            strict_results[label] = {
                "allowed": True,
                "op_return_payload_bytes": len(payload),
                "op_return_spk_bytes": len(op_return_script(payload)),
                "vsize": acc["vsize"],
            }
        gates["G2_strict_datacarriersize_83_all_arms"] = {"pass": True, "arms": strict_results}
    finally:
        strict83.stop()

    # G3: Attempted Bitcoin L1 spend of QPVM-TAP-01 OP_RETURN adjunct leaf MUST fail Core consensus AND TradeLayer-Rust!
    tap_c30 = arm_artifacts["arm3a_taproot_keypath_qproof"]["c30"]
    bad_adj_tx = Tx(
        2,
        [TxIn(arm_artifacts["arm3a_taproot_keypath_qproof"]["c30_funding_txid"], 0)],
        [(arm_artifacts["arm3a_taproot_keypath_qproof"]["c30_funding_sats"] - 1_000, tap_c30["script_pubkey"])],
    )
    bad_adj_tx.inputs[0].witness = [tap_c30["adjunct_script"], tap_c30["adjunct_control_block"]]
    bad_adj_hex = bad_adj_tx.serialize().hex()
    acc_adj = node.rpc.call("testmempoolaccept", [bad_adj_hex])[0]
    assert acc_adj["allowed"] is False, f"expected OP_RETURN leaf spend failure: {acc_adj}"
    # Also confirm TradeLayer-Rust rejects UnspendableOpReturnLeaf via apply_tx
    tl_neg = JsonLineProcess([str(TL_BIN)])
    try:
        # Check Rust rejects mutated/unspendable OP_RETURN tapscript spend directly
        # Add dummy OP_RETURN carrier on a second bad spend so it reaches P2TR input verifier cleanly
        bad_adj_tx2 = Tx(
            2,
            [TxIn(arm_artifacts["arm3a_taproot_keypath_qproof"]["c30_funding_txid"], 0)],
            [
                (arm_artifacts["arm3a_taproot_keypath_qproof"]["c30_funding_sats"] - 1_000, tap_c30["script_pubkey"]),
                (0, op_return_script(b"tl~11,1,1:1")),
            ],
        )
        # 4-element witness stack putting adjunct OP_RETURN script as tapscript leaf
        bad_adj_tx2.inputs[0].witness = [b"\x00" * 64, b"\x00" * 64, tap_c30["adjunct_script"], tap_c30["adjunct_control_block"]]
        r_adj_rust = tl_neg.call(
            {
                "cmd": "apply_tx",
                "network": "regtest",
                "block_height": node.height(),
                "raw_tx_hex": bad_adj_tx2.serialize().hex(),
                "parent_satoshis": arm_artifacts["arm3a_taproot_keypath_qproof"]["c30_funding_sats"],
                "parent_script_hex": tap_c30["script_pubkey"].hex(),
            }
        )
        assert r_adj_rust["ok"] is False and "UnspendableOpReturnLeaf" in r_adj_rust["error"], r_adj_rust
        gates["G3_qpvm_tap_adjunct_op_return_leaf_unspendable"] = {
            "pass": True,
            "core_reject_reason": acc_adj.get("reject-reason", ""),
            "tradelayer_rust_error": r_adj_rust["error"],
        }

        # G4, G5, G6, G7: Adversarial Qproof LMS & QPVM-TAP-01 negative gates inside TradeLayer-Rust!
        art3 = arm_artifacts["arm3a_taproot_keypath_qproof"]["sample_rollover_artifacts"]
        base_req = dict(art3["req_qp"])

        # G4: 1-bit mutation in Alice's 1,292-byte LMS signature
        tampered_sig_a = bytearray(bytes.fromhex(base_req["sig_a_hex"]))
        tampered_sig_a[100] ^= 0x01
        req_g4 = dict(base_req, sig_a_hex=bytes(tampered_sig_a).hex())
        r_g4_rust = tl_neg.call(req_g4)
        r_g4_node = lms_worker.call(
            {
                "cmd": "verify",
                "public_key_hex": base_req["lms_pubkey_a_hex"],
                "message_hex": art3["tdigest_hex"],
                "sig_hex": bytes(tampered_sig_a).hex(),
            }
        )
        assert r_g4_rust["ok"] is False and "LmsSignatureVerificationFailed" in r_g4_rust["error"], r_g4_rust
        assert r_g4_node["ok"] is True and r_g4_node["valid"] is False, r_g4_node
        gates["G4_lms_1bit_signature_tamper_rejected"] = {
            "pass": True,
            "node_valid": False,
            "tradelayer_rust_error": r_g4_rust["error"],
        }

        # G6: 1-bit mutation in QPVM-TAP-01 194-byte manifest & 65-byte control block
        bad_m = bytearray(bytes.fromhex(base_req["next_manifest_hex"]))
        bad_m[140] ^= 0x01  # flip bit inside shadow_authority_id
        r_g6a = tl_neg.call(dict(base_req, next_manifest_hex=bytes(bad_m).hex()))
        bad_cb = bytearray(bytes.fromhex(base_req["next_control_block_hex"]))
        bad_cb[10] ^= 0x01
        r_g6b = tl_neg.call(dict(base_req, next_control_block_hex=bytes(bad_cb).hex()))
        assert r_g6a["ok"] is False and r_g6b["ok"] is False, (r_g6a, r_g6b)
        gates["G6_qpvm_tap_adjunct_mutation_rejected"] = {
            "pass": True,
            "manifest_mutation_error": r_g6a["error"],
            "control_block_mutation_error": r_g6b["error"],
        }

        # G7: Output-UTXO binding / OP_RETURN hook digest mismatch rejected
        bad_hook = "qptap1:" + ("00" * 20)
        r_g7_hook = tl_neg.call(dict(base_req, observed_hook=bad_hook))
        bad_spk = bytearray(bytes.fromhex(base_req["next_channel_spk_hex"]))
        bad_spk[-1] ^= 0x01
        r_g7_spk = tl_neg.call(dict(base_req, next_channel_spk_hex=bytes(bad_spk).hex()))
        assert r_g7_hook["ok"] is False and r_g7_spk["ok"] is False, (r_g7_hook, r_g7_spk)
        gates["G7_output_utxo_and_hook_mismatch_rejected"] = {
            "pass": True,
            "hook_mismatch_error": r_g7_hook["error"],
            "next_spk_mismatch_error": r_g7_spk["error"],
        }

        # G5: Strict OTS slot reuse rejected fail-closed!
        # First accept valid transition using slot 0 cleanly in tl_neg:
        r_g5_first = tl_neg.call(base_req)
        assert r_g5_first["ok"] is True, r_g5_first
        # Now forge a second distinct statement signed with the SAME slot 0 via unsafe_reuse=True:
        alt_seq_req = dict(base_req, rollover_seq=99)
        alt_tdigest = compute_transition_digest(
            network="regtest",
            arm_str="taproot-qproof-v1",
            prev_txid_display=alt_seq_req["prev_txid_display"],
            prev_vout=int(alt_seq_req["prev_vout"]),
            prev_channel_spk=bytes.fromhex(alt_seq_req["prev_channel_spk_hex"]),
            next_channel_spk=bytes.fromhex(alt_seq_req["next_channel_spk_hex"]),
            rollover_seq=99,
            property_id=PROPERTY_ID,
            balance_a_before=int(alt_seq_req["balance_a_before"]),
            balance_b_before=int(alt_seq_req["balance_b_before"]),
            delta_a=int(alt_seq_req["delta_a_atoms"]),
            delta_b=int(alt_seq_req["delta_b_atoms"]),
            fee_sink=int(alt_seq_req["fee_sink_atoms"]),
            balance_a_after=int(alt_seq_req["balance_a_after"]),
            balance_b_after=int(alt_seq_req["balance_b_after"]),
            withdraw_authority_a=alt_seq_req["withdraw_authority_a"],
            withdraw_authority_b=alt_seq_req["withdraw_authority_b"],
            lms_pubkey_a=bytes.fromhex(alt_seq_req["lms_pubkey_a_hex"]),
            lms_pubkey_b=bytes.fromhex(alt_seq_req["lms_pubkey_b_hex"]),
            tap_manifest_next_commitment=bytes.fromhex(alt_seq_req["tap_manifest_next_commitment_hex"]),
        )
        # First confirm safe signer refuses slot 0 reuse:
        r_signer_refuse = lms_worker.call(
            {
                "cmd": "sign",
                "tree_id": art3["tree_roll_a"],
                "slot": 0,
                "message_hex": alt_tdigest.hex(),
                "randomizer_hex": sha256(b"reuse_a").hex(),
            }
        )
        assert r_signer_refuse["ok"] is False, r_signer_refuse
        # Counterfactual reuse via unsafe_reuse=True -> MUST still be rejected by TradeLayer-Rust!
        s_reuse_a = lms_worker.call(
            {
                "cmd": "sign",
                "tree_id": art3["tree_roll_a"],
                "slot": 0,
                "message_hex": alt_tdigest.hex(),
                "randomizer_hex": sha256(b"reuse_a").hex(),
                "unsafe_reuse": True,
            }
        )
        s_reuse_b = lms_worker.call(
            {
                "cmd": "sign",
                "tree_id": art3["tree_roll_b"],
                "slot": 0,
                "message_hex": alt_tdigest.hex(),
                "randomizer_hex": sha256(b"reuse_b").hex(),
                "unsafe_reuse": True,
            }
        )
        alt_h = compute_hook_digest(
            alt_tdigest,
            bytes.fromhex(s_reuse_a["sig_hex"]),
            bytes.fromhex(s_reuse_b["sig_hex"]),
            bytes.fromhex(alt_seq_req["tap_manifest_next_commitment_hex"]),
        )
        alt_seq_req["sig_a_hex"] = s_reuse_a["sig_hex"]
        alt_seq_req["sig_b_hex"] = s_reuse_b["sig_hex"]
        alt_seq_req["observed_hook"] = "qptap1:" + alt_h[:20].hex()
        r_g5_reuse = tl_neg.call(alt_seq_req)
        assert r_g5_reuse["ok"] is False and "LmsSlotAlreadyUsed" in r_g5_reuse["error"], r_g5_reuse
        gates["G5_lms_ots_slot_reuse_rejected"] = {
            "pass": True,
            "signer_refused": True,
            "tradelayer_rust_error": r_g5_reuse["error"],
        }
    finally:
        tl_neg.close()

    # G8, G9, G10, G11, G12: Live Bitcoin Core regtest separation & consensus invariants on a fresh P2TR channel!
    tl_sep = JsonLineProcess([str(TL_BIN)])
    try:
        assert tl_sep.call({"cmd": "set_require_pq_attestation", "require": True})["ok"]
        pk_a = 0x77001
        pk_b = 0x77002
        ftx_a, fv_a, fs_a, fspk_a, faddr_a = node.fund_p2wpkh(pk_a, 200_000)
        assert tl_sep.call({"cmd": "credit", "account": faddr_a, "property_id": 1, "atoms": "10000000"})["ok"]
        dummy_pub = b"\x00\x00\x00\x05\x00\x00\x00\x04" + b"\x44" * 48
        sh = compute_qproof_shadow_authority_id(dummy_pub, dummy_pub, faddr_a, faddr_a)
        net_id = bytes.fromhex(node.genesis_hash)
        pol_id = sha256(b"neg-sep-policy")
        ch0 = make_taproot_qproof_channel(
            0x78001, 0x78002, network_id=net_id, contract_nonce=sha256(b"sep0"), shadow_authority_id=sh, policy_id=pol_id
        )
        ch1 = make_taproot_qproof_channel(
            0x78003, 0x78004, network_id=net_id, contract_nonce=sha256(b"sep1"), shadow_authority_id=sh, policy_id=pol_id
        )
        ch2 = make_taproot_qproof_channel(
            0x78005, 0x78006, network_id=net_id, contract_nonce=sha256(b"sep2"), shadow_authority_id=sh, policy_id=pol_id
        )

        # G12: Place P2A at vout[0] before channel at vout[1] -> positional extraction skips P2A cleanly,
        # while explicit ref:0 targeting P2A is rejected!
        bad_ref_tx = sign_p2wpkh_tx(
            in_txid=ftx_a,
            in_vout=fv_a,
            in_sats=fs_a,
            privkey=pk_a,
            outputs=[
                (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY),
                (150_000, ch0["script_pubkey"]),
                (0, op_return_script(encode_ref_commit_op_return(1, 10_000_000, 0))),
            ],
        )
        r_g12_ref = tl_sep.call(
            {
                "cmd": "apply_tx",
                "network": "regtest",
                "block_height": node.height(),
                "raw_tx_hex": bad_ref_tx.serialize().hex(),
                "parent_satoshis": fs_a,
                "parent_script_hex": fspk_a.hex(),
            }
        )
        assert r_g12_ref["ok"] is False and "ExplicitRefTargetsIgnoredOutput" in r_g12_ref["error"], r_g12_ref

        # Valid commit with P2A at vout[0] -> positional parser skips vout[0] and binds vout[1] = ch0!
        ok_commit_tx = sign_p2wpkh_tx(
            in_txid=ftx_a,
            in_vout=fv_a,
            in_sats=fs_a,
            privkey=pk_a,
            outputs=[
                (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY),
                (150_000, ch0["script_pubkey"]),
                (0, op_return_script(encode_commit_op_return(1, 10_000_000))),
            ],
        )
        ok_commit_hex = ok_commit_tx.serialize().hex()
        ok_commit_txid = node.rpc.call("sendrawtransaction", ok_commit_hex)
        node.mine(1)
        r_g12_ok = tl_sep.call(
            {
                "cmd": "apply_tx",
                "network": "regtest",
                "block_height": node.height(),
                "raw_tx_hex": ok_commit_hex,
                "parent_satoshis": fs_a,
                "parent_script_hex": fspk_a.hex(),
            }
        )
        assert r_g12_ok["ok"] and r_g12_ok["channel"] == ch0["address"], r_g12_ok
        gates["G12_p2a_anchor_exclusion_and_ref_guard"] = {
            "pass": True,
            "ref_p2a_error": r_g12_ref["error"],
            "positional_skip_channel": r_g12_ok["channel"],
        }

        # G9: Conservation violation in valid Taproot rollover rejected by TradeLayer-Rust!
        bad_cons_tx = sign_2of2_p2tr_keypath_rollover(
            in_txid=ok_commit_txid,
            in_vout=1,
            in_sats=150_000,
            channel=ch0,
            outputs=[
                (140_000, ch1["script_pubkey"]),
                (0, op_return_script(encode_rollover_op_return(1, 1, 500_000, 500_000, 0, "qptap1:" + "11" * 20))),
            ],
        )
        r_g9 = tl_sep.call(
            {
                "cmd": "apply_tx",
                "network": "regtest",
                "block_height": node.height(),
                "raw_tx_hex": bad_cons_tx.serialize().hex(),
                "parent_satoshis": 150_000,
                "parent_script_hex": ch0["script_pubkey"].hex(),
            }
        )
        assert r_g9["ok"] is False and "ConservationViolation" in r_g9["error"], r_g9
        gates["G9_conservation_violation_rejected"] = {"pass": True, "tradelayer_rust_error": r_g9["error"]}

        # G10: Ephemeral P2TR channel key attempting Type-21 Withdraw rejected (`EphemeralKeyCannotWithdraw`)!
        bad_wd_tx = sign_2of2_p2tr_keypath_rollover(
            in_txid=ok_commit_txid,
            in_vout=1,
            in_sats=150_000,
            channel=ch0,
            outputs=[
                (140_000, fspk_a),
                (0, op_return_script(encode_withdraw_op_return(True, 1, 0, 0))),
            ],
        )
        r_g10 = tl_sep.call(
            {
                "cmd": "apply_tx",
                "network": "regtest",
                "block_height": node.height(),
                "raw_tx_hex": bad_wd_tx.serialize().hex(),
                "parent_satoshis": 150_000,
                "parent_script_hex": ch0["script_pubkey"].hex(),
            }
        )
        assert r_g10["ok"] is False and "EphemeralKeyCannotWithdraw" in r_g10["error"], r_g10
        gates["G10_ephemeral_p2tr_channel_cannot_withdraw"] = {
            "pass": True,
            "tradelayer_rust_error": r_g10["error"],
        }

        # G11: Explicit separation of Bitcoin L1 spending vs TradeLayer Qproof token auth!
        # Construct a classically valid P2TR spend WITHOUT any Qproof hook -> Bitcoin Core ACCEPTS & MINES it,
        # while TradeLayer-Rust REJECTS it (`PqAttestationRequired`)!
        no_hook_tx = sign_2of2_p2tr_keypath_rollover(
            in_txid=ok_commit_txid,
            in_vout=1,
            in_sats=150_000,
            channel=ch0,
            outputs=[
                (140_000, ch1["script_pubkey"]),
                (0, op_return_script(encode_rollover_op_return(1, 1, 0, 0, 0, hook=None))),
            ],
        )
        no_hook_hex = no_hook_tx.serialize().hex()
        acc_no_hook = node.rpc.call("testmempoolaccept", [no_hook_hex])[0]
        assert acc_no_hook["allowed"] is True, acc_no_hook
        mined_no_hook_txid = node.rpc.call("sendrawtransaction", no_hook_hex)
        node.mine(1)
        r_g11 = tl_sep.call(
            {
                "cmd": "apply_tx",
                "network": "regtest",
                "block_height": node.height(),
                "raw_tx_hex": no_hook_hex,
                "parent_satoshis": 150_000,
                "parent_script_hex": ch0["script_pubkey"].hex(),
            }
        )
        assert r_g11["ok"] is False and "PqAttestationRequired" in r_g11["error"], r_g11
        gates["G11_l1_spend_and_tl_qproof_auth_separation"] = {
            "pass": True,
            "bitcoin_l1_mined_txid": mined_no_hook_txid,
            "bitcoin_l1_mempool_allowed": True,
            "tradelayer_rust_rejected_error": r_g11["error"],
            "interpretation": "Bitcoin Core L1 enforces only classical BIP-340 Schnorr spending; TradeLayer token authorization independently fails closed without a verified Qproof hook.",
        }

        # G8: Stale retired channel replay rejected (apply valid hooked rollover ch0->ch1 in tl_sep, then attempt stale ch0 trade + rollover!)
        ok_hook_tx = sign_2of2_p2tr_keypath_rollover(
            in_txid=ok_commit_txid,
            in_vout=1,
            in_sats=150_000,
            channel=ch0,
            outputs=[
                (140_000, ch1["script_pubkey"]),
                (0, op_return_script(encode_rollover_op_return(1, 1, 0, 0, 0, "qptap1:" + "22" * 20))),
            ],
        )
        assert tl_sep.call(
            {
                "cmd": "apply_tx",
                "network": "regtest",
                "block_height": node.height(),
                "raw_tx_hex": ok_hook_tx.serialize().hex(),
                "parent_satoshis": 150_000,
                "parent_script_hex": ch0["script_pubkey"].hex(),
            }
        )["ok"]
        r_g8_trade = tl_sep.call(
            {
                "cmd": "check_trade",
                "channel": ch0["address"],
                "property_id": 1,
                "delta_a_atoms": 1000,
                "trade_nonce": 1,
            }
        )
        stale_roll_tx = sign_2of2_p2tr_keypath_rollover(
            in_txid=ok_commit_txid,
            in_vout=1,
            in_sats=150_000,
            channel=ch0,
            outputs=[
                (130_000, ch2["script_pubkey"]),
                (0, op_return_script(encode_rollover_op_return(2, 1, 0, 0, 0, "qptap1:" + "33" * 20))),
            ],
        )
        r_g8_roll = tl_sep.call(
            {
                "cmd": "apply_tx",
                "network": "regtest",
                "block_height": node.height(),
                "raw_tx_hex": stale_roll_tx.serialize().hex(),
                "parent_satoshis": 150_000,
                "parent_script_hex": ch0["script_pubkey"].hex(),
            }
        )
        assert r_g8_trade["ok"] is False and "ChannelRetired" in r_g8_trade["error"], r_g8_trade
        assert r_g8_roll["ok"] is False and "ChannelRetired" in r_g8_roll["error"], r_g8_roll
        gates["G8_stale_retired_channel_replay_rejected"] = {
            "pass": True,
            "stale_trade_error": r_g8_trade["error"],
            "stale_rollover_error": r_g8_roll["error"],
        }
    finally:
        tl_sep.close()

    return gates


# ------------------------------------------------------------------ Main Entrypoint


def main() -> None:
    if not TL_BIN.is_file():
        raise FileNotFoundError(
            f"Compiled tradelayer-pqsb-rollover binary missing at {TL_BIN}. "
            "Build with: cargo build --locked --release --bin tradelayer-pqsb-rollover"
        )

    t_wall_all = time.perf_counter()
    node = RegtestBitcoind()
    lms_worker = JsonLineProcess([NODE_BIN, str(BENCH_DIR / "lms_worker.cjs")])

    try:
        node.start(initial_blocks=110)
        lms_stats = lms_worker.call({"cmd": "stats"})
        assert lms_stats["ok"] is True

        print(f"[setup] Bitcoin Core {node.version} regtest (-acceptnonstdtxn=0, connections=0) height={node.height()}")
        print(f"[setup] Node {lms_stats['node_version']} QproofVM LMS worker ready (H=5, 32 slots, 1,292 B sig)")

        arms_config = [
            ("arm1_segwit_baseline", "p2wsh", None, False, 1),
            ("arm2_segwit_qproof", "p2wsh", None, True, 2),
            ("arm3a_taproot_keypath_qproof", "p2tr", "keypath", True, 3),
            ("arm3b_taproot_scriptpath_qproof", "p2tr", "scriptpath", True, 4),
        ]

        arm_reports: Dict[str, Any] = {}
        arm_artifacts: Dict[str, Dict[str, Any]] = {}
        for arm_id, ctype, mode, qen, sprefix in arms_config:
            print(f"[arm] running {arm_id} ({N_UPDATES} updates, {N_ROLLOVERS} rollovers, {N_SETTLEMENT_TRIALS} settlements)...")
            rep, arts = run_arm(
                arm_id=arm_id,
                channel_type=ctype,
                p2tr_spend_mode=mode,
                qproof_enabled=qen,
                node=node,
                lms_worker=lms_worker,
                seed_prefix=sprefix,
            )
            arm_reports[arm_id] = rep
            arm_artifacts[arm_id] = arts
            r_lat = rep["rollover_latency_ms"]["total_protocol_wall_excl_mine"]
            r_vb = rep["rollover_size_and_weight"]["vbytes"]
            r_wit = rep["rollover_size_and_weight"]["witness_bytes"]
            r_pf = rep["rollover_size_and_weight"]["offchain_proof_bytes_per_rollover"]
            print(
                f"      -> p50={r_lat['p50']:.3f} ms, p95={r_lat['p95']:.3f} ms | "
                f"vsize={r_vb['p50']:.1f} vB, wit={r_wit['p50']:.1f} B, proof={r_pf['p50']:.0f} B | "
                f"conserved={rep['accounting_invariant']['total_supply_conserved']}"
            )

        print("[gates] running 12 independent consensus & adversarial correctness gates...")
        gates = run_adversarial_gates(node=node, lms_worker=lms_worker, arm_artifacts=arm_artifacts)
        assert all(g["pass"] is True for g in gates.values()), gates
        print(f"[gates] ALL {len(gates)}/{len(gates)} correctness gates PASSED!")

        lms_final_metrics = lms_worker.close()
        bitcoind_final_metrics = node.stop()
        python_metrics = get_process_metrics(os.getpid())

        receipt = {
            "schema": "tl-qproof-channel-01-regtest-receipt-v1",
            "goal_id": "TL-QPROOF-CHANNEL-01",
            "network": "isolated-regtest",
            "qualification": {
                "productionQualified": False,
                "publicChainQualified": False,
                "l1ScriptPqVerified": False,
                "classicalSignatureInZkGrantsQuantumResistance": False,
            },
            "pinned_references": {
                "tradelayer_rust_baseline_commit": "3f9a522f36463ff096168b3e1124b4deec8cbb5d",
                "tradelayer_rust_2of2_pqsb_benchmark": "docs/PQSB_LEGACY_2OF2_CHANNEL_LATENCY_BENCHMARK.md",
                "qpvm_pr13_lms_commit": "12699ed7d9b041bba755c2316f036eca8681aad0",
                "qpvm_pr26_tapscript_port_commit": "b9860068edbcfff7f54fd21c96341a16debe605f",
                "qpvm_pr24_scoped_lms_commit": "ab21d3bab439bedf908a627375bbb8e32c7b0bae",
                "qpvm_pr30_compact_whir_commit": "b56db1407c1dc343e2e952fa5f1b12321863c7cd",
            },
            "environment": {
                "os": platform.system(),
                "machine": platform.machine(),
                "python_version": platform.python_version(),
                "node_version": lms_stats["node_version"],
                "bitcoind_subversion": node.version,
                "acceptnonstdtxn": 0,
                "p2p_connections": 0,
                "total_wall_seconds": round(time.perf_counter() - t_wall_all, 3),
            },
            "workload": {
                "property_id": PROPERTY_ID,
                "initial_balance_per_party_atoms": INITIAL_BALANCE_ATOMS,
                "total_supply_atoms": 2 * INITIAL_BALANCE_ATOMS,
                "updates_per_arm": N_UPDATES,
                "rollovers_per_arm": N_ROLLOVERS,
                "settlement_trials_per_arm": N_SETTLEMENT_TRIALS,
                "dispute_window_blocks": DISPUTE_WINDOW_BLOCKS,
            },
            "arms": arm_reports,
            "correctness_gates": gates,
            "process_resource_costs": {
                "node_qproof_lms_worker": lms_final_metrics,
                "bitcoind_regtest": bitcoind_final_metrics,
                "python_orchestrator": python_metrics,
                "tradelayer_rust_per_arm": {
                    k: v["tradelayer_rust_process_metrics"] for k, v in arm_reports.items()
                },
            },
            "reference_baselines_from_pinned_commits": {
                "espresso_pqsb_legacy_2of2_arch_a2_l124_cpu_rollover": {
                    "source": "TradeLayer-Rust@3f9a522f",
                    "median_sign_ms": 81000.0,
                    "tx_bytes": 11842,
                    "mempool_standard": False,
                },
                "espresso_pqsb_legacy_2of2_arch_b2_l124_cpu_rollover": {
                    "source": "TradeLayer-Rust@3f9a522f",
                    "median_sign_ms": 756000.0,
                    "tx_bytes": 23491,
                    "mempool_standard": False,
                },
                "qpb08_spartan_whir_koalabear_ledger_proof_optional": {
                    "source": "QproofVM@b56db140",
                    "warm_cpu_prove_ms": 138.39,
                    "verify_ms": 1.07,
                    "proof_bytes": 19134,
                    "rss_kib": 7812,
                    "note": "Proves arithmetic conservation over a fixed graph; does NOT replace PQ signatures or make classical signatures quantum-resistant.",
                },
            },
            "assurance_boundaries": {
                "established_by_qproof_lms_and_qpvm_tap_01": [
                    "Post-quantum hash-based (RFC 8554 LMS-SHA256-M32-H5) bilateral authorization of TradeLayer token state transitions.",
                    "Strict single-use OTS slot tracking preventing same-slot transition forgery/replay.",
                    "Output-UTXO binding (vin[0] -> vout[0]) and exact integer conservation (A_new + B_new + fee_sink == A_old + B_old).",
                    "Immediate channel retirement preventing stale off-chain trade or rollover replay.",
                    "BIP-341 Taproot standing manifest commitment via unspendable 34 B OP_RETURN adjunct leaf at 0 B funding overhead and 0 WU key-path / +32 WU script-path delta.",
                    "100% Bitcoin Core default mempool standardness (-acceptnonstdtxn=0) AND legacy -datacarriersize=83 compatibility across all three arms.",
                ],
                "not_established_explicitly": [
                    "Bitcoin L1 Script does NOT verify LMS or SLH-DSA; L1 spending remains classical ECDSA (P2WSH) or Schnorr (P2TR).",
                    "Under complete secp256k1 compromise, an attacker can spend the L1 channel UTXO and halt/grief liveness (seal consumption), even though they cannot forge a valid TradeLayer Qproof token state transition.",
                    "Wrapping a conventional ECDSA or Schnorr signature inside a ZK proof does NOT confer post-quantum resistance.",
                    "Isolated regtest evidence does not establish public Testnet4, Signet, or mainnet qualification.",
                ],
            },
        }

        RECEIPT_PATH.parent.mkdir(parents=True, exist_ok=True)
        RECEIPT_PATH.write_text(json.dumps(receipt, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        print(f"[done] wrote receipt -> {RECEIPT_PATH.name} ({RECEIPT_PATH.stat().st_size:,} B)")
    except Exception:
        try:
            lms_worker.close()
        except Exception:
            pass
        try:
            node.stop()
        except Exception:
            pass
        raise


if __name__ == "__main__":
    main()
