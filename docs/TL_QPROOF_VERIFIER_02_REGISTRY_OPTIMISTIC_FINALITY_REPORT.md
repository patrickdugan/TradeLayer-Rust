# TL-QPROOF-VERIFIER-02 — ZK-Verifier Registry Integration and Optimistic Channel Finality Report

- **Repository:** `patrickdugan/TradeLayer-Rust`
- **Branch:** `research/tl-qproof-verifier-02`
- **Pinned Base Commit (`TL-QPROOF-CHANNEL-01`):** `f9ff9ce6daaa822721ead0386522cc270979612e`
- **Evidence Scope:** Isolated Bitcoin Core v31.1.0 regtest (`-regtest -acceptnonstdtxn=0 -listen=0 -connect=0`) + zero-dependency `TradeLayer-Rust` (`--release`) + QproofVM RFC 8554 LMS worker (`Node v22.24.0`).
- **Receipt:** [`fixtures/tl_qproof_verifier_02_regtest_receipt.json`](../fixtures/tl_qproof_verifier_02_regtest_receipt.json)
- **Qualification Boundary:** `productionQualified: false`, `publicChainQualified: false`, `l1ScriptPqVerified: false`, `actualCryptographicVerificationEnforced: true`, `mockAndReceiptReplayVerifiersBlocked: true`. No public-chain transactions, no real funds, no deployment, no paid compute.

---

## 1. Executive Summary

`TL-QPROOF-VERIFIER-02` integrates the qualified Qproof channel authorization predicate from `TL-QPROOF-CHANNEL-01` (`RFC 8554 LMS-SHA256-M32-H5` + `QPVM-TAP-01` Taproot adjunct) into TradeLayer's first-party `ZkVerifyV1` verifier registry as **`ZkSystem::QproofChannel` (`code = 3`, `verifier_version = 1`)** with **`ZkEffect::ChannelTransitionAuth` (`code = 2`)**, and enforces strict two-phase **optimistic provisional -> cryptographically verified finalization** semantics inside `OptimisticChannelFinalityEngine` (`src/qproof_optimistic_finality.rs`).

Key verified outcomes:

1. **Zero breaking changes, zero third-party crates:** Existing `ZkVerifier::verify(...)`, `ZkNovaAdapter`, `MockZkVerifier`, `RecordedZkVerifier`, and `Registry` `TLRG\x01`/`\x02`/`\x03` snapshot compatibility are 100% preserved (`39/39` Rust integration tests pass across `zk_verify`, `zk_node`, `pqsb_channel_rollover`, `qproof_channel_taproot_auth`, and `qproof_verifier_optimistic_finality`; `scripts/check_rust_supply_chain.py` PASS).
2. **Closed real pre-existing registry dispatch gap:** Auditing `src/registry_zk.rs` and `src/zk_verify.rs` at `f9ff9ce6` revealed that `ZkProgram::verifier_version` was stored and hashed into `program_id` but never passed to `ZkVerifier::verify(...)` or checked at dispatch time. Adding defaulted `ZkVerifier::verify_versioned(...)` and `supports_version(...)` enforces exact `(ZkSystem, verifier_version)` matching inside `Registry::record_zk_verify` fail-closed (`ZkReject::UnsupportedVersion`).
3. **Caught and fixed a real multi-channel concurrency bug during `K = 4` testing:** Initial `OptimisticChannelFinalityEngine` stored a whole-book `staged_book` snapshot per pending transition; when two independent channels finalized in the same round, the second commit overwrote the first channel's finalized state. Replacing `staged_book` replacement with immutable transition-input re-application onto a fresh clone of the current `finalized_book` (before marking OTS slots spent) eliminated cross-channel clobbering while preserving strict clone-validate-commit atomicity (`32/32` concurrent `K = 4` transitions verified).
4. **Measured 3-mode isolated regtest comparison (`N = 30` consecutive Taproot 2-of-2 MuSig2 rollovers, `200,000,000` conserved atoms):**
   - **Mode 1 (Co-sign baseline, no Qproof):** `150.0 vB` tx (`68 B` witness, `0 B` proof), `p50 = 25.94 ms` ack = finality.
   - **Mode 2 (Co-sign + Qproof, synchronous):** `198.0 vB` tx (`+48 vB` for `qptap1:<40hex>` `OP_RETURN` hook, `68 B` witness, `3,174 B` `ZkVerifyV1` proof envelope), `p50 = 60.20 ms` ack = finality (`28.36 ms` Node LMS prove + `3.62 ms` Rust verify + `0.031 ms` Registry dispatch + `0.45 ms` commit).
   - **Mode 3 (Co-sign + Qproof, optimistic provisional -> async verified finality):** `198.0 vB` tx (`0 vB` overhead vs Mode 2 via deterministic pre-proof `QPVM/TL-OPT-HOOK/v1`), **`p50 = 32.18 ms` perceived initial ack (`1.87x` faster than Mode 2)** and **`p50 = 51.14 ms` total finality** (faster than Mode 2 because async Qproof proving overlaps with co-sign). On the Rust verifier side alone, provisional staging is **`1.21 ms` p50** and full cryptographic verification + dispatch + commit is **`4.52 ms` p50** (`174.0 tx/s` measured cold-replay throughput over JSON-line IPC).
5. **10/10 live regtest acceptance & fail-closed gates PASS:** Independent cold-process replay matched `finalizedStateRoot = fe6d19a9facb406f85d960ced5a29ef5989404f6267fed18e75a3662e6a70cd7` bit-for-bit across all 30 Mode 3 transitions, and every failure mode (missing proof / provisional value lock, expired proof, tampered LMS or `QPVM-TAP-01` proof, unavailable verifier, wrong verifier version at staging/finalization/Registry dispatch, `MockZkVerifier`, `RecordedZkVerifier`, LMS OTS slot reuse, transition/hook mismatch) left `finalizedStateRoot` byte-for-byte unchanged.

---

## 2. Verifier Registry Audit & Inventory

Prior to extending `TradeLayer-Rust`, every proof, verifier, and settlement module at pinned base commit `f9ff9ce6daaa822721ead0386522cc270979612e` was audited to separate **in-process cryptographic verification** from **external verifiers, receipt-only paths, unverified parsers, and stubs**. This exact 8-row inventory is also programmatically exported by `tradelayer_core::zk_qproof_adapter::registry_inventory()` and recorded in `fixtures/tl_qproof_verifier_02_regtest_receipt.json`.

| Backend ID | `ZkSystem` Code | Registered in `ZkVerifyV1`? | Verifier Version | In-Process Crypto? | Implementation Status | Assurance Kind | Can Authorize Final Channel Settlement? | Source Module(s) |
| :--- | :---: | :---: | :---: | :---: | :--- | :--- | :---: | :--- |
| `zk_stark_reserved` | `1` | Yes (reserved) | `null` | No | `STUBBED_RESERVED` | `unimplemented` | **No** | `src/zk_verify.rs`, `src/registry_zk.rs` |
| `zk_nova_pallas_vesta` | `2` | Yes | `1` | **Yes** | `IMPLEMENTED_RECEIPT_ONLY` | `actual_cryptographic` | **No** (Phase-1 receipt only) | `src/zk_nova/`, `src/zk_verify.rs` (`ZkNovaAdapter`) |
| `zk_qproof_channel_v1` *(new)* | `3` | **Yes** | **`1`** | **Yes** | **`IMPLEMENTED_OPTIMISTIC_FINALITY`** | **`actual_cryptographic`** | **Yes** (via finality gate) | `src/zk_qproof_adapter.rs`, `src/qproof_channel_auth.rs`, `src/qproof_optimistic_finality.rs` |
| `whir_state_oracle_external` | `null` | No | `1` | No | `EXTERNAL_SUBPROCESS_VERIFIER_STATEMENT_ONLY_IN_CRATE` | `external_cryptographic_not_in_zk_registry` | **No** | `src/whir_state_oracle_settlement.rs` |
| `zktl_cairo_stwo_batch` | `null` | No | `null` | No | `METADATA_INSPECTOR_ONLY_UNVERIFIED` | `unverified_claim_parser` | **No** | `src/zk_batch.rs`, `src/bin/tradelayer-zk-inspect.rs` |
| `sp1_m16_deposit_attestation` | `null` | No | `null` | No | `PUBLIC_VALUES_PARSER_ONLY_UNVERIFIED` | `external_wrap_unverified_in_crate` | **No** | `src/zk_deposit.rs` |
| `mock_zk_verifier` | `2` (test) | No | `1` | No (stub) | `TEST_MOCK_ONLY` | `mock_only` | **No (explicitly blocked)** | `src/zk_verify.rs` (`MockZkVerifier`) |
| `recorded_zk_verifier` | `null` | No | `null` | No (replay) | `RECEIPT_REPLAY_ONLY` | `receipt_replay_only` | **No (explicitly blocked)** | `src/zk_verify.rs` (`RecordedZkVerifier`) |

### Key Audit Findings Addressed in This Integration

1. **Unchecked `verifier_version` at dispatch time (fixed):** In `f9ff9ce6`, `Registry::zk_outcome` passed `program.system` to `verifier.verify(...)` without passing `program.verifier_version`. Any program registered with `verifier_version = 2` could silently dispatch to a `v1` verifier implementation. `ZkVerifier::verify_versioned(...)` + `supports_version(system, verifier_version)` now gates every verification call inside `Registry::zk_outcome` and rejects mismatches with `ZkReject::UnsupportedVersion`.
2. **No typed distinction between actual vs mock vs receipt-replay verifiers (fixed):** `ZkVerifier::assurance_kind()` now returns `VerifierAssuranceKind::{ActualCryptographic, MockOnly, ReceiptReplayOnly}`. `OptimisticChannelFinalityEngine` defaults `require_actual_verification = true` and unconditionally refuses `MockOnly` and `ReceiptReplayOnly` before invoking `Registry::record_zk_verify`, returning `OptimisticFinalityError::NonAuthoritativeVerifier(...)`.
3. **Legacy non-cryptographic settlement journals untouched and isolated:** `src/ledger_settlement_impl.rs`, `src/source_proof_lifecycle_impl.rs`, and `src/source_proof_settlement_impl.rs` remain isolated unverified journals and have zero path into `OptimisticChannelFinalityEngine`.

---

## 3. Architecture: Registry Integration & Optimistic Finality

### 3.1 `ZkSystem::QproofChannel` (`code = 3`, `verifier_version = 1`)

- **Registered Verifying Key (`QproofChannelVerifyingKeyV1`, `182 B`):**
  `magic ("QPCF\x01", 5 B) || arm_code (1 B: 1=SegWit, 2=Taproot) || lms_pubkey_a (56 B) || lms_pubkey_b (56 B) || shadow_authority_id (32 B) || policy_id (32 B)`.
  Validated at admin registration time by `check_qproof_channel_key` inside `Registry::register_zk_program` (enforcing `public_input_layout == 3`, valid `LMS-SHA256-M32-H5` / `LMOTS-SHA256-N32-W8` headers, no Nova `z0_pins`, and `statement_key = [1]` for single-use `transition_digest` nullifiers).
- **Public-Input Layout (`3 x 32 B`):**
  - `public_inputs[0]`: canonical `ZkVerifyV1` `binding_element(ctx, actor, expiry, program_id)` (enforced by `Registry::record_zk_verify`).
  - `public_inputs[1]`: canonical `transition_digest` (commits to network, arm, prev outpoint, prev/next `scriptPubKey`, `rollover_seq`, `property_id`, pre/post integer balances, deltas, fee sink, withdrawal authorities, LMS pubkeys, and next `QPVM-TAP-01` manifest commitment). Consumed as single-use nullifier via `statement_key = [1]`.
  - `public_inputs[2]`: `expected_hook_digest` bound to the L1 transaction's `OP_RETURN` `qptap1:<40hex>` (or `qplms1:<40hex>`) hook.
- **Wire Proof Envelope (`QproofChannelProofBlobV1`):**
  - Taproot arm (`Arm 3a`): `4 B num_steps=1` + `1,292 B sig_a` + `1,292 B sig_b` + `293 B prev QPVM-TAP-01 opening` + `293 B next QPVM-TAP-01 opening` = **`3,174 B`** (`3,170 B` proof blob).
  - SegWit arm (`Arm 2`): `4 B num_steps=1` + `1,292 B sig_a` + `1,292 B sig_b` = **`2,588 B`** (`2,584 B` proof blob).
- **Multi-Backend Dispatcher (`ZkVerifierRegistryDispatcher`):**
  Routes `(ZkSystem::Nova, 1)` -> `ZkNovaAdapter` and `(ZkSystem::QproofChannel, 1)` -> `ZkQproofChannelAdapter`, with explicit `nova_enabled` / `qproof_channel_enabled` fail-closed availability flags returning `Err(ZkReject::VerifierUnavailable)` when disabled.

### 3.2 Two-Phase Optimistic Finality State Machine (`src/qproof_optimistic_finality.rs`)

```text
  [Co-signed Rollover Tx]
            │
            ▼  submit_provisional_rollover()  (clones finalized_book to validate L1 spend & conservation;
                                               does NOT mutate finalized_book; locks channel value)
      ┌───────────┐
      │  Pending  │ ──(withdraw attempt)──► REJECTED (ProvisionalValueLocked)
      └─────┬─────┘
            │
            ├──(current_height > expiry_height OR expire_pending())──► [Expired]   (0 final effects, lock released)
            ├──(VerifierUnavailable)─────────────────────────────────► stays [Pending] (0 final effects, retryable)
            ├──(MockOnly / ReceiptReplayOnly / VersionMismatch /
            │   InvalidProof / OtsSlotAlreadyUsed / IdentityMismatch)► [Rejected]  (0 final effects, lock released)
            │
            ▼  finalize_with_proof() passes Registry::record_zk_verify (ActualCryptographic)
               + OTS uniqueness + fresh-clone atomic commit
     ┌─────────────┐
     │  Finalized  │ ──► finalized_book, Registry receipts/nullifiers, spent LMS slots updated atomically
     └─────────────┘
```

### 3.3 Eliminating the Pre-Proof Hook Chicken-and-Egg Dependency

In synchronous **Mode 2**, `OP_RETURN` carries `qptap1:<20 B of compute_qproof_hook_digest(transition_digest, sig_a, sig_b, tap_next_commit)>` (`QPVM/TL-HOOK/v1`), which requires generating `sig_a` and `sig_b` before L1 co-signing. In optimistic **Mode 3**, `OP_RETURN` carries `qptap1:<20 B of compute_provisional_hook_digest(transition_digest, tap_next_commit)>` (`QPVM/TL-OPT-HOOK/v1`) — identical `198.0 vB` on-chain size, deterministically computable **before** Qproof proving begins so co-signing and `ProvisionalAck` proceed immediately while background proving runs in parallel. Inside `ZkQproofChannelAdapter::verify`, both RFC 8554 LMS signatures (`sig_a`, `sig_b` over `transition_digest`) and both `QPVM-TAP-01` adjunct openings are unconditionally verified before matching `expected_hook_digest` against either domain-separated hook digest.

---

## 4. Isolated Bitcoin Core v31.1.0 Regtest Benchmark Results

All three modes ran consecutively on the same isolated `bitcoind /Satoshi:31.1.0/` regtest instance (`-acceptnonstdtxn=0 -listen=0 -connect=0`) across identical synthetic token funding (`100,000,000` atoms Party A + `100,000,000` atoms Party B in Property 1 = `200,000,000` atoms), the exact same 30-step deterministic signed trade delta schedule (`+6,000` atoms fee sink, final balances `Col A = 99,934,500`, `Col B = 100,059,500`), and final 7-block withdrawal settlement for both columns.

### 4.1 Headline Comparison Across Modes (`N = 30` Rollovers Each)

| Metric | Mode 1: Co-Sign Baseline (No Qproof) | Mode 2: Co-Sign + Qproof (Synchronous) | Mode 3: Co-Sign + Qproof (Optimistic Provisional -> Finalized) |
| :--- | :---: | :---: | :---: |
| **L1 Channel Spend** | Taproot 2-of-2 MuSig2 | Taproot 2-of-2 MuSig2 + `QPVM-TAP-01` | Taproot 2-of-2 MuSig2 + `QPVM-TAP-01` |
| **Verifier System / Version** | None (classical L1 only) | `ZkSystem::QproofChannel` (`v1`) | `ZkSystem::QproofChannel` (`v1`) |
| **Assurance Kind** | `classical_l1_cosign_only` | `actual_cryptographic` | `actual_cryptographic` |
| **Tx Virtual Size (`p50` / `p95`)** | `150.0` / `158.0 vB` | `198.0` / `206.0 vB` (`+48 vB`) | `198.0` / `206.0 vB` (`+0 vB` vs Mode 2) |
| **Witness Bytes** | `68 B` | `68 B` | `68 B` |
| **Off-Chain Proof Blob / Envelope** | `0 B` / `0 B` | `3,170 B` / `3,174 B` | `3,170 B` / `3,174 B` |
| **Perceived Initial Ack Latency (`p50` / `p95`)** | **`25.94 ms` / `40.06 ms`** | `60.20 ms` / `89.51 ms` | **`32.18 ms` / `78.64 ms`** (`1.87x` p50 speedup vs Mode 2) |
| **Total Time to Finality (`p50` / `p95`)** | `25.94 ms` / `40.06 ms` | `60.20 ms` / `89.51 ms` | **`51.14 ms`** / `262.89 ms` |
| **Ack-to-Finality Gap (`p50` / `p95`)** | `0.00 ms` / `0.00 ms` | `0.00 ms` / `0.00 ms` | `14.50 ms` / `157.01 ms` |
| **End-to-End w/ Live Regtest Mining (`p50` / `p95`)** | `69.72 ms` / `94.19 ms` | `117.36 ms` / `144.40 ms` | `89.56 ms` / `278.20 ms` |
| **Single-Channel Protocol Throughput (Ack / Finality)** | `36.01` / `36.01 tx/s` | `16.00` / `16.00 tx/s` | **`23.13`** / `12.58 tx/s` |
| **Rust Verifier Peak RSS** | `5,560 KiB` | `6,176 KiB` | `6,280 KiB` |
| **Node LMS Prover Peak RSS** | N/A | `49,116 KiB` | `49,016 KiB` |
| **Final Conserved Accounting (`A / B / Fee`)** | `99,934,500 / 100,059,500 / 6,000` | `99,934,500 / 100,059,500 / 6,000` | `99,934,500 / 100,059,500 / 6,000` |

> **Reference Context from `TL-QPROOF-CHANNEL-01` (`f9ff9ce6`):** For SegWit P2WSH baseline comparison, Arm 1 (`P2WSH 2-of-2 ECDSA`, no Qproof) measured `193.5 vB` (`222 B` witness) — larger on-chain than Mode 1 Taproot key-path (`150.0 vB`, `68 B` witness) and nearly equal to Modes 2/3 Taproot + `qptap1` hook (`198.0 vB`).

### 4.2 Component Latency Decomposition (`p50` / `p95`, milliseconds)

| Pipeline Stage | Mode 1 (`p50` / `p95`) | Mode 2 Sync (`p50` / `p95`) | Mode 3 Optimistic (`p50` / `p95`) | Notes |
| :--- | :---: | :---: | :---: | :--- |
| **Classical 2-of-2 Co-Sign (Python harness)** | `20.38` / `27.05` | `23.71` / `27.11` | `29.17` / `77.30` | Pure-Python `secp256k1` `point_mul` (native C/Rust `< 0.2 ms`) |
| **Provisional Staging (`opt_submit_provisional`)** | `0.00` / `0.00` | `0.97` / `1.88` | **`1.21` / `3.86`** | Full Rust L1 spend validation + clone-staging + root hash |
| **Qproof Generation (`lms_worker.cjs`, 2x LMS)** | `0.00` / `0.00` | `28.36` / `54.16` | `40.27` / `239.94` | Overlapped asynchronously in Mode 3 (`44.82 ms` p50 w/ IPC) |
| **Proof Envelope Transport (`3,174 B` JSON-line IPC)** | `0.00` / `0.00` | `0.69` / `1.90` | `0.86` / `2.26` | Hex encoding, OS pipe transit, Rust JSON/hex decode |
| **`ZkVerifyV1` Registry Dispatch (`dispatchUs`)** | `0.00` / `0.00` | **`0.031` / `0.059`** | **`0.036` / `0.045`** | `30.5–36.0 µs` binding/budget/nullifier/version check |
| **Cryptographic Verification (`verifyUs`)** | `0.00` / `0.00` | **`3.615` / `4.719`** | **`3.963` / `6.864`** | 2× RFC 8554 `LMS-SHA256-M32-H5` + 2× `QPVM-TAP-01` in Rust |
| **Atomic Settlement Commit (`commitUs`)** | `2.28` / `15.18` | **`0.446` / `0.697`** | **`0.524` / `1.800`** | Fresh-clone book apply + state root + OTS slot burn |

### 4.3 Harness Bottleneck Analysis & Throughput Regimes

1. **Why Mode 3's p50 finality (`51.14 ms`) beats Mode 2 (`60.20 ms`) while p95 spikes (`262.89 ms`):** In Mode 3, async background Node LMS proving (`40.27 ms` p50) overlaps directly with pure-Python Taproot co-sign (`29.17 ms` p50), shaving `9.06 ms` off median finality. However, concurrent Windows scheduling across Python threads, Node worker, and `bitcoind` induced two p95 prover tail spikes (`239.9 ms`), showing why production deployments must bound prover scheduling jitter and set conservative `expiry_height` windows.
2. **Rust verifier throughput vs Python co-sign floor:**
   - **Measured `K = 4` concurrent channels pipelined test (`32` finalized transitions across `8` rounds):** `16.34 tx/s` provisional ack burst, `15.02 tx/s` pipelined verified finality (`2,130.54 ms` total wall, `6,268 KiB` Rust RSS). Bottlenecked by single-threaded pure-Python `point_mul` co-signing (`~29 ms` × 4 channels serially in Wave 1).
   - **Measured Cold-Process Rust Verifier Replay Throughput (`G_REPLAY_EQUIVALENCE`):** `30` complete transitions (JSON-line IPC + provisional staging + `3,174 B` proof decode + `ZkVerifyV1` Registry dispatch + full cryptographic LMS + `QPVM-TAP-01` verification + atomic settlement commit + canonical state-root recomputation) completed in **`172.4 ms` = `174.0 tx/s` on a single CPU core** (pure Rust verifier math alone is `~3.6–4.0 ms/tx` -> `~250 tx/s` single-core ceiling).
   - With native C/Rust MuSig2 co-signing (`< 0.2 ms`), Mode 3 perceived initial acknowledgment collapses to `~1.4 ms` (`stage_provisional = 1.21 ms` + `< 0.2 ms` co-sign) versus `~35 ms` synchronous finality (`~25x` perceived ack speedup).

---

## 5. Acceptance Gates & Independent Replay Equivalence (`10/10 PASS`)

Every gate executed live against the compiled `--release` `tradelayer-pqsb-rollover` binary and isolated Bitcoin Core v31.1.0 regtest (`275` mined blocks):

| Gate | Verdict | Measured Evidence & Fail-Closed Guarantee |
| :--- | :---: | :--- |
| `G_REPLAY_EQUIVALENCE` | **PASS** | Cold `tradelayer-pqsb-rollover` replayed all 30 Mode 3 transitions (`172.4 ms`, `174.0 tx/s`), reproducing `finalizedStateRoot = fe6d19a9facb406f85d960ced5a29ef5989404f6267fed18e75a3662e6a70cd7`, `A = 99,934,500`, `B = 100,059,500`, `fee = 6,000`, `30` ZK receipts, `60` spent LMS slots bit-for-bit. |
| `A1_MISSING_PROOF_VALUE_LOCK_AND_EXPIRY_RECOVERY` | **PASS** | Withdrawal while `Pending` rejected (`ProvisionalValueLocked`); `opt_expire_pending` moved transition to `Expired`; `finalizedStateRoot` unchanged (`0` final settlement effects). |
| `A2_EXPIRED_PROOF_REJECTED` | **PASS** | Cryptographically valid Qproof at `current_height = 276 > expiry_height = 275` rejected (`ProofExpired`), status `Expired`, `finalizedStateRoot` unchanged. |
| `A3_TAMPERED_PROOF_REJECTED_AND_ATOMIC_RECOVERY` | **PASS** | 1-bit flip in LMS `sig_a` AND 1-bit flip in `QPVM-TAP-01` manifest both rejected (`ProofRejected("Verifier(InvalidProof)")`), status `Rejected`, `finalizedStateRoot` unchanged, channel cleanly recovered. |
| `A4_UNAVAILABLE_VERIFIER_BLOCKS_FINALITY_AND_RECOVERS` | **PASS** | With `qproof_channel_enabled = false`, valid Qproof rejected (`VerifierUnavailable`), kept `Pending` (`pendingCount = 1`, `finalizedStateRoot` unchanged, zero silent finality); upon re-enable, identical proof finalized cleanly (`lmsSlotA = 3`). |
| `A5_WRONG_VERIFIER_VERSION_REJECTED` | **PASS** | Rejected at staging (`VerifierVersionMismatch { expected: 1, got: 2 }`), at finalization (`VerifierVersionMismatch`), AND at `Registry::record_zk_verify` dispatch against a v2 program (`ProofRejected("Verifier(UnsupportedVersion)")`); `finalizedStateRoot` unchanged. |
| `A6_MOCK_AND_RECEIPT_ONLY_VERIFIERS_BLOCKED` | **PASS** | `MockZkVerifier` rejected (`NonAuthoritativeVerifier(MockOnly)`) and `RecordedZkVerifier` rejected (`NonAuthoritativeVerifier(ReceiptReplayOnly)`); `finalizedStateRoot` unchanged. |
| `A7_OTS_SLOT_REUSE_BLOCKED` | **PASS** | Reusing already-consumed LMS OTS slot `3` rejected (`OtsSlotAlreadyUsed { party: "A", slot: 3 }`); `finalizedStateRoot` unchanged. |
| `A8_TRANSITION_IDENTITY_AND_HOOK_MISMATCH_BLOCKED` | **PASS** | Mismatched `transition_digest` and mismatched `hook_digest` both rejected (`TransitionIdentityMismatch`); `finalizedStateRoot` unchanged. |
| `A9_BITCOIN_CORE_VERIFYCHAIN_LEVEL4` | **PASS** | `bitcoind` RPC `verifychain 4 0 == true` across all `275` regtest blocks. |

---

## 6. Assurance Boundaries & What This Does (and Does Not) Establish

- **Actual Cryptographic Proof Verification vs Mock / Receipt-Only Paths:** Every `Finalized` transition in Modes 2, 3, `K = 4`, and independent replay executes real pure-Rust RFC 8554 `LMS-SHA256-M32-H5` hash-chain and Merkle-path verification for both parties plus real BIP-341/342 secp256k1 Taproot tweak reconstruction for both `QPVM-TAP-01` adjunct openings inside `ZkQproofChannelAdapter`. `MockZkVerifier` and `RecordedZkVerifier` are typed non-authoritative and blocked at the finality gate.
- **Bitcoin L1 vs TradeLayer Token-State Separation:** Bitcoin Core validates the classical BIP-340/341 Taproot key-path spend (`-acceptnonstdtxn=0`); Bitcoin L1 script does **not** verify LMS signatures (`l1ScriptPqVerified: false`). Post-quantum token-state authorization is enforced by TradeLayer consensus nodes executing `ZkQproofChannelAdapter` through `ZkVerifyV1` `Registry`.
- **Unresolved Blockers for Production / Public-Chain Qualification (`productionQualified: false`, `publicChainQualified: false`):**
  1. End-to-end production wallet integration replacing pure-Python harness co-signing with constant-time native `secp256k1` MuSig2 + encrypted LMS OTS state persistence across crashes (to eliminate any local OTS state-rollback risk).
  2. Multi-tree LMS root rotation / SLH-DSA root-grant chaining beyond the 32-slot `H = 5` tree lifecycle.
  3. Persistent `OptimisticChannelFinalityEngine` WAL/checkpoint durability across full-node restarts and chain reorgs (currently `Registry` snapshots roundtrip cleanly via `TLRG\x03`, while `pending` transitions in `OptimisticChannelFinalityEngine` are in-memory).
  4. Independent cryptographic audit and public Signet/Testnet4 endurance qualification.

---

## 7. Reproduction Commands

```bash
# 1. Supply-chain & Rust formatting check (zero external crates)
python scripts/check_rust_supply_chain.py
rustfmt --check --edition 2021 src/zk_verify.rs src/registry_zk.rs src/zk_qproof_adapter.rs \
  src/qproof_channel_auth.rs src/qproof_optimistic_finality.rs src/lib.rs \
  src/bin/tradelayer-pqsb-rollover.rs tests/qproof_verifier_optimistic_finality.rs

# 2. Rust integration tests (39/39) + Clippy (-D warnings) + release binary
cargo test --locked --release \
  --test qproof_verifier_optimistic_finality \
  --test zk_verify --test zk_node \
  --test qproof_channel_taproot_auth --test pqsb_channel_rollover
cargo clippy --locked --release --lib --bin tradelayer-pqsb-rollover \
  --test qproof_verifier_optimistic_finality --test zk_verify --test zk_node \
  --test qproof_channel_taproot_auth --test pqsb_channel_rollover -- -D warnings
cargo build --locked --release --bin tradelayer-pqsb-rollover

# 3. Full 3-mode isolated Bitcoin Core regtest benchmark + 10/10 acceptance gates
python -u adapters/qproof-verifier-bench/run_optimistic_finality_benchmark.py
```
