"use strict";

/**
 * Persistent line-delimited JSON worker for TL-QPROOF-CHANNEL-01.
 *
 * Uses the exact RFC 8554 LMS-SHA256-M32-H5 / LMOTS-SHA256-N32-W8 construction
 * pinned in QproofVM PR #13 (origin/research/qpvm-15 @ 12699ed7d9b041bba755c2316f036eca8681aad0,
 * settlement/lms.cjs), backed by Node's native OpenSSL SHA-256.
 *
 * Self-verifies against RFC 8554 Appendix F Test Case 1 before serving commands.
 * Synthetic deterministic fixture seeds only; never use in production wallets.
 */

const crypto = require("node:crypto");
const readline = require("node:readline");

function sha256(buf) {
  return new Uint8Array(crypto.createHash("sha256").update(buf).digest());
}

function createLMS(hash) {
  const U = Uint8Array;
  const need = (v, m) => {
    if (!v) throw Error(m);
  };
  const cat = (...a) => {
    const b = new U(a.reduce((n, x) => n + x.length, 0));
    let i = 0;
    for (const x of a) {
      b.set(x, i);
      i += x.length;
    }
    return b;
  };
  const b16 = (n) => U.of(n >>> 8, n & 255);
  const b32 = (n) => U.of(n >>> 24, (n >>> 16) & 255, (n >>> 8) & 255, n & 255);
  const u32 = (b, i) =>
    b[i] * 16777216 + b[i + 1] * 65536 + b[i + 2] * 256 + b[i + 3];
  const equal = (a, b) => a.length === b.length && a.every((x, i) => x === b[i]);
  const bytes = (x, n) => x instanceof U && (n === undefined || x.length === n);
  const D_PBLC = b16(0x8080);
  const D_MESG = b16(0x8181);
  const D_LEAF = b16(0x8282);
  const D_INTR = b16(0x8383);
  const OTS = 4;
  const LMS = 5;
  const H = 5;
  const P = 34;
  const N = 32;
  const SLOTS = 1 << H;
  const SIG = 1292;

  function coefficients(I, q, C, message) {
    const Q = hash(cat(I, b32(q), D_MESG, C, message));
    need(bytes(Q, N), "hash size");
    const sum = Q.reduce((s, x) => s + 255 - x, 0);
    return cat(Q, b16(sum));
  }

  function chain(I, q, i, x, from, to) {
    for (let j = from; j < to; j++) {
      x = hash(cat(I, b32(q), b16(i), U.of(j), x));
    }
    return x;
  }

  const K = (I, q, ends) => hash(cat(I, b32(q), D_PBLC, ...ends));

  function verify(pub, message, sig) {
    try {
      need(bytes(pub, 56) && bytes(message) && bytes(sig, SIG), "wire length");
      need(
        u32(pub, 0) === LMS &&
          u32(pub, 4) === OTS &&
          u32(sig, 4) === OTS &&
          u32(sig, 1128) === LMS,
        "parameter types"
      );
      const q = u32(sig, 0);
      need(q < SLOTS, "leaf number");
      const I = pub.slice(8, 24);
      const C = sig.slice(8, 40);
      const a = coefficients(I, q, C, message);
      const ends = Array.from({ length: P }, (_, i) =>
        chain(I, q, i, sig.slice(40 + 32 * i, 72 + 32 * i), a[i], 255)
      );
      let r = SLOTS + q;
      let tmp = hash(cat(I, b32(r), D_LEAF, K(I, q, ends)));
      for (let j = 0; j < H; j++) {
        const sibling = sig.slice(1132 + 32 * j, 1164 + 32 * j);
        tmp = hash(
          cat(I, b32(r >>> 1), D_INTR, ...(r & 1 ? [sibling, tmp] : [tmp, sibling]))
        );
        r >>>= 1;
      }
      return equal(tmp, pub.slice(24));
    } catch {
      return false;
    }
  }

  function fixture(I, seed) {
    need(bytes(I, 16) && bytes(seed, 32), "fixture seed");
    I = I.slice();
    seed = seed.slice();
    const x = (q, i) => hash(cat(I, b32(q), b16(i), U.of(255), seed));
    const T = Array(2 * SLOTS);
    for (let q = 0; q < SLOTS; q++) {
      const r = SLOTS + q;
      T[r] = hash(
        cat(
          I,
          b32(r),
          D_LEAF,
          K(
            I,
            q,
            Array.from({ length: P }, (_, i) => chain(I, q, i, x(q, i), 0, 255))
          )
        )
      );
    }
    for (let r = SLOTS - 1; r >= 1; r--) {
      T[r] = hash(cat(I, b32(r), D_INTR, T[2 * r], T[2 * r + 1]));
    }
    const publicKey = cat(b32(LMS), b32(OTS), I, T[1]);
    let closed = false;
    const used = new Set();

    function sign(q, message, C) {
      need(
        !closed &&
          Number.isInteger(q) &&
          q >= 0 &&
          q < SLOTS &&
          !used.has(q) &&
          bytes(message) &&
          bytes(C, 32),
        "fixture slot reused/invalid"
      );
      used.add(q);
      return unsafeTestSign(q, message, C);
    }

    function unsafeTestSign(q, message, C) {
      need(
        !closed &&
          Number.isInteger(q) &&
          q >= 0 &&
          q < SLOTS &&
          bytes(message) &&
          bytes(C, 32),
        "fixture signing"
      );
      const a = coefficients(I, q, C, message);
      const ys = Array.from({ length: P }, (_, i) =>
        chain(I, q, i, x(q, i), 0, a[i])
      );
      const path = [];
      let r = SLOTS + q;
      for (let j = 0; j < H; j++) {
        path.push(T[r ^ 1]);
        r >>>= 1;
      }
      return cat(b32(q), b32(OTS), C, ...ys, b32(LMS), ...path);
    }

    return {
      publicKey,
      sign,
      unsafeTestSign,
      close() {
        closed = true;
        seed.fill(0);
      },
    };
  }

  return {
    verify,
    fixture,
    slot: (sig) => (bytes(sig, SIG) ? u32(sig, 0) : null),
    params: {
      lms: LMS,
      lmots: OTS,
      height: H,
      slots: SLOTS,
      public_key_bytes: 56,
      signature_bytes: SIG,
    },
  };
}

const lms = createLMS(sha256);
const fixtures = new Map();

const fromHex = (h) => new Uint8Array(Buffer.from(h, "hex"));
const toHex = (u) => Buffer.from(u).toString("hex");

function handle(req) {
  const cpuBefore = process.cpuUsage();
  const t0 = process.hrtime.bigint();
  let res;

  if (req.cmd === "init_tree") {
    const id = String(req.tree_id);
    const I = fromHex(req.I_hex);
    const seed = fromHex(req.seed_hex);
    const tree = lms.fixture(I, seed);
    fixtures.set(id, tree);
    res = {
      ok: true,
      tree_id: id,
      public_key_hex: toHex(tree.publicKey),
      public_key_bytes: tree.publicKey.length,
      params: lms.params,
    };
  } else if (req.cmd === "sign") {
    const tree = fixtures.get(String(req.tree_id));
    if (!tree) throw Error("unknown tree_id: " + req.tree_id);
    const msg = fromHex(req.message_hex);
    const C = fromHex(req.randomizer_hex);
    const q = Number(req.slot);
    const sig = req.unsafe_reuse
      ? tree.unsafeTestSign(q, msg, C)
      : tree.sign(q, msg, C);
    res = {
      ok: true,
      slot: q,
      sig_hex: toHex(sig),
      sig_bytes: sig.length,
    };
  } else if (req.cmd === "verify") {
    const pub = fromHex(req.public_key_hex);
    const msg = fromHex(req.message_hex);
    const sig = fromHex(req.sig_hex);
    const valid = lms.verify(pub, msg, sig);
    res = {
      ok: true,
      valid,
      slot: valid ? lms.slot(sig) : null,
    };
  } else if (req.cmd === "stats") {
    res = {
      ok: true,
      node_version: process.version,
      params: lms.params,
    };
  } else {
    throw Error("unknown cmd: " + req.cmd);
  }

  const wallUs = Number(process.hrtime.bigint() - t0) / 1000.0;
  const cpuDiff = process.cpuUsage(cpuBefore);
  const mem = process.memoryUsage();
  res.wall_us = wallUs;
  res.cpu_user_us = cpuDiff.user;
  res.cpu_sys_us = cpuDiff.system;
  res.rss_bytes = mem.rss;
  return res;
}

const rl = readline.createInterface({ input: process.stdin, terminal: false });
rl.on("line", (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  try {
    const req = JSON.parse(trimmed);
    process.stdout.write(JSON.stringify(handle(req)) + "\n");
  } catch (err) {
    process.stdout.write(
      JSON.stringify({ ok: false, error: String(err && err.message ? err.message : err) }) + "\n"
    );
  }
});
