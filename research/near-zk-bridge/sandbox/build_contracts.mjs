// Deterministic zero-Cargo compiler for NEAR WASM contracts.
// Compiles pure `#![no_std]` Rust sources directly via `rustc` (zero Cargo.toml, zero external crates)
// to stay 100% compliant with `scripts/check_rust_supply_chain.py`.
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { auditWasmFile } from "./wasm_audit.mjs";

const __dirname = dirname(fileURLToPath(import.meta.url));
export const BUILD_DIR = join(__dirname, ".build");
export const ARTIFACTS_DIR = join(__dirname, "artifacts");

function findRustc() {
  if (process.env.RUSTC_BIN && existsSync(process.env.RUSTC_BIN)) {
    return process.env.RUSTC_BIN;
  }
  const cargoBin = join(homedir(), ".cargo", "bin", process.platform === "win32" ? "rustc.exe" : "rustc");
  if (existsSync(cargoBin)) return cargoBin;
  return "rustc";
}

function resolveRustcInvocation() {
  const rustc = findRustc();
  // Prefer pinned 1.90.0 toolchain (matching repo rust-toolchain.toml) when rustup proxy supports +1.90.0
  const candidates = [
    ["+1.90.0", "--version"],
    ["--version"],
  ];
  for (const args of candidates) {
    try {
      const out = execFileSync(rustc, args, { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim();
      const prefix = args.length === 2 ? [args[0]] : [];
      return { rustc, prefix, version: out };
    } catch {
      // try next
    }
  }
  throw new Error(`Could not invoke rustc (${rustc})`);
}

export function buildContracts() {
  mkdirSync(BUILD_DIR, { recursive: true });
  mkdirSync(ARTIFACTS_DIR, { recursive: true });

  const { rustc, prefix, version } = resolveRustcInvocation();
  const specs = [
    {
      name: "mock_nep141_usdc",
      role: "mock_usdc",
      src: resolve(__dirname, "contracts", "mock_nep141_usdc.rs"),
      out: resolve(BUILD_DIR, "mock_nep141_usdc.wasm"),
    },
    {
      name: "ztb_escrow_vault",
      role: "vault",
      src: resolve(__dirname, "contracts", "ztb_escrow_vault.rs"),
      out: resolve(BUILD_DIR, "ztb_escrow_vault.wasm"),
    },
  ];

  const results = {};
  for (const spec of specs) {
    const args = [
      ...prefix,
      "--edition",
      "2021",
      "--crate-type",
      "cdylib",
      "--target",
      "wasm32-unknown-unknown",
      "-C",
      "opt-level=z",
      "-C",
      "lto=fat",
      "-C",
      "panic=abort",
      "-C",
      "strip=symbols",
      "-C",
      "codegen-units=1",
      "-D",
      "warnings",
      spec.src,
      "-o",
      spec.out,
    ];
    execFileSync(rustc, args, { stdio: "inherit" });
    const audit = auditWasmFile(spec.out, spec.role);
    results[spec.name] = {
      source: `research/near-zk-bridge/sandbox/contracts/${spec.name}.rs`,
      wasm_path: spec.out,
      ...audit,
    };
  }

  const manifest = {
    schema: "ZTB_NEAR_SANDBOX_WASM_MANIFEST_V1",
    compiler: version,
    target: "wasm32-unknown-unknown",
    zero_cargo_toml: true,
    zero_external_crates: true,
    contracts: Object.fromEntries(
      Object.entries(results).map(([k, v]) => [
        k,
        {
          source: v.source,
          byte_length: v.byte_length,
          sha256: v.sha256,
          func_exports: v.func_exports,
          import_count: v.import_count,
          import_modules: v.import_modules,
          w9_no_admin_transfer_or_upgrade_verified: v.w9_no_admin_transfer_or_upgrade_verified,
          audit_passed: v.audit_passed,
        },
      ]),
    ),
  };

  const manifestPath = join(ARTIFACTS_DIR, "wasm_manifest.json");
  writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + "\n");
  return { manifest, results, manifestPath };
}

if (process.argv[1] && resolve(process.argv[1]) === resolve(fileURLToPath(import.meta.url))) {
  const { manifest } = buildContracts();
  console.log(JSON.stringify(manifest, null, 2));
}
