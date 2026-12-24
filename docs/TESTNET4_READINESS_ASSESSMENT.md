# Public Bitcoin Testnet4 Scope & Readiness Assessment

> **Evidence & Qualification Boundaries (Read First):**
> - **Public Bitcoin Testnet4 scope:** All live public Testnet4 interactions in this assessment were strictly **read-only observations** (`allow_public_broadcast = false`, `public_testnet4_broadcast_executed = false`, zero transactions broadcast, zero live funds).
> - **Local policy & package-relay rehearsal scope:** All transaction signing, `submitpackage` P2A/CPFP fee-spike rescues, 6-block/8-block deep reorgs, BIP94 time-jump/MTP drills, and `-disablewallet=1` `verifychain 4 0` runs executed on an isolated disposable **Bitcoin Core `/Satoshi:31.1.0/`** node (`-acceptnonstdtxn=0 -minrelaytxfee=0.00010000 -networkactive=0 -connect=0`, zero external peers).
> - **Custody enforcement boundary:** Withdrawal authorization remains **off-chain proof-gated custody** (`offchain-6proof-whir-gated-espresso-signer-quorum`), **not** Bitcoin L1 script-enforced proof verification (`bitcoin_l1_script_enforced_proof_verification = false`).
> - **Qualification verdict:** **`NO-GO` for public Bitcoin Testnet4 broadcast.** Every qualification flag (`public_testnet4_qualified`, `public_testnet4_broadcast_authorized`, `production_qualified`, `mainnet_funded_verdict_binding`, `custody_authorized`, `bitvm3_onchain_verified`, `ConsensusReady`, `fullReferenceParity`, `transitionProofComplete`, `bitcoin_enforced_proof_verification`, `full_economic_transition_proved`) remains strictly **`false`**.

---

## 1. Executive Summary & Artifacts

Starting from the banked isolated Signet baseline (`TradeLayer-Rust` PR #164 @ `a67ffa7f2471af1631f0b55a19550f7553ce49d2`), this track evaluates what is empirically verified today versus what remains strictly blocking before TradeLayer's SegWit PQSB + 2-of-2 CSV=7 Guardian + 6-proof Spartan-WHIR EspressoVM custody stack can safely run on **public Bitcoin Testnet4 (BIP94)**.

| Artifact | Path | Purpose / Status |
| --- | --- | --- |
| Zero-Dependency Readiness Module | [`adapters/pqsb-espresso-bridge/testnet4_readiness.py`](../adapters/pqsb-espresso-bridge/testnet4_readiness.py) | Stdlib-only live Testnet4 fetcher, full BIP94 header/PoW/MTP/retarget auditor, `tl/chain-freshness/v2` compatibility & gap analyzer, P2A/CPFP fee calculator |
| Live Readiness E2E Harness | [`adapters/pqsb-rollover-regtest/testnet4_readiness_e2e.py`](../adapters/pqsb-rollover-regtest/testnet4_readiness_e2e.py) | Part A live public Testnet4 snapshot + Part B live Bitcoin Core 31.1 `-acceptnonstdtxn=0` P2A/CPFP `submitpackage`, deep-reorg, BIP94/MTP & `verifychain 4 0` rehearsal |
| Scrubbed Readiness JSON Receipt | [`fixtures/testnet4_readiness_report.json`](../fixtures/testnet4_readiness_report.json) | 53,354 B (`status: "PASS"`, zero host paths/secrets, all qualification flags `false`) |
| Offline Verification & Mutation Suite | [`adapters/pqsb-espresso-bridge/test_testnet4_readiness.py`](../adapters/pqsb-espresso-bridge/test_testnet4_readiness.py) | Offline cryptographic re-verification of committed Testnet4 headers + negative PoW/nBits/timewarp/MTP/genesis/broadcast-gate mutation controls |

---

## 2. Part A — Live Public Bitcoin Testnet4 Snapshot & BIP94 Header Audit

Fetched read-only from `https://mempool.space/testnet4/api` (`fetched_at_unix = 1798081215`, `allow_public_broadcast = false`):

- **Pinned Genesis (Height `0`):** `00000000da84f2bafbbc53dee25a72ae507ff4914b867c565be350b0da8bf043` (`nBits = 0x1d00ffff`, `timestamp = 1714777860`, PoW valid, within both Testnet4 and Signet circuit limits).
- **Live Public Tip (Height `168,034`):** `0000000000588de3cdaa6d11f57a0bff904415412cc03e682ac0d65393a59185` (`nBits = 0x1d00ffff`, `timestamp = 1798087430`, exact BIP113 MTP = `1798083826`, `tip_time - MTP = +3,604 s`).
- **Live Mempool Snapshot:** `42` unconfirmed transactions, `9,720 vB`, `67,745` sats total fees; recommended fees = **`1 sat/vB`** across `minimumFee`, `economyFee`, `hourFee`, `halfHourFee`, and `fastestFee`.
- **Latest BIP94 Retarget Boundary (Epoch `83`, `167,327 -> 167,328`, `83 × 2016`):**
  - `167,327` (`0000000052415bb2...`): `timestamp = 1797749735`, `nBits = 0x1d00ffff` (min-diff reset).
  - `167,328` (`000000000000000005f9431a...`): `timestamp = 1797749135`, `nBits = 0x1901a4ac` (**`2,613,663,798.08×`** harder than min-diff).
  - **Timestamp delta = `-600 s`** — sitting **literally on the exact BIP94 timewarp guard floor (`ts[2016*k] >= ts[2016*k - 1] - 600 s`)**, verified `PASS`.

### Empirical Live 20-Block Testnet4 Window (`168,015 .. 168,034`)

All 20 contiguous 80-byte raw headers passed `SHA256d`, canonical compact target decode, `hash <= target(nBits)`, `target <= 0x1d00ffff`, `prev_block_hash` chain continuity, and exact 11-block BIP113 `time > MTP` checks (on all 9 blocks `168,026 .. 168,034` with 11 predecessors in-window):

| Height | Block Hash (prefix) | Timestamp | `Δt` (s) | BIP113 MTP | `t - MTP` (s) | `nBits` | Min-Diff? | Tx Count |
| ---: | --- | ---: | ---: | ---: | ---: | --- | :---: | ---: |
| 168,015 | `00000000eb5efd41...` | 1798079018 | — | — | — | `1d00ffff` | Yes | 2 |
| 168,016 | `00000000c264ecbd...` | 1798080219 | `+1201` | — | — | `1d00ffff` | Yes | 1 |
| **168,017** | **`000000000000000090ea...`** | **1798074218** | **`-6001`** | — | — | **`1901a4ac`** | **No (`2.61B×`)** | **94** |
| 168,018 | `0000000072f8ad37...` | 1798075419 | `+1201` | — | — | `1d00ffff` | Yes | 1 |
| 168,019 | `0000000009df8e6f...` | 1798076620 | `+1201` | — | — | `1d00ffff` | Yes | 1 |
| 168,020 | `0000000004eb0b40...` | 1798077821 | `+1201` | — | — | `1d00ffff` | Yes | 1 |
| 168,021 | `000000000ee4f66b...` | 1798079022 | `+1201` | — | — | `1d00ffff` | Yes | 1 |
| 168,022 | `0000000007127a99...` | 1798080223 | `+1201` | — | — | `1d00ffff` | Yes | 1 |
| 168,023 | `000000000064e4ae...` | 1798081424 | `+1201` | — | — | `1d00ffff` | Yes | 1 |
| 168,024 | `0000000047ea6934...` | 1798082625 | `+1201` | — | — | `1d00ffff` | Yes | **11** |
| 168,025 | `00000000a1782f14...` | 1798083826 | `+1201` | — | — | `1d00ffff` | Yes | **15** |
| 168,026 | `00000000059a7d69...` | 1798085027 | `+1201` | 1798079022 | `+6005` | `1d00ffff` | Yes | **27** |
| 168,027 | `000000008bc73adc...` | 1798086228 | `+1201` | 1798080219 | **`+6009`** | `1d00ffff` | Yes | **29** |
| **168,028** | **`000000000000000062be...`** | **1798080224** | **`-6004`** | **1798080223** | **`+1`** | **`1901a4ac`** | **No (`2.61B×`)** | **76** |
| 168,029 | `00000000059bce63...` | 1798081425 | `+1201` | 1798080224 | `+1201` | `1d00ffff` | Yes | 1 |
| 168,030 | `0000000002336f71...` | 1798082626 | `+1201` | 1798081424 | `+1202` | `1d00ffff` | Yes | 1 |
| 168,031 | `000000000cf09e14...` | 1798083827 | `+1201` | 1798081425 | `+2402` | `1d00ffff` | Yes | 1 |
| 168,032 | `000000000c7bad59...` | 1798085028 | `+1201` | 1798082625 | `+2403` | `1d00ffff` | Yes | 1 |
| 168,033 | `000000000217fe7b...` | 1798086229 | `+1201` | 1798082626 | `+3603` | `1d00ffff` | Yes | 1 |
| 168,034 | `0000000000588de3...` | 1798087430 | `+1201` | 1798083826 | `+3604` | `1d00ffff` | Yes | 1 |

### Critical Empirical Takeaways from Live Public Testnet4

1. **90.0% min-diff storm (`18/20` blocks) vs `99.99999966%` ASIC work concentration:** Eighteen of the 20 blocks are difficulty-1 (`0x1d00ffff`) blocks stepping forward by exact `+1,201 s` (`20 min + 1 s`), contributing only `3.44e-9` of window chainwork, while just **2 ASIC blocks** (`168,017` and `168,028`, `0x1901a4ac`) carry **`99.99999966%`** of total window work (`log2(work) = 64.2834`).
2. **Severe non-monotonic timestamps (`-6,001 s` and `-6,004 s`) & `+6,009 s` tip-vs-MTP skew:** During the `+1201 s` storm, `block.time` ran **`+6,009 s` (~100 minutes)** ahead of BIP113 `mediantime` (`168,027`), and ASIC block `168,028` pulled the timestamp backwards by **`-6,004 s`** to **`MTP + 1`** (`1798080224 = 1798080223 + 1`).
3. **Public Testnet4 block tx counts immediately overflow V2/V3 inclusion bounds:** `6 / 20` blocks (`30%`) exceed `MAX_GENERAL_BLOCK_TXS = 4` (`11, 15, 27, 29, 76, 94` txs), and `4 / 20` blocks (`20%`) exceed `MAX_DEP_MERKLE_DEPTH = 4` (`16` txs, max observed `94` txs).

---

## 3. `tl/chain-freshness/v2` Compatibility Audit & Concrete Protocol Gaps

Mapping the live Testnet4 slice `168,024 (deposit) -> 168,031 (prev, conf=7) -> 168,032 (checkpoint) -> 168,034 (live_tip, fresh_delta=2)` onto `bitcoin_chain.rs::synth_chain_freshness_v2` passes **14 / 14** header-level constraints (`240 B` public record SHA-256 `5158ddc2f810031addfd64a29a1549fe69cc5fef5f0e142e8e94266fd7a7dbff`, `1,282 B` witness SHA-256 `b66261976ad8e66cded009f92431c946ef97644673ca6e986dd4c9fbf961e5e9`).

However, header-level acceptance does **not** make the V2/V3 circuit suite safe for public Testnet4 (`public_testnet4_circuit_ready = false`). Source audit of `bitcoin_chain.rs`, `tl_block.rs`, and `espresso_whir_custody.py` identifies **8 concrete blocking/high-risk gaps**:

| Gap ID | Severity | Component & Source Pin | Concrete Gap | Required Remediation |
| --- | :---: | --- | --- | --- |
| **GAP-T4-01** | **CRITICAL** | `tl_block.rs:34,1548,1695,1738` + `espresso_whir_custody.py` | Signet genesis (`00000008819873e9...`), `signet-51` domain tags, and `isolated_chain(networkactive=False, connections=0)` are hardcoded; Testnet4 genesis (`00000000da84f2ba...`) is rejected. | Build dedicated `testnet4` circuit variants/domain tags with audited VK pins and multi-peer Testnet4 RPC verification policy. |
| **GAP-T4-02** | **HIGH** | `bitcoin_chain.rs:44-50,388` | `SIGNET_POW_LIMIT_TARGET_LE = 0x1e0377ae` is ~`256×` easier than Testnet4 `0x1d00ffff`; spoofed Signet-difficulty headers pass R1CS. | Tighten circuit `POW_LIMIT_TARGET_LE` to `0x1d00ffff` AND anchor canonical chain via each signer's synced Testnet4 node. |
| **GAP-T4-03** | **HIGH** | `bitcoin_chain.rs:222-435` | No cumulative chainwork floor or BIP94 min-diff spoofing defense in R1CS; 16 difficulty-1 headers can be privately mined cheaply without chainwork enforcement. | Enforce minimum cumulative chainwork / non-min-diff ASIC confirmation count plus `gettxout.bestblock == tip` atomicity (UTXORef RT-12). |
| **GAP-T4-04** | **MEDIUM** | `bitcoin_chain.rs:358-368` | Circuit checks `tx_locktime < live_tip_timestamp` (single header time), not 11-block BIP113 MTP (which lagged by `6,009 s` in live window). Safe for PQSB's `[500e6, 1.036e9)` range today, unsafe for near-tip timelocks. | Bind 11-header BIP113 MTP in `tl/chain-freshness/v3` if near-tip locktimes are introduced; retain off-chain `verify_locktime_finality`. |
| **GAP-T4-05** | **CRITICAL** | `tl_block.rs:1623-1672` + PQSB OTS | Hardcodes `fee = 2,500` sats (`1.83 sat/vB`) and fixed 209 B 3-output layout with **no P2A anchor**. PQSB OTS (`OtsSpendLedger`) strictly forbids RBF re-signing; fee spikes strand withdrawals. | Upgrade withdrawal circuit to dynamic fee bounds + 4th **P2A (`51024e73`, `240`-sat)** anchor (`222 B` unsigned / `1,376 vB` signed) for zero-key CPFP rescue + RT-11 watcher reconciliation. |
| **GAP-T4-06** | **CRITICAL** | `bitcoin_chain.rs:32-39` | `MAX_GENERAL_BLOCK_TXS = 4` and `MAX_DEP_MERKLE_DEPTH = 4` (`<= 16` txs) fail on real public Testnet4 blocks (`94` txs observed at height `168,017`). | Upgrade deposit Merkle proof to depth 16 (`<= 65,536` txs) and decouple checkpoint verification from 4-tx full-block parsing. |
| **GAP-T4-07** | **HIGH** | `bitcoin_chain.rs:316-336` | Tight `fresh_delta <= 6` and `conf_count in 6..=8` vs Testnet4 `+1201 s` block bursts (6+ blocks in `< 60 s`, expiring ~205 s CPU proving) and deep hashpower-swing reorgs (`>= 6..8` blocks). | Raise Testnet4 confirmation floor (`>= 12` blocks or `>= 1` ASIC block) and widen `fresh_delta` (e.g., `<= 18`) alongside faster/staged proving. |
| **GAP-T4-08** | **HIGH** | `espresso_whir_custody.py:1244` | Harnesses run `test_limits=True` (fast solver limits) and remain off-chain proof-gated custody (`allow_public_broadcast=False`). | Benchmark & qualify `test_limits=False` SegWit PQSB solving under `-acceptnonstdtxn=0`; preserve honest qualification boundaries. |

---

## 4. Fee-Rate, P2A (`51024e73`) Anchor & CPFP Package-Relay Sizing (Live Core 31.1 Verified)

Because PQSB vaults are strictly **One-Time-Signature** (`OtsSpendLedger` forbids RBF re-signing to prevent key leakage), **zero-key CPFP via a 4th Pay-to-Anchor (`51024e73`) output** is the sole OTS-safe fee-bumping mechanism. Adding a `240`-sat P2A output costs exactly **`+13 B`** unsigned (`209 B -> 222 B`) and **`+13 vB`** signed (`1,363 vB -> 1,376 vB`), and pairs with a **`151 vB`** zero-key CPFP child (`1,527 vB` combined package).

### Pricing Against Live Public Testnet4 Fees & Adversarial `10×` / `100×` Spikes

| Fee Tier | Target (`sat/vB`) | 3-Out (`1,363 vB`) Fee | 4-Out P2A (`1,376 vB`) Fee | `2,500`-sat Deficit (4-Out) | CPFP Child Rescue Fee (`151 vB`) | Combined Package (`1,527 vB`) | Effective Package (`sat/vB`) | Min Rescuer UTXO (sats) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Live Testnet4 (`min..fastest`) | `1.0` | `1,363` | `1,376` | `0` (covered) | `151` | `2,651` | `1.7361` | `294` |
| **Adversarial `10×` spike** | **`10.0`** | `13,630` | `13,760` | **`11,260`** | **`12,770`** | `15,270` | **`10.0000`** | `12,824` |
| Sustained congestion | `25.0` | `34,075` | `34,400` | `31,900` | `35,675` | `38,175` | `25.0000` | `35,729` |
| **Adversarial `100×` spike** | **`100.0`** | `136,300` | `137,600` | **`135,100`** | **`150,200`** | `152,700` | **`100.0000`** | `150,254` |

### Part B — Live Bitcoin Core `/Satoshi:31.1.0/` Standard-Relay & `submitpackage` Rehearsal

Executed on isolated Bitcoin Core `/Satoshi:31.1.0/` with **`-acceptnonstdtxn=0`** and simulated **`10 sat/vB`** fee-spike congestion (`-minrelaytxfee=0.00010000`):

| Withdrawal Variant | Unsigned / Signed / vsize | Parent Fee (`sat/vB`) | Standalone `testmempoolaccept` | `submitpackage` + CPFP Child (`151 vB`) | Atomic Same-Block Confirmation |
| --- | --- | --- | --- | --- | --- |
| Standard 3-output (`13e66da7...`) | `209 B` / `4,824 B` / **`1,363 vB`** (`5,451 WU`) | `2,500` (`1.8342`) | **REJECTED** (`min relay fee not met`) | N/A — **`OtsSpendLedger` refused RBF re-signing** (`ots_rbf_resign_refused = true`) | Stranded without anchor |
| **4-output `240`-sat P2A (`6a3351ed...`)** | `222 B` / `4,835 B` / **`1,376 vB`** (`5,501 WU`) | `2,500` (`1.8169`) | **REJECTED** (`min relay fee not met`) | **`success`** — zero-key (`0` witness items) child `4c280141...` paid `15,932` sats -> `1,527 vB`, `18,432` sats (**`12.0707 sat/vB`**) | **Confirmed atomically in block `118`** (`063d1411...`) |
| 4-output `0`-sat P2A + `2,500`-sat fee | `222 B` / `1,376 vB` | `2,500` (`1.8169`) | REJECTED | **REJECTED** by Core 31.1 (`"dust, tx with dust output must be 0-fee"`) | Rejected (policy finding) |
| 4-output `0`-sat Ephemeral P2A (`b3c7c742...`) | `222 B` / **`1,376 vB`** | `0` (`0.0000`) | REJECTED | **`success`** — zero-key child `87eb6c9e...` paid `18,432` sats (**`12.0707 sat/vB`**) | **Confirmed atomically in block `118`** (`063d1411...`) |

**Operational Policy Recommendation:** Standardize on the **`240`-sat non-dust P2A (`51024e73`) anchor** rather than `0`-sat ephemeral dust, because `240`-sat P2A works seamlessly on nonzero-fee transactions for **both** normal standalone mempool relay (when fees are low) **and** 1-parent-1-child `submitpackage` CPFP fee-spike rescue (when mempool minfee spikes above parent feerate).

---

## 5. Deep-Reorg, BIP94 Time-Jump / BIP113 MTP & UTXORef Operational Alignment

1. **Freshness Expiry & 6-Block / 8-Block Deep Reorg Rehearsal (Bitcoin Core 31.1):**
   - Verified `fresh_delta = 6` accepted and `fresh_delta = 7` refused fail-closed.
   - **6-block reorg** at checkpoint height `119` (`6` blocks disconnected, `7` rival blocks mined) invalidated the original checkpoint hash (`1599df29... -> 29b7cba5...`), triggering off-chain signer refusal.
   - **8-block deep reorg** at checkpoint height `126` (`8` blocks disconnected, `9` rival blocks mined) invalidated the original checkpoint hash (`6238d97d... -> 6c5d32dc...`), and EspressoVM `DurableSQLiteLedger.handle_reorg` enforced sticky `CONFIRMED -> RESERVED` and fail-closed terminal `QUARANTINED` on mutated post-reorg confirmation.
2. **BIP94 `+1201 s` Storm & BIP113 MTP Divergence Rehearsal (Bitcoin Core 31.1):**
   - Mining 9 consecutive `+1201 s` blocks (heights `135 .. 143`) pushed `storm_tip_time - storm_tip_mtp` to **`+6,005 s`** (`1798072048` vs `1798066043`), matching live public Testnet4 block `168,027` (`+6,009 s`).
   - A real signed transaction with `nLockTime = 1798066043 == MTP < tip_time` passed the naive `locktime < tip_time` predicate (`tl/chain-freshness/v2`), yet was **REJECTED** by both `verify_locktime_finality` and live Core 31.1 `testmempoolaccept` (`"non-final"`). Setting `nLockTime = 1798066042 == MTP - 1` was **ACCEPTED** and mined into block `144` (`46c6939c...`).
   - Setting `setmocktime(MTP + 1)` on block `144` produced a `-600 s` backwards timestamp jump (`1798072048 -> 1798071448`), confirming Core 31.1's built-in `CreateNewBlock` anti-timewarp clamp while noting that Bitcoin consensus still accepts ASIC blocks down to `MTP + 1` (live Testnet4 block `168,028` at `-6,004 s`).
3. **Wallet-Disabled Chain Integrity (`-disablewallet=1 -acceptnonstdtxn=0`):**
   - Restarted Bitcoin Core `/Satoshi:31.1.0/` with `-disablewallet=1`; `verifychain 4 0` verified all **`144`** rehearsal blocks in **`281.0 ms`** (`verifychain_ok = true`), independently confirming both the `240`-sat P2A parent (`6a3351ed...`) and zero-key CPFP child (`4c280141...`) in block `118`.
4. **Alignment with `UTXO-Ref` Testnet4 Red-Team Lessons (`UTXOREF_V2_REDTEAM_TESTNET4.md`):**
   - **RT-07 (Pinned trust root):** Network, Testnet4 genesis (`00000000da84f2ba...`), oracle quorum keys, and VKs MUST come from a locally pinned trust policy, never from an untrusted proof/ceremony artifact.
   - **RT-08 (Current-tip freshness):** Stale checkpoints (`fresh_delta > max`) disable new signing authority even when historically valid.
   - **RT-11 (CPFP mempool-partition reconciliation, Testnet4 block `143,874`):** When a CPFP child is bumped via full-RBF, miners in a partitioned mempool can confirm an earlier lower-fee CPFP child; watchtowers MUST retain CPFP replacement history and reconcile confirmed winners rather than marking superseded children "missing".
   - **RT-12 (Atomic RPC chain snapshot):** Every `gettxout` lookup MUST verify `gettxout.bestblock == best_tip_hash` before authorizing signing.

---

## 6. Public Bitcoin Testnet4 Go / No-Go Checklist

| Gate | Requirement | Current Status | Notes |
| --- | --- | :---: | --- |
| **G1** | Live public Testnet4 genesis, BIP94 header PoW, MTP & retarget-boundary audit (`>= 12` contiguous headers) | **PASS** | 20 live headers (`168,015..168,034`) + genesis `0` + Epoch 83 retarget (`167,327->167,328`, `-600 s`) verified |
| **G2** | Live Bitcoin Core 31.1 `-acceptnonstdtxn=0` P2A (`51024e73`) + zero-key CPFP `submitpackage` fee-spike rescue | **PASS** | `240`-sat P2A (`1,376 vB`) + `151 vB` CPFP child confirmed atomically at `12.07 sat/vB` under `10 sat/vB` floor |
| **G3** | 6-block / 8-block deep reorg, BIP94 time-jump / MTP finality & wallet-disabled `verifychain 4 0` rehearsal | **PASS** | All drills passed; `verifychain 4 0` verified `144` blocks in `281.0 ms` |
| **G4** | Hard fail-closed public broadcast safety gate & honest qualification flags | **PASS** | `allow_public_broadcast = false`; all 11 qualification flags strictly `false` |
| **G5** | Dedicated `testnet4` R1CS circuits & VK pins (`00000000da84f2ba...` genesis, `0x1d00ffff` PoW limit, cumulative chainwork / non-min-diff anchor) | **BLOCKED** | Blocked by `GAP-T4-01`, `GAP-T4-02`, `GAP-T4-03` |
| **G6** | Dynamic fee bounds + 4-output `240`-sat P2A (`222 B` unsigned) support in `tl/clearing-settlement/v3` + RT-11 CPFP watcher reconciliation | **BLOCKED** | Blocked by `GAP-T4-05` |
| **G7** | Public-block Merkle inclusion (depth `>= 16` / `<= 65,536` txs) and decoupling from `MAX_GENERAL_BLOCK_TXS = 4` | **BLOCKED** | Blocked by `GAP-T4-06` (observed `94` txs/block live) |
| **G8** | Testnet4 confirmation depth (`>= 12` or `>= 1` ASIC block) & widened freshness window (`fresh_delta > 6`) + `test_limits=False` PQSB qualification | **BLOCKED** | Blocked by `GAP-T4-07`, `GAP-T4-08` |

**Overall Verdict:** **`NO-GO`** for public Bitcoin Testnet4 broadcast (`public_testnet4_qualified = false`, `allow_public_broadcast = false`). Gates **G1–G4** provide the verified Testnet4 readiness harness, BIP94/MTP empirical baseline, and P2A/CPFP package-relay blueprint needed to engineer and qualify **G5–G8** cleanly.
