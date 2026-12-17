#!/usr/bin/env bash
# ==============================================================================
# TradeLayer Slot 0x01 — Hardened Post-Quantum Keccak-WHIR Regtest Demo
# ==============================================================================
# Runs all 5 hardened stages end-to-end on an isolated local Bitcoin Core regtest:
#   Stage 1: Isolated regtest bitcoind, 5 P2WPKH addresses, 101+ blocks, relayer funding
#   Stage 2: MLSETTLE issuance + vault-setup witness commit (pinned root, lf_hash,
#            predicate, hardened vk_hash) + sidecar policy/lf staging + ZK_VAULT_CREATE
#   Stage 3: Hardened Keccak-WHIR proof for nonce=1 + investor telemetry banner
#   Stage 4: Keyless settlements from unprivileged relayer:
#              - nonce=1 via compact 79-byte ZK_SETTLE(vault_seq_id=1)
#              - nonce=2 via full 107-byte ZK_SETTLE(vault_id) reusing same pinned root
#   Stage 5: 4 live regtest adversarial checks (all reject with zero state change):
#              - 5A: Rogue dummy-witness attack (same passing eval, wrong Merkle root)
#              - 5B: Rogue LinearForm attack (1-element mutation -> linear_form_hash mismatch)
#              - 5C: Duplicate nonce=1 replay attack
#              - 5D: +1 payout tamper attack (nonce=3 reusing nonce=1 proof_hash)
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

# Nonce 1 payout batch (total 1,000 -> vault 9,000)
N1_A=500
N1_B=300
N1_C=200

# Nonce 2 payout batch (total 200 -> vault 8,800; cumulative payees 600 / 350 / 250)
N2_A=100
N2_B=50
N2_C=50

usage() {
  cat <<'EOF'
Usage: demo_whir_regtest.sh [OPTIONS]

Options:
  --keep              Preserve temporary regtest datadir, proofs, policies, and logs on exit
  --zk                Enable WHIR Mode::ZeroKnowledge (still Johnson 128-bit Keccak-WHIR)
  --rpc-port <PORT>   Override bitcoind regtest JSON-RPC port (default: auto free port)
  -h, --help          Show this help message

Environment Overrides:
  BITCOIND_BIN        Path to bitcoind binary (default: auto-detect `bitcoind` on PATH)
  BITCOIN_CLI_BIN     Path to bitcoin-cli (optional; falls back to pure-Python HTTP JSON-RPC)
  FORCE_PY_RPC=1      Force pure-Python HTTP JSON-RPC even if bitcoin-cli is on PATH
  TL_WHIR_BIN         Path to tl-whir-slot01 binary (default: target/release or PATH)
  TL_SLOT01_REPO      Path to TradeLayer-Rust-slot01 checkout (default: ../TradeLayer-Rust-slot01)
  TL_INDEXER_BIN      Path to tradelayer-slot01 binary (default: $TL_SLOT01_REPO/target/release)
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
# Portable Tool Discovery (No Hardcoded Personal Paths)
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
  else
    fail "bitcoind not found on PATH (install Bitcoin Core or set BITCOIND_BIN=/path/to/bitcoind)"
  fi
fi
[[ -x "$BITCOIND_BIN" ]] || fail "BITCOIND_BIN is not executable: $BITCOIND_BIN"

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
    "$REPO_ROOT/../tl-whir-slot01/target/debug/tl-whir-slot01" \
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
    "$REPO_ROOT/target/debug/tradelayer-slot01" \
    "$TL_SLOT01_REPO/target/debug/tradelayer-slot01" \
    "$TL_SLOT01_REPO/target/debug/tradelayer-slot01.exe" \
    "$(command -v tradelayer-slot01 2>/dev/null || true)"; do
    if [[ -n "$cand" && -x "$cand" ]]; then
      TL_INDEXER_BIN="$cand"
      break
    fi
  done
fi
[[ -n "$TL_INDEXER_BIN" && -x "$TL_INDEXER_BIN" ]] || fail "tradelayer-slot01 binary not found (build TradeLayer-Rust-slot01 or set TL_INDEXER_BIN)"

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

if { is_win_exe "$TL_WHIR_BIN" || is_win_exe "$TL_INDEXER_BIN"; } \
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
info "tl-indexer     : $TL_INDEXER_BIN"
info "BTC datadir    : $BTC_DATADIR"
info "Demo work dir  : $WORK_DIR"
info "RPC endpoint   : http://127.0.0.1:${RPC_PORT}/"

"$BITCOIND_BIN" -regtest -nosettings \
  -datadir="$BTC_DATADIR" \
  -rpcport="$RPC_PORT" -rpcbind=127.0.0.1 -rpcallowip=127.0.0.1 \
  -rpcuser="$RPC_USER" -rpcpassword="$RPC_PASS" \
  -fallbackfee=0.0001 -datacarriersize=256 -txindex=1 -server=1 -listen=0 -daemon=0 \
  >"$BTC_DATADIR/bitcoind.log" 2>&1 &
BITCOIND_PID=$!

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

btc_rpc "" "createwallet" "[\"$WALLET_NAME\"]" >/dev/null
ISSUER_ADDR="$(btc_rpc "$WALLET_NAME" "getnewaddress" '["issuer", "bech32"]')"
PAYEE_A_ADDR="$(btc_rpc "$WALLET_NAME" "getnewaddress" '["payee_a", "bech32"]')"
PAYEE_B_ADDR="$(btc_rpc "$WALLET_NAME" "getnewaddress" '["payee_b", "bech32"]')"
PAYEE_C_ADDR="$(btc_rpc "$WALLET_NAME" "getnewaddress" '["payee_c", "bech32"]')"
RELAYER_ADDR="$(btc_rpc "$WALLET_NAME" "getnewaddress" '["relayer", "bech32"]')"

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
# Helpers: OP_RETURN Broadcast, Binary Frame Encoding & TradeLayer Indexer CLI
# ------------------------------------------------------------------------------
broadcast_opreturn_from() {
  local sender_addr="$1" payload_hex="$2" max_bytes="${3:-80}"
  local byte_len=$(( ${#payload_hex} / 2 ))
  if [[ "$byte_len" -gt "$max_bytes" ]]; then
    fail "OP_RETURN payload exceeds ${max_bytes}-byte limit (${byte_len} bytes)"
  fi

  local utxos_json
  utxos_json="$(btc_rpc "$WALLET_NAME" "listunspent" "[1, 9999999, [\"$sender_addr\"]]")"
  local raw_params
  raw_params="$("$PYTHON_BIN" - "$utxos_json" "$sender_addr" "$payload_hex" <<'PY'
import json, sys
utxos = json.loads(sys.argv[1])
sender = sys.argv[2]
payload_hex = sys.argv[3]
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

encode_zk_settle_seq_hex() {
  local vault_seq_id="$1" nonce="$2" proof_hash_hex="$3" payout_commit_hex="$4"
  "$PYTHON_BIN" - "$vault_seq_id" "$nonce" "$proof_hash_hex" "$payout_commit_hex" <<'PY'
import struct, sys
seq_id = int(sys.argv[1])
nonce = int(sys.argv[2])
ph = bytes.fromhex(sys.argv[3])
pc = bytes.fromhex(sys.argv[4])
assert 1 <= seq_id < (1 << 32) and len(ph) == 32 and len(pc) == 32
frame = b"tl" + bytes([0x28]) + struct.pack(">IQ", seq_id, nonce) + ph + pc
assert len(frame) == 79, f"expected 79B compact ZK_SETTLE, got {len(frame)}"
print(frame.hex())
PY
}

encode_zk_settle_full_hex() {
  local vault_id_hex="$1" nonce="$2" proof_hash_hex="$3" payout_commit_hex="$4"
  "$PYTHON_BIN" - "$vault_id_hex" "$nonce" "$proof_hash_hex" "$payout_commit_hex" <<'PY'
import struct, sys
vid = bytes.fromhex(sys.argv[1])
nonce = int(sys.argv[2])
ph = bytes.fromhex(sys.argv[3])
pc = bytes.fromhex(sys.argv[4])
assert len(vid) == 32 and len(ph) == 32 and len(pc) == 32
frame = b"tl" + bytes([0x28]) + vid + struct.pack(">Q", nonce) + ph + pc
assert len(frame) == 107, f"expected 107B full ZK_SETTLE, got {len(frame)}"
print(frame.hex())
PY
}

sync_tradelayer() {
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
# Stage 2: MLSETTLE Issuance, Policy-Pinned Commit & Slot 0x01 Vault Funding
# ------------------------------------------------------------------------------
banner "STAGE 2 — MLSETTLE Issuance, Policy-Pinned Commit & Vault Funding"

ISSUE_HEX="$(encode_issue_hex "$TOKEN_SUPPLY" "$TOKEN_TICKER")"
info "Broadcasting ${TOKEN_TICKER} issuance (supply=${TOKEN_SUPPLY}, $(( ${#ISSUE_HEX}/2 ))B OP_RETURN)..."
ISSUE_TXID="$(broadcast_opreturn_from "$ISSUER_ADDR" "$ISSUE_HEX" 80)"
mine_one_block
ok "Issued ${TOKEN_TICKER} in txid=${ISSUE_TXID}"

sync_tradelayer >/dev/null
STATE_JSON="$(query_tradelayer_state)"
PROPERTY_ID="$(json_query "$STATE_JSON" "d['properties']['${TOKEN_TICKER}']")"
ISSUER_BAL="$(json_query "$STATE_JSON" "d['balances'].get('${ISSUER_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")"
assert_eq "issuer ${TOKEN_TICKER} balance" "$ISSUER_BAL" "$TOKEN_SUPPLY"

# Vault setup: evaluate quantized looped-layer NN once & commit policy-pinned WHIR root
ZK_FLAGS=()
if [[ "$ZK_MODE" -eq 1 ]]; then
  ZK_FLAGS+=(--zk)
fi

WITNESS_JSON="$WORK_DIR/vault_witness.json"
PRED_JSON="$WORK_DIR/vault_predicate.json"
POLICY_JSON="$WORK_DIR/vault_policy.json"
LF_JSON="$WORK_DIR/vault_lf.json"
PROVER_STATE_BIN="$WORK_DIR/vault_prover.state.bin"

info "Exporting quantized 4x-looped 64x64 NN witness, base-field LinearForm, and SignedBaseFieldRange predicate..."
EXPORT_SETUP="$( "$PYTHON_BIN" "$EXPORTER_PY" \
  --out-witness "$WITNESS_JSON" \
  --out-predicate "$PRED_JSON" \
  --num-vars 12 \
  --linear-form covector )"
HONEST_EVAL_C0="$(json_query "$EXPORT_SETUP" "d['eval_c0']")"
HONEST_EVAL_SIGNED="$(json_query "$EXPORT_SETUP" "d['eval_signed_i64']")"
ok "Vault setup witness exported ($(json_query "$EXPORT_SETUP" "d['export_ms']") ms, signed_eval=${HONEST_EVAL_SIGNED})"

info "Running tl-whir-slot01 commit (pinning Keccak Merkle root, LinearForm hash, and predicate into vk_hash)..."
COMMIT_JSON="$("$TL_WHIR_BIN" commit \
  --witness "$(to_bin_path "$TL_WHIR_BIN" "$WITNESS_JSON")" \
  --predicate "$(to_bin_path "$TL_WHIR_BIN" "$PRED_JSON")" \
  ${ZK_FLAGS[@]+"${ZK_FLAGS[@]}"} \
  --out-policy "$(to_bin_path "$TL_WHIR_BIN" "$POLICY_JSON")" \
  --out-linear-form "$(to_bin_path "$TL_WHIR_BIN" "$LF_JSON")" \
  --out-prover-state "$(to_bin_path "$TL_WHIR_BIN" "$PROVER_STATE_BIN")")"

VK_HASH="$(json_query "$COMMIT_JSON" "d['vk_hash']")"
PINNED_ROOT="$(json_query "$COMMIT_JSON" "d['pinned_commitment_root']")"
LF_HASH="$(json_query "$COMMIT_JSON" "d['linear_form_hash']")"
COMMIT_EVAL_C0="$(json_query "$COMMIT_JSON" "d['eval_preview_limbs'][0]")"
COMMIT_EVAL_C1="$(json_query "$COMMIT_JSON" "d['eval_preview_limbs'][1]")"
COMMIT_EVAL_C2="$(json_query "$COMMIT_JSON" "d['eval_preview_limbs'][2]")"

assert_eq "commit base-field eval c0" "$COMMIT_EVAL_C0" "$HONEST_EVAL_C0"
assert_eq "commit extension limb c1"  "$COMMIT_EVAL_C1" "0"
assert_eq "commit extension limb c2"  "$COMMIT_EVAL_C2" "0"

# Stage content-addressed policy & fixed linear form once in TradeLayer sidecar directory
cp "$POLICY_JSON" "$SIDECAR_DIR/${VK_HASH}.policy.json"
cp "$LF_JSON" "$SIDECAR_DIR/${LF_HASH}.lf.json"
ok "Staged sidecar policy (${VK_HASH:0:16}....policy.json) & fixed linear form (${LF_HASH:0:16}....lf.json)"

# Broadcast ZK_VAULT_CREATE locking 10,000 MLSETTLE bound to hardened vk_hash
VAULT_CREATE_HEX="$(encode_vault_create_hex "$PROPERTY_ID" "$VAULT_LOCK_AMOUNT" 1 "$VK_HASH")"
info "Broadcasting ZK_VAULT_CREATE (48B OP_RETURN, lock=${VAULT_LOCK_AMOUNT} ${TOKEN_TICKER}, slot=0x01)..."
VAULT_TXID="$(broadcast_opreturn_from "$ISSUER_ADDR" "$VAULT_CREATE_HEX" 80)"
mine_one_block
ok "Confirmed ZK_VAULT_CREATE in txid=${VAULT_TXID}"

sync_tradelayer >/dev/null
STATE_JSON="$(query_tradelayer_state)"
VAULT_ID="$(json_query "$STATE_JSON" "list(d['vaults'].keys())[0]")"
VAULT_SEQ_ID="$(json_query "$STATE_JSON" "d['vaults']['${VAULT_ID}']['seq_id']")"
NEXT_VAULT_SEQ_ID="$(json_query "$STATE_JSON" "d['next_vault_seq_id']")"
VAULT_BAL="$(json_query "$STATE_JSON" "d['vaults']['${VAULT_ID}']['balance']")"
VAULT_NONCE="$(json_query "$STATE_JSON" "d['vaults']['${VAULT_ID}']['nonce']")"
VAULT_VK="$(json_query "$STATE_JSON" "d['vaults']['${VAULT_ID}']['vk_hash']")"
ISSUER_BAL_POST_LOCK="$(json_query "$STATE_JSON" "d['balances'].get('${ISSUER_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")"

assert_eq "vault_seq_id"             "$VAULT_SEQ_ID" "1"
assert_eq "next_vault_seq_id"        "$NEXT_VAULT_SEQ_ID" "2"
assert_eq "vault locked balance"     "$VAULT_BAL" "$VAULT_LOCK_AMOUNT"
assert_eq "vault initial nonce"      "$VAULT_NONCE" "0"
assert_eq "vault bound vk_hash"      "$VAULT_VK" "$VK_HASH"
assert_eq "issuer remaining balance" "$ISSUER_BAL_POST_LOCK" "$(( TOKEN_SUPPLY - VAULT_LOCK_AMOUNT ))"
ok "Confirmed vault_seq_id=${VAULT_SEQ_ID}, vault_id=${VAULT_ID}"

# ------------------------------------------------------------------------------
# Stage 3: Hardened Keccak-WHIR Proof Generation (nonce=1) & Telemetry Banner
# ------------------------------------------------------------------------------
banner "STAGE 3 — Hardened Keccak-WHIR Proof Generation (nonce=1)"

PAYOUTS_N1="${PAYEE_A_ADDR}:${N1_A},${PAYEE_B_ADDR}:${N1_B},${PAYEE_C_ADDR}:${N1_C}"
PI_PRE_N1="$WORK_DIR/pi_pre_n1.json"
PI_RES_N1="$WORK_DIR/pi_res_n1.json"
PROOF_N1="$WORK_DIR/slot01_n1.proof"
META_N1="$WORK_DIR/slot01_n1.meta.json"

"$PYTHON_BIN" "$EXPORTER_PY" \
  --vault-id "$VAULT_ID" \
  --nonce 1 \
  --property-id "$PROPERTY_ID" \
  --payouts "$PAYOUTS_N1" \
  --chain-id "$CHAIN_ID" \
  --vk-hash "$VK_HASH" \
  --out-public-inputs "$PI_PRE_N1" >/dev/null

info "Generating hardened Slot 0x01 Keccak-WHIR proof for nonce=1..."
"$TL_WHIR_BIN" prove \
  --policy "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${VK_HASH}.policy.json")" \
  --linear-form "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${LF_HASH}.lf.json")" \
  --prover-state "$(to_bin_path "$TL_WHIR_BIN" "$PROVER_STATE_BIN")" \
  --public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$PI_PRE_N1")" \
  --out-proof "$(to_bin_path "$TL_WHIR_BIN" "$PROOF_N1")" \
  --out-meta "$(to_bin_path "$TL_WHIR_BIN" "$META_N1")" \
  --out-public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$PI_RES_N1")" >/dev/null

META1_CONTENT="$(cat "$META_N1")"
PROOF1_HASH="$(json_query "$META1_CONTENT" "d['proof_hash']")"
PAYOUT1_COMMIT="$(json_query "$META1_CONTENT" "d['payout_commitment']")"
PROOF1_BYTES="$(json_query "$META1_CONTENT" "d['proof_bytes_len']")"
PROVER1_MS="$(json_query "$META1_CONTENT" "f\"{d['prover_ms']:.2f}\"")"
VERIFIER1_MS="$(json_query "$META1_CONTENT" "f\"{d['verifier_ms']:.2f}\"")"
PROOF1_KIB="$(json_query "$META1_CONTENT" "f\"{d['proof_bytes_len'] / 1024.0:.2f}\"")"
WHIR_MODE="$(json_query "$META1_CONTENT" "d['mode']")"
HASH_PRIM="$(json_query "$META1_CONTENT" "d['hash_primitive']")"
DECODE_REGIME="$(json_query "$META1_CONTENT" "d['decoding_regime']")"
SEC_BITS="$(json_query "$META1_CONTENT" "d['security_bits']")"
WITNESS_LEN="$(json_query "$META1_CONTENT" "d['witness_size']")"

cp "$PROOF_N1" "$SIDECAR_DIR/${PROOF1_HASH}.proof"
cp "$PI_RES_N1" "$SIDECAR_DIR/${PROOF1_HASH}.manifest.json"

"$TL_WHIR_BIN" verify \
  --vk-hash "$VK_HASH" \
  --policy "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${VK_HASH}.policy.json")" \
  --linear-form "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${LF_HASH}.lf.json")" \
  --public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${PROOF1_HASH}.manifest.json")" \
  --proof "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${PROOF1_HASH}.proof")" \
  --expected-proof-hash "$PROOF1_HASH" >/dev/null

cat <<EOF

+----------------------------------------------------------------------+
|  TradeLayer Slot 0x01 — Hardened Keccak-WHIR Proof Telemetry         |
+----------------------------------------------------------------------+
|  Decoding Regime : ${DECODE_REGIME} (${SEC_BITS}-bit provable)
|  Hash Primitive  : ${HASH_PRIM}
|  WHIR Mode       : ${WHIR_MODE}
|  Witness Size    : 2^12 elements (${WITNESS_LEN})
|  Proof Size      : ${PROOF1_BYTES} bytes (${PROOF1_KIB} KiB)
|  Prover Time     : ${PROVER1_MS} ms
|  Verifier Time   : ${VERIFIER1_MS} ms
|  Pinned Root     : ${PINNED_ROOT}
|  LinearForm Hash : ${LF_HASH}
|  VK Hash         : ${VK_HASH}
|  Proof Hash      : ${PROOF1_HASH}
|  Payout Commit   : ${PAYOUT1_COMMIT}
+----------------------------------------------------------------------+

EOF

# ------------------------------------------------------------------------------
# Stage 4: Keyless Settlements (79B Compact seq_id=1 & 107B Full vault_id)
# ------------------------------------------------------------------------------
banner "STAGE 4 — Keyless On-Chain Settlements (79B seq_id & 107B full vault_id)"

# --- Settlement 1: Compact 79-byte ZK_SETTLE(vault_seq_id=1, nonce=1) ---
STATE_BEFORE="$(query_tradelayer_state)"
MAIN_HASH_BEFORE="$(json_query "$STATE_BEFORE" "d['main_hash']")"
info "Consensus main_hash BEFORE nonce=1 : ${MAIN_HASH_BEFORE}"

SETTLE1_HEX="$(encode_zk_settle_seq_hex "$VAULT_SEQ_ID" 1 "$PROOF1_HASH" "$PAYOUT1_COMMIT")"
# Cross-check our compact 79B frame byte-for-byte with tradelayer-slot01 encode-settle
CLI_SETTLE1_JSON="$("$TL_INDEXER_BIN" encode-settle \
  --vault-seq-id "$VAULT_SEQ_ID" --nonce 1 \
  --proof-hash "$PROOF1_HASH" --payout-commitment "$PAYOUT1_COMMIT")"
CLI_SETTLE1_HEX="$(json_query "$CLI_SETTLE1_JSON" "d['frame_hex']")"
assert_eq "compact 79B ZK_SETTLE wire parity" "$SETTLE1_HEX" "$CLI_SETTLE1_HEX"

info "Broadcasting compact 79B ZK_SETTLE(vault_seq_id=${VAULT_SEQ_ID}, nonce=1) from UNPRIVILEGED relayer..."
SETTLE1_TXID="$(broadcast_opreturn_from "$RELAYER_ADDR" "$SETTLE1_HEX" 80)"
mine_one_block
ok "Confirmed compact 79B ZK_SETTLE(nonce=1) in txid=${SETTLE1_TXID}"

sync_tradelayer >/dev/null
STATE_N1="$(query_tradelayer_state)"
MAIN_HASH_N1="$(json_query "$STATE_N1" "d['main_hash']")"

assert_eq "nonce=1 vault balance"   "$(json_query "$STATE_N1" "d['vaults']['${VAULT_ID}']['balance']")" "9000"
assert_eq "nonce=1 payee_a balance" "$(json_query "$STATE_N1" "d['balances'].get('${PAYEE_A_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "500"
assert_eq "nonce=1 payee_b balance" "$(json_query "$STATE_N1" "d['balances'].get('${PAYEE_B_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "300"
assert_eq "nonce=1 payee_c balance" "$(json_query "$STATE_N1" "d['balances'].get('${PAYEE_C_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "200"
assert_eq "nonce=1 vault.nonce"     "$(json_query "$STATE_N1" "d['vaults']['${VAULT_ID}']['nonce']")" "1"
assert_ne "nonce=1 main_hash"       "$MAIN_HASH_N1" "$MAIN_HASH_BEFORE"
info "Consensus main_hash AFTER  nonce=1 : ${MAIN_HASH_N1}"

# --- Settlement 2: Full 107-byte ZK_SETTLE(vault_id, nonce=2) reusing same pinned root ---
PAYOUTS_N2="${PAYEE_A_ADDR}:${N2_A},${PAYEE_B_ADDR}:${N2_B},${PAYEE_C_ADDR}:${N2_C}"
PI_PRE_N2="$WORK_DIR/pi_pre_n2.json"
PI_RES_N2="$WORK_DIR/pi_res_n2.json"
PROOF_N2="$WORK_DIR/slot01_n2.proof"
META_N2="$WORK_DIR/slot01_n2.meta.json"

"$PYTHON_BIN" "$EXPORTER_PY" \
  --vault-id "$VAULT_ID" \
  --nonce 2 \
  --property-id "$PROPERTY_ID" \
  --payouts "$PAYOUTS_N2" \
  --chain-id "$CHAIN_ID" \
  --vk-hash "$VK_HASH" \
  --out-public-inputs "$PI_PRE_N2" >/dev/null

info "Generating nonce=2 proof reusing EXACT same pinned_commitment_root & state.bin..."
"$TL_WHIR_BIN" prove \
  --policy "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${VK_HASH}.policy.json")" \
  --linear-form "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${LF_HASH}.lf.json")" \
  --prover-state "$(to_bin_path "$TL_WHIR_BIN" "$PROVER_STATE_BIN")" \
  --public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$PI_PRE_N2")" \
  --out-proof "$(to_bin_path "$TL_WHIR_BIN" "$PROOF_N2")" \
  --out-meta "$(to_bin_path "$TL_WHIR_BIN" "$META_N2")" \
  --out-public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$PI_RES_N2")" >/dev/null

META2_CONTENT="$(cat "$META_N2")"
PROOF2_HASH="$(json_query "$META2_CONTENT" "d['proof_hash']")"
PAYOUT2_COMMIT="$(json_query "$META2_CONTENT" "d['payout_commitment']")"
PROOF2_ROOT="$(json_query "$META2_CONTENT" "d['pinned_commitment_root']")"
assert_eq "nonce=2 reuses identical pinned_commitment_root" "$PROOF2_ROOT" "$PINNED_ROOT"

cp "$PROOF_N2" "$SIDECAR_DIR/${PROOF2_HASH}.proof"
cp "$PI_RES_N2" "$SIDECAR_DIR/${PROOF2_HASH}.manifest.json"

SETTLE2_HEX="$(encode_zk_settle_full_hex "$VAULT_ID" 2 "$PROOF2_HASH" "$PAYOUT2_COMMIT")"
CLI_SETTLE2_JSON="$("$TL_INDEXER_BIN" encode-settle \
  --vault-id "$VAULT_ID" --nonce 2 \
  --proof-hash "$PROOF2_HASH" --payout-commitment "$PAYOUT2_COMMIT")"
CLI_SETTLE2_HEX="$(json_query "$CLI_SETTLE2_JSON" "d['frame_hex']")"
assert_eq "full 107B ZK_SETTLE wire parity" "$SETTLE2_HEX" "$CLI_SETTLE2_HEX"

info "Broadcasting full 107B ZK_SETTLE(vault_id, nonce=2) from UNPRIVILEGED relayer..."
SETTLE2_TXID="$(broadcast_opreturn_from "$RELAYER_ADDR" "$SETTLE2_HEX" 120)"
mine_one_block
ok "Confirmed full 107B ZK_SETTLE(nonce=2) in txid=${SETTLE2_TXID}"

sync_tradelayer >/dev/null
STATE_N2="$(query_tradelayer_state)"
MAIN_HASH_N2="$(json_query "$STATE_N2" "d['main_hash']")"

assert_eq "nonce=2 vault balance"   "$(json_query "$STATE_N2" "d['vaults']['${VAULT_ID}']['balance']")" "8800"
assert_eq "nonce=2 payee_a balance" "$(json_query "$STATE_N2" "d['balances'].get('${PAYEE_A_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "600"
assert_eq "nonce=2 payee_b balance" "$(json_query "$STATE_N2" "d['balances'].get('${PAYEE_B_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "350"
assert_eq "nonce=2 payee_c balance" "$(json_query "$STATE_N2" "d['balances'].get('${PAYEE_C_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "250"
assert_eq "nonce=2 vault.nonce"     "$(json_query "$STATE_N2" "d['vaults']['${VAULT_ID}']['nonce']")" "2"
assert_ne "nonce=2 main_hash"       "$MAIN_HASH_N2" "$MAIN_HASH_N1"
info "Consensus main_hash AFTER  nonce=2 : ${MAIN_HASH_N2}"

# ------------------------------------------------------------------------------
# Stage 5: Live Regtest Adversarial Negative Checks (5A, 5B, 5C, 5D)
# ------------------------------------------------------------------------------
banner "STAGE 5 — Adversarial Negative Checks (Dummy Witness, Rogue LF, Replay, +1 Tamper)"

assert_state_unchanged() {
  local label="$1"
  local st
  st="$(query_tradelayer_state)"
  assert_eq "${label}: vault balance unchanged" "$(json_query "$st" "d['vaults']['${VAULT_ID}']['balance']")" "8800"
  assert_eq "${label}: payee_a unchanged"       "$(json_query "$st" "d['balances'].get('${PAYEE_A_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "600"
  assert_eq "${label}: payee_b unchanged"       "$(json_query "$st" "d['balances'].get('${PAYEE_B_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "350"
  assert_eq "${label}: payee_c unchanged"       "$(json_query "$st" "d['balances'].get('${PAYEE_C_ADDR}', {}).get(str(${PROPERTY_ID}), 0)")" "250"
  assert_eq "${label}: vault.nonce unchanged"   "$(json_query "$st" "d['vaults']['${VAULT_ID}']['nonce']")" "2"
  assert_eq "${label}: main_hash unchanged"     "$(json_query "$st" "d['main_hash']")" "$MAIN_HASH_N2"
}

# --- Attack 5A: Rogue Dummy-Witness Attack (same passing eval_c0, wrong commitment root) ---
info "[Attack 5A] Rogue dummy-witness attack (fabricated sparse witness with identical passing eval_c0)..."
DUMMY_WIT="$WORK_DIR/dummy_witness.json"
ROGUE_POLICY="$WORK_DIR/rogue_policy.json"
ROGUE_LF="$WORK_DIR/rogue_lf.json"
ROGUE_STATE="$WORK_DIR/rogue_state.bin"
ROGUE_PI_PRE="$WORK_DIR/rogue_pi_pre_n3.json"
ROGUE_PI_RES="$WORK_DIR/rogue_pi_res_n3.json"
ROGUE_PROOF="$WORK_DIR/rogue_n3.proof"
ROGUE_META="$WORK_DIR/rogue_n3.meta.json"

"$PYTHON_BIN" "$EXPORTER_PY" \
  --dummy-witness \
  --linear-form-file "$SIDECAR_DIR/${LF_HASH}.lf.json" \
  --target-eval "$HONEST_EVAL_C0" \
  --out-witness "$DUMMY_WIT" >/dev/null

ROGUE_COMMIT_JSON="$("$TL_WHIR_BIN" commit \
  --witness "$(to_bin_path "$TL_WHIR_BIN" "$DUMMY_WIT")" \
  --linear-form "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${LF_HASH}.lf.json")" \
  --predicate "$(to_bin_path "$TL_WHIR_BIN" "$PRED_JSON")" \
  ${ZK_FLAGS[@]+"${ZK_FLAGS[@]}"} \
  --out-policy "$(to_bin_path "$TL_WHIR_BIN" "$ROGUE_POLICY")" \
  --out-linear-form "$(to_bin_path "$TL_WHIR_BIN" "$ROGUE_LF")" \
  --out-prover-state "$(to_bin_path "$TL_WHIR_BIN" "$ROGUE_STATE")")"
ROGUE_ROOT="$(json_query "$ROGUE_COMMIT_JSON" "d['pinned_commitment_root']")"
assert_ne "rogue dummy commitment root vs honest pinned root" "$ROGUE_ROOT" "$PINNED_ROOT"

"$PYTHON_BIN" "$EXPORTER_PY" \
  --vault-id "$VAULT_ID" \
  --nonce 3 \
  --property-id "$PROPERTY_ID" \
  --payouts "${PAYEE_A_ADDR}:25,${PAYEE_B_ADDR}:25,${PAYEE_C_ADDR}:25" \
  --chain-id "$CHAIN_ID" \
  --out-public-inputs "$ROGUE_PI_PRE" >/dev/null

"$TL_WHIR_BIN" prove \
  --policy "$(to_bin_path "$TL_WHIR_BIN" "$ROGUE_POLICY")" \
  --linear-form "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${LF_HASH}.lf.json")" \
  --prover-state "$(to_bin_path "$TL_WHIR_BIN" "$ROGUE_STATE")" \
  --public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$ROGUE_PI_PRE")" \
  --out-proof "$(to_bin_path "$TL_WHIR_BIN" "$ROGUE_PROOF")" \
  --out-meta "$(to_bin_path "$TL_WHIR_BIN" "$ROGUE_META")" \
  --out-public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$ROGUE_PI_RES")" >/dev/null

ROGUE_META_CONTENT="$(cat "$ROGUE_META")"
ROGUE_PROOF_HASH="$(json_query "$ROGUE_META_CONTENT" "d['proof_hash']")"
ROGUE_PAYOUT_COMMIT="$(json_query "$ROGUE_META_CONTENT" "d['payout_commitment']")"

# Stage rogue proof and rewrite manifest vk_hash to honest vault's vk_hash so verification
# reaches pinned_commitment_root verification directly.
cp "$ROGUE_PROOF" "$SIDECAR_DIR/${ROGUE_PROOF_HASH}.proof"
"$PYTHON_BIN" - "$ROGUE_PI_RES" "$SIDECAR_DIR/${ROGUE_PROOF_HASH}.manifest.json" "$VK_HASH" <<'PY'
import json, sys
with open(sys.argv[1], "r", encoding="utf-8") as fh:
    d = json.load(fh)
d["vk_hash"] = sys.argv[3]
with open(sys.argv[2], "w", encoding="utf-8", newline="\n") as fh:
    json.dump(d, fh, indent=2)
PY

DUMMY_VER_OUT="$("$TL_WHIR_BIN" verify \
  --vk-hash "$VK_HASH" \
  --policy "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${VK_HASH}.policy.json")" \
  --linear-form "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${LF_HASH}.lf.json")" \
  --public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${ROGUE_PROOF_HASH}.manifest.json")" \
  --proof "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${ROGUE_PROOF_HASH}.proof")" \
  --expected-proof-hash "$ROGUE_PROOF_HASH" || true)"
if ! echo "$DUMMY_VER_OUT" | grep -q "pinned_commitment_root mismatch"; then
  fail "Attack 5A expected pinned_commitment_root mismatch, got: $DUMMY_VER_OUT"
fi
ok "Standalone verifier rejected rogue dummy witness (pinned_commitment_root mismatch)"

ATK5A_HEX="$(encode_zk_settle_seq_hex "$VAULT_SEQ_ID" 3 "$ROGUE_PROOF_HASH" "$ROGUE_PAYOUT_COMMIT")"
ATK5A_TXID="$(broadcast_opreturn_from "$RELAYER_ADDR" "$ATK5A_HEX" 80)"
mine_one_block
sync_tradelayer >/dev/null
assert_state_unchanged "Attack 5A (rogue dummy witness)"
ok "Attack 5A REJECTED on-chain cleanly (txid=${ATK5A_TXID})"

# --- Attack 5B: Rogue LinearForm Attack (mutate 1 element of lf.json) ---
info "[Attack 5B] Rogue LinearForm attack (mutating 1 weight of lf.json -> linear_form_hash mismatch)..."
ROGUE_LF_MUTATED="$WORK_DIR/lf_mutated.json"
LF_BACKUP="$WORK_DIR/lf_honest_backup.json"
cp "$SIDECAR_DIR/${LF_HASH}.lf.json" "$LF_BACKUP"
"$PYTHON_BIN" - "$LF_BACKUP" "$ROGUE_LF_MUTATED" <<'PY'
import json, sys
P = (1 << 64) - (1 << 32) + 1
with open(sys.argv[1], "r", encoding="utf-8") as fh:
    d = json.load(fh)
d["weights"][0] = (int(d["weights"][0]) + 1) % P
with open(sys.argv[2], "w", encoding="utf-8", newline="\n") as fh:
    json.dump(d, fh)
PY

LF_VER_OUT="$("$TL_WHIR_BIN" verify \
  --vk-hash "$VK_HASH" \
  --policy "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${VK_HASH}.policy.json")" \
  --linear-form "$(to_bin_path "$TL_WHIR_BIN" "$ROGUE_LF_MUTATED")" \
  --public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${PROOF1_HASH}.manifest.json")" \
  --proof "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${PROOF1_HASH}.proof")" || true)"
if ! echo "$LF_VER_OUT" | grep -q "linear_form_hash mismatch"; then
  fail "Attack 5B expected linear_form_hash mismatch, got: $LF_VER_OUT"
fi
ok "Standalone verifier rejected mutated LinearForm (linear_form_hash mismatch)"

# Prove an otherwise-valid honest nonce=3 proof, temporarily substitute mutated lf.json in sidecar,
# broadcast ZK_SETTLE(seq_id=1, nonce=3), verify on-chain rejection, and restore honest lf.json.
HONEST_N3_PI_PRE="$WORK_DIR/honest_n3_pi_pre.json"
HONEST_N3_PI_RES="$WORK_DIR/honest_n3_pi_res.json"
HONEST_N3_PROOF="$WORK_DIR/honest_n3.proof"
HONEST_N3_META="$WORK_DIR/honest_n3.meta.json"
"$PYTHON_BIN" "$EXPORTER_PY" \
  --vault-id "$VAULT_ID" --nonce 3 --property-id "$PROPERTY_ID" \
  --payouts "${PAYEE_A_ADDR}:10,${PAYEE_B_ADDR}:10,${PAYEE_C_ADDR}:10" \
  --chain-id "$CHAIN_ID" --vk-hash "$VK_HASH" \
  --out-public-inputs "$HONEST_N3_PI_PRE" >/dev/null
"$TL_WHIR_BIN" prove \
  --policy "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${VK_HASH}.policy.json")" \
  --linear-form "$(to_bin_path "$TL_WHIR_BIN" "$LF_BACKUP")" \
  --prover-state "$(to_bin_path "$TL_WHIR_BIN" "$PROVER_STATE_BIN")" \
  --public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$HONEST_N3_PI_PRE")" \
  --out-proof "$(to_bin_path "$TL_WHIR_BIN" "$HONEST_N3_PROOF")" \
  --out-meta "$(to_bin_path "$TL_WHIR_BIN" "$HONEST_N3_META")" \
  --out-public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$HONEST_N3_PI_RES")" >/dev/null
HONEST_N3_META_STR="$(cat "$HONEST_N3_META")"
HONEST_N3_PH="$(json_query "$HONEST_N3_META_STR" "d['proof_hash']")"
HONEST_N3_PC="$(json_query "$HONEST_N3_META_STR" "d['payout_commitment']")"
cp "$HONEST_N3_PROOF" "$SIDECAR_DIR/${HONEST_N3_PH}.proof"
cp "$HONEST_N3_PI_RES" "$SIDECAR_DIR/${HONEST_N3_PH}.manifest.json"

cp "$ROGUE_LF_MUTATED" "$SIDECAR_DIR/${LF_HASH}.lf.json"
ATK5B_HEX="$(encode_zk_settle_seq_hex "$VAULT_SEQ_ID" 3 "$HONEST_N3_PH" "$HONEST_N3_PC")"
ATK5B_TXID="$(broadcast_opreturn_from "$RELAYER_ADDR" "$ATK5B_HEX" 80)"
mine_one_block
sync_tradelayer >/dev/null
cp "$LF_BACKUP" "$SIDECAR_DIR/${LF_HASH}.lf.json"
assert_state_unchanged "Attack 5B (rogue linear_form)"
ok "Attack 5B REJECTED on-chain cleanly and honest lf.json restored (txid=${ATK5B_TXID})"

# --- Attack 5C: Duplicate Nonce Replay (re-broadcast nonce=1 compact ZK_SETTLE) ---
info "[Attack 5C] Duplicate nonce replay (re-broadcasting compact ZK_SETTLE nonce=1)..."
ATK5C_TXID="$(broadcast_opreturn_from "$RELAYER_ADDR" "$SETTLE1_HEX" 80)"
mine_one_block
sync_tradelayer >/dev/null
assert_state_unchanged "Attack 5C (nonce=1 replay)"
ok "Attack 5C REJECTED on-chain cleanly (txid=${ATK5C_TXID})"

# --- Attack 5D: +1 Payout Tamper (nonce=3 reusing nonce=1 proof_hash with payee_a=501) ---
info "[Attack 5D] +1 payout tamper (nonce=3 reusing nonce=1 proof_hash with payee_a=501 [+1])..."
TAMPER_PI_JSON="$WORK_DIR/tampered_pi_n3.json"
TAMPER_OUT="$("$PYTHON_BIN" "$EXPORTER_PY" \
  --vault-id "$VAULT_ID" --nonce 3 --property-id "$PROPERTY_ID" \
  --payouts "${PAYEE_A_ADDR}:$(( N1_A + 1 )),${PAYEE_B_ADDR}:${N1_B},${PAYEE_C_ADDR}:${N1_C}" \
  --chain-id "$CHAIN_ID" --vk-hash "$VK_HASH" --claimed-eval "$HONEST_EVAL_C0" \
  --out-public-inputs "$TAMPER_PI_JSON")"
TAMPER_COMMIT="$(json_query "$TAMPER_OUT" "d['payout_commitment']")"

if "$TL_WHIR_BIN" verify \
  --vk-hash "$VK_HASH" \
  --policy "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${VK_HASH}.policy.json")" \
  --linear-form "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${LF_HASH}.lf.json")" \
  --public-inputs "$(to_bin_path "$TL_WHIR_BIN" "$TAMPER_PI_JSON")" \
  --proof "$(to_bin_path "$TL_WHIR_BIN" "$SIDECAR_DIR/${PROOF1_HASH}.proof")" >/dev/null 2>&1; then
  fail "CRITICAL: tl-whir-slot01 verify unexpectedly accepted tampered (+1) payout!"
fi
ok "Standalone Keccak-WHIR verifier rejected +1 tampered payout"

ATK5D_HEX="$(encode_zk_settle_seq_hex "$VAULT_SEQ_ID" 3 "$PROOF1_HASH" "$TAMPER_COMMIT")"
ATK5D_TXID="$(broadcast_opreturn_from "$RELAYER_ADDR" "$ATK5D_HEX" 80)"
mine_one_block
sync_tradelayer >/dev/null
assert_state_unchanged "Attack 5D (+1 payout tamper)"
ok "Attack 5D REJECTED on-chain cleanly (txid=${ATK5D_TXID})"

echo ""
echo "DEMO PASSED: Keyless Keccak-WHIR Slot 0x01 settlement verified on regtest."
exit 0
