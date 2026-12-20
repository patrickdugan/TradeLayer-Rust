# TradeLayer serving market on Bitcoin regtest

Run `scripts/slot02_market.py` to mine a round of bidding and settle a four-token reply. The buyer and an observer process the same Bitcoin blocks with separate instances of `tradelayer-slot02`. The driver compares their receipts and state after each transaction. Both read from one disposable Bitcoin Core node on loopback. Each role has its own wallet.

## Replay a round

Open `index.html` in a browser after downloading the directory. The six buttons show the recorded balances at consecutive block heights. Expand the receipt to inspect the quote payloads and transactions. `receipt.json` holds the same evidence. `north.json` records the second run with a different winner. All TLUSD amounts are integer units of a test property that the buyer issues locally. Bitcoin fees are separate.

## What one token means

A reply token is one position in the accepted output ID sequence. The toy output is `[0, 0, 0, 0]`. It counts as four because all four positions differ. Sending position zero twice counts once. The three input IDs cost zero. A model's vocabulary and stop rules matter here. ID zero is a reply token in the toy and the end marker in our Aleph run.

| Measurement | How to inspect it in the receipt | Value in both runs |
| --- | --- | ---: |
| IDs received by the buyer over a local socket | `meter.delivery.received_count` | 4 |
| Extra frames at already delivered positions | `meter.delivery.retransmissions` | 1 |
| Reply length accepted by the verifier | `meter.verifier.verified_m` | 4 |
| Increase in the escrow's cumulative token count | `meter.ledger_token_delta` | 4 |

The demo gives the buyer a local socket endpoint. Each frame carries a position and a token ID. The buyer rejects gaps, conflicting retries and incomplete streams. After the end frame the buyer builds a request file from its received IDs and checks the stored proof. The relay compares the full sequences, including order, and checks the count against the verifier's output. The local transcript digest covers the order and reply. It is an unsigned record for comparison.

FlashProve includes the reply length and all reply IDs in the [request commitment](https://github.com/anthropics/FlashProve/blob/c0b901329435f3060a9b98720529ef1d5575ae69/spec/ENDS.md). [The verifier CLI](https://github.com/anthropics/FlashProve/blob/c0b901329435f3060a9b98720529ef1d5575ae69/proved/bin/main.rs#L405) obtains `m` from that output array. The [Slot 0x02 code](../../src/zk_slot02.rs) requires a passing verdict, matches each non-filler length to the manifest, then checks the per-claim cap and escrow funds. The metering code multiplies this count by the committed rate. No one retokenizes displayed text to price a reply.

**Delivery remains a local check.** The network checks the proof and escrow rules. Another relay with the bundle can submit without this buyer's local transcript. A verified reply alone establishes neither delivery to a remote customer nor fresh computation by the named provider. A production delivery requirement would need an enforceable acknowledgment or a separate delivery protocol. The existing spent-request check covers replay of the same request digest within the escrow.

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

The driver copies public example sidecars into each local state directory and checks a stored toy proof for prompt IDs `[5, 7, 9]` with reply IDs `[0, 0, 0, 0]`. Claims for three or five IDs reuse the four-ID proof and set the corresponding claimed limit. The verifier rejects both, as well as a same-length reply with one changed ID. Each rejection and the duplicate claim after payment must leave the TradeLayer hash and balances unchanged. The timings cover block application in each instance. The CLI uses the repository's unverified source-block path and relies on local Core for its chain view.

This demonstrates quote discovery and token settlement under one operator. A live service still needs independent hosts, provider transport for fresh inference and proof delivery, sidecar availability and a way to reclaim unused funds. The example supplies no evidence of which machine generated the proof. The remaining test balance stays in escrow for the life of the demo.

Run `python -m unittest discover -s scripts -p "test_slot02*.py" -v` to check the quote rules and token streams, including the accounting in the saved receipts. The offline tests read those receipts. Rerun the live demo to execute the verifier.

## Fresh Aleph inference on an RTX 5080 Laptop GPU

The separate [CUDA experiment](../../scripts/slot02_aleph_meter.py) ran the local Aleph shard-104 Llama checkpoint in BF16. With the same checkpoint available and a CUDA-enabled PyTorch environment, run

```sh
python scripts/slot02_aleph_meter.py "$ALEPH_CHECKPOINT" target/aleph_meter.json
```

[aleph_meter.json](aleph_meter.json) gives the software versions and file hashes for this run. The script uses the local tokenizer, decodes greedily, and sends each generated output ID to a second thread over a socket. The sender stops before sending EOS. The sample lengths were 8, 16, 32 and 64. All reached the requested ceiling. Each of the four prompts ran twice with matching output hashes. All 240 output positions across the eight runs reached the receiver, which discarded eight retries. Peak PyTorch allocation was 3,277 MiB. The first timing includes warmup. These are local inference measurements with zero settlement.

This checkpoint has no fresh proof here. Upstream `python start.py member CHECKPOINT` exited 1 on Windows with `ModuleNotFoundError: No module named 'grp'`. WSL returned `Wsl/E_ACCESSDENIED`. The pinned [GPU prover](https://github.com/anthropics/FlashProve/blob/c0b901329435f3060a9b98720529ef1d5575ae69/prover/README.md) targets H100 hardware. Checkpoint eligibility, fresh proof size and cost per million proved tokens remain unmeasured.

## Checks recorded on Windows

Bitcoin Core 31.1.0 and TradeLayer built with Rust 1.90.0 ran both price schedules in the table. Each ledger accepted the funding and payment, rejected all four invalid claims, and agreed with the other ledger at every step. The 9-atom cap stopped before escrow. All 13 offline tests passed along with the supply-chain and logic inventory checks. The recorded runs use the local scalar verifier built with Rust 1.99.0. The HTML replay embeds the default receipt and requires no external resources.

In both paid runs, `fv verify` on the stored toy with the buyer's observed request returned exit 4 and `slot 0: YES, m 4, G 0, K 0, E 0, passed, bits 7`. The commitments and trusted digests come from the pinned example in the build manifest. The exact final line follows.

```text
YES: 1 clients, of which 1 passed, and 0 slots without texts, on a toy, which proves nothing. Bits of judges and their flag aren't checked here
```
