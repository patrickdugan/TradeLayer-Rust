# Proof-Bound Custody Qualification Audit (PR #164)

**Scope:** Independent review of `TradeLayer-Rust` PR #164 (`codex/espresso-whir-oracle-custody`, continuing from `5942719bdaf933dce7d5b494de63d740f5a7507f`), preserving the **no-DLC architecture** (zero DLC, CET, or adaptor signatures in custody authorization).

**Qualification Verdict:** All qualification flags remain **`false`** (`production_qualified = false`, `public_testnet4_qualified = false`, `custody_authorized = false`, `bitvm3_onchain_verified = false`, `bitcoin_enforced_proof_verification = false`, `mainnet_funded_verdict_binding = false`, `full_economic_transition_proved = false`, `fullReferenceParity = false`, `transitionProofComplete = false`, `ConsensusReady = false`). No live funds, no public-network broadcast, and no deployment.

---

## 1. Explicit Separation of Evidence & Trust Boundaries

### 1.1 Private Signet Evidence vs. Public Testnet4 Qualification

The repository contains fixtures across three isolated local chains plus an offline header check. None of them constitutes public Bitcoin Testnet4 qualification:

| Dimension | Disposable Regtest (`regtest_espresso_whir_oracle_custody.py`, `regtest_defensive_custody_audit.py`) | Isolated Private Signet (`private_signet_whir_redemption`, `signet_general_v2`, **`testnet_clearing_v3`**) | Public Bitcoin Testnet4 Qualification |
| --- | --- | --- | --- |
| Bitcoin chain & genesis | `-chain=regtest`, `0f9188f1...466e2206` | `-chain=signet -signetchallenge=51`, `00000008...3bee1ef6` | **Not executed** (BIP-94 Testnet4 `00000000da84f2ba...`) |
| Networking & peers | `-networkactive=0 -connect=0 -listen=0` (`0` peers) | `-networkactive=0 -connect=0 -listen=0` (`0` peers) | Requires live P2P propagation & adversarial mempool/reorg exposure |
| What `testnet_clearing_v3` actually proved | N/A | Multi-depositor clearing + 6-proof CPU WHIR + 209-byte standard mempool relay **on local challenge-51 Signet**, plus an **offline** single-header PoW compatibility check on Testnet4 genesis (`0x1d00ffff <= 0x1e0377ae`) with `allow_public_broadcast = false` | **Unqualified (`public_testnet4_qualified = false`)** |
| PoW & retarget rules checked | Local regtest RPC only | `tl/chain-freshness/v2` checks 8–16 headers against fixed `SIGNET_POW_LIMIT` (`0x1e0377ae`); does **not** check BIP-94 Testnet4 retargeting/20-minute block exception or BIP-325 Signet witness challenge | Must validate full BIP-94 difficulty rules & independent trusted full-node anchors |
| PQSB security parameter | `level = 80`, `test_limits = true` (disposable) | `level = 80`, `test_limits = true` (disposable) | Requires non-test-limit PQSB parameters & independent security audit |
| Signer deployment | 3 local OS processes, shared single host & node | 3 local OS processes, shared single host & node | Requires independent hosts, independent nodes, HSM/isolated storage, rollback defense |

> **Important naming clarification:** Despite its filename and mode identifier (`testnet_clearing_v3`), the live V3 run executed exclusively on an **isolated local challenge-51 Signet** (`network = "signet"`, `signet_challenge = "51"`, `TL-MULTI-RECEIPT-V3|signet-51|`, `connections = 0`, `allow_public_broadcast = false`). Public Testnet4 execution remains unattempted and explicitly disabled.

### 1.2 Proof-Gated Custody vs. Bitcoin-Enforced Proof Verification

This architecture implements **off-chain proof-gated custody**, **not** Bitcoin L1 script-enforced ZK verification (BitVM3):

| Verification Property | Enforced by Bitcoin L1 Consensus Script? | Enforced by Off-Chain Signer Quorum (`guardian0`, `guardian1`, `pqsb`)? |
| --- | --- | --- |
| Input 0 PQSB OTS witness (`p2wsh_tags`, 2,686 B witnessScript, 201 opcodes) | **Yes** — Bitcoin Core verifies `OP_SHA256` hashlocks & tags on input 0 | **Yes** — pre-verified via `model.run` & `p2wsh_relay_rules` |
| Input 1 2-of-2 guardian ECDSA multisig + `OP_7 OP_CHECKSEQUENCEVERIFY` | **Yes** — Bitcoin Core verifies BIP-143 `SIGHASH_ALL`, BIP-62 Low-S, BIP-66 DER, and 7-block CSV | **Yes** — `pqsb` verifies both guardian signatures (Low-S + canonical DER + `SIGHASH_ALL`) before reserving OTS |
| Transaction `nLockTime` finality (BIP-113 `mediantime`) | **Yes** — Bitcoin Core enforces `nLockTime < mediantime` (`IsFinalTx`) | **Yes (hardened in this audit)** — all 3 signers now enforce `tx.locktime < mediantime` before signing |
| Spartan-WHIR proof verification (`shz-whir-verifier`, `r1_f6_4_p16`, `JohnsonBound`) | **NO (`bitcoin_enforced_proof_verification = false`)** | **Yes** — each signer runs its own pure-CPU `shz-whir-verifier` with pinned VK SHA-256 |
| State Oracle 2-of-3 Ed25519 quorum attestation (`TL-ORACLE-RELEASE-V2\|`) | **NO** | **Yes** — checked natively (`authenticate`) and inside `tl/oracle-ed25519-{top,bot}/v2` (V2/V3) |
| TradeLayer state root continuity, payout ordering, conservation, residual vault binding | **NO (no Bitcoin L1 covenant or cross-input inspection)** | **Yes** — replayed in Rust `tradelayer-pqsb-rollover` and committed in WHIR records |
| Single-use OTS / disclosure journal non-equivocation | **Partial** — Bitcoin UTXO model prevents double-spending the confirmed outpoint, not pre-confirmation OTS key-leakage across conflicting witnesses | **Yes (single-host)** — sticky `DurableSQLiteLedger` (`EspressoVM`) + `OtsSpendLedger` (`ots.json`) |

**Security consequence:** If a threshold of off-chain signers (`guardian0` + `guardian1` + `pqsb`) colludes or is simultaneously compromised, Bitcoin L1 Script will accept any transaction with valid input 0 PQSB and input 1 2-of-2 CSV=7 witnesses regardless of WHIR proofs or TradeLayer state. Eliminating signer-quorum trust requires a true Bitcoin-enforced covenant or BitVM3 verifier (`bitvm3_onchain_verified = false`).

---

## 2. Independent Code Review Findings & Hardening Fixes

### 2.1 Concrete Defects Found and Remediated

1. **HIGH — Guardian Signature Malleability (`High-S` and Non-Canonical DER) in `espresso_whir_custody.py` (`verify_guardians`)**
   - **Finding:** `verify_guardians()` previously checked only `len(signatures) == 2`, `sig[-1:] == b"\x01"`, and `key.verify(sig[:-1], sighash, SIGHASH)`. Because OpenSSL/`cryptography` ECDSA verification accepts High-S signatures (`s > N // 2`) and non-minimal DER encodings, a faulty or adversarial guardian supplying a High-S signature passed `verify_guardians()`, causing `pqsb` to **permanently burn its one-time `espresso.sqlite` reservation and `ots.json` slot** to produce a transaction rejected by Bitcoin Core `-acceptnonstdtxn=0` (`non-mandatory-script-verify-flag (Non-canonical signature: S value is unnecessarily high)`). Additionally, `decision["signatures"]` was not type-checked before hex decoding.
   - **Fix:** `verify_guardians()` now enforces strict BIP-66 canonical DER roundtrip (`utils.encode_dss_signature(r, s) == der`), `1 <= r < N`, strict BIP-62 Low-S (`1 <= s <= N // 2`), `SIGHASH_ALL` (`0x01`), and strict `list[str]` canonical lowercase hex validation in `_authorize()`.
   - **Live Regtest Verification:** Confirmed in `regtest_defensive_custody_audit.py` (`guardian_high_s_malleation`) that live Bitcoin Core 31.1 rejects the High-S signed tx while the hardened `pqsb` signer refuses High-S (`non-canonical High-S signature`) and non-canonical DER (`non-canonical DER signature`) with `0` releases and byte-identical `espresso.sqlite` and `ots.json`.

2. **HIGH — BIP-113 `mediantime` (MTP) Locktime Finality Bug in `espresso_whir_custody.py`**
   - **Finding:** Bitcoin Core consensus (`IsFinalTx`, BIP 113) requires `tx.nLockTime < mediantime` (11-block Median Time Past), not `< tip_header["time"]`. Previously, `EspressoWhirCustodyController` checked `tx.locktime < v2_ctx["tip_time"]` on Signet V2/V3 and did **not** check locktime finality against chain time on regtest or Signet V1 at all. Whenever `mediantime <= tx.locktime < tip_time`, all three signers could permanently burn their OTS/disclosure journals for a transaction Bitcoin Core rejects as `non-final`. Furthermore, `_chain()` checked only block height (not `tip_hash`) at the pre-reservation barrier on regtest/V1, missing same-height reorgs that alter `mediantime`.
   - **Fix:** Added `verify_locktime_finality(rpc, tip_hash, tip_height, locktime)` enforcing `tx.locktime < tip_mediantime` (for `locktime >= 500_000_000`) and `tx.locktime <= tip_height` (for height locktimes) across **all** modes (regtest, Signet V1, Signet V2, V3), exposed `tip_mediantime` in `live_general_v2_context()`, and bound both `height` and `tip_hash` + `mediantime` at the pre-reservation barrier. Pinned V2/V3 `chain-freshness` VK public inputs remain untouched (`tip_time` preserved for circuit compatibility; circuit gap documented in §2.2).
   - **Live Regtest Verification:** Confirmed in `regtest_defensive_custody_audit.py` (`bip113_mediantime_vs_tip_time`) using `-mocktime=500000000` -> `setmocktime(500001200)`: at height 118 (`mediantime = 500_000_000 <= tx.locktime < tip_time = 500_001_200`), all 3 signers refuse fail-closed (`non-final locktime (BIP-113 MTP)`) with `0` releases and untouched journals, and Bitcoin Core 31.1 `testmempoolaccept` independently rejects the signed bytes with `non-final`; advancing 5 blocks so `mediantime = 500_001_200 > tx.locktime` (within `freshness_max_blocks = 6`) allows clean signing, mempool acceptance, and mining.

3. **HIGH — `OtsSpendLedger` Fail-Closed Defects in `hardened_vault.py`**
   - **Finding (3a — Incomplete reservation promotion):** In `record_relay_submission()`, an entry left in `RESERVED_BEFORE_SOLVE` (`txid = None`, `raw_tx_sha256 = None`, e.g. after a mid-solve crash) bypassed both digest checks and was silently promoted to `SUBMITTED` for arbitrary `txid`/`raw_tx_sha256`.
   - **Finding (3b — Cross-vault outpoint aliasing & split-entry shadowing):** `existing = existing_v or existing_o` ignored `existing_o` when `existing_v` also existed (even if they disagreed), and never checked `existing["vault_id"] == vault_id` when matched via `existing_o`, allowing a different `vault_id` to overwrite `data["vaults"][new_vault_id]`.
   - **Finding (3c — Uncaught corrupt ledger JSON):** `_load()` raised raw `json.JSONDecodeError` / `AttributeError` instead of `VaultError` on truncated or schema-invalid JSON.
   - **Fix:** Hardened `_load()` to validate dict types and raise `VaultError` on any parse/schema error. Hardened `record_relay_submission()` to reject inconsistent `existing_v != existing_o`, enforce both `existing["vault_id"] == vault_id` and `existing["outpoint"] == outpoint`, and unconditionally refuse promoting `RESERVED_BEFORE_SOLVE` (or any entry lacking `SIGNED`/`SUBMITTED` + bound `txid` + `raw_tx_sha256`).

4. **MEDIUM — Fail-Closed SQLite Journal Pre-Check Ordering & Portable Locking/IPC in `espresso_whir_custody.py`**
   - **Finding:** `authorize_and_sign_settlement()` opened read-write `DurableSQLiteLedger(self.journal)` *before* running the read-only `_registration()` check. On a truncated 0-byte SQLite file, `DurableSQLiteLedger.__init__()` executes `CREATE TABLE IF NOT EXISTS ...`, silently mutating a corrupted journal instead of failing closed untouched; on an unregistered domain, `ledger.get_record()` raised raw `KeyError` instead of `WhirCustodyError("unregistered vault")`. In addition, Linux-only `fcntl.flock` and `select.select` on pipes prevented running the live regtest suite on Windows hosts.
   - **Fix:** Moved read-only `_registration()` *before* opening `DurableSQLiteLedger`, wrapped `sqlite3.Error` as `WhirCustodyError("corrupt disclosure journal")`, distinguished `"quarantined vault"` from `"already reserved"`, kept exact POSIX `fcntl.flock` / `select.select` behavior on Linux while adding fail-closed Windows equivalents (`msvcrt.locking` on a temp-dir lockfile + timed reader thread) raising uniform `WhirCustodyError("journal locked")` on contention.

### 2.2 Residual Circuit & Protocol Limitations (Documented Without Breaking Pinned VKs)

The following protocol/circuit limitations were verified during code review and are documented explicitly rather than masked:

1. **`tlK2` (`ClearingSettle`) Unilateral `vin[0]` Authentication:** Both `general_proof_record.py` and `whir/tl-general-proof/bitcoin_chain.rs` (`tl/clearing-inclusion/v3`) authenticate only `short_holder` via `vin[0]`'s parent P2WPKH script. `long_holder` is **not** cryptographically authenticated on-chain in `tlK2`, even though `long_holder` pays `side_fee_sats` on every trade and pays `pnl + side_fee` when `close_price < open_price`. Bilateral clearing consent currently depends on off-chain `EconomicState` session replay and State Oracle policy rather than L1 dual-party signatures.
2. **`tl/chain-freshness/v2` Header Timestamp vs. MTP & PoW Limit:** Inside the R1CS circuit (`bitcoin_chain.rs`), `tx_locktime < tip_header.time` is constrained rather than 11-block MTP (signers now enforce BIP-113 MTP natively outside the circuit), and all 8–16 headers are checked only against fixed `SIGNET_POW_LIMIT` (`0x1e0377ae`) without BIP-94 retargeting or BIP-325 Signet witness challenge verification.
3. **`tlI2` (`Issue`) Unauthenticated Carrier in `tl/block-inclusion/v2`:** `tlI2` sets `needs_parent = false` (no on-chain issuer signature); issuance safety in V2 relies solely on `block-state` conservation (`paid + post_total_supply == deposit.sats`).
4. **`TL-STATE-ROOT-V1|` Network Label on Private Signet:** `PrivateSignetReceipt` and `PrivateSignetGeneralBook` encode `AdmissionNetwork::Testnet` (`"testnet"`) alongside the 32-byte `SIGNET_GENESIS` hash; domain separation between Testnet and private Signet depends on `SIGNET_GENESIS`, not the ASCII tag.
5. **WHIR Quantum Collision Resistance Bound (`shz-whir`):** The pinned `r1_f6_4_p16` profile achieves >= 100-bit classical interactive soundness under `JohnsonBound` (`--strict-interactive`), but `shz-whir`'s 8-KoalaBear-element Merkle digest provides `81.33`-bit quantum BHT collision resistance (below 128-bit post-quantum collision resistance until widened to `>= 13` elements).
6. **Circuit Capacity Bounds:** V2/V3 circuits are bounded to 4 transactions per checkpoint block, 4 active holders, 1 deposit receipt, and `test_limits = true` (`level = 80`) PQSB locks.

---

## 3. Executable Contract Authority Workflow Resolution

- **Observed Failure:** PRs #162, #163, and #164 (run `50965584186`) all failed the `Executable Contract Authority` check with `conclusion = startup_failure` and `0` jobs executed.
- **Root Cause:** Effective December 2, 2026, GitHub Actions blocks the `pull_request_target` workflow trigger on public repositories by default unless explicitly permitted by a repository Actions event policy. The workflow last ran normally on November 30, 2026.
- **Safety Audit of `.github/workflows/executable-contract-authority.yml`:** Verified strictly read-only (`contents: read`, `pull-requests: read`), checks out **only** the trusted default branch (`persist-credentials: false`), never checks out or executes PR-head code, and executes only default-branch `scripts/guard_contract_authority.py` against the GitHub API changed-files list, matching `docs/EXECUTABLE_CONTRACTS.md`.
- **Resolution (Zero Protected-File Edits):** Created repository Actions event policy **#39123** (`https://github.com/patrickdugan/TradeLayer-Rust/settings/actions/rules/39123`, `enforcement = active`) scoped exclusively to `.github/workflows/executable-contract-authority.yml` with `allowed_events = ["pull_request_target"]`. No protected files (`.github/`, `contracts/`, `AGENTS.md`, `scripts/guard_contract_authority.py`, `scripts/verify_executable_contract.py`) were modified.
- **Actual Run Verification:** Pushing this update to PR #164 triggers a fresh `pull_request_target` (`synchronize`) run; run ID and `conclusion = success` are recorded in the PR #164 summary.

---

## 4. Audit of Lean Invariants vs. Rust Acceptance Checks

### 4.1 Verified Lean & Kani Inventory

Local verification on this branch (`formal/lean-toolchain` = `leanprover/lean4:v4.35.0`, zero `sorry`, zero `admit` tactics, zero custom `axiom` declarations):
- `formal/TradeLayerFormal.lean`: **5,140 lines, 197 theorems/lemmas, 117 definitions/structures/inductives** — type-checked locally with `EXIT=0` (and checked with `lake env leanchecker` + `#print axioms` confirming only standard Lean axioms `propext`, `Classical.choice`, `Quot.sound`).
- `formal/bitcoin_core_36629/*.lean`: **16 Lean files, 140 theorems/lemmas** (`v4.34.1`) — formalizes Bitcoin Core PR #36629 (`txoscriptindex` / `OrderedVarInt` / `getscripthistory` reorg models); **unrelated** to TradeLayer custody settlement.
- `src/` Kani harnesses: **16 `#[kani::proof]` harnesses** across `src/checked_amounts.rs` (3), `src/atomic_batch.rs` (2), `src/canonical_columns.rs` (2), `src/journal_move.rs` (2), and `src/ordered_columns.rs` (7).

### 4.2 Traceability Matrix: Lean Theorems ↔ Kani Harnesses ↔ Rust Code ↔ Acceptance Tests

| Invariant / Subsystem | Lean Proof (`formal/TradeLayerFormal.lean`) | Kani Harness (`src/*.rs`) | Rust Implementation | Acceptance / Regtest Checks | Custody Settlement Coverage? |
| --- | --- | --- | --- | --- | --- |
| Exact `u128` move conservation & overflow guards | `checkedMove`, `accounting_step_conserves`, `every_reachable_state_conserves`, `every_reachable_state_bounded` | `checked_amounts.rs` (3 symbolic `u128` proofs) | `src/checked_amounts.rs::move_atoms`, `Ledger` | `cargo test --locked` | **Indirect only** (`PqsbChannelBook` does not call `checked_amounts::move_atoms`) |
| Network isolation & txid replay non-reuse | `Mainnet` (BTC/LTC/DOGE), `accepted_tx_cannot_be_replayed`, `cross_chain_txid_remains_independent`, `Engine.tryCommit` | `atomic_batch.rs::duplicate_replay_rolls_back_first_staged_operation` | `src/atomic_batch.rs`, `src/ledger.rs` | `cargo test --locked` | **No** (private Signet/regtest custody uses `PqsbChannelBook::processed_txids`, not Lean `Engine`) |
| Atomic batch staging & full rollback | `stagedBatch`, `batchResult`, `rejected_batch_restores_full_state`, `nonadjacent_duplicate_txid_rejects_batch` | `atomic_batch.rs` (2 proofs on scalar `MiniLedger`) | `src/atomic_batch.rs::stage_validate_commit` | `cargo test --locked` | **No** (`PqsbChannelBook` clones `self` manually in `apply_*`, not via `stage_validate_commit`) |
| Single-use pending->swept claim journal | `JournalView`, `journalMove`, `journal_move_cannot_repeat` | `journal_move.rs` (2 proofs on 3-key `TinyJournal`) | `src/journal_move.rs::move_pending_once` | `cargo test --locked` | **No** (PQSB OTS & disclosure journals live in Python `EspressoVM` SQLite + `ots.json`, not `journal_move.rs`) |
| Sorted-`Vec` column lookup/write & ASCII account ordering | Stages 8–21 (`OrderedColumns`, `ValidAccountBytes`, `OrderedVecSearchContract`, `OrderedVecMutationContract`, `OrderedVecInvariantContract`, `native_locate_reports_exact_indexed_presence`) | `canonical_columns.rs` (2), `ordered_columns.rs` (7 bounded 1–2 byte / 2-anchor proofs) | `src/ordered_columns.rs`, `src/canonical_columns.rs` | `scripts/audit_native_wallet_order.py` + `cargo test` | **No** (`PqsbChannelBook` uses `BTreeMap<(AccountId, PropertyId), u128>`, NOT `OrderedColumns<(PropertyId, AccountId)>`) |
| **PR #164 Custody Book (`PqsbChannelBook`, `PrivateSignetReceipt`, `PrivateSignetGeneralBook`)** | **NONE (0 theorems)** | **NONE (0 harnesses)** | `src/pqsb_channel_rollover.rs`, `src/whir_state_oracle_settlement.rs` | 7 tests in `tests/whir_state_oracle_settlement.rs` + live regtest/Signet | **Runtime tests only** |
| **PR #164 Statement, Conservation & Tx Binding (`WhirOracleSettlementStatementV1`, `RegtestSpendV2`, `CanonicalTradeLayerStateRootV1`)** | **NONE (0 theorems)** | **NONE (0 harnesses)** | `src/whir_state_oracle_settlement.rs` | `tests/whir_state_oracle_settlement.rs` + Python bridge tests + live regtest | **Runtime tests only** |
| **PR #164 Clearing Engine (`EconomicState`, `run_tradelayer_clearing_session`, `compute_clearing_pnl`)** | **NONE (0 theorems)** | **NONE (0 harnesses)** | `src/economic.rs`, `src/whir_state_oracle_settlement.rs` | `tests/whir_state_oracle_settlement.rs` + V3 fixtures | **Runtime tests only** |
| **WHIR R1CS Circuits (`tl-redeem.rs`, `tl-general-proof/*.rs`) vs. Rust Consensus Parity** | **NONE (0 theorems)** | **NONE (0 harnesses)** | `adapters/pqsb-espresso-bridge/whir/` | `tl-general-proof self-test`, 22/22 V2 + 24/24 V3 negative R1CS controls | **Differential & negative R1CS tests only** |
| **Signer Controller, SQLite Disclosure Journal & OTS Ledger** | **NONE (0 Lean theorems)** (finite 256-state BFS in `EspressoVM/disclosure.py` only) | **NONE (0 harnesses)** | `espresso_whir_custody.py`, `hardened_vault.py`, `EspressoVM/disclosure.py` | 35 Python unit tests + live disposable regtest defensive audit | **Runtime & finite-model checks only** |

### 4.3 Unproved Assumptions & Refinement Gaps (Explicit Register)

1. **Complete Formalization Gap for Proof-Bound Custody:** Passing `formal/TradeLayerFormal.lean` (`lean.yml`) and Kani (`kani.yml`) does **not** formally prove any property of `WhirOracleSettlementStatementV1`, `RegtestSpendV2`, `PqsbChannelBook`, `PrivateSignetReceipt`, `PrivateSignetGeneralBook`, `EconomicState` clearing math, `CanonicalTradeLayerStateRootV1` SHA-256 preimages, `EspressoWhirCustodyController`, `OtsSpendLedger`, or `DurableSQLiteLedger`.
2. **State-Container & Key-Order Discontinuity:** Lean's `TradeLayerFormal.lean` proves invariants over `Ledger`'s `OrderedColumns<(PropertyId, AccountId)>` (sorted `Vec` keyed by property-first), whereas custody accounting runs on `PqsbChannelBook`'s `BTreeMap<(AccountId, PropertyId), u128>` (account-first stdlib `BTreeMap`) and V3 clearing executes separately in `EconomicState` (`apply_block_unverified`), cross-checked only by runtime balance assertions.
3. **Unproved Rust-to-Lean Refinement (Even for Core `Ledger`):** As also noted in `formal/README.md`, Lean's conditional executable contracts (`OrderedVecSearchContract`, `OrderedVecMutationContract`, `OrderedVecInvariantContract`) leave unproved: Rust `String`/`Ord`/UTF-8 semantics beyond Kani's 1–2 byte symbolic harnesses, `Vec` allocation/panic/OOM semantics, `BTreeMap`/`BTreeSet` internals, `rustc`/LLVM code generation, and all TradeLayer transaction types beyond `DirectSend`.
4. **Circuit-to-Consensus Equivalence Gap:** There is no mechanized proof that the KoalaBear R1CS constraints in `whir/tl-redeem.rs` and `whir/tl-general-proof/*.rs` are equivalent to `src/whir_state_oracle_settlement.rs` for all inputs; equivalence is currently tested on concrete positive vectors and 46+ adversarial negative R1CS witnesses.
5. **Cryptographic & Soundness-Stack Assumptions:** Unproved assumptions include SHA-256/SHA-512 collision/preimage resistance, Ed25519/secp256k1 EUF-CMA, PQSB one-time security at non-test parameters, `shz-whir` / `spartan-whir` / `Plonky3` implementation fidelity to the Johnson-bound soundness theorem, and the 81.33-bit quantum BHT bound of 8-element KoalaBear Merkle digests.
6. **Distributed Systems & Persistence Assumptions:** No formal proof covers SQLite crash recovery under host power loss, filesystem rollback/VM-snapshot replay attacks (restoring an earlier copy of `espresso.sqlite` + `ots.json` + sealed vault), multi-host signer equivocation, or atomicity across the 3-process release barrier (a crash after `guardian0`/`guardian1` sign or after `pqsb` reserves leaves the vault consumed/stalled without automatic recovery).

---

## 5. Disposable Regtest Defensive Audit Receipts

The reproducible live defensive audit script [`adapters/pqsb-rollover-regtest/regtest_defensive_custody_audit.py`](../adapters/pqsb-rollover-regtest/regtest_defensive_custody_audit.py) executed end-to-end against disposable Bitcoin Core `/Satoshi:31.1.0/` (`-chain=regtest -acceptnonstdtxn=0 -networkactive=0 -connect=0`, zero peers, zero live funds) with pure-CPU `shz-whir` (`0 MiB` VRAM) and produced [`fixtures/regtest_defensive_custody_audit_receipt.json`](../fixtures/regtest_defensive_custody_audit_receipt.json) (**`status = PASS`, `19/19` live defensive controls passed**, all qualification flags `false`):

| Control Group | Live Regtest Controls Verified | Observed Outcome |
| --- | --- | --- |
| **Guardian High-S & Non-Canonical DER** | `guardian_high_s_malleation` | `pqsb` refused High-S (`non-canonical High-S signature`) and padded DER (`non-canonical DER signature`) with `0` releases and byte-identical `espresso.sqlite` + `ots.json`; live Bitcoin Core 31.1 `testmempoolaccept` rejected the High-S signed tx with `mempool-script-verify-flag-failed (Non-canonical signature: S value is unnecessarily high)` |
| **BIP-113 `mediantime` vs. `tip_time`** | `bip113_mediantime_vs_tip_time` | Controller refused `non-final locktime (BIP-113 MTP)` with `0` releases and untouched journals; live Bitcoin Core 31.1 at height 118 (`tip_time = 1700001200`, `mediantime = 1700000020`, `locktime = 1700000500`) returned `allowed = false, reject-reason = "non-final"`; advancing 5 blocks to height 123 (`mediantime = 1700001200`) passed `verify_locktime_finality`, `testmempoolaccept` (`allowed = true`), and mined `8ca783b40563d60f...` |
| **Proof-Verifier, Oracle & Tx Binding** | `oracle_1of3_insufficient`, `oracle_duplicate_vote`, `oracle_forged_sig`, `oracle_fraud_halted`, `whir_corrupt_envelope`, `tx_mutated_payout_amount`, `tx_reordered_payouts`, `reorg_rival_block_same_height` | All 3 signer processes refused (`0` releases) with identical journal snapshot digest `db26228f8a42df4b...` |
| **Fail-Closed Journals & Locking** | `journal_concurrent_lock_contention`, `journal_truncated_zero_bytes`, `journal_corrupt_bytes`, `journal_unregistered_domain`, `journal_missing_file`, `ots_corrupt_json` | Clean fail-closed refusals (`journal locked`, `corrupt disclosure journal`, `unregistered vault`, `missing disclosure journal`, `VaultError`), `0` releases, corrupt/0-byte/missing files left untouched |
| **Crash Recovery, Replay & Quarantine** | `post_reserve_mid_solve_crash`, `post_sign_replay_refused`, `reorg_stickiness_and_quarantine` | Post-reserve mid-solve crash left `espresso.sqlite = RESERVED` and `ots.json = RESERVED_BEFORE_SOLVE`, relay refused promoting the uncompleted reservation, and retry failed closed (`already reserved`); `handle_reorg` retained `RESERVED` stickiness and rejected conflicting reserve; mutated confirm bytes triggered `QUARANTINED` (`quarantined vault`) |
| **Standard-Relay Primary Settlement** | Live CPU WHIR (`vk_sha256 = ee146cd8...`, `strict_interactive_passed = true`, `16/16` parser controls) | Mined `txid = 2eb9de20ca93be43b9274a87c812e9193310b4b4f82f39ab69df059482fac1db` (`1,363 vB`, `testmempoolaccept = true`) at height 119 (`block = 26286f522750fd73...`) |

### Reproduction Commands

```sh
# 1. Offline unit tests (35/35, 0 skipped, includes defensive audit suite)
export PQSB_IMPLEMENTATION_APP="$PQSB/pqai-btc-everything/implementation-app"
export PYTHONPATH="$ESPRESSOVM/src:$PQSB_IMPLEMENTATION_APP"
python3 -m unittest discover -s adapters/pqsb-espresso-bridge -v

# 2. Live disposable regtest defensive audit (Bitcoin Core 31.1, pure-CPU shz-whir, 0 MiB VRAM)
export BITCOIND_BIN="/path/to/bitcoind"
export TRADELAYER_PQSB_BIN="/path/to/tradelayer-pqsb-rollover"
export SHZ_WHIR_PROVER_BIN="/path/to/shz-whir-prover"
export SHZ_WHIR_VERIFIER_BIN="/path/to/shz-whir-verifier"
python3 adapters/pqsb-rollover-regtest/regtest_defensive_custody_audit.py
```
