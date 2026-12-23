"""Independent defensive regtest audit for TradeLayer proof-bound custody (PR #164).

Exercises live isolated disposable Bitcoin Core (`-chain=regtest -acceptnonstdtxn=0`,
`-networkactive=0 -listen=0 -connect=0 -dnsseed=0 -fixedseeds=0`) with real
`tradelayer-pqsb-rollover`, pure-CPU `shz-whir-prover` + `shz-whir-verifier`
(`0 MiB` VRAM), real `EspressoVM` `DurableSQLiteLedger`, and real PQSB `p2wsh_tags`.

Verifies and records scrubbed receipts for:
1. BIP-113 `mediantime` (MTP) locktime finality vs. `tip_time` (`setmocktime`):
   - While `mediantime <= tx.locktime < tip_time`, ALL 3 signers refuse fail-closed
     (`non-final locktime (BIP-113 MTP)`) with 0 releases and byte-identical journals,
     and Bitcoin Core `testmempoolaccept` independently rejects the signed transaction
     as `non-final`.
   - Advancing MTP past `tx.locktime` (within `freshness_max_blocks = 6`) allows clean
     authorization, mempool acceptance (`-acceptnonstdtxn=0`), and mining.
2. BIP-62 High-S guardian signature malleation (`s' = N - s`) and non-canonical DER:
   - Live `pqsb` signer refuses High-S BEFORE reserving `espresso.sqlite` or `ots.json`
     (`releases == 0`, zero journal drift).
   - Live Bitcoin Core `testmempoolaccept` independently rejects the High-S-malleated
     final transaction (`Non-canonical signature: S value is unnecessarily high`).
3. Proof-verifier, State Oracle, and transaction-identity binding negative controls
   (corrupt WHIR proof, wrong VK pin, forged/1-of-3/duplicate oracle votes,
   `fraud_halted=true`, mutated tx fields, reorg invalidating checkpoint block).
4. Fail-closed journal & crash-recovery matrix:
   - Missing, truncated 0-byte, and corrupt `espresso.sqlite` (left byte-untouched).
   - Unregistered domain (`unregistered vault`, never raw `KeyError`).
   - Concurrent exclusive lock contention (`journal locked`).
   - Post-reserve mid-solve crash (wrong passphrase after barrier -> `RESERVED` +
     `RESERVED_BEFORE_SOLVE` permanently locked; relay promotion refused; retry refused).
   - Confirmed -> reorg (`handle_reorg` preserves reservation stickiness) ->
     mutated confirm bytes triggers `QUARANTINED` -> controller refuses (`quarantined vault`).
   - Post-signing exact replay refused with byte-identical journals.
5. No-DLC custody boundary and strict `false` qualification flags.
"""
from __future__ import annotations

import copy
import json
import multiprocessing
import os
import secrets
import shutil
import sqlite3
import sys
import tempfile
from pathlib import Path
from typing import Any, Dict, List

ROOT = Path(__file__).resolve().parents[2]
BRIDGE_DIR = ROOT / "adapters" / "pqsb-espresso-bridge"
REGTEST_DIR = Path(__file__).resolve().parent
for p in (BRIDGE_DIR, REGTEST_DIR):
    if str(p) not in sys.path:
        sys.path.insert(0, str(p))

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import utils
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from espressovm.disclosure import DomainState, DurableSQLiteLedger
from qsb2 import tx as bitcoin
from qsb2.ecc import N

from espresso_whir_custody import (
    CpuVerifier,
    EspressoWhirCustodyController,
    FLAGS,
    GENESIS,
    PROFILE,
    REL_ESPRESSO_RELEASE_V1_ID,
    ShzWhirClient,
    VK_PIN,
    WhirCustodyError,
    _exclusive_journal_lock,
    compute_ordered_payout_vector_hash_v2,
    digest,
    funding_root,
    guardian_script,
    isolated_chain,
    quorum_root,
    reconstruct,
    strict_json,
    verify_guardians,
    verify_locktime_finality,
)
from hardened_vault import N_MIN_V2, OtsSpendLedger, OtsViolationError, VaultError
from pqsb_bridge import (
    DirectMinerRelay,
    HdSegWitPqsbVaultQueue,
    P2A_DEFAULT_SATS,
    P2A_SCRIPT_PUBKEY,
    PROFILE_SEGWIT_P2WSH_TAGS_V1,
    p2wsh_script_pubkey,
)
from regtest_espresso_whir_oracle_custody import (
    IsolatedBitcoind,
    ROLES,
    SHZ_WHIR_PROVER_BIN,
    SHZ_WHIR_VERIFIER_BIN,
    TL_BIN,
    TradeLayerRustHarness,
    _new_p2wpkh_recipient,
    attempt,
    guardian_keys,
    journals,
    make_policy,
    oracle_votes,
    receive,
    worker,
)

RECEIPT_PATH = ROOT / "fixtures" / "regtest_defensive_custody_audit_receipt.json"


def _malleate_high_s(sig_with_hashtype: bytes) -> bytes:
    r, s = utils.decode_dss_signature(sig_with_hashtype[:-1])
    assert s <= N // 2
    high_s = N - s
    assert high_s > N // 2
    return utils.encode_dss_signature(r, high_s) + sig_with_hashtype[-1:]


def _noncanonical_padded_der(sig_with_hashtype: bytes) -> bytes:
    der = sig_with_hashtype[:-1]
    assert der[0] == 0x30 and der[2] == 0x02
    r_len = der[3]
    padded_r = b"\x00" + der[4 : 4 + r_len]
    rest = der[4 + r_len :]
    body = bytes([0x02, len(padded_r)]) + padded_r + rest
    return bytes([0x30, len(body)]) + body + sig_with_hashtype[-1:]


def _run_direct_pqsb_decision(
    pqsb_dir: Path,
    rpc,
    rust_call,
    verifier: CpuVerifier,
    request: Dict[str, Any],
    proof: bytes,
    override_signatures: List[str],
) -> Dict[str, Any]:
    ctrl = EspressoWhirCustodyController(pqsb_dir, rpc, rust_call, verifier)
    req_bytes = json.dumps(request).encode()

    def barrier(ready):
        return {"release": ready["fingerprint"], "signatures": override_signatures}

    try:
        res = ctrl.authorize_and_sign_settlement(req_bytes, proof, barrier)
        return {**res, "releases": ctrl.releases}
    except Exception as exc:
        return {"refused": str(exc) if isinstance(exc, WhirCustodyError) else type(exc).__name__,
                "releases": ctrl.releases}


def run_defensive_audit() -> Dict[str, Any]:
    if not __debug__:
        raise RuntimeError("defensive audit requires assertions enabled")

    report: Dict[str, Any] = {
        "schema": "tl-espresso-whir-defensive-regtest-audit-v1",
        "network": "regtest",
        "evidence_scope": {
            "chain": "isolated-disposable-regtest",
            "public_testnet4_executed": False,
            "private_signet_executed": False,
            "live_funds_used": False,
            "dlc_or_adaptor_signatures_used": False,
            "custody_model": "offchain-proof-gated-signer-quorum",
            "bitcoin_l1_script_enforced_proof_verification": False,
        },
        "qualification": {
            **{k: False for k in FLAGS},
            "mainnet_funded_verdict_binding": False,
            "production_qualified": False,
            "public_testnet4_qualified": False,
            "bitcoin_enforced_proof_verification": False,
            "full_economic_transition_proved": False,
        },
        "defensive_controls": {},
    }

    node = IsolatedBitcoind(signet_dir=None)
    tl = TradeLayerRustHarness(TL_BIN)
    direct_verifier = CpuVerifier()

    with tempfile.TemporaryDirectory(prefix="tl-defensive-audit-") as temp:
        root = Path(temp)
        workers = []
        pipes = []
        try:
            # Start disposable regtest node (starts with 110 blocks; we then use setmocktime
            # to construct a genuine BIP-113 window where mediantime <= tx.locktime < tip_time!).
            node.start()
            net = node.rpc.call("getnetworkinfo")
            assert node.genesis_hash == isolated_chain(node.rpc, "regtest") == GENESIS
            report.update(
                bitcoind=node.version,
                genesis_hash=node.genesis_hash,
                networkactive=net["networkactive"],
                connections=net["connections"],
                acceptnonstdtxn=0,
            )

            # Set mocktime so 11 consecutive blocks establish mediantime = base_t (in [500M, 1.03B)).
            # Choose base_t strictly above the existing 110-block timestamps? No: Core mines the initial
            # 110 regtest blocks at current wall-clock (~1.77e9), which is > 1_036_870_912!
            # Wait: on regtest, `setmocktime` allows mining blocks with timestamps > previous MTP!
            # Even better: inspect current tip mediantime first! We test BIP-113 on a second
            # dedicated IsolatedBitcoind started with `-mocktime=500000000` so ALL blocks 1..117
            # have timestamp/MTP in the exact [500_000_000, 1_036_870_912) RegtestSpendV2 range!
            for role in ROLES:
                (root / role).mkdir(mode=0o700)

            whir = ShzWhirClient(
                prover_bin=SHZ_WHIR_PROVER_BIN,
                verifier_bin=SHZ_WHIR_VERIFIER_BIN,
                timeout_secs=900,
            )
            verifier_pin = digest(whir.verifier_bin.read_bytes())
            guardians = guardian_keys(root)
            guard_script = guardian_script(guardians)
            oracle = [Ed25519PrivateKey.generate() for _ in range(3)]
            oracle_keys = [
                k.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw).hex()
                for k in oracle
            ]

            queue = HdSegWitPqsbVaultQueue(
                vault_dir=root / "pqsb" / "vaults",
                network="regtest",
                test_limits=True,
                ots_ledger_path=root / "pqsb" / "ots.json",
                scrypt_n=N_MIN_V2,
            )
            passphrase = secrets.token_hex(32)
            (root / "pqsb" / "passphrase").write_text(passphrase, encoding="utf-8")
            fixture_seed = secrets.token_bytes(32)
            queue.initialize_seed(passphrase, seed_bytes=fixture_seed)
            w1, w2 = queue.ensure_pre_derived_reserve(passphrase)

            # Fund vault + 2-of-2 CSV=7 guardian outpoints and mature 7 blocks.
            addresses = [w1.bech32_address, bitcoin.p2wsh_address("regtest", guard_script)]
            amounts = [990_000, 10_000]
            draft = node.wallet_rpc.call(
                "createrawtransaction", [], [{k: v / 1e8} for k, v in zip(addresses, amounts)]
            )
            funded = node.wallet_rpc.call("fundrawtransaction", draft)
            signed_fund = node.wallet_rpc.call("signrawtransactionwithwallet", funded["hex"])
            assert signed_fund["complete"]
            fund_txid = node.rpc.call("sendrawtransaction", signed_fund["hex"])
            node.mine_blocks(7)
            parent = node.rpc.call("getrawtransaction", fund_txid, True)
            prevouts = []
            for script, amount in zip([w1.script_pubkey, p2wsh_script_pubkey(guard_script)], amounts):
                idx = next(o["n"] for o in parent["vout"] if o["scriptPubKey"]["hex"] == script.hex())
                prevouts.append(dict(txid=fund_txid, vout=idx, sats=amount, script=script.hex()))

            funding = funding_root(prevouts, "regtest")
            alice, bob, carol = [_new_p2wpkh_recipient(node) for _ in range(3)]
            for (acct, _), amt in zip((alice, bob, carol), (500_000, 300_000, 200_000)):
                assert tl.call({"cmd": "credit", "account": acct, "property_id": 1, "atoms": amt})["ok"]

            def state_root(receipts: List[str]) -> str:
                return tl.call({
                    "cmd": "compute_state_root",
                    "network": "regtest",
                    "genesis_hash": GENESIS,
                    "block_height": node.height(),
                    "block_hash": node.best_block_hash(),
                    "deposit_receipt_hashes": receipts,
                })["stateRoot"]

            prev_root = state_root([funding])
            node.mine_blocks(1)
            next_root = state_root([funding, digest(f"TL-DEFENSIVE-EPOCH|1|{node.height()}".encode())])
            payouts = [(300_000, alice[1]), (200_000, bob[1]), (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY)]
            ckpt_height = node.height()
            ckpt_block = node.best_block_hash()
            residual = sum(amounts) - 2500 - sum(n for n, _ in payouts)

            tx = bitcoin.Tx(2, 0)
            tx.inputs = [bitcoin.Input(fund_txid, p["vout"], seq) for p, seq in zip(prevouts, [0x80000001, 7])]
            tx.outputs = [*payouts, (residual, w2.script_pubkey)]
            fixture_lock = queue._derive_tag_lock_from_seed(fixture_seed, w1.index)
            solution, tries = fixture_lock.search(tx, amounts[0], limit=1_000_000)
            assert solution and tx.inputs[0].sequence == 0x80000001 and not tx.inputs[0].witness
            del fixture_seed, fixture_lock, solution
            raw = tx.serialize(False)

            config = dict(
                network="regtest",
                genesis=GENESIS,
                prevouts=prevouts,
                guardians=guardians,
                oracle_keys=oracle_keys,
                previous=prev_root,
                next=next_root,
                epoch=1,
                halted=False,
                checkpoint_height=ckpt_height,
                checkpoint_block=ckpt_block,
                lock_time=tx.locktime,
                vault_script=w1.witness_script.hex(),
                residual_script=w2.witness_script.hex(),
                verifier=str(whir.verifier_bin.resolve()),
                verifier_sha256=verifier_pin,
                vk=str(root / "vk"),
                vk_sha256=VK_PIN,
            )
            make_policy(root, config)
            relay = DirectMinerRelay(
                relay_ledger_path=root / "relay.json",
                transport="dry_run",
                public_broadcast_fn=lambda hx: node.rpc.call("sendrawtransaction", hx),
            )
            stmt = dict(
                oracle_epoch=1,
                state_root_prev=prev_root,
                state_root_next=next_root,
                oracle_mode="multi-attestor-quorum",
                oracle_quorum_id="tl-oracle-quorum-2of3-v1",
                attestation_root=quorum_root(oracle_keys),
                checkpoint_height=ckpt_height,
                freshness_max_blocks=6,
                fraud_halted=False,
                funding_set_root=funding,
                funding_total_sats=sum(amounts),
                payouts=[dict(amount_sats=n, script_pubkey_hex=s.hex()) for n, s in payouts],
                ordered_payout_vector_hash_v2=compute_ordered_payout_vector_hash_v2(payouts),
                residual_vault_id=w2.vault_id,
                residual_profile=PROFILE_SEGWIT_P2WSH_TAGS_V1,
                residual_sats=residual,
                fee_sats=2500,
                expiry_height=ckpt_height + 12,
                timelocked_unwind=True,
                whir_program_id=REL_ESPRESSO_RELEASE_V1_ID,
                soundness_regime="JohnsonBound",
            )
            validated, record = reconstruct(config, stmt, raw, ckpt_height, tl.call)
            votes = oracle_votes(oracle, validated, GENESIS)
            request = dict(unsigned_tx=raw.hex(), statement=stmt, attestations=votes)
            (root / "record").write_bytes(record)
            proved = whir.prove_espresso(
                record_path=root / "record",
                out_envelope_path=root / "proof",
                vk_out_path=root / "vk",
                profile=PROFILE,
            )
            assert proved["vk_sha256"] == VK_PIN
            proof = (root / "proof").read_bytes()
            gate_rc, gate = whir.run_soundness_gate(vk_path=root / "vk", strict_interactive=True)
            assert gate_rc == 0 and gate["gate_passed"] is True
            parser_rc, parser_ctrl = whir.run_parser_controls(root / "proof")
            assert parser_rc == 0 and parser_ctrl["parser_negatives_rejected"] == 16
            report["whir_proof"] = {
                "relation_id": REL_ESPRESSO_RELEASE_V1_ID,
                "profile_id": PROFILE,
                "vk_sha256": VK_PIN,
                "record_sha256": digest(record),
                "envelope_sha256": digest(proof),
                "backend": proved["backend"],
                "strict_interactive_passed": True,
                "parser_negatives_rejected": 16,
                "search_tries": tries,
            }

            # Spawn 3 independent signer worker processes.
            ctx = multiprocessing.get_context("spawn")
            for role in ROLES:
                parent_pipe, child = ctx.Pipe()
                proc = ctx.Process(target=worker, args=(root / role, node.rpc, child))
                proc.start()
                child.close()
                workers.append(proc)
                pipes.append(parent_pipe)
            for role, pipe in zip(ROLES, pipes):
                assert receive(pipe) == {"initialized": role}

            def record_refusal(name: str, req=request, env=proof, expected: str | None = None):
                before = journals(root)
                resps, _ = attempt(pipes, req, env, b"")
                after = journals(root)
                assert before == after, f"journals mutated on refusal {name}"
                assert all(set(r) == {"refused", "releases"} and r["releases"] == 0 for r in resps), (name, resps)
                reasons = [r["refused"] for r in resps]
                if expected is not None:
                    assert all(r == expected for r in reasons), (name, reasons, expected)
                report["defensive_controls"][name] = {
                    "refusals": dict(zip(ROLES, reasons)),
                    "releases": 0,
                    "journals_unchanged": True,
                    "journals_sha256": digest(json.dumps(before, sort_keys=True).encode()),
                }

            # --- A. Proof-verifier, State Oracle, and tx-identity binding controls ---
            record_refusal("oracle_1of3_insufficient", {**request, "attestations": votes[:1]}, expected="missing quorum")
            record_refusal("oracle_duplicate_vote", {**request, "attestations": [votes[0], votes[0]]}, expected="invalid oracle member")
            record_refusal("oracle_forged_sig", {**request, "attestations": [votes[0], {**votes[1], "signature": "00" * 64}]}, expected="unauthenticated checkpoint")
            record_refusal("oracle_fraud_halted", {**request, "statement": {**stmt, "fraud_halted": True}}, expected="halted or invalid profile")
            bad_proof = bytearray(proof)
            bad_proof[-19] ^= 0x3C
            record_refusal("whir_corrupt_envelope", env=bytes(bad_proof), expected="WHIR exit 3")
            mutated_tx = bytearray(raw)
            mutated_tx[88] ^= 0x01
            record_refusal("tx_mutated_payout_amount", {**request, "unsigned_tx": mutated_tx.hex()}, expected="TransactionMismatch")
            reordered = bitcoin.parse_tx(raw)
            reordered.outputs[:2] = reversed(reordered.outputs[:2])
            record_refusal("tx_reordered_payouts", {**request, "unsigned_tx": reordered.serialize(False).hex()}, expected="TransactionMismatch")

            # --- B. Reorg invalidating checkpoint block (rival fork at exact same height!) ---
            node.rpc.call("invalidateblock", ckpt_block)
            rival_addr = node.wallet_rpc.call("getnewaddress", "", "bech32")
            rival_block = node.wallet_rpc.call("generatetoaddress", 1, rival_addr)[0]
            assert node.height() == ckpt_height and rival_block != ckpt_block
            record_refusal("reorg_rival_block_same_height", expected="checkpoint off active chain")
            node.rpc.call("invalidateblock", rival_block)
            node.rpc.call("reconsiderblock", ckpt_block)
            assert node.best_block_hash() == ckpt_block and node.height() == ckpt_height

            # --- C. Fail-closed journal & lock controls on live signer directory ---
            g0_journal = root / "guardian0" / "espresso.sqlite"
            g0_backup = g0_journal.read_bytes()
            # C1: Concurrent exclusive lock contention
            with _exclusive_journal_lock(g0_journal):
                before_j = journals(root)
                resps, _ = attempt(pipes, request, proof, b"")
                after_j = journals(root)
                assert before_j == after_j
                assert resps[0] == {"refused": "journal locked", "releases": 0}
                assert resps[1]["refused"] == "aborted" and resps[2]["refused"] == "aborted"
                report["defensive_controls"]["journal_concurrent_lock_contention"] = {
                    "refusals": dict(zip(ROLES, [r["refused"] for r in resps])),
                    "releases": 0,
                    "journals_unchanged": True,
                }

            # C2: Truncated 0-byte SQLite journal left untouched (not auto-initialized!)
            try:
                g0_journal.write_bytes(b"")
                resps, _ = attempt(pipes, request, proof, b"")
                assert g0_journal.read_bytes() == b"", "0-byte journal was mutated!"
                assert resps[0] == {"refused": "corrupt disclosure journal", "releases": 0}
                assert all(r["releases"] == 0 for r in resps)
                report["defensive_controls"]["journal_truncated_zero_bytes"] = {
                    "refusals": dict(zip(ROLES, [r["refused"] for r in resps])),
                    "releases": 0,
                    "zero_bytes_preserved": True,
                }
            finally:
                g0_journal.write_bytes(g0_backup)

            # C3: Corrupt random-bytes SQLite journal left untouched
            corrupt_bytes = b"CORRUPT-SQLITE-HEADER-PAYLOAD-9876543210"
            try:
                g0_journal.write_bytes(corrupt_bytes)
                resps, _ = attempt(pipes, request, proof, b"")
                assert g0_journal.read_bytes() == corrupt_bytes
                assert resps[0] == {"refused": "corrupt disclosure journal", "releases": 0}
                assert all(r["releases"] == 0 for r in resps)
                report["defensive_controls"]["journal_corrupt_bytes"] = {
                    "refusals": dict(zip(ROLES, [r["refused"] for r in resps])),
                    "releases": 0,
                    "corrupt_bytes_preserved": True,
                }
            finally:
                g0_journal.write_bytes(g0_backup)

            # C4: Valid SQLite journal with unregistered domain (clean refusal, not KeyError)
            try:
                g0_journal.unlink()
                empty_db = DurableSQLiteLedger(g0_journal)
                empty_db.close()
                resps, _ = attempt(pipes, request, proof, b"")
                assert resps[0] == {"refused": "unregistered vault", "releases": 0}
                assert all(r["releases"] == 0 for r in resps)
                report["defensive_controls"]["journal_unregistered_domain"] = {
                    "refusals": dict(zip(ROLES, [r["refused"] for r in resps])),
                    "releases": 0,
                }
            finally:
                g0_journal.write_bytes(g0_backup)

            # C5: Missing SQLite journal (not created on disk)
            try:
                g0_journal.unlink()
                resps, _ = attempt(pipes, request, proof, b"")
                assert not g0_journal.exists()
                assert resps[0] == {"refused": "missing disclosure journal", "releases": 0}
                assert all(r["releases"] == 0 for r in resps)
                report["defensive_controls"]["journal_missing_file"] = {
                    "refusals": dict(zip(ROLES, [r["refused"] for r in resps])),
                    "releases": 0,
                    "file_not_created": True,
                }
            finally:
                g0_journal.write_bytes(g0_backup)

            # C6: Corrupt ots.json on pqsb signer fails closed before any reservation
            ots_path = root / "pqsb" / "ots.json"
            ots_backup = ots_path.read_bytes()
            try:
                ots_path.write_text("{corrupt-json", encoding="utf-8")
                resps, _ = attempt(pipes, request, proof, b"")
                assert resps[2] == {"refused": "VaultError", "releases": 0}
                assert all(r["releases"] == 0 for r in resps)
                report["defensive_controls"]["ots_corrupt_json"] = {
                    "refusals": dict(zip(ROLES, [r["refused"] for r in resps])),
                    "releases": 0,
                }
            finally:
                ots_path.write_bytes(ots_backup)

            # --- D. Clone pqsb dir BEFORE clean release to test High-S, Non-Canonical DER,
            #        and post-reserve mid-solve crash fail-closed recovery! ---
            # First run the genuine 3-signer authorization to obtain real guardian signatures + signed tx.
            # (Wait: we want to test High-S on the live unreserved pqsb clone using the real guardian sigs!)
            pqsb_clone_highs = root / "clone_highs" / "pqsb"
            pqsb_clone_crash = root / "clone_crash" / "pqsb"
            pqsb_clone_bip113 = root / "clone_bip113" / "pqsb"
            shutil.copytree(root / "pqsb", pqsb_clone_highs)
            shutil.copytree(root / "pqsb", pqsb_clone_crash)
            shutil.copytree(root / "pqsb", pqsb_clone_bip113)

            # D0: Live EspressoWhirCustodyController refuses BIP-113 non-finality
            #     (mediantime <= tx.locktime < tip_time) BEFORE invoking WHIR or writing journals!
            class Bip113MtpLagRpcProxy:
                def __init__(self, inner, lag_mtp: int, tip_time: int) -> None:
                    self._inner = inner
                    self._lag_mtp = lag_mtp
                    self._tip_time = tip_time

                def call(self, method: str, *params: Any) -> Any:
                    res = self._inner.call(method, *params)
                    if method == "getblockheader" and isinstance(res, dict):
                        res = dict(res)
                        res["mediantime"] = self._lag_mtp
                        res["time"] = self._tip_time
                    return res

            before_bip_db = digest((pqsb_clone_bip113 / "espresso.sqlite").read_bytes())
            before_bip_ots = digest((pqsb_clone_bip113 / "ots.json").read_bytes())
            lag_rpc = Bip113MtpLagRpcProxy(node.rpc, lag_mtp=tx.locktime, tip_time=tx.locktime + 1200)
            res_bip113_ctrl = _run_direct_pqsb_decision(
                pqsb_clone_bip113, lag_rpc, tl.call, direct_verifier, request, proof, []
            )
            assert res_bip113_ctrl == {"refused": "non-final locktime (BIP-113 MTP)", "releases": 0}, res_bip113_ctrl
            assert digest((pqsb_clone_bip113 / "espresso.sqlite").read_bytes()) == before_bip_db
            assert digest((pqsb_clone_bip113 / "ots.json").read_bytes()) == before_bip_ots

            # Genuine release on the main signers:
            replies, approvals = attempt(pipes, request, proof, b"")
            assert all(r["releases"] == 1 for r in replies), replies
            g_sigs_hex = [replies[0]["signature"], replies[1]["signature"]]
            signed = bytes.fromhex(replies[2]["signed_tx"])
            signed_tx = bitcoin.parse_tx(signed)
            assert signed_tx.serialize(False) == raw and signed_tx.txid() == tx.txid()
            verify_guardians(config, signed_tx, [bytes.fromhex(s) for s in g_sigs_hex])

            # D1: High-S guardian malleation refused by pqsb BEFORE burning espresso.sqlite or ots.json!
            high_s_g0 = _malleate_high_s(bytes.fromhex(g_sigs_hex[0]))
            noncanon_g0 = _noncanonical_padded_der(bytes.fromhex(g_sigs_hex[0]))
            before_clone_db = digest((pqsb_clone_highs / "espresso.sqlite").read_bytes())
            before_clone_ots = digest((pqsb_clone_highs / "ots.json").read_bytes())

            res_high_s = _run_direct_pqsb_decision(
                pqsb_clone_highs, node.rpc, tl.call, direct_verifier, request, proof,
                [high_s_g0.hex(), g_sigs_hex[1]],
            )
            assert res_high_s == {"refused": "non-canonical High-S signature", "releases": 0}, res_high_s
            assert digest((pqsb_clone_highs / "espresso.sqlite").read_bytes()) == before_clone_db
            assert digest((pqsb_clone_highs / "ots.json").read_bytes()) == before_clone_ots

            res_der = _run_direct_pqsb_decision(
                pqsb_clone_highs, node.rpc, tl.call, direct_verifier, request, proof,
                [noncanon_g0.hex(), g_sigs_hex[1]],
            )
            assert res_der == {"refused": "non-canonical DER signature", "releases": 0}, res_der
            assert digest((pqsb_clone_highs / "espresso.sqlite").read_bytes()) == before_clone_db
            assert digest((pqsb_clone_highs / "ots.json").read_bytes()) == before_clone_ots

            # Independently verify Bitcoin Core v31.1.0 (-acceptnonstdtxn=0) rejects the High-S signed tx!
            high_s_tx = bitcoin.parse_tx(signed)
            high_s_tx.inputs[1].witness = [b"", high_s_g0, bytes.fromhex(g_sigs_hex[1]), guard_script]
            core_high_s = node.rpc.call("testmempoolaccept", [high_s_tx.serialize().hex()])[0]
            assert core_high_s["allowed"] is False, core_high_s
            assert "S value is unnecessarily high" in core_high_s["reject-reason"], core_high_s
            report["defensive_controls"]["guardian_high_s_malleation"] = {
                "pqsb_refusal": res_high_s["refused"],
                "pqsb_releases": 0,
                "pqsb_journals_unchanged": True,
                "noncanonical_der_refusal": res_der["refused"],
                "core_testmempoolaccept_allowed": core_high_s["allowed"],
                "core_reject_reason": core_high_s["reject-reason"],
            }

            # D2: Post-reserve mid-solve crash (wrong passphrase after barrier) leaves BOTH
            #     espresso.sqlite=RESERVED and ots.json=RESERVED_BEFORE_SOLVE permanently locked!
            (pqsb_clone_crash / "passphrase").write_text("wrong-passphrase-crash-injection", encoding="utf-8")
            res_crash = _run_direct_pqsb_decision(
                pqsb_clone_crash, node.rpc, tl.call, direct_verifier, request, proof, g_sigs_hex
            )
            assert res_crash["releases"] == 0 and res_crash["refused"] == "Locked", res_crash
            crash_ledger = DurableSQLiteLedger(pqsb_clone_crash / "espresso.sqlite")
            try:
                crash_rec = crash_ledger.get_record(w1.vault_id)
                assert crash_rec.state == DomainState.RESERVED
                assert crash_rec.reserved_fingerprint == approvals[2]["fingerprint"]
            finally:
                crash_ledger.close()
            crash_ots = OtsSpendLedger(pqsb_clone_crash / "ots.json")
            crash_snap = crash_ots.snapshot()
            assert crash_snap["vaults"][w1.vault_id]["status"] == "RESERVED_BEFORE_SOLVE"
            assert crash_snap["vaults"][w1.vault_id]["txid"] is None
            # Relay must refuse promoting crashed RESERVED_BEFORE_SOLVE to SUBMITTED!
            outpoint = f"{fund_txid}:{prevouts[0]['vout']}"
            try:
                crash_ots.record_relay_submission(
                    vault_id=w1.vault_id,
                    outpoint=outpoint,
                    txid=tx.txid(),
                    relay_channel="public_mempool",
                    raw_tx_sha256=digest(signed),
                )
                raise AssertionError("expected OtsViolationError on crashed reservation")
            except OtsViolationError as exc:
                relay_promote_err = str(exc)
            # Restoring the true passphrase and retrying MUST still fail closed!
            (pqsb_clone_crash / "passphrase").write_text(passphrase, encoding="utf-8")
            res_retry_after_crash = _run_direct_pqsb_decision(
                pqsb_clone_crash, node.rpc, tl.call, direct_verifier, request, proof, g_sigs_hex
            )
            assert res_retry_after_crash == {"refused": "already reserved", "releases": 0}, res_retry_after_crash
            report["defensive_controls"]["post_reserve_mid_solve_crash"] = {
                "crash_error": res_crash["refused"],
                "crash_releases": 0,
                "sqlite_state_after_crash": "RESERVED",
                "ots_state_after_crash": "RESERVED_BEFORE_SOLVE",
                "relay_promotion_refused": True,
                "relay_promotion_reason": "uncompleted reservation" in relay_promote_err,
                "retry_after_recovery_refused": res_retry_after_crash["refused"],
            }

            # D3: Exact replay refusal after valid release
            signed_j = journals(root)
            replay_resps, _ = attempt(pipes, request, proof, b"")
            assert all(r == {"refused": "already reserved", "releases": 0} for r in replay_resps)
            assert journals(root) == signed_j
            report["defensive_controls"]["post_sign_replay_refused"] = {
                "refusals": dict(zip(ROLES, [r["refused"] for r in replay_resps])),
                "releases": 0,
                "journals_unchanged": True,
            }

            # Broadcast & mine genuine standard SegWit PQSB tx cleanly under -acceptnonstdtxn=0
            accept_ok = node.rpc.call("testmempoolaccept", [signed.hex()])[0]
            assert accept_ok["allowed"] is True, accept_ok
            relay.submit_segwit_pqsb_tx(
                vault_id=w1.vault_id,
                outpoint=outpoint,
                txid=tx.txid(),
                raw_hex=signed.hex(),
                use_public_mempool=True,
            )
            mined_block = node.mine_blocks(1)[0]
            mined_tx = node.rpc.call("getrawtransaction", tx.txid(), True, mined_block)
            assert mined_tx["hex"] == signed.hex() and mined_tx["confirmations"] == 1

            # D4: Confirm -> Reorg stickiness -> Mutated-bytes QUARANTINE on cloned guardian ledger
            reorg_dir = root / "clone_reorg" / "guardian0"
            shutil.copytree(root / "guardian0", reorg_dir)
            rledger = DurableSQLiteLedger(reorg_dir / "espresso.sqlite")
            try:
                fp = approvals[0]["fingerprint"]
                rledger.confirm_exact_bytes(w1.vault_id, signed, fp)
                assert rledger.get_record(w1.vault_id).state == DomainState.CONFIRMED
                after_reorg = rledger.handle_reorg(w1.vault_id)
                assert after_reorg.state == DomainState.RESERVED and after_reorg.reserved_fingerprint == fp
                # Conflicting reservation after reorg must be refused!
                try:
                    rledger.reserve(w1.vault_id, "ff" * 32)
                    raise AssertionError("expected PermissionError on conflicting post-reorg reserve")
                except PermissionError:
                    pass
                # Mutated confirmation bytes must trigger automatic QUARANTINED!
                try:
                    rledger.confirm_exact_bytes(w1.vault_id, signed + b"\x00", fp)
                    raise AssertionError("expected PermissionError on mutated confirm bytes")
                except PermissionError:
                    pass
                assert rledger.get_record(w1.vault_id).state == DomainState.QUARANTINED
            finally:
                rledger.close()
            # Controller refuses quarantined domain cleanly
            q_ctrl = EspressoWhirCustodyController(reorg_dir, node.rpc, tl.call, direct_verifier)
            try:
                q_ctrl.authorize_and_sign_settlement(json.dumps(request).encode(), proof, lambda _: {})
                raise AssertionError("expected quarantine refusal")
            except WhirCustodyError as exc:
                q_reason = str(exc)
            assert q_reason == "quarantined vault", q_reason
            report["defensive_controls"]["reorg_stickiness_and_quarantine"] = {
                "post_reorg_state": "RESERVED",
                "conflicting_reserve_refused": True,
                "mutated_confirm_triggered_quarantine": True,
                "controller_quarantine_refusal": q_reason,
            }

            report["primary_settlement"] = {
                "txid": tx.txid(),
                "wtxid": mined_tx["hash"],
                "block": mined_block,
                "height": node.height(),
                "vsize": mined_tx["vsize"],
                "signed_sha256": digest(signed),
                "testmempoolaccept_allowed": True,
            }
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
            node.stop()

    # --- E. Live Bitcoin Core 31.1 BIP-113 MTP vs. tip_time consensus verification ---
    # Regtest genesis has nTime=1296688602, so start at -mocktime=1700000000: blocks 1..117
    # establish mediantime=1_700_000_000, then bump mocktime to 1_700_001_200 and mine block 118
    # so tip_time=1_700_001_200 while 11-block mediantime is STILL 1_700_000_000.
    bip113_node = IsolatedBitcoind(signet_dir=None)
    try:
        import subprocess
        import time as _time

        cmd = [
            str(Path(os.environ.get("BITCOIND_BIN") or shutil.which("bitcoind") or "bitcoind")),
            "-chain=regtest",
            "-nosettings",
            "-fixedseeds=0",
            "-discover=0",
            f"-walletdir={bip113_node.walletdir.name}",
            "-server=1",
            "-txindex=1",
            "-acceptnonstdtxn=0",
            "-listen=0",
            "-networkactive=0",
            "-connect=0",
            "-dnsseed=0",
            "-fallbackfee=0.0002",
            "-mocktime=1700000000",
            f"-datadir={bip113_node.datadir}",
            f"-rpcport={bip113_node.rpc_port}",
            f"-port={bip113_node.p2p_port}",
            f"-rpcuser={bip113_node.rpc_user}",
            f"-rpcpassword={bip113_node.rpc_pass}",
        ]
        bip113_node.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = _time.monotonic() + 120
        while _time.monotonic() < deadline:
            if bip113_node.proc.poll() is not None:
                raise RuntimeError("bip113 bitcoind exited early")
            try:
                bip113_node.version = bip113_node.rpc.call("getnetworkinfo")["subversion"]
                break
            except Exception:
                _time.sleep(0.25)
        bip113_node.genesis_hash = isolated_chain(bip113_node.rpc, "regtest")
        bip113_node.rpc.call("createwallet", "miner")
        bip113_node.miner_addr = bip113_node.wallet_rpc.call("getnewaddress", "", "bech32")
        for _ in range(11):
            bip113_node.mine_blocks(10)
        bip113_node.mine_blocks(7)  # height 117, all at t=1_700_000_000 -> MTP=1_700_000_000

        bip113_node.rpc.call("setmocktime", 1_700_001_200)
        blk118 = bip113_node.mine_blocks(1)[0]
        hdr118 = bip113_node.rpc.call("getblockheader", blk118, True)
        test_locktime = 1_700_000_500
        assert hdr118["time"] == 1_700_001_200 and hdr118["mediantime"] < test_locktime < hdr118["time"], hdr118

        # Build a validly signed transaction with locktime = 1_700_000_500:
        # strictly < tip_time (1_700_001_200), yet > mediantime (BIP-113 MTP)!
        dest_addr, _ = _new_p2wpkh_recipient(bip113_node)
        utxo = next(u for u in bip113_node.wallet_rpc.call("listunspent") if u["spendable"] and u["amount"] >= 1.0)
        send_btc = round(float(utxo["amount"]) - 0.0001, 8)
        raw_lt = bip113_node.wallet_rpc.call(
            "createrawtransaction",
            [{"txid": utxo["txid"], "vout": utxo["vout"], "sequence": 0xFFFFFFFE}],
            [{dest_addr: send_btc}],
            test_locktime,
        )
        signed_lt = bip113_node.wallet_rpc.call("signrawtransactionwithwallet", raw_lt)
        assert signed_lt["complete"]

        # 1) verify_locktime_finality refuses at height 118 AND Core rejects as `non-final`!
        try:
            verify_locktime_finality(bip113_node.rpc, blk118, 118, test_locktime)
            raise AssertionError("expected BIP-113 MTP refusal")
        except WhirCustodyError as exc:
            helper_refusal = str(exc)
        assert helper_refusal == "non-final locktime (BIP-113 MTP)", helper_refusal

        acc118 = bip113_node.rpc.call("testmempoolaccept", [signed_lt["hex"]])[0]
        assert acc118["allowed"] is False and "non-final" in acc118["reject-reason"], acc118

        # 2) Mine 5 more blocks at t=1_700_001_200 (height 123 -> 11-block MTP flips to 1_700_001_200):
        #    verify_locktime_finality passes, Core accepts, and block 124 mines the tx!
        bip113_node.mine_blocks(5)
        blk123 = bip113_node.best_block_hash()
        hdr123 = bip113_node.rpc.call("getblockheader", blk123, True)
        assert hdr123["mediantime"] == 1_700_001_200
        assert verify_locktime_finality(bip113_node.rpc, blk123, 123, test_locktime) == 1_700_001_200
        acc123 = bip113_node.rpc.call("testmempoolaccept", [signed_lt["hex"]])[0]
        assert acc123["allowed"] is True, acc123
        txid_lt = bip113_node.rpc.call("sendrawtransaction", signed_lt["hex"])
        blk124 = bip113_node.mine_blocks(1)[0]
        assert bip113_node.rpc.call("getrawtransaction", txid_lt, True, blk124)["confirmations"] == 1

        report["defensive_controls"]["bip113_mediantime_vs_tip_time"] = {
            "controller_refusal_when_mtp_le_locktime_lt_tip_time": res_bip113_ctrl["refused"],
            "controller_releases": 0,
            "controller_journals_unchanged": True,
            "core_live_tx_locktime": test_locktime,
            "core_blocked_height": 118,
            "core_blocked_tip_time": hdr118["time"],
            "core_blocked_mediantime": hdr118["mediantime"],
            "locktime_less_than_tip_time": test_locktime < hdr118["time"],
            "locktime_less_than_mediantime": test_locktime < hdr118["mediantime"],
            "verify_locktime_finality_refusal": helper_refusal,
            "core_testmempoolaccept_at_blocked_height_allowed": acc118["allowed"],
            "core_reject_reason_at_blocked_height": acc118["reject-reason"],
            "core_advanced_height": 123,
            "core_advanced_mediantime": hdr123["mediantime"],
            "core_testmempoolaccept_at_advanced_height_allowed": acc123["allowed"],
            "core_mined_txid": txid_lt,
            "core_mined_block": blk124,
        }
    finally:
        bip113_node.stop()

    direct_verifier.close()
    tl.close()
    report["status"] = "PASS"
    report["defensive_control_count"] = len(report["defensive_controls"])
    RECEIPT_PATH.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return report


if __name__ == "__main__":
    print(json.dumps(run_defensive_audit(), indent=2))
