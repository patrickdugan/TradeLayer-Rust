"""Live isolated private challenge-51 Signet V2 harness exercising ALL 6 WHIR proofs:
  0. `shz/espresso-release-pqgc05/v1` (EspressoVM bounds)
  1. `tl/oracle-ed25519-top/v2`       (unpinned 2-of-3 Ed25519 roster + SHA-512 + top MSM)
  2. `tl/oracle-ed25519-bot/v2`       (SHA-256 handoff + bottom MSM + final EC check)
  3. `tl/chain-freshness/v2`          (real 80B Signet PoW header chain + live freshness delta <= 6)
  4. `tl/block-inclusion/v2`          (real deposit Merkle + complete 4-tx block + parser + parent auth)
  5. `tl/general-block-redemption/v2` (multi-holder BTreeMap state + Send + partial Redeem + 1:1 backing)

Preserves all existing v1 fixtures and D:\\TradeLayer-Signet\\transition-v1 untouched.
All production qualification flags remain strictly False.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import multiprocessing
import os
import secrets
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any, Dict, List, Tuple

ROOT = Path(__file__).resolve().parents[2]
BRIDGE_DIR = ROOT / "adapters" / "pqsb-espresso-bridge"
REGTEST_DIR = Path(__file__).resolve().parent
for d in (BRIDGE_DIR, REGTEST_DIR):
    if str(d) not in sys.path:
        sys.path.insert(0, str(d))

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from espressovm.disclosure import DomainState, DurableSQLiteLedger
from qsb2 import tx as bitcoin

from espresso_whir_custody import (
    CpuVerifier,
    EspressoWhirCustodyController,
    FLAGS,
    PROFILE,
    REL_ESPRESSO_RELEASE_V1_ID,
    SIGNET_CONTEXT,
    SIGNET_GENESIS,
    ShzWhirClient,
    VK_PIN,
    WhirCustodyError,
    WhirProofRejectedError,
    compute_ordered_payout_vector_hash_v2,
    digest,
    funding_root,
    guardian_script,
    isolated_chain,
    quorum_root,
    reconstruct,
    replay_general_v2,
    strict_json,
    verify_guardians,
)
from general_proof_record import (
    V2_PROOF_ORDER,
    V2_PROOF_SPECS,
    build_block_inclusion_public,
    build_block_inclusion_witness,
    build_block_state_public,
    build_block_state_witness,
    build_chain_freshness_public,
    build_chain_freshness_witness,
    build_oracle_public128,
    build_oracle_top_witness,
    compute_block_tx_batch_digest,
    make_tl_redeem_spk,
    make_tl_send_spk,
    parse_general_block_txs,
    strip_segwit,
)
from hardened_vault import N_MIN_V2
from pqsb_bridge import (
    DirectMinerRelay,
    HdSegWitPqsbVaultQueue,
    PROFILE_SEGWIT_P2WSH_TAGS_V1,
    p2wsh_script_pubkey,
    pqsb_segwit_vault_id,
)
from regtest_espresso_whir_oracle_custody import (
    IsolatedBitcoind,
    ROLES,
    SHZ_WHIR_PROVER_BIN,
    SHZ_WHIR_VERIFIER_BIN,
    TL_BIN,
    TradeLayerRustHarness,
    _new_p2wpkh_recipient,
    guardian_keys,
    journals,
    make_policy,
    oracle_votes,
    receive,
)

FIXTURES = ROOT / "fixtures"
V2_REPORT = FIXTURES / "private_signet_general_v2_report.json"
V2_BUNDLE = FIXTURES / "private_signet_general_v2_bundle.json"
# Non-wallet Signet bech32 P2WPKH address for blocks 2..110 maturity mining (avoids 109 unnecessary wallet SQLite fsyncs).
MATURITY_MINER_ADDR = "tb1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq0l98cr"


class FastSignetNode(IsolatedBitcoind):
    """Isolated challenge-51 Signet node that pays block 1-5 to the disposable wallet and
    mines remaining coinbase maturity blocks to a non-wallet P2WPKH address for fast clean startup."""

    def start(self) -> None:
        import subprocess as _sp
        import time as _time
        from regtest_espresso_whir_oracle_custody import BITCOIND_BIN

        if not BITCOIND_BIN.is_file():
            raise FileNotFoundError(f"bitcoind not found at {BITCOIND_BIN}")
        cmd = [
            str(BITCOIND_BIN),
            "-chain=signet",
            "-signetchallenge=51",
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
        self.proc = _sp.Popen(cmd, stdout=_sp.DEVNULL, stderr=_sp.DEVNULL)
        deadline = _time.monotonic() + int(os.environ.get("TL_REGTEST_STARTUP_TIMEOUT", "180"))
        while _time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError("isolated bitcoind exited before RPC startup")
            try:
                info = self.rpc.call("getnetworkinfo")
                self.version = info["subversion"]
                break
            except Exception:
                _time.sleep(0.25)
        else:
            raise RuntimeError("isolated bitcoind startup timed out")
        self.genesis_hash = isolated_chain(self.rpc, "signet")
        if self.height() != 0:
            raise RuntimeError("fresh chain required")
        self.rpc.call("createwallet", "miner")
        self.miner_addr = self.wallet_rpc.call("getnewaddress", "", "bech32")
        # 5 wallet coinbases (250 BTC) give 5 separate mature UTXOs for dep_tx + alice_0 + alice_1 + bob!
        self.mine_blocks(5)
        # Mine 105 maturity blocks to non-wallet P2WPKH address (10x faster, zero wallet SQLite churn).
        for _ in range(10):
            blocks = self.rpc.call("generatetoaddress", 10, MATURITY_MINER_ADDR, 250_000_000)
            assert len(blocks) == 10
        blocks = self.rpc.call("generatetoaddress", 5, MATURITY_MINER_ADDR, 250_000_000)
        assert len(blocks) == 5
        assert self.height() == 110


def worker_v2(directory, rpc, pipe):
    """Independent signer process for signet_general_v2: private dir + own Core RPC + own Rust + own CPU verifier."""
    rust = TradeLayerRustHarness(TL_BIN)
    verifier = CpuVerifier()
    try:
        policy = strict_json((directory / "policy.json").read_bytes())
        replay_general_v2(policy, rpc, rust.call)
        pipe.send({"initialized": policy["role"]})
        while True:
            request = pipe.recv_bytes()
            if not request:
                return
            envelope = pipe.recv_bytes()
            v2_proofs = {}
            for k in V2_PROOF_ORDER:
                v2_proofs[k] = pipe.recv_bytes()
            signer = None

            def barrier(ready):
                pipe.send({"ready": ready})
                return strict_json(pipe.recv_bytes())

            try:
                signer = EspressoWhirCustodyController(directory, rpc, rust.call, verifier)
                result = signer.authorize_and_sign_settlement(
                    request, envelope, barrier, v2_proofs=v2_proofs
                )
            except WhirProofRejectedError as exc:
                result = {"refused": f"WHIR exit {exc.exit_code}"}
            except WhirCustodyError as exc:
                result = {"refused": str(exc)}
            except Exception as exc:
                result = {"refused": type(exc).__name__}
            pipe.send({**result, "releases": signer.releases if signer else 0})
    finally:
        verifier.close()
        rust.close()


def attempt_v2(pipes, request, espresso_proof, v2_proofs):
    # Drive each independent signer up to the pre-release barrier sequentially so one-time
    # VK authentication spikes do not overlap on a single 15 GiB swapless host. No signer
    # can reserve or sign until ALL three reach the barrier with identical fingerprints.
    replies = []
    for pipe in pipes:
        pipe.send_bytes(json.dumps(request).encode())
        pipe.send_bytes(espresso_proof)
        for k in V2_PROOF_ORDER:
            pipe.send_bytes(v2_proofs[k])
        replies.append(receive(pipe))
    ready = [r.get("ready") for r in replies]
    if (
        not all(ready)
        or tuple(r["role"] for r in ready) != ROLES
        or len({r["policy_sha256"] for r in ready}) != len(ROLES)
        or any(
            len({r[field] for r in ready}) != 1
            for field in ("fingerprint", "unsigned_sha256", "record_sha256", "bip143_all")
        )
    ):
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


def _build_signed_1in_p2wpkh_tx(node: IsolatedBitcoind, prev_txid: str, prev_vout: int, outputs: List[Dict[str, Any]]) -> bytes:
    """Create, sign via disposable wallet, check mempool-standard acceptance, and return raw signed bytes."""
    draft = node.wallet_rpc.call(
        "createrawtransaction", [{"txid": prev_txid, "vout": prev_vout}], outputs
    )
    signed = node.wallet_rpc.call("signrawtransactionwithwallet", draft)
    assert signed["complete"], signed
    accept = node.rpc.call("testmempoolaccept", [signed["hex"]])[0]
    assert accept["allowed"] is True, accept
    return bytes.fromhex(signed["hex"])


def prove_v2_suite(
    root: Path,
    gen_bin: Path,
    whir: ShzWhirClient,
    pub_records: Dict[str, bytes],
    witnesses: Dict[str, bytes],
    report: Dict[str, Any],
) -> Tuple[Dict[str, bytes], Dict[str, Path]]:
    proofs: Dict[str, bytes] = {}
    vk_paths: Dict[str, Path] = {}
    report["v2_proofs"] = {}
    for key in V2_PROOF_ORDER:
        spec = V2_PROOF_SPECS[key]
        pub_p = root / f"{key}.pub"
        wit_p = root / f"{key}.wit"
        vk_p = root / f"{key}.vk"
        prf_p = root / f"{key}.shzw01"
        pub_p.write_bytes(pub_records[key])
        wit_p.write_bytes(witnesses[key])
        print(f"Proving V2 WHIR circuit {spec['cli']} ({spec['relation_id']}) on CPU...", file=sys.stderr, flush=True)
        res = subprocess.run(
            [str(gen_bin), spec["cli"], "prove", str(pub_p), str(wit_p), str(vk_p), str(prf_p)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=1200,
            check=True,
        )
        stats = strict_json(res.stdout)
        vk_bytes = vk_p.read_bytes()
        assert stats["vk_sha256"] == digest(vk_bytes) == spec["vk_pin"], (key, stats["vk_sha256"], spec["vk_pin"])
        status, gate = whir.run_soundness_gate(
            vk_path=vk_p, relation_id=spec["relation_id"], profile_id=PROFILE, strict_interactive=True
        )
        assert status == 0 and gate["gate_passed"] is True, (key, gate)
        status, controls = whir.run_parser_controls(prf_p)
        assert status == 0 and controls["parser_negatives_rejected"] == 16, (key, controls)
        env_bytes = prf_p.read_bytes()
        proofs[key] = env_bytes
        vk_paths[key] = vk_p
        report["v2_proofs"][key] = {
            "cli": spec["cli"],
            "relation_id": spec["relation_id"],
            "record_sha256": digest(pub_records[key]),
            "envelope_sha256": digest(env_bytes),
            "envelope_bytes": len(env_bytes),
            "vk_sha256": spec["vk_pin"],
            "vk_bytes": len(vk_bytes),
            "constraints": stats["shape"]["constraints"],
            "num_vars": stats["shape"]["num_vars"],
            "max_nnz": stats["shape"]["max_nnz"],
            "value_domain_size": stats["shape"]["value_domain_size"],
            "peak_rss_bytes": stats["peak_rss_bytes"],
            "strict_interactive_passed": True,
            "interactive_union_bound_bits": gate["layer_1_interactive_rs_iop"]["interactive_union_bound_bits"],
            "rom_with_pow_union_bound_bits": gate["layer_2_fiat_shamir_rom"]["rom_with_pow_union_bound_bits"],
            "composed_classical_merkle_bits": gate["layer_3_hash_commitments"]["composed_classical_merkle_bits"],
            "parser_controls_rejected": 16,
        }
        print(
            f"  {key} proved & gated: {stats['shape']['constraints']} cons, "
            f"RSS={stats['peak_rss_bytes'] / (1024**3):.2f} GiB, "
            f"proof={len(env_bytes)} B, pin={spec['vk_pin'][:16]}...",
            file=sys.stderr,
            flush=True,
        )
    return proofs, vk_paths


def negative_controls_v2(
    root: Path,
    pipes,
    node: IsolatedBitcoind,
    request: Dict[str, Any],
    espresso_proof: bytes,
    v2_proofs: Dict[str, bytes],
    oracle,
    config: Dict[str, Any],
    tl: TradeLayerRustHarness,
    whir: ShzWhirClient,
    report: Dict[str, Any],
    tip_hash_at_proof: str,
):
    def refuse(name, req=request, esp=espresso_proof, proofs=v2_proofs, expected=None):
        print("Testing V2 refusal", name, file=sys.stderr, flush=True)
        before = journals(root)
        responses, _ = attempt_v2(pipes, req, esp, proofs)
        after = journals(root)
        assert before == after, name
        assert all(set(r) == {"refused", "releases"} and r["releases"] == 0 for r in responses), (name, responses)
        reasons = [r["refused"] for r in responses]
        if expected:
            assert all(reason == expected for reason in reasons), (name, reasons)
        report["negative_controls"][name] = {
            "refusals": dict(zip(ROLES, reasons)),
            "signatures": 0,
            "journals_before_sha256": digest(json.dumps(before, sort_keys=True).encode()),
            "journals_after_sha256": digest(json.dumps(after, sort_keys=True).encode()),
        }

    stmt = request["statement"]
    votes = request["attestations"]
    refuse("missing_attestations", {**request, "attestations": []}, expected="missing quorum")
    refuse("one_vote", {**request, "attestations": votes[:1]}, expected="missing quorum")
    refuse("duplicate_vote", {**request, "attestations": [votes[0]] * 2}, expected="invalid oracle member")
    refuse("forged_attestation", {**request, "attestations": [votes[0], dict(votes[1], signature="00" * 64)]},
           expected="unauthenticated checkpoint")
    refuse("missing_espresso_proof", esp=b"", expected="missing or oversized proof")
    bad_esp = bytearray(espresso_proof)
    bad_esp[-17] ^= 0x55
    refuse("corrupt_espresso_proof", esp=bytes(bad_esp), expected="WHIR exit 3")

    # Tampered oracle_handoff_digest breaks oracle_top binding immediately!
    bad_h = bytearray.fromhex(request["oracle_handoff_digest"])
    bad_h[0] ^= 0x01
    refuse("tampered_oracle_handoff_digest", {**request, "oracle_handoff_digest": bad_h.hex()},
           expected="oracle_top public inputs mismatch")

    # Statement & raw tx tampering controls
    for key, bad in (
        ("fraud_halted", True),
        ("freshness_max_blocks", 1000),
        ("oracle_epoch", 0),
        ("attestation_root", "33" * 32),
        ("state_root_prev", "aa" * 32),
        ("state_root_next", "bb" * 32),
        ("funding_set_root", "99" * 32),
        ("expiry_height", node.height() - 1),
        ("soundness_regime", "CapacityBound"),
    ):
        refuse("wrong_" + key, {**request, "statement": {**stmt, key: bad}})

    raw = bytes.fromhex(request["unsigned_tx"])
    for name, offset in (("amount", 88), ("recipient", 100), ("marker", 131), ("residual", 163), ("locktime", 206)):
        alt = bytearray(raw)
        alt[offset] ^= 1
        refuse("changed_tx_" + name, {**request, "unsigned_tx": alt.hex()}, expected="TransactionMismatch")

    # Valid different statement proved under Espresso STILL fails v2 proof bindings!
    changed = dict(stmt, expiry_height=stmt["expiry_height"] + 1)
    valid, changed_record = reconstruct(config, changed, raw, node.height(), tl.call)
    different = dict(
        request,
        statement=changed,
        attestations=oracle_votes(oracle, valid, config["genesis"]),
    )
    (root / "other.record").write_bytes(changed_record)
    whir.prove_espresso(
        record_path=root / "other.record",
        out_envelope_path=root / "other.proof",
        vk_out_path=root / "other.vk",
        profile=PROFILE,
    )
    refuse("different_proved_espresso_rejected_by_v2", different, esp=(root / "other.proof").read_bytes(),
           expected="oracle_top public inputs mismatch")

    # Per-circuit missing, corrupt, and cross-circuit swap refusal controls for ALL 5 V2 proofs!
    for idx, k in enumerate(V2_PROOF_ORDER):
        refuse(f"missing_v2_{k}", proofs={**v2_proofs, k: b""}, expected="missing or oversized proof")
        other_k = V2_PROOF_ORDER[(idx + 1) % len(V2_PROOF_ORDER)]
        refuse(f"swapped_v2_{k}_with_{other_k}", proofs={**v2_proofs, k: v2_proofs[other_k]},
               expected=f"{k} public inputs mismatch")
        corrupt = bytearray(v2_proofs[k])
        corrupt[-17] ^= 0x55
        refuse(f"corrupt_v2_{k}", proofs={**v2_proofs, k: bytes(corrupt)}, expected="WHIR exit 3")

    # Independent VK / binary pin divergence on guardian1 MUST abort all 3 signers before any reservation!
    path = root / "guardian1" / "policy.json"
    original = path.read_bytes()
    orig_obj = strict_json(original)
    div_cases = [
        ("vk_sha256", {**orig_obj, "vk_sha256": "00" * 32}, "untrusted verification key"),
        ("general_proof_bin_sha256", {**orig_obj, "general_proof_bin_sha256": "00" * 32}, "untrusted general proof binder"),
        ("policy_revision", {**orig_obj, "policy_revision": 2}, "policy registration mismatch"),
    ]
    for k in V2_PROOF_ORDER:
        bad_pins = {**orig_obj["v2_vk_sha256"], k: "00" * 32}
        div_cases.append((f"v2_vk_pin_{k}", {**orig_obj, "v2_vk_sha256": bad_pins}, "untrusted verification key"))
    for name, mutated, expected in div_cases:
        try:
            path.write_text(json.dumps(mutated))
            refuse("independent_" + name)
            assert report["negative_controls"]["independent_" + name]["refusals"] == {
                "guardian0": "aborted",
                "guardian1": expected,
                "pqsb": "aborted",
            }
        finally:
            path.write_bytes(original)

    # LIVE FRESHNESS CONTROL 1: Mine 1 more block (delta=3 <= 6 -> still fresh, NOT stale!)
    # Every signer rebuilds `chain_freshness` from its OWN live RPC tip (delta=3), so the delta=2 proof MUST fail!
    extra1 = node.mine_blocks(1)
    refuse("live_tip_moved_mismatch_chain_freshness", expected="chain_freshness public inputs mismatch")
    # LIVE FRESHNESS CONTROL 2: Mine 4 more blocks (delta=7 > 6 -> stale checkpoint!)
    node.mine_blocks(4)
    refuse("stale_live_tip_delta_7", expected="stale checkpoint")
    report["stale_height_tested"] = node.height()
    # Restore disposable tip branch back to exact proved tip (`delta = 2`).
    node.rpc.call("invalidateblock", extra1[0])
    assert node.best_block_hash() == tip_hash_at_proof


def run_general_v2_demo(signet_dir: Path) -> Dict[str, Any]:
    if not __debug__:
        raise RuntimeError("harness requires assertions enabled")
    gen_bin = Path(os.environ["TL_GENERAL_PROOF_BIN"]).resolve(strict=True)
    gen_bin_sha = digest(gen_bin.read_bytes())

    report: Dict[str, Any] = {
        "schema": "tl-espresso-whir-general-v2-report",
        "mode": "signet_general_v2",
        "qualification": {
            k: False
            for k in (
                *FLAGS,
                "mainnet_funded_verdict_binding",
                "production_qualified",
                "full_economic_transition_proved",
            )
        },
        "negative_controls": {},
        "pqsb_test_limits": True,
    }
    signet_dir.mkdir(parents=True, exist_ok=True)
    node = FastSignetNode(signet_dir)
    report["network"] = node.chain
    report["signet_datadir"] = str(node.datadir)
    tl = TradeLayerRustHarness(TL_BIN)

    with tempfile.TemporaryDirectory(prefix="tl-v2-isolated-") as temp:
        root = Path(temp)
        workers = []
        pipes = []
        try:
            node.start()
            print("Isolated challenge-51 Signet node started for V2 general proof run", file=sys.stderr, flush=True)
            info = node.rpc.call("getnetworkinfo")
            assert node.genesis_hash == isolated_chain(node.rpc, "signet") == SIGNET_GENESIS
            report.update(
                bitcoind=node.version,
                genesis_hash=node.genesis_hash,
                signet_challenge="51",
                networkactive=info["networkactive"],
                connections=info["connections"],
                acceptnonstdtxn=0,
            )
            for role in ROLES:
                (root / role).mkdir(mode=0o700)

            whir = ShzWhirClient(
                prover_bin=SHZ_WHIR_PROVER_BIN, verifier_bin=SHZ_WHIR_VERIFIER_BIN, timeout_secs=900
            )
            verifier_pin = digest(whir.verifier_bin.read_bytes())
            guardians = guardian_keys(root)
            guard_script = guardian_script(guardians)
            oracle = [Ed25519PrivateKey.generate() for _ in range(3)]
            oracle_keys_hex = [
                k.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw).hex()
                for k in oracle
            ]

            queue = HdSegWitPqsbVaultQueue(
                vault_dir=root / "pqsb" / "vaults",
                network="signet",
                test_limits=True,
                ots_ledger_path=root / "pqsb" / "ots.json",
                scrypt_n=N_MIN_V2,
            )
            passphrase = secrets.token_hex(32)
            (root / "pqsb" / "passphrase").write_text(passphrase)
            fixture_seed = secrets.token_bytes(32)
            queue.initialize_seed(passphrase, seed_bytes=fixture_seed)
            w1, w2 = queue.ensure_pre_derived_reserve(passphrase)

            # 1. Fund PQSB (990,000) + guardian (10,000) in deposit_tx, plus Alice's & Bob's UTXOs for general txs!
            alice_addr, alice_spk = _new_p2wpkh_recipient(node)
            bob_addr, bob_spk = _new_p2wpkh_recipient(node)
            # Ensure alice_spk != bob_spk
            assert alice_spk != bob_spk and len(alice_spk) == 22 and len(bob_spk) == 22

            dep_draft = node.wallet_rpc.call(
                "createrawtransaction",
                [],
                [
                    {w1.bech32_address: 990_000 / 1e8},
                    {bitcoin.p2wsh_address("signet", guard_script): 10_000 / 1e8},
                ],
            )
            dep_funded = node.wallet_rpc.call("fundrawtransaction", dep_draft)
            dep_signed = node.wallet_rpc.call("signrawtransactionwithwallet", dep_funded["hex"])
            assert dep_signed["complete"] and node.rpc.call("testmempoolaccept", [dep_signed["hex"]])[0]["allowed"]
            dep_txid = node.rpc.call("sendrawtransaction", dep_signed["hex"])

            # Fund Alice with 2 separate confirmed 20,000-sat P2WPKH UTXOs (two independent parent txs!)
            def _fund_single_utxo(addr: str, sats: int) -> str:
                dr = node.wallet_rpc.call("createrawtransaction", [], [{addr: sats / 1e8}])
                fn = node.wallet_rpc.call("fundrawtransaction", dr)
                sg = node.wallet_rpc.call("signrawtransactionwithwallet", fn["hex"])
                assert sg["complete"] and node.rpc.call("testmempoolaccept", [sg["hex"]])[0]["allowed"]
                return node.rpc.call("sendrawtransaction", sg["hex"])

            parent_alice_0_txid = _fund_single_utxo(alice_addr, 20_000)
            parent_alice_1_txid = _fund_single_utxo(alice_addr, 20_000)
            parent_bob_txid = _fund_single_utxo(bob_addr, 15_000)

            # Mine deposit block (height 111) + 6 confirmation blocks -> prev_height = 117 (7 confs on deposit!)
            dep_block_hash = node.mine_blocks(1)[0]
            dep_height = node.height()
            node.mine_blocks(6)
            prev_height = node.height()
            prev_block_hash = node.best_block_hash()
            assert prev_height - dep_height == 6

            dep_info = node.rpc.call("getrawtransaction", dep_txid, True, dep_block_hash)
            assert dep_info["confirmations"] == 7
            prevouts = []
            for spk, amt in ((w1.script_pubkey, 990_000), (p2wsh_script_pubkey(guard_script), 10_000)):
                idx = next(o["n"] for o in dep_info["vout"] if o["scriptPubKey"]["hex"] == spk.hex())
                prevouts.append(dict(txid=dep_txid, vout=idx, sats=amt, script=spk.hex()))

            def _find_vout(p_txid: str, spk: bytes, sats: int) -> int:
                p_info = node.rpc.call("getrawtransaction", p_txid, True, dep_block_hash)
                return next(
                    o["n"]
                    for o in p_info["vout"]
                    if o["scriptPubKey"]["hex"] == spk.hex() and round(o["value"] * 1e8) == sats
                )

            alice_vout_0 = _find_vout(parent_alice_0_txid, alice_spk, 20_000)
            alice_vout_1 = _find_vout(parent_alice_1_txid, alice_spk, 20_000)
            bob_vout = _find_vout(parent_bob_txid, bob_spk, 15_000)

            # 2. Issue multi-holder deposit receipt at prev_height (117): Alice holds 990,000 property-164 atoms.
            issued = tl.call(
                dict(
                    SIGNET_CONTEXT,
                    cmd="general_issue_deposit",
                    vault_prevout=prevouts[0],
                    destination=alice_spk.hex(),
                    block_height=prev_height,
                    block_hash=prev_block_hash,
                )
            )
            assert issued["ok"] is True and issued["supplyAtoms"] == "990000"
            dep_rid_hex = issued["depositReceiptId"]
            dep_rid_bytes = bytes.fromhex(dep_rid_hex)

            # 3. Broadcast 3 real mempool-standard (-acceptnonstdtxn=0!) txs for the general checkpoint block:
            #    - tx1: ordinary non-TL BTC spend (Bob -> fresh addr)
            #    - tx2: real `tlS2` SEND (Alice -> Bob 300,000 sats)
            #    - tx3: real `tlR2` partial REDEEM (Alice burns 400,000 sats, retaining 290,000; Bob=300,000; supply=590,000!)
            non_tl_dest, _ = _new_p2wpkh_recipient(node)
            tx1_raw = _build_signed_1in_p2wpkh_tx(
                node, parent_bob_txid, bob_vout, [{non_tl_dest: 12_000 / 1e8}]
            )
            send_spk = make_tl_send_spk(bob_spk, 300_000)
            tx2_raw = _build_signed_1in_p2wpkh_tx(
                node,
                parent_alice_0_txid,
                alice_vout_0,
                [{"data": send_spk[2:].hex()}, {alice_addr: 17_000 / 1e8}],
            )
            redeem_spk = make_tl_redeem_spk(dep_rid_bytes, 400_000)
            tx3_raw = _build_signed_1in_p2wpkh_tx(
                node,
                parent_alice_1_txid,
                alice_vout_1,
                [{"data": redeem_spk[2:].hex()}, {alice_addr: 17_000 / 1e8}],
            )
            for raw_b in (tx1_raw, tx2_raw, tx3_raw):
                node.rpc.call("sendrawtransaction", raw_b.hex())

            # Mine the real general TradeLayer checkpoint block (height 118, 4 txs total!) + 2 freshness blocks (tip 120)!
            ckpt_block_hash = node.mine_blocks(1)[0]
            ckpt_height = node.height()
            assert ckpt_height == prev_height + 1
            node.mine_blocks(2)
            tip_height = node.height()
            tip_hash = node.best_block_hash()
            tip_hdr = node.rpc.call("getblockheader", tip_hash, True)
            tip_time = int(tip_hdr["time"])
            fresh_delta = tip_height - ckpt_height
            assert fresh_delta == 2

            # Parse the exact mined checkpoint block from Core RPC and apply it to Rust!
            ckpt_blk = node.rpc.call("getblock", ckpt_block_hash, 2)
            assert len(ckpt_blk["tx"]) == 4, len(ckpt_blk["tx"])
            ckpt_nonwit_txs = [strip_segwit(bytes.fromhex(t["hex"])) for t in ckpt_blk["tx"]]
            parent_by_txid = {}
            for t in ckpt_blk["tx"][1:]:
                p_txid = t["vin"][0]["txid"]
                if p_txid not in parent_by_txid:
                    p_raw = bytes.fromhex(node.rpc.call("getrawtransaction", p_txid, False))
                    parent_by_txid[p_txid] = strip_segwit(p_raw)
            rust_txs, slot_meta = parse_general_block_txs(ckpt_nonwit_txs, parent_by_txid)
            batch_digest = compute_block_tx_batch_digest(rust_txs)

            applied = tl.call(
                dict(
                    SIGNET_CONTEXT,
                    cmd="general_apply_block",
                    block_height=ckpt_height,
                    block_hash=ckpt_block_hash,
                    txs=rust_txs,
                )
            )
            assert applied["ok"] is True, applied
            assert applied["supplyAtoms"] == "590000"
            assert applied["lastBlock"]["blockTxBatchDigest"] == batch_digest.hex()
            assert applied["lastBlock"]["withdrawalHolder"] == alice_spk.hex()
            assert applied["lastBlock"]["withdrawalAmountSats"] == 400_000
            event_v2_hex = applied["lastBlock"]["redemptionEvent"]
            print(
                f"Mined general TradeLayer block at height {ckpt_height} (4 txs: coinbase, non-TL, tlS2 300k, tlR2 partial 400k; "
                f"remaining supply 590k across 2 holders) + 2 freshness blocks (live tip {tip_height})",
                file=sys.stderr,
                flush=True,
            )

            # 4. Build partial PQSB withdrawal tx (400,000 sats to Alice, 1-sat event_v2 marker, 597,499 residual >= 590,000, 2,500 fee)
            paid_sats = 400_000
            marker = b"\x6a\x61\x20" + bytes.fromhex(event_v2_hex)
            payouts = [(paid_sats, alice_spk), (1, marker)]
            residual_sats = 1_000_000 - 2500 - paid_sats - 1
            assert residual_sats == 597_499 and residual_sats >= 590_000

            tx = bitcoin.Tx(2, 0)
            tx.inputs = [bitcoin.Input(dep_txid, p["vout"], seq) for p, seq in zip(prevouts, [0x8000_0001, 7])]
            tx.outputs = [*payouts, (residual_sats, w2.script_pubkey)]
            fixture_lock = queue._derive_tag_lock_from_seed(fixture_seed, w1.index)
            assert fixture_lock.script == w1.witness_script
            solution, tries = fixture_lock.search(tx, 990_000, limit=1_000_000)
            assert solution and tx.inputs[0].sequence == 0x8000_0001 and not tx.inputs[0].witness
            assert 500_000_000 <= tx.locktime < tip_time
            del fixture_seed, fixture_lock, solution, passphrase
            raw_unsigned = tx.serialize(False)
            assert len(raw_unsigned) == 210

            # 5. Build statement, Espresso record, and ALL 5 V2 circuit public records + witnesses!
            funding = funding_root(prevouts, "signet")
            expiry_height = tip_height + 10
            stmt = dict(
                oracle_epoch=1,
                state_root_prev=issued["stateRoot"],
                state_root_next=applied["stateRoot"],
                oracle_mode="multi-attestor-quorum",
                oracle_quorum_id="tl-oracle-quorum-2of3-v1",
                attestation_root=quorum_root(oracle_keys_hex),
                checkpoint_height=ckpt_height,
                freshness_max_blocks=6,
                fraud_halted=False,
                funding_set_root=funding,
                funding_total_sats=1_000_000,
                payouts=[dict(amount_sats=n, script_pubkey_hex=s.hex()) for n, s in payouts],
                ordered_payout_vector_hash_v2=compute_ordered_payout_vector_hash_v2(payouts),
                residual_vault_id=w2.vault_id,
                residual_profile=PROFILE_SEGWIT_P2WSH_TAGS_V1,
                residual_sats=residual_sats,
                fee_sats=2500,
                expiry_height=expiry_height,
                timelocked_unwind=True,
                whir_program_id=REL_ESPRESSO_RELEASE_V1_ID,
                soundness_regime="JohnsonBound",
            )

            general_meta = {
                "deposit_height": dep_height,
                "deposit_block": dep_block_hash,
                "initial_holder": alice_spk.hex(),
                "bob_holder": bob_spk.hex(),
                "issued": issued,
                "applied": applied,
                "block_txs": rust_txs,
            }
            config = dict(
                mode="signet_general_v2",
                network="signet",
                signet_challenge="51",
                genesis=SIGNET_GENESIS,
                prevouts=prevouts,
                guardians=guardians,
                oracle_keys=oracle_keys_hex,
                previous=issued["stateRoot"],
                next=applied["stateRoot"],
                epoch=1,
                halted=False,
                checkpoint_height=ckpt_height,
                checkpoint_block=ckpt_block_hash,
                lock_time=tx.locktime,
                vault_script=w1.witness_script.hex(),
                residual_script=w2.witness_script.hex(),
                verifier=str(whir.verifier_bin.resolve()),
                verifier_sha256=verifier_pin,
                vk=str(root / "espresso.vk"),
                vk_sha256=VK_PIN,
                general=general_meta,
                general_proof_bin=str(gen_bin),
                general_proof_bin_sha256=gen_bin_sha,
                v2_vks={k: str(root / f"{k}.vk") for k in V2_PROOF_ORDER},
                v2_vk_sha256={k: V2_PROOF_SPECS[k]["vk_pin"] for k in V2_PROOF_ORDER},
            )

            validated, espresso_record = reconstruct(config, stmt, raw_unsigned, tip_height, tl.call)
            votes = oracle_votes(oracle, validated, SIGNET_GENESIS)

            # Build real header chain bytes (`dep_height..=tip_height`) from Core RPC!
            headers_80 = []
            for h in range(dep_height, tip_height + 1):
                bh = node.rpc.call("getblockhash", h)
                headers_80.append(bytes.fromhex(node.rpc.call("getblockheader", bh, False)))
            dep_hdr_info = node.rpc.call("getblockheader", dep_block_hash, True)
            ckpt_hdr_info = node.rpc.call("getblockheader", ckpt_block_hash, True)
            dep_merkle_wire = bytes.fromhex(dep_hdr_info["merkleroot"])[::-1]
            ckpt_merkle_wire = bytes.fromhex(ckpt_hdr_info["merkleroot"])[::-1]

            # Build deposit block txids + non-witness dep_tx
            dep_blk = node.rpc.call("getblock", dep_block_hash, 1)
            dep_block_txids_wire = [bytes.fromhex(t)[::-1] for t in dep_blk["tx"]]
            dep_tx_index = dep_blk["tx"].index(dep_txid)
            dep_tx_nonwit = strip_segwit(bytes.fromhex(dep_info["hex"]))

            # Compute oracle handoff bridging oracle_top and oracle_bot
            oracle_pub128 = build_oracle_public128(
                genesis_hex=SIGNET_GENESIS,
                attestation_root_hex=stmt["attestation_root"],
                checkpoint_digest_hex=validated["checkpointDigest"],
                statement_digest_hex=validated["statementDigest"],
            )
            oracle_top_wit = build_oracle_top_witness(oracle_keys=oracle_keys_hex, attestations=votes)
            (root / "ora128.pub").write_bytes(oracle_pub128)
            (root / "ora226.wit").write_bytes(oracle_top_wit)
            ho_res = subprocess.run(
                [
                    str(gen_bin),
                    "oracle-handoff",
                    str(root / "ora128.pub"),
                    str(root / "ora226.wit"),
                    str(root / "ora_top.pub"),
                    str(root / "ora_bot.pub"),
                    str(root / "ora_bot.wit"),
                ],
                stdout=subprocess.PIPE,
                check=True,
                timeout=30,
            )
            ho_json = strict_json(ho_res.stdout)
            oracle_handoff_hex = ho_json["handoff_digest"]

            pre_holders = [(b["account"], int(b["atoms"])) for b in issued["balances"]]
            post_holders = [(b["account"], int(b["atoms"])) for b in applied["balances"]]

            pub_records = {
                "oracle_top": (root / "ora_top.pub").read_bytes(),
                "oracle_bot": (root / "ora_bot.pub").read_bytes(),
                "chain_freshness": build_chain_freshness_public(
                    deposit_height=dep_height,
                    deposit_block_hash=dep_block_hash,
                    prev_height=prev_height,
                    prev_block_hash=prev_block_hash,
                    checkpoint_height=ckpt_height,
                    checkpoint_block_hash=ckpt_block_hash,
                    live_tip_height=tip_height,
                    live_tip_hash=tip_hash,
                    live_tip_timestamp=tip_time,
                    expiry_height=expiry_height,
                    tx_locktime=tx.locktime,
                    deposit_merkle_root_wire=dep_merkle_wire,
                    checkpoint_merkle_root_wire=ckpt_merkle_wire,
                ),
                "block_inclusion": build_block_inclusion_public(
                    deposit_merkle_root_wire=dep_merkle_wire,
                    checkpoint_merkle_root_wire=ckpt_merkle_wire,
                    prevouts=prevouts,
                    block_tx_batch_digest=batch_digest,
                ),
                "block_state": build_block_state_public(
                    prevouts=prevouts,
                    deposit_receipt_id_hex=dep_rid_hex,
                    prev_height=prev_height,
                    prev_block_hash=prev_block_hash,
                    pre_state_root_hex=issued["stateRoot"],
                    checkpoint_height=ckpt_height,
                    checkpoint_block_hash=ckpt_block_hash,
                    post_state_root_hex=applied["stateRoot"],
                    block_tx_batch_digest_hex=batch_digest.hex(),
                    attestation_root_hex=stmt["attestation_root"],
                    expiry_height=expiry_height,
                    checkpoint_digest_hex=validated["checkpointDigest"],
                    statement_digest_hex=validated["statementDigest"],
                    unsigned_tx=raw_unsigned,
                ),
            }
            witnesses = {
                "oracle_top": oracle_top_wit,
                "oracle_bot": (root / "ora_bot.wit").read_bytes(),
                "chain_freshness": build_chain_freshness_witness(
                    headers_80=headers_80, conf_count=prev_height - dep_height, fresh_delta=fresh_delta
                ),
                "block_inclusion": build_block_inclusion_witness(
                    dep_tx_nonwit=dep_tx_nonwit,
                    dep_tx_index=dep_tx_index,
                    dep_block_txids_wire=dep_block_txids_wire,
                    ckpt_txs_nonwit=ckpt_nonwit_txs,
                    slot_meta=slot_meta,
                ),
                "block_state": build_block_state_witness(
                    initial_holder_hex=alice_spk.hex(),
                    pre_holders=pre_holders,
                    pre_receipts=issued["receipts"],
                    pre_fee_sink=int(issued["feeSinkAtoms"]),
                    txs=rust_txs,
                    post_holders=post_holders,
                    post_receipts=applied["receipts"],
                    post_fee_sink=int(applied["feeSinkAtoms"]),
                ),
            }

            # 6. Prove ALL 6 WHIR proofs on CPU!
            (root / "espresso.record").write_bytes(espresso_record)
            esp_proved = whir.prove_espresso(
                record_path=root / "espresso.record",
                out_envelope_path=root / "espresso.shzw01",
                vk_out_path=root / "espresso.vk",
                profile=PROFILE,
            )
            assert esp_proved["vk_sha256"] == VK_PIN
            espresso_proof = (root / "espresso.shzw01").read_bytes()
            status, gate = whir.run_soundness_gate(vk_path=root / "espresso.vk", strict_interactive=True)
            assert status == 0 and gate["gate_passed"] is True
            status, controls = whir.run_parser_controls(root / "espresso.shzw01")
            assert status == 0 and controls["parser_negatives_rejected"] == 16
            print("Espresso WHIR release proof generated & gated under pinned VK", file=sys.stderr, flush=True)

            v2_proofs, _ = prove_v2_suite(root, gen_bin, whir, pub_records, witnesses, report)

            # 7. Provision 3 independent signer policies & launch 3 separate signer worker processes!
            make_policy(root, config)
            relay = DirectMinerRelay(
                relay_ledger_path=root / "relay.json",
                transport="dry_run",
                public_broadcast_fn=lambda hx: node.rpc.call("sendrawtransaction", hx),
            )
            request = dict(
                unsigned_tx=raw_unsigned.hex(),
                statement=stmt,
                attestations=votes,
                oracle_handoff_digest=oracle_handoff_hex,
            )
            report.update(
                statement=stmt,
                general=general_meta,
                oracle_keys=oracle_keys_hex,
                attestations=votes,
                oracle_handoff_digest=oracle_handoff_hex,
                prevouts=prevouts,
                deposit_block=dep_block_hash,
                deposit_height=dep_height,
                checkpoint_block=ckpt_block_hash,
                checkpoint_height=ckpt_height,
                live_tip_height=tip_height,
                live_tip_hash=tip_hash,
                live_tip_timestamp=tip_time,
                freshness_delta=fresh_delta,
                statement_digest=validated["statementDigest"],
                checkpoint_digest=validated["checkpointDigest"],
                unsigned_tx=raw_unsigned.hex(),
                guardians=guardians,
                whir_record_sha256=digest(espresso_record),
                verifier_sha256=verifier_pin,
                prover_sha256=digest(whir.prover_bin.read_bytes()),
                general_proof_bin_sha256=gen_bin_sha,
                prover_backend=esp_proved["backend"],
                search_tries=tries,
            )

            ctx = multiprocessing.get_context("spawn")
            for role in ROLES:
                parent_pipe, child = ctx.Pipe()
                proc = ctx.Process(target=worker_v2, args=(root / role, node.rpc, child))
                proc.start()
                child.close()
                workers.append(proc)
                pipes.append(parent_pipe)
            assert len({p.pid for p in workers}) == len(ROLES)
            for role, pipe in zip(ROLES, pipes):
                assert receive(pipe) == {"initialized": role}
            report["worker_processes"] = len(workers)
            report["general_block_replayed_by"] = list(ROLES)
            report["initial_journals"] = journals(root)

            # 8. Exercise comprehensive V2 refusal controls across all 3 signers & all 6 proofs!
            negative_controls_v2(
                root, pipes, node, request, espresso_proof, v2_proofs, oracle, config, tl, whir, report, tip_hash
            )
            print(f"All {len(report['negative_controls'])} V2 refusal controls passed cleanly!", file=sys.stderr, flush=True)
            assert journals(root) == report["initial_journals"]

            # 9. Positive release across all 3 independent signers!
            replies, approvals = attempt_v2(pipes, request, espresso_proof, v2_proofs)
            assert all(r["releases"] == 1 for r in replies), [r.get("refused") for r in replies]
            report["signers"] = {
                role: {**a, "releases": r["releases"]} for role, a, r in zip(ROLES, approvals, replies)
            }
            for approval in approvals:
                for k in V2_PROOF_ORDER:
                    assert approval["v2_record_sha256"][k] == report["v2_proofs"][k]["record_sha256"]
                    assert approval["v2_receipts"][k]["envelope_sha256"] == digest(v2_proofs[k])
                    assert approval["v2_receipts"][k]["vk_sha256"] == V2_PROOF_SPECS[k]["vk_pin"]

            signed = bytes.fromhex(replies[2]["signed_tx"])
            final = bitcoin.parse_tx(signed)
            assert final.serialize(False) == raw_unsigned and final.txid() == tx.txid()
            verify_guardians(config, final, final.inputs[1].witness[1:3])
            assert final.inputs[1].witness[-1] == guard_script
            report["guardian_signatures"] = [r["signature"] for r in replies[:2]]
            report["signed_journals"] = journals(root)

            # Replay refused after signing!
            retry, _ = attempt_v2(pipes, request, espresso_proof, v2_proofs)
            assert all(r == {"refused": "already reserved", "releases": 0} for r in retry)
            assert journals(root) == report["signed_journals"]
            report["replay_refused_unchanged"] = True

            # Mine partial PQSB withdrawal on isolated challenge-51 Signet & verify outputs + backing!
            verdict = node.rpc.call("testmempoolaccept", [signed.hex()])[0]
            assert verdict["allowed"] is False and verdict["reject-reason"] == "scriptpubkey", verdict
            outpoint = f"{dep_txid}:{prevouts[0]['vout']}"
            relay.ots_ledger.record_relay_submission(
                vault_id=w1.vault_id,
                outpoint=outpoint,
                txid=tx.txid(),
                relay_channel="private-signet-51",
                raw_tx_sha256=digest(signed),
            )
            spend_block = node.mine_withdrawal(signed)
            mined = node.rpc.call("getrawtransaction", tx.txid(), True, spend_block)
            assert mined["hex"] == signed.hex() and mined["confirmations"] == 1
            assert all(node.rpc.call("gettxout", dep_txid, p["vout"]) is None for p in prevouts)
            for i, (sats, spk) in enumerate(tx.outputs):
                coin = node.rpc.call("gettxout", tx.txid(), i)
                if i == 1:
                    assert coin is None and mined["vout"][i]["scriptPubKey"]["hex"] == marker.hex()
                    assert round(mined["vout"][i]["value"] * 1e8) == 1
                    continue
                assert coin["scriptPubKey"]["hex"] == spk.hex() and round(coin["value"] * 1e8) == sats
            assert sum(s for s, _ in tx.outputs) + stmt["fee_sats"] == 1_000_000

            # Confirm exact bytes in all 3 Espresso SQLite journals
            report["journal_events"] = {}
            for role, approval in zip(ROLES, approvals):
                ledger = DurableSQLiteLedger(root / role / "espresso.sqlite")
                ledger.confirm_exact_bytes(w1.vault_id, signed, approval["fingerprint"])
                assert ledger.get_record(w1.vault_id).confirmed_bytes_sha256 == digest(signed)
                ledger.close()
                db = sqlite3.connect((root / role / "espresso.sqlite").as_uri() + "?mode=ro&immutable=1", uri=True)
                try:
                    events = db.execute(
                        "SELECT event_type, fingerprint, detail FROM events WHERE domain_id=? ORDER BY seq",
                        (w1.vault_id,),
                    ).fetchall()
                    assert events == [
                        ("register", None, approval["policy_sha256"]),
                        ("reserve", approval["fingerprint"], "sticky"),
                        ("confirm", approval["fingerprint"], digest(signed)),
                    ]
                    report["journal_events"][role] = events
                finally:
                    db.close()

            assert isolated_chain(node.rpc, "signet") == SIGNET_GENESIS
            report["settlement"] = dict(
                txid=tx.txid(),
                wtxid=mined["hash"],
                block=spend_block,
                height=node.height(),
                signed_sha256=digest(signed),
                policy_rejection=verdict["reject-reason"],
                mining_method="generateblock",
                mined_exact_bytes=True,
                confirmed_journals=journals(root),
                vsize=mined["vsize"],
                outputs_verified_sats=[n for n, _ in tx.outputs],
                remaining_supply_atoms=590_000,
                residual_vault_backing_sats=residual_sats,
            )

            # Save offline-verifiable V2 proof envelopes & public/witness bundle (zero private keys!)
            for k in V2_PROOF_ORDER:
                (FIXTURES / f"private_signet_general_v2_{k}.shzw01").write_bytes(v2_proofs[k])
            V2_BUNDLE.write_text(
                json.dumps(
                    {
                        "schema": "tl-whir-general-v2-offline-bundle",
                        "public_hex": {k: pub_records[k].hex() for k in V2_PROOF_ORDER},
                        "witness_hex": {k: witnesses[k].hex() for k in V2_PROOF_ORDER},
                    },
                    indent=2,
                )
                + "\n",
                encoding="utf-8",
            )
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
    V2_REPORT.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--signet-dir", type=Path, required=True, help="Parent dir for new isolated Signet V2 chain")
    print(json.dumps(run_general_v2_demo(parser.parse_args().signet_dir), indent=2))
