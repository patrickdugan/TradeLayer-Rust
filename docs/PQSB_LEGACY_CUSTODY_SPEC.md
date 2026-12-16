# TradeLayer PQSB-Legacy Post-Quantum L1 Custody & Unilateral-Exit Specification

**Status:** Production-hardened implementation in `tradelayer-core` (`#![forbid(unsafe_code)]`, zero external Cargo dependencies, verified against Bitcoin Core `v31.1.0` regtest & Bitcoin mainnet blocks `978,535` / `978,560`).

---

## 1. Architecture Specification (L1/L2 Boundary, Vault ID Indexing & OTS Invariants)

### 1.1 L1 / L2 Decoupling Boundary

TradeLayer cleanly separates **slow, post-quantum L1 custody** from **fast, off-chain L2 execution**:

| Plane | Primitives | Cadence | Responsibility |
| :--- | :--- | :--- | :--- |
| **L1 Custody Rail** | Bare **PQSB-Legacy** (`~9,987–10,000 B`, `199/201` ops), `OP_RETURN` TradeLayer payloads, `P2A` (`51 02 4e 73`) CPFP anchor, Direct-to-Miner relay | Epoch / Unilateral Exit (hours–weeks) | Collateral custody, Commit (`tl4...`), Withdraw (`tll...`, base-36 type 21), Epoch Checkpoint (`tlv...`, base-36 type 31), sovereign unilateral exit |
| **L2 Execution Channels** | Multi-use **ML-DSA-65** (FIPS 204, `1,952 B` pubkeys) or short-epoch keys, settled against TradeLayer's endogenous fee-bearing spot VWAP | Sub-second / high-frequency | Order matching, margin updates, bilateral channel revisions, VWAP settlement commitments |

#### Hard Bitcoin Consensus & Security Constraints Enforced
1. **Bare Legacy Script Only:** Every custody UTXO uses a bare Legacy `scriptPubKey` strictly bounded by `<= 10,000` bytes and `<= 201` counted non-push opcodes (including `OP_CHECKMULTISIGVERIFY` public-key charges). Wrapping in **P2SH** (violates the 520-byte `redeemScript` push cap), **P2TR** (exposes a quantum-vulnerable Taproot key-path spend), or **P2WSH** is rejected by `PqsbVaultId::from_bare_script` (`PqsbLegacyError::WrappedScriptForbidden`).
2. **Direct-to-Miner Submission (Zero Public Mempool Exposure):** Both bare PQSB-Legacy funding (`scriptpubkey` non-standard) and spending (`~1,750–1,805 B`, `OP_CODESEPARATOR` + `FindAndDelete`) transactions are rejected by Bitcoin Core's default mempool policy (`-acceptnonstdtxn=0`). All broadcasts route exclusively through `DirectMinerRelay` backends (MARA Slipstream HTTP API, private mining pool RPC, or direct block-template submission) guarded by `SafeDirectMinerSubmitter`.
3. **Strict One-Time Signature (OTS) Discipline:** Every PQSB-Legacy vault outpoint receives **at most ONE** valid spend witness over its lifetime. Re-solving or RBF-replacing a PQSB-Legacy spend is permanently forbidden (leaking a second witness over distinct digests reveals additional auxiliary preimages / scalar openings and collapses the forgery bound). Fee bumping occurs strictly via **CPFP** spending a dedicated Pay-to-Anchor (`P2A`: `0x51 0x02 0x4e 0x73`, `>= 240` sats) or change output without altering a single byte of the signed parent spend.
4. **No Plaintext Secret Storage:** Espresso's plaintext `lock.json` is replaced with authenticated **AES-256-GCM** (`src/aes_gcm.rs`, `src/pqsb_vault_store.rs`) using per-vault keys derived via **HKDF-SHA256** from an HD master seed, bound via AAD (`TLPQSBV1 || version || network || vault_id`), zeroized on `Drop`, and persisted atomically (`temp -> sync_all -> rename`).
5. **Respect the 201-Opcode & 10,000-Byte Ceilings:** Zero `OP_IF`, `OP_CLTV`, or `OP_CSV` branches are packed into the bare PQSB-Legacy script. Timelocks, cooperative vs. unilateral arbitration, and epoch rolling live cleanly at the TradeLayer L1/L2 boundary (with `nLockTime` / `nSequence` bit-31 discipline on spend transactions).

---

### 1.2 Canonical Bare-Script Vault ID Derivation & Addressing

Because bare PQSB-Legacy outputs do not carry a standard 20-byte P2PKH/P2WPKH hash, TradeLayer defines a deterministic, domain-separated, network-bound **Vault ID** over the canonical bare `scriptPubKey`:

$$\text{VaultID} = \operatorname{SHA-256}\Big(\texttt{"TL-PQSB-LEGACY-VAULT-V1\textbackslash x00"} \;\|\; \text{net\_tag} \;\|\; \operatorname{CompactSize}(|S|) \;\|\; S\Big)$$

where:
- `net_tag` is `0x00` (Mainnet), `0x01` (Testnet3/4/Signet), or `0x02` (Regtest),
- `S` is the validated bare PQSB-Legacy `scriptPubKey` (`inspect_pqsb_legacy_script(S) == Ok(...)`, `<= 10,000 B`, `<= 201` ops, exact preamble + 4 `OP_CODESEPARATOR`s + 3 `OP_CHECKMULTISIGVERIFY`s + final `OP_CHECKSIG`),
- External human-readable address uses **Bech32m** (BIP-350 constant `0x2bc830a3`) over the 32-byte digest with HRPs `tlpq` (Mainnet -> `tlpq1...`), `tltpq` (Testnet -> `tltpq1...`), and `tlrpq` (Regtest -> `tlrpq1...`).

---

### 1.3 TradeLayer Parser, Admission & Node-Ingest Changes

Three minimal, surgical changes integrate bare PQSB-Legacy custody natively into `tradelayer-core` with zero regressions to existing P2PKH/P2WPKH rules:

1. **`src/bitcoin_standard_input.rs`**:
   - Adds `BitcoinInputTemplate::PqsbLegacyBare`.
   - In `verify_selected` (shared by `check_bitcoin_standard_input` and `check_bitcoin_input_against_claimed_parent_output`), detects canonical bare PQSB-Legacy `scriptPubKey`s (`1,000..=10,000 B`) and executes full consensus verification via `pqsb_legacy::verify_pqsb_legacy_input` (push-only `scriptSig`, empty witness, exact `OP_CODESEPARATOR` + `FindAndDelete`, strict BIP-66 DER, `NULLDUMMY`, `SIGHASH_ALL (0x01)` on all 29 ECDSA checks, exact `OP_SIZE` distance bounds).
   - Returns `cosig_pubkey` (33-byte preamble co-signing key) and `cosig_digest` with `amount_signed = false` (matching Legacy `P2pkh`).
2. **`src/admission.rs`**:
   - Exports `pqsb_vault_address(network, script) -> Option<String>`.
   - Extends `Spendable` with `Spendable::PqsbLegacyBare(PqsbVaultId)` inside `classify_parent_script`. Standard P2SH/P2TR/P2WSH remain rejected (`UnauthenticatedReason::UnsupportedInputType`).
   - In `authenticate_sender`, spending input 0 of a bare PQSB-Legacy UTXO produces `AuthenticatedSender { address: vault_id.to_address(), template: BitcoinInputTemplate::PqsbLegacyBare, ... }`, binding all outputs — including the TradeLayer `OP_RETURN` payload — via `SIGHASH_ALL`.
3. **`src/node_ingest.rs`**:
   - Preserves `ADMISSION_SCOPE` (`"input0-p2pkh-p2wpkh-sighash-all"`) for backwards-compatible status surfaces and adds `PQSB_ADMISSION_SCOPE` (`"input0-p2pkh-p2wpkh-pqsb-legacy-bare-sighash-all"`).
   - Extends `output_address(network, script)` to resolve bare PQSB-Legacy outputs to their canonical `tlpq1...` / `tlrpq1...` Vault ID.
   - **Commit (`tl4... ref:0`):** A standard funding transaction creating a bare PQSB-Legacy output at `vout = 0` plus `OP_RETURN tl4... ref:0` automatically indexes `reference[0].address = "tlpq1..."` for collateral attribution.
   - **Withdraw (`tll...`, type 21) & Epoch Checkpoint (`tlv...`, type 31):** Spending that UTXO at input 0 authenticates `sender = "tlpq1..."`. Output `P2A` (`51 02 4e 73`, 4 bytes) returns `None` from `output_address`, so the CPFP fee-bump anchor never pollutes TradeLayer `reference` outputs.

---

### 1.4 Binding L2 ML-DSA-65 Channel State to a Single PQSB-Legacy L1 Vault

Each L1 vault UTXO binds to an L2 channel epoch via `EpochChannelBinding` (`src/pqsb_legacy.rs`):

$$H_{\text{epoch}} = \operatorname{SHA-256}\Big(\texttt{"TL-PQSB-L2-EPOCH-BIND-V1\textbackslash x00"} \;\|\; \text{net} \;\|\; \text{VaultID} \;\|\; \text{epoch\_id} \;\|\; H(\text{pk}_A^{\text{ML-DSA-65}}) \;\|\; H(\text{pk}_B^{\text{ML-DSA-65}}) \;\|\; \text{VWAP\_root} \;\|\; \text{NextVaultID}\Big)$$

anchored on L1 as a compact `<= 80 B` `OP_RETURN` (`tlv<epoch>,<H_epoch[0..20]_hex>`, base-36 selector `'v'` = type 31). Enforcing `NextVaultID != VaultID` guarantees fresh disjoint secrets on every rollover.

#### Architectural Comparison: Threshold MPC Settlement Triggers vs. Pre-Committed Epoch Checkpoint Vaults

| Criterion | Model A: Threshold MPC Settlement Triggers | Model B: Pre-Committed Epoch Checkpoint Vaults *(Recommended)* |
| :--- | :--- | :--- |
| **How L2 state triggers L1 spend** | A $t$-of-$n$ MPC/quorum holds secret-shared PQSB-Legacy scalar/aux secrets (or co-signing key) and cooperatively solves a single spend tx once ML-DSA-65 L2 state finalizes. | User owns a self-custodial bare PQSB-Legacy vault, pre-solves a unilateral-exit spend offline right after funding (encrypted via AES-256-GCM + `P2A`), and cooperatively rolls into a **fresh** disjoint `VaultID_{e+1}` at epoch boundaries (publishing `tlv...` + VWAP root). |
| **OTS Safety Risk** | **High coordination risk:** A Byzantine quorum partition or crash-recovery bug that triggers two concurrent solves for different L2 states breaks OTS permanently and enables witness forgery. | **Local single-writer OTS invariant:** Exactly one local vault owner (guarded by `PqsbOtsGuard` + `PqsbVaultRecord` quarantine) ever holds the PQSB secrets; unilateral exit is pre-solved once and frozen immutable. |
| **Post-Quantum Unilateral Exit** | **Weakened:** If the MPC quorum goes offline or censors, the user cannot unilaterally exit L1 without quorum liveness. Moreover, distributed MPC over SHA-1/SHA-256 preimages & non-linear secp256k1 distance solving adds severe round complexity. | **Full sovereign exit:** User holds the encrypted pre-solved unilateral exit tx at rest from block 0 of the epoch and can broadcast it directly to any cooperating miner with a `P2A` CPFP bump even if counterparty and L2 sequencers vanish. |
| **Quantum Resistance of Co-Sign Key** | If MPC only splits `P_co` (classical ECDSA), a CRQC can break `P_co` without breaking PQSB — acceptable only if PQSB secrets remain single-party or quantum-safe thresholded. | Full PQSB distance puzzle (`>= 124–132` bit hash/preimage security) protects the vault independently of `P_co`; L2 off-chain disputes use FIPS 204 **ML-DSA-65** (`1,952 B` pubkeys, quantum-safe). |
| **L1 Footprint & Latency** | 1 L1 spend per settlement; requires live MPC solving latency (`~15–50 s` at 132-bit) at close time. | 1 L1 rollover tx per epoch (amortizing thousands of ML-DSA-65 L2 VWAP updates); unilateral exit has **0 s solve latency** at emergency time because it is pre-solved offline. |

**Design Decision:** TradeLayer adopts **Model B (Pre-Committed Epoch Checkpoint Vaults)** as the default custody rail, with `EpochChannelBinding` anchoring `(VaultID_e, pk_A^{ML-DSA-65}, pk_B^{ML-DSA-65}, VWAP_root, VaultID_{e+1})` on L1. Optional threshold co-signing may guard *cooperative* fast-path routing in L2, but MUST NEVER hold unilateral power to block a user's pre-solved PQSB-Legacy L1 exit or trigger a second solve on the same vault outpoint.

---

## 2. Parameter Audit, Soundness Proofs & CUDA Solver Benchmarks

### 2.1 Why SegWit Pinned-Position / Group-Tag Techniques Do NOT Improve PQSB-Legacy

We exhaustively evaluated 11 architectural families under Bitcoin Legacy's hard consensus envelope (`<= 10,000 B`, `<= 201` ops, `<= 1,000` stack items):

1. **Zero Permutation Loss Already Achieved ($\mu = 1$):** PQSB-SegWit requires per-slot position tags because $h=8$ distance checks draw from a single unordered commitment pool, losing $\log_2(8!) = 15.30$ bits without pinning. PQSB-Legacy **already achieves $\mu = 1$** (zero permutation loss) via two zero-tag mechanisms:
   - **Triangular scalar consumption:** Commitments for slots `0, 1, 2, 3` sit under strict monotone stack caps (`clamp_1 < clamp_2 < clamp_3`), and `OP_ROLL` destructively removes each matched commitment.
   - **One-way auxiliary hash chain:** Slot 1 requires `SHA256+HASH160` ($x_e$), Slot 2 requires `HASH160` ($\operatorname{SHA256}(x_e)$), and Slot 3 requires `RIPEMD160` ($\operatorname{SHA256}^2(x_e)$), while `OP_ROLL` deletes each used dummy signature $J_e$ so subsets $X_1, X_2, X_3$ are strictly ordered and pairwise disjoint.
2. **Adding Multi-Position Nonce Slots / Tags Hurts Performance by 6×–1,200×:** Reallocating Legacy's scarce 201-opcode budget from subset slots (`1n+3s`, 199 ops) into extra nonce slots (`2n+3s`, `3n+2s`, `3n+2s+tags`, `4n+2s`) forfeits the $\binom{K}{4} \approx 2^{26.1}$ subset amplification per slot. The best tagged/multi-nonce alternative at `128.42` bits (`3n+2s-sh`, `K=126`) requires `2^36.2` nonce tries (`~57.5 s` on RTX 5090), whereas `1n+3s` at **132.00 bits** takes **`~15.5 s`** on RTX 5090 (6×–29× faster AND +3.6 bits stronger).
3. **Exact 128.00-Bit vs. 132.00-Bit Pareto Dominance Theorem:**
   - In standard secret-vector `VVVV` PQSB-Legacy, each slot's signature length `D_i` steps in whole DER bytes (8 bits/step: `D=56 -> 31.00 bits`, `D=55 -> 39.00 bits`), giving 4-slot totals of `124.00` or `132.00` bits.
   - Exact **128.00 bits** IS achievable inside `10,000 B / 201 ops` via **small-scalar `s_i = 1` overlap (`SSSS`)** (`D=(56,56,56,56)`, `t=(4,4,5)`, `K=305`, `9,979 B`, `196 ops`), where `±s_i = ±1` collapses the dual acceptance window by $2\times$ (`+1.00` bit/slot -> `32.00 × 4 = 128.00` bits) and eliminates `N_i` scalar lists.
   - However, losing the `N_i`-fold signer speedup blows up expected work to $Q_0 = 2^{39.43}$ nonces and $Q_{\text{sub}} = 2^{35.97}$ subset hashes (`2,560 s` on RTX 5080 Laptop / `~805 s` on RTX 5090).
   - **Conclusion:** Our GPU-optimized **132.00-bit `TL-Opt` (`1n+3s`)** strictly Pareto-dominates every 128–131-bit construction in the entire `10,000 B / 201 op` design space: **+4.00 bits stronger AND 52× faster**.

### 2.2 GPU-Asymmetry Parameter Rebalancing & CUDA Architecture

Because Mode 7 (nonce grinding) executes **~8–13× faster** than Mode 8/9 (subset hashing) on RTX 50-series GPUs, rebalancing script bytes from `(K, N_0)` into `(N_1, N_2, N_3)` minimizes actual wall-clock signing time rather than unweighted trial count:
- **124-bit TL-Opt:** `K=201, N=(20, 44, 46, 48), D=(56,56,56,56), t=(4,4,4)` (`10,000 B`, `199 ops`, peak stack `617`): cuts fused subset work by **-14.6%** (and sequential subset work by **-28.6%** vs baseline) while keeping security identically `124.00` bits.
- **132-bit TL-Opt (Recommended for `>=128-bit` & `132-bit`):** `K=222, N=(46, 26, 27, 28), D=(55,56,56,56), t=(4,4,4)` (`10,000 B`, `199 ops`, peak stack `628`): trims total signing time by **-9.6%** vs baseline Mode 8 while maintaining `132.00` bits.

#### CUDA Solver Engineering (`adapters/pqsb-legacy-cuda/pqsb_legacy_solver.cu`)
1. **Zero Elliptic-Curve Math in Inner Loops:** Both Mode 7 and Mode 8/9 compute purely SHA-256 midstate continuations + 256-bit mod-$n$ subtraction (`legacy_double`) + binary search over sorted `±s_j mod n` tables. Secp256k1 point arithmetic executes **once** at witness assembly (`build_script_sig`) for the winning solution.
2. **Fixed Espresso Limitations:**
   - Supports **multi-output TradeLayer spends** (up to `MAX_TAIL_BLOCKS = 8` = `512 B` tail: payout P2WPKH + TradeLayer `OP_RETURN` + `P2A` anchor + change) via precomputed `K+W` schedules (`tail_kw`) rather than Espresso's `<= 119 B` 1-output cap.
   - Enforces **BIP-68 bit-31 `nSequence`** (`seq |= 0x8000_0000`) unconditionally in v2 transactions so relative timelocks can never trigger.
3. **Blackwell (`SM 12.0`) Optimizations:**
   - `__shared__` memory caching of sorted scalar tables (`s_keys`, `s_kid`) with 8 nonces/thread grid-stride amortization -> **`2.25×` speedup** (`607 M/s -> 1,364 M/s` on 1-output Mode 7).
   - **Mode 9 Fused 3-Component Tiled Kernel:** evaluates `z1(X)` **once** per subset candidate $X \in \binom{[K]}{4}$ and checks all three components `(C1, C2, C3)` in a single pass with **0 bytes register spills** (`ptxas -v`: `kernel_nonce_multi` = `56 regs / 0 spills`; `kernel_fused_tiles<4>` = `94 regs / 0 spills`; `kernel_fused_tiles<5>` = `109 regs / 0 spills`).
   - **Persistent `--daemon` Mode:** retains CUDA context and Blackwell PTX JIT across jobs (`PING`/`NONCE`/`SUBSET`/`QUIT`), eliminating `~1.36 s` per-sign cold-start latency.

### 2.3 Exact Measured Benchmark Table (RTX 5080 Laptop `SM 12.0` + RTX 5090 Scaling)

Measured on **NVIDIA GeForce RTX 5080 Laptop GPU** (`SM 12.0`, 60 SMs, 100 W TGP, CUDA 12.8 PTX-JIT via `vramorama`) on a realistic **140-byte 3-output TradeLayer spend** (`P2WPKH payout + OP_RETURN withdrawal + P2A anchor`, 4 tail SHA-256 blocks vs. 2 for 1-output). Exact theoretical 1-output vs 3-output SHA-256 block ratio is $3/5 = 0.600$; measured ratio is $829.6 / 1364 = 0.608$ (near-100% ALU saturation). RTX 5090 desktop estimates use the conservative empirical 1-output scaling factor $4.34\text{B} / 1.364\text{B} = 3.18\times$.

| Profile & Kernel | Bits | Script (B / ops) | $Q_0$ (nonces) | $Q_{\text{sub}}$ (subsets) | Mode 7 Rate (RTX 5080M) | Subset Rate (RTX 5080M) | Expected Time (RTX 5080M) | Expected Time (RTX 5090 est.) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **124-bit Baseline** *(1-out 34 B ref)* | `124.00` | `9,987 / 199` | $2^{27.57}$ | $2^{27.59}$ | `1,364 M/s` | `94.9 M/s` (M9) | **`2.27 s`** *(0.15 + 2.12)* | **`0.71 s`** |
| **124-bit Baseline** *(3-out TL, M8 seq)* | `124.00` | `9,987 / 199` | $2^{27.57}$ | $2^{27.84}$ | `736.5 M/s` | `104.1 M/s` (M8) | **`2.59 s`** *(0.27 + 2.32)* | **`0.81 s`** |
| **124-bit Baseline** *(3-out TL, M9 fused)* | `124.00` | `9,987 / 199` | $2^{27.57}$ | $2^{27.59}$ | `736.5 M/s` | `94.9 M/s` (M9) | **`2.39 s`** *(0.27 + 2.12)* | **`0.75 s`** |
| **124-bit TL-Opt** *(3-out TL, M9 fused)* | `124.00` | `10,000 / 199` | $2^{28.07}$ | $2^{27.36}$ | `752.8 M/s` | `94.9 M/s` (M9) | **`2.19 s`** *(0.37 + 1.81)* | **`0.69 s`** |
| **128-bit Exact SSSS** *(3-out TL, M8)* | `128.00` | `9,979 / 196` | $2^{39.43}$ | $2^{35.97}$ | `784.5 M/s` | `41.0 / 53.0 M/s` | **`2,560 s`** *(42.7 min)* | **`804.7 s`** |
| **132-bit Baseline** *(3-out TL, M8 seq)* | `132.00` | `10,000 / 199` | $2^{35.14}$ | $2^{28.56}$ | `771.2 M/s` | `73.3 M/s` (M8) | **`54.40 s`** *(49.00 + 5.40)* | **`17.10 s`** |
| **132-bit Baseline** *(3-out TL, M9 fused)* | `132.00` | `10,000 / 199` | $2^{35.14}$ | $2^{28.27}$ | `771.2 M/s` | `86.7 M/s` (M9) | **`52.73 s`** *(49.00 + 3.73)* | **`16.57 s`** |
| **132-bit TL-Opt** *(3-out TL, M9, Rec.)* | `132.00` | `10,000 / 199` | $2^{35.14}$ | $2^{28.21}$ | `829.6 M/s` | `87.2 M/s` (M9) | **`49.20 s`** *(45.64 + 3.56)* | **`15.46 s`** |

- **GPU-vs-CPU Exact Equivalence (`--selftest`):** Mode 7 (`D=58`, `n=65,536`): `68/68` hits matched (`PASS`). Mode 9 Fused 3-comp tiled (`D=58`, `n=32,768`, `12,545` tile items): `67/67` hits matched (`PASS`).

### 2.4 Soundness & Non-Malleability Proof of Optimizations

We prove that **none** of our parameter or solver optimizations weakens the classical/quantum forgery bound or opens any script-malleability / witness-mutation bypass:

1. **Invariance of the Per-Try Forgery Bound:** For an unspent vault with hidden scalar commitments $H_{\text{SHA1}}(\Sigma_{i,j})$ and hidden auxiliary preimages $C_e = \operatorname{HASH160}(\operatorname{SHA256}(x_e))$, an adversary without preimages has **at most 1** public choice per slot (finding a preimage of any committed $H_{\text{SHA1}}(\Sigma_{i,j})$ or $C_e$ requires $2^{160}$ SHA-1/HASH160 work, and quantum Grover search still requires $\approx 2^{80}$ sequential evaluations on 160-bit hashes). Crucially, the forgery probability per digest trial depends **exclusively** on the DER length bounds $D_i$ (and whether $s_i = 1$) via $\prod_{i=0}^3 (p_{\le}(D_i) + \delta(D_i))$ — it is **mathematically independent** of $(K, N_0, N_1, N_2, N_3)$ because the adversary does not know the unrevealed scalars or preimages! Thus rebalancing $(K, N_i)$ from Baseline to `TL-Opt` changes the forgery bound by **0.000 bits** (`124.00 -> 124.00` and `132.00 -> 132.00`).
2. **Exact Semantic Equivalence of Solver Optimizations:**
   - **Precomputed `tail_kw` & Mode 9 Fused Search:** Only changes *how fast* the honest signer evaluates Bitcoin's exact double-SHA-256 `SIGHASH_ALL` digest over `FindAndDelete(V, X)`. Because `Mode 9` returns candidate indices `(X, j)` that are then re-verified and assembled by the full consensus script verifier (`verify_pqsb_legacy_input`), any candidate accepted by the solver is bit-for-bit identical to a candidate found by brute force (empirically proven `68/68` and `67/67` against CPU reference).
   - **BIP-68 Bit-31 `nSequence` Grinding:** Restricts the signer's search space to the upper half $[2^{31}, 2^{32}-16]$ (`2^31 - 16` values per `nLockTime`), leaving `> 2^60` total nonces across safe past timestamps while guaranteeing `SEQUENCE_LOCKTIME_DISABLE_FLAG` is set. It imposes zero relaxation on consensus validation.
3. **Witness-Mutation & Script-Malleability Resistance (Including Empirical `OP_MIN` Clamp Finding):**
   - `OP_DEPTH <N> OP_EQUALVERIFY` pins exact push count (`57` items for `VVVV`).
   - Every committed 20-byte hash (`scalar_coms` and `aux_coms`) is strictly screened by `is_strict_der_signature(&c) == false` during keygen so `FindAndDelete` can never delete a commitment byte sequence.
   - All 29 `OP_CHECKSIG`/`OP_CHECKMULTISIG` checks enforce strict BIP-66 DER, `NULLDUMMY`, and `SIGHASH_ALL (0x01)`, committing to all outputs (`payout`, `OP_RETURN`, `P2A`).
   - **Empirical Fuzzer Discovery & Zero-Opcode Fix (`OP_MIN` Boundary TXID Malleability):** During live Bitcoin Core `v31.1.0` consensus fuzzing, our harness caught a subtle TXID-malleability vector in Espresso's reference `OP_MIN` scalar clamp: whenever an honest solve selects the deepest scalar `j_i == N_i - 1` (probability $\approx 10\text{–}14\%$ across 4 slots), `honest_mi == clamp`, so any observer can mutate `mi` to any `mi' > clamp` (`min(mi', clamp) == clamp`) and obtain a second consensus-valid Legacy `scriptSig` with a **different TXID** (breaking unconfirmed `P2A` CPFP child outpoints without breaking `SIGHASH_ALL` output commitments!). TradeLayer closes this completely with **0 extra bytes and 0 extra opcodes** by excluding `j_i == N_i - 1` in `sorted_scalar_table` and rejecting `j_i == N_i - 1` in `build_script_sig` (guaranteeing `honest_mi < clamp` strictly, so `min(mi, clamp)` has a **unique** valid index in every slot!).
   - **Empirical Verification:** With this fix active, **157/157** witness/`scriptSig`/transaction mutations were rejected (`0` false accepts) directly by live **Bitcoin Core `v31.1.0`** consensus (`fixtures/pqsb_legacy_regtest_report.json`), and **130+/130+** mutations were independently rejected by our pure-Rust consensus verifier (`tests/pqsb_legacy.rs`).

---

## 3. Code Modules, Diffs & Verified Test Artifacts

| Path | Role | Verification |
| :--- | :--- | :--- |
| `src/sha1.rs` | Zero-dep FIPS 180-4 SHA-1 for `OP_SHA1` scalar commitments | NIST FIPS 180-4 KATs (`cargo test`) |
| `src/aes_gcm.rs` | Zero-dep FIPS 197 AES-256, NIST SP 800-38D AES-256-GCM, HMAC/HKDF-SHA256, constant-time compare, `zeroize_bytes` | NIST Test Cases 13–16 & RFC 5869 KATs |
| `src/hash256.rs` | Added `Sha256Hasher` midstate cloning for ~100× faster pure-Rust CPU solving | Unit + regtest solve tests |
| `src/secp256k1.rs` | Added PQSB algebraic helpers (`PQSB_FIXED_R_BE`, `pqsb_distance_sign/items`, `pqsb_recover_dummy_pubkey`, RFC 6979 low-S co-sig) | Verified on real Bitcoin mainnet block 978,560 |
| `src/pqsb_legacy.rs` | Parameter profiles (`124/128/132/TL-Opt/Regtest`), canonical `PqsbVaultId` + Bech32m, bare-script recognizer, full Legacy VM verifier (`OP_CODESEPARATOR` + `FindAndDelete`), HD keygen, midstate CPU solver, `EpochChannelBinding`, `PqsbOtsGuard` | Mainnet blocks 978,535/978,560 + Regtest + 130+ fuzz mutations |
| `src/pqsb_vault_store.rs` | AES-256-GCM `TLPQSBV1` vault persistence, atomic disk write, `seal_presolved_exit` with OTS quarantine, `build_cpfp_p2a_child_plan` | Roundtrip, tamper/wrong-seed denial, zero-plaintext check |
| `src/pqsb_relay.rs` | `DirectMinerRelay` trait, `MaraSlipstreamClient`, `PrivatePoolRpcClient`, `SafeDirectMinerSubmitter` (local verify + bit-31 check + public-mempool denial + retry-safe OTS journal) | Public-mempool denial, idempotent retry + bumped CPFP, RBF quarantine |
| `src/bitcoin_standard_input.rs`, `src/admission.rs`, `src/node_ingest.rs` | Native `BitcoinInputTemplate::PqsbLegacyBare` verification, canonical `tlpq1...`/`tlrpq1...` sender & `ref:0` output Vault ID attribution, `P2A` exclusion | Live Bitcoin Core `v31.1.0` mined blocks 106 & 107 admitted end-to-end |
| `adapters/pqsb-legacy-cuda/pqsb_legacy_solver.cu` | Blackwell-optimized CUDA solver (Mode 7 multi-output + shared keys, Mode 8/9 fused 3-comp tiled, `--selftest`, `--bench`, `--daemon`) | RTX 5080 Laptop `SM 12.0` (`68/68` & `67/67` hit match + full benchmarks) |
| `adapters/pqsb-legacy-regtest/regtest_pqsb_suite.py` | Live Bitcoin Core `v31.1.0` (`-acceptnonstdtxn=0`) regtest harness + 157-mutation consensus fuzzer | 157/157 mutations rejected (`0` false accepts); Commit & Withdraw+P2A mined |
| `tests/pqsb_legacy.rs` & `fixtures/pqsb_legacy_*` | End-to-end Rust integration tests + real mainnet & Bitcoin Core 31.1 regtest block fixtures | `cargo test` + `scripts/check_rust_supply_chain.py` PASS |

---

## 4. Explicit Threat-Model Checklist & Residual Assumptions

| Threat / Assumption | Current Mitigation | Residual Risk & Operational Playbook |
| :--- | :--- | :--- |
| **1. Future BIP-361 (ECDSA Deprecation / Quantum Sunset) Migration** | Bare PQSB-Legacy vaults are self-contained per-epoch UTXOs with explicit `next_epoch_vault_id` rollover. | PQSB-Legacy still executes `OP_CHECKSIG` / `OP_CHECKMULTISIG` opcodes on secp256k1 (even though security relies on hash preimages & distance puzzles rather than ECDLP). If Bitcoin activates a BIP-361-style soft fork disabling legacy ECDSA spends after a sunset height $H_{\text{sunset}}$, TradeLayer MUST enforce a mandatory **Epoch Migration Window** ($H_{\text{sunset}} - 4,320$ blocks) rolling all active PQSB-Legacy vaults into native post-quantum witness outputs (e.g., `OP_CHECKSLHDSA` / `OP_CHECKMLDSA`) and halt new PQSB-Legacy commits once $H > H_{\text{sunset}} - 1,440$. |
| **2. Direct-to-Miner Censorship / Pool Unavailability** | `DirectMinerRelay` abstracts across multiple independent backends (`MaraSlipstreamClient`, `PrivatePoolRpcClient`, solo Stratum v2 template). `SafeDirectMinerSubmitter` allows **unlimited bit-identical retries** of the exact same immutable parent spend across multiple pools while bumping CPFP child fees via `P2A`. | Because bare PQSB-Legacy transactions cannot enter default P2P mempools, liveness depends on at least one non-censoring cooperating miner/pool accepting non-standard transactions. **Mitigation:** Configure >= 3 geographically/jurisdictionally independent direct-to-miner endpoints (e.g., MARA Slipstream + F2Pool/Foundry private RPC + independent Stratum v2 miner), monitor inclusion latency, and escalate `P2A` CPFP child fee rates automatically without ever re-solving the parent. |
| **3. Unclamped Auxiliary Index Selection (Espresso Formal-Proof Gap)** | Enforced `OP_DEPTH`, pairwise-disjoint `OP_ROLL`, one-way hash chain (`SHA256+HASH160` -> `HASH160` -> `RIPEMD160`), and verified 157/157 Bitcoin Core v31.1.0 + 130+ Rust mutations (including boundary/out-of-range `idx` probes). | As noted in Espresso's `Paper/introspection-pqsb.tex` (`app:legacy-conformance`), auxiliary `OP_PICK`/`OP_ROLL` indices are not explicitly `OP_MIN`-clamped to the auxiliary list region (saving 12 opcodes to stay within `<= 201`). Any out-of-range reach into scalar commitments or witness stack fails because commitments are 20-byte hashes with distinct hash chains (`SHA1` vs `SHA256+HASH160`) and `FLOOR_BYTE (0x42)` separates regions; however, a full machine-checked formal proof over Bitcoin's full legacy Script semantics remains an open research item. |
| **4. SHA-1 Preimage & Second-Preimage Assumption** | `OP_SHA1` is used strictly for 20-byte commitment preimage binding (`SHA1(Sigma)`), never collision resistance. | No practical preimage attack exists against SHA-1 (best known theoretical preimage complexity remains $\approx 2^{160}$ classical / $2^{80}$ Grover). Still, `OP_SHA1` is an older primitive chosen solely because it saves script opcodes/bytes vs `OP_SHA256`; monitor cryptanalysis and migrate to native PQ opcodes post-soft-fork. |
| **5. P2A CPFP Pinning & Package Relay Edge Cases** | `P2A` (`51 02 4e 73`) enforces 240-sat dust floor and anyone-can-spend 0-witness input; parent spend is never sent to public mempool. | Because `P2A` is anyone-can-spend, if a cooperating pool leaks the parent spend into a third-party mempool before mining, an attacker could attach a low-fee child to pin the `P2A` output (V3/TRUC rules only mitigate pinning in public mempools, while non-standard bare parents bypass mempool entirely). **Mitigation:** Submit `[parent, cpfp_child]` **atomically as a single package** to trusted direct-to-miner endpoints (`submit_spend_package`) and avoid exposing the parent without an adequate CPFP child already attached. |
| **6. Pre-Solved Exit Destination / Key Hygiene & OTS Crash Recovery** | AES-256-GCM encrypted `TLPQSBV1` store with atomic write (`temp -> sync_all -> rename`) and pre-I/O OTS journaling in `SafeDirectMinerSubmitter`. | If a user pre-solves an offline unilateral exit pointing to destination address `D_exit`, losing the private key to `D_exit` (or having `D_exit` compromised) CANNOT be fixed by re-solving the vault spend once ANY prior spend was exposed — only if the pre-solved exit was **never revealed** outside the encrypted local store could an owner safely discard and solve a fresh spend. Treat `D_exit` with the same cold-storage security as the HD master seed (ideally itself a fresh PQSB-Legacy vault or hardware cold key) and persist the OTS submission journal durably on disk before every network call. |
| **7. Legacy `SIGHASH_ALL` Amount Non-Commitment & Script-Number Malleability** | `AuthenticatedSender.parent_amount_is_signed = false` explicitly surfaces Legacy's non-commitment to input satoshi value; `j_i < N_i - 1` eliminates `OP_MIN` clamp TXID malleability. | Unlike BIP-143 SegWit, Legacy `SIGHASH_ALL` does not hash the spent UTXO's satoshi amount (only its outpoint + full scriptCode + all output values), and bare Legacy `scriptSig` bytes enter the TXID (note: non-minimal push/scriptnum encodings are blocked by `SCRIPT_VERIFY_MINIMALDATA` in standardness/miner policy, though not soft-fork consensus; direct-to-miner atomic `[parent, cpfp_child]` submission eliminates third-party mempool malleation). TradeLayer nodes MUST always source parent UTXO values from verified block/UTXO state, and signers MUST verify the exact funded UTXO amount on-chain before sealing a pre-solved exit. |
