# NEARHEAD01: Exact nearcore Light-Client Decoder, Verifier & T2 Adversarial Suite

Status: **W1 + W2 complete (research native verifier only).**
No Nova circuit, proof, custody effect, or live-funds transaction exists here.
Authority flags: `native_near_finality_verified: true`; `deposit_verified`, `nova_verified`,
`btc_anchor_verified`, `tl_state_verified`, `near_decider_verified`, `economic_authorized`,
and `production_ready` are all **`false`**.

## Pinned Protocol & Provenance

- **Chain:** `testnet` (`genesis_height = 42376888`, `genesis_time = 2020-07-31T03:39:42.911378Z`)
- **Pinned nearcore release:** `2.15.2` (commit `9f1d56366df7f77f2c3508336a602348ffda236a`)
- **Protocol version:** `89` (non-SPICE profile; `chunk_execution_root` rejected if present)
- **Producer-set size at pin:** `num_block_producer_seats = 20` (20 observed Ed25519 validators in every captured epoch; `validator_stake_struct_version = "V1"`)
- **Epoch length & unbonding period:**
  - `epoch_length = 43,200` blocks (~6–7.2 hours)
  - Standard NEAR staking-pool unbonding window: `NUM_EPOCHS_TO_UNLOCK = 4` epochs (`172,800` blocks nominal, ~24–28 hours); protocol validator stake transitions take 2 epochs. Light-client checkpoints must advance strictly within the unbonding window to avoid long-range stake-recycling attacks.
  - `shard_count = 10` (`shard_layout.V3`), `gas_limit = 1,000,000,000,000,000` (1 Pgas), `transaction_validity_period = 86,400` blocks
- **Frozen vectors:** [vectors/testnet_epochs.json](vectors/testnet_epochs.json) (`69,221` bytes, SHA-256 `48792290194b66e5bba1e722a55106e0d3da8b7652b55dd71efbcb285579ea1e`) + [vectors/manifest.json](vectors/manifest.json)
- **Capture mode:** read-only public JSON-RPC (`archival-rpc.testnet.near.org` attempted first; fell back on `-429` deprecation rate limit to `https://test.rpc.fastnear.com`). No credentials or keys used.

## Exact nearcore Borsh Format Verified (Protocol 89)

Derived from `nearcore@9f1d56366df7f77f2c3508336a602348ffda236a` (`chain/chain/src/lightclient.rs`, `core/primitives/src/block_header.rs`, `core/primitives/src/epoch_sync.rs`, `core/primitives/src/merkle.rs`) and cryptographically verified against 122 real NEAR testnet Ed25519 approvals:

1. **`BlockHeaderInnerLite` (exact 208 bytes):**
   ```text
   height:            u64le      (8 B)
   epoch_id:          CryptoHash (32 B)
   next_epoch_id:     CryptoHash (32 B)
   prev_state_root:   CryptoHash (32 B)
   outcome_root:      CryptoHash (32 B)
   timestamp_nanosec: u64le      (8 B)   <-- MUST parse decimal string `timestamp_nanosec`, NOT lossy float `timestamp`
   next_bp_hash:      CryptoHash (32 B)
   block_merkle_root: CryptoHash (32 B)
   ```
2. **Block & next-block hashes:**
   ```text
   inner_lite_hash = SHA256(borsh(BlockHeaderInnerLite))
   inner_hash      = SHA256(inner_lite_hash || inner_rest_hash)
   block_hash      = SHA256(inner_hash || prev_block_hash)
   next_block_hash = SHA256(next_block_inner_hash || block_hash)
   ```
3. **Versioned `next_bp_hash` (`use_versioned_bp_hash_format = true` at protocol 89):**
   ```text
   next_bp_hash = SHA256(u32le(len) || concat_i(ValidatorStake_i))
   ValidatorStake::V1 = 0x00 || u32le(len(account_id)) || utf8(account_id) || PublicKey || u128le(stake)
   PublicKey          = 0x00 || ed25519(32 B)   |   0x01 || secp256k1(64 B)
   ```
   > **Divergence from stale Nomicon pseudocode:** Protocol 89 hashes `Vec<ValidatorStake>` **with** the `0x00` `V1` enum discriminant before each validator (`HneTHxjCPao1v3UUu969EFJuaS3Lm3Wm5Ugbjx2aU7Wx`), NOT unversioned `Vec<ValidatorStakeV1>` (`2FbtfyVPsg7dYhVNV5gH5P8hkj3nxjT4QP3EEspC8eiN`). Additionally, `inner_lite.timestamp` as a JSON number loses low nanosecond digits in IEEE-754 double precision; only `inner_lite.timestamp_nanosec` reproduces the real block hashes and verifies real validator signatures.
4. **Approval endorsement message (exact 41 bytes):**
   ```text
   Approval::get_data_for_sig(&ApprovalInner::Endorsement(next_block_hash), height + 2)
     = 0x00 || next_block_hash(32 B) || u64le(height + 2)
   ```
5. **Consensus & safety checks enforced by both JS (`verifier.mjs`) and Python (`oracle.py`):**
   - Pinned immutable checkpoint at construction (no setter for head or epoch sets).
   - Epoch continuity (`epoch_id == head.epoch_id` or `epoch_id == head.next_epoch_id`), `next_bps` required on epoch transition and hashed against `inner_lite.next_bp_hash`, invariant `next_bp_hash` within an epoch.
   - Exact `approvals_after_next.length == current_bps.length`, distinct validator indices, zero duplicate signatures, fail-closed on any invalid or malleable (`S >= L`) Ed25519 signature.
   - Exact u128 stake quorum: `3 * signed_stake > 2 * total_stake`.
   - Equivocation detection (`K1`): two distinct finalized blocks at the same height freeze the client and record slashable evidence; once frozen (`K2`), all subsequent heads are rejected.
   - Strict monotonic height (`height > head.height`).

## Captured Real NEAR Testnet Chain

| Step | Role | Height | Epoch ID (prefix) | Block Hash (Base58) | Valid Sigs | Signed / Total Stake |
|---|---|---:|---|---|---:|---:|
| 0 | `checkpoint` | 284384452 | `6dEcn7Cf…` | `69FdebWShqWVff5LGgsYxMv69c6TFR7Qrqa7kNDm2fcA` | checkpoint | `next_bps = 20` |
| 1 | `epoch_handoff` | 284427652 | `69JpFAAi…` | `2hZToXV9yjr5HrTiAXBows9P32JKweWsEqFfGN4YH9Xh` | 19/20 | 82.68% |
| 2 | `epoch_handoff` | 284470852 | `yUf4pZuV…` | `9SeKKZjD521DVu5Y3Xq9ue6tX99STGrT9JMXHXo2uS9u` | 18/20 | 66.68% |
| 3 | `epoch_handoff` | 284478737 | `5DUmK9m9…` | `9yTxJYjc4zj8S68TYfR5iwZCEpKbNgAe2k3AVgUS6dCk` | 16/20 | 79.09% |
| 4 | `intra_epoch` | 284478739 | `5DUmK9m9…` | `5cD4JrqELyR42y2XpUSg1Dm2GfT3KiNutmiBobUPKuox` | 17/20 | 79.91% |
| 5 | `intra_epoch` | 284478740 | `5DUmK9m9…` | `CvYPGBPZhg31UGfas8kDmMAwy7iVJarPiXnD6zwuoQ9e` | 17/20 | 79.91% |
| 6 | `intra_epoch` | 284478741 | `5DUmK9m9…` | `7CFdzZk1234B9n65Zm7vGi4zMbYp1voguneTivRkFN9k` | 17/20 | 79.91% |
| 7 | `intra_epoch` | 284478752 | `5DUmK9m9…` | `TwpzvcfBfpoP7iaJDMwjUH69VHjqLwKKwnYg63m4aVa` | 18/20 | 81.85% |

Total: **8 real NEAR testnet blocks, 3 cross-epoch hand-offs, 4 intra-epoch advances, 122 verified real Ed25519 validator signatures.**

## Reproducing Locally (Zero External Dependencies)

Run from `research/near-zk-bridge/`:

```bash
# 1. JS exact nearcore verifier against frozen testnet vectors
node nearhead01/verifier.mjs

# 2. BRIDGE-SEC-02 T2 adversarial mutation suite (46 checks; compares against frozen evidence.json)
node nearhead01/test.mjs

# 3. Independent stdlib-only Python oracle (pure-Python RFC 8032 Ed25519 + JS evidence parity check)
python nearhead01/oracle.py
```

Optional read-only re-capture of fresh public testnet epochs (overwrites `vectors/`):

```bash
node nearhead01/capture.mjs
node nearhead01/test.mjs --freeze
```
