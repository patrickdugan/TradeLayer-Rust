# Live 1,000-Block Isolated Signet E2E Report: TradeLayer Clearing, Liquidations, 6-Proof Pure-CPU WHIR EspressoVM Custody & UTXO-Ref Lean 4 Formalization

> **Evidence & Qualification Boundaries (Read First):**
> - **Network scope:** All live blockchain transactions and PoW blocks in this report executed on an **isolated local BIP-325 challenge-51 Signet** (`bitcoind /Satoshi:31.1.0/`, `-chain=signet -signetchallenge=51 -acceptnonstdtxn=0 -networkactive=0 -connect=0`, zero external peers, zero public broadcasts, zero live funds). **Public Bitcoin Testnet4 was not executed** (`public_testnet4_executed = false`, `allow_public_broadcast = false`); Testnet4 coverage is strictly limited to offline verifier configuration and single-header BIP94 genesis PoW compatibility (`00000000da84f2ba...`).
> - **Custody enforcement boundary:** Withdrawal release is **off-chain proof-gated custody** (`offchain-6proof-whir-gated-espresso-signer-quorum`), **not** Bitcoin L1 script-enforced proof verification (`bitcoin_l1_script_enforced_proof_verification = false`). No DLCs or adaptor signatures are used (`dlc_or_adaptor_signatures_used = false`).
> - **Qualification flags:** Every qualification flag (`production_qualified`, `public_testnet4_qualified`, `mainnet_funded_verdict_binding`, `bitcoin_enforced_proof_verification`, `full_economic_transition_proved`, and all EspressoVM/SHZ release flags) remains strictly **`false`**.

## 1. Executive Summary & Artifacts

This campaign exercises the full TradeLayer + EspressoVM + UTXO-Ref protocol lifecycle end to end across **1,000 real BIP-325 Signet PoW blocks** and **1,000 deterministic random-walk oracle blocks**, pairing the zero-dependency Rust `EconomicState` clearing engine (`ConservingV1`, `ConservingMarkBasisV1`, `ConservingFundingV1`, `ConservingLiquidationV1`, `ConservingOracleBackstopV1`) with all **6 pure-CPU Spartan-WHIR proofs** (`0 MiB` GPU VRAM), **3 independent EspressoVM signer processes** (`guardian0`, `guardian1`, `pqsb`), live standard-relay Bitcoin Core mempool settlement (`testmempoolaccept = true` -> `sendrawtransaction` -> `generatetoaddress`), wallet-disabled `verifychain 4 0` verification across all **1,356** blocks, cross-repository `UTXO-Ref` V3 JS verification, **6 real bugs discovered and fixed** (`1` in `TradeLayer-Rust` + `5` in `UTXO-Ref`), and **3 new Lean 4 (`v4.35.0`, zero Mathlib, zero `sorry`) formalization modules** in `UTXO-Ref`.

| Artifact | Path / Commit | Size / Status |
| --- | --- | --- |
| Live E2E Harness | [`adapters/pqsb-rollover-regtest/testnet_1000block_whir_liquidation_e2e.py`](../adapters/pqsb-rollover-regtest/testnet_1000block_whir_liquidation_e2e.py) | Executable on Bitcoin Core 31.1 + CPU WHIR |
| Live E2E JSON Receipt | [`fixtures/testnet_1000block_whir_liquidation_report.json`](../fixtures/testnet_1000block_whir_liquidation_report.json) | 91,923 B (`status: "PASS"`) |
| Offline V3 Public/Witness Bundle | [`fixtures/testnet_1000block_whir_liquidation_bundle.json`](../fixtures/testnet_1000block_whir_liquidation_bundle.json) | 12,447 B (all 5 V3 circuits + 12 bridges) |
| Offline Receipt Verification Test | [`adapters/pqsb-espresso-bridge/test_testnet_1000block_whir_liquidation_receipt.py`](../adapters/pqsb-espresso-bridge/test_testnet_1000block_whir_liquidation_receipt.py) | PASS (all invariants + zero host-path leaks) |
| Rust 1,000-Block Campaign & Tests | [`src/whir_state_oracle_settlement.rs`](../src/whir_state_oracle_settlement.rs), [`tests/whir_thousand_block_liquidation_campaign.rs`](../tests/whir_thousand_block_liquidation_campaign.rs) | 2/2 PASS (long + short liquidation seeds) |
| UTXO-Ref Bugfixes & Lean 4 Formalization | `patrickdugan/UTXO-Ref` PR #16 (`research/tl-espresso-01` @ `9aa9a2c66d5087fe2939a5b54ca25ee2e1a699e0`) | 4/4 GitHub Actions CI green (`Lean protocol safety` + `UTXORef pilot suites` + LN Markets suites) |

---

## 2. Phase 1 — 1,000-Block Random-Walk Oracle (`0.01%..0.10%/block`), 10-Trade & 100-Trade Cohorts, and Live Liquidations

Executed directly on the canonical zero-dependency Rust `tradelayer_core::economic::EconomicState` clearing engine (`run_thousand_block_clearing_campaign`, release build completed both 1,000-block runs in **26.81 s**):

- **Price oracle discipline:** Unbiased SplitMix64 random walk moving strictly between **`0.01%` and `0.10%` (`1.00..10.00 bps`)** on every block for **1,000 consecutive blocks**, starting at `$1,000.0000` (`10,000,000` at `1e4` scale).
- **Trade cohorts:**
  - **Cohort A (`10` distinct matched perpetual trades):** Executed across blocks `1..25` with bilateral matching, fee assessment (`tally::calculate_match_fees`), and margin accounting.
  - **Leveraged Liquidation Cohort (`dave` long & `erin` short):** Both participants open 1-contract leveraged positions at block 1 alongside maker `carol` maintaining resting liquidation quotes (`±60 bps` spread, refreshed when drift reaches `25 bps`, strictly inside the `150 bps` liquidation guard).
  - **Cohort B (`100` distinct matched perpetual trades):** Executed across blocks `26..900` with continuous mark-to-market (`1,001` mark epochs) and periodic funding (`41` funding epochs).
  - **Total matched receipts:** **`114`** per 1,000-block run (`10` Cohort A + `100` Cohort B + liquidation setup/closeout fills).

| Metric | Primary Long-Liquidation Run (`0x544c313030300012`) | Secondary Short-Liquidation Run (`0x544c313030300002`) |
| --- | --- | --- |
| Oracle blocks | `1,000` (`479` up / `521` down) | `1,000` |
| Observed per-block step bounds | **`1.00..10.00 bps`** (`[100..1000]` bps×100) | **`1.00..9.99 bps`** (`[100..999]` bps×100) |
| Price trajectory (`start -> [min..max] -> end`) | `$1,000.0000 -> [$948.5005..$1,001.4003] -> $960.0292` | `$1,000.0000 -> [$996.3940..$1,041.3724] -> $1,029.5375` |
| Cohort A / Cohort B / Total matched trades | `10` / `100` / **`114`** | `10` / `100` / **`114`** |
| Funding epochs / Mark epochs settled | `41` / `1,001` | `41` / `1,001` |
| Live liquidation event | **`dave` (`+1`, `Closed` at height `875`)**: margin `2,441,499,099 < 2,500,000,000`, fee `47,414,896`, maker rebate `23,707,448`, collected loss `410,320,000`, unfunded `0` | **`erin` (`-1`, `Closed` at height `832`)**: margin `2,424,570,614 < 2,500,000,000`, fee `52,344,386`, maker rebate `26,172,193`, collected loss `624,380,000`, unfunded `0` |
| End-of-campaign state | `0` open positions, `0` locked margin, `0` resting orders, `0` unfunded loss | `0` open positions, `0` locked margin, `0` resting orders, `0` unfunded loss |
| Exact `u128` conservation checked | **`1,000 / 1,000` blocks** | **`1,000 / 1,000` blocks** |
| Midpoint & Final `TLEC` snapshot roundtrip | `fd5175500ba49791...` / `f701016fce8e3d09...` | `4550f7264f4bf2eb...` |
| `oracleSeriesSha256` | `59978cc479b4bb480210909896a82a9d59f22859fd46be8409ffabf67f4bd7e8` | — |

### `EconomicState` Atomic Fault-Injection & Backstop Drills (Primary Run)

| Drill | Verified Behavior |
| --- | --- |
| Duplicate `txid` replay | Rejected atomically; exact `TLEC` state unchanged (`duplicateTxidRejectedAtomically = true`) |
| Insufficient margin order | Rejected atomically; balances and open orders unchanged (`insufficientMarginRejectedAtomically = true`) |
| Out-of-guard liquidation price | Halted fail-closed by `ConservingLiquidationV1` guard band (`outOfGuardLiquidationHalted = true`) |
| Distressed shortfall insurance backstop | `ConservingOracleBackstopV1` covered **`2,780,119,000` atoms** with `0` unfunded loss |

---

## 3. Phase 2 — 1,000 Real BIP-325 Signet PoW Blocks & On-Chain `OP_RETURN` Milestone Anchors

On live isolated Bitcoin Core `/Satoshi:31.1.0/` (`-chain=signet -signetchallenge=51 -acceptnonstdtxn=0 -networkactive=0 -connect=0`, genesis `00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6`), **1,000 real Signet PoW blocks** (`height 110 -> 1110`, start block `0000025a13db28e4...`, end block `0000011fd737a596...`) anchored the 1,000-block oracle campaign 1-to-1 with 6 standard-relay 0-sat `OP_RETURN` commitment transactions verified directly via Bitcoin Core RPC:

| Milestone | Oracle Step | Signet Height | Block Hash | Anchor `txid` | Commitment SHA-256 |
| --- | ---: | ---: | --- | --- | --- |
| `oracle_start` | 1 | 111 | `00000017a34b45e9...` | `27758742b0993a8d...` | `59978cc479b4bb48...` |
| `cohort_10_complete` | 25 | 135 | `0000012f70497ddb...` | `9012951e0bb29cc3...` | `f2081a2402b72119...` |
| `liquidation_event` | 490 | 600 | `000002d60dadc421...` | `1d4a5b09b2f10437...` | `80c5439f28f025d6...` |
| `midpoint_tlec_500` | 500 | 610 | `00000356b2b652ca...` | `5c377e116f381728...` | `fd5175500ba49791...` |
| `cohort_100_complete` | 900 | 1010 | `000000934c31055e...` | `7ca3a00e141551fb...` | `13d9eefc2b8b02cc...` |
| `oracle_end_1000` | 1000 | 1110 | `0000011fd737a596...` | `21e6721fa8965e2b...` | `f701016fce8e3d09...` |

---

## 4. Phase 3–6 — Full 6-Proof Pure-CPU Spartan-WHIR Vaults in EspressoVM, Mempool Relay & Chain Verification

After the 1,000-block epoch, the harness funded a live SegWit PQSB (`p2wsh_tags`, `990,000` sats) + 2-of-2 CSV=7 Guardian (`10,000` sats) vault at height **`1346`** (`000001fd16f42541...`), issued 3-depositor TL-BTC receipts (`Alice 400k`, `Bob 400k`, `Carol 190k`), executed the real `EconomicState` clearing sweep checkpoint block at height **`1353`** (`0000013fa6332df1...`, `freshness_delta = 2` at live tip **`1355`**), and proved all **6 pure-CPU Spartan-WHIR circuits** in **205.08 s** total (`0 MiB` GPU VRAM, `r1_f6_4_p16`, `JohnsonBound`, `--strict-interactive`, `16/16` parser controls):

| Circuit | Relation ID | Constraints | Proof Size | Interactive / Classical Bits | Pinned VK SHA-256 | Parser Controls |
| --- | --- | ---: | ---: | ---: | --- | ---: |
| `espresso` | `shz/espresso-release-pqgc05/v1` | — | — | `116` classical | `ee146cd80b0ec03b78ecbcbb0c86dfcfcb524f65507dbc104b7f5a4e5d9eb39a` | `16/16` |
| `oracle_top` | `tl/oracle-ed25519-top/v2` | `1,831,809` | `1,448,443 B` | `100.17` / `119.78` | `7386109450732486866a09fc0eb2da434db5e68dcb8f7282c387c168978294e6` | `16/16` |
| `oracle_bot` | `tl/oracle-ed25519-bot/v2` | `1,488,209` | `1,447,803 B` | `100.17` / `119.78` | `08da03051d1982edde7df1bdd61f894594fa12a7473325ad047014df1980b1b5` | `16/16` |
| `chain_freshness` | `tl/chain-freshness/v2` | `1,545,477` | `1,390,892 B` | `100.36` / `119.78` | `7f0b94a72ade96e44afabe251752ac0df12cef496686c1ff5590923388e7fbd2` | `16/16` |
| `clearing_inclusion` | `tl/clearing-inclusion/v3` | `2,032,420` | `1,393,263 B` | `100.36` / `119.78` | `701bfdba724c54f1184c73acf235e49f91eba823ed8e3a6ad378bcd246d95e46` | `16/16` |
| `clearing_settlement` | `tl/clearing-settlement/v3` | `2,047,057` | `1,394,072 B` | `100.36` / `119.78` | `cc48cbe938cafd7474d7c6140db9a012e0262b0058b85cdc03ffe9bfaef841f4` | `16/16` |

### 3-Signer EspressoVM Quorum, Standard Mempool Settlement & Independent Verifiers

- **3 independent OS signer processes (`guardian0`, `guardian1`, `pqsb`):** Unanimous on `unsigned_sha256` (`466c96df5d3371af...`), `fingerprint` (`65c1c4ec609595de...`), and `whir_record_sha256` (`93b1a38a672d6e47...`), while holding three distinct per-role `policy_sha256` digests (`31567b79...`, `3a698562...`, `be1afad3...`) and executing `releases = 1` each.
- **Standard-relay Bitcoin Core settlement (`-acceptnonstdtxn=0`):**
  - `txid`: `0eee552524b010d7757f5f60538aae3036168a9f9ed7c25a27bfa395e2ea3d40` (`wtxid`: `4ad4ca89ba47a673d3b83cc777f35f334f1473fd9206db53f730f3cbfd2a6b24`)
  - `testmempoolaccept = true`, `vsize = 1,363 vB`, `fee = 2,500 sats`, mined via `mempool_generatetoaddress` into block **`1356`** (`000002b92b81ef61f9df5bfe9a43492b29ee21145aacad344e657754e451c6d4`) with exact byte equality (`signed_sha256 = 64288b1af9a566c2...`).
  - Outputs verified on chain: `[595,000 sat Winner Alice, 0 sat push-only OP_RETURN PUSH32 <redemption_event_v2>, 402,500 sat residual PQSB vault >= 395,000 remaining supply]` (`protocol_fee_sink = 20,000` atoms).
- **Wallet-disabled `verifychain 4 0` verification:** Restarted `bitcoind` with `-disablewallet=1`; verified all **`1,356`** real Signet PoW blocks in **`313.0 ms`** (`verifychain_ok = true`, `marker_sats = 0`, `mempool_standard_relay = true`).
- **Cross-repository `UTXO-Ref` V3 JS verification (`verifyWhirClearingReportV3`):** Returned `ok: true`, `linkageChecksPassed: 12`, `winnerPaidSats: 595000`, `remainingSupplyAtoms: 395000`, `residualVaultSats: 402500`, `productionQualified: false` — authenticating all 6 WHIR proofs, 3-signer unanimity, `oracle_top[0..32]` genesis hash binding, and strict `false` qualification flags.

---

## 5. Technical Resiliency Suite Results

| Layer | Resiliency Test | Result |
| --- | --- | --- |
| Bitcoin Core L1 | Live rival-fork same-height reorg (`invalidateblock` checkpoint, mine 3 rival blocks to tip `000000378eae07af...`, attempt 3-signer release, restore canonical chain) | All 3 signers refused (`general blocks off active chain`), `0` journal mutations, canonical tip restored |
| Bitcoin Core L1 | BIP-62 High-S guardian signature malleation submitted to live `testmempoolaccept` | Rejected: `mempool-script-verify-flag-failed (Non-canonical signature: S value is unnecessarily high)` |
| Bitcoin Core L1 | BIP-113 MTP locktime finality check (`locktime == mediantime`) | Refused fail-closed (`bip113_mtp_nonfinal_refused = true`) |
| EspressoVM Quorum | **48 V3 refusal controls** (missing/forged/duplicate oracle votes, corrupt/swapped/missing proofs across all 6 circuits, tampered outputs/locktime/marker, VK/binary/policy divergence, moved tip, stale `delta = 7`) | **48 / 48 refused** with `0` signer releases and `0` byte changes across all 5 journals |
| EspressoVM Journal & OTS | Post-reserve mid-solve crash (`reserve_before_solve` -> attempted direct relay promotion & second reserve) | Permanently locked; both direct relay promotion and second reservation rejected (`OtsViolationError`) |
| EspressoVM Journal | Confirmed -> reorg stickiness -> exact-bytes re-confirm -> reorg -> mutated-bytes confirm | Exact re-confirm idempotent; mutated confirm raises `PermissionError` and enters terminal `QUARANTINED` |
| EspressoVM Quorum | Live post-sign exact replay across all 3 signers | All 3 signers refused (`already reserved`, `releases = 0`), journals identical |

---

## 6. Real Bugs Found & Fixed (Across `TradeLayer-Rust` and `UTXO-Ref`)

| ID | Repository & Location | Root Cause | Fix & Verification |
| --- | --- | --- | --- |
| **TL-1** | `TradeLayer-Rust` [`src/economic.rs`](../src/economic.rs) (`commit_block_with_audit`) | Under `AuditPolicy::Periodic(K)`, four full-history replay checks (`verify_funding`, `verify_marks`, `verify_liquidations`, `verify_system_epochs`) executed unconditionally outside `if delta.is_none()`, turning periodic 1,000-block execution into $O(N^2)$ full-history replays on every block. | Gated those four full-history audits inside `if delta.is_none()`, preserving full verification on every periodic boundary, under `EveryBlock`, and on `verify()`/`snapshot_bytes()`/`from_snapshot_bytes()`. Verified by all 10 differential tests in `tests/economic_audit_policy.rs` and `tests/whir_thousand_block_liquidation_campaign.rs`. |
| **TL-2** *(documented finding)* | `TradeLayer-Rust` [`src/economic_audit_impl.rs`](../src/economic_audit_impl.rs) | `audit_eligible()` returns `false` whenever `config.insurance.is_some()` or `self.replaying_contract_history` is set, causing $O(N^2)$/$O(N^3)$ full-history re-audits on long histories. | Left untouched to avoid altering existing insurance/contract-replay audit guarantees; documented transparently. Main 1,000-block walk runs under `Periodic(512)` while `ConservingOracleBackstopV1` executes in its dedicated distressed closeout drill. |
| **UTXOREF-E1** | `UTXO-Ref` `utxoref_v2_espresso_accounting.js` | `prepareWithdrawalEpoch` did not reject duplicate `fundingOutpoints` (double-counting `fundingTotal`) or lock outpoints across concurrently prepared epochs, and `authorized` did not re-check `activeOutpoints`. | Added deduplication, exclusive `lockedOutpoints` binding, and active-outpoint re-verification; proved in Lean 4 (`prepareEpoch_rejects_duplicate_funding`, `prepareEpoch_rejects_concurrent_lock`). |
| **UTXOREF-E2** | `UTXO-Ref` `utxoref_v2_espresso_accounting.js` | `transitionEpochState(..., 'rejected')` did not release `pendingWithdrawals` or `lockedOutpoints`, permanently trapping user collateral. | Atomic release of debits and outpoint locks on rejection; proved in Lean 4 (`rejectEpoch_preserves_conserves`). |
| **UTXOREF-E3** | `UTXO-Ref` `utxoref_v2_espresso_accounting.js` | `confirmAndReconcileEpoch` after `reorg_pending` silently overwrote `confirmedTxid` on a conflicting `txid`. | Conflicting post-reorg `txid` now transitions fail-closed to `quarantined`; proved in Lean 4 (`confirmAfterReorg_conflict_quarantines`). |
| **UTXOREF-E4** | `UTXO-Ref` `utxoref_v2_espresso_accounting.js` | `bitcoin-testnet4` namespaces were assigned asset symbol `rBTC-SIGNET-SAT`. | Corrected to `rBTC-TESTNET4-SAT`; proved in Lean 4 (`testnet4_asset_symbol_distinct_from_signet`). |
| **UTXOREF-W1** | `UTXO-Ref` `utxoref_v2_whir_verifier.js` | `verifyWhirClearingReportV3` verified the 5 V3 circuits but omitted the 6th proof (`shz/espresso-release-pqgc05/v1` under `ESPRESSO_RELEASE_VK_PIN`), 3-signer unanimity (`unsigned_sha256`, `fingerprint`, distinct `policy_sha256`), `oracle_top[0..32]` genesis hash binding, and `interactive_union_bound_bits >= 96`. | Hardened `verifyWhirClearingReportV3` to enforce all 6 proofs, 3-signer unanimity, genesis binding, and >=96-bit soundness; proved in Lean 4 (`verifyClearingReportV3_sound`) and live-verified against this report. |

---

## 7. Lean 4 Formalization of Latest `UTXO-Ref`

Committed and verified green on `patrickdugan/UTXO-Ref` PR #16 (`research/tl-espresso-01` @ `9aa9a2c66d5087fe2939a5b54ca25ee2e1a699e0`, Lean `v4.35.0`, zero Mathlib, zero `sorry`, zero new custom axioms — `lake build`, `lake env leanchecker UTXORefFormal`, and GitHub Actions `Lean protocol safety` all PASS):

1. **`formal/UTXORefFormal/EspressoProfile.lean`:** Proves the 201-op Bitcoin consensus ceiling and 202-op naive inline multisig refusal (`verifyVaultManifest_rejects_over_201_ops`), standard relay bounds, honest qualification flags, unreserved-only reserve countability, duplicate-free vault sets, withdrawal epoch statement conservation (`verifyEpochStatement_sound`), distinct Testnet4 asset symbol, and unconditional refusal of Testnet4 public broadcast (`buildTestnet4Config_forbids_public_broadcast`).
2. **`formal/UTXORefFormal/EspressoAccounting.lean`:** Parametric over any finite participant count `n : Nat`; proves exact 3-way satoshi conservation across deposits, collateral reserve/release, bilateral transfers, epoch preparation, rejection rollback, first confirmation, and reorg/quarantine, culminating in inductive reachability (`every_reachable_namespace_conserves`).
3. **`formal/UTXORefFormal/WhirClearingV3.lean`:** Proves biconditional 12-bridge cross-proof linkage (`verifyCrossProofLinkageV3_iff`), full 6-proof + 3-signer unanimity + genesis binding soundness (`verifyClearingReportV3_sound`), sticky PQSB domain reservation permanence (`sticky_reservation_permanent`, `quarantined_is_terminal`), and write-ahead OTS uniqueness (`ots_unique_unsigned_tx`, `ots_reserved_before_solve_no_direct_relay`).
4. **`formal/UTXORefAxioms.lean` & `docs/FORMAL_SECURITY.md`:** Added two SHA-256 manifest/statement binding corollaries reusing only the existing `sha256_binding` axiom (still 2 axioms total across the entire repository) and explicitly documented all unproved assumptions (cryptographic soundness of Spartan-WHIR/PQSB, Bitcoin L1 script execution, SQLite WAL power-loss durability, and off-chain-vs-on-chain custody enforcement).
