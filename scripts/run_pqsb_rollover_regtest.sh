#!/usr/bin/env bash
# End-to-end live Bitcoin Core regtest verification for TradeLayer-Rust bare
# PQSB-Legacy custody (Commit, Withdraw) and automated bilateral TRUC v3 2-of-2
# P2WSH channel rollovers (C_1 -> C_2 -> C_3).
#
# Launches an isolated `bitcoind -regtest -nosettings -acceptnonstdtxn=1`
# (mirroring direct-to-miner pickup) with automatic EXIT cleanup, invokes the
# compiled pure-Rust `tradelayer-pqsb-rollover` binary against unmodified
# upstream `EspressoSystems/PQSB` (`qsb2.legacy_four` Level 124), and asserts
# all positive and negative consensus invariants.

set -euo pipefail

BITCOIND_BIN="${BITCOIND_BIN:-bitcoind}"
PQSB_APP_DIR="${PQSB_APP_DIR:-}"
PYTHON_BIN="${PYTHON_BIN:-python3}"
RUNNER_BIN="${RUNNER_BIN:-./target/release/tradelayer-pqsb-rollover}"
RPC_PORT="${RPC_PORT:-18543}"
D_OVERRIDE="${D_OVERRIDE:-58}"
KEEP_TMP="${KEEP_TMP:-0}"

if [[ -z "${PQSB_APP_DIR}" ]]; then
    echo "error: set PQSB_APP_DIR to unmodified EspressoSystems/PQSB/pqai-btc-everything/implementation-app" >&2
    exit 1
fi
if [[ ! -x "${RUNNER_BIN}" ]]; then
    echo "error: compiled runner not found at ${RUNNER_BIN} (build with cargo build --release --offline --bin tradelayer-pqsb-rollover)" >&2
    exit 1
fi

WORK_ROOT="${TMPDIR:-/tmp}"
mkdir -p "${WORK_ROOT}"
WORK_DIR="$(mktemp -d "${WORK_ROOT}/tl-pqsb-regtest-XXXXXX")"
BTC_DIR="${WORK_DIR}/bitcoin"
VAULT_DIR="${WORK_DIR}/vaults"
mkdir -p "${BTC_DIR}" "${VAULT_DIR}"

BITCOIND_PID=""
cleanup() {
    if [[ -n "${BITCOIND_PID}" ]] && kill -0 "${BITCOIND_PID}" 2>/dev/null; then
        kill "${BITCOIND_PID}" 2>/dev/null || true
        wait "${BITCOIND_PID}" 2>/dev/null || true
    fi
    if [[ "${KEEP_TMP}" != "1" ]]; then
        rm -rf "${WORK_DIR}"
    else
        echo "Preserved regtest workspace at ${WORK_DIR}"
    fi
}
trap cleanup EXIT

"${BITCOIND_BIN}" \
    -regtest \
    -nosettings \
    -datadir="${BTC_DIR}" \
    -server=1 \
    -listen=0 \
    -rpcbind=127.0.0.1 \
    -rpcallowip=127.0.0.1 \
    -rpcport="${RPC_PORT}" \
    -acceptnonstdtxn=1 \
    -fallbackfee=0.0002 \
    -txindex=1 \
    -daemon=0 >"${WORK_DIR}/bitcoind.log" 2>&1 &
BITCOIND_PID=$!

COOKIE_FILE="${BTC_DIR}/regtest/.cookie"
for _ in $(seq 1 60); do
    if [[ -f "${COOKIE_FILE}" ]]; then
        break
    fi
    if ! kill -0 "${BITCOIND_PID}" 2>/dev/null; then
        echo "error: bitcoind exited prematurely:" >&2
        cat "${WORK_DIR}/bitcoind.log" >&2
        exit 1
    fi
    sleep 0.25
done

if [[ ! -f "${COOKIE_FILE}" ]]; then
    echo "error: timed out waiting for ${COOKIE_FILE}" >&2
    exit 1
fi

"${RUNNER_BIN}" \
    --rpc-addr "127.0.0.1:${RPC_PORT}" \
    --rpc-cookie "${COOKIE_FILE}" \
    --pqsb-app "${PQSB_APP_DIR}" \
    --python "${PYTHON_BIN}" \
    --vault-dir "${VAULT_DIR}" \
    --d-override "${D_OVERRIDE}"
