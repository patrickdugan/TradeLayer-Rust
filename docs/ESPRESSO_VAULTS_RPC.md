# TradeLayer Espresso Vaults RPC Interface (`tl-espresso-rpc/v1`)

**Status: research-only, UNVERIFIED, not production-qualified (`production_qualified: false`, `post_quantum_certified: false`, `public_signet_broadcast_approved: false`, `full_tradelayer_economic_validity_proved: false`).**

## 1. Architecture & Supply-Chain Boundaries

- **Zero-dependency consensus crate (`tradelayer-core`)**: Pure accounting, settlement-statement hashing, reserve reconciliation, real `crate::ledger::Ledger` replay bisimulation (`verify_tradelayer_ledger_economic_validity`), 80-byte Bitcoin/Signet block-header + SHA-256d deposit Merkle-inclusion verification (`verify_deposit_merkle_inclusion`), and one-time PQSB state transitions live in `src/espresso_vault.rs` (`#![forbid(unsafe_code)]`, zero external crates). Formal invariants are proved in `formal/TradeLayerFormal.lean` (Stages 22 & 23, 0 `sorry`, standard Lean axioms only) with `#[cfg(kani)]` harnesses in `src/espresso_vault.rs`.
- **Separate authenticated local adapter (`adapters/espresso-rpc/`)**: Networking, HTTP JSON-RPC 2.0 parsing, Bearer authentication, external proof-verifier hooks, and external co-authorization provider hooks live outside `Cargo.toml` (compiled directly with `rustc --edition=2021 -D warnings --extern tradelayer_core=...`, preserving `scripts/check_rust_supply_chain.py`).
- **External key management**: TradeLayer never generates, accepts, stores, or signs with private keys, mnemonics, WIFs, or PQSB commitment openings. Any RPC parameter containing forbidden key-material field names is rejected fail-closed (`KEY_MATERIAL_FORBIDDEN_IN_TRADELAYER_RPC`).
- **Bitcoin-only initial scope**: Accepts `bitcoin-regtest`, `bitcoin-signet` (public Signet — strictly read-only, `public_broadcast_permitted = false` until EspressoVM's regtest-only scope is formally revised), and `bitcoin-signet-custom` (owned custom BIP-325 Signet for local P2Pool v2 / cooperating-miner integration testing), with strictly isolated accounting namespaces per network.
- **Profiles**: Supports `utxoref-taproot-v2` (unchanged default), `utxoref-espresso-pqsb-v1` (standard relay `<= 3,600 B`, `<= 201 ops`, `<= 100` items), and `utxoref-espresso-inline-m1-v1` (consensus-valid non-standard P2WSH `<= 10,000 B`, `<= 201 ops`, `<= 1,000` items for P2Pool v2 / cooperating-miner inclusion, enforcing inline PQSB + guardian `OP_CHECKMULTISIGVERIFY` inside the same UTXO).

## 2. Legacy TradeLayer RPC Naming Review & Frozen Method Set

Review of legacy TradeLayer RPC conventions:
- **TradeLayer C++ Core (`src/tradelayer/rpc.cpp`) & `TradeLayer-Rust` (`src/rpc_server.rs`)**: All-lowercase concatenated JSON-RPC 2.0 names prefixed with `tl_` (e.g., `tl_getinfo`, `tl_getsyncstatus`, `tl_listproperties`, `tl_getproperty`, `tl_getbalance`, `tl_getallbalancesforaddress`).
- **Legacy `tradelayer.js` (`src/walletListener.js`)**: Unauthenticated Express HTTP endpoints using mixed-case paths (`/tl_bitvmStatus`, `/tl_prepareCommitFromIssuance`, `/tl_getProperty`, `/tl_validateaddress`); `TradeLayer-Rust/src/service_routes.rs` matches static path segments ASCII case-insensitively.

The 11 proposed method names conform directly to canonical TradeLayer JSON-RPC 2.0 all-lowercase `tl_<verb><noun>` conventions and are frozen under `tl-espresso-rpc/v1` at `POST /v1/rpc`:

| Method | Auth Role | Purpose |
| --- | --- | --- |
| `tl_getespressocapabilities` | `read` / `operator` | Interface version (`espresso-vaults/v1`, `tl-espresso-rpc/v1`), supported networks/profiles, default profile (`utxoref-taproot-v2`), bounds, Signet policy, qualification flags (`false`). |
| `tl_createespressovault` | `operator` | Register a Bitcoin-only vault (`utxoref-taproot-v2` or `utxoref-espresso-pqsb-v1`) with stock Bitcoin Core 31.1 standardness bounds (`<= 3,600 B`, `<= 201 ops`, `<= 100` stack items). |
| `tl_getespressovault` | `read` / `operator` | Retrieve vault configuration, `policy_digest`, active UTXOs, sticky disclosure states, restart/reorg counts, and totals. |
| `tl_getespressobalance` | `read` / `operator` | Retrieve per-account (`available`, `reserved`, `pending`, `confirmed`) or aggregate vault balances in exact integer satoshis. |
| `tl_getespressodeposits` | `read` / `operator` | List confirmed/observed UTXORef receipt deposits bound to vault outpoints and commitment pools. |
| `tl_prepareespressowithdrawal` | `operator` | Prepare an epoch withdrawal batch, enforce exact funding/payout/fee/residual conservation, forbid residual reuse of spent PQSB pools, and construct `tl-espresso-withdrawal-epoch-statement/v1` with immutable `statement_digest` and `proposal_digest`. |
| `tl_getespressosettlementproof` | `read` / `operator` | Inspect the epoch settlement statement, proof backend verdict digest, and explicit claim separation (`utxoref_conformance_verified` vs `tradelayer_economic_validity_verified = false`). |
| `tl_requestespressocosign` | `operator` | Submit a co-authorization request referencing an immutable `proposal_digest` to an external authorization provider; enforces sticky one-time PQSB reservation and blocks Signet broadcast. |
| `tl_getespressocosignstatus` | `read` / `operator` | Query typed co-authorization status (`pending`, `authorized`, `rejected`, `blocked_signet_read_only`, `quarantined_conflict`) by durable `coauth_request_id`. |
| `tl_getespressowithdrawalstatus` | `read` / `operator` | Inspect full epoch withdrawal record and lifecycle state. |
| `tl_getespressoreconciliation` | `read` / `operator` | Independently recompute conservation (`credited == confirmed_withdrawals + confirmed_fees + remaining_reserve` and `remaining_reserve == available + reserved + pending`), solvency, staleness, and `reconciliation_hash`. |

In local test-fixture mode (`test_fixture_mode: true`), operator-authenticated driver methods (`tl_espresso_observe_deposit`, `tl_espresso_verify_deposit_merkle`, `tl_espresso_reserve_collateral`, `tl_espresso_release_collateral`, `tl_espresso_transfer_balance`, `tl_espresso_record_proof_verdict`, `tl_espresso_approve_policy`, `tl_espresso_record_confirmation`, `tl_espresso_reconcile_epoch`, `tl_espresso_handle_reorg`, `tl_espresso_record_restart`) plus read-role audit method `tl_espresso_verify_ledger_economics` feed deterministic test fixtures, real 80-byte Signet block headers / Merkle branches, and real `tradelayer_core::ledger::Ledger` replay audits without exposing key material.

## 3. Authentication, Transport, and Schema Bounds

- **Transport**: Loopback-only (`127.0.0.1`) HTTP/1.1 by default (`POST /v1/rpc`, `GET /v1/health`, `Cache-Control: no-store`, `Connection: close`). Non-loopback bind is rejected unless explicitly opted in.
- **Authentication**: `Authorization: Bearer <token>` using constant-time `hmac.compare_digest` with two distinct tokens (`read` vs `operator`, >= 16 bytes each). Missing/invalid tokens return HTTP `401` (`-32001`); read tokens attempting mutating RPCs return HTTP `403` (`-32003`).
- **Bounds**:
  - Request body: `1..65,536` bytes (`HTTP 413` above limit)
  - JSON depth: `<= 12`; keys/array elements: `<= 128`
  - Amounts: exact JSON integers only (rejects floats, booleans, strings, negatives, and values `> 2,100,000,000,000,000` sats)
  - Payouts per epoch: `1..64`; funding UTXOs per epoch: `1..32`; minimum non-zero output: `330` sats (dust floor)
  - Stock Bitcoin Core 31.1 P2WSH standardness bounds for `utxoref-espresso-pqsb-v1`: `witness_script_bytes <= 3,600`, `counted_ops <= 201`, `witness_stack_items <= 100`.

## 4. Explicit Six-State Withdrawal Lifecycle

Forward progression is strictly monotonic:

```
prepared -> proof_verified -> policy_approved -> authorized -> confirmed -> reconciled
```

- Skipping `proof_verified` or `policy_approved` to reach `authorized` is rejected (`INVALID_STATE_TRANSITION`).
- Fault/recovery states:
  - `rejected`: proof verification returned `accepted: false`.
  - `reorg_pending`: a Bitcoin reorg invalidated `confirmed_block_hash`; sticky one-time PQSB reservation is **preserved** (`Confirmed -> Reserved`, never freed), allowing only exact-txid re-confirmation.
  - `quarantined`: a conflicting `proposal_digest` or conflicting `txid` was presented for an already-reserved one-time PQSB pool; persisted durably to WAL across restarts.

## 5. One-Time PQSB Authorization Semantics (Retries, Updates, Recovery)

Because PQSB commitment pools are **one-time** under BIP-143 sighash binding:
- **Exact retry / rebroadcast**: Re-submitting the identical `proposal_digest` / identical signed transaction bytes after network drop, restart, or reorg is idempotent and permitted.
- **Fee bumping**: Standard RBF (changing outputs/fees and re-signing the same PQSB input) is **forbidden** because signing a second distinct transaction from the same PQSB pool discloses commitment openings and leaks security. Fee bumps must use **CPFP** on an anchor/child output or wait for recovery.
- **Transaction updates**: Any modification to payouts, fee, residual destination, or inputs after PQSB reservation is rejected and quarantines the domain (`ONE_TIME_POOL_CONFLICT_QUARANTINED`).
- **Rollover**: Any non-zero residual reserve MUST pay to a fresh, disjoint PQSB commitment pool (`scriptPubKey` and `commitment_pool_digest` distinct from all spent pools).
- **Custody boundary**: Stock Bitcoin does not enforce cross-input covenants between separated PQSB and guardian inputs; cross-input co-authorization depends on the external Espresso authorization provider and guardian signing policy.

## 6. Proof Claim Separation & Qualification

- **UTXORef conformance (`utxoref_conformance_verified`)**: Covers withdrawal-epoch statement bindings (checkpoint reference, funding set root, ordered payout vector, outputs hash, residual rollover non-reuse, fee cap, and exact satoshi conservation), exercised live in Phase 2 against compiled native `pqgc05` Flock PQ proofs (`163,207 B`, pinned circuit digest `8201823c...`).
- **TradeLayer Ledger Replay & Deposit Merkle Verification (`ledger_replay_economic_validity_verified`, `deposit_merkle_inclusion_verified`)**: Verified locally by replaying every vault economic event through `tradelayer_core::ledger::Ledger` (`CreateProperty`, `Mint`, `Transfer`, `Burn`, `verify_conservation()`, per-account bisimulation, `snapshot_bytes()` SHA-256) and validating real 80-byte Bitcoin/Signet block headers + SHA-256d deposit Merkle branches.
- **Full TradeLayer multi-block chain ZK economic validity (`tradelayer_economic_validity_verified`, `full_tradelayer_economic_validity_proved`)**: Remains explicitly `false` until a succinct chain-wide ZK proof covers the entire L1 economic history.
- **Compatibility fixtures**: See `fixtures/espresso_rpc_compatibility_vectors.json` and `adapters/espresso-rpc/test_espresso_rpc.py`.
