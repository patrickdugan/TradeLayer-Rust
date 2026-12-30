// Live W10 end-to-end NEAR sandbox <-> TradeLayer-Rust <-> Native Keccak-WHIR (NEAR-WHIR-01)
// <-> Bitcoin PoW SPV <-> NEAR mock NEP-141 USDC redemption runner.
//
// Pure Node.js with zero external npm dependencies.
// Reuses:
//   - #168's zero-Cargo #![no_std] mock_nep141_usdc.wasm & ztb_escrow_vault.wasm (0 FullAccess keys)
//   - Unmodified companion NEAR-WHIR-01 verifier (near_whir_verifier.wasm from zk-rusto-no-bitcoino/NEAR/)
//   - Compiled TradeLayer-Rust (tradelayer-core) verifying live neard NEARHEAD01 + NEARPAY01 + TLSTATE01 + TLEXIT01
//   - Real 128-bit Keccak-WHIR Johnson prover (tl-whir-slot01: pow_bits=20, starting_rate=4, folds=[4,4])
//     in BOTH Standard (~42 KB) and ZeroKnowledge (~97 KB) modes under the single-call 300 TGas cap.
//
// Environment variables:
//   NEAR_WHIR_VERIFIER_WASM  Path to built companion near_whir_verifier.wasm
//   TL_WHIR_PROVER_BIN       Path to tl-whir-slot01 prover binary (native or Linux ELF via WSL2)
//   ZTB_BRIDGE_TEST_BIN      Optional prebuilt zk_bridge_pilot test binary (skips cargo test compile)
//   ZTB_SANDBOX_NO_WRITE_ARTIFACTS=1  Skip writing sandbox/artifacts/live_whir_e2e_roundtrip_receipt.json
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { delimiter, dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { codecV2Factory } from "../codec_v2.mjs";
import { reference as nearpayReference } from "../nearpay01/reference.mjs";
import { ARTIFACTS_DIR, buildContracts } from "./build_contracts.mjs";
import {
  Actions,
  b58Decode,
  captureSignedLightClientChain,
  decodeSuccessValueJson,
  extractFailureMessage,
  generateNearKeyPair,
  sha256,
  startNearSandbox,
} from "./near_rpc.mjs";

const __dirname = dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = resolve(__dirname, "..", "..", "..");
const NEAR = 10n ** 24n;
const MIN_STORAGE = 1_250_000_000_000_000_000_000n;
const TGas = 10n ** 12n;
const GOLDILOCKS_MODULUS = 0xffffffff00000001n;

// ---------- Binary / Hash / Borsh Helpers ----------

const dsha256 = (buf) => sha256(sha256(buf));
const hex = (b) => Buffer.from(b).toString("hex");
const unhex = (s) => Buffer.from(s, "hex");
const u32le = (n) => {
  const b = Buffer.alloc(4);
  b.writeUInt32LE(n >>> 0);
  return b;
};
const u32be = (n) => {
  const b = Buffer.alloc(4);
  b.writeUInt32BE(n >>> 0);
  return b;
};
const u64le = (n) => {
  const b = Buffer.alloc(8);
  b.writeBigUInt64LE(BigInt(n));
  return b;
};
const borshBytes = (buf) => Buffer.concat([u32le(buf.length), Buffer.from(buf)]);
const borshStr = (s) => borshBytes(Buffer.from(s, "utf8"));
const taggedHash = (tag, ...parts) =>
  sha256(Buffer.concat([Buffer.from(tag, "ascii"), Buffer.of(0), ...parts]));

function encodeRegisterPolicyArgs(policyJsonStr, compactLfBuf) {
  return Buffer.concat([borshStr(policyJsonStr), borshBytes(compactLfBuf)]);
}

function encodeCompactBaseCovector(weights) {
  const parts = [Buffer.of(0x01), u32be(weights.length)];
  for (const w of weights) {
    parts.push(u64le(BigInt(w)));
  }
  return Buffer.concat(parts);
}

function encodeAnchorWhirArgs({
  blockHash32,
  txBytes,
  txIndex,
  merkleBranch32s,
  stmtBytes,
  claimedEval24,
  proofBytes,
}) {
  assert.equal(blockHash32.length, 32, "blockHash32 must be 32 bytes");
  assert.equal(claimedEval24.length, 24, "claimedEval24 must be 24 bytes");
  for (const sib of merkleBranch32s) {
    assert.equal(sib.length, 32, "merkle sibling must be 32 bytes");
  }
  return Buffer.concat([
    blockHash32,
    borshBytes(txBytes),
    u64le(txIndex),
    u32le(merkleBranch32s.length),
    ...merkleBranch32s,
    borshBytes(stmtBytes),
    claimedEval24,
    borshBytes(proofBytes),
  ]);
}

function gasToTgas(gasBigInt) {
  return Number((BigInt(gasBigInt) * 1000n) / TGas) / 1000;
}

function summarizeWhirAnchorGas(outcome, vaultId, whirId) {
  const txGas = BigInt(outcome.transaction_outcome?.outcome?.gas_burnt ?? 0);
  let vaultDispatchGas = 0n;
  let whirVerifyGas = 0n;
  let vaultCallbackGas = 0n;
  let otherReceiptGas = 0n;
  let firstVaultSeen = false;

  for (const ro of outcome.receipts_outcome || []) {
    const exec = ro.outcome.executor_id;
    const g = BigInt(ro.outcome.gas_burnt ?? 0);
    if (exec === whirId) {
      whirVerifyGas += g;
    } else if (exec === vaultId) {
      if (!firstVaultSeen) {
        vaultDispatchGas += g;
        firstVaultSeen = true;
      } else {
        vaultCallbackGas += g;
      }
    } else {
      otherReceiptGas += g;
    }
  }
  const totalReceiptGas = vaultDispatchGas + whirVerifyGas + vaultCallbackGas;
  const totalAllGas = txGas + totalReceiptGas + otherReceiptGas;
  return {
    tx_conversion_tgas: gasToTgas(txGas),
    vault_dispatch_tgas: gasToTgas(vaultDispatchGas),
    whir_verifier_tgas: gasToTgas(whirVerifyGas),
    vault_callback_tgas: gasToTgas(vaultCallbackGas),
    total_receipt_tgas: gasToTgas(totalReceiptGas),
    total_with_tx_tgas: gasToTgas(totalAllGas),
    pct_of_300_tgas_cap: Number(((gasToTgas(totalReceiptGas) / 300) * 100).toFixed(2)),
    single_near_tx_under_300_tgas: totalReceiptGas < 300n * TGas,
  };
}

// ---------- Companion Verifier & Prover Resolution ----------

function resolveCompanionVerifierWasm() {
  const candidates = [
    process.env.NEAR_WHIR_VERIFIER_WASM,
    resolve(REPO_ROOT, "..", "zk-rusto-no-bitcoino-near-whir-01", "NEAR", "target", "wasm32-unknown-unknown", "release", "near_whir_verifier.wasm"),
    resolve(REPO_ROOT, "..", "zk-rusto-no-bitcoino", "NEAR", "target", "wasm32-unknown-unknown", "release", "near_whir_verifier.wasm"),
  ].filter(Boolean);
  for (const p of candidates) {
    if (existsSync(p)) return p;
  }
  throw new Error(
    "Companion near_whir_verifier.wasm not found. Build zk-rusto-no-bitcoino/NEAR/contracts/whir-verifier " +
      "and set NEAR_WHIR_VERIFIER_WASM=/path/to/near_whir_verifier.wasm",
  );
}

function resolveWhirProverBin() {
  const candidates = [
    process.env.TL_WHIR_PROVER_BIN,
    resolve(REPO_ROOT, "..", "tl-whir-slot01", "target", "release", "tl-whir-slot01"),
    resolve(REPO_ROOT, "..", "tl-whir-slot01", "target", "release", "tl-whir-slot01.exe"),
  ].filter(Boolean);
  for (const p of candidates) {
    if (existsSync(p)) return p;
  }
  throw new Error(
    "tl-whir-slot01 prover binary not found. Set TL_WHIR_PROVER_BIN=/path/to/tl-whir-slot01",
  );
}

function isElfBinary(pathStr) {
  try {
    const head = readFileSync(pathStr).subarray(0, 4);
    return head.length === 4 && head[0] === 0x7f && head[1] === 0x45 && head[2] === 0x4c && head[3] === 0x46;
  } catch {
    return false;
  }
}

function winPathToWsl(p) {
  const abs = resolve(p);
  const m = abs.match(/^([A-Za-z]):\\(.*)$/);
  if (!m) return abs.replace(/\\/g, "/");
  return `/mnt/${m[1].toLowerCase()}/${m[2].replace(/\\/g, "/")}`;
}

function runWhirProver(proverBin, rawArgs) {
  const t0 = performance.now();
  let res;
  if (process.platform === "win32" && isElfBinary(proverBin)) {
    const distro = process.env.TL_WHIR_WSL_DISTRO || "rescue-wsl";
    const loader = process.env.TL_WHIR_WSL_LOADER || "/tmp/u24/lib64/ld-linux-x86-64.so.2";
    const libPath =
      process.env.TL_WHIR_WSL_LIBPATH || "/tmp/u24/lib/x86_64-linux-gnu:/tmp/u24/usr/lib/x86_64-linux-gnu";
    const wslArgs = rawArgs.map((a) => (/^[A-Za-z]:\\/.test(a) ? winPathToWsl(a) : a));
    res = spawnSync(
      "wsl.exe",
      ["-d", distro, "--", loader, "--library-path", libPath, winPathToWsl(proverBin), ...wslArgs],
      { encoding: "utf8", timeout: 180_000 },
    );
  } else {
    res = spawnSync(proverBin, rawArgs, { encoding: "utf8", timeout: 180_000 });
  }
  const elapsedMs = Number((performance.now() - t0).toFixed(2));
  if (res.error) throw new Error(`failed spawning tl-whir-slot01: ${res.error.message}`);
  if (res.status !== 0) {
    throw new Error(
      `tl-whir-slot01 exited with ${res.status}\nstdout: ${res.stdout || ""}\nstderr: ${res.stderr || ""}`,
    );
  }
  return { stdout: res.stdout || "", stderr: res.stderr || "", elapsedMs };
}

function buildQuantizedWitness(size, shift) {
  const out = [];
  for (let i = 0; i < size; i++) {
    out.push(Number((((BigInt(i) * 17n + 5n + BigInt(shift)) % 97n) + 1n) % GOLDILOCKS_MODULUS));
  }
  return out;
}

function buildQuantizedCovector(size, shift) {
  const out = [];
  for (let i = 0; i < size; i++) {
    out.push(Number((((BigInt(i) * 31n + 7n + BigInt(shift)) % 53n) + 1n) % GOLDILOCKS_MODULUS));
  }
  return out;
}

function dotModGoldilocks(w, c) {
  let acc = 0n;
  for (let i = 0; i < w.length; i++) {
    acc = (acc + BigInt(w[i]) * BigInt(c[i])) % GOLDILOCKS_MODULUS;
  }
  return acc;
}

function commitSlot01Policy(proverBin, workDir, { label, witnessSize, shift, zk }) {
  const witness = buildQuantizedWitness(witnessSize, shift);
  const weights = buildQuantizedCovector(witnessSize, shift);
  const targetEval = dotModGoldilocks(witness, weights);

  const witnessPath = join(workDir, `${label}_witness.json`);
  const lfInPath = join(workDir, `${label}_lf_in.json`);
  const predPath = join(workDir, `${label}_predicate.json`);
  const policyPath = join(workDir, `${label}_policy.json`);
  const lfOutPath = join(workDir, `${label}_lf_out.json`);
  const statePath = join(workDir, `${label}_state.bin`);

  writeFileSync(witnessPath, JSON.stringify({ witness }));
  writeFileSync(lfInPath, JSON.stringify({ kind: "covector", weights }));
  writeFileSync(predPath, JSON.stringify({ kind: "exact_base_field", target: Number(targetEval) }));

  const args = [
    "commit",
    "--witness",
    witnessPath,
    "--predicate",
    predPath,
    "--linear-form",
    lfInPath,
    "--pow-bits",
    "20",
    "--rate",
    "4",
    "--out-policy",
    policyPath,
    "--out-linear-form",
    lfOutPath,
    "--out-prover-state",
    statePath,
  ];
  if (zk) args.push("--zk");

  const { elapsedMs } = runWhirProver(proverBin, args);
  const policyJsonStr = readFileSync(policyPath, "utf8");
  const policyObj = JSON.parse(policyJsonStr);
  const compactLfBuf = encodeCompactBaseCovector(weights);

  return {
    label,
    mode: zk ? "ZeroKnowledge" : "Standard",
    witnessSize,
    targetEval,
    policyPath,
    lfOutPath,
    statePath,
    policyJsonStr,
    policyObj,
    vkHashHex: policyObj.vk_hash,
    compactLfBuf,
    commitMs: elapsedMs,
  };
}

function proveSlot01Statement(proverBin, workDir, policyInfo, { label, domainHex, nonce, payoutCommitmentHex }) {
  const piInPath = join(workDir, `${label}_pi_in.json`);
  const piOutPath = join(workDir, `${label}_pi_out.json`);
  const proofPath = join(workDir, `${label}_proof.bin`);
  const metaPath = join(workDir, `${label}_meta.json`);

  const piIn = {
    version: 1,
    slot_id: 1,
    chain_id: "TLBT",
    vault_id: domainHex,
    nonce: Number(nonce),
    vk_hash: policyInfo.vkHashHex,
    payout_commitment: payoutCommitmentHex,
  };
  writeFileSync(piInPath, JSON.stringify(piIn, null, 2));

  const { elapsedMs } = runWhirProver(proverBin, [
    "prove",
    "--policy",
    policyInfo.policyPath,
    "--linear-form",
    policyInfo.lfOutPath,
    "--prover-state",
    policyInfo.statePath,
    "--public-inputs",
    piInPath,
    "--out-proof",
    proofPath,
    "--out-meta",
    metaPath,
    "--out-public-inputs",
    piOutPath,
  ]);

  const proofBytes = readFileSync(proofPath);
  const meta = JSON.parse(readFileSync(metaPath, "utf8"));
  const resolvedPi = JSON.parse(readFileSync(piOutPath, "utf8"));
  const claimedEval24 = unhex(resolvedPi.claimed_eval);
  assert.equal(claimedEval24.length, 24, "resolved claimed_eval must be 24 bytes");
  assert.equal(
    hex(claimedEval24),
    hex(Buffer.concat([u64le(policyInfo.targetEval), u64le(0n), u64le(0n)])),
    "claimed_eval must match Goldilocks target evaluation",
  );

  // Independently verify via upstream CLI before submitting to NEAR WASM
  runWhirProver(proverBin, [
    "verify",
    "--vk-hash",
    policyInfo.vkHashHex,
    "--policy",
    policyInfo.policyPath,
    "--linear-form",
    policyInfo.lfOutPath,
    "--public-inputs",
    piOutPath,
    "--proof",
    proofPath,
  ]);

  return {
    proofBytes,
    claimedEval24,
    resolvedPi,
    meta,
    proveMs: elapsedMs,
  };
}

// ---------- Bitcoin Regtest PoW Header & Merkle Helpers ----------

function compactToTargetLe(nbits) {
  const exp = nbits >>> 24;
  const mant = nbits & 0x007fffff;
  const target = Buffer.alloc(32);
  if (exp >= 3) {
    const shift = exp - 3;
    for (let k = 0; k < 3; k++) {
      const byte = (mant >>> (8 * k)) & 0xff;
      if (byte !== 0) target[shift + k] = byte;
    }
  } else {
    const v = mant >>> (8 * (3 - exp));
    target[0] = v & 0xff;
    target[1] = (v >>> 8) & 0xff;
  }
  return target;
}

function le256Lte(a, b) {
  for (let i = 31; i >= 0; i--) {
    if (a[i] < b[i]) return true;
    if (a[i] > b[i]) return false;
  }
  return true;
}

function encodeVarint(n) {
  if (n <= 0xfc) return Buffer.of(n);
  if (n <= 0xffff) {
    const b = Buffer.alloc(3);
    b[0] = 0xfd;
    b.writeUInt16LE(n, 1);
    return b;
  }
  const b = Buffer.alloc(5);
  b[0] = 0xfe;
  b.writeUInt32LE(n, 1);
  return b;
}

function buildCoinbaseTx(height, salt) {
  const script = Buffer.from(`coinbase:${height}:${salt}`, "ascii");
  return Buffer.concat([
    u32le(1),
    Buffer.of(1),
    Buffer.alloc(32),
    u32le(0xffffffff),
    encodeVarint(script.length),
    script,
    u32le(0xffffffff),
    Buffer.of(1),
    u64le(50_0000_0000n),
    Buffer.of(1, 0x51),
    u32le(0),
  ]);
}

function buildOpReturnTx(packet40, salt) {
  assert.equal(packet40.length, 40, "OP_RETURN packet must be 40 bytes");
  const prevTxid = sha256(Buffer.from(`utxo:${salt}`, "ascii"));
  const spk = Buffer.concat([Buffer.of(0x6a, 0x28), packet40]);
  return Buffer.concat([
    u32le(2),
    Buffer.of(1),
    prevTxid,
    u32le(0),
    Buffer.of(0),
    u32le(0xffffffff),
    Buffer.of(1),
    u64le(0n),
    encodeVarint(spk.length),
    spk,
    u32le(0),
  ]);
}

function btcMerkle(txBuffers, targetIndex = 0) {
  assert(txBuffers.length >= 1, "block needs >= 1 tx");
  let level = txBuffers.map((tx) => dsha256(tx));
  let idx = targetIndex;
  const branch = [];
  while (level.length > 1) {
    if (level.length % 2 === 1) level.push(level[level.length - 1]);
    branch.push(level[idx ^ 1]);
    const next = [];
    for (let i = 0; i < level.length; i += 2) {
      next.push(dsha256(Buffer.concat([level[i], level[i + 1]])));
    }
    level = next;
    idx >>= 1;
  }
  return { root: level[0], branch };
}

function mineBtcBlock({ prevHash, txs, timestamp, nBits = 0x200fffff }) {
  const { root } = btcMerkle(txs, 0);
  const target = compactToTargetLe(nBits);
  const header = Buffer.alloc(80);
  header.writeUInt32LE(0x20000000, 0);
  prevHash.copy(header, 4);
  root.copy(header, 36);
  header.writeUInt32LE(timestamp >>> 0, 68);
  header.writeUInt32LE(nBits >>> 0, 72);
  for (let nonce = 0; nonce < 0xffffffff; nonce++) {
    header.writeUInt32LE(nonce >>> 0, 76);
    const hash = dsha256(header);
    if (le256Lte(hash, target)) {
      return { header: Buffer.from(header), hash, merkleRoot: root, nonce, txs };
    }
  }
  throw new Error("failed to mine PoW block");
}

// ---------- NEAR Proof & TradeLayer-Rust Helpers ----------

function convertLiveProofToNearpayA(rpcProof) {
  const o = rpcProof.outcome_proof.outcome;
  let status;
  if (o.status.SuccessValue !== undefined) {
    status = { kind: "value", value: Buffer.from(o.status.SuccessValue, "base64").toString("utf8") };
  } else if (o.status.SuccessReceiptId !== undefined) {
    status = { kind: "receipt", id: hex(b58Decode(o.status.SuccessReceiptId)) };
  } else {
    throw new Error(`unexpected live receipt status: ${JSON.stringify(o.status)}`);
  }
  const mapPath = (arr) =>
    arr.map((step) => [step.direction === "Left" ? 0 : 1, hex(b58Decode(step.hash))]);

  const lite = rpcProof.block_header_lite.inner_lite;
  return {
    outcome: {
      id: hex(b58Decode(rpcProof.outcome_proof.id)),
      children: o.receipt_ids.map((r) => hex(b58Decode(r))),
      gas: BigInt(o.gas_burnt),
      burnt: BigInt(o.tokens_burnt),
      executor: o.executor_id,
      status,
      logs: o.logs,
    },
    outcomePath: mapPath(rpcProof.outcome_proof.proof),
    shardPath: mapPath(rpcProof.outcome_root_proof),
    blockHash: hex(b58Decode(rpcProof.outcome_proof.block_hash)),
    header: {
      prevBlockHash: hex(b58Decode(rpcProof.block_header_lite.prev_block_hash)),
      innerRestHash: hex(b58Decode(rpcProof.block_header_lite.inner_rest_hash)),
      lite: {
        height: BigInt(lite.height),
        epoch: hex(b58Decode(lite.epoch_id)),
        nextEpoch: hex(b58Decode(lite.next_epoch_id)),
        prevState: hex(b58Decode(lite.prev_state_root)),
        outcomeRoot: hex(b58Decode(lite.outcome_root)),
        timestamp: BigInt(lite.timestamp_nanosec ?? lite.timestamp),
        nextBp: hex(b58Decode(lite.next_bp_hash)),
        blockMerkleRoot: hex(b58Decode(lite.block_merkle_root)),
      },
    },
    blockPath: mapPath(rpcProof.block_proof),
  };
}

function findNep141Receipts(txResult, tokenId, vaultId) {
  const ros = txResult.receipts_outcome;
  const byId = new Map(ros.map((r) => [r.id, r]));
  const rootId = txResult.transaction_outcome.outcome.receipt_ids[0];
  const transferRo = byId.get(rootId);
  assert(transferRo && transferRo.outcome.executor_id === tokenId, "missing transfer receipt");
  const resolverId = transferRo.outcome.status.SuccessReceiptId;
  const resolverRo = byId.get(resolverId);
  assert(resolverRo && resolverRo.outcome.executor_id === tokenId, "missing resolver receipt");
  const receiverRo = transferRo.outcome.receipt_ids
    .map((id) => byId.get(id))
    .find((r) => r && r.outcome.executor_id === vaultId);
  assert(receiverRo, "missing receiver receipt");
  const coreIds = new Set([transferRo.id, receiverRo.id, resolverRo.id]);
  const gasRefundReceipts = ros.filter((r) => !coreIds.has(r.id));
  return { transferRo, receiverRo, resolverRo, gasRefundReceipts };
}

function runTradeLayerRustBridgeTest(liveInPath, liveOutPath) {
  const cargoBinDir = join(homedir(), ".cargo", "bin");
  const envPath = process.env.PATH ? `${cargoBinDir}${delimiter}${process.env.PATH}` : cargoBinDir;
  const env = {
    ...process.env,
    PATH: envPath,
    ZTB_LIVE_ROUNDTRIP_INPUT: liveInPath,
    ZTB_LIVE_ROUNDTRIP_OUTPUT: liveOutPath,
    CARGO_INCREMENTAL: process.env.CARGO_INCREMENTAL || "0",
    RUSTFLAGS: process.env.RUSTFLAGS || "-C debuginfo=0",
  };
  if (process.env.CARGO_TARGET_DIR) {
    env.CARGO_TARGET_DIR = process.env.CARGO_TARGET_DIR;
  }

  const testName = "live_neard_sandbox_deposit_to_tradelayer_mint_burn_and_tlexit01";
  const prebuiltBin = process.env.ZTB_BRIDGE_TEST_BIN;
  let cmd;
  let args;
  if (prebuiltBin && prebuiltBin.trim().length > 0) {
    cmd = prebuiltBin.trim();
    args = [testName, "--exact", "--nocapture"];
  } else {
    cmd =
      process.platform === "win32" && existsSync(join(cargoBinDir, "cargo.exe"))
        ? join(cargoBinDir, "cargo.exe")
        : "cargo";
    args = ["test", "--locked", "--test", "zk_bridge_pilot", testName, "--", "--exact", "--nocapture"];
  }

  const res = spawnSync(cmd, args, {
    cwd: REPO_ROOT,
    env,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
    timeout: 600_000,
  });
  if (res.stdout) process.stderr.write(res.stdout);
  if (res.stderr) process.stderr.write(res.stderr);
  if (res.error) throw new Error(`failed to spawn TradeLayer-Rust (${cmd}): ${res.error.message}`);
  assert.equal(res.status, 0, `TradeLayer-Rust test ${testName} exited with ${res.status}`);
  return JSON.parse(readFileSync(liveOutPath, "utf8"));
}

// ---------- Main W10 Native WHIR E2E Runner ----------

async function main() {
  mkdirSync(ARTIFACTS_DIR, { recursive: true });

  const companionVerifierPath = resolveCompanionVerifierWasm();
  const proverBin = resolveWhirProverBin();
  const verifierWasm = readFileSync(companionVerifierPath);
  const verifierWasmSha256 = hex(sha256(verifierWasm));

  // 1. Build & W9/W10-audit zero-Cargo TradeLayer-Rust WASM contracts
  const { manifest, results: buildResults } = buildContracts();
  const usdcWasm = readFileSync(buildResults.mock_nep141_usdc.wasm_path);
  const vaultWasm = readFileSync(buildResults.ztb_escrow_vault.wasm_path);

  const codecV2 = codecV2Factory((b) => createHash("sha256").update(b).digest());
  const npRef = nearpayReference((b) => createHash("sha256").update(b).digest());

  const workDir = mkdtempSync(join(tmpdir(), "ztb-whir-e2e-"));

  // 2. Commit TWO fresh full-strength 128-bit Keccak-WHIR Johnson policies (Standard & ZeroKnowledge, N=4096)
  const stdPolicy = commitSlot01Policy(proverBin, workDir, {
    label: "ztb_std_4096",
    witnessSize: 4096,
    shift: 11,
    zk: false,
  });
  const zkPolicy = commitSlot01Policy(proverBin, workDir, {
    label: "ztb_zk_4096",
    witnessSize: 4096,
    shift: 29,
    zk: true,
  });

  // 3. Boot live neard 2.14.0 sandbox (epoch_length = 20)
  const sandbox = await startNearSandbox({ epochLength: 20 });
  const { client, rootAccountId, rootKey, genesisValidators, epochLength } = sandbox;

  try {
    const status = await client.status();
    const genesisBlock = await client.block({ block_id: 0 });
    const nearGenesisHashHex = hex(b58Decode(genesisBlock.header.hash));

    async function createSubAccount(name, nearAmount, deployWasm = null) {
      const accountId = `${name}.${rootAccountId}`;
      const kp = generateNearKeyPair();
      const actions = [
        Actions.createAccount(),
        Actions.transfer(nearAmount),
        Actions.addFullAccessKey(kp.publicKeyBytes),
      ];
      if (deployWasm) actions.push(Actions.deployContract(deployWasm));
      const res = await client.sendTx({
        signerId: rootAccountId,
        keyPair: rootKey,
        receiverId: accountId,
        actions,
      });
      assert.equal(extractFailureMessage(res.outcome), null, `createSubAccount ${accountId} failed`);
      return { accountId, keyPair: kp, txHash: res.txHash, gasBurnt: res.gasBurnt };
    }

    async function lockAccountNoFullAccessKeys(acc) {
      const delRes = await client.sendTx({
        signerId: acc.accountId,
        keyPair: acc.keyPair,
        receiverId: acc.accountId,
        actions: [Actions.deleteKey(acc.keyPair.publicKeyBytes)],
      });
      assert.equal(extractFailureMessage(delRes.outcome), null, `DeleteKey failed for ${acc.accountId}`);
      const akList = await client.viewAccessKeyList(acc.accountId);
      assert.equal(akList.keys.length, 0, `${acc.accountId} must have 0 access keys`);
    }

    const usdcAcc = await createSubAccount("usdc", 50n * NEAR, usdcWasm);
    const whirAcc = await createSubAccount("whir", 50n * NEAR, verifierWasm);
    const guardianAcc = await createSubAccount("guardian", 10n * NEAR);
    const aliceAcc = await createSubAccount("alice", 30n * NEAR);
    const bobAcc = await createSubAccount("bob", 20n * NEAR);
    const vaultStdAcc = await createSubAccount("vault", 50n * NEAR, vaultWasm);
    const vaultZkAcc = await createSubAccount("vaultzk", 50n * NEAR, vaultWasm);

    const USDC_ID = usdcAcc.accountId;
    const WHIR_ID = whirAcc.accountId;
    const GUARDIAN_ID = guardianAcc.accountId;
    const ALICE_ID = aliceAcc.accountId;
    const BOB_ID = bobAcc.accountId;
    const VAULT_STD_ID = vaultStdAcc.accountId;
    const VAULT_ZK_ID = vaultZkAcc.accountId;

    // Initialize mock USDC & standalone companion near_whir_verifier
    {
      const r1 = await client.call({
        signerId: rootAccountId,
        keyPair: rootKey,
        contractId: USDC_ID,
        methodName: "new",
        args: { owner_id: rootAccountId, name: "Mock Sandbox USDC", symbol: "USDC", decimals: 6 },
      });
      assert.equal(extractFailureMessage(r1.outcome), null, "usdc.new failed");

      const r2 = await client.call({
        signerId: rootAccountId,
        keyPair: rootKey,
        contractId: WHIR_ID,
        methodName: "new",
        args: {},
      });
      assert.equal(extractFailureMessage(r2.outcome), null, "whir.new failed");
    }

    // Adversarial Control #1: weakened policy (pow_bits = 19) MUST be rejected by near_whir_verifier
    const weakenedPolicyObj = { ...stdPolicy.policyObj, pow_bits: 19 };
    const weakRegRes = await client.call({
      signerId: rootAccountId,
      keyPair: rootKey,
      contractId: WHIR_ID,
      methodName: "register_policy",
      args: encodeRegisterPolicyArgs(JSON.stringify(weakenedPolicyObj), stdPolicy.compactLfBuf),
      gas: 200n * TGas,
    });
    const weakRegErr = extractFailureMessage(weakRegRes.outcome);
    assert(weakRegErr !== null, "weakened WHIR policy (pow_bits=19) MUST be rejected");

    // Register full-strength Standard & ZeroKnowledge Slot 0x01 policies on whir.test.near
    const regStdRes = await client.call({
      signerId: rootAccountId,
      keyPair: rootKey,
      contractId: WHIR_ID,
      methodName: "register_policy",
      args: encodeRegisterPolicyArgs(stdPolicy.policyJsonStr, stdPolicy.compactLfBuf),
      gas: 200n * TGas,
    });
    assert.equal(
      extractFailureMessage(regStdRes.outcome),
      null,
      `register_policy(std) failed: ${extractFailureMessage(regStdRes.outcome)}`,
    );
    const regStdSummary = JSON.parse(decodeSuccessValueJson(regStdRes.outcome));
    assert.equal(regStdSummary.vk_hash_hex, stdPolicy.vkHashHex);
    assert.equal(regStdSummary.mode, "Standard");

    const regZkRes = await client.call({
      signerId: rootAccountId,
      keyPair: rootKey,
      contractId: WHIR_ID,
      methodName: "register_policy",
      args: encodeRegisterPolicyArgs(zkPolicy.policyJsonStr, zkPolicy.compactLfBuf),
      gas: 200n * TGas,
    });
    assert.equal(
      extractFailureMessage(regZkRes.outcome),
      null,
      `register_policy(zk) failed: ${extractFailureMessage(regZkRes.outcome)}`,
    );
    const regZkSummary = JSON.parse(decodeSuccessValueJson(regZkRes.outcome));
    assert.equal(regZkSummary.vk_hash_hex, zkPolicy.vkHashHex);
    assert.equal(regZkSummary.mode, "ZeroKnowledge");

    // Lock companion verifier account (0 FullAccess keys -> immutable verifier bytecode)
    await lockAccountNoFullAccessKeys(whirAcc);
    const whirView = await client.viewAccount(WHIR_ID);
    assert.equal(hex(b58Decode(whirView.code_hash)), verifierWasmSha256);

    // Helper to derive canonical domain + init root and initialize a WHIR-gated vault with 0 FullAccess keys
    const btcGenesisHash = taggedHash("ZTB/SANDBOX/BTC-GENESIS/V1", Buffer.from("regtest-whir-genesis"));
    const activationHash = taggedHash("ZTB/SANDBOX/ACTIVATION/V1", Buffer.from("w10-whir-sandbox"));
    const policyHash = taggedHash(
      "ZTB/SANDBOX/POLICY/V1",
      unhex(manifest.contracts.mock_nep141_usdc.sha256),
      unhex(manifest.contracts.ztb_escrow_vault.sha256),
      unhex(verifierWasmSha256),
    );
    const bridgeProperty = 1;
    const activationBlockHashHex = "a0".repeat(32);
    const activationHeight = 100;

    async function initWhirVault(vaultAcc, policyInfo) {
      const vaultId = vaultAcc.accountId;
      const domainHex = codecV2.domain({
        nearGenesis: nearGenesisHashHex,
        bitcoinGenesis: hex(btcGenesisHash),
        activation: hex(activationHash),
        policy: hex(policyHash),
        token: USDC_ID,
        vault: vaultId,
        property: BigInt(bridgeProperty),
      });
      const domain32 = unhex(domainHex);
      const emptyAcc = taggedHash("TLBRIDGE/NULLIFIER-EMPTY/V1");
      const emptyNullifierRoot = taggedHash("TLBRIDGE/NULLIFIER-ROOT/V1", u64le(0n), emptyAcc);
      const initRootHex = hex(
        taggedHash(
          "TLBRIDGE/STATE-ROOT-INIT/V2",
          domain32,
          unhex(activationBlockHashHex),
          u64le(BigInt(activationHeight)),
          emptyNullifierRoot,
        ),
      );

      const r = await client.call({
        signerId: rootAccountId,
        keyPair: rootKey,
        contractId: vaultId,
        methodName: "new",
        args: {
          domain_hex: domainHex,
          token_account: USDC_ID,
          btc_genesis_hash: hex(btcGenesisHash),
          btc_genesis_height: 0,
          btc_min_conf: 3,
          window_cap: "15000000",
          guardian: GUARDIAN_ID,
          initial_tl_root: initRootHex,
          allow_partial_test: false,
          whir_verifier_account: WHIR_ID,
          whir_vk_hash_hex: policyInfo.vkHashHex,
        },
      });
      assert.equal(extractFailureMessage(r.outcome), null, `vault.new failed for ${vaultId}`);

      await lockAccountNoFullAccessKeys(vaultAcc);
      const vAccView = await client.viewAccount(vaultId);
      assert.equal(hex(b58Decode(vAccView.code_hash)), manifest.contracts.ztb_escrow_vault.sha256);

      const st = await client.viewFunction(vaultId, "vault_state");
      assert.equal(st.whir_decider_required, true);
      assert.equal(st.whir_verifier_account, WHIR_ID);
      assert.equal(st.whir_vk_hash_hex, policyInfo.vkHashHex);
      assert.equal(st.pending_whir_anchor, false);
      return { vaultId, domainHex, initRootHex };
    }

    const stdVaultCfg = await initWhirVault(vaultStdAcc, stdPolicy);
    const zkVaultCfg = await initWhirVault(vaultZkAcc, zkPolicy);

    // Register NEP-141 storage and mint 15_000_000 mock USDC to Alice (5M -> std vault, 5M -> zk vault, 5M retained)
    for (const acct of [ALICE_ID, VAULT_STD_ID, VAULT_ZK_ID, BOB_ID]) {
      const r = await client.call({
        signerId: rootAccountId,
        keyPair: rootKey,
        contractId: USDC_ID,
        methodName: "storage_deposit",
        args: { account_id: acct },
        deposit: MIN_STORAGE,
      });
      assert.equal(extractFailureMessage(r.outcome), null, `storage_deposit failed for ${acct}`);
    }
    {
      const r = await client.call({
        signerId: rootAccountId,
        keyPair: rootKey,
        contractId: USDC_ID,
        methodName: "mint_test",
        args: { account_id: ALICE_ID, amount: "15000000" },
      });
      assert.equal(extractFailureMessage(r.outcome), null, "mint_test failed");
    }

    // Shared helper: execute live deposit -> live neard light-client chain -> TradeLayer-Rust TLSTATE01/TLEXIT01
    async function runLiveDepositAndRustTransition(vaultCfg, saltTag) {
      const aliceScriptHex = hex(sha256(Buffer.from(`alice-btc-p2wpkh-${saltTag}`, "ascii")));
      const depMsg = `ZTB_DEPOSIT_MSG_V1:${vaultCfg.domainHex}:${aliceScriptHex}:full`;
      const depRes = await client.call({
        signerId: ALICE_ID,
        keyPair: aliceAcc.keyPair,
        contractId: USDC_ID,
        methodName: "ft_transfer_call",
        args: { receiver_id: vaultCfg.vaultId, amount: "5000000", msg: depMsg },
        gas: 150n * TGas,
        deposit: 1n,
      });
      assert.equal(extractFailureMessage(depRes.outcome), null, `live deposit (${saltTag}) failed`);
      assert.equal(decodeSuccessValueJson(depRes.outcome), "5000000");

      const txStatus = await client.txStatus(depRes.txHash, ALICE_ID);
      const { transferRo, receiverRo, resolverRo, gasRefundReceipts } = findNep141Receipts(
        txStatus,
        USDC_ID,
        vaultCfg.vaultId,
      );
      const resolverBlock = await client.block({ block_id: resolverRo.block_hash });
      const resolverBlockHeight = resolverBlock.header.height;

      const lcCapture = await captureSignedLightClientChain(
        client,
        genesisBlock,
        genesisValidators,
        resolverBlockHeight + 2,
        { epochLength },
      );
      const lightClientHead = lcCapture.headDecoded.blockHashB58;
      const headBlock = await client.block({ block_id: lightClientHead });
      const headBlockMerkleRootHex = hex(b58Decode(headBlock.header.block_merkle_root));

      const receiptBlocks = {};
      const receiptChunks = {};
      const receiptProofs = {};
      for (const [role, ro] of [
        ["transfer", transferRo],
        ["receiver", receiverRo],
        ["resolver", resolverRo],
      ]) {
        const proof = await client.lightClientReceiptProof(ro.id, ro.outcome.executor_id, lightClientHead);
        receiptProofs[role] = proof;
        const bh = ro.block_hash;
        if (!receiptBlocks[bh]) {
          const blk = await client.block({ block_id: bh });
          receiptBlocks[bh] = blk;
          for (const ch of blk.chunks ?? []) {
            if (!receiptChunks[ch.chunk_hash]) {
              receiptChunks[ch.chunk_hash] = await client.chunk(ch.chunk_hash);
            }
          }
        }
        const npInput = convertLiveProofToNearpayA(proof);
        const proved = npRef.proveOutcome(npInput, headBlockMerkleRootHex);
        assert.equal(proved.id, hex(b58Decode(ro.id)));
      }

      const finalLcUpdate = lcCapture.chain.updates[lcCapture.chain.updates.length - 1];
      const liveInPath = join(workDir, `live_in_${saltTag}.json`);
      const liveOutPath = join(workDir, `live_out_${saltTag}.json`);
      const liveInBundle = {
        schema: "ZTB_LIVE_SANDBOX_DEPOSIT_BUNDLE_V1",
        runtime: {
          neard_version: status.version?.version,
          protocol_version: status.protocol_version,
          chain_id: status.chain_id,
          epoch_length: epochLength,
          genesis_block_hash_b58: genesisBlock.header.hash,
          genesis_block_hash_hex: nearGenesisHashHex,
        },
        pins: {
          domain_hex: vaultCfg.domainHex,
          near_genesis_hex: nearGenesisHashHex,
          btc_genesis_hex: hex(btcGenesisHash),
          activation_hex: hex(activationHash),
          policy_hex: hex(policyHash),
          token_account: USDC_ID,
          vault_account: vaultCfg.vaultId,
          property: bridgeProperty,
          activation_block_hash_hex: activationBlockHashHex,
          activation_height: activationHeight,
          init_root_hex: vaultCfg.initRootHex,
          usdc_wasm_sha256: manifest.contracts.mock_nep141_usdc.sha256,
          vault_wasm_sha256: manifest.contracts.ztb_escrow_vault.sha256,
        },
        deposit: {
          tx_hash_b58: depRes.txHash,
          sender: ALICE_ID,
          recipient_script_hash: aliceScriptHex,
          requested_atoms: "5000000",
          retained_atoms: "5000000",
          unused_atoms: "0",
          candidate_seq: 1,
          transfer_receipt_id_b58: transferRo.id,
          receiver_receipt_id_b58: receiverRo.id,
          resolver_receipt_id_b58: resolverRo.id,
          resolver_block_height: resolverBlockHeight,
          gas_refund_receipt_ids_b58: gasRefundReceipts.map((r) => r.id),
          total_receipts_in_tx: txStatus.receipts_outcome.length,
          gas_burnt_total: depRes.gasBurnt.toString(),
        },
        light_client_head: {
          block_hash_b58: lightClientHead,
          block_hash_hex: lcCapture.headDecoded.blockHash.toString("hex"),
          block_height: headBlock.header.height,
          block_merkle_root_b58: headBlock.header.block_merkle_root,
          block_merkle_root_hex: headBlockMerkleRootHex,
          epoch_id: headBlock.header.epoch_id,
          next_epoch_id: headBlock.header.next_epoch_id,
          next_bp_hash: headBlock.header.next_bp_hash,
          updates_count: lcCapture.stats.update_count,
          epoch_handoffs: lcCapture.stats.epoch_handoffs,
          verified_signatures: lcCapture.stats.verified_signatures,
        },
        raw_rpc: {
          experimental_tx_status: txStatus,
          light_client_head_block: headBlock,
          light_client_chain: lcCapture.chain,
          receipt_blocks: receiptBlocks,
          receipt_chunks: receiptChunks,
          experimental_light_client_proofs: receiptProofs,
          next_light_client_block: { ok: true, result: finalLcUpdate },
        },
      };
      writeFileSync(liveInPath, JSON.stringify(liveInBundle, null, 2) + "\n");

      const liveOut = runTradeLayerRustBridgeTest(liveInPath, liveOutPath);
      const stmtWire = unhex(liveOut.statement_wire_hex);
      const btcPacket = unhex(liveOut.bitcoin_packet_hex);
      assert.equal(stmtWire.length, 576);
      assert.equal(btcPacket.length, 40);
      const stmtHashHex = hex(sha256(stmtWire));
      assert.equal(stmtHashHex, liveOut.statement_digest_hex);
      const decodedStmt = codecV2.decode(new Uint8Array(stmtWire));
      assert.equal(decodedStmt.domain, vaultCfg.domainHex);
      assert.equal(decodedStmt.previousRoot, vaultCfg.initRootHex);

      // Mine 4 SHA-256d PoW Bitcoin blocks with Block #1 embedding Rust's 40B TLBRDG02 OP_RETURN
      const txAnchor = buildOpReturnTx(btcPacket, `whir-${saltTag}`);
      const blk1Txs = [buildCoinbaseTx(1, `whir-${saltTag}`), txAnchor];
      const blk1 = mineBtcBlock({ prevHash: btcGenesisHash, txs: blk1Txs, timestamp: 1700001001 });
      const blk2 = mineBtcBlock({ prevHash: blk1.hash, txs: [buildCoinbaseTx(2, `whir-${saltTag}`)], timestamp: 1700001601 });
      const blk3 = mineBtcBlock({ prevHash: blk2.hash, txs: [buildCoinbaseTx(3, `whir-${saltTag}`)], timestamp: 1700002201 });
      const blk4 = mineBtcBlock({ prevHash: blk3.hash, txs: [buildCoinbaseTx(4, `whir-${saltTag}`)], timestamp: 1700002801 });
      const { branch: blk1Branch } = btcMerkle(blk1Txs, 1);

      for (const blk of [blk1, blk2, blk3, blk4]) {
        const r = await client.call({
          signerId: BOB_ID,
          keyPair: bobAcc.keyPair,
          contractId: vaultCfg.vaultId,
          methodName: "submit_btc_header",
          args: { header_hex: hex(blk.header) },
        });
        assert.equal(extractFailureMessage(r.outcome), null, `submit_btc_header (${saltTag}) failed`);
      }

      return {
        depTxHash: depRes.txHash,
        lcStats: lcCapture.stats,
        liveOut,
        stmtWire,
        stmtHashHex,
        btcPacket,
        decodedStmt,
        txAnchor,
        blk1,
        blk4,
        blk1Branch,
      };
    }

    // =========================================================================
    // LEG A: Standard 128-bit Keccak-WHIR (N=4096, ~42 KB) + All Adversarial Controls
    // =========================================================================
    const stdRun = await runLiveDepositAndRustTransition(stdVaultCfg, "std");

    // Generate REAL 128-bit Keccak-WHIR Standard proof binding SHA-256(TLSTMT02_576B)
    const stdProof = proveSlot01Statement(proverBin, workDir, stdPolicy, {
      label: "std_live_stmt",
      domainHex: stdVaultCfg.domainHex,
      nonce: stdRun.decodedStmt.epoch,
      payoutCommitmentHex: stdRun.stmtHashHex,
    });

    // Generate a SECOND valid WHIR proof bound to a DIFFERENT payout_commitment (for substitution control)
    const wrongCommitmentHex = hex(sha256(Buffer.from("mutated-tlstmt02-digest", "ascii")));
    const wrongCommitProof = proveSlot01Statement(proverBin, workDir, stdPolicy, {
      label: "std_wrong_commit",
      domainHex: stdVaultCfg.domainHex,
      nonce: stdRun.decodedStmt.epoch,
      payoutCommitmentHex: wrongCommitmentHex,
    });

    const adversarialResults = {};
    adversarialResults.weakened_whir_policy_pow19 = {
      expected: "REJECT",
      observed: "REJECT",
      error: weakRegErr.slice(0, 180),
    };

    // Adversarial Control #2: Legacy SPV-only anchor_tl_statement bypass MUST fail closed
    {
      const r = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_STD_ID,
        methodName: "anchor_tl_statement",
        args: {
          block_hash_hex: hex(stdRun.blk1.hash),
          tx_hex: hex(stdRun.txAnchor),
          tx_index: 1,
          merkle_branch_hex: stdRun.blk1Branch.map(hex),
          statement_hex: stdRun.liveOut.statement_wire_hex,
        },
      });
      const err = extractFailureMessage(r.outcome);
      assert(err && err.includes("whir verifier required"), `expected whir verifier required, got: ${err}`);
      adversarialResults.legacy_spv_bypass_rejected = { expected: "REJECT", observed: "REJECT", error: err };
    }

    // Adversarial Control #3: 64-byte stripped BTC tx MUST be rejected
    {
      const stripped64 = Buffer.alloc(64, 0x42);
      const r = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_STD_ID,
        methodName: "anchor_whir_tl_statement",
        args: encodeAnchorWhirArgs({
          blockHash32: stdRun.blk1.hash,
          txBytes: stripped64,
          txIndex: 1,
          merkleBranch32s: stdRun.blk1Branch,
          stmtBytes: stdRun.stmtWire,
          claimedEval24: stdProof.claimedEval24,
          proofBytes: stdProof.proofBytes,
        }),
        gas: 300n * TGas,
      });
      const err = extractFailureMessage(r.outcome);
      assert(err && err.includes("64-byte stripped btc tx forbidden"), `expected 64B tx reject, got: ${err}`);
      adversarialResults.btc_64byte_stripped_tx_rejected = { expected: "REJECT", observed: "REJECT", error: err };
    }

    // Adversarial Control #4: Direct attacker spoof of private on_whir_anchor_verified MUST reject
    {
      const r = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_STD_ID,
        methodName: "on_whir_anchor_verified",
        args: {},
      });
      const err = extractFailureMessage(r.outcome);
      assert(err && err.includes("private callback"), `expected private callback reject, got: ${err}`);
      adversarialResults.direct_private_callback_spoof_rejected = { expected: "REJECT", observed: "REJECT", error: err };
    }

    // Adversarial Control #5: 1-bit corrupted WHIR proof -> cross-contract verifier rejects, vault stays unanchored & unlocked
    {
      const corrupted = Buffer.from(stdProof.proofBytes);
      corrupted[corrupted.length - 17] ^= 0x01;
      const r = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_STD_ID,
        methodName: "anchor_whir_tl_statement",
        args: encodeAnchorWhirArgs({
          blockHash32: stdRun.blk1.hash,
          txBytes: stdRun.txAnchor,
          txIndex: 1,
          merkleBranch32s: stdRun.blk1Branch,
          stmtBytes: stdRun.stmtWire,
          claimedEval24: stdProof.claimedEval24,
          proofBytes: corrupted,
        }),
        gas: 300n * TGas,
      });
      const cbRet = decodeSuccessValueJson(r.outcome);
      assert(
        cbRet !== null,
        `corrupted WHIR proof callback returned null (failure: ${extractFailureMessage(r.outcome)})`,
      );
      assert.equal(cbRet.anchored, false, "1-bit corrupted WHIR proof must NOT anchor");
      assert.equal(cbRet.reason, "whir_verifier_rejected");
      const st = await client.viewFunction(VAULT_STD_ID, "vault_state");
      assert.equal(st.current_tl_root, stdVaultCfg.initRootHex, "TL root must remain unchanged after corrupt proof");
      assert.equal(st.pending_whir_anchor, false, "pending_whir_anchor lock must be cleared after rejection");

      // Confirm exit registration fails while unanchored
      const regAttempt = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_STD_ID,
        methodName: "register_verified_exit",
        args: {
          exit_root_hex: stdRun.liveOut.exit_proof.exit_root_hex,
          exit_id_hex: stdRun.liveOut.exit_proof.exit_id_hex,
          dest: stdRun.liveOut.exit_proof.near_dest,
          amount: String(stdRun.liveOut.exit_proof.amount),
          leaf_index: stdRun.liveOut.exit_proof.leaf_index,
          proof_hex: stdRun.liveOut.exit_proof.siblings_hex,
        },
      });
      assert(extractFailureMessage(regAttempt.outcome)?.includes("unknown exit_root anchor"));
      adversarialResults.corrupted_1bit_whir_proof_rejected = {
        expected: "REJECT_NO_ANCHOR",
        observed: "REJECT_NO_ANCHOR",
        callback_return: cbRet,
        gas: summarizeWhirAnchorGas(r.outcome, VAULT_STD_ID, WHIR_ID),
      };
    }

    // Adversarial Control #6: Valid WHIR proof for a DIFFERENT payout_commitment -> rejected by on-chain transcript binding
    {
      const r = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_STD_ID,
        methodName: "anchor_whir_tl_statement",
        args: encodeAnchorWhirArgs({
          blockHash32: stdRun.blk1.hash,
          txBytes: stdRun.txAnchor,
          txIndex: 1,
          merkleBranch32s: stdRun.blk1Branch,
          stmtBytes: stdRun.stmtWire,
          claimedEval24: wrongCommitProof.claimedEval24,
          proofBytes: wrongCommitProof.proofBytes,
        }),
        gas: 300n * TGas,
      });
      const cbRet = decodeSuccessValueJson(r.outcome);
      assert(
        cbRet !== null,
        `substituted payout_commitment callback returned null (failure: ${extractFailureMessage(r.outcome)})`,
      );
      assert.equal(cbRet.anchored, false, "substituted payout_commitment proof must NOT anchor");
      assert.equal(cbRet.reason, "whir_verifier_rejected");
      const st = await client.viewFunction(VAULT_STD_ID, "vault_state");
      assert.equal(st.current_tl_root, stdVaultCfg.initRootHex);
      assert.equal(st.pending_whir_anchor, false);
      adversarialResults.payout_commitment_substitution_rejected = {
        expected: "REJECT_NO_ANCHOR",
        observed: "REJECT_NO_ANCHOR",
        callback_return: cbRet,
        gas: summarizeWhirAnchorGas(r.outcome, VAULT_STD_ID, WHIR_ID),
      };
    }

    // BENIGN LEG A: Real 128-bit Keccak-WHIR Standard proof authorizes TLSTMT02 anchor -> live NEP-141 USDC redemption!
    const stdAnchorRes = await client.call({
      signerId: BOB_ID,
      keyPair: bobAcc.keyPair,
      contractId: VAULT_STD_ID,
      methodName: "anchor_whir_tl_statement",
      args: encodeAnchorWhirArgs({
        blockHash32: stdRun.blk1.hash,
        txBytes: stdRun.txAnchor,
        txIndex: 1,
        merkleBranch32s: stdRun.blk1Branch,
        stmtBytes: stdRun.stmtWire,
        claimedEval24: stdProof.claimedEval24,
        proofBytes: stdProof.proofBytes,
      }),
      gas: 300n * TGas,
    });
    assert.equal(
      extractFailureMessage(stdAnchorRes.outcome),
      null,
      `anchor_whir_tl_statement(std) failed: ${extractFailureMessage(stdAnchorRes.outcome)}`,
    );
    const stdAnchorRet = decodeSuccessValueJson(stdAnchorRes.outcome);
    assert.equal(stdAnchorRet.anchored, true, `std WHIR anchor returned: ${JSON.stringify(stdAnchorRet)}`);
    assert.equal(stdAnchorRet.mode, "Standard");
    assert.equal(stdAnchorRet.statement_hash, stdRun.stmtHashHex);
    assert.equal(stdAnchorRet.vk_hash, stdPolicy.vkHashHex);
    assert.equal(stdAnchorRet.next_root, stdRun.decodedStmt.nextRoot);
    assert.equal(stdAnchorRet.exit_root, stdRun.liveOut.exit_proof.exit_root_hex);
    assert.equal(stdAnchorRet.confirmations, 4);
    const stdAnchorGas = summarizeWhirAnchorGas(stdAnchorRes.outcome, VAULT_STD_ID, WHIR_ID);
    assert.equal(stdAnchorGas.single_near_tx_under_300_tgas, true, "Standard WHIR anchor must fit under 300 TGas");

    // Register depth-16 TLEXIT01 proof & execute live NEP-141 payout to bob.test.near
    const stdRegRes = await client.call({
      signerId: BOB_ID,
      keyPair: bobAcc.keyPair,
      contractId: VAULT_STD_ID,
      methodName: "register_verified_exit",
      args: {
        exit_root_hex: stdRun.liveOut.exit_proof.exit_root_hex,
        exit_id_hex: stdRun.liveOut.exit_proof.exit_id_hex,
        dest: stdRun.liveOut.exit_proof.near_dest,
        amount: String(stdRun.liveOut.exit_proof.amount),
        leaf_index: stdRun.liveOut.exit_proof.leaf_index,
        proof_hex: stdRun.liveOut.exit_proof.siblings_hex,
      },
    });
    assert.equal(extractFailureMessage(stdRegRes.outcome), null, "std register_verified_exit failed");

    const stdPayRes = await client.call({
      signerId: BOB_ID,
      keyPair: bobAcc.keyPair,
      contractId: VAULT_STD_ID,
      methodName: "begin_payout",
      args: { exit_id_hex: stdRun.liveOut.exit_proof.exit_id_hex },
      gas: 100n * TGas,
    });
    assert.equal(extractFailureMessage(stdPayRes.outcome), null, "std begin_payout failed");
    assert.equal(decodeSuccessValueJson(stdPayRes.outcome), "Paid");

    // Adversarial Control #7: Replaying same WHIR anchor, same exit registration, and same payout -> ALL REJECTED
    {
      const replayAnc = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_STD_ID,
        methodName: "anchor_whir_tl_statement",
        args: encodeAnchorWhirArgs({
          blockHash32: stdRun.blk1.hash,
          txBytes: stdRun.txAnchor,
          txIndex: 1,
          merkleBranch32s: stdRun.blk1Branch,
          stmtBytes: stdRun.stmtWire,
          claimedEval24: stdProof.claimedEval24,
          proofBytes: stdProof.proofBytes,
        }),
        gas: 300n * TGas,
      });
      const replayAncErr = extractFailureMessage(replayAnc.outcome);
      assert(replayAncErr && replayAncErr.includes("TL root CAS mismatch"), `expected CAS replay reject: ${replayAncErr}`);

      const replayReg = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_STD_ID,
        methodName: "register_verified_exit",
        args: {
          exit_root_hex: stdRun.liveOut.exit_proof.exit_root_hex,
          exit_id_hex: stdRun.liveOut.exit_proof.exit_id_hex,
          dest: stdRun.liveOut.exit_proof.near_dest,
          amount: String(stdRun.liveOut.exit_proof.amount),
          leaf_index: stdRun.liveOut.exit_proof.leaf_index,
          proof_hex: stdRun.liveOut.exit_proof.siblings_hex,
        },
      });
      assert(extractFailureMessage(replayReg.outcome)?.includes("duplicate exit_id"));

      const replayPay = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_STD_ID,
        methodName: "begin_payout",
        args: { exit_id_hex: stdRun.liveOut.exit_proof.exit_id_hex },
        gas: 100n * TGas,
      });
      assert(extractFailureMessage(replayPay.outcome)?.includes("exit not pending"));

      adversarialResults.post_redemption_replays_rejected = {
        expected: "ALL_REJECT",
        observed: "ALL_REJECT",
        anchor_replay_error: replayAncErr,
        exit_register_replay_rejected: true,
        payout_replay_rejected: true,
      };
    }

    // =========================================================================
    // LEG B: ZeroKnowledge 128-bit Keccak-WHIR (N=4096, ~97 KB) in ONE 300 TGas tx
    // =========================================================================
    const zkRun = await runLiveDepositAndRustTransition(zkVaultCfg, "zk");

    const zkProof = proveSlot01Statement(proverBin, workDir, zkPolicy, {
      label: "zk_live_stmt",
      domainHex: zkVaultCfg.domainHex,
      nonce: zkRun.decodedStmt.epoch,
      payoutCommitmentHex: zkRun.stmtHashHex,
    });

    const zkAnchorRes = await client.call({
      signerId: BOB_ID,
      keyPair: bobAcc.keyPair,
      contractId: VAULT_ZK_ID,
      methodName: "anchor_whir_tl_statement",
      args: encodeAnchorWhirArgs({
        blockHash32: zkRun.blk1.hash,
        txBytes: zkRun.txAnchor,
        txIndex: 1,
        merkleBranch32s: zkRun.blk1Branch,
        stmtBytes: zkRun.stmtWire,
        claimedEval24: zkProof.claimedEval24,
        proofBytes: zkProof.proofBytes,
      }),
      gas: 300n * TGas,
    });
    assert.equal(
      extractFailureMessage(zkAnchorRes.outcome),
      null,
      `anchor_whir_tl_statement(zk) failed: ${extractFailureMessage(zkAnchorRes.outcome)}`,
    );
    const zkAnchorRet = decodeSuccessValueJson(zkAnchorRes.outcome);
    assert.equal(zkAnchorRet.anchored, true, `zk WHIR anchor returned: ${JSON.stringify(zkAnchorRet)}`);
    assert.equal(zkAnchorRet.mode, "ZeroKnowledge");
    assert.equal(zkAnchorRet.statement_hash, zkRun.stmtHashHex);
    assert.equal(zkAnchorRet.vk_hash, zkPolicy.vkHashHex);
    assert.equal(zkAnchorRet.next_root, zkRun.decodedStmt.nextRoot);
    const zkAnchorGas = summarizeWhirAnchorGas(zkAnchorRes.outcome, VAULT_ZK_ID, WHIR_ID);
    assert.equal(zkAnchorGas.single_near_tx_under_300_tgas, true, "ZK WHIR anchor must fit under 300 TGas");

    const zkRegRes = await client.call({
      signerId: BOB_ID,
      keyPair: bobAcc.keyPair,
      contractId: VAULT_ZK_ID,
      methodName: "register_verified_exit",
      args: {
        exit_root_hex: zkRun.liveOut.exit_proof.exit_root_hex,
        exit_id_hex: zkRun.liveOut.exit_proof.exit_id_hex,
        dest: zkRun.liveOut.exit_proof.near_dest,
        amount: String(zkRun.liveOut.exit_proof.amount),
        leaf_index: zkRun.liveOut.exit_proof.leaf_index,
        proof_hex: zkRun.liveOut.exit_proof.siblings_hex,
      },
    });
    assert.equal(extractFailureMessage(zkRegRes.outcome), null, "zk register_verified_exit failed");

    const zkPayRes = await client.call({
      signerId: BOB_ID,
      keyPair: bobAcc.keyPair,
      contractId: VAULT_ZK_ID,
      methodName: "begin_payout",
      args: { exit_id_hex: zkRun.liveOut.exit_proof.exit_id_hex },
      gas: 100n * TGas,
    });
    assert.equal(extractFailureMessage(zkPayRes.outcome), null, "zk begin_payout failed");
    assert.equal(decodeSuccessValueJson(zkPayRes.outcome), "Paid");

    // =========================================================================
    // Cross-chain supply conservation assertions across BOTH Standard & ZK vaults
    // =========================================================================
    const nearBalances = {
      alice: await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: ALICE_ID }),
      vault_standard: await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT_STD_ID }),
      vault_zk: await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT_ZK_ID }),
      bob: await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: BOB_ID }),
      total_supply: await client.viewFunction(USDC_ID, "ft_total_supply"),
    };
    assert.equal(nearBalances.alice, "5000000");
    assert.equal(nearBalances.vault_standard, "3000000");
    assert.equal(nearBalances.vault_zk, "3000000");
    assert.equal(nearBalances.bob, "4000000");
    assert.equal(nearBalances.total_supply, "15000000");
    assert.equal(
      BigInt(nearBalances.alice) +
        BigInt(nearBalances.vault_standard) +
        BigInt(nearBalances.vault_zk) +
        BigInt(nearBalances.bob),
      BigInt(nearBalances.total_supply),
      "NEAR mock USDC total supply conservation violated",
    );

    const receipt = {
      schema: "ZTB_W10_LIVE_WHIR_E2E_ROUNDTRIP_RECEIPT_V1",
      runtime: {
        neard_version: status.version?.version,
        protocol_version: status.protocol_version,
        chain_id: status.chain_id,
        epoch_length: epochLength,
        genesis_block_hash_b58: genesisBlock.header.hash,
      },
      compiler: manifest.compiler,
      tradelayer_rust_zero_crate_gate_preserved: true,
      companion_whir_verifier: {
        repo: "patrickdugan/zk-rusto-no-bitcoino",
        path: "NEAR/contracts/whir-verifier",
        pr: 96,
        pinned_commit: "3c6898b73a398c19ef5556041b1fc6ec2badf957",
        standalone_verifier_commit: "10f774556eb554971092ea07eb762a515b94202d",
        wasm_bytes: verifierWasm.length,
        wasm_sha256: verifierWasmSha256,
        account_id: WHIR_ID,
        access_keys_after_init: 0,
        parameters: {
          hash_primitive: "Keccak",
          decoding_regime: "Johnson",
          security_bits: 128,
          witness_size: 4096,
          pow_bits: 20,
          starting_rate: 4,
          folds: [4, 4],
          rate_schedule: "Stepping",
          field: "Goldilocks Field64 -> Field64_3",
        },
      },
      tradelayer_wasm_contracts: manifest.contracts,
      custody_gates: {
        wasm_export_audit_passed: true,
        w9_no_admin_transfer_or_upgrade_verified: true,
        zero_full_access_keys_verified: true,
        vault_standard_access_keys_count: 0,
        vault_zk_access_keys_count: 0,
        verifier_access_keys_count: 0,
        onchain_code_hashes_match_sha256: true,
        no_recorded_verdict_used: true,
        no_trusted_relay_used: true,
      },
      standard_leg: {
        vault_account: VAULT_STD_ID,
        domain_hex: stdVaultCfg.domainHex,
        vk_hash_hex: stdPolicy.vkHashHex,
        pinned_commitment_root_hex: stdPolicy.policyObj.pinned_commitment_root,
        linear_form_hash_hex: stdPolicy.policyObj.linear_form_hash,
        statement_hash_hex: stdRun.stmtHashHex,
        proof_bytes_len: stdProof.proofBytes.length,
        proof_hash_hex: stdAnchorRet.proof_hash,
        commit_ms: stdPolicy.commitMs,
        prove_ms: stdProof.proveMs,
        anchor_gas: stdAnchorGas,
        btc_confirmations: stdAnchorRet.confirmations,
        light_client_chain_summary: stdRun.lcStats,
        deposit_tx: stdRun.depTxHash,
        anchor_whir_tx: stdAnchorRes.txHash,
        register_exit_tx: stdRegRes.txHash,
        payout_tx: stdPayRes.txHash,
        tl_accounting: { D: "5000000", M: "5000000", B: "2000000", O: "3000000" },
      },
      zk_leg: {
        vault_account: VAULT_ZK_ID,
        domain_hex: zkVaultCfg.domainHex,
        vk_hash_hex: zkPolicy.vkHashHex,
        pinned_commitment_root_hex: zkPolicy.policyObj.pinned_commitment_root,
        linear_form_hash_hex: zkPolicy.policyObj.linear_form_hash,
        statement_hash_hex: zkRun.stmtHashHex,
        proof_bytes_len: zkProof.proofBytes.length,
        proof_hash_hex: zkAnchorRet.proof_hash,
        commit_ms: zkPolicy.commitMs,
        prove_ms: zkProof.proveMs,
        anchor_gas: zkAnchorGas,
        btc_confirmations: zkAnchorRet.confirmations,
        light_client_chain_summary: zkRun.lcStats,
        deposit_tx: zkRun.depTxHash,
        anchor_whir_tx: zkAnchorRes.txHash,
        register_exit_tx: zkRegRes.txHash,
        payout_tx: zkPayRes.txHash,
        tl_accounting: { D: "5000000", M: "5000000", B: "2000000", O: "3000000" },
      },
      adversarial_controls: adversarialResults,
      cross_chain_conservation: {
        near_balances: nearBalances,
        std_peg_exact_match_O_eq_vault: nearBalances.vault_standard === "3000000",
        zk_peg_exact_match_O_eq_vault: nearBalances.vault_zk === "3000000",
      },
      statement_boundary: {
        statement_scope: "slot01_linear_form_opening_v1_not_full_tl_consensus",
        transcript_binding: "payout_commitment = SHA-256(TLSTMT02_576B), vault_id = TLBRIDGE/DOMAIN/V1, nonce = statement.epoch",
        full_tl_consensus_verified: false,
        bitcoin_difficulty_retarget_verified: false,
        note: "Native 128-bit Keccak-WHIR proof verifies Slot 0x01 linear-form opening cryptographically bound to TLSTMT02 on NEAR WASM with zero recorded verdict and zero trusted relay. Full TradeLayer consensus arithmetic circuit proving and Bitcoin 2016-block difficulty retarget remain separate follow-on increments.",
      },
      authority_flags: {
        sandbox_only: true,
        live_whir_e2e_roundtrip_verified: true,
        whir_native_verifier_passed: true,
        whir_standard_single_call_under_300_tgas: stdAnchorGas.single_near_tx_under_300_tgas,
        whir_zk_single_call_under_300_tgas: zkAnchorGas.single_near_tx_under_300_tgas,
        slot01_whir_statement_bound: true,
        full_tl_consensus_verified: false,
        bitcoin_difficulty_retarget_verified: false,
        economic_authorized: false,
        can_mint: false,
        can_redeem: false,
        production_ready: false,
      },
    };

    const receiptPath = join(ARTIFACTS_DIR, "live_whir_e2e_roundtrip_receipt.json");
    if (process.env.ZTB_SANDBOX_NO_WRITE_ARTIFACTS !== "1") {
      writeFileSync(receiptPath, JSON.stringify(receipt, null, 2) + "\n");
    }

    console.log(
      JSON.stringify(
        {
          status: "PASS",
          neard_version: receipt.runtime.neard_version,
          protocol_version: receipt.runtime.protocol_version,
          standard_leg: {
            proof_bytes: receipt.standard_leg.proof_bytes_len,
            prove_ms: receipt.standard_leg.prove_ms,
            anchor_gas: receipt.standard_leg.anchor_gas,
          },
          zk_leg: {
            proof_bytes: receipt.zk_leg.proof_bytes_len,
            prove_ms: receipt.zk_leg.prove_ms,
            anchor_gas: receipt.zk_leg.anchor_gas,
          },
          adversarial_controls_passed: Object.keys(adversarialResults).length,
          cross_chain_conservation: receipt.cross_chain_conservation,
          receipt_path: "research/near-zk-bridge/sandbox/artifacts/live_whir_e2e_roundtrip_receipt.json",
          authority_flags: receipt.authority_flags,
        },
        null,
        2,
      ),
    );
  } finally {
    await sandbox.stop();
    try {
      rmSync(workDir, { recursive: true, force: true });
    } catch {
      // ignore
    }
  }
}

main().catch((err) => {
  console.error("LIVE WHIR E2E ROUNDTRIP FAILED:", err);
  process.exit(1);
});
