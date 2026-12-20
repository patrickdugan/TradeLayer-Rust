"""Offline checks for the custody boundary and the public live-test receipt."""
import copy
import json
from pathlib import Path
import unittest

from cryptography.exceptions import InvalidSignature
from qsb2 import tx as bitcoin
from redemption_record import REDEMPTION_PIN, REL_REDEMPTION, from_report

from espresso_whir_custody import (
    WhirCustodyError, authenticate, build_espresso_whir_record, check_verdict,
    compute_ordered_payout_vector_hash_v2, digest, funding_root, guardian_script,
    p2wsh_script_pubkey, quorum_root, strict_json, verify_guardians, VK_PIN,
    isolated_chain, SIGNET_GENESIS, GENESIS,
)


class CustodyTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        path = Path(__file__).resolve().parents[2] / "fixtures/espresso_whir_oracle_custody_report.json"
        cls.report = strict_json(path.read_bytes())

    def test_oracle_requires_distinct_authenticated_votes(self):
        r = self.report
        keys, votes = r["oracle_keys"], r["attestations"]
        values = dict(statementDigest=r["statement_digest"], checkpointDigest=r["checkpoint_digest"])
        self.assertEqual(quorum_root(keys), r["statement"]["attestation_root"])
        authenticate(keys, votes, values)
        for bad in ([], votes[:1], [votes[0]] * 2,
                    [votes[0], dict(votes[1], index=True)]):
            with self.assertRaises(WhirCustodyError):
                authenticate(keys, bad, values)
        with self.assertRaises(WhirCustodyError):
            authenticate([keys[0]] * 3, votes, values)
        for field in values:
            with self.assertRaises(WhirCustodyError):
                authenticate(keys, votes, {**values, field: "ff"*32})
        with self.assertRaises(WhirCustodyError):
            authenticate(keys, votes, values, SIGNET_GENESIS)

    def test_explicit_private_chain_only(self):
        class View:
            def __init__(self):
                self.network = dict(networkactive=False, connections=0)
                self.info = dict(chain="signet", signet_challenge="51")

            def call(self, method, *args):
                return {"getnetworkinfo": self.network, "getblockchaininfo": self.info,
                        "getblockhash": SIGNET_GENESIS}[method]

        view = View()
        self.assertEqual(isolated_chain(view, "signet"), SIGNET_GENESIS)
        self.assertNotEqual(SIGNET_GENESIS, GENESIS)
        with self.assertRaises(WhirCustodyError):
            isolated_chain(view, "regtest")
        for key, value in (("connections", 1), ("networkactive", True)):
            view = View()
            view.network[key] = value
            with self.assertRaises(WhirCustodyError):
                isolated_chain(view, "signet")
        view = View()
        for challenge in ("", None, "different"):
            view.info["signet_challenge"] = challenge
            with self.assertRaises(WhirCustodyError):
                isolated_chain(view, "signet")

    def test_reconstruct_signed_statement_and_public_record(self):
        """Cross-check the Rust preimages with only the published test evidence."""
        self._check_statement(self.report, b"regtest")

    def test_reconstruct_private_signet_statement_and_public_record(self):
        path = Path(__file__).resolve().parents[2] / "fixtures/private_signet_whir_redemption.json"
        r = strict_json(path.read_bytes())
        self.assertEqual(r["network"], "signet")
        self.assertEqual(funding_root(r["prevouts"], "signet"), r["statement"]["funding_set_root"])
        self.assertNotEqual(funding_root(r["prevouts"]), r["statement"]["funding_set_root"])
        self._check_statement(r, b"signet-51")

    def _check_statement(self, r, network):
        s = r["statement"]
        raw = bytes.fromhex(r["unsigned_tx"])
        tx = bitcoin.parse_tx(raw)
        unpack = bytes.fromhex

        def field(key):
            value = s[key].encode("ascii")
            return len(value).to_bytes(4, "big") + value

        def number(key, width=8):
            return s[key].to_bytes(width, "big")

        self.assertEqual([(i.txid, i.vout) for i in tx.inputs],
                         [(i["txid"], i["vout"]) for i in r["prevouts"]])
        self.assertEqual(tx.outputs[:-1], [(o["amount_sats"], unpack(o["script_pubkey_hex"]))
                                         for o in s["payouts"]])
        self.assertEqual(tx.outputs[-1], (s["residual_sats"], b"\x00\x20" + unpack(s["residual_vault_id"][7:])))
        self.assertEqual(sum(o[0] for o in tx.outputs) + s["fee_sats"], s["funding_total_sats"])
        self.assertEqual(s["funding_total_sats"], sum(i["sats"] for i in r["prevouts"]))
        self.assertEqual(compute_ordered_payout_vector_hash_v2(tx.outputs[:-1]), s["ordered_payout_vector_hash_v2"])
        checkpoint = digest(
            b"TL-STATE-ORACLE-CHECKPOINT-V1|" + number("oracle_epoch")
            + unpack(s["state_root_prev"]) + unpack(s["state_root_next"])
            + field("oracle_mode") + field("oracle_quorum_id") + unpack(s["attestation_root"])
            + number("checkpoint_height") + number("freshness_max_blocks") + bytes([s["fraud_halted"]]))
        self.assertEqual(checkpoint, r["checkpoint_digest"])
        economic = digest(
            b"TL-WHIR-ORACLE-SETTLEMENT-V1|" + unpack(checkpoint) + unpack(s["funding_set_root"])
            + number("funding_total_sats", 16) + unpack(s["ordered_payout_vector_hash_v2"])
            + field("residual_vault_id") + field("residual_profile")
            + number("residual_sats", 16) + number("fee_sats", 16) + number("expiry_height")
            + bytes([s["timelocked_unwind"]]) + field("whir_program_id") + field("soundness_regime"))
        statement = digest(b"TL-WHIR-ORACLE-SETTLEMENT-V2|" + network + b"|r1_f6_4_p16|ALL|"
                           + unpack(economic) + unpack(r["checkpoint_block"]) + unpack(digest(raw)))
        self.assertEqual(statement, r["statement_digest"])
        record = build_espresso_whir_record(
            statement_digest_hex=statement, checkpoint_digest_hex=checkpoint,
            state_root_prev_hex=s["state_root_prev"], state_root_next_hex=s["state_root_next"],
            ordered_payout_vector_hash_v2_hex=s["ordered_payout_vector_hash_v2"],
            residual_vault_id=s["residual_vault_id"], residual_profile=s["residual_profile"],
            funding_set_root_hex=s["funding_set_root"], attestation_root_hex=s["attestation_root"],
            funding_txid_hex=tx.inputs[0].txid, funding_vout=tx.inputs[0].vout,
            funded_sats=s["funding_total_sats"], payouts_plus_residual_sats=sum(n for n, _ in tx.outputs),
            max_fee_sats=2500, csv_delay_blocks=7, dispute_window_blocks=7,
            oracle_epoch=s["oracle_epoch"], checkpoint_height=s["checkpoint_height"])
        self.assertEqual(digest(record), r["whir_record_sha256"])
        if network == b"signet-51":
            public = from_report(r)
            self.assertEqual(len(public), 828)
            self.assertEqual(public[-210:], raw)
            self.assertEqual(digest(public), r["redemption_proof"]["record_sha256"])
            reservation = b"TL-ESPRESSO-REDEEM-V1|" + unpack(digest(record)) + unpack(digest(public)) + raw
        else:
            reservation = b"TL-ESPRESSO-RESERVE-V2|" + unpack(digest(record)) + raw
        for signer in r["signers"].values():
            self.assertEqual(signer["receipt"]["vk_sha256"], VK_PIN)
            self.assertEqual(signer["receipt"]["statement_sha256"], digest(record))
            self.assertEqual(signer["fingerprint"], digest(reservation))
            if network == b"signet-51":
                self.assertEqual(signer["redemption_receipt"]["vk_sha256"], REDEMPTION_PIN)
                self.assertEqual(signer["redemption_receipt"]["relation_id"], REL_REDEMPTION)
                self.assertEqual(signer["redemption_record_sha256"], digest(public))

    def test_two_bitcoin_signatures_and_exact_transaction(self):
        r = self.report
        raw = bytes.fromhex(r["unsigned_tx"])
        tx = bitcoin.parse_tx(raw)
        self.assertEqual(tx.txid(), r["settlement"]["txid"])
        self.assertEqual(tx.serialize(False), raw)
        self.assertEqual(funding_root(r["prevouts"]), r["statement"]["funding_set_root"])
        self.assertEqual(p2wsh_script_pubkey(guardian_script(r["guardians"])).hex(), r["prevouts"][1]["script"])
        signatures = [bytes.fromhex(s) for s in r["guardian_signatures"]]
        verify_guardians(r, tx, signatures)
        with self.assertRaises(InvalidSignature):
            verify_guardians(r, tx, signatures[::-1])
        for index in range(2):
            changed = list(signatures)
            changed[index] = changed[index][:-1] + b"\x81"
            with self.assertRaises(WhirCustodyError):
                verify_guardians(r, tx, changed)
        for field in ("sequence", "locktime", "version", "outpoint", "order", "amount"):
            changed = copy.deepcopy(tx)
            if field == "sequence":
                changed.inputs[0].sequence -= 1
            elif field == "locktime":
                changed.locktime += 1
            elif field == "version":
                changed.version += 1
            elif field == "outpoint":
                changed.inputs[1].vout += 1
            elif field == "order":
                changed.outputs.reverse()
            else:
                amount, script = changed.outputs[0]
                changed.outputs[0] = (amount-1, script)
            with self.assertRaises(InvalidSignature):
                verify_guardians(r, changed, signatures)

    def test_receipts_and_refusals(self):
        r = self.report
        self.assertFalse(any(r["qualification"].values()))
        self.assertEqual(set(r["signers"]), {"guardian0", "guardian1", "pqsb"})
        self.assertEqual(len({item["fingerprint"] for item in r["signers"].values()}), 1)
        for item in r["signers"].values():
            self.assertEqual(item["receipt"]["vk_sha256"], VK_PIN)
            self.assertEqual(item["receipt"]["statement_sha256"], r["whir_record_sha256"])
            self.assertEqual(item["unsigned_sha256"], digest(bytes.fromhex(r["unsigned_tx"])))
        before = digest(json.dumps(r["initial_journals"], sort_keys=True).encode())
        for case in ("stale_active_chain", "missing_attestations", "missing_proof",
                     "independent_verifier", "corrupt_whir_proof", "different_authenticated_statement"):
            self.assertIn(case, r["negative_controls"])
        for item in r["negative_controls"].values():
            self.assertEqual(item["signatures"], 0)
            self.assertEqual(item["journals_before_sha256"], before)
            self.assertEqual(item["journals_after_sha256"], before)

    def test_reject_ambiguous_verifier_output(self):
        for raw in ('{"ok":false,"ok":true}', '{"ok":true}\n{}', '{"x":NaN}', '[]', 'log\n{"ok":true}'):
            with self.assertRaises((ValueError, WhirCustodyError)):
                strict_json(raw)

    def test_inconsistent_or_unqualified_verifier_receipt(self):
        signer = self.report["signers"]["guardian0"]
        receipt = copy.deepcopy(signer["receipt"])
        # Test the receipt parser in isolation. No proof or signing functions are called.
        receipt.update(statement_sha256=digest(b"record"), envelope_sha256=digest(b"proof"), envelope_bytes=5)
        base = dict(receipt, action="verify", exit_code=0, pure_cpu_verifier_zero_cuda=True,
                    receipt=receipt, soundness_gate=signer["soundness_gate"])
        check_verdict(base, b"record", b"proof")
        for path, bad in (
            ("status", "rejected"), ("exit_code", False), ("profile_id", "other"),
            ("receipt.vk_sha256", ""), ("receipt.statement_sha256", "00"*32),
            ("receipt.envelope_sha256", ""), ("receipt.relation_id", "other"),
            ("receipt.honesty.vk_authenticated", 1), ("receipt.honesty.custody_authorized", True),
            ("soundness_gate.gate_passed", "true"), ("soundness_gate.regime", "CapacityBound"),
            ("soundness_gate.interactive_union_bound_bits", 99.99),
        ):
            altered = copy.deepcopy(base)
            obj = altered
            *parts, key = path.split(".")
            for part in parts:
                obj = obj[part]
            obj[key] = bad
            with self.assertRaises(WhirCustodyError, msg=path):
                check_verdict(altered, b"record", b"proof")
