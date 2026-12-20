# Pure EspressoVM Custody with Real ZK WHIR Proofs and Incorporated TradeLayer State Oracle: Architectural & Empirical Evaluation

**Date**: 2026-12-20  
**Scope**: Implementation and live Bitcoin Core v31.1.0 regtest evaluation of Steps 1 and 2 from [`docs/PQSB_BITVM3_WHIR_ARCHITECTURE_REPORT.md`](PQSB_BITVM3_WHIR_ARCHITECTURE_REPORT.md).  
**Evidence Receipt**: [`fixtures/espresso_whir_oracle_custody_report.json`](../fixtures/espresso_whir_oracle_custody_report.json).

> **Qualification Boundary (Explicitly Unqualified):**  
> `fullReferenceParity = false` | `transitionProofComplete = false` | `ConsensusReady = false` | `custody_authorized = false` | `bitvm3_onchain_verified = false` | `mainnet_funded_verdict_binding = false`.  
> Bitcoin L1 enforces the SegWit PQSB one-time signature lock (`p2wsh_tags`); WHIR proof verification at signing time is enforced by the EspressoVM custody controller/co-authorizer boundary rather than Bitcoin Script.

---

## 1. Executive Summary

We implemented and live-verified a **Pure EspressoVM Custody** modality on stock Bitcoin Core v31.1.0 (`-regtest -acceptnonstdtxn=0`) combining:

1. **100% mempool-standard SegWit PQSB (`p2wsh_tags`) unwind custody** (`PqsbVaultProfile::SegWitP2wshTagsV1`, `2,686 B` `witnessScript`, `201` Bitcoin Core counted ops) paired with a fail-closed Rust and Python guardrail (`TimelockedLegRequiresStandardProfile`) that forbids bare Legacy PQSB (`PqsbVaultProfile::LegacyBareV1`) on timelocked UTXORef/DLC unwinds, CETs, and challenge windows.
2. **Canonical zero-dependency `TradeLayer-Rust` state roots and incorporated State Oracle checkpoints** (`src/whir_state_oracle_settlement.rs`) computing deterministic `TL-STATE-ROOT-V1` commitments directly from `PqsbChannelBook`, validating State Oracle freshness/continuity/non-halt invariants, verifying exact `u128` satoshi conservation, and producing a 32-byte `TL-WHIR-ORACLE-SETTLEMENT-V1` statement digest.
3. **Real transparent hash-based ZK WHIR proofs (`shz-whir`) verified in a separate pure-CPU OS process** (`#![forbid(unsafe_code)]`, `0 MiB` GPU VRAM, pinned 4-layer theorem-backed `JohnsonBound` soundness release gate passing `--strict-interactive`), gating unlock of `vault: 2` AEAD-sealed SegWit PQSB vaults via an external atomic `OtsSpendLedger`.

---

## 2. Live Measured Empirical Results

### 2.1 Live Bitcoin Core v31.1.0 Regtest + Pure-CPU WHIR (`fixtures/espresso_whir_oracle_custody_report.json`)

| Dimension | Live Measured Value | Notes |
| --- | --- | --- |
| Bitcoin Core node | `/Satoshi:31.1.0/` (`-regtest -acceptnonstdtxn=0`) | Stock standard relay policy enforced |
| Active unwind vault profile | `segwit-p2wsh-tags-v1` (`qsb2.p2wsh_tags.TagLock`, L80 layout) | `2,686 B` witnessScript, `201/201` ops, `113` commitments, `3` tag groups, `8` lookups |
| Funding tx (`W_1`, `1,000,000` sats) | `testmempoolaccept == true` (`sendrawtransaction` + mined) | `34 B` standard P2WSH `scriptPubKey`, `vault: 2` AEAD sealed |
| Settlement/unwind tx (`W_1 -> payouts + P2A + W_2`) | **`1,267 vB`** (`4,560 B`, `45` witness items), **`testmempoolaccept == true`** | Standard `sendrawtransaction` + mined at height `113`; exact `gettxout` conservation (`300,000 + 200,000 + 240 + 497,260 + 2,500 == 1,000,000` sats) |
| WHIR relation & profile | `shz/espresso-release-pqgc05/v1` (`ESPQGCSTMTv1`), `r1_f6_4_p16` | `8` SHA-256 blocks (`848 B` record), `261,738` KoalaBear R1CS constraints, `1,411,609` nonzeros |
| Pure-CPU WHIR proving (`0 MiB` GPU VRAM) | `synth: 237.2 ms`, `setup: 2,694.4 ms`, **`prove: 4,319.2 ms`** (`8.76 s` wall) | Zero GPU dependency; `--backend gpu` fails closed |
| Separate pure-CPU OS-process verification | **`verify: 56.97 ms`**, `vk_auth: 2,166.5 ms` (`2.37 s` cold 1-shot wall) | `pure_cpu_verifier_zero_cuda = true` |
| WHIR wire artifact sizes | **`1,022,986 B`** `SHZW01` envelope (`1,020,541 B` proof, `2,312 B` public inputs), `28.23 MB` VK | `16/16` malformed `SHZW01` wire parser controls rejected |
| 4-layer soundness gate (`--strict-interactive`) | **PASS** (`JohnsonBound`, Bordage et al. CCC 2026 + BCSS25) | Layer 1 interactive (0 PoW): **`100.621 b`**; Layer 2 ROM+PoW (`<=16b`): **`113.916 b`**; Layer 3 Merkle: `120.048 b` classical / `81.334 b` quantum BHT |
| Fail-closed negative controls | **8/8 rejected** (OTS ledger untouched on all pre-spend refusals) | Tampered envelope (`exit 3`), tampered payout (`exit 3`), tampered `state_root_next` (`exit 3`), fraud-halted oracle, stale oracle, `LegacyBareV1` timelocked unwind (`TimelockedLegRequiresStandardProfile`), second spend / RBF (`OtsViolationError`), bare Legacy public mempool refusal |

### 2.2 Reference Production Scale Benchmarks (`SatsHedgeZero-whir-prod`)

For full production clearing and canonical 30-block `ESPQGCSTMTv1` workloads (`SHZ_WHIR_PRODUCTION_PROVER.md`, same host class, `spartan-whir@14d6da42` + `Plonky3@458ef546`):

| Workload (`shz-whir`) | Constraints | Profile / Regime | Prove Time | Warm CPU Verify | Wire Size (`SHZW01`) |
| --- | ---: | --- | ---: | ---: | ---: |
| `ESPQGCSTMTv1` (8 SHA-256 blocks, live here) | `261,738` | `r1_f6_4_p16` (`JohnsonBound`, `100.6b` L1) | `4.32 s` (CPU, `0 MiB` VRAM) | `56.97 ms` | `1,022,986 B` |
| `ESPQGCSTMTv1` (30 SHA-256 blocks) | `967,365` | `r2_f6_4_p24` (`JohnsonBound`) | `75.6 s` (10T CPU) / `13.6 s` (RTX 5080) | `27.1–47.5 ms` | `726–727 KiB` |
| `ESPQGCSTMTv1` (30 SHA-256 blocks) | `967,365` | `r3_f6_4_p24` (`JohnsonBound`, `ood=2`) | `15.7 s` (RTX 5080) | `27.8 ms` | `570,297 B` |
| `ESPQGCSTMTv1` (30 SHA-256 blocks) | `967,365` | `r2_f6_4_p24_unique` (`UniqueDecoding`) | `13.8 s` (RTX 5080) | `50.5 ms` | `1,248,976 B` |
| `V5P2SortedBtcShaV3` `1,024`-fill epoch (`2x512`) | `2 x 1,253,986` | `r2_f6_4_p24` (`JohnsonBound`) | `68.1 s` total (RTX 5080) | `79.3 ms` total (`0.077 ms/fill`) | `1,523,200 B` (`1,488 B/fill`) |

---

## 3. Architectural Comparison: Pure EspressoVM + WHIR + State Oracle vs. Total Cairo (`zkTL`) vs. BitVM3

| Architectural Dimension | Pure EspressoVM Custody + ZK WHIR + Incorporated State Oracle (This Work) | Total Cairo Rewrite (`zkTL` / STWO) | Pure ZK BitVM3 (Garbled SNARK Verifier) |
| --- | --- | --- | --- |
| **Canonical consensus engine** | Single **`TradeLayer-Rust`** zero-dep `#![forbid(unsafe_code)]` engine (zero consensus duplication) | Parallel Cairo VM engine re-implementing 36+ tx types (`docs/ZK_CAIRO_INTEGRATION.md` confirms current Cairo proves only metadata binding in an incompatible `felt252` namespace) | Independent circuit/zkVM implementation plus garbled verifier |
| **L1 mempool standardness on timelocked unwinds** | **100% standard** (`SegWitP2wshTagsV1`, `2,686 B`, `201 ops`, `testmempoolaccept == true` under `-acceptnonstdtxn=0`); bare Legacy strictly gated to non-timelocked cold vaults | Orthogonal to L1 custody (still needs a Bitcoin bridge/covenant) | Standard P2TR / P2WSH, but multi-tx dispute trees |
| **Post-quantum L1 custody** | **Yes** (hash/subset OTS in P2WSH; no Taproot key-path $Q$) | Not addressed by Cairo itself | **No** (Taproot NUMS key-path $Q$ and P2WSH $N$-of-$N$ presigning both break under Shor's algorithm) |
| **Post-quantum transparent proof system** | **Yes** (hash-based Spartan-WHIR over KoalaBear, no trusted setup, theorem-backed `JohnsonBound` & `UniqueDecoding` gated in verifier) | Hash-based STWO (transparent), but uncoupled from `TradeLayer-Rust` roots | Groth16 / pairing SNARKs are quantum-broken; WHIR garbled verifier remains unqualified (`bitvm3_onchain_verified = false`) |
| **L1 validity enforcement without soft fork** | L1 enforces PQSB OTS on the exact payout tx; **EspressoVM custody controller/quorum** enforces WHIR proof + State Oracle prior to signing | None on Bitcoin L1 without BitVM/soft fork | Optimistic 1-of-N challenger disproves invalid SNARK verifier on L1 (subject to challenge window & liveness) |
| **Engineering path to full block proving** | **Incremental, zero L1 vault migration:** swap only the pinned WHIR `vk_sha256` / `whir_program_id` as constraints move from the State Oracle into Rust-compiled WHIR/zkVM proofs | Requires full consensus port + `felt252` root reconciliation + tx32/tx34 collision repair before production use | Requires completed garbled WHIR/Flock verifier compiler + classical presigning ceremony |

---

## 4. Separation of Cryptographic & Policy Guarantees

To avoid overclaiming, the responsibility of each layer is strictly separated:

1. **Proved by the ZK WHIR proof (`shz-whir`, verified in separate pure-CPU OS process):**
   - Satisfaction of all `261,738` KoalaBear R1CS constraints of `ESPQGCSTMTv1` (`shz/espresso-release-pqgc05/v1`) binding the `576 B` public header:
     - All 4 SHA-256 preimage-to-digest chains over `(statement_digest || checkpoint_digest)`, `(state_root_prev || state_root_next)`, `(ordered_payout_vector_hash_v2 || residual_vault_commitment)`, and `(funding_set_root || attestation_root)`,
     - Dual-copy funding outpoint + statement + oracle epoch relay (`words 23..28 == words 28..33`),
     - Exact 51-bit `MAX_MONEY` bounds, fee ceiling (`funded_sats - payout_sats <= max_fee_sats`), and 16-bit CSV bound (`csv_delay_blocks >= dispute_window_blocks`).
   - Enforced fail-closed against the pinned VK SHA-256, 16 wire parser controls, and the 4-layer theorem-backed soundness gate (`CapacityBound` unconditionally rejected).
2. **Validated by `TradeLayer-Rust` and attested by the incorporated State Oracle (`StateOracleCheckpointV1`):**
   - Deterministic `TL-STATE-ROOT-V1` computation directly over live conservation-verified `PqsbChannelBook` state (`balances_root`, `channels_root`, `pending_withdrawals_root`, `deposit_receipts_root`, `fee_sinks_root`),
   - Oracle epoch continuity (`state_root_prev`), freshness window (`current_height - checkpoint_height <= freshness_max_blocks`), non-halted flag (`!fraud_halted`), exact `u128` conservation, and `TimelockedLegRequiresStandardProfile` enforcement.
   - **What the oracle still attests today:** validity of the underlying multi-type TradeLayer state transition between `state_root_prev` and `state_root_next` until full Rust-compiled block-transition proving replaces the oracle (`transitionProofComplete = false`).
3. **Enforced by Bitcoin L1 consensus & standard relay (`bitcoind -acceptnonstdtxn=0`):**
   - SegWit v0 P2WSH `p2wsh_tags` one-time signature verification over the exact BIP-143 `SIGHASH_ALL` transaction outputs (payouts + P2A + fresh residual SegWit PQSB vault `W_2`) and standard mempool propagation across 100% of default-policy nodes and miners.
   - Single-use OTS discipline at the signer and relay boundary via external atomic `OtsSpendLedger` + `vault: 2` AEAD encryption at rest.

---

## 5. Why This Avoids a Total Cairo Rewrite While Keeping an Upgrade Path

- `docs/ZK_CAIRO_INTEGRATION.md` documents that the legacy `zkTL` Cairo/STWO script only proves a small metadata binding in an incompatible `felt252` namespace and collides on transaction type `34`. Re-implementing all 36+ TradeLayer transaction types in Cairo would recreate the dual-implementation consensus drift that `TradeLayer-Rust` was built to eliminate.
- `docs/SOURCE_PROOF_LIFECYCLE.md` similarly documents why legacy Type 30 inherits `tradelayer.js` economic defects that should not be canonized in a new custody layer.
- By freezing **one canonical Rust commitment namespace** (`CanonicalTradeLayerStateRootV1` + `WhirOracleSettlementStatementV1`) and gating Pure EspressoVM Custody on a **pinned `shz-whir` VK**, Stage 3 upgrades (moving transition constraints from the State Oracle into Rust-compiled WHIR/zkVM block-transition proofs) require **zero changes** to the Bitcoin L1 SegWit PQSB vault layout, wallet UX, `OtsSpendLedger`, or mempool relay transport — only rotating the pinned `whir_program_id` and `vk_sha256`.

---

## 6. Honest Remaining Trust Boundaries & Open Obligations

1. **Signing-time WHIR gate resides in EspressoVM, not Bitcoin Script:** Stock Bitcoin has no opcode or soft-fork covenant to verify a WHIR proof on-chain (`bitvm3_onchain_verified = false`). A compromised EspressoVM co-authorizer/threshold quorum that bypassed `EspressoWhirCustodyController` could spend the SegWit PQSB vault unilaterally without a valid WHIR proof, although any invalid settlement would lack a verifiable public `SHZW01` proof and immediately expose misbehavior to watchers.
2. **State Oracle transition trust:** Until full `TradeLayer-Rust` block-transition proving ships, `state_root_prev -> state_root_next` economic correctness relies on the declared State Oracle mode (`MultiAttestorQuorum` / `FraudProofGuarded`) rather than an in-circuit execution proof of all 36+ transaction types.
3. **SegWit PQSB L64/L80 vs. Legacy PQSB L124/L132 security margin:** Standard SegWit PQSB (`p2wsh_tags`) trades the classical per-try forgery bound from Legacy PQSB's `2^-124` / `2^-132` down to `2^-64`–`2^-88` to fit inside Bitcoin Core's `3,600 B` standard P2WSH limit (`2,686 B`, `201 ops`). Active timelocked unwinds therefore use SegWit PQSB for 100% standard propagation, while cold non-timelocked reserves should sweep asynchronously into bare Legacy PQSB L124/L132. *(Note: the regtest demo used upstream `test_limits=True` for fast Python solving—22 trials, `2^-56` test-limit bound—while emitting the exact production `2,686 B` / `201`-op witnessScript; production signing requires `test_limits=False` with native CPU/GPU PQSB solvers.)*
4. **WHIR Poseidon2 Merkle quantum collision bound:** `shz-whir`'s current 8-element KoalaBear Poseidon2-16 digest gives `120.05` bits composed classical Merkle security and **`81.33` bits** quantum BHT collision resistance (`< 128`-bit PQ collision resistance until widened to `>= 13` KoalaBear elements), and non-interactive soundness relies on the Random Oracle Model (`unconditionally_sound_noninteractive = false`).
5. **Qualification flags:** Every qualification flag in code, CLI output, and evidence reports remains strictly `false`.
