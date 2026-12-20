#!/usr/bin/env bash
# ==============================================================================
# TradeLayer Slot 0x02 — Keyless Metered Bitcoin Model Serving Market Demo
# Powered by Anthropic's December 2026 Aeneas-Verified FlashProve Rust Verifier
#
# Usage:
#   scripts/demo_serving_market_regtest.sh [--fast | --fresh-cpu] [--keep]
#
# Environment overrides (no personal paths hardcoded):
#   BITCOIND_BIN         Path to bitcoind (default: auto-detected in PATH)
#   FLASHPROVE_DIR       Path to built FlashProve checkout (default: ../deps/FlashProve or ./deps/FlashProve)
#   TL_SLOT02_BIN        Path to compiled tradelayer-slot02 binary
#   PYTHON_BIN           Python 3 interpreter (default: python3)
#   VERIFY_TIMEOUT_MS    FlashProve subprocess timeout in ms (default: 30000)
# ==============================================================================

set -euo pipefail

MODE="fast"
KEEP_TMP=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --fast) MODE="fast"; shift ;;
    --fresh-cpu) MODE="fresh-cpu"; shift ;;
    --keep) KEEP_TMP=1; shift ;;
    -h|--help)
      sed -n '2,15p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
PYTHON_BIN="${PYTHON_BIN:-python3}"
VERIFY_TIMEOUT_MS="${VERIFY_TIMEOUT_MS:-30000}"

fail() { echo "ERROR: $*" >&2; exit 1; }
info() { echo "  [info] $*"; }
ok()   { echo "  [ok]   $*"; }
banner() {
  echo ""
  echo "=============================================================================="
  echo "  $*"
  echo "=============================================================================="
}

# ------------------------------------------------------------------------------
# Locate Dependencies (bitcoind, FlashProve proved/out/fv, tradelayer-slot02)
# ------------------------------------------------------------------------------
BITCOIND_BIN="${BITCOIND_BIN:-}"
if [[ -z "$BITCOIND_BIN" ]]; then
  if command -v bitcoind >/dev/null 2>&1; then
    BITCOIND_BIN="$(command -v bitcoind)"
  fi
fi
[[ -n "$BITCOIND_BIN" && -x "$BITCOIND_BIN" ]] || fail "bitcoind not found (put bitcoind on PATH or set BITCOIND_BIN)"

FLASHPROVE_DIR="${FLASHPROVE_DIR:-}"
if [[ -z "$FLASHPROVE_DIR" ]]; then
  for cand in \
    "$REPO_ROOT/../deps/FlashProve" \
    "$REPO_ROOT/deps/FlashProve" \
    "$PWD/deps/FlashProve"; do
    if [[ -d "$cand" && -x "$cand/proved/out/fv" ]]; then
      FLASHPROVE_DIR="$(cd "$cand" && pwd)"
      break
    fi
  done
fi
[[ -n "$FLASHPROVE_DIR" && -d "$FLASHPROVE_DIR" ]] || fail "FlashProve checkout not found (set FLASHPROVE_DIR to built anthropics/FlashProve checkout)"
FV_BIN="$FLASHPROVE_DIR/proved/out/fv"
[[ -x "$FV_BIN" ]] || fail "FlashProve proved Rust verifier not built at $FV_BIN (run: sh build.sh road proved)"

TL_SLOT02_BIN="${TL_SLOT02_BIN:-}"
if [[ -z "$TL_SLOT02_BIN" ]]; then
  for cand in \
    "$REPO_ROOT/target/release/tradelayer-slot02" \
    "$REPO_ROOT/target/debug/tradelayer-slot02" \
    "$(command -v tradelayer-slot02 2>/dev/null || true)"; do
    if [[ -n "$cand" && -x "$cand" ]]; then
      TL_SLOT02_BIN="$cand"
      break
    fi
  done
fi
[[ -n "$TL_SLOT02_BIN" && -x "$TL_SLOT02_BIN" ]] || fail "tradelayer-slot02 binary not found (build with cargo build --release --offline --bin tradelayer-slot02 or set TL_SLOT02_BIN)"

# Verify fv binary SHA-256 against FlashProve's published SUMS if present.
FV_SHA256="$("$PYTHON_BIN" -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$FV_BIN")"
FV_SUMS_MATCH="unlisted"
if [[ -f "$FLASHPROVE_DIR/SUMS" ]] && grep -q "$FV_SHA256" "$FLASHPROVE_DIR/SUMS"; then
  FV_SUMS_MATCH="SUMS-verified"
fi

# ------------------------------------------------------------------------------
# Stage 0: Isolated Temp Dirs, Cleanup Trap & Optional --fresh-cpu Mode
# ------------------------------------------------------------------------------
make_writable_tempdir() {
  local prefix="$1" d=""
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

BTC_DATADIR="$(make_writable_tempdir "tl-slot02-btc")" || fail "Could not create writable temp dir for bitcoind"
WORK_DIR="$(make_writable_tempdir "tl-slot02-work")" || fail "Could not create writable temp dir for demo state"
BITCOIND_PID=""

cleanup() {
  if [[ -n "$BITCOIND_PID" ]] && kill -0 "$BITCOIND_PID" 2>/dev/null; then
    kill "$BITCOIND_PID" 2>/dev/null || true
    wait "$BITCOIND_PID" 2>/dev/null || true
  fi
  if [[ "$KEEP_TMP" != "1" ]]; then
    rm -rf "$BTC_DATADIR" "$WORK_DIR"
  else
    echo "Preserved temp dirs: BTC_DATADIR=$BTC_DATADIR WORK_DIR=$WORK_DIR"
  fi
}
trap cleanup EXIT

SIDECAR_DIR="$WORK_DIR/sidecar"
STATE_DIR="$WORK_DIR/tl-state"
TRUSTED_VK_ROOT="$WORK_DIR/trusted_vks"
TRUSTED_PLANS_DIR="$WORK_DIR/trusted_plans"
mkdir -p "$SIDECAR_DIR" "$STATE_DIR" "$TRUSTED_VK_ROOT" "$TRUSTED_PLANS_DIR" "$WORK_DIR/tmp"
export TMPDIR="$WORK_DIR/tmp"

EXAMPLE_ROOT=""
if [[ "$MODE" == "fresh-cpu" ]]; then
  banner "STAGE 0 — Fresh CPU Synthetic Model Commit & Prove (FlashProve Route 3)"
  FRESH_OUT="$WORK_DIR/fresh_cpu_demo"
  mkdir -p "$FRESH_OUT"
  info "Running FlashProve Route 3 synthetic CPU commit + prove into $FRESH_OUT..."
  (
    cd "$FLASHPROVE_DIR"
    ONE_USER=1 XDG_CACHE_HOME="$WORK_DIR/xdg-cache" "$PYTHON_BIN" start.py demo "$FRESH_OUT"
  ) || fail "FlashProve --fresh-cpu demo failed (Route 3 requires torch, g++ 13, and >=20 GB free RAM; use --fast otherwise)"
  EXAMPLE_ROOT="$FRESH_OUT/example"
else
  EXAMPLE_ROOT="$FLASHPROVE_DIR/examples/stored"
fi
[[ -d "$EXAMPLE_ROOT/kit" && -d "$EXAMPLE_ROOT/given" ]] || fail "Example artifacts missing under $EXAMPLE_ROOT"

# ------------------------------------------------------------------------------
# Stage 1: Spin Up Isolated bitcoind -regtest & Create Wallets
# ------------------------------------------------------------------------------
banner "STAGE 1 — Isolated Bitcoin Core Regtest & Wallet Setup (mode=$MODE)"

RPC_PORT="$("$PYTHON_BIN" -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
RPC_USER="tlslot02"
RPC_PASS="tlslot02regtest"
WALLET_NAME="slot02_market"

"$BITCOIND_BIN" \
  -regtest \
  -nosettings \
  -datadir="$BTC_DATADIR" \
  -server=1 \
  -listen=0 \
  -rpcbind=127.0.0.1 \
  -rpcallowip=127.0.0.1 \
  -rpcport="$RPC_PORT" \
  -rpcuser="$RPC_USER" \
  -rpcpassword="$RPC_PASS" \
  -fallbackfee=0.0002 \
  -txindex=1 \
  -daemon=0 >"$WORK_DIR/bitcoind.log" 2>&1 &
BITCOIND_PID=$!

btc_rpc() {
  local wallet="$1" method="$2" params_json="${3:-[]}"
  "$PYTHON_BIN" - "$RPC_PORT" "$RPC_USER" "$RPC_PASS" "$wallet" "$method" "$params_json" <<'PY'
import base64, json, sys, urllib.error, urllib.request
port, user, pw, wallet, method, params_json = sys.argv[1:7]
url = f"http://127.0.0.1:{port}/" + (f"wallet/{wallet}" if wallet else "")
payload = json.dumps({"jsonrpc": "1.0", "id": "tl", "method": method, "params": json.loads(params_json)}).encode()
auth = base64.b64encode(f"{user}:{pw}".encode()).decode()
req = urllib.request.Request(url, data=payload, headers={"Authorization": f"Basic {auth}", "Content-Type": "application/json"})
try:
    with urllib.request.urlopen(req, timeout=30) as resp:
        data = json.loads(resp.read().decode())
except urllib.error.HTTPError as e:
    body = e.read().decode("utf-8", errors="replace")
    sys.stderr.write(f"RPC {method} HTTP {e.code}: {body}\n")
    sys.exit(1)
if data.get("error"):
    sys.stderr.write(f"RPC {method} error: {data['error']}\n")
    sys.exit(1)
res = data["result"]
print(res if isinstance(res, str) else json.dumps(res))
PY
}

for _ in $(seq 1 80); do
  if btc_rpc "" "getnetworkinfo" "[]" >/dev/null 2>&1; then
    break
  fi
  if ! kill -0 "$BITCOIND_PID" 2>/dev/null; then
    cat "$WORK_DIR/bitcoind.log" >&2
    fail "bitcoind exited prematurely"
  fi
  sleep 0.25
done

BTC_SUBVER="$(btc_rpc "" "getnetworkinfo" "[]" | "$PYTHON_BIN" -c 'import json,sys; print(json.load(sys.stdin)["subversion"])')"
btc_rpc "" "createwallet" "[\"$WALLET_NAME\"]" >/dev/null

BUYER_ADDR="$(btc_rpc "$WALLET_NAME" "getnewaddress" '["buyer", "bech32"]')"
PROVIDER_ADDR="$(btc_rpc "$WALLET_NAME" "getnewaddress" '["provider", "bech32"]')"
RELAYER_ADDR="$(btc_rpc "$WALLET_NAME" "getnewaddress" '["relayer", "bech32"]')"

btc_rpc "$WALLET_NAME" "generatetoaddress" "[101, \"$BUYER_ADDR\"]" >/dev/null
btc_rpc "$WALLET_NAME" "sendtoaddress" "[\"$RELAYER_ADDR\", 2.0]" >/dev/null
btc_rpc "$WALLET_NAME" "generatetoaddress" "[1, \"$BUYER_ADDR\"]" >/dev/null

HEIGHT="$(btc_rpc "" "getblockcount" "[]")"
ok "Connected to Bitcoin Core regtest $BTC_SUBVER at height $HEIGHT"
info "buyer    : $BUYER_ADDR"
info "provider : $PROVIDER_ADDR"
info "relayer  : $RELAYER_ADDR (unprivileged — zero custody keys / zero multisig)"

broadcast_opreturn_from() {
  local sender_addr="$1" payload_hex="$2"
  local byte_len=$(( ${#payload_hex} / 2 ))
  [[ "$byte_len" -le 80 ]] || fail "OP_RETURN payload exceeds 80 B ($byte_len B)"
  local utxos_json raw_params raw_hex signed_json signed_hex txid
  utxos_json="$(btc_rpc "$WALLET_NAME" "listunspent" "[1, 9999999, [\"$sender_addr\"]]")"
  raw_params="$("$PYTHON_BIN" - "$utxos_json" "$sender_addr" "$payload_hex" <<'PY'
import json, sys
utxos = [u for u in json.loads(sys.argv[1]) if u.get("spendable", True) and float(u["amount"]) >= 0.0005]
if not utxos:
    sys.stderr.write(f"No confirmed UTXO for {sys.argv[2]}\n")
    sys.exit(1)
utxos.sort(key=lambda u: float(u["amount"]), reverse=True)
u = utxos[0]
change = round(float(u["amount"]) - 0.0001, 8)
print(json.dumps([[{"txid": u["txid"], "vout": u["vout"]}], [{"data": sys.argv[3]}, {sys.argv[2]: change}]]))
PY
)"
  raw_hex="$(btc_rpc "$WALLET_NAME" "createrawtransaction" "$raw_params")"
  signed_json="$(btc_rpc "$WALLET_NAME" "signrawtransactionwithwallet" "[\"$raw_hex\"]")"
  signed_hex="$("$PYTHON_BIN" - "$signed_json" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
assert d.get("complete"), f"incomplete signature: {d}"
print(d["hex"])
PY
)"
  txid="$(btc_rpc "$WALLET_NAME" "sendrawtransaction" "[\"$signed_hex\"]")"
  printf '%s' "$txid"
}

mine_one_block() {
  btc_rpc "$WALLET_NAME" "generatetoaddress" "[1, \"$BUYER_ADDR\"]" >/dev/null
}

sync_tradelayer() {
  local run_prefix=()
  if command -v taskset >/dev/null 2>&1; then
    run_prefix=(taskset -c 0)
  fi
  "${run_prefix[@]}" "$TL_SLOT02_BIN" sync \
    --rpc-url "http://127.0.0.1:${RPC_PORT}/" \
    --rpc-user "$RPC_USER" \
    --rpc-password "$RPC_PASS" \
    --state-dir "$STATE_DIR" \
    --sidecar-dir "$SIDECAR_DIR" \
    --fv-bin "$FV_BIN" \
    --expected-fv-sha256 "$FV_SHA256" \
    --trusted-vk-root "$TRUSTED_VK_ROOT" \
    --trusted-plans-dir "$TRUSTED_PLANS_DIR" \
    --verify-timeout-ms "$VERIFY_TIMEOUT_MS" \
    --allow-toy-regtest
}

# ------------------------------------------------------------------------------
# Stage 2: Issue TLUSD & Create Metered Serving Escrow (Slot 0x02)
# ------------------------------------------------------------------------------
banner "STAGE 2 — Issue TLUSD (1,000,000) & Lock 100,000 TLUSD in Slot 0x02 Escrow"

ISSUE_HEX="$("$PYTHON_BIN" - <<'PY'
alphabet = "0123456789abcdefghijklmnopqrstuvwxyz"
def to_b36(n):
    out = []
    while n:
        n, r = divmod(n, 36)
        out.append(alphabet[r])
    return "".join(reversed(out)) or "0"
payload = f"tl1{to_b36(1_000_000)},TLUSD,,0,,0,0,".encode("ascii")
assert len(payload) <= 80
print(payload.hex())
PY
)"
ISSUE_TXID="$(broadcast_opreturn_from "$BUYER_ADDR" "$ISSUE_HEX")"
mine_one_block
SYNC_ISSUE="$(sync_tradelayer)"
BUYER_BAL="$("$PYTHON_BIN" -c 'import json,sys; d=json.loads(sys.argv[1]); print(d["balances"][sys.argv[2]]["1"])' "$SYNC_ISSUE" "$BUYER_ADDR")"
[[ "$BUYER_BAL" == "1000000" ]] || fail "Expected buyer balance 1000000 TLUSD, got $BUYER_BAL"
ok "Issued 1,000,000 TLUSD (txid=$ISSUE_TXID); buyer balance confirmed = $BUYER_BAL"

# Stage client-trusted VK kit & lowered verifier plans (NEVER sourced from provider bundles!)
VK_DIGEST_JSON="$("$TL_SLOT02_BIN" vk-digest --vk-dir "$EXAMPLE_ROOT/kit")"
VK_HEX="$("$PYTHON_BIN" -c 'import json,sys; print(json.loads(sys.argv[1])["vk"])' "$VK_DIGEST_JSON")"
PROGRAM_HEX="$("$PYTHON_BIN" -c 'import json,sys; print(json.load(open(sys.argv[1]))["program"])' "$EXAMPLE_ROOT/kit/facts")"
cp -r "$EXAMPLE_ROOT/kit" "$TRUSTED_VK_ROOT/$VK_HEX"
cp -r "$FLASHPROVE_DIR/proved/out/$PROGRAM_HEX" "$TRUSTED_PLANS_DIR/$PROGRAM_HEX"
cp "$FLASHPROVE_DIR/proved/programs.sums" "$TRUSTED_PLANS_DIR/programs.sums"
PLAN_HEX="$("$TL_SLOT02_BIN" vk-digest --vk-dir "$TRUSTED_VK_ROOT/$VK_HEX" --plan-file "$TRUSTED_PLANS_DIR/$PROGRAM_HEX/plan" | "$PYTHON_BIN" -c 'import json,sys; print(json.load(sys.stdin)["plan"])')"

MODEL_ID="$("$PYTHON_BIN" -c 'import json,sys; d=json.load(open(sys.argv[1])); print(d.get("model") or d["weights"])' "$EXAMPLE_ROOT/ids")"
SAFEGUARDS_ID="$("$PYTHON_BIN" -c 'import json,sys; d=json.load(open(sys.argv[1])); print(d.get("safeguards") or d.get("safeguard") or "")' "$EXAMPLE_ROOT/ids")"

# Read example prompt/reply/seed/temperature and build authorized prompt Merkle tree
# Leaf 0: honest prompt [5,7,9]; Leaf 1: prompt with 1 token tampered [5,8,9] (so Control 2 tests FlashProve verifier directly!)
REQ_META_JSON="$("$PYTHON_BIN" - "$EXAMPLE_ROOT/requests" <<'PY'
import json, sys
line = open(sys.argv[1]).read().strip().splitlines()[0]
d = json.loads(line)
prompt = d["prompt"]
bad_prompt = list(prompt)
bad_prompt[1 if len(bad_prompt) > 1 else 0] += 1
print(json.dumps({
    "prompt": prompt,
    "bad_prompt": bad_prompt,
    "reply": d["reply"],
    "seed": d["seed"],
    "temperature": d["temperature"],
    "limit": d.get("limit", len(d["reply"])),
    "prompts_arg": ",".join(map(str, prompt)) + ";" + ",".join(map(str, bad_prompt)),
}))
PY
)"
PROMPTS_ARG="$("$PYTHON_BIN" -c 'import json,sys; print(json.loads(sys.argv[1])["prompts_arg"])' "$REQ_META_JSON")"
PROMPT_TREE_JSON="$("$TL_SLOT02_BIN" build-prompt-tree --prompts "$PROMPTS_ARG")"
AUTH_PROMPT_ROOT="$("$PYTHON_BIN" -c 'import json,sys; print(json.loads(sys.argv[1])["authorized_prompt_root"])' "$PROMPT_TREE_JSON")"

# Write canonical Slot 0x02 policy.json (honest) & Control 1 policy (1-bit flipped model ID)
POLICY_OUT="$("$PYTHON_BIN" - "$SIDECAR_DIR" "$MODEL_ID" "$VK_HEX" "$SAFEGUARDS_ID" "$PLAN_HEX" "$AUTH_PROMPT_ROOT" "$PROVIDER_ADDR" <<'PY'
import hashlib, json, sys
from pathlib import Path

sidecar = Path(sys.argv[1])
model_id, vk_hex, sg_hex, plan_hex, root_hex, provider = sys.argv[2:8]

def write_policy(model_hex):
    comm = {"model": model_hex, "plan": plan_hex}
    if sg_hex:
        comm["safeguards"] = sg_hex
    comm["vk"] = vk_hex
    policy = {
        "allow_toy_regtest": True,
        "authorized_prompt_root": root_hex,
        "flashprove_commitments": dict(sorted(comm.items())),
        "max_tokens_per_claim": 1000,
        "provider_address": provider,
        "rate_per_token": 10,
        "slot_id": 2,
    }
    raw = json.dumps(policy, separators=(",", ":"), sort_keys=True).encode("utf-8")
    ph = hashlib.sha256(raw).hexdigest()
    (sidecar / f"{ph}.policy.json").write_bytes(raw)
    return ph

honest_ph = write_policy(model_id)
flipped = bytes([int(model_id[:2], 16) ^ 0x01]) + bytes.fromhex(model_id[2:])
ctrl1_model = flipped.hex()
ctrl1_ph = write_policy(ctrl1_model)
print(json.dumps({"honest_policy_hash": honest_ph, "ctrl1_policy_hash": ctrl1_ph, "ctrl1_model": ctrl1_model}))
PY
)"
HONEST_POLICY_HASH="$("$PYTHON_BIN" -c 'import json,sys; print(json.loads(sys.argv[1])["honest_policy_hash"])' "$POLICY_OUT")"
CTRL1_POLICY_HASH="$("$PYTHON_BIN" -c 'import json,sys; print(json.loads(sys.argv[1])["ctrl1_policy_hash"])' "$POLICY_OUT")"

ESCROW1_FRAME_HEX="$("$TL_SLOT02_BIN" encode-escrow-create --property-id 1 --amount 100000 --slot-id 2 --policy-hash "$HONEST_POLICY_HASH" | "$PYTHON_BIN" -c 'import json,sys; print(json.load(sys.stdin)["frame_hex"])')"
ESCROW1_TXID="$(broadcast_opreturn_from "$BUYER_ADDR" "$ESCROW1_FRAME_HEX")"
mine_one_block

# Also create Escrow 2 (Control 1: bound to 1-bit flipped model commitment ID)
ESCROW2_FRAME_HEX="$("$TL_SLOT02_BIN" encode-escrow-create --property-id 1 --amount 10000 --slot-id 2 --policy-hash "$CTRL1_POLICY_HASH" | "$PYTHON_BIN" -c 'import json,sys; print(json.load(sys.stdin)["frame_hex"])')"
ESCROW2_TXID="$(broadcast_opreturn_from "$BUYER_ADDR" "$ESCROW2_FRAME_HEX")"
mine_one_block

SYNC_ESCROW="$(sync_tradelayer)"
MAIN_HASH_BEFORE="$("$PYTHON_BIN" -c 'import json,sys; print(json.loads(sys.argv[1])["main_hash"])' "$SYNC_ESCROW")"
BUYER_BAL_LOCKED="$("$PYTHON_BIN" -c 'import json,sys; d=json.loads(sys.argv[1]); print(d["balances"][sys.argv[2]]["1"])' "$SYNC_ESCROW" "$BUYER_ADDR")"
[[ "$BUYER_BAL_LOCKED" == "890000" ]] || fail "Expected buyer balance 890000 after locking 100k + 10k, got $BUYER_BAL_LOCKED"
ok "Locked Escrow #1 (100,000 TLUSD @ 10 atoms/token, txid=$ESCROW1_TXID) + Control-1 Escrow #2 (10,000 TLUSD, txid=$ESCROW2_TXID)"

# ------------------------------------------------------------------------------
# Stage 3: Stage FlashProve Proof Bundle & Keyless Relayer Settlement
# ------------------------------------------------------------------------------
banner "STAGE 3 — Keyless Relayer Settlement via Aeneas-Verified FlashProve Rust Verifier"

stage_bundle() {
  local reqs_json="$1"
  "$PYTHON_BIN" - "$SIDECAR_DIR" "$EXAMPLE_ROOT/given" "$reqs_json" <<'PY'
import hashlib, json, shutil, sys
from pathlib import Path

sidecar = Path(sys.argv[1])
given = Path(sys.argv[2])
requests_list = json.loads(sys.argv[3])

staging = sidecar / ".staging_bundle"
if staging.exists():
    shutil.rmtree(staging)
shutil.copytree(given, staging)

files = {}
total_proof_bytes = 0
for rel in ("proof", "receipts", "keep/weights.proof", "keep/weights.names", "keep/safeguard.proof", "keep/safeguard.names"):
    p = staging / rel
    if p.is_file():
        b = p.read_bytes()
        files[rel] = hashlib.sha256(b).hexdigest()
        if rel.endswith("proof"):
            total_proof_bytes += len(b)

manifest = {"files": dict(sorted(files.items())), "requests": requests_list}
raw = json.dumps(manifest, separators=(",", ":"), sort_keys=True).encode("utf-8")
bhash = hashlib.sha256(raw).hexdigest()
(staging / "manifest.json").write_bytes(raw)
dst = sidecar / bhash
if dst.exists():
    shutil.rmtree(dst)
staging.rename(dst)
batch_proof_bytes = (dst / "proof").stat().st_size
print(json.dumps({
    "bundle_hash": bhash,
    "batch_proof_bytes": batch_proof_bytes,
    "total_proof_bytes": total_proof_bytes,
}))
PY
}

HONEST_REQS_JSON="$("$PYTHON_BIN" - "$REQ_META_JSON" "$PROMPT_TREE_JSON" <<'PY'
import json, sys
m = json.loads(sys.argv[1])
t = json.loads(sys.argv[2])
print(json.dumps([{
    "number": 0,
    "prompt": m["prompt"],
    "reply": m["reply"],
    "seed": m["seed"],
    "temperature": m["temperature"],
    "limit": m["limit"],
    "ending": "cut at length",
    "merkle_proof": t["entries"][0]["merkle_proof"],
}]))
PY
)"
HONEST_BUNDLE_META="$(stage_bundle "$HONEST_REQS_JSON")"
HONEST_BUNDLE_HASH="$("$PYTHON_BIN" -c 'import json,sys; print(json.loads(sys.argv[1])["bundle_hash"])' "$HONEST_BUNDLE_META")"
BATCH_PROOF_BYTES="$("$PYTHON_BIN" -c 'import json,sys; print(json.loads(sys.argv[1])["batch_proof_bytes"])' "$HONEST_BUNDLE_META")"
TOTAL_PROOF_BYTES="$("$PYTHON_BIN" -c 'import json,sys; print(json.loads(sys.argv[1])["total_proof_bytes"])' "$HONEST_BUNDLE_META")"
REPLY_TOKENS="$("$PYTHON_BIN" -c 'import json,sys; print(len(json.loads(sys.argv[1])["reply"]))' "$REQ_META_JSON")"
EXPECTED_PAYOUT=$(( REPLY_TOKENS * 10 ))
EXPECTED_ESCROW_REM=$(( 100000 - EXPECTED_PAYOUT ))

SETTLE_FRAME_JSON="$("$TL_SLOT02_BIN" encode-settle --escrow-seq-id 1 --nonce 1 --bundle-hash "$HONEST_BUNDLE_HASH")"
SETTLE_FRAME_HEX="$("$PYTHON_BIN" -c 'import json,sys; print(json.loads(sys.argv[1])["frame_hex"])' "$SETTLE_FRAME_JSON")"
SETTLE_FRAME_LEN="$("$PYTHON_BIN" -c 'import json,sys; print(json.loads(sys.argv[1])["frame_bytes"])' "$SETTLE_FRAME_JSON")"
[[ "$SETTLE_FRAME_LEN" == "47" ]] || fail "Expected 47-byte SERVE_SETTLE frame, got $SETTLE_FRAME_LEN"

SETTLE_TXID="$(broadcast_opreturn_from "$RELAYER_ADDR" "$SETTLE_FRAME_HEX")"
mine_one_block
SYNC_SETTLED="$(sync_tradelayer)"

MAIN_HASH_AFTER="$("$PYTHON_BIN" -c 'import json,sys; print(json.loads(sys.argv[1])["main_hash"])' "$SYNC_SETTLED")"
PROVIDER_BAL="$("$PYTHON_BIN" -c 'import json,sys; d=json.loads(sys.argv[1]); print(d["balances"].get(sys.argv[2], {}).get("1", 0))' "$SYNC_SETTLED" "$PROVIDER_ADDR")"
VERIFY_MS="$("$PYTHON_BIN" -c 'import json,sys; d=json.loads(sys.argv[1]); print(d["applied_blocks"][-1]["apply_ms"])' "$SYNC_SETTLED")"
ESC1_REM="$("$PYTHON_BIN" -c 'import json,sys; d=json.loads(sys.argv[1]); e=[v for v in d["escrows"].values() if v["seq_id"]==1][0]; print(e["balance"])' "$SYNC_SETTLED")"
ESC1_TOKENS="$("$PYTHON_BIN" -c 'import json,sys; d=json.loads(sys.argv[1]); e=[v for v in d["escrows"].values() if v["seq_id"]==1][0]; print(e["total_tokens_served"])' "$SYNC_SETTLED")"
ESC1_NONCE="$("$PYTHON_BIN" -c 'import json,sys; d=json.loads(sys.argv[1]); e=[v for v in d["escrows"].values() if v["seq_id"]==1][0]; print(e["nonce"])' "$SYNC_SETTLED")"

[[ "$PROVIDER_BAL" == "$EXPECTED_PAYOUT" ]] || fail "Expected provider payout $EXPECTED_PAYOUT, got $PROVIDER_BAL"
[[ "$ESC1_REM" == "$EXPECTED_ESCROW_REM" ]] || fail "Expected escrow remaining $EXPECTED_ESCROW_REM, got $ESC1_REM"
[[ "$ESC1_TOKENS" == "$REPLY_TOKENS" ]] || fail "Expected total_tokens_served=$REPLY_TOKENS, got $ESC1_TOKENS"
[[ "$ESC1_NONCE" == "1" ]] || fail "Expected nonce=1, got $ESC1_NONCE"
[[ "$MAIN_HASH_BEFORE" != "$MAIN_HASH_AFTER" ]] || fail "Expected main_hash to advance after settlement"

BATCH_PROOF_MIB="$("$PYTHON_BIN" -c 'import sys; print(f"{int(sys.argv[1])/(1024*1024):.2f}")' "$BATCH_PROOF_BYTES")"
TOTAL_PROOF_MIB="$("$PYTHON_BIN" -c 'import sys; print(f"{int(sys.argv[1])/(1024*1024):.2f}")' "$TOTAL_PROOF_BYTES")"

banner "INVESTOR SUMMARY — TradeLayer Slot 0x02 (FlashProve Metered Serving)"
printf "  %-32s : %s\n" "Verifier Binary (Aeneas-Proved)" "proved/out/fv ($FV_SUMS_MATCH, sha256=${FV_SHA256:0:16}...)"
printf "  %-32s : %s\n" "Model Commitment ID" "$MODEL_ID"
printf "  %-32s : %s\n" "Trusted VK Digest (BLAKE2b)" "$VK_HEX"
printf "  %-32s : %s\n" "Safeguards Commitment ID" "${SAFEGUARDS_ID:-none}"
printf "  %-32s : %s\n" "Lowered Plan Digest (BLAKE2b)" "$PLAN_HEX"
printf "  %-32s : %s\n" "Authorized Prompt Root (SHA-256)" "$AUTH_PROMPT_ROOT"
printf "  %-32s : %s\n" "OP_RETURN Wire Size" "SERVE_ESCROW_CREATE=48 B | SERVE_SETTLE=${SETTLE_FRAME_LEN} B"
printf "  %-32s : %s\n" "Verified Batch Size" "1 request | ${REPLY_TOKENS} non-filler reply tokens (prompt/filler excluded)"
printf "  %-32s : %s\n" "Proof Size (Batch / +Commit)" "${BATCH_PROOF_BYTES} B (${BATCH_PROOF_MIB} MiB) / ${TOTAL_PROOF_BYTES} B (${TOTAL_PROOF_MIB} MiB)"
printf "  %-32s : %s ms (weight-free, env-cleared CPU subprocess)\n" "Single-Core Rust Verify Time" "$VERIFY_MS"
printf "  %-32s : %s TLUSD (%s tokens * 10 atoms/token)\n" "Automatic Keyless Payout" "$PROVIDER_BAL" "$REPLY_TOKENS"
printf "  %-32s : %s TLUSD (nonce=%s, total_tokens_served=%s)\n" "Remaining Escrow #1 Balance" "$ESC1_REM" "$ESC1_NONCE" "$ESC1_TOKENS"
printf "  %-32s : %s\n" "Consensus main_hash (BEFORE)" "$MAIN_HASH_BEFORE"
printf "  %-32s : %s\n" "Consensus main_hash (AFTER)" "$MAIN_HASH_AFTER"

# ------------------------------------------------------------------------------
# Stage 4: Five Live Regtest Adversarial Controls (Lucid Tampering & Spam/Replay)
# ------------------------------------------------------------------------------
banner "STAGE 4 — Live Regtest Adversarial Controls (Asserting 0 Balance & 0 main_hash Drift)"

assert_control_rejected() {
  local label="$1" escrow_seq="$2" nonce="$3" bundle_hash="$4" expected_reason="$5"
  local frame_hex txid sync_out mh pbal reason disp
  frame_hex="$("$TL_SLOT02_BIN" encode-settle --escrow-seq-id "$escrow_seq" --nonce "$nonce" --bundle-hash "$bundle_hash" | "$PYTHON_BIN" -c 'import json,sys; print(json.load(sys.stdin)["frame_hex"])')"
  txid="$(broadcast_opreturn_from "$RELAYER_ADDR" "$frame_hex")"
  mine_one_block
  sync_out="$(sync_tradelayer)"
  mh="$("$PYTHON_BIN" -c 'import json,sys; print(json.loads(sys.argv[1])["main_hash"])' "$sync_out")"
  pbal="$("$PYTHON_BIN" -c 'import json,sys; d=json.loads(sys.argv[1]); print(d["balances"].get(sys.argv[2], {}).get("1", 0))' "$sync_out" "$PROVIDER_ADDR")"
  disp="$("$PYTHON_BIN" -c 'import json,sys; d=json.loads(sys.argv[1]); print(d["applied_blocks"][-1]["receipts"][0]["disposition"])' "$sync_out")"
  reason="$("$PYTHON_BIN" -c 'import json,sys; d=json.loads(sys.argv[1]); print(d["applied_blocks"][-1]["receipts"][0]["reason"])' "$sync_out")"
  [[ "$disp" == "economic_rejected" ]] || fail "$label: expected economic_rejected, got $disp ($reason)"
  [[ "$reason" == "$expected_reason" ]] || fail "$label: expected reason $expected_reason, got $reason"
  [[ "$pbal" == "$EXPECTED_PAYOUT" ]] || fail "$label: provider balance mutated ($pbal != $EXPECTED_PAYOUT)"
  [[ "$mh" == "$MAIN_HASH_AFTER" ]] || fail "$label: main_hash mutated ($mh != $MAIN_HASH_AFTER)"
  ok "$label -> REJECTED ($reason), 0 balance drift, 0 main_hash drift (txid=${txid:0:16}...)"
}

# Control 1 (Lucid Model Tamper): Escrow #2 pinned to 1-bit flipped model commitment ID
assert_control_rejected "Control 1 (Lucid Model Tamper)" 2 1 "$HONEST_BUNDLE_HASH" "zk:slot02:rejected:verifier_rejected"

# Control 2 (Lucid Prompt Tamper): 1 token altered in prompt (authorized leaf #1 so FlashProve verifier itself rejects it)
CTRL2_REQS_JSON="$("$PYTHON_BIN" - "$REQ_META_JSON" "$PROMPT_TREE_JSON" <<'PY'
import json, sys
m = json.loads(sys.argv[1])
t = json.loads(sys.argv[2])
print(json.dumps([{
    "number": 0,
    "prompt": m["bad_prompt"],
    "reply": m["reply"],
    "seed": m["seed"],
    "temperature": m["temperature"],
    "limit": m["limit"],
    "ending": "cut at length",
    "merkle_proof": t["entries"][1]["merkle_proof"],
}]))
PY
)"
CTRL2_BUNDLE_HASH="$(stage_bundle "$CTRL2_REQS_JSON" | "$PYTHON_BIN" -c 'import json,sys; print(json.load(sys.stdin)["bundle_hash"])')"
assert_control_rejected "Control 2 (Lucid Prompt Tamper)" 1 2 "$CTRL2_BUNDLE_HASH" "zk:slot02:rejected:verifier_rejected"

# Control 3 (Lucid Reply Tamper): 1 token altered in served reply
CTRL3_REQS_JSON="$("$PYTHON_BIN" - "$REQ_META_JSON" "$PROMPT_TREE_JSON" <<'PY'
import json, sys
m = json.loads(sys.argv[1])
t = json.loads(sys.argv[2])
bad_reply = list(m["reply"])
bad_reply[1 if len(bad_reply) > 1 else 0] += 1
print(json.dumps([{
    "number": 0,
    "prompt": m["prompt"],
    "reply": bad_reply,
    "seed": m["seed"],
    "temperature": m["temperature"],
    "limit": m["limit"],
    "ending": "cut at length",
    "merkle_proof": t["entries"][0]["merkle_proof"],
}]))
PY
)"
CTRL3_BUNDLE_HASH="$(stage_bundle "$CTRL3_REQS_JSON" | "$PYTHON_BIN" -c 'import json,sys; print(json.load(sys.stdin)["bundle_hash"])')"
assert_control_rejected "Control 3 (Lucid Reply Tamper)" 1 2 "$CTRL3_BUNDLE_HASH" "zk:slot02:rejected:verifier_rejected"

# Control 4 (Self-Serving Spam): unauthorized prompt outside authorized_prompt_root
CTRL4_REQS_JSON="$("$PYTHON_BIN" - "$REQ_META_JSON" "$PROMPT_TREE_JSON" <<'PY'
import json, sys
m = json.loads(sys.argv[1])
t = json.loads(sys.argv[2])
print(json.dumps([{
    "number": 0,
    "prompt": [42, 43, 44],
    "reply": m["reply"],
    "seed": m["seed"],
    "temperature": m["temperature"],
    "limit": m["limit"],
    "ending": "cut at length",
    "merkle_proof": t["entries"][0]["merkle_proof"],
}]))
PY
)"
CTRL4_BUNDLE_HASH="$(stage_bundle "$CTRL4_REQS_JSON" | "$PYTHON_BIN" -c 'import json,sys; print(json.load(sys.stdin)["bundle_hash"])')"
assert_control_rejected "Control 4 (Self-Serving Spam)" 1 2 "$CTRL4_BUNDLE_HASH" "zk:slot02:rejected:unauthorized_prompt"

# Control 5 (Double-Billing Replay): exact same verified batch resubmitted under nonce=2
assert_control_rejected "Control 5 (Double-Billing Replay)" 1 2 "$HONEST_BUNDLE_HASH" "zk:slot02:rejected:request_already_spent"

echo ""
echo "DEMO PASSED: Keyless Bitcoin model serving market verified via FlashProve Slot 0x02."
exit 0
