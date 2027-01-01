"""Self-contained RegVM-08 differential adapter mirroring TradeLayer-Rust semantics."""
from __future__ import annotations

from hashlib import sha256
import unittest

TL_STATE_TAG = b"TLR_PROTOCOL_STATE_V1"


def check_type5_spot_fill(
    *,
    seller_base_init: int,
    buyer_quote_init: int,
    sell_offer: int,
    sell_want: int,
    buy_offer: int,
    buy_want: int,
    fill_base: int,
    fill_quote: int,
) -> tuple[bool, str, tuple[int, int, int, int] | None]:
    """Exact integer semantics shared by TradeLayer-Rust (`src/spot.rs`) and REGVM-08."""
    if min(sell_offer, sell_want, buy_offer, buy_want, fill_base, fill_quote) <= 0:
        return False, "nonpositive", None
    if sell_offer > seller_base_init or buy_offer > buyer_quote_init:
        return False, "insufficient_balance", None
    if buy_offer * sell_offer < sell_want * buy_want:
        return False, "orders_do_not_cross", None
    if fill_base > sell_offer or fill_base > buy_want or fill_quote > buy_offer:
        return False, "fill_exceeds_order", None
    if not ((fill_quote - 1) * sell_offer < fill_base * sell_want <= fill_quote * sell_offer):
        return False, "maker_ceiling_mismatch", None
    post = (seller_base_init - fill_base, fill_base, fill_quote, buyer_quote_init - fill_quote)
    assert post[0] + post[1] == seller_base_init
    assert post[2] + post[3] == buyer_quote_init
    return True, "ok", post


def step_state_root(
    old_epoch: int,
    old_root: bytes,
    batch_tx_root: bytes,
    supply: int,
    available: int,
    channel_escrow: int,
    pending_reserved: int,
    pnl_rounding_residual: int,
) -> tuple[bool, bytes | None]:
    """Exact TradeLayer conservation + fail-closed rounding residual + TLR_PROTOCOL_STATE_V1 root."""
    if min(available, channel_escrow, pending_reserved) < 0:
        return False, None
    if available + channel_escrow + pending_reserved != supply:
        return False, None
    if pnl_rounding_residual != 0:
        return False, None
    new_epoch = old_epoch + 1
    new_root = sha256(TL_STATE_TAG + old_root + batch_tx_root + new_epoch.to_bytes(4, "little")).digest()
    return True, new_root


class TestRegVM08TradeLayerAdapter(unittest.TestCase):
    def test_spot_exchange_differential_vectors(self) -> None:
        # Matches TradeLayer-Rust tests/spot_exchange.rs::type5_maker_sell_partial_price_improvement_returns_unspent_quote
        ok, _, post = check_type5_spot_fill(
            seller_base_init=1000, buyer_quote_init=1000,
            sell_offer=100, sell_want=200, buy_offer=220, buy_want=100,
            fill_base=100, fill_quote=200,
        )
        self.assertTrue(ok)
        self.assertEqual(post, (900, 100, 200, 800))

        # Ceiling rounding: sell 3 for 10, fill 1 -> ceil(10/3) = 4
        ok_c, _, _ = check_type5_spot_fill(
            seller_base_init=1000, buyer_quote_init=1000,
            sell_offer=3, sell_want=10, buy_offer=10, buy_want=3,
            fill_base=1, fill_quote=4,
        )
        self.assertTrue(ok_c)

        # Underpaid ceiling (3 instead of 4) rejected
        bad_c, reason, _ = check_type5_spot_fill(
            seller_base_init=1000, buyer_quote_init=1000,
            sell_offer=3, sell_want=10, buy_offer=10, buy_want=3,
            fill_base=1, fill_quote=3,
        )
        self.assertFalse(bad_c)
        self.assertEqual(reason, "maker_ceiling_mismatch")

        # Non-crossing orders rejected
        bad_nc, reason_nc, _ = check_type5_spot_fill(
            seller_base_init=1000, buyer_quote_init=1000,
            sell_offer=100, sell_want=200, buy_offer=199, buy_want=100,
            fill_base=100, fill_quote=199,
        )
        self.assertFalse(bad_nc)
        self.assertEqual(reason_nc, "orders_do_not_cross")

    def test_state_root_conservation_and_fail_closed_rounding(self) -> None:
        g = sha256(b"genesis").digest()
        b = sha256(b"batch1").digest()
        ok, root1 = step_state_root(10, g, b, 1_000_000, 700_000, 200_000, 100_000, 0)
        self.assertTrue(ok)
        self.assertEqual(len(root1), 32)
        self.assertFalse(step_state_root(10, g, b, 1_000_000, 700_000, 200_000, 99_999, 0)[0])
        self.assertFalse(step_state_root(10, g, b, 1_000_000, 700_000, 200_000, 100_000, 1)[0])


if __name__ == "__main__":
    unittest.main()
