import { createHash } from "node:crypto";
import assert from "node:assert/strict";
import { codecV2Factory } from "./codec_v2.mjs";

const EXPECTED_GOLDEN = {
  domain: "76dcd42c7d41733b0f6f0fbbef7ec8489d634e0e12fab06ef5aeb701567fa99a",
  tlstmt02_len: 576,
  tlstmt02_v1_digest: "5ddbd06800d69699e55adf8d7d9a0e311b9ae815936fa635e1ff6267ff218497",
  tlbrdg02_v1_packet: "544c4252444730325ddbd06800d69699e55adf8d7d9a0e311b9ae815936fa635e1ff6267ff218497",
  tlstmt02_v1_limbs: [
    "124759543601202185780890098008120233521",
    "36693476830855824126799316474033964183",
  ],
  tlstmt02_v2_digest: "5af8ccc7c97c6e105404f86ff55b61956e0e195e262b6470a742a817377453e2",
  tlbrdg02_v2_packet: "544c4252444730325af8ccc7c97c6e105404f86ff55b61956e0e195e262b6470a742a817377453e2",
  deposit_list_acc_empty: "fc733da4ebeadeada7748ce8755fe930863833297ade79eb9158ed546b23cb67",
  nova_v2_public_inputs_hash: "92a1335f6213592a6b6129d9ea3706493f2439961f5be32cfa87868f3f864976",
  nova_v2_z0_pins_count: 10,
  exit_root_1: "d6e43793913071647d128f85324b706a69ac6c0810ae1a84316e9cc25be9931f",
};

function runTests(c) {
  let checks = 0;
  const ok = (b, m) => { if (!b) throw Error(m); checks++; };
  const reject = (f, m) => { let threw = false; try { f(); } catch { threw = true; } ok(threw, m); };
  const h = n => n.toString(16).padStart(2, "0").repeat(32);
  const sha = b => createHash("sha256").update(b).digest();

  const policy = {
    nearGenesis: h(1),
    bitcoinGenesis: h(2),
    activation: h(3),
    policy: h(4),
    token: "usdc.testnet",
    vault: "bridge.testnet",
    property: 77n,
  };
  const domain = c.domain(policy);
  ok(domain === EXPECTED_GOLDEN.domain, "domain matches ZTB02 V1 byte-for-byte");

  const s1 = {
    domain,
    program: h(5),
    prevProgram: h(0),
    key: h(6),
    previousRoot: h(7),
    nextRoot: h(8),
    parentBlock: h(9),
    tipBlock: h(10),
    nearFinalBlock: h(11),
    lcEpochId: h(12),
    lcBpHash: h(13),
    nullifierRootIn: h(14),
    nullifierRootOut: h(15),
    depositRoot: h(16),
    exitRoot: h(17),
    epoch: 1n,
    verifierEpoch: 1n,
    lcHeight: 123456n,
    firstHeight: 100n,
    lastHeight: 107n,
    depositCount: 2n,
    exitCount: 1n,
    deposited: 10_000_000n,
    minted: 10_000_000n,
    burned: 2_000_000n,
    paid: 1_500_000n,
  };
  const w1 = c.encode(s1);
  const d1 = c.statementHash(s1);
  const p1 = c.packet(s1);
  const l1 = c.limbs(d1);

  ok(w1.length === 576 && c.LENGTH === 576, "TLSTMT02 exact 576-byte length");
  ok(c.hex(c.encode(c.decode(w1))) === c.hex(w1), "TLSTMT02 round-trip");
  ok(p1.length === 40 && c.hex(p1).startsWith("544c425244473032"), "TLBRDG02 40-byte packet");
  ok(l1.every(x => x >= 0n && x < (1n << 128n)), "u128 limb range");

  // Verifier epoch 2 (upgrade continuity)
  const s2 = {
    domain,
    program: h(19),
    prevProgram: h(5),
    key: h(6),
    previousRoot: h(8),
    nextRoot: h(20),
    parentBlock: h(10),
    tipBlock: h(21),
    nearFinalBlock: h(22),
    lcEpochId: h(23),
    lcBpHash: h(24),
    nullifierRootIn: h(15),
    nullifierRootOut: h(25),
    depositRoot: h(26),
    exitRoot: h(27),
    epoch: 2n,
    verifierEpoch: 2n,
    lcHeight: 124000n,
    firstHeight: 108n,
    lastHeight: 115n,
    depositCount: 3n,
    exitCount: 2n,
    deposited: 15_000_000n,
    minted: 15_000_000n,
    burned: 4_000_000n,
    paid: 3_000_000n,
  };
  const w2 = c.encode(s2);
  const d2 = c.statementHash(s2);
  const p2 = c.packet(s2);
  ok(w2.length === 576 && c.hex(c.encode(c.decode(w2))) === c.hex(w2), "epoch-2 round-trip");

  // Adversarial malformed / invariant rejections
  reject(() => c.decode(w1.slice(0, -1)), "truncation rejected");
  reject(() => c.decode(Uint8Array.from([...w1, 0])), "trailing byte rejected");
  const badMagic = new Uint8Array(w1);
  badMagic[7] = 0x31; // TLSTMT01
  reject(() => c.decode(badMagic), "TLSTMT01 magic rejected by v2 decoder");
  reject(() => c.encode({ ...s1, epoch: 0n }), "zero epoch rejected");
  reject(() => c.encode({ ...s1, verifierEpoch: 0n }), "zero verifierEpoch rejected");
  reject(() => c.encode({ ...s1, prevProgram: h(5) }), "epoch-1 non-zero prevProgram rejected");
  reject(() => c.encode({ ...s2, prevProgram: h(0) }), "epoch-2 zero prevProgram rejected");
  reject(() => c.encode({ ...s2, prevProgram: s2.program }), "prevProgram == program rejected");
  reject(() => c.encode({ ...s1, program: h(0) }), "zero program rejected");
  reject(() => c.encode({ ...s1, previousRoot: s1.nextRoot }), "unchanged root rejected");
  reject(() => c.encode({ ...s1, firstHeight: 108n }), "reversed height interval rejected");
  reject(() => c.encode({ ...s1, minted: 10_000_001n }), "M > D rejected");
  reject(() => c.encode({ ...s1, burned: 10_000_001n }), "B > M rejected");
  reject(() => c.encode({ ...s1, paid: 2_000_001n }), "R > B rejected");
  reject(() => c.encode({ ...s1, paid: 1n << 64n }), "u64 overflow rejected");
  reject(() => c.encode({ ...s1, extra: 1n }), "extra field rejected");

  // Nova V2 34-element public inputs + z0 pins
  const nova = {
    binding: h(0x11),
    domain,
    checkpointHeadHash: h(0x21),
    checkpointEpochId: h(0x23),
    checkpointBpHash: h(0x25),
    checkpointHeight: 120000n,
    finalHeadHash: h(0x22),
    finalEpochId: h(0x24),
    finalBpHash: h(0x26),
    finalHeight: 123456n,
    nullifierRootIn: h(14),
    nullifierRootOut: h(15),
    depositCount: 2n,
    retainedSum: 10_000_000n,
    depositListAccOut: h(0x27),
    statementVersion: 2n,
  };
  const encodedInputs = c.encodeNovaV2Inputs(nova);
  ok(encodedInputs.length === 34, "Nova V2 34 public inputs");
  const decodedNova = c.decodeNovaV2Inputs(encodedInputs);
  assert.deepEqual(decodedNova, nova);
  const pins = c.novaV2Z0Pins(nova);
  ok(pins.length === 10, "10 z0 pins");
  assert.deepEqual(pins.map(x => x.index), [1, 2, 3, 4, 5, 6, 7, 8, 9, 16]);
  const novaHash = c.hex(c.publicInputsHash(encodedInputs));

  // Mutated Nova V2 inputs rejected
  const badBindingCopy = encodedInputs.map(x => new Uint8Array(x));
  badBindingCopy[17][0] ^= 1;
  reject(() => c.decodeNovaV2Inputs(badBindingCopy), "binding mismatch in zn rejected");
  const badCounter = encodedInputs.map(x => new Uint8Array(x));
  badCounter[12][0] = 1;
  reject(() => c.decodeNovaV2Inputs(badCounter), "non-zero z0 counter rejected");
  reject(() => c.encodeNovaV2Inputs({ ...nova, statementVersion: 1n }), "version < 2 rejected");
  reject(() => c.encodeNovaV2Inputs({ ...nova, finalHeight: 119999n }), "height regression rejected");

  // Exit leaf & depth-16 exit tree cross-check
  const exitId = c.hex(sha(Uint8Array.from([
    ...Buffer.from("TLBRIDGE/EXIT-ID/V1", "ascii"),
    0,
    ...c.raw(domain),
    ...c.raw(h(0x33)),
  ])));
  const eLeaf = c.exitLeaf({ domain, exitId, nearDest: "alice.testnet", amount: 2_000_000n });
  const eTree = c.exitTree([eLeaf]);

  const computed = {
    domain,
    tlstmt02_len: w1.length,
    tlstmt02_v1_digest: c.hex(d1),
    tlbrdg02_v1_packet: c.hex(p1),
    tlstmt02_v1_limbs: l1.map(String),
    tlstmt02_v2_digest: c.hex(d2),
    tlbrdg02_v2_packet: c.hex(p2),
    deposit_list_acc_empty: c.depositListAccEmpty(),
    nova_v2_public_inputs_hash: novaHash,
    nova_v2_z0_pins_count: pins.length,
    exit_root_1: eTree.root,
  };
  assert.deepEqual(computed, EXPECTED_GOLDEN);
  ok(true, "JS matches Python golden vector byte-for-byte");

  return { checks, golden: computed };
}

const out = runTests(codecV2Factory(b => createHash("sha256").update(b).digest()));
console.log(JSON.stringify(out, null, 2));
