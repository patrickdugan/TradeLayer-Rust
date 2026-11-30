# CRR-03/06: Cryptographic migration readiness
2026-11-30. Source-based initial inventory, offline research only. Existing economic admission and funding trust boundaries are unchanged.

## Observed source surfaces
The following Git blob IDs identify the inspected source contents; they are not commit IDs.

| Source | Blob | Observed dependency / boundary |
| --- | --- | --- |
| src/secp256k1.rs | a555e1e68124186edb863ef89af7a97ab6279574 | Public-input ECDSA digest verification, canonical compressed keys, public tweak; variable-time public math, no secret signing |
| src/bip32_public.rs | 6ff8021aa21f913f78dd789b1f4caf988ca8fb68 | Public BIP32 derivation and P2PKH address encoding |
| src/channel_revision.rs | f9cb8c8763d137e87e09090fbd2b937d49d630c0 | Wire policy 1, binding 0, two fixed compressed key and ECDSA signature slots; funding epoch, previous revision ID, allocation digest and validity window |
| src/lib.rs | 90be03aa3f2cf68b2cd0b8513210555a2dad42a1 | BIP143, P2SH, witness and sender evidence modules, explicitly non-authoritative; chain consensus/actor authentication separate |
| docs/ORACLE.md | f04f1356aa628b0e1d2cc7017fa740fbecd0352a | Logical account checks, relay replay metadata; chain authorization and actual DLC signature verification remain external |
| Cargo.toml | af9df178634489943d7d8ebdb162e776cd441309 | No third-party dependencies; maintain existing supply-chain policy |

ChannelRevisionPolicy::require_authenticated_binding and RevisionHead::require_authenticated_admission / require_l1_revocation explicitly return unavailable. A successful signature check must never bypass those gates. Replay of observed script or Merkle evidence likewise does not grant authority.

## Proposed independent migration boundary
Keep historical codecs and immutable revision IDs intact. New versioned formats require an explicitly approved policy, domain, chain/genesis, key identifiers, algorithm suite, monotone epoch, sequence and previous-state binding. Reject unknown algorithms and versions. Never silently fall back to legacy authorization on failure. Application-layer signatures cannot change Bitcoin/Litecoin/Dogecoin spending rules.

A migration state machine should freeze new economic admission, stage a reviewed replacement policy and require authenticated authorization of the exact transition and durable checkpoint before switching. On restart, use trusted monotone checkpoint evidence; do not accept an older valid-looking snapshot as an authorized rollback. A reorg is a separate chain-state transition. Failed transitions leave the prior state intact.

## Test-only CRR-06 model
See tests/crypto_migration_policy.rs. Its receipts are explicitly synthetic booleans, not cryptographic attestations. The model explores freeze/stage/commit and recovery invariants in an isolated test harness. No live RPC, wallets, network operations, production format changes, new dependencies or funds. Rust compiler replay is required before treating the tests as passed.

## Follow-up gates
- Review every signature caller, actual provider trust anchor, persisted codec and transitive dependency against a pinned source tree; this initial inventory is not exhaustive.
- Implement reviewed adapters only after the current supply-chain gate and authentication prerequisites are satisfied.
- Run a separate test-network exercise with explicit chain identity, durable recovery, replay and invalid-signature controls. Mainnet remains outside scope.
- Coordinate chain-consensus changes and wallet/hardware support separately; no activation or security claim follows from this draft.

## CRR-07: File-backed checkpoint experiment
Run `python3 tests/test_crr_checkpoint.py -v` on a POSIX host. The seven local regression tests passed before commit; the tested blob is `ec794dc1afa1579daa3766d8decd7bd3c575dad3`. The experiment uses a private temporary directory, a fixed-width synthetic network/generation/digest head, a persistent advisory lock inode, staging-file fsync, same-directory atomic replacement and directory fsync. Child processes exit abruptly at three write boundaries. Recovery checks exact equality against an independently supplied trusted head before removing abandoned staging bytes. Stale writers, concurrent owners, malformed heads and invalid generations are rejected.

These are process-exit observations on one local POSIX filesystem. They do not prove power-loss durability, provide authenticated checkpoint storage, establish the independently trusted head, or implement a migration of the actual Rust ledger. The lock assumes cooperating writers and a private directory. An error or ambiguous commit requires external reconciliation before retry. The test model has no wallet, signing or network access.
