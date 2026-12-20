"""Run with python scripts/test_slot02_meter.py. The receipt checks are offline accounting tests."""
from io import BytesIO
import json
from pathlib import Path
import unittest

from slot02_meter import FRAME, deliver, fingerprint, receive, reconcile

HERE = Path(__file__).resolve().parents[1] / "docs/slot02_market"
ORDER = dict(escrow_id="demo", prompt=[5, 7, 9], rate_per_token=10, limit=4, vocab_size=1248)


class Stream(unittest.TestCase):
    def test_equal_ids_in_distinct_positions_count(self):
        ids = [0] * 4
        delivered = deliver(ids, ORDER, retry_first=True)
        self.assertEqual(delivered["retransmissions"], 1)
        self.assertEqual(reconcile(ORDER, delivered, ids, 4), 40)

    def test_length_is_not_a_quota(self):
        ids = [7, 2]
        self.assertEqual(reconcile(ORDER, deliver(ids, ORDER), ids, 2), 20)

    def test_short_delivery_and_same_length_mismatch(self):
        for ids in ([0] * 3, [0, 0, 0, 1]):
            with self.subTest(ids=ids), self.assertRaises(ValueError):
                reconcile(ORDER, deliver(ids, ORDER), [0] * 4, 4)

    def test_count_mismatch(self):
        for count in (0, 3, 5):
            with self.subTest(count=count), self.assertRaises(ValueError):
                reconcile(ORDER, deliver([0] * 4, ORDER), [0] * 4, count)

    def test_other_escrow_or_rate(self):
        delivered = deliver([3], ORDER)
        for change in (dict(escrow_id="different"), dict(rate_per_token=12)):
            with self.subTest(change=change), self.assertRaises(ValueError):
                reconcile(ORDER | change, delivered, [3], 1)

    def test_frame_errors(self):
        first = FRAME.pack(b"T", 0, 2)
        end = FRAME.pack(b"E", 1, 0)
        for name, raw in {
            "empty": FRAME.pack(b"E", 0, 0),
            "disconnect": first,
            "partial": first + end[:-1],
            "conflict": first + FRAME.pack(b"T", 0, 3) + end,
            "missing": first + FRAME.pack(b"T", 2, 2) + end,
            "invalid_id": FRAME.pack(b"T", 0, 1248) + end,
            "after_end": first + end + first,
            "wrong_end": first + FRAME.pack(b"E", 2, 0),
            "over_cap": first + FRAME.pack(b"T", 1, 3) + end,
            "too_many_retries": first * 3 + end,
        }.items():
            with self.subTest(name=name), self.assertRaises(ValueError):
                receive(BytesIO(raw), 1, 1248)


class RecordedRuns(unittest.TestCase):
    def test_receipts(self):
        for file, winner, charge in (("receipt.json", "south", 40), ("north.json", "north", 28)):
            r = json.loads((HERE / file).read_text())
            with self.subTest(file=file):
                self.assertEqual(r["winner"], winner)
                m = r["meter"]
                self.assertEqual(fingerprint(r["policy"]), m["order"]["policy_hash"])
                self.assertEqual(m["order"]["escrow_id"], r["locked"]["escrow"]["escrow_id"])
                self.assertEqual(r["policy"]["provider_address"], r["addresses"][winner])
                self.assertEqual(r["policy"]["rate_per_token"], m["order"]["rate_per_token"])
                self.assertEqual(m["order"]["prompt"], r["request"]["prompt"])
                self.assertEqual(m["delivery"]["received_count"], 4)
                self.assertEqual(m["delivery"]["retransmissions"], 1)
                self.assertEqual(m["verifier"]["exit_code"], 4)
                price = reconcile(m["order"], m["delivery"], r["request"]["reply"], m["verifier"]["verified_m"])
                self.assertEqual(price, charge)
                locked, paid = r["locked"], r["paid"]
                self.assertEqual(paid["escrow"]["total_tokens_served"] - locked["escrow"]["total_tokens_served"],
                                 m["ledger_token_delta"])
                self.assertEqual(m["ledger_token_delta"], 4)
                self.assertEqual(locked["escrow"]["balance"] - paid["escrow"]["balance"], charge)
                self.assertEqual(paid["balances"][winner] - locked["balances"][winner], charge)
                for stage in ("short", "long", "altered", "replay"):
                    baseline = paid if stage == "replay" else locked
                    self.assertEqual(r[stage]["receipt"]["disposition"], "economic_rejected")
                    for field in ("main_hash", "escrow", "balances"):
                        self.assertEqual(r[stage][field], baseline[field])

    def test_fresh_meter_only(self):
        obs = json.loads((HERE / "aleph_meter.json").read_text())
        self.assertEqual(obs["settled_atoms"], 0)
        self.assertEqual(len(obs["runs"]), 8)
        for a, b in zip(obs["runs"][::2], obs["runs"][1::2]):
            self.assertEqual(a["reply_sha256"], b["reply_sha256"])
            self.assertEqual(a["transcript_sha256"], b["transcript_sha256"])
            for row in (a, b):
                self.assertEqual(row["received_output_ids"], row["generated_output_ids"])
                self.assertLessEqual(row["received_output_ids"], row["limit"])
                self.assertEqual(row["ignored_retry_frames"], 1)
        self.assertEqual(sum(r["received_output_ids"] for r in obs["runs"]), obs["total_received_including_reruns"])


if __name__ == "__main__":
    unittest.main()
