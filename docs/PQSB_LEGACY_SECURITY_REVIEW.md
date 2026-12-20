# TradeLayer PQSB-Legacy Custody & Channel Rollover Security Review

> Historical research. See the [current regtest custody path](ESPRESSOVM_WHIR_ORACLE_CUSTODY_EVAL.md) for signing requirements.

**Scope**: Canonical `TradeLayer-Rust` PQSB-Legacy custody engine (`src/pqsb_vault.rs`, `src/pqsb_channel_rollover.rs`), hardened Espresso `--encrypt` & black-box solver bridge (`adapters/pqsb-espresso-bridge/`), and `LayerWallet` (`TL-Web`) HD PQSB vault queue, direct-to-miner relay wrapper, and post-trade channel auto-cycler.

---

## 1. Security Boundary Summary

| Plane | Primitive | Bitcoin L1 Enforcement | Consensus Authority |
| --- | --- | --- | --- |
| **Cold L1 Custody (`V_1, V_2, V_3`)** | Upstream EspressoSystems `PQSB` bare Legacy four-component script (`Level 124`: 9,987 B, 199 ops; `Level 132`: 10,000 B, 199 ops) | Full Bitcoin consensus (no soft fork; non-standard direct-to-miner) | Authorize `Commit` (`V_1 -> C_1 + V_2`), rotate `withdrawAuthority`, authorize `Withdraw` (`V_2 -> V_3`) |
| **Active Execution (`C_1 -> C_2 -> ... -> C_n`)** | Ephemeral secp256k1 2-of-2 P2WSH (`OP_2 <A_i> <B_i> OP_2 OP_CHECKMULTISIG`) | Standard Bitcoin BIP-143 consensus (`bitcoin_p2wsh_verify`) | Book off-chain trades, co-sign bilateral `C_i -> C_{i+1}` rollovers with strict balance conservation |

### Hard Invariants Verified in Regtest & Unit Suites
1. **Execution cannot escalate to custody**: Ephemeral secp256k1 channel keys (`C_i`) are structurally prohibited from mutating `withdrawAuthority` (decoy bare PQSB outputs at `vout[1]` on rollovers are ignored) or releasing balances to `Available` (`EphemeralKeyCannotWithdraw`).
2. **One-time signature (OTS) strictness**: Every PQSB-Legacy vault (`V_1, V_2, V_3`) spends at most once. No vault reuse across `Commit`/`Withdraw`, no RBF, no pre-solved `Withdraw` while a channel is actively rolling. Enforced independently at three layers:
   - Signer external atomic ledger (`OtsSpendLedger` — survives vault backup restoration),
   - Direct-to-miner relay wrapper ledger (blocks conflicting txids / RBF mutations),
   - `TradeLayer-Rust` consensus state machine (`spent_pqsb_vaults` set).
3. **Positional output hygiene**: `OP_RETURN` and Pay-to-Anchor (`P2A`, `0x51024e73`) are skipped before extracting positional `vout[0]` / `vout[1]`. Explicit `ref:<n>` targeting an ignored output is rejected (`ExplicitRefTargetsIgnoredOutput`), neutralizing Bitcoin Core v31+ P2A bech32m address collision bugs.

---

## 2. Audit & Hardening of EspressoSystems/PQSB `--encrypt` (`qsb2/vault.py`)

We audited upstream `EspressoSystems/PQSB` PR #16 (`9963b4a0`, `qsb2/vault.py`), which introduces `scrypt` (`N=2^17, r=8, p=1`, 128 MiB) + RFC 8439 `ChaCha20-Poly1305` with canonical JSON header AAD.

### Audit Findings & Remediations in `adapters/pqsb-espresso-bridge/hardened_vault.py`

| # | Upstream PR #16 Finding | Risk | Hardened Remediation (`vault: 2`) |
| --- | --- | --- | --- |
| 1 | Silent plaintext fallback in `vault.read()`; plaintext default on `new` | Downgrade / accidental plaintext secret creation on disk | `require_encrypted=True` by default (`PlaintextRefused` on any plaintext JSON); HD seed and every derived vault written exclusively as `vault: 2` |
| 2 | Global `_OPEN[realpath]` in-process passphrase cache + `QSB2_PASSPHRASE` env inheritance to solver subprocesses | Memory exposure & child-process env leakage | Removed global passphrase cache; immediate `zeroize()` of mutable `bytearray` passphrase, derived key, and plaintext buffers; `sanitized_subprocess_env()` strips passphrase env vars before spawning solver binaries |
| 3 | `os.open(..., 0o600)` is a no-op on Windows | World/group-readable vault files on Windows hosts | Owner-only NTFS ACL (`icacls /inheritance:r /grant:r <user>:F`) on Windows + `0600` POSIX + atomic `mkstemp -> fsync -> os.replace` |
| 4 | Temporary solver `.jobs/*.qsbjob` files hold plaintext secrets during search | Crash residue on disk | Restricted directory ACL + explicit zero-overwrite + `fsync` + `unlink` (`zero_and_unlink`) in `finally` blocks |
| 5 | `N_MIN=2^14`, no passphrase length floor, no vault/network binding in AAD | Weak passphrases & cross-network/file-swap attacks | Raised `vault: 2` floor to `N_MIN_V2=2^15` (default `2^17`), enforced `>= 12`-byte passphrases, authenticated `binding: {vault_id, network, derivation_index, kind}` inside AEAD AAD (while preserving PR #16 `vault: 1` read compatibility) |
| 6 | OTS spent state stored only inside `LOCK.json['spent_by']` & sibling `.spend.hex` | Restoring a pre-spend backup allows signing a second spend witness, leaking PQSB scalar/list secrets and enabling forgery | External, atomic, `fsync`ed `OtsSpendLedger` keyed by BOTH `vault_id` AND `outpoint`, transitioning `RESERVED_BEFORE_SOLVE -> SIGNED -> SUBMITTED` **before** the solver starts |
| 7 | Pure-Python bignum Poly1305 / ChaCha20 timing variance | Local side-channel leakage | Uses constant-time OpenSSL/C `ChaCha20Poly1305` when available, with RFC 8439 verified pure-Python fallback |

---

## 3. Remaining Security Assumptions

### 3.1 Short-Epoch Counterparty Quantum Crack Window on Active secp256k1 `C_i` Channels (CRITICAL)

**Threat Model**:
Active trading channels `C_1, C_2, ..., C_n` use ephemeral 2-of-2 secp256k1 P2WSH keys `(A_i, B_i)` for microsecond off-chain booking latency. Because both counterparties know each other's compressed public keys `(A_i, B_i)` while `C_i` is active (to verify off-chain trade signatures and construct `C_i`'s `witnessScript`), an **adversarial counterparty possessing a cryptographically relevant quantum computer (CRQC)** capable of running Shor's ECDLP algorithm faster than the channel epoch lifetime `T_epoch` can:

1. Recover the victim's ephemeral private key `a_i` from `A_i` during `C_i`'s active window.
2. Forge a bilateral `Channel Rollover` transaction (`C_i -> C_{i+1}`) using `(a_i, b_i)` that shifts the victim's **committed channel balance inside `C_i`** into the attacker's column `B` on `C_{i+1}` (while still conserving `A + B`).

**What the CRQC Counterparty CANNOT Do**:
- It **cannot** steal funds outside the active channel `C_i` (cold vaults `V_1, V_2, V_3` are protected by PQSB-Legacy hash/signature commitments).
- It **cannot** mutate the victim's `withdrawAuthority` (`V_2`) or unlock the victim's remaining channel balance directly to `Available`.
- Once the victim executes a `Withdraw` (`V_2 -> V_3`), or once `C_i` rolls over to fresh `C_{i+1}`, `C_i` is retired immediately and `a_i` becomes worthless.

**Layered Mitigations Implemented Now**:
- **Per-trade & short-TTL auto-cycling**: `ChannelAutoCycler` rolls `C_i -> C_{i+1}` immediately after fills/position flattens or short `channelTtlMs`, shrinking the ECDLP exposure window `T_epoch` from months to minutes/seconds and zeroizing `a_i` immediately upon rollover.
- **Private-relay rollover toggle (`privateRelayRollovers = true`)**: Routes `C_i -> C_{i+1}` directly to miners so third-party observers never see `C_i`'s `witnessScript` or public keys in the public mempool prior to confirmation.

**Complete Closure via Reserved ML-DSA-44 Balance-Shift Attestation Hook (`mldsa44:<digest>`)**:
The Type-37 `Channel Rollover` wire format (`tl~11,<seq36>,<deltas>[,<pqHook>]`) reserves an optional post-quantum balance-shift commitment (`PqAttestationHook`, schemes `mldsa44` / `mldsa65` / `slhdsa128s`) bound to the deterministic domain-separated digest (`compute_pq_balance_shift_digest`):

```
SHA256(
  "TL-PQSB-ROLLOVER-BALANCE-SHIFT-V1|"
  || from_channel || "|" || to_channel
  || "|" || rollover_seq_be64
  || "|" || withdraw_authority_A || "|" || withdraw_authority_B
  || ("|" || property_id_be32 || delta_a_be128 || delta_b_be128 || fee_be128)*
)
```

When activated (`require_pq_attestation = true` in `PqsbChannelBook`):
- Every non-zero balance shift between columns A and B requires both parties' **ML-DSA-44 (NIST FIPS 204)** signatures over the digest, verified off-chain against post-quantum public keys committed alongside `withdrawAuthorityA` / `withdrawAuthorityB` (with the commitment hash carried in the compact `mldsa44:<64 hex>` field inside `OP_RETURN`, keeping L1 footprint tiny and requiring zero Bitcoin soft fork).
- A CRQC counterparty that breaks `a_i` via Shor's algorithm **still cannot forge an ML-DSA-44 attestation**, completely closing the short-epoch counterparty balance-theft window while preserving sub-millisecond secp256k1 booking latency!

### 3.2 Direct-to-Miner Liveness, Censorship, and CPFP Fee Bumping
- Bare PQSB-Legacy outputs (`~9,987 B`, 199 ops) are consensus-valid on stock Bitcoin but rejected by default Bitcoin Core relay policy (`-acceptnonstdtxn=0`, `scriptpubkey`).
- Liveness of `Commit` and `Withdraw` depends on reaching at least one cooperating miner/pool RPC (e.g., MARA Slipstream, P2Pool v2 custom policy nodes, or private pool endpoints). If one direct-to-miner endpoint censors or drops a transaction, the wallet may **re-submit the exact same already-signed raw transaction** to alternate direct-to-miner endpoints — never re-signing or RBF-replacing a PQSB vault!
- Fee urgency for already-signed PQSB transactions MUST be handled strictly via **CPFP** spending the tail **P2A (`0x51024e73`)** output (or dedicated non-PQSB change output), as demonstrated in Scenarios 3A and 3B of the regtest suite.

### 3.3 Crash Recovery & Backup Hygiene for OTS Ledgers
- Because PQSB-Legacy is strictly one-time, losing or rolling back `ots_spend_ledger.json` while retaining a pre-spend encrypted backup of `vXXXX.vault.json` could cause a wallet to attempt a second spend if the user manually overrides safeguards.
- Operators MUST replicate `ots_spend_ledger.json` synchronously (or back up on separate write-once/append-only storage) and verify on-chain UTXO spend status before ever initiating a PQSB spend after disaster recovery.
- Never pre-solve a `Withdraw` witness for `V_2` while `C_i` is still active and rolling, because changing settlement targets later would tempt a second solve on `V_2`.

### 3.4 Qualification & Scope Disclosure
- `TradeLayer-Rust`'s PQSB-Legacy custody and Type-37 `Channel Rollover` modules verify bare PQSB-Legacy script templates, legacy `SIGHASH_ALL` co-signatures (`OP_DEPTH` / `OP_CHECKSIGVERIFY`), and BIP-143 2-of-2 P2WSH spends natively in zero-dependency Rust. Full Bitcoin Script execution of the 4 PQSB scalar/list repetition components is enforced by Bitcoin Core L1 consensus (and checked pre-broadcast by upstream `qsb2.model.run`).
- All existing `TradeLayer-Rust` qualification flags (`fullReferenceParity`, `transitionProofComplete`, `ConsensusReady`) remain unchanged and `false`.
