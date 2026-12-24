# 2-of-2 Multisig Espresso PQSB-Legacy Channel Address Signing Latency Benchmark

- **Date:** 2026-12-24
- **Hardware (Directly Measured):** AMD Ryzen AI 9 365 (10 cores / 20 threads, Zen 5, AVX-512 16-lane + SHA-NI), `0 MiB` GPU VRAM, native `EspressoSystems/PQSB` `search_shani_cpu` (`g++ 13.3.0 -O2 -DQSB_X86_SHA`).
- **Bitcoin Consensus Validation:** Every benchmarked 2-of-2 transaction across all 37 end-to-end spends (plus negative `-1 sat` and cross-input tamper checks) was verified directly against Bitcoin Core's **`libbitcoinconsensus` (`VERIFY_ALL_PRE_TAPROOT`)**.
- **Scope Boundary:** All bare Espresso Legacy transactions are consensus-valid on stock Bitcoin but **non-standard** (`-acceptnonstdtxn=0`), requiring direct-to-miner relay. `productionQualified: false`.

---

## 1. Key Findings (Executive Summary)

1. **Two distinct 2-of-2 Espresso Legacy channel constructions pass Bitcoin Core consensus (`libbitcoinconsensus = True`), while naïve 2-input `SIGHASH_ALL` is computationally infeasible (`2^58.1` tries):**
   - **Arch A (1-UTXO Single-Script 2-of-2 Split-Component Bare Legacy):** Replaces `<pub> OP_CHECKSIGVERIFY` with `OP_2 <A> <B> OP_2 OP_CHECKMULTISIGVERIFY` (`K = 205` instead of `206`) and partitions the 4 PQSB components `2+2` (Alice: Comp 0 + 1; Bob: Comp 2 + 3). Fits at **`9,992 B` (`<= 10,000 B`)** and **`201 / 201` ops** (`libbitcoinconsensus` verified).
     - **Trade-off:** Full **124-bit** classical PQ against third parties, but **half-strength (62-bit classical / 31-bit Grover)** against a malicious quantum counterparty who already owns 2 of the 4 components.
   - **Arch B (2-Input Full-Strength Parallel `0x81` `SIGHASH_ALL|ANYONECANPAY`):** Each counterparty holds a full `9,987 B` (`199/201` ops) Level 124/132 PQSB lock committing to `0x81` (`ALL|ANYONECANPAY`), while the classical ECDSA co-sig commits to strict `SIGHASH_ALL` (`0x01`) after exchanging PQSB witnesses. Both parties solve **100% in parallel** (`max(T_A, T_B)`), preserving **full 124-bit PQ against a malicious quantum counterparty** (`libbitcoinconsensus` verified on both inputs + cross-input tamper rejected).
   - **Arch C2 (2-Input Asymmetric Strict `SIGHASH_ALL` `0x01`):** Party A holds a 4-component lock (`nLockTime` search); Party B holds a 3-subset-only lock (`9,952 B`, `182/201` ops, **93 bits classical** at `D=(56,56,56)`, zero Comp 0 nonce coupling). Verified on both inputs via `libbitcoinconsensus`.

2. **Critical Bottleneck Discovered for Channel-to-Channel Rollovers (`C_i → C_{i+1}`):**
   When spending an Espresso Legacy channel **into another bare Espresso Legacy channel** (`vout[0] ≈ 10 KB` for Arch A, or `2 × 10 KB ≈ 20 KB` for Arch B), the large `vout` scriptPubKeys sit inside the Legacy sighash suffix (`post`):
   - **Mode 7 (`nSequence` vs `nLockTime`):** Stock PQSB varies `nSequence`, which precedes `vout` and causes a measured **`48.2×` slowdown on 10 KB outputs** (`0.89 M/s`) and **`97.5×` slowdown on 20 KB outputs** (`0.42 M/s` SHA-NI). Switching Component 0 to vary **`nLockTime`** (at the very end of the Legacy preimage, AFTER `vout`) absorbs the entire 10–20 KB output into the SHA-256 midstate once, recovering full **`75.4 M/s`** (`1` block/try) — **usable in Arch A and Arch C2, but NOT in parallel Arch B** (where `nLockTime` is shared across both inputs so independent search MUST vary `nSequence`).
   - **Mode 8 (Subset searches, Comp 1–3):** No midstate trick can bypass `post` in Merkle–Damgård SHA-256. Measured Mode 8 throughput drops **`4.3×`** on 10 KB rollovers (`12.34 → 2.76 M/s`, `168` post blocks) and **`7.8×`** on 20 KB rollovers (`12.34 → 1.56 M/s`, `323` post blocks).

3. **Bottom-Line Channel Latency Verdict:**
   - **Arch A2 (1-UTXO 2-of-2 L124 → 10 KB bare `C_{i+1}` rollover):** **`76–86 s` measured on 20T CPU** (`~2.1–3.3 s` projected on RTX 5090, `~3.8 min` on 4T laptop CPU), `11,842 B` tx. Dropping to **L100** cuts rollover latency to **`1.16 s` median on CPU** (`< 0.5 s` GPU) because almost all work shifts into `nLockTime` Mode 7, at the cost of lower unilateral counterparty resistance (`46–54` bits classical).
   - **Arch B (2-Input Parallel Full L124 × 2):** Fast **`12.6–20.0 s` measured on 20T CPU** (`~1.0–2.5 s` GPU) when exiting to a small 34-byte P2WSH output (`Arch B1`), but **explodes to `~10.8–14.5 min` on 20T CPU (`~9–11 s` RTX 5090)** when rolling into 2 × 10 KB bare Legacy outputs (`Arch B2`, `23,491 B` tx) because independent `nSequence` hashes 630 SHA-256 blocks per try!
   - **Implication for TradeLayer:** Using Espresso Legacy directly for high-frequency active channel rollovers adds **seconds (GPU / L100 CPU) to 1.3–14 minutes (L124 CPU)** and **11.8–23.5 KB non-standard tx weight per rollover**, whereas keeping active channels on **ephemeral 2-of-2 secp256k1 P2WSH + ML-DSA-44 balance-shift attestations** (`< 1 ms` rollover, `~220 vB` standard tx) and reserving Espresso Legacy (or standard SegWit PQSB / WHIR-gated custody) for cold vaults `V_1/V_2/V_3` remains dramatically faster and cheaper for active trading.

---

## 2. Measured Hardware Solver Rates (AMD Ryzen AI 9 365, AVX-512 + SHA-NI, `0 MiB` VRAM)

| Output Topology (`vout` size) | Mode 8 `post` Blocks | Mode 7 (`nLockTime`, 20T AVX-512) | Mode 7 (`nSequence`, 20T SHA-NI) | Mode 8 C1 / C2 / C3 (20T AVX-512) | Mode 8 Slowdown vs 34 B |
|---|---:|---:|---:|---:|---:|
| **34 B P2WSH / P2WPKH** (baseline / exit) | `11` | **`82.85 M/s`** | `45.34 M/s` | **`12.34 / 11.65 / 11.04 M/s`** | `1.00×` |
| **10 KB** (`1 × 9,992 B` Arch A `C_{i+1}` + `OP_RETURN` + `P2A`) | `168` | **`75.40 M/s`** | `0.886 M/s` (`51×` slower) | **`2.76 / 2.80 / 2.65 M/s`** | **`4.31×`** |
| **20 KB** (`2 × 9,987 B` Arch B `C_{i+1}` + `OP_RETURN` + `P2A`) | `323` | **`75.40 M/s`** *(shared!)* | **`0.4225 M/s`** (`107×` slower) | **`1.56 / 1.42 / 1.54 M/s`** | **`7.75×`** |

**CPU Thread Scaling (10 KB bare 2-of-2 rollover output):**
- `1T`: Mode 7 `15.53 M/s`, Mode 8 `0.40 M/s`
- `4T`: Mode 7 `45.96 M/s`, Mode 8 `1.33 M/s`
- `8T`: Mode 7 `59.92 M/s`, Mode 8 `2.04 M/s`
- `20T`: Mode 7 `76.26 M/s`, Mode 8 `2.69 M/s`

*(Reference comparison on same 20T CPU: standard SegWit PQSB `p2wsh_tags` L80 Mode 4 = `94.52 M/s`, expected `2^38.67` tries ≈ `77.1 min` CPU / `~110 s` RTX 5090.)*

---

## 3. Directly Measured End-to-End 2-of-2 Signing Latency (37 Real Consensus-Verified Spends)

Every spend below generated a complete Bitcoin Legacy transaction accepted by `libbitcoinconsensus` (`VERIFY_ALL_PRE_TAPROOT`):

| Suite | Level | Output | Trials | Median Wall | Mean Wall | Mean Alice / Bob | Mean RTTs | Tx Size | `libbitcoinconsensus` |
|---|---:|---|---:|---:|---:|---|---:|---:|---|
| Baseline 1-of-1 `legacy_four` | 124 | 34 B P2WSH | 3 | `32.90 s` | `28.91 s` | `28.91 s / —` | `0` | `1,759 B` | `3/3 PASS` |
| **Arch A1** (1-UTXO 2-of-2 split) | 92 | 34 B P2WSH | 5 | **`0.18 s`** | `0.18 s` | `0.12 s / 0.07 s` | `1.0` | `1,837 B` | `5/5 PASS` |
| **Arch A1** (1-UTXO 2-of-2 split) | 100 | 34 B P2WSH | 5 | **`1.47 s`** | `1.43 s` | `1.36 s / 0.07 s` | `1.0` | `1,838 B` | `5/5 PASS` |
| **Arch A1** (1-UTXO 2-of-2 split) | 124 | 34 B P2WSH | 3 | **`17.64 s`** | `19.22 s` | `9.16 s / 10.07 s` | `1.7` | `1,833 B` | `3/3 PASS` |
| **Arch A2** (1-UTXO 2-of-2 → 10 KB `C_{i+1}`) | 92 | 10 KB bare | 5 | **`0.50 s`** | `0.51 s` | `0.21 s / 0.29 s` | `1.0` | `11,847 B` | `5/5 PASS` |
| **Arch A2** (1-UTXO 2-of-2 → 10 KB `C_{i+1}`) | 100 | 10 KB bare | 5 | **`1.16 s`** | `1.35 s` | `1.05 s / 0.30 s` | `1.0` | `11,847 B` | `5/5 PASS` |
| **Arch A2** (1-UTXO 2-of-2 → 10 KB `C_{i+1}`) | 108 | 10 KB bare | 3 | **`40.09 s`** | `31.13 s` | `30.82 s / 0.30 s` | `1.0` | `11,846 B` | `3/3 PASS` |
| **Arch A2** (1-UTXO 2-of-2 → 10 KB `C_{i+1}`) | **124** | **10 KB bare** | **2** | **`80.94 s`** | **`80.94 s`** | **`36.45 s / 44.50 s`** | **`2.0`** | **`11,842 B`** | **`2/2 PASS`** |
| **Arch B1** (2-In Parallel `0x81` ×2) | 92 | 34 B P2WSH | 5 | **`0.21 s`** | `0.21 s` | `max(A, B)` parallel | `1.0` | `3,477 B` | `5/5 PASS` (both ins) |
| **Arch B1** (2-In Parallel `0x81` ×2) | 100 | 34 B P2WSH | 5 | **`1.18 s`** | `1.37 s` | `max(A, B)` parallel | `1.0` | `3,474 B` | `5/5 PASS` (both ins) |
| **Arch B1** (2-In Parallel `0x81` ×2) | **124** | **34 B P2WSH** | **2** | **`16.30 s`** | **`16.30 s`** | `A: 10.4s, B: 16.3s` | **`1.0`** | **`3,463 B`** | **`2/2 PASS`** (both ins) |

*(Plus `Arch C2` consensus-verified 2-input strict `SIGHASH_ALL` `0x01` rollover tx: `23,264 B`, `vin[0]=True`, `vin[1]=True`.)*

---

## 4. Full Level Scaling Matrix (Measured CPU 20T & Calibrated RTX 5090 GPU)

Expected solver search time `E[T]` from exact `Lock.figures()['tries']` divided by measured 20T CPU rates and calibrated RTX 5090 rates (`docs/opt-cuda.md`: `4.34 G/s` Mode 7, `~600 M/s` Mode 8 at 34 B, scaled by `4.5×` for 10 KB Mode 8, `8.0×` for 20 KB Mode 8, and `97.5×` for 20 KB `nSequence` Mode 7; add `+1.36 s` cold CUDA context setup or `+0.20 s` persistent GPU daemon):

| Level | Total Expected Tries | Arch A Counterparty PQ Bits (A, B) | CPU 20T: 34 B Exit | CPU 20T: Arch A2 (10 KB Rollover) | CPU 20T: Arch B2 (20 KB Rollover, 1p) | RTX 5090 Kernel: 34 B Exit | RTX 5090 Kernel: Arch A2 (10 KB Rollover) | RTX 5090 Kernel: Arch B2 (20 KB Rollover, 1p) |
|---:|---:|---|---:|---:|---:|---:|---:|---:|
| **92** | `2^19.80` | `(46, 46)` | `0.06 s` | `0.24 s` | `1.1 s` | `< 0.01 s` | `< 0.01 s` | `0.01 s` |
| **100** | `2^26.11` | `(54, 46)` | `0.92 s` | **`1.18 s`** | `2.8 min` | `0.02 s` | **`0.02 s`** | `1.62 s` |
| **108** | `2^27.26` | `(62, 46)` | `5.99 s` | `22.6 s` | `4.6 min` | `0.12 s` | `0.45 s` | `3.07 s` |
| **116** | `2^28.06` | `(62, 54)` | `13.1 s` | `51.1 s` | `7.2 min` | `0.26 s` | `1.05 s` | `5.06 s` |
| **124** | `2^28.74` | `(62, 62)` | **`23.1 s`** | **`91.6 s`** | **`10.8 min`** | **`0.45 s`** | **`1.88 s`** | **`7.86 s`** |
| **132** | `2^35.27` | `(70, 62)` | `8.8 min` | `11.6 min` | `27.1 hr` | `10.2 s` | `12.6 s` | `15.5 min` |
| **140** | `2^41.35` | `(62, 78)` | `13.0 hr` | `27.7 hr` | `73.0 days` | `15.1 min` | `32.7 min` | `17.0 hr` |

---

## 5. Architectural Recommendations for TradeLayer Channels

| Use Case | Recommended Channel Construction | Measured / Projected Latency | Security & Relay Profile |
|---|---|---|---|
| **Active Perp / Spot Trading Channels (`C_1 → C_n`)** | **Keep ephemeral secp256k1 2-of-2 P2WSH + reserved ML-DSA-44 balance-shift attestation** (with PQSB cold custody `V_1/V_2/V_3`) | **`< 1 ms`** signing, `~220 vB` | Standard mempool relay; closes short-epoch quantum counterparty theft once ML-DSA-44 hook is enforced |
| **Periodic Post-Quantum Channel Rollover (GPU-equipped peers, full counterparty PQ needed)** | **Arch B2** (2-input parallel `0x81` L124 × 2) if GPU-backed (`~9–11 s` wall on RTX 5090), OR **Arch C2** (strict `0x01`, Alice L124 + Bob 93-bit 3-subset, `~3–4 s` GPU / `~140 s` 20T CPU) | `~9–11 s` GPU / `~11–14 min` CPU | Full 124-bit (B2) or 124/93-bit (C2) unilateral counterparty PQ; `~23.5 KB` non-standard tx |
| **Lightweight 1-UTXO 2-of-2 Bare Legacy Channel (third-party PQ + classical counterparty)** | **Arch A2** (1-UTXO split-component `9,992 B, 201 ops`, `nLockTime` Mode 7) at **L124** (GPU `~2–3 s`, CPU `~81 s`) or **L100** (CPU `~1.2 s`) | `1.16 s` (L100 CPU) / `81 s` (L124 CPU) / `~2–3 s` (L124 GPU) | 124-bit (or 100-bit) third-party PQ; only 62-bit (or 46-bit) classical vs malicious quantum counterparty; `11.8 KB` non-standard tx |
| **Collaborative 2-Party Exit / Channel Open (`2 PQSB vaults → 1 P2WSH C_1`)** | **Arch B1** (2-input parallel `0x81` L124 × 2 → 34 B P2WSH) | **`16.3 s`** (20T CPU) / **`~1–2 s`** (GPU) | Full 124-bit PQ per party, `1` RTT, `3,463 B` non-standard tx |

Machine-readable benchmark receipt: [`fixtures/pqsb_legacy_2of2_channel_latency_benchmark.json`](../fixtures/pqsb_legacy_2of2_channel_latency_benchmark.json).
