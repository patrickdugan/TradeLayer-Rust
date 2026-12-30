// NEARHEAD01: exact nearcore LightClientBlockView Borsh decoder & consensus verifier.
// Pinned to nearcore 2.15.2 (commit 9f1d56366df7f77f2c3508336a602348ffda236a), protocol_version 89.
// Zero external dependencies (Node built-in node:crypto and node:fs only).
// Research verifier only: native_near_finality_verified does NOT authorize custody or minting.

import { createHash, createPublicKey, verify as cryptoVerify } from "node:crypto";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

export const PINNED_PROTOCOL_VERSION = 89;
export const PINNED_NEARCORE_VERSION = "2.15.2";
export const PINNED_NEARCORE_COMMIT = "9f1d56366df7f77f2c3508336a602348ffda236a";
export const PINNED_CHAIN_ID = "testnet";
export const INNER_LITE_BORSH_LEN = 208;
export const APPROVAL_MSG_LEN = 41;
export const MAX_PRODUCER_SET_SIZE = 256;

const U64_MAX = (1n << 64n) - 1n;
const U128_MAX = (1n << 128n) - 1n;
const ED25519_L = (1n << 252n) + 27742317777372353535851937790883648493n;
const ED25519_SPKI_PREFIX = Buffer.from("302a300506032b6570032100", "hex");
const BASE58_ALPHABET = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const ACCOUNT_ID_RE = /^(([a-z0-9]+[-_])*[a-z0-9]+\.)*([a-z0-9]+[-_])*[a-z0-9]+$/;
const DECIMAL_UINT_RE = /^(0|[1-9][0-9]*)$/;

export function req(cond, msg) {
  if (!cond) throw new Error(msg);
}

export function sha256(...parts) {
  const h = createHash("sha256");
  for (const p of parts) h.update(p);
  return h.digest();
}

export function b58decode(str, label = "base58") {
  req(typeof str === "string" && str.length > 0, `invalid ${label}: expected non-empty base58 string`);
  let n = 0n;
  for (const ch of str) {
    const idx = BASE58_ALPHABET.indexOf(ch);
    req(idx >= 0, `invalid ${label}: non-base58 character`);
    n = n * 58n + BigInt(idx);
  }
  const bytes = [];
  while (n > 0n) {
    bytes.push(Number(n & 0xffn));
    n >>= 8n;
  }
  bytes.reverse();
  let leadingZeros = 0;
  for (const ch of str) {
    if (ch === "1") leadingZeros++;
    else break;
  }
  const out = Buffer.concat([Buffer.alloc(leadingZeros), Buffer.from(bytes)]);
  req(b58encode(out) === str, `invalid ${label}: non-canonical base58`);
  return out;
}

export function b58encode(buf) {
  const b = Buffer.isBuffer(buf) ? buf : Buffer.from(buf);
  let n = 0n;
  for (const byte of b) n = (n << 8n) | BigInt(byte);
  let out = "";
  while (n > 0n) {
    out = BASE58_ALPHABET[Number(n % 58n)] + out;
    n /= 58n;
  }
  for (const byte of b) {
    if (byte === 0) out = "1" + out;
    else break;
  }
  return out || "1";
}

export function decodeDigest32(str, label = "digest") {
  const buf = b58decode(str, label);
  req(buf.length === 32, `expected 32-byte digest for ${label} (got ${buf.length})`);
  return buf;
}

export function u8(v) {
  req(Number.isInteger(v) && v >= 0 && v <= 0xff, "u8 out of range");
  return Buffer.of(v);
}

export function u32le(v) {
  req(Number.isInteger(v) && v >= 0 && v <= 0xffffffff, "u32 out of range");
  const b = Buffer.alloc(4);
  b.writeUInt32LE(v, 0);
  return b;
}

export function parseU64(v, label = "u64") {
  let x;
  if (typeof v === "bigint") {
    x = v;
  } else if (typeof v === "number") {
    req(Number.isSafeInteger(v) && v >= 0, `invalid ${label}: unsafe or negative integer`);
    x = BigInt(v);
  } else if (typeof v === "string") {
    req(DECIMAL_UINT_RE.test(v), `invalid ${label}: expected canonical decimal integer`);
    x = BigInt(v);
  } else {
    throw new Error(`invalid ${label}: unexpected type`);
  }
  req(x >= 0n && x <= U64_MAX, `invalid ${label}: out of u64 range`);
  return x;
}

export function u64le(v, label = "u64") {
  const x = parseU64(v, label);
  const b = Buffer.alloc(8);
  b.writeBigUInt64LE(x, 0);
  return b;
}

export function parseU128(v, label = "u128") {
  let x;
  if (typeof v === "bigint") {
    x = v;
  } else if (typeof v === "string") {
    req(DECIMAL_UINT_RE.test(v), `invalid ${label}: expected canonical decimal u128 string`);
    x = BigInt(v);
  } else {
    throw new Error(`invalid ${label}: unexpected type`);
  }
  req(x >= 0n && x <= U128_MAX, `invalid ${label}: out of u128 range`);
  return x;
}

export function u128le(v, label = "u128") {
  const x = parseU128(v, label);
  const b = Buffer.alloc(16);
  b.writeBigUInt64LE(x & U64_MAX, 0);
  b.writeBigUInt64LE(x >> 64n, 8);
  return b;
}

export function borshString(s, label = "string") {
  req(typeof s === "string", `invalid ${label}: expected string`);
  const bytes = Buffer.from(s, "utf8");
  return Buffer.concat([u32le(bytes.length), bytes]);
}

export function validateAccountId(accountId) {
  req(
    typeof accountId === "string" &&
      accountId.length >= 2 &&
      accountId.length <= 64 &&
      ACCOUNT_ID_RE.test(accountId),
    `invalid NEAR account_id: ${String(accountId)}`
  );
  return accountId;
}

export function parsePublicKey(pkStr) {
  req(typeof pkStr === "string", "invalid public_key: expected string");
  if (pkStr.startsWith("ed25519:")) {
    const raw = b58decode(pkStr.slice(8), "ed25519 public_key");
    req(raw.length === 32, `expected 32-byte ed25519 public key (got ${raw.length})`);
    return { keyType: "ed25519", tag: 0, raw };
  }
  if (pkStr.startsWith("secp256k1:")) {
    const raw = b58decode(pkStr.slice(10), "secp256k1 public_key");
    req(raw.length === 64, `expected 64-byte secp256k1 public key (got ${raw.length})`);
    return { keyType: "secp256k1", tag: 1, raw };
  }
  throw new Error(`unsupported public_key prefix: ${pkStr.slice(0, 16)}`);
}

export function parseSignature(sigStr) {
  req(typeof sigStr === "string", "invalid signature: expected string");
  if (sigStr.startsWith("ed25519:")) {
    const raw = b58decode(sigStr.slice(8), "ed25519 signature");
    req(raw.length === 64, `expected 64-byte ed25519 signature (got ${raw.length})`);
    return { keyType: "ed25519", tag: 0, raw };
  }
  if (sigStr.startsWith("secp256k1:")) {
    throw new Error("secp256k1 approval signatures unsupported in NEARHEAD01");
  }
  throw new Error(`unsupported signature prefix: ${sigStr.slice(0, 16)}`);
}

function readU256LE(buf) {
  let n = 0n;
  for (let i = buf.length - 1; i >= 0; i--) n = (n << 8n) | BigInt(buf[i]);
  return n;
}

export function verifyEd25519(pkRaw32, message, sigRaw64) {
  if (!Buffer.isBuffer(pkRaw32) || pkRaw32.length !== 32) return false;
  if (!Buffer.isBuffer(sigRaw64) || sigRaw64.length !== 64) return false;
  // Enforce canonical Ed25519 S < L (matches RFC 8032 & ed25519-dalek strict verification).
  const sScalar = readU256LE(sigRaw64.subarray(32, 64));
  if (sScalar >= ED25519_L) return false;
  try {
    const pubKey = createPublicKey({
      key: Buffer.concat([ED25519_SPKI_PREFIX, pkRaw32]),
      format: "der",
      type: "spki",
    });
    return cryptoVerify(null, message, pubKey, sigRaw64);
  } catch {
    return false;
  }
}

// Exact nearcore BlockHeaderInnerLite Borsh layout (208 bytes, protocol 89 non-SPICE):
//   height: u64le (8)
//   epoch_id: CryptoHash (32)
//   next_epoch_id: CryptoHash (32)
//   prev_state_root: CryptoHash (32)
//   outcome_root (prev_outcome_root): CryptoHash (32)
//   timestamp (timestamp_nanosec): u64le (8)
//   next_bp_hash: CryptoHash (32)
//   block_merkle_root: CryptoHash (32)
export function borshInnerLite(innerLite) {
  req(innerLite && typeof innerLite === "object", "missing inner_lite");
  req(
    innerLite.chunk_execution_root === undefined || innerLite.chunk_execution_root === null,
    "unsupported chunk_execution_root in protocol-89 non-SPICE profile"
  );
  const height = parseU64(innerLite.height, "inner_lite.height");
  req(height <= U64_MAX - 2n, "inner_lite.height overflow on target_height");
  req(
    typeof innerLite.timestamp_nanosec === "string" && DECIMAL_UINT_RE.test(innerLite.timestamp_nanosec),
    "missing or malformed inner_lite.timestamp_nanosec"
  );
  const out = Buffer.concat([
    u64le(height, "inner_lite.height"),
    decodeDigest32(innerLite.epoch_id, "inner_lite.epoch_id"),
    decodeDigest32(innerLite.next_epoch_id, "inner_lite.next_epoch_id"),
    decodeDigest32(innerLite.prev_state_root, "inner_lite.prev_state_root"),
    decodeDigest32(innerLite.outcome_root, "inner_lite.outcome_root"),
    u64le(innerLite.timestamp_nanosec, "inner_lite.timestamp_nanosec"),
    decodeDigest32(innerLite.next_bp_hash, "inner_lite.next_bp_hash"),
    decodeDigest32(innerLite.block_merkle_root, "inner_lite.block_merkle_root"),
  ]);
  req(out.length === INNER_LITE_BORSH_LEN, `inner_lite Borsh length mismatch: ${out.length}`);
  return out;
}

// Exact nearcore BlockHeader hashing:
//   inner_lite_hash = SHA256(borsh(BlockHeaderInnerLite))
//   inner_hash      = SHA256(inner_lite_hash || inner_rest_hash)
//   block_hash      = SHA256(inner_hash || prev_block_hash)
//   next_block_hash = SHA256(next_block_inner_hash || block_hash)
export function decodeAndHashHeader(lcb) {
  req(lcb && typeof lcb === "object", "missing LightClientBlockView");
  const innerLiteBorsh = borshInnerLite(lcb.inner_lite);
  const innerRestHash = decodeDigest32(lcb.inner_rest_hash, "inner_rest_hash");
  const prevBlockHash = decodeDigest32(lcb.prev_block_hash, "prev_block_hash");
  const nextBlockInnerHash = decodeDigest32(lcb.next_block_inner_hash, "next_block_inner_hash");

  const innerLiteHash = sha256(innerLiteBorsh);
  const innerHash = sha256(innerLiteHash, innerRestHash);
  const blockHash = sha256(innerHash, prevBlockHash);
  const nextBlockHash = sha256(nextBlockInnerHash, blockHash);

  const height = parseU64(lcb.inner_lite.height, "inner_lite.height");
  const targetHeight = height + 2n;
  const approvalMessage = computeApprovalMessage(nextBlockHash, targetHeight);

  return {
    height,
    targetHeight,
    epochId: lcb.inner_lite.epoch_id,
    nextEpochId: lcb.inner_lite.next_epoch_id,
    nextBpHash: lcb.inner_lite.next_bp_hash,
    outcomeRoot: lcb.inner_lite.outcome_root,
    blockMerkleRoot: lcb.inner_lite.block_merkle_root,
    prevStateRoot: lcb.inner_lite.prev_state_root,
    timestampNanosec: lcb.inner_lite.timestamp_nanosec,
    innerLiteBorsh,
    innerLiteHash,
    innerHash,
    blockHash,
    blockHashB58: b58encode(blockHash),
    nextBlockHash,
    nextBlockHashB58: b58encode(nextBlockHash),
    approvalMessage,
    approvalMessageSha256: sha256(approvalMessage),
  };
}

// Exact nearcore Approval::get_data_for_sig(&ApprovalInner::Endorsement(next_block_hash), height + 2):
//   0x00 || next_block_hash (32B) || target_height (u64le, 8B) = 41 bytes
export function computeApprovalMessage(nextBlockHash32, targetHeight) {
  req(Buffer.isBuffer(nextBlockHash32) && nextBlockHash32.length === 32, "nextBlockHash must be 32 bytes");
  const msg = Buffer.concat([u8(0), nextBlockHash32, u64le(targetHeight, "target_height")]);
  req(msg.length === APPROVAL_MSG_LEN, `approval message length mismatch: ${msg.length}`);
  return msg;
}

// Exact nearcore ValidatorStake Borsh serialization (protocol 89 uses versioned_bp_hash_format = true):
//   Vec<ValidatorStake> = u32le(len) || concat(ValidatorStake)
//   ValidatorStake::V1  = u8(0) || borshString(account_id) || PublicKey || u128le(stake)
//   PublicKey           = u8(0) || ed25519(32B)  OR  u8(1) || secp256k1(64B)
export function borshValidatorStake(entry, { versioned = true } = {}) {
  req(entry && typeof entry === "object", "invalid validator stake entry");
  req(
    entry.validator_stake_struct_version === "V1",
    `unsupported validator_stake_struct_version: ${String(entry.validator_stake_struct_version)}`
  );
  const accountId = validateAccountId(entry.account_id);
  const pk = parsePublicKey(entry.public_key);
  const stake = parseU128(entry.stake, "validator.stake");
  const parts = [];
  if (versioned) parts.push(u8(0)); // ValidatorStake::V1 enum discriminant = 0
  parts.push(borshString(accountId, "validator.account_id"), u8(pk.tag), pk.raw, u128le(stake, "validator.stake"));
  return { bytes: Buffer.concat(parts), accountId, pk, stake };
}

export function decodeAndHashProducerSet(bps, { versioned = true } = {}) {
  req(Array.isArray(bps) && bps.length > 0, "producer set must be a non-empty array");
  req(bps.length <= MAX_PRODUCER_SET_SIZE, `producer set exceeds max size ${MAX_PRODUCER_SET_SIZE}`);
  const seenAccounts = new Set();
  const parsed = [];
  const chunks = [u32le(bps.length)];
  let totalStake = 0n;
  for (let i = 0; i < bps.length; i++) {
    const item = borshValidatorStake(bps[i], { versioned });
    req(!seenAccounts.has(item.accountId), `duplicate validator account_id in producer set: ${item.accountId}`);
    seenAccounts.add(item.accountId);
    totalStake += item.stake;
    parsed.push({ index: i, accountId: item.accountId, pk: item.pk, stake: item.stake, raw: bps[i] });
    chunks.push(item.bytes);
  }
  req(totalStake > 0n, "producer set total stake must be positive");
  const borshBytes = Buffer.concat(chunks);
  const hash = sha256(borshBytes);
  return { parsed, totalStake, borshBytes, hash, hashB58: b58encode(hash) };
}

export function computeBpHash(bps, { versioned = true } = {}) {
  return decodeAndHashProducerSet(bps, { versioned }).hash;
}

export class NearLightClient {
  // Trusted checkpoint is pinned once at construction. No setter exists for head or epochs:
  // RPCs and relayers can only offer LightClientBlockView updates verified by >2/3 Ed25519 stake.
  constructor(checkpointLcb, {
    chainId = PINNED_CHAIN_ID,
    protocolVersion = PINNED_PROTOCOL_VERSION,
    currentBps = null,
    versionedBpHash = true,
  } = {}) {
    req(protocolVersion === PINNED_PROTOCOL_VERSION, `unsupported protocol_version: ${protocolVersion}`);
    this.chainId = chainId;
    this.protocolVersion = protocolVersion;
    this.versionedBpHash = versionedBpHash;
    this.epochs = new Map();
    this.nextBpHashes = new Map();
    this.headers = new Map();
    this.byHeight = new Map();
    this.frozen = false;
    this.evidence = [];

    const h = decodeAndHashHeader(checkpointLcb);
    this.nextBpHashes.set(h.epochId, h.nextBpHash);

    if (currentBps !== null) {
      const curSet = decodeAndHashProducerSet(currentBps, { versioned: this.versionedBpHash });
      this.epochs.set(h.epochId, curSet);
    }
    if (checkpointLcb.next_bps !== null && checkpointLcb.next_bps !== undefined) {
      const nextSet = decodeAndHashProducerSet(checkpointLcb.next_bps, { versioned: this.versionedBpHash });
      req(nextSet.hashB58 === h.nextBpHash, "checkpoint next_bp_hash mismatch");
      this.epochs.set(h.nextEpochId, nextSet);
    }

    const summary = {
      height: h.height,
      epochId: h.epochId,
      nextEpochId: h.nextEpochId,
      nextBpHash: h.nextBpHash,
      outcomeRoot: h.outcomeRoot,
      blockMerkleRoot: h.blockMerkleRoot,
      prevStateRoot: h.prevStateRoot,
      timestampNanosec: h.timestampNanosec,
      blockHashB58: h.blockHashB58,
      blockHashHex: h.blockHash.toString("hex"),
      innerLiteHashHex: h.innerLiteHash.toString("hex"),
      innerHashHex: h.innerHash.toString("hex"),
      nextBlockHashB58: h.nextBlockHashB58,
      nextBlockHashHex: h.nextBlockHash.toString("hex"),
      approvalMessageHex: h.approvalMessage.toString("hex"),
      approvalMessageSha256Hex: h.approvalMessageSha256.toString("hex"),
      isCheckpoint: true,
    };
    this.headers.set(h.blockHashB58, summary);
    this.headers.set(summary.blockHashHex, summary);
    this.byHeight.set(h.height, h.blockHashB58);
    this.head = summary;
  }

  accept(lcb) {
    req(!this.frozen, "light client frozen on equivocation");
    const h = decodeAndHashHeader(lcb);

    const isSameEpoch = h.epochId === this.head.epochId;
    const isNextEpoch = h.epochId === this.head.nextEpochId;
    req(isSameEpoch || isNextEpoch, "epoch continuity: unexpected epoch_id");

    const currentSet = this.epochs.get(h.epochId);
    req(currentSet, "unknown producer set for epoch");

    if (isSameEpoch) {
      req(h.nextEpochId === this.head.nextEpochId, "next_epoch_id changed within epoch");
      req(h.nextBpHash === this.head.nextBpHash, "next-set commitment changed within epoch");
    } else {
      req(h.nextEpochId !== h.epochId, "epoch continuity: next_epoch_id equals epoch_id");
      req(
        lcb.next_bps !== null && lcb.next_bps !== undefined,
        "missing next_bps on epoch transition"
      );
    }

    const knownNextBpHash = this.nextBpHashes.get(h.epochId);
    req(!knownNextBpHash || knownNextBpHash === h.nextBpHash, "next-set commitment changed within epoch");

    let nextSet = null;
    if (lcb.next_bps !== null && lcb.next_bps !== undefined) {
      nextSet = decodeAndHashProducerSet(lcb.next_bps, { versioned: this.versionedBpHash });
      req(nextSet.hashB58 === h.nextBpHash, "next_bp_hash mismatch");
    }

    // Approvals verification: exact length match, distinct indices, no duplicate signatures,
    // fail-closed on any invalid signature, exact u128 >2/3 stake quorum.
    req(Array.isArray(lcb.approvals_after_next), "missing approvals_after_next");
    req(
      lcb.approvals_after_next.length === currentSet.parsed.length,
      `approval array length mismatch: expected ${currentSet.parsed.length}, got ${lcb.approvals_after_next.length}`
    );

    const parsedApprovals = new Array(currentSet.parsed.length).fill(null);
    const seenSignatures = new Set();
    for (let i = 0; i < currentSet.parsed.length; i++) {
      const approval = lcb.approvals_after_next[i];
      if (approval === null || approval === undefined) continue;
      const sig = parseSignature(approval);
      const sigHex = sig.raw.toString("hex");
      req(!seenSignatures.has(sigHex), `duplicate approval signature at index ${i}`);
      seenSignatures.add(sigHex);
      parsedApprovals[i] = sig;
    }

    const seenIndices = new Set();
    let signedStake = 0n;
    let validSignatures = 0;

    for (let i = 0; i < currentSet.parsed.length; i++) {
      req(!seenIndices.has(i), "duplicate validator index");
      seenIndices.add(i);
      const sig = parsedApprovals[i];
      if (sig === null) continue;

      const bp = currentSet.parsed[i];
      req(bp.pk.keyType === "ed25519", `non-ed25519 validator key at index ${i}`);
      const ok = verifyEd25519(bp.pk.raw, h.approvalMessage, sig.raw);
      req(ok, `invalid approval signature at validator index ${i} (${bp.accountId})`);

      signedStake += bp.stake;
      validSignatures++;
    }

    // Exact u128 stake threshold: strictly greater than 2/3 of total stake.
    req(signedStake * 3n > currentSet.totalStake * 2n, "insufficient finality stake");

    // Equivocation (K1): two distinct finalized blocks at the same height freeze the client.
    const priorHash = this.byHeight.get(h.height);
    if (priorHash && priorHash !== h.blockHashB58) {
      this.frozen = true;
      this.evidence.push({
        height: h.height.toString(),
        epoch_id: h.epochId,
        block_a: priorHash,
        block_b: h.blockHashB58,
      });
      throw new Error("conflicting finalized checkpoints");
    }

    // Monotonic height check (rejects replay of current head or stale lower heights).
    req(h.height > this.head.height, "height regression");

    // Commit state transitions only after all cryptographic and consensus checks pass.
    this.nextBpHashes.set(h.epochId, h.nextBpHash);
    if (nextSet) this.epochs.set(h.nextEpochId, nextSet);

    const summary = {
      height: h.height,
      epochId: h.epochId,
      nextEpochId: h.nextEpochId,
      nextBpHash: h.nextBpHash,
      outcomeRoot: h.outcomeRoot,
      blockMerkleRoot: h.blockMerkleRoot,
      prevStateRoot: h.prevStateRoot,
      timestampNanosec: h.timestampNanosec,
      blockHashB58: h.blockHashB58,
      blockHashHex: h.blockHash.toString("hex"),
      innerLiteHashHex: h.innerLiteHash.toString("hex"),
      innerHashHex: h.innerHash.toString("hex"),
      nextBlockHashB58: h.nextBlockHashB58,
      nextBlockHashHex: h.nextBlockHash.toString("hex"),
      approvalMessageHex: h.approvalMessage.toString("hex"),
      approvalMessageSha256Hex: h.approvalMessageSha256.toString("hex"),
      isEpochHandoff: isNextEpoch,
      producerCount: currentSet.parsed.length,
      validSignatures,
      signedStake: signedStake.toString(),
      totalStake: currentSet.totalStake.toString(),
      stakeBasisPoints: Number((signedStake * 10000n) / currentSet.totalStake),
    };
    this.headers.set(h.blockHashB58, summary);
    this.headers.set(summary.blockHashHex, summary);
    this.byHeight.set(h.height, h.blockHashB58);
    this.head = summary;
    return summary;
  }

  header(hashOrHex) {
    return this.headers.get(hashOrHex) ?? null;
  }
}

export function verifyFrozenVectors(vectorPath, manifestPath) {
  const vectorBytes = readFileSync(vectorPath);
  const vectorSha256 = sha256(vectorBytes).toString("hex");
  const vectors = JSON.parse(vectorBytes.toString("utf8"));

  if (manifestPath) {
    const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
    req(
      manifest.vectors_sha256 === vectorSha256,
      `manifest vectors_sha256 mismatch: expected ${manifest.vectors_sha256}, got ${vectorSha256}`
    );
    req(manifest.chain_id === vectors.chain_id, "manifest chain_id mismatch");
    req(manifest.protocol_version === vectors.protocol_version, "manifest protocol_version mismatch");
  }

  req(vectors.chain_id === PINNED_CHAIN_ID, `unexpected chain_id: ${vectors.chain_id}`);
  req(vectors.protocol_version === PINNED_PROTOCOL_VERSION, `unexpected protocol_version: ${vectors.protocol_version}`);
  req(Array.isArray(vectors.light_client_blocks) && vectors.light_client_blocks.length >= 4, "need >= 4 light client blocks");

  const checkpoint = vectors.light_client_blocks[0];
  const lc = new NearLightClient(checkpoint.raw, {
    chainId: vectors.chain_id,
    protocolVersion: vectors.protocol_version,
  });

  if (checkpoint.rpc_block_hash) {
    req(lc.head.blockHashB58 === checkpoint.rpc_block_hash, "checkpoint computed block_hash differs from RPC reference");
  }

  const steps = [{
    index: 0,
    role: "checkpoint",
    height: lc.head.height.toString(),
    epoch_id: lc.head.epochId,
    next_epoch_id: lc.head.nextEpochId,
    block_hash_b58: lc.head.blockHashB58,
    block_hash_hex: lc.head.blockHashHex,
    inner_lite_hash_hex: lc.head.innerLiteHashHex,
    next_block_hash_b58: lc.head.nextBlockHashB58,
    next_bp_hash: lc.head.nextBpHash,
    approval_message_sha256_hex: lc.head.approvalMessageSha256Hex,
    outcome_root: lc.head.outcomeRoot,
    block_merkle_root: lc.head.blockMerkleRoot,
    next_bps_count: checkpoint.raw.next_bps ? checkpoint.raw.next_bps.length : 0,
  }];

  let epochHandoffs = 0;
  let intraEpochAdvances = 0;
  let totalVerifiedSignatures = 0;

  for (let i = 1; i < vectors.light_client_blocks.length; i++) {
    const entry = vectors.light_client_blocks[i];
    const res = lc.accept(entry.raw);
    if (entry.rpc_block_hash) {
      req(res.blockHashB58 === entry.rpc_block_hash, `block[${i}] computed block_hash differs from RPC reference`);
    }
    if (res.isEpochHandoff) epochHandoffs++;
    else intraEpochAdvances++;
    totalVerifiedSignatures += res.validSignatures;

    steps.push({
      index: i,
      role: res.isEpochHandoff ? "epoch_handoff" : "intra_epoch",
      height: res.height.toString(),
      epoch_id: res.epochId,
      next_epoch_id: res.nextEpochId,
      block_hash_b58: res.blockHashB58,
      block_hash_hex: res.blockHashHex,
      inner_lite_hash_hex: res.innerLiteHashHex,
      next_block_hash_b58: res.nextBlockHashB58,
      next_bp_hash: res.nextBpHash,
      approval_message_sha256_hex: res.approvalMessageSha256Hex,
      outcome_root: res.outcomeRoot,
      block_merkle_root: res.blockMerkleRoot,
      producer_count: res.producerCount,
      valid_signatures: res.validSignatures,
      signed_stake: res.signedStake,
      total_stake: res.totalStake,
      stake_bps_ratio: res.stakeBasisPoints,
    });
  }

  req(epochHandoffs >= 3, `expected >= 3 epoch hand-offs, verified ${epochHandoffs}`);

  return {
    verifier: "nearhead01/verifier.mjs",
    chain_id: vectors.chain_id,
    protocol_version: vectors.protocol_version,
    nearcore_version: vectors.nearcore_version,
    nearcore_commit: vectors.nearcore_commit,
    vectors_sha256: vectorSha256,
    blocks_verified: steps.length,
    epoch_handoffs: epochHandoffs,
    intra_epoch_advances: intraEpochAdvances,
    total_verified_signatures: totalVerifiedSignatures,
    steps,
    native_near_finality_verified: true,
    nova_verified: false,
    economic_authorized: false,
    production_ready: false,
  };
}

// CLI entrypoint
if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  const vectorUrl = new URL("./vectors/testnet_epochs.json", import.meta.url);
  const manifestUrl = new URL("./vectors/manifest.json", import.meta.url);
  const report = verifyFrozenVectors(vectorUrl, manifestUrl);
  console.log(JSON.stringify(report, null, 2));
}
