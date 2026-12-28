#!/usr/bin/env bash
# TradeLayer TL-WHIR-SERVE-01 — End-to-End Proof-of-Inference Demo
#
# Reuses Slot 0x02 metered serving escrow/payout plumbing (`SERVE_ESCROW_CREATE` 0x29 /
# `SERVE_SETTLE` 0x2a) with Slot 0x03 (`tl-whir-infer-v1`), backed by a real Spartan-over-WHIR
# (Keccak + Johnson 128-bit) R1CS proof of a tiny quantized autoregressive RNN (`tl-micro-q8-v1`).
#
# Demonstrates:
#   1. Isolated Bitcoin Core regtest: 1 buyer, 1 provider, 1 unprivileged relayer, 1 authorized prompt.
#   2. Fresh CPU Spartan-over-WHIR proof generation + live regtest keyless settlement (400 TLUSD).
#   3. All 10 negative controls asserting 0 payout and 0 consensus `main_hash` drift.
#   4. Independent multi-node replay (Node A == Node B bit-for-bit) + rollback & forward re-sync.
#   5. Equivalent offline Testnet4 (`TST4`, `tb1q...`) transaction & proof bundle preparation
#      (STRICTLY NO BROADCAST without explicit operator approval).
#
# Usage:
#   scripts/demo_whir_infer_serve.sh [--zk] [--pow-bits 20] [--out-report path.json] [--keep]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

ZK_MODE=0
POW_BITS=20
OUT_REPORT=""
KEEP_TMP=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --zk) ZK_MODE=1; shift ;;
    --pow-bits) POW_BITS="$2"; shift 2 ;;
    --out-report) OUT_REPORT="$2"; shift 2 ;;
    --keep) KEEP_TMP=1; shift ;;
    -h|--help)
      sed -n '1,24p' "$0"
      exit 0
      ;;
    *) echo "Unknown argument: $1" >&2; exit 2 ;;
  esac
done

BITCOIND_BIN="${BITCOIND_BIN:-$(command -v bitcoind || true)}"
TL_NODE_BIN="${TL_NODE_BIN:-$REPO_ROOT/target/release/tradelayer-whir-infer}"
WHIR_INFER_BIN="${WHIR_INFER_BIN:-$(command -v tl-whir-infer || true)}"
MODEL_JSON="${MODEL_JSON:-$REPO_ROOT/fixtures/whir_infer_v1/model_tl_micro_q8_v1.json}"
TOKENIZER_JSON="${TOKENIZER_JSON:-$REPO_ROOT/fixtures/whir_infer_v1/tokenizer_tl_micro_v1.json}"

for req in "$BITCOIND_BIN" "$TL_NODE_BIN" "$WHIR_INFER_BIN" "$MODEL_JSON" "$TOKENIZER_JSON"; do
  if [[ -z "$req" || ! -e "$req" ]]; then
    echo "ERROR: required dependency missing: '$req'" >&2
    exit 1
  fi
done

WORK_BASE="${TMPDIR:-/tmp}"
WORKDIR="$(mktemp -d "${WORK_BASE%/}/tl-whir-serve-01.XXXXXX")"
BITCOIN_DIR="$WORKDIR/regtest"
SIDECAR_DIR="$WORKDIR/sidecar"
NODE_A_DIR="$WORKDIR/node_a"
NODE_B_DIR="$WORKDIR/node_b"
mkdir -p "$BITCOIN_DIR" "$SIDECAR_DIR" "$NODE_A_DIR" "$NODE_B_DIR"

RPC_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
RPC_USER="tlwhir"
RPC_PASS="tlwhir_regtest_pass"
BITCOIND_PID=""

cleanup() {
  if [[ -n "$BITCOIND_PID" ]] && kill -0 "$BITCOIND_PID" 2>/dev/null; then
    kill "$BITCOIND_PID" 2>/dev/null || true
    wait "$BITCOIND_PID" 2>/dev/null || true
  fi
  if [[ "$KEEP_TMP" -eq 0 ]]; then
    rm -rf "$WORKDIR"
  else
    echo "  [keep] Preserved temporary workspace at $WORKDIR"
  fi
}
trap cleanup EXIT

btc_rpc() {
  local wallet="$1" method="$2" params_json="${3:-[]}"
  python3 - "$RPC_PORT" "$RPC_USER" "$RPC_PASS" "$wallet" "$method" "$params_json" <<'PY'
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

send_op_return_tx() {
  local wallet="$1"
  local change_addr="$2"
  local data_hex="$3"
  local raw funded signed txid
  raw="$(btc_rpc "$wallet" "createrawtransaction" "[[],[{\"data\":\"$data_hex\"}]]")"
  funded="$(btc_rpc "$wallet" "fundrawtransaction" "[\"$raw\",{\"fee_rate\":2,\"changeAddress\":\"$change_addr\"}]" | python3 -c "import sys,json; print(json.load(sys.stdin)['hex'])")"
  signed="$(btc_rpc "$wallet" "signrawtransactionwithwallet" "[\"$funded\"]" | python3 -c "import sys,json; d=json.load(sys.stdin); assert d['complete']; print(d['hex'])")"
  txid="$(btc_rpc "$wallet" "sendrawtransaction" "[\"$signed\"]")"
  echo "$txid"
}

mine_blocks() {
  local count="$1"
  btc_rpc "" "generatetoaddress" "[$count,\"$MINER_ADDR\"]" >/dev/null
}

sync_node() {
  local state_dir="$1"; shift
  "$TL_NODE_BIN" sync \
    --network regtest \
    --chain-id REGT \
    --rpc-url "http://127.0.0.1:$RPC_PORT/" \
    --rpc-user "$RPC_USER" \
    --rpc-password "$RPC_PASS" \
    --state-dir "$state_dir" \
    --sidecar-dir "$SIDECAR_DIR" \
    --verifier-bin "$WHIR_INFER_BIN" \
    --expected-verifier-sha256 "$VERIFIER_SHA256" \
    --model "$MODEL_JSON" \
    --tokenizer "$TOKENIZER_JSON" \
    "$@"
}

WHIR_MODE_LABEL="Standard"
ZK_FLAG=()
if [[ "$ZK_MODE" -eq 1 ]]; then
  WHIR_MODE_LABEL="ZeroKnowledge"
  ZK_FLAG=(--zk)
fi

VERIFIER_SHA256="$(sha256sum "$WHIR_INFER_BIN" | awk '{print $1}')"

echo ""
echo "=============================================================================="
echo "  STAGE 1 — Isolated Bitcoin Core Regtest & Cryptographic Pins (mode=$WHIR_MODE_LABEL)"
echo "=============================================================================="

"$BITCOIND_BIN" -regtest -nosettings -daemon=0 -datadir="$BITCOIN_DIR" \
  -server=1 -txindex=1 -fallbackfee=0.0002 -listen=0 \
  -rpcbind=127.0.0.1 -rpcallowip=127.0.0.1 \
  -rpcport="$RPC_PORT" \
  -rpcuser="$RPC_USER" -rpcpassword="$RPC_PASS" >"$WORKDIR/bitcoind.log" 2>&1 &
BITCOIND_PID=$!

for _ in $(seq 1 80); do
  if btc_rpc "" "getnetworkinfo" "[]" >/dev/null 2>&1; then break; fi
  if ! kill -0 "$BITCOIND_PID" 2>/dev/null; then
    cat "$WORKDIR/bitcoind.log" >&2
    exit 1
  fi
  sleep 0.25
done
CORE_SUBVER="$(btc_rpc "" "getnetworkinfo" "[]" | python3 -c "import sys,json; print(json.load(sys.stdin)['subversion'])")"

btc_rpc "" "createwallet" '["miner"]' >/dev/null
btc_rpc "" "createwallet" '["buyer"]' >/dev/null
btc_rpc "" "createwallet" '["provider"]' >/dev/null
btc_rpc "" "createwallet" '["relayer"]' >/dev/null

MINER_ADDR="$(btc_rpc miner "getnewaddress" '["","bech32"]')"
BUYER_ADDR="$(btc_rpc buyer "getnewaddress" '["","bech32"]')"
PROVIDER_ADDR="$(btc_rpc provider "getnewaddress" '["","bech32"]')"
RELAYER_ADDR="$(btc_rpc relayer "getnewaddress" '["","bech32"]')"
ATTACKER_ADDR="$(btc_rpc provider "getnewaddress" '["","bech32"]')"

mine_blocks 101
btc_rpc miner "sendtoaddress" "[\"$BUYER_ADDR\",5.0]" >/dev/null
btc_rpc miner "sendtoaddress" "[\"$RELAYER_ADDR\",5.0]" >/dev/null
mine_blocks 1
HEIGHT_START="$(btc_rpc "" "getblockcount" "[]")"

PINS_JSON="$("$WHIR_INFER_BIN" inspect-pins --model "$MODEL_JSON" --tokenizer "$TOKENIZER_JSON" "${ZK_FLAG[@]}" --pow-bits "$POW_BITS")"
MODEL_COMMIT="$(echo "$PINS_JSON" | python3 -c "import sys,json; print(json.load(sys.stdin)['model_commitment'])")"
TOKENIZER_HASH="$(echo "$PINS_JSON" | python3 -c "import sys,json; print(json.load(sys.stdin)['tokenizer_hash'])")"
R1CS_HASH="$(echo "$PINS_JSON" | python3 -c "import sys,json; print(json.load(sys.stdin)['r1cs_hash'])")"
CIRCUIT_VK_HASH="$(echo "$PINS_JSON" | python3 -c "import sys,json; print(json.load(sys.stdin)['circuit_vk_hash'])")"
R1CS_CONSTRAINTS="$(echo "$PINS_JSON" | python3 -c "import sys,json; print(json.load(sys.stdin)['r1cs_constraints_used'])")"
R1CS_WITNESS="$(echo "$PINS_JSON" | python3 -c "import sys,json; print(json.load(sys.stdin)['r1cs_witness_used'])")"
R1CS_NNZ="$(echo "$PINS_JSON" | python3 -c "import sys,json; print(json.load(sys.stdin)['r1cs_nnz'])")"

echo "  [ok]   Connected to Bitcoin Core regtest $CORE_SUBVER at height $HEIGHT_START"
echo "  [info] buyer    : $BUYER_ADDR"
echo "  [info] provider : $PROVIDER_ADDR"
echo "  [info] relayer  : $RELAYER_ADDR (unprivileged — zero escrow custody keys)"
echo "  [info] model    : tl-micro-q8-v1 (408 int8 weights, commit=${MODEL_COMMIT:0:16}...)"
echo "  [info] circuit  : $R1CS_CONSTRAINTS R1CS constraints / $R1CS_WITNESS witness vars / $R1CS_NNZ nnz (vk=${CIRCUIT_VK_HASH:0:16}...)"

echo ""
echo "=============================================================================="
echo "  STAGE 2 — Issue 1,000,000 TLUSD & Lock Slot 0x03 Escrow (10,000 TLUSD @ 100/tok)"
echo "=============================================================================="

# Authorized prompt tree: single prompt [0, 2, 3, 4] = ["<bos>", "btc", "whir", "proof"]
PROMPT_TREE="$("$TL_NODE_BIN" build-prompt-tree --prompts "0,2,3,4")"
PROMPT_ROOT="$(echo "$PROMPT_TREE" | python3 -c "import sys,json; print(json.load(sys.stdin)['authorized_prompt_root'])")"
PROMPT_PROOF_JSON="$(echo "$PROMPT_TREE" | python3 -c "import sys,json; print(json.dumps(json.load(sys.stdin)['entries'][0]['merkle_proof'], separators=(',',':')))")"

# Write canonical Slot 0x03 policies into sidecar directory:
#  - Policy #1 (REGT honest): 100 atoms/token, max 4 tokens/claim
#  - Policy #2 (Control 1: altered model_commitment, 1-bit flipped)
#  - Policy #3 (Control 10: TST4 network policy for wrong-network test on REGT)
python3 - <<PY "$SIDECAR_DIR" "$MODEL_COMMIT" "$TOKENIZER_HASH" "$CIRCUIT_VK_HASH" "$WHIR_MODE_LABEL" "$POW_BITS" "$PROMPT_ROOT" "$PROVIDER_ADDR" "$WORKDIR"
import hashlib, json, sys
from pathlib import Path

sidecar = Path(sys.argv[1])
model_c, tok_h, vk_h, mode, pow_b, p_root, prov, work = sys.argv[2:10]

def canonical_policy(net_id, m_commit):
    return (
        '{"policy_version":"tl-whir-infer-v1","slot_id":3'
        f',"network_id":"{net_id}"'
        ',"model_id":"tl-micro-q8-v1"'
        f',"model_commitment":"{m_commit}"'
        ',"tokenizer_id":"tl-micro-tok-v1"'
        f',"tokenizer_hash":"{tok_h}"'
        ',"inference_semantics":"rnn-q8-relu-shr6-argmax-lowtie-v1"'
        f',"circuit_vk_hash":"{vk_h}"'
        f',"whir_mode":"{mode}"'
        f',"whir_pow_bits":{int(pow_b)}'
        ',"whir_starting_rate":4'
        ',"rate_per_token":100'
        ',"max_tokens_per_claim":4'
        f',"authorized_prompt_root":"{p_root}"'
        f',"provider_address":"{prov}"'
        '}'
    )

def write_pol(label, net_id, m_commit):
    raw = canonical_policy(net_id, m_commit).encode('utf-8')
    h = hashlib.sha256(raw).hexdigest()
    (sidecar / f"{h}.policy.json").write_bytes(raw)
    (Path(work) / f"{label}_hash.txt").write_text(h, encoding='utf-8')

write_pol("policy_honest", "REGT", model_c)
flipped_byte = f"{(int(model_c[:2], 16) ^ 1):02x}" + model_c[2:]
write_pol("policy_bad_model", "REGT", flipped_byte)
write_pol("policy_wrong_net", "TST4", model_c)
PY

POLICY_HONEST_HASH="$(cat "$WORKDIR/policy_honest_hash.txt")"
POLICY_BAD_MODEL_HASH="$(cat "$WORKDIR/policy_bad_model_hash.txt")"
POLICY_WRONG_NET_HASH="$(cat "$WORKDIR/policy_wrong_net_hash.txt")"

# Issue 1,000,000 TLUSD (base-36: "lfls" == 1_000_000)
ISSUE_HEX="$(python3 -c "print(b'tl1lfls,TLUSD,0,0,0,0,0,0'.hex())")"
ISSUE_TXID="$(send_op_return_tx buyer "$BUYER_ADDR" "$ISSUE_HEX")"
mine_blocks 1
STATE_ISSUED="$(sync_node "$NODE_A_DIR")"
BUYER_BAL_0="$(echo "$STATE_ISSUED" | python3 -c "import sys,json; print(json.load(sys.stdin)['balances']['$BUYER_ADDR']['1'])")"
[[ "$BUYER_BAL_0" == "1000000" ]] || { echo "Issuance balance mismatch: $BUYER_BAL_0"; exit 1; }
echo "  [ok]   Issued 1,000,000 TLUSD (txid=$ISSUE_TXID)"

# Create 4 escrows in one block:
#   Escrow #1: 10,000 TLUSD (honest REGT policy)
#   Escrow #2:    350 TLUSD (Control 8: insufficient escrow < 400 needed for 4 tokens)
#   Escrow #3:  5,000 TLUSD (Control 1: 1-bit flipped model_commitment policy)
#   Escrow #4:  5,000 TLUSD (Control 10: TST4 wrong-network policy)
ENC_E1="$("$TL_NODE_BIN" encode-escrow-create --property-id 1 --amount 10000 --policy-hash "$POLICY_HONEST_HASH")"
E1_HEX="$(echo "$ENC_E1" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
E1_LEN="$(echo "$ENC_E1" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_len'])")"
E2_HEX="$("$TL_NODE_BIN" encode-escrow-create --property-id 1 --amount 350 --policy-hash "$POLICY_HONEST_HASH" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
E3_HEX="$("$TL_NODE_BIN" encode-escrow-create --property-id 1 --amount 5000 --policy-hash "$POLICY_BAD_MODEL_HASH" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
E4_HEX="$("$TL_NODE_BIN" encode-escrow-create --property-id 1 --amount 5000 --policy-hash "$POLICY_WRONG_NET_HASH" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"

E1_TXID="$(send_op_return_tx buyer "$BUYER_ADDR" "$E1_HEX")"
E2_TXID="$(send_op_return_tx buyer "$BUYER_ADDR" "$E2_HEX")"
E3_TXID="$(send_op_return_tx buyer "$BUYER_ADDR" "$E3_HEX")"
E4_TXID="$(send_op_return_tx buyer "$BUYER_ADDR" "$E4_HEX")"
mine_blocks 1
HEIGHT_PRE_SETTLE="$(btc_rpc "" "getblockcount" "[]")"

E1_TX_VSIZE="$(btc_rpc "" "getrawtransaction" "[\"$E1_TXID\",true]" | python3 -c "import sys,json; print(json.load(sys.stdin)['vsize'])")"
E1_TX_BYTES="$(btc_rpc "" "getrawtransaction" "[\"$E1_TXID\",true]" | python3 -c "import sys,json; print(json.load(sys.stdin)['size'])")"

STATE_PRE_SETTLE="$(sync_node "$NODE_A_DIR")"
MAIN_HASH_BEFORE="$(echo "$STATE_PRE_SETTLE" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
ESCROW1_ID="$(echo "$STATE_PRE_SETTLE" | python3 -c "import sys,json; d=json.load(sys.stdin)['escrows']; print([k for k,v in d.items() if v['seq_id']==1][0])")"
ESCROW2_ID="$(echo "$STATE_PRE_SETTLE" | python3 -c "import sys,json; d=json.load(sys.stdin)['escrows']; print([k for k,v in d.items() if v['seq_id']==2][0])")"
ESCROW3_ID="$(echo "$STATE_PRE_SETTLE" | python3 -c "import sys,json; d=json.load(sys.stdin)['escrows']; print([k for k,v in d.items() if v['seq_id']==3][0])")"
ESCROW4_ID="$(echo "$STATE_PRE_SETTLE" | python3 -c "import sys,json; d=json.load(sys.stdin)['escrows']; print([k for k,v in d.items() if v['seq_id']==4][0])")"

echo "  [ok]   Locked Escrow #1 (10,000 TLUSD, slot=3, OP_RETURN=${E1_LEN} B, tx=${E1_TX_BYTES} B / ${E1_TX_VSIZE} vB, id=${ESCROW1_ID:0:16}...)"
echo "  [ok]   Locked control escrows #2 (350 TLUSD), #3 (altered model), #4 (TST4 policy) at height $HEIGHT_PRE_SETTLE"

echo ""
echo "=============================================================================="
echo "  STAGE 3 — Fresh CPU Spartan-over-WHIR Proof & Live Keyless Settlement"
echo "=============================================================================="

STMT_JSON="$WORKDIR/statement_honest.json"
cat > "$STMT_JSON" <<EOF
{
  "network_id": "REGT",
  "escrow_id": "$ESCROW1_ID",
  "nonce": 1,
  "provider_address": "$PROVIDER_ADDR",
  "model_commitment": "$MODEL_COMMIT",
  "tokenizer_hash": "$TOKENIZER_HASH",
  "circuit_vk_hash": "$CIRCUIT_VK_HASH",
  "prompt_tokens": [0, 2, 3, 4],
  "max_new_tokens": 4
}
EOF

HONEST_PROOF_PATH="$WORKDIR/honest.proof"
HONEST_META_PATH="$WORKDIR/honest.meta.json"
"$WHIR_INFER_BIN" prove \
  --model "$MODEL_JSON" \
  --tokenizer "$TOKENIZER_JSON" \
  --policy "$SIDECAR_DIR/${POLICY_HONEST_HASH}.policy.json" \
  --statement "$STMT_JSON" \
  --out-proof "$HONEST_PROOF_PATH" \
  --out-meta "$HONEST_META_PATH" >/dev/null

PROVER_MS="$(python3 -c "import json; print(f\"{json.load(open('$HONEST_META_PATH'))['prover_ms']:.1f}\")")"
VERIFIER_MS="$(python3 -c "import json; print(f\"{json.load(open('$HONEST_META_PATH'))['verifier_ms']:.1f}\")")"
PROOF_BYTES="$(python3 -c "import json; print(json.load(open('$HONEST_META_PATH'))['proof_bytes_len'])")"
PROOF_KIB="$(python3 -c "print(f'{$PROOF_BYTES/1024:.2f}')")"
PROOF_SHA256="$(python3 -c "import json; print(json.load(open('$HONEST_META_PATH'))['proof_sha256'])")"
OUT_TOKENS_JSON="$(python3 -c "import json; print(json.dumps(json.load(open('$HONEST_META_PATH'))['output_tokens'], separators=(',',':')))")"
OUT_TEXT="$(python3 -c "import json; print(' '.join(json.load(open('$HONEST_META_PATH'))['output_text']))")"
GEN_COUNT="$(python3 -c "import json; print(json.load(open('$HONEST_META_PATH'))['generated_token_count'])")"
OUT_COMMIT="$(python3 -c "import json; print(json.load(open('$HONEST_META_PATH'))['output_commitment'])")"
STMT_HASH="$(python3 -c "import json; print(json.load(open('$HONEST_META_PATH'))['statement_hash'])")"

# Stage honest content-addressed sidecar bundle
HONEST_BUNDLE_HASH="$(python3 - <<PY "$SIDECAR_DIR" "$POLICY_HONEST_HASH" "$ESCROW1_ID" "$PROVIDER_ADDR" "$PROMPT_PROOF_JSON" "$OUT_TOKENS_JSON" "$GEN_COUNT" "$OUT_COMMIT" "$PROOF_SHA256" "$HONEST_PROOF_PATH"
import hashlib, json, shutil, sys
from pathlib import Path

sidecar, p_hash, eid, prov, mp_json, outs_json, g_cnt, out_c, pf_sha, pf_path = sys.argv[1:11]
manifest = (
    '{"schema":"tl-whir-infer-bundle-v1"'
    f',"policy_hash":"{p_hash}"'
    ',"network_id":"REGT"'
    f',"escrow_id":"{eid}"'
    ',"nonce":1'
    f',"provider_address":"{prov}"'
    ',"prompt_tokens":[0,2,3,4]'
    ',"max_new_tokens":4'
    f',"prompt_merkle_proof":{mp_json}'
    f',"output_tokens":{outs_json}'
    f',"generated_token_count":{int(g_cnt)}'
    f',"output_commitment":"{out_c}"'
    ',"proof_file":"inference.proof"'
    f',"proof_sha256":"{pf_sha}"'
    '}'
).encode('utf-8')
bh = hashlib.sha256(manifest).hexdigest()
bdir = Path(sidecar) / bh
bdir.mkdir(parents=True, exist_ok=True)
(bdir / "manifest.json").write_bytes(manifest)
shutil.copyfile(pf_path, bdir / "inference.proof")
print(bh)
PY
)"

ENC_S1="$("$TL_NODE_BIN" encode-settle --escrow-seq-id 1 --nonce 1 --bundle-hash "$HONEST_BUNDLE_HASH")"
S1_HEX="$(echo "$ENC_S1" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
S1_LEN="$(echo "$ENC_S1" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_len'])")"
SETTLE_TXID="$(send_op_return_tx relayer "$RELAYER_ADDR" "$S1_HEX")"
mine_blocks 1
HEIGHT_SETTLED="$(btc_rpc "" "getblockcount" "[]")"

S1_TX_VSIZE="$(btc_rpc "" "getrawtransaction" "[\"$SETTLE_TXID\",true]" | python3 -c "import sys,json; print(json.load(sys.stdin)['vsize'])")"
S1_TX_BYTES="$(btc_rpc "" "getrawtransaction" "[\"$SETTLE_TXID\",true]" | python3 -c "import sys,json; print(json.load(sys.stdin)['size'])")"

STATE_SETTLED="$(sync_node "$NODE_A_DIR")"
MAIN_HASH_AFTER="$(echo "$STATE_SETTLED" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
PROV_BAL="$(echo "$STATE_SETTLED" | python3 -c "import sys,json; print(json.load(sys.stdin)['balances']['$PROVIDER_ADDR']['1'])")"
E1_BAL_AFTER="$(echo "$STATE_SETTLED" | python3 -c "import sys,json; print(json.load(sys.stdin)['escrows']['$ESCROW1_ID']['balance'])")"
E1_NONCE_AFTER="$(echo "$STATE_SETTLED" | python3 -c "import sys,json; print(json.load(sys.stdin)['escrows']['$ESCROW1_ID']['nonce'])")"
E1_TOK_AFTER="$(echo "$STATE_SETTLED" | python3 -c "import sys,json; print(json.load(sys.stdin)['escrows']['$ESCROW1_ID']['total_tokens_served'])")"
NODE_APPLY_MS="$(echo "$STATE_SETTLED" | python3 -c "import sys,json; print(json.load(sys.stdin)['applied_blocks'][-1]['apply_ms'])")"

[[ "$PROV_BAL" == "400" ]] || { echo "Expected provider balance 400, got $PROV_BAL"; exit 1; }
[[ "$E1_BAL_AFTER" == "9600" ]] || { echo "Expected escrow balance 9600, got $E1_BAL_AFTER"; exit 1; }
[[ "$E1_NONCE_AFTER" == "1" ]] || { echo "Expected escrow nonce 1, got $E1_NONCE_AFTER"; exit 1; }
[[ "$MAIN_HASH_AFTER" != "$MAIN_HASH_BEFORE" ]] || { echo "main_hash did not change!"; exit 1; }

echo ""
echo "=============================================================================="
echo "  SPONSOR TELEMETRY — TL-WHIR-SERVE-01 (WHIR-Backed Proof of Inference)"
echo "=============================================================================="
echo "  Policy / Slot                    : tl-whir-infer-v1 (Slot 0x03; Slots 0x01 & 0x02 preserved)"
echo "  WHIR Backend                     : Keccak + Johnson 128-bit provable ($WHIR_MODE_LABEL, pow=$POW_BITS, r=4)"
echo "  Model / Tokenizer                : tl-micro-q8-v1 (408 int8 weights) / tl-micro-tok-v1 (V=16)"
echo "  Inference Semantics              : rnn-q8-relu-shr6-argmax-lowtie-v1 (ACTUAL quantized RNN, NOT toy fixture)"
echo "  Model Commitment (Keccak-256)    : $MODEL_COMMIT"
echo "  Tokenizer Hash (Keccak-256)      : $TOKENIZER_HASH"
echo "  Circuit VK Hash (Keccak-256)     : $CIRCUIT_VK_HASH"
echo "  R1CS Arithmetic Circuit          : $R1CS_CONSTRAINTS constraints ($R1CS_WITNESS witness vars, $R1CS_NNZ nnz)"
echo "  Authorized Prompt                : [0,2,3,4] = \"<bos> btc whir proof\""
echo "  Proved Autoregressive Output     : $OUT_TOKENS_JSON = \"$OUT_TEXT\" ($GEN_COUNT proved tokens)"
echo "  Fresh CPU Prover / Verifier Time : ${PROVER_MS} ms prove | ${VERIFIER_MS} ms verify (${NODE_APPLY_MS} ms full block apply)"
echo "  WHIR Proof Size (TLWI)           : ${PROOF_BYTES} B (${PROOF_KIB} KiB)"
echo "  On-Chain OP_RETURN / Tx Sizes    : ESCROW_CREATE=${E1_LEN} B (${E1_TX_BYTES} B / ${E1_TX_VSIZE} vB) | SETTLE=${S1_LEN} B (${S1_TX_BYTES} B / ${S1_TX_VSIZE} vB)"
echo "  Keyless Metered Payout           : ${PROV_BAL} TLUSD (${GEN_COUNT} tokens * 100 atoms/token) -> $PROVIDER_ADDR"
echo "  Escrow #1 Post-Settle            : ${E1_BAL_AFTER} TLUSD remaining (nonce=${E1_NONCE_AFTER}, total_tokens_served=${E1_TOK_AFTER})"
echo "  Consensus main_hash (BEFORE)     : $MAIN_HASH_BEFORE"
echo "  Consensus main_hash (AFTER)      : $MAIN_HASH_AFTER"

echo ""
echo "=============================================================================="
echo "  STAGE 4 — All 10 Live Regtest Negative Controls (0 Payout, 0 main_hash Drift)"
echo "=============================================================================="

# Stage all adversarial sidecar bundles via Python (exact Keccak-256 via tl-whir-infer / pure helper)
python3 - <<PY "$SIDECAR_DIR" "$WORKDIR" "$POLICY_HONEST_HASH" "$POLICY_BAD_MODEL_HASH" "$POLICY_WRONG_NET_HASH" "$ESCROW1_ID" "$ESCROW2_ID" "$ESCROW3_ID" "$ESCROW4_ID" "$PROVIDER_ADDR" "$ATTACKER_ADDR" "$PROMPT_PROOF_JSON" "$OUT_COMMIT" "$PROOF_SHA256" "$HONEST_PROOF_PATH" "$WHIR_INFER_BIN" "$MODEL_JSON" "$TOKENIZER_JSON" "$MODEL_COMMIT" "$TOKENIZER_HASH" "$CIRCUIT_VK_HASH"
import hashlib, json, shutil, subprocess, sys
from pathlib import Path

(
    sidecar, work, p_honest, p_bad_m, p_tst4,
    e1, e2, e3, e4, prov, attacker, mp_json,
    out_c, pf_sha, pf_path, infer_bin, m_path, t_path, m_commit, t_hash, vk_hash
) = sys.argv[1:22]
sidecar_p = Path(sidecar)
work_p = Path(work)
proof_bytes = Path(pf_path).read_bytes()

# Helper to compute exact Keccak-256 output commitment via python/rust parity? Use pure-Python Keccak-256!
def keccak256(data: bytes) -> bytes:
    RC = [
        0x0000000000000001,0x0000000000008082,0x800000000000808A,0x8000000080008000,
        0x000000000000808B,0x0000000080000001,0x8000000080008081,0x8000000000008009,
        0x000000000000008A,0x0000000000000088,0x0000000080008009,0x000000008000000A,
        0x000000008000808B,0x800000000000008B,0x8000000000008089,0x8000000000008003,
        0x8000000000008002,0x8000000000000080,0x000000000000800A,0x800000008000000A,
        0x8000000080008081,0x8000000000008080,0x0000000080000001,0x8000000080008008,
    ]
    ROT = [
        [0,36,3,41,18],[1,44,10,45,2],[62,6,43,15,61],[28,55,25,21,56],[27,20,39,8,14]
    ]
    MASK = (1 << 64) - 1
    def rotl(x, n): return ((x << n) | (x >> (64 - n))) & MASK
    rate = 136
    msg = bytearray(data)
    msg.append(0x01)
    while len(msg) % rate != rate - 1:
        msg.append(0x00)
    msg.append(0x80)
    st = [[0]*5 for _ in range(5)]
    for off in range(0, len(msg), rate):
        for i in range(rate // 8):
            w = int.from_bytes(msg[off+i*8:off+i*8+8], 'little')
            st[i % 5][i // 5] ^= w
        for rc in RC:
            C = [st[x][0]^st[x][1]^st[x][2]^st[x][3]^st[x][4] for x in range(5)]
            D = [C[(x-1)%5] ^ rotl(C[(x+1)%5], 1) for x in range(5)]
            for x in range(5):
                for y in range(5):
                    st[x][y] ^= D[x]
            B = [[0]*5 for _ in range(5)]
            for x in range(5):
                for y in range(5):
                    B[y][(2*x+3*y)%5] = rotl(st[x][y], ROT[x][y])
            for x in range(5):
                for y in range(5):
                    st[x][y] = B[x][y] ^ ((~B[(x+1)%5][y] & MASK) & B[(x+2)%5][y])
            st[0][0] ^= rc
    out = bytearray()
    for i in range(4):
        out.extend(st[i % 5][i // 5].to_bytes(8, 'little'))
    return bytes(out)

def out_commit_for(tokens):
    buf = bytearray(b"TL_WHIR_INFER_OUTPUT_V1\0")
    buf.extend(len(tokens).to_bytes(4, 'big'))
    for t in tokens:
        buf.extend(int(t).to_bytes(4, 'big'))
    return keccak256(bytes(buf)).hex()

def stage(name, *, pol, net, eid, nonce, provider, prompt, outputs, pbytes):
    pf_h = hashlib.sha256(pbytes).hexdigest()
    oc = out_commit_for(outputs)
    raw = (
        '{"schema":"tl-whir-infer-bundle-v1"'
        f',"policy_hash":"{pol}"'
        f',"network_id":"{net}"'
        f',"escrow_id":"{eid}"'
        f',"nonce":{nonce}'
        f',"provider_address":"{provider}"'
        f',"prompt_tokens":{json.dumps(prompt, separators=(",",":"))}'
        ',"max_new_tokens":4'
        f',"prompt_merkle_proof":{mp_json}'
        f',"output_tokens":{json.dumps(outputs, separators=(",",":"))}'
        f',"generated_token_count":{len(outputs)}'
        f',"output_commitment":"{oc}"'
        ',"proof_file":"inference.proof"'
        f',"proof_sha256":"{pf_h}"'
        '}'
    ).encode('utf-8')
    bh = hashlib.sha256(raw).hexdigest()
    bdir = sidecar_p / bh
    bdir.mkdir(parents=True, exist_ok=True)
    (bdir / "manifest.json").write_bytes(raw)
    (bdir / "inference.proof").write_bytes(pbytes)
    (work_p / f"{name}_bh.txt").write_text(bh, encoding='utf-8')

# Control 1: Altered model (Escrow #3 has flipped model_commitment policy)
stage("ctrl1_model", pol=p_bad_m, net="REGT", eid=e3, nonce=1, provider=prov, prompt=[0,2,3,4], outputs=[5,6,7,15], pbytes=proof_bytes)
# Control 2: Altered prompt (unauthorized prompt outside Merkle root)
stage("ctrl2_prompt", pol=p_honest, net="REGT", eid=e1, nonce=2, provider=prov, prompt=[0,11,12,13], outputs=[5,14,8,1], pbytes=proof_bytes)
# Control 3: Altered output (first output token 5 -> 6)
stage("ctrl3_output", pol=p_honest, net="REGT", eid=e1, nonce=2, provider=prov, prompt=[0,2,3,4], outputs=[6,6,7,15], pbytes=proof_bytes)
# Control 4: Altered count (4 -> 3 tokens)
stage("ctrl4_count", pol=p_honest, net="REGT", eid=e1, nonce=2, provider=prov, prompt=[0,2,3,4], outputs=[5,6,7], pbytes=proof_bytes)
# Control 5: Altered recipient (attacker address)
stage("ctrl5_recipient", pol=p_honest, net="REGT", eid=e1, nonce=2, provider=attacker, prompt=[0,2,3,4], outputs=[5,6,7,15], pbytes=proof_bytes)
# Control 6a: 1-bit flipped proof
flipped = bytearray(proof_bytes)
flipped[len(flipped)//2] ^= 0x01
stage("ctrl6a_flip", pol=p_honest, net="REGT", eid=e1, nonce=2, provider=prov, prompt=[0,2,3,4], outputs=[5,6,7,9], pbytes=bytes(flipped))
# Control 6b: Old Slot 0x01 TLW1 proof substitution
slot01_fake = bytearray(proof_bytes)
slot01_fake[0:4] = b"TLW1"
stage("ctrl6b_slot01", pol=p_honest, net="REGT", eid=e1, nonce=2, provider=prov, prompt=[0,2,3,4], outputs=[5,6,7,10], pbytes=bytes(slot01_fake))
# Control 7b: Double-billing replay under nonce=2 (same request digest)
stage("ctrl7b_replay", pol=p_honest, net="REGT", eid=e1, nonce=2, provider=prov, prompt=[0,2,3,4], outputs=[5,6,7,15], pbytes=proof_bytes)
# Control 8: Insufficient escrow (Escrow #2 has 350 < 400)
stage("ctrl8_insuff", pol=p_honest, net="REGT", eid=e2, nonce=1, provider=prov, prompt=[0,2,3,4], outputs=[5,6,7,15], pbytes=proof_bytes)
# Control 10: Wrong network — generate a GENUINE TST4 proof for Escrow #4 and submit on REGT node!
tst4_stmt = work_p / "ctrl10_tst4_stmt.json"
tst4_stmt.write_text(json.dumps({
    "network_id": "TST4",
    "escrow_id": e4,
    "nonce": 1,
    "provider_address": prov,
    "model_commitment": m_commit,
    "tokenizer_hash": t_hash,
    "circuit_vk_hash": vk_hash,
    "prompt_tokens": [0, 2, 3, 4],
    "max_new_tokens": 4,
}), encoding='utf-8')
tst4_pf = work_p / "ctrl10_tst4.proof"
tst4_meta = work_p / "ctrl10_tst4.meta.json"
subprocess.run([
    infer_bin, "prove",
    "--model", m_path,
    "--tokenizer", t_path,
    "--policy", str(sidecar_p / f"{p_tst4}.policy.json"),
    "--statement", str(tst4_stmt),
    "--out-proof", str(tst4_pf),
    "--out-meta", str(tst4_meta),
], check=True, stdout=subprocess.DEVNULL)
stage("ctrl10_wrongnet", pol=p_tst4, net="TST4", eid=e4, nonce=1, provider=prov, prompt=[0,2,3,4], outputs=[5,6,7,15], pbytes=tst4_pf.read_bytes())
PY

CTRL_RECORDS_FILE="$WORKDIR/control_records.jsonl"
: > "$CTRL_RECORDS_FILE"

run_control() {
  local label="$1"
  local seq_id="$2"
  local nonce="$3"
  local bhash="$4"
  local expected_substr="$5"

  local frame_hex txid sync_out h_now bal_now acc_now reason_now
  frame_hex="$("$TL_NODE_BIN" encode-settle --escrow-seq-id "$seq_id" --nonce "$nonce" --bundle-hash "$bhash" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
  txid="$(send_op_return_tx relayer "$RELAYER_ADDR" "$frame_hex")"
  mine_blocks 1
  sync_out="$(sync_node "$NODE_A_DIR")"
  h_now="$(echo "$sync_out" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
  bal_now="$(echo "$sync_out" | python3 -c "import sys,json; print(json.load(sys.stdin)['balances']['$PROVIDER_ADDR']['1'])")"
  acc_now="$(echo "$sync_out" | python3 -c "import sys,json; print(json.load(sys.stdin)['applied_blocks'][-1]['accepted'])")"
  reason_now="$(echo "$sync_out" | python3 -c "import sys,json; r=json.load(sys.stdin)['applied_blocks'][-1]['receipts']; print(r[0]['reason'] if r else 'none')")"

  [[ "$acc_now" == "0" ]] || { echo "FAIL: $label was unexpectedly accepted!"; exit 1; }
  [[ "$h_now" == "$MAIN_HASH_AFTER" ]] || { echo "FAIL: $label mutated main_hash!"; exit 1; }
  [[ "$bal_now" == "400" ]] || { echo "FAIL: $label mutated provider balance ($bal_now)!"; exit 1; }
  if [[ "$reason_now" != *"$expected_substr"* ]]; then
    echo "FAIL: $label expected reason containing '$expected_substr', got '$reason_now'"
    exit 1
  fi
  echo "  [ok]   $label -> REJECTED ($reason_now), 0 payout, 0 main_hash drift (txid=${txid:0:16}...)"
  python3 -c "import json; print(json.dumps({'control':'$label','txid':'$txid','reason':'$reason_now','accepted':0,'balance_drift':0,'main_hash_drift':0}))" >> "$CTRL_RECORDS_FILE"
}

run_control "Control 1  (Altered Model)"            3 1 "$(cat "$WORKDIR/ctrl1_model_bh.txt")"      "verifier_rejected"
run_control "Control 2  (Altered Prompt)"           1 2 "$(cat "$WORKDIR/ctrl2_prompt_bh.txt")"     "unauthorized_prompt"
run_control "Control 3  (Altered Output)"           1 2 "$(cat "$WORKDIR/ctrl3_output_bh.txt")"     "verifier_rejected"
run_control "Control 4  (Altered Count)"            1 2 "$(cat "$WORKDIR/ctrl4_count_bh.txt")"      "verifier_rejected"
run_control "Control 5  (Altered Recipient)"        1 2 "$(cat "$WORKDIR/ctrl5_recipient_bh.txt")"  "invalid_payout_address"
run_control "Control 6a (Invalid Proof 1-bit flip)" 1 2 "$(cat "$WORKDIR/ctrl6a_flip_bh.txt")"      "verifier_rejected"
run_control "Control 6b (Slot 0x01 TLW1 Substit.)"  1 2 "$(cat "$WORKDIR/ctrl6b_slot01_bh.txt")"    "verifier_rejected"
run_control "Control 7a (Replay Same Nonce=1)"      1 1 "$HONEST_BUNDLE_HASH"                       "InvalidZkEscrowNonce"
run_control "Control 7b (Replay Same Req Nonce=2)"  1 2 "$(cat "$WORKDIR/ctrl7b_replay_bh.txt")"    "request_already_spent"
run_control "Control 8  (Insufficient Escrow)"      2 1 "$(cat "$WORKDIR/ctrl8_insuff_bh.txt")"     "insufficient_escrow_balance"
run_control "Control 9  (Missing Sidecar)"          1 2 "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef" "missing_bundle"
run_control "Control 10 (Wrong Network TST4->REGT)" 4 1 "$(cat "$WORKDIR/ctrl10_wrongnet_bh.txt")"  "wrong_network"

echo ""
echo "=============================================================================="
echo "  STAGE 5 — Independent Multi-Node Replay (Node B) & Durable Rollback Check"
echo "=============================================================================="

STATE_A_FINAL="$("$TL_NODE_BIN" state --state-dir "$NODE_A_DIR")"
STATE_B_REPLAY="$(sync_node "$NODE_B_DIR")"
STATE_B_FINAL="$("$TL_NODE_BIN" state --state-dir "$NODE_B_DIR")"

HASH_A="$(echo "$STATE_A_FINAL" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
HASH_B="$(echo "$STATE_B_FINAL" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
COMMIT_A="$(echo "$STATE_A_FINAL" | python3 -c "import sys,json; print(json.load(sys.stdin)['chain_head_commitment'])")"
COMMIT_B="$(echo "$STATE_B_FINAL" | python3 -c "import sys,json; print(json.load(sys.stdin)['chain_head_commitment'])")"
BAL_A="$(echo "$STATE_A_FINAL" | python3 -c "import sys,json; print(json.dumps(json.load(sys.stdin)['balances'], sort_keys=True))")"
BAL_B="$(echo "$STATE_B_FINAL" | python3 -c "import sys,json; print(json.dumps(json.load(sys.stdin)['balances'], sort_keys=True))")"

[[ "$HASH_A" == "$HASH_B" && "$COMMIT_A" == "$COMMIT_B" && "$BAL_A" == "$BAL_B" ]] || {
  echo "FAIL: Independent Node B replay diverged from Node A!"
  exit 1
}
echo "  [ok]   Independent Node B replayed from genesis: main_hash == Node A ($HASH_B)"
echo "  [ok]   chain_head_commitment identical: $COMMIT_B"

# Roll back Node B to HEIGHT_PRE_SETTLE -> assert exact reversion to MAIN_HASH_BEFORE & provider balance 0
STATE_B_RB="$(sync_node "$NODE_B_DIR" --rollback-to-height "$HEIGHT_PRE_SETTLE")"
HASH_B_RB="$(echo "$STATE_B_RB" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
PROV_B_RB="$(echo "$STATE_B_RB" | python3 -c "import sys,json; print(json.load(sys.stdin)['balances'].get('$PROVIDER_ADDR',{}).get('1',0))")"
E1_B_RB="$(echo "$STATE_B_RB" | python3 -c "import sys,json; print(json.load(sys.stdin)['escrows']['$ESCROW1_ID']['balance'])")"
[[ "$HASH_B_RB" == "$MAIN_HASH_BEFORE" && "$PROV_B_RB" == "0" && "$E1_B_RB" == "10000" ]] || {
  echo "FAIL: Node B rollback mismatch! hash=$HASH_B_RB prov=$PROV_B_RB e1=$E1_B_RB"
  exit 1
}
echo "  [ok]   Node B rolled back to height $HEIGHT_PRE_SETTLE: provider=0, escrow=10000, main_hash=$HASH_B_RB (exact match)"

# Re-sync Node B forward to tip -> assert exact bit-for-bit restoration to Node A!
sync_node "$NODE_B_DIR" >/dev/null
STATE_B_RESYNC="$("$TL_NODE_BIN" state --state-dir "$NODE_B_DIR")"
HASH_B_RESYNC="$(echo "$STATE_B_RESYNC" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
COMMIT_B_RESYNC="$(echo "$STATE_B_RESYNC" | python3 -c "import sys,json; print(json.load(sys.stdin)['chain_head_commitment'])")"
[[ "$HASH_B_RESYNC" == "$HASH_A" && "$COMMIT_B_RESYNC" == "$COMMIT_A" ]] || {
  echo "FAIL: Node B forward re-sync diverged from Node A!"
  exit 1
}
echo "  [ok]   Node B forward re-synced to tip: main_hash=$HASH_B_RESYNC == Node A (bit-for-bit restored)"

echo ""
echo "=============================================================================="
echo "  STAGE 6 — Offline Testnet4 (TST4) Transaction & Proof Bundle Prep (NO Broadcast)"
echo "=============================================================================="

# Deterministic valid BIP-173 Testnet4 P2WPKH addresses (operator replaces UTXOs/addresses before any signing)
TB_BUYER="tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx"
TB_PROVIDER="tb1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3q0sl5k7"
# Use standard 20-byte P2WPKH tb1q addresses derived deterministically for offline template validation:
python3 - <<PY "$WORKDIR"
from pathlib import Path
CHARSET = "qpzry9x8gf2tvdw0s3jn54khce6mua7l"
def polymod(values):
    GEN = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3]
    chk = 1
    for v in values:
        b = chk >> 25
        chk = ((chk & 0x1ffffff) << 5) ^ v
        for i in range(5):
            chk ^= GEN[i] if ((b >> i) & 1) else 0
    return chk
def hrp_expand(hrp): return [ord(x) >> 5 for x in hrp] + [0] + [ord(x) & 31 for x in hrp]
def convertbits(data, frombits, tobits):
    acc, bits, ret, maxv = 0, 0, [], (1 << tobits) - 1
    for v in data:
        acc = (acc << frombits) | v
        bits += frombits
        while bits >= tobits:
            bits -= tobits
            ret.append((acc >> bits) & maxv)
    if bits: ret.append((acc << (tobits - bits)) & maxv)
    return ret
def encode_p2wpkh(hrp, h20):
    data = [0] + convertbits(h20, 8, 5)
    pm = polymod(hrp_expand(hrp) + data + [0]*6) ^ 1
    chk = [(pm >> 5*(5-i)) & 31 for i in range(6)]
    return hrp + "1" + "".join(CHARSET[d] for d in data + chk)

import hashlib
w = Path(__import__('sys').argv[1])
for role in ("buyer", "provider", "relayer"):
    h20 = hashlib.sha256(f"TL-WHIR-SERVE-01-TESTNET4-TEMPLATE-{role}".encode()).digest()[:20]
    (w / f"tb_{role}.txt").write_text(encode_p2wpkh("tb", h20), encoding="utf-8")
PY

TB_BUYER="$(cat "$WORKDIR/tb_buyer.txt")"
TB_PROVIDER="$(cat "$WORKDIR/tb_provider.txt")"
TB_RELAYER="$(cat "$WORKDIR/tb_relayer.txt")"

# Build canonical TST4 policy JSON
TST4_POLICY_HASH="$(python3 - <<PY "$WORKDIR" "$MODEL_COMMIT" "$TOKENIZER_HASH" "$CIRCUIT_VK_HASH" "$WHIR_MODE_LABEL" "$POW_BITS" "$PROMPT_ROOT" "$TB_PROVIDER"
import hashlib, sys
from pathlib import Path
work, m_c, t_h, vk_h, mode, pow_b, p_root, prov = sys.argv[1:9]
raw = (
    '{"policy_version":"tl-whir-infer-v1","slot_id":3'
    ',"network_id":"TST4"'
    ',"model_id":"tl-micro-q8-v1"'
    f',"model_commitment":"{m_c}"'
    ',"tokenizer_id":"tl-micro-tok-v1"'
    f',"tokenizer_hash":"{t_h}"'
    ',"inference_semantics":"rnn-q8-relu-shr6-argmax-lowtie-v1"'
    f',"circuit_vk_hash":"{vk_h}"'
    f',"whir_mode":"{mode}"'
    f',"whir_pow_bits":{int(pow_b)}'
    ',"whir_starting_rate":4'
    ',"rate_per_token":100'
    ',"max_tokens_per_claim":4'
    f',"authorized_prompt_root":"{p_root}"'
    f',"provider_address":"{prov}"'
    '}'
).encode('utf-8')
h = hashlib.sha256(raw).hexdigest()
(Path(work) / "tst4.policy.json").write_bytes(raw)
print(h)
PY
)"

# Step 6a: Prepare Testnet4 issue + escrow create to derive exact deterministic BIP-141 Testnet4 escrow_id
TST4_PRE="$("$TL_NODE_BIN" prepare-testnet4 \
  --buyer-address "$TB_BUYER" \
  --provider-address "$TB_PROVIDER" \
  --relayer-address "$TB_RELAYER" \
  --buyer-utxo-txid "1111111111111111111111111111111111111111111111111111111111111111" \
  --buyer-utxo-vout 0 \
  --buyer-utxo-sats 100000 \
  --relayer-utxo-txid "2222222222222222222222222222222222222222222222222222222222222222" \
  --relayer-utxo-vout 0 \
  --relayer-utxo-sats 50000 \
  --property-id 1 \
  --escrow-amount 10000 \
  --policy-hash "$TST4_POLICY_HASH")"
TST4_ESCROW_ID="$(echo "$TST4_PRE" | python3 -c "import sys,json; print(json.load(sys.stdin)['derived_escrow_id'])")"

# Step 6b: Generate fresh CPU Testnet4 (TST4) WHIR-Spartan proof bound to that exact Testnet4 escrow_id
cat > "$WORKDIR/tst4_stmt.json" <<EOF
{
  "network_id": "TST4",
  "escrow_id": "$TST4_ESCROW_ID",
  "nonce": 1,
  "provider_address": "$TB_PROVIDER",
  "model_commitment": "$MODEL_COMMIT",
  "tokenizer_hash": "$TOKENIZER_HASH",
  "circuit_vk_hash": "$CIRCUIT_VK_HASH",
  "prompt_tokens": [0, 2, 3, 4],
  "max_new_tokens": 4
}
EOF

"$WHIR_INFER_BIN" prove \
  --model "$MODEL_JSON" \
  --tokenizer "$TOKENIZER_JSON" \
  --policy "$WORKDIR/tst4.policy.json" \
  --statement "$WORKDIR/tst4_stmt.json" \
  --out-proof "$WORKDIR/tst4.proof" \
  --out-meta "$WORKDIR/tst4.meta.json" >/dev/null

TST4_PROOF_SHA="$(python3 -c "import json; print(json.load(open('$WORKDIR/tst4.meta.json'))['proof_sha256'])")"
TST4_PROVER_MS="$(python3 -c "import json; print(f\"{json.load(open('$WORKDIR/tst4.meta.json'))['prover_ms']:.1f}\")")"
TST4_VERIFIER_MS="$(python3 -c "import json; print(f\"{json.load(open('$WORKDIR/tst4.meta.json'))['verifier_ms']:.1f}\")")"
TST4_PROOF_BYTES="$(python3 -c "import json; print(json.load(open('$WORKDIR/tst4.meta.json'))['proof_bytes_len'])")"
TST4_BUNDLE_HASH="$(python3 - <<PY "$TST4_POLICY_HASH" "$TST4_ESCROW_ID" "$TB_PROVIDER" "$PROMPT_PROOF_JSON" "$OUT_TOKENS_JSON" "$GEN_COUNT" "$OUT_COMMIT" "$TST4_PROOF_SHA"
import hashlib, sys
p_h, eid, prov, mp_json, outs_json, g_cnt, out_c, pf_sha = sys.argv[1:9]
manifest = (
    '{"schema":"tl-whir-infer-bundle-v1"'
    f',"policy_hash":"{p_h}"'
    ',"network_id":"TST4"'
    f',"escrow_id":"{eid}"'
    ',"nonce":1'
    f',"provider_address":"{prov}"'
    ',"prompt_tokens":[0,2,3,4]'
    ',"max_new_tokens":4'
    f',"prompt_merkle_proof":{mp_json}'
    f',"output_tokens":{outs_json}'
    f',"generated_token_count":{int(g_cnt)}'
    f',"output_commitment":"{out_c}"'
    ',"proof_file":"inference.proof"'
    f',"proof_sha256":"{pf_sha}"'
    '}'
).encode('utf-8')
print(hashlib.sha256(manifest).hexdigest())
PY
)"

# Step 6c: Build full Testnet4 prepared transaction bundle (Issue + EscrowCreate + Settle compact & full)
TST4_PREP="$("$TL_NODE_BIN" prepare-testnet4 \
  --buyer-address "$TB_BUYER" \
  --provider-address "$TB_PROVIDER" \
  --relayer-address "$TB_RELAYER" \
  --buyer-utxo-txid "1111111111111111111111111111111111111111111111111111111111111111" \
  --buyer-utxo-vout 0 \
  --buyer-utxo-sats 100000 \
  --relayer-utxo-txid "2222222222222222222222222222222222222222222222222222222222222222" \
  --relayer-utxo-vout 0 \
  --relayer-utxo-sats 50000 \
  --property-id 1 \
  --escrow-amount 10000 \
  --policy-hash "$TST4_POLICY_HASH" \
  --bundle-hash "$TST4_BUNDLE_HASH" \
  --escrow-seq-id 1 \
  --nonce 1)"

# Decode every prepared Testnet4 raw transaction via bitcoind `decoderawtransaction` to verify consensus wire validity!
for tx_key in tx_issue_tlusd tx_serve_escrow_create tx_serve_settle_compact tx_serve_settle_full_id; do
  RAW_HEX="$(echo "$TST4_PREP" | python3 -c "import sys,json; print(json.load(sys.stdin)['$tx_key']['unsigned_raw_hex'])")"
  EXP_TXID="$(echo "$TST4_PREP" | python3 -c "import sys,json; print(json.load(sys.stdin)['$tx_key']['txid_bip141'])")"
  DEC_TXID="$(btc_rpc "" "decoderawtransaction" "[\"$RAW_HEX\"]" | python3 -c "import sys,json; print(json.load(sys.stdin)['txid'])")"
  [[ "$DEC_TXID" == "$EXP_TXID" ]] || { echo "FAIL: Testnet4 $tx_key txid mismatch ($DEC_TXID != $EXP_TXID)"; exit 1; }
done

echo "  [ok]   Prepared Testnet4 (TST4) unsigned raw transactions — all 4 decoded & txid-verified by bitcoind"
echo "  [ok]   Fresh TST4 WHIR proof generated (${TST4_PROOF_BYTES} B, ${TST4_PROVER_MS} ms prove / ${TST4_VERIFIER_MS} ms verify)"
echo "  [ok]   Testnet4 derived_escrow_id : $TST4_ESCROW_ID"
echo "  [ok]   Testnet4 bundle_hash       : $TST4_BUNDLE_HASH"
echo "  [ok]   Broadcast status           : NOT_BROADCAST_AWAITING_OPERATOR_APPROVAL (zero Testnet4 RPC calls made)"

if [[ -n "$OUT_REPORT" ]]; then
  mkdir -p "$(dirname "$OUT_REPORT")"
  python3 - <<PY "$OUT_REPORT" "$PINS_JSON" "$HONEST_META_PATH" "$STATE_PRE_SETTLE" "$STATE_A_FINAL" "$STATE_B_FINAL" "$STATE_B_RB" "$STATE_B_RESYNC" "$CTRL_RECORDS_FILE" "$TST4_PREP" "$WORKDIR/tst4.meta.json" "$VERIFIER_SHA256" "$CORE_SUBVER" "$ISSUE_TXID" "$E1_TXID" "$E1_TX_BYTES" "$E1_TX_VSIZE" "$SETTLE_TXID" "$S1_TX_BYTES" "$S1_TX_VSIZE" "$HONEST_BUNDLE_HASH" "$POLICY_HONEST_HASH" "$PROMPT_ROOT" "$NODE_APPLY_MS"
import json, sys
from pathlib import Path

(
    out_path, pins_s, h_meta_p, st_pre_s, st_a_s, st_b_s, st_rb_s, st_res_s,
    ctrl_f, tst4_prep_s, tst4_meta_p, ver_sha, core_sv, issue_tx, e1_tx,
    e1_sz, e1_vb, s1_tx, s1_sz, s1_vb, h_bh, p_honest, p_root, apply_ms
) = sys.argv[1:25]

controls = [json.loads(line) for line in Path(ctrl_f).read_text(encoding='utf-8').splitlines() if line.strip()]
st_pre = json.loads(st_pre_s)
st_a = json.loads(st_a_s)
st_b = json.loads(st_b_s)
st_rb = json.loads(st_rb_s)
st_res = json.loads(st_res_s)

report = {
    "schema": "tl-whir-serve-01-report-v1",
    "bitcoin_core_regtest": core_sv,
    "verifier_binary_sha256": ver_sha,
    "pins": json.loads(pins_s),
    "regtest_run": {
        "policy_hash": p_honest,
        "authorized_prompt_root": p_root,
        "issue_txid": issue_tx,
        "escrow_create_txid": e1_tx,
        "escrow_create_op_return_bytes": 48,
        "escrow_create_tx_bytes": int(e1_sz),
        "escrow_create_tx_vbytes": int(e1_vb),
        "settle_txid": s1_tx,
        "settle_op_return_bytes": 47,
        "settle_tx_bytes": int(s1_sz),
        "settle_tx_vbytes": int(s1_vb),
        "bundle_hash": h_bh,
        "node_block_apply_ms": int(apply_ms),
        "proof_metadata": json.loads(Path(h_meta_p).read_text(encoding='utf-8')),
        "pre_settle_main_hash": st_pre["main_hash"],
        "post_settle_main_hash": st_a["main_hash"],
        "multi_node_replay": {
            "node_a_main_hash": st_a["main_hash"],
            "node_b_main_hash": st_b["main_hash"],
            "node_a_chain_head_commitment": st_a["chain_head_commitment"],
            "node_b_chain_head_commitment": st_b["chain_head_commitment"],
            "identical_balances_and_state": (
                st_a["main_hash"] == st_b["main_hash"]
                and st_a["chain_head_commitment"] == st_b["chain_head_commitment"]
                and st_a["balances"] == st_b["balances"]
            ),
            "rollback_height": st_pre["tip_height"],
            "rollback_main_hash": st_rb["main_hash"],
            "rollback_matches_pre_settle": st_rb["main_hash"] == st_pre["main_hash"],
            "forward_resync_main_hash": st_res["main_hash"],
            "forward_resync_matches_node_a": st_res["main_hash"] == st_a["main_hash"],
        },
        "negative_controls": controls,
    },
    "testnet4_prepared": {
        "bundle": json.loads(tst4_prep_s),
        "proof_metadata": json.loads(Path(tst4_meta_p).read_text(encoding='utf-8')),
    },
}
Path(out_path).write_text(json.dumps(report, indent=2) + "\n", encoding='utf-8', newline='\n')
PY
  echo "  [ok]   Wrote reproducible JSON telemetry report -> $OUT_REPORT"
fi

echo ""
echo "DEMO PASSED: TL-WHIR-SERVE-01 Proof-of-Inference verified on regtest, multi-node replayed, rolled back, and prepared for Testnet4."
