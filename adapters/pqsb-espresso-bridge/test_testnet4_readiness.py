"""Offline unit, receipt, and negative-mutation tests for Public Bitcoin Testnet4 readiness.

Runs 100% offline (zero network access required) against the committed live-fetched Testnet4
header snapshot and Bitcoin Core 31.1 P2A/CPFP + reorg rehearsal in
`fixtures/testnet4_readiness_report.json`.
"""

from __future__ import annotations

import copy
import json
import os
import re
import struct
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BRIDGE_DIR = Path(__file__).resolve().parent
if str(BRIDGE_DIR) not in sys.path:
    sys.path.insert(0, str(BRIDGE_DIR))

from testnet4_readiness import (
    BIP94_TIMEWARP_MAX_BACKWARD_SECS,
    HARDCODED_V3_FEE_SATS,
    P2A_SCRIPT_PUBKEY_HEX,
    P2A_STANDARD_DUST_SATS,
    SIGNET_POW_LIMIT_BITS,
    TESTNET4_GENESIS_HEADER_HEX,
    TESTNET4_GENESIS_HEX,
    audit_bip94_header_window,
    calculate_withdrawal_fee_and_cpfp_plan,
    check_chain_freshness_v2_compatibility,
    compact_bits_to_target,
    compute_bip113_mtp,
    ensure_public_broadcast_disabled,
    evaluate_testnet4_readiness_snapshot,
    fetch_live_testnet4_snapshot,
    parse_block_header_80,
    sha256d,
)

REPORT_PATH = ROOT / "fixtures" / "testnet4_readiness_report.json"

# Canonical Bitcoin Signet genesis 80-byte header (`nBits = 0x1e0377ae`, hash `00000008819873e9...`).
SIGNET_GENESIS_HEADER_HEX = (
    "01000000"
    "0000000000000000000000000000000000000000000000000000000000000000"
    "3ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a"
    "008f4d5f"
    "ae77031e"
    "8ad22203"
)


class Testnet4ReadinessOfflineTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        assert REPORT_PATH.is_file(), f"missing readiness report fixture: {REPORT_PATH}"
        cls.raw_text = REPORT_PATH.read_text(encoding="utf-8")
        cls.report = json.loads(cls.raw_text)
        cls.snapshot = cls.report["part_a_live_public_testnet4"]["snapshot"]

    def test_report_schema_honesty_and_host_path_scrubbing(self) -> None:
        # Must stay well below the 100 MB repo limit
        self.assertLess(len(self.raw_text.encode("utf-8")), 5 * 1024 * 1024)
        # Zero local host paths or secret tokens leaked
        for pat in (
            r"[A-Za-z]:\\Users",
            r"[A-Za-z]:/Users",
            r"(?:^|[^A-Za-z0-9])[Dd]:[\\/]",
            r"/Users/[A-Za-z0-9._-]+/",
            r"/home/[A-Za-z0-9._-]+/",
            r"\b(?:hf|ghp|gho|github_pat)_[A-Za-z0-9]{8,}",
        ):
            self.assertIsNone(re.search(pat, self.raw_text), f"unscrubbed pattern: {pat}")
        host_user = os.environ.get("USERNAME") or os.environ.get("USER") or ""
        if len(host_user) >= 4:
            self.assertNotIn(host_user.lower(), self.raw_text.lower(), "host username leaked in report")

        rep = self.report
        self.assertEqual(rep["schema"], "tl-testnet4-readiness-report-v1")
        self.assertEqual(rep["status"], "PASS")

        scope = rep["evidence_scope"]
        self.assertIs(scope["public_testnet4_broadcast_executed"], False)
        self.assertIs(scope["allow_public_broadcast"], False)
        self.assertIs(scope["live_funds_used"], False)
        self.assertIs(scope["bitcoin_l1_script_enforced_proof_verification"], False)

        # Every single qualification flag MUST remain strictly False
        qual = rep["qualification"]
        self.assertTrue(qual)
        for flag, val in qual.items():
            self.assertIs(val, False, f"qualification flag {flag} must be strictly False")
        for required_flag in (
            "public_testnet4_qualified",
            "public_testnet4_broadcast_authorized",
            "production_qualified",
            "mainnet_funded_verdict_binding",
            "custody_authorized",
            "bitvm3_onchain_verified",
            "bitcoin_enforced_proof_verification",
            "full_economic_transition_proved",
        ):
            self.assertIn(required_flag, qual)

        self.assertIs(rep["go_no_go_decision"]["public_testnet4_broadcast_go"], False)
        self.assertGreaterEqual(len(rep["go_no_go_decision"]["blocking_gap_ids"]), 5)

    def test_offline_cryptographic_reverification_of_committed_live_testnet4_snapshot(self) -> None:
        snap = self.snapshot
        self.assertEqual(snap["network"], "bitcoin-testnet4")
        self.assertIs(snap["read_only_observation"], True)
        self.assertIs(snap["allow_public_broadcast"], False)
        self.assertEqual(snap["genesis"]["block_hash"], TESTNET4_GENESIS_HEX)
        self.assertEqual(snap["genesis"]["header_hex"], TESTNET4_GENESIS_HEADER_HEX)
        self.assertGreaterEqual(snap["window_count"], 12)
        self.assertEqual(len(snap["window_headers"]), snap["window_count"])

        # Re-run full BIP94 header + PoW + MTP + retarget + chain-freshness/v2 audit 100% offline
        ev = evaluate_testnet4_readiness_snapshot(snap, allow_public_broadcast=False)
        self.assertIs(ev["allow_public_broadcast"], False)
        self.assertIs(ev["public_testnet4_qualified"], False)
        self.assertIs(ev["production_qualified"], False)

        audit = ev["bip94_header_audit"]
        self.assertTrue(audit["all_checks_passed"], audit["errors"])
        self.assertEqual(audit["errors"], [])
        self.assertTrue(audit["genesis_audit"]["pow_valid"])
        self.assertTrue(audit["window_summary"]["all_pow_valid"])
        self.assertTrue(audit["window_summary"]["all_within_testnet4_limit"])
        self.assertTrue(audit["window_summary"]["all_within_signet_circuit_limit"])
        self.assertGreaterEqual(audit["window_summary"]["exact_bip113_mtp_blocks_checked"], 1)

        ret = audit["retarget_boundary_audit"]
        self.assertIsNotNone(ret)
        self.assertTrue(ret["valid"], ret.get("errors"))
        self.assertTrue(ret["bip94_timewarp_guard_passed"])
        self.assertEqual(ret["retarget_height"] % 2016, 0)

        cf = ev["chain_freshness_v2_compatibility"]
        self.assertTrue(cf["header_level_compatible"])
        self.assertIs(cf["public_testnet4_circuit_ready"], False)
        self.assertEqual(
            cf["window_mapping"]["public_record_sha256"],
            self.report["part_a_live_public_testnet4"]["chain_freshness_v2_compatibility"]["window_mapping"]["public_record_sha256"],
        )
        gap_ids = {g["id"] for g in cf["circuit_and_protocol_gaps"]}
        for expected_id in ("GAP-T4-01", "GAP-T4-02", "GAP-T4-03", "GAP-T4-04", "GAP-T4-05", "GAP-T4-06", "GAP-T4-07", "GAP-T4-08"):
            self.assertIn(expected_id, gap_ids)

    def test_part_b_core31_p2a_cpfp_reorg_mtp_and_verifychain_invariants(self) -> None:
        pb = self.report["part_b_core31_local_rehearsal"]
        pol = pb["node_policy"]
        self.assertEqual(pol["acceptnonstdtxn"], 0)
        self.assertIs(pol["networkactive"], False)
        self.assertEqual(pol["connections"], 0)
        self.assertGreaterEqual(pol["simulated_fee_spike_minrelaytxfee_sat_vb"], 10.0)

        relay = pb["p2a_cpfp_package_relay"]
        s3 = relay["standard_3out_withdrawal"]
        self.assertEqual(s3["unsigned_bytes"], 209)
        self.assertTrue(1360 <= s3["vsize"] <= 1366, s3["vsize"])
        self.assertIs(s3["standalone_mempool_allowed"], False)
        self.assertIn("min relay fee", s3["standalone_reject_reason"].lower())
        self.assertIs(s3["ots_rbf_resign_refused"], True)

        p240 = relay["anchored_4out_p2a_240sat"]
        self.assertEqual(p240["parent_unsigned_bytes"], 222)
        self.assertTrue(1373 <= p240["parent_vsize"] <= 1379, p240["parent_vsize"])
        self.assertEqual(p240["p2a_sats"], P2A_STANDARD_DUST_SATS)
        self.assertEqual(p240["p2a_script_pubkey_hex"], P2A_SCRIPT_PUBKEY_HEX)
        self.assertIs(p240["parent_standalone_allowed"], False)
        self.assertEqual(p240["submitpackage_msg"], "success")
        self.assertEqual(p240["cpfp_child_zero_key_p2a_witness_items"], 0)
        self.assertGreaterEqual(p240["package_effective_feerate_sat_vb"], 10.0)
        self.assertIs(p240["mined_same_block_atomic"], True)

        p0 = relay["ephemeral_4out_p2a_0sat"]
        self.assertNotEqual(p0["nonzero_fee_parent_rejected_msg"], "success")
        self.assertEqual(p0["zero_fee_parent_fee_sats"], 0)
        self.assertEqual(p0["submitpackage_msg"], "success")
        self.assertIs(p0["mined_same_block_atomic"], True)

        reorg = pb["deep_reorg_and_freshness_rehearsal"]
        self.assertIs(reorg["fresh_delta_6_accepted"], True)
        self.assertIs(reorg["fresh_delta_7_refused"], True)
        self.assertEqual(reorg["reorg_6block"]["disconnected_blocks"], 6)
        self.assertIs(reorg["reorg_6block"]["checkpoint_invalidated_offchain_refused"], True)
        self.assertEqual(reorg["reorg_8block_deep"]["disconnected_blocks"], 8)
        self.assertIs(reorg["reorg_8block_deep"]["checkpoint_invalidated_offchain_refused"], True)
        self.assertIs(reorg["reorg_8block_deep"]["espresso_ledger_sticky_reorg_and_mutated_confirm_quarantined"], True)

        mtp = pb["bip94_timejump_and_bip113_mtp_rehearsal"]
        self.assertEqual(mtp["storm_blocks_mined"], 9)
        self.assertGreaterEqual(mtp["storm_tip_minus_mtp_secs"], 4800)
        self.assertIs(mtp["naive_locktime_lt_tip_time_would_accept"], True)
        self.assertIs(mtp["bip113_mtp_helper_refused"], True)
        self.assertIs(mtp["core31_testmempoolaccept_nonfinal_allowed"], False)
        self.assertIs(mtp["core31_testmempoolaccept_final_allowed"], True)
        self.assertLessEqual(mtp["backwards_timestamp_jump_secs"], -600)

        vc = pb["wallet_disabled_chain_verification"]
        self.assertEqual(vc["status"], "PASS")
        self.assertIs(vc["wallet_enabled"], False)
        self.assertEqual(vc["acceptnonstdtxn"], 0)
        self.assertEqual(vc["verifychain_level"], 4)
        self.assertIs(vc["verifychain_ok"], True)
        self.assertIs(vc["p2a_parent_and_child_verified_on_chain"], True)
        self.assertIs(vc["production_qualified"], False)

    def test_negative_broadcast_gate_refuses_true(self) -> None:
        with self.assertRaisesRegex(ValueError, "forbidden"):
            ensure_public_broadcast_disabled(True)
        with self.assertRaisesRegex(ValueError, "forbidden"):
            fetch_live_testnet4_snapshot(allow_public_broadcast=True)
        with self.assertRaisesRegex(ValueError, "forbidden"):
            evaluate_testnet4_readiness_snapshot(self.snapshot, allow_public_broadcast=True)
        bad_snap = copy.deepcopy(self.snapshot)
        bad_snap["allow_public_broadcast"] = True
        with self.assertRaisesRegex(ValueError, "allow_public_broadcast=False"):
            evaluate_testnet4_readiness_snapshot(bad_snap, allow_public_broadcast=False)

    def test_negative_mutated_pow_nonce_rejected(self) -> None:
        gen_bytes = bytes.fromhex(self.snapshot["genesis"]["header_hex"])
        bad_window = copy.deepcopy(self.snapshot["window_headers"])
        raw = bytearray(bytes.fromhex(bad_window[-1]["header_hex"]))
        raw[76] ^= 0xFF  # mutate nonce
        bad_window[-1]["header_hex"] = raw.hex()
        # Even if attacker updates claimed block_hash to SHA256d(mutated), PoW check MUST fail!
        bad_window[-1]["block_hash"] = sha256d(bytes(raw))[::-1].hex()
        res = audit_bip94_header_window(bad_window, genesis_header_80=gen_bytes)
        self.assertFalse(res["all_checks_passed"])
        self.assertTrue(any("PoW invalid" in e for e in res["errors"]), res["errors"])

    def test_negative_non_canonical_and_negative_nbits_rejected(self) -> None:
        for bad_bits in (0x1D80FFFF, 0x1F000377, 0x1D000000, 0x03123456, 0x21010000):
            with self.assertRaises(ValueError, msg=f"expected rejection for 0x{bad_bits:08x}"):
                compact_bits_to_target(bad_bits)

    def test_negative_signet_difficulty_header_fails_testnet4_limit(self) -> None:
        # Canonical Signet genesis header (nBits = 0x1e0377ae): passes Signet circuit limit, fails Testnet4 limit!
        hdr = bytes.fromhex(SIGNET_GENESIS_HEADER_HEX)
        parsed = parse_block_header_80(hdr)
        self.assertEqual(parsed["nbits"], SIGNET_POW_LIMIT_BITS)
        self.assertTrue(parsed["pow_valid"])
        self.assertTrue(parsed["target_within_signet_circuit_limit"])
        self.assertFalse(parsed["target_within_testnet4_limit"])

        # Feeding a Signet-difficulty header into the BIP94 window auditor MUST fail Testnet4 limit check!
        gen_bytes = bytes.fromhex(self.snapshot["genesis"]["header_hex"])
        bad_window = copy.deepcopy(self.snapshot["window_headers"])
        bad_window[-1]["header_hex"] = SIGNET_GENESIS_HEADER_HEX
        bad_window[-1]["block_hash"] = parsed["block_hash"]
        res = audit_bip94_header_window(bad_window, genesis_header_80=gen_bytes)
        self.assertFalse(res["all_checks_passed"])
        self.assertTrue(any("easier than Testnet4 limit" in e for e in res["errors"]), res["errors"])

    def test_negative_wrong_genesis_header_rejected(self) -> None:
        wrong_gen = bytearray(bytes.fromhex(TESTNET4_GENESIS_HEADER_HEX))
        wrong_gen[76] ^= 0x01
        res = audit_bip94_header_window(self.snapshot["window_headers"], genesis_header_80=bytes(wrong_gen))
        self.assertFalse(res["all_checks_passed"])
        self.assertTrue(any("genesis hash mismatch" in e for e in res["errors"]), res["errors"])

    def test_negative_broken_prev_hash_chain_rejected(self) -> None:
        gen_bytes = bytes.fromhex(self.snapshot["genesis"]["header_hex"])
        bad_window = copy.deepcopy(self.snapshot["window_headers"])
        raw = bytearray(bytes.fromhex(bad_window[5]["header_hex"]))
        raw[4] ^= 0x01  # break prev_block_hash link
        bad_window[5]["header_hex"] = raw.hex()
        bad_window[5]["block_hash"] = sha256d(bytes(raw))[::-1].hex()
        res = audit_bip94_header_window(bad_window, genesis_header_80=gen_bytes)
        self.assertFalse(res["all_checks_passed"])
        self.assertTrue(any("broken prev_block_hash link" in e for e in res["errors"]), res["errors"])

    def test_negative_bip94_timewarp_retarget_violation_rejected(self) -> None:
        gen_bytes = bytes.fromhex(self.snapshot["genesis"]["header_hex"])
        bad_ret = copy.deepcopy(self.snapshot["latest_retarget_boundary"])
        prev_parsed = parse_block_header_80(bytes.fromhex(bad_ret["prev_block"]["header_hex"]))
        cur_raw = bytearray(bytes.fromhex(bad_ret["retarget_block"]["header_hex"]))
        # Set timestamp to prev - 601s (1 second past BIP94's -600s timewarp floor!)
        violating_ts = prev_parsed["timestamp"] - (BIP94_TIMEWARP_MAX_BACKWARD_SECS + 1)
        cur_raw[68:72] = struct.pack("<I", violating_ts)
        bad_ret["retarget_block"]["header_hex"] = cur_raw.hex()
        bad_ret["retarget_block"]["block_hash"] = sha256d(bytes(cur_raw))[::-1].hex()
        res = audit_bip94_header_window(
            self.snapshot["window_headers"],
            genesis_header_80=gen_bytes,
            retarget_boundary=bad_ret,
        )
        self.assertFalse(res["all_checks_passed"])
        self.assertFalse(res["retarget_boundary_audit"]["bip94_timewarp_guard_passed"])
        self.assertTrue(any("BIP94 timewarp guard violated" in e for e in res["errors"]), res["errors"])

    def test_negative_bip113_mtp_violation_rejected(self) -> None:
        gen_bytes = bytes.fromhex(self.snapshot["genesis"]["header_hex"])
        bad_window = copy.deepcopy(self.snapshot["window_headers"])
        prior_11 = [
            parse_block_header_80(bytes.fromhex(e["header_hex"]))["timestamp"]
            for e in bad_window[-12:-1]
        ]
        mtp = compute_bip113_mtp(prior_11)
        last_raw = bytearray(bytes.fromhex(bad_window[-1]["header_hex"]))
        last_raw[68:72] = struct.pack("<I", mtp)  # consensus requires strict `time > MTP`
        bad_window[-1]["header_hex"] = last_raw.hex()
        bad_window[-1]["block_hash"] = sha256d(bytes(last_raw))[::-1].hex()
        res = audit_bip94_header_window(bad_window, genesis_header_80=gen_bytes)
        self.assertFalse(res["all_checks_passed"])
        self.assertTrue(any("BIP113 MTP consensus violation" in e for e in res["errors"]), res["errors"])

    def test_fee_and_cpfp_calculator_invariants(self) -> None:
        plan = calculate_withdrawal_fee_and_cpfp_plan(
            {"minimumFee": 1, "economyFee": 1, "hourFee": 1, "halfHourFee": 1, "fastestFee": 1}
        )
        by_tier = {row["tier"]: row for row in plan["fee_tiers"]}
        self.assertTrue(by_tier["live_fastest"]["hardcoded_2500sat_covers_3out"])
        self.assertFalse(by_tier["adversarial_10x_fastest"]["hardcoded_2500sat_covers_3out"])
        self.assertFalse(by_tier["adversarial_100x_fastest"]["hardcoded_2500sat_covers_4out_p2a"])
        self.assertGreater(by_tier["adversarial_100x_fastest"]["hardcoded_2500sat_deficit_4out_sats"], 130_000)
        for row in plan["fee_tiers"]:
            effective = (HARDCODED_V3_FEE_SATS + row["cpfp_child_rescue_fee_sats"]) / row["cpfp_package_vsize"]
            self.assertGreaterEqual(effective, row["target_feerate_sat_vb"] - 1e-9, row)


if __name__ == "__main__":
    unittest.main()
