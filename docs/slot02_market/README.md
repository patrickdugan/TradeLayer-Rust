# TradeLayer serving market on Bitcoin regtest

Run `scripts/slot02_market.py` to mine a round of bidding and settle a four-token reply. The buyer and an observer process the same Bitcoin blocks with separate instances of `tradelayer-slot02`. The driver compares their receipts and state after each transaction. Both read from one disposable Bitcoin Core node on loopback. Each role has its own wallet.

## Replay a round

Open `index.html` in a browser after downloading the directory. The four buttons show the recorded balances at consecutive block heights. Expand the receipt to inspect the quote payloads and transactions. `receipt.json` holds the same evidence. `north.json` records the second run with a different winner. All TLUSD amounts are integer units of a test property that the buyer issues locally. Bitcoin fees are separate.

## Run it live

Use Python 3.10+, Bitcoin Core with descriptor wallets and an already built [FlashProve checkout](https://github.com/anthropics/FlashProve/tree/c0b901329435f3060a9b98720529ef1d5575ae69). The checkout needs `examples/stored` and the lowered plan under `proved/out`. See [the build manifest](../FLASHPROVE_SLOT02_MANIFEST.json). From the TradeLayer repo root on Linux with bitcoind on PATH run

```sh
cargo build --offline --release --bin tradelayer-slot02
python3 scripts/slot02_market.py --flashprove "$FLASHPROVE_DIR" \
  --tl target/release/tradelayer-slot02 --interactive --open
```

On Windows point `FLASHPROVE_DIR` at the same built checkout. The following PowerShell example uses rustup with MSVC. Set `BITCOIND_BIN` to the path of bitcoind.exe.

```powershell
$env:CARGO_INCREMENTAL = "0"
$env:CARGO_PROFILE_DEV_DEBUG = "0"
$env:CARGO_PROFILE_DEV_CODEGEN_UNITS = "16"
cargo +1.90.0 build --offline --bin tradelayer-slot02
rustup run 1.99.0 python scripts/slot02_windows_fv.py $env:FLASHPROVE_DIR target/fv.exe
python scripts/slot02_market.py --flashprove $env:FLASHPROVE_DIR --bitcoin $env:BITCOIND_BIN --tl target/debug/tradelayer-slot02.exe --fv target/fv.exe --interactive --open
```

The Windows helper builds the scalar Rust library from the pinned checkout, adapting the host's Unix file read to seek and read on a newly opened file. It enables Rust's unstable overflow assertion for the host via a crate-specific build environment variable. This is a local regtest port. Its binary digest differs from the upstream Linux SUMS. The runner pins the binary it starts with and records its hash. Supply `--fv-sha256 HEX` to require an independently checked digest before execution.

Enter a maximum price of 15 when prompted. Press Enter after funding and again after settlement. Omit `--interactive --open` for unattended runs. Outputs default to `target/market/`. Use a fresh `--out` directory per run to retain prior receipts. Temporary wallet keys and node data are discarded.

| Arguments | Expected outcome |
| --- | --- |
| Defaults | South wins at 10. Four tokens cost 40 atoms and leave 60 locked. |
| `--rates 7 12` | North wins at 7. Four tokens cost 28 atoms and leave 72 locked. |
| `--cap 9` with default quotes, unattended | Buyer stops before creating an escrow. This exits with an error. |

## What the buyer checks

Both providers fund a single-input Bitcoin transaction. Its first output carries a 52-byte data push and its second returns change to the same P2WPKH script as the spent output. The buyer scans the confirmed quote block and resolves each payout address from that previous output using Core's transaction index. The announcement carries no free-form payout address.

| Byte range | Big-endian field |
| --- | --- |
| 0..3 | ASCII `TSQ1` demo marker |
| 4..35 | Model commitment |
| 36..39 | Property ID |
| 40..47 | Atoms per verified reply token |
| 48..51 | Last valid block height, inclusive |

This experimental quote convention works outside TradeLayer consensus. The demo scopes the book to one block and a known model. The buyer selects the cheapest eligible price with a transaction ID tie-break, checks the maximum cost against 100 atoms, then commits the provider and price in the existing Slot 0x02 policy. A separate relay pays the Bitcoin transaction fee for each claim. The buyer authorizes one prompt. Only verified reply tokens earn payment.

## Scope

The driver copies public example sidecars into each local state directory and checks a stored toy proof for prompt IDs `[5, 7, 9]` with reply IDs `[0, 0, 0, 0]`. A rejected altered reply and a rejected duplicate must each leave the TradeLayer hash and balances unchanged. The timings cover block application in each instance. The CLI uses the repository's unverified source-block path and relies on local Core for its chain view.

This demonstrates quote discovery and token settlement under one operator. A live service still needs independent hosts, provider transport for fresh inference and proof delivery, sidecar availability and a way to reclaim unused funds. The example supplies no evidence of which machine generated the proof. The remaining test balance stays in escrow for the life of the demo.

Run `python scripts/test_slot02_market.py` for the five offline quote tests.

## Checks recorded on Windows

Bitcoin Core 31.1.0 and TradeLayer built with Rust 1.90.0 ran both price schedules in the table. Each ledger accepted the funding and payment, rejected the altered reply and duplicate charge, and agreed with the other ledger at every step. A separate interactive run paid South. The 9-atom cap stopped before escrow. All five quote tests passed along with the supply-chain and logic inventory checks. The recorded runs use the local scalar verifier built with Rust 1.99.0. The HTML replay embeds the default receipt and requires no external resources.
