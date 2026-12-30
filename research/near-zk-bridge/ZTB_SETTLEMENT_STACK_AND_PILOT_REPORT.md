# zkTL-Bridge (ZTB): NEAR -> Bitcoin Settlement Stack Map & Live Sandbox Pilot Report

Status: **Research & Local Sandbox Pilot Verified** (`production_ready=false`, `can_mint=false`, `can_redeem=false`, `economic_authorized=false`, `nova_verified=false`). No live funds, no mainnet contracts, no production keys.

This report pins the exact cross-repository NEAR -> Bitcoin settlement stack, documents the reconciled Mythos (`BRIDGE-SEC-02`) + `ZTB-PILOT-01` continuation baseline, records the first end-to-end **live NEAR sandbox (`neard 2.14.0`) <-> `TradeLayer-Rust` (`tradelayer-core`) authenticated deposit -> mint -> transfer -> exit burn -> Bitcoin PoW SPV anchor -> live NEP-141 USDC redemption** round-trip, and lists every remaining gate before production custody.

---

## 1. Commit-Pinned NEAR -> Bitcoin Settlement Stack Map

| Repository & Ref | Pinned Commit SHA | What Is Built & Verified | Exact Seam with ZTB (`NEARHEAD01`, `NEARPAY01`, `TLSTATE01`, `TLEXIT01`) | Concrete Remaining Connector Work & Blockers |
|---|---|---|---|---|
| **TradeLayer-Rust** (`origin/main` + this branch `research/ztb-sandbox-pilot`) | `main`: `bdbdec88682bffceba3644e87aafd0b99d46b4bc` (includes W3 `7f283e1`) | Zero-crate Rust `tradelayer-core` (`rustc 1.90.0`, `#![forbid(unsafe_code)]`, `wasm32`-clean): Type-36 Nova verifier (`src/zk_nova/`), `z0_pins` + `statement_key` (`TLRG\x03`), W4 `src/zk_bridge_domain.rs`, W5 recorded-verdict boundary (`src/zk_verify.rs`, `src/registry_zk.rs`, `src/consensus_source.rs`), W6 `TLSTMT02`/`TLBRDG02` (Rust/JS/Python byte-equal), W7 complete-replay `TlBridgeStateEngine`, native zero-crate Rust `NEARHEAD01` (RFC 8032 Ed25519 + protocol-89 Borsh) & `NEARPAY01` + `TLEXIT01`, W1/W2 real NEAR testnet 8-block/3-handoff/122-sig vectors (`nearhead01/`), W8/W9 zero-Cargo `#![no_std]` NEAR WASM mock USDC + ZTB Escrow Vault (`sandbox/`), and live E2E round-trip (`neard 2.14.0` <-> `tradelayer-core`). | Primary protocol owner, accounting/custody state machine, Type-36 Nova verifier, native `NEARHEAD01`/`NEARPAY01`/`TLSTATE01`/`TLEXIT01` reference verifiers, and NEAR WASM escrow vault. | W10 Pallas/Vesta Nova step circuit (`NEARPAY_V2`) fitting `30,000 B` node frame and `4,000 ms` block verifier budget; Phase-2 custody `ZkEffect` activation after circuit/audit sign-off; full `EconomicState` opt-in compatibility with `native_entitlements`/`insurance`. |
| **SatsHedgeZero** (`origin/main`, PR `#19`, PR `#4`) | `main`: `9e96ed39a5e96ffdb0e067a49f6c3435b56753d0`<br>PR `#19`: `5438a51920c1dbc04a294cb60d9d619d0cb7cf61`<br>PR `#4`: `6201c74c21c83b06acd631acda12dfcca0a96f72` | PR `#19`: NEAR WASM BN254 8-fold NIFS + Spartan/IPA verifier (`598,063 B` WASM, `10,003 B` proof, **`196,381.154 TGas` across `1,129` txs**), `BtcLightClient` SPV + reorg (`2.813 TGas`).<br>PR `#4`: Disjoint-reserve `SHZ-USD` / `TL-USDC` accounting model (`D-R >= O+Q`). | Reusable NEAR WASM transparent decider pattern (`begin_nova_verification` / `verify_r1cs_chunk` / `verify_msm_chunk` / `finalize_nova_verification`), `BtcLightClient` SPV anchor reference, and disjoint BTC/USDC reserve conservation. | 1. PR `#19` is bounded 8-fold single-curve BN254 NIFS at `196k TGas / 1,129 txs` — needs succinct transparent wrapper (ZTB-10) for practical `TLEXIT01` verification.<br>2. **`BtcLightClient` gap (`btc_anchor.rs:431-440`):** skips 2016-block difficulty retarget validation on Mainnet/Testnet4 at `height % 2016 == 0`; stores whole header pool in one JSON string (`O(H)` gas). Must enforce full 2016-block retarget before Mainnet/Testnet4.<br>3. PR `#4` 76 B `TLUSDC` `OP_RETURN` differs from ZTB 40 B `TLBRDG01`/`TLBRDG02` — use `TLBRDG02`. |
| **zk-rusto-no-bitcoino** (`origin/main`, PR `#95`) | Local `rbzk-main`: `01698bdb590ff38c3d3077dc5cba534a63ef5580`<br>`origin/main`: `b1eeb8ccb397d8f50518ea4acbd85ce1badbce56`<br>PR `#95`: `6ab4a7b2fc8a23d4530b2ae56f44e37be8c72dcd` | M12/M13/M14 Nova-in-SP1 + BLAKE3 v2 wrap + Z1 root-digest fix (`792,546,673` gates); M16 Bitcoin mainnet header chain (`0..975,072`) + SPV payment (`1,164 B + 128 B PAY1`); M18 depth-20 Pallas Poseidon indexed UTXO tree (`arity 72`, `51,404` cons/step). | M16 template for Bitcoin header + `TLBRDG02` inclusion (`TLEXIT01`/ZTB-08); M18 indexed Merkle design for `TLSTATE01` UTXO/nullifier sets; M13 BLAKE3 v2 transparent STARK wrap candidate for NEAR WASM decider (ZTB-10). | 1. **M16 `z0` pin gap (`m16/sp1/program/src/main.rs:278-305,325`):** guest does not pin `bundles[0].z0` to Bitcoin genesis; outer verifier must enforce `z0_pins`.<br>2. Pre-Z1 (`785.4M` gates) M14 garblings remain un-regenerated.<br>3. M18 is assume-valid (no Script checks) and starts from empty map at `H-1`; PR `#95` (`ZKR-01`/`ZKR-04`) unmerged.<br>4. **License boundary:** `integrations/bitvm3-nova` is **GPL-3.0-only** — must run out-of-process, never linked into MIT crates. |
| **UTXO-Ref** (`origin/main`, PR `#16`, PR `#17`, PR `#18`) | `main`: `a9ea8fe0748cc2fa7bbb275eb83383e9bda7b382`<br>PR `#16`: `9aa9a2c66d5087fe2939a5b54ca25ee2e1a699e0`<br>PR `#17`: `58d995a037359933f808d0cfb74c16ff14936862`<br>PR `#18`: `aacc0fe7b59578341fa659035926f17eb91efc00` | PR `#16`: V2 funding/payout commitments (`outputVectorHashV2` bit-identical with `TradeLayer-Rust/src/espresso_vault.rs`), `EspressoVaultAccountingNamespace`, Lean 4 `WhirClearingV3.lean`.<br>PR `#17`: NUMS P2TR BitVM3 bond (`7,144` gates / `36,387` Taproot leaves, CSV=6, 3 live regtest fraud slashes), Lean 4 `WhirBitVMDispute.lean`. | Native BTC collateral clearing bucket separate from NEAR USDC reserve; exact `outputVectorHashV2` seam with TradeLayer-Rust; bounded WHIR L1 dispute path for future BTC custody. | 1. **U1 multi-oracle nonce PoP STILL UNFIXED across all branches** (`dlc_signing_target.js:127-132`, `dlc_threshold_oracle.js:63-68,83`) — blocks multi-oracle DLC adaptor reuse (W11).<br>2. `tradelayer_pnl_state_netting.js` trusts `stateOracleBlob` rather than ZK `TLSTATE01` consensus replay.<br>3. Full 6-proof WHIR (`~6.89B` gates / `8.10 MB`) stays off-chain quorum-gated. |
| **zkTL** (`main`, PR `#1`) | `main`: `edff311d7bfc71cd8b33bf6e2cf2bb2f282bec2d`<br>PR `#1`: `e70eb1f731b1e23d1b9dfdfcfd1ea438ecca72f0` | Reference JS state kernels (`tx0–tx35`), namespace map (`artifacts/state_namespace_map.json`), STWO batch-binding prototype. | State namespace reference only for `TLSTATE01`. | Does not prove Cairo execution of TL tx kernels; `main` has critical unmerged bugs fixed in PR `#1` (`ZKTL-01..08`, incl. linear affine batch hash `ZKTL-04`). Do not depend on `zkTL/main`. |
| **BitAgent** (`origin/main`) | `91ebc93b37732a14447571c9fa1f2cd178539639` | `apps/bitagent-launch-kernel`: NEAR Intents 1Click & Chain Signatures adapters (`FailClosedOriginWalletBroker`, `rejectSecrets()`), strict propose-only DAG boundary (`authorization=signing=broadcast=false`). | UX / onboarding / agent proposal layer above ZTB. | 1Click is a solver rail, not source finality (must never feed `NEARPAY01`); needs ZTB vault deposit/exit proposal adapter while preserving strict propose-only containment (W12). |
| **SystemicRiskBench** (PR `#14`) | `main`: `8df4276265c348e24e98f9968848074d1d82fdfe`<br>PR `#14`: `29ffd0a1a27183e06c7864caf0317137ce98f22e` | `content_cyber_bridge_2026` 3-stage retrospective bridge-compromise & liquidity-stress evaluation. | Companion offline safety/agent regression alongside `BRIDGE-SEC-01`/`BRIDGE-SEC-02`. | Offline evaluation only; zero runtime settlement code. |

---

## 2. Mythos Work Order Ledger (`W0`–`W12`) & Pilot Status

| Work Item | Scope | Status in This Branch | Verified Artifact / Command |
|---|---|---|---|
| **W0** | Research CI + reconciled `BRIDGE-SEC-01/02` + Lean 4 + `ZTB-PILOT-01` | **DONE** | Template archived at `research/near-zk-bridge/ci/ztb-bridge-research.yml` (kept outside `.github/` to respect `guard_contract_authority.py`); verified 100% green on `ubuntu-24.04` in GitHub Actions run `52754309012` (`lean`, `fixtures`, `near-sandbox` live E2E) + Kani run `52754309034` (`bitprecise` PASS) |
| **W1** | Read-only real NEAR testnet `LightClientBlockView` vectors (`>= 3` epoch hand-offs) | **DONE** | `research/near-zk-bridge/nearhead01/vectors/testnet_epochs.json` (`chain_id=testnet`, `protocol_version=89`, `nearcore 2.15.2`, 8 blocks, 3 cross-epoch hand-offs + 4 intra-epoch advances, SHA-256 `48792290194b66e5bba1e722a55106e0d3da8b7652b55dd71efbcb285579ea1e`) |
| **W2** | `NEARHEAD01` native reference + T2 adversarial arms (JS + Python + Rust!) | **DONE** | `node nearhead01/test.mjs` (`46/46 PASS`, `122` real Ed25519 sigs), `python nearhead01/oracle.py` (`PASS`, byte-exact JS parity, pure-Python RFC 8032), `tests/zk_bridge_pilot.rs` Test 8 (`122` real testnet Ed25519 sigs verified in zero-crate Rust!) |
| **W3** | Type-36 `z0_pins` + `statement_key` + `TLRG\x03` | **DONE (on `main`)** | Landed in `7f283e1`; `cargo test --locked --test zk_verify` (`16/16` debug, `2` release-only unchanged) |
| **W4** | Domain-pinned program + constrained upgrade (`propose`/`activate`, CAS, delay, pause-only, global cross-program nullifiers, Kani harnesses) | **DONE** | `src/zk_bridge_domain.rs`, `tests/zk_bridge_pilot.rs`, `.github/workflows/kani.yml` |
| **W5** | Recorded-verdict boundary (`RecordedZkVerifier` / `ZkExec::Recorded` forbidden for value-moving effects) | **DONE** | `src/zk_verify.rs`, `src/registry_zk.rs`, `src/consensus_source.rs`, `docs/ZK_VERIFIER.md`, `tests/zk_bridge_pilot.rs` |
| **W6** | Statement ABI v2 (`TLSTMT02` 576B, `TLBRDG02` 40B, Nova V2 34-scalar layout) | **DONE** | Three-way byte-for-byte identity across `src/zk_bridge_near.rs`, `research/near-zk-bridge/codec_v2.mjs` (`29/29`), `ztb02_v2_oracle.py` (`PASS`) |
| **W7** | `TLSTATE01` + `TLEXIT01` native complete-replay over `tradelayer-core::ledger::Ledger` | **DONE (native Rust)** | `src/zk_bridge_near.rs` (`TlBridgeStateEngine`, `verify_complete_replay`, depth-16 `TLEXIT01`), rejects omitted burns & reordered txs; `tests/zk_bridge_pilot.rs` Tests 7 & 9 |
| **W8** | `NEARPAY-OUT` recovery (paid-but-callback-lost) | **DONE (live sandbox)** | Genuine `neard 2.14.0` callback OOG (`24.2 TGas` -> `ft_transfer` succeeded, `on_payout_complete` hit `Exceeded the prepaid gas`) recovered exactly once via `recover_payout_from_receipt`; double recovery rejected (`run_sandbox.mjs`) |
| **W9** | NEAR vault sandbox (zero full-access keys, zero admin transfer exports, pinned code hash, zero-crate supply-chain compliance!) | **DONE (live `neard 2.14.0`)** | Pure `#![no_std]` Rust `1.90.0` WASM (`mock_nep141_usdc.wasm` `29,843 B`, `ztb_escrow_vault.wasm` `57,785 B`), **zero `Cargo.toml` added**, `check_rust_supply_chain.py` PASS, exact 13 W9 allowlist exports, `0` FullAccess keys verified on-chain, `27/27` live `neard 2.14.0` sandbox checks PASS |
| **Live Milestone** | Live mock NEP-141 escrow in NEAR sandbox -> authenticated deposit proof -> TradeLayer mint -> burn -> Bitcoin SPV anchor -> live USDC redemption | **DONE (live sandbox)** | `node research/near-zk-bridge/sandbox/run_live_e2e_roundtrip.mjs` (`artifacts/live_e2e_roundtrip_receipt.json`): `5,000,000` USDC live deposit on `neard 2.14.0` -> 5-update/5-Ed25519-sig real `neard` light-client chain + 3 `EXPERIMENTAL_light_client_proof`s verified by compiled `tradelayer-core` Rust -> live `Ledger` mint `5M`, transfer `2M`, burn `2M` -> Rust-emitted 576B `TLSTMT02` + 40B `TLBRDG02` + depth-16 `TLEXIT01` -> 4-block SHA-256d PoW Bitcoin SPV anchor -> live `usdc.ft_transfer` redemption of `2,000,000` USDC to `bob.test.near` (`O = 3,000,000 == vault_balance`, replay rejected) |
| **W10** | Pallas/Vesta Nova circuit for `NEARPAY_V2` + NEAR succinct transparent decider for `TLSTATE01` | **OPEN (Next)** | Requires out-of-repo Nova circuit crate (preserving TradeLayer-Rust's zero-crate policy), benchmarking against `30 KB` frame / `4,000 ms` verify budget, and succinct NEAR WASM decider (<300 TGas stretch vs SHZ PR `#19`'s `196,381 TGas`) |
| **W11** | UTXO-Ref U1 nonce PoP & BitVM3 prerequisites | **OPEN** | Fix multi-oracle nonce PoP in `UTXO-Ref`; keep BitVM3 out of custody until bond + anchor + key deletion + `z0` pin + vault-bound statement exist |
| **W12** | Containment wiring (independent reconciliation observer, BitAgent ZTB adapter, live testnet deployment) | **OPEN** | Independent second NEAR observer / archival reconciliation, 2016-block BTC retarget validation in `ztb_escrow_vault.rs` before Testnet4, dedicated disposable NEAR testnet mock deployment |

---

## 3. Authority & Readiness Flags (Reported Separately)

| Flag | Value | Scope / Reason |
|---|---|---|
| `native_near_finality_verified` (real testnet `NEARHEAD01`) | `true` | Real NEAR testnet protocol-89 headers (`nearhead01/` + Rust Test 8: 8 blocks, 3 epoch hand-offs, 122 real Ed25519 sigs verified; T2 mutations rejected) |
| `local_sandbox_execution_verified` | `true` | Real `neard 2.14.0` (protocol 88) WASM execution (`27/27` sandbox checks + full live E2E deposit-mint-burn-redeem round-trip) |
| `wasm_export_audit_passed` | `true` | Binary WASM export audit confirms exact 13-method allowlist on `ztb_escrow_vault.wasm` (zero admin transfer/upgrade exports) |
| `zero_full_access_keys_verified` | `true` | Live `view_access_key_list` verified `0` FullAccess keys on vault account after init |
| `live_light_client_outcome_proof_verified` | `true` | Real `neard 2.14.0` `EXPERIMENTAL_light_client_proof`s verified in both JS (`NEARPAY01-A`) and zero-crate Rust (`verify_nearpay01_deposit`) |
| `nova_verified` | `false` | W10 Nova `NEARPAY_V2` circuit not yet built |
| `btc_anchor_verified` | `false` | Sandbox uses low-difficulty PoW regtest headers; 2016-block mainnet/testnet4 difficulty retarget not yet enforced in vault |
| `tl_state_verified` | `false` | Native complete-replay verified in Rust (W7), not yet SNARK-proved |
| `near_decider_verified` | `false` | NEAR vault currently authenticates Bitcoin SPV + `TLSTMT02`/`TLEXIT01` without an on-chain `TLSTATE01` ZK decider |
| `economic_authorized` | `false` | Phase-1 `ZkEffect::StatementReceipt` only; no live custody effect activated |
| `production_ready` | `false` | Research & local sandbox pilot only; no live funds |

---

## 4. Exact Reproduction Commands

```bash
# 1. Supply-chain & Rust core gates (pinned Rust 1.90.0, zero external crates)
python3 scripts/check_rust_supply_chain.py
python3 -m unittest discover -s tests -p test_rust_supply_chain.py -v
cargo clippy --all-targets --locked -- -D warnings
cargo clippy --manifest-path wasm/Cargo.toml --target wasm32-unknown-unknown --frozen -- -D warnings
cargo test --locked --test zk_bridge_pilot -- --nocapture
cargo test --locked --test zk_verify

# 2. All JS & Python bridge suites (ZTB-01/02/02v2, NEARPAY01 A/B, NEARHEAD01, BRIDGE-SEC-01/02, PILOT-01)
cd research/near-zk-bridge
for s in test.mjs test_ztb02.mjs test_ztb02_v2.mjs nearpay01/test.mjs nearpay01/test_b.mjs nearhead01/verifier.mjs nearhead01/test.mjs bridge-sec-01.mjs bridge-sec-02.mjs ztb-pilot-01.mjs; do
  node "$s"
done
python3 ztb02_oracle.py
python3 ztb02_v2_oracle.py
python3 ztb02b_frontier.py
python3 nearhead01/oracle.py

# 3. Live NEAR sandbox WASM build, W9 export audit, 27-check vault suite & live E2E round-trip
node sandbox/build_contracts.mjs
node sandbox/run_sandbox.mjs
node sandbox/run_live_e2e_roundtrip.mjs
```
