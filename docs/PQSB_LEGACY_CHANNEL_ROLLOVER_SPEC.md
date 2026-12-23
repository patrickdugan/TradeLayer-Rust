# TradeLayer-Rust PQSB-Legacy Custody & Bilateral Channel Rollover Specification

> Historical research. See the [current regtest custody path](ESPRESSOVM_WHIR_ORACLE_CUSTODY_EVAL.md) for signing requirements.

**Version:** 1.0  
**Canonical Reference Implementation:** `TradeLayer-Rust` (`src/pqsb_vault.rs`, `src/pqsb_channel_rollover.rs`, `src/node_ingest.rs`, `src/service_view.rs`)  
**Companion Wallet & Bridge:** `LayerWallet` (`TL-Web`), Espresso `PQSB` (`EspressoSystems/PQSB` bare Legacy four-component solver, treated as an upstream black-box signer).

---

## 1. Architecture & Design Boundaries

| Layer | Bitcoin Script / Key Domain | Purpose | Broadcast / Relay Policy |
| :--- | :--- | :--- | :--- |
| **L1 Cold Custody (`V_1`, `V_2`, `V_3`, ...)** | Bare Legacy PQSB-Legacy (`~9,987–10,000 B`, `198–199/201` ops; Level 124 or Level 132) | Slow L1 custody transitions (`Commit`, `Withdraw`, cold vault funding). Never wrapped in P2SH (violates 520-byte push cap) or P2TR (exposes quantum-vulnerable key-path spend). | Non-standard: direct-to-miner relay only (e.g., MARA Slipstream / private pool RPC) with a tail P2A (`0x51024e73`) or change output for CPFP fee bumping. |
| **L2 Active Channel (`C_1 -> C_2 -> ... -> C_n`)** | Ephemeral secp256k1 2-of-2 P2WSH (`OP_2 <A_i> <B_i> OP_2 OP_CHECKMULTISIG`) | Microsecond off-chain perp/spot trade booking plus automated bilateral `Channel Rollover` transactions that physically spend `C_i` on-chain into fresh 2-of-2 P2WSH `C_{i+1}`. | Standard P2WSH; optional `privateRelayRollovers` toggle routes `C_i -> C_{i+1}` over the same private relay to prevent mempool pubkey exposure. |

**Hard Consensus & Cryptographic Invariants:**
1. **Implicit Positional UTXO Parsing:** All vault IDs, rotated `withdrawAuthority` bindings, destination channels, and withdrawal targets are derived purely from Bitcoin transaction `vin` and `vout` positions (explicitly skipping `OP_RETURN` and P2A `0x51024e73` outputs). `OP_RETURN` payloads carry zero vault addresses or channel IDs.
2. **Strict One-Time Signature (OTS) Discipline:** Every bare PQSB-Legacy vault UTXO (`V_n`) spends at most once. No vault is reused across `Commit` and `Withdraw`, no PQSB transaction is RBF'd, and no `Withdraw` witness is pre-solved while the channel is still rolling across `C_1 -> ... -> C_n`.
3. **Separation of Execution and Custody Authority:** Ephemeral secp256k1 channel keys (`C_i`) may book off-chain trades and co-sign bilateral `C_i -> C_{i+1}` rollovers, but can **never** mutate `withdrawAuthority` or release funds to `Available`.
4. **Direct-to-Miner Relay & CPFP Fee Bumping:** Bare PQSB-Legacy `Commit` and `Withdraw` transactions are rejected by public Bitcoin Core default relay (`-acceptnonstdtxn=0`) and must submit exclusively through a direct-to-miner interface with a tail P2A (`0x51024e73`, `240` sats) CPFP anchor.

---

## 2. Canonical Bare-Script Vault IDs & Positional Reference Rules

### 2.1 Bare PQSB-Legacy Script Recognizer (`inspect_bare_pqsb_legacy_script`)
A raw `scriptPubKey` byte slice `S` is recognized as a canonical bare PQSB-Legacy vault if and only if:
1. `S` does **not** match any standard or forbidden wrapper template: `P2PKH`, `P2SH`, `P2WPKH`, `P2WSH`, `P2TR`, `P2A`, `OP_RETURN`.
2. `200 <= S.len() <= 10_000` (Bitcoin Legacy consensus `MAX_SCRIPT_SIZE`).
3. Script pushdata parses cleanly with zero trailing/truncated bytes and non-push opcode count `<= 201` (`MAX_OPS`).
4. Matches the upstream Espresso `legacy_four` bare-script structure:
   - Prefix: `OP_DEPTH (0x74) <minimal-int items> OP_EQUALVERIFY (0x88) <33-byte compressed pubkey> OP_CHECKSIGVERIFY (0xad)`.
   - Structural counts: `>= 4` `OP_CODESEPARATOR (0xab)`, `>= 3` `OP_CHECKMULTISIGVERIFY (0xaf)`, `>= 4` `OP_SHA1 (0xa7)`, `>= 4` `OP_MIN (0xa3)`.
   - Terminates with `OP_CHECKSIG (0xac)`.

### 2.2 Deterministic Vault ID Derivation
```text
VaultID(S) = "pqsb1_" || lowercase_hex(SHA256(S))
```
- `70` ASCII bytes (`<= MAX_ACCOUNT_BYTES = 90` in `TradeLayer-Rust`'s `ledger::AccountId`).
- Full 256-bit SHA-256 digest preserves 128-bit post-quantum collision resistance.
- Indexed uniformly alongside legacy P2PKH, P2WPKH, and P2WSH addresses in `TradeLayer-Rust` ledger accounting and RPC views.

### 2.3 Positional Reference-Output Extraction (`extract_positional_io`)
Given a raw Bitcoin transaction and `vin[0]`'s prevout `ParentOutput`:
1. **Sender (`vin[0]`):** Resolved from `parent_vin0.script_pubkey` (bare PQSB-Legacy -> `VaultID`, P2WSH -> Bech32 32-byte address, P2WPKH -> Bech32 20-byte address, P2PKH/P2SH -> Base58Check). `OP_RETURN` and `P2A` are rejected as senders.
2. **Spendable Outputs (`R[0], R[1], ...`):** Iterate `vout` in transaction order, **explicitly skipping**:
   - `OP_RETURN`: `script[0] == 0x6a`.
   - **P2A (Pay-to-Anchor, BIP 431)**: `script == [0x51, 0x02, 0x4e, 0x73]` (`OP_1 <0x4e73>`). Even though Bitcoin Core v28+/v31 assigns a Bech32m address (`bc1pfeessrawgf` / `bcrt1pfeesnyr2tx`) to P2A, raw script matching ensures P2A can never collide with `R[0]` (`vout[0]`) or `R[1]` (`vout[1]`).
3. Any explicit `ref:N` targeting an `OP_RETURN` or `P2A` raw output index is rejected.

---

## 3. Implicit Custody Authority Rotation (`withdrawAuthority`)

### 3.1 `Commit` (Type 4)
**Minimal `OP_RETURN`:** `tl4<propId36>,<amountAtoms36>,,<payEnabled>,,0` (empty channel field -> zero addresses in `OP_RETURN`).

**Positional UTXO Topology:**
- `vin[0]` = Funding vault `V_1` (bare PQSB-Legacy -> `sender = VaultID(V_1)`).
- `R[0]` (`vout[0]`) = Target 2-of-2 P2WSH channel `C_1`.
- `R[1]` (`vout[1]`) = Fresh bare PQSB-Legacy vault `V_2` (`V_2 != V_1`).
- Tail `OP_RETURN` + tail `P2A` (`0x51024e73`, `240` sats).

**Rules:**
1. Verify `vin[0]` authorization (bare PQSB-Legacy co-sig SIGHASH_ALL + `OP_DEPTH`, or standard P2PKH/P2WPKH SIGHASH_ALL for ECDSA channels) and reject if `V_1` was already spent in the OTS set.
2. Reject commits into a channel already retired by rollover.
3. Debit `sender`'s `Available` balance and credit `C_1`'s assigned column (`A` or `B`).
4. **Implicit `withdrawAuthority` binding:** If `R[1]` is a canonical bare PQSB-Legacy script, reject if `R[1] == V_1` (OTS violation) and bind `column.withdrawAuthority = V_2`; otherwise fall back to `column.withdrawAuthority = sender` for ECDSA backward compatibility.
5. Record `commitTxid:R[0].raw_vout` in `C_1.active_funding_outpoints`.
6. Expose `withdrawAuthority` and `withdrawAuthorities` in `/tl_getChannelColumn` and `/tl_getChannel`.

### 3.2 `Withdraw` (Type 21)
**Minimal `OP_RETURN`:** `tll<withdrawAll>,<propId36>,<amountAtoms36>,<columnBit>` (zero vault addresses or channel IDs in `OP_RETURN`).

**Positional UTXO Topology:**
- `vin[0]` = `column.withdrawAuthority` (`V_2`).
- `R[0]` (`vout[0]`) = Fresh bare PQSB-Legacy destination vault `V_3` (`V_3 != V_2`).
- Tail `OP_RETURN` + tail `P2A` (`0x51024e73`, `240` sats).

**Rules:**
1. Resolve active (`!retired`) channel implicitly via `vin[0] == column.withdrawAuthority` (`V_2`). Reject retired channels.
2. Validate `vin[0]` strictly against `column.withdrawAuthority` (never `commitAddress` once rotated, and **never** an ephemeral secp256k1 channel address `C_i`).
3. For PQSB custody, require `R[0]` to exist and satisfy `R[0] != V_2`; bind `credit_target = R[0]` (`V_3`).
4. Queue pending withdrawal with `unlock_height = block_height + 7` (7-block dispute window) and set `pending_cold_exit = true` (freezing rollovers while exiting).
5. At `height >= unlock_height`, credit unlocked balances directly to `V_3`'s `Available` balance while preserving exact global conservation.

---

## 4. Bilateral `Channel Rollover` Transaction Type (Type 37)

Because `TradeLayer-Rust` reserves Types `0..=35` for legacy single-char base-36 frames and Type `36` (`0x24`) for `ZkVerifyV1`, **Bilateral `Channel Rollover` is assigned Type `37` (`base36("11")`)**:

```text
tl~11,<seq36>,<deltas>[,<pqHook>]
```

- `tl`: Standard TradeLayer marker (`0x746c`).
- `~11,`: Extended ASCII type escape `~` + base-36 `37` (`"11"`), collision-free with types `0..35` and `~zk:`.
- `<seq36>`: Monotonic rollover sequence (`seq == C_i.rollover_seq + 1`, starting at `1`).
- `<deltas>`: Semicolon-separated (`;`) compact netted balance deltas per modified `property_id`:
  - Shorthand (zero fee sink): `<propId36>:<deltaA_atoms36>` (`deltaB = -deltaA`, `feeSink = 0`).
  - Explicit (with fee sink / explicit bilateral deltas): `<propId36>:<deltaA_atoms36>:<deltaB_atoms36>[:<feeSink_atoms36>]`.
  - Empty `<deltas>` for zero-delta key/UTXO rotation.
- `<pqHook>` *(optional, reserved)*: Compact post-quantum balance-shift attestation `<scheme>:<hexDigest>` (e.g., `mldsa44:<32..64 hex>` digest over `TL-PQSB-ROLLOVER-BALANCE-SHIFT-V1(C_i, C_{i+1}, seq, deltas, withdrawAuthority_A, withdrawAuthority_B)`). Empty in baseline secp256k1 rollover flow; syntax-validated and persisted when supplied, ready for future activation (`require_pq_attestation`).

**Positional UTXO Topology & Confirmation Invariants:**
- `vin[0]` must spend an active funding UTXO of active 2-of-2 P2WSH channel `C_i` (verified mathematically via `bitcoin_p2wsh_verify::verify_bitcoin_native_two_of_two_input`).
- `R[0]` (`vout[0]`) implicitly becomes fresh 2-of-2 P2WSH channel `C_{i+1}` (`C_{i+1} != C_i`, must not already exist).
- On confirmation:
  1. **Immediate retirement of `C_i`:** `C_i.retired = true`, `C_i.rolled_to = Some(C_{i+1})`, `C_i` balances and funding outpoints cleared; any stale off-chain `C_i` trade or replay is rejected immediately.
  2. **Exact column balance conservation:** For every property `p`, `A_new(p) >= 0`, `B_new(p) >= 0`, `fee_sink(p) >= 0`, and `A_new(p) + B_new(p) == A_old(p) + B_old(p) - fee_sink(p)` in exact integer atoms (`u128`/`i128`). No funds ever leave escrow to `Available`.
  3. **Immutable `withdrawAuthority` carry-over:** `withdrawAuthority_A` and `withdrawAuthority_B` are copied verbatim from `C_i` onto `C_{i+1}`. Any decoy bare PQSB output at `vout[1]` on a rollover is ignored for custody authority.
