"""Independent defensive audit unit tests for proof-bound custody hardening.

Covers:
1. BIP-62 Low-S and strict BIP-66 canonical DER enforcement in `verify_guardians`.
2. BIP-113 `mediantime` (MTP) locktime finality boundary checks (`mediantime <= locktime < tip_time`).
3. Fail-closed `OtsSpendLedger` hardening (corrupt JSON, incomplete reservation promotion,
   cross-vault outpoint aliasing, split vault/outpoint inconsistency).
4. Fail-closed `EspressoWhirCustodyController` SQLite journal & exclusive lock checks
   (missing/truncated/corrupt DB untouched, unregistered domain, quarantined domain,
   concurrent lock contention, post-reorg reservation stickiness, confirm-mismatch quarantine).
5. Explicit separation checks on published fixtures (private Signet vs. public Testnet4,
   proof-gated custody vs. Bitcoin-enforced verification, no-DLC architecture).
"""
from __future__ import annotations

import json
from pathlib import Path
import tempfile
import unittest

from cryptography.hazmat.primitives.asymmetric import utils
from espressovm.disclosure import DomainState, DurableSQLiteLedger
from qsb2 import tx as bitcoin
from qsb2.ecc import N

from espresso_whir_custody import (
    CpuVerifier,
    EspressoWhirCustodyController,
    WhirCustodyError,
    _exclusive_journal_lock,
    digest,
    strict_json,
    verify_guardians,
    verify_locktime_finality,
)
from hardened_vault import OtsSpendLedger, OtsViolationError, VaultError

ROOT = Path(__file__).resolve().parents[2]
FIXTURES = ROOT / "fixtures"


class DefensiveCustodyAuditTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.report = strict_json((FIXTURES / "espresso_whir_oracle_custody_report.json").read_bytes())

    def test_verify_guardians_rejects_high_s_and_noncanonical_der(self) -> None:
        r = self.report
        tx = bitcoin.parse_tx(bytes.fromhex(r["unsigned_tx"]))
        sigs = [bytes.fromhex(s) for s in r["guardian_signatures"]]
        # Baseline valid low-S canonical DER passes.
        verify_guardians(r, tx, sigs)

        # Malleate guardian 0 signature to High-S (s' = N - s): cryptographically valid ECDSA,
        # but rejected by Bitcoin Core SCRIPT_VERIFY_LOW_S (-acceptnonstdtxn=0).
        r0, s0 = utils.decode_dss_signature(sigs[0][:-1])
        self.assertLessEqual(s0, N // 2)
        high_s = N - s0
        self.assertGreater(high_s, N // 2)
        high_s_sig = utils.encode_dss_signature(r0, high_s) + b"\x01"
        with self.assertRaises(WhirCustodyError) as ctx:
            verify_guardians(r, tx, [high_s_sig, sigs[1]])
        self.assertIn("High-S", str(ctx.exception))

        # Non-canonical DER (extra leading 0x00 byte on r integer).
        der = sigs[0][:-1]
        self.assertEqual(der[0], 0x30)
        self.assertEqual(der[2], 0x02)
        r_len = der[3]
        padded_r = b"\x00" + der[4 : 4 + r_len]
        rest = der[4 + r_len :]
        body = bytes([0x02, len(padded_r)]) + padded_r + rest
        noncanonical_der = bytes([0x30, len(body)]) + body + b"\x01"
        with self.assertRaises(WhirCustodyError) as ctx2:
            verify_guardians(r, tx, [noncanonical_der, sigs[1]])
        self.assertIn("DER", str(ctx2.exception))

        # Malformed/short/wrong-count inputs fail closed.
        for bad in ([sigs[0]], [b"\x01", sigs[1]], [b"\x30\x00\x01", sigs[1]], "not-a-list"):
            with self.assertRaises(WhirCustodyError):
                verify_guardians(r, tx, bad)

    def test_bip113_mediantime_locktime_finality(self) -> None:
        class MockRpc:
            def __init__(self, tip_time: int, mediantime: int) -> None:
                self.tip_time = tip_time
                self.mediantime = mediantime

            def call(self, method: str, *args):
                if method == "getblockheader":
                    return {"time": self.tip_time, "mediantime": self.mediantime}
                raise AssertionError(f"unexpected RPC {method}")

        # Case where mediantime <= locktime < tip_time: Core BIP-113 rejects as non-final.
        rpc = MockRpc(tip_time=500_000_600, mediantime=500_000_050)
        self.assertEqual(verify_locktime_finality(rpc, "00" * 32, 120, 500_000_049), 500_000_050)
        for non_final in (500_000_050, 500_000_051, 500_000_599, 500_000_600):
            with self.assertRaises(WhirCustodyError) as ctx:
                verify_locktime_finality(rpc, "00" * 32, 120, non_final)
            self.assertIn("BIP-113", str(ctx.exception))

        # Block-height locktime bounds.
        self.assertEqual(verify_locktime_finality(rpc, "00" * 32, 120, 120), 500_000_050)
        with self.assertRaises(WhirCustodyError):
            verify_locktime_finality(rpc, "00" * 32, 120, 121)

    def test_ots_spend_ledger_fail_closed_hardening(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            vid_a = "pqsbw1_" + "11" * 32
            vid_b = "pqsbw1_" + "22" * 32
            out_a = "aa" * 32 + ":0"
            out_b = "bb" * 32 + ":0"

            # 1. Corrupt / truncated / schema-invalid OTS ledger raises VaultError.
            for idx, bad_payload in enumerate((
                "",
                "{truncated",
                "[]",
                json.dumps({"schema": "wrong"}),
                json.dumps({"schema": OtsSpendLedger.SCHEMA, "vaults": [], "outpoints": {}}),
                json.dumps({"schema": OtsSpendLedger.SCHEMA, "vaults": {}, "outpoints": None}),
            )):
                p = root / f"bad_{idx}.json"
                p.write_text(bad_payload, encoding="utf-8")
                ledger = OtsSpendLedger(p)
                with self.assertRaises(VaultError):
                    ledger.snapshot()

            # 2. Crashed RESERVED_BEFORE_SOLVE cannot be promoted to SUBMITTED by relay.
            p_crash = root / "crash_ots.json"
            ledger = OtsSpendLedger(p_crash)
            ledger.reserve_before_solve(
                vault_id=vid_a, outpoint=out_a, purpose="espresso_v2", destination_digest="cc" * 32
            )
            before_bytes = p_crash.read_bytes()
            with self.assertRaises(OtsViolationError) as ctx:
                ledger.record_relay_submission(
                    vault_id=vid_a,
                    outpoint=out_a,
                    txid="dd" * 32,
                    relay_channel="public_mempool",
                    raw_tx_sha256="ee" * 32,
                )
            self.assertIn("uncompleted reservation", str(ctx.exception))
            self.assertEqual(p_crash.read_bytes(), before_bytes)

            # 3. Cross-vault outpoint alias attack refused!
            ledger.mark_signed(vault_id=vid_a, outpoint=out_a, txid="dd" * 32, raw_tx_sha256="ee" * 32)
            with self.assertRaises(OtsViolationError) as ctx2:
                ledger.record_relay_submission(
                    vault_id=vid_b,
                    outpoint=out_a,
                    txid="dd" * 32,
                    relay_channel="public_mempool",
                    raw_tx_sha256="ee" * 32,
                )
            self.assertIn("already bound to vault", str(ctx2.exception))
            snap = ledger.snapshot()
            self.assertNotIn(vid_b, snap["vaults"])

            # 4. Exact idempotent relay submission succeeds and conflicting txid/hash still fail.
            ledger.record_relay_submission(
                vault_id=vid_a,
                outpoint=out_a,
                txid="dd" * 32,
                relay_channel="public_mempool",
                raw_tx_sha256="ee" * 32,
            )
            with self.assertRaises(OtsViolationError):
                ledger.record_relay_submission(
                    vault_id=vid_a,
                    outpoint=out_a,
                    txid="dd" * 32,
                    relay_channel="public_mempool",
                    raw_tx_sha256="ff" * 32,
                )

            # 5. Split vault/outpoint mismatch in ledger file fails closed.
            p_split = root / "split_ots.json"
            split_doc = {
                "schema": OtsSpendLedger.SCHEMA,
                "vaults": {
                    vid_a: {
                        "vault_id": vid_a,
                        "outpoint": out_a,
                        "status": "SIGNED",
                        "txid": "dd" * 32,
                        "raw_tx_sha256": "ee" * 32,
                    }
                },
                "outpoints": {
                    out_b: {
                        "vault_id": vid_b,
                        "outpoint": out_b,
                        "status": "SIGNED",
                        "txid": "11" * 32,
                        "raw_tx_sha256": "22" * 32,
                    }
                },
            }
            p_split.write_text(json.dumps(split_doc), encoding="utf-8")
            split_ledger = OtsSpendLedger(p_split)
            with self.assertRaises(OtsViolationError):
                split_ledger.record_relay_submission(
                    vault_id=vid_a,
                    outpoint=out_b,
                    txid="dd" * 32,
                    relay_channel="public_mempool",
                    raw_tx_sha256="ee" * 32,
                )

    def test_controller_fail_closed_journal_corrupt_unregistered_quarantined_and_locked(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            role_dir = Path(td) / "guardian0"
            role_dir.mkdir()
            vault_script = b"\x51" * 34
            policy = {
                "role": "guardian0",
                "vault_script": vault_script.hex(),
            }
            policy_bytes = json.dumps(policy, sort_keys=True).encode()
            (role_dir / "policy.json").write_bytes(policy_bytes)

            class DummyRpc:
                def call(self, *args):
                    raise AssertionError("RPC should never be reached on journal refusal")

            def dummy_rust(_):
                raise AssertionError("Rust should never be reached on journal refusal")

            verifier = CpuVerifier()
            try:
                ctrl = EspressoWhirCustodyController(role_dir, DummyRpc(), dummy_rust, verifier)
                journal = role_dir / "espresso.sqlite"

                # 1. Missing journal fails closed without creating a file.
                with self.assertRaises(WhirCustodyError) as ctx:
                    ctrl.authorize_and_sign_settlement(b"{}", b"", lambda _: {})
                self.assertEqual(str(ctx.exception), "missing disclosure journal")
                self.assertFalse(journal.exists())

                # 2. Truncated 0-byte journal fails closed WITHOUT initializing tables!
                journal.write_bytes(b"")
                with self.assertRaises(WhirCustodyError) as ctx:
                    ctrl.authorize_and_sign_settlement(b"{}", b"", lambda _: {})
                self.assertEqual(str(ctx.exception), "corrupt disclosure journal")
                self.assertEqual(journal.read_bytes(), b"")

                # 3. Random garbage journal fails closed and leaves bytes untouched.
                garbage = b"NOT-A-VALID-SQLITE-HEADER-0123456789"
                journal.write_bytes(garbage)
                with self.assertRaises(WhirCustodyError) as ctx:
                    ctrl.authorize_and_sign_settlement(b"{}", b"", lambda _: {})
                self.assertEqual(str(ctx.exception), "corrupt disclosure journal")
                self.assertEqual(journal.read_bytes(), garbage)

                # 4. Valid SQLite DB without this domain fails closed as "unregistered vault" (not KeyError).
                journal.unlink()
                ledger = DurableSQLiteLedger(journal)
                ledger.close()
                with self.assertRaises(WhirCustodyError) as ctx:
                    ctrl.authorize_and_sign_settlement(b"{}", b"", lambda _: {})
                self.assertEqual(str(ctx.exception), "unregistered vault")

                # 5. Concurrent exclusive lock contention fails closed as "journal locked".
                ledger = DurableSQLiteLedger(journal)
                ledger.register_domain(ctrl.domain, digest(vault_script), digest(policy_bytes))
                ledger.close()
                with _exclusive_journal_lock(journal):
                    with self.assertRaises(WhirCustodyError) as ctx:
                        ctrl.authorize_and_sign_settlement(b"{}", b"", lambda _: {})
                    self.assertEqual(str(ctx.exception), "journal locked")

                # 6. Post-reorg reservation stickiness and confirm-mismatch quarantine.
                ledger = DurableSQLiteLedger(journal)
                try:
                    fp1 = "aa" * 32
                    fp2 = "bb" * 32
                    ledger.reserve(ctrl.domain, fp1)
                    ledger.confirm_exact_bytes(ctrl.domain, b"signed-tx-v1", fp1)
                    reorg_rec = ledger.handle_reorg(ctrl.domain)
                    self.assertEqual(reorg_rec.state, DomainState.RESERVED)
                    self.assertEqual(reorg_rec.reserved_fingerprint, fp1)
                    with self.assertRaises(PermissionError):
                        ledger.reserve(ctrl.domain, fp2)
                    # Confirming mutated bytes triggers automatic QUARANTINED state!
                    with self.assertRaises(PermissionError):
                        ledger.confirm_exact_bytes(ctrl.domain, b"mutated-tx-v2", fp1)
                    self.assertEqual(ledger.get_record(ctrl.domain).state, DomainState.QUARANTINED)
                finally:
                    ledger.close()

                # Controller refuses quarantined domain cleanly.
                with self.assertRaises(WhirCustodyError) as ctx:
                    ctrl.authorize_and_sign_settlement(b"{}", b"", lambda _: {})
                self.assertEqual(str(ctx.exception), "quarantined vault")
            finally:
                verifier.close()

    def test_qualification_and_scope_separation_invariants(self) -> None:
        # Every published custody report must keep ALL qualification flags strictly false
        # and clearly bind to an isolated private test network (never public Testnet4 or mainnet).
        for fn in (
            "espresso_whir_oracle_custody_report.json",
            "private_signet_whir_redemption.json",
            "private_signet_general_v2_report.json",
            "testnet_clearing_v3_report.json",
        ):
            doc = strict_json((FIXTURES / fn).read_bytes())
            self.assertFalse(any(doc["qualification"].values()), f"{fn} has true qualification flag")
            self.assertIn(doc["network"], ("regtest", "signet"))
            self.assertFalse(doc["networkactive"])
            self.assertEqual(doc["connections"], 0)
            if doc["network"] == "signet":
                self.assertEqual(doc["signet_challenge"], "51")
            if fn == "testnet_clearing_v3_report.json":
                # V3 ran on isolated challenge-51 Signet; public Testnet4 broadcast remained disabled.
                self.assertEqual(doc["mode"], "testnet_clearing_v3")
                self.assertEqual(doc["network"], "signet")
                self.assertEqual(doc["testnet4_verifier_config"]["allow_public_broadcast"], False)
                self.assertEqual(doc["testnet4_verifier_config"]["simulation_chain"], "isolated-private-signet-51")

        # No-DLC invariant: custody controller exposes no DLC/CET/adaptor hooks.
        ctrl_src = (Path(__file__).resolve().parent / "espresso_whir_custody.py").read_text(encoding="utf-8").lower()
        for forbidden in ("adaptor_sig", "cet_tx", "dlc_contract", "dlc_oracle"):
            self.assertNotIn(forbidden, ctrl_src)

    def test_defensive_regtest_audit_receipt_integrity(self) -> None:
        receipt_path = FIXTURES / "regtest_defensive_custody_audit_receipt.json"
        raw_text = receipt_path.read_text(encoding="utf-8")
        # Ensure zero host-local paths leaked into committed receipt.
        for forbidden_path in ("C:\\Users\\", "D:\\", "/home/", "/Users/"):
            self.assertNotIn(forbidden_path, raw_text)
        doc = strict_json(raw_text)
        self.assertEqual(doc["schema"], "tl-espresso-whir-defensive-regtest-audit-v1")
        self.assertEqual(doc["status"], "PASS")
        self.assertEqual(doc["network"], "regtest")
        self.assertFalse(doc["networkactive"])
        self.assertEqual(doc["connections"], 0)
        self.assertFalse(any(doc["qualification"].values()))
        self.assertFalse(doc["evidence_scope"]["public_testnet4_executed"])
        self.assertFalse(doc["evidence_scope"]["dlc_or_adaptor_signatures_used"])
        self.assertFalse(doc["evidence_scope"]["bitcoin_l1_script_enforced_proof_verification"])
        controls = doc["defensive_controls"]
        self.assertEqual(doc["defensive_control_count"], len(controls))
        for required in (
            "guardian_high_s_malleation",
            "bip113_mediantime_vs_tip_time",
            "post_reserve_mid_solve_crash",
            "reorg_stickiness_and_quarantine",
            "reorg_rival_block_same_height",
            "journal_concurrent_lock_contention",
            "journal_truncated_zero_bytes",
            "journal_corrupt_bytes",
            "journal_unregistered_domain",
            "journal_missing_file",
            "ots_corrupt_json",
        ):
            self.assertIn(required, controls)
        self.assertEqual(controls["guardian_high_s_malleation"]["core_testmempoolaccept_allowed"], False)
        self.assertEqual(controls["guardian_high_s_malleation"]["pqsb_releases"], 0)
        self.assertEqual(controls["bip113_mediantime_vs_tip_time"]["core_testmempoolaccept_at_blocked_height_allowed"], False)
        self.assertEqual(controls["bip113_mediantime_vs_tip_time"]["core_testmempoolaccept_at_advanced_height_allowed"], True)
        self.assertEqual(controls["post_reserve_mid_solve_crash"]["relay_promotion_refused"], True)
        self.assertEqual(controls["reorg_stickiness_and_quarantine"]["mutated_confirm_triggered_quarantine"], True)


if __name__ == "__main__":
    unittest.main()
