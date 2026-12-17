#!/usr/bin/env bash
# ==============================================================================
# TradeLayer Slot 0x01 — Keyless Post-Quantum Keccak-WHIR Regtest End-to-End Demo
# ==============================================================================
# Runs all 5 stages end-to-end on an isolated local Bitcoin Core regtest node:
#   Stage 1: Isolated regtest bitcoind startup, wallet/addresses, 101-block maturity
#   Stage 2: TradeLayer MLSETTLE issuance + Slot 0x01 ZK_VAULT_CREATE (10,000 locked)
#   Stage 3: Quantized looped-layer NN witness export + Keccak-WHIR proof + telemetry
#   Stage 4: Keyless on-chain ZK_SETTLE broadcast by unprivileged relayer + assertions
#   Stage 5: Adversarial negative checks (nonce=1 replay & nonce=2 +1 amount tamper)
#
# Portable across Linux, macOS, and WSL (supports both `bitcoin-cli` on PATH and
# a built-in pure-Python HTTP JSON-RPC fallback when `bitcoin-cli` is absent).
# ==============================================================================

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
EXPORTER_PY="$SCRIPT_DIR/export_looped_witness.py"

# ------------------------------------------------------------------------------
# CLI Flags & Configurable Defaults
# ------------------------------------------------------------------------------
KEEP_TMP=0
ZK_MODE=0
RPC_PORT="${BITCOIND_RPC_PORT:-}"
RPC_USER="${BITCOIND_RPC_USER:-tlwhir}"
RPC_PASS="${BITCOIND_RPC_PASS:-tlwhir-regtest-pass}"
WALLET_NAME="tl_whir_demo"
CHAIN_ID="REGT"
TOKEN_TICKER="MLSETTLE"
TOKEN_SUPPLY=1000000
VAULT_LOCK_AMOUNT=10000
PAYOUT_A_AMT=500
PAYOUT_B_AMT=300
PAYOUT_C_AMT=200

usage() {
  cat <<'EOF'
Usage: demo_whir_regtest.sh [OPTIONS]

Options:
  --keep              Preserve temporary regtest datadir, proofs, manifests, and logs on exit
  --zk                Enable WHIR Mode::ZeroKnowledge (still Johnson 128-bit Keccak-WHIR)
  --rpc-port <PORT>   Override bitcoind regtest JSON-RPC port (default: auto free port)
  -h, --help          Show this help message

Environment Overrides:
  BITCOIND_BIN        Path to bitcoind binary (auto-detects PATH & WSL Bitcoin 31.1 cache)
  BITCOIN_CLI_BIN     Path to bitcoin-cli (optional; falls back to pure-Python HTTP JSON-RPC)
  FORCE_PY_RPC=1      Force pure-Python HTTP JSON-RPC even if bitcoin-cli is on PATH
  TL_WHIR_BIN         Path to tl-whir-slot01 binary (auto-detects target/release or PATH)
  TL_SLOT01_REPO      Path to TradeLayer-Rust-slot01 checkout (default: ../TradeLayer-Rust-slot01)
  TL_INDEXER_BIN      Path to TradeLayer Slot 0x01 regtest indexer CLI binary
  PYTHON_BIN          Python 3 executable (default: python3 or python)
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --keep) KEEP_TMP=1; shift ;;
    --zk) ZK_MODE=1; shift ;;
    --rpc-port)
      [[ $# -ge 2 ]] || { echo "ERROR: --rpc-port requires an argument" >&2; exit 2; }
      RPC_PORT="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "ERROR: unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

# ------------------------------------------------------------------------------
# Pretty Logging & Assertions
# ------------------------------------------------------------------------------
banner() {
  echo ""
  echo "========================================================================"
  echo "  $1"
  echo "========================================================================"
}

info()  { echo "[INFO]  $*"; }
ok()    { echo "[OK]    $*"; }
fail()  { echo "[FAIL]  $*" >&2; exit 1; }

assert_eq() {
  local label="$1" actual="$2" expected="$3"
  if [[ "$actual" != "$expected" ]]; then
    fail "Assertion failed for ${label}: expected '${expected}', got '${actual}'"
  fi
  ok "Verified ${label} == ${expected}"
}

assert_ne() {
  local label="$1" actual="$2" unexpected="$3"
  if [[ "$actual" == "$unexpected" ]]; then
    fail "Assertion failed for ${label}: value unexpectedly remained '${unexpected}'"
  fi
  ok "Verified ${label} changed (${unexpected:0:16}... -> ${actual:0:16}...)"
}

# ------------------------------------------------------------------------------
# Tool Discovery & WSL Path Interop
# ------------------------------------------------------------------------------
PYTHON_BIN="${PYTHON_BIN:-}"
if [[ -z "$PYTHON_BIN" ]]; then
  if command -v python3 >/dev/null 2>&1; then
    PYTHON_BIN="$(command -v python3)"
  elif command -v python >/dev/null 2>&1; then
    PYTHON_BIN="$(command -v python)"
  else
    fail "Python 3 is required but was not found on PATH"
  fi
fi

BITCOIND_BIN="${BITCOIND_BIN:-}"
if [[ -z "$BITCOIND_BIN" ]]; then
  if command -v bitcoind >/dev/null 2>&1; then
    BITCOIND_BIN="$(command -v bitcoind)"
  elif [[ -n "${HOME:-}" && -x "${HOME}/.cache/pqsb02-core/bitcoin-31.1/bin/bitcoind" ]]; then
    BITCOIND_BIN="${HOME}/.cache/pqsb02-core/bitcoin-31.1/bin/bitcoind"
  else
    fail "bitcoind not found (set BITCOIND_BIN or add bitcoind to PATH)"
  fi
fi

BITCOIN_CLI_BIN="${BITCOIN_CLI_BIN:-}"
if [[ -z "$BITCOIN_CLI_BIN" && "${FORCE_PY_RPC:-0}" != "1" ]]; then
  if command -v bitcoin-cli >/dev/null 2>&1; then
    BITCOIN_CLI_BIN="$(command -v bitcoin-cli)"
  fi
fi

TL_WHIR_BIN="${TL_WHIR_BIN:-${TL_WHIR_SLOT01_BIN:-}}"
if [[ -z "$TL_WHIR_BIN" ]]; then
  for cand in \
    "$REPO_ROOT/target/release/tl-whir-slot01" \
    "$REPO_ROOT/target/release/tl-whir-slot01.exe" \
    "$REPO_ROOT/../tl-whir-slot01/target/release/tl-whir-slot01" \
    "$REPO_ROOT/../tl-whir-slot01/target/release/tl-whir-slot01.exe" \
    "$REPO_ROOT/target/debug/tl-whir-slot01" \
    "$REPO_ROOT/target/debug/tl-whir-slot01.exe" \
    "$(command -v tl-whir-slot01 2>/dev/null || true)"; do
    if [[ -n "$cand" && -x "$cand" ]]; then
      TL_WHIR_BIN="$cand"
      break
    fi
  done
fi
[[ -n "$TL_WHIR_BIN" && -x "$TL_WHIR_BIN" ]] || fail "tl-whir-slot01 binary not found (build with 'cargo build --release' or set TL_WHIR_BIN)"

TL_SLOT01_REPO="${TL_SLOT01_REPO:-$REPO_ROOT/../TradeLayer-Rust-slot01}"
TL_INDEXER_BIN="${TL_INDEXER_BIN:-}"
if [[ -z "$TL_INDEXER_BIN" ]]; then
  for cand in \
    "$REPO_ROOT/target/release/tradelayer-slot01" \
    "$REPO_ROOT/target/release/tradelayer-slot01.exe" \
    "$TL_SLOT01_REPO/target/release/tradelayer-slot01" \
    "$TL_SLOT01_REPO/target/release/tradelayer-slot01.exe" \
    "$TL_SLOT01_REPO/target/release/tradelayer-slot01-regtest" \
    "$TL_SLOT01_REPO/target/release/tradelayer-slot01-regtest.exe" \
    "$TL_SLOT01_REPO/target/release/tl-slot01-indexer" \
    "$TL_SLOT01_REPO/target/release/tl-slot01-indexer.exe" \
    "$REPO_ROOT/target/debug/tradelayer-slot01" \
    "$TL_SLOT01_REPO/target/debug/tradelayer-slot01" \
    "$TL_SLOT01_REPO/target/debug/tradelayer-slot01.exe" \
    "$TL_SLOT01_REPO/target/debug/tradelayer-slot01-regtest" \
    "$TL_SLOT01_REPO/target/debug/tradelayer-slot01-regtest.exe" \
    "$(command -v tradelayer-slot01 2>/dev/null || true)"; do
    if [[ -n "$cand" && -x "$cand" ]]; then
      TL_INDEXER_BIN="$cand"
      break
    fi
  done
fi

is_win_exe() {
  [[ "$1" == *.exe ]]
}

to_bin_path() {
  local bin="$1" path="$2"
  if is_win_exe "$bin" && command -v wslpath >/dev/null 2>&1; then
    wslpath -w "$path"
  else
    printf '%s' "$path"
  fi
}

# Pick an available localhost TCP port if RPC_PORT was not specified
if [[ -z "$RPC_PORT" ]]; then
  RPC_PORT="$("$PYTHON_BIN" -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
fi

# ------------------------------------------------------------------------------
# Stage 1: Isolated Temp Directories, Cleanup Trap & bitcoind Startup
# ------------------------------------------------------------------------------
banner "STAGE 1 — Environment, Regtest Bitcoind & Wallet Setup"

BTC_DATADIR=""
WORK_DIR=""
BITCOIND_PID=""

make_writable_tempdir() {
  local prefix="$1"
  local d=""
  for base in "${TMPDIR:-}" "/tmp" "/dev/shm"; do
    [[ -n "$base" && -d "$base" && -w "$base" ]] || continue
    if d="$(mktemp -d "${base%/}/${prefix}-XXXXXX" 2>/dev/null)"; then
      if touch "$d/.probe" 2>/dev/null; then
        rm -f "$d/.probe"
        printf '%s' "$d"
        return 0
      fi
      rm -rf "$d" 2>/dev/null || true
    fi
  done
  return 1
}

BTC_DATADIR="$(make_writable_tempdir "tl-whir-btc")" || fail "Could not create writable temp dir for bitcoind (tried TMPDIR, /tmp, /dev/shm)"

# If either Rust binary is a Windows .exe running via WSL interop, stage artifacts
# on a Windows-mounted directory so `wslpath -w` produces clean drive-letter paths.
if { is_win_exe "$TL_WHIR_BIN" || { [[ -n "$TL_INDEXER_BIN" ]] && is_win_exe "$TL_INDEXER_BIN"; }; } \
   && command -v wslpath >/dev/null 2>&1; then
  WORK_DIR="$(mktemp -d "$REPO_ROOT/.demo-whir-XXXXXX")"
else
  WORK_DIR="$(make_writable_tempdir "tl-whir-work")" || fail "Could not create writable temp dir for demo artifacts"
fi

SIDECAR_DIR="$WORK_DIR/sidecar"
STATE_DIR="$WORK_DIR/tl-state"
mkdir -p "$SIDECAR_DIR" "$STATE_DIR" "$WORK_DIR/tmp"
export TMPDIR="$WORK_DIR/tmp"
export TL_WHIR_SLOT01_BIN="$(to_bin_path "$TL_WHIR_BIN" "$TL_WHIR_BIN")"
export TL_SLOT01_SIDECAR_DIR="$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR")"

# Pure-Python HTTP JSON-RPC helper (portable fallback when bitcoin-cli is absent)
py_rpc() {
  local wallet="$1" method="$2" params_json="${3:-[]}"
  "$PYTHON_BIN" - "$RPC_PORT" "$RPC_USER" "$RPC_PASS" "$wallet" "$method" "$params_json" <<'PY'
import base64, json, sys, urllib.error, urllib.request

port, user, pw, wallet, method, params_raw = sys.argv[1:7]
url = f"http://127.0.0.1:{port}/" if not wallet else f"http://127.0.0.1:{port}/wallet/{wallet}"
auth = "Basic " + base64.b64encode(f"{user}:{pw}".encode("utf-8")).decode("ascii")
payload = json.dumps({
    "jsonrpc": "1.0",
    "id": "tl-whir-demo",
    "method": method,
    "params": json.loads(params_raw),
}).encode("utf-8")
req = urllib.request.Request(
    url,
    data=payload,
    headers={"Authorization": auth, "Content-Type": "text/plain"},
)
try:
    with urllib.request.urlopen(req, timeout=30) as resp:
        data = json.loads(resp.read().decode("utf-8"))
except urllib.error.HTTPError as exc:
    body = exc.read().decode("utf-8", errors="replace")
    try:
        err = json.loads(body).get("error")
        sys.stderr.write(f"RPC {method} error: {err}\n")
    except Exception:
        sys.stderr.write(f"RPC {method} HTTP {exc.code}: {body}\n")
    sys.exit(1)
if data.get("error") is not None:
    sys.stderr.write(f"RPC {method} error: {data['error']}\n")
    sys.exit(1)
res = data["result"]
if isinstance(res, str):
    print(res)
else:
    print(json.dumps(res))
PY
}

# Dual-mode RPC dispatcher: uses bitcoin-cli if on PATH, else py_rpc
btc_rpc() {
  local wallet="$1" method="$2" params_json="${3:-[]}"
  if [[ -n "$BITCOIN_CLI_BIN" ]]; then
    local cli_args=(-regtest -nosettings "-rpcport=$RPC_PORT" "-rpcuser=$RPC_USER" "-rpcpassword=$RPC_PASS")
    [[ -n "$wallet" ]] && cli_args+=("-rpcwallet=$wallet")
    # Convert JSON params array into bitcoin-cli positional args safely via Python
    "$PYTHON_BIN" - "$BITCOIN_CLI_BIN" "${cli_args[@]}" "$method" "$params_json" <<'PY'
import json, subprocess, sys
cli_and_method = sys.argv[1:-1]
params = json.loads(sys.argv[-1])
cmd = list(cli_and_method)
for p in params:
    if isinstance(p, bool):
        cmd.append("true" if p else "false")
    elif isinstance(p, (dict, list)):
        cmd.append(json.dumps(p))
    else:
        cmd.append(str(p))
proc = subprocess.run(cmd, capture_output=True, text=True)
if proc.returncode != 0:
    sys.stderr.write(proc.stderr)
    sys.exit(proc.returncode)
sys.stdout.write(proc.stdout)
PY
  else
    py_rpc "$wallet" "$method" "$params_json"
  fi
}

cleanup() {
  local exit_code=$?
  set +e
  if [[ -n "${BITCOIND_PID:-}" ]] && kill -0 "$BITCOIND_PID" 2>/dev/null; then
    py_rpc "" "stop" "[]" >/dev/null 2>&1 || kill "$BITCOIND_PID" 2>/dev/null || true
    for _ in $(seq 1 40); do
      kill -0 "$BITCOIND_PID" 2>/dev/null || break
      sleep 0.1
    done
    kill -9 "$BITCOIND_PID" 2>/dev/null || true
    wait "$BITCOIND_PID" 2>/dev/null || true
  fi
  if [[ "$KEEP_TMP" -eq 1 ]]; then
    echo ""
    echo "[KEEP] Preserved regtest datadir : $BTC_DATADIR"
    echo "[KEEP] Preserved demo work dir   : $WORK_DIR"
  else
    [[ -n "${BTC_DATADIR:-}" ]] && rm -rf "$BTC_DATADIR" 2>/dev/null || true
    [[ -n "${WORK_DIR:-}" ]] && rm -rf "$WORK_DIR" 2>/dev/null || true
  fi
  exit "$exit_code"
}
trap cleanup EXIT INT TERM

info "bitcoind       : $BITCOIND_BIN ($("$BITCOIND_BIN" -nosettings -version | head -n 1))"
if [[ -n "$BITCOIN_CLI_BIN" ]]; then
  info "RPC transport  : bitcoin-cli ($BITCOIN_CLI_BIN)"
else
  info "RPC transport  : pure-Python HTTP JSON-RPC (bitcoin-cli not on PATH)"
fi
info "tl-whir-slot01 : $TL_WHIR_BIN"
info "tl-indexer     : ${TL_INDEXER_BIN:-<not found — set TL_INDEXER_BIN or build TradeLayer-Rust-slot01>}"
info "BTC datadir    : $BTC_DATADIR"
info "Demo work dir  : $WORK_DIR"
info "RPC endpoint   : http://127.0.0.1:${RPC_PORT}/"

"$BITCOIND_BIN" -regtest -nosettings \
  -datadir="$BTC_DATADIR" \
  -rpcport="$RPC_PORT" -rpcbind=127.0.0.1 -rpcallowip=127.0.0.1 \
  -rpcuser="$RPC_USER" -rpcpassword="$RPC_PASS" \
  -fallbackfee=0.0001 -txindex=1 -server=1 -listen=0 -daemon=0 \
  >"$BTC_DATADIR/bitcoind.log" 2>&1 &
BITCOIND_PID=$!

# Wait for bitcoind JSON-RPC readiness
RPC_READY=0
for _ in $(seq 1 150); do
  if ! kill -0 "$BITCOIND_PID" 2>/dev/null; then
    echo "--- bitcoind.log ---" >&2
    cat "$BTC_DATADIR/bitcoind.log" >&2 || true
    fail "bitcoind exited unexpectedly during startup"
  fi
  if py_rpc "" "getblockchaininfo" "[]" >/dev/null 2>&1; then
    RPC_READY=1
    break
  fi
  sleep 0.2
done
[[ "$RPC_READY" -eq 1 ]] || fail "Timed out waiting for bitcoind RPC on port $RPC_PORT"

# Create regtest wallet and P2WPKH (bech32) addresses matching TradeLayer admission rules
btc_rpc "" "createwallet" "[\"$WALLET_NAME\"]" >/dev/null
ISSUER_ADDR="$(btc_rpc "$WALLET_NAME" "getnewaddress" '["issuer", "bech32"]')"
PAYEE_A_ADDR="$(btc_rpc "$WALLET_NAME" "getnewaddress" '["payee_a", "bech32"]')"
PAYEE_B_ADDR="$(btc_rpc "$WALLET_NAME" "getnewaddress" '["payee_b", "bech32"]')"
PAYEE_C_ADDR="$(btc_rpc "$WALLET_NAME" "getnewaddress" '["payee_c", "bech32"]')"
RELAYER_ADDR="$(btc_rpc "$WALLET_NAME" "getnewaddress" '["relayer", "bech32"]')"

# Mine 101 blocks to issuer so coinbase outputs mature, then fund unprivileged relayer with 1.0 BTC
btc_rpc "$WALLET_NAME" "generatetoaddress" "[101, \"$ISSUER_ADDR\"]" >/dev/null
btc_rpc "$WALLET_NAME" "sendtoaddress" "[\"$RELAYER_ADDR\", 1.0]" >/dev/null
btc_rpc "$WALLET_NAME" "generatetoaddress" "[1, \"$ISSUER_ADDR\"]" >/dev/null

HEIGHT="$(btc_rpc "" "getblockcount" "[]")"
ok "Regtest chain ready at height $HEIGHT"
info "issuer  : $ISSUER_ADDR"
info "payee_a : $PAYEE_A_ADDR"
info "payee_b : $PAYEE_B_ADDR"
info "payee_c : $PAYEE_C_ADDR"
info "relayer : $RELAYER_ADDR (unprivileged — holds NO vault key)"

# ------------------------------------------------------------------------------
# Helper: Broadcast OP_RETURN strictly from a specific sender address (vin[0])
# ------------------------------------------------------------------------------
broadcast_opreturn_from() {
  local sender_addr="$1" payload_hex="$2"
  local byte_len=$(( ${#payload_hex} / 2 ))
  if [[ "$byte_len" -gt 80 ]]; then
    fail "OP_RETURN payload exceeds 80-byte Bitcoin standardness limit (${byte_len} bytes)"
  fi

  local utxos_json
  utxos_json="$(btc_rpc "$WALLET_NAME" "listunspent" "[1, 9999999, [\"$sender_addr\"]]")"
  local raw_params
  raw_params="$("$PYTHON_BIN" - "$utxos_json" "$sender_addr" "$payload_hex" <<'PY'
import json, sys
utxos = json.loads(sys.argv[1])
sender = sys.argv[2]
payload_hex = sys.argv[3]
# Select largest confirmed spendable UTXO strictly owned by sender_add
utxos = [u for u in utxos if u.get("spendable", True) and float(u["amount"]) >= 0.0005]
if not utxos:
    sys.stderr.write(f"No confirmed spendable UTXO >= 0.0005 BTC for {sender}\n")
    sys.exit(1)
utxos.sort(key=lambda u: float(u["amount"]), reverse=True)
u = utxos[0]
fee = 0.0001
change = round(float(u["amount"]) - fee, 8)
inputs = [{"txid": u["txid"], "vout": u["vout"]}]
outputs = [{"data": payload_hex}, {sender: change}]
print(json.dumps([inputs, outputs]))
PY
)"
  local raw_hex signed_json signed_hex txid
  raw_hex="$(btc_rpc "$WALLET_NAME" "createrawtransaction" "$raw_params")"
  signed_json="$(btc_rpc "$WALLET_NAME" "signrawtransactionwithwallet" "[\"$raw_hex\"]")"
  signed_hex="$("$PYTHON_BIN" - "$signed_json" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
if not d.get("complete"):
    sys.stderr.write(f"Incomplete signature: {d}\n")
    sys.exit(1)
print(d["hex"])
PY
)"
  txid="$(btc_rpc "$WALLET_NAME" "sendrawtransaction" "[\"$signed_hex\"]")"
  printf '%s' "$txid"
}

mine_one_block() {
  btc_rpc "$WALLET_NAME" "generatetoaddress" "[1, \"$ISSUER_ADDR\"]" >/dev/null
}

# ------------------------------------------------------------------------------
# OP_RETURN Binary Frame Encoders (strictly <= 80 bytes)
# ------------------------------------------------------------------------------
encode_issue_hex() {
  local supply="$1" ticker="$2"
  "$PYTHON_BIN" - "$supply" "$ticker" <<'PY'
import sys
supply = int(sys.argv[1])
ticker = sys.argv[2]
alphabet = "0123456789abcdefghijklmnopqrstuvwxyz"
def to_b36(n):
    if n == 0:
        return "0"
    out = []
    while n:
        n, r = divmod(n, 36)
        out.append(alphabet[r])
    return "".join(reversed(out))
# TradeLayer Type 1 (Issue): tl1<initial_tokens_b36>,<ticker>,<whitelist>,<managed>,<backup>,<nft>,<hybrid>,<procedural>
payload = f"tl1{to_b36(supply)},{ticker},,0,,0,0,".encode("ascii")
assert len(payload) <= 80, f"issue payload too large: {len(payload)}"
print(payload.hex())
PY
}

encode_vault_create_hex() {
  local prop_id="$1" amount="$2" slot_id="$3" vk_hash_hex="$4"
  "$PYTHON_BIN" - "$prop_id" "$amount" "$slot_id" "$vk_hash_hex" <<'PY'
import struct, sys
prop_id = int(sys.argv[1])
amount = int(sys.argv[2])
slot_id = int(sys.argv[3])
vk = bytes.fromhex(sys.argv[4])
assert len(vk) == 32
frame = b"tl" + bytes([0x27]) + struct.pack(">IQB", prop_id, amount, slot_id) + vk
assert len(frame) == 48, f"expected 48B ZK_VAULT_CREATE, got {len(frame)}"
print(frame.hex())
PY
}

encode_zk_settle_hex() {
  local vault_id_hex="$1" nonce="$2" proof_hash_hex="$3" payout_commit_hex="$4"
  "$PYTHON_BIN" - "$vault_id_hex" "$nonce" "$proof_hash_hex" "$payout_commit_hex" <<'PY'
import struct, sys
vid = bytes.fromhex(sys.argv[1])
nonce = int(sys.argv[2])
ph = bytes.fromhex(sys.argv[3])
pc = bytes.fromhex(sys.argv[4])
assert len(vid) == 32 and len(ph) == 32 and len(pc) == 32
frame = b"tl" + bytes([0x28]) + vid[:4] + struct.pack(">Q", nonce) + ph + pc
assert len(frame) == 79, f"expected 79B ZK_SETTLE, got {len(frame)}"
print(frame.hex())
PY
}

# ------------------------------------------------------------------------------
# TradeLayer Slot 0x01 Indexer Sync & Query Interface
# (Synced to TradeLayer-Rust-slot01 CLI; overridable via TL_INDEXER_BIN)
# ------------------------------------------------------------------------------
sync_tradelayer() {
  [[ -n "$TL_INDEXER_BIN" && -x "$TL_INDEXER_BIN" ]] || fail \
    "TradeLayer Slot 0x01 indexer binary not found (build TradeLayer-Rust-slot01 or set TL_INDEXER_BIN)"
  "$TL_INDEXER_BIN" sync \
    --rpc-url "http://127.0.0.1:${RPC_PORT}/" \
    --rpc-user "$RPC_USER" \
    --rpc-password "$RPC_PASS" \
    --state-dir "$(to_bin_path "$TL_INDEXER_BIN" "$STATE_DIR")" \
    --sidecar-dir "$(to_bin_path "$TL_INDEXER_BIN" "$SIDECAR_DIR")" \
    --verifier-bin "$(to_bin_path "$TL_INDEXER_BIN" "$TL_WHIR_BIN")" \
    --chain-id "$CHAIN_ID" \
    --verify-timeout-ms 2000
}

query_tradelayer_state() {
  "$TL_INDEXER_BIN" state \
    --state-dir "$(to_bin_path "$TL_INDEXER_BIN" "$STATE_DIR")"
}

json_query() {
  local json_str="$1" expr="$2"
  "$PYTHON_BIN" - "$json_str" "$expr" <<'PY'
import json, sys
data = json.loads(sys.argv[1])
expr = sys.argv[2]
safe_builtins = {"str": str, "list": list, "int": int, "len": len}
val = eval(expr, {"__builtins__": safe_builtins}, {"d": data})
if isinstance(val, (dict, list)):
    print(json.dumps(val))
else:
    print(val)
PY
}

# ------------------------------------------------------------------------------
# Stage 2: TradeLayer Genesis, MLSETTLE Issuance & Slot 0x01 Vault Funding
# ------------------------------------------------------------------------------
banner "STAGE 2 — TradeLayer Token Issuance & Slot 0x01 Vault Funding"

ISSUE_HEX="$(encode_issue_hex "$TOKEN_SUPPLY" "$TOKEN_TICKER")"
info "Broadcasting ${TOKEN_TICKER} issuance (supply=${TOKEN_SUPPLY}, ${#ISSUE_HEX} hex chars = $(( ${#ISSUE_HEX}/2 ))B)..."
ISSUE_TXID="$(broadcast_opreturn_from "$ISSUER_ADDR" "$ISSUE_HEX")"
mine_one_block
ok "Issued ${TOKEN_TICKER} in txid=${ISSUE_TXID}"

sync_tradelayer >/dev/null
STATE_JSON="$(query_tradelayer_state)"
PROPERTY_ID="$(json_query "$STATE_JSON" "d['properties']['${TOKEN_TICKER}']")"
ISSUER_BAL="$(json_query "$STATE_JSON" "d['balances'].get('${ISSUER_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")"
assert_eq "issuer ${TOKEN_TICKER} balance" "$ISSUER_BAL" "$TOKEN_SUPPLY"

# Query deterministic Slot 0x01 Keccak-WHIR vk_hash
ZK_FLAGS=()
if [[ "$ZK_MODE" -eq 1 ]]; then
  ZK_FLAGS+=(--zk)
fi
VK_JSON="$("$TL_WHIR_BIN" vk-hash --witness-size 4096 --layer-dims 64,64 ${ZK_FLAGS[@]+"${ZK_FLAGS[@]}"})"
VK_HASH="$(json_query "$VK_JSON" "d['vk_hash']")"
ok "Derived deterministic Slot 0x01 vk_hash = ${VK_HASH}"

# Broadcast ZK_VAULT_CREATE locking 10,000 MLSETTLE into Slot 0x01 bound to vk_hash
VAULT_CREATE_HEX="$(encode_vault_create_hex "$PROPERTY_ID" "$VAULT_LOCK_AMOUNT" 1 "$VK_HASH")"
info "Broadcasting ZK_VAULT_CREATE (48B OP_RETURN, lock=${VAULT_LOCK_AMOUNT} ${TOKEN_TICKER}, slot=0x01)..."
VAULT_TXID="$(broadcast_opreturn_from "$ISSUER_ADDR" "$VAULT_CREATE_HEX")"
mine_one_block
ok "Confirmed ZK_VAULT_CREATE in txid=${VAULT_TXID}"

sync_tradelayer >/dev/null
STATE_JSON="$(query_tradelayer_state)"
VAULT_ID="$(json_query "$STATE_JSON" "list(d['vaults'].keys())[0]")"
VAULT_BAL="$(json_query "$STATE_JSON" "d['vaults']['${VAULT_ID}']['balance']")"
VAULT_NONCE="$(json_query "$STATE_JSON" "d['vaults']['${VAULT_ID}']['nonce']")"
VAULT_VK="$(json_query "$STATE_JSON" "d['vaults']['${VAULT_ID}']['vk_hash']")"
ISSUER_BAL_POST_LOCK="$(json_query "$STATE_JSON" "d['balances'].get('${ISSUER_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")"

assert_eq "vault locked balance" "$VAULT_BAL" "$VAULT_LOCK_AMOUNT"
assert_eq "vault initial nonce" "$VAULT_NONCE" "0"
assert_eq "vault bound vk_hash" "$VAULT_VK" "$VK_HASH"
assert_eq "issuer remaining balance" "$ISSUER_BAL_POST_LOCK" "$(( TOKEN_SUPPLY - VAULT_LOCK_AMOUNT ))"
ok "Confirmed vault_id = ${VAULT_ID}"

# ------------------------------------------------------------------------------
# Stage 3: Quantized Looped-Layer Model Eval + Keccak-WHIR Proof
# ------------------------------------------------------------------------------
banner "STAGE 3 — Quantized Looped-Layer Model Eval & Keccak-WHIR Proof"

PAYOUTS_SPEC="${PAYEE_A_ADDR}:${PAYOUT_A_AMT},${PAYEE_B_ADDR}:${PAYOUT_B_AMT},${PAYEE_C_ADDR}:${PAYOUT_C_AMT}"
WITNESS_JSON="$WORK_DIR/witness_n1.json"
PI_PRE_JSON="$WORK_DIR/public_inputs_pre_n1.json"
PI_RESOLVED_JSON="$WORK_DIR/public_inputs_resolved_n1.json"
PROOF_BIN="$WORK_DIR/slot01_n1.proof"
META_JSON="$WORK_DIR/slot01_n1.meta.json"

info "Running quantized 4x-looped 64x64 neural network witness exporter..."
EXPORT_SUMMARY="$("$PYTHON_BIN" "$EXPORTER_PY" \
  --vault-id "$VAULT_ID" \
  --nonce 1 \
  --property-id "$PROPERTY_ID" \
  --payouts "$PAYOUTS_SPEC" \
  --chain-id "$CHAIN_ID" \
  --num-vars 12 \
  --vk-hash "$VK_HASH" \
  --out-witness "$WITNESS_JSON" \
  --out-public-inputs "$PI_PRE_JSON" \
  --skip-claimed-eval \
  ${ZK_FLAGS[@]+"${ZK_FLAGS[@]}"})"
ok "Exported 2^12 Goldilocks witness ($(json_query "$EXPORT_SUMMARY" "d['export_ms']") ms)"

info "Generating Slot 0x01 Keccak-WHIR (Johnson, 128-bit) proof..."
"$TL_WHIR_BIN" prove \
  --witness "$(to_bin_path "$TL_WHIR_BIN" "$WITNESS_JSON")" \
  --public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$PI_PRE_JSON")" \
  --out-proof "$(to_bin_path "$TL_WHIR_BIN" "$PROOF_BIN")" \
  --out-meta "$(to_bin_path "$TL_WHIR_BIN" "$META_JSON")" \
  --out-public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$PI_RESOLVED_JSON")" \
  ${ZK_FLAGS[@]+"${ZK_FLAGS[@]}"} >/dev/null

META_CONTENT="$(cat "$META_JSON")"
PROOF_HASH="$(json_query "$META_CONTENT" "d['proof_hash']")"
PAYOUT_COMMIT="$(json_query "$META_CONTENT" "d['payout_commitment']")"
PROOF_BYTES="$(json_query "$META_CONTENT" "d['proof_bytes_len']")"
PROVER_MS="$(json_query "$META_CONTENT" "f\"{d['prover_ms']:.2f}\"")"
VERIFIER_MS="$(json_query "$META_CONTENT" "f\"{d['verifier_ms']:.2f}\"")"
PROOF_KIB="$(json_query "$META_CONTENT" "f\"{d['proof_bytes_len'] / 1024.0:.2f}\"")"
WHIR_MODE="$(json_query "$META_CONTENT" "d['mode']")"
HASH_PRIM="$(json_query "$META_CONTENT" "d['hash_primitive']")"
DECODE_REGIME="$(json_query "$META_CONTENT" "d['decoding_regime']")"
SEC_BITS="$(json_query "$META_CONTENT" "d['security_bits']")"
WITNESS_LEN="$(json_query "$META_CONTENT" "d['witness_size']")"

# Populate TradeLayer content-addressed sidecar directory keyed by proof_hash
cp "$PROOF_BIN" "$SIDECAR_DIR/${PROOF_HASH}.proof"
cp "$PI_RESOLVED_JSON" "$SIDECAR_DIR/${PROOF_HASH}.manifest.json"

# Standalone verifier sanity check on the staged sidecar files
"$TL_WHIR_BIN" verify \
  --vk-hash "$VK_HASH" \
  --public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${PROOF_HASH}.manifest.json")" \
  --proof "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${PROOF_HASH}.proof")" \
  --expected-proof-hash "$PROOF_HASH" \
  ${ZK_FLAGS[@]+"${ZK_FLAGS[@]}"} >/dev/null

cat <<EOF

+----------------------------------------------------------------------+
|  TradeLayer Slot 0x01 — Post-Quantum Keccak-WHIR Proof Telemetry     |
+----------------------------------------------------------------------+
|  Decoding Regime : ${DECODE_REGIME} (${SEC_BITS}-bit provable)
|  Hash Primitive  : ${HASH_PRIM}
|  WHIR Mode       : ${WHIR_MODE}
|  Witness Size    : 2^12 elements (${WITNESS_LEN})
|  Proof Size      : ${PROOF_BYTES} bytes (${PROOF_KIB} KiB)
|  Prover Time     : ${PROVER_MS} ms
|  Verifier Time   : ${VERIFIER_MS} ms
|  VK Hash         : ${VK_HASH}
|  Proof Hash      : ${PROOF_HASH}
|  Payout Commit   : ${PAYOUT_COMMIT}
+----------------------------------------------------------------------+

EOF

# ------------------------------------------------------------------------------
# Stage 4: Keyless On-Chain Settlement (Unprivileged Relayer)
# ------------------------------------------------------------------------------
banner "STAGE 4 — Keyless On-Chain Settlement (Unprivileged Relayer)"

STATE_BEFORE="$(query_tradelayer_state)"
MAIN_HASH_BEFORE="$(json_query "$STATE_BEFORE" "d['main_hash']")"
info "Consensus main_hash BEFORE settlement : ${MAIN_HASH_BEFORE}"

SETTLE_HEX="$(encode_zk_settle_hex "$VAULT_ID" 1 "$PROOF_HASH" "$PAYOUT_COMMIT")"
info "Broadcasting ZK_SETTLE (79B OP_RETURN, nonce=1) from UNPRIVILEGED relayer (${RELAYER_ADDR})..."
SETTLE_TXID="$(broadcast_opreturn_from "$RELAYER_ADDR" "$SETTLE_HEX")"
mine_one_block
ok "Confirmed ZK_SETTLE in txid=${SETTLE_TXID}"

sync_tradelayer >/dev/null
STATE_AFTER="$(query_tradelayer_state)"
MAIN_HASH_AFTER="$(json_query "$STATE_AFTER" "d['main_hash']")"

VAULT_BAL_AFTER="$(json_query "$STATE_AFTER" "d['vaults']['${VAULT_ID}']['balance']")"
VAULT_NONCE_AFTER="$(json_query "$STATE_AFTER" "d['vaults']['${VAULT_ID}']['nonce']")"
BAL_A="$(json_query "$STATE_AFTER" "d['balances'].get('${PAYEE_A_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")"
BAL_B="$(json_query "$STATE_AFTER" "d['balances'].get('${PAYEE_B_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")"
BAL_C="$(json_query "$STATE_AFTER" "d['balances'].get('${PAYEE_C_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")"

assert_eq "post-settlement vault balance" "$VAULT_BAL_AFTER" "9000"
assert_eq "post-settlement payee_a balance" "$BAL_A" "$PAYOUT_A_AMT"
assert_eq "post-settlement payee_b balance" "$BAL_B" "$PAYOUT_B_AMT"
assert_eq "post-settlement payee_c balance" "$BAL_C" "$PAYOUT_C_AMT"
assert_eq "post-settlement vault.nonce" "$VAULT_NONCE_AFTER" "1"
assert_ne "consensus main_hash" "$MAIN_HASH_AFTER" "$MAIN_HASH_BEFORE"
info "Consensus main_hash AFTER settlement  : ${MAIN_HASH_AFTER}"

# ------------------------------------------------------------------------------
# Stage 5: Adversarial Negative Checks
# ------------------------------------------------------------------------------
banner "STAGE 5 — Adversarial Negative Checks (Replay & +1 Payout Tamper)"

# 5A: Replay attack — re-broadcast identical ZK_SETTLE with nonce=1
info "[Attack 5A] Broadcasting duplicate ZK_SETTLE replaying nonce=1..."
REPLAY_TXID="$(broadcast_opreturn_from "$RELAYER_ADDR" "$SETTLE_HEX")"
mine_one_block
sync_tradelayer >/dev/null
STATE_REPLAY="$(query_tradelayer_state)"

assert_eq "replay check: vault balance unchanged" "$(json_query "$STATE_REPLAY" "d['vaults']['${VAULT_ID}']['balance']")" "9000"
assert_eq "replay check: payee_a unchanged"       "$(json_query "$STATE_REPLAY" "d['balances'].get('${PAYEE_A_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "$PAYOUT_A_AMT"
assert_eq "replay check: payee_b unchanged"       "$(json_query "$STATE_REPLAY" "d['balances'].get('${PAYEE_B_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "$PAYOUT_B_AMT"
assert_eq "replay check: payee_c unchanged"       "$(json_query "$STATE_REPLAY" "d['balances'].get('${PAYEE_C_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "$PAYOUT_C_AMT"
assert_eq "replay check: vault.nonce unchanged"   "$(json_query "$STATE_REPLAY" "d['vaults']['${VAULT_ID}']['nonce']")" "1"
assert_eq "replay check: main_hash unchanged"     "$(json_query "$STATE_REPLAY" "d['main_hash']")" "$MAIN_HASH_AFTER"
ok "Attack 5A REJECTED cleanly (txid=${REPLAY_TXID})"

# 5B: Tampered payout attack — nonce=2 reusing proof_hash but payee_a altered 500 -> 501 (+1)
info "[Attack 5B] Broadcasting tampered ZK_SETTLE (nonce=2, same proof_hash, payee_a=501 [+1])..."
TAMPER_COMMIT="$("$PYTHON_BIN" - "$SCRIPT_DIR" "$PAYEE_A_ADDR" "$PAYEE_B_ADDR" "$PAYEE_C_ADDR" "$PROPERTY_ID" <<'PY'
import sys
sys.path.insert(0, sys.argv[1])
import export_looped_witness as exp
a, b, c, prop = sys.argv[2], sys.argv[3], sys.argv[4], int(sys.argv[5])
payouts = [
    {"address": a, "property_id": prop, "amount": 501},
    {"address": b, "property_id": prop, "amount": 300},
    {"address": c, "property_id": prop, "amount": 200},
]
print(exp.compute_payout_commitment(payouts).hex())
PY
)"

# Also verify directly that tl-whir-slot01 rejects the tampered public inputs with this proof
TAMPER_PI_JSON="$WORK_DIR/tampered_pi_n2.json"
"$PYTHON_BIN" - "$PI_RESOLVED_JSON" "$TAMPER_PI_JSON" "$PAYEE_A_ADDR" "$TAMPER_COMMIT" <<'PY'
import json, sys
src, dst, addr_a, tamper_commit = sys.argv[1:5]
with open(src, "r", encoding="utf-8") as fh:
    d = json.load(fh)
d["nonce"] = 2
for p in d["payouts"]:
    if p["address"] == addr_a:
        p["amount"] = 501
d["payout_commitment"] = tamper_commit
with open(dst, "w", encoding="utf-8", newline="\n") as fh:
    json.dump(d, fh, indent=2)
PY

if "$TL_WHIR_BIN" verify \
  --vk-hash "$VK_HASH" \
  --public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$TAMPER_PI_JSON")" \
  --proof "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${PROOF_HASH}.proof")" \
  ${ZK_FLAGS[@]+"${ZK_FLAGS[@]}"} >/dev/null 2>&1; then
  fail "CRITICAL: tl-whir-slot01 verify unexpectedly accepted tampered (+1) payout!"
fi
ok "Confirmed standalone Keccak-WHIR verifier rejects +1 tampered payout"

TAMPER_SETTLE_HEX="$(encode_zk_settle_hex "$VAULT_ID" 2 "$PROOF_HASH" "$TAMPER_COMMIT")"
TAMPER_TXID="$(broadcast_opreturn_from "$RELAYER_ADDR" "$TAMPER_SETTLE_HEX")"
mine_one_block
sync_tradelayer >/dev/null
STATE_TAMPER="$(query_tradelayer_state)"

assert_eq "tamper check: vault balance unchanged" "$(json_query "$STATE_TAMPER" "d['vaults']['${VAULT_ID}']['balance']")" "9000"
assert_eq "tamper check: payee_a unchanged"       "$(json_query "$STATE_TAMPER" "d['balances'].get('${PAYEE_A_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "$PAYOUT_A_AMT"
assert_eq "tamper check: payee_b unchanged"       "$(json_query "$STATE_TAMPER" "d['balances'].get('${PAYEE_B_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "$PAYOUT_B_AMT"
assert_eq "tamper check: payee_c unchanged"       "$(json_query "$STATE_TAMPER" "d['balances'].get('${PAYEE_C_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "$PAYOUT_C_AMT"
assert_eq "tamper check: vault.nonce unchanged"   "$(json_query "$STATE_TAMPER" "d['vaults']['${VAULT_ID}']['nonce']")" "1"
assert_eq "tamper check: main_hash unchanged"     "$(json_query "$STATE_TAMPER" "d['main_hash']")" "$MAIN_HASH_AFTER"
ok "Attack 5B REJECTED cleanly (txid=${TAMPER_TXID})"

echo ""
echo "DEMO PASSED: Keyless Keccak-WHIR Slot 0x01 settlement verified on regtest."
exit 0
