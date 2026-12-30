// Live NEAR sandbox end-to-end execution, adversarial security suite, and real RPC proof capture.
// Runs against genuine `neard 2.14.0` (near-sandbox) with zero external npm dependencies.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { codecFactory } from "../codec.mjs";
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
const NEAR = 10n ** 24n;
const MIN_STORAGE = 1_250_000_000_000_000_000_000n;
const TGas = 10n ** 12n;

// ---------- Helpers ----------

const dsha256 = (buf) => sha256(sha256(buf));
const hex = (b) => Buffer.from(b).toString("hex");
const unhex = (s) => Buffer.from(s, "hex");
const u32le = (n) => {
  const b = Buffer.alloc(4);
  b.writeUInt32LE(n >>> 0);
  return b;
};
const u64le = (n) => {
  const b = Buffer.alloc(8);
  b.writeBigUInt64LE(BigInt(n));
  return b;
};
const taggedHash = (tag, ...parts) =>
  sha256(Buffer.concat([Buffer.from(tag, "ascii"), Buffer.of(0), ...parts]));
const namedHash = (tag, account) => {
  const a = Buffer.from(account, "ascii");
  return taggedHash(tag, Buffer.of(a.length), a);
};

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
    Buffer.of(1, 0x51), // OP_TRUE
    u32le(0),
  ]);
}

function buildOpReturnTx(packet40, salt) {
  assert.equal(packet40.length, 40, "OP_RETURN packet must be 40 bytes");
  const prevTxid = sha256(Buffer.from(`utxo:${salt}`, "ascii"));
  const spk = Buffer.concat([Buffer.of(0x6a, 0x28), packet40]);
  return Buffer.concat([
    u32le(2), // version
    Buffer.of(1), // 1 input
    prevTxid,
    u32le(0),
    Buffer.of(0), // empty scriptSig
    u32le(0xffffffff),
    Buffer.of(1), // 1 output
    u64le(0n),
    encodeVarint(spk.length),
    spk,
    u32le(0), // locktime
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

// ---------- Exit Tree & W8 Recovery Digest (byte-identical to ztb_escrow_vault.rs) ----------

function exitLeafHash(domain32, exitId32, dest, amount) {
  return taggedHash(
    "TLBRIDGE/EXIT-LEAF/V1",
    domain32,
    exitId32,
    namedHash("TLBRIDGE/NEAR-DEST/V1", dest),
    u64le(amount),
  );
}

function exitNodeHash(left32, right32) {
  return taggedHash("TLBRIDGE/EXIT-NODE/V1", left32, right32);
}

function buildExitTree(leaves) {
  assert(leaves.length > 0, "empty exit tree");
  const levels = [leaves.map((l) => Buffer.from(l))];
  while (levels[levels.length - 1].length > 1) {
    const prev = levels[levels.length - 1];
    const next = [];
    for (let i = 0; i < prev.length; i += 2) {
      next.push(i + 1 < prev.length ? exitNodeHash(prev[i], prev[i + 1]) : prev[i]);
    }
    levels.push(next);
  }
  return {
    root: levels[levels.length - 1][0],
    proof(index) {
      const out = [];
      let idx = index;
      for (let l = 0; l < levels.length - 1; l++) {
        const sib = idx ^ 1;
        if (sib < levels[l].length) out.push(levels[l][sib]);
        idx >>= 1;
      }
      return out;
    },
  };
}

function buildRecoveryDigest(domain32, exitId32, attempt, outgoingReceiptId32, dest, amount) {
  return taggedHash(
    "TLBRIDGE/NEARPAY-OUT/V1",
    domain32,
    exitId32,
    u64le(attempt),
    outgoingReceiptId32,
    namedHash("TLBRIDGE/NEAR-DEST/V1", dest),
    u64le(amount),
    Buffer.of(1),
  );
}

// ---------- Convert live neard EXPERIMENTAL_light_client_proof -> NEARPAY01-A reference format ----------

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
  assert(transferRo, "missing transfer receipt");
  assert.equal(transferRo.outcome.executor_id, tokenId, "transfer executor must be token");

  const resolverId = transferRo.outcome.status.SuccessReceiptId;
  assert(resolverId, "transfer receipt must have SuccessReceiptId pointing to resolver");
  const resolverRo = byId.get(resolverId);
  assert(resolverRo, "missing resolver receipt");
  assert.equal(resolverRo.outcome.executor_id, tokenId, "resolver executor must be token");

  const receiverRo = transferRo.outcome.receipt_ids
    .map((id) => byId.get(id))
    .find((r) => r && r.outcome.executor_id === vaultId);
  assert(receiverRo, "missing receiver (vault ft_on_transfer) receipt");

  const coreIds = new Set([transferRo.id, receiverRo.id, resolverRo.id]);
  const gasRefundReceipts = ros.filter((r) => !coreIds.has(r.id));
  return { transferRo, receiverRo, resolverRo, gasRefundReceipts };
}

// ---------- Main Sandbox Runner ----------

async function main() {
  mkdirSync(ARTIFACTS_DIR, { recursive: true });

  // 1. Build & audit zero-Cargo WASM contracts
  const { manifest, results: buildResults } = buildContracts();
  const usdcWasm = readFileSync(buildResults.mock_nep141_usdc.wasm_path);
  const vaultWasm = readFileSync(buildResults.ztb_escrow_vault.wasm_path);

  const codec = codecFactory((b) => createHash("sha256").update(b).digest());
  const codecV2 = codecV2Factory((b) => createHash("sha256").update(b).digest());
  const npRef = nearpayReference((b) => createHash("sha256").update(b).digest());

  const checks = [];
  const gasLog = {};
  const txHashes = {};

  function recordCheck(name, category, details = {}) {
    checks.push({ id: checks.length + 1, name, category, passed: true, ...details });
  }

  // 2. Boot live neard 2.14.0 sandbox with fast 20-block epochs for real signed light-client chains
  const sandbox = await startNearSandbox({ epochLength: 20 });
  const { client, rootAccountId, rootKey, genesisValidators, epochLength } = sandbox;

  try {
    const status = await client.status();
    const genesisBlock = await client.block({ block_id: 0 });
    const nearGenesisHashHex = hex(b58Decode(genesisBlock.header.hash));

    recordCheck("sandbox_runtime_booted", "setup", {
      neard_version: status.version?.version,
      protocol_version: status.protocol_version,
      chain_id: status.chain_id,
      epoch_length: epochLength,
      genesis_block_hash_b58: genesisBlock.header.hash,
      genesis_validators_count: genesisValidators.length,
    });

    // Helper: create subaccount with initial NEAR and fresh Ed25519 key
    const keys = {};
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
      keys[accountId] = kp;
      return { accountId, keyPair: kp, txHash: res.txHash, gasBurnt: res.gasBurnt };
    }

    // 3. Create accounts & deploy contracts
    const usdcAcc = await createSubAccount("usdc", 50n * NEAR, usdcWasm);
    const guardianAcc = await createSubAccount("guardian", 10n * NEAR);
    const aliceAcc = await createSubAccount("alice", 20n * NEAR);
    const bobAcc = await createSubAccount("bob", 10n * NEAR);
    const carolAcc = await createSubAccount("carol", 10n * NEAR);
    const attackerAcc = await createSubAccount("attacker", 10n * NEAR);
    const vaultAcc = await createSubAccount("vault", 50n * NEAR, vaultWasm);
    const vault2Acc = await createSubAccount("vault2", 50n * NEAR, vaultWasm);

    const USDC_ID = usdcAcc.accountId;
    const VAULT_ID = vaultAcc.accountId;
    const VAULT2_ID = vault2Acc.accountId;
    const GUARDIAN_ID = guardianAcc.accountId;
    const ALICE_ID = aliceAcc.accountId;
    const BOB_ID = bobAcc.accountId;
    const CAROL_ID = carolAcc.accountId;
    const ATTACKER_ID = attackerAcc.accountId;

    // Initialize mock USDC token
    {
      const r = await client.call({
        signerId: rootAccountId,
        keyPair: rootKey,
        contractId: USDC_ID,
        methodName: "new",
        args: { owner_id: rootAccountId, name: "Mock Sandbox USDC", symbol: "USDC", decimals: 6 },
      });
      assert.equal(extractFailureMessage(r.outcome), null, "usdc.new failed");
      const meta = await client.viewFunction(USDC_ID, "ft_metadata");
      assert.equal(meta.decimals, 6);
      assert.equal(meta.symbol, "USDC");
      assert.equal(meta.spec, "ft-1.0.0");
      gasLog.usdc_init = r.gasBurnt.toString();
      recordCheck("usdc_deployed_and_metadata_verified", "setup", { decimals: meta.decimals, symbol: meta.symbol });
    }

    // Build canonical domain pinning BOTH WASM code hashes (Mythos C4 / W9) and exact TLBRIDGE/DOMAIN/V1 inputs
    const btcGenesisHash = taggedHash("ZTB/SANDBOX/BTC-GENESIS/V1", Buffer.from("regtest-genesis"));
    const activationHash = taggedHash("ZTB/SANDBOX/ACTIVATION/V1", Buffer.from("pilot-sandbox"));
    const policyHash = taggedHash(
      "ZTB/SANDBOX/POLICY/V1",
      unhex(manifest.contracts.mock_nep141_usdc.sha256),
      unhex(manifest.contracts.ztb_escrow_vault.sha256),
    );
    const bridgeProperty = 1;
    const activationBlockHashHex = "a0".repeat(32);
    const activationHeight = 100;

    const domainHex = codecV2.domain({
      nearGenesis: nearGenesisHashHex,
      bitcoinGenesis: hex(btcGenesisHash),
      activation: hex(activationHash),
      policy: hex(policyHash),
      token: USDC_ID,
      vault: VAULT_ID,
      property: BigInt(bridgeProperty),
    });
    assert.equal(
      domainHex,
      codec.domain({
        nearGenesis: nearGenesisHashHex,
        bitcoinGenesis: hex(btcGenesisHash),
        activation: hex(activationHash),
        policy: hex(policyHash),
        token: USDC_ID,
        vault: VAULT_ID,
        property: BigInt(bridgeProperty),
      }),
      "codec v1 and v2 domain derivations must be byte-identical",
    );
    const domain32 = unhex(domainHex);

    // Canonical TlBridgeStateEngine initial state root (matches src/zk_bridge_near.rs::TlBridgeStateEngine::new)
    const emptyAcc = taggedHash("TLBRIDGE/NULLIFIER-EMPTY/V1");
    const emptyNullifierRoot = taggedHash("TLBRIDGE/NULLIFIER-ROOT/V1", u64le(0n), emptyAcc);
    const TL0 = taggedHash(
      "TLBRIDGE/STATE-ROOT-INIT/V2",
      domain32,
      unhex(activationBlockHashHex),
      u64le(BigInt(activationHeight)),
      emptyNullifierRoot,
    );
    const initRootHex = hex(TL0);

    const domain2Hex = codecV2.domain({
      nearGenesis: nearGenesisHashHex,
      bitcoinGenesis: hex(btcGenesisHash),
      activation: hex(activationHash),
      policy: hex(policyHash),
      token: USDC_ID,
      vault: VAULT2_ID,
      property: BigInt(bridgeProperty),
    });
    const TL0_2 = taggedHash(
      "TLBRIDGE/STATE-ROOT-INIT/V2",
      unhex(domain2Hex),
      unhex(activationBlockHashHex),
      u64le(BigInt(activationHeight)),
      emptyNullifierRoot,
    );

    // Initialize vault.test.near (strict full-retain pilot profile)
    {
      const r = await client.call({
        signerId: rootAccountId,
        keyPair: rootKey,
        contractId: VAULT_ID,
        methodName: "new",
        args: {
          domain_hex: domainHex,
          token_account: USDC_ID,
          btc_genesis_hash: hex(btcGenesisHash),
          btc_genesis_height: 0,
          btc_min_conf: 3,
          window_cap: "15000000",
          guardian: GUARDIAN_ID,
          initial_tl_root: hex(TL0),
          allow_partial_test: false,
        },
      });
      assert.equal(extractFailureMessage(r.outcome), null, "vault.new failed");
      gasLog.vault_init = r.gasBurnt.toString();

      // Double-init must fail
      const r2 = await client.call({
        signerId: attackerAcc.accountId,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "new",
        args: {
          domain_hex: domainHex,
          token_account: USDC_ID,
          btc_genesis_hash: hex(btcGenesisHash),
          btc_genesis_height: 0,
          btc_min_conf: 3,
          window_cap: "15000000",
          guardian: ATTACKER_ID,
          initial_tl_root: hex(TL0),
        },
      });
      assert(extractFailureMessage(r2.outcome)?.includes("vault already initialized"), "re-init must panic");
      recordCheck("vault_init_and_reinit_rejected", "setup", { domain_hex: domainHex });
    }

    // Initialize vault2.test.near (partial-refund + pause isolation vault)
    {
      const r = await client.call({
        signerId: rootAccountId,
        keyPair: rootKey,
        contractId: VAULT2_ID,
        methodName: "new",
        args: {
          domain_hex: domain2Hex,
          token_account: USDC_ID,
          btc_genesis_hash: hex(btcGenesisHash),
          btc_genesis_height: 0,
          btc_min_conf: 3,
          window_cap: "15000000",
          guardian: GUARDIAN_ID,
          initial_tl_root: hex(TL0_2),
          allow_partial_test: true,
        },
      });
      assert.equal(extractFailureMessage(r.outcome), null, "vault2.new failed");
    }

    // 4. DELETE FullAccess keys on vault.test.near and vault2.test.near (W9 / Mythos C4)
    for (const acc of [vaultAcc, vault2Acc]) {
      const del = await client.sendTx({
        signerId: acc.accountId,
        keyPair: acc.keyPair,
        receiverId: acc.accountId,
        actions: [Actions.deleteKey(acc.keyPair.publicKeyBytes)],
      });
      assert.equal(extractFailureMessage(del.outcome), null, `DeleteKey failed on ${acc.accountId}`);
      const akList = await client.viewAccessKeyList(acc.accountId);
      const fullKeys = akList.keys.filter((k) => k.access_key?.permission === "FullAccess");
      assert.equal(akList.keys.length, 0, `${acc.accountId} must have 0 access keys`);
      assert.equal(fullKeys.length, 0, `${acc.accountId} must have 0 FullAccess keys`);
      txHashes[`delete_full_access_key_${acc.accountId}`] = del.txHash;
    }
    const vaultAccountView = await client.viewAccount(VAULT_ID);
    const usdcAccountView = await client.viewAccount(USDC_ID);
    recordCheck("vault_zero_full_access_keys_verified", "w9_custody", {
      vault_keys_remaining: 0,
      vault2_keys_remaining: 0,
      vault_code_hash_b58: vaultAccountView.code_hash,
      usdc_code_hash_b58: usdcAccountView.code_hash,
    });

    // Verify on-chain code_hash matches our audited WASM SHA-256!
    assert.equal(hex(b58Decode(vaultAccountView.code_hash)), manifest.contracts.ztb_escrow_vault.sha256);
    assert.equal(hex(b58Decode(usdcAccountView.code_hash)), manifest.contracts.mock_nep141_usdc.sha256);
    recordCheck("onchain_code_hashes_match_audited_wasm_sha256", "w9_custody");

    // 5. Storage registration (leave carol unregistered for payout-failure retry test!) + mint test USDC
    for (const acct of [ALICE_ID, BOB_ID, VAULT_ID, VAULT2_ID, ATTACKER_ID]) {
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
    assert.equal(await client.viewFunction(USDC_ID, "storage_balance_of", { account_id: CAROL_ID }), null);

    {
      const r = await client.call({
        signerId: rootAccountId,
        keyPair: rootKey,
        contractId: USDC_ID,
        methodName: "mint_test",
        args: { account_id: ALICE_ID, amount: "25000000" },
      });
      assert.equal(extractFailureMessage(r.outcome), null, "mint_test failed");
      assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: ALICE_ID }), "25000000");
      assert.equal(await client.viewFunction(USDC_ID, "ft_total_supply"), "25000000");
      recordCheck("mock_usdc_minted_and_storage_registered", "setup", { alice_initial_balance: "25000000" });
    }

    // 6. LIVE FULL-RETAIN DEPOSIT (5.000000 USDC) + FULL RPC LIGHT-CLIENT PROOF CAPTURE
    const aliceScriptHex = hex(sha256(Buffer.from("alice-btc-p2wpkh-script", "ascii")));
    const depMsg1 = `ZTB_DEPOSIT_MSG_V1:${domainHex}:${aliceScriptHex}:full`;
    const dep1 = await client.call({
      signerId: ALICE_ID,
      keyPair: aliceAcc.keyPair,
      contractId: USDC_ID,
      methodName: "ft_transfer_call",
      args: { receiver_id: VAULT_ID, amount: "5000000", msg: depMsg1 },
      gas: 150n * TGas,
      deposit: 1n,
    });
    assert.equal(extractFailureMessage(dep1.outcome), null, "live deposit 1 failed");
    assert.equal(decodeSuccessValueJson(dep1.outcome), "5000000", "ft_transfer_call must return used=5000000");
    assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT_ID }), "5000000");
    assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: ALICE_ID }), "20000000");

    const cand1 = await client.viewFunction(VAULT_ID, "get_candidate", { seq: 1 });
    assert.equal(cand1.seq, 1);
    assert.equal(cand1.sender, ALICE_ID);
    assert.equal(cand1.script_hash, aliceScriptHex);
    assert.equal(cand1.requested, "5000000");
    assert.equal(cand1.retain, "5000000");
    assert.equal(cand1.unused, "0");

    txHashes.live_deposit_full_retain = dep1.txHash;
    gasLog.live_deposit_full_retain = dep1.gasBurnt.toString();

    // Capture full EXPERIMENTAL_tx_status
    const txStatus1 = await client.txStatus(dep1.txHash, ALICE_ID);
    const { transferRo, receiverRo, resolverRo, gasRefundReceipts } = findNep141Receipts(
      txStatus1,
      USDC_ID,
      VAULT_ID,
    );
    assert.equal(transferRo.outcome.executor_id, USDC_ID);
    assert.equal(receiverRo.outcome.executor_id, VAULT_ID);
    assert.equal(resolverRo.outcome.executor_id, USDC_ID);
    assert.equal(transferRo.outcome.status.SuccessReceiptId, resolverRo.id);
    assert(transferRo.outcome.receipt_ids.includes(receiverRo.id));
    assert(transferRo.outcome.receipt_ids.includes(resolverRo.id));
    assert.equal(
      receiverRo.outcome.logs[0],
      `ZTB_DEPOSIT_V1:${domainHex}:1:${ALICE_ID}:${aliceScriptHex}:5000000:0`,
    );
    assert.equal(resolverRo.outcome.logs.length, 0, "full retain resolver must emit zero refund logs");

    // Walk real signed neard 2.14.0 next_light_client_block chain from genesis to height >= resolver_height + 2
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
    assert.equal(headBlock.header.hash, lightClientHead, "RPC headBlock hash must match signed LCB");
    assert.equal(
      headBlock.header.block_merkle_root,
      lcCapture.headDecoded.blockMerkleRoot,
      "RPC headBlock block_merkle_root must match signed LCB",
    );
    assert(
      headBlock.header.height >= resolverBlockHeight + 2,
      `signed LCB height ${headBlock.header.height} must be >= resolver height + 2 (${resolverBlockHeight + 2})`,
    );
    const headBlockMerkleRootHex = hex(b58Decode(headBlock.header.block_merkle_root));

    recordCheck("live_signed_light_client_chain_verified", "light_client", {
      resolver_block_height: resolverBlockHeight,
      final_head_height: headBlock.header.height,
      final_head_hash_b58: lightClientHead,
      updates_count: lcCapture.stats.update_count,
      epoch_handoffs: lcCapture.stats.epoch_handoffs,
      verified_signatures: lcCapture.stats.verified_signatures,
    });

    // Capture block + chunk + EXPERIMENTAL_light_client_proof for all 3 receipts against the EXACT signed LCB head
    const receiptBlocks = {};
    const receiptChunks = {};
    const receiptProofs = {};
    const nearpayAVerified = {};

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

      // LIVE CRYPTOGRAPHIC CHECK: verify raw neard 2.14.0 light_client_proof via NEARPAY01-A reference!
      const npInput = convertLiveProofToNearpayA(proof);
      const proved = npRef.proveOutcome(npInput, headBlockMerkleRootHex);
      assert.equal(proved.id, hex(b58Decode(ro.id)));
      assert.equal(proved.executor, ro.outcome.executor_id);
      nearpayAVerified[role] = {
        receipt_id_b58: ro.id,
        receipt_id_hex: proved.id,
        executor: proved.executor,
        outcome_path_len: npInput.outcomePath.length,
        shard_path_len: npInput.shardPath.length,
        block_path_len: npInput.blockPath.length,
        nearpay01_a_prove_outcome_passed: true,
      };
    }

    const finalLcUpdate = lcCapture.chain.updates[lcCapture.chain.updates.length - 1];
    const nextLightClientBlockCapture = { ok: true, result: finalLcUpdate };

    const liveDepositBundle = {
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
        domain_hex: domainHex,
        near_genesis_hex: nearGenesisHashHex,
        btc_genesis_hex: hex(btcGenesisHash),
        activation_hex: hex(activationHash),
        policy_hex: hex(policyHash),
        token_account: USDC_ID,
        vault_account: VAULT_ID,
        property: bridgeProperty,
        activation_block_hash_hex: activationBlockHashHex,
        activation_height: activationHeight,
        init_root_hex: initRootHex,
        usdc_wasm_sha256: manifest.contracts.mock_nep141_usdc.sha256,
        vault_wasm_sha256: manifest.contracts.ztb_escrow_vault.sha256,
      },
      deposit: {
        tx_hash_b58: dep1.txHash,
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
        total_receipts_in_tx: txStatus1.receipts_outcome.length,
        gas_burnt_total: dep1.gasBurnt.toString(),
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
      nearpay01_a_live_verification: nearpayAVerified,
      raw_rpc: {
        experimental_tx_status: txStatus1,
        light_client_head_block: headBlock,
        light_client_chain: lcCapture.chain,
        receipt_blocks: receiptBlocks,
        receipt_chunks: receiptChunks,
        experimental_light_client_proofs: receiptProofs,
        next_light_client_block: nextLightClientBlockCapture,
      },
      authority_flags: {
        sandbox_only: true,
        live_light_client_outcome_proof_verified: true,
        live_sandbox_light_client_chain_verified: true,
        native_near_finality_verified: false,
        nova_verified: false,
        economic_authorized: false,
        can_mint: false,
        production_ready: false,
      },
    };

    const depositBundlePath = join(ARTIFACTS_DIR, "live_deposit_bundle.json");
    writeFileSync(depositBundlePath, JSON.stringify(liveDepositBundle, null, 2) + "\n");

    recordCheck("live_full_retain_deposit_and_nearpay01_proofs_verified", "deposit", {
      tx_hash: dep1.txHash,
      transfer_receipt: transferRo.id,
      receiver_receipt: receiverRo.id,
      resolver_receipt: resolverRo.id,
      gas_burnt: dep1.gasBurnt.toString(),
    });

    // 7. LIVE PARTIAL-REFUND DEPOSIT on vault2.test.near (requested 4M, retained 3M, refunded 1M)
    {
      const msgPartial = `ZTB_DEPOSIT_MSG_V1:${domain2Hex}:${aliceScriptHex}:partial:3000000`;
      const preAlice = BigInt(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: ALICE_ID }));
      const depPartial = await client.call({
        signerId: ALICE_ID,
        keyPair: aliceAcc.keyPair,
        contractId: USDC_ID,
        methodName: "ft_transfer_call",
        args: { receiver_id: VAULT2_ID, amount: "4000000", msg: msgPartial },
        gas: 150n * TGas,
        deposit: 1n,
      });
      assert.equal(extractFailureMessage(depPartial.outcome), null, "partial refund deposit failed");
      assert.equal(decodeSuccessValueJson(depPartial.outcome), "3000000");
      const postAlice = BigInt(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: ALICE_ID }));
      const postV2 = BigInt(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT2_ID }));
      assert.equal(preAlice - postAlice, 3_000_000n, "alice net debit must be 3M");
      assert.equal(postV2, 3_000_000n, "vault2 balance must be 3M");

      const { transferRo: tRo, receiverRo: vRo, resolverRo: rRo } = findNep141Receipts(
        depPartial.outcome,
        USDC_ID,
        VAULT2_ID,
      );
      assert.equal(
        vRo.outcome.logs[0],
        `ZTB_DEPOSIT_V1:${domain2Hex}:1:${ALICE_ID}:${aliceScriptHex}:4000000:1000000`,
      );
      const expectedRefundLog =
        'EVENT_JSON:{"standard":"nep141","version":"1.0.0","event":"ft_transfer","data":[{"old_owner_id":"' +
        VAULT2_ID +
        '","new_owner_id":"' +
        ALICE_ID +
        '","amount":"1000000","memo":"refund"}]}';
      assert.equal(rRo.outcome.logs[0], expectedRefundLog, "resolver must emit exact NEP-141 refund EVENT_JSON");

      // Also cross-check partial-refund live proofs via NEARPAY01-A
      const head2 = await client.waitBlocks(3);
      const head2Root = hex(b58Decode(head2.header.block_merkle_root));
      for (const ro of [tRo, vRo, rRo]) {
        const p = await client.lightClientReceiptProof(ro.id, ro.outcome.executor_id, head2.header.hash);
        const proved = npRef.proveOutcome(convertLiveProofToNearpayA(p), head2Root);
        assert.equal(proved.id, hex(b58Decode(ro.id)));
      }
      txHashes.live_deposit_partial_refund = depPartial.txHash;
      gasLog.live_deposit_partial_refund = depPartial.gasBurnt.toString();
      recordCheck("live_partial_refund_deposit_and_refund_event_verified", "deposit", {
        tx_hash: depPartial.txHash,
        requested: "4000000",
        retained: "3000000",
        refunded: "1000000",
        gas_burnt: depPartial.gasBurnt.toString(),
      });
    }

    // 8. ADVERSARIAL DEPOSIT CONTROLS LIVE ON NEAR-SANDBOX
    // Adv-D1: Full refund on malformed memo -> 0 retained, 100% refunded, no candidate created
    {
      const preSeq = (await client.viewFunction(VAULT_ID, "vault_state")).candidate_seq;
      const preVault = await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT_ID });
      const r = await client.call({
        signerId: ALICE_ID,
        keyPair: aliceAcc.keyPair,
        contractId: USDC_ID,
        methodName: "ft_transfer_call",
        args: { receiver_id: VAULT_ID, amount: "1000000", msg: "MALFORMED_GARBAGE" },
        gas: 150n * TGas,
        deposit: 1n,
      });
      assert.equal(decodeSuccessValueJson(r.outcome), "0");
      assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT_ID }), preVault);
      assert.equal((await client.viewFunction(VAULT_ID, "vault_state")).candidate_seq, preSeq);
      recordCheck("adv_deposit_malformed_memo_full_refund", "adversarial_deposit", { tx_hash: r.txHash });
    }

    // Adv-D2: Full refund on wrong domain -> 0 retained, 100% refunded
    {
      const wrongDomain = hex(sha256(Buffer.from("wrong-domain", "ascii")));
      const preSeq = (await client.viewFunction(VAULT_ID, "vault_state")).candidate_seq;
      const r = await client.call({
        signerId: ALICE_ID,
        keyPair: aliceAcc.keyPair,
        contractId: USDC_ID,
        methodName: "ft_transfer_call",
        args: { receiver_id: VAULT_ID, amount: "1000000", msg: `ZTB_DEPOSIT_MSG_V1:${wrongDomain}:${aliceScriptHex}:full` },
        gas: 150n * TGas,
        deposit: 1n,
      });
      assert.equal(decodeSuccessValueJson(r.outcome), "0");
      assert.equal((await client.viewFunction(VAULT_ID, "vault_state")).candidate_seq, preSeq);
      recordCheck("adv_deposit_wrong_domain_full_refund", "adversarial_deposit", { tx_hash: r.txHash });
    }

    // Adv-D3: Full refund when over window cap (cap=15M, used=5M, send=11M)
    {
      const preSeq = (await client.viewFunction(VAULT_ID, "vault_state")).candidate_seq;
      const r = await client.call({
        signerId: ALICE_ID,
        keyPair: aliceAcc.keyPair,
        contractId: USDC_ID,
        methodName: "ft_transfer_call",
        args: { receiver_id: VAULT_ID, amount: "11000000", msg: depMsg1 },
        gas: 150n * TGas,
        deposit: 1n,
      });
      assert.equal(decodeSuccessValueJson(r.outcome), "0");
      assert.equal((await client.viewFunction(VAULT_ID, "vault_state")).candidate_seq, preSeq);
      recordCheck("adv_deposit_over_window_cap_full_refund", "adversarial_deposit", { tx_hash: r.txHash });
    }

    // Adv-D3b: Partial mode refused on strict full-retain vault.test.near
    {
      const preSeq = (await client.viewFunction(VAULT_ID, "vault_state")).candidate_seq;
      const r = await client.call({
        signerId: ALICE_ID,
        keyPair: aliceAcc.keyPair,
        contractId: USDC_ID,
        methodName: "ft_transfer_call",
        args: {
          receiver_id: VAULT_ID,
          amount: "2000000",
          msg: `ZTB_DEPOSIT_MSG_V1:${domainHex}:${aliceScriptHex}:partial:1000000`,
        },
        gas: 150n * TGas,
        deposit: 1n,
      });
      assert.equal(decodeSuccessValueJson(r.outcome), "0");
      assert.equal((await client.viewFunction(VAULT_ID, "vault_state")).candidate_seq, preSeq);
      recordCheck("adv_deposit_partial_rejected_on_strict_vault", "adversarial_deposit", { tx_hash: r.txHash });
    }

    // Adv-D4: Wrong token calling vault.ft_on_transfer directly (attacker.test.near) -> PANIC!
    {
      const r = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "ft_on_transfer",
        args: { sender_id: ATTACKER_ID, amount: "1000000", msg: depMsg1 },
      });
      const fail = extractFailureMessage(r.outcome);
      assert(fail && fail.includes("unauthorized token predecessor"), `expected token predecessor panic, got ${fail}`);
      recordCheck("adv_deposit_wrong_token_predecessor_panics", "adversarial_deposit", { tx_hash: r.txHash });
    }

    // Adv-D5: Private callback spoofs (attacker calling vault.on_payout_complete and usdc.ft_resolve_transfer) -> PANIC!
    {
      const fakeId = hex(sha256(Buffer.from("fake-exit", "ascii")));
      const r1 = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "on_payout_complete",
        args: { exit_id_hex: fakeId, attempt: 1 },
      });
      const fail1 = extractFailureMessage(r1.outcome);
      assert(fail1 && fail1.includes("private callback"), `expected vault callback panic, got ${fail1}`);

      const r2 = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: USDC_ID,
        methodName: "ft_resolve_transfer",
        args: { sender_id: ATTACKER_ID, receiver_id: VAULT_ID, amount: "1000000" },
      });
      const fail2 = extractFailureMessage(r2.outcome);
      assert(fail2 && fail2.includes("private callback"), `expected usdc callback panic, got ${fail2}`);
      recordCheck("adv_private_callback_spoofs_panic", "adversarial_deposit", {
        vault_cb_tx: r1.txHash,
        usdc_cb_tx: r2.txHash,
      });
    }

    // Adv-D6: Non-guardian pause fails; guardian pause succeeds; paused vault rejects new deposit (100% refund)
    {
      const rBad = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT2_ID,
        methodName: "pause",
        args: {},
      });
      assert(extractFailureMessage(rBad.outcome)?.includes("only guardian may pause"));

      const rPause = await client.call({
        signerId: GUARDIAN_ID,
        keyPair: guardianAcc.keyPair,
        contractId: VAULT2_ID,
        methodName: "pause",
        args: {},
      });
      assert.equal(extractFailureMessage(rPause.outcome), null, "guardian pause failed");
      assert.equal((await client.viewFunction(VAULT2_ID, "vault_state")).paused, true);

      const preSeq = (await client.viewFunction(VAULT2_ID, "vault_state")).candidate_seq;
      const rDep = await client.call({
        signerId: ALICE_ID,
        keyPair: aliceAcc.keyPair,
        contractId: USDC_ID,
        methodName: "ft_transfer_call",
        args: {
          receiver_id: VAULT2_ID,
          amount: "1000000",
          msg: `ZTB_DEPOSIT_MSG_V1:${domain2Hex}:${aliceScriptHex}:full`,
        },
        gas: 150n * TGas,
        deposit: 1n,
      });
      assert.equal(decodeSuccessValueJson(rDep.outcome), "0", "paused vault must refund 100%");
      assert.equal((await client.viewFunction(VAULT2_ID, "vault_state")).candidate_seq, preSeq);
      recordCheck("adv_paused_vault_rejects_deposit_and_non_guardian_blocked", "adversarial_deposit", {
        pause_tx: rPause.txHash,
        rejected_deposit_tx: rDep.txHash,
      });
    }

    // Top up vault.test.near with a 2nd valid 5M USDC deposit (total 10M USDC held by vault.test.near)
    {
      const r = await client.call({
        signerId: ALICE_ID,
        keyPair: aliceAcc.keyPair,
        contractId: USDC_ID,
        methodName: "ft_transfer_call",
        args: { receiver_id: VAULT_ID, amount: "5000000", msg: depMsg1 },
        gas: 150n * TGas,
        deposit: 1n,
      });
      assert.equal(decodeSuccessValueJson(r.outcome), "5000000");
      assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT_ID }), "10000000");
      assert.equal((await client.viewFunction(VAULT_ID, "vault_state")).candidate_seq, 2);
    }

    // 9. LIVE BITCOIN SPV + TLEXIT01 REDEMPTION ON NEAR-SANDBOX
    const exitBobId = sha256(Buffer.from("exit-bob-1", "ascii"));
    const exitCarolId = sha256(Buffer.from("exit-carol-2", "ascii"));
    const exitW8Id = sha256(Buffer.from("exit-bob-w8-3", "ascii"));

    const exitLeaves1 = [
      exitLeafHash(domain32, exitBobId, BOB_ID, 2_000_000n),
      exitLeafHash(domain32, exitCarolId, CAROL_ID, 1_500_000n),
      exitLeafHash(domain32, exitW8Id, BOB_ID, 1_000_000n),
    ];
    const exitTree1 = buildExitTree(exitLeaves1);
    const TL1 = taggedHash("TLBRIDGE/TLROOT/V1", Buffer.from("after-exits-1"));

    const stmt1 = {
      domain: domainHex,
      program: hex(sha256(Buffer.from("program-v1", "ascii"))),
      key: hex(sha256(Buffer.from("vk-v1", "ascii"))),
      previousRoot: hex(TL0),
      nextRoot: hex(TL1),
      parentBlock: hex(btcGenesisHash),
      tipBlock: hex(sha256(Buffer.from("btc-tip-1", "ascii"))),
      nearFinalBlock: nearGenesisHashHex,
      depositRoot: hex(sha256(Buffer.from("dep-root-1", "ascii"))),
      exitRoot: hex(exitTree1.root),
      epoch: 1n,
      firstHeight: 1n,
      lastHeight: 10n,
      depositCount: 2n,
      exitCount: 3n,
      deposited: 10_000_000n,
      minted: 10_000_000n,
      burned: 4_500_000n,
    };
    const stmt1Bytes = Buffer.from(codec.encode(stmt1));
    assert.equal(stmt1Bytes.length, 392);
    const packet1 = Buffer.from(codec.packet(stmt1));
    assert.equal(packet1.length, 40);

    // Mine real SHA-256d PoW Bitcoin blocks 1..4 (anchor tx at index 1 in Block #1)
    const txAnchor1 = buildOpReturnTx(packet1, "stmt1");
    const blk1Txs = [buildCoinbaseTx(1, "main"), txAnchor1];
    const blk1 = mineBtcBlock({ prevHash: btcGenesisHash, txs: blk1Txs, timestamp: 1700000001 });
    const blk2 = mineBtcBlock({ prevHash: blk1.hash, txs: [buildCoinbaseTx(2, "main")], timestamp: 1700000601 });
    const blk3 = mineBtcBlock({ prevHash: blk2.hash, txs: [buildCoinbaseTx(3, "main")], timestamp: 1700001201 });
    const blk4 = mineBtcBlock({ prevHash: blk3.hash, txs: [buildCoinbaseTx(4, "main")], timestamp: 1700001801 });
    const { branch: blk1Branch } = btcMerkle(blk1Txs, 1);

    // Submit Block #1 and Block #2 (only 2 conf < btc_min_conf=3)
    for (const b of [blk1, blk2]) {
      const r = await client.call({
        signerId: ALICE_ID,
        keyPair: aliceAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "submit_btc_header",
        args: { header_hex: hex(b.header) },
      });
      assert.equal(extractFailureMessage(r.outcome), null, "submit_btc_header failed");
    }

    // Adv-E1: Insufficient BTC confirmations (2 < 3) -> REJECT!
    {
      const r = await client.call({
        signerId: ALICE_ID,
        keyPair: aliceAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "anchor_tl_statement",
        args: {
          block_hash_hex: hex(blk1.hash),
          tx_hex: hex(txAnchor1),
          tx_index: 1,
          merkle_branch_hex: blk1Branch.map(hex),
          statement_hex: hex(stmt1Bytes),
        },
      });
      assert(extractFailureMessage(r.outcome)?.includes("insufficient btc confirmations"));
      recordCheck("adv_exit_insufficient_btc_confirmations_rejected", "adversarial_exit", { tx_hash: r.txHash });
    }

    // Submit Block #3 and Block #4 (now Block #1 has 4 conf >= 3)
    let hdrGas = 0n;
    for (const b of [blk3, blk4]) {
      const r = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "submit_btc_header",
        args: { header_hex: hex(b.header) },
      });
      assert.equal(extractFailureMessage(r.outcome), null, "submit_btc_header 3/4 failed");
      hdrGas = r.gasBurnt;
    }
    gasLog.submit_btc_header = hdrGas.toString();

    // Anchor TLSTMT01 statement (4 confirmations)
    {
      const r = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "anchor_tl_statement",
        args: {
          block_hash_hex: hex(blk1.hash),
          tx_hex: hex(txAnchor1),
          tx_index: 1,
          merkle_branch_hex: blk1Branch.map(hex),
          statement_hex: hex(stmt1Bytes),
        },
      });
      assert.equal(extractFailureMessage(r.outcome), null, `anchor_tl_statement failed: ${extractFailureMessage(r.outcome)}`);
      const ret = decodeSuccessValueJson(r.outcome);
      assert.equal(ret.next_root, hex(TL1));
      assert.equal(ret.confirmations, 4);
      txHashes.anchor_tl_statement_1 = r.txHash;
      gasLog.anchor_tl_statement = r.gasBurnt.toString();
      recordCheck("live_btc_spv_and_tlstmt01_anchored", "exit", {
        tx_hash: r.txHash,
        btc_anchor_block: hex(blk1.hash),
        confirmations: ret.confirmations,
        gas_burnt: r.gasBurnt.toString(),
      });

      // CAS replay must fail
      const rReplay = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "anchor_tl_statement",
        args: {
          block_hash_hex: hex(blk1.hash),
          tx_hex: hex(txAnchor1),
          tx_index: 1,
          merkle_branch_hex: blk1Branch.map(hex),
          statement_hex: hex(stmt1Bytes),
        },
      });
      assert(extractFailureMessage(rReplay.outcome)?.includes("TL root CAS mismatch"));
      recordCheck("adv_anchor_cas_replay_rejected", "adversarial_exit", { tx_hash: rReplay.txHash });
    }

    // Adv-E3: Wrong exit destination & tampered Merkle proof -> REJECT!
    {
      const proofBob = exitTree1.proof(0).map(hex);
      const rBadDest = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "register_verified_exit",
        args: {
          exit_root_hex: hex(exitTree1.root),
          exit_id_hex: hex(exitBobId),
          dest: ATTACKER_ID,
          amount: "2000000",
          leaf_index: 0,
          proof_hex: proofBob,
        },
      });
      assert(extractFailureMessage(rBadDest.outcome)?.includes("invalid exit merkle proof"));

      const badProof = [...proofBob];
      badProof[0] = hex(sha256(Buffer.from("tampered-sibling", "ascii")));
      const rBadProof = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "register_verified_exit",
        args: {
          exit_root_hex: hex(exitTree1.root),
          exit_id_hex: hex(exitBobId),
          dest: BOB_ID,
          amount: "2000000",
          leaf_index: 0,
          proof_hex: badProof,
        },
      });
      assert(extractFailureMessage(rBadProof.outcome)?.includes("invalid exit merkle proof"));
      recordCheck("adv_exit_wrong_dest_and_tampered_merkle_rejected", "adversarial_exit", {
        bad_dest_tx: rBadDest.txHash,
        bad_proof_tx: rBadProof.txHash,
      });
    }

    // Register & execute Bob's verified exit (2.000000 USDC)
    {
      const rReg = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "register_verified_exit",
        args: {
          exit_root_hex: hex(exitTree1.root),
          exit_id_hex: hex(exitBobId),
          dest: BOB_ID,
          amount: "2000000",
          leaf_index: 0,
          proof_hex: exitTree1.proof(0).map(hex),
        },
      });
      assert.equal(extractFailureMessage(rReg.outcome), null, "register bob exit failed");
      gasLog.register_verified_exit = rReg.gasBurnt.toString();

      // Adv-E2a: Double exit registration -> REJECT!
      const rDup = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "register_verified_exit",
        args: {
          exit_root_hex: hex(exitTree1.root),
          exit_id_hex: hex(exitBobId),
          dest: BOB_ID,
          amount: "2000000",
          leaf_index: 0,
          proof_hex: exitTree1.proof(0).map(hex),
        },
      });
      assert(extractFailureMessage(rDup.outcome)?.includes("duplicate exit_id"));

      // Live payout: vault.begin_payout -> usdc.ft_transfer(bob, 2M) -> vault.on_payout_complete
      const rPay = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "begin_payout",
        args: { exit_id_hex: hex(exitBobId) },
        gas: 100n * TGas,
      });
      assert.equal(extractFailureMessage(rPay.outcome), null, `bob begin_payout failed: ${extractFailureMessage(rPay.outcome)}`);
      assert.equal(decodeSuccessValueJson(rPay.outcome), "Paid");
      assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: BOB_ID }), "2000000");
      assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT_ID }), "8000000");
      const bobExit = await client.viewFunction(VAULT_ID, "get_exit", { exit_id_hex: hex(exitBobId) });
      assert.equal(bobExit.status, "Paid");
      assert.equal(bobExit.attempt, 1);

      // Adv-E2b: Double payout -> REJECT!
      const rPay2 = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "begin_payout",
        args: { exit_id_hex: hex(exitBobId) },
        gas: 100n * TGas,
      });
      assert(extractFailureMessage(rPay2.outcome)?.includes("exit not pending"));

      txHashes.live_exit_payout_bob = rPay.txHash;
      gasLog.live_exit_payout = rPay.gasBurnt.toString();
      recordCheck("live_exit_payout_to_bob_and_double_exit_rejected", "exit", {
        tx_hash: rPay.txHash,
        bob_usdc_after: "2000000",
        vault_usdc_after: "8000000",
        gas_burnt: rPay.gasBurnt.toString(),
      });
    }

    // Adv-E4: Unregistered recipient (carol.test.near) fails ft_transfer -> InFlight -> Pending -> register -> retry succeeds!
    {
      const rReg = await client.call({
        signerId: CAROL_ID,
        keyPair: carolAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "register_verified_exit",
        args: {
          exit_root_hex: hex(exitTree1.root),
          exit_id_hex: hex(exitCarolId),
          dest: CAROL_ID,
          amount: "1500000",
          leaf_index: 1,
          proof_hex: exitTree1.proof(1).map(hex),
        },
      });
      assert.equal(extractFailureMessage(rReg.outcome), null, "register carol exit failed");

      // Attempt 1: carol unregistered -> usdc.ft_transfer panics -> on_payout_complete cleanly rolls back to Pending!
      const rFail = await client.call({
        signerId: CAROL_ID,
        keyPair: carolAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "begin_payout",
        args: { exit_id_hex: hex(exitCarolId) },
        gas: 100n * TGas,
      });
      assert.equal(decodeSuccessValueJson(rFail.outcome), "Pending", "callback must return Pending on failed transfer");
      const carolExit1 = await client.viewFunction(VAULT_ID, "get_exit", { exit_id_hex: hex(exitCarolId) });
      assert.equal(carolExit1.status, "Pending");
      assert.equal(carolExit1.attempt, 1);
      assert.equal((await client.viewFunction(VAULT_ID, "vault_state")).reserved, "0");
      assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: CAROL_ID }), "0");
      assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT_ID }), "8000000");

      // Register carol storage, then retry payout -> SUCCEEDS on attempt 2!
      const rStore = await client.call({
        signerId: CAROL_ID,
        keyPair: carolAcc.keyPair,
        contractId: USDC_ID,
        methodName: "storage_deposit",
        args: { account_id: CAROL_ID },
        deposit: MIN_STORAGE,
      });
      assert.equal(extractFailureMessage(rStore.outcome), null);

      const rRetry = await client.call({
        signerId: CAROL_ID,
        keyPair: carolAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "begin_payout",
        args: { exit_id_hex: hex(exitCarolId) },
        gas: 100n * TGas,
      });
      assert.equal(extractFailureMessage(rRetry.outcome), null);
      assert.equal(decodeSuccessValueJson(rRetry.outcome), "Paid");
      const carolExit2 = await client.viewFunction(VAULT_ID, "get_exit", { exit_id_hex: hex(exitCarolId) });
      assert.equal(carolExit2.status, "Paid");
      assert.equal(carolExit2.attempt, 2);
      assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: CAROL_ID }), "1500000");
      assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT_ID }), "6500000");

      txHashes.exit_fail_and_retry_carol = { failed_tx: rFail.txHash, retry_tx: rRetry.txHash };
      recordCheck("adv_exit_unregistered_fail_rollback_then_retry_succeeds", "adversarial_exit", {
        attempt1_tx: rFail.txHash,
        attempt2_tx: rRetry.txHash,
        carol_usdc_after: "1500000",
      });
    }

    // Adv-E6: W8 recover_payout_from_receipt (real NEAR VM callback OOG after successful ft_transfer) + double recovery reject
    {
      const rReg = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "register_verified_exit",
        args: {
          exit_root_hex: hex(exitTree1.root),
          exit_id_hex: hex(exitW8Id),
          dest: BOB_ID,
          amount: "1000000",
          leaf_index: 2,
          proof_hex: exitTree1.proof(2).map(hex),
        },
      });
      assert.equal(extractFailureMessage(rReg.outcome), null, "register w8 exit failed");

      // Tight gas (24.2 TGas): begin_payout (~2.3T) + usdc.ft_transfer (20T -> SUCCEEDS!) + on_payout_complete (~0.45T < ~1.05T -> OOG!)
      const rOog = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "begin_payout",
        args: { exit_id_hex: hex(exitW8Id) },
        gas: 24_200_000_000_000n,
      });

      const cbOogFail = extractFailureMessage(rOog.outcome);
      assert(
        cbOogFail && cbOogFail.includes("Exceeded the prepaid gas"),
        `expected callback OOG failure, got: ${cbOogFail}`,
      );

      // Verify Bob REALLY received the 1M USDC on-chain, while callback REALLY failed with OOG and exit stayed InFlight!
      assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: BOB_ID }), "3000000");
      assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT_ID }), "5500000");
      const w8InFlight = await client.viewFunction(VAULT_ID, "get_exit", { exit_id_hex: hex(exitW8Id) });
      assert.equal(w8InFlight.status, "InFlight", "callback OOG must leave exit stuck InFlight");
      assert.equal(w8InFlight.attempt, 1);
      assert.equal((await client.viewFunction(VAULT_ID, "vault_state")).reserved, "1000000");

      // Verify NO timeout resend is possible while InFlight!
      const rNoResend = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "begin_payout",
        args: { exit_id_hex: hex(exitW8Id) },
        gas: 100n * TGas,
      });
      assert(extractFailureMessage(rNoResend.outcome)?.includes("exit not pending"));

      // Extract real outgoing usdc.ft_transfer receipt ID from live tx receipts
      const ftReceipt = rOog.outcome.receipts_outcome.find(
        (ro) => ro.outcome.executor_id === USDC_ID && ro.outcome.status.SuccessValue !== undefined,
      );
      assert(ftReceipt, "expected successful outgoing usdc.ft_transfer receipt");
      const outgoingReceiptId32 = b58Decode(ftReceipt.id);
      const validDigest = buildRecoveryDigest(domain32, exitW8Id, 1n, outgoingReceiptId32, BOB_ID, 1_000_000n);

      // Tampered digest must reject
      const rBadDig = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "recover_payout_from_receipt",
        args: {
          exit_id_hex: hex(exitW8Id),
          attempt: 1,
          outgoing_receipt_id_hex: hex(outgoingReceiptId32),
          dest: BOB_ID,
          amount: "1000000",
          terminal_success: true,
          recovery_digest_hex: hex(sha256(Buffer.from("wrong-digest", "ascii"))),
        },
      });
      assert(extractFailureMessage(rBadDig.outcome)?.includes("invalid recovery digest"));

      // Valid recovery succeeds exactly once
      const rRec = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "recover_payout_from_receipt",
        args: {
          exit_id_hex: hex(exitW8Id),
          attempt: 1,
          outgoing_receipt_id_hex: hex(outgoingReceiptId32),
          dest: BOB_ID,
          amount: "1000000",
          terminal_success: true,
          recovery_digest_hex: hex(validDigest),
        },
      });
      assert.equal(extractFailureMessage(rRec.outcome), null, `W8 recovery failed: ${extractFailureMessage(rRec.outcome)}`);
      const w8Paid = await client.viewFunction(VAULT_ID, "get_exit", { exit_id_hex: hex(exitW8Id) });
      assert.equal(w8Paid.status, "Paid");
      const stAfterW8 = await client.viewFunction(VAULT_ID, "vault_state");
      assert.equal(stAfterW8.reserved, "0");
      assert.equal(stAfterW8.paid_total, "4500000");

      // Double recovery must reject
      const rRec2 = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "recover_payout_from_receipt",
        args: {
          exit_id_hex: hex(exitW8Id),
          attempt: 1,
          outgoing_receipt_id_hex: hex(outgoingReceiptId32),
          dest: BOB_ID,
          amount: "1000000",
          terminal_success: true,
          recovery_digest_hex: hex(validDigest),
        },
      });
      assert(extractFailureMessage(rRec2.outcome)?.includes("exit not in-flight"));

      txHashes.w8_callback_oog_and_recovery = {
        oog_payout_tx: rOog.txHash,
        outgoing_ft_receipt_b58: ftReceipt.id,
        recovery_tx: rRec.txHash,
      };
      gasLog.w8_recovery = rRec.gasBurnt.toString();
      recordCheck("adv_w8_callback_oog_inflight_recovery_and_double_reject", "w8_recovery", {
        oog_tx: rOog.txHash,
        outgoing_ft_receipt: ftReceipt.id,
        recovery_tx: rRec.txHash,
        gas_burnt: rRec.gasBurnt.toString(),
      });
    }

    // Adv-E5: Heavier competing Bitcoin fork reorgs out anchored block -> exit registration rejected!
    {
      const exitReorgId = sha256(Buffer.from("exit-reorg-orphaned", "ascii"));
      const exitTree2 = buildExitTree([exitLeafHash(domain32, exitReorgId, ATTACKER_ID, 500_000n)]);
      const TL2 = taggedHash("TLBRIDGE/TLROOT/V1", Buffer.from("after-reorg-branch"));
      const stmt2 = {
        ...stmt1,
        previousRoot: hex(TL1),
        nextRoot: hex(TL2),
        exitRoot: hex(exitTree2.root),
        epoch: 2n,
        firstHeight: 11n,
        lastHeight: 12n,
        exitCount: 1n,
        burned: 5_000_000n,
      };
      const stmt2Bytes = Buffer.from(codec.encode(stmt2));
      const packet2 = Buffer.from(codec.packet(stmt2));
      const txAnchor2 = buildOpReturnTx(packet2, "stmt2");
      const blk5Txs = [buildCoinbaseTx(5, "branch-a"), txAnchor2];
      const blk5 = mineBtcBlock({ prevHash: blk4.hash, txs: blk5Txs, timestamp: 1700002401 });
      const blk6 = mineBtcBlock({ prevHash: blk5.hash, txs: [buildCoinbaseTx(6, "branch-a")], timestamp: 1700003001 });
      const blk7 = mineBtcBlock({ prevHash: blk6.hash, txs: [buildCoinbaseTx(7, "branch-a")], timestamp: 1700003601 });
      const { branch: blk5Branch } = btcMerkle(blk5Txs, 1);

      for (const b of [blk5, blk6, blk7]) {
        const r = await client.call({
          signerId: ALICE_ID,
          keyPair: aliceAcc.keyPair,
          contractId: VAULT_ID,
          methodName: "submit_btc_header",
          args: { header_hex: hex(b.header) },
        });
        assert.equal(extractFailureMessage(r.outcome), null);
      }
      // Anchor stmt2 while branch-a is canonical (3 conf)
      const rAnc2 = await client.call({
        signerId: ALICE_ID,
        keyPair: aliceAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "anchor_tl_statement",
        args: {
          block_hash_hex: hex(blk5.hash),
          tx_hex: hex(txAnchor2),
          tx_index: 1,
          merkle_branch_hex: blk5Branch.map(hex),
          statement_hex: hex(stmt2Bytes),
        },
      });
      assert.equal(extractFailureMessage(rAnc2.outcome), null);

      // Now mine heavier competing fork (4 blocks: 5', 6', 7', 8' off blk4 -> height 8 > 7, strictly greater work!)
      const f5 = mineBtcBlock({ prevHash: blk4.hash, txs: [buildCoinbaseTx(5, "heavier-fork")], timestamp: 1700002410 });
      const f6 = mineBtcBlock({ prevHash: f5.hash, txs: [buildCoinbaseTx(6, "heavier-fork")], timestamp: 1700003010 });
      const f7 = mineBtcBlock({ prevHash: f6.hash, txs: [buildCoinbaseTx(7, "heavier-fork")], timestamp: 1700003610 });
      const f8 = mineBtcBlock({ prevHash: f7.hash, txs: [buildCoinbaseTx(8, "heavier-fork")], timestamp: 1700004210 });
      for (const b of [f5, f6, f7, f8]) {
        const r = await client.call({
          signerId: BOB_ID,
          keyPair: bobAcc.keyPair,
          contractId: VAULT_ID,
          methodName: "submit_btc_header",
          args: { header_hex: hex(b.header) },
        });
        assert.equal(extractFailureMessage(r.outcome), null);
      }
      const stReorg = await client.viewFunction(VAULT_ID, "vault_state");
      assert.equal(stReorg.btc_best_hash, hex(f8.hash));
      assert.equal(stReorg.btc_best_height, 8);

      // Attempt to register exit against orphaned Block #5 anchor -> MUST REJECT!
      const rOrphan = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "register_verified_exit",
        args: {
          exit_root_hex: hex(exitTree2.root),
          exit_id_hex: hex(exitReorgId),
          dest: ATTACKER_ID,
          amount: "500000",
          leaf_index: 0,
          proof_hex: exitTree2.proof(0).map(hex),
        },
      });
      assert(extractFailureMessage(rOrphan.outcome)?.includes("anchor block orphaned by btc reorg"));
      recordCheck("adv_btc_reorg_orphans_anchor_and_rejects_exit", "adversarial_exit", {
        orphaned_block: hex(blk5.hash),
        heavier_tip: hex(f8.hash),
        rejected_tx: rOrphan.txHash,
      });

      // 9b. LIVE 576-byte TLSTMT02 + depth-16 TLEXIT01 anchor, adversarial rejections, and payout on canonical chain!
      const exitV2BobId = sha256(Buffer.from("exit-v2-bob-4", "ascii"));
      const exitV2CarolId = sha256(Buffer.from("exit-v2-carol-5", "ascii"));
      const exitV2Tree = codecV2.exitTree([
        codecV2.exitLeaf({ domain: domainHex, exitId: hex(exitV2BobId), nearDest: BOB_ID, amount: 500_000n }),
        codecV2.exitLeaf({ domain: domainHex, exitId: hex(exitV2CarolId), nearDest: CAROL_ID, amount: 250_000n }),
      ]);
      const TL3 = taggedHash("TLBRIDGE/TLROOT/V2", Buffer.from("after-tlstmt02-exit"));
      const stmtV2Obj = {
        domain: domainHex,
        program: hex(sha256(Buffer.from("program-v2", "ascii"))),
        prevProgram: "00".repeat(32),
        key: hex(sha256(Buffer.from("vk-v2", "ascii"))),
        previousRoot: hex(TL2),
        nextRoot: hex(TL3),
        parentBlock: hex(f8.hash),
        tipBlock: hex(sha256(Buffer.from("btc-tip-v2", "ascii"))),
        nearFinalBlock: lcCapture.headDecoded.blockHash.toString("hex"),
        lcEpochId: hex(b58Decode(headBlock.header.epoch_id)),
        lcBpHash: hex(b58Decode(headBlock.header.next_bp_hash)),
        nullifierRootIn: hex(emptyNullifierRoot),
        nullifierRootOut: hex(sha256(Buffer.from("nul-out-v2", "ascii"))),
        depositRoot: hex(sha256(Buffer.from("dep-root-v2", "ascii"))),
        exitRoot: exitV2Tree.root,
        epoch: 3n,
        verifierEpoch: 1n,
        lcHeight: BigInt(headBlock.header.height),
        firstHeight: 101n,
        lastHeight: 102n,
        depositCount: 2n,
        exitCount: 2n,
        deposited: 10_000_000n,
        minted: 10_000_000n,
        burned: 5_250_000n,
        paid: 4_500_000n,
      };
      const stmtV2Bytes = Buffer.from(codecV2.encode(stmtV2Obj));
      assert.equal(stmtV2Bytes.length, 576);
      const packetV2 = Buffer.from(codecV2.packet(stmtV2Obj));
      assert.equal(packetV2.length, 40);
      assert.equal(packetV2.subarray(0, 8).toString("ascii"), "TLBRDG02");

      // Mine f9 (containing TLBRDG02 OP_RETURN), f10, f11 off heavier tip f8 (3 confirmations >= btc_min_conf=3)
      const txAnchorV2 = buildOpReturnTx(packetV2, "stmt-v2");
      const f9Txs = [buildCoinbaseTx(9, "heavier-fork"), txAnchorV2];
      const f9 = mineBtcBlock({ prevHash: f8.hash, txs: f9Txs, timestamp: 1700004810 });
      const f10 = mineBtcBlock({ prevHash: f9.hash, txs: [buildCoinbaseTx(10, "heavier-fork")], timestamp: 1700005410 });
      const f11 = mineBtcBlock({ prevHash: f10.hash, txs: [buildCoinbaseTx(11, "heavier-fork")], timestamp: 1700006010 });
      const { branch: f9Branch } = btcMerkle(f9Txs, 1);

      for (const b of [f9, f10, f11]) {
        const r = await client.call({
          signerId: BOB_ID,
          keyPair: bobAcc.keyPair,
          contractId: VAULT_ID,
          methodName: "submit_btc_header",
          args: { header_hex: hex(b.header) },
        });
        assert.equal(extractFailureMessage(r.outcome), null, "submit_btc_header f9..f11 failed");
      }

      // Adv-V2a: Truncated TLSTMT02 (575 bytes), bad prev_program continuity, and paid > burned must reject!
      const badTrunc = stmtV2Bytes.subarray(0, 575);
      const rV2Trunc = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "anchor_tl_statement",
        args: {
          block_hash_hex: hex(f9.hash),
          tx_hex: hex(txAnchorV2),
          tx_index: 1,
          merkle_branch_hex: f9Branch.map(hex),
          statement_hex: hex(badTrunc),
        },
      });
      assert(extractFailureMessage(rV2Trunc.outcome)?.includes("TLSTMT02 must be 576 bytes"));

      const badPrevProg = Buffer.from(stmtV2Bytes);
      badPrevProg[72] = 0x42; // non-zero prev_program while verifier_epoch == 1
      const rV2Prev = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "anchor_tl_statement",
        args: {
          block_hash_hex: hex(f9.hash),
          tx_hex: hex(txAnchorV2),
          tx_index: 1,
          merkle_branch_hex: f9Branch.map(hex),
          statement_hex: hex(badPrevProg),
        },
      });
      assert(extractFailureMessage(rV2Prev.outcome)?.includes("TLSTMT02 prev_program continuity mismatch"));

      const badPaid = Buffer.from(stmtV2Bytes);
      badPaid.writeBigUInt64LE(5_250_001n, 568); // paid > burned
      const rV2Paid = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "anchor_tl_statement",
        args: {
          block_hash_hex: hex(f9.hash),
          tx_hex: hex(txAnchorV2),
          tx_index: 1,
          merkle_branch_hex: f9Branch.map(hex),
          statement_hex: hex(badPaid),
        },
      });
      assert(extractFailureMessage(rV2Paid.outcome)?.includes("invalid TLSTMT02 supply"));

      // Anchor genuine 576-byte TLSTMT02
      const rAncV2 = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "anchor_tl_statement",
        args: {
          block_hash_hex: hex(f9.hash),
          tx_hex: hex(txAnchorV2),
          tx_index: 1,
          merkle_branch_hex: f9Branch.map(hex),
          statement_hex: hex(stmtV2Bytes),
        },
      });
      assert.equal(extractFailureMessage(rAncV2.outcome), null, `anchor TLSTMT02 failed: ${extractFailureMessage(rAncV2.outcome)}`);
      const ancV2Ret = decodeSuccessValueJson(rAncV2.outcome);
      assert.equal(ancV2Ret.next_root, hex(TL3));
      assert.equal(ancV2Ret.exit_root, exitV2Tree.root);
      assert.equal(ancV2Ret.stmt_version, 2);
      assert.equal(ancV2Ret.confirmations, 3);
      txHashes.anchor_tlstmt02 = rAncV2.txHash;
      gasLog.anchor_tlstmt02 = rAncV2.gasBurnt.toString();

      // Adv-V2b: Wrong depth (<16) and tampered depth-16 sibling must reject!
      const v2ProofBob = exitV2Tree.path(0);
      assert.equal(v2ProofBob.length, 16);
      const rV2ShortProof = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "register_verified_exit",
        args: {
          exit_root_hex: exitV2Tree.root,
          exit_id_hex: hex(exitV2BobId),
          dest: BOB_ID,
          amount: "500000",
          leaf_index: 0,
          proof_hex: v2ProofBob.slice(0, 1),
        },
      });
      assert(extractFailureMessage(rV2ShortProof.outcome)?.includes("TLSTMT02 requires depth-16 exit merkle proof"));

      const v2Tampered = [...v2ProofBob];
      v2Tampered[7] = hex(sha256(Buffer.from("tampered-d16", "ascii")));
      const rV2BadProof = await client.call({
        signerId: ATTACKER_ID,
        keyPair: attackerAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "register_verified_exit",
        args: {
          exit_root_hex: exitV2Tree.root,
          exit_id_hex: hex(exitV2BobId),
          dest: BOB_ID,
          amount: "500000",
          leaf_index: 0,
          proof_hex: v2Tampered,
        },
      });
      assert(extractFailureMessage(rV2BadProof.outcome)?.includes("invalid depth-16 exit merkle proof"));

      // Register & pay genuine depth-16 TLEXIT01 exit for Bob (500_000 atoms)
      const rRegV2 = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "register_verified_exit",
        args: {
          exit_root_hex: exitV2Tree.root,
          exit_id_hex: hex(exitV2BobId),
          dest: BOB_ID,
          amount: "500000",
          leaf_index: 0,
          proof_hex: v2ProofBob,
        },
      });
      assert.equal(extractFailureMessage(rRegV2.outcome), null, `register depth-16 exit failed: ${extractFailureMessage(rRegV2.outcome)}`);

      const rPayV2 = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "begin_payout",
        args: { exit_id_hex: hex(exitV2BobId) },
        gas: 100n * TGas,
      });
      assert.equal(extractFailureMessage(rPayV2.outcome), null, `depth-16 payout failed: ${extractFailureMessage(rPayV2.outcome)}`);
      assert.equal(decodeSuccessValueJson(rPayV2.outcome), "Paid");
      assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: BOB_ID }), "3500000");
      assert.equal(await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT_ID }), "5000000");
      txHashes.live_tlstmt02_tlexit01_payout_bob = rPayV2.txHash;
      gasLog.register_verified_exit_depth16 = rRegV2.gasBurnt.toString();
      recordCheck("live_tlstmt02_576b_and_depth16_tlexit01_anchored_and_paid", "exit_v2", {
        anchor_tx: rAncV2.txHash,
        register_tx: rRegV2.txHash,
        payout_tx: rPayV2.txHash,
        bob_usdc_after: "3500000",
        vault_usdc_after: "5000000",
      });
    }

    // Adv-E7: Reserve reconciliation shortfall forces quarantine!
    {
      // Solvent check does NOT trip quarantine
      const rOk = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "reconcile_reserve",
        args: { observed_balance: "5000000", reported_liabilities: "5000000" },
      });
      assert.deepEqual(decodeSuccessValueJson(rOk.outcome), { quarantined: false, shortfall: "0" });

      // Shortfall (4.5M observed vs 5.0M liabilities) forces quarantine=true!
      const rShort = await client.call({
        signerId: BOB_ID,
        keyPair: bobAcc.keyPair,
        contractId: VAULT_ID,
        methodName: "reconcile_reserve",
        args: { observed_balance: "4500000", reported_liabilities: "5000000" },
      });
      assert.deepEqual(decodeSuccessValueJson(rShort.outcome), { quarantined: true, shortfall: "500000" });
      assert.equal((await client.viewFunction(VAULT_ID, "vault_state")).quarantined, true);

      // Quarantined vault rejects new deposits (100% refund)
      const rQuarDep = await client.call({
        signerId: ALICE_ID,
        keyPair: aliceAcc.keyPair,
        contractId: USDC_ID,
        methodName: "ft_transfer_call",
        args: { receiver_id: VAULT_ID, amount: "1000000", msg: depMsg1 },
        gas: 150n * TGas,
        deposit: 1n,
      });
      assert.equal(decodeSuccessValueJson(rQuarDep.outcome), "0");
      txHashes.reserve_quarantine = rShort.txHash;
      recordCheck("adv_reserve_reconciliation_shortfall_forces_quarantine", "adversarial_exit", {
        reconcile_tx: rShort.txHash,
        shortfall: "500000",
        quarantined_deposit_tx: rQuarDep.txHash,
      });
    }

    // Final balance conservation audit across ALL accounts
    const finalBalances = {
      vault: await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT_ID }),
      vault2: await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: VAULT2_ID }),
      alice: await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: ALICE_ID }),
      bob: await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: BOB_ID }),
      carol: await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: CAROL_ID }),
      attacker: await client.viewFunction(USDC_ID, "ft_balance_of", { account_id: ATTACKER_ID }),
      total_supply: await client.viewFunction(USDC_ID, "ft_total_supply"),
    };
    const sumBal =
      BigInt(finalBalances.vault) +
      BigInt(finalBalances.vault2) +
      BigInt(finalBalances.alice) +
      BigInt(finalBalances.bob) +
      BigInt(finalBalances.carol) +
      BigInt(finalBalances.attacker);
    assert.equal(sumBal, BigInt(finalBalances.total_supply), "token supply conservation failed");
    assert.equal(finalBalances.attacker, "0", "attacker must end with 0 USDC");
    assert.equal(finalBalances.vault, "5000000");
    assert.equal(finalBalances.vault2, "3000000");
    assert.equal(finalBalances.bob, "3500000");
    assert.equal(finalBalances.carol, "1500000");
    assert.equal(finalBalances.alice, "12000000");
    recordCheck("final_token_supply_and_attacker_zero_conservation", "accounting", { final_balances: finalBalances });

    // 10. Write clean, redacted sandbox_receipt.json
    const receipt = {
      schema: "ZTB_NEAR_SANDBOX_EXECUTION_RECEIPT_V1",
      runtime: {
        neard_version: status.version?.version,
        neard_build: status.version?.build,
        protocol_version: status.protocol_version,
        chain_id: status.chain_id,
        epoch_length: epochLength,
        genesis_block_hash_b58: genesisBlock.header.hash,
      },
      compiler: manifest.compiler,
      zero_cargo_toml: true,
      zero_external_crates: true,
      wasm_contracts: manifest.contracts,
      domain_pins: {
        vault_account: VAULT_ID,
        vault2_account: VAULT2_ID,
        token_account: USDC_ID,
        guardian_account: GUARDIAN_ID,
        domain_hex: domainHex,
        near_genesis_hex: nearGenesisHashHex,
        btc_genesis_hex: hex(btcGenesisHash),
        activation_hex: hex(activationHash),
        policy_hex: hex(policyHash),
        property: bridgeProperty,
        activation_block_hash_hex: activationBlockHashHex,
        activation_height: activationHeight,
        init_root_hex: initRootHex,
      },
      custody_gates: {
        wasm_export_audit_passed: true,
        w9_no_admin_transfer_or_upgrade_verified: true,
        zero_full_access_keys_verified: true,
        vault_access_keys_count: 0,
        vault2_access_keys_count: 0,
        onchain_code_hashes_match_sha256: true,
      },
      light_client_chain_summary: lcCapture.stats,
      nearpay01_live_proof_checks: nearpayAVerified,
      summary: {
        total_checks: checks.length,
        passed_checks: checks.filter((c) => c.passed).length,
        failed_checks: checks.filter((c) => !c.passed).length,
        total_gas_burnt: client.totalGasBurnt.toString(),
        gas_by_operation: gasLog,
        final_balances: finalBalances,
      },
      live_tx_hashes: txHashes,
      checks,
      artifacts: {
        wasm_manifest: "research/near-zk-bridge/sandbox/artifacts/wasm_manifest.json",
        live_deposit_bundle: "research/near-zk-bridge/sandbox/artifacts/live_deposit_bundle.json",
        sandbox_receipt: "research/near-zk-bridge/sandbox/artifacts/sandbox_receipt.json",
      },
      authority_flags: {
        sandbox_only: true,
        local_sandbox_execution_verified: true,
        wasm_export_audit_passed: true,
        zero_full_access_keys_verified: true,
        live_light_client_outcome_proof_verified: true,
        native_near_finality_verified: false,
        nova_verified: false,
        btc_anchor_verified: false,
        tl_state_verified: false,
        near_decider_verified: false,
        economic_authorized: false,
        can_mint: false,
        can_redeem: false,
        production_ready: false,
      },
    };

    const receiptPath = join(ARTIFACTS_DIR, "sandbox_receipt.json");
    writeFileSync(receiptPath, JSON.stringify(receipt, null, 2) + "\n");

    console.log(
      JSON.stringify(
        {
          status: "PASS",
          neard_version: receipt.runtime.neard_version,
          protocol_version: receipt.runtime.protocol_version,
          checks_passed: `${receipt.summary.passed_checks}/${receipt.summary.total_checks}`,
          total_gas_burnt: receipt.summary.total_gas_burnt,
          usdc_wasm_sha256: manifest.contracts.mock_nep141_usdc.sha256,
          vault_wasm_sha256: manifest.contracts.ztb_escrow_vault.sha256,
          zero_full_access_keys_verified: true,
          wasm_export_audit_passed: true,
          light_client_chain: lcCapture.stats,
          nearpay01_a_live_proofs_verified: Object.keys(nearpayAVerified).length,
          final_balances: finalBalances,
          authority_flags: receipt.authority_flags,
        },
        null,
        2,
      ),
    );
  } finally {
    await sandbox.stop();
  }
}

main().catch((err) => {
  console.error("SANDBOX RUN FAILED:", err);
  process.exit(1);
});
