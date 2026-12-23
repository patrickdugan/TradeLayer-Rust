# TradeLayer PQSB-Legacy, UTXORef DLC Unwind Latency, Pure EspressoVM + ZK WHIR Custody, and State-Oracle Evolution Report

> Historical research. See the [current regtest custody path](ESPRESSOVM_WHIR_ORACLE_CUSTODY_EVAL.md) for signing requirements.

**Date**: 2026-12-20  
**Scope**: Architectural analysis for `TradeLayer-Rust`, `UTXO-Ref`, `EspressoVM`, and `zk-rusto-no-bitcoino` (WHIR backend).

---

## 1. Non-Standard Miner Lag When the UTXORef DLC Leg Unwinds

Bare **PQSB-Legacy** (`qsb2.legacy_four`, `9,987 B`, `199` ops at Level 124) is consensus-valid on stock Bitcoin but rejected by default Bitcoin Core relay policy (`-acceptnonstdtxn=0`: `scriptpubkey` on funding, `scriptsig-size` on spend).

### 1.1 Timelock Inclusion Probability

If cooperating direct-to-miner endpoints (e.g., MARA Slipstream, P2Pool v2 custom-policy pools, or private pools) control share $p$ of global hashrate, the probability that **zero** cooperating blocks are mined within a $k$-block window is $(1 - p)^k$:

| Window ($k$ blocks) | Context | $p = 5\%$ miss prob | $p = 10\%$ miss prob | $p = 20\%$ miss prob |
| --- | --- | --- | --- | --- |
| 6 blocks | UTXORef V2 test challenge CSV | 73.51% | 53.14% | 26.21% |
| 7 blocks | TradeLayer withdrawal dispute window | 69.83% | 47.83% | 20.97% |
| 144 blocks (~24h) | UTXORef V2 default challenge CSV | 0.06% | $2.5 \times 10^{-7}$ | $1.1 \times 10^{-14}$ |

### 1.2 DLC CET / Refund Asymmetry & CPFP Package Relay Trap

1. **CET non-standardness propagation:** In UTXORef's DLC submarine-swap and settlement paths, if a pre-signed Contract Execution Transaction (CET) or UTXORef settlement output pays directly to a bare PQSB-Legacy `scriptPubKey`, the **CET itself becomes non-standard** and fails public P2P mempool propagation. If the counterparty's timeout/refund path pays a standard address (P2WPKH/P2WSH/P2TR), the standard refund propagates across ~90%+ of hashrate while the bare-PQSB CET waits on niche direct-to-miner endpoints.
2. **OTS + public CPFP package refusal:** A PQSB-Legacy spend cannot be RBF-replaced without leaking one-time signature secrets, and public Bitcoin nodes will not relay a P2A (`0x51024e73`) CPFP child whose parent is non-standard. CPFP works only if the cooperating direct-to-miner endpoint accepts parent+child non-standard packages.

### 1.3 Mitigation Rule for Time-Bounded Legs

**Never place bare PQSB-Legacy on any timelocked challenge, CET, or unwind leg.** Instead:
- Keep all timelocked UTXORef / DLC unwind outputs **100% standard**: ordinary P2WSH or Espresso's **SegWit PQSB (`p2wsh_tags`, `2,686 B`, `201` ops, Level 80–88)**, which satisfies stock Bitcoin Core standard relay policy (`testmempoolaccept == true`) and propagates across 100% of global hashrate.
- Reserve bare **PQSB-Legacy (Level 124–132)** strictly for asynchronous, non-timelocked cold custody sweeps and cold user vaults.

---

## 2. Pure ZK BitVM3 vs. Pure EspressoVM Custody Responding to a ZK WHIR Proof

On stock Bitcoin (without a soft fork), BitVM3 and Espresso PQSB/EspressoVM enforce fundamentally different security properties and cannot be collapsed into a single Bitcoin script (bare Legacy PQSB uses `199/201` ops; SegWit PQSB uses `201/201` ops; wrapping PQSB in Taproot breaks post-quantum safety via the quantum-vulnerable Taproot key-path $Q$).

| Property (Stock Bitcoin, No Soft Fork) | Pure ZK BitVM3 (Garbled SNARK Verifier) | Pure EspressoVM / PQSB Vault (WHIR-Gated) |
| --- | --- | --- |
| **Standard mempool propagation** | Yes (P2TR / P2WSH) | **SegWit PQSB (`p2wsh_tags`):** Yes (Level 80–88)<br>**Legacy PQSB (`legacy_four`):** No (direct-to-miner) |
| **1-of-N L1 script validity enforcement** | Yes (optimistic challenger disproves invalid SNARK verifier on L1) | No on-chain script verifier for arbitrary ZK proofs; L1 enforces the PQSB OTS lock while EspressoVM/co-authorizer gates signing on verified WHIR proof |
| **Post-quantum L1 custody** | No (Taproot NUMS key-path $Q$ and P2WSH $N$-of-$N$ presigning both break under Shor's algorithm) | **Yes** (hash/subset OTS commitment; no Taproot key-path) |
| **Post-quantum proof soundness** | Groth16 / pairing-based SNARKs are quantum-broken; requires hash-based / WHIR-folded verifier | **Yes** when driven by a transparent, hash-based **WHIR** proof (`zk-rusto-no-bitcoino`) |

### 2.1 Evaluating Pure EspressoVM Custody + ZK WHIR + Incorporated State Oracle

A **Pure EspressoVM Custody** modality responding to a **ZK WHIR proof that incorporates the TradeLayer State Oracle** offers a high-leverage middle architecture that avoids a total Cairo rewrite while maintaining post-quantum cryptographic discipline end-to-end:

1. **L1 Custody Layer (Standard SegWit PQSB for live settlement + Legacy PQSB for cold vaults):**
   - Active UTXORef / DLC unwind vaults use **standard SegWit PQSB (`p2wsh_tags`)**, eliminating non-standard miner uptake risk during unwinds while preserving post-quantum L1 custody (no Taproot key-path).
   - Cold reserves sweep asynchronously into **Legacy PQSB (Level 124/132)** vaults.
2. **Proof Layer (Transparent Hash-Based ZK WHIR over Canonical `TradeLayer-Rust` State Commitments + Incorporated State Oracle):**
   - Instead of re-implementing TradeLayer's 36+ transaction types in Cairo, the WHIR proof binds:
     - The authenticated **State Oracle checkpoint** (Ed25519 / post-quantum ML-DSA-44 checkpoint root, network genesis, block height, and freshness window — replacing the single unverified oracle with a publicly verifiable, fraud-challengeable or multi-attestor checkpoint commitment),
     - Canonical `TradeLayer-Rust` **state-root commitments** (balances, channel obligations, withdrawal queue, deposit receipt set),
     - Deterministic **conservation & ordered payout vector verification** (exact UTXORef payout outputs, residual vault destination, fee bounds, and duplicate/replay protection).
   - Because WHIR is transparent and hash-based (post-quantum sound, no trusted setup), the proof system matches the post-quantum posture of Espresso PQSB vaults.
3. **Authorization Boundary (Explicit Security Claim):**
   - Bitcoin L1 enforces the **PQSB one-time signature** on the exact payout transaction.
   - The **EspressoVM co-authorization service / threshold signer** refuses to solve or co-sign a PQSB vault transition unless the WHIR proof verifies against the pinned program ID, state-oracle root, and exact serialized Bitcoin transaction outputs.
   - Because the WHIR proof is public and independently verifiable by every watcher and TradeLayer node (`ZkVerifyV1`), any invalid settlement attempt is immediately provable, and upgrading the WHIR circuit later from **"State Oracle + Payout Accounting"** to **"Full `TradeLayer-Rust` Block Transition"** requires **zero changes** to the L1 vault layout or user wallet flow!

---

## 3. Shedding the Fraud-Proofed State Oracle vs. Cairo vs. Rust-Canonical ZK Proving

1. **Why shed the legacy fraud-proofed state oracle over time:**
   - Legacy Type 30 (`docs/SOURCE_PROOF_LIFECYCLE.md`) inherits `tradelayer.js` economic defects, and UTXORef V2's single Ed25519 checkpoint (`UTXOREF_V2_SECURITY_MODEL.md`) allows a compromised signer to sign an invalid state unchecked by Bitcoin.
   - Per-tx-type on-chain fraud proofs for 36+ TradeLayer transaction types still require building a deterministic transition VM while adding long dispute delays and continuous challenger liveness.
2. **Why NOT a total Cairo (`zkTL`) rewrite:**
   - `docs/ZK_CAIRO_INTEGRATION.md` confirms the existing Cairo/STWO script only proves metadata binding, not TradeLayer execution, and uses an incompatible `felt252` root namespace.
   - Maintaining a parallel Cairo consensus engine recreates the dual-implementation drift eliminated by converging on `TradeLayer-Rust`.
3. **Why a Rust-canonical WHIR + Incorporated State Oracle bridge wins now:**
   - `TradeLayer-Rust` is already zero-dependency, `#![forbid(unsafe_code)]`, deterministic Rust.
   - **Stage 1 (Immediate):** Keep UTXORef/DLC unwinds 100% mempool-standard (SegWit PQSB `p2wsh_tags` + P2WSH); reserve bare PQSB-Legacy for cold non-timelocked custody; keep bounded fraud-proofed / multi-attestor state oracle checks explicit while full-consensus proving is unshipped.
   - **Stage 2 (Next):** Freeze one canonical `TradeLayer-Rust` state-root & settlement commitment shared by `ZkVerifyV1` and the **ZK WHIR** prover, bind the State Oracle checkpoint + UTXORef payout vector inside the WHIR proof, and gate **Pure EspressoVM Custody** signing strictly on verified WHIR proofs.
   - **Stage 3 (Final):** Incrementally move transition constraints from the incorporated State Oracle into Rust-compiled WHIR/zkVM block-transition proofs until the State Oracle retires completely, with zero L1 vault migration required.

---

## 4. Qualification Boundary

All existing `TradeLayer-Rust` qualification flags (`fullReferenceParity`, `transitionProofComplete`, `ConsensusReady`) remain `false`. Where EspressoVM custody gates PQSB signing on a WHIR proof, Bitcoin L1 enforces the PQSB script while WHIR proof enforcement at signing time relies on the declared EspressoVM authorization policy until an L1 verifier path is explicitly qualified.
