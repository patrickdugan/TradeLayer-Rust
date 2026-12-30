// Canonical ZTB-02 v2 research ABI (`TLSTMT02` / `TLBRDG02` / Nova V2 34-element public inputs).
// Preserves `codec.mjs` (`TLSTMT01`) untouched. Hash function is injected for independent fixtures.
function codecV2Factory(hash) {
  const assert = (b, m) => { if (!b) throw Error(m); };
  const ascii = s => { assert(typeof s === "string" && /^[\x20-\x7e]+$/.test(s), "ascii"); return Uint8Array.from([...s].map(c => c.charCodeAt(0))); };
  const cat = (...xs) => { const a = new Uint8Array(xs.reduce((n, x) => n + x.length, 0)); let o = 0; for (const x of xs) { a.set(x, o); o += x.length; } return a; };
  const hex = a => Array.from(a, x => x.toString(16).padStart(2, "0")).join("");
  const raw = s => { assert(typeof s === "string" && /^[0-9a-f]{64}$/.test(s), "digest"); return Uint8Array.from(s.match(/../g).map(x => parseInt(x, 16))); };
  const H = (tag, ...xs) => hash(cat(ascii(tag), Uint8Array.of(0), ...xs));
  const uint = (n, k) => { assert(typeof n === "bigint" && n >= 0n && n < (1n << BigInt(8 * k)), "integer range"); const a = new Uint8Array(k); for (let i = 0; i < k; i++) { a[i] = Number(n & 255n); n >>= 8n; } return a; };
  const uintBe = (n, k) => { assert(typeof n === "bigint" && n >= 0n && n < (1n << BigInt(8 * k)), "integer range"); const a = new Uint8Array(k); for (let i = k - 1; i >= 0; i--) { a[i] = Number(n & 255n); n >>= 8n; } return a; };
  const read = a => { let n = 0n; for (let i = a.length - 1; i >= 0; i--) n = (n << 8n) + BigInt(a[i]); return n; };
  const account = s => { assert(typeof s === "string" && s.length >= 2 && s.length <= 64 && /^[a-z0-9]+(?:[._-][a-z0-9]+)*$/.test(s), "account"); return ascii(s); };
  const named = (tag, s) => { const b = account(s); return H(tag, uint(BigInt(b.length), 1), b); };

  const ZERO32 = "00".repeat(32);
  const domainFields = ["nearGenesis", "bitcoinGenesis", "activation", "policy"];
  const domain = d => hex(H(
    "TLBRIDGE/DOMAIN/V1",
    ...domainFields.map(k => raw(d[k])),
    named("TLBRIDGE/TOKEN/V1", d.token),
    named("TLBRIDGE/VAULT/V1", d.vault),
    uint(d.property, 4)
  ));

  // TLSTMT02: 8-byte magic + 15 x 32-byte digests (480) + 11 x u64le (88) = 576 bytes.
  const digests = [
    "domain",
    "program",
    "prevProgram",
    "key",
    "previousRoot",
    "nextRoot",
    "parentBlock",
    "tipBlock",
    "nearFinalBlock",
    "lcEpochId",
    "lcBpHash",
    "nullifierRootIn",
    "nullifierRootOut",
    "depositRoot",
    "exitRoot",
  ];
  const nums = [
    "epoch",
    "verifierEpoch",
    "lcHeight",
    "firstHeight",
    "lastHeight",
    "depositCount",
    "exitCount",
    "deposited",
    "minted",
    "burned",
    "paid",
  ];
  const MAGIC = "TLSTMT02";
  const PACKET_MAGIC = "TLBRDG02";
  const LENGTH = 8 + 32 * digests.length + 8 * nums.length; // 576

  function encode(s) {
    assert(
      Object.keys(s).length === digests.length + nums.length &&
      digests.concat(nums).every(k => Object.hasOwn(s, k)),
      "statement fields"
    );
    assert(s.epoch >= 1n && s.verifierEpoch >= 1n, "epoch");
    assert(s.program !== ZERO32, "zero program");
    assert((s.verifierEpoch === 1n) === (s.prevProgram === ZERO32), "prevProgram continuity");
    assert(s.prevProgram !== s.program, "prevProgram equals program");
    assert(s.firstHeight <= s.lastHeight, "interval");
    assert(s.deposited >= s.minted && s.minted >= s.burned && s.burned >= s.paid, "supply");
    assert(s.previousRoot !== s.nextRoot, "unchanged root");
    return cat(ascii(MAGIC), ...digests.map(k => raw(s[k])), ...nums.map(k => uint(s[k], 8)));
  }

  function decode(b) {
    assert(b instanceof Uint8Array && b.length === LENGTH, "statement size");
    assert(hex(b.slice(0, 8)) === hex(ascii(MAGIC)), "statement magic");
    const s = {};
    let p = 8;
    for (const k of digests) { s[k] = hex(b.slice(p, p + 32)); p += 32; }
    for (const k of nums) { s[k] = read(b.slice(p, p + 8)); p += 8; }
    encode(s);
    return s;
  }

  const statementHash = s => hash(encode(s));
  const packet = s => cat(ascii(PACKET_MAGIC), statementHash(s));
  const limbs = b => {
    assert(b instanceof Uint8Array && b.length === 32, "digest length");
    const be = x => BigInt("0x" + hex(x));
    return [be(b.slice(0, 16)), be(b.slice(16))];
  };

  // Canonical 32-byte little-endian Pallas scalar limb helpers (no modular reduction).
  const u128Scalar = n => cat(uint(n, 16), new Uint8Array(16));
  const u64Scalar = n => cat(uint(n, 8), new Uint8Array(24));
  const readU128Scalar = b => {
    assert(b instanceof Uint8Array && b.length === 32 && b.slice(16).every(x => x === 0), "u128 scalar range");
    return read(b.slice(0, 16));
  };
  const readU64Scalar = b => {
    assert(b instanceof Uint8Array && b.length === 32 && b.slice(8).every(x => x === 0), "u64 scalar range");
    return read(b.slice(0, 8));
  };
  const digestToScalars = dHex => {
    const [hi, lo] = limbs(raw(dHex));
    return [u128Scalar(hi), u128Scalar(lo)];
  };
  const scalarsToDigest = (hiBytes, loBytes) => hex(cat(uintBe(readU128Scalar(hiBytes), 16), uintBe(readU128Scalar(loBytes), 16)));

  // Nova V2 public inputs (z0 || zn, arity 17, total 34 canonical 32-byte Pallas scalars).
  const NOVA_V2_ARITY = 17;
  const NOVA_V2_LEN = 34;
  const NOVA_V2_Z0_PIN_INDICES = [1, 2, 3, 4, 5, 6, 7, 8, 9, 16];
  const depositListAccEmpty = () => hex(H("TLBRIDGE/DEPOSIT-LIST-EMPTY/V1"));
  const depositListAccStep = (acc, depId, candId, scriptHash, amount) =>
    hex(H("TLBRIDGE/DEPOSIT-LIST-STEP/V1", raw(acc), raw(depId), raw(candId), raw(scriptHash), uint(amount, 8)));

  function encodeNovaV2Inputs(n) {
    const binding = raw(n.binding);
    assert((binding[31] & 0xe0) === 0, "binding canonical range");
    assert(n.finalHeight >= n.checkpointHeight, "nova height order");
    assert(n.statementVersion >= 2n, "statement version");
    const dom = digestToScalars(n.domain);
    const cpHead = digestToScalars(n.checkpointHeadHash);
    const cpEpoch = digestToScalars(n.checkpointEpochId);
    const cpBp = digestToScalars(n.checkpointBpHash);
    const fnHead = digestToScalars(n.finalHeadHash);
    const fnEpoch = digestToScalars(n.finalEpochId);
    const fnBp = digestToScalars(n.finalBpHash);
    const nulIn = digestToScalars(n.nullifierRootIn);
    const nulOut = digestToScalars(n.nullifierRootOut);
    const listEmpty = digestToScalars(depositListAccEmpty());
    const listOut = digestToScalars(n.depositListAccOut);
    const ver = u64Scalar(n.statementVersion);
    return [
      // z0 (0..16)
      binding, dom[0], dom[1], cpHead[0], cpHead[1], cpEpoch[0], cpEpoch[1],
      cpBp[0], cpBp[1], u64Scalar(n.checkpointHeight), nulIn[0], nulIn[1],
      u64Scalar(0n), u64Scalar(0n), listEmpty[0], listEmpty[1], ver,
      // zn (17..33)
      binding, dom[0], dom[1], fnHead[0], fnHead[1], fnEpoch[0], fnEpoch[1],
      fnBp[0], fnBp[1], u64Scalar(n.finalHeight), nulOut[0], nulOut[1],
      u64Scalar(n.depositCount), u64Scalar(n.retainedSum), listOut[0], listOut[1], ver,
    ];
  }

  function decodeNovaV2Inputs(arr) {
    assert(Array.isArray(arr) && arr.length === NOVA_V2_LEN, "nova input count");
    assert(arr.every(x => x instanceof Uint8Array && x.length === 32), "nova element size");
    assert(hex(arr[0]) === hex(arr[17]), "binding not preserved");
    assert(hex(arr[1]) === hex(arr[18]) && hex(arr[2]) === hex(arr[19]), "domain not preserved");
    assert(readU64Scalar(arr[12]) === 0n && readU64Scalar(arr[13]) === 0n, "z0 counters must be 0");
    assert(scalarsToDigest(arr[14], arr[15]) === depositListAccEmpty(), "z0 list acc must be empty");
    assert(hex(arr[16]) === hex(arr[33]), "statement version not preserved");
    const out = {
      binding: hex(arr[0]),
      domain: scalarsToDigest(arr[1], arr[2]),
      checkpointHeadHash: scalarsToDigest(arr[3], arr[4]),
      checkpointEpochId: scalarsToDigest(arr[5], arr[6]),
      checkpointBpHash: scalarsToDigest(arr[7], arr[8]),
      checkpointHeight: readU64Scalar(arr[9]),
      finalHeadHash: scalarsToDigest(arr[20], arr[21]),
      finalEpochId: scalarsToDigest(arr[22], arr[23]),
      finalBpHash: scalarsToDigest(arr[24], arr[25]),
      finalHeight: readU64Scalar(arr[26]),
      nullifierRootIn: scalarsToDigest(arr[10], arr[11]),
      nullifierRootOut: scalarsToDigest(arr[27], arr[28]),
      depositCount: readU64Scalar(arr[29]),
      retainedSum: readU64Scalar(arr[30]),
      depositListAccOut: scalarsToDigest(arr[31], arr[32]),
      statementVersion: readU64Scalar(arr[16]),
    };
    encodeNovaV2Inputs(out);
    return out;
  }

  function novaV2Z0Pins(n) {
    const encoded = encodeNovaV2Inputs(n);
    return NOVA_V2_Z0_PIN_INDICES.map(index => ({ index, value: hex(encoded[index]) }));
  }

  // Matches `src/zk_verify.rs::public_inputs_hash`: SHA256("TradeLayer/ZkPublicInputs/v1/" || u32be(len) || inputs...)
  function publicInputsHash(arr) {
    return hash(cat(ascii("TradeLayer/ZkPublicInputs/v1/"), uintBe(BigInt(arr.length), 4), ...arr));
  }

  // Depth-16 exit leaf/tree matching `src/zk_bridge_near.rs` (`TLEXIT01`).
  const DEPTH = 16;
  const CAP = 1 << DEPTH;
  const exitLeaf = x => {
    assert(x.amount > 0n, "zero exit");
    return H("TLBRIDGE/EXIT-LEAF/V1", raw(x.domain), raw(x.exitId), named("TLBRIDGE/NEAR-DEST/V1", x.nearDest), uint(x.amount, 8));
  };
  const exitNode = (a, b) => H("TLBRIDGE/EXIT-NODE/V1", a, b);
  const exitEmpty = [H("TLBRIDGE/EXIT-EMPTY/V1")];
  for (let i = 0; i < DEPTH; i++) exitEmpty.push(exitNode(exitEmpty[i], exitEmpty[i]));
  const exitCountRoot = (count, r) => H("TLBRIDGE/EXIT-ROOT/V1", uint(BigInt(count), 8), r);

  function exitTree(leaves) {
    assert(leaves.length <= CAP, "capacity");
    const levels = [new Map(leaves.map((a, i) => [i, a]))];
    for (let l = 0; l < DEPTH; l++) {
      const prev = levels[l], next = new Map();
      for (const p of new Set([...prev.keys()].map(i => Math.floor(i / 2)))) {
        next.set(p, exitNode(prev.get(2 * p) ?? exitEmpty[l], prev.get(2 * p + 1) ?? exitEmpty[l]));
      }
      levels.push(next);
    }
    return {
      root: hex(exitCountRoot(leaves.length, levels[DEPTH].get(0) ?? exitEmpty[DEPTH])),
      path(i) {
        assert(Number.isInteger(i) && i >= 0 && i < leaves.length, "leaf index");
        const out = [];
        for (let l = 0; l < DEPTH; l++) { out.push(hex(levels[l].get(i ^ 1) ?? exitEmpty[l])); i >>= 1; }
        return out;
      },
    };
  }

  return {
    hex, raw, domain, encode, decode, packet, statementHash, limbs,
    encodeNovaV2Inputs, decodeNovaV2Inputs, novaV2Z0Pins, publicInputsHash,
    depositListAccEmpty, depositListAccStep, exitLeaf, exitTree,
    LENGTH, MAGIC, PACKET_MAGIC, NOVA_V2_ARITY, NOVA_V2_LEN, NOVA_V2_Z0_PIN_INDICES, CAP,
  };
}
export { codecV2Factory };
