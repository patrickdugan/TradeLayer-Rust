// NEARHEAD01 W1: Read-only NEAR testnet light-client epoch chain capture.
// Public JSON-RPC only; NO credentials, NO signing keys, NO state-changing calls.
// Captures >= 3 real consecutive epoch hand-offs (+ 1 intra-epoch advance) and
// freezes raw RPC responses under nearhead01/vectors/ with a SHA-256 manifest.

import { mkdirSync, writeFileSync } from "node:fs";
import { dirname } from "node:path";
import { fileURLToPath } from "node:url";
import {
  NearLightClient,
  PINNED_PROTOCOL_VERSION,
  decodeAndHashHeader,
  decodeAndHashProducerSet,
  req,
  sha256,
} from "./verifier.mjs";

const DEFAULT_RPCS = [
  "https://archival-rpc.testnet.near.org",
  "https://test.rpc.fastnear.com",
  "https://rpc.testnet.near.org",
];

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

class RpcPool {
  constructor(urls) {
    this.urls = urls;
    this.preferredIdx = 0;
    this.usedUrls = new Set();
    this.fallbackNotes = [];
  }

  async call(method, params) {
    const errors = [];
    for (let offset = 0; offset < this.urls.length; offset++) {
      const idx = (this.preferredIdx + offset) % this.urls.length;
      const url = this.urls[idx];
      try {
        const res = await fetch(url, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ jsonrpc: "2.0", id: `nearhead01-${method}`, method, params }),
          signal: AbortSignal.timeout(12000),
        });
        if (!res.ok) {
          throw new Error(`HTTP ${res.status}`);
        }
        const body = await res.json();
        if (body.error) {
          const code = body.error.code;
          const msg = body.error.message || JSON.stringify(body.error);
          // Treat rate-limit / deprecation (-429) as endpoint fallback trigger.
          if (code === -429 || /DEPRECATED|rate limit/i.test(msg)) {
            this.fallbackNotes.push({ url, method, code, message: msg });
            errors.push(`${url}: ${code} ${msg}`);
            continue;
          }
          // Non-rate-limit JSON-RPC error (e.g., UNKNOWN_BLOCK): return to caller.
          return { url, error: body.error, result: null };
        }
        this.preferredIdx = idx;
        this.usedUrls.add(url);
        return { url, error: null, result: body.result };
      } catch (err) {
        this.fallbackNotes.push({ url, method, error: err.message });
        errors.push(`${url}: ${err.message}`);
      }
    }
    throw new Error(`All RPC endpoints failed for ${method}: ${errors.join(" | ")}`);
  }
}

async function findBlockNear(pool, startHeight, maxScan = 120) {
  for (let h = startHeight; h < startHeight + maxScan; h++) {
    const r = await pool.call("block", { block_id: h });
    if (r.result && r.result.header) return { url: r.url, block: r.result };
  }
  throw new Error(`Could not find a finalized block in [${startHeight}, ${startHeight + maxScan})`);
}

async function main() {
  const customRpcIdx = process.argv.indexOf("--rpc");
  const rpcs =
    customRpcIdx >= 0 && process.argv[customRpcIdx + 1]
      ? [process.argv[customRpcIdx + 1], ...DEFAULT_RPCS]
      : DEFAULT_RPCS;

  const pool = new RpcPool(rpcs);
  const capturedAtUtc = new Date().toISOString();

  // 1. Query node status and EXPERIMENTAL_protocol_config (read-only).
  const statusResp = await pool.call("status", []);
  req(statusResp.result, `status RPC failed: ${JSON.stringify(statusResp.error)}`);
  const status = statusResp.result;

  const protoResp = await pool.call("EXPERIMENTAL_protocol_config", { finality: "final" });
  req(protoResp.result, `EXPERIMENTAL_protocol_config failed: ${JSON.stringify(protoResp.error)}`);
  const protoRaw = protoResp.result;

  const protocolConfigSummary = {
    chain_id: protoRaw.chain_id,
    protocol_version: protoRaw.protocol_version,
    genesis_height: protoRaw.genesis_height,
    genesis_time: protoRaw.genesis_time,
    epoch_length: protoRaw.epoch_length,
    num_block_producer_seats: protoRaw.num_block_producer_seats,
    block_producer_kickout_threshold: protoRaw.block_producer_kickout_threshold,
    chunk_producer_kickout_threshold: protoRaw.chunk_producer_kickout_threshold,
    chunk_validator_only_kickout_threshold: protoRaw.chunk_validator_only_kickout_threshold,
    max_kickout_stake_perc: protoRaw.max_kickout_stake_perc,
    minimum_validators_per_shard: protoRaw.minimum_validators_per_shard,
    num_blocks_per_year: protoRaw.num_blocks_per_year,
    transaction_validity_period: protoRaw.transaction_validity_period,
    gas_limit: protoRaw.gas_limit,
    protocol_upgrade_stake_threshold: protoRaw.protocol_upgrade_stake_threshold,
    dynamic_resharding: protoRaw.dynamic_resharding,
    shard_count: protoRaw.shard_layout?.V3?.shard_ids?.length ?? null,
    shard_layout_version: protoRaw.shard_layout ? Object.keys(protoRaw.shard_layout)[0] : null,
  };

  req(
    protocolConfigSummary.chain_id === "testnet",
    `refusing non-testnet capture: ${protocolConfigSummary.chain_id}`
  );
  req(
    protocolConfigSummary.protocol_version === PINNED_PROTOCOL_VERSION,
    `protocol_version ${protocolConfigSummary.protocol_version} != pinned ${PINNED_PROTOCOL_VERSION}`
  );

  const earliestHeight = status.sync_info.earliest_block_height;
  const latestHeight = status.sync_info.latest_block_height;
  const spanEpochs = (latestHeight - earliestHeight) / protocolConfigSummary.epoch_length;
  console.error(
    `[capture] chain=${status.chain_id} nearcore=${status.version.build} (${status.version.commit}) ` +
      `protocol=${protocolConfigSummary.protocol_version} earliest=${earliestHeight} latest=${latestHeight} ` +
      `span=${spanEpochs.toFixed(2)} epochs`
  );

  // 2. Find an anchor block right after earliest_block_height so next_light_client_block
  // walks through every available historical epoch transition up to the current epoch.
  const anchor = await findBlockNear(pool, earliestHeight + 10);
  const anchorHeader = anchor.block.header;
  console.error(
    `[capture] anchor block height=${anchorHeader.height} hash=${anchorHeader.hash} ` +
      `epoch=${anchorHeader.epoch_id} next_epoch=${anchorHeader.next_epoch_id} via ${anchor.url}`
  );

  const capturedBlocks = [];
  let cursorHash = anchorHeader.hash;
  const seenHashes = new Set();

  for (let step = 0; step < 12; step++) {
    const resp = await pool.call("next_light_client_block", [cursorHash]);
    if (resp.error) {
      throw new Error(`next_light_client_block(${cursorHash}) error: ${JSON.stringify(resp.error)}`);
    }
    const lcb = resp.result;
    if (!lcb || !lcb.inner_lite) {
      console.error(`[capture] reached tip after ${capturedBlocks.length} blocks (null/empty response)`);
      break;
    }

    const decoded = decodeAndHashHeader(lcb);
    if (seenHashes.has(decoded.blockHashB58)) {
      console.error(`[capture] tip block repeated (${decoded.blockHashB58}); stopping epoch walk`);
      break;
    }
    seenHashes.add(decoded.blockHashB58);

    // Query RPC block header at the same height to record external RPC reference hash.
    const blkResp = await pool.call("block", { block_id: Number(decoded.height) });
    const rpcBlockHash = blkResp.result?.header?.hash ?? null;
    if (rpcBlockHash) {
      req(
        rpcBlockHash === decoded.blockHashB58,
        `RPC block hash ${rpcBlockHash} != locally computed ${decoded.blockHashB58}`
      );
    }

    const rawCanonicalSha256 = sha256(Buffer.from(JSON.stringify(lcb), "utf8")).toString("hex");
    const nextBpsInfo = lcb.next_bps
      ? decodeAndHashProducerSet(lcb.next_bps, { versioned: true })
      : null;
    if (nextBpsInfo) {
      req(
        nextBpsInfo.hashB58 === decoded.nextBpHash,
        `captured block[${step}] next_bp_hash mismatch`
      );
    }

    capturedBlocks.push({
      step_index: capturedBlocks.length,
      queried_from_block_hash: cursorHash,
      rpc_url: resp.url,
      rpc_block_hash: rpcBlockHash,
      raw_json_sha256: rawCanonicalSha256,
      raw: lcb,
    });

    console.error(
      `[capture] LCB[${capturedBlocks.length - 1}] height=${decoded.height} hash=${decoded.blockHashB58} ` +
        `epoch=${decoded.epochId} next_epoch=${decoded.nextEpochId} ` +
        `next_bps=${lcb.next_bps ? lcb.next_bps.length : "null"} ` +
        `approvals=${lcb.approvals_after_next.filter(Boolean).length}/${lcb.approvals_after_next.length}`
    );

    cursorHash = decoded.blockHashB58;
  }

  // 3. Also capture one real intra-epoch advance inside the latest epoch (wait ~6s for new finalized blocks).
  if (capturedBlocks.length >= 4) {
    console.error("[capture] waiting 6s to capture a real intra-epoch light-client advance...");
    await sleep(6000);
    const intraResp = await pool.call("next_light_client_block", [cursorHash]);
    if (intraResp.result && intraResp.result.inner_lite) {
      const lcb = intraResp.result;
      const decoded = decodeAndHashHeader(lcb);
      if (!seenHashes.has(decoded.blockHashB58)) {
        const blkResp = await pool.call("block", { block_id: Number(decoded.height) });
        const rpcBlockHash = blkResp.result?.header?.hash ?? null;
        if (rpcBlockHash) {
          req(
            rpcBlockHash === decoded.blockHashB58,
            `intra-epoch RPC block hash ${rpcBlockHash} != locally computed ${decoded.blockHashB58}`
          );
        }
        capturedBlocks.push({
          step_index: capturedBlocks.length,
          queried_from_block_hash: cursorHash,
          rpc_url: intraResp.url,
          rpc_block_hash: rpcBlockHash,
          raw_json_sha256: sha256(Buffer.from(JSON.stringify(lcb), "utf8")).toString("hex"),
          raw: lcb,
        });
        console.error(
          `[capture] LCB[${capturedBlocks.length - 1}] (intra-epoch) height=${decoded.height} ` +
            `hash=${decoded.blockHashB58} epoch=${decoded.epochId} ` +
            `next_bps=${lcb.next_bps ? lcb.next_bps.length : "null"} ` +
            `approvals=${lcb.approvals_after_next.filter(Boolean).length}/${lcb.approvals_after_next.length}`
        );
      }
    }
  }

  req(
    capturedBlocks.length >= 4,
    `insufficient captured blocks (${capturedBlocks.length}); need >= 4 for >= 3 epoch hand-offs`
  );

  // 4. Verify the ENTIRE captured chain cryptographically with NearLightClient before writing.
  const lc = new NearLightClient(capturedBlocks[0].raw, {
    chainId: protocolConfigSummary.chain_id,
    protocolVersion: protocolConfigSummary.protocol_version,
  });

  let epochHandoffs = 0;
  let intraEpochAdvances = 0;
  let totalVerifiedSignatures = 0;
  const epochSummaries = [
    {
      index: 0,
      role: "checkpoint",
      height: lc.head.height.toString(),
      epoch_id: lc.head.epochId,
      next_epoch_id: lc.head.nextEpochId,
      block_hash: lc.head.blockHashB58,
      next_bp_hash: lc.head.nextBpHash,
      next_bps_count: capturedBlocks[0].raw.next_bps ? capturedBlocks[0].raw.next_bps.length : 0,
    },
  ];

  for (let i = 1; i < capturedBlocks.length; i++) {
    const res = lc.accept(capturedBlocks[i].raw);
    if (res.isEpochHandoff) epochHandoffs++;
    else intraEpochAdvances++;
    totalVerifiedSignatures += res.validSignatures;
    epochSummaries.push({
      index: i,
      role: res.isEpochHandoff ? "epoch_handoff" : "intra_epoch",
      height: res.height.toString(),
      epoch_id: res.epochId,
      next_epoch_id: res.nextEpochId,
      block_hash: res.blockHashB58,
      next_bp_hash: res.nextBpHash,
      producer_count: res.producerCount,
      valid_signatures: res.validSignatures,
      signed_stake: res.signedStake,
      total_stake: res.totalStake,
      stake_bps_ratio: res.stakeBasisPoints,
      next_bps_count: capturedBlocks[i].raw.next_bps ? capturedBlocks[i].raw.next_bps.length : null,
    });
  }

  req(epochHandoffs >= 3, `captured only ${epochHandoffs} epoch hand-offs; require >= 3`);

  const vectorsPayload = {
    schema: "nearhead01.testnet_epochs.v1",
    captured_at_utc: capturedAtUtc,
    chain_id: protocolConfigSummary.chain_id,
    protocol_version: protocolConfigSummary.protocol_version,
    nearcore_version: status.version.build,
    nearcore_commit: status.version.commit,
    nearcore_rustc_version: status.version.rustc_version,
    rpc_urls_attempted: rpcs,
    rpc_urls_used: [...pool.usedUrls],
    anchor_block: {
      height: anchorHeader.height,
      hash: anchorHeader.hash,
      epoch_id: anchorHeader.epoch_id,
      next_epoch_id: anchorHeader.next_epoch_id,
      rpc_url: anchor.url,
    },
    protocol_config: protocolConfigSummary,
    light_client_blocks: capturedBlocks,
  };

  const vectorsPath = fileURLToPath(new URL("./vectors/testnet_epochs.json", import.meta.url));
  const manifestPath = fileURLToPath(new URL("./vectors/manifest.json", import.meta.url));
  mkdirSync(dirname(vectorsPath), { recursive: true });

  const vectorsJson = JSON.stringify(vectorsPayload, null, 2) + "\n";
  const vectorsBytes = Buffer.from(vectorsJson, "utf8");
  req(vectorsBytes.length < 5 * 1024 * 1024, `vectors file too large: ${vectorsBytes.length} bytes`);
  const vectorsSha256 = sha256(vectorsBytes).toString("hex");

  const producerSetSizes = capturedBlocks
    .filter((b) => Array.isArray(b.raw.next_bps))
    .map((b) => ({
      for_epoch_id: b.raw.inner_lite.next_epoch_id,
      size: b.raw.next_bps.length,
      next_bp_hash: b.raw.inner_lite.next_bp_hash,
      key_types: [...new Set(b.raw.next_bps.map((v) => v.public_key.split(":")[0]))],
      struct_versions: [...new Set(b.raw.next_bps.map((v) => v.validator_stake_struct_version))],
    }));

  const manifestPayload = {
    schema: "nearhead01.manifest.v1",
    captured_at_utc: capturedAtUtc,
    vectors_file: "testnet_epochs.json",
    vectors_bytes: vectorsBytes.length,
    vectors_sha256: vectorsSha256,
    chain_id: protocolConfigSummary.chain_id,
    protocol_version: protocolConfigSummary.protocol_version,
    nearcore_version: status.version.build,
    nearcore_commit: status.version.commit,
    rpc_urls_attempted: rpcs,
    rpc_urls_used: [...pool.usedUrls],
    rpc_fallback_notes: pool.fallbackNotes,
    protocol_parameters: {
      genesis_height: protocolConfigSummary.genesis_height,
      genesis_time: protocolConfigSummary.genesis_time,
      epoch_length_blocks: protocolConfigSummary.epoch_length,
      num_block_producer_seats: protocolConfigSummary.num_block_producer_seats,
      block_producer_kickout_threshold: protocolConfigSummary.block_producer_kickout_threshold,
      max_kickout_stake_perc: protocolConfigSummary.max_kickout_stake_perc,
      gas_limit: protocolConfigSummary.gas_limit,
      transaction_validity_period: protocolConfigSummary.transaction_validity_period,
      shard_count: protocolConfigSummary.shard_count,
      unbonding_reference: {
        staking_pool_num_epochs_to_unlock: 4,
        unbonding_blocks_nominal: protocolConfigSummary.epoch_length * 4,
        protocol_stake_transition_epochs: 2,
        note: "NEAR standard staking-pool unbonding window is 4 epochs (NUM_EPOCHS_TO_UNLOCK = 4); light client checkpoints must advance strictly within the unbonding window to avoid long-range stake-recycling attacks.",
      },
    },
    observed_producer_sets: producerSetSizes,
    epoch_chain_summary: {
      blocks_captured: capturedBlocks.length,
      epoch_handoffs: epochHandoffs,
      intra_epoch_advances: intraEpochAdvances,
      total_verified_signatures: totalVerifiedSignatures,
      steps: epochSummaries,
    },
    pinned_nearcore_light_client_rules: {
      nearcore_sources: [
        `chain/chain/src/lightclient.rs@${status.version.commit}`,
        `core/primitives/src/block_header.rs@${status.version.commit}`,
        `core/primitives/src/epoch_sync.rs@${status.version.commit}`,
        `core/primitives/src/merkle.rs@${status.version.commit}`,
      ],
      inner_lite_borsh_bytes: 208,
      inner_lite_fields_order: [
        "height:u64le",
        "epoch_id:32B",
        "next_epoch_id:32B",
        "prev_state_root:32B",
        "outcome_root:32B",
        "timestamp_nanosec:u64le",
        "next_bp_hash:32B",
        "block_merkle_root:32B",
      ],
      inner_hash_formula: "SHA256(SHA256(borsh(BlockHeaderInnerLite)) || inner_rest_hash)",
      block_hash_formula: "SHA256(inner_hash || prev_block_hash)",
      next_block_hash_formula: "SHA256(next_block_inner_hash || block_hash)",
      use_versioned_bp_hash_format: true,
      next_bp_hash_formula: "SHA256(u32le(len) || concat(0x00 || borsh(ValidatorStakeV1)))",
      approval_message_formula: "0x00 || next_block_hash(32B) || u64le(height + 2)",
      approval_message_bytes: 41,
      quorum_rule: "3 * signed_stake > 2 * total_stake (exact u128 arithmetic)",
      signature_policy: "Ed25519 RFC 8032 canonical S < L; fail-closed on any invalid or duplicate approval; exact array length match",
      timestamp_rule: "Must parse exact decimal string inner_lite.timestamp_nanosec (never lossy IEEE-754 inner_lite.timestamp)",
    },
    block_raw_sha256: capturedBlocks.map((b) => ({
      step_index: b.step_index,
      height: String(b.raw.inner_lite.height),
      epoch_id: b.raw.inner_lite.epoch_id,
      rpc_block_hash: b.rpc_block_hash,
      raw_json_sha256: b.raw_json_sha256,
    })),
  };

  writeFileSync(vectorsPath, vectorsJson, "utf8");
  writeFileSync(manifestPath, JSON.stringify(manifestPayload, null, 2) + "\n", "utf8");

  console.log(
    JSON.stringify(
      {
        status: "CAPTURED_AND_VERIFIED",
        vectors_path: "vectors/testnet_epochs.json",
        manifest_path: "vectors/manifest.json",
        vectors_bytes: vectorsBytes.length,
        vectors_sha256: vectorsSha256,
        blocks_captured: capturedBlocks.length,
        epoch_handoffs: epochHandoffs,
        intra_epoch_advances: intraEpochAdvances,
        total_verified_signatures: totalVerifiedSignatures,
        rpc_urls_used: [...pool.usedUrls],
      },
      null,
      2
    )
  );
}

main().catch((err) => {
  console.error("CAPTURE FAILED:", err);
  process.exit(1);
});
