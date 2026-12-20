"""Offline checks for the demo's experimental Bitcoin quote format."""
import unittest

from slot02_market import MAGIC, MODEL, OFFER, choose, scan


class Quotes(unittest.TestCase):
    def read(self, *, rate=10, expiry=108, model=MODEL, prop=1, magic=MAGIC,
             change="0014ab", inputs=1, suffix=b"", source_type="witness_v0_keyhash"):
        payload = OFFER.pack(magic, bytes.fromhex(model), prop, rate, expiry)
        data = bytes([106, len(payload)]) + payload + suffix
        tx = dict(txid="offer", vin=[dict(txid="fund", vout=0)] * inputs,
                  vout=[dict(scriptPubKey=dict(hex=data.hex())), dict(scriptPubKey=dict(hex=change))])
        def source(txid, index):
            self.assertEqual((txid, index), ("fund", 0))
            return dict(type=source_type, hex="0014ab", address="payee")
        return scan(dict(height=108, tx=[{}, tx]), source, 108)

    def test_inclusive_expiry(self):
        self.assertEqual(self.read()[0]["provider"], "payee")
        self.assertEqual(self.read(expiry=107), [])

    def test_format_and_asset(self):
        for kw in (dict(magic=b"TSQ2"), dict(model="ff" * 32), dict(prop=2),
                   dict(rate=0), dict(suffix=b"\0")):
            with self.subTest(**kw):
                self.assertFalse(self.read(**kw))

    def test_owner(self):
        self.assertFalse(self.read(inputs=2))
        self.assertFalse(self.read(change="0014cc"))
        self.assertFalse(self.read(source_type="nonstandard"))

    def test_cap_and_budget(self):
        self.assertIsNone(choose(self.read(), 4, 9))
        self.assertIsNone(choose(self.read(rate=26), 4, 30))
        self.assertEqual(choose(self.read(rate=25), 4, 25)["rate"], 25)

    def test_best_price_and_ties(self):
        offers = [dict(txid="c", rate=13), dict(txid="b", rate=10), dict(txid="a", rate=10)]
        self.assertEqual(choose(offers, 4, 15)["txid"], "a")
        self.assertEqual(choose(offers[::-1], 4, 15)["txid"], "a")


if __name__ == "__main__":
    unittest.main()
