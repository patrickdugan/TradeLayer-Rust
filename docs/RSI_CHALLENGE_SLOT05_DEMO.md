# TradeLayer Slot 0x05 (`tl-rsi-challenge-v1`): CompactRSI Verifiable Research Challenges & ZK Token Payouts

## Architecture Overview
TradeLayer Slot `0x05` extends the post-quantum Keccak-WHIR (Johnson 128-bit provable decoding bound) clearing stack from pure-BTC payments (Slot `0x04`) to **verifiable multi-dimensional research jobs** modeled directly on `CompactRSI`:

1. **Verifiable Research Task Graph (DAG in R1CS):**
   - Each challenge pins a topological Directed Acyclic Graph of $V \in [1, 8]$ research stages (default 4-gate CompactRSI synapse: `ingest-preflight-g_inf -> train-looped-core -> bpd-spectral-probe -> pareto-localmax-certify`).
   - Inside the Goldilocks R1CS circuit (`tl-rsi-challenge`), every node proves an exact 24-bit non-negative score gate (`score_q[v] >= min_score_q[v]`) and computes an exact 2-block FIPS 180-4 SHA-256 chain binding `(node_id, parent0, parent1, score_q, H_{parent0}, H_{parent1}, artifact_hash_v)`, wiring the sink output bit-for-bit to public `task_graph_root`.
2. **Verifiable $D$-Dimensional Local Maxima ($D \ge 3$) & Pareto Skyline Benchmarks:**
   - Evaluates a pinned, non-separable multi-modal $D$-dimensional benchmark surface $F_\Theta(\mathbf{x})$ with quartic bimodal wells and cross-dimensional interaction couplings $q_{i,j}(x_i - r_i)(x_j - r_j)$ **directly inside the R1CS circuit** (zero floating-point drift, zero oracle trust).
   - Proves interior grid validity (`1 <= x*_d <= G - 2`), peak floor clearance (`F(x*) >= min_peak_score`), and **exhaustive hard-wired neighborhood domination** (`F(x*) - F(x* + delta) >= strict_margin` via exact 32-bit range decomposition):
     - **3D (`CH-01-looped-3d-moore26`):** All **$3^3 - 1 = 26$ Moore neighbors**
     - **4D (`CH-04-pareto-4d-moore80`):** All **$3^4 - 1 = 80$ Moore neighbors**
     - **5D (`CH-05-manifold-5d-moore242`):** All **$3^5 - 1 = 242$ Moore neighbors**
     - **6D (`CH-06-highdim-6d-axial72`):** All **$2D + 2D(D-1) = 72$ Axial + Pairwise Diagonal neighbors**
   - Simultaneously proves **$D$-dimensional Pareto skyline non-dominance** against 4 pinned CompactRSI baseline families (`scratch_small`, `kl_distilled`, `native_ptq`, `dense_m0`) via one-hot witness dimension selectors plus convex-hull scalarization lift.
3. **Zero-Knowledge Peak Nullifiers & Front-Running Protection:**
   - In-circuit single-block SHA-256 nullifier `job_nullifier = SHA256("TL_RSI_NULL_V1\0" || challenge_id || coords_8B)` prevents duplicate payouts for the same discovered peak while hiding exact coordinates (`coords`) and artifact hashes under `--zk` (`Mode::ZeroKnowledge`).
   - Binding `worker_address` directly into the WHIR Fiat-Shamir `DomainSeparator` transcript prevents miners or relayers from hijacking payouts.

## Compact OP_RETURN Wire Protocol (`0x30..=0x33`, Types `48..=51`)
All compact frames fit comfortably inside Bitcoin Core's legacy `<= 80 B` `OP_RETURN` ceiling:

| Frame | Type / Byte | Compact / Full | Actor | Consensus Effect |
| --- | --- | --- | --- | --- |
| `RSI_CHALLENGE_CREATE` | `48` / `0x30` | `71 B` / `71 B` | Sponsor | Locks `bounty_amount` into `~zkr:<challenge_id>`, commits `worker_bond_amount`, `expiry_height`, `max_claims`, `benchmark_dim (3..=8)`, and `policy_hash`. |
| `RSI_JOB_CLAIM` | `49` / `0x31` | `39 B` / `67 B` | Researcher | Stakes `worker_bond_amount` into `~zkr:<challenge_id>` committing `job_commitment`; blocks premature Sponsor close during claim window. |
| `RSI_JOB_SETTLE` | `50` / `0x32` | `71 B` / `99 B` | Any Relayer / Worker | Verifies `TLRC` 128-bit Keccak-WHIR proof in isolated subprocess; consumes `job_nullifier`, pays deterministic tokens from `~zkr:` to `worker_address`, and returns staked bond. |
| `RSI_CHALLENGE_CLOSE` | `51` / `0x33` | `7 B` / `35 B` | Sponsor / Anyone post-expiry | Slashes expired abandoned worker bonds to Sponsor and refunds remaining unspent bounty once expired (or zero active claims). |

## Measured Benchmarks (`tl-rsi-challenge bench`, Pinned `worldfnd/whir @ 933192ec`, 128-bit Keccak-Johnson, `pow=20`)
Full telemetry JSON: [TL_RSI_CHALLENGE_SLOT05_BENCHMARKS.json](./TL_RSI_CHALLENGE_SLOT05_BENCHMARKS.json)

| Challenge Preset | Dim / Neighbors | DAG Nodes | R1CS Constraints (Padded) | Mode | Proof Size | CPU Prover | CPU Verifier | Verified Payout |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `CH-01-looped-3d-moore26` | 3D / 26 Moore | 4 | 231,224 (262,144) | `Standard` | 102,995 B (100.6 KiB) | 13,490 ms | 1,059 ms | 4,787 atoms |
| `CH-01-looped-3d-moore26` | 3D / 26 Moore | 4 | 231,224 (262,144) | `ZeroKnowledge` | 210,835 B (205.9 KiB) | 12,176 ms | 546 ms | 4,787 atoms |
| `CH-04-pareto-4d-moore80` | 4D / 80 Moore | 4 | 234,039 (262,144) | `Standard` | 103,251 B (100.8 KiB) | 6,021 ms | 423 ms | 5,000 atoms |
| `CH-04-pareto-4d-moore80` | 4D / 80 Moore | 4 | 234,039 (262,144) | `ZeroKnowledge` | 211,635 B (206.7 KiB) | 14,047 ms | 1,319 ms | 5,000 atoms |
| `CH-05-manifold-5d-moore242` | 5D / 242 Moore | 4 | 243,008 (262,144) | `Standard` | 102,195 B (99.8 KiB) | 11,790 ms | 807 ms | 5,000 atoms |
| `CH-05-manifold-5d-moore242` | 5D / 242 Moore | 4 | 243,008 (262,144) | `ZeroKnowledge` | 211,475 B (206.5 KiB) | 6,154 ms | 309 ms | 5,000 atoms |
| `CH-06-highdim-6d-axial72` | 6D / 72 Axial+Pair | 4 | 234,341 (262,144) | `Standard` | 102,323 B (99.9 KiB) | 4,413 ms | 422 ms | 5,000 atoms |
| `CH-06-highdim-6d-axial72` | 6D / 72 Axial+Pair | 4 | 234,341 (262,144) | `ZeroKnowledge` | 212,563 B (207.6 KiB) | 3,235 ms | 246 ms | 5,000 atoms |

## Consensus & Supply-Chain Invariants
- Zero third-party Cargo crates and `#![forbid(unsafe_code)]` in `TradeLayer-Rust` (Rust `1.90.0` offline compliant).
- Backward-compatible `TLRG\x08` Registry snapshots (byte-identical `TLRG\x01..TLRG\x07` when no Slot `0x05` state exists).
- Exact 1:1 custody conservation between `~zkr:<challenge_id>` Ledger balances and `bounty_remaining + sum(active_claim_bonds)`.
- Full multi-node deterministic replay (`RecordedZkVerifier`) and durable reorg rollback verified.
