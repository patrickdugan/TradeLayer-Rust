// Pure Node.js NEAR sandbox launcher, Borsh transaction serializer, Ed25519 signer, and JSON-RPC client.
// Zero npm dependencies (uses only node:crypto, node:child_process, node:fs, node:net, global fetch).
import assert from "node:assert/strict";
import { createHash, createPrivateKey, createPublicKey, generateKeyPairSync, randomBytes, sign } from "node:crypto";
import { execFileSync, spawn } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import {
  decodeAndHashHeader,
  decodeAndHashProducerSet,
  parseSignature,
  verifyEd25519,
} from "../nearhead01/verifier.mjs";

const B58_ALPHABET = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const B58_MAP = new Map([...B58_ALPHABET].map((c, i) => [c, i]));
const PKCS8_ED25519_PREFIX = Buffer.from("302e020100300506032b657004220420", "hex");

export function b58Encode(bytes) {
  const buf = Buffer.from(bytes);
  let num = 0n;
  for (const b of buf) num = (num << 8n) + BigInt(b);
  let out = "";
  while (num > 0n) {
    out = B58_ALPHABET[Number(num % 58n)] + out;
    num /= 58n;
  }
  for (const b of buf) {
    if (b !== 0) break;
    out = "1" + out;
  }
  return out || "1";
}

export function b58Decode(str) {
  let num = 0n;
  for (const c of str) {
    const v = B58_MAP.get(c);
    if (v === undefined) throw new Error(`invalid base58 char '${c}'`);
    num = num * 58n + BigInt(v);
  }
  const bytes = [];
  while (num > 0n) {
    bytes.unshift(Number(num & 0xffn));
    num >>= 8n;
  }
  for (const c of str) {
    if (c !== "1") break;
    bytes.unshift(0);
  }
  return Buffer.from(bytes);
}

export function sha256(buf) {
  return createHash("sha256").update(buf).digest();
}

export function generateNearKeyPair() {
  const { privateKey, publicKey } = generateKeyPairSync("ed25519");
  const spki = publicKey.export({ format: "der", type: "spki" });
  const pk32 = spki.subarray(spki.length - 32);
  return {
    privateKey,
    publicKeyBytes: Buffer.from(pk32),
    publicKeyStr: `ed25519:${b58Encode(pk32)}`,
  };
}

export function parseNearKeyFileJson(json) {
  const skStr = json.secret_key || json.private_key;
  if (!skStr || !skStr.startsWith("ed25519:")) throw new Error("expected ed25519 secret_key");
  const raw64 = b58Decode(skStr.slice("ed25519:".length));
  if (raw64.length !== 64) throw new Error(`expected 64-byte ed25519 secret key, got ${raw64.length}`);
  const seed32 = raw64.subarray(0, 32);
  const privateKey = createPrivateKey({
    key: Buffer.concat([PKCS8_ED25519_PREFIX, seed32]),
    format: "der",
    type: "pkcs8",
  });
  const spki = createPublicKey(privateKey).export({ format: "der", type: "spki" });
  const pk32 = Buffer.from(spki.subarray(spki.length - 32));
  return {
    accountId: json.account_id,
    privateKey,
    publicKeyBytes: pk32,
    publicKeyStr: `ed25519:${b58Encode(pk32)}`,
  };
}

// ---------- Borsh Transaction Encoding ----------

function u32le(n) {
  const b = Buffer.alloc(4);
  b.writeUInt32LE(n >>> 0);
  return b;
}

function u64le(n) {
  const b = Buffer.alloc(8);
  b.writeBigUInt64LE(BigInt(n));
  return b;
}

function u128le(n) {
  let v = BigInt(n);
  if (v < 0n || v >= 1n << 128n) throw new Error("u128 out of range");
  const b = Buffer.alloc(16);
  for (let i = 0; i < 16; i++) {
    b[i] = Number(v & 0xffn);
    v >>= 8n;
  }
  return b;
}

function borshStr(s) {
  const b = Buffer.from(s, "utf8");
  return Buffer.concat([u32le(b.length), b]);
}

function borshBytes(buf) {
  const b = Buffer.from(buf);
  return Buffer.concat([u32le(b.length), b]);
}

function borshPubKey(pk32) {
  if (pk32.length !== 32) throw new Error("expected 32-byte ed25519 pubkey");
  return Buffer.concat([Buffer.of(0), pk32]);
}

export const Actions = {
  createAccount: () => Buffer.of(0),
  deployContract: (wasmBytes) => Buffer.concat([Buffer.of(1), borshBytes(wasmBytes)]),
  functionCall: (methodName, argsObjOrBuf, gas, deposit) => {
    const argsBuf = Buffer.isBuffer(argsObjOrBuf)
      ? argsObjOrBuf
      : Buffer.from(typeof argsObjOrBuf === "string" ? argsObjOrBuf : JSON.stringify(argsObjOrBuf), "utf8");
    return Buffer.concat([
      Buffer.of(2),
      borshStr(methodName),
      borshBytes(argsBuf),
      u64le(gas),
      u128le(deposit),
    ]);
  },
  transfer: (deposit) => Buffer.concat([Buffer.of(3), u128le(deposit)]),
  addFullAccessKey: (pk32, nonce = 0n) =>
    Buffer.concat([
      Buffer.of(5),
      borshPubKey(pk32),
      u64le(nonce),
      Buffer.of(1), // AccessKeyPermission::FullAccess == 1
    ]),
  deleteKey: (pk32) => Buffer.concat([Buffer.of(6), borshPubKey(pk32)]),
};

export function serializeAndSignTx({ signerId, keyPair, nonce, receiverId, blockHashB58, actions }) {
  const blockHash32 = b58Decode(blockHashB58);
  if (blockHash32.length !== 32) throw new Error("block hash must decode to 32 bytes");
  const txBytes = Buffer.concat([
    borshStr(signerId),
    borshPubKey(keyPair.publicKeyBytes),
    u64le(nonce),
    borshStr(receiverId),
    blockHash32,
    u32le(actions.length),
    ...actions,
  ]);
  const txHash = sha256(txBytes);
  const sig64 = sign(null, txHash, keyPair.privateKey);
  const signedBytes = Buffer.concat([txBytes, Buffer.of(0), sig64]);
  return {
    txHashB58: b58Encode(txHash),
    signedTxBase64: signedBytes.toString("base64"),
  };
}

// ---------- Sandbox Process Manager (Linux native or Windows WSL2 rescue-wsl) ----------

async function pickFreePort() {
  return await new Promise((resolve, reject) => {
    const srv = createServer();
    srv.unref();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
  });
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

export async function startNearSandbox({ epochLength = 20, gcNumEpochsToKeep = 200 } = {}) {
  const rpcPort = await pickFreePort();
  let netPort = await pickFreePort();
  if (netPort === rpcPort) netPort = rpcPort + 1;
  const runId = `ztb-near-sandbox-${process.pid}-${randomBytes(4).toString("hex")}`;

  const isWin = process.platform === "win32";
  const wslDistro = process.env.NEAR_SANDBOX_WSL_DISTRO || "rescue-wsl";
  const linuxBin = process.env.NEAR_SANDBOX_BIN || "/usr/local/bin/near-sandbox-u24";

  let homeDir;
  let validatorKeyJson;
  let genesisJson;
  let child;
  let candidateUrls;

  if (isWin) {
    homeDir = `/tmp/${runId}`;
    execFileSync(
      "wsl.exe",
      ["-d", wslDistro, "--", "sh", "-c", `rm -rf "${homeDir}" && "${linuxBin}" --home "${homeDir}" init --fast`],
      { stdio: ["ignore", "pipe", "pipe"] },
    );
    const keyText = execFileSync("wsl.exe", ["-d", wslDistro, "--", "cat", `${homeDir}/validator_key.json`], {
      encoding: "utf8",
    });
    validatorKeyJson = JSON.parse(keyText);
    const genesisText = execFileSync("wsl.exe", ["-d", wslDistro, "--", "cat", `${homeDir}/genesis.json`], {
      encoding: "utf8",
    });
    genesisJson = JSON.parse(genesisText);
    if (epochLength) {
      genesisJson.epoch_length = epochLength;
      if ((genesisJson.transaction_validity_period ?? 100) > epochLength) {
        genesisJson.transaction_validity_period = epochLength;
      }
      execFileSync("wsl.exe", ["-d", wslDistro, "--", "sh", "-c", `cat > "${homeDir}/genesis.json"`], {
        input: JSON.stringify(genesisJson, null, 2) + "\n",
        stdio: ["pipe", "pipe", "pipe"],
      });
    }
    const configText = execFileSync("wsl.exe", ["-d", wslDistro, "--", "cat", `${homeDir}/config.json`], {
      encoding: "utf8",
    });
    const configJson = JSON.parse(configText);
    if (gcNumEpochsToKeep && (configJson.gc_num_epochs_to_keep ?? 5) < gcNumEpochsToKeep) {
      configJson.gc_num_epochs_to_keep = gcNumEpochsToKeep;
      execFileSync("wsl.exe", ["-d", wslDistro, "--", "sh", "-c", `cat > "${homeDir}/config.json"`], {
        input: JSON.stringify(configJson, null, 2) + "\n",
        stdio: ["pipe", "pipe", "pipe"],
      });
    }
    let wslIp = null;
    try {
      const ipOut = execFileSync("wsl.exe", ["-d", wslDistro, "--", "sh", "-c", "ip -4 addr show eth0 | awk '/inet / {print $2}' | cut -d/ -f1"], {
        encoding: "utf8",
      }).trim();
      if (/^\d+\.\d+\.\d+\.\d+$/.test(ipOut)) wslIp = ipOut;
    } catch {
      // ignore
    }
    child = spawn(
      "wsl.exe",
      [
        "-d",
        wslDistro,
        "--",
        linuxBin,
        "--home",
        homeDir,
        "run",
        "--rpc-addr",
        `0.0.0.0:${rpcPort}`,
        "--network-addr",
        `127.0.0.1:${netPort}`,
      ],
      { stdio: ["ignore", "pipe", "pipe"] },
    );
    candidateUrls = [`http://127.0.0.1:${rpcPort}`];
    if (wslIp) candidateUrls.push(`http://${wslIp}:${rpcPort}`);
  } else {
    const bin = existsSync(linuxBin) ? linuxBin : "near-sandbox";
    homeDir = `/tmp/${runId}`;
    mkdirSync(homeDir, { recursive: true });
    execFileSync(bin, ["--home", homeDir, "init", "--fast"], { stdio: ["ignore", "pipe", "pipe"] });
    validatorKeyJson = JSON.parse(readFileSync(`${homeDir}/validator_key.json`, "utf8"));
    genesisJson = JSON.parse(readFileSync(`${homeDir}/genesis.json`, "utf8"));
    if (epochLength) {
      genesisJson.epoch_length = epochLength;
      if ((genesisJson.transaction_validity_period ?? 100) > epochLength) {
        genesisJson.transaction_validity_period = epochLength;
      }
      writeFileSync(`${homeDir}/genesis.json`, JSON.stringify(genesisJson, null, 2) + "\n");
    }
    const configJson = JSON.parse(readFileSync(`${homeDir}/config.json`, "utf8"));
    if (gcNumEpochsToKeep && (configJson.gc_num_epochs_to_keep ?? 5) < gcNumEpochsToKeep) {
      configJson.gc_num_epochs_to_keep = gcNumEpochsToKeep;
      writeFileSync(`${homeDir}/config.json`, JSON.stringify(configJson, null, 2) + "\n");
    }
    child = spawn(
      bin,
      ["--home", homeDir, "run", "--rpc-addr", `127.0.0.1:${rpcPort}`, "--network-addr", `127.0.0.1:${netPort}`],
      { stdio: ["ignore", "pipe", "pipe"] },
    );
    candidateUrls = [`http://127.0.0.1:${rpcPort}`];
  }

  const genesisValidators = (genesisJson.validators || []).map((v) => ({
    account_id: v.account_id,
    public_key: v.public_key,
    stake: String(v.amount ?? v.stake),
    validator_stake_struct_version: "V1",
  }));

  let stderrBuf = "";
  child.stderr?.on("data", (d) => {
    stderrBuf = (stderrBuf + d.toString()).slice(-4000);
  });

  const stop = async () => {
    try {
      child.kill("SIGTERM");
    } catch {
      // ignore
    }
    if (isWin) {
      try {
        execFileSync(
          "wsl.exe",
          ["-d", wslDistro, "--", "sh", "-c", `pkill -f "${homeDir}" 2>/dev/null || true; sleep 0.2; rm -rf "${homeDir}"`],
          { stdio: "ignore", timeout: 10000 },
        );
      } catch {
        // ignore
      }
    } else {
      try {
        rmSync(homeDir, { recursive: true, force: true });
      } catch {
        // ignore
      }
    }
  };

  // Wait for RPC readiness & >= 2 blocks produced
  let rpcUrl = null;
  let statusRes = null;
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      await stop();
      throw new Error(`near-sandbox exited early with code ${child.exitCode}: ${stderrBuf}`);
    }
    for (const url of candidateUrls) {
      try {
        const resp = await fetch(url, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ jsonrpc: "2.0", id: "1", method: "status", params: [] }),
          signal: AbortSignal.timeout(1000),
        });
        if (resp.ok) {
          const data = await resp.json();
          if (data.result && data.result.sync_info?.latest_block_height >= 2) {
            rpcUrl = url;
            statusRes = data.result;
            break;
          }
        }
      } catch {
        // keep polling
      }
    }
    if (rpcUrl) break;
    await sleep(200);
  }

  if (!rpcUrl) {
    await stop();
    throw new Error(`near-sandbox RPC failed to become ready within 30s. stderr: ${stderrBuf}`);
  }

  const rootKey = parseNearKeyFileJson(validatorKeyJson);
  const client = new NearRpcClient(rpcUrl);

  return {
    rpcUrl,
    status: statusRes,
    rootAccountId: rootKey.accountId,
    rootKey,
    genesisValidators,
    epochLength: genesisJson.epoch_length,
    client,
    stop,
  };
}

// ---------- JSON-RPC Client ----------

export class NearRpcClient {
  constructor(rpcUrl) {
    this.rpcUrl = rpcUrl;
    this.reqId = 0;
    this.nonces = new Map();
    this.totalGasBurnt = 0n;
  }

  async rpc(method, params) {
    const id = String(++this.reqId);
    const resp = await fetch(this.rpcUrl, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id, method, params }),
    });
    const data = await resp.json();
    if (data.error) {
      const err = new Error(`RPC ${method} error: ${JSON.stringify(data.error)}`);
      err.rpcError = data.error;
      throw err;
    }
    return data.result;
  }

  async status() {
    return this.rpc("status", []);
  }

  async block(params = { finality: "final" }) {
    return this.rpc("block", params);
  }

  async chunk(chunkId) {
    return this.rpc("chunk", [chunkId]);
  }

  async query(params) {
    return this.rpc("query", params);
  }

  async viewAccessKey(accountId, publicKeyStr) {
    return this.query({
      request_type: "view_access_key",
      finality: "final",
      account_id: accountId,
      public_key: publicKeyStr,
    });
  }

  async viewAccessKeyList(accountId) {
    return this.query({
      request_type: "view_access_key_list",
      finality: "final",
      account_id: accountId,
    });
  }

  async viewAccount(accountId) {
    return this.query({
      request_type: "view_account",
      finality: "final",
      account_id: accountId,
    });
  }

  async viewFunction(accountId, methodName, argsObj = {}) {
    const argsBase64 = Buffer.from(JSON.stringify(argsObj), "utf8").toString("base64");
    const res = await this.query({
      request_type: "call_function",
      finality: "final",
      account_id: accountId,
      method_name: methodName,
      args_base64: argsBase64,
    });
    const text = Buffer.from(res.result).toString("utf8");
    return JSON.parse(text);
  }

  async waitBlocks(minDelta = 3) {
    const start = (await this.block({ finality: "final" })).header.height;
    return this.waitForHeight(start + minDelta, 20_000);
  }

  async waitForHeight(minHeight, timeoutMs = 30_000) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      const b = await this.block({ finality: "final" });
      if (b.header.height >= minHeight) return b;
      await sleep(150);
    }
    throw new Error(`timed out waiting for block height ${minHeight}`);
  }

  async sendTx({ signerId, keyPair, receiverId, actions, waitUntil = "FINAL" }) {
    const akKey = `${signerId}:${keyPair.publicKeyStr}`;
    let nonce = this.nonces.get(akKey);
    const ak = await this.viewAccessKey(signerId, keyPair.publicKeyStr);
    const chainNonce = BigInt(ak.nonce);
    if (nonce === undefined || nonce < chainNonce) nonce = chainNonce;
    nonce += 1n;
    this.nonces.set(akKey, nonce);

    const { txHashB58, signedTxBase64 } = serializeAndSignTx({
      signerId,
      keyPair,
      nonce,
      receiverId,
      blockHashB58: ak.block_hash,
      actions,
    });

    const outcome = await this.rpc("send_tx", {
      signed_tx_base64: signedTxBase64,
      wait_until: waitUntil,
    });

    const txGas = BigInt(outcome.transaction_outcome?.outcome?.gas_burnt ?? 0);
    let receiptGas = 0n;
    for (const ro of outcome.receipts_outcome ?? []) {
      receiptGas += BigInt(ro.outcome?.gas_burnt ?? 0);
    }
    const totalGas = txGas + receiptGas;
    this.totalGasBurnt += totalGas;
    return { txHash: txHashB58, outcome, gasBurnt: totalGas };
  }

  async call({ signerId, keyPair, contractId, methodName, args = {}, gas = 100_000_000_000_000n, deposit = 0n }) {
    return this.sendTx({
      signerId,
      keyPair,
      receiverId: contractId,
      actions: [Actions.functionCall(methodName, args, gas, deposit)],
    });
  }

  async txStatus(txHash, senderAccountId) {
    return this.rpc("EXPERIMENTAL_tx_status", {
      tx_hash: txHash,
      sender_account_id: senderAccountId,
      wait_until: "FINAL",
    });
  }

  async lightClientReceiptProof(receiptId, receiverId, lightClientHead) {
    return this.rpc("EXPERIMENTAL_light_client_proof", {
      type: "receipt",
      receipt_id: receiptId,
      receiver_id: receiverId,
      light_client_head: lightClientHead,
    });
  }
}

export function decodeSuccessValueJson(outcome) {
  const sv = outcome?.status?.SuccessValue;
  if (sv === undefined) return null;
  const text = Buffer.from(sv, "base64").toString("utf8");
  if (!text) return null;
  return JSON.parse(text);
}

export function extractFailureMessage(outcome) {
  const topFail = outcome?.status?.Failure;
  if (topFail) return JSON.stringify(topFail);
  for (const ro of outcome?.receipts_outcome ?? []) {
    if (ro.outcome?.status?.Failure) return JSON.stringify(ro.outcome.status.Failure);
  }
  return null;
}

// ---------- Signed Light-Client Chain Capture & Verification (matches src/zk_bridge_near.rs) ----------

export async function captureSignedLightClientChain(
  client,
  genesisBlock,
  genesisValidators,
  minHeadHeight,
  { epochLength = 20, timeoutMs = 30_000 } = {},
) {
  const genBp = decodeAndHashProducerSet(genesisValidators, { versioned: true });
  assert.equal(
    genBp.hashB58,
    genesisBlock.header.next_bp_hash,
    "genesis_validators V2 hash must match genesis.header.next_bp_hash",
  );

  // Wait until chain is past both the resolver outcome (+4) and at least one epoch boundary (+4)
  // so next_light_client_block yields a complete epoch-boundary chain up to >= minHeadHeight.
  await client.waitForHeight(Math.max(minHeadHeight + 2, epochLength + 4), timeoutMs);

  const updates = [];
  const seen = new Set([genesisBlock.header.hash]);
  let cursor = genesisBlock.header.hash;
  let lastDecoded = null;
  let epochHandoffs = 0;
  let intraEpochAdvances = 0;
  let totalVerifiedSignatures = 0;

  // Mirror src/zk_bridge_near.rs::NearLightClient state from genesis (height 0, epoch 0 -> next_epoch = genesis hash)
  let curEpochId = "11111111111111111111111111111111";
  let curNextEpochId = genesisBlock.header.hash;
  let curBpSet = genBp;
  let curNextBpHash = genesisBlock.header.next_bp_hash;
  let cachedNextBpSet = null;
  let curHeight = 0n;

  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const lcb = await client.rpc("next_light_client_block", [cursor]);
    if (!lcb || !lcb.inner_lite) {
      if (lastDecoded && Number(lastDecoded.height) >= minHeadHeight) break;
      await sleep(150);
      continue;
    }

    const h = decodeAndHashHeader(lcb);
    if (seen.has(h.blockHashB58)) {
      if (lastDecoded && Number(lastDecoded.height) >= minHeadHeight) break;
      await sleep(150);
      continue;
    }

    let isEpochTransition = false;
    if (h.epochId === curEpochId) {
      assert.equal(h.nextEpochId, curNextEpochId, "next_epoch_id changed within epoch");
      assert.equal(h.nextBpHash, curNextBpHash, "next_bp_hash changed within epoch");
    } else if (h.epochId === curNextEpochId) {
      isEpochTransition = true;
      assert(cachedNextBpSet, "missing cached next_bps on epoch transition");
    } else {
      throw new Error(
        `unexpected epoch transition: got ${h.epochId}, expected ${curEpochId} or ${curNextEpochId}`,
      );
    }

    const activeBpSet = isEpochTransition ? cachedNextBpSet : curBpSet;
    let revealedNextBpSet = null;
    if (lcb.next_bps !== null && lcb.next_bps !== undefined) {
      revealedNextBpSet = decodeAndHashProducerSet(lcb.next_bps, { versioned: true });
      assert.equal(revealedNextBpSet.hashB58, h.nextBpHash, "next_bps V2 hash mismatch");
    }

    assert(Array.isArray(lcb.approvals_after_next), "missing approvals_after_next");
    assert.equal(
      lcb.approvals_after_next.length,
      activeBpSet.parsed.length,
      "approvals_after_next length mismatch",
    );

    let signedStake = 0n;
    for (let i = 0; i < activeBpSet.parsed.length; i++) {
      const sigStr = lcb.approvals_after_next[i];
      if (!sigStr) continue;
      const sig = parseSignature(sigStr);
      const bp = activeBpSet.parsed[i];
      assert.equal(bp.pk.keyType, "ed25519", "expected ed25519 validator key");
      assert(
        verifyEd25519(bp.pk.raw, h.approvalMessage, sig.raw),
        `invalid Ed25519 approval signature at height ${h.height} validator ${i}`,
      );
      signedStake += bp.stake;
      totalVerifiedSignatures++;
    }
    assert(signedStake * 3n > activeBpSet.totalStake * 2n, "insufficient finality stake");
    assert(h.height > curHeight, "non-monotonic light-client height");

    curHeight = h.height;
    if (isEpochTransition) {
      epochHandoffs++;
      curEpochId = h.epochId;
      curNextEpochId = h.nextEpochId;
      curBpSet = activeBpSet;
      curNextBpHash = h.nextBpHash;
      cachedNextBpSet = revealedNextBpSet;
    } else {
      intraEpochAdvances++;
      if (revealedNextBpSet) cachedNextBpSet = revealedNextBpSet;
    }

    seen.add(h.blockHashB58);
    updates.push(lcb);
    cursor = h.blockHashB58;
    lastDecoded = h;

    if (Number(h.height) >= minHeadHeight) break;
  }

  assert(
    lastDecoded && Number(lastDecoded.height) >= minHeadHeight,
    `timed out capturing signed light_client_chain reaching height >= ${minHeadHeight}`,
  );

  return {
    chain: {
      genesis_block_hash_b58: genesisBlock.header.hash,
      genesis_block_hash_hex: Buffer.from(b58Decode(genesisBlock.header.hash)).toString("hex"),
      genesis_header: genesisBlock.header,
      genesis_validators: genesisValidators,
      updates,
    },
    headDecoded: lastDecoded,
    stats: {
      update_count: updates.length,
      epoch_handoffs: epochHandoffs,
      intra_epoch_advances: intraEpochAdvances,
      verified_signatures: totalVerifiedSignatures,
      final_head_height: Number(lastDecoded.height),
      final_head_hash_b58: lastDecoded.blockHashB58,
      final_head_hash_hex: lastDecoded.blockHash.toString("hex"),
    },
  };
}
