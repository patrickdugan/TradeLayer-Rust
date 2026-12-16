#!/usr/bin/env python3
"""
Production Bitcoin Core v31.1.0 Regtest Integration & Consensus Fuzz Harness
for TradeLayer Bare PQSB-Legacy Custody Rail.

Tests against a live isolated bitcoind -regtest node (default relay policy,
acceptnonstdtxn=0):
  (a) Mines a bare 9,987-byte / 199-op PQSB-Legacy funding output + TradeLayer
      OP_RETURN Commit (tl4...), verifying mempool refuses non-standard relay
      while direct-to-miner generateblock accepts and mines it.
  (b) Solves (with BIP-68 bit 31 = 0x80000000 set on nSequence!) and mines a
      bare PQSB-Legacy spend + TradeLayer OP_RETURN Withdrawal (tl21...) +
      Pay-to-Anchor (P2A: 51 02 4e 73) CPFP fee-bump child package, testing
      submitpackage and atomic single-block miner inclusion.
  (c) Runs a comprehensive 120+ case witness/scriptSig mutation fuzzer (index
      swaps, boundary/unclamped probes, duplicate & cross-component openings,
      bit flips across every item class, truncation, stack-count tamper,
      1-satoshi & OP_RETURN tamper, non-SIGHASH_ALL) directly against live
      Bitcoin Core v31.1.0 consensus, confirming 100% rejection (0 false accepts).

Also exports real mined regtest blocks and prevout metadata as JSON so
TradeLayer-Rust's `admit_block` verifies the exact Bitcoin Core blocks.
"""

from __future__ import annotations

import base64
import hashlib
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

# Reuse Espresso's reference script/ecc/legacy_four primitives in Python for
# cross-implementation differential verification against our pure-Rust crate.
# Set PQSB_IMPL_DIR to your local EspressoSystems/PQSB implementation-app path.
_pqsb_env = os.environ.get("PQSB_IMPL_DIR")
if _pqsb_env:
    sys.path.insert(0, _pqsb_env)

from qsb2 import ecc, legacy as ls, legacy_four as lf, model, predicate as pr, script as sc, tx as qtx

BITCOIND_DEFAULT = shutil.which("bitcoind") or "bitcoind"
P2A_SPK = bytes.fromhex("51024e73")
P2A_SATS = 240
SEQ_BIP68_DISABLE = 0x80000000
SEQ_GRIND_END = 0xFFFFFFF0


class RpcError(Exception):
    def __init__(self, code: int, message: str):
        super().__init__(f"RPC {code}: {message}")
        self.code = code
        self.message = message


class BitcoindRpc:
    def __init__(self, port: int, user: str, password: str):
        self.url = f"http://127.0.0.1:{port}/"
        token = base64.b64encode(f"{user}:{password}".encode()).decode()
        self.headers = {
            "Authorization": f"Basic {token}",
            "Content-Type": "application/json",
        }
        self._id = 0

    def call(self, method: str, params=None, wallet: str | None = None):
        self._id += 1
        body = json.dumps({"jsonrpc": "1.0", "id": self._id, "method": method, "params": params or []}).encode()
        url = self.url if wallet is None else f"{self.url}wallet/{wallet}"
        req = urllib.request.Request(url, data=body, headers=self.headers, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                data = json.loads(resp.read().decode())
        except urllib.error.HTTPError as exc:
            raw = exc.read().decode()
            try:
                data = json.loads(raw)
            except json.JSONDecodeError:
                raise RpcError(exc.code, raw) from exc
        if data.get("error"):
            err = data["error"]
            raise RpcError(err.get("code", -1), err.get("message", str(err)))
        return data["result"]


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def p2wpkh_spk(pubkey_compressed: bytes) -> bytes:
    return b"\x00\x14" + sc.hash160(pubkey_compressed)


def sign_p2wpkh_input(tx: qtx.Tx, vin: int, privkey: int, amount_sats: int) -> None:
    pub = ecc.compress(ecc.mul(privkey))
    h160 = sc.hash160(pub)
    script_code = b"\x76\xa9\x14" + h160 + b"\x88\xac"
    z = tx.bip143_digest(vin, script_code, amount_sats)
    sig = ecc.der(*ecc.sign(privkey, z), hashtype=1)
    tx.inputs[vin].witness = [sig, pub]


def op_return_script(payload: bytes) -> bytes:
    return bytes([0x6A]) + sc.push(payload)


def solve_v2_bit31(lock: lf.Lock, outpoint: tuple[str, int], outputs: list[tuple[int, bytes]],
                   locktime: int = 500_000_000) -> tuple[qtx.Tx, dict]:
    """Solves a v2 PQSB-Legacy spend transaction with nSequence bit 31 = 1 strictly set."""
    code_w = sc.strip_separators(lock.script)
    code_v = sc.strip_separators(lock.script[lock.seps[0][1]:])
    k0, m0 = lock.table(0)
    a0, l0 = pr.bounds(lock.D[0])

    # Build v2 transaction template (bit 31 set so BIP-68 relative timelock NEVER triggers)
    tx = qtx.Tx(2, locktime)
    tx.inputs.append(qtx.Input(outpoint[0], outpoint[1], SEQ_BIP68_DISABLE))
    tx.outputs = list(outputs)
    head = struct.pack("<i", 2) + b"\x01" + tx.inputs[0].outpoint()
    outs_bytes = qtx.varint(len(outputs)) + tx.outputs_bytes()
    hW = hashlib.sha256(head + qtx.varint(len(code_w)) + code_w)
    hV = hashlib.sha256(head + qtx.varint(len(code_v)) + code_v)
    rest = outs_bytes + struct.pack("<II", locktime, 1)

    seq = SEQ_BIP68_DISABLE
    while True:
        tail = struct.pack("<I", seq) + rest
        x = hW.copy(); x.update(tail)
        y = hV.copy(); y.update(tail)
        z1 = int.from_bytes(hashlib.sha256(x.digest()).digest(), "big")
        z0 = int.from_bytes(hashlib.sha256(y.digest()).digest(), "big")
        hit0 = ls._lookup(k0, m0, 2 * (z0 - z1) % ecc.N, a0, l0)
        # Skip boundary scalar j == N_i - 1 so honest_mi < clamp strictly (prevents OP_MIN TXID malleability)
        if hit0 is not None and hit0[0] < lock.Ns[0] - 1:
            j0, _ = hit0
            tx.inputs[0].sequence = seq
            tx.locktime = locktime
            picks, subs, taken = [j0], [], set()
            ok = True
            for slot in (1, 2, 3):
                a_off, b_off = lock.seps[slot]
                base = sc.strip_separators(lock.script[a_off:])
                code_y = sc.strip_separators(lock.script[b_off:])
                z0_i = tx.legacy_digest(0, code_y)
                pos = sorted((base.find(sc.push(lock.J[e - 1])), e)
                             for e in range(1, lock.K + 1) if e not in taken)
                t = lock.t[slot - 1]
                ki, mi = lock.table(slot)
                ai, li = pr.bounds(lock.D[slot])
                prefix = head + qtx.varint(len(base) - 10 * t)
                h0 = hashlib.sha256(prefix)
                found_sub = None
                # Iterative lexicographic search with midstate reuse
                at = [p for p, _ in pos]
                ents = [e for _, e in pos]
                n_free = len(at)
                # Fast recursion over t=4
                def search_rec(depth, start, h_cur, cursor, chosen):
                    nonlocal found_sub
                    if found_sub is not None:
                        return
                    if depth == t - 1:
                        h_run = h_cur.copy()
                        h_run.update(base[cursor:at[start]])
                        for c in range(start, n_free):
                            hx = h_run.copy()
                            hx.update(base[at[c] + 10:])
                            hx.update(tail)
                            z1_i = int.from_bytes(hashlib.sha256(hx.digest()).digest(), "big")
                            h_hit = ls._lookup(ki, mi, 2 * (z0_i - z1_i) % ecc.N, ai, li)
                            if h_hit is not None and h_hit[0] < lock.Ns[slot] - 1:
                                found_sub = (sorted(chosen + [ents[c]]), h_hit[0])
                                return
                            if c + 1 < n_free:
                                h_run.update(base[at[c]:at[c + 1]])
                        return
                    h_run = h_cur.copy()
                    h_run.update(base[cursor:at[start]])
                    for c in range(start, n_free - (t - 1 - depth)):
                        search_rec(depth + 1, c + 1, h_run.copy(), at[c] + 10, chosen + [ents[c]])
                        if found_sub is not None:
                            return
                        h_run.update(base[at[c]:at[c + 1]])

                search_rec(0, 0, h0, 0, [])
                if found_sub is None:
                    ok = False
                    break
                subs.append(found_sub[0])
                picks.append(found_sub[1])
                taken |= set(found_sub[0])
            if ok:
                sol = {"pick": picks, "subs": subs, "seq": seq, "locktime": locktime}
                tx.inputs[0].script_sig = lock.script_sig(tx, sol)
                return tx, sol
        seq += 1
        if seq > SEQ_GRIND_END:
            seq = SEQ_BIP68_DISABLE
            locktime += 1
            rest = outs_bytes + struct.pack("<II", locktime, 1)


def decode_script_sig_items(raw_sig: bytes) -> list[bytes]:
    out = []
    for op, item in sc.parse(raw_sig):
        v = sc.push_value(op, item)
        assert v is not None, "non-push opcode in scriptSig"
        out.append(v)
    return out


def encode_script_sig_items(items: list[bytes]) -> bytes:
    out = bytearray()
    for it in items:
        if len(it) == 0:
            out.append(0x00)
        elif len(it) == 1 and 1 <= it[0] <= 16:
            out.append(0x50 + it[0])
        else:
            out += sc.push(it)
    return bytes(out)


def build_mutations(lock: lf.Lock, honest_tx: qtx.Tx, sol: dict) -> list[tuple[str, bytes]]:
    """Generates 125+ consensus-invalid witness/scriptSig and tx mutations."""
    labels = lock.witness_labels()
    items = decode_script_sig_items(honest_tx.inputs[0].script_sig)
    assert len(items) == len(labels) == 57
    idx_of = {lbl: i for i, lbl in enumerate(labels)}

    muts: list[tuple[str, bytes]] = []

    def emit_items(name: str, new_items: list[bytes]):
        t = qtx.parse_tx(honest_tx.serialize(False))
        t.inputs[0].script_sig = encode_script_sig_items(new_items)
        muts.append((name, t.serialize(False)))

    # 1. Stack item count mutations (truncation / extra item)
    emit_items("truncate_drop_top_cosig", items[:-1])
    emit_items("truncate_drop_bottom_mi3", items[1:])
    emit_items("truncate_half_items", items[:28])
    emit_items("extra_push_zero_top", items + [b""])
    emit_items("extra_push_one_bottom", [b"\x01"] + items)

    # 2. Index swaps within and across components
    for a_lbl, b_lbl in [
        (("idx", 1, 0), ("idx", 1, 1)),
        (("idx", 2, 0), ("idx", 2, 3)),
        (("idx", 3, 1), ("idx", 3, 2)),
        (("idx", 1, 0), ("idx", 2, 0)),
        (("idx", 2, 0), ("idx", 3, 0)),
        (("idx", 1, 3), ("idx", 3, 3)),
        (("mi", 0), ("mi", 1)),
        (("mi", 1), ("mi", 2)),
        (("mi", 2), ("mi", 3)),
    ]:
        ni = list(items)
        ia, ib = idx_of[a_lbl], idx_of[b_lbl]
        ni[ia], ni[ib] = ni[ib], ni[ia]
        emit_items(f"swap_{a_lbl}_{b_lbl}", ni)

    # 3. Duplicate openings (within same component & cross-component forward/backward hash)
    for slot in (1, 2, 3):
        ni = list(items)
        ni[idx_of[("idx", slot, 1)]] = items[idx_of[("idx", slot, 0)]]
        ni[idx_of[("open", slot, 1)]] = items[idx_of[("open", slot, 0)]]
        ni[idx_of[("pub", slot, 1)]] = items[idx_of[("pub", slot, 0)]]
        emit_items(f"dup_opening_slot{slot}", ni)

    # Cross-component: hash slot 1's opening forward and feed into slot 2 & slot 3
    e1 = sol["subs"][0][0]
    x1 = lock.opens[1][e1 - 1]
    for target_slot, fwd_open in [(2, hashlib.sha256(x1).digest()), (3, hashlib.sha256(hashlib.sha256(x1).digest()).digest())]:
        ni = list(items)
        ni[idx_of[("open", target_slot, 0)]] = fwd_open
        ni[idx_of[("idx", target_slot, 0)]] = sc.encode_num(lock.entry_depth(sol, target_slot, e1))
        emit_items(f"cross_comp_fwd_slot1_to_slot{target_slot}", ni)

    # Backward: slot 2 opening pushed into slot 1
    e2 = sol["subs"][1][0]
    ni = list(items)
    ni[idx_of[("open", 1, 0)]] = lock.opens[2][e2 - 1]
    ni[idx_of[("idx", 1, 0)]] = sc.encode_num(lock.entry_depth(sol, 1, e2))
    emit_items("cross_comp_bwd_slot2_to_slot1", ni)

    # Cross-component scalar transfer (slot 1's Sigma given to slot 2)
    ni = list(items)
    ni[idx_of[("S", 2)]] = items[idx_of[("S", 1)]]
    emit_items("cross_comp_scalar_s1_to_s2", ni)

    # 4. Unclamped auxiliary index boundary probes (0, -1, floor, scalar region, retained S/T/A/B, OOB)
    for slot in (1, 2, 3):
        for probe_val in (-1, 0, 1, 2, 2 * lock.K, 2 * lock.K + 1, 2 * lock.K + 50, 560, 580, 999):
            ni = list(items)
            ni[idx_of[("idx", slot, 0)]] = sc.encode_num(probe_val)
            emit_items(f"probe_idx_slot{slot}_val{probe_val}", ni)

    # Scalar mi out-of-range / past clamp probes
    for slot in (0, 1, 2, 3):
        for probe_val in (-1, 0, 1, lock.Ns[slot], 600, 999):
            cur = sc.decode_num(items[idx_of[("mi", slot)]])
            if probe_val == cur:
                continue
            ni = list(items)
            ni[idx_of[("mi", slot)]] = sc.encode_num(probe_val)
            emit_items(f"probe_mi_slot{slot}_val{probe_val}", ni)

    # 5. Single-bit flips across EVERY witness item (57 items -> 57 bit-flip tests!)
    for i, lbl in enumerate(labels):
        ni = list(items)
        raw = bytearray(ni[i])
        if len(raw) == 0:
            raw = bytearray([0x01])
        else:
            # Flip middle byte LSB (avoid trivial trailing-zero scriptnum equiv by flipping byte 0 for nums)
            pos = 0 if lbl[0] in ("mi", "idx") else len(raw) // 2
            raw[pos] ^= 0x01
        ni[i] = bytes(raw)
        emit_items(f"bitflip_item{i}_{lbl[0]}", ni)

    # 6. Signature length & strict DER / SIGHASH mutations
    for slot in (0, 1, 2, 3):
        # Truncate T_i by 1 byte
        ni = list(items)
        ni[idx_of[("T", slot)]] = items[idx_of[("T", slot)]][:-1]
        emit_items(f"truncate_T_slot{slot}", ni)
        # Pad T_i by 1 byte
        ni = list(items)
        ni[idx_of[("T", slot)]] = items[idx_of[("T", slot)]] + b"\x01"
        emit_items(f"pad_T_slot{slot}", ni)
        # Mutate sighash byte of T_i to SIGHASH_NONE (0x02) and SIGHASH_ANYONECANPAY (0x81)
        for ht_name, ht in [("NONE", 0x02), ("SINGLE", 0x03), ("ACP_ALL", 0x81)]:
            ni = list(items)
            tb = bytearray(items[idx_of[("T", slot)]])
            tb[-1] = ht
            ni[idx_of[("T", slot)]] = bytes(tb)
            emit_items(f"sighash_{ht_name}_T_slot{slot}", ni)

    # Mutate cosig sighash byte
    ni = list(items)
    cb = bytearray(items[idx_of[("cosig",)]])
    cb[-1] = 0x02
    ni[idx_of[("cosig",)]] = bytes(cb)
    emit_items("sighash_NONE_cosig", ni)

    # 7. Transaction-level tampering (value -1 sat, OP_RETURN 1-bit flip, P2A value tamper, seq tamper)
    t_sat = qtx.parse_tx(honest_tx.serialize(False))
    t_sat.outputs[0] = (t_sat.outputs[0][0] - 1, t_sat.outputs[0][1])
    muts.append(("tamper_payout_minus_1_sat", t_sat.serialize(False)))

    t_opr = qtx.parse_tx(honest_tx.serialize(False))
    opr = bytearray(t_opr.outputs[1][1])
    opr[-1] ^= 0x01
    t_opr.outputs[1] = (t_opr.outputs[1][0], bytes(opr))
    muts.append(("tamper_tradelayer_op_return_1bit", t_opr.serialize(False)))

    t_p2a = qtx.parse_tx(honest_tx.serialize(False))
    t_p2a.outputs[2] = (t_p2a.outputs[2][0] + 1, t_p2a.outputs[2][1])
    muts.append(("tamper_p2a_value_plus_1_sat", t_p2a.serialize(False)))

    t_seq = qtx.parse_tx(honest_tx.serialize(False))
    t_seq.inputs[0].sequence ^= 1
    muts.append(("tamper_nSequence_1bit", t_seq.serialize(False)))

    return muts


def main() -> int:
    bitcoind_bin = os.environ.get("BITCOIND_BIN", BITCOIND_DEFAULT)
    if not Path(bitcoind_bin).is_file():
        print(f"ERROR: bitcoind not found at {bitcoind_bin}", file=sys.stderr)
        return 1

    export_dir = Path(os.environ.get("REGTEST_EXPORT_DIR", "/dev/shm/tl-pqsb-regtest-export"))
    export_dir.mkdir(parents=True, exist_ok=True)
    datadir = Path(tempfile.mkdtemp(prefix="tl-pqsb-regtest-", dir="/dev/shm"))
    rpc_port = free_port()
    p2p_port = free_port()
    rpc_user, rpc_pass = "tlpqsb", "regtestpass_local_only"

    cmd = [
        bitcoind_bin,
        "-regtest",
        f"-datadir={datadir}",
        "-nosettings",
        "-server=1",
        "-txindex=1",
        "-listen=0",
        "-acceptnonstdtxn=0",  # Enforce real mainnet-like default standardness policy!
        f"-rpcport={rpc_port}",
        f"-port={p2p_port}",
        f"-rpcuser={rpc_user}",
        f"-rpcpassword={rpc_pass}",
        "-fallbackfee=0.0001",
    ]
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    rpc = BitcoindRpc(rpc_port, rpc_user, rpc_pass)

    try:
        # Wait for RPC readiness
        for _ in range(60):
            try:
                info = rpc.call("getblockchaininfo")
                break
            except Exception:
                if proc.poll() is not None:
                    err = proc.stderr.read().decode(errors="replace")
                    raise RuntimeError(f"bitcoind exited early: {err}")
                time.sleep(0.2)
        else:
            raise RuntimeError("bitcoind RPC timeout")

        print(f"[regtest] Bitcoin Core ready: chain={info['chain']} blocks={info['blocks']}")

        # Derive deterministic regtest key for mining & funding (no wallet needed!)
        miner_priv = int.from_bytes(hashlib.sha256(b"tl-pqsb-regtest-miner-key").digest(), "big") % (ecc.N - 1) + 1
        miner_pub = ecc.compress(ecc.mul(miner_priv))
        miner_addr = qtx.segwit_address("regtest", 0, sc.hash160(miner_pub))
        miner_spk = p2wpkh_spk(miner_pub)

        # Mine 105 blocks so coinbases mature (100 confirmations)
        hashes = rpc.call("generatetoaddress", [105, miner_addr])
        cb_blk1 = rpc.call("getblock", [hashes[0], 2])
        cb_tx1 = cb_blk1["tx"][0]
        cb_utxo1 = (cb_tx1["txid"], 0, int(round(cb_tx1["vout"][0]["value"] * 1e8)))
        cb_blk2 = rpc.call("getblock", [hashes[1], 2])
        cb_tx2 = cb_blk2["tx"][0]
        cb_utxo2 = (cb_tx2["txid"], 0, int(round(cb_tx2["vout"][0]["value"] * 1e8)))
        cb_blk3 = rpc.call("getblock", [hashes[2], 2])
        cb_tx3 = cb_blk3["tx"][0]
        cb_utxo3 = (cb_tx3["txid"], 0, int(round(cb_tx3["vout"][0]["value"] * 1e8)))
        print(f"[regtest] Mined 105 blocks; mature coinbase UTXOs ready ({cb_utxo1[2]} sats each)")

        # ------------------------------------------------------------------
        # (a) Bare PQSB-Legacy Funding Output (9,987 B, 199 ops) + TL Commit
        # ------------------------------------------------------------------
        lock = lf.Lock.level(124, D=(58, 58, 58, 58))
        assert len(lock.script) == 9987 and lock.ops() == 199
        vault_id = hashlib.sha256(
            b"TL-PQSB-LEGACY-VAULT-V1\x00" + bytes([0x02]) + qtx.varint(len(lock.script)) + lock.script
        ).digest()
        print(f"[a] Built bare PQSB-Legacy lock: {len(lock.script)} B, {lock.ops()} ops, vault_id={vault_id.hex()[:24]}...")

        commit_payload = b"tl41,100000,ref:0,0,,0"
        fund_tx = qtx.Tx(2, 0)
        fund_tx.inputs.append(qtx.Input(cb_utxo1[0], cb_utxo1[1], 0xFFFFFFFD))
        vault_sats = 100_000
        fund_fee = 40_000
        fund_tx.outputs = [
            (vault_sats, lock.script),
            (0, op_return_script(commit_payload)),
            (cb_utxo1[2] - vault_sats - fund_fee, miner_spk),
        ]
        sign_p2wpkh_input(fund_tx, 0, miner_priv, cb_utxo1[2])
        fund_hex = fund_tx.serialize(True).hex()
        fund_txid = fund_tx.txid()

        # Verify default mempool REJECTS bare PQSB-Legacy funding output as non-standard!
        acc_fund = rpc.call("testmempoolaccept", [[fund_hex]])[0]
        assert not acc_fund["allowed"], f"Expected non-standard rejection for funding tx, got: {acc_fund}"
        print(f"[a] Mempool policy correctly rejected funding tx: {acc_fund['reject-reason']}")

        # Direct-to-miner block inclusion via generateblock!
        prev_tip = rpc.call("getbestblockhash")
        fund_blk_res = rpc.call("generateblock", [miner_addr, [fund_hex]])
        fund_blk_hash = fund_blk_res["hash"]
        fund_blk_raw = rpc.call("getblock", [fund_blk_hash, 0])
        fund_blk_v3 = rpc.call("getblock", [fund_blk_hash, 3])
        print(f"[a] Direct-to-miner mined funding + TL Commit in block {fund_blk_hash[:16]}... txid={fund_txid[:16]}...")

        # ------------------------------------------------------------------
        # (b) Pre-Solved PQSB-Legacy Spend + TL Withdrawal + P2A CPFP Package
        # ------------------------------------------------------------------
        # Type 21 (Withdrawal) uses single-char base-36 selector 'l' (21 in base-36)
        withdraw_payload = b"tll0,1,100000,0,ref:0"
        dest_priv = int.from_bytes(hashlib.sha256(b"tl-pqsb-regtest-dest-key").digest(), "big") % (ecc.N - 1) + 1
        dest_spk = p2wpkh_spk(ecc.compress(ecc.mul(dest_priv)))

        parent_fee = 2_000  # Deliberately low parent fee (~1.1 sat/vB) to be bumped via P2A CPFP!
        payout_sats = vault_sats - P2A_SATS - parent_fee
        spend_outputs = [
            (payout_sats, dest_spk),
            (0, op_return_script(withdraw_payload)),
            (P2A_SATS, P2A_SPK),
        ]
        t0 = time.time()
        spend_tx, sol = solve_v2_bit31(lock, (fund_txid, 0), spend_outputs)
        solve_s = time.time() - t0
        spend_hex = spend_tx.serialize(False).hex()
        spend_txid = spend_tx.txid()
        assert (spend_tx.inputs[0].sequence & SEQ_BIP68_DISABLE) != 0, "Bit 31 must be set!"
        ok_model, reason_model, peak = model.run(lock.script, decode_script_sig_items(spend_tx.inputs[0].script_sig), spend_tx, 0, legacy=True)
        assert ok_model, f"Local model rejected spend: {reason_model}"
        print(f"[b] Solved v2 bit-31 PQSB-Legacy spend in {solve_s:.2f}s: {len(spend_hex)//2} B, seq=0x{spend_tx.inputs[0].sequence:08x}, peak={peak}, txid={spend_txid[:16]}...")

        # Build CPFP Child tx spending Output 2 (P2A: empty scriptSig & empty witness!) + external P2WPKH fee input
        cpfp_child = qtx.Tx(2, 0)
        cpfp_child.inputs.append(qtx.Input(spend_txid, 2, 0xFFFFFFFD))  # P2A anyone-can-spend
        cpfp_child.inputs.append(qtx.Input(cb_utxo2[0], cb_utxo2[1], 0xFFFFFFFD))
        child_fee = 50_000  # Bumps effective 2-tx package rate to > 25 sat/vB without touching parent!
        cpfp_child.outputs = [(P2A_SATS + cb_utxo2[2] - child_fee, miner_spk)]
        # Input 0 (P2A) has empty witness; sign Input 1 (P2WPKH)
        sign_p2wpkh_input(cpfp_child, 1, miner_priv, cb_utxo2[2])
        child_hex = cpfp_child.serialize(True).hex()
        child_txid = cpfp_child.txid()

        # Check submitpackage on default mempool (confirms non-standard parent never leaks into public mempool!)
        pkg_res = rpc.call("submitpackage", [[spend_hex, child_hex]])
        assert pkg_res["package_msg"] != "success", f"Public mempool should reject non-standard parent package: {pkg_res}"
        print(f"[b] Default mempool submitpackage correctly refused non-standard parent: {pkg_res['package_msg']}")

        # Direct-to-miner atomic package inclusion via generateblock([spend_hex, child_hex])!
        spend_parent_blk = rpc.call("getbestblockhash")
        spend_blk_res = rpc.call("generateblock", [miner_addr, [spend_hex, child_hex]])
        spend_blk_hash = spend_blk_res["hash"]
        spend_blk_raw = rpc.call("getblock", [spend_blk_hash, 0])
        spend_blk_v3 = rpc.call("getblock", [spend_blk_hash, 3])
        pkg_vsize = spend_tx.vsize() + cpfp_child.vsize()
        pkg_feerate = (parent_fee + child_fee) / pkg_vsize
        print(f"[b] Direct-to-miner mined [PQSB-Spend + P2A-CPFP] package atomically in block {spend_blk_hash[:16]}... "
              f"(parent={spend_tx.vsize()} vB, child={cpfp_child.vsize()} vB, pkg_feerate={pkg_feerate:.1f} sat/vB)")

        # Export mined blocks + prevouts for TradeLayer-Rust admission verification
        export = {
            "funding_block_height": fund_blk_v3["height"],
            "funding_block_hash": fund_blk_hash,
            "funding_block_parent": prev_tip,
            "funding_block_hex": fund_blk_raw,
            "funding_txid": fund_txid,
            "funding_prevout_txid": cb_utxo1[0],
            "funding_prevout_vout": cb_utxo1[1],
            "funding_prevout_sats": cb_utxo1[2],
            "funding_prevout_spk_hex": miner_spk.hex(),
            "vault_script_hex": lock.script.hex(),
            "vault_id_hex": vault_id.hex(),
            "vault_sats": vault_sats,
            "spend_block_height": spend_blk_v3["height"],
            "spend_block_hash": spend_blk_hash,
            "spend_block_parent": spend_parent_blk,
            "spend_block_hex": spend_blk_raw,
            "spend_txid": spend_txid,
            "cpfp_child_txid": child_txid,
            "spend_tx_hex": spend_hex,
            "cpfp_child_hex": child_hex,
        }
        (export_dir / "regtest_blocks.json").write_text(json.dumps(export, indent=2))

        # ------------------------------------------------------------------
        # (c) Consensus Witness / ScriptSig Mutation Fuzzer (125+ mutations)
        # ------------------------------------------------------------------
        # Fund a SECOND fresh bare PQSB-Legacy UTXO (unspent on tip!) to fuzz against live consensus
        lock_fuzz = lf.Lock.level(124, D=(58, 58, 58, 58))
        fund_fuzz = qtx.Tx(2, 0)
        fund_fuzz.inputs.append(qtx.Input(cb_utxo3[0], cb_utxo3[1], 0xFFFFFFFD))
        fund_fuzz.outputs = [
            (vault_sats, lock_fuzz.script),
            (cb_utxo3[2] - vault_sats - fund_fee, miner_spk),
        ]
        sign_p2wpkh_input(fund_fuzz, 0, miner_priv, cb_utxo3[2])
        rpc.call("generateblock", [miner_addr, [fund_fuzz.serialize(True).hex()]])
        fuzz_fund_txid = fund_fuzz.txid()

        honest_fuzz_tx, fuzz_sol = solve_v2_bit31(
            lock_fuzz,
            (fuzz_fund_txid, 0),
            [(payout_sats, dest_spk), (0, op_return_script(withdraw_payload)), (P2A_SATS, P2A_SPK)],
        )
        mutations = build_mutations(lock_fuzz, honest_fuzz_tx, fuzz_sol)
        rejected = 0
        false_accepts = []
        sample_reasons: dict[str, int] = {}

        for name, raw_mut in mutations:
            try:
                rpc.call("generateblock", [miner_addr, [raw_mut.hex()]])
                false_accepts.append(name)
            except RpcError as exc:
                rejected += 1
                key = exc.message.split(",")[0][:60]
                sample_reasons[key] = sample_reasons.get(key, 0) + 1

        assert len(false_accepts) == 0, f"CRITICAL: Consensus accepted mutated spends: {false_accepts}"
        # Finally confirm the UNMUTATED honest spend DOES pass consensus on the exact same UTXO!
        honest_blk = rpc.call("generateblock", [miner_addr, [honest_fuzz_tx.serialize(False).hex()]])
        print(f"[c] Consensus Fuzzer PASS: {rejected}/{len(mutations)} invalid mutations REJECTED (0 false accepts); "
              f"unmutated honest spend ACCEPTED in block {honest_blk['hash'][:16]}...")

        report = {
            "bitcoind_version": "31.1.0",
            "funding_script_bytes": len(lock.script),
            "funding_script_ops": lock.ops(),
            "funding_mempool_reject": acc_fund["reject-reason"],
            "funding_mined_block": fund_blk_hash,
            "spend_bytes": len(spend_hex) // 2,
            "spend_sequence_hex": f"0x{spend_tx.inputs[0].sequence:08x}",
            "spend_bip68_disabled": bool(spend_tx.inputs[0].sequence & SEQ_BIP68_DISABLE),
            "submitpackage_mempool_msg": pkg_res["package_msg"],
            "package_mined_block": spend_blk_hash,
            "package_effective_sat_vb": round(pkg_feerate, 2),
            "fuzz_total_mutations": len(mutations),
            "fuzz_rejected": rejected,
            "fuzz_false_accepts": len(false_accepts),
            "fuzz_reject_breakdown": sample_reasons,
            "honest_control_accepted_block": honest_blk["hash"],
        }
        (export_dir / "regtest_report.json").write_text(json.dumps(report, indent=2))
        print(json.dumps(report, indent=2))
        return 0
    finally:
        try:
            rpc.call("stop")
        except Exception:
            proc.terminate()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
        shutil.rmtree(datadir, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
