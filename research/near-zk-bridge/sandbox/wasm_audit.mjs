// Pure Node.js WebAssembly binary inspector & W9 export-allowlist auditor.
// Parses WASM Import (section 2) and Export (section 7) sections directly from raw bytes.
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";

export const VAULT_W9_EXPORT_ALLOWLIST = [
  "anchor_tl_statement",
  "anchor_whir_tl_statement",
  "begin_payout",
  "ft_on_transfer",
  "get_candidate",
  "get_exit",
  "new",
  "on_payout_complete",
  "on_whir_anchor_verified",
  "pause",
  "reconcile_reserve",
  "recover_payout_from_receipt",
  "register_verified_exit",
  "submit_btc_header",
  "vault_state",
].sort();

export const MOCK_USDC_EXPORT_ALLOWLIST = [
  "ft_balance_of",
  "ft_metadata",
  "ft_resolve_transfer",
  "ft_total_supply",
  "ft_transfer",
  "ft_transfer_call",
  "mint_test",
  "new",
  "storage_balance_of",
  "storage_deposit",
].sort();

const FORBIDDEN_VAULT_SUBSTRINGS = [
  "admin",
  "withdraw",
  "upgrade",
  "unpause",
  "migrate",
  "sweep",
  "drain",
  "owner",
  "mint",
  "force",
  "set_domain",
  "set_token",
  "set_guardian",
  "deploy",
];

function readUleb128(buf, state) {
  let result = 0;
  let shift = 0;
  while (true) {
    if (state.pos >= buf.length) throw new Error("unexpected EOF in LEB128");
    const b = buf[state.pos++];
    result |= (b & 0x7f) << shift;
    if ((b & 0x80) === 0) return result >>> 0;
    shift += 7;
    if (shift > 35) throw new Error("LEB128 overflow");
  }
}

function readStr(buf, state) {
  const len = readUleb128(buf, state);
  if (state.pos + len > buf.length) throw new Error("unexpected EOF in WASM string");
  const s = buf.subarray(state.pos, state.pos + len).toString("utf8");
  state.pos += len;
  return s;
}

function skipLimits(buf, state) {
  const flags = buf[state.pos++];
  readUleb128(buf, state); // min
  if (flags & 1) readUleb128(buf, state); // max
}

export function inspectWasmBinary(wasmBytes) {
  const buf = Buffer.isBuffer(wasmBytes) ? wasmBytes : Buffer.from(wasmBytes);
  if (
    buf.length < 8 ||
    buf[0] !== 0x00 ||
    buf[1] !== 0x61 ||
    buf[2] !== 0x73 ||
    buf[3] !== 0x6d ||
    buf[4] !== 0x01 ||
    buf[5] !== 0x00 ||
    buf[6] !== 0x00 ||
    buf[7] !== 0x00
  ) {
    throw new Error("invalid WASM magic/version header");
  }

  const state = { pos: 8 };
  const imports = [];
  const exports = [];
  const sections = [];

  while (state.pos < buf.length) {
    const id = buf[state.pos++];
    const size = readUleb128(buf, state);
    const end = state.pos + size;
    if (end > buf.length) throw new Error(`section ${id} truncated`);
    sections.push({ id, size });

    if (id === 2) {
      const count = readUleb128(buf, state);
      for (let i = 0; i < count; i++) {
        const mod = readStr(buf, state);
        const name = readStr(buf, state);
        const kind = buf[state.pos++];
        if (kind === 0) readUleb128(buf, state);
        else if (kind === 1) {
          state.pos++;
          skipLimits(buf, state);
        } else if (kind === 2) {
          skipLimits(buf, state);
        } else if (kind === 3) {
          state.pos += 2;
        } else {
          throw new Error(`unknown import kind ${kind}`);
        }
        imports.push({ module: mod, name, kind });
      }
    } else if (id === 7) {
      const count = readUleb128(buf, state);
      for (let i = 0; i < count; i++) {
        const name = readStr(buf, state);
        const kind = buf[state.pos++];
        const index = readUleb128(buf, state);
        exports.push({
          name,
          kind: ["func", "table", "memory", "global"][kind] ?? `kind_${kind}`,
          index,
        });
      }
    }
    state.pos = end;
  }

  const sha256 = createHash("sha256").update(buf).digest("hex");
  const funcExports = exports.filter((e) => e.kind === "func").map((e) => e.name).sort();
  return {
    byte_length: buf.length,
    sha256,
    sections: sections.length,
    imports,
    exports,
    func_exports: funcExports,
  };
}

export function auditWasmFile(wasmPath, role) {
  const bytes = readFileSync(wasmPath);
  const info = inspectWasmBinary(bytes);
  const errors = [];

  // Every import must be from NEAR's standard "env" module (zero WASI/foreign imports)
  const badImports = info.imports.filter((i) => i.module !== "env");
  if (badImports.length > 0) {
    errors.push(`unexpected non-env imports: ${JSON.stringify(badImports)}`);
  }

  const expected = role === "vault" ? VAULT_W9_EXPORT_ALLOWLIST : MOCK_USDC_EXPORT_ALLOWLIST;
  const extra = info.func_exports.filter((e) => !expected.includes(e));
  const missing = expected.filter((e) => !info.func_exports.includes(e));
  if (extra.length > 0) errors.push(`unexpected function exports: ${extra.join(", ")}`);
  if (missing.length > 0) errors.push(`missing expected function exports: ${missing.join(", ")}`);

  if (role === "vault") {
    for (const fn of info.func_exports) {
      if (fn === "ft_on_transfer") continue;
      for (const bad of FORBIDDEN_VAULT_SUBSTRINGS) {
        if (fn.toLowerCase().includes(bad)) {
          errors.push(`vault export '${fn}' matches forbidden W9 pattern '${bad}'`);
        }
      }
    }
  }

  if (errors.length > 0) {
    throw new Error(`WASM audit FAILED for ${role} (${wasmPath}): ${errors.join("; ")}`);
  }

  return {
    role,
    byte_length: info.byte_length,
    sha256: info.sha256,
    func_exports: info.func_exports,
    import_count: info.imports.length,
    import_modules: [...new Set(info.imports.map((i) => i.module))].sort(),
    w9_no_admin_transfer_or_upgrade_verified: role === "vault" ? true : undefined,
    audit_passed: true,
  };
}

if (process.argv[1] && process.argv[1].endsWith("wasm_audit.mjs") && process.argv.length >= 4) {
  const report = auditWasmFile(process.argv[2], process.argv[3]);
  console.log(JSON.stringify(report, null, 2));
}
