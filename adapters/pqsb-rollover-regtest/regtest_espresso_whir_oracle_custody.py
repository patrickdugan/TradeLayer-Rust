"""Exercise the only supported signer on an isolated, disposable Bitcoin regtest."""
from __future__ import annotations

import base64
import multiprocessing
import http.client
import json
import os
import secrets
import shutil
import socket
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
    quorum_root, reconstruct, strict_json, verify_guardians,
)
from hardened_vault import N_MIN_V2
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


class RegtestBitcoind:
    def __init__(self) -> None:
        self.datadir = Path(tempfile.mkdtemp(prefix="tl-whir-regtest-"))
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
            "-regtest",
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

        if (self.rpc.call("getblockchaininfo")["chain"] != "regtest"
                or info["networkactive"] or info["connections"]
                or self.rpc.call("getblockhash", 0) != GENESIS):
            raise RuntimeError("refusing to create wallet outside isolated regtest")
        self.rpc.call("createwallet", "miner")
        self.miner_addr = self.wallet_rpc.call("getnewaddress", "", "bech32")
        self.wallet_rpc.call("generatetoaddress", 110, self.miner_addr)
        self.genesis_hash = str(self.rpc.call("getblockhash", 0))

    def stop(self) -> None:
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

    def height(self) -> int:
        return int(self.rpc.call("getblockcount"))

    def best_block_hash(self) -> str:
        return str(self.rpc.call("getbestblockhash"))

    def mine_blocks(self, n: int = 1) -> List[str]:
        return list(self.wallet_rpc.call("generatetoaddress", n, self.miner_addr))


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


def _new_p2wpkh_recipient(node: RegtestBitcoind) -> Tuple[str, bytes]:
    addr = str(node.wallet_rpc.call("getnewaddress", "", "bech32"))
    info = node.rpc.call("validateaddress", addr)
    return addr, bytes.fromhex(info["scriptPubKey"])



ROLES = ("guardian0", "guardian1", "pqsb")


def worker(directory, rpc, pipe):
    """Private local directory and node connection fixed at process start."""
    rust = TradeLayerRustHarness(TL_BIN)
    verifier = CpuVerifier()
    try:
        while True:
            request = pipe.recv_bytes()
            if not request:
                return
            envelope = pipe.recv_bytes()
            signer = None

            def barrier(ready):
                pipe.send({"ready": ready})
                return strict_json(pipe.recv_bytes())

            try:
                signer = EspressoWhirCustodyController(directory, rpc, rust.call, verifier)
                result = signer.authorize_and_sign_settlement(request, envelope, barrier)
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


def attempt(pipes, request, proof):
    for pipe in pipes:
        pipe.send_bytes(json.dumps(request).encode())
        pipe.send_bytes(proof)
    replies = [receive(p) for p in pipes]
    ready = [r.get("ready") for r in replies]
    if not all(ready) or len({r["fingerprint"] for r in ready}) != 1:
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


def oracle_votes(oracle, validated):
    return [{"index": i, "signature": key.sign(attested_message(validated)).hex()}
            for i, key in enumerate(oracle[:2])]


def negative_controls(root, pipes, node, request, proof, oracle, config, tl, report):
    def refuse(name, req=request, envelope=proof, expected=None):
        print("Testing refusal", name, flush=True)
        before = journals(root)
        responses, _ = attempt(pipes, req, envelope)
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
    valid, _ = reconstruct(config, changed, raw, node.height(), tl.call)
    refuse("different_authenticated_statement", dict(request, statement=changed,
           attestations=oracle_votes(oracle, valid)), expected="WHIR exit 3")
    altered = bytearray(proof)
    altered[-17] ^= 0x55
    refuse("corrupt_whir_proof", envelope=bytes(altered), expected="WHIR exit 3")

    # Local policy divergence must abort before *any* signer reserves or signs.
    path = root / "guardian1" / "policy.json"
    original = path.read_bytes()
    for key, value, expected in (("vk_sha256", "00"*32, "untrusted verification key"),
                                 ("verifier", str(root / "absent"), "FileNotFoundError"),
                                 ("previous", "66"*32, "StateRootContinuityMismatch")):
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

def run_demo() -> Dict[str, Any]:
    if not __debug__:
        raise RuntimeError("the test harness requires assertions enabled")
    report = {
        "schema": "tl-espresso-whir-oracle-custody-report-v2", "network": "regtest",
        "qualification": {k: False for k in (*FLAGS, "mainnet_funded_verdict_binding",
                                             "production_qualified", "full_economic_transition_proved")},
        "negative_controls": {}, "pqsb_test_limits": True,
    }
    node = RegtestBitcoind()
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
    REPORT_PATH.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return report


def execute(root, node, tl, report, workers, pipes):
    print("Isolated Core node started", flush=True)
    info = node.rpc.call("getnetworkinfo")
    assert node.genesis_hash == GENESIS and not info["networkactive"] and info["connections"] == 0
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
    queue = HdSegWitPqsbVaultQueue(vault_dir=root / "pqsb" / "vaults", network="regtest",
                                  test_limits=True, ots_ledger_path=root / "pqsb" / "ots.json", scrypt_n=N_MIN_V2)
    passphrase = secrets.token_hex(32)
    (root / "pqsb" / "passphrase").write_text(passphrase)
    fixture_seed = secrets.token_bytes(32)
    queue.initialize_seed(passphrase, seed_bytes=fixture_seed)
    w1, w2 = queue.ensure_pre_derived_reserve(passphrase)
    for w in (w1, w2):
        checked = tl.call({"cmd": "inspect_segwit_script", "network": "regtest",
                           "witness_script_hex": w.witness_script.hex()})
        assert checked["ok"] and checked["vaultId"] == w.vault_id and checked["mempoolStandard"]
        assert checked["p2wshScriptPubkeyHex"] == w.script_pubkey.hex()
    # The entire input value is covered by the statement. Both inputs are mandatory.
    addresses = [w1.bech32_address, bitcoin.p2wsh_address("regtest", guard_script)]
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

    alice, bob, carol = [_new_p2wpkh_recipient(node) for _ in range(3)]
    for (acct, _), amount in zip((alice, bob, carol), (500_000, 300_000, 200_000)):
        assert tl.call({"cmd": "credit", "account": acct, "property_id": 1, "atoms": amount})["ok"]

    def state(receipts):
        return tl.call({"cmd": "compute_state_root", "network": "regtest", "genesis_hash": GENESIS,
                        "block_height": node.height(), "block_hash": node.best_block_hash(),
                        "deposit_receipt_hashes": receipts})["stateRoot"]

    funding = funding_root(prevouts)
    previous = state([funding])
    node.mine_blocks(1)
    height = node.height()
    next_root = state([funding, digest(f"TL-EPOCH-V2|1|{height}".encode())])
    payouts = [(300_000, alice[1]), (200_000, bob[1]), (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY)]
    tx = bitcoin.Tx(2, 0)
    tx.inputs = [bitcoin.Input(txid, p["vout"], seq) for p, seq in zip(prevouts, [0x80000001, 7])]
    tx.outputs = [*payouts, (497_260, w2.script_pubkey)]
    # Fixture preparation only. Find an admissible locktime without creating
    # any witness. The actual signer cannot search or change a single byte.
    fixture_lock = queue._derive_tag_lock_from_seed(fixture_seed, w1.index)
    assert fixture_lock.script == w1.witness_script
    solution, tries = fixture_lock.search(tx, amounts[0], limit=1_000_000)
    assert solution and tx.inputs[0].sequence == 0x80000001 and not tx.inputs[0].witness
    del fixture_seed, fixture_lock, solution, passphrase
    raw = tx.serialize(False)
    config = dict(network="regtest", genesis=GENESIS, prevouts=prevouts, guardians=guardians,
                  oracle_keys=keys, previous=previous, next=next_root, epoch=1, halted=False,
                  checkpoint_height=height, checkpoint_block=node.best_block_hash(), lock_time=tx.locktime,
                  vault_script=w1.witness_script.hex(), residual_script=w2.witness_script.hex(),
                  verifier=str(whir.verifier_bin.resolve()), verifier_sha256=verifier_pin,
                  vk=str(root / "vk"), vk_sha256=VK_PIN)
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
                residual_sats=497_260, fee_sats=2500, expiry_height=height+12, timelocked_unwind=True,
                whir_program_id=REL_ESPRESSO_RELEASE_V1_ID, soundness_regime="JohnsonBound")
    validated, record = reconstruct(config, stmt, raw, height, tl.call)
    votes = oracle_votes(oracle, validated)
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
    ctx = multiprocessing.get_context("spawn")
    for role in ROLES:
        parent_pipe, child = ctx.Pipe()
        proc = ctx.Process(target=worker, args=(root / role, node.rpc, child))
        proc.start()
        child.close()
        workers.append(proc)
        pipes.append(parent_pipe)
    report["initial_journals"] = journals(root)
    negative_controls(root, pipes, node, request, proof, oracle, config, tl, report)
    print("Refusal controls passed", flush=True)
    assert journals(root) == report["initial_journals"]
    replies, approvals = attempt(pipes, request, proof)
    assert all(r["releases"] == 1 for r in replies), [r.get("refused") for r in replies]
    report["signers"] = {role: {**a, "releases": r["releases"]} for role, a, r in zip(ROLES, approvals, replies)}
    signed = bytes.fromhex(replies[2]["signed_tx"])
    final = bitcoin.parse_tx(signed)
    assert final.serialize(False) == raw and final.txid() == tx.txid()
    verify_guardians(config, final, final.inputs[1].witness[1:3])
    assert final.inputs[1].witness[-1] == guard_script
    report["guardian_signatures"] = [r["signature"] for r in replies[:2]]
    report["signed_journals"] = journals(root)
    retry, _ = attempt(pipes, request, proof)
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
    assert verdict["allowed"], verdict
    relay_result = relay.submit_segwit_pqsb_tx(
        vault_id=w1.vault_id, outpoint=f"{txid}:{prevouts[0]['vout']}",
        txid=tx.txid(), raw_hex=signed.hex(), use_public_mempool=True)
    assert relay_result["receipt"]["txid"] == tx.txid()
    block = node.mine_blocks(1)[0]
    mined = node.rpc.call("getrawtransaction", tx.txid(), True, block)
    assert mined["hex"] == signed.hex() and mined["confirmations"] == 1
    assert all(node.rpc.call("gettxout", txid, p["vout"]) is None for p in prevouts)
    for i, (sats, script) in enumerate(tx.outputs):
        coin = node.rpc.call("gettxout", tx.txid(), i)
        assert coin["scriptPubKey"]["hex"] == script.hex() and round(coin["value"]*1e8) == sats
    assert sum(s for s, _ in tx.outputs) + stmt["fee_sats"] == sum(amounts)
    for role, approval in zip(ROLES, approvals):
        ledger = DurableSQLiteLedger(root / role / "espresso.sqlite")
        assert ledger.get_record(w1.vault_id).state == DomainState.RESERVED
        ledger.confirm_exact_bytes(w1.vault_id, signed, approval["fingerprint"])
        assert ledger.get_record(w1.vault_id).confirmed_bytes_sha256 == digest(signed)
        ledger.close()
    report["settlement"] = dict(txid=tx.txid(), wtxid=mined["hash"], block=block, height=node.height(),
                                signed_sha256=digest(signed), testmempoolaccept=verdict["allowed"],
                                mined_exact_bytes=True, confirmed_journals=journals(root),
                                vsize=mined["vsize"], outputs_verified_sats=[n for n, _ in tx.outputs])


if __name__ == "__main__":
    print(json.dumps(run_demo(), indent=2))
