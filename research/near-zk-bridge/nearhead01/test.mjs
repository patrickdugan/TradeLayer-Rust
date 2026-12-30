// NEARHEAD01 T2: BRIDGE-SEC-02 adversarial mutation suite over frozen real NEAR testnet headers.
// Exercises exact nearcore protocol-89 LightClientBlockView decoding, versioned ValidatorStake
// next_bp_hash, real Ed25519 approval verification, u128 >2/3 stake quorum, epoch hand-off
// continuity, equivocation freeze (K1/K2), and Borsh header tampering arms.
//
// Zero external dependencies (Node built-in node:crypto, node:fs, node:assert only).
// Honest authority flags: native_near_finality_verified=true; all custody/Nova/economic flags=false.

import assert from "node:assert/strict";
import { createPrivateKey, createPublicKey, sign as cryptoSign } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import {
  NearLightClient,
  PINNED_CHAIN_ID,
  PINNED_PROTOCOL_VERSION,
  b58decode,
  b58encode,
  computeApprovalMessage,
  computeBpHash,
  decodeAndHashHeader,
  decodeDigest32,
  sha256,
  verifyFrozenVectors,
} from "./verifier.mjs";

const PKCS8_PREFIX = Buffer.from("302e020100300506032b657004220420", "hex");

function clone(obj) {
  return JSON.parse(JSON.stringify(obj));
}

function deterministicEd25519Key(label) {
  const seed = sha256(Buffer.from(`NEARHEAD01/T2/TESTKEY/${label}`, "utf8"));
  const priv = createPrivateKey({
    key: Buffer.concat([PKCS8_PREFIX, seed]),
    format: "der",
    type: "pkcs8",
  });
  const pubRaw = createPublicKey(priv).export({ format: "der", type: "spki" }).subarray(12);
  return {
    label,
    priv,
    pubRaw,
    pubStr: `ed25519:${b58encode(pubRaw)}`,
  };
}

function signEd25519(keyObj, msg) {
  const sigRaw = cryptoSign(null, msg, keyObj.priv);
  return `ed25519:${b58encode(sigRaw)}`;
}

function flipDigestBit(b58Digest) {
  const buf = Buffer.from(decodeDigest32(b58Digest, "flipDigestBit"));
  buf[0] ^= 0x01;
  return b58encode(buf);
}

function flipSigBit(sigStr) {
  const raw = Buffer.from(b58decode(sigStr.slice(8), "sig"));
  raw[0] ^= 0x01;
  return `ed25519:${b58encode(raw)}`;
}

function makeMalleableSig(sigStr) {
  const raw = Buffer.from(b58decode(sigStr.slice(8), "sig"));
  // Set S = ED25519_L (canonical violation: S must be strictly < L).
  const L = (1n << 252n) + 27742317777372353535851937790883648493n;
  const sBuf = Buffer.alloc(32);
  let x = L;
  for (let i = 0; i < 32; i++) {
    sBuf[i] = Number(x & 0xffn);
    x >>= 8n;
  }
  sBuf.copy(raw, 32);
  return `ed25519:${b58encode(raw)}`;
}

function buildNearcoreFormatTestBlock({
  templateLcb,
  height,
  epochId,
  nextEpochId,
  outcomeRoot,
  nextBps,
  signers,
}) {
  const lcb = clone(templateLcb);
  lcb.inner_lite.height = Number(height);
  lcb.inner_lite.epoch_id = epochId;
  lcb.inner_lite.next_epoch_id = nextEpochId;
  lcb.inner_lite.outcome_root = outcomeRoot;
  lcb.inner_lite.next_bp_hash = b58encode(computeBpHash(nextBps, { versioned: true }));
  lcb.next_bps = clone(nextBps);
  const decoded = decodeAndHashHeader(lcb);
  const msg = computeApprovalMessage(decoded.nextBlockHash, BigInt(height) + 2n);
  lcb.approvals_after_next = signers.map((k) => (k ? signEd25519(k, msg) : null));
  return lcb;
}

function run() {
  const vectorUrl = new URL("./vectors/testnet_epochs.json", import.meta.url);
  const manifestUrl = new URL("./vectors/manifest.json", import.meta.url);
  const vectors = JSON.parse(readFileSync(vectorUrl, "utf8"));
  const manifest = JSON.parse(readFileSync(manifestUrl, "utf8"));
  const blocks = vectors.light_client_blocks;

  let checks = 0;
  const categories = {};
  const arms = [];

  function ok(cond, id, category, detail) {
    if (!cond) throw new Error(`FAILED [${id}]: ${detail}`);
    checks++;
    categories[category] = (categories[category] ?? 0) + 1;
    arms.push({ id, category, outcome: "PASS", detail });
  }

  function rejects(fn, pattern, id, category) {
    let errMsg = null;
    try {
      fn();
    } catch (err) {
      errMsg = err instanceof Error ? err.message : String(err);
    }
    ok(
      errMsg !== null && errMsg.includes(pattern),
      id,
      category,
      `rejected with "${pattern}" (got: ${errMsg})`
    );
  }

  // Helper to construct a fresh NearLightClient advanced up to index `upto` (0 = checkpoint only).
  function clientAt(upto) {
    const lc = new NearLightClient(blocks[0].raw, {
      chainId: vectors.chain_id,
      protocolVersion: vectors.protocol_version,
    });
    for (let i = 1; i <= upto; i++) lc.accept(blocks[i].raw);
    return lc;
  }

  // =========================================================================
  // 1. BENIGN CONTROLS (real captured NEAR testnet headers)
  // =========================================================================
  const verified = verifyFrozenVectors(vectorUrl, manifestUrl);
  ok(
    verified.native_near_finality_verified === true && verified.epoch_handoffs >= 3,
    "B0-chain-verify",
    "benign",
    `verified ${verified.blocks_verified} real testnet blocks, ${verified.epoch_handoffs} epoch hand-offs, ${verified.intra_epoch_advances} intra-epoch advances, ${verified.total_verified_signatures} real Ed25519 sigs`
  );

  // Verify every raw block SHA-256 matches manifest record
  for (let i = 0; i < blocks.length; i++) {
    const actualRawHash = sha256(Buffer.from(JSON.stringify(blocks[i].raw), "utf8")).toString("hex");
    assert.equal(actualRawHash, manifest.block_raw_sha256[i].raw_json_sha256);
  }
  ok(true, "B1-manifest-block-hashes", "benign", `all ${blocks.length} raw block JSON SHA-256 digests match manifest`);

  // Verify direct hash linkage observed in real consecutive intra-epoch blocks (LCB[4] -> LCB[5] -> LCB[6])
  ok(
    verified.steps[4].next_block_hash_b58 === verified.steps[5].block_hash_b58 &&
      verified.steps[5].next_block_hash_b58 === verified.steps[6].block_hash_b58,
    "B2-consecutive-next-block-hash",
    "benign",
    "computed next_block_hash on LCB[4] and LCB[5] equals next block's computed block_hash"
  );

  // Verify intra-epoch advance with next_bps = null (optional on intra-epoch updates)
  {
    const lc = clientAt(3);
    const intraNoNextBps = clone(blocks[4].raw);
    intraNoNextBps.next_bps = null;
    const res = lc.accept(intraNoNextBps);
    ok(
      res.height === BigInt(blocks[4].raw.inner_lite.height) && !res.isEpochHandoff,
      "B3-intra-epoch-null-next-bps",
      "benign",
      "real intra-epoch block with next_bps=null accepted with real Ed25519 approvals"
    );
  }

  // Verify authenticated header lookup returns exact outcome_root & block_merkle_root
  {
    const lc = clientAt(blocks.length - 1);
    const lastStep = verified.steps[verified.steps.length - 1];
    const h = lc.header(lastStep.block_hash_b58);
    ok(
      h !== null &&
        h.outcomeRoot === lastStep.outcome_root &&
        h.blockMerkleRoot === lastStep.block_merkle_root,
      "B4-authenticated-head-ring",
      "benign",
      "authenticated light-client head ring exposes verified outcome_root and block_merkle_root"
    );
  }

  // =========================================================================
  // 2. A2 — AUTHORITY: FORGED ED25519 APPROVAL SIGNATURES
  // =========================================================================
  const attackerAdmin = deterministicEd25519Key("adversary-admin");
  const attackerRelayer = deterministicEd25519Key("adversary-relayer");

  // A2a: All validator approvals replaced with distinct admin/relayer/RPC forged Ed25519 signatures
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    const dec = decodeAndHashHeader(mutated);
    mutated.approvals_after_next = mutated.approvals_after_next.map((_, i) =>
      signEd25519(deterministicEd25519Key(`adversary-forger-${i}`), dec.approvalMessage)
    );
    rejects(() => lc.accept(mutated), "invalid approval signature", "A2a-all-forged-admin-relayer-sigs", "authority");
  }

  // A2b: Single forged admin/relayer signature substituted into an active validator slot
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    const dec = decodeAndHashHeader(mutated);
    const firstNonNull = mutated.approvals_after_next.findIndex(Boolean);
    mutated.approvals_after_next[firstNonNull] = signEd25519(attackerAdmin, dec.approvalMessage);
    rejects(() => lc.accept(mutated), "invalid approval signature", "A2b-single-substituted-forged-sig", "authority");
  }

  // A2c: Single forged signature inserted into a previously-null validator slot
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    const dec = decodeAndHashHeader(mutated);
    const nullSlot = mutated.approvals_after_next.findIndex((x) => x === null);
    assert.ok(nullSlot >= 0, "expected at least one null slot in LCB[1]");
    mutated.approvals_after_next[nullSlot] = signEd25519(attackerRelayer, dec.approvalMessage);
    rejects(() => lc.accept(mutated), "invalid approval signature", "A2c-forged-sig-in-null-slot", "authority");
  }

  // A2d: Bit-flipped real Ed25519 signature in LCB[2]
  {
    const lc = clientAt(1);
    const mutated = clone(blocks[2].raw);
    const slot = mutated.approvals_after_next.findIndex(Boolean);
    mutated.approvals_after_next[slot] = flipSigBit(mutated.approvals_after_next[slot]);
    rejects(() => lc.accept(mutated), "invalid approval signature", "A2d-bit-flipped-real-sig", "authority");
  }

  // A2e: Non-canonical malleable Ed25519 signature (S >= L)
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    const slot = mutated.approvals_after_next.findIndex(Boolean);
    mutated.approvals_after_next[slot] = makeMalleableSig(mutated.approvals_after_next[slot]);
    rejects(() => lc.accept(mutated), "invalid approval signature", "A2e-non-canonical-ed25519-S-ge-L", "authority");
  }

  // =========================================================================
  // 3. A3 / A3b — AUTHORITY: SUB-QUORUM STAKE & DUPLICATE / LENGTH ATTACKS
  // =========================================================================
  // A3a: Strip approvals on LCB[1] until signed_stake * 3 <= total_stake * 2
  {
    const lc = clientAt(0);
    const bps = blocks[0].raw.next_bps;
    const totalStake = bps.reduce((acc, v) => acc + BigInt(v.stake), 0n);
    const mutated = clone(blocks[1].raw);
    let signed = bps.reduce(
      (acc, v, idx) => (mutated.approvals_after_next[idx] ? acc + BigInt(v.stake) : acc),
      0n
    );
    // Strip highest-stake active approvals until strictly <= 2/3 threshold
    const activeByStakeDesc = bps
      .map((v, idx) => ({ idx, stake: BigInt(v.stake) }))
      .filter((x) => mutated.approvals_after_next[x.idx] !== null)
      .sort((a, b) => (b.stake > a.stake ? 1 : -1));
    for (const item of activeByStakeDesc) {
      if (signed * 3n <= totalStake * 2n) break;
      mutated.approvals_after_next[item.idx] = null;
      signed -= item.stake;
    }
    assert.ok(signed * 3n <= totalStake * 2n && signed > 0n, "expected non-zero sub-quorum stake");
    rejects(() => lc.accept(mutated), "insufficient finality stake", "A3a-sub-quorum-stripped-approvals", "authority");
  }

  // A3a-edge: Real testnet LCB[2] sits at 66.68% stake; stripping just 1 real signature drops below 2/3!
  {
    const lc = clientAt(1);
    const mutated = clone(blocks[2].raw);
    const firstActive = mutated.approvals_after_next.findIndex(Boolean);
    mutated.approvals_after_next[firstActive] = null;
    rejects(
      () => lc.accept(mutated),
      "insufficient finality stake",
      "A3a-edge-66.68pct-drop-one-real-sig",
      "authority"
    );
  }

  // A3b-extra: Duplicate approval appended (array length 21 != 20)
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    const validSig = mutated.approvals_after_next.find(Boolean);
    mutated.approvals_after_next.push(validSig);
    rejects(
      () => lc.accept(mutated),
      "approval array length mismatch",
      "A3b-extra-duplicate-approval-length",
      "authority"
    );
  }

  // A3b-short: Truncated approvals array (array length 19 != 20)
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.approvals_after_next.pop();
    rejects(
      () => lc.accept(mutated),
      "approval array length mismatch",
      "A3b-short-truncated-approvals-length",
      "authority"
    );
  }

  // A3b-dup-slot: Duplicate a valid validator's signature into a null slot (preserves length 20!)
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    const validSlot = mutated.approvals_after_next.findIndex(Boolean);
    const nullSlot = mutated.approvals_after_next.findIndex((x) => x === null);
    mutated.approvals_after_next[nullSlot] = mutated.approvals_after_next[validSlot];
    rejects(
      () => lc.accept(mutated),
      "duplicate approval signature",
      "A3b-duplicate-sig-copied-to-null-slot",
      "authority"
    );
  }

  // A3b-all-null: All-null approvals array
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.approvals_after_next = mutated.approvals_after_next.map(() => null);
    rejects(() => lc.accept(mutated), "insufficient finality stake", "A3b-all-null-approvals", "authority");
  }

  // =========================================================================
  // 4. R2 / R3 — REPLAY & RETIRED PRODUCER SET ATTACKS
  // =========================================================================
  // R2a: Replay already-accepted real epoch-1 block after advancing to epoch 2
  {
    const lc = clientAt(2);
    rejects(() => lc.accept(blocks[1].raw), "epoch continuity", "R2a-replay-previous-epoch-block", "replay");
  }

  // R2b: Replay checkpoint block (epoch 0) after advancing to epoch 1
  {
    const lc = clientAt(1);
    rejects(() => lc.accept(blocks[0].raw), "epoch continuity", "R2b-replay-checkpoint-epoch-block", "replay");
  }

  // R3a: Epoch skip — submit real epoch-2 block directly onto epoch-0 checkpoint
  {
    const lc = clientAt(0);
    rejects(() => lc.accept(blocks[2].raw), "epoch continuity", "R3a-skip-epoch-handoff", "replay");
  }

  // R3b: Retired epoch-0 producers attempt to sign epoch-1 header (exact nearcore protocol-89 format)
  {
    const V = Array.from({ length: 6 }, (_, i) => deterministicEd25519Key(`val-${i}`));
    const makeBps = (slice) =>
      slice.map((k, idx) => ({
        account_id: `val${idx}.testnet`,
        public_key: k.pubStr,
        stake: "25000000000000000000000000000000",
        validator_stake_struct_version: "V1",
      }));
    const set0 = makeBps(V.slice(0, 4));
    const set1 = makeBps(V.slice(2, 6)); // Validators 0,1 retired; 4,5 joined
    const set2 = makeBps([V[4], V[5], V[2], V[3]]);
    const ep0 = blocks[0].raw.inner_lite.epoch_id;
    const ep1 = blocks[1].raw.inner_lite.epoch_id;
    const ep2 = blocks[2].raw.inner_lite.epoch_id;

    const cp = buildNearcoreFormatTestBlock({
      templateLcb: blocks[0].raw,
      height: 1000n,
      epochId: ep0,
      nextEpochId: ep1,
      outcomeRoot: blocks[0].raw.inner_lite.outcome_root,
      nextBps: set1,
      signers: V.slice(0, 4),
    });
    const lc = new NearLightClient(cp, {
      chainId: PINNED_CHAIN_ID,
      protocolVersion: PINNED_PROTOCOL_VERSION,
      currentBps: set0,
    });
    // Retired epoch-0 producers (V[0..3]) sign an epoch-1 block instead of active epoch-1 set (V[2..5])!
    const forgedByRetired = buildNearcoreFormatTestBlock({
      templateLcb: blocks[1].raw,
      height: 1100n,
      epochId: ep1,
      nextEpochId: ep2,
      outcomeRoot: blocks[1].raw.inner_lite.outcome_root,
      nextBps: set2,
      signers: V.slice(0, 4),
    });
    rejects(
      () => lc.accept(forgedByRetired),
      "invalid approval signature",
      "R3b-retired-producers-sign-next-epoch",
      "replay"
    );
  }

  // R3c: Retired epoch's next_bps (LCB[0].next_bps) substituted into LCB[1]
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.next_bps = clone(blocks[0].raw.next_bps);
    rejects(
      () => lc.accept(mutated),
      "next_bp_hash mismatch",
      "R3c-retired-next-bps-substituted-into-next-epoch",
      "replay"
    );
  }

  // R3d: Real approvals from previous epoch (LCB[1]) replayed onto LCB[2]
  {
    const lc = clientAt(1);
    const mutated = clone(blocks[2].raw);
    mutated.approvals_after_next = clone(blocks[1].raw.approvals_after_next);
    rejects(
      () => lc.accept(mutated),
      "invalid approval signature",
      "R3d-previous-epoch-approvals-replayed",
      "replay"
    );
  }

  // =========================================================================
  // 5. K1 / K2 — EQUIVOCATION, STALE & NON-MONOTONIC HEIGHT
  // =========================================================================
  // K1a: Re-submit current head at exact same height (stale / duplicate real head)
  {
    const lc = clientAt(3);
    rejects(() => lc.accept(blocks[3].raw), "height regression", "K1a-stale-same-height-real-head", "checkpoint");
  }

  // K1b: Non-monotonic lower height within the same real epoch (LCB[4] after LCB[5])
  {
    const lc = clientAt(5);
    rejects(
      () => lc.accept(blocks[4].raw),
      "height regression",
      "K1b-non-monotonic-earlier-real-height",
      "checkpoint"
    );
  }

  // K1c + K2: Equivocating >2/3 quorum at identical height in exact nearcore protocol-89 format
  // freezes the light client, records slashable evidence, and rejects all subsequent valid heads.
  {
    const V = Array.from({ length: 4 }, (_, i) => deterministicEd25519Key(`equiv-${i}`));
    const set = V.map((k, idx) => ({
      account_id: `eqval${idx}.testnet`,
      public_key: k.pubStr,
      stake: "25000000000000000000000000000000",
      validator_stake_struct_version: "V1",
    }));
    const ep0 = blocks[0].raw.inner_lite.epoch_id;
    const ep1 = blocks[1].raw.inner_lite.epoch_id;
    const ep2 = blocks[2].raw.inner_lite.epoch_id;

    const cp = buildNearcoreFormatTestBlock({
      templateLcb: blocks[0].raw,
      height: 284384452n,
      epochId: ep0,
      nextEpochId: ep1,
      outcomeRoot: blocks[0].raw.inner_lite.outcome_root,
      nextBps: set,
      signers: V,
    });
    const lc = new NearLightClient(cp, {
      chainId: PINNED_CHAIN_ID,
      protocolVersion: PINNED_PROTOCOL_VERSION,
      currentBps: set,
    });

    const b1a = buildNearcoreFormatTestBlock({
      templateLcb: blocks[1].raw,
      height: 284427652n,
      epochId: ep1,
      nextEpochId: ep2,
      outcomeRoot: blocks[1].raw.inner_lite.outcome_root,
      nextBps: set,
      signers: [V[0], V[1], V[2], null], // 75% stake
    });
    const b1b = buildNearcoreFormatTestBlock({
      templateLcb: blocks[1].raw,
      height: 284427652n,
      epochId: ep1,
      nextEpochId: ep2,
      outcomeRoot: flipDigestBit(blocks[1].raw.inner_lite.outcome_root), // conflicting root at same height!
      nextBps: set,
      signers: [null, V[1], V[2], V[3]], // 75% stake (V[1], V[2] double-signed!)
    });
    const b1c = buildNearcoreFormatTestBlock({
      templateLcb: blocks[1].raw,
      height: 284427655n,
      epochId: ep1,
      nextEpochId: ep2,
      outcomeRoot: blocks[1].raw.inner_lite.outcome_root,
      nextBps: set,
      signers: V,
    });

    lc.accept(b1a);
    rejects(
      () => lc.accept(b1b),
      "conflicting finalized checkpoints",
      "K1c-equivocating-quorum-same-height",
      "checkpoint"
    );
    ok(
      lc.frozen === true && lc.evidence.length === 1 && lc.evidence[0].height === "284427652",
      "K1d-slashable-equivocation-evidence",
      "checkpoint",
      "equivocation froze light client and recorded slashable conflict evidence"
    );
    rejects(
      () => lc.accept(b1c),
      "light client frozen on equivocation",
      "K2-frozen-client-refuses-valid-head",
      "checkpoint"
    );
  }

  // =========================================================================
  // 6. BORSH / HEADER / COMMITMENT TAMPERING ARMS (real testnet headers)
  // =========================================================================
  // M1: Mutated inner_lite.next_bp_hash
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.inner_lite.next_bp_hash = flipDigestBit(mutated.inner_lite.next_bp_hash);
    rejects(() => lc.accept(mutated), "next_bp_hash mismatch", "M1-mutated-next-bp-hash", "integrity");
  }

  // M2: Substituted validator stake (+1 yoctoNEAR on next_bps[0])
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.next_bps[0].stake = (BigInt(mutated.next_bps[0].stake) + 1n).toString();
    rejects(() => lc.accept(mutated), "next_bp_hash mismatch", "M2-mutated-validator-stake", "integrity");
  }

  // M3: Substituted validator public key in next_bps[0]
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.next_bps[0].public_key = attackerAdmin.pubStr;
    rejects(() => lc.accept(mutated), "next_bp_hash mismatch", "M3-substituted-validator-pubkey", "integrity");
  }

  // M4: Duplicate validator account_id in next_bps
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.next_bps[1].account_id = mutated.next_bps[0].account_id;
    rejects(() => lc.accept(mutated), "duplicate validator account_id", "M4-duplicate-validator-account", "integrity");
  }

  // M5: Missing next_bps (null) on epoch transition
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.next_bps = null;
    rejects(
      () => lc.accept(mutated),
      "missing next_bps on epoch transition",
      "M5-missing-next-bps-on-handoff",
      "integrity"
    );
  }

  // M6: Truncated Borsh digest (prev_block_hash truncated to 31 bytes)
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    const raw31 = decodeDigest32(mutated.prev_block_hash, "prev").subarray(0, 31);
    mutated.prev_block_hash = b58encode(raw31);
    rejects(() => lc.accept(mutated), "expected 32-byte digest", "M6-truncated-borsh-digest-31B", "integrity");
  }

  // M7: Invalid non-base58 characters in inner_lite.outcome_root
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.inner_lite.outcome_root = "0OIl" + mutated.inner_lite.outcome_root.slice(4);
    rejects(() => lc.accept(mutated), "non-base58 character", "M7-malformed-base58-outcome-root", "integrity");
  }

  // M8: Tampered inner_lite.outcome_root (breaks block_hash -> next_block_hash -> Ed25519 approvals)
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.inner_lite.outcome_root = flipDigestBit(mutated.inner_lite.outcome_root);
    rejects(() => lc.accept(mutated), "invalid approval signature", "M8-tampered-outcome-root", "integrity");
  }

  // M9: Tampered inner_lite.block_merkle_root
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.inner_lite.block_merkle_root = flipDigestBit(mutated.inner_lite.block_merkle_root);
    rejects(() => lc.accept(mutated), "invalid approval signature", "M9-tampered-block-merkle-root", "integrity");
  }

  // M10: Tampered inner_lite.prev_state_root
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.inner_lite.prev_state_root = flipDigestBit(mutated.inner_lite.prev_state_root);
    rejects(() => lc.accept(mutated), "invalid approval signature", "M10-tampered-prev-state-root", "integrity");
  }

  // M11: Wrong inner_rest_hash
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.inner_rest_hash = flipDigestBit(mutated.inner_rest_hash);
    rejects(() => lc.accept(mutated), "invalid approval signature", "M11-wrong-inner-rest-hash", "integrity");
  }

  // M12: Wrong prev_block_hash
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.prev_block_hash = flipDigestBit(mutated.prev_block_hash);
    rejects(() => lc.accept(mutated), "invalid approval signature", "M12-wrong-prev-block-hash", "integrity");
  }

  // M13: Wrong next_block_inner_hash
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.next_block_inner_hash = flipDigestBit(mutated.next_block_inner_hash);
    rejects(() => lc.accept(mutated), "invalid approval signature", "M13-wrong-next-block-inner-hash", "integrity");
  }

  // M14: Tampered timestamp_nanosec (+1 ns; catches precision loss from float `timestamp`)
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.inner_lite.timestamp_nanosec = (BigInt(mutated.inner_lite.timestamp_nanosec) + 1n).toString();
    rejects(() => lc.accept(mutated), "invalid approval signature", "M14-tampered-timestamp-nanosec-1ns", "integrity");
  }

  // M15: Tampered height (+1; shifts both inner_lite hash and approval target_height)
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.inner_lite.height += 1;
    rejects(() => lc.accept(mutated), "invalid approval signature", "M15-tampered-height-plus-1", "integrity");
  }

  // M16: Intra-epoch next_bp_hash mutation attempt (LCB[4] mutates commitment mid-epoch)
  {
    const lc = clientAt(3);
    const mutated = clone(blocks[4].raw);
    mutated.inner_lite.next_bp_hash = flipDigestBit(mutated.inner_lite.next_bp_hash);
    rejects(
      () => lc.accept(mutated),
      "next-set commitment changed within epoch",
      "M16-intra-epoch-next-bp-hash-mutation",
      "integrity"
    );
  }

  // M17: Unsupported validator_stake_struct_version
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.next_bps[0].validator_stake_struct_version = "V2";
    rejects(
      () => lc.accept(mutated),
      "unsupported validator_stake_struct_version",
      "M17-unsupported-validator-stake-version",
      "integrity"
    );
  }

  // M18: Unsupported SPICE chunk_execution_root in non-SPICE protocol-89 profile
  {
    const lc = clientAt(0);
    const mutated = clone(blocks[1].raw);
    mutated.inner_lite.chunk_execution_root = mutated.inner_lite.outcome_root;
    rejects(
      () => lc.accept(mutated),
      "unsupported chunk_execution_root",
      "M18-unsupported-spice-chunk-execution-root",
      "integrity"
    );
  }

  // M19: Legacy unversioned Nomicon bp_hash DOES NOT match protocol-89 versioned next_bp_hash
  {
    const unversionedHash = b58encode(computeBpHash(blocks[0].raw.next_bps, { versioned: false }));
    const versionedHash = b58encode(computeBpHash(blocks[0].raw.next_bps, { versioned: true }));
    ok(
      versionedHash === blocks[0].raw.inner_lite.next_bp_hash && unversionedHash !== versionedHash,
      "M19-versioned-vs-legacy-bp-hash",
      "integrity",
      `protocol 89 uses versioned ValidatorStake enum discriminant 0x00 (${versionedHash} != legacy ${unversionedHash})`
    );
  }

  return {
    experiment: "BRIDGE-SEC-02-T2 / NEARHEAD01",
    checks,
    categories,
    chain_id: vectors.chain_id,
    protocol_version: vectors.protocol_version,
    nearcore_version: vectors.nearcore_version,
    nearcore_commit: vectors.nearcore_commit,
    vectors_sha256: verified.vectors_sha256,
    blocks_verified: verified.blocks_verified,
    epoch_handoffs: verified.epoch_handoffs,
    intra_epoch_advances: verified.intra_epoch_advances,
    total_verified_signatures: verified.total_verified_signatures,
    protocol_parameters: {
      genesis_height: vectors.protocol_config.genesis_height,
      epoch_length_blocks: vectors.protocol_config.epoch_length,
      num_block_producer_seats: vectors.protocol_config.num_block_producer_seats,
      observed_producer_set_size: blocks[0].raw.next_bps.length,
      unbonding_epochs_reference: 4,
      unbonding_blocks_nominal: vectors.protocol_config.epoch_length * 4,
    },
    steps: verified.steps,
    arms,
    native_near_finality_verified: true,
    deposit_verified: false,
    nova_verified: false,
    btc_anchor_verified: false,
    tl_state_verified: false,
    near_decider_verified: false,
    economic_authorized: false,
    production_ready: false,
  };
}

const result = run();
const evidenceUrl = new URL("./evidence.json", import.meta.url);
if (process.argv.includes("--freeze")) {
  writeFileSync(evidenceUrl, JSON.stringify(result, null, 2) + "\n", "utf8");
} else {
  const frozen = JSON.parse(readFileSync(evidenceUrl, "utf8"));
  assert.deepEqual(JSON.parse(JSON.stringify(result)), frozen);
}
console.log(JSON.stringify(result, null, 2));
