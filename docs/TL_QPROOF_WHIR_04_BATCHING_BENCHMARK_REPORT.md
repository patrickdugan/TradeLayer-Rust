# TL-QPROOF-WHIR-04 — Batched WHIR Channel Proofs & Bounded Batching Window Benchmark

> **Scope & Qualification Status:** Research-only isolated Bitcoin Core v31.1.0 regtest (`-acceptnonstdtxn=0 -listen=0 -connect=0`, pure CPU, zero CUDA). **No production changes, no mainnet or public-chain transactions, no real funds.** All production/mainnet/L1-script-PQ qualification flags remain `false`.

## 1. Pinned Artifacts & Provenance

| Artifact | Repository / Path | Pinned Reference |
|---|---|---|
| Batched Spartan-WHIR circuit & CLI (`tl-whir-channel-batch`) | `patrickdugan/SatsHedgeZero` (`research/tl-qproof-whir-04`) | [`7b76304ebc2544f067276e1df1f0ea700fe5efc3`](https://github.com/patrickdugan/SatsHedgeZero/commit/7b76304ebc2544f067276e1df1f0ea700fe5efc3) |
| TradeLayer consensus & registry integration (`ZkSystem::WhirChannelBatch = 5`) | `patrickdugan/TradeLayer-Rust` (`research/tl-qproof-whir-04`) | `src/zk_verify.rs`, `src/registry_zk.rs`, `src/zk_whir_channel.rs`, `src/zk_qproof_adapter.rs`, `src/qproof_optimistic_finality.rs` |
| Prior single-tx WHIR + Testnet4 baseline (`TL-QPROOF-WHIR-03`) | `patrickdugan/TradeLayer-Rust` (`research/tl-qproof-whir-03`) | [`20aaa69c01cdea03c7287880b068ff9444554921`](https://github.com/patrickdugan/TradeLayer-Rust/commit/20aaa69c01cdea03c7287880b068ff9444554921) |
| Benchmark & fail-closed harness | `adapters/qproof-whir-bench/run_whir_batch_benchmark.py` | Pure CPU, standard-policy regtest |
| Scrubbed regtest receipt (all measured vectors + 7 gates) | `fixtures/tl_qproof_whir_04_batch_regtest_receipt.json` | Schema `tl-qproof-whir-04-batch-regtest-receipt/v1` |

Host benchmark environment: Windows AMD64, 10 physical cores / 20 logical CPUs, Bitcoin Core `/Satoshi:31.1.0/` regtest (`standard_policy_enforced: true`), WHIR profile `r1_f6_4_p16` (`JohnsonBound`, theorem-backed, `113.6–113.8` bits ROM+PoW soundness, `81.25–81.30` bits quantum BHT Merkle soundness), `0 MiB` GPU VRAM.

---

## 2. Executive Verdict — Hypotheses Tested Empirically

1. **Proof bytes per trade — CONFIRMED (`11.4x` reduction at `K = 16`):**
   Total proof envelope bytes per trade drop monotonically from **`1,025.4 KB/tx`** (independent single-tx `P = 1`) to **`553.8 KB/tx`** (`K = 2`), **`301.2 KB/tx`** (`K = 4`), **`152.3 KB/tx`** (`K = 8`), and **`90.3 KB/tx`** (`K = 16`: `87.0 KB/tx` WHIR `SHZW01` + `3.26 KB/tx` irreducible per-trade RFC 8554 LMS & Taproot auth metadata).
2. **Proving time & verified throughput — NON-LINEAR POWER-OF-TWO STAIRCASE (not smooth linear amortization):**
   Spartan-WHIR pads R1CS constraints to powers of two (`2^18`, `2^19`, `2^20`, `2^21`), creating a sharp step function:
   - **`K = 1` (`345,903` cons, `2^19`) is strictly WORSE than single-tx `P = 1` (`262k` cons, `2^18`):** `4,302 ms` vs `2,728 ms` proving and `1,105 KB` vs `1,025 KB`, because batch accumulator scaffolding pushes `K = 1` over `2^18`.
   - **`K = 2` (`411,010` cons, `2^19`) is FREE over `K = 1`:** identical proving time (`4,352 ms` vs `4,302 ms`) and half the bytes/trade (`553.8 KB/tx`).
   - **`K = 4` (`541,224` cons) barely crosses `2^19 = 524,288` by `3.2%`, jumping to `2^20` (`8,077 ms`):** while **`K = 8` (`801,652` cons) fits inside the EXACT SAME `2^20` domain** (`7,859 ms` prove = `982 ms/tx`), yielding **`0.732 tx/s`** full-run (**`0.949 tx/s`** warm steady-state) at **`152.3 KB/tx`** and **`58.5 ms`** total WHIR verification (`7.3 ms/tx`).
   - **`K = 16` (`1,322,508` cons) crosses into `2^21`:** nearly doubling batch prove latency to **`14,453 ms`** (`903 ms/tx`) for only **`+9.7%`** higher warm steady-state throughput over `K = 8` (`1.041 tx/s` vs `0.949 tx/s`), while cutting proof bytes/trade a further `41%` to **`90.3 KB/tx`**.
3. **Batched vs Independent Parallel Proofs (`P = 1, 2, 4`) on one 20-thread CPU:**
   Running `P = 4` concurrent single-tx WHIR workers hits memory-bandwidth and Rayon contention: throughput scales only **`1.43x`** (`0.306 -> 0.437 tx/s`), p95 finality degrades **`2.49x`** (`3.94 s -> 9.78 s`), and proof size remains **`1,025 KB/tx`**. A single batched prover at `K = 8` or `K = 16` beats `P = 4` by **`1.68x–2.17x` throughput** and **`6.7x–11.4x` smaller proof bytes/trade**.
4. **Bounded Batching Window — CRITICAL SCHEDULER FINDING:**
   - **Open-loop fixed-window batching** (closing a batch strictly every `W` ms even while the prover is busy) **fails under moderate load (`0.5 tx/s`)**: tiny `m = 1–2` batches starve amortization and explode prover queues (`292 s` p95 at `W = 250 ms`).
   - **Fixed `K = 16` padded batching** penalizes quiet markets (`0.1 tx/s`) with **`29.0 s` p95 finality** even at `W = 250 ms`.
   - **Recommended Policy — Work-Conserving Domain-Aligned Bounded-Window Ladder (`W = 250–500 ms`):** When the prover is idle, hold at most `W = 250–500 ms` (or until `m = 16`), selecting the domain-aligned VK `{single-tx 2^18 for m=1, K=2 (2^19) for m=2, K=8 (2^20) for 3..8, K=16 (2^21) for 9..16}`; when the prover is busy, keep accumulating arriving trades up to `K = 16` into the next batch instead of fragmenting them.
     - Quiet (`0.1 tx/s`, `W = 250 ms`): `p50 = 3.02 s`, `p95 = 6.16 s` (matches `P = 1` latency), `949 KB/tx`.
     - Moderate (`0.5 tx/s`, `W = 500 ms` — where ALL parallel arms `P = 1/2/4` overload): stabilizes at `0.502 tx/s`, **`p95 = 15.5 s`** (`1.83x` lower than `P = 4`), **`358.9 KB/tx`** (`2.86x` smaller).
     - Near-saturation (`0.8 tx/s`, `W = 250 ms`): stabilizes at `0.741 tx/s`, **`p95 = 28.5 s`** (`3.77x` lower than `P = 4`), **`172.7 KB/tx`** (`5.9x` smaller).
     - Busy/Burst (`>= 2 tx/s`): reaches the single-CPU prover ceiling (`~1.03 tx/s`, `97 KB/tx`), establishing clearly where horizontal multi-host prover scaling or GPU WHIR is required.

---

## 3. Batched Statement, Per-Trade Authorization & Fail-Closed Design

### 3.1 Fixed-Capacity R1CS Relation (`tl/qproof-channel-batch-whir/v1/k{K}`)

For each capacity `K in {1, 2, 4, 8, 16}`, the circuit exposes **five 32-byte public inputs (`160 bytes`)** reconstructed independently by TradeLayer consensus before calling `ZkSystem::WhirChannelBatch` (`code = 5`):

1. `chain_genesis_hash` (32 B)
2. `batch_prior_state_commitment = SHA256("TLQPW3ST" || domain_root || init_spk_hash || init_bal_a_le7 || init_bal_b_le7 || init_fee_sink_le7 || init_seq_le7)`
3. `batch_resulting_state_commitment = SHA256("TLQPW3ST" || domain_root || final_spk_hash || final_bal_a_le7 || final_bal_b_le7 || final_fee_sink_le7 || final_seq_le7)`
4. `batch_transitions_commitment = acc[K]`, initialized as `acc[0] = SHA256("TLQPW4B0" || batch_prior_state_commitment)` and folded across `i = 0..K-1`:
   - If `active[i] == 1` (active prefix `1 <= active_count <= K`, monotonic `active[i+1] <= active[i]`):
     - Enforces 51-bit bounds on balances, fee, fee sink, and sequence, exact conservation `bal_a[i+1] + bal_b[i+1] + fee[i] == bal_a[i] + bal_b[i]`, cumulative fee sink `fee_sink[i+1] == fee_sink[i] + fee[i]`, monotonic sequence `seq[i+1] == seq[i] + 1`, single-use UTXO non-reuse `spk[i+1] != spk[i]`, and 5-bit LMS OTS slot bounds (`< 32`).
     - Folds `acc[i+1] = SHA256(acc[i] || qproof_td[i] || next_spk_hash[i] || bal_a_after_le7 || bal_b_after_le7 || fee_le7 || slot_a_u8 || slot_b_u8)` (exact `119 B` = 2 SHA-256 blocks per transition slot vs 8 blocks per independent single-tx proof).
   - If `active[i] == 0` (partial bounded-window padding slot): enforces zero state drift (`spk`, balances, fee sink, `seq`, `acc` unchanged, `fee == 0`).
5. `batch_auth_commitment = SHA256("TLQPW4BT" || batch_prior || batch_resulting || acc[K] || active_count_le4 || capacity_le4)`.

### 3.2 Circuit & Verifying-Key Inventory (`r1_f6_4_p16`, `JohnsonBound`)

| Capacity `K` | R1CS Constraints | Padded Domain | NNZ | VK Size (MB) | ROM+PoW Soundness | Quantum BHT | VK SHA-256 Prefix |
|---:|---:|---:|---:|---:|---:|---:|---|
| `1` | `345,903` | `2^19` (`524,288`) | `1,905,426` | `38.11` | `113.80 b` | `81.30 b` | `8615795123b4645b...` |
| `2` | `411,010` | `2^19` (`524,288`) | `2,260,809` | `45.22` | `113.80 b` | `81.30 b` | `4167aff21c13d960...` |
| `4` | `541,224` | `2^20` (`1,048,576`) | `2,971,575` | `59.43` | `113.66 b` | `81.25 b` | `afa41e4b206ad49a...` |
| `8` | `801,652` | `2^20` (`1,048,576`) | `4,393,107` | `87.86` | `113.66 b` | `81.25 b` | `6350c427429878dc...` |
| `16` | `1,322,508` | `2^21` (`2,097,152`) | `7,236,171` | `144.72` | `113.60 b` | `81.25 b` | `0d364b7487fdd63d...` |

### 3.3 Preserved Security & Authorization Invariants

- **Per-trade cryptographic authorization remains intact:** `ZkWhirChannelBatchSubprocessAdapter` verifies EVERY included trade's RFC 8554 LMS dual-party signatures (`2 x 1,292 B`) and `QPVM-TAP-01` Taproot adjunct manifest/control-block binding natively in zero-dependency Rust (`~4.0–4.5 ms/trade`) AND verifies the shared `SHZW01` Spartan-WHIR proof against the pinned VK SHA-256 via `tl-whir-channel-batch serve-verifier`.
- **Single-use OTS discipline across AND within batches:** Duplicate LMS slots within a batch (`[0, 1, 0, 3]`) or across previously finalized batches reject the ENTIRE batch atomically.
- **All-or-nothing provisional staging & withdrawal locking:** `submit_provisional_batch_step` stages transitions onto an isolated `staged_batch_book`, keeping `finalized_book` byte-for-byte untouched and locking all touched channels against withdrawals until `finalize_batch_with_proof` succeeds. Any single invalid signature, accounting mismatch, WHIR proof failure, wrong verifier version, mock verifier, or expiry clears the pending batch with zero partial settlement. `VerifierUnavailable` preserves pending state for atomic recovery.
- **Adaptive VK ladder:** Trades stage under the `K = 16` registered program policy; on flush, `finalize_batch_with_proof` accepts any registered `K >= m` program sharing the exact `(arm, chain_genesis_hash, lms_pubkey_a, lms_pubkey_b, shadow_authority_id, policy_id)`.

---

## 4. Direct Scaling Benchmark: Batched (`K = 1..16`) vs Independent Parallel (`P = 1, 2, 4`)

All arms ran on isolated regtest with full per-trade Taproot co-signing, LMS dual signing, provisional staging, cryptographic WHIR proving, Registry dispatch, native per-trade LMS/Taproot verification, WHIR verification, and atomic settlement commit.

| Arm | Trades (`batches x K`) | WHIR `SHZW01` B/tx | Total Envelope B/tx | Prove p50 / Batch (ms) | Prove p50 / tx (ms) | WHIR Verify p50 / Batch (ms) | Native Auth Verify / Batch (ms) | Zero-Wait Finality p50 / p95 (ms) | Full-Run Verified tx/s | Warm Steady-State tx/s* |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **Parallel `P=1`** (20T) | `16` (`16x1`) | `1,022,256` | `1,025,438` | `2,728.0` | `2,728.0` | `41.9` | `~4.0` | `3,118.7 / 3,935.4` | **`0.306`** | `0.321` |
| **Parallel `P=2`** (10T x2) | `16` (`8x2`) | `1,020,848` | `1,024,030` | `4,595.0` | `4,595.0` | `42.2` | `~4.0` | `5,178.0 / 6,293.3` | **`0.369`** | `0.431` |
| **Parallel `P=4`** (5T x4) | `16` (`4x4`) | `1,022,208` | `1,025,390` | `7,735.9` | `7,735.9` | `46.3` | `~4.0` | `8,538.1 / 9,782.7` | **`0.437`** | `0.514` |
| **Batched `K=1`** (`2^19`) | `12` (`12x1`) | `1,101,771` | `1,105,045` | `4,301.5` | `4,301.5` | `45.2` | `4.0` | `4,717.3 / 5,994.8` | **`0.202`** | `0.218` |
| **Batched `K=2`** (`2^19`) | `16` (`8x2`) | `550,574` | `553,842` | `4,352.5` | `2,176.2` | `59.1` | `8.5` | `5,048.9 / 9,047.6` | **`0.362`** | `0.423` |
| **Batched `K=4`** (`2^20`) | `24` (`6x4`) | `297,945` | `301,210` | `8,077.0` | `2,019.3` | `68.6` | `20.7` | `9,137.9 / 15,056.3` | **`0.399`** | `0.467` |
| **Batched `K=8`** (`2^20`) | `32` (`4x8`) | `148,991` | `152,254` | `7,858.7` | `982.3` | `58.5` | `33.6` | `9,422.4 / 15,453.8` | **`0.732`** | **`0.949`** |
| **Batched `K=16`** (`2^21`) | `64` (`4x16`) | `86,994` | `90,256` | `14,453.4` | `903.3` | `77.4` | `72.6` | `17,518.4 / 30,604.0` | **`0.776`** | **`1.041`** |

*\*Note on cold verifier VK load vs warm steady-state:* `ZkWhirChannelBatchSubprocessAdapter` lazily spawns `tl-whir-channel-batch serve-verifier` on batch #1, incurring a one-time VK disk deserialization (`2.70 s` for `K=1` up to `13.26 s` for `K=16`, which accounts for the elevated `p95` max across small batch counts `n=4`). Subsequent warm verification roundtrips complete in **`164 ms` (`K=1`) to `380 ms` (`K=16`)** (with pure WHIR verify **`45.2–77.4 ms`**, i.e., **`4.84 ms/tx`** at `K=16`). `Warm Steady-State tx/s` reflects `K / (synth_p50 + prove_p50 + finalize_ipc_p50)` after pre-warming the verifier daemon. Peak RSS of the multi-capacity batch prover holding all 5 PKs/VKS simultaneously was `8.52 GiB` (`8,937,692 KiB`).

---

## 5. Bounded Batching Window Results

### 5.1 Live Regtest Adaptive VK-Ladder Sequence & Cold Replay (`B_REPLAY`)

Four consecutive mixed partial/full batches (`25` trades total on one channel, staged under `K = 16` policy and finalized via `ceil_pow2(m)`):

| Regime | Active `m` | Selected VK `K` | WHIR Prove (ms) | WHIR Verify (ms) | WHIR `SHZW01` (B) | Total Envelope B/tx | Resulting State Root Prefix |
|---|---:|---:|---:|---:|---:|---:|---|
| `quiet_window_timeout` | `1` | `1` | `4,493.1` | `48.3` | `1,101,291` | `1,104,565` | `8ce42b2c6c708a53...` |
| `moderate_partial_flush` | `3` | `4` | `7,887.9` | `57.7` | `1,192,629` | `400,809` | `42ab8d7e0c082774...` |
| `busy_partial_flush` | `5` | `8` | `8,441.3` | `65.4` | `1,190,229` | `241,310` | `f202cd13b967c87c...` |
| `burst_early_full_flush` | `16` | `16` | `15,299.2` | `68.1` | `1,392,602` | `90,300` | `c9c4d858107c080d...` |

Cold independent-process replay (`B_REPLAY`) re-verified all 4 mixed-capacity proofs (`25` trades, `50` unique LMS OTS slots) from genesis into a fresh `OptimisticChannelFinalityEngine` in `26.64 s` (dominated by cold-loading 4 VKs from disk; cryptographic verify `< 350 ms`) and reproduced the exact final state root `c9c4d858107c080d0332ee134fe96ae773d0fcb3af11e431512855934ed5bdc8`.

### 5.2 Multi-Window Queueing Sweep Across Market Loads (Including Fill Wait + Prover Queueing)

Parameterized strictly by the live-measured proving/verifying/byte vectors from Section 4 across identical deterministic Poisson traces (`160` trades per regime; full 100/250/500/1000 ms matrix in `fixtures/tl_qproof_whir_04_batch_regtest_receipt.json`):

| Market Load | Policy | Window `W` | Mean Fill | Proof B/tx | Verified tx/s | Fill Wait p95 (ms) | Queue Wait p95 (ms) | **Finality p50 / p95 (ms)** | Queue Stable? |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| **Quiet (`0.1 tx/s`)** | Independent `P=1` | `0 ms` | `1.00` | `1,025,438` | `0.107` | `0` | `3,357` | `2,770 / 6,126` | Yes |
| | Independent `P=4` | `0 ms` | `1.00` | `1,025,390` | `0.107` | `0` | `0` | `7,782 / 7,782` | Yes |
| | Open-Loop VK Ladder | `250 ms` | `1.04` | `1,063,701` | `0.106` | `250` | `8,252` | `4,754 / 13,006` | Yes |
| | **Work-Conserving Domain Ladder** | **`250 ms`** | **`1.09`** | **`948,803`** | **`0.107`** | **`250`** | **`1,818`** | **`3,020 / 6,163`** | **Yes** |
| | Work-Conserving Fixed `K=16` | `250 ms` | `1.82` | `768,810` | `0.106` | `250` | `13,622` | `21,510 / 29,014` | Yes |
| **Light (`0.25 tx/s`)** | Independent `P=1` | `0 ms` | `1.00` | `1,025,438` | `0.231` | `0` | `5,895` | `4,041 / 8,665` | Yes |
| | Independent `P=4` | `0 ms` | `1.00` | `1,025,390` | `0.230` | `0` | `1,417` | `7,782 / 9,199` | Yes |
| | Open-Loop VK Ladder | `250 ms` | `1.06` | `1,043,031` | `0.223` | `250` | `32,030` | `20,486 / 36,784` | **No** |
| | **Work-Conserving Domain Ladder** | **`500 ms`** | **`1.28`** | **`818,841`** | **`0.231`** | **`500`** | **`2,772`** | **`4,666 / 9,144`** | **Yes** |
| | Work-Conserving Fixed `K=16` | `500 ms` | `3.40` | `412,134` | `0.226` | `500` | `13,823` | `22,735 / 29,477` | Yes |
| **Moderate (`0.5 tx/s`)** | Independent `P=1` | `0 ms` | `1.00` | `1,025,438` | `0.366` | `0` | `119,995` | `60,064 / 122,765` | **No** |
| | Independent `P=4` | `0 ms` | `1.00` | `1,025,390` | `0.491` | `0` | `20,658` | `16,521 / 28,440` | **No** |
| | Open-Loop VK Ladder | `500 ms` | `1.26` | `878,811` | `0.279` | `500` | `247,478` | `139,111 / 252,482` | **No** |
| | **Work-Conserving Domain Ladder** | **`500 ms`** | **`3.20`** | **`358,890`** | **`0.502`** | **`500`** | **`6,779`** | **`11,018 / 15,548`** | **Yes** |
| | Work-Conserving Fixed `K=16` | `500 ms` | `7.27` | `194,649` | `0.484` | `500` | `13,541` | `22,344 / 29,206` | Yes |
| **Near-Sat (`0.8 tx/s`)** | Independent `P=4` | `0 ms` | `1.00` | `1,025,390` | `0.500` | `0` | `99,382` | `53,485 / 107,164` | **No** |
| | Open-Loop VK Ladder | `1000 ms` | `1.84` | `609,516` | `0.363` | `1,000` | `221,040` | `120,473 / 226,627` | **No** |
| | **Work-Conserving Domain Ladder** | **`250 ms`** | **`7.27`** | **`172,719`** | **`0.741`** | **`250`** | **`13,650`** | **`17,553 / 28,459`** | **Yes** |
| | Work-Conserving Fixed `K=16` | `250 ms` | `10.67` | `133,753` | `0.710` | `250` | `13,866` | `23,576 / 29,307` | Yes |
| **Busy (`2.0 tx/s`)** | Independent `P=4` | `0 ms` | `1.00` | `1,025,390` | `0.512` | `0` | `209,982` | `117,022 / 217,765` | **No** |
| | **Work-Conserving Domain Ladder** | **`500 ms`** | **`13.33`** | **`104,588`** | **`0.980`** | **`500`** | **`63,551`** | **`47,064 / 79,216`** | **No (>1 CPU cap)** |
| **Burst (`10.0 tx/s`)** | Independent `P=4` | `0 ms` | `1.00` | `1,025,390` | `0.516` | `0` | `271,577` | `149,834 / 279,359` | **No** |
| | **Work-Conserving Domain Ladder** | **`250 ms`** | **`14.55`** | **`97,138`** | **`1.033`** | **`250`** | **`123,667`** | **`72,914 / 139,104`** | **No (>1 CPU cap)** |

---

## 6. Fail-Closed Batched Acceptance Gates (`7 / 7 PASS`)

| Gate | Adversarial Condition Tested | Observed Consensus Outcome | State Root Preserved? |
|---|---|---|---|
| `B_REPLAY` | Cold independent process replay across 4 mixed batches (`K=1, 4, 8, 16`; `m=1, 3, 5, 16`) | Exact bit-for-bit match `c9c4d858...bdc8` (`25` trades, `50` LMS slots) | Exact match |
| `B1` | 1-bit flip in 1 party's LMS signature at step 2 of a 4-tx batch | `ProofRejected("Verifier(InvalidProof)")`, entire batch rolled back (`pendingCount=0`) | Yes |
| `B2` | Intra-batch LMS OTS slot reuse (`slots = [0, 1, 0, 3]`) | `OtsSlotAlreadyUsed { party: "A", slot: 0 }`, entire batch rejected | Yes |
| `B3` | 1-bit flip in shared `SHZW01` Spartan-WHIR proof | `ProofRejected("Verifier(InvalidProof)")`, entire batch rolled back | Yes |
| `B4` | `+1` atom accounting tamper in mid-batch step 1 | `TransitionIdentityMismatch("batch proof step accounting disagrees...")` | Yes |
| `B5` | Mid-batch withdrawal attempt + `VerifierUnavailable` + re-enable recovery | Withdraw blocked (`ProvisionalValueLocked`), unavailable kept `pendingCount=4` with zero silent finality, recovery finalized atomically | Yes -> Atomic commit |
| `B6` | Wrong `verifier_version = 2`, `MockZkVerifier`, batch height expiry, `verifychain 4 0` | `VerifierVersionMismatch`, `NonAuthoritativeVerifier(MockOnly)`, clean expiry (`pendingCount=0`), `verifychain = true` | Yes |

All 43 Rust release tests (`pqsb_channel_rollover`, `qproof_channel_taproot_auth`, `qproof_verifier_optimistic_finality`, `whir_channel_consensus_finality`, `zk_node`, `zk_verify`), `python scripts/check_rust_supply_chain.py` (zero third-party crates), and `cargo clippy --locked --all-targets -- -D warnings` passed.

---

## 7. Recommendation & Remaining Engineering Boundaries

1. **Adopt the Work-Conserving Domain-Aligned Bounded-Window Ladder (`W = 250–500 ms`):**
   Carry only the **4 domain-aligned VKs** (`single-tx 2^18` for `m=1`, `K=2 (2^19)` for `m=2`, `K=8 (2^20)` for `3 <= m <= 8`, and `K=16 (2^21)` for `9 <= m <= 16`), skipping redundant `K=1` (`2^19`) and `K=4` (`2^20`) VKs to save `97.5 MB` of VK footprint and cold-load overhead. Always pre-warm verifier daemons at node startup so batch #1 does not absorb the `3–13 s` VK load.
2. **Natural next circuit sweet spot (`K = 24–27` inside `2^21`):**
   Because `K = 16` uses `1,322,508` of the `2,097,152` (`2^21`) domain constraints, up to `~27` slots fit in the SAME `2^21` Spartan-WHIR domain for nearly the same `~14.5 s` proving latency (`~1.6–1.8 tx/s` single-CPU throughput, `~55 KB/tx`), without adding another power-of-two domain doubling.
3. **Explicit Architectural Limits:**
   - Single-host pure-CPU WHIR batching tops out near **`1.04 tx/s`** at `K = 16` (`1.6–1.8 tx/s` projected at `K = 27`); sustained multi-tx/s exchanges require multi-host prover pools across independent channels or GPU WHIR acceleration.
   - The current `v1` batch circuit chains sequential transitions on a single channel (`C_0 -> C_1 -> ... -> C_m`); batching heterogeneous independent channels in one proof requires a multi-channel Merkle state-root accumulator rather than a linear channel chain.
   - Bitcoin L1 Taproot script still enforces secp256k1 2-of-2 spends; post-quantum authorization and WHIR state-transition soundness are enforced by TradeLayer consensus (`l1ScriptPqVerified: false`, `productionQualified: false`, `mainnetQualified: false`).
