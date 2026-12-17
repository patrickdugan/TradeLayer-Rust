# TradeLayer-Rust Bare PQSB-Legacy Custody & Bilateral TRUC v3 Channel Rollover Specification

**Canonical Sole Reference Implementation:** `TradeLayer-Rust`
- Raw-script participant classifier & bare PQSB-Legacy verifier: [`src/pqsb_vault.rs`](../src/pqsb_vault.rs)
- Positional custody ledger & bilateral Type-37 `Channel Rollover` engine: [`src/pqsb_channel_rollover.rs`](../src/pqsb_channel_rollover.rs)
- Pure-Rust encrypted HD PQSB vault queue, BIP-69-disabled tx builder, & unmodified Espresso black-box driver: [`src/pqsb_wallet.rs`](../src/pqsb_wallet.rs)
- Automated post-trade/TTL bilateral channel auto-cycler & uncooperative exit fallback: [`src/pqsb_channel_cycler.rs`](../src/pqsb_channel_cycler.rs)
- Direct-to-miner relay & retry-safe OTS / mempool-leak guard: [`src/pqsb_relay.rs`](../src/pqsb_relay.rs)
- NIST SP 800-38D AES-256-GCM / HKDF-SHA256 / PBKDF2-HMAC-SHA256: [`src/aes_gcm.rs`](../src/aes_gcm.rs)
- Node ingest & RPC read views: [`src/node_ingest.rs`](../src/node_ingest.rs), [`src/service_view.rs`](../src/service_view.rs)
- Live Bitcoin Core regtest verification suite: [`src/bin/tradelayer-pqsb-rollover.rs`](../src/bin/tradelayer-pqsb-rollover.rs), [`scripts/run_pqsb_rollover_regtest.sh`](../scripts/run_pqsb_rollover_regtest.sh)

---

## 1. Architecture & Hard Boundaries

| Plane | Bitcoin Script & Transaction Profile | Purpose | Relay & Fee-Bumping Policy |
| :--- | :--- | :--- | :--- |
| **L1 Cold Custody (`V_1`, `V_2`, `V_3`, ...)** | Unmodified upstream `EspressoSystems/PQSB` (`qsb2.legacy_four`, Level 124 / 132, bare `~9,987–10,000 B` Legacy script, `199/201` ops). Zero P2SH/P2TR/P2WSH wrappers, zero reduced-PQSB mainnet scripts, zero multi-spend or inline-guardian `OP_IF`/timelock branches. | Slow L1 custody transitions (`Commit`, `Withdraw`, cold vault rotation). Exceeds the 10 kvB TRUC v3 weight ceiling -> **MUST use `nVersion = 2`** with BIP-68 disabled (`sequence & 0x80000000 != 0`). | Non-standard: **direct-to-miner relay only** (MARA Slipstream / private pool RPC / regtest `-acceptnonstdtxn=1`). Fee bumping via keyed P2WPKH excess change at `vout[2]` (`nVersion = 2` CPFP) or extra P2WPKH fee input at `vin[1]`. Never RBF, never public mempool, no P2A on PQSB txs. |
| **L2 Active Channel (`C_1 -> C_2 -> ... -> C_n`)** | Ephemeral secp256k1 2-of-2 P2WSH (`OP_2 <A_i> <B_i> OP_2 OP_CHECKMULTISIG`). | Fast off-chain trading + automated bilateral `Channel Rollover` (Type 37) physically spending `C_i` into fresh `C_{i+1}`. Compact (<10 kvB) -> **MUST use TRUC `nVersion = 3`** with tail **BIP-433 P2A (`0x51024e73`)**. | Standard TRUC v3 + 1P1C P2A CPFP (`submitpackage`). Supports optional `private_relay_rollovers = true` toggle to route rollovers directly to miners (hiding `C_i` pubkeys from the public mempool). |

BitVM3 garbled Flock verification is strictly quarantined out of this scope.

---

## 2. Raw-Script Participant Classifier & Positional Rules (`Workstream 1`)

### 2.1 Raw-Script Classification (`classify_raw_script_for_network`)
Every `scriptPubKey` is classified on raw bytes **before** any Bech32/Base58 address encoding:
1. `0x6a...` -> `RawScriptClass::OpReturn(Option<Vec<u8>>)` (filtered out of positional outputs; forbidden as `vin[0]` sender).
2. `0x51024e73` -> `RawScriptClass::PayToAnchor` (BIP-433 P2A; filtered out whether placed at tail, middle, or head `vout[0]`; forbidden as `vin[0]` sender; explicit `ref:<p2a_vout>` rejected).
3. Standard spendable outputs -> `ParticipantId::{P2pkh([u8; 20]), P2sh([u8; 20]), P2wpkh([u8; 20]), P2wsh([u8; 32])}`.
4. Validated bare PQSB-Legacy -> `ParticipantId::PqsbVault([u8; 32])` using the **full 32-byte `SHA-256(scriptPubKey)`** (canonical string `pqsb1_<64 lowercase hex>`, zero truncated prefixes).
   - Strict opcode allowlist matching unmodified upstream Espresso `legacy_four`: forbids `OP_IF`, `OP_ELSE`, `OP_ENDIF`, `OP_CLTV`, `OP_CSV`, P2SH, P2TR, P2WSH.
   - Enforces `200 <= len <= 10_000`, `ops <= 201`, exact 4x `OP_CODESEPARATOR`, 3x `OP_CHECKMULTISIGVERIFY`, 4x `OP_SHA1`, 4x `OP_MIN`, 4x `OP_SIZE <D_i> OP_EQUALVERIFY`.
   - On `AdmissionNetwork::Mainnet`, enforces `D_i <= 56` (`>= 124-bit` classical forgery resistance, Level 124 / 132). On `Regtest`/`Testnet`, permits unmodified Espresso `--D 58` regtest low-work mode (`D_i <= 58`).

### 2.2 Positional `vin`/`vout` Authority Rules (Zero Addresses in `OP_RETURN`)
1. **`Commit` (Type 4: `tl4<prop36>,<amt36>,,<pay>,,0`):**
   - `vin[0]` = `V_1` (`ParticipantId::PqsbVault`) or standard ECDSA (`P2pkh`/`P2wpkh`). Optional extra fee input pinned at `vin[1]`.
   - Filtered `vout[0]` = target channel `C_1` (must be `P2wsh` for PQSB custody).
   - **PQSB rotation rule:** If `vin[0]` is `ParticipantId::PqsbVault(V_1)`, enforce `nVersion = 2`, `sequence & 0x80000000 != 0`, and **REJECT** unless filtered `vout[1]` is a distinct, unspent `ParticipantId::PqsbVault(V_2)` (`V_2 != V_1`). Bind `column.withdraw_authority = V_2`. Excess BTC change lands cleanly at filtered `vout[2]` (keyed P2WPKH for CPFP) while `V_2` is funded as a minimal `~31,000`-sat anchor.
   - **ECDSA backward compatibility:** If `vin[0]` is standard `P2pkh`/`P2wpkh` and filtered `vout[1]` is ordinary change (or absent), bind `column.withdraw_authority = sender`.
2. **`Channel Rollover` (Type 37: `tl~11,<seq36>,<deltas>[,<pqHook>]`):**
   - Enforce TRUC `nVersion = 3`.
   - `vin[0]` must spend an active funding outpoint of active 2-of-2 P2WSH `C_i` (mathematically verified via `bitcoin_p2wsh_verify::verify_bitcoin_native_two_of_two_input`).
   - Filtered `vout[0]` must be fresh `P2wsh` `C_{i+1}` (`C_{i+1} != C_i`).
   - Enforce monotonic `rollover_seq == C_i.rollover_seq + 1`, exact integer-atom balance conservation (`A_new + B_new + fee_sink == A_old + B_old`), immediate retirement of `C_i` (blocking stale `C_i` trades/replays), and verbatim preservation of both columns' `withdraw_authority` (ignoring any decoy bare PQSB output at `vout[1]`).
3. **`Withdraw` (Type 21: `tll<withdrawAll>,<prop36>,<amt36>,<colBit>`):**
   - Explicitly reject any ephemeral secp256k1 channel key (`P2wsh` or any channel ID) attempting `Withdraw`, `withdraw_authority` mutation, or `Available` release (`EphemeralKeyCannotWithdraw`).
   - Validate `vin[0]` strictly against active `column.withdraw_authority` (`V_2`, never `V_1`, never `C_i`).
   - For PQSB custody: enforce `nVersion = 2`, `sequence & 0x80000000 != 0`, and filtered `vout[0]` = distinct unspent `ParticipantId::PqsbVault(V_3)` (`V_3 != V_2`).
   - Queue pending withdrawal with `unlock_height = block_height + 7` (`DISPUTE_WINDOW_BLOCKS = 7`), setting `pending_cold_exit = true` (freezing fills & rollovers). Credit `V_3` `Available` only at `height >= block_height + 7`.
4. **Deterministic Checksummed Snapshots (`TLPQ\x01`):**
   - `PqsbChannelBook::snapshot_bytes()` / `from_snapshot_bytes()` + `state_hash()` provide canonical, SHA-256-checksummed persistence and reorg rollback verification.

---

## 3. Audit of EspressoSystems/PQSB `--encrypt` Path & Rust Wallet Remediation (`Workstream 2`)

We audited both upstream `EspressoSystems/PQSB` `main` (`3580b12`) and PR #16 (`pr16-encrypt`, `9963b4a0`, `qsb2/vault.py`):

| # | Upstream Finding | Risk | TradeLayer-Rust Remediation (`src/pqsb_wallet.rs`) |
| :--- | :--- | :--- | :--- |
| 1 | `main` (`3580b12`) has no `--encrypt` flag and writes plaintext `LOCK.json`; PR #16 `vault.read()` silently falls back to plaintext. | Plaintext secret leakage on disk/backups; downgrade attacks. | `TLPQV002` encrypted-only policy (`PlaintextVaultRefused` on any plaintext JSON); `audit_espresso_vault_bytes` flags both plaintext & PR #16 `vault: 1`. |
| 2 | PR #16 caches passphrases indefinitely in global `_OPEN` dict and inherits `QSB2_PASSPHRASE` env to child solver processes. | In-memory & child-process credential leakage. | No global passphrase cache; `ZeroizingBytes` wipes keys/plaintexts on `Drop`; `EspressoSubprocessDriver` uses `Command::env_clear()` forwarding zero passphrase vars. |
| 3 | PR #16 omits `vault_id`, `network`, and `derivation_index` from AEAD AAD; uses pure-Python ChaCha20-Poly1305. | Cross-network / vault-file swap attacks. | Pure-Rust NIST SP 800-38D AES-256-GCM + PBKDF2-HMAC-SHA256 + HKDF-SHA256 binding `network \| vault_id \| derivation_index \| kind \| salt \| nonce \| iterations` inside AAD. |
| 4 | PR #16 stores `spent_by` only inside `LOCK.json`; restoring a pre-spend backup allows signing a second witness. | Catastrophic OTS secret leakage enabling classical forgery. | External atomic `OtsSpendLock` keyed by BOTH `vault_digest` AND `outpoint`, burning `ReservedBeforeSolve` **before** invoking the solver; independent relay OTS journal in `SafeDirectMinerSubmitter`; consensus `spent_pqsb_vaults` set in `PqsbChannelBook`. |
| 5 | Upstream solver writes plaintext `LOCK.json` / `.jobs/*.qsbjob` temp files on disk. | Crash residue on disk. | Decrypted lock JSON streams strictly over private stdin pipe to unmodified upstream `qsb2` — zero plaintext lockfiles ever touch disk. |
| 6 | BIP-69 input/output sorting breaks positional `vin[0]`/`vout[0]`/`vout[1]` authority semantics and can trap excess BTC inside `V_2`. | Misbound `withdraw_authority` or trapped change BTC. | BIP-69 explicitly disabled in `build_pqsb_commit_skeleton` & `build_pqsb_withdraw_skeleton`; `vin[0]` strictly pinned to authority UTXO, `V_2` funded as minimal `31,000`-sat anchor at `vout[1]`, excess BTC change lands at `vout[2]` (keyed P2WPKH for CPFP). |
| 7 | Single-use OTS receive-address collision across concurrent channels/exits. | Funding two UTXOs under one OTS `scriptPubKey` makes spending both impossible without OTS key reuse. | Persistent atomic `allocated_vaults.ledger` in `PqsbHdVaultQueue` permanently marks every vault handed out by `next_fresh_vault` before funding, surviving process restarts. |

---

## 4. Remaining Threat-Model & Operational Assumptions

1. **Short-Epoch Counterparty CRQC Window on Active secp256k1 `C_i` Channels:** Because both peers know `(A_i, B_i)` while `C_i` is active, a quantum adversary able to break ECDLP faster than the channel epoch lifetime `T_epoch` could forge a `C_i -> C_{i+1}` rollover shifting balances within `C_i` (though it still cannot touch cold vaults `V_1`/`V_2`/`V_3`, cannot mutate `withdraw_authority`, and cannot release to `Available`). Mitigated by post-trade + short-TTL auto-cycling (`BilateralChannelAutoCycler`), `private_relay_rollovers = true`, and completely closable by activating the reserved `PqAttestationHook` (ML-DSA-44 digest commitment) with `require_pq_attestation = true`.
2. **Direct-to-Miner Liveness:** Bare PQSB-Legacy `Commit` and `Withdraw` transactions are non-standard under default Bitcoin Core relay policy and rely on at least one cooperating direct-to-miner endpoint (e.g., MARA Slipstream or private pool RPC). On censorship or drop, the wallet MUST re-submit the exact bit-identical already-signed raw transaction to an alternate miner endpoint (optionally paired with a higher-fee `nVersion = 2` CPFP child spending `vout[2]`) — never re-signing or RBF-replacing a PQSB vault.
3. **OTS Lock Durability:** Operators must durably replicate `ots_spend_lock.ledger` separately from vault backups and verify on-chain UTXO spend status before ever initiating a PQSB spend after disaster recovery. Never pre-solve a `Withdraw` witness while channels are still rolling (enforced by `CyclerError::PreSolveForbiddenWhileRolling`).
4. **Future BIP-361 / Quantum-Safe Soft-Fork Migration Path:** Because `ParticipantId` dispatches cleanly on raw `scriptPubKey` bytes, future native post-quantum Bitcoin output types (e.g., BIP-361 / SLH-DSA / ML-DSA SegWit witness versions) can be added as a new `ParticipantId` variant without altering TradeLayer's positional `vin`/`vout` authority rules or `OP_RETURN` wire formats.
