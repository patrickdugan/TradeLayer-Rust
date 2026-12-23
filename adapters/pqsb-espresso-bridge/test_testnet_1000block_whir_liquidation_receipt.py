"""Offline verification test for the live 1,000-block Signet WHIR EspressoVM liquidation report."""

from __future__ import annotations

import json
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FIXTURES = ROOT / "fixtures"
REPORT = FIXTURES / "testnet_1000block_whir_liquidation_report.json"
BUNDLE = FIXTURES / "testnet_1000block_whir_liquidation_bundle.json"

import sys

BRIDGE_DIR = Path(__file__).resolve().parent
if str(BRIDGE_DIR) not in sys.path:
    sys.path.insert(0, str(BRIDGE_DIR))

from general_proof_record import V3_PROOF_ORDER, V3_PROOF_SPECS


class Testnet1000BlockWhirLiquidationReceiptTests(unittest.TestCase):
    def test_report_and_bundle_invariants_and_scrubbing(self) -> None:
        self.assertTrue(REPORT.is_file(), f"missing report: {REPORT}")
        self.assertTrue(BUNDLE.is_file(), f"missing bundle: {BUNDLE}")
        raw_text = REPORT.read_text(encoding="utf-8")
        # Zero host paths or secrets leaked
        for forbidden in ("C:\\Users", "C:/Users", "D:\\", "D:/", "patri"):
            self.assertNotIn(forbidden, raw_text, f"unscrubbed path token: {forbidden}")

        rep = json.loads(raw_text)
        bun = json.loads(BUNDLE.read_text(encoding="utf-8"))

        self.assertEqual(rep["status"], "PASS")
        self.assertEqual(rep["mode"], "testnet_clearing_v3")
        self.assertEqual(rep["campaign_mode"], "testnet_1000block_whir_liquidation_e2e")
        self.assertEqual(rep["network"], "signet")
        self.assertEqual(rep["acceptnonstdtxn"], 0)
        self.assertEqual(rep["connections"], 0)
        self.assertFalse(rep["networkactive"])

        # Qualification honesty: every flag strictly False
        self.assertTrue(rep["qualification"])
        for k, v in rep["qualification"].items():
            self.assertIs(v, False, f"qualification flag {k} must be False")
        self.assertIs(rep["testnet4_verifier_config"]["allow_public_broadcast"], False)
        self.assertIs(rep["evidence_scope"]["public_testnet4_executed"], False)
        self.assertIs(rep["evidence_scope"]["live_funds_used"], False)
        self.assertIs(rep["evidence_scope"]["dlc_or_adaptor_signatures_used"], False)
        self.assertIs(rep["evidence_scope"]["bitcoin_l1_script_enforced_proof_verification"], False)

        # Phase 1: 1,000-block random walk (0.01%..0.10%), 10-trade + 100-trade cohorts, liquidations
        c1 = rep["thousand_block_campaign"]["primary_long_liquidation_run"]
        self.assertEqual(c1["oracleBlocks"], 1000)
        self.assertEqual(c1["upSteps"] + c1["downSteps"], 1000)
        self.assertGreaterEqual(c1["minStepBpsX100"], 100)
        self.assertLessEqual(c1["maxStepBpsX100"], 1000)
        self.assertEqual(c1["cohortATradeCount"], 10)
        self.assertEqual(c1["cohortBTradeCount"], 100)
        self.assertGreaterEqual(c1["totalMatchedTradeReceipts"], 112)
        self.assertGreaterEqual(c1["fundingEpochsSettled"], 40)
        self.assertGreaterEqual(c1["markEpochsSettled"], 1000)
        self.assertTrue(any(ev["owner"] == "dave" and ev["status"] == "Closed" for ev in c1["liquidationEvents"]))
        self.assertEqual(c1["openPositionsFinal"], 0)
        self.assertEqual(c1["lockedMarginFinal"], 0)
        self.assertEqual(c1["restingOrdersFinal"], 0)
        self.assertEqual(c1["unfundedLossAtoms"], 0)
        self.assertEqual(c1["resiliency"]["conservationCheckedBlocks"], 1000)
        self.assertTrue(c1["resiliency"]["duplicateTxidRejectedAtomically"])
        self.assertTrue(c1["resiliency"]["insufficientMarginRejectedAtomically"])
        self.assertTrue(c1["resiliency"]["outOfGuardLiquidationHalted"])
        self.assertGreater(c1["resiliency"]["insuranceBackstopCoveredAtoms"], 0)

        c2 = rep["thousand_block_campaign"]["secondary_short_liquidation_run"]
        self.assertEqual(c2["oracleBlocks"], 1000)
        self.assertTrue(any(ev["owner"] == "erin" and ev["status"] == "Closed" for ev in c2["liquidationEvents"]))

        # Phase 2: 1,000 real Bitcoin Core Signet PoW blocks + OP_RETURN anchors
        chain_1k = rep["signet_1000block_chain"]
        self.assertEqual(chain_1k["real_pow_blocks_mined"], 1000)
        self.assertEqual(chain_1k["end_height"] - chain_1k["start_height"], 1000)
        self.assertEqual(len(chain_1k["anchored_milestones"]), 6)

        # Phase 3-5: All 6 WHIR proofs, 3 independent signers, resiliency drills, mempool relay
        for k in V3_PROOF_ORDER:
            meta = rep["v3_proofs"][k]
            self.assertEqual(meta["vk_sha256"], V3_PROOF_SPECS[k]["vk_pin"])
            self.assertTrue(meta["strict_interactive_passed"])
            self.assertEqual(meta["parser_controls_rejected"], 16)
            self.assertIn(k, bun["public_hex"])
        self.assertEqual(rep["worker_processes"], 3)
        self.assertGreaterEqual(len(rep["negative_controls"]), 40)
        self.assertTrue(rep["resiliency_drills"]["bip113_mtp_nonfinal_refused"])
        self.assertTrue(rep["resiliency_drills"]["live_rival_fork_same_height_reorg_refused"]["journals_unchanged"])
        self.assertFalse(rep["resiliency_drills"]["bip62_high_s_core_mempool_rejected"]["allowed"])
        self.assertTrue(rep["resiliency_drills"]["mid_solve_crash_ots_locked"])
        self.assertTrue(rep["resiliency_drills"]["reserved_before_solve_relay_promotion_refused"])
        self.assertTrue(rep["resiliency_drills"]["reorg_stickiness_and_mutated_confirm_quarantined"])
        self.assertTrue(rep["replay_refused_unchanged"])
        self.assertTrue(rep["settlement"]["mempool_accepted"])
        self.assertEqual(rep["settlement"]["mining_method"], "mempool_generatetoaddress")

        # Phase 6: Wallet-disabled verifychain 4 0 across 1,100+ blocks + UTXO-Ref V3 cross-verification
        cv = rep["wallet_disabled_chain_verification"]
        self.assertEqual(cv["status"], "PASS")
        self.assertIs(cv["wallet_enabled"], False)
        self.assertEqual(cv["verifychain_level"], 4)
        self.assertGreaterEqual(cv["verifychain_blocks_checked"], 1110)
        self.assertTrue(cv["verifychain_ok"])

        xv = rep["utxoref_v3_cross_verification"]
        self.assertTrue(xv["ok"])
        self.assertEqual(xv["linkageChecksPassed"], 12)
        self.assertIs(xv["productionQualified"], False)


if __name__ == "__main__":
    unittest.main()
