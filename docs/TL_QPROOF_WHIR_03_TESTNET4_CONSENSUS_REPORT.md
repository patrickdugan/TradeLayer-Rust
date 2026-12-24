# TL-QPROOF-WHIR-03 — Actual WHIR-Gated TradeLayer Consensus on Bitcoin Testnet4

**Status:** `QUALIFIED_ISOLATED_REGTEST_AND_PUBLIC_TESTNET4_REPLAY` (non-production research qualification; all production/mainnet/L1-script-PQ flags remain `false`)
**Starting baseline:** [`TL-QPROOF-VERIFIER-02 @ fa92882d`](https://github.com/patrickdugan/TradeLayer-Rust/blob/fa92882dcd0b1afc4c3141f0f8458d5ca3321089/docs/TL_QPROOF_VERIFIER_02_REGISTRY_OPTIMISTIC_FINALITY_REPORT.md)
**Pinned Spartan-WHIR verifier / prover commit:** [`patrickdugan/SatsHedgeZero @ d51aee05cd1d872fb19fc3f9313f2b27709f8036`](https://github.com/patrickdugan/SatsHedgeZero/tree/d51aee05cd1d872fb19fc3f9313f2b27709f8036) (branch `research/tl-qproof-whir-03`, `crates/shz-whir/src/tl_qproof_channel.rs` + `crates/shz-whir/src/bin/tl_whir_channel.rs`)
**TradeLayer-Rust integration branch:** `research/tl-qproof-whir-03` (zero third-party crates in `tradelayer-core`, `scripts/check_rust_supply_chain.py` PASS)
**Hardware / Compute profile:** Pure CPU (`--no-default-features`, `0 MiB` GPU VRAM, `#![forbid(unsafe_code)]`, zero paid compute)

> **Non-Production Qualification Boundary (All Remain `false`):**
> - `WHIR_CHANNEL_PRODUCTION_QUALIFIED = false`
> - `WHIR_CHANNEL_MAINNET_QUALIFIED = false`
> - `WHIR_CHANNEL_L1_SCRIPT_VERIFIED = false`
> - `OPTIMISTIC_FINALITY_PRODUCTION_QUALIFIED = false`
> - `OPTIMISTIC_FINALITY_PUBLIC_CHAIN_QUALIFIED = false` (no mainnet deployment, no real funds)

---

## 1. Audit of Existing WHIR Implementations & Verifier Registry

Before changing consensus behavior, all four existing WHIR and verifier components across the workspace were audited:

| Component / Path | Actual Implementation State at `fa92882d` | Verdict for `TL-QPROOF-WHIR-03` |
|---|---|---|
| `TradeLayer-Rust/src/whir_state_oracle_settlement.rs` | Canonical `CanonicalTradeLayerStateRootV1` & `WhirOracleSettlementStatementV1` statement builder only; zero WHIR proof verification math in-crate. | Not a consensus WHIR verifier. |
| `TradeLayer-Rust/src/zk_verify.rs` + `src/registry_zk.rs` | `ZkVerifyV1` Type-36 registry with `ZkSystem::Stark = 1` (reserved), `Nova = 2` (in-crate `nova-snark` IPA receipt-only), `QproofChannel = 3` (in-crate RFC 8554 LMS + `QPVM-TAP-01`). | Extended with `ZkSystem::WhirChannel = 4` (`v1`, `layout = 6`, `statement_key = [4]`, `4 MiB` tx / `16 MiB` block proof caps) while keeping `tradelayer-core` 100% zero-dependency. |
| `TradeLayer-Rust` `origin/feat/whir-slot01-settlement` (`tl-whir-slot01`) | Goldilocks `Field64_3` single polynomial commitment evaluation (`<lf, w> == y`) via `worldfnd/whir`. | Does not prove an R1CS channel state-transition relation. |
| **`SatsHedgeZero` (`crates/shz-whir`)** | Full transparent **Spartan-WHIR SPARK R1CS** prover & pure-CPU verifier (`ethereum/spartan-whir @ 14d6da42` + Plonky3 `p3-whir @ 458ef546`, `SoundnessReleasePolicy::production_default()`, strict `SHZW01` framing, `#![forbid(unsafe_code)]`). | **Selected.** Extended with dedicated R1CS circuit `tl/qproof-channel-transition-whir/v1` and pure-CPU JSONL prover/verifier binary `tl-whir-channel` (`d51aee05`). |

### Updated Verifier Registry Inventory (`opt_inventory`)

| Backend ID | `ZkSystem` | Registered in `ZkVerifyV1` | Pinned Version | Status | Assurance Kind | Can Authorize Final Channel Settlement |
|---|---:|:---:|---:|---|---|:---:|
| `zk_stark_reserved` | `1` | Yes (rejected) | — | `STUBBED_RESERVED` | `unimplemented` | `false` |
| `zk_nova_pallas_vesta` | `2` | Yes | `1` | `IMPLEMENTED_RECEIPT_ONLY` | `actual_cryptographic` | `false` |
| `zk_qproof_channel_v1` | `3` | Yes | `1` | `IMPLEMENTED_OPTIMISTIC_FINALITY` | `actual_cryptographic` | `true` (comparator) |
| **`zk_whir_channel_v1`** | **`4`** | **Yes** | **`1`** | **`IMPLEMENTED_WHIR_GATED_OPTIMISTIC_FINALITY`** | **`actual_cryptographic`** | **`true` (WHIR-gated)** |
| `whir_state_oracle_external` | — | No | `1` | `EXTERNAL_SUBPROCESS_VERIFIER_STATEMENT_ONLY_IN_CRATE` | `external_cryptographic_not_in_zk_registry` | `false` |
| `zktl_cairo_stwo_batch` | — | No | — | `METADATA_INSPECTOR_ONLY_UNVERIFIED` | `unverified_claim_parser` | `false` |
| `sp1_m16_deposit_attestation` | — | No | — | `PUBLIC_VALUES_PARSER_ONLY_UNVERIFIED` | `external_wrap_unverified_in_crate` | `false` |
| `mock_zk_verifier` | `2` | No | `1` | `TEST_MOCK_ONLY` | `mock_only` | `false` (explicitly blocked) |
| `recorded_zk_verifier` | — | No | — | `RECEIPT_REPLAY_ONLY` | `receipt_replay_only` | `false` (explicitly blocked) |

---

## 2. Exact Proof Statement, Public Inputs & Three-Layer Security Distinction

### 2.1 Canonical Relation: `tl/qproof-channel-transition-whir/v1`

Defined identically in [`crates/shz-whir/src/tl_qproof_channel.rs`](https://github.com/patrickdugan/SatsHedgeZero/blob/d51aee05cd1d872fb19fc3f9313f2b27709f8036/crates/shz-whir/src/tl_qproof_channel.rs) and `src/zk_whir_channel.rs`:

1. **Domain / Chain / Authority Root (enforces chain identity & immutable withdrawal/LMS policy):**
   ```text
   auth_policy_hash = SHA256("TLQPW3AP|" || withdraw_authority_a || "|" || withdraw_authority_b || "|" || policy_id[32])
   lms_pubkeys_hash = SHA256(lms_pubkey_a[56] || lms_pubkey_b[56])
   domain_root      = SHA256("TLQPW3DM" || chain_genesis_hash[32] || auth_policy_hash[32] || lms_pubkeys_hash[32])
   ```
2. **Prior & Resulting State Commitments (sharing the identical `domain_root` wire in R1CS):**
   ```text
   prior_state_commitment     = SHA256("TLQPW3ST" || domain_root[32] || prev_spk_hash[32] || bal_a_before_le8 || bal_b_before_le8 || fee_sink_before_le8 || seq_before_le8)
   resulting_state_commitment = SHA256("TLQPW3ST" || domain_root[32] || next_spk_hash[32] || bal_a_after_le8  || bal_b_after_le8  || fee_sink_after_le8  || seq_after_le8)
   ```
3. **Authorization Transition Binding:**
   ```text
   auth_transition_commitment = SHA256("TLQPW3AT" || prior_state_commitment[32] || resulting_state_commitment[32] || qproof_transition_digest[32] || lms_slot_a_le4 || lms_slot_b_le4)
   ```
4. **Authoritative Public Inputs:**
   - **Spartan-WHIR R1CS (`160` byte-elements = `5 x 32 B`):** `[chain_genesis_hash, prior_state_commitment, resulting_state_commitment, qproof_transition_digest, auth_transition_commitment]`
   - **TradeLayer `ZkVerifyV1` (`layout = 6`, `statement_key = [4]`):** `[binding_element, chain_genesis_hash, prior_state_commitment, resulting_state_commitment, qproof_transition_digest, auth_transition_commitment]`
   - TradeLayer consensus constructs ALL 6 public-input lanes independently from its own ledger state and passes them authoritatively to `Registry::record_zk_verify` -> `ZkWhirChannelSubprocessAdapter` -> `tl-whir-channel serve-verifier`. The prover cannot substitute chain identity, prior state, resulting state, or authorization digest.

### 2.2 R1CS Circuit & Soundness Profile (`r1_f6_4_p16`)

| Parameter | Measured Value |
|---|---|
| R1CS Constraints (`num_cons`) | `251,970` |
| R1CS Witness Variables (`num_vars`) | `246,387` |
| Non-Zero Matrix Entries (`nnz`) | `1,388,042` |
| Public Input Field Elements (`num_io`) | `160` (`5 x 32 B`) |
| R1CS Invariants Proved | 8 SHA-256 compression blocks (domain, prior state, resulting state, auth binding); 51-bit overflow-free range bounds; exact conservation `bal_a_before + bal_b_before == bal_a_after + bal_b_after + fee_atoms`; fee-sink monotonicity `fee_sink_after == fee_sink_before + fee_atoms`; sequence monotonicity `seq_after == seq_before + 1`; single-use channel non-reuse `prev_spk_hash != next_spk_hash`; LMS OTS slot bounds `slot_a < 32`, `slot_b < 32` |
| Soundness Policy & Regime | `SoundnessReleasePolicy::production_default()`, `JohnsonBound` (`theorem_backed: true`, `soundness_gate_passed: true`) |
| Soundness Bits | Interactive RS IOP: `100.62` bits; Fiat-Shamir ROM + PoW: `113.92` bits; Composed Classical Merkle: `120.05` bits; Composed Quantum BHT Merkle: `81.33` bits |
| Pinned Verifying Key SHA-256 | `e3c02889b1fde2f2460b1431a1eb48e0bd6d83d7123015449983425e0e2c3ee1` (`27,761,837` bytes on disk; `246`-byte `TLWK\x01` key registered in `Registry`) |

### 2.3 Explicit Three-Layer Security Distinction

| Security Layer | Mechanism | What It Guarantees | What It Does **NOT** Guarantee |
|---|---|---|---|
| **1. Proof-System Soundness** | Transparent Spartan-WHIR SPARK (`ethereum/spartan-whir` + Plonky3 `p3-whir`, `JohnsonBound`, `r1_f6_4_p16`, `vk_sha256`-pinned `SHZW01` envelope) | Succinct cryptographic proof of the 8-SHA256 + conservation + monotonicity + domain/chain binding R1CS relation over KoalaBear (`113.92`-bit ROM+PoW, `120.05`-bit classical / `81.33`-bit BHT Merkle). | Does **not** verify RFC 8554 Winternitz hash chains inside the R1CS circuit; does **not** prove global off-chain market clearing outside the channel transition statement. |
| **2. Application Authorization** | Native pure-Rust `RFC 8554 LMS-SHA256-M32-H5` dual signatures + `QPVM-TAP-01` Taproot adjunct opening + single-use LMS OTS slot ledger inside `ZkWhirChannelSubprocessAdapter` & `OptimisticChannelFinalityEngine` | Post-quantum hash-based authorization of `qproof_transition_digest` by both registered LMS pubkeys, exact Taproot adjunct commitment binding, and replay prevention across OTS slots. | Enforced by TradeLayer consensus nodes, **not** by Bitcoin L1 Script. |
| **3. Bitcoin L1 Custody** | Classical BIP-340 / BIP-341 Taproot key-path 2-of-2 MuSig2 (`-acceptnonstdtxn=0`, `193–198 vB`, `68 B` witness) | Standard Bitcoin mempool relay and L1 UTXO spending enforcement between the two ephemeral channel keys. | **Bitcoin L1 Script does NOT verify WHIR proofs or LMS signatures (`l1ScriptPqVerified: false`).** Classical Taproot key-path remains vulnerable to a hypothetical cryptographically relevant quantum computer (CRQC) during active channel custody. |

---

## 3. Isolated Regtest Benchmark & Fail-Closed Qualification

Executed via `adapters/qproof-whir-bench/run_whir_regtest_benchmark.py` on isolated Bitcoin Core `/Satoshi:31.1.0/` regtest (`-acceptnonstdtxn=0 -listen=0 -connect=0`, `N = 10` consecutive Taproot 2-of-2 MuSig2 rollovers with identical synthetic balances `100,000,000 / 100,000,000` atoms Property 1 -> `99,311,500 / 100,686,500` + `2,000` fee sink = `200,000,000` conserved + 7-block withdrawal settlement). Full scrubbed receipt: [`fixtures/tl_qproof_whir_03_regtest_receipt.json`](../fixtures/tl_qproof_whir_03_regtest_receipt.json).

### 3.1 Mode Comparison (TradeLayer Computation Strictly Separated from Bitcoin Confirmation)

| Metric | Mode A: Native Qproof Optimistic (`code=3`, comparator) | Mode B: WHIR Synchronous (`code=4`) | Mode C: WHIR Optimistic (`code=4`) |
|---|---:|---:|---:|
| **Perceived Initial Ack p50 / p95 (ms)** | `34.58` / `64.36` | `4,656.47` / `6,463.13` | **`27.75` / `66.08`** (`167.8x` faster than sync) |
| **Total Time to Finality p50 / p95 (ms)** | `52.45` / `93.94` | `4,656.47` / `6,463.13` | `4,535.73` / `6,187.27` |
| **Co-Sign (MuSig2) p50 (ms)** | `33.63` | `25.57` | `26.56` |
| **LMS Proof Gen (2 sigs) p50 (ms)** | `47.51` | `53.36` | `66.69` |
| **WHIR R1CS Synth p50 (ms)** | `0.00` | `123.61` | `128.53` |
| **WHIR Proof Gen (pure CPU) p50 / p95 (ms)** | `0.00` / `0.00` | `4,243.61` / `4,977.51` | `4,106.78` / `4,766.82` |
| **Provisional Stage p50 (ms)** | `0.99` | `1.08` | `1.05` |
| **Proof Transport / IPC p50 (ms)** | `0.85` | `83.92` | `76.93` |
| **Registry Dispatch p50 (ms)** | `0.03` | `0.68` | `0.47` |
| **Native LMS + Taproot Verify p50 (ms)** | `3.87` | `4.18` | `3.83` |
| **WHIR Cryptographic Verify (warm VK) p50 / p95 (ms)** | `0.00` / `0.00` | `47.51` / `74.86` | `51.25` / `69.72` |
| **WHIR Verifier Subprocess IPC p50 (ms)** | `0.00` | `30.84` | `29.83` |
| **Settlement Commit p50 (ms)** | `0.42` | `0.43` | `0.51` |
| **Bitcoin Regtest Confirmation p50 / p95 (ms, separate)** | `27.49` / `42.74` | `32.48` / `71.51` | `53.26` / `67.01` |
| **Tx vsize / Witness bytes (p50)** | `198 vB` / `68 B` | `198 vB` / `68 B` | `198 vB` / `68 B` |
| **Proof Envelope Bytes (p50)** | `3,174 B` (`3,170 B` Qproof) | `1,025,838 B` (`1,022,656 B` `SHZW01`) | `1,025,406 B` (`1,022,224 B` `SHZW01`) |
| **Perceived Ack Throughput (TradeLayer-only, tx/s)** | `25.65` | `0.22` | **`27.93`** |
| **Finalized Throughput (TradeLayer-only, tx/s)** | `16.744` | `0.220` | `0.220` |
| **TradeLayer Rust Peak RSS (KiB)** | `6,052` | `20,748` | `20,336` |
| **Accounting Conservation Verified** | `200,000,000` atoms exact | `200,000,000` atoms exact | `200,000,000` atoms exact |

### 3.2 Regtest Fail-Closed & Replay Qualification Gates (7 / 7 PASS)

| Gate | Scenario Tested | Observed Outcome | State Root Preserved / Verified |
|---|---|---|:---:|
| **`W_REPLAY`** | Cold-process `tradelayer-pqsb-rollover` + cold `tl-whir-channel serve-verifier` replaying all 10 Mode C transitions | `10/10` finalized in `3,816.48 ms` wall; bit-exact `finalizedStateRoot = fac699d0bce853038a7c01b20ac1778c6f36b487abb1f1f669f6ccaffbae0ca3` | PASS |
| **`W1`** | Missing WHIR proof: withdrawal attempted while `Pending`, then height advanced past expiry | Withdrawal blocked (`ProvisionalValueLocked`), transition marked `Expired`, `pendingCount == 0` | PASS (unchanged) |
| **`W2`** | 1-bit flip inside `SHZW01` Spartan-WHIR proof payload | Rejected (`ProofRejected("Verifier(InvalidProof)")`), status `Rejected` | PASS (unchanged) |
| **`W3`** | (a) Registered VK with wrong `chain_genesis_hash`; (b) Valid LMS sigs paired with swapped WHIR proof from another transition | Rejected (`TransitionIdentityMismatch` / `ProofRejected("Verifier(InvalidProof)")`) | PASS (unchanged) |
| **`W4`** | WHIR verifier disabled (`opt_set_whir_verifier_enabled(false)`) during finalization, then re-enabled | Rejected (`VerifierUnavailable`), stayed `Pending` (zero silent finality), then recovered cleanly to `Finalized` (`dc1ca960...`) | PASS |
| **`W5`** | Wrong version (`v2`), `MockZkVerifier`, `RecordedZkVerifier`, and LMS OTS slot reuse (`slot 2`) with valid WHIR proof | All 4 rejected (`VerifierVersionMismatch`, `NonAuthoritativeVerifier(MockOnly)`, `NonAuthoritativeVerifier(ReceiptReplayOnly)`, `OtsSlotAlreadyUsed(A, 2)`) | PASS (unchanged) |
| **`W6`** | Bitcoin Core full chain verification (`verifychain 4 0`) at height `198` | `true` | PASS |

---

## 4. Public Bitcoin Testnet4 End-to-End Demonstration & Two-Node Independent Replay

Executed on live public **Bitcoin Testnet4** (official genesis `00000000da84f2bafbbc53dee25a72ae507ff4914b867c565be350b0da8bf043`, synced Bitcoin Core `/Satoshi:31.1.0/`, `-acceptnonstdtxn=0`) using authorized test-only funds (`99,294` test-only sats from `8f9ce3863d474d998008edd66224c28b565e916cddefb83dc48cf7e35920fcb9:2`; `90,394` sats returned as change; **`2,600` test-only sats** total miner fees) after explicit human approval of the prepared 5-transaction package. Full scrubbed receipt: [`fixtures/tl_qproof_whir_03_testnet4_receipt.json`](../fixtures/tl_qproof_whir_03_testnet4_receipt.json).

### 4.1 Confirmed Public Bitcoin Testnet4 Transactions

- **Registered `ZkSystem::WhirChannel` Program ID:** `cc6717146fdbad87e3488610c5489886e061ae85376d5731e0813501e9c001b5` (`v1`, pinned `whir_vk_sha256 = e3c02889b1fde2f2460b1431a1eb48e0bd6d83d7123015449983425e0e2c3ee1`)
- **Participants:** Col A `tb1qt20y2qgrh4s9fnw2ymu6m0fz260rnnwygd8dfk`, Col B `tb1qv8y7kpgywpn79yh82kszqav3qrx2ny8x6pz8gh`
- **Channel Progression:** `C_0` (`tb1pxwj8cpqm0mnadu0mlnt56fvt7r5w4wee7j8qp3gj9y6rkjrz6p8qypxz3r`) -> `C_1` (`tb1pcz4qp9prrke85s0lmw0xhvq4lkl443ajgvll2p25h5tguj9l7cvq8zwvh3`) -> `C_2` (`tb1pqxe3tl67cedxgdkq4mm674k0xrfplsqkusvupejg0cvs45yl44fq08qaqy`)

| Step | Testnet4 TxID | Block Height | Block Hash | vsize / Fee | `OP_RETURN` Payload | WHIR `SHZW01` / Prove |
|---|---|---:|---|---:|---|---|
| 1. `funding_split` | [`a5b43382e5470f29...2657c8f7`](https://mempool.space/testnet4/tx/a5b43382e5470f29d6e08ce7efbe448e7522d38204e08f70d9f7a1eb2657c8f7) | `168,117` | `0000000000000000aa2fb0f7c8afd313a8253bf3ee19856d2cc221db7c751c72` | `161 vB` / `400 sats` | — (splits `6,000` / `2,500` / `90,394` change) | — |
| 2. `commit_a` | [`8eb8d0cd0c78ff38...58678da7`](https://mempool.space/testnet4/tx/8eb8d0cd0c78ff380242a6eb02a3852677583ec29fc870d6ec829b2558678da7) | `168,117` | `0000000000000000aa2fb0f7c8afd313a8253bf3ee19856d2cc221db7c751c72` | `150 vB` / `500 sats` | `tl41,1njchs,,0,,0` (`100M` atoms Prop 1) | — |
| 3. `commit_b` | [`0dc4d7e5229736ac...72484981`](https://mempool.space/testnet4/tx/0dc4d7e5229736acb8681164669d8dde504093571ba4ab132daa180872484981) | `168,117` | `0000000000000000aa2fb0f7c8afd313a8253bf3ee19856d2cc221db7c751c72` | `150 vB` / `500 sats` | `tl41,1njchs,,0,,0` (`100M` atoms Prop 1) | — |
| 4. `rollover_1` (`C_0→C_1`, seq 1) | [`24683d02581437cd...dea17c9f`](https://mempool.space/testnet4/tx/24683d02581437cd76dbcf1cf01e0f692d7c65206777cc3fa93126cfdea17c9f) | `168,123` | `000000002ac4634711c4b120a0cd4f3e76c42f6102f1a8e1c3ba7ac5bbd18d6e` | `193 vB` / `600 sats` | `tl~11,1,1:5cwg:-5do8:rs,qptap1:1ed9f01560a16f82e8c8110f7678202a8e01a8a4` | `1,024,080 B` / `2,490.63 ms` (`env_sha256: ad117dd0...264b3`) |
| 5. `rollover_2` (`C_1→C_2`, seq 2) | [`f1610d67c445b4e7...440089c6`](https://mempool.space/testnet4/tx/f1610d67c445b4e724a0ecf252d3980f5809a8561fec1464b07824a9440089c6) | `168,123` | `000000002ac4634711c4b120a0cd4f3e76c42f6102f1a8e1c3ba7ac5bbd18d6e` | `193 vB` / `600 sats` | `tl~11,2,1:-2klc:2jtk:rs,qptap1:384bdf77c59cfcd05fcfcfea90a0b62fc8b8052a` | `1,024,912 B` / `2,415.49 ms` (`env_sha256: 226fe1be...61dd85`) |

- **Public Bitcoin Testnet4 confirmation latency (strictly separate from TradeLayer compute):** Wave 1 (`funding_split`, `commit_a`, `commit_b`): `707.34 s` (confirmed in block `168,117`); Wave 2 (`rollover_1`, `rollover_2`): `2,365.25 s` (confirmed in block `168,123`).

### 4.2 Two-Node Independent Public-Chain Replay & State-Root Agreement

Two completely independent isolated TradeLayer node instances (`isolated_node_a` and `isolated_node_b`, each running a fresh `tradelayer-pqsb-rollover` process + fresh `tl-whir-channel serve-verifier` process) fetched every raw transaction and block header directly from the public Bitcoin Testnet4 full node, verified `getblock` inclusion at heights `168,117` and `168,123`, independently verified both Spartan-WHIR SPARK + RFC 8554 LMS + `QPVM-TAP-01` proofs against official Testnet4 genesis `00000000da84f2bafbbc53dee25a72ae507ff4914b867c565be350b0da8bf043`, and converged to **bit-for-bit identical commitments, balances, receipts, and state roots**:

| Checkpoint / Field | `isolated_node_a` | `isolated_node_b` | Exact Agreement |
|---|---|---|:---:|
| Pre-rollover state root (after `168,117` commits) | `b90d66b92046311bc6a8ca4a116dbc5e53987c8e0aae77d5959283768176bb2f` | `b90d66b92046311bc6a8ca4a116dbc5e53987c8e0aae77d5959283768176bb2f` | PASS |
| `rollover_1` `prior_state_commitment` | `cfe0d154c2523b91507e09ed1cfb925159072fa8b7ec9bd1aa7cabba55cb806c` | `cfe0d154c2523b91507e09ed1cfb925159072fa8b7ec9bd1aa7cabba55cb806c` | PASS |
| `rollover_1` `resulting_state_commitment` | `8d534a934bbee144d08ef18b1bc49e5d5ee22f73773eff53525bef1adab64d6c` | `8d534a934bbee144d08ef18b1bc49e5d5ee22f73773eff53525bef1adab64d6c` | PASS |
| `rollover_1` `auth_transition_commitment` | `0dac84fc4aeebed83af7db27604f7ae552e92f0aecf12e2212b3cf687ed17a13` | `0dac84fc4aeebed83af7db27604f7ae552e92f0aecf12e2212b3cf687ed17a13` | PASS |
| `rollover_1` `state_root_after` | `5d5147e2f4e840f25e5477fcc7dc552f4e5fde2ce1566ccf0f6514c2beb76d9b` | `5d5147e2f4e840f25e5477fcc7dc552f4e5fde2ce1566ccf0f6514c2beb76d9b` | PASS |
| `rollover_2` `prior_state_commitment` (= `rollover_1` resulting) | `8d534a934bbee144d08ef18b1bc49e5d5ee22f73773eff53525bef1adab64d6c` | `8d534a934bbee144d08ef18b1bc49e5d5ee22f73773eff53525bef1adab64d6c` | PASS |
| `rollover_2` `resulting_state_commitment` | `875f4e07244f51c7171d4812cd4cb60c46389d0f48cd2de2d7b3ff99419ad9d8` | `875f4e07244f51c7171d4812cd4cb60c46389d0f48cd2de2d7b3ff99419ad9d8` | PASS |
| `rollover_2` `auth_transition_commitment` | `5f1d2d3b4da40a8f0d9d1c31a71c955206fdd3b53546645b809a01cf31fd414b` | `5f1d2d3b4da40a8f0d9d1c31a71c955206fdd3b53546645b809a01cf31fd414b` | PASS |
| **Final `agreed_finalized_state_root` (height `168,123`)** | **`245c1f94537d7dbb5bf97f72d33b3806e9573e9bd42c2dde49e997635df35c89`** | **`245c1f94537d7dbb5bf97f72d33b3806e9573e9bd42c2dde49e997635df35c89`** | **PASS** |
| Final Channel Balances (`A` / `B` / `fee_sink` / conserved) | `100,130,000` / `99,868,000` / `2,000` / `200,000,000` | `100,130,000` / `99,868,000` / `2,000` / `200,000,000` | PASS |
| ZK Receipts / Spent LMS Slots | `2` / `4` | `2` / `4` | PASS |
| Pure-CPU WHIR Verify (`seq 1` / `seq 2`, warm VK) | `56.23 ms` / `58.29 ms` | `86.63 ms` / `65.47 ms` | — |
| Total Independent Replay Compute (incl. cold VK auth) | `4,536.56 ms` (`19,816 KiB` RSS) | `2,597.33 ms` (`19,852 KiB` RSS) | — |

---

## 5. Reproducible Verification Commands

```bash
# 1. Build pure-CPU Spartan-WHIR channel prover/verifier in SatsHedgeZero @ d51aee05
cargo +stable-x86_64-pc-windows-msvc test --release --no-default-features --lib tl_qproof_channel
cargo +stable-x86_64-pc-windows-msvc build --release --no-default-features --bin tl-whir-channel
tl-whir-channel self-test --profile r1_f6_4_p16

# 2. Verify TradeLayer-Rust supply-chain, clippy, unit/integration tests, and release binary
python scripts/check_rust_supply_chain.py
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --release \
  --test whir_channel_consensus_finality \
  --test qproof_verifier_optimistic_finality \
  --test zk_verify --test zk_node \
  --test qproof_channel_taproot_auth --test pqsb_channel_rollover
cargo build --locked --release --bin tradelayer-pqsb-rollover

# 3. Replay isolated regtest 3-mode benchmark & 7 fail-closed gates
python adapters/qproof-whir-bench/run_whir_regtest_benchmark.py

# 4. Prepare (zero broadcast) and replay Testnet4 E2E
python adapters/qproof-whir-bench/run_testnet4_whir_e2e.py --prepare-only
```
