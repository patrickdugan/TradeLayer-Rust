# zkTL-Bridge: NEAR stablecoins on TradeLayer

ZTB-01, 2026-11-24. Research only; production_ready=false. This subfolder changes no live consensus code. Start with one pinned NEP-141 USDC token contract and one Bitcoin/TL deployment. USDT can reuse the design with a separate asset domain and reserve.

- [PROTOCOL.md](PROTOCOL.md): state machine, proof relations, wire commitment and deployment gates.
- [model.mjs](model.mjs): dependency-free BigInt accounting reference with synthetic events. This is an unauthenticated fixture executor, not a contract, consensus implementation or SNARK.
- [test.mjs](test.mjs): deterministic end-to-end accounting and rejection checks.
- [EXPERIMENTS.md](EXPERIMENTS.md): ordered work packages and measurable acceptance gates.
- [mythos/](mythos/MYTHOS_BRIDGE_SECURITY_AUDIT.md): BRIDGE-SEC-02 adversarial audit, security theorem with Lean proofs (`mythos/lean`), Nova statement V2, preregistered benchmark spec and Codex work order. Run `node bridge-sec-02.mjs`.
- [ZTB_SETTLEMENT_STACK_AND_PILOT_REPORT.md](ZTB_SETTLEMENT_STACK_AND_PILOT_REPORT.md): commit-pinned cross-repo NEAR -> Bitcoin settlement stack map, W0–W12 status ledger, and live sandbox round-trip receipt summary.
- [nearhead01/](nearhead01/README.md): W1/W2 real NEAR testnet protocol-89 `LightClientBlockView` vectors (8 blocks, 3 epoch hand-offs, 122 real Ed25519 signatures) with independent JS, Python, and zero-crate Rust verifiers (`node nearhead01/test.mjs`, `python3 nearhead01/oracle.py`).
- [sandbox/](sandbox/README.md): W8/W9 pure `#![no_std]` zero-Cargo Rust NEAR WASM mock NEP-141 USDC (`29.8 KB`) + ZTB Escrow Vault (`57.8 KB`, W9 export-audited, zero full-access keys), live `neard 2.14.0` sandbox harness (`node sandbox/run_sandbox.mjs`), and live `neard 2.14.0` <-> `TradeLayer-Rust` deposit-mint-burn-redeem round-trip (`node sandbox/run_live_e2e_roundtrip.mjs`).
- [codec_v2.mjs](codec_v2.mjs) / [ztb02_v2_oracle.py](ztb02_v2_oracle.py): W6 Statement ABI v2 (`TLSTMT02` 576B, `TLBRDG02` 40B, Nova V2 34-scalar layout) byte-equal across Rust (`src/zk_bridge_near.rs`), JS, and Python.

Run from this directory: `node test.mjs`. The exact model and test function bodies were exercised in an isolated JS runtime before the initial commit; no claim is made about Rust preflight, NEAR sandbox or CI.

The next milestone is a byte-exact statement codec and canonical authenticated state, then a mock-token NEAR vault with receipt/callback tests. Keep any mint/redeem authorization disabled until finality and economic-proof gates are reviewed.
