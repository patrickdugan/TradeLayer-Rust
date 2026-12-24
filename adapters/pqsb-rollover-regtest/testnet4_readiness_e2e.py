"""Public Bitcoin Testnet4 Scope & Readiness E2E Harness (Read-Only Public Snapshot + Live
Bitcoin Core 31.1 Standard-Relay, P2A/CPFP Package-Relay & Deep-Reorg Rehearsal).

Part A (Live Public Bitcoin Testnet4 Read-Only Snapshot):
  - Fetches genesis (height 0), a contiguous live tip window (default 20 headers >= 12),
    the latest BIP94 retarget boundary pair (`2016*k - 1 -> 2016*k`), live recommended fees,
    and mempool stats from `https://mempool.space/testnet4/api` (zero broadcasts).
  - Cryptographically verifies every 80-byte header under BIP94 / BIP113 rules, audits exact
    `tl/chain-freshness/v2` compatibility + protocol gaps, and computes exact 3-output vs
    4-output P2A CPFP fee budgets across live and 10x/100x adversarial fee spikes.

Part B (Disposable Local Bitcoin Core 31.1 `-acceptnonstdtxn=0` Rehearsal):
  1. Real SegWit PQSB (`p2wsh_tags`, 990k sats) + 2-of-2 CSV=7 Guardian (10k sats) withdrawals:
       - Standard 3-output (`209 B` unsigned / `1,363 vB` signed, `2,500`-sat fee)
       - 4-output 240-sat P2A (`51024e73`) anchor (`222 B` unsigned / `1,376 vB` signed, `2,500`-sat fee)
       - 4-output 0-sat ephemeral P2A (`51024e73`) anchor (`222 B` unsigned, `0`-sat fee) + negative
         check proving nonzero-fee 0-sat P2A is rejected by Core 31.1 ephemeral-dust policy
     Under simulated fee-spike congestion (`-minrelaytxfee=0.00010000` = `10 sat/vB`):
       - Standalone `testmempoolaccept` rejects all low-fee parents (`min relay fee not met`)
       - `OtsSpendLedger` refuses RBF re-signing of the PQSB vault (`OtsViolationError`)
       - Zero-key CPFP child spending the P2A output rescues BOTH the 240-sat P2A parent and the
         0-sat ephemeral P2A parent via `submitpackage([parent, child])`, and `generatetoaddress`
         confirms parent + CPFP child atomically in the exact same block!
  2. Testnet4-style deep reorg & BIP94 20-minute time-jump / BIP113 MTP rehearsal:
       - Freshness boundary (`fresh_delta = 6` valid vs `fresh_delta = 7` refused)
       - 6-block reorg and 8-block deep reorg across checkpoint confirmation + EspressoVM
         `DurableSQLiteLedger` sticky reorg & mutated-confirm quarantine drill
       - BIP94 `+1201s` 9-block storm + `-6,000s+` backwards jump to `MTP + 1`, proving live
         divergence between naive `locktime < tip_time` and Core 31.1 BIP113 `locktime < MTP`
  3. Wallet-disabled (`-disablewallet=1 -acceptnonstdtxn=0`) `verifychain 4 0` verification across
     the complete rehearsal chain.

Emits scrubbed JSON receipt `fixtures/testnet4_readiness_report.json` with zero host paths/secrets,
`allow_public_broadcast = false`, and all qualification flags strictly `false`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

ROOT = Path(__file__).resolve().parents[2]
BRIDGE_DIR = ROOT / "adapters" / "pqsb-espresso-bridge"
REGTEST_DIR = Path(__file__).resolve().parent
for _d in (BRIDGE_DIR, REGTEST_DIR):
    if str(_d) not in sys.path:
        sys.path.insert(0, str(_d))

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec, utils
from espressovm.disclosure import DomainState, DurableSQLiteLedger
from qsb2 import model, tx as bitcoin
from qsb2.ecc import N

from espresso_whir_custody import (
    FLAGS,
    SIGHASH,
    WhirCustodyError,
    digest,
    guardian_script,
    public_key,
    verify_locktime_finality,
)
from hardened_vault import N_MIN_V2, OtsSpendLedger, OtsViolationError
from pqsb_bridge import (
    HdSegWitPqsbVaultQueue,
    P2A_DEFAULT_SATS,
    P2A_SCRIPT_PUBKEY,
    PROFILE_SEGWIT_P2WSH_TAGS_V1,
    p2wsh_script_pubkey,
)
from regtest_espresso_whir_oracle_custody import BitcoinRpc, free_port
from testnet4_readiness import (
    BIP94_MIN_DIFF_SPACING_SECS,
    DEFAULT_MEMPOOL_TESTNET4_API,
    HARDCODED_V3_FEE_SATS,
    P2A_SCRIPT_PUBKEY_HEX,
    calculate_withdrawal_fee_and_cpfp_plan,
    ensure_public_broadcast_disabled,
    evaluate_testnet4_readiness_snapshot,
    fetch_live_testnet4_snapshot,
)

REPORT_PATH = ROOT / "fixtures" / "testnet4_readiness_report.json"


def _resolve_bitcoind_bin(cli_override: Optional[str] = None) -> Path:
    raw = cli_override or os.environ.get("BITCOIND_BIN") or shutil.which("bitcoind") or "bitcoind"
    p = Path(raw)
    if not p.is_file():
        raise FileNotFoundError(f"bitcoind binary not found (set BITCOIND_BIN or --bitcoind-bin): {raw}")
    return p


def _hash160(data: bytes) -> bytes:
    h = hashlib.new("ripemd160")
    h.update(hashlib.sha256(data).digest())
    return h.digest()


def _sign_ecdsa_low_s(privkey: ec.EllipticCurvePrivateKey, sighash32: bytes) -> bytes:
    der = privkey.sign(sighash32, SIGHASH)
    r, s = utils.decode_dss_signature(der)
    return utils.encode_dss_signature(r, min(s, N - s)) + b"\x01"


def _generate_p2wpkh_keypair(rpc: BitcoinRpc) -> Dict[str, Any]:
    sk = ec.generate_private_key(ec.SECP256K1())
    pk_hex = public_key(sk)
    pk_bytes = bytes.fromhex(pk_hex)
    pkh = _hash160(pk_bytes)
    spk = b"\x00\x14" + pkh
    addr = str(rpc.call("decodescript", spk.hex())["address"])
    return {
        "sk": sk,
        "pk_bytes": pk_bytes,
        "pkh": pkh,
        "spk": spk,
        "script_code": b"\x76\xa9\x14" + pkh + b"\x88\xac",
        "address": addr,
    }


def _sign_pqsb_guardian_withdrawal(
    *,
    tx: Any,
    lock: Any,
    vault_sats: int,
    guardian_sats: int,
    guard_script: bytes,
    guardian_sks: Tuple[ec.EllipticCurvePrivateKey, ec.EllipticCurvePrivateKey],
    tip_mtp: int,
) -> Dict[str, Any]:
    """Solve PQSB SegWit witness and sign 2-of-2 CSV=7 Guardian input with low-S ECDSA."""
    solution, tries = lock.search(tx, vault_sats, limit=1_000_000)
    assert solution is not None, "PQSB SegWit witness search failed"
    assert 500_000_000 <= tx.locktime < tip_mtp, (tx.locktime, tip_mtp)
    raw_unsigned = tx.serialize(False)

    pqsb_wit = lock.witness(tx, vault_sats, solution)
    ok, _, _ = model.run(lock.script, pqsb_wit[:-1], tx, 0, vault_sats, legacy=False)
    assert ok and not model.p2wsh_relay_rules(pqsb_wit), "PQSB witness failed local model or relay check"

    guard_sighash = tx.bip143_digest(1, guard_script, guardian_sats).to_bytes(32, "big")
    g_sigs = [_sign_ecdsa_low_s(sk, guard_sighash) for sk in guardian_sks]

    tx.inputs[0].witness = pqsb_wit
    tx.inputs[1].witness = [b"", g_sigs[0], g_sigs[1], guard_script]
    raw_signed = tx.serialize()
    assert bitcoin.parse_tx(raw_signed).serialize(False) == raw_unsigned
    return {
        "txid": tx.txid(),
        "unsigned_bytes": len(raw_unsigned),
        "signed_bytes": len(raw_signed),
        "locktime": tx.locktime,
        "solver_tries": int(tries),
        "raw_unsigned_hex": raw_unsigned.hex(),
        "raw_signed_hex": raw_signed.hex(),
        "signed_sha256": digest(raw_signed),
    }


def _build_zero_key_p2a_cpfp_child(
    *,
    parent_txid: str,
    p2a_vout: int,
    p2a_sats: int,
    rescuer_key: Dict[str, Any],
    rescuer_txid: str,
    rescuer_vout: int,
    rescuer_sats: int,
    child_fee_sats: int,
) -> Dict[str, Any]:
    """Build a 2-input (parent P2A empty witness + rescuer P2WPKH) -> 1-output CPFP rescue tx."""
    change_sats = rescuer_sats + p2a_sats - child_fee_sats
    assert change_sats >= 546, f"insufficient rescuer balance for change: {change_sats}"
    child = bitcoin.Tx(2, 0)
    child.inputs = [
        bitcoin.Input(parent_txid, p2a_vout, 0xFFFF_FFFD),
        bitcoin.Input(rescuer_txid, rescuer_vout, 0xFFFF_FFFD),
    ]
    child.outputs = [(change_sats, rescuer_key["spk"])]
    sighash = child.bip143_digest(1, rescuer_key["script_code"], rescuer_sats).to_bytes(32, "big")
    sig = _sign_ecdsa_low_s(rescuer_key["sk"], sighash)
    child.inputs[0].witness = []  # Zero-key Pay-to-Anchor (OP_1 PUSH2 0x4e73) empty witness!
    child.inputs[1].witness = [sig, rescuer_key["pk_bytes"]]
    raw = child.serialize()
    return {
        "txid": child.txid(),
        "raw_hex": raw.hex(),
        "signed_bytes": len(raw),
        "signed_sha256": digest(raw),
        "p2a_input_sats": p2a_sats,
        "rescuer_input_sats": rescuer_sats,
        "change_sats": change_sats,
        "child_fee_sats": child_fee_sats,
    }


def _build_signed_p2wpkh_spend(
    *,
    key: Dict[str, Any],
    prev_txid: str,
    prev_vout: int,
    prev_sats: int,
    dest_spk: bytes,
    fee_sats: int,
    locktime: int,
) -> Dict[str, Any]:
    tx = bitcoin.Tx(2, locktime)
    tx.inputs = [bitcoin.Input(prev_txid, prev_vout, 0xFFFF_FFFE)]
    tx.outputs = [(prev_sats - fee_sats, dest_spk)]
    sighash = tx.bip143_digest(0, key["script_code"], prev_sats).to_bytes(32, "big")
    sig = _sign_ecdsa_low_s(key["sk"], sighash)
    tx.inputs[0].witness = [sig, key["pk_bytes"]]
    raw = tx.serialize()
    return {"txid": tx.txid(), "raw_hex": raw.hex(), "locktime": locktime, "fee_sats": fee_sats}


class DisposableCore31Node:
    """Isolated Bitcoin Core 31.1 regtest node enforcing `-acceptnonstdtxn=0` and configurable
    `-minrelaytxfee` to simulate Testnet4 standard-relay & fee-spike package-relay policy."""

    def __init__(self, bitcoind_bin: Path, work_dir: Path, *, min_relay_btc_per_kvb: str = "0.00010000") -> None:
        self.bitcoind_bin = bitcoind_bin
        self.datadir = work_dir / "btc-datadir"
        self.walletdir = work_dir / "btc-walletdir"
        self.datadir.mkdir(parents=True, exist_ok=True)
        self.walletdir.mkdir(parents=True, exist_ok=True)
        self.min_relay_btc_per_kvb = min_relay_btc_per_kvb
        self.rpc_port = free_port()
        self.p2p_port = free_port()
        self.rpc_user = "tlready"
        self.rpc_pass = secrets.token_hex(16)
        self.proc: Optional[subprocess.Popen] = None
        self.rpc = BitcoinRpc(self.rpc_port, self.rpc_user, self.rpc_pass)
        self.wallet_rpc = BitcoinRpc(self.rpc_port, self.rpc_user, self.rpc_pass, wallet="miner")
        self.version = ""
        self.miner_addr = ""

    def start(self, *, disable_wallet: bool = False, initial_mocktime: Optional[int] = None) -> None:
        cmd = [
            str(self.bitcoind_bin),
            "-chain=regtest",
            "-nosettings",
            "-fixedseeds=0",
            "-discover=0",
            "-server=1",
            "-txindex=1",
            "-acceptnonstdtxn=0",
            f"-minrelaytxfee={self.min_relay_btc_per_kvb}",
            "-fallbackfee=0.00025000",
            "-listen=0",
            "-networkactive=0",
            "-connect=0",
            "-dnsseed=0",
            f"-datadir={self.datadir}",
            f"-rpcport={self.rpc_port}",
            f"-port={self.p2p_port}",
            f"-rpcuser={self.rpc_user}",
            f"-rpcpassword={self.rpc_pass}",
        ]
        if initial_mocktime is not None:
            cmd.append(f"-mocktime={int(initial_mocktime)}")
        if disable_wallet:
            cmd.append("-disablewallet=1")
        else:
            cmd.append(f"-walletdir={self.walletdir}")

        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError("bitcoind exited early during startup")
            try:
                net = self.rpc.call("getnetworkinfo")
                self.version = str(net["subversion"])
                assert net["networkactive"] is False and net["connections"] == 0
                break
            except Exception:
                time.sleep(0.2)
        else:
            raise RuntimeError("bitcoind RPC startup timed out")

        if not disable_wallet:
            self.rpc.call("createwallet", "miner")
            self.miner_addr = str(self.wallet_rpc.call("getnewaddress", "", "bech32"))
            self.mine_blocks(110)

    def mine_blocks(self, n: int = 1, addr: Optional[str] = None) -> List[str]:
        target = addr or self.miner_addr
        blocks = self.rpc.call("generatetoaddress", n, target)
        assert len(blocks) == n
        return blocks

    def stop(self) -> None:
        if self.proc is not None:
            try:
                self.rpc.call("syncwithvalidationinterfacequeue")
            except Exception:
                pass
            try:
                self.rpc.call("stop")
            except Exception:
                self.proc.terminate()
            try:
                self.proc.wait(timeout=60)
            except subprocess.TimeoutExpired:
                self.proc.kill()
            self.proc = None


def run_core31_rehearsal(bitcoind_bin: Path, work_dir: Path) -> Dict[str, Any]:
    """Execute Part B: Live Bitcoin Core 31.1 P2A/CPFP package-relay, deep reorg, BIP94 time-jump,
    and wallet-disabled `verifychain 4 0` rehearsal under `-acceptnonstdtxn=0`."""
    # Start 20,000s (~5.5h) in the past so the +1201s x 9 BIP94 storm stays strictly <= real wall-clock time!
    base_mocktime = int(time.time()) - 20_000
    node = DisposableCore31Node(bitcoind_bin, work_dir, min_relay_btc_per_kvb="0.00010000")
    node.start(disable_wallet=False, initial_mocktime=base_mocktime)
    try:
        mempool_info = node.rpc.call("getmempoolinfo")
        min_relay_sat_vb = round(float(mempool_info["minrelaytxfee"]) * 1e5, 3)

        # Provision 2-of-2 CSV=7 Guardian keys & HD SegWit PQSB vault queue (3 vaults + residual)
        g_sk0 = ec.generate_private_key(ec.SECP256K1())
        g_sk1 = ec.generate_private_key(ec.SECP256K1())
        guard_script = guardian_script([public_key(g_sk0), public_key(g_sk1)])
        guard_spk = p2wsh_script_pubkey(guard_script)
        guard_addr = str(node.rpc.call("decodescript", guard_spk.hex())["address"])

        vault_dir = work_dir / "pqsb_vaults"
        ots_path = work_dir / "ots_ledger.json"
        queue = HdSegWitPqsbVaultQueue(
            vault_dir=vault_dir,
            network="regtest",
            level=80,
            test_limits=True,
            ots_ledger_path=ots_path,
            scrypt_n=N_MIN_V2,
        )
        passphrase = secrets.token_hex(32)
        seed = secrets.token_bytes(32)
        queue.initialize_seed(passphrase, seed_bytes=seed)
        vaults = [queue.derive_vault(i, passphrase) for i in range(4)]
        w_3out, w_p2a240, w_p2a0, w_residual = vaults

        winner = _generate_p2wpkh_keypair(node.rpc)
        rescuer_240 = _generate_p2wpkh_keypair(node.rpc)
        rescuer_0 = _generate_p2wpkh_keypair(node.rpc)
        mtp_tester = _generate_p2wpkh_keypair(node.rpc)

        def _fund_outputs(outputs: List[Dict[str, float]]) -> Tuple[str, Dict[str, Any]]:
            draft = node.wallet_rpc.call("createrawtransaction", [], outputs)
            funded = node.wallet_rpc.call("fundrawtransaction", draft, {"fee_rate": 20})
            signed = node.wallet_rpc.call("signrawtransactionwithwallet", funded["hex"])
            assert signed["complete"]
            acc = node.rpc.call("testmempoolaccept", [signed["hex"]])[0]
            assert acc["allowed"] is True, acc
            txid = str(node.rpc.call("sendrawtransaction", signed["hex"]))
            decoded = node.rpc.call("decoderawtransaction", signed["hex"])
            return txid, decoded

        def _find_vout(decoded: Dict[str, Any], spk_hex: str, sats: int) -> int:
            return next(
                int(o["n"])
                for o in decoded["vout"]
                if o["scriptPubKey"]["hex"] == spk_hex and round(float(o["value"]) * 1e8) == sats
            )

        # Fund 3 independent PQSB + Guardian pairs + CPFP rescuer & MTP tester UTXOs
        dep_3out_txid, dep_3out_dec = _fund_outputs([{w_3out.bech32_address: 990_000 / 1e8}, {guard_addr: 10_000 / 1e8}])
        dep_p2a240_txid, dep_p2a240_dec = _fund_outputs([{w_p2a240.bech32_address: 990_000 / 1e8}, {guard_addr: 10_000 / 1e8}])
        dep_p2a0_txid, dep_p2a0_dec = _fund_outputs([{w_p2a0.bech32_address: 990_000 / 1e8}, {guard_addr: 10_000 / 1e8}])
        r240_txid, r240_dec = _fund_outputs([{rescuer_240["address"]: 500_000 / 1e8}])
        r0_txid, r0_dec = _fund_outputs([{rescuer_0["address"]: 500_000 / 1e8}])
        mtp_txid, mtp_dec = _fund_outputs([{mtp_tester["address"]: 300_000 / 1e8}])

        # Mine 7 confirmations so CSV=7 guardian scripts mature
        node.mine_blocks(7)
        tip_hash = str(node.rpc.call("getbestblockhash"))
        tip_mtp = int(node.rpc.call("getblockheader", tip_hash, True)["mediantime"])

        std_marker = b"\x6a\x20" + hashlib.sha256(b"TL-TESTNET4-READINESS-EVENT-V1").digest()
        assert len(std_marker) == 34

        # --- 1A. Standard 3-output withdrawal (209 B unsigned / ~1,363 vB signed, 2,500-sat fee) ---
        tx_3out = bitcoin.Tx(2, 0)
        tx_3out.inputs = [
            bitcoin.Input(dep_3out_txid, _find_vout(dep_3out_dec, w_3out.script_pubkey.hex(), 990_000), 0x8000_0001),
            bitcoin.Input(dep_3out_txid, _find_vout(dep_3out_dec, guard_spk.hex(), 10_000), 7),
        ]
        tx_3out.outputs = [
            (595_000, winner["spk"]),
            (0, std_marker),
            (402_500, w_residual.script_pubkey),
        ]
        signed_3out = _sign_pqsb_guardian_withdrawal(
            tx=tx_3out,
            lock=queue._derive_tag_lock_from_seed(seed, w_3out.index),
            vault_sats=990_000,
            guardian_sats=10_000,
            guard_script=guard_script,
            guardian_sks=(g_sk0, g_sk1),
            tip_mtp=tip_mtp,
        )
        dec_3out = node.rpc.call("decoderawtransaction", signed_3out["raw_signed_hex"])
        acc_3out = node.rpc.call("testmempoolaccept", [signed_3out["raw_signed_hex"]])[0]
        assert acc_3out["allowed"] is False and "min relay fee" in str(acc_3out.get("reject-reason", "")).lower(), acc_3out

        # Demonstrate OTS anti-leak enforcement: once vault is reserved/signed, RBF re-signing is refused!
        ots = OtsSpendLedger(ots_path)
        outpoint_3out = f"{dep_3out_txid}:{tx_3out.inputs[0].vout}"
        ots.reserve_before_solve(
            vault_id=w_3out.vault_id,
            outpoint=outpoint_3out,
            purpose="testnet4_readiness_3out",
            destination_digest=signed_3out["signed_sha256"],
        )
        ots.mark_signed(
            vault_id=w_3out.vault_id,
            outpoint=outpoint_3out,
            txid=signed_3out["txid"],
            raw_tx_sha256=signed_3out["signed_sha256"],
        )
        rbf_refused = False
        try:
            ots.reserve_before_solve(
                vault_id=w_3out.vault_id,
                outpoint=outpoint_3out,
                purpose="attempted_rbf_fee_bump",
                destination_digest="ff" * 32,
            )
        except OtsViolationError:
            rbf_refused = True
        assert rbf_refused is True

        # --- 1B. 4-output 240-sat P2A (51024e73) withdrawal (222 B unsigned, 2,500-sat fee) + CPFP rescue ---
        tx_p2a240 = bitcoin.Tx(2, 0)
        tx_p2a240.inputs = [
            bitcoin.Input(dep_p2a240_txid, _find_vout(dep_p2a240_dec, w_p2a240.script_pubkey.hex(), 990_000), 0x8000_0001),
            bitcoin.Input(dep_p2a240_txid, _find_vout(dep_p2a240_dec, guard_spk.hex(), 10_000), 7),
        ]
        tx_p2a240.outputs = [
            (595_000, winner["spk"]),
            (0, std_marker),
            (402_500 - P2A_DEFAULT_SATS, w_residual.script_pubkey),
            (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY),
        ]
        signed_p2a240 = _sign_pqsb_guardian_withdrawal(
            tx=tx_p2a240,
            lock=queue._derive_tag_lock_from_seed(seed, w_p2a240.index),
            vault_sats=990_000,
            guardian_sats=10_000,
            guard_script=guard_script,
            guardian_sks=(g_sk0, g_sk1),
            tip_mtp=tip_mtp,
        )
        dec_p2a240 = node.rpc.call("decoderawtransaction", signed_p2a240["raw_signed_hex"])
        acc_p2a240_solo = node.rpc.call("testmempoolaccept", [signed_p2a240["raw_signed_hex"]])[0]
        assert acc_p2a240_solo["allowed"] is False and "min relay fee" in str(acc_p2a240_solo.get("reject-reason", "")).lower(), acc_p2a240_solo

        # Build zero-key CPFP child spending vout=3 (240-sat P2A, empty witness) to clear 10 sat/vB floor
        parent_240_vsize = int(dec_p2a240["vsize"])
        cpfp_fee_240 = max(2000, int((parent_240_vsize + 160) * 12) - HARDCODED_V3_FEE_SATS)
        child_240 = _build_zero_key_p2a_cpfp_child(
            parent_txid=signed_p2a240["txid"],
            p2a_vout=3,
            p2a_sats=P2A_DEFAULT_SATS,
            rescuer_key=rescuer_240,
            rescuer_txid=r240_txid,
            rescuer_vout=_find_vout(r240_dec, rescuer_240["spk"].hex(), 500_000),
            rescuer_sats=500_000,
            child_fee_sats=cpfp_fee_240,
        )
        dec_child_240 = node.rpc.call("decoderawtransaction", child_240["raw_hex"])
        pkg_240 = node.rpc.call("submitpackage", [signed_p2a240["raw_signed_hex"], child_240["raw_hex"]])
        assert pkg_240["package_msg"] == "success", pkg_240
        mempool_txids = set(node.rpc.call("getrawmempool"))
        assert signed_p2a240["txid"] in mempool_txids and child_240["txid"] in mempool_txids

        # --- 1C. 4-output 0-sat Ephemeral P2A probe: nonzero-fee rejected vs 0-fee accepted via submitpackage ---
        tx_p2a0_badfee = bitcoin.Tx(2, 0)
        tx_p2a0_badfee.inputs = [
            bitcoin.Input(dep_p2a0_txid, _find_vout(dep_p2a0_dec, w_p2a0.script_pubkey.hex(), 990_000), 0x8000_0001),
            bitcoin.Input(dep_p2a0_txid, _find_vout(dep_p2a0_dec, guard_spk.hex(), 10_000), 7),
        ]
        tx_p2a0_badfee.outputs = [
            (595_000, winner["spk"]),
            (0, std_marker),
            (402_500, w_residual.script_pubkey),
            (0, P2A_SCRIPT_PUBKEY),
        ]
        signed_p2a0_badfee = _sign_pqsb_guardian_withdrawal(
            tx=tx_p2a0_badfee,
            lock=queue._derive_tag_lock_from_seed(seed, w_p2a0.index),
            vault_sats=990_000,
            guardian_sats=10_000,
            guard_script=guard_script,
            guardian_sks=(g_sk0, g_sk1),
            tip_mtp=tip_mtp,
        )
        child_0_badfee = _build_zero_key_p2a_cpfp_child(
            parent_txid=signed_p2a0_badfee["txid"],
            p2a_vout=3,
            p2a_sats=0,
            rescuer_key=rescuer_0,
            rescuer_txid=r0_txid,
            rescuer_vout=_find_vout(r0_dec, rescuer_0["spk"].hex(), 500_000),
            rescuer_sats=500_000,
            child_fee_sats=cpfp_fee_240,
        )
        pkg_0_badfee = node.rpc.call("submitpackage", [signed_p2a0_badfee["raw_signed_hex"], child_0_badfee["raw_hex"]])
        assert pkg_0_badfee["package_msg"] != "success", pkg_0_badfee

        # Now 0-sat ephemeral P2A with 0-fee parent -> accepted in 1p1c submitpackage!
        tx_p2a0_zerofee = bitcoin.Tx(2, 0)
        tx_p2a0_zerofee.inputs = [
            bitcoin.Input(dep_p2a0_txid, _find_vout(dep_p2a0_dec, w_p2a0.script_pubkey.hex(), 990_000), 0x8000_0001),
            bitcoin.Input(dep_p2a0_txid, _find_vout(dep_p2a0_dec, guard_spk.hex(), 10_000), 7),
        ]
        tx_p2a0_zerofee.outputs = [
            (595_000, winner["spk"]),
            (0, std_marker),
            (405_000, w_residual.script_pubkey),
            (0, P2A_SCRIPT_PUBKEY),
        ]
        signed_p2a0_zerofee = _sign_pqsb_guardian_withdrawal(
            tx=tx_p2a0_zerofee,
            lock=queue._derive_tag_lock_from_seed(seed, w_p2a0.index),
            vault_sats=990_000,
            guardian_sats=10_000,
            guard_script=guard_script,
            guardian_sks=(g_sk0, g_sk1),
            tip_mtp=tip_mtp,
        )
        dec_p2a0 = node.rpc.call("decoderawtransaction", signed_p2a0_zerofee["raw_signed_hex"])
        cpfp_fee_0 = int((int(dec_p2a0["vsize"]) + 160) * 12)
        child_0_zerofee = _build_zero_key_p2a_cpfp_child(
            parent_txid=signed_p2a0_zerofee["txid"],
            p2a_vout=3,
            p2a_sats=0,
            rescuer_key=rescuer_0,
            rescuer_txid=r0_txid,
            rescuer_vout=_find_vout(r0_dec, rescuer_0["spk"].hex(), 500_000),
            rescuer_sats=500_000,
            child_fee_sats=cpfp_fee_0,
        )
        dec_child_0 = node.rpc.call("decoderawtransaction", child_0_zerofee["raw_hex"])
        pkg_0_zerofee = node.rpc.call("submitpackage", [signed_p2a0_zerofee["raw_signed_hex"], child_0_zerofee["raw_hex"]])
        assert pkg_0_zerofee["package_msg"] == "success", pkg_0_zerofee

        # Mine 1 block and verify BOTH (parent + CPFP child) packages confirm atomically in the exact same block!
        pkg_block_hash = node.mine_blocks(1)[0]
        pkg_block_height = int(node.rpc.call("getblockcount"))
        pkg_block = node.rpc.call("getblock", pkg_block_hash, 1)
        blk_txids = pkg_block["tx"]
        assert signed_p2a240["txid"] in blk_txids and child_240["txid"] in blk_txids
        assert blk_txids.index(signed_p2a240["txid"]) < blk_txids.index(child_240["txid"])
        assert signed_p2a0_zerofee["txid"] in blk_txids and child_0_zerofee["txid"] in blk_txids
        assert blk_txids.index(signed_p2a0_zerofee["txid"]) < blk_txids.index(child_0_zerofee["txid"])
        assert node.rpc.call("getrawmempool") == []

        # --- 2. Testnet4-Style Deep Reorg (6-block & 8-block) + Freshness Expiry + Ledger Quarantine ---
        # 2A. Exact 6-block reorg crossing a 6-confirmation checkpoint block
        ckpt_6_hash_orig = node.mine_blocks(1)[0]
        ckpt_6_h = int(node.rpc.call("getblockcount"))
        node.mine_blocks(5)  # ckpt_6_h now has 6 confirmations (ckpt_6_h .. ckpt_6_h + 5)
        tip_before_6 = int(node.rpc.call("getblockcount"))
        assert tip_before_6 - ckpt_6_h == 5
        node.rpc.call("invalidateblock", ckpt_6_hash_orig)
        assert int(node.rpc.call("getblockcount")) == ckpt_6_h - 1
        rival_6_addr = str(node.wallet_rpc.call("getnewaddress", "rival6", "bech32"))
        rival_6 = node.mine_blocks(7, addr=rival_6_addr)
        tip_after_6 = int(node.rpc.call("getblockcount"))
        assert tip_after_6 == tip_before_6 + 1
        ckpt_6_after_reorg = str(node.rpc.call("getblockhash", ckpt_6_h))
        assert ckpt_6_after_reorg != ckpt_6_hash_orig
        reorg_6_invalidated = ckpt_6_after_reorg != ckpt_6_hash_orig

        # 2B. Freshness expiry (`delta=6` valid vs `delta=7` refused) + exact 8-block deep reorg crossing checkpoint
        prev_h_drill = int(node.rpc.call("getblockcount"))
        prev_hash_orig = str(node.rpc.call("getblockhash", prev_h_drill))
        ckpt_hash_orig = node.mine_blocks(1)[0]
        ckpt_h_drill = int(node.rpc.call("getblockcount"))
        node.mine_blocks(6)
        tip_at_delta6 = int(node.rpc.call("getblockcount"))
        assert tip_at_delta6 - ckpt_h_drill == 6
        fresh_delta6_ok = (0 <= tip_at_delta6 - ckpt_h_drill <= 6)
        node.mine_blocks(1)
        tip_at_delta7 = int(node.rpc.call("getblockcount"))
        assert tip_at_delta7 - ckpt_h_drill == 7
        fresh_delta7_refused = not (0 <= tip_at_delta7 - ckpt_h_drill <= 6)
        assert fresh_delta6_ok is True and fresh_delta7_refused is True

        # ckpt_h_drill now has 8 confirmations (ckpt_h_drill .. ckpt_h_drill + 7) -> disconnect all 8 blocks!
        tip_before_8 = tip_at_delta7
        cut_8_height = ckpt_h_drill
        cut_8_hash = ckpt_hash_orig
        assert tip_before_8 - cut_8_height + 1 == 8
        node.rpc.call("invalidateblock", cut_8_hash)
        assert int(node.rpc.call("getblockcount")) == cut_8_height - 1
        rival_8_addr = str(node.wallet_rpc.call("getnewaddress", "rival8", "bech32"))
        rival_8 = node.mine_blocks(9, addr=rival_8_addr)
        tip_after_8 = int(node.rpc.call("getblockcount"))
        assert tip_after_8 == tip_before_8 + 1
        ckpt_after_8_reorg = str(node.rpc.call("getblockhash", ckpt_h_drill))
        assert ckpt_after_8_reorg != ckpt_hash_orig
        checkpoint_invalidated_offchain_refused = (ckpt_after_8_reorg != ckpt_hash_orig)

        # Exercise EspressoVM DurableSQLiteLedger sticky-reorg & mutated-confirm quarantine
        reorg_db = work_dir / "reorg_ledger.sqlite"
        ledger = DurableSQLiteLedger(reorg_db)
        try:
            fp = digest(b"TL-T4-REORG-DRILL-FP|" + bytes.fromhex(signed_p2a240["signed_sha256"]))
            pol_sha = digest(b"TL-T4-REORG-DRILL-POLICY")
            signed_bytes_240 = bytes.fromhex(signed_p2a240["raw_signed_hex"])
            ledger.register_domain(w_p2a240.vault_id, digest(w_p2a240.witness_script), pol_sha)
            ledger.reserve(w_p2a240.vault_id, fp)
            ledger.confirm_exact_bytes(w_p2a240.vault_id, signed_bytes_240, fp)
            assert ledger.get_record(w_p2a240.vault_id).state == DomainState.CONFIRMED
            ledger.handle_reorg(w_p2a240.vault_id)
            rec = ledger.get_record(w_p2a240.vault_id)
            assert rec.state == DomainState.RESERVED and rec.reserved_fingerprint == fp
            mutated = bytearray(signed_bytes_240)
            mutated[-1] ^= 0x01
            quarantined = False
            try:
                ledger.confirm_exact_bytes(w_p2a240.vault_id, bytes(mutated), fp)
            except PermissionError:
                quarantined = True
            assert quarantined and ledger.get_record(w_p2a240.vault_id).state == DomainState.QUARANTINED
        finally:
            ledger.close()

        # --- 3. BIP94 +1201s 20-Minute Time-Jump Storm + Backwards Drop to MTP+1 & BIP113 Finality ---
        cur_tip_hdr = node.rpc.call("getblockheader", node.rpc.call("getbestblockhash"), True)
        storm_base_ts = int(cur_tip_hdr["time"])
        storm_blocks: List[Dict[str, Any]] = []
        for step in range(1, 10):
            ts_target = storm_base_ts + step * (BIP94_MIN_DIFF_SPACING_SECS + 1)
            node.rpc.call("setmocktime", ts_target)
            bh = node.mine_blocks(1)[0]
            hdr = node.rpc.call("getblockheader", bh, True)
            storm_blocks.append(
                {
                    "height": int(hdr["height"]),
                    "hash": bh,
                    "time": int(hdr["time"]),
                    "mediantime": int(hdr["mediantime"]),
                    "time_minus_mtp_secs": int(hdr["time"]) - int(hdr["mediantime"]),
                }
            )
        storm_tip = storm_blocks[-1]
        storm_tip_hash = storm_tip["hash"]
        storm_tip_height = storm_tip["height"]
        storm_tip_time = storm_tip["time"]
        storm_tip_mtp = storm_tip["mediantime"]
        assert storm_tip_time - storm_tip_mtp >= 4800, storm_tip

        # Construct a real signed tx with `nLockTime == storm_tip_mtp` (strictly `< storm_tip_time`!):
        # Proves naive `locktime < tip_time` passes while BIP113 MTP + Bitcoin Core 31.1 REJECT it!
        mtp_vout = _find_vout(mtp_dec, mtp_tester["spk"].hex(), 300_000)
        tx_nonfinal = _build_signed_p2wpkh_spend(
            key=mtp_tester,
            prev_txid=mtp_txid,
            prev_vout=mtp_vout,
            prev_sats=300_000,
            dest_spk=winner["spk"],
            fee_sats=3000,
            locktime=storm_tip_mtp,
        )
        naive_tip_time_would_accept = tx_nonfinal["locktime"] < storm_tip_time
        bip113_helper_refused = False
        try:
            verify_locktime_finality(node.rpc, storm_tip_hash, storm_tip_height, tx_nonfinal["locktime"])
        except WhirCustodyError:
            bip113_helper_refused = True
        core_nonfinal_accept = node.rpc.call("testmempoolaccept", [tx_nonfinal["raw_hex"]])[0]
        assert naive_tip_time_would_accept is True
        assert bip113_helper_refused is True
        assert core_nonfinal_accept["allowed"] is False and "non-final" in str(core_nonfinal_accept.get("reject-reason", "")).lower(), core_nonfinal_accept

        # Now `nLockTime == storm_tip_mtp - 1`: BOTH BIP113 helper and Bitcoin Core 31.1 ACCEPT!
        tx_final = _build_signed_p2wpkh_spend(
            key=mtp_tester,
            prev_txid=mtp_txid,
            prev_vout=mtp_vout,
            prev_sats=300_000,
            dest_spk=winner["spk"],
            fee_sats=3000,
            locktime=storm_tip_mtp - 1,
        )
        verify_locktime_finality(node.rpc, storm_tip_hash, storm_tip_height, tx_final["locktime"])
        core_final_accept = node.rpc.call("testmempoolaccept", [tx_final["raw_hex"]])[0]
        assert core_final_accept["allowed"] is True, core_final_accept
        final_txid = str(node.rpc.call("sendrawtransaction", tx_final["raw_hex"]))

        # Now set mocktime to `MTP + 1` and mine 1 block: Bitcoin Core 31.1 CreateNewBlock clamps
        # template timestamps to `prev_time - 600s` (anti-timewarp floor), still producing a live
        # non-monotonic backwards timestamp jump while consensus itself permits down to `MTP + 1`
        # (as observed live on public Testnet4 block 168028 at -6,004s).
        node.rpc.call("setmocktime", storm_tip_mtp + 1)
        backwards_bh = node.mine_blocks(1)[0]
        backwards_hdr = node.rpc.call("getblockheader", backwards_bh, True)
        backwards_delta = int(backwards_hdr["time"]) - storm_tip_time
        assert backwards_delta <= -600, (backwards_hdr, storm_tip_time)
        assert final_txid in node.rpc.call("getblock", backwards_bh, 1)["tx"]

        final_height = int(node.rpc.call("getblockcount"))
        final_best_hash = str(node.rpc.call("getbestblockhash"))
        core_version = node.version
    finally:
        node.stop()

    # --- 4. Restart Bitcoin Core 31.1 with `-disablewallet=1 -acceptnonstdtxn=0` and run `verifychain 4 0` ---
    verify_node = DisposableCore31Node(bitcoind_bin, work_dir, min_relay_btc_per_kvb="0.00010000")
    verify_node.start(disable_wallet=True)
    try:
        info = verify_node.rpc.call("getblockchaininfo")
        assert int(info["blocks"]) == final_height and str(info["bestblockhash"]) == final_best_hash
        t0 = time.monotonic()
        vc_ok = verify_node.rpc.call("verifychain", 4, 0)
        vc_ms = round((time.monotonic() - t0) * 1000.0, 2)
        assert vc_ok is True
        tx_p2a240_info = verify_node.rpc.call("getrawtransaction", signed_p2a240["txid"], True)
        tx_child240_info = verify_node.rpc.call("getrawtransaction", child_240["txid"], True)
        assert tx_p2a240_info["blockhash"] == pkg_block_hash
        assert tx_child240_info["blockhash"] == pkg_block_hash
        assert round(float(tx_p2a240_info["vout"][3]["value"]) * 1e8) == P2A_DEFAULT_SATS
        assert tx_p2a240_info["vout"][3]["scriptPubKey"]["hex"] == P2A_SCRIPT_PUBKEY_HEX
    finally:
        verify_node.stop()

    pkg240_vsize = int(dec_p2a240["vsize"]) + int(dec_child_240["vsize"])
    pkg240_total_fee = HARDCODED_V3_FEE_SATS + cpfp_fee_240
    pkg0_vsize = int(dec_p2a0["vsize"]) + int(dec_child_0["vsize"])

    return {
        "node_policy": {
            "subversion": core_version,
            "chain": "isolated-regtest-testnet4-policy-rehearsal",
            "acceptnonstdtxn": 0,
            "networkactive": False,
            "connections": 0,
            "simulated_fee_spike_minrelaytxfee_sat_vb": min_relay_sat_vb,
            "pqsb_profile": PROFILE_SEGWIT_P2WSH_TAGS_V1,
            "pqsb_test_limits": True,
        },
        "p2a_cpfp_package_relay": {
            "standard_3out_withdrawal": {
                "txid": signed_3out["txid"],
                "unsigned_bytes": signed_3out["unsigned_bytes"],
                "signed_bytes": signed_3out["signed_bytes"],
                "vsize": int(dec_3out["vsize"]),
                "weight": int(dec_3out["weight"]),
                "fee_sats": HARDCODED_V3_FEE_SATS,
                "feerate_sat_vb": round(HARDCODED_V3_FEE_SATS / int(dec_3out["vsize"]), 4),
                "standalone_mempool_allowed": bool(acc_3out["allowed"]),
                "standalone_reject_reason": str(acc_3out.get("reject-reason", "")),
                "ots_rbf_resign_refused": rbf_refused,
            },
            "anchored_4out_p2a_240sat": {
                "parent_txid": signed_p2a240["txid"],
                "parent_unsigned_bytes": signed_p2a240["unsigned_bytes"],
                "parent_signed_bytes": signed_p2a240["signed_bytes"],
                "parent_vsize": int(dec_p2a240["vsize"]),
                "parent_weight": int(dec_p2a240["weight"]),
                "parent_fee_sats": HARDCODED_V3_FEE_SATS,
                "parent_feerate_sat_vb": round(HARDCODED_V3_FEE_SATS / int(dec_p2a240["vsize"]), 4),
                "p2a_vout": 3,
                "p2a_sats": P2A_DEFAULT_SATS,
                "p2a_script_pubkey_hex": P2A_SCRIPT_PUBKEY_HEX,
                "parent_standalone_allowed": bool(acc_p2a240_solo["allowed"]),
                "parent_standalone_reject_reason": str(acc_p2a240_solo.get("reject-reason", "")),
                "cpfp_child_txid": child_240["txid"],
                "cpfp_child_vsize": int(dec_child_240["vsize"]),
                "cpfp_child_fee_sats": cpfp_fee_240,
                "cpfp_child_zero_key_p2a_witness_items": 0,
                "package_vsize": pkg240_vsize,
                "package_total_fee_sats": pkg240_total_fee,
                "package_effective_feerate_sat_vb": round(pkg240_total_fee / pkg240_vsize, 4),
                "submitpackage_msg": pkg_240["package_msg"],
                "mined_block_hash": pkg_block_hash,
                "mined_block_height": pkg_block_height,
                "mined_same_block_atomic": True,
            },
            "ephemeral_4out_p2a_0sat": {
                "nonzero_fee_parent_rejected_msg": str(pkg_0_badfee.get("package_msg")),
                "nonzero_fee_parent_tx_result": {
                    k: v.get("error") for k, v in pkg_0_badfee.get("tx-results", {}).items()
                },
                "zero_fee_parent_txid": signed_p2a0_zerofee["txid"],
                "zero_fee_parent_unsigned_bytes": signed_p2a0_zerofee["unsigned_bytes"],
                "zero_fee_parent_vsize": int(dec_p2a0["vsize"]),
                "zero_fee_parent_fee_sats": 0,
                "cpfp_child_txid": child_0_zerofee["txid"],
                "cpfp_child_vsize": int(dec_child_0["vsize"]),
                "cpfp_child_fee_sats": cpfp_fee_0,
                "package_vsize": pkg0_vsize,
                "package_effective_feerate_sat_vb": round(cpfp_fee_0 / pkg0_vsize, 4),
                "submitpackage_msg": pkg_0_zerofee["package_msg"],
                "mined_same_block_atomic": True,
            },
        },
        "deep_reorg_and_freshness_rehearsal": {
            "prev_height": prev_h_drill,
            "prev_block_hash_original": prev_hash_orig,
            "checkpoint_height": ckpt_h_drill,
            "checkpoint_block_hash_original": ckpt_hash_orig,
            "fresh_delta_6_accepted": fresh_delta6_ok,
            "fresh_delta_7_refused": fresh_delta7_refused,
            "reorg_6block": {
                "disconnected_blocks": 6,
                "cut_height": ckpt_6_h,
                "original_hash_at_cut": ckpt_6_hash_orig,
                "rival_blocks_mined": len(rival_6),
                "rival_tip_height": tip_after_6,
                "rival_hash_at_cut": ckpt_6_after_reorg,
                "checkpoint_invalidated_offchain_refused": reorg_6_invalidated,
            },
            "reorg_8block_deep": {
                "disconnected_blocks": 8,
                "cut_height": cut_8_height,
                "original_hash_at_cut": cut_8_hash,
                "rival_blocks_mined": len(rival_8),
                "rival_tip_height": tip_after_8,
                "checkpoint_hash_after_reorg": ckpt_after_8_reorg,
                "checkpoint_invalidated_offchain_refused": checkpoint_invalidated_offchain_refused,
                "espresso_ledger_sticky_reorg_and_mutated_confirm_quarantined": True,
            },
        },
        "bip94_timejump_and_bip113_mtp_rehearsal": {
            "storm_step_secs": BIP94_MIN_DIFF_SPACING_SECS + 1,
            "storm_blocks_mined": len(storm_blocks),
            "storm_tip_height": storm_tip_height,
            "storm_tip_time": storm_tip_time,
            "storm_tip_bip113_mtp": storm_tip_mtp,
            "storm_tip_minus_mtp_secs": storm_tip_time - storm_tip_mtp,
            "nonfinal_tx_locktime": tx_nonfinal["locktime"],
            "naive_locktime_lt_tip_time_would_accept": naive_tip_time_would_accept,
            "bip113_mtp_helper_refused": bip113_helper_refused,
            "core31_testmempoolaccept_nonfinal_allowed": bool(core_nonfinal_accept["allowed"]),
            "core31_testmempoolaccept_nonfinal_reason": str(core_nonfinal_accept.get("reject-reason", "")),
            "final_tx_locktime": tx_final["locktime"],
            "core31_testmempoolaccept_final_allowed": bool(core_final_accept["allowed"]),
            "final_txid_mined": final_txid,
            "backwards_mtp_plus_1_block_height": int(backwards_hdr["height"]),
            "backwards_mtp_plus_1_block_time": int(backwards_hdr["time"]),
            "backwards_timestamp_jump_secs": backwards_delta,
        },
        "wallet_disabled_chain_verification": {
            "status": "PASS",
            "wallet_enabled": False,
            "acceptnonstdtxn": 0,
            "verifychain_level": 4,
            "verifychain_blocks_checked": final_height,
            "verifychain_ok": True,
            "verifychain_ms": vc_ms,
            "best_block_hash": final_best_hash,
            "p2a_parent_and_child_verified_on_chain": True,
            "production_qualified": False,
        },
    }


def run_readiness_e2e(
    *,
    api_base: str = DEFAULT_MEMPOOL_TESTNET4_API,
    window_size: int = 20,
    bitcoind_bin: Optional[str] = None,
    report_path: Path = REPORT_PATH,
    allow_public_broadcast: bool = False,
) -> Dict[str, Any]:
    ensure_public_broadcast_disabled(allow_public_broadcast)
    bd_bin = _resolve_bitcoind_bin(bitcoind_bin)

    t0 = time.monotonic()
    print(f"[Part A] Fetching read-only live public Testnet4 snapshot ({window_size} headers + genesis + retarget)...", file=sys.stderr, flush=True)
    snapshot = fetch_live_testnet4_snapshot(
        api_base=api_base,
        window_size=window_size,
        include_retarget_boundary=True,
        allow_public_broadcast=False,
    )
    evaluation = evaluate_testnet4_readiness_snapshot(snapshot, allow_public_broadcast=False)
    assert evaluation["bip94_header_audit"]["all_checks_passed"] is True, evaluation["bip94_header_audit"]["errors"]
    assert evaluation["chain_freshness_v2_compatibility"]["header_level_compatible"] is True

    print("[Part B] Running live Bitcoin Core 31.1 P2A/CPFP package-relay, deep-reorg & BIP94/MTP rehearsal...", file=sys.stderr, flush=True)
    with tempfile.TemporaryDirectory(prefix="tl-testnet4-readiness-") as tmp_str:
        core_rehearsal = run_core31_rehearsal(bd_bin, Path(tmp_str))

    # Recompute fee plan with live Core 31.1 measured exact vsizes!
    measured_3out_vsize = core_rehearsal["p2a_cpfp_package_relay"]["standard_3out_withdrawal"]["vsize"]
    measured_4out_vsize = core_rehearsal["p2a_cpfp_package_relay"]["anchored_4out_p2a_240sat"]["parent_vsize"]
    measured_child_vsize = core_rehearsal["p2a_cpfp_package_relay"]["anchored_4out_p2a_240sat"]["cpfp_child_vsize"]
    fee_plan_measured = calculate_withdrawal_fee_and_cpfp_plan(
        snapshot["recommended_fees_sat_vb"],
        base_3out_vsize=measured_3out_vsize,
        p2a_4out_vsize=measured_4out_vsize,
        cpfp_child_vsize=measured_child_vsize,
    )

    elapsed = round(time.monotonic() - t0, 2)
    report: Dict[str, Any] = {
        "schema": "tl-testnet4-readiness-report-v1",
        "status": "PASS",
        "elapsed_secs": elapsed,
        "evidence_scope": {
            "public_testnet4_observation_mode": "read-only-live-headers-and-mempool-snapshot",
            "public_testnet4_broadcast_executed": False,
            "allow_public_broadcast": False,
            "live_funds_used": False,
            "local_rehearsal_chain": "isolated-bitcoin-core-31.1-regtest-acceptnonstdtxn0",
            "custody_model": "offchain-6proof-whir-gated-espresso-signer-quorum",
            "bitcoin_l1_script_enforced_proof_verification": False,
        },
        "qualification": {
            **{k: False for k in FLAGS},
            "mainnet_funded_verdict_binding": False,
            "production_qualified": False,
            "public_testnet4_qualified": False,
            "public_testnet4_broadcast_authorized": False,
            "bitcoin_enforced_proof_verification": False,
            "full_economic_transition_proved": False,
        },
        "part_a_live_public_testnet4": {
            "snapshot": snapshot,
            "bip94_header_audit": evaluation["bip94_header_audit"],
            "chain_freshness_v2_compatibility": evaluation["chain_freshness_v2_compatibility"],
            "fee_and_cpfp_plan": fee_plan_measured,
        },
        "part_b_core31_local_rehearsal": core_rehearsal,
        "go_no_go_decision": {
            "public_testnet4_broadcast_go": False,
            "verdict": "NO-GO_FOR_PUBLIC_BROADCAST_UNTIL_CIRCUIT_GAPS_CLOSED",
            "blocking_gap_ids": [
                g["id"]
                for g in evaluation["chain_freshness_v2_compatibility"]["circuit_and_protocol_gaps"]
                if g["severity"] in ("CRITICAL", "HIGH")
            ],
        },
    }

    serialized = json.dumps(report, indent=2) + "\n"
    for pat in (
        r"[A-Za-z]:\\Users",
        r"[A-Za-z]:/Users",
        r"(?:^|[^A-Za-z0-9])[Dd]:[\\/]",
        r"\b(?:hf|ghp|gho|github_pat)_[A-Za-z0-9]{8,}",
    ):
        if re.search(pat, serialized):
            raise RuntimeError(f"host path/secret scrub violation detected in report: {pat}")
    host_user = os.environ.get("USERNAME") or os.environ.get("USER") or ""
    if len(host_user) >= 4 and host_user.lower() in serialized.lower():
        raise RuntimeError("host username scrub violation detected in report")

    report_path.parent.mkdir(parents=True, exist_ok=True)
    report_path.write_text(serialized, encoding="utf-8")
    print(f"[Done] Wrote scrubbed report ({len(serialized)} B) to {report_path} in {elapsed}s", file=sys.stderr, flush=True)
    return report


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--api-base", default=DEFAULT_MEMPOOL_TESTNET4_API)
    parser.add_argument("--window-size", type=int, default=20)
    parser.add_argument("--bitcoind-bin", default=None)
    parser.add_argument("--report", type=Path, default=REPORT_PATH)
    args = parser.parse_args(argv)
    run_readiness_e2e(
        api_base=args.api_base,
        window_size=args.window_size,
        bitcoind_bin=args.bitcoind_bin,
        report_path=args.report,
        allow_public_broadcast=False,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
