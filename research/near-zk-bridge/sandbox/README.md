# ZTB NEAR Sandbox Vault, Mock NEP-141 USDC & Live Proof Capture

Zero-Cargo, zero-dependency NEAR WebAssembly (`wasm32-unknown-unknown`) implementation of:
- `contracts/mock_nep141_usdc.rs` — NEP-141 + NEP-145 + NEP-148 mock USDC (6 decimals) with full `ft_transfer_call` -> `ft_on_transfer` -> private `ft_resolve_transfer` cross-contract promise graph and exact NEP-141 `EVENT_JSON` logs (including refund logs).
- `contracts/ztb_escrow_vault.rs` — ZTB-02B + W8 + W9 + W10 + TLEXIT01 escrow vault with:
  - **Strict W9/W10 export allowlist** (exact 15 exports, zero admin transfer/withdraw/upgrade/unpause methods).
  - **Fail-closed W10 native Keccak-WHIR gate** (`anchor_whir_tl_statement` / private `on_whir_anchor_verified`): when initialized with `whir_verifier_account` + `whir_vk_hash_hex`, legacy SPV-only `anchor_tl_statement` panics unconditionally, canonical Slot 0x01 `PublicInputsJson` (`chain_id="TLBT"`, `vault_id=domain`, `nonce=epoch`, `vk_hash`, `payout_commitment=sha256(TLSTMT02_576B)`) is constructed on-chain, the unmodified companion `near_whir_verifier.wasm` (`zk-rusto-no-bitcoino/NEAR/` PR `#96`) verifies the real 128-bit Keccak-WHIR Johnson proof cross-contract, and `on_whir_anchor_verified` re-checks receipt bindings, consumed proof nullifiers, CAS `current_tl_root`, and canonical Bitcoin finality before anchoring.
  - Canonical `ZTB_DEPOSIT_V1` candidate logging & strict predecessor authentication.
  - Permissionless Bitcoin 80-byte PoW header SPV verification (double-SHA256, compact `nBits` target, exact 256-bit chainwork, 64-byte stripped tx rejection, canonical reorg invalidation; 2016-block difficulty retarget kept separate).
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

Run the live W10 native Keccak-WHIR (Standard + ZeroKnowledge) E2E redemption using the unmodified companion verifier from `patrickdugan/zk-rusto-no-bitcoino` (`NEAR/contracts/whir-verifier`, PR `#96`):

```bash
NEAR_WHIR_VERIFIER_WASM=/path/to/near_whir_verifier.wasm \
TL_WHIR_PROVER_BIN=/path/to/tl-whir-slot01 \
node research/near-zk-bridge/sandbox/run_live_whir_e2e_roundtrip.mjs
```

Verify TradeLayer-Rust's supply-chain gate still passes:

```bash
python scripts/check_rust_supply_chain.py
```

## Artifacts & Authority Flags

- `artifacts/wasm_manifest.json`: compiler pin, byte sizes, SHA-256 hashes, imports (`env` only), and W9/W10 15-method export allowlist audit.
- `artifacts/live_deposit_bundle.json`: raw live `neard 2.14.0` RPC capture (`EXPERIMENTAL_tx_status`, `block`, `chunk`, and `EXPERIMENTAL_light_client_proof` for transfer, receiver, and resolver receipts), cross-checked live against `research/near-zk-bridge/nearpay01/reference.mjs` (`proveOutcome`).
- `artifacts/sandbox_receipt.json`: redacted execution receipt (27/27 checks, gas burnt, zero FullAccess keys verified, live tx hashes).
- `artifacts/live_e2e_roundtrip_receipt.json`: redacted W9 live deposit-mint-burn-redeem round-trip receipt.
- `artifacts/live_whir_e2e_roundtrip_receipt.json`: redacted W10 live Standard (`60.501 TGas`) + ZeroKnowledge (`258.326 TGas`) native Keccak-WHIR-authorized redemption receipt (`7/7` adversarial controls rejected, `0` FullAccess keys on vaults and verifier).

All custody authority gates remain strictly honest and local-sandbox-only: `sandbox_only: true`, `whir_native_verifier_passed: true` (Slot 0x01 linear-form opening bound to `SHA-256(TLSTMT02_576B)`), `full_tl_consensus_verified: false`, `bitcoin_difficulty_retarget_verified: false`, `economic_authorized: false`, `can_mint: false`, `can_redeem: false`, `production_ready: false`.
