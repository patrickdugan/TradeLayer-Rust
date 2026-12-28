#!/usr/bin/env bash
# TradeLayer Slot 0x04 (`tl-btc-pay-v1`) — Bonded Pure-BTC Payment Clearing Demo
#
# End-to-end live Bitcoin Core regtest demonstration of:
#   1. Cooperative Happy Path (Order #1):
#      - Seller locks 5,000 TLUSD sale + 1,000 TLUSD Seller Bond via 68 B BTC_PAY_CREATE (0x2b).
#      - Buyer locks order via 7 B BTC_PAY_ACCEPT (0x2c); illegal early Seller cancel is REJECTED.
#      - Buyer pays 50,000 sats pure L1 BTC (ZERO OP_RETURN on the BTC payment tx!).
#      - Seller confirms and calls 7 B BTC_PAY_COOP_RELEASE (0x2d): Buyer gets 5,000 TLUSD,
#        Seller reclaims 100% of 1,000 TLUSD bond with ZERO ZK proving cost.
#   2. Unilateral Pure-BTC ZK Proof Clear + Seller Bond Slash (Order #2):
#      - Seller locks 10,000 TLUSD sale + 2,000 TLUSD Seller Bond (100% slash after 2-block grace).
#      - Buyer accepts & sends 75,000 sats pure L1 BTC (ZERO OP_RETURN!).
#      - Seller stalls past coop_grace_blocks.
#      - Unprivileged Relayer proves the real Bitcoin header + Merkle path + SegWit output +
#        value >= 75,000 sats + scriptPubKey + nullifier using Spartan-over-WHIR (Keccak + Johnson
#        128-bit) on CPU, and broadcasts compact 71 B BTC_PAY_ZK_CLEAR (0x2e).
#      - TradeLayer verifies the proof against its canonical observed Bitcoin block anchor:
#        Buyer receives 10,000 TLUSD sale + 2,000 TLUSD slashed Seller Bond (12,000 TLUSD total),
#        and payment_nullifier is globally consumed (btc_txid never posted to TradeLayer!).
#   3. Five Live Regtest Adversarial Controls (0 balance drift, 0 main_hash drift).
#   4. Independent Node B Replay + Durable TLRG\x07 Rollback & Forward Re-Sync bit-for-bit identity.
#
# Usage:
#   scripts/demo_btc_pay_zk_bond.sh [--zk] [--pow-bits 20] [--out-report path.json] [--keep]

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
      sed -n '1,29p' "$0"
      exit 0
      ;;
    *) echo "Unknown argument: $1" >&2; exit 2 ;;
  esac
done

BITCOIND_BIN="${BITCOIND_BIN:-$(command -v bitcoind || true)}"
TL_NODE_BIN="${TL_NODE_BIN:-$REPO_ROOT/target/release/tradelayer-btc-pay}"
BTC_PAY_BIN="${BTC_PAY_BIN:-$(command -v tl-btc-pay || true)}"

for req in "$BITCOIND_BIN" "$TL_NODE_BIN" "$BTC_PAY_BIN"; do
  if [[ -z "$req" || ! -e "$req" ]]; then
    echo "ERROR: required dependency missing: '$req'" >&2
    exit 1
  fi
done

WORK_BASE="${TMPDIR:-/tmp}"
WORKDIR="$(mktemp -d "${WORK_BASE%/}/tl-btc-pay-slot04.XXXXXX")"
BITCOIN_DIR="$WORKDIR/regtest"
SIDECAR_DIR="$WORKDIR/sidecar"
NODE_A_DIR="$WORKDIR/node_a"
NODE_B_DIR="$WORKDIR/node_b"
mkdir -p "$BITCOIN_DIR" "$SIDECAR_DIR" "$NODE_A_DIR" "$NODE_B_DIR"

RPC_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
RPC_USER="tlbtcpay"
RPC_PASS="tlbtcpay_regtest_pass"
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
    --verifier-bin "$BTC_PAY_BIN" \
    --expected-verifier-sha256 "$VERIFIER_SHA256" \
    "$@"
}

WHIR_MODE_LABEL="Standard"
ZK_FLAG=()
if [[ "$ZK_MODE" -eq 1 ]]; then
  WHIR_MODE_LABEL="ZeroKnowledge"
  ZK_FLAG=(--zk)
fi

VERIFIER_SHA256="$(sha256sum "$BTC_PAY_BIN" | awk '{print $1}')"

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
btc_rpc "" "createwallet" '["seller"]' >/dev/null
btc_rpc "" "createwallet" '["buyer"]' >/dev/null
btc_rpc "" "createwallet" '["buyer_btc"]' >/dev/null
btc_rpc "" "createwallet" '["relayer"]' >/dev/null

MINER_ADDR="$(btc_rpc miner "getnewaddress" '["","bech32"]')"
SELLER_ADDR="$(btc_rpc seller "getnewaddress" '["","bech32"]')"
BUYER_ADDR="$(btc_rpc buyer "getnewaddress" '["","bech32"]')"
BUYER_BTC_ADDR="$(btc_rpc buyer_btc "getnewaddress" '["","bech32"]')"
RELAYER_ADDR="$(btc_rpc relayer "getnewaddress" '["","bech32"]')"

SELLER_SPK_HEX="$(btc_rpc seller "getaddressinfo" "[\"$SELLER_ADDR\"]" | python3 -c "import sys,json; print(json.load(sys.stdin)['scriptPubKey'])")"
SELLER_SPK_SHA256="$(python3 -c "import hashlib; print(hashlib.sha256(bytes.fromhex('$SELLER_SPK_HEX')).hexdigest())")"

mine_blocks 101
btc_rpc miner "sendtoaddress" "[\"$SELLER_ADDR\",5.0]" >/dev/null
btc_rpc miner "sendtoaddress" "[\"$BUYER_ADDR\",5.0]" >/dev/null
btc_rpc miner "sendtoaddress" "[\"$BUYER_BTC_ADDR\",5.0]" >/dev/null
btc_rpc miner "sendtoaddress" "[\"$RELAYER_ADDR\",5.0]" >/dev/null
mine_blocks 1
HEIGHT_START="$(btc_rpc "" "getblockcount" "[]")"

PINS_JSON="$("$BTC_PAY_BIN" inspect-pins "${ZK_FLAG[@]}" --pow-bits "$POW_BITS" --tx-sha-blocks 2 --merkle-depth 1)"
R1CS_CONSTRAINTS="$(echo "$PINS_JSON" | python3 -c "import sys,json; print(json.load(sys.stdin)['r1cs_constraints_used'])")"
R1CS_WITNESS="$(echo "$PINS_JSON" | python3 -c "import sys,json; print(json.load(sys.stdin)['r1cs_witness_used'])")"
R1CS_NNZ="$(echo "$PINS_JSON" | python3 -c "import sys,json; print(json.load(sys.stdin)['r1cs_nnz'])")"
R1CS_HASH="$(echo "$PINS_JSON" | python3 -c "import sys,json; print(json.load(sys.stdin)['r1cs_hash'])")"
CIRCUIT_VK_HASH="$(echo "$PINS_JSON" | python3 -c "import sys,json; print(json.load(sys.stdin)['circuit_vk_hash'])")"

echo "  [ok]   Connected to Bitcoin Core regtest $CORE_SUBVER at height $HEIGHT_START"
echo "  [info] seller   : $SELLER_ADDR (P2WPKH spk=$SELLER_SPK_HEX)"
echo "  [info] buyer    : $BUYER_ADDR"
echo "  [info] relayer  : $RELAYER_ADDR (unprivileged — zero escrow custody keys)"
echo "  [info] circuit  : $R1CS_CONSTRAINTS R1CS constraints / $R1CS_WITNESS witness vars / $R1CS_NNZ nnz (vk=${CIRCUIT_VK_HASH:0:16}...)"

# Stage canonical Slot 0x04 policies:
#   policy_coop     : 50,000 sats, 1 conf, 2-block grace, 100% slash
#   policy_zk_slash : 75,000 sats, 1 conf, 2-block grace, 100% slash
#   policy_wrong_net: TST4 network policy (Control 5)
python3 - <<PY "$SIDECAR_DIR" "$SELLER_SPK_HEX" "$SELLER_SPK_SHA256" "$WHIR_MODE_LABEL" "$POW_BITS" "$WORKDIR"
import hashlib, sys
from pathlib import Path

sidecar = Path(sys.argv[1])
spk_hex, spk_sha, mode, pow_b, work = sys.argv[2:7]

def write_policy(label, net_id, sats, min_conf, grace, slash_bps):
    raw = (
        '{"policy_version":"tl-btc-pay-v1","slot_id":4'
        f',"network_id":"{net_id}"'
        f',"seller_script_pubkey":"{spk_hex}"'
        f',"seller_script_sha256":"{spk_sha}"'
        f',"required_sats":{sats}'
        f',"min_confirmations":{min_conf}'
        ',"max_tx_sha_blocks":4'
        ',"max_merkle_depth":8'
        f',"whir_mode":"{mode}"'
        f',"whir_pow_bits":{int(pow_b)}'
        ',"whir_starting_rate":4'
        f',"coop_grace_blocks":{grace}'
        f',"bond_slash_bps":{slash_bps}'
        '}'
    ).encode("utf-8")
    h = hashlib.sha256(raw).hexdigest()
    (sidecar / f"{h}.policy.json").write_bytes(raw)
    (Path(work) / f"{label}_hash.txt").write_text(h, encoding="utf-8")

write_policy("policy_coop", "REGT", 50000, 1, 2, 10000)
write_policy("policy_zk_slash", "REGT", 75000, 1, 2, 10000)
write_policy("policy_wrong_net", "TST4", 75000, 1, 2, 10000)
PY

POL_COOP_HASH="$(cat "$WORKDIR/policy_coop_hash.txt")"
POL_ZK_HASH="$(cat "$WORKDIR/policy_zk_slash_hash.txt")"
POL_NET_HASH="$(cat "$WORKDIR/policy_wrong_net_hash.txt")"

echo ""
echo "=============================================================================="
echo "  STAGE 2 — Flow A: Cooperative Happy Path (Zero ZK Cost, 100% Bond Returned)"
echo "=============================================================================="

# Issue 1,000,000 TLUSD from seller (base-36 "lfls" = 1_000_000)
ISSUE_HEX="$(python3 -c "print(b'tl1lfls,TLUSD,0,0,0,0,0,0'.hex())")"
ISSUE_TXID="$(send_op_return_tx seller "$SELLER_ADDR" "$ISSUE_HEX")"
mine_blocks 1
STATE_ISSUED="$(sync_node "$NODE_A_DIR")"
SELLER_BAL_0="$(echo "$STATE_ISSUED" | python3 -c "import sys,json; print(json.load(sys.stdin)['balances']['$SELLER_ADDR']['1'])")"
[[ "$SELLER_BAL_0" == "1000000" ]] || { echo "Issuance mismatch: $SELLER_BAL_0"; exit 1; }
echo "  [ok]   Seller issued 1,000,000 TLUSD (txid=$ISSUE_TXID)"

# Seller creates Order #1: 5,000 TLUSD sale + 1,000 TLUSD Seller Bond, expiry = current + 40
EXPIRY_1="$(( $(btc_rpc "" "getblockcount" "[]") + 40 ))"
ENC_C1="$("$TL_NODE_BIN" encode-create --sale-property-id 1 --sale-amount 5000 --bond-property-id 1 --bond-amount 1000 --expiry-height "$EXPIRY_1" --policy-hash "$POL_COOP_HASH")"
C1_HEX="$(echo "$ENC_C1" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
C1_BYTES="$(echo "$ENC_C1" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_bytes'])")"
C1_TXID="$(send_op_return_tx seller "$SELLER_ADDR" "$C1_HEX")"
mine_blocks 1
sync_node "$NODE_A_DIR" >/dev/null
echo "  [ok]   Order #1 created (5,000 TLUSD + 1,000 TLUSD Seller Bond, frame=${C1_BYTES} B <= 80 B)"

# Buyer accepts Order #1 (7 B)
ENC_A1="$("$TL_NODE_BIN" encode-accept --order-seq-id 1)"
A1_HEX="$(echo "$ENC_A1" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
A1_BYTES="$(echo "$ENC_A1" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_bytes'])")"
send_op_return_tx buyer "$BUYER_ADDR" "$A1_HEX" >/dev/null
mine_blocks 1
STATE_A1="$(sync_node "$NODE_A_DIR")"
HASH_LOCKED_1="$(echo "$STATE_A1" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
echo "  [ok]   Buyer locked Order #1 (Open -> Locked, frame=${A1_BYTES} B)"

# Anti-griefing check: Seller attempts illegal early cancel while Locked -> MUST BE REJECTED!
CANCEL1_HEX="$("$TL_NODE_BIN" encode-cancel-or-expire --order-seq-id 1 | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
send_op_return_tx seller "$SELLER_ADDR" "$CANCEL1_HEX" >/dev/null
mine_blocks 1
STATE_CANCEL_ATTEMPT="$(sync_node "$NODE_A_DIR")"
HASH_AFTER_CANCEL_ATTEMPT="$(echo "$STATE_CANCEL_ATTEMPT" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
[[ "$HASH_AFTER_CANCEL_ATTEMPT" == "$HASH_LOCKED_1" ]] || { echo "Early cancel mutated state!"; exit 1; }
echo "  [ok]   Illegal early Seller cancel while Locked REJECTED (0 state drift)"

# Buyer sends PURE L1 BTC payment from an unrelated BTC wallet (50,000 sats = 0.00050000 BTC, ZERO OP_RETURN!)
COOP_BTC_TXID="$(btc_rpc buyer_btc "sendtoaddress" "[\"$SELLER_ADDR\",0.00050000]")"
mine_blocks 1
sync_node "$NODE_A_DIR" >/dev/null
echo "  [ok]   Buyer paid 50,000 sats pure L1 BTC (txid=$COOP_BTC_TXID, 0 OP_RETURN outputs)"

# Seller calls BTC_PAY_COOP_RELEASE (7 B) -> Buyer gets 5,000 TLUSD, Seller reclaims 100% of 1,000 bond!
COOP_REL_HEX="$("$TL_NODE_BIN" encode-coop-release --order-seq-id 1 | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
send_op_return_tx seller "$SELLER_ADDR" "$COOP_REL_HEX" >/dev/null
mine_blocks 1
STATE_COOP_DONE="$(sync_node "$NODE_A_DIR")"
BUYER_AFTER_COOP="$(echo "$STATE_COOP_DONE" | python3 -c "import sys,json; print(json.load(sys.stdin)['balances']['$BUYER_ADDR']['1'])")"
SELLER_AFTER_COOP="$(echo "$STATE_COOP_DONE" | python3 -c "import sys,json; print(json.load(sys.stdin)['balances']['$SELLER_ADDR']['1'])")"
[[ "$BUYER_AFTER_COOP" == "5000" ]] || { echo "Expected buyer=5000, got $BUYER_AFTER_COOP"; exit 1; }
[[ "$SELLER_AFTER_COOP" == "995000" ]] || { echo "Expected seller=995000, got $SELLER_AFTER_COOP"; exit 1; }
echo "  [ok]   Order #1 COOPERATIVELY RELEASED: buyer=5,000 TLUSD, seller=995,000 TLUSD (100% bond returned, 0 ZK cost!)"

echo ""
echo "=============================================================================="
echo "  STAGE 3 — Flow B: Unilateral Pure-BTC ZK Clear + 100% Seller Bond Slash"
echo "=============================================================================="

# Seller creates Order #2: 10,000 TLUSD sale + 2,000 TLUSD Seller Bond, 75,000 sats BTC
EXPIRY_2="$(( $(btc_rpc "" "getblockcount" "[]") + 40 ))"
C2_HEX="$("$TL_NODE_BIN" encode-create --sale-property-id 1 --sale-amount 10000 --bond-property-id 1 --bond-amount 2000 --expiry-height "$EXPIRY_2" --policy-hash "$POL_ZK_HASH" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
C2_TXID="$(send_op_return_tx seller "$SELLER_ADDR" "$C2_HEX")"
mine_blocks 1
STATE_C2="$(sync_node "$NODE_A_DIR")"
ORDER2_ID="$(echo "$STATE_C2" | python3 -c "import sys,json; d=json.load(sys.stdin)['orders']; print([k for k,v in d.items() if v['seq_id']==2][0])")"
echo "  [ok]   Order #2 created (10,000 TLUSD + 2,000 TLUSD Bond, id=${ORDER2_ID:0:16}...)"

# Buyer accepts Order #2
A2_HEX="$("$TL_NODE_BIN" encode-accept --order-seq-id 2 | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
send_op_return_tx buyer "$BUYER_ADDR" "$A2_HEX" >/dev/null
mine_blocks 1
sync_node "$NODE_A_DIR" >/dev/null

# Buyer sends PURE L1 BTC payment from an unrelated BTC wallet (75,000 sats = 0.00075000 BTC, ZERO OP_RETURN!)
ZK_BTC_TXID="$(btc_rpc buyer_btc "sendtoaddress" "[\"$SELLER_ADDR\",0.00075000]")"
mine_blocks 1
PAY_BLOCK_HEIGHT="$(btc_rpc "" "getblockcount" "[]")"
PAY_BLOCK_HASH="$(btc_rpc "" "getblockhash" "[$PAY_BLOCK_HEIGHT]")"
sync_node "$NODE_A_DIR" >/dev/null

# Seller stalls past coop_grace_blocks (2 blocks after accept -> mine 1 more block so grace elapses!)
mine_blocks 1
HEIGHT_PRE_ZK_CLEAR="$(btc_rpc "" "getblockcount" "[]")"
STATE_PRE_ZK="$(sync_node "$NODE_A_DIR")"
MAIN_HASH_PRE_ZK="$(echo "$STATE_PRE_ZK" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"

# Extract REAL Bitcoin header, raw SegWit tx, Merkle path, vout, and nullifier directly from bitcoind!
RAW_HDR_HEX="$(btc_rpc "" "getblockheader" "[\"$PAY_BLOCK_HASH\",false]")"
RAW_TX_HEX="$(btc_rpc "" "getrawtransaction" "[\"$ZK_BTC_TXID\",false]")"
TX_DEC_JSON="$(btc_rpc "" "getrawtransaction" "[\"$ZK_BTC_TXID\",true]")"
BLOCK_V1_JSON="$(btc_rpc "" "getblock" "[\"$PAY_BLOCK_HASH\",1]")"

python3 - <<PY "$WORKDIR" "$ORDER2_ID" "$BUYER_ADDR" "$SELLER_SPK_HEX" "$SELLER_SPK_SHA256" "$PAY_BLOCK_HEIGHT" "$PAY_BLOCK_HASH" "$RAW_HDR_HEX" "$RAW_TX_HEX" "$TX_DEC_JSON" "$BLOCK_V1_JSON" "$ZK_BTC_TXID"
import hashlib, json, struct, sys
from pathlib import Path

work = Path(sys.argv[1])
order_id, buyer_addr, spk_hex, spk_sha, bh_height, bh_hex, hdr_hex, raw_tx_hex, tx_dec_s, blk_s, txid_disp = sys.argv[2:13]
tx_dec = json.loads(tx_dec_s)
blk = json.loads(blk_s)

# Verify ZERO OP_RETURN outputs on the pure L1 BTC payment transaction!
op_returns = [o for o in tx_dec["vout"] if o["scriptPubKey"].get("type") == "nulldata" or o["scriptPubKey"]["hex"].startswith("6a")]
assert len(op_returns) == 0, f"Expected 0 OP_RETURN outputs on pure BTC payment, got {len(op_returns)}"

# Locate exact payment vout paying >= 75,000 sats to seller_script_pubkey
vout_idx = None
paid_sats = 0
for o in tx_dec["vout"]:
    sats = round(o["value"] * 100_000_000)
    if o["scriptPubKey"]["hex"] == spk_hex and sats >= 75000:
        vout_idx = o["n"]
        paid_sats = sats
        break
assert vout_idx is not None, "Could not locate seller payment output in BTC tx"

# Compute Bitcoin Merkle inclusion path for txid_disp
txids_int = [bytes.fromhex(t)[::-1] for t in blk["tx"]]
target_int = bytes.fromhex(txid_disp)[::-1]
idx = txids_int.index(target_int)
path = []
layer = list(txids_int)
cur = idx
while len(layer) > 1:
    if len(layer) % 2 == 1:
        layer.append(layer[-1])
    if cur % 2 == 0:
        path.append({"sibling": layer[cur + 1].hex(), "is_right": False})
    else:
        path.append({"sibling": layer[cur - 1].hex(), "is_right": True})
    next_layer = []
    for i in range(0, len(layer), 2):
        h = hashlib.sha256(hashlib.sha256(layer[i] + layer[i + 1]).digest()).digest()
        next_layer.append(h)
    layer = next_layer
    cur //= 2

# Verify computed merkle root matches 80-byte block header bytes [36..68]
hdr = bytes.fromhex(hdr_hex)
assert len(hdr) == 80
assert layer[0] == hdr[36:68], "Merkle root mismatch against real bitcoind header!"

# Compute non-witness byte length to determine tx_sha_blocks (2..=4)
# Note: tx_dec["weight"] and tx_dec["size"] exist, or parse non-witness length directly:
raw = bytes.fromhex(raw_tx_hex)
assert raw[4] == 0x00 and raw[5] == 0x01, "Expected BIP-141 SegWit payment tx"
pos = 6
n_in = raw[pos]; pos += 1
for _ in range(n_in):
    pos += 36
    slen = raw[pos]; pos += 1 + slen + 4
n_out = raw[pos]; pos += 1
for _ in range(n_out):
    pos += 8
    spk_len = raw[pos]; pos += 1 + spk_len
nw_len = 4 + (pos - 6) + 4
tx_sha_blocks = (nw_len + 9 + 63) // 64
assert 2 <= tx_sha_blocks <= 4, f"Unexpected tx_sha_blocks={tx_sha_blocks} (nw_len={nw_len})"

# Compute canonical single-block payment nullifier
nullifier = hashlib.sha256(b"TL_BTC_PAY_NULL_V1\x00" + target_int + struct.pack("<I", vout_idx)).hexdigest()

stmt = {
    "network_id": "REGT",
    "order_id": order_id,
    "buyer_address": buyer_addr,
    "seller_script_sha256": spk_sha,
    "required_sats": 75000,
    "block_height": int(bh_height),
    "block_hash": bh_hex,
    "payment_nullifier": nullifier,
    "tx_sha_blocks": tx_sha_blocks,
    "merkle_depth": len(path),
}
wit = {
    "block_header_hex": hdr_hex,
    "raw_tx_hex": raw_tx_hex,
    "vout": vout_idx,
    "merkle_path": path,
}
(work / "statement_zk.json").write_text(json.dumps(stmt, indent=2), encoding="utf-8")
(work / "witness_zk.json").write_text(json.dumps(wit, indent=2), encoding="utf-8")
(work / "zk_pay_info.json").write_text(json.dumps({
    "vout": vout_idx,
    "paid_sats": paid_sats,
    "nw_len": nw_len,
    "tx_sha_blocks": tx_sha_blocks,
    "merkle_depth": len(path),
    "payment_nullifier": nullifier,
    "op_return_count": 0,
}), encoding="utf-8")
PY

PAY_NULLIFIER="$(python3 -c "import json; print(json.load(open('$WORKDIR/zk_pay_info.json'))['payment_nullifier'])")"
TX_SHA_BLOCKS="$(python3 -c "import json; print(json.load(open('$WORKDIR/zk_pay_info.json'))['tx_sha_blocks'])")"
MERKLE_DEPTH="$(python3 -c "import json; print(json.load(open('$WORKDIR/zk_pay_info.json'))['merkle_depth'])")"
NW_LEN="$(python3 -c "import json; print(json.load(open('$WORKDIR/zk_pay_info.json'))['nw_len'])")"
echo "  [ok]   Buyer paid 75,000 sats pure L1 BTC in block $PAY_BLOCK_HEIGHT (0 OP_RETURN, nw=${NW_LEN} B, sha_blocks=$TX_SHA_BLOCKS, merkle_depth=$MERKLE_DEPTH)"
echo "  [info] Seller stalled past 2-block grace -> Unprivileged Relayer generating Spartan-over-WHIR proof on CPU..."

ZK_PROOF_PATH="$WORKDIR/order2.proof"
ZK_META_PATH="$WORKDIR/order2.meta.json"
"$BTC_PAY_BIN" prove \
  --policy "$SIDECAR_DIR/${POL_ZK_HASH}.policy.json" \
  --statement "$WORKDIR/statement_zk.json" \
  --witness "$WORKDIR/witness_zk.json" \
  --out-proof "$ZK_PROOF_PATH" \
  --out-meta "$ZK_META_PATH" >/dev/null

PROVER_MS="$(python3 -c "import json; print(f\"{json.load(open('$ZK_META_PATH'))['prover_ms']:.1f}\")")"
VERIFIER_MS="$(python3 -c "import json; print(f\"{json.load(open('$ZK_META_PATH'))['verifier_ms']:.1f}\")")"
PROOF_BYTES="$(python3 -c "import json; print(json.load(open('$ZK_META_PATH'))['proof_bytes_len'])")"
PROOF_KIB="$(python3 -c "print(f'{$PROOF_BYTES/1024:.2f}')")"
PROOF_SHA256="$(python3 -c "import json; print(json.load(open('$ZK_META_PATH'))['proof_sha256'])")"
USED_CONSTRAINTS="$(python3 -c "import json; print(json.load(open('$ZK_META_PATH'))['r1cs_constraints_used'])")"
USED_WITNESS="$(python3 -c "import json; print(json.load(open('$ZK_META_PATH'))['r1cs_witness_used'])")"
PADDED_WITNESS="$(python3 -c "import json; print(json.load(open('$ZK_META_PATH'))['r1cs_witness_padded'])")"

# Stage content-addressed sidecar bundle
BUNDLE2_HASH="$(python3 - <<PY "$SIDECAR_DIR" "$POL_ZK_HASH" "$ORDER2_ID" "$BUYER_ADDR" "$PAY_BLOCK_HEIGHT" "$PAY_BLOCK_HASH" "$PAY_NULLIFIER" "$TX_SHA_BLOCKS" "$MERKLE_DEPTH" "$PROOF_SHA256" "$ZK_PROOF_PATH"
import hashlib, shutil, sys
from pathlib import Path
sidecar, p_hash, oid, buyer, bh_h, bh_hex, null_h, txb, md, pf_sha, pf_path = sys.argv[1:12]
manifest = (
    '{"schema":"tl-btc-pay-bundle-v1"'
    f',"policy_hash":"{p_hash}"'
    ',"network_id":"REGT"'
    f',"order_id":"{oid}"'
    f',"buyer_address":"{buyer}"'
    f',"block_height":{int(bh_h)}'
    f',"block_hash":"{bh_hex}"'
    f',"payment_nullifier":"{null_h}"'
    f',"tx_sha_blocks":{int(txb)}'
    f',"merkle_depth":{int(md)}'
    ',"proof_file":"payment.proof"'
    f',"proof_sha256":"{pf_sha}"'
    '}'
).encode("utf-8")
bhash = hashlib.sha256(manifest).hexdigest()
bdir = Path(sidecar) / bhash
bdir.mkdir(parents=True, exist_ok=True)
(bdir / "manifest.json").write_bytes(manifest)
shutil.copyfile(pf_path, bdir / "payment.proof")
print(bhash)
PY
)"

# Unprivileged Relayer broadcasts compact 71 B BTC_PAY_ZK_CLEAR (0x2e)
ENC_ZK_CLR="$("$TL_NODE_BIN" encode-zk-clear --order-seq-id 2 --payment-nullifier "$PAY_NULLIFIER" --bundle-hash "$BUNDLE2_HASH")"
ZK_CLR_HEX="$(echo "$ENC_ZK_CLR" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
ZK_CLR_BYTES="$(echo "$ENC_ZK_CLR" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_bytes'])")"
ZK_CLR_TXID="$(send_op_return_tx relayer "$RELAYER_ADDR" "$ZK_CLR_HEX")"
mine_blocks 1
HEIGHT_POST_ZK_CLEAR="$(btc_rpc "" "getblockcount" "[]")"
ZK_CLR_VSIZE="$(btc_rpc "" "getrawtransaction" "[\"$ZK_CLR_TXID\",true]" | python3 -c "import sys,json; print(json.load(sys.stdin)['vsize'])")"

STATE_POST_ZK="$(sync_node "$NODE_A_DIR")"
MAIN_HASH_POST_ZK="$(echo "$STATE_POST_ZK" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
BUYER_AFTER_ZK="$(echo "$STATE_POST_ZK" | python3 -c "import sys,json; print(json.load(sys.stdin)['balances']['$BUYER_ADDR']['1'])")"
SELLER_AFTER_ZK="$(echo "$STATE_POST_ZK" | python3 -c "import sys,json; print(json.load(sys.stdin)['balances']['$SELLER_ADDR']['1'])")"
SLASHED_2="$(echo "$STATE_POST_ZK" | python3 -c "import sys,json; print(json.load(sys.stdin)['orders']['$ORDER2_ID']['bond_slashed_atoms'])")"
STATUS_2="$(echo "$STATE_POST_ZK" | python3 -c "import sys,json; print(json.load(sys.stdin)['orders']['$ORDER2_ID']['status'])")"
NULL_COUNT="$(echo "$STATE_POST_ZK" | python3 -c "import sys,json; print(len(json.load(sys.stdin)['consumed_nullifiers']))")"

[[ "$BUYER_AFTER_ZK" == "17000" ]] || { echo "Expected buyer=17000 (5000+10000+2000 bond slash), got $BUYER_AFTER_ZK; receipts=$(echo "$STATE_POST_ZK" | python3 -c "import sys,json; print(json.load(sys.stdin)['applied_blocks'][-1]['receipts'])")"; exit 1; }
[[ "$SELLER_AFTER_ZK" == "983000" ]] || { echo "Expected seller=983000, got $SELLER_AFTER_ZK"; exit 1; }
[[ "$SLASHED_2" == "2000" ]] || { echo "Expected bond_slashed_atoms=2000, got $SLASHED_2"; exit 1; }
[[ "$STATUS_2" == "settled_zk_proof" ]] || { echo "Expected status=settled_zk_proof, got $STATUS_2"; exit 1; }
[[ "$NULL_COUNT" == "1" ]] || { echo "Expected 1 consumed nullifier, got $NULL_COUNT"; exit 1; }

echo "  [ok]   Order #2 UNILATERALLY CLEARED via Spartan-over-WHIR proof!"
echo "         Proof: ${PROOF_BYTES} B (${PROOF_KIB} KiB) | Prover: ${PROVER_MS} ms | Verifier: ${VERIFIER_MS} ms"
echo "         On-chain frame: ${ZK_CLR_BYTES} B OP_RETURN (${ZK_CLR_VSIZE} vB tx, 0 btc_txid leaked)"
echo "         Balances: buyer=17,000 TLUSD (+10,000 sale +2,000 SLASHED BOND), seller=983,000 TLUSD"

echo ""
echo "=============================================================================="
echo "  STAGE 4 — Six Live Regtest Adversarial Controls (0 Drift Required)"
echo "=============================================================================="

# Create Control Orders #3 (honest REGT) and #4 (TST4 wrong network) and lock both
EXPIRY_CTRL="$(( $(btc_rpc "" "getblockcount" "[]") + 40 ))"
C3_HEX="$("$TL_NODE_BIN" encode-create --sale-property-id 1 --sale-amount 5000 --bond-property-id 1 --bond-amount 1000 --expiry-height "$EXPIRY_CTRL" --policy-hash "$POL_ZK_HASH" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
C4_HEX="$("$TL_NODE_BIN" encode-create --sale-property-id 1 --sale-amount 5000 --bond-property-id 1 --bond-amount 1000 --expiry-height "$EXPIRY_CTRL" --policy-hash "$POL_NET_HASH" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
send_op_return_tx seller "$SELLER_ADDR" "$C3_HEX" >/dev/null
send_op_return_tx seller "$SELLER_ADDR" "$C4_HEX" >/dev/null
mine_blocks 1
STATE_C34="$(sync_node "$NODE_A_DIR")"
ORDER3_ID="$(echo "$STATE_C34" | python3 -c "import sys,json; d=json.load(sys.stdin)['orders']; print([k for k,v in d.items() if v['seq_id']==3][0])")"
ORDER4_ID="$(echo "$STATE_C34" | python3 -c "import sys,json; d=json.load(sys.stdin)['orders']; print([k for k,v in d.items() if v['seq_id']==4][0])")"

A3_HEX="$("$TL_NODE_BIN" encode-accept --order-seq-id 3 | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
A4_HEX="$("$TL_NODE_BIN" encode-accept --order-seq-id 4 | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
send_op_return_tx buyer "$BUYER_ADDR" "$A3_HEX" >/dev/null
send_op_return_tx buyer "$BUYER_ADDR" "$A4_HEX" >/dev/null
mine_blocks 1
HEIGHT_CTRL_BASE="$(btc_rpc "" "getblockcount" "[]")"
HASH_BLK_CTRL_BASE="$(btc_rpc "" "getblockhash" "[$HEIGHT_CTRL_BASE]")"
STATE_CTRL_BASE="$(sync_node "$NODE_A_DIR")"
HASH_CTRL_BASE="$(echo "$STATE_CTRL_BASE" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"

# Build adversarial sidecar bundles for Controls 2, 3, 5, and 6
read -r BUNDLE_FAKE_HDR BUNDLE_SLOT01_SWAP BUNDLE_WRONG_NET BUNDLE_PRE_ORDER < <(python3 - <<PY "$SIDECAR_DIR" "$POL_ZK_HASH" "$POL_NET_HASH" "$ORDER3_ID" "$ORDER4_ID" "$BUYER_ADDR" "$HEIGHT_CTRL_BASE" "$HASH_BLK_CTRL_BASE" "$PAY_BLOCK_HEIGHT" "$PAY_BLOCK_HASH" "$TX_SHA_BLOCKS" "$MERKLE_DEPTH" "$ZK_PROOF_PATH"
import hashlib, sys
from pathlib import Path
sidecar, pol_ok, pol_net, o3, o4, buyer, ctrl_h, ctrl_bh, old_h, old_bh, txb, md, pf_path = sys.argv[1:14]
pf_ok = Path(pf_path).read_bytes()
pf_tlw1 = b"TLW1" + pf_ok[4:]

def stage(p_hash, net_id, oid, blk_h, blk_hex, null_hex, pf_bytes):
    m = (
        '{"schema":"tl-btc-pay-bundle-v1"'
        f',"policy_hash":"{p_hash}"'
        f',"network_id":"{net_id}"'
        f',"order_id":"{oid}"'
        f',"buyer_address":"{buyer}"'
        f',"block_height":{int(blk_h)}'
        f',"block_hash":"{blk_hex}"'
        f',"payment_nullifier":"{null_hex}"'
        f',"tx_sha_blocks":{int(txb)}'
        f',"merkle_depth":{int(md)}'
        ',"proof_file":"payment.proof"'
        f',"proof_sha256":"{hashlib.sha256(pf_bytes).hexdigest()}"'
        '}'
    ).encode("utf-8")
    bh = hashlib.sha256(m).hexdigest()
    bdir = Path(sidecar) / bh
    bdir.mkdir(parents=True, exist_ok=True)
    (bdir / "manifest.json").write_bytes(m)
    (bdir / "payment.proof").write_bytes(pf_bytes)
    return bh

b_fake = stage(pol_ok, "REGT", o3, ctrl_h, "de" * 32, "aa" * 32, pf_ok)
b_tlw1 = stage(pol_ok, "REGT", o3, ctrl_h, ctrl_bh, "bb" * 32, pf_tlw1)
b_net  = stage(pol_net, "TST4", o4, ctrl_h, ctrl_bh, "cc" * 32, pf_ok)
b_pre  = stage(pol_ok, "REGT", o3, old_h, old_bh, "ee" * 32, pf_ok)
print(b_fake, b_tlw1, b_net, b_pre)
PY
)

run_ctrl() {
  local label="$1" seq="$2" null_h="$3" b_h="$4" expected_reason="$5"
  local hex state hash reason
  hex="$("$TL_NODE_BIN" encode-zk-clear --order-seq-id "$seq" --payment-nullifier "$null_h" --bundle-hash "$b_h" | python3 -c "import sys,json; print(json.load(sys.stdin)['frame_hex'])")"
  send_op_return_tx relayer "$RELAYER_ADDR" "$hex" >/dev/null
  mine_blocks 1
  state="$(sync_node "$NODE_A_DIR")"
  hash="$(echo "$state" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
  reason="$(echo "$state" | python3 -c "import sys,json; print(json.load(sys.stdin)['applied_blocks'][-1]['receipts'][0]['reason'])")"
  [[ "$hash" == "$HASH_CTRL_BASE" ]] || { echo "Control '$label' caused main_hash drift!"; exit 1; }
  [[ "$reason" == "$expected_reason" ]] || { echo "Control '$label': expected '$expected_reason', got '$reason'"; exit 1; }
  echo "  [PASS] $label -> rejected ($reason), 0 drift"
}

run_ctrl "Control 1 (Double-Claim Same BTC Payment)" 3 "$PAY_NULLIFIER" "$BUNDLE2_HASH" "zk:slot04:rejected:nullifier_already_consumed"
run_ctrl "Control 2 (Forged Unanchored Block Hash)"  3 "$(python3 -c "print('aa'*32)")" "$BUNDLE_FAKE_HDR" "zk:slot04:rejected:unanchored_block_hash"
run_ctrl "Control 3 (Slot 0x01 TLW1 Substitution)"   3 "$(python3 -c "print('bb'*32)")" "$BUNDLE_SLOT01_SWAP" "zk:slot04:rejected:verifier_rejected"
run_ctrl "Control 4 (Missing Sidecar Bundle)"        3 "$(python3 -c "print('dd'*32)")" "$(python3 -c "print('ff'*32)")" "zk:slot04:rejected:missing_bundle"
run_ctrl "Control 5 (Wrong Network TST4 on REGT)"    4 "$(python3 -c "print('cc'*32)")" "$BUNDLE_WRONG_NET" "zk:slot04:rejected:wrong_network"
run_ctrl "Control 6 (Pre-Order Historical BTC Tx)"   3 "$(python3 -c "print('ee'*32)")" "$BUNDLE_PRE_ORDER" "zk:slot04:rejected:payment_before_order_creation"

echo ""
echo "=============================================================================="
echo "  STAGE 5 — Independent Node B Replay, Rollback & Forward Re-Sync"
echo "=============================================================================="

STATE_A_FINAL="$("$TL_NODE_BIN" state --state-dir "$NODE_A_DIR")"
STATE_B_FINAL="$(sync_node "$NODE_B_DIR")"

HASH_A_FINAL="$(echo "$STATE_A_FINAL" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
HASH_B_FINAL="$(echo "$STATE_B_FINAL" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
HEAD_A_FINAL="$(echo "$STATE_A_FINAL" | python3 -c "import sys,json; print(json.load(sys.stdin)['chain_head_commitment'])")"
HEAD_B_FINAL="$(echo "$STATE_B_FINAL" | python3 -c "import sys,json; print(json.load(sys.stdin)['chain_head_commitment'])")"
[[ "$HASH_A_FINAL" == "$HASH_B_FINAL" ]] || { echo "Node A vs Node B main_hash mismatch!"; exit 1; }
[[ "$HEAD_A_FINAL" == "$HEAD_B_FINAL" ]] || { echo "Node A vs Node B chain_head_commitment mismatch!"; exit 1; }
echo "  [ok]   Independent Node B matches Node A bit-for-bit (main_hash=${HASH_A_FINAL:0:16}...)"

# Roll back Node B to HEIGHT_PRE_ZK_CLEAR and verify pre-ZK state
STATE_B_RB="$(sync_node "$NODE_B_DIR" --rollback-to-height "$HEIGHT_PRE_ZK_CLEAR")"
HASH_B_RB="$(echo "$STATE_B_RB" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
BUYER_B_RB="$(echo "$STATE_B_RB" | python3 -c "import sys,json; print(json.load(sys.stdin)['balances']['$BUYER_ADDR']['1'])")"
NULLS_B_RB="$(echo "$STATE_B_RB" | python3 -c "import sys,json; print(len(json.load(sys.stdin)['consumed_nullifiers']))")"
[[ "$HASH_B_RB" == "$MAIN_HASH_PRE_ZK" ]] || { echo "Node B rollback main_hash mismatch!"; exit 1; }
[[ "$BUYER_B_RB" == "5000" ]] || { echo "Node B rollback buyer balance expected 5000, got $BUYER_B_RB"; exit 1; }
[[ "$NULLS_B_RB" == "0" ]] || { echo "Node B rollback expected 0 nullifiers, got $NULLS_B_RB"; exit 1; }
echo "  [ok]   Node B rolled back cleanly to height $HEIGHT_PRE_ZK_CLEAR (buyer=5,000, nullifiers=0)"

# Re-sync Node B forward to tip and verify bit-for-bit identity again!
STATE_B_RESYNC="$(sync_node "$NODE_B_DIR")"
HASH_B_RESYNC="$(echo "$STATE_B_RESYNC" | python3 -c "import sys,json; print(json.load(sys.stdin)['main_hash'])")"
HEAD_B_RESYNC="$(echo "$STATE_B_RESYNC" | python3 -c "import sys,json; print(json.load(sys.stdin)['chain_head_commitment'])")"
[[ "$HASH_B_RESYNC" == "$HASH_A_FINAL" ]] || { echo "Node B re-sync main_hash mismatch!"; exit 1; }
[[ "$HEAD_B_RESYNC" == "$HEAD_A_FINAL" ]] || { echo "Node B re-sync commitment mismatch!"; exit 1; }
echo "  [ok]   Node B forward re-sync restored exact main_hash=${HASH_B_RESYNC:0:16}...!"

if [[ -n "$OUT_REPORT" ]]; then
  python3 - <<PY "$OUT_REPORT" "$CORE_SUBVER" "$WHIR_MODE_LABEL" "$POW_BITS" "$VERIFIER_SHA256" "$R1CS_HASH" "$CIRCUIT_VK_HASH" "$USED_CONSTRAINTS" "$USED_WITNESS" "$PADDED_WITNESS" "$TX_SHA_BLOCKS" "$MERKLE_DEPTH" "$PROOF_BYTES" "$PROVER_MS" "$VERIFIER_MS" "$C1_BYTES" "$A1_BYTES" "$ZK_CLR_BYTES" "$ZK_CLR_VSIZE" "$HASH_A_FINAL" "$HEAD_A_FINAL"
import json, sys
from pathlib import Path
(out, core, mode, pow_b, bin_sha, r1cs_h, vk_h, cons, wit, wit_p, txb, md, pf_b, p_ms, v_ms, c1_b, a1_b, zk_b, zk_vb, mh, ch) = sys.argv[1:22]
report = {
    "schema": "tl-btc-pay-slot04-telemetry-v1",
    "policy_version": "tl-btc-pay-v1",
    "slot_id": 4,
    "bitcoin_core_regtest": core,
    "whir_hash_primitive": "Keccak",
    "whir_decoding_regime": "Johnson",
    "whir_security_bits": 128,
    "whir_mode": mode,
    "whir_pow_bits": int(pow_b),
    "verifier_binary_sha256": bin_sha,
    "r1cs_hash": r1cs_h,
    "circuit_vk_hash": vk_h,
    "r1cs_constraints_used": int(cons),
    "r1cs_witness_used": int(wit),
    "r1cs_witness_padded": int(wit_p),
    "proved_tx_sha_blocks": int(txb),
    "proved_merkle_depth": int(md),
    "proof_bytes": int(pf_b),
    "prover_ms": float(p_ms),
    "verifier_ms": float(v_ms),
    "op_return_bytes": {
        "btc_pay_create_0x2b": int(c1_b),
        "btc_pay_accept_0x2c": int(a1_b),
        "btc_pay_coop_release_0x2d": 7,
        "btc_pay_zk_clear_0x2e_compact": int(zk_b),
        "btc_pay_cancel_or_expire_0x2f": 7,
        "pure_btc_payment_tx_op_return_outputs": 0,
    },
    "zk_clear_tx_vbytes": int(zk_vb),
    "cooperative_path": {
        "sale_released_to_buyer": 5000,
        "bond_returned_to_seller": 1000,
        "bond_slashed_atoms": 0,
        "zk_proving_cost_ms": 0.0,
    },
    "unilateral_zk_path": {
        "sale_released_to_buyer": 10000,
        "bond_slashed_to_buyer": 2000,
        "bond_returned_to_seller": 0,
        "consumed_nullifiers": 1,
    },
    "adversarial_controls_passed": 6,
    "multinode_replay_and_rollback_verified": True,
    "final_main_hash": mh,
    "final_chain_head_commitment": ch,
}
Path(out).parent.mkdir(parents=True, exist_ok=True)
Path(out).write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
PY
  echo "  [ok]   Wrote scrubbed telemetry report to $OUT_REPORT"
fi

echo ""
echo "=============================================================================="
echo "  DEMO PASSED: Bonded Pure-BTC Payment Clearing via Spartan-over-WHIR Slot 0x04"
echo "  Mode: $WHIR_MODE_LABEL | Proof: ${PROOF_BYTES} B (${PROOF_KIB} KiB) | Prove: ${PROVER_MS} ms | Verify: ${VERIFIER_MS} ms"
echo "=============================================================================="
