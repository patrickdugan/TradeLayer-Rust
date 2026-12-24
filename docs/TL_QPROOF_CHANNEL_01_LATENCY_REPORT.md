# TL-QPROOF-CHANNEL-01 — SegWit / Taproot Channel Latency Comparison

- **Date:** 2026-12-24
- **Qualification Flags:** `productionQualified: false`, `publicChainQualified: false`, `l1ScriptPqVerified: false`, `classicalSignatureInZkGrantsQuantumResistance: false`
- **Network Scope:** Isolated Bitcoin Core v31.1.0 regtest (`-regtest -acceptnonstdtxn=0 -listen=0 -connect=0`, `0` peers) plus secondary strict `-datacarriersize=83` regtest relay gate. No public-chain transactions, no real funds, no production deployment, no new paid compute.
- **Machine-Readable Receipt:** [`fixtures/tl_qproof_channel_01_regtest_receipt.json`](../fixtures/tl_qproof_channel_01_regtest_receipt.json)

---

## 1. Pinned Upstream & Local References

| Component | Repository | Pinned Commit / Branch | Role in Study |
|---|---|---|---|
| **Channel Lifecycle Baseline** | `patrickdugan/TradeLayer-Rust` | `3f9a522f36463ff096168b3e1124b4deec8cbb5d` (`bench/pqsb-legacy-2of2-channel-latency`, built on `a67ffa7f2471af1631f0b55a19550f7553ce49d2`) | Existing output-UTXO-bound channel engine (`src/pqsb_vault.rs`, `src/pqsb_channel_rollover.rs`, `src/bitcoin_p2wsh_verify.rs`, `src/bin/tradelayer-pqsb-rollover.rs`) and prior 2-of-2 Espresso PQSB-Legacy signing latency benchmark (`docs/PQSB_LEGACY_2OF2_CHANNEL_LATENCY_BENCHMARK.md`) |
| **QproofVM LMS Authorization (PR #13)** | `patrickdugan/QproofVM` | `12699ed7d9b041bba755c2316f036eca8681aad0` (`research/qpvm-15`) | Exact RFC 8554 `LMS-SHA256-M32-H5 / LMOTS-SHA256-N32-W8` (`settlement/lms.cjs`, `56 B` pubkey, `1,292 B` sig, `32` OTS slots/tree), official RFC 8554 Appendix F Test Case 1 vector (`fixtures/rfc8554-test1.json`), and `17,088 B` FIPS 205 `SLH-DSA-SHA2-128f` amortized root grant model |
| **Completed Tapscript Port (PR #26)** | `patrickdugan/QproofVM` | `b9860068edbcfff7f54fd21c96341a16debe605f` (`research/qpvm-tap-01`) | Exact `QPVM-TAP-01` single-leaf unspendable Tapscript adjunct (`research/qpvm-tap-01/tap_adjunct.py`, `docs/QPVM-TAP-01.md`): `194 B` manifest, `34 B` `OP_RETURN PUSH32 C` leaf (`leaf_version = 0xc0`), depth-1 `65 B` control block, `293 B` off-chain opening |
| **Scoped LMS Context (PR #24)** | `patrickdugan/QproofVM` | `ab21d3bab439bedf908a627375bbb8e32c7b0bae` (`research/qpvm-20`) | Scoped LMS transition authority under one root `SLH-DSA` template (`17,088 B` setup amortized across channel transitions) |
| **Optional ZK Accounting Context (PR #30)** | `patrickdugan/QproofVM` | `b56db1407c1dc343e2e952fa5f1b12321863c7cd` (`research/qpb-08-compact-standing`) | Reference cost of optional Spartan-WHIR KoalaBear ledger conservation proof (`19,134 B`, `138.39 ms` warm CPU prove, `1.07 ms` verify, `7,812 KiB` RSS) — strictly separated from PQ signature authorization |

---

## 2. Executive Summary & Recommendation

1. **Recommendation — Adopt Arm 3a (Taproot Key-Path 2-of-2 MuSig2 + `QPVM-TAP-01` Adjunct + Qproof RFC 8554 LMS `qptap1`) as the primary active channel path, with Arm 3b (BIP-342 `OP_CHECKSIGADD` Script-Path) retained as the built-in non-interactive / fallback spend leaf of the same P2TR output:**
   - **On-chain byte efficiency:** At **`198.0 vB`** (`p50`) and **`68.0 B`** witness (`792 WU`), **Arm 3a saves `39.0 vB` (`-16.5%`) per rollover vs Arm 2 SegWit+Qproof (`237.0 vB`)** and adds **only `+9.0 vB` (`+4.8%`)** over the unauthenticated classical SegWit 2-of-2 baseline (**Arm 1: `189.0 vB`**).
   - **Zero on-chain adjunct tax on cooperative rollovers:** Grafting the `34 B` `QPVM-TAP-01` `OP_RETURN` standing-manifest leaf into the P2TR Merkle tree adds **`0 B` funding output overhead** and **`0 WU` cooperative key-path spend overhead** (and exactly **`+32 WU` / `+8 vB`** when the `OP_CHECKSIGADD` script-path fallback in Arm 3b is exercised).
   - **100% standard mempool relay:** Using a 20-byte (`40` hex char, 160-bit on-chain / 256-bit off-chain) `qplms1:` / `qptap1:` commitment in the positional Type-37 `OP_RETURN` (`tl~11,<seq36>,<deltas>,<hook>`) keeps **100% of rollovers across all 3 arms `<= 73 B` pushdata (`<= 75 B` `scriptPubKey`)**, passing both Bitcoin Core v31.1.0 `-acceptnonstdtxn=0` default policy **and** strict legacy `-datacarriersize=83` relay policy (`G2` PASS).
   - **Sub-100 ms trading responsiveness vs multi-minute PQSB-Legacy:** Compiled `TradeLayer-Rust` (`--release`, zero external crates) independently verifies bilateral RFC 8554 LMS signatures + hook binding + two `QPVM-TAP-01` BIP-341 adjunct openings in **`4.70 ms` (`p50`) / `5.63 ms` (`p95`)** at **`5,788 KiB` (`~5.7 MiB`) Peak RSS**, while upstream Node `QproofVM` `lms.cjs` generates both parties' LMS signatures sequentially in **`30.90 ms` (`p50`) / `41.15 ms` (`p95`)** (`~15.5 ms` per party when executed concurrently across counterparties). Compared with directly using 2-of-2 bare Espresso PQSB-Legacy on active rollovers (`TradeLayer-Rust@3f9a522f`: `11,842–23,491 B` non-standard, `81–756 s` 20-thread CPU), Arm 3a is **`59.8×–118.6×` smaller on-chain**, **`> 1,100×` faster in end-to-end protocol wall time**, and **100% standard-relayed** — while keeping L1 cold custody rotation (`Commit` / `Withdraw`) decoupled from active channel cycling.
   - **When Arm 2 (SegWit P2WSH + Qproof LMS) remains useful:** Only as a transitional fallback for wallets/HSMs that lack MuSig2 / BIP-340 Schnorr signing support; it costs `+39 vB` (`+19.7%` weight) per rollover over Arm 3a and loses the P2TR output-level `QPVM-TAP-01` standing manifest commitment.

---

## 3. Experimental Design & Compared Arms

All arms executed the **exact same authorized synthetic token workload** on isolated Bitcoin Core v31.1.0 regtest (`connections=0`, `-acceptnonstdtxn=0`):
- **Initial Balances:** Property `1`, `100,000,000` atoms Column A + `100,000,000` atoms Column B (`200,000,000` total supply).
- **Lifecycle per Arm:**
  1. Positional Type-4 `Commit` (`vout[0] = C_0`, tail `OP_RETURN`, tail BIP-431 `P2A` `0x51024e73`).
  2. **`30` off-chain channel updates** (benchmarked individually using a dedicated `H = 5` update LMS tree with strictly unique OTS slots `0..29`).
  3. **`30` consecutive on-chain bilateral rollovers (`C_0 -> C_1 -> ... -> C_30`)** with deterministic signed balance shifts plus `1,000`-atom protocol fee sinks every 5th rollover (`6,000` total fee sink; final balances `Col A = 99,934,500`, `Col B = 100,059,500`, `99,934,500 + 100,059,500 + 6,000 == 200,000,000`), using rollover LMS slots `0..29`.
  4. **Final settlement exit (`Withdraw` from `C_30` + `7`-block dispute window + `settle_due_withdrawals`)** using LMS slot `30`, plus standalone settlement exit timing trials (`N = 10` total settlement samples per arm).

| Arm | Bitcoin L1 Spending Path (Strictly Separate from Token Auth) | TradeLayer Token-State Authorization | On-Chain Output Binding |
|---|---|---|---|
| **Arm 1 — SegWit 2-of-2 Baseline** | Standard `P2WSH` (`OP_2 <A> <B> OP_2 OP_CHECKMULTISIG`, BIP-143 ECDSA) | None (classical positional `tl~11,<seq36>,<deltas>`) | Positional `vin[0] -> vout[0]` (`P2WSH -> P2WSH`), skipping `OP_RETURN` & `P2A` |
| **Arm 2 — SegWit + Qproof (`qplms1`)** | Unchanged standard `P2WSH` (BIP-143 ECDSA) | Bilateral RFC 8554 `LMS-SHA256-M32-H5` (`2 × 1,292 B = 2,584 B` off-chain) committed via `qplms1:<40hex>` in `OP_RETURN`; amortized `17,088 B` `SLH-DSA-SHA2-128f` root grant | Positional `vin[0] -> vout[0]` + `OP_RETURN` 160-bit hook prefix of 256-bit Qproof digest |
| **Arm 3a — Taproot Key-Path + Qproof (`qptap1`)** | Standard `P2TR` (`OP_1 <32B Q>`) spent via cooperative 2-of-2 MuSig2 BIP-340 Schnorr Key-Path (`64 B` sig) | Identical bilateral RFC 8554 LMS (`2,584 B`) + `QPVM-TAP-01` `293 B` top-level `OP_RETURN` adjunct opening pinning `shadow_authority_id` (`qptap1:<40hex>`) | Positional `vin[0] -> vout[0]` (`P2TR -> P2TR`) + `QPVM-TAP-01` Taproot tree commitment + `OP_RETURN` hook |
| **Arm 3b — Taproot Script-Path + Qproof (`qptap1`)** | Identical `P2TR` output spent via explicit BIP-342 2-of-2 Tapscript (`<xpkA> OP_CHECKSIG <xpkB> OP_CHECKSIGADD OP_2 OP_EQUAL`, `70 B`) + `65 B` control block | Identical bilateral RFC 8554 LMS (`2,584 B`) + `QPVM-TAP-01` `293 B` adjunct opening (`qptap1:<40hex>`) | Identical to Arm 3a (proves BIP-342 fallback works alongside the unspendable adjunct leaf) |

---

## 4. Measured Weight, Transaction Size, Witness & Proof Bytes

All Bitcoin transaction dimensions below were queried directly from Bitcoin Core v31.1.0 (`getrawtransaction <txid> true`) over `N = 30` mined regtest rollovers per arm:

| Arm | Raw Tx Bytes (`p50` / `max`) | `vsize` vBytes (`p50` / `p95` / `max`) | Weight WU (`p50` / `p95`) | Witness Bytes (`p50`) | `OP_RETURN` Payload (`p50` / `max`) | Off-Chain Proof Bytes / Rollover | Standard Relay (`-acceptnonstdtxn=0` & `-datacarriersize=83`) |
|---|---:|---:|---:|---:|---:|---:|---|
| **Arm 1 — SegWit Baseline** | `354.5` / `364` B | **`189.0`** / `197.0` / `199` vB | `753.5` / `785.6` WU | `221.0` B | `15.0` / `25.0` B | `0` B | **PASS / PASS** |
| **Arm 2 — SegWit + Qproof** | `402.0` / `412` B | **`237.0`** / `245.0` / `247` vB | `945.0` / `978.0` WU | `221.0` B | `63.0` / `73.0` B | `2,584` B (`2 × 1,292` B LMS) | **PASS / PASS** |
| **Arm 3a — Taproot Key-Path + Qproof** | **`249.0`** / `259` B | **`198.0`** / `206.0` / `208` vB | **`792.0`** / `824.0` WU | **`68.0` B** | `63.0` / `73.0` B | `2,877` B (`2,584` B LMS + `293` B adjunct) | **PASS / PASS** |
| **Arm 3b — Taproot Script-Path + Qproof** | `451.0` / `461` B | `249.0` / `257.0` / `259` vB | `994.0` / `1,026.0` WU | `270.0` B | `63.0` / `73.0` B | `2,877` B (`2,584` B LMS + `293` B adjunct) | **PASS / PASS** |
| *Ref: PQSB-Legacy 2-of-2 Arch A2 (`3f9a522f`)* | `11,842` B | `11,842` vB | `47,368` WU | `0` B (bare `scriptSig`) | N/A | `0` B (in-script) | **FAIL (non-standard)** |
| *Ref: PQSB-Legacy 2-of-2 Arch B2 (`3f9a522f`)* | `23,491` B | `23,491` vB | `93,964` WU | `0` B (bare `scriptSig`) | N/A | `0` B (in-script) | **FAIL (non-standard)** |

- **Amortized Setup Bytes (Arms 2 & 3):** One `17,088 B` FIPS 205 `SLH-DSA-SHA2-128f` root grant per party per `32`-slot LMS tree epoch (`534 B/transition` amortized across 32 slots; zero bytes on-chain per rollover).
- **Exact `QPVM-TAP-01` Weight Verification:** Arm 3a Key-Path witness is exactly `68 B` (`0 WU` adjunct delta); Arm 3b Script-Path witness is exactly `270 B` (`2 B` SegWit marker/flag + `1 B` count + `65 B` sig B + `65 B` sig A + `71 B` 2-of-2 Tapscript + `66 B` 65-byte control block), matching `QPVM-TAP-01`'s exact `+32 WU` (`+8 vB`) control-block delta vs a depth-0 base tree!
- **Withdrawal (`Withdraw` Type-21) Tx Size:** `144.0 vB` average (`109.0–110.0 B` witness) across all arms.

---

## 5. Measured Latency Breakdown (`p50` / `p95`, ms)

### 5.1 Off-Chain Channel Update Latency (`N = 30` per arm)

| Arm | TradeLayer State Check (`p50` / `p95`) | Qproof Bilateral Prove — Node `lms.cjs` (`p50` / `p95`) | Qproof Verify — Node `lms.cjs` (`p50` / `p95`) | Qproof Verify — Compiled Rust (`p50` / `p95`) | Total Harness Wall (`p50` / `p95`) |
|---|---:|---:|---:|---:|---:|
| **Arm 1 — SegWit Baseline** | `0.05` / `0.20` ms | `0.00` / `0.00` ms | `0.00` / `0.00` ms | `0.00` / `0.00` ms | `0.05` / `0.20` ms |
| **Arm 2 — SegWit + Qproof** | `0.17` / `0.26` ms | `28.39` / `35.74` ms | `28.01` / `40.16` ms | **`3.12` / `4.77` ms** | `63.21` / `83.24` ms |
| **Arm 3a — Taproot Key-Path + Qproof** | `0.18` / `0.66` ms | `35.58` / `83.77` ms | `37.05` / `147.35` ms | **`3.66` / `6.72` ms** | `86.66` / `282.54` ms |
| **Arm 3b — Taproot Script-Path + Qproof** | `0.18` / `0.76` ms | `27.35` / `42.32` ms | `29.23` / `35.89` ms | **`3.35` / `4.30` ms** | `65.98` / `84.76` ms |

*(Note: Total harness wall for Arms 2/3 includes BOTH redundant Node `lms.cjs` AND compiled Rust verifications back-to-back to prove cross-implementation agreement. A single-verifier production Rust path executes bilateral verify in `~3.1–3.7 ms`, and native Rust parallel bilateral LMS signing runs at the same `~1.6–1.9 ms` SHA-256 chain cost per party as verification.)*

### 5.2 On-Chain Channel Rollover Latency (`N = 30` mined regtest blocks per arm)

| Arm | Qproof Prove (Node, `p50` / `p95`) | Qproof Verify (Rust, `p50` / `p95`) | Qproof Verify (Node+Py, `p50` / `p95`) | Bitcoin Sign* (Ref Py, `p50` / `p95`) | Core `testmempoolaccept` (`p50` / `p95`) | TradeLayer-Rust Replay (`p50` / `p95`) | **Protocol Wall excl. Mine (`p50` / `p95`)** | E2E incl. Regtest Mine (`p50` / `p95`) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **Arm 1 — SegWit Baseline** | `0.00` / `0.00` ms | `0.00` / `0.00` ms | `0.00` / `0.00` ms | `58.90` / `87.09` ms | `4.08` / `6.57` ms | `2.95` / `9.18` ms | **`66.92` / `94.64` ms** | `108.43` / `155.96` ms |
| **Arm 2 — SegWit + Qproof** | `31.48` / `85.20` ms | **`4.06` / `6.71` ms** | `35.02` / `89.10` ms | `26.79` / `60.28` ms | `2.36` / `17.70` ms | `3.19` / `21.23` ms | **`75.72` / `156.73` ms** | `176.95` / `299.94` ms |
| **Arm 3a — Taproot Key-Path + Qproof** | `30.90` / `41.15` ms | **`4.70` / `5.63` ms** | `55.91` / `125.68` ms | `23.97` / `30.69` ms | `2.29` / `19.66` ms | `2.92` / `24.13` ms | **`72.38` / `98.94` ms** | `225.33` / `337.69` ms |
| **Arm 3b — Taproot Script-Path + Qproof** | `29.04` / `33.04` ms | **`4.31` / `4.88` ms** | `51.50` / `59.00` ms | `22.69` / `25.78` ms | `2.63` / `26.51` ms | `2.95` / `26.84` ms | **`71.96` / `94.75` ms** | `220.98` / `244.39` ms |
| *Ref: PQSB-Legacy Arch A2 (`3f9a522f`)* | `81,000` ms (20T CPU) | N/A | N/A | incl. | REJECTED (non-std) | — | **`~81,000` ms** | — |
| *Ref: QPB-08 Optional WHIR Ledger (`b56db140`)* | `+138.39` ms warm CPU | `+1.07` ms | — | — | — | — | *Optional accounting add-on* | — |

*\*Measurement note on `Bitcoin Sign`: The adapter uses pure-Python reference secp256k1 arithmetic (`22–59 ms` for 2 scalar multiplications) to preserve zero third-party dependencies. Native `libsecp256k1` signing runs in `< 0.1 ms`. Notice that compiled `TradeLayer-Rust` verifies the entire Taproot/SegWit transaction + positional IO + conservation in `2.9–3.2 ms` `p50` AND verifies bilateral RFC 8554 LMS + two `QPVM-TAP-01` Taproot adjunct openings in `4.3–4.7 ms` `p50` (`+0.63 ms` for the Taproot adjunct pair vs Arm 2)!*

### 5.3 Channel Settlement Latency (`N = 10` per arm)

| Arm | Qproof Prove (Node, `p50` / `p95`) | Qproof Verify (Rust, `p50` / `p95`) | Bitcoin Sign* (Ref Py, `p50` / `p95`) | TradeLayer-Rust Replay (`p50` / `p95`) | Protocol Wall excl. Mine (`p50` / `p95`) |
|---|---:|---:|---:|---:|---:|
| **Arm 1 — SegWit Baseline** | `0.00` / `0.00` ms | `0.00` / `0.00` ms | `33.30` / `41.94` ms | `3.65` / `12.32` ms | **`37.74` / `53.49` ms** |
| **Arm 2 — SegWit + Qproof** | `19.06` / `45.53` ms | **`1.69` / `2.87` ms** | `28.42` / `118.56` ms | `2.62` / `20.28` ms | **`57.45` / `158.76` ms** |
| **Arm 3a — Taproot Key-Path + Qproof** | `35.94` / `44.80` ms | **`1.60` / `1.81` ms** | `49.73` / `104.07` ms | `2.99` / `6.44` ms | **`89.16` / `156.68` ms** |
| **Arm 3b — Taproot Script-Path + Qproof** | `14.81` / `17.43` ms | **`1.54` / `1.91` ms** | `21.34` / `22.84` ms | `2.17` / `19.49` ms | **`40.05` / `55.18` ms** |

- **One-Time Tree Keygen (Amortized per 32-Slot H=5 LMS Tree):** `959–2,382 ms` in Node `lms.cjs` (`~1.05 s` steady-state), executed off the critical trading path before epoch open.

### 5.4 CPU & Peak RSS Memory Costs

| Process | Scope | User CPU (ms) | Kernel CPU (ms) | Peak RSS (KiB) | Peak RSS (MiB) |
|---|---|---:|---:|---:|---:|
| **`tradelayer-pqsb-rollover` (Arm 1 — Rust `--release`)** | Full 30-update / 30-rollover / 10-settle lifecycle | `31.25` | `31.25` | `5,520` | `5.39` |
| **`tradelayer-pqsb-rollover` (Arm 2 — Rust `--release`)** | Full Arm 2 lifecycle + 100 LMS verifications | `171.88` | `46.88` | `5,776` | `5.64` |
| **`tradelayer-pqsb-rollover` (Arm 3a — Rust `--release`)** | Full Arm 3a lifecycle + LMS + 61 `QPVM-TAP-01` checks | `296.88` | `62.50` | `5,788` | `5.65` |
| **`tradelayer-pqsb-rollover` (Arm 3b — Rust `--release`)** | Full Arm 3b lifecycle + BIP-342 + LMS + adjunct checks | `250.00` | `93.75` | `5,756` | `5.62` |
| **`node lms_worker.cjs` (`QproofVM` PR #13)** | All 3 Qproof arms + 15 tree keygens + 300+ signs/verifies | `25,531.25` | `4,328.13` | `75,384` | `73.62` |
| **`bitcoind` v31.1.0 (`-regtest`)** | 290 regtest blocks + `verifychain 4 0` | `1,968.75` | `3,093.75` | `66,584` | `65.02` |
| **Python 3.12 orchestrator** | All 4 arms + pure-Python ECDSA/Schnorr + 12 gates | `7,765.63` | `2,531.25` | `30,380` | `29.67` |

Compiled Rust verification uses **`~5.6 MiB` Peak RSS** (over **13× less RAM** than the Node JS worker) and **`< 0.36 s` total CPU** for an entire 30-rollover epoch.

---

## 6. Independent Validation & Correctness Gates (`12 / 12 PASS`)

Every gate below ran live against Bitcoin Core v31.1.0 and compiled `TradeLayer-Rust`:

| Gate ID | Category | Verified Outcome | Observed Evidence |
|---|---|---|---|
| **`G1_core_verifychain_level4_all_blocks`** | Bitcoin Consensus | **PASS** | `verifychain 4 0 == true` across all `290` mined regtest blocks |
| **`G2_strict_datacarriersize_83_all_arms`** | Relay Policy | **PASS** | Secondary `bitcoind -acceptnonstdtxn=0 -datacarriersize=83` accepted worst-case fee-sink rollovers for ALL 4 arms (`73 B` payload / `75 B` spk <= `83 B`; `198 / 247 / 208 / 259 vB`) |
| **`G3_qpvm_tap_adjunct_op_return_leaf_unspendable`** | Consensus + Rust | **PASS** | Direct spend of the `34 B` `QPVM-TAP-01` `OP_RETURN` leaf rejected by Bitcoin Core (`mempool-script-verify-flag-failed (OP_RETURN was encountered)`) AND by `TradeLayer-Rust` (`P2trVerify(UnspendableOpReturnLeaf)`) |
| **`G4_lms_1bit_signature_tamper_rejected`** | PQ Auth Integrity | **PASS** | 1-bit flip in `1,292 B` LMS signature rejected by BOTH Node `lms.cjs` (`valid: false`) AND `TradeLayer-Rust` (`LmsSignatureVerificationFailed`) |
| **`G5_lms_ots_slot_reuse_rejected`** | Single-Use OTS | **PASS** | Safe LMS signer refused slot `0` reuse; counterfactual signature forged via `unsafe_reuse` still rejected fail-closed by `TradeLayer-Rust` (`LmsSlotAlreadyUsed { party: "A", slot: 0 }`) |
| **`G6_qpvm_tap_adjunct_mutation_rejected`** | Taproot Standing | **PASS** | 1-bit mutation in `194 B` manifest (`shadow_authority_id`) or `65 B` control block rejected (`TapAdjunctInvalid(AdjunctCommitmentMismatch)`) |
| **`G7_output_utxo_and_hook_mismatch_rejected`** | Output-UTXO Binding | **PASS** | Swapping destination `vout[0]` (`next_channel_spk`) or mutating `OP_RETURN` `qptap1:` hook rejected (`HookDigestMismatch` / `AdjunctCommitmentMismatch`) |
| **`G8_stale_retired_channel_replay_rejected`** | Single-Use Channel | **PASS** | Off-chain trade AND on-chain rollover referencing retired `C_0` rejected (`ChannelRetired`) |
| **`G9_conservation_violation_rejected`** | Token Accounting | **PASS** | Valid Taproot spend carrying non-conserving deltas rejected (`ConservationViolation { before: 10000000, after_plus_fee: 11000000 }`) |
| **`G10_ephemeral_p2tr_channel_cannot_withdraw`** | Custody Isolation | **PASS** | Ephemeral P2TR channel key attempting Type-21 `Withdraw` rejected (`EphemeralKeyCannotWithdraw`) |
| **`G11_l1_spend_and_tl_qproof_auth_separation`** | Layer Separation | **PASS** | Classically valid P2TR spend **without** a Qproof hook was **accepted & mined by Bitcoin Core L1** (`6b5322f3...`) while **rejected by `TradeLayer-Rust`** (`PqAttestationRequired`) |
| **`G12_p2a_anchor_exclusion_and_ref_guard`** | Positional IO | **PASS** | `P2A` (`0x51024e73`) placed at `vout[0]` skipped cleanly (`vout[1]` resolved as channel), while explicit `ref:0` rejected (`ExplicitRefTargetsIgnoredOutput`) |

---

## 7. Security Boundaries, Consensus vs Relay vs Off-Chain Claims

### 7.1 Explicit Separation of Validation Layers

1. **Bitcoin Consensus Validity (L1):** Verified by Bitcoin Core v31.1.0 (`verifychain 4 0`) and `TradeLayer-Rust`'s bounded BIP-143 / BIP-341 verifiers. Bitcoin L1 validates **only** classical ECDSA (`P2WSH`) or BIP-340 Schnorr (`P2TR` key-path / BIP-342 `OP_CHECKSIGADD` script-path) plus the unspendability of `OP_RETURN` (`G3`).
2. **Bitcoin Core Relay Policy:** Verified under both default `-acceptnonstdtxn=0` and strict `-datacarriersize=83` (`G2`). Every transaction across Arms 1, 2, 3a, and 3b is **100% mempool-standard**, eliminating the direct-to-miner relay dependency that blocks bare Espresso PQSB-Legacy (`11.8–23.5 KB` non-standard) on active channels.
3. **Off-Chain / Client-Side TradeLayer Token Authorization:** Verified independently by `TradeLayer-Rust`'s `QproofChannelAuthVerifier` and `QproofVM`'s `lms.cjs` + `tap_adjunct.py`. Gate `G11` proves empirically that Bitcoin L1 will mine a valid ECC spend even when the Qproof token authorization is absent, while TradeLayer's state machine rejects the token transition fail-closed.

### 7.2 What the Proof Actually Establishes — and What It Does NOT

- **Assurance Properties Established:**
  1. **Post-quantum hash-based token-transition authorization:** Both counterparties sign each canonical TradeLayer channel transition statement using genuine RFC 8554 `LMS-SHA256-M32-H5` signatures (relying solely on SHA-256 preimage/second-preimage resistance), amortized under an upstream `SLH-DSA-SHA2-128f` root enrollment.
  2. **Strict single-use OTS and channel discipline:** Reusing an LMS leaf slot or replaying a retired channel `C_i` fails closed (`G5`, `G8`).
  3. **Output-UTXO binding & integer conservation:** Every transition binds `vin[0]` outpoint, `prev_channel_spk`, `next_channel_spk` (`vout[0]`), monotonic `rollover_seq`, balances before/after, fee sinks, withdrawal authorities, and the on-chain `OP_RETURN` hook digest (`G7`, `G9`).
  4. **Taproot standing-manifest commitment (Arm 3):** Every `P2TR` channel output commits at top level (`0 B` funding delta, `0 WU` key-path spend delta) to the exact `194 B` `QPVM-TAP-01` manifest pinning both parties' `shadow_authority_id` (`G6`).
- **Assurance Properties NOT Established (Explicit Non-Claims):**
  1. **No Bitcoin L1 PQ Script Enforcement:** Bitcoin L1 Script does **not** verify LMS, SLH-DSA, or WHIR proofs. Under a cryptographically relevant quantum computer (CRQC) capable of breaking secp256k1, an attacker could spend the underlying classical `P2WSH` or `P2TR` BTC UTXO on L1 — causing **liveness griefing / unauthorized seal consumption** even though they **cannot** forge a valid TradeLayer Qproof token-state transition or mutate TradeLayer balances.
  2. **Wrapping a Conventional Signature in ZK Does NOT Confer Quantum Resistance:** If an external ZK system (such as an optional `QPB-08` Spartan-WHIR arithmetic proof) merely proves knowledge of a classical ECDSA or Schnorr signature, a CRQC that derives the secp256k1 private key via Shor's algorithm can produce valid classical signatures and valid ZK proofs over them. Post-quantum authorization comes **exclusively** from genuine PQ witnesses (RFC 8554 LMS / FIPS 205 SLH-DSA / Espresso PQSB), never from wrapping ECC in a SNARK/STARK.
  3. **No Public-Chain or Production Qualification:** All tests used synthetic deterministic fixture seeds and isolated regtest (`connections=0`). `productionQualified`, `publicChainQualified`, and `l1ScriptPqVerified` remain strictly `false`.
  4. **L1 Cold Custody Remains Separate:** Preserving cold-vault PQ L1 spend enforcement (for `Commit` / `Withdraw` exits) still relies on standard SegWit `p2wsh_tags` or bare PQSB-Legacy vaults on cold transitions; `P2TR` remains strictly forbidden as a PQSB cold vault (`WrappedScriptForbidden`).

---

## 8. Reproduction Commands

```bash
# 1. Verify zero-dependency consensus policy, formatting, and Rust unit + integration tests
python3 scripts/check_rust_supply_chain.py
cargo test --locked --lib secp256k1
cargo test --locked --lib bitcoin_p2tr_verify
cargo test --locked --lib qproof_channel_auth
cargo test --locked --test pqsb_channel_rollover
cargo test --locked --test qproof_channel_taproot_auth

# 2. Build optimized TradeLayer-Rust verifier binary
cargo build --locked --release --bin tradelayer-pqsb-rollover

# 3. Execute full 3-arm isolated Bitcoin Core regtest benchmark + 12 adversarial gates
BITCOIND_BIN=/path/to/bitcoind python3 -u adapters/qproof-channel-bench/run_qproof_channel_benchmark.py
```
