# In-protocol ZK verification: shared design

Status: design 2026-11-09; rollout step 1 is built for the Nova profile (`src/zk_nova/`,
[ZK_VERIFIER_NOVA.md](ZK_VERIFIER_NOVA.md)) and step 2 for phase 1 on the joint typed path and on
the `tradelayer-node` path (section "Phase 1 as built" below). Step 3 has a kit,
[ops/zk-staging](../ops/zk-staging/README.md), dry-run on regtest; the testnet4 run has not happened.
The STARK profile is not built. Before this work
TradeLayer-Rust had no in-protocol proof verifier: `src/zk_batch.rs` only inspects zkTL Cairo batch claims and prints
`stwo_proof=UNVERIFIED`, and the legacy proof-related types (30, 32-35) are ported only as far as
the pinned JavaScript goes (`docs/SOURCE_PROOF_LIFECYCLE.md`, `docs/ZK_CAIRO_INTEGRATION.md`).

Two proof systems are designed against this shared frame:

- [ZK_VERIFIER_STARK.md](ZK_VERIFIER_STARK.md): a transparent, hash-based STARK verifier.
- [ZK_VERIFIER_NOVA.md](ZK_VERIFIER_NOVA.md): a Nova folding SNARK over Pallas/Vesta with
  Spartan compression.

## Opcode

A new transaction type, **36 `ZK Verify`**. Types 0-35 are taken, and type 34 is already
ambiguous (tradelayer.js: Cross-Layer Bridge; zkTL: ZK batch move), so no existing number is
reused. Type 36 is inert until the Registry `Activate` action enables it at a height, like every
other type (`docs/ACTIVATION*.md`); before activation the source runner rejects it as unknown.

Payload (after the `tl` marker, in the wire codec):

| field | meaning |
|---|---|
| `system` | 1 = STARK profile, 2 = Nova profile (each doc defines one fixed profile) |
| `program` | 32-byte id of a registered statement program (below) |
| `public_inputs` | the statement's public inputs, length fixed by the program entry |
| `proof_ref` | either the proof inline, or a 32-byte hash of a proof carried in the same transaction's witness (see Data availability) |
| `expiry` | last Bitcoin height at which this transaction may be admitted |

## Program registry

A proof means nothing without a fixed statement. Proofs are accepted only for **registered
programs**:

- A new Registry action `RegisterZkProgram { system, program_id, verifying_key_hash,
  public_input_layout, effect, verifier_version }`. It is admitted only from the registry admin
  (the same authority as other Registry actions), and entries are immutable once recorded.
- `program_id` is the hash of the circuit/AIR description and its verifying key, so a changed
  circuit is a new program.
- `verifier_version` pins the exact verifier code path. A verifier bug fix is a new version
  activated at a height, never a silent change: old proofs keep their verdicts.

## Statement binding

Every registered program's public inputs **must** begin with this binding prefix, and the
verifier refuses a proof whose prefix does not equal the values the node computes itself:

1. Network genesis hash and the TradeLayer economic anchor (`EconomicConfig::anchor`).
2. The sender address (as authenticated by admission slice 1, `docs/ADMISSION.md`) and the
   transaction's `expiry`. This stops a third party from copying a proof out of the mempool
   and claiming its effect, and stops replay after expiry.
3. The program id.

Programs that read TradeLayer state also bind a **state root at a stated height**. Today no
root is shared between the Rust ledger and any circuit (zkTL's roots are a different namespace,
`docs/TLPT_ZKTL_ALIGNMENT.md`). A state-reading program therefore needs a canonical,
circuit-friendly commitment of the relevant namespace maintained by the economic owner, defined
per system (Poseidon2 for the STARK profile, Poseidon over Pallas for Nova). That commitment is a
consensus format change and is phase 2 below.

## Admission and determinism

- Verification is a pure function of (verifier version, program entry, public inputs, proof
  bytes). It must be bit-exact across implementations. It runs in the source runner's validity
  phase, like every other type check, and an invalid proof is a rejected transaction with a
  typed reason, never a panic.
- **Budget.** A block admits at most `MAX_ZK_VERIFY_PER_BLOCK` type-36 transactions and at most
  `MAX_ZK_PROOF_BYTES` of proof data. Each program entry records a measured worst-case
  verification time; a block's summed worst case stays under a per-block limit, so a block
  full of proofs cannot stall nodes.
- **Fee.** Each verification charges a protocol fee in the activation's fee property, debited
  before verification and kept on failure, so failing proofs cost the submitter.
- **Zero external crates.** `scripts/check_rust_supply_chain.py` admits no third-party crate in
  the consensus package. Both verifiers are written in this crate from their specifications,
  and checked against reference provers through test vectors (fixtures plus an independent
  script, as the other independent oracles in `scripts/` do). Admitting a verifier crate instead
  would be a supply-chain policy change for the owner to decide.

## Data availability

The proof must be retrievable by every node that replays the chain.

- Small proofs (the Nova profile) go inline in the OP_RETURN payload. Bitcoin Core 31.1, pinned
  in this repository, relays large OP_RETURN outputs by default; a standard transaction stays
  under 400,000 weight units.
- Large proofs (the STARK profile) go in the spending input's witness (a Taproot script-path
  envelope), and the payload carries their hash. Witness bytes are in the block, so DA equals
  block availability and `admission.rs` already binds witnesses through the BIP141 commitment.
- Off-chain storage with an on-chain hash is not admitted: a node that cannot fetch the proof
  could not decide the transaction, which would make consensus depend on a server.

## Effects

Phase 1 (no custody movement): a verified proof records a **statement receipt**
`(program_id, public_inputs hash, sender, height, txid)` in the registry. Other types read
receipts through registered effects:

- ZK credential attestation: a proof of membership in an issuer's credential set
  (no identity revealed) records an attestation on a clearlist, which `tl_check_kyc` then
  reports like any other active attestation.
- Cross-chain facts: a proof of a Litecoin or other-chain header chain or payment
  (the Raito-Scrypt and `nova-header-chain` statements) records a checkpoint other types can
  reference, for example a Litecoin-side bridge leg.
- Oracle data proven from a signed source, recorded as an oracle publication.

Phase 2 (custody movement) needs the state-root commitment above and a reviewed circuit:

- Type 32-style batch moves: a proof that a batch of transfers takes the committed root S to S',
  with the economic owner checking S against its own root before applying S'.
- Bridge legs that release TradeLayer balances against a proven other-chain event.

Phase 2 is a consensus change to state commitments; it is not started until phase 1 is live.

## Rollout

1. Specify the profile (each doc), write the verifier and its independent oracle, and run
   adversarial vectors: truncated, bit-flipped and cross-program proofs, plus prefix mismatches.
2. Implement type 36 and `RegisterZkProgram` behind activation, phase 1 effects only.
3. Testnet4 staging with `tradelayer-node`: register a test program, submit valid and invalid
   proofs, and check the deterministic verdicts across two nodes.
4. Mainnet activation height set by the registry admin.

## Phase 1 as built (`ZkVerifyV1`)

Code: `src/zk_verify.rs` (types, frame codec, binding, budget, verifier trait, mock),
`src/registry_zk.rs` (registry state, type-36 transition, snapshot section), `src/joint.rs` and
`src/joint_chain.rs` (fee and block loop), `src/service_routes.rs` and `src/service_view.rs`
(`tl_getZkReceipts`). Tests: `tests/zk_verify.rs`, one case in `tests/service_view.rs`.

**Placement.** `ZkVerifyV1` is an opt-in policy of the registry, set before the first block
(`Registry::new_zk_verify_v1`, `JointChainState::enable_zk_verify_v1`) with the fee configuration.
Without it nothing changes: `Activate` still rejects type 36 as `InvalidType`, `MAX_ACTIVATION_TYPE`
stays 35, the 36-slot activation array and `TRANSACTION_CATALOG` are untouched, and registry
snapshots stay `TLRG\x01`. With it, `Activate` accepts type 36 (stored beside the array in
`zk_activation`), and `RegisterZkProgram` and type 36 are checked against that activation like any
other type (not active, or activated in the same block, is an invalid transaction).

**Built as designed.**

- `RegisterZkProgram { system, program_id, key_bytes, public_input_layout, effect,
  verifier_version, max_verify_ms, ext }`: admin only, immutable, keyed by `program_id` =
  SHA-256(`TradeLayer/ZkProgram/v1/` || canonical encoding of the other fields). `ext` (z0 pins
  and a statement key, below) is empty for a plain program and then adds nothing to the id. Duplicate
  refused, id mismatch refused, system 1 (STARK) refused, `key_bytes` 1..4096 bytes, layout
  1..64 elements, `max_verify_ms` 1..4000. `key_bytes` must decode as a Nova
  `RegisteredNovaKey` whose generator counts equal its `N` and whose arity is half the layout
  (`check_nova_key`); this needs no generator work.
- Type 36 payload `{ system, program_id, public_inputs, proof, expiry }`, binary frame
  `"tl" 0x24 | system | program_id | expiry u64 | n u32 | n*32 | proof_len u32 | proof`.
  The legacy ASCII parser cannot express type 36 (one base-36 selector character) and still
  rejects it.
- Binding: public input 0 must equal `binding_element(genesis, anchor, sender, expiry, program_id)`,
  derived by the node (genesis from the network profile, anchor from the chain's anchor tip,
  sender from the transaction actor). Mismatch rejects. The verifier receives the inputs with the
  binding element first.
- Verifier boundary `ZkVerifier::verify(system, key_bytes, num_steps, public_inputs, proof) ->
  Result<VerifiedStatement, ZkReject>`. `ZkNovaAdapter` is the Nova verifier: the public inputs
  are `z0 || zn` (`F_arity` canonical Pallas-scalar elements each, binding element as `z0[0]`),
  and it accepts only if `zk_nova::verify` takes exactly that `z0` to exactly that `zn` in
  `num_steps` steps. Generator tables are derived once per process. `MockZkVerifier` accepts one
  magic proof and serves the consensus tests that do not exercise proof math.
- Budgets per block: `MAX_ZK_VERIFY_PER_BLOCK` = 8, `MAX_ZK_PROOF_BYTES` = 256 KiB summed,
  `MAX_ZK_BLOCK_VERIFY_MS` = 4000 summed over `max_verify_ms`, plus `MAX_ZK_TX_PROOF_BYTES` =
  64 KiB per transaction. Charged in block order immediately before the verifier runs; a
  transaction over a cap is rejected and charges nothing.
- Fee: a ledger transfer of `ZkFeePolicy.amount_atoms` of `ZkFeePolicy.property` from the sender to
  `ZkFeePolicy.sink`, debited before verification and kept on every rejection. The joint owner has
  no fee cache, and its sole ledger is the existing mechanism that moves property balances, so the
  "activation's fee property" of the design is this configured property. The fee transfer's
  replay id is SHA-256(`TradeLayer/ZkFee/v1/` || txid). An unpayable fee makes the transaction
  invalid (the block is refused), like any other transfer that cannot be afforded.
- Outcomes: after activation and fee, every failure is a typed `ZkRejectReason` (expired,
  unknown program, system mismatch, oversize proof, public input count, the three budgets, binding
  mismatch, proof envelope, receipt table full, verifier verdict, statement-hash mismatch,
  initial-state pin, statement consumed). The
  transaction is consumed (its txid is a replay marker) and the block continues. Rejections are
  returned in `ZkTxReport`s and are not persisted.
- Effect: a verified type 36 appends `StatementReceipt { program_id, public_inputs_hash, sender,
  height, txid }` to the registry. No balance moves. At most 100,000 receipts.
- Query: `POST /tl_getZkReceipts` with `programId` (64 hex) and/or `address`, target
  `registry.zk_receipts`, reading `JointProtocolState::registry()` through the economic read view.
- Snapshot: registries with the policy on write `TLRG\x02` (v1 body, then fee policy, type-36
  activation, programs, receipts); all others write the unchanged v1. A v2 body under the v1 magic
  is refused. A registry holding at least one program with a nonempty `ext` writes `TLRG\x03`
  instead: the v2 body with each program's extension after its fields and the consumed statement
  nullifiers (ascending, at most one per receipt) after the receipts. Each state has exactly one
  encoding: v3 is refused when no program is extended and v2 when one is. Receipts roll back with the block (the registry is part of the cloned pre-block
  state) and travel in `TLJP`/`TLJC` checkpoints inside the embedded registry bytes.

**Initial-state pins and statement keys (`ZkProgramExt`).** Two optional program constraints for
programs whose statements must mean something beyond "some proof exists"
(`research/near-zk-bridge/mythos/NOVA_STATEMENT_V2.md` section 6, audit findings C2 and H1).

- `z0_pins: [(index, value)]`. Nova proves `zn = F^n(z0)` for whatever `z0` the prover supplies,
  so a header-chain or light-client program is only as good as the start state the verifier
  insists on. A pinned program accepts a proof only if `public_inputs[index] == value` for every
  pin; otherwise the transaction is rejected with `InitialStatePin` before budget or verifier.
  Indices are strictly increasing in `1..layout/2` (the `z0` half; index 0 is the binding
  element), values canonical Pallas scalars, at most 64 pins.
- `statement_key: [index]`. Indices (strictly increasing, in `1..layout`) whose values identify a
  statement. After a proof of such a program verifies, the registry records the statement
  nullifier SHA-256(`TradeLayer/ZkStatementKey/v1/` || program_id || u32 count || (u32 index ||
  input)*). A later proof with the same key values is rejected with `StatementConsumed` before
  budget or verifier, whichever sender submits it and whatever its binding element, expiry or
  block. Index 0 cannot be in a key, so a fresh binding cannot renew a statement. A program
  without a key keeps phase-1 behavior: the same statement may be receipted more than once
  (replay protection is per txid only). Any future custody effect must use a key.
- Encoding. `ext` = `pins u16 | (index u32 | value 32)* | keys u16 | index u32*`. It is appended
  to the `program_id` preimage as `"ext/v1/" || ext` only when nonempty; the v1 preimage's length
  is fixed by its key length, so plain and extended ids never share a preimage. The 0x25 frame
  carries `ext` after the key, present exactly when nonempty (an explicit empty extension is
  refused as trailing bytes). Consumed nullifiers roll back with the block like receipts.
- Tests (`tests/zk_verify.rs`, mock verifier over the NHC1 key's arity-17 layout):
  `empty_extension_keeps_program_ids_and_frames_unchanged`,
  `registration_validates_pins_and_statement_keys`,
  `z0_pins_refuse_any_other_start_state_before_the_verifier`,
  `statement_key_accepts_each_statement_once_across_senders_bindings_and_blocks`,
  `registry_snapshot_v3_is_written_only_for_extended_programs_and_is_canonical`.

**Differences from the design.**

- No `num_steps` field exists in the designed payload and the Nova verifier needs one. The first
  four bytes of `proof` carry it (big-endian, at least 1); the rest is the proof. Binding does not
  cover it; a wrong value fails verification.
- The binding prefix is one field element (a SHA-256 of the five values with the top three bits
  cleared), not five, because genesis and anchor are 256-bit values and do not fit one Pallas
  element.
- Type-36 items travel as `JointBlockItem::Zk` in `UnverifiedJointZkBlock`
  (`JointChainState::apply_unverified_zk_block`), not as a `JointOperation` variant, so no existing
  exhaustive match over operations and no economic history format changed. The one edit outside
  the registry and joint owners is an arm in `src/economic_snapshot_impl.rs`: the economic history
  writer refuses `RegisterZkProgram` (no tag; format unchanged).
- The Types decoder and the source validity rules execute pinned JavaScript and have no type 36
  (the activation rule refuses any type above 35), so the node path below carries type 36 beside
  them as source rows, not through the Types decoder.

**Node path.** `tradelayer-node` reaches type 36 through the economic owner, behind the same
opt-in policy.

- Config: `SourceConsensusConfig.zk_verify: Option<ZkFeePolicy>` (inside `EconomicConfig.source_consensus`;
  the node config carries it as the optional `zk_verify` section, `docs/NODE.md`). When set, the owner
  creates its registry with `ZkVerifyV1` before the first block. The retained bootstrap, and so both
  pinned commitments, stay the pristine joint's. The policy needs a source owner without native
  entitlements, contract binding or insurance, and a fee sink outside the `~` namespace. Unset, no
  config, snapshot, checkpoint or fixture byte differs: the registry stays `TLRG\x01`, the source state
  encoding never changes, and the source runner treats a `~zk:` payload as the unknown payload it is.
- Wire. Three binary frames, all `"tl"` then one raw byte, integers big-endian:

  | byte | frame | body |
  |---|---|---|
  | 0x24 | type 36 `ZK Verify` | the payload above |
  | 0x25 | `RegisterZkProgram`, admin only | `system u8 | program_id 32 | layout u32 | effect u8 | verifier_version u32 | max_verify_ms u32 | key_len u32 | key [| ext]` (key at most 4096 bytes; `ext` present exactly when nonempty, nothing after it) |
  | 0x26 | activation of type 36, admin only | `code_hash 32` |

  The source activation rule cannot name type 36, so 0x26 is the activation path; `Activate { types: [36] }`
  is what it applies. Codec: `ZkNodeFrame`, `ZkRegisterPayload`, `ZkActivatePayload` in
  `src/zk_verify.rs`. A frame is carried in one OP_RETURN push (OP_PUSHDATA1 or OP_PUSHDATA2).
- Admission. `admission::admit_block_with_zk_frames(.., true)` also authenticates a carrier that is one of
  the three frames; the sender is the input-0 address, as for every candidate. `node_ingest` asks for it only
  when the node has the policy on. Without the policy admission refuses these carriers as `MalformedCarrier`,
  as before.
- Rows. `node_ingest` turns an authenticated frame that decodes and is at most `MAX_ZK_NODE_FRAME_BYTES`
  (30,000) into a `SourceTransaction` with `payload = "~zk:" + frame in lowercase hex`, the block
  position, the txid and the admitted sender. Rows keep block order, so ZK rows and source
  transactions interleave by position. `~` is no base-36 digit, so a row is never a funding payload:
  ZK rows run in the second partition, in position order, after the funding transactions.
- Execution (`EconomicBlockStage::apply_zk_row_unverified`, `consensus_source::execute_block_unverified`):
  a repeated txid is `AlreadyProcessed`. Otherwise the row is applied to a clone of the joint state with the
  rules of the joint path: activation gate, fee debit (kept on every later rejection), the per-block
  `ZkBlockBudget` (one per block, charged in position order), the binding computed from the network genesis,
  the owner's anchor (`config.anchor.id`), the admitted sender, the expiry and the program id, then the
  verifier. Frames 0x25 and 0x26 are `Registry` actions by the sender, so only the admin succeeds, and a
  registration needs type 36 activated in an earlier block.
  Receipt dispositions: `Applied` with reason `zk:verified`, `zk:registered` or `zk:activated`;
  `EconomicRejected` with `zk:rejected:<ZkRejectReason>` (the fee is kept, the txid is consumed) or
  `zk:invalid:<error>` (the transaction is invalid: not activated, not admin, fee unpayable, replay; the
  clone is dropped, nothing changes); `Invalid` with `zk:invalid:payload|frame|sender|register` for a row that
  cannot be decoded. A block never fails because of a ZK row.
- Verifier. The verifier is injected: `NodeIngest::with_zk(ZkIngest::new(verifier))`, and the chain methods
  `apply_source_zk_unverified_block(.., verifier)` (`EconomicChain`, `DurableEconomicChain`) and
  `EconomicState::apply_source_block_zk_unverified`. `tradelayer-node` uses `ZkNovaAdapter`. The older entry
  points have no verifier and refuse a block that holds a ZK row. `apply` refuses a ZK ingest over a chain whose
  config lacks the policy.
- Rollback and restart. The source frame retains every row and every receipt, and the rollback window replays
  frames, so the window's block inputs include the ZK rows. A replay (checkpoint verification, rollback,
  window eviction) runs every rule again and takes only the proof verdict from the recorded receipt reason
  (`RecordedZkVerifier`): the multi-second verification runs once, when the block is first applied. The
  registry (programs, receipts, fee policy, type-36 activation, consumed statement keys) is inside the
  embedded owner snapshot as `TLRG\x02` (`TLRG\x03` once a program carries an extension), and `verify` requires the registry policy to equal the config's. A checkpoint is as
  trustworthy as the process that wrote it, like every other recorded verdict.

**Recorded-verdict trust boundary (Audit Finding H2 / W5).**

- `RecordedZkVerifier` maps a receipt reason string (`"zk:verified"` or `zk:rejected:...`) to a
  verifier verdict without executing proof math. For a node replaying its own local `StatementReceipt`
  history during checkpoint restoration, rollback, or window eviction, this is a bounded local cache.
- Importing a foreign receipt bundle or snapshot and trusting `"zk:verified"` without re-running the
  live cryptographic verifier would make state authentication circular. Therefore:
  1. `ZkEffect::is_value_moving()` classifies whether an effect can move balances or custody
     (`false` for phase-1 `StatementReceipt`, `true` for any future phase-2 custody effect).
  2. `ZkVerifier::is_recorded()` defaults to `false` for live verifiers (`ZkNovaAdapter`,
     `MockZkVerifier`) and returns `true` on `RecordedZkVerifier`.
  3. `assert_recorded_verdict_allowed(effect, verifier)` and
     `assert_recorded_verdict_policy(value_moving, verifier)` enforce fail-closed refusal
     (`ZkRejectReason::RecordedVerdictDisallowed`) whenever `verifier.is_recorded()` is `true` for a
     value-moving effect. Both `Registry::zk_outcome` and `consensus_source::execute_block_unverified`
     enforce this boundary before accepting any verdict, and `RecordedZkVerifier::verify_for_effect` /
     `verify_with_value_policy` expose the same policy gate directly.
  4. Any value-moving custody effect (including bridge deposit admission) MUST execute a live
     cryptographic verifier (`ZkNovaAdapter` / native consensus verification) and NEVER accept a
     recorded `"zk:verified"` receipt as proof authority.
- Query. `tl_getZkReceipts` reads `registry().zk_receipts()` of the node's economic state.
- Cost. The source history keeps a frame in hex, so a 12 KB Nova proof takes about 24 KB of the 16 MiB
  source-history budget (`MAX_SOURCE_HISTORY_BYTES`), which covers the frames retained in the rollback
  window (they are evicted as the window advances): about 650 such proofs per window. A retained row is
  bounded to 64 KiB, which bounds a frame to `MAX_ZK_NODE_FRAME_BYTES`. Rows count against the budget
  whatever their outcome, as legacy rows do.

**Node path tests.** `tests/zk_node.rs` (economic owner over rows, both source snapshot variants, mock
verifier): frame codecs, policy on and off, activation, registration, fee order, budgets, replay marker,
malformed rows, checkpoint restore, rollback through window eviction, reorg, durable restart and the
receipt query. `tests/node_ingest.rs` (signed transactions, admission, runner): activation, registration,
verified and rejected proofs with the mock verifier, the policy-off refusal, a reorg that equals the winning
branch from scratch, restart, the strict config section, and
`a_real_bound_proof_is_verified_by_the_node` (release build, `ZkNovaAdapter`). Fixtures:
`fixtures/node_zk_frames.tsv` (written by `write_zk_frames`), `fixtures/node_zk_vectors.tsv` (signed by
`scripts/generate_node_zk_vectors.py`, `--check` compares bytes) and
`fixtures/zk_nova/cubic_bound_node.{meta.tsv,proof.hex}`, a proof of the cubic circuit whose `z0` is the
binding element of the holder, the Bitcoin genesis and the test anchor (`gen_proofs`, `NOVA_CUBIC_Z0`).

**Not built.** The STARK verifier, data availability through witnesses, state-root binding,
receipt-consuming effects (clearlist attestation, checkpoints, oracle data), and all of phase 2.

**End to end.** `tests/zk_verify.rs`
(`bound_real_proof_records_a_receipt_and_cannot_be_reused_by_another_sender`, release build)
registers the cubic test circuit, submits a real nova-snark proof whose `z0` is alice's binding
element, and records her receipt; in the same block bob's unchanged copy is rejected for its
binding and bob's copy with his own binding element is rejected by the verifier. All three pay the
fee.
