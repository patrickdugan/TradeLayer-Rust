# ZTB NEAR Sandbox Vault, Mock NEP-141 USDC & Live Proof Capture

Zero-Cargo, zero-dependency NEAR WebAssembly (`wasm32-unknown-unknown`) implementation of:
- `contracts/mock_nep141_usdc.rs` — NEP-141 + NEP-145 + NEP-148 mock USDC (6 decimals) with full `ft_transfer_call` -> `ft_on_transfer` -> private `ft_resolve_transfer` cross-contract promise graph and exact NEP-141 `EVENT_JSON` logs (including refund logs).
- `contracts/ztb_escrow_vault.rs` — ZTB-02B + W8 + W9 + TLEXIT01 escrow vault with:
  - **Strict W9 export allowlist** (exact 13 exports, zero admin transfer/withdraw/upgrade/unpause methods).
  - Canonical `ZTB_DEPOSIT_V1` candidate logging & strict predecessor authentication.
  - Permissionless Bitcoin 80-byte PoW header SPV verification (double-SHA256, compact `nBits` target, exact 256-bit chainwork, canonical reorg invalidation).
  - `TLSTMT01` (392B) / `TLSTMT02` `OP_RETURN` (`TLBRDG01`/`TLBRDG02`) Bitcoin Merkle anchoring with `current_tl_root` CAS.
  - `TLEXIT01` exit Merkle membership verification (`TLBRIDGE/EXIT-LEAF/V1`, `TLBRIDGE/NEAR-DEST/V1`), canonical reorg check, and `Pending -> InFlight(attempt) -> Paid | Pending` payout state machine.
  - **W8 `NEARPAY-OUT` recovery** (`recover_payout_from_receipt`) with unique recovery nullifier for stuck `InFlight` payouts after callback gas exhaustion.
  - Pause-only `guardian` and reserve-shortfall `reconcile_reserve` quarantine.

## Supply-Chain Compliance

To stay 100% compliant with `scripts/check_rust_supply_chain.py`, this directory intentionally contains **no `Cargo.toml`, no `Cargo.lock`, no `build.rs`, and no `package.json` / `node_modules/`**:
- Both contracts are pure `#![no_std]` Rust compiled directly via `rustc +1.90.0 --edition 2021 --crate-type cdylib --target wasm32-unknown-unknown`.
- The WASM auditor (`wasm_audit.mjs`), NEAR Borsh transaction signer & JSON-RPC client (`near_rpc.mjs`), and live sandbox suite (`run_sandbox.mjs`) use only Node.js built-in modules (`node:crypto`, `node:child_process`, `node:fs`, `node:net`, global `fetch`).

## Commands

Build & audit WASM binaries (outputs to gitignored `.build/` and updates `artifacts/wasm_manifest.json`):

```bash
node research/near-zk-bridge/sandbox/build_contracts.mjs
```

Run the full live `neard 2.14.0` sandbox suite + `EXPERIMENTAL_light_client_proof` capture + `NEARPAY01-A` live proof verification (updates `artifacts/live_deposit_bundle.json` and `artifacts/sandbox_receipt.json`):

```bash
node research/near-zk-bridge/sandbox/run_sandbox.mjs
```

Verify TradeLayer-Rust's supply-chain gate still passes:

```bash
python scripts/check_rust_supply_chain.py
```

## Artifacts & Authority Flags

- `artifacts/wasm_manifest.json`: compiler pin, byte sizes, SHA-256 hashes, imports (`env` only), and W9 export allowlist audit.
- `artifacts/live_deposit_bundle.json`: raw live `neard 2.14.0` RPC capture (`EXPERIMENTAL_tx_status`, `block`, `chunk`, and `EXPERIMENTAL_light_client_proof` for transfer, receiver, and resolver receipts), cross-checked live against `research/near-zk-bridge/nearpay01/reference.mjs` (`proveOutcome`).
- `artifacts/sandbox_receipt.json`: redacted execution receipt (25/25 checks, gas burnt, zero FullAccess keys verified, live tx hashes).

All custody authority gates remain strictly honest and local-sandbox-only: `sandbox_only: true`, `native_near_finality_verified: false`, `nova_verified: false`, `btc_anchor_verified: false`, `tl_state_verified: false`, `near_decider_verified: false`, `economic_authorized: false`, `can_mint: false`, `can_redeem: false`, `production_ready: false`.
