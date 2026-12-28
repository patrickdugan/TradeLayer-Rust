# TradeLayer Slot `0x04` (`tl-btc-pay-v1`): Bonded Pure-BTC Payment Clearing with Spartan-over-WHIR ZK Proofs

Slot `0x04` clears **pure Layer-1 Bitcoin payments** (zero `OP_RETURN` outputs on the BTC payment transaction itself) directly in TradeLayer while protecting buyers against seller griefing via an **escrowed Seller Bond** and **unilateral zero-knowledge proof clearing**.

## Architecture & Seller Bond Mechanics

1. **Seller Locks Sale Asset + Seller Bond (`BTC_PAY_CREATE`, `0x2b`, 68 B `<= 80 B`):**
   - Seller atomically locks BOTH `sale_amount` (`sale_property_id`) AND `bond_amount` (`bond_property_id`, same or distinct asset) into synthetic custody `~zkb:<order_id>`.
   - Commits `expiry_height` and `policy_hash = SHA256(canonical_policy_json)` pinning `seller_script_pubkey`, `required_sats`, `min_confirmations`, `coop_grace_blocks`, `bond_slash_bps` (`0..=10_000`), and WHIR parameters (`Keccak`, `Johnson` 128-bit, `Standard` or `ZeroKnowledge`).
2. **Buyer Locks Order (`BTC_PAY_ACCEPT`, `0x2c`, 7 B compact / 35 B full):**
   - Transitions `Open -> Locked`. Once `Locked`, Seller **cannot cancel** before `expiry_height` (`ZkBtcOrderNotExpired`), preventing front-running while Buyer sends BTC.
3. **Pure L1 BTC Payment (Zero `OP_RETURN`, Any Wallet):**
   - Buyer pays `>= required_sats` to Seller's `scriptPubKey` (`P2WPKH`/`P2WSH`/`P2TR`/`P2PKH`/`P2SH`) from **any** standard Bitcoin wallet with **0 `OP_RETURN` outputs**.
4. **Happy Path — Cooperative Release (`BTC_PAY_COOP_RELEASE`, `0x2d`, 7 B):**
   - Seller observes confirmation and releases `sale_amount -> Buyer`, reclaiming **100% of `bond_amount -> Seller`** with **0 ms ZK proving overhead**.
5. **Unilateral Fallback — Permissionless ZK Clear + Bond Slash (`BTC_PAY_ZK_CLEAR`, `0x2e`, 71 B compact / 99 B full):**
   - If Seller stalls past `coop_grace_blocks`, Buyer or **any unprivileged Relayer** generates a Spartan-over-WHIR (`TLBP`) proof off-chain and broadcasts 71 B (`order_seq_id || payment_nullifier || bundle_hash` — **never leaking `btc_txid` on TradeLayer**).
   - The 256,373-constraint Goldilocks R1CS circuit proves:
     - `SHA256d(header_80B) == canonical_bitcoin_block_hash(block_height)` (`block_height >= created_height`, `confirmations >= min_confirmations`)
     - `MerkleInclusion(btc_txid, header.merkle_root)`
     - `SHA256d(non_witness_segwit_tx) == btc_txid` + structural SegWit parser (`1 <= n_in <= 3`, `scriptSig_len == 0`, `1 <= n_out <= 4`, chained output offsets, `locktime_end == tx_len`, `tx_len >= 82` preventing CVE-2012-2459)
     - Exact 64-bit unsigned `output[vout].value_sats >= required_sats` and byte-for-byte `output[vout].scriptPubKey == seller_script_pubkey`
     - Single-block `payment_nullifier == SHA256("TL_BTC_PAY_NULL_V1\0" || btc_txid_internal || vout_le4)` (globally tracked in `Registry::zk_slot04_consumed_nullifiers` so one BTC UTXO can never clear two orders).
   - TradeLayer verifies the proof against its canonical observed Bitcoin block hash anchor, releases `sale_amount -> Buyer`, and slashes `bond_amount * bond_slash_bps / 10_000 -> Buyer` (returning any remainder to Seller).
6. **Cancel / Expire (`BTC_PAY_CANCEL_OR_EXPIRE`, `0x2f`, 7 B):**
   - Seller reclaims `sale_amount + bond_amount` strictly if `Open` (`Canceled`) OR if `Locked && height > expiry_height` (`Expired`).

## Verified Live Regtest Telemetry (Bitcoin Core `/Satoshi:31.1.0/`, `pow_bits=20`, CPU)

| Mode | R1CS Constraints | Witness Vars (Padded) | Proof Size | CPU Prover | CPU Verifier | `BTC_PAY_ZK_CLEAR` Tx | Pure BTC Tx `OP_RETURN`s |
|---|---:|---:|---:|---:|---:|---:|---:|
| **Standard** | 256,373 | 254,337 (262,144) | **102,385 B (99.99 KiB)** | **747.1 ms** | **266.9 ms** | 71 B frame / 192 vB | **0** |
| **ZeroKnowledge (`--zk`)** | 256,373 | 254,337 (262,144) | **211,185 B (206.24 KiB)** | **762.2 ms** | **271.3 ms** | 71 B frame / 192 vB | **0** |

Full scrubbed telemetry reports:
- [`docs/TL_BTC_PAY_SLOT04_TELEMETRY.json`](TL_BTC_PAY_SLOT04_TELEMETRY.json)
- [`docs/TL_BTC_PAY_SLOT04_ZK_TELEMETRY.json`](TL_BTC_PAY_SLOT04_ZK_TELEMETRY.json)
- [`docs/BTC_PAY_SLOT04_MANIFEST.json`](BTC_PAY_SLOT04_MANIFEST.json)

## Reproducing the End-to-End Demo

```bash
# Build TradeLayer Slot 0x04 node CLI (zero external crates, offline Rust 1.90.0)
cargo build --release --offline --bin tradelayer-btc-pay

# Run live Bitcoin Core regtest demo (Standard and ZeroKnowledge)
BITCOIND_BIN=/path/to/bitcoind \
TL_NODE_BIN=./target/release/tradelayer-btc-pay \
BTC_PAY_BIN=/path/to/tl-btc-pay \
  scripts/demo_btc_pay_zk_bond.sh --pow-bits 20

scripts/demo_btc_pay_zk_bond.sh --zk --pow-bits 20
```
