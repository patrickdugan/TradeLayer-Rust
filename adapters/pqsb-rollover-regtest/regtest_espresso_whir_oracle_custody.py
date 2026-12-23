"""Exercise the supported signer on isolated regtest or a private challenge-51 Signet."""
from __future__ import annotations

import base64
import argparse
import multiprocessing
import http.client
import json
import os
import secrets
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

ROOT = Path(__file__).resolve().parents[2]
BRIDGE_DIR = ROOT / "adapters" / "pqsb-espresso-bridge"
if str(BRIDGE_DIR) not in sys.path:
    sys.path.insert(0, str(BRIDGE_DIR))

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from espressovm.disclosure import DomainState, DurableSQLiteLedger
from qsb2 import tx as bitcoin

from espresso_whir_custody import (
    CpuVerifier, EspressoWhirCustodyController, FLAGS, GENESIS, PROFILE, VK_PIN, REL_ESPRESSO_RELEASE_V1_ID,
    ShzWhirClient, WhirCustodyError, WhirProofRejectedError, attested_message,
    compute_ordered_payout_vector_hash_v2, digest, funding_root, guardian_script, public_key,
    quorum_root, reconstruct, strict_json, verify_guardians, isolated_chain, replay_redemption,
    SIGNET_CONTEXT, SIGNET_GENESIS,
)
from hardened_vault import N_MIN_V2
from redemption_record import REDEMPTION_PIN, REL_REDEMPTION, redemption_record
from pqsb_bridge import (
    DirectMinerRelay, HdSegWitPqsbVaultQueue, P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY,
    PROFILE_SEGWIT_P2WSH_TAGS_V1, p2wsh_script_pubkey, pqsb_segwit_vault_id,
)

BITCOIND_BIN = Path(os.environ.get("BITCOIND_BIN") or shutil.which("bitcoind") or "bitcoind")
TL_BIN = Path(
    os.environ.get(
        "TRADELAYER_PQSB_BIN",
        str(
            ROOT
            / "target"
            / "debug"
            / ("tradelayer-pqsb-rollover.exe" if os.name == "nt" else "tradelayer-pqsb-rollover")
        ),
    )
)
SHZ_WHIR_PROVER_BIN = Path(os.environ.get("SHZ_WHIR_PROVER_BIN", ""))
SHZ_WHIR_VERIFIER_BIN = Path(os.environ.get("SHZ_WHIR_VERIFIER_BIN", ""))
REPORT_PATH = ROOT / "fixtures" / "espresso_whir_oracle_custody_report.json"
SIGNET_REPORT = ROOT / "fixtures" / "private_signet_whir_redemption.json"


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
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=180)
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


class IsolatedBitcoind:
    def __init__(self, signet_dir: Optional[Path]) -> None:
        self.chain = "signet" if signet_dir else "regtest"
        self.datadir = Path(tempfile.mkdtemp(prefix=f"tl-whir-{self.chain}-", dir=signet_dir))
        self.walletdir = tempfile.TemporaryDirectory(prefix="tl-disposable-wallet-")
        self.rpc_port = free_port()
        self.p2p_port = free_port()
        self.rpc_user = "tlwhir"
        self.rpc_pass = secrets.token_hex(16)
        self.proc: Optional[subprocess.Popen] = None
        self.rpc = BitcoinRpc(self.rpc_port, self.rpc_user, self.rpc_pass)
        self.wallet_rpc = BitcoinRpc(self.rpc_port, self.rpc_user, self.rpc_pass, wallet="miner")
        self.miner_addr = ""
        self.version = ""
        self.genesis_hash = ""

    def start(self) -> None:
        if not BITCOIND_BIN.is_file():
            raise FileNotFoundError(f"bitcoind not found at {BITCOIND_BIN}")
        cmd = [
            str(BITCOIND_BIN),
            "-chain=" + self.chain,
            "-nosettings",
            "-fixedseeds=0",
            "-discover=0",
            f"-walletdir={self.walletdir.name}",
            "-server=1",
            "-txindex=1",
            "-acceptnonstdtxn=0",
            "-listen=0",
            "-networkactive=0",
            "-connect=0",
            "-dnsseed=0",
            "-fallbackfee=0.0002",
            f"-datadir={self.datadir}",
            f"-rpcport={self.rpc_port}",
            f"-port={self.p2p_port}",
            f"-rpcuser={self.rpc_user}",
            f"-rpcpassword={self.rpc_pass}",
        ]
        if self.chain == "signet":
            cmd.append("-signetchallenge=51")
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.monotonic() + int(os.environ.get("TL_REGTEST_STARTUP_TIMEOUT", "180"))
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError("isolated bitcoind exited before RPC startup")
            try:
                info = self.rpc.call("getnetworkinfo")
                self.version = info["subversion"]
                break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("isolated bitcoind startup timed out")

        self.genesis_hash = isolated_chain(self.rpc, self.chain)
        if self.height() != 0:
            raise RuntimeError("fresh chain required")
        self.rpc.call("createwallet", "miner")
        self.miner_addr = self.wallet_rpc.call("getnewaddress", "", "bech32")
        for _ in range(11):
            self.mine_blocks(10)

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
                self.proc.wait(timeout=120)
            except subprocess.TimeoutExpired:
                self.proc.kill()
            self.proc = None
        self.walletdir.cleanup()
        if self.chain == "regtest":
            shutil.rmtree(self.datadir, ignore_errors=True)

    def height(self) -> int:
        return int(self.rpc.call("getblockcount"))

    def best_block_hash(self) -> str:
        return str(self.rpc.call("getbestblockhash"))

    def mine_blocks(self, n: int = 1) -> List[str]:
        blocks = self.wallet_rpc.call("generatetoaddress", n, self.miner_addr, 250_000_000)
        if len(blocks) != n:
            raise RuntimeError("incomplete test mining batch")
        return blocks

    def mine_withdrawal(self, raw):
        if self.chain != "signet" or isolated_chain(self.rpc, self.chain) != SIGNET_GENESIS:
            raise RuntimeError("private Signet required")
        tip = self.best_block_hash()
        for _ in range(128):
            # Core's generateblock has a bounded nonce search. A new coinbase
            # destination gives the next batch fresh work with identical withdrawal bytes.
            address = self.wallet_rpc.call("getnewaddress", "", "bech32")
            try:
                block = self.rpc.call("generateblock", address, [raw.hex()])["hash"]
            except RuntimeError as exc:
                if "Failed to make block" not in str(exc) or self.best_block_hash() != tip:
                    raise
                continue
            assert self.rpc.call("getblockheader", block)["previousblockhash"] == tip
            return block
        raise RuntimeError("private Signet block search exhausted")


class TradeLayerRustHarness:
    def __init__(self, binary: Path) -> None:
        if not binary.is_file():
            raise FileNotFoundError(f"tradelayer-pqsb-rollover binary not found at {binary}")
        self.proc = subprocess.Popen(
            [str(binary)],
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
            raise RuntimeError(f"tradelayer-pqsb-rollover exited unexpectedly: {err}")
        return json.loads(line)

    def close(self) -> None:
        if self.proc.stdin:
            self.proc.stdin.close()
        self.proc.wait(timeout=10)


def _new_p2wpkh_recipient(node: IsolatedBitcoind) -> Tuple[str, bytes]:
    addr = str(node.wallet_rpc.call("getnewaddress", "", "bech32"))
    info = node.rpc.call("validateaddress", addr)
    return addr, bytes.fromhex(info["scriptPubKey"])



ROLES = ("guardian0", "guardian1", "pqsb")


def worker(directory, rpc, pipe):
    """Private local directory and node connection fixed at process start."""
    rust = TradeLayerRustHarness(TL_BIN)
    verifier = CpuVerifier()
    try:
        policy = strict_json((directory / "policy.json").read_bytes())
        if policy["network"] == "signet":
            replay_redemption(policy, rpc, rust.call)
        pipe.send({"initialized": policy["role"]})
        while True:
            request = pipe.recv_bytes()
            if not request:
                return
            envelope = pipe.recv_bytes()
            transition = pipe.recv_bytes()
            signer = None

            def barrier(ready):
                pipe.send({"ready": ready})
                return strict_json(pipe.recv_bytes())

            try:
                signer = EspressoWhirCustodyController(directory, rpc, rust.call, verifier)
                result = signer.authorize_and_sign_settlement(request, envelope, barrier, transition=transition)
            except WhirProofRejectedError as exc:
                result = {"refused": f"WHIR exit {exc.exit_code}"}
            except WhirCustodyError as exc:
                result = {"refused": str(exc)}
            except Exception as exc:
                # No exception text containing private file paths or RPC details on the wire.
                result = {"refused": type(exc).__name__}
            pipe.send({**result, "releases": signer.releases if signer else 0})
    finally:
        verifier.close()
        rust.close()


def receive(pipe):
    if not pipe.poll(1500):
        raise TimeoutError("signer did not respond")
    return pipe.recv()


def attempt(pipes, request, proof, transition):
    for pipe in pipes:
        pipe.send_bytes(json.dumps(request).encode())
        pipe.send_bytes(proof)
        pipe.send_bytes(transition)
    replies = [receive(p) for p in pipes]
    ready = [r.get("ready") for r in replies]
    if (not all(ready) or tuple(r["role"] for r in ready) != ROLES
            or len({r["policy_sha256"] for r in ready}) != len(ROLES)
            or any(len({r[field] for r in ready}) != 1
                   for field in ("fingerprint", "unsigned_sha256", "record_sha256", "bip143_all"))):
        for i, entry in enumerate(ready):
            if entry:
                pipes[i].send_bytes(b"{}")
                replies[i] = receive(pipes[i])
        return replies, ready
    decision = {"release": ready[0]["fingerprint"]}
    for pipe in pipes[:2]:
        pipe.send_bytes(json.dumps(decision).encode())
    guards = [receive(p) for p in pipes[:2]]
    if all("signature" in r for r in guards):
        decision["signatures"] = [r["signature"] for r in guards]
    else:
        decision = {}
    pipes[2].send_bytes(json.dumps(decision).encode())
    return [*guards, receive(pipes[2])], ready


def journals(root):
    paths = [root / role / "espresso.sqlite" for role in ROLES]
    paths += [root / "pqsb" / "ots.json", root / "relay.json"]
    # Closed SQLite connections must have checkpointed and removed the WAL.
    assert not list(root.glob("*/espresso.sqlite-wal"))
    return {str(p.relative_to(root)): digest(p.read_bytes()) for p in paths}


def make_policy(root, config):
    for role in ROLES:
        directory = root / role
        policy = dict(config, role=role)
        encoded = json.dumps(policy, sort_keys=True).encode()
        (directory / "policy.json").write_bytes(encoded)
        ledger = DurableSQLiteLedger(directory / "espresso.sqlite")
        ledger.register_domain(pqsb_segwit_vault_id(bytes.fromhex(policy["vault_script"])),
                               digest(bytes.fromhex(policy["vault_script"])), digest(encoded))
        ledger.close()


def guardian_keys(root):
    keys = []
    for role in ROLES[:2]:
        key = ec.generate_private_key(ec.SECP256K1())
        (root / role / "guardian.pem").write_bytes(key.private_bytes(
            serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
        keys.append(public_key(key))
    return keys


def oracle_votes(oracle, validated, genesis):
    return [{"index": i, "signature": key.sign(attested_message(validated, genesis)).hex()}
            for i, key in enumerate(oracle[:2])]


def negative_controls(root, pipes, node, request, proof, transition, oracle, config, tl, whir, report):
    def refuse(name, req=request, envelope=proof, expected=None, redemption=transition):
        print("Testing refusal", name, flush=True)
        before = journals(root)
        responses, _ = attempt(pipes, req, envelope, redemption)
        after = journals(root)
        assert before == after, name
        assert all(set(r) == {"refused", "releases"} and r["releases"] == 0 for r in responses), name
        reasons = [r["refused"] for r in responses]
        if expected:
            assert all(reason == expected for reason in reasons), (name, reasons)
        report["negative_controls"][name] = {
            "refusals": dict(zip(ROLES, reasons)), "signatures": sum(r["releases"] for r in responses),
            "journals_before_sha256": digest(json.dumps(before, sort_keys=True).encode()),
            "journals_after_sha256": digest(json.dumps(after, sort_keys=True).encode()),
        }

    stmt = request["statement"]
    votes = request["attestations"]
    refuse("missing_attestations", {**request, "attestations": []}, expected="missing quorum")
    refuse("one_vote", {**request, "attestations": votes[:1]}, expected="missing quorum")
    refuse("duplicate_vote", {**request, "attestations": [votes[0]] * 2}, expected="invalid oracle member")
    forged = [votes[0], dict(votes[1], signature="00" * 64)]
    refuse("forged_attestation", {**request, "attestations": forged}, expected="unauthenticated checkpoint")
    refuse("missing_proof", envelope=b"", expected="missing or oversized proof")
    refuse("missing_halt_evidence", dict(request, statement={k: v for k, v in stmt.items() if k != "fraud_halted"}))
    for key, bad in (("fraud_halted", True), ("freshness_max_blocks", 1000), ("oracle_epoch", 0),
                     ("attestation_root", "33"*32), ("state_root_prev", "aa"*32), ("state_root_next", "bb"*32),
                     ("residual_profile", "legacy-bare-v1"), ("funding_set_root", "99"*32),
                     ("expiry_height", node.height()-1), ("current_height", node.height()-100),
                     ("soundness_regime", "CapacityBound"), ("whir_program_id", "alternative")):
        refuse("wrong_" + key, dict(request, statement={**stmt, key: bad}))

    raw = bytes.fromhex(request["unsigned_tx"])
    # Exact wire offsets for this two-input, empty-scriptSig, four-output fixture.
    for name, offset in (("version", 0), ("outpoint", 5), ("vout", 37), ("pqsb_sequence", 42),
                         ("guardian_outpoint", 46), ("guardian_sequence", 83), ("amount", 88),
                         ("recipient", 100), ("residual_script", -5), ("locktime", -1)):
        altered = bytearray(raw)
        altered[offset] ^= 1
        refuse("changed_" + name, dict(request, unsigned_tx=altered.hex()), expected="TransactionMismatch")
    reordered = bitcoin.parse_tx(raw)
    reordered.outputs[:2] = reversed(reordered.outputs[:2])
    refuse("payout_order", dict(request, unsigned_tx=reordered.serialize().hex()), expected="TransactionMismatch")
    refuse("trailing_data", dict(request, unsigned_tx=raw.hex()+"00"), expected="TransactionMismatch")

    # Valid oracle votes for a different statement still cannot reuse this WHIR proof.
    changed = dict(stmt, expiry_height=stmt["expiry_height"] + 1)
    valid, changed_record = reconstruct(config, changed, raw, node.height(), tl.call)
    different = dict(request, statement=changed, attestations=oracle_votes(oracle, valid, config["genesis"]))
    refuse("different_authenticated_statement", different, expected="WHIR exit 3")
    altered = bytearray(proof)
    altered[-17] ^= 0x55
    refuse("corrupt_whir_proof", envelope=bytes(altered), expected="WHIR exit 3")
    if config["network"] == "signet":
        refuse("missing_redemption_proof", redemption=b"", expected="missing or oversized proof")
        refuse("release_in_place_of_redemption", redemption=proof, expected="redemption public inputs mismatch")
        bad = bytearray(transition)
        bad[-17] ^= 0x55
        refuse("corrupt_redemption_proof", redemption=bytes(bad), expected="WHIR exit 3")
        # Authenticate and prove the new release too. Only the redemption is now stale.
        (root / "other.record").write_bytes(changed_record)
        whir.prove_espresso(record_path=root / "other.record", out_envelope_path=root / "other.proof",
                            vk_out_path=root / "other.vk", profile=PROFILE)
        refuse("different_proved_release", different, envelope=(root / "other.proof").read_bytes(),
               expected="redemption public inputs mismatch")

    # Local policy divergence must abort before *any* signer reserves or signs.
    path = root / "guardian1" / "policy.json"
    original = path.read_bytes()
    divergences = [("vk_sha256", "00"*32, "untrusted verification key"),
                   ("verifier", str(root / "absent"), "FileNotFoundError"),
                   ("previous", "66"*32, "StateRootContinuityMismatch"),
                   ("policy_revision", 2, "policy registration mismatch")]
    if config["network"] == "signet":
        divergences.extend([("redemption_vk_sha256", "00"*32, "untrusted verification key"),
                            ("redemption_bin_sha256", "00"*32, "untrusted redemption binder")])
    for key, value, expected in divergences:
        try:
            path.write_text(json.dumps({**strict_json(original), key: value}))
            name = "independent_" + key
            refuse(name)
            assert report["negative_controls"][name]["refusals"] == {
                "guardian0": "aborted", "guardian1": expected, "pqsb": "aborted"}, (key, report["negative_controls"][name])
        finally:
            path.write_bytes(original)

    # Genuine tip advance, without a coordinator-provided height. Restore only
    # this disposable branch so the same checkpoint and proof can be exercised.
    blocks = node.mine_blocks(7)
    refuse("stale_active_chain", expected="stale checkpoint")
    report["stale_height"] = node.height()
    node.rpc.call("invalidateblock", blocks[0])
    assert node.best_block_hash() == config["checkpoint_block"]

def prove_redemption(root, config, stmt, raw, validated, whir, report):
    public = redemption_record(config["prevouts"], config["redemption"], stmt, raw,
                               validated["checkpointDigest"], validated["statementDigest"])
    record, vk, proof = root / "redeem.record", root / "redeem.vk", root / "redeem.shzw01"
    record.write_bytes(public)
    result = subprocess.run([config["redemption_bin"], "prove", record, vk, proof],
                            stdout=subprocess.PIPE, timeout=1200, check=True)
    stats = strict_json(result.stdout)
    assert stats["vk_sha256"] == digest(vk.read_bytes()) == REDEMPTION_PIN
    status, gate = whir.run_soundness_gate(vk_path=vk, strict_interactive=True)
    assert status == 0 and gate["gate_passed"] is True, gate
    status, controls = whir.run_parser_controls(proof)
    assert status == 0 and controls["parser_negatives_rejected"] == 16
    envelope = proof.read_bytes()
    report["redemption_proof"] = dict(relation_id=REL_REDEMPTION, record_sha256=digest(public),
        envelope_sha256=digest(envelope), envelope_bytes=len(envelope), prover_sha256=config["redemption_bin_sha256"],
        strict_interactive_passed=True, parser_controls_rejected=16, **stats)
    print("Private Signet redemption proof generated under separate pinned key", flush=True)
    return envelope


def run_demo(signet_dir=None) -> Dict[str, Any]:
    if not __debug__:
        raise RuntimeError("the test harness requires assertions enabled")
    report = {
        "schema": "tl-espresso-whir-oracle-custody-report-v2",
        "qualification": {k: False for k in (*FLAGS, "mainnet_funded_verdict_binding",
                                             "production_qualified", "full_economic_transition_proved")},
        "negative_controls": {}, "pqsb_test_limits": True,
    }
    node = IsolatedBitcoind(signet_dir)
    report["network"] = node.chain
    tl = TradeLayerRustHarness(TL_BIN)
    with tempfile.TemporaryDirectory(prefix="tl-isolated-") as temp:
        root = Path(temp)
        workers = []
        pipes = []
        try:
            node.start()
            execute(root, node, tl, report, workers, pipes)
        finally:
            for pipe in pipes:
                try:
                    pipe.send_bytes(b"")
                except (EOFError, BrokenPipeError):
                    pass
                pipe.close()
            for proc in workers:
                proc.join(10)
                if proc.is_alive():
                    proc.terminate()
                    proc.join()
            tl.close()
            node.stop()
    report["status"] = "PASS"
    output = SIGNET_REPORT if signet_dir else REPORT_PATH
    output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return report


def execute(root, node, tl, report, workers, pipes):
    print("Isolated Core node started", flush=True)
    info = node.rpc.call("getnetworkinfo")
    signet = node.chain == "signet"
    assert node.genesis_hash == isolated_chain(node.rpc, node.chain)
    report.update(bitcoind=node.version, genesis_hash=node.genesis_hash, networkactive=info["networkactive"],
                  connections=info["connections"], acceptnonstdtxn=0)
    for role in ROLES:
        (root / role).mkdir(mode=0o700)
    whir = ShzWhirClient(prover_bin=SHZ_WHIR_PROVER_BIN, verifier_bin=SHZ_WHIR_VERIFIER_BIN, timeout_secs=900)
    verifier_pin = digest(whir.verifier_bin.read_bytes())
    guardians = guardian_keys(root)
    guard_script = guardian_script(guardians)
    oracle = [Ed25519PrivateKey.generate() for _ in range(3)]
    keys = [k.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw).hex()
            for k in oracle]
    queue = HdSegWitPqsbVaultQueue(vault_dir=root / "pqsb" / "vaults", network=node.chain,
                                  test_limits=True, ots_ledger_path=root / "pqsb" / "ots.json", scrypt_n=N_MIN_V2)
    passphrase = secrets.token_hex(32)
    (root / "pqsb" / "passphrase").write_text(passphrase)
    fixture_seed = secrets.token_bytes(32)
    queue.initialize_seed(passphrase, seed_bytes=fixture_seed)
    w1, w2 = queue.ensure_pre_derived_reserve(passphrase)
    for w in (w1, w2):
        checked = tl.call({"cmd": "inspect_segwit_script", "network": node.chain,
                           "witness_script_hex": w.witness_script.hex()})
        assert checked["ok"] and checked["vaultId"] == w.vault_id and checked["mempoolStandard"]
        assert checked["p2wshScriptPubkeyHex"] == w.script_pubkey.hex()
    # The entire input value is covered by the statement. Both inputs are mandatory.
    addresses = [w1.bech32_address, bitcoin.p2wsh_address(node.chain, guard_script)]
    amounts = [990_000, 10_000]
    draft = node.wallet_rpc.call("createrawtransaction", [], [{k: v/1e8} for k, v in zip(addresses, amounts)])
    funded = node.wallet_rpc.call("fundrawtransaction", draft)
    signed = node.wallet_rpc.call("signrawtransactionwithwallet", funded["hex"])
    assert signed["complete"] and node.rpc.call("testmempoolaccept", [signed["hex"]])[0]["allowed"]
    txid = node.rpc.call("sendrawtransaction", signed["hex"])
    node.mine_blocks(7)
    parent = node.rpc.call("getrawtransaction", txid, True)
    prevouts = []
    for script, amount in zip([w1.script_pubkey, p2wsh_script_pubkey(guard_script)], amounts):
        index = next(o["n"] for o in parent["vout"] if o["scriptPubKey"]["hex"] == script.hex())
        prevouts.append(dict(txid=txid, vout=index, sats=amount, script=script.hex()))

    funding = funding_root(prevouts, node.chain)
    if signet:
        assert parent["confirmations"] >= 7
        for p in prevouts:
            coin = node.rpc.call("gettxout", p["txid"], p["vout"], True)
            assert coin["confirmations"] >= 7 and coin["scriptPubKey"]["hex"] == p["script"]
            assert round(coin["value"] * 100_000_000) == p["sats"]
        _, destination = _new_p2wpkh_recipient(node)
        issue = dict(SIGNET_CONTEXT, cmd="issue_private_signet_receipt", vault_prevout=prevouts[0],
                     destination=destination.hex(), block_height=node.height(), block_hash=node.best_block_hash())
        issued = tl.call(issue)
        assert issued["ok"] and issued["availableAtoms"] == issued["supplyAtoms"] == str(amounts[0])
        assert tl.call(issue)["ok"] is False
        previous = issued["stateRoot"]
        node.mine_blocks(1)
        burn = dict(SIGNET_CONTEXT, cmd="redeem_private_signet_receipt", receipt_id=issued["receiptId"],
                    block_height=node.height(), block_hash=node.best_block_hash())
        redeemed = tl.call(burn)
        assert redeemed["ok"] and redeemed["availableAtoms"] == redeemed["supplyAtoms"] == "0"
        assert issued["receiptId"] == redeemed["receiptId"] and tl.call(burn)["ok"] is False
        next_root = redeemed["stateRoot"]
        assert issued["balancesRoot"] != redeemed["balancesRoot"]
        assert issued["depositReceiptsRoot"] != redeemed["depositReceiptsRoot"]
        report.update(signet_challenge="51", deposit_block=parent["blockhash"],
                      deposit_confirmations_at_issue=parent["confirmations"],
                      redemption=dict(issued=issued, redeemed=redeemed, destination=destination.hex(),
                                      duplicate_issue_refused=True, duplicate_redemption_refused=True))
        marker = b"\x6a\x61\x20" + bytes.fromhex(issued["receiptId"])
        payouts = [(amounts[0], destination), (1, marker)]
        print("TradeLayer receipt issued and fully redeemed", flush=True)
    else:
        alice, bob, carol = [_new_p2wpkh_recipient(node) for _ in range(3)]
        for (acct, _), amount in zip((alice, bob, carol), (500_000, 300_000, 200_000)):
            assert tl.call({"cmd": "credit", "account": acct, "property_id": 1, "atoms": amount})["ok"]

        def state(receipts):
            return tl.call({"cmd": "compute_state_root", "network": "regtest", "genesis_hash": GENESIS,
                            "block_height": node.height(), "block_hash": node.best_block_hash(),
                            "deposit_receipt_hashes": receipts})["stateRoot"]

        previous = state([funding])
        node.mine_blocks(1)
        next_root = state([funding, digest(f"TL-EPOCH-V2|1|{node.height()}".encode())])
        payouts = [(300_000, alice[1]), (200_000, bob[1]), (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY)]
    height = node.height()
    residual = sum(amounts) - 2500 - sum(n for n, _ in payouts)
    tx = bitcoin.Tx(2, 0)
    tx.inputs = [bitcoin.Input(txid, p["vout"], seq) for p, seq in zip(prevouts, [0x80000001, 7])]
    tx.outputs = [*payouts, (residual, w2.script_pubkey)]
    # Fixture preparation only. Find an admissible locktime without creating
    # any witness. The actual signer cannot search or change a single byte.
    fixture_lock = queue._derive_tag_lock_from_seed(fixture_seed, w1.index)
    assert fixture_lock.script == w1.witness_script
    solution, tries = fixture_lock.search(tx, amounts[0], limit=1_000_000)
    assert solution and tx.inputs[0].sequence == 0x80000001 and not tx.inputs[0].witness
    del fixture_seed, fixture_lock, solution, passphrase
    raw = tx.serialize(False)
    config = dict(network=node.chain, genesis=node.genesis_hash, prevouts=prevouts, guardians=guardians,
                  oracle_keys=keys, previous=previous, next=next_root, epoch=1, halted=False,
                  checkpoint_height=height, checkpoint_block=node.best_block_hash(), lock_time=tx.locktime,
                  vault_script=w1.witness_script.hex(), residual_script=w2.witness_script.hex(),
                  verifier=str(whir.verifier_bin.resolve()), verifier_sha256=verifier_pin,
                  vk=str(root / "vk"), vk_sha256=VK_PIN)
    if signet:
        adapter = Path(os.environ["TL_REDEEM_BIN"]).resolve(strict=True)
        config.update(signet_challenge="51", redemption=report["redemption"],
                      redemption_bin=str(adapter), redemption_bin_sha256=digest(adapter.read_bytes()),
                      redemption_vk=str(root / "redeem.vk"), redemption_vk_sha256=REDEMPTION_PIN)
    make_policy(root, config)
    print("Local signer policies provisioned", flush=True)
    relay = DirectMinerRelay(relay_ledger_path=root / "relay.json", transport="dry_run",
                             public_broadcast_fn=lambda hx: node.rpc.call("sendrawtransaction", hx))
    stmt = dict(oracle_epoch=1, state_root_prev=previous, state_root_next=next_root,
                oracle_mode="multi-attestor-quorum", oracle_quorum_id="tl-oracle-quorum-2of3-v1",
                attestation_root=quorum_root(keys), checkpoint_height=height, freshness_max_blocks=6,
                fraud_halted=False, funding_set_root=funding, funding_total_sats=sum(amounts),
                payouts=[dict(amount_sats=n, script_pubkey_hex=s.hex()) for n, s in payouts],
                ordered_payout_vector_hash_v2=compute_ordered_payout_vector_hash_v2(payouts),
                residual_vault_id=w2.vault_id, residual_profile=PROFILE_SEGWIT_P2WSH_TAGS_V1,
                residual_sats=residual, fee_sats=2500, expiry_height=height+12, timelocked_unwind=True,
                whir_program_id=REL_ESPRESSO_RELEASE_V1_ID, soundness_regime="JohnsonBound")
    validated, record = reconstruct(config, stmt, raw, height, tl.call)
    votes = oracle_votes(oracle, validated, node.genesis_hash)
    request = dict(unsigned_tx=raw.hex(), statement=stmt, attestations=votes)
    (root / "record").write_bytes(record)
    proved = whir.prove_espresso(record_path=root / "record", out_envelope_path=root / "proof",
                              vk_out_path=root / "vk", profile=PROFILE)
    assert proved["vk_sha256"] == VK_PIN, proved["vk_sha256"]
    proof = (root / "proof").read_bytes()
    print("CPU proof generated under pinned key", flush=True)
    status, gate = whir.run_soundness_gate(vk_path=root / "vk", strict_interactive=True)
    assert status == 0 and gate["gate_passed"] is True
    status, controls = whir.run_parser_controls(root / "proof")
    assert status == 0 and controls["parser_negatives_rejected"] == 16
    report.update(statement=stmt, oracle_keys=keys, attestations=votes, prevouts=prevouts,
                  checkpoint_block=config["checkpoint_block"], statement_digest=validated["statementDigest"],
                  checkpoint_digest=validated["checkpointDigest"], unsigned_tx=raw.hex(),
                  guardians=guardians, whir_record_sha256=digest(record), verifier_sha256=verifier_pin,
                  prover_sha256=digest(whir.prover_bin.read_bytes()), parser_controls_rejected=16,
                  strict_interactive_passed=True, prover_backend=proved["backend"], search_tries=tries)
    transition = prove_redemption(root, config, stmt, raw, validated, whir, report) if signet else b""
    ctx = multiprocessing.get_context("spawn")
    for role in ROLES:
        parent_pipe, child = ctx.Pipe()
        proc = ctx.Process(target=worker, args=(root / role, node.rpc, child))
        proc.start()
        child.close()
        workers.append(proc)
        pipes.append(parent_pipe)
    assert len({p.pid for p in workers}) == len(ROLES)
    for role, pipe in zip(ROLES, pipes):
        assert receive(pipe) == {"initialized": role}
    report["worker_processes"] = len(workers)
    if signet:
        report["redemption_replayed_by"] = list(ROLES)
    report["initial_journals"] = journals(root)
    negative_controls(root, pipes, node, request, proof, transition, oracle, config, tl, whir, report)
    print("Refusal controls passed", flush=True)
    assert journals(root) == report["initial_journals"]
    replies, approvals = attempt(pipes, request, proof, transition)
    assert all(r["releases"] == 1 for r in replies), [r.get("refused") for r in replies]
    report["signers"] = {role: {**a, "releases": r["releases"]} for role, a, r in zip(ROLES, approvals, replies)}
    if signet:
        for approval in approvals:
            assert approval["redemption_record_sha256"] == report["redemption_proof"]["record_sha256"]
            assert approval["redemption_receipt"]["envelope_sha256"] == digest(transition)
    signed = bytes.fromhex(replies[2]["signed_tx"])
    final = bitcoin.parse_tx(signed)
    assert final.serialize(False) == raw and final.txid() == tx.txid()
    verify_guardians(config, final, final.inputs[1].witness[1:3])
    assert final.inputs[1].witness[-1] == guard_script
    report["guardian_signatures"] = [r["signature"] for r in replies[:2]]
    report["signed_journals"] = journals(root)
    retry, _ = attempt(pipes, request, proof, transition)
    assert all(r == {"refused": "already reserved", "releases": 0} for r in retry)
    assert journals(root) == report["signed_journals"]
    report["replay_refused_unchanged"] = True
    for mutation in ("locktime", "missing_guardian"):
        bad = bitcoin.parse_tx(signed)
        if mutation == "locktime":
            bad.locktime += 1
        else:
            bad.inputs[1].witness.pop(1)
        verdict = node.rpc.call("testmempoolaccept", [bad.serialize().hex()])[0]
        assert not verdict["allowed"]
        report[mutation + "_core_rejection"] = verdict["reject-reason"]
    verdict = node.rpc.call("testmempoolaccept", [signed.hex()])[0]
    outpoint = f"{txid}:{prevouts[0]['vout']}"
    if signet:
        assert verdict["allowed"] is False and verdict["reject-reason"] == "scriptpubkey", verdict
        assert tx.txid() not in node.rpc.call("getrawmempool")
        report.update(policy_rejection=verdict["reject-reason"], mining_method="generateblock")
        relay.ots_ledger.record_relay_submission(vault_id=w1.vault_id, outpoint=outpoint, txid=tx.txid(),
            relay_channel="private-signet-51", raw_tx_sha256=digest(signed))
        block = node.mine_withdrawal(signed)
    else:
        assert verdict["allowed"], verdict
        relay_result = relay.submit_segwit_pqsb_tx(
            vault_id=w1.vault_id, outpoint=outpoint,
            txid=tx.txid(), raw_hex=signed.hex(), use_public_mempool=True)
        assert relay_result["receipt"]["txid"] == tx.txid()
        block = node.mine_blocks(1)[0]
    mined = node.rpc.call("getrawtransaction", tx.txid(), True, block)
    assert mined["hex"] == signed.hex() and mined["confirmations"] == 1
    assert all(node.rpc.call("gettxout", txid, p["vout"]) is None for p in prevouts)
    for i, (sats, script) in enumerate(tx.outputs):
        coin = node.rpc.call("gettxout", tx.txid(), i)
        if signet and i == 1:
            assert coin is None and mined["vout"][i]["scriptPubKey"]["hex"] == marker.hex()
            assert round(mined["vout"][i]["value"] * 100_000_000) == 1
            continue
        assert coin["scriptPubKey"]["hex"] == script.hex() and round(coin["value"]*1e8) == sats
    assert sum(s for s, _ in tx.outputs) + stmt["fee_sats"] == sum(amounts)
    for journal, status in ((queue.ots_ledger, "SIGNED"), (relay.ots_ledger, "SUBMITTED")):
        snapshot = journal.snapshot()
        entry = snapshot["vaults"][w1.vault_id]
        assert entry == snapshot["outpoints"][outpoint] and entry["status"] == status
        assert entry["txid"] == tx.txid() and entry["raw_tx_sha256"] == digest(signed)
        if status == "SIGNED":
            assert entry["destination_digest"] == approvals[2]["fingerprint"]
    report["journal_events"] = {}
    for role, approval in zip(ROLES, approvals):
        ledger = DurableSQLiteLedger(root / role / "espresso.sqlite")
        reservation = ledger.get_record(w1.vault_id)
        assert reservation.state == DomainState.RESERVED
        assert reservation.reserved_fingerprint == approval["fingerprint"]
        ledger.confirm_exact_bytes(w1.vault_id, signed, approval["fingerprint"])
        assert ledger.get_record(w1.vault_id).confirmed_bytes_sha256 == digest(signed)
        ledger.close()
        db = sqlite3.connect((root / role / "espresso.sqlite").as_uri() + "?mode=ro&immutable=1", uri=True)
        try:
            events = db.execute("SELECT event_type, fingerprint, detail FROM events "
                                "WHERE domain_id=? ORDER BY seq", (w1.vault_id,)).fetchall()
            assert events == [("register", None, approval["policy_sha256"]),
                              ("reserve", approval["fingerprint"], "sticky"),
                              ("confirm", approval["fingerprint"], digest(signed))]
            report["journal_events"][role] = events
        finally:
            db.close()
    assert isolated_chain(node.rpc, node.chain) == node.genesis_hash
    if signet:
        SIGNET_REPORT.with_name("private_signet_redemption.shzw01").write_bytes(transition)
    report["settlement"] = dict(txid=tx.txid(), wtxid=mined["hash"], block=block, height=node.height(),
                                signed_sha256=digest(signed), testmempoolaccept=verdict["allowed"],
                                mined_exact_bytes=True, confirmed_journals=journals(root),
                                vsize=mined["vsize"], outputs_verified_sats=[n for n, _ in tx.outputs])


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--private-signet-dir", type=Path, help="Parent for a new isolated challenge-51 chain")
    print(json.dumps(run_demo(parser.parse_args().private_signet_dir), indent=2))
