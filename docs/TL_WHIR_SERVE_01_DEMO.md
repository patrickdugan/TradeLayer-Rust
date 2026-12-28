# TL-WHIR-SERVE-01 — Bitcoin Proof-of-Inference Metered Serving MVP

> **Status:** Verified end-to-end on isolated Bitcoin Core `/Satoshi:31.1.0/` regtest (`Standard` and `--zk` modes), multi-node replayed and rolled back, with equivalent **Testnet4 (`TST4`)** raw transactions and proofs prepared offline (`NOT_BROADCAST_AWAITING_OPERATOR_APPROVAL` — zero Testnet4 RPC calls or broadcasts performed).

## 1. Executive Summary (Visibly Simple Flow)

TradeLayer Slot `0x03` (`tl-whir-infer-v1`) combines Slot `0x02`'s compact metered serving escrow/payout rail (`src/zk_slot02.rs`) with Slot `0x01`'s Keccak-WHIR verifier architecture (`src/zk_slot01.rs` + `worldfnd/whir`) by introducing a **distinct, versioned WHIR-backed arithmetic Proof-of-Inference relation**:

1. **One buyer** issues `1,000,000 TLUSD` and locks `10,000 TLUSD` in a Slot `0x03` escrow (`48 B` OP_RETURN `SERVE_ESCROW_CREATE`, `0x29`) committed to a canonical policy (`policy_hash`), rate (`100 atoms / proved token`), authorized prompt Merkle root, designated provider, pinned model, tokenizer, and R1CS/WHIR verifying key.
2. **One provider** runs deterministic quantized autoregressive inference on the authorized prompt `[0, 2, 3, 4]` (`"<bos> btc whir proof"`), producing `[5, 6, 7, 15]` (`"verified escrow settle paid"`, 4 tokens), and generates a fresh CPU **Spartan-over-WHIR** proof (`TLWI`) bound to the exact network, 32-byte `escrow_id`, `nonce`, provider, model, tokenizer, prompt, outputs, and token count.
3. **One unprivileged relayer** (holding zero escrow custody keys) anchors a compact `47 B` OP_RETURN `SERVE_SETTLE` (`0x2a`) transaction on Bitcoin pointing to the content-addressed off-chain proof bundle (`bundle_hash`).
4. **Independent TradeLayer nodes** verify the sidecar bundle in an isolated, env-cleared subprocess (`tl-whir-infer verify`), check all bindings and anti-replay guards, and atomically release `400 TLUSD` (`4 * 100`, checked arithmetic) to the provider (`escrow: 10,000 -> 9,600`, `nonce: 0 -> 1`).

Both existing slots remain untouched and fully passing:
- **Slot `0x01` (`ZK_VAULT_CREATE` `0x27` / `ZK_SETTLE` `0x28`, `TLW1`)**: linear-form vault proofs — **explicitly rejected** if submitted to Slot `0x03`.
- **Slot `0x02` (`SERVE_ESCROW_CREATE` `0x29` / `SERVE_SETTLE` `0x2a`, `slot_id = 2`)**: FlashProve Aeneas-verified BLAKE2b serving — preserved intact.

---

## 2. Actual Quantized Inference vs. Toy Proof Fixtures

Slot `0x01`'s committed linear form (`TLW1`) alone does not prove neural network execution. Slot `0x03` (`TLWI`) replaces it with a real arithmetic constraint system proving every step of a trained quantized autoregressive model:

| Dimension | What Slot `0x03` Proves (Actual Inference) | Honest MVP Scope / Non-Claims |
|---|---|---|
| **Model** | Trained quantized autoregressive RNN [`tl-micro-q8-v1`](../fixtures/whir_infer_v1/model_tl_micro_q8_v1.json) (`408` int8 weights, $V=16$, $H=8$, deterministic QAT via [`scripts/train_micro_q8_model.py`](../scripts/train_micro_q8_model.py), seed `20261228`) + [`tl-micro-tok-v1`](../fixtures/whir_infer_v1/tokenizer_tl_micro_v1.json). | Tiny model (`408` parameters, 1–4 prompt/output tokens) sized for sub-second CPU proving without GPU/paid compute. |
| **Forward Pass & Argmax** | **2,308 R1CS constraints** (`2,103` private witness vars, `12,062` nnz) algebraically enforcing every embedding lookup, recurrent matvec, exact floor-div-64 ReLU with signed range decomposition, logit projection, **deterministic argmax with lowest-token-ID tie-breaking** (strict `<` for lower IDs, `<=` for higher IDs, 14-bit non-negative gap decompositions), and `<eos> = 1` early stopping. | Not a toy receipt-hash check or linear-form fixture: flipping any weight, prompt token, output token, tie-break rule, or token count violates R1CS constraints or public IO bindings. |
| **Proof Backend** | **Spartan-over-WHIR**: outer degree-3 zero-check sumcheck (12 rounds) + inner degree-2 linear-check sumcheck (13 rounds) + direct sparse MLE evaluation of $(A, B, C)$ + WHIR `MultilinearExtension` commitment opening over Goldilocks `Field64` / cubic extension `Field64_3` (192-bit challenges), hard-locked to **Keccak** + **Johnson 128-bit provable bound** (`worldfnd/whir`). | `Mode::Standard` gives 128-bit post-quantum soundness (non-hiding). `--zk` enables `worldfnd/whir`'s `Mode::ZeroKnowledge` hiding polynomial commitment & blinded WHIR opening; model weights, prompt, output, and outer Spartan sumcheck messages remain public in this MVP. |

---

## 3. Exact Cryptographic Pins

Full machine-readable manifest: [`docs/WHIR_INFER_SLOT03_MANIFEST.json`](WHIR_INFER_SLOT03_MANIFEST.json).

| Artifact / Pin | Exact Value |
|---|---|
| Base TradeLayer commit | `b99b3845d97b228b39c4856c57d196790f665d3d` (`feat/flashprove-slot02-serving-market`) |
| `worldfnd/whir` commit (`main`) | `933192ec2f24bff41a6fd7712e367e98137c324a` ([ePrint 2024/1586](https://eprint.iacr.org/2024/1586)) |
| `tl-whir-infer` release SHA-256 (Linux x86\_64) | `437cb161d8f75b5235652187b36709921497062b156ce56827f6e25bae14440b` |
| `policy_version` / `slot_id` / proof magic | `"tl-whir-infer-v1"` / `3` / `"TLWI"` |
| `inference_semantics` | `"rnn-q8-relu-shr6-argmax-lowtie-v1"` |
| `model_commitment` (Keccak-256) | `447b1eeed93d9de0d2277d5f17c9c1b131dd4fbb28a12b2905ca1d3656df27b3` |
| `tokenizer_hash` (Keccak-256) | `a1e023565c459ed108180210677c06b9123f5bea480fd3fe277f2ae13cc0c12f` |
| `r1cs_hash` (Keccak-256) | `c7c7c5441f11752e854d9a041a82aeb840140109198153eaf4b383b64d41301b` |
| `circuit_vk_hash` (`Standard`, `pow=20`, `r=4`) | `984299072b92f88dbc6289601495cb70ef0ffc6bc061576c0f3988c7b2e5c29d` |
| `circuit_vk_hash` (`ZeroKnowledge`, `pow=20`, `r=4`) | `66f34c02f95248ec442296a152f49ea978835ee3da69f34b6683c25302081299` |
| `authorized_prompt_root` (`[0,2,3,4]`) | `d86394c93513fbcf35f27163e1ff633b7b87ba0981aba5c421a116ae93a1c033` |
| `output_commitment` (`[5,6,7,15]`) | `434958d068b9473f6d0d3d1aa809a24f60940495096068785314975540859f8f` |

---

## 4. Measured Proof Telemetry & Bitcoin Transaction Sizes

All figures below are captured directly from live Bitcoin Core `/Satoshi:31.1.0/` runs recorded in [`TL_WHIR_SERVE_01_TELEMETRY.json`](TL_WHIR_SERVE_01_TELEMETRY.json) (`Standard`) and [`TL_WHIR_SERVE_01_ZK_TELEMETRY.json`](TL_WHIR_SERVE_01_ZK_TELEMETRY.json) (`--zk`):

### Proof Size & CPU Prover / Verifier Latency (`pow_bits = 20`, `r = 4`, 128-bit Johnson)

| Mode & Target | Proof Size (`TLWI`) | CPU Prover Time | CPU Verifier Time | Full Node Block Apply |
|---|---:|---:|---:|---:|
| `Standard` (Regtest `REGT`) | **48,799 B** (47.66 KiB) | 349.9 ms | **7.2 ms** | 29 ms |
| `Standard` (Testnet4 `TST4` prep) | **48,287 B** (47.16 KiB) | 248.5 ms | **8.3 ms** | offline prep |
| `ZeroKnowledge` (`--zk`, Regtest `REGT`) | **101,575 B** (99.19 KiB) | 75.0 ms | **11.3 ms** | 29 ms |
| `ZeroKnowledge` (`--zk`, Testnet4 `TST4` prep) | **100,391 B** (98.04 KiB) | 69.3 ms | **10.6 ms** | offline prep |

*(Prover variance reflects 20-bit PoW grinding nonce search; verifier latency is consistently ~7–11 ms on CPU.)*

### Bitcoin On-Chain Transaction Footprint (Standard-Policy `<= 80 B` OP\_RETURN)

| Transaction | OP\_RETURN Payload | Regtest Signed Size | Testnet4 Unsigned / Est. Signed vSize |
|---|---:|---:|---:|
| Issue `1,000,000 TLUSD` (`tl1lfls,TLUSD,...`) | **25 B** | standard P2WPKH | 118 B / **146 vB** |
| `SERVE_ESCROW_CREATE` (`0x29`, `slot_id = 3`) | **48 B** | 250 B / **169 vB** | 141 B / **169 vB** |
| `SERVE_SETTLE` compact (`0x2a`, `escrow_seq_id`) | **47 B** | 249 B / **168 vB** | 140 B / **168 vB** |
| `SERVE_SETTLE` full (`0x2a`, 32 B `escrow_id`) | **75 B** | — | 168 B / **196 vB** |

---

## 5. Multi-Node Replay & Rollback Receipts

Two independent TradeLayer nodes (**Node A** live-synced block-by-block; **Node B** freshly replayed from genesis) verified identical balances (`provider = 400 TLUSD`, `escrow #1 = 9,600 TLUSD`, `nonce = 1`), `main_hash`, and `chain_head_commitment`. Rolling **Node B** back to pre-settlement height `104` reverted state bit-for-bit (`provider = 0`, `escrow #1 = 10,000`), and forward re-syncing restored **Node A** bit-for-bit:

| Mode | Pre-Settle `main_hash` (h=104) | Post-Settle `main_hash` (Node A == Node B) | `chain_head_commitment` (Node A == Node B) | Rollback / Re-Sync Match |
|---|---|---|---|---|
| `Standard` | `728aec11156271ac...189cb9de` | `491dfcff29f5a966...8e319fbf` | `72d94069371e8612...934f0714` | **Exact (`true` / `true`)** |
| `ZeroKnowledge` | `0be06fa05c64e72c...c2ba187a` | `b919a4bc3ad3d744...7a48055a` | `9203f7d8f0cd0d54...3042eaa6` | **Exact (`true` / `true`)** |

---

## 6. All 10 Live Regtest Negative Controls (0 Payout, 0 `main_hash` Drift)

Every control below was broadcast on live regtest, mined into its own block, and synced by the TradeLayer node in both `Standard` and `--zk` runs. All 12 sub-checks rejected deterministically with `accepted = 0`, `balance_drift = 0`, and `main_hash_drift = 0`:

| # | Negative Control | Exact Rejection Reason | Drift |
|---|---|---|---:|
| 1 | Altered Model (1-bit flipped `model_commitment`) | `zk:slot02:rejected:verifier_rejected` | 0 |
| 2 | Altered Prompt (unauthorized prompt outside Merkle root) | `zk:slot02:rejected:unauthorized_prompt` | 0 |
| 3 | Altered Output (token `5 -> 6`) | `zk:slot02:rejected:verifier_rejected` | 0 |
| 4 | Altered Count (4 tokens claimed as 3) | `zk:slot02:rejected:verifier_rejected` | 0 |
| 5 | Altered Recipient (attacker payout address) | `zk:slot02:rejected:invalid_payout_address` | 0 |
| 6a | Invalid Proof (1-bit flip mid-proof) | `zk:slot02:rejected:verifier_rejected` | 0 |
| 6b | Old Slot `0x01` `TLW1` Proof Substitution | `zk:slot02:rejected:verifier_rejected` | 0 |
| 7a | Replay (stale `nonce = 1`) | `zk:invalid:Registry(InvalidZkEscrowNonce { expected: 2, got: 1 })` | 0 |
| 7b | Replay (same proved request under `nonce = 2`) | `zk:slot02:rejected:request_already_spent` | 0 |
| 8 | Insufficient Escrow (`350 < 400 TLUSD`) | `zk:slot02:rejected:insufficient_escrow_balance` | 0 |
| 9 | Missing Sidecar Bundle | `zk:slot02:rejected:missing_bundle` | 0 |
| 10 | Wrong Network (genuine `TST4` proof submitted on `REGT`) | `zk:slot02:rejected:wrong_network` | 0 |

---

## 7. Offline Testnet4 (`TST4`) Preparation & Operator Approval Gate

`tradelayer-whir-infer prepare-testnet4` constructs consensus-valid unsigned SegWit v0 P2WPKH raw transactions for Testnet4 (`tb1q...`, genesis `00000000da84f2bafbbc53dee25a72ae507ff4914b867c565be350b0da8bf043`), computes exact BIP-141 `txid`s (independently verified by `bitcoind decoderawtransaction`), derives the deterministic 32-byte `escrow_id`, and generates the matching `TST4`-bound WHIR proof:

- **Standard Testnet4 bundle:** `derived_escrow_id = 5eb7717cad7984d8...a1a8e441`, `bundle_hash = 03f0ea476645784b...e6f6face`, `tx_serve_escrow_create = d9265a14ddd17ffa...76124a9a`, `tx_serve_settle_compact = befda9dba43fc01a...d6ef73fc`.
- **ZeroKnowledge Testnet4 bundle:** `derived_escrow_id = ff19fff0aaf51553...dc878733`, `bundle_hash = 81aa10b90584d0b2...9b6bd293`, `tx_serve_escrow_create = 2ce47b5db9b81ba8...745aaf86`, `tx_serve_settle_compact = c82af0b0e38585cc...0978789b`.
- **Broadcast Status:** `NOT_BROADCAST_AWAITING_OPERATOR_APPROVAL` (no real funds, no paid compute, no Testnet4 broadcast performed).

### Reproducing Locally

```bash
# 1. Run full live regtest demo + all 10 negative controls + replay/rollback + offline Testnet4 prep
BITCOIND_BIN=/path/to/bitcoind \
WHIR_INFER_BIN=/path/to/tl-whir-infer \
TL_NODE_BIN=/path/to/tradelayer-whir-infer \
  bash scripts/demo_whir_infer_serve.sh --pow-bits 20

# 2. Run the same flow with WHIR Mode::ZeroKnowledge (--zk)
BITCOIND_BIN=/path/to/bitcoind \
WHIR_INFER_BIN=/path/to/tl-whir-infer \
TL_NODE_BIN=/path/to/tradelayer-whir-infer \
  bash scripts/demo_whir_infer_serve.sh --zk --pow-bits 20
```

To execute on live Testnet4 **after explicit operator approval**, supply funded `tb1q...` UTXOs to `tradelayer-whir-infer prepare-testnet4`, sign and broadcast the three transactions via a Testnet4 wallet, stage `<policy_hash>.policy.json` and `<bundle_hash>/{manifest.json,inference.proof}` in `--sidecar-dir`, and sync any Testnet4 TradeLayer node with:

```bash
tradelayer-whir-infer sync --network testnet4 --chain-id TST4 \
  --rpc-url http://127.0.0.1:48332/ --cookie-file /path/to/testnet4/.cookie \
  --state-dir ./tl-tst4-state --sidecar-dir ./tl-tst4-sidecar \
  --verifier-bin /path/to/tl-whir-infer \
  --expected-verifier-sha256 437cb161d8f75b5235652187b36709921497062b156ce56827f6e25bae14440b \
  --model fixtures/whir_infer_v1/model_tl_micro_q8_v1.json \
  --tokenizer fixtures/whir_infer_v1/tokenizer_tl_micro_v1.json
```
