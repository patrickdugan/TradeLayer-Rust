#!/usr/bin/env python3
"""Authenticated local JSON-RPC 2.0 test adapter for TradeLayer Espresso Vaults (`tl-espresso-rpc/v1`).

Architectural boundaries:
- Keeps `tradelayer-core` dependency-free and executes every accounting, statement,
  reconciliation, and one-time PQSB reservation transition via the compiled standalone
  Rust engine (`tradelayer-espresso-engine`) backed by an fsynced append-only WAL.
- Enforces Bearer token authentication with distinct read and operator roles,
  loopback-only binding by default, strict 64 KiB request bounds, exact integer satoshi
  schemas, and explicit rejection of any private-key/seed/opening material.
- Key management, proof generation/verification, and PQSB co-authorization remain
  external to TradeLayer.
- Public Signet signing/broadcast remains blocked until approved repository scope revision.
"""

from __future__ import annotations

import argparse
import hmac
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import threading
from typing import Any, Callable

RPC_VERSION = "tl-espresso-rpc/v1"
ESPRESSO_VAULTS_INTERFACE_VERSION = "espresso-vaults/v1"
STATEMENT_SCHEMA = "tl-espresso-withdrawal-epoch-statement/v1"

MAX_REQUEST_BYTES = 65_536
MAX_JSON_DEPTH = 12
MAX_MONEY_SATS = 2_100_000_000_000_000
MIN_DUST_SATS = 330
MAX_PAYOUTS_PER_EPOCH = 64
MAX_FUNDING_UTXOS_PER_EPOCH = 32
MAX_STANDARD_P2WSH_SCRIPT_BYTES = 3_600
MAX_CONSENSUS_P2WSH_SCRIPT_BYTES = 10_000
MAX_SCRIPT_OPS_CONSENSUS = 201
MAX_STANDARD_P2WSH_WITNESS_ITEMS = 100
MAX_CONSENSUS_P2WSH_WITNESS_ITEMS = 1_000
MAX_CONSENSUS_P2WSH_ITEM_BYTES = 520
MAX_CONSENSUS_BLOCK_WEIGHT = 4_000_000

FORBIDDEN_KEY_FIELDS = frozenset(
    {
        "private_key",
        "privkey",
        "secret_key",
        "wif",
        "seed",
        "mnemonic",
        "xprv",
        "master_key",
        "pqsb_secret",
        "commitment_opening",
        "preimage_secret",
        "signing_key",
    }
)

FROZEN_RPC_METHODS = (
    "tl_getespressocapabilities",
    "tl_createespressovault",
    "tl_getespressovault",
    "tl_getespressobalance",
    "tl_getespressodeposits",
    "tl_prepareespressowithdrawal",
    "tl_getespressosettlementproof",
    "tl_requestespressocosign",
    "tl_getespressocosignstatus",
    "tl_getespressowithdrawalstatus",
    "tl_getespressoreconciliation",
)

READ_METHODS = frozenset(
    {
        "tl_getespressocapabilities",
        "tl_getespressovault",
        "tl_getespressobalance",
        "tl_getespressodeposits",
        "tl_getespressosettlementproof",
        "tl_getespressocosignstatus",
        "tl_getespressowithdrawalstatus",
        "tl_getespressoreconciliation",
        "tl_espresso_verify_ledger_economics",
    }
)

FIXTURE_DRIVER_METHODS = frozenset(
    {
        "tl_espresso_observe_deposit",
        "tl_espresso_verify_deposit_merkle",
        "tl_espresso_reserve_collateral",
        "tl_espresso_release_collateral",
        "tl_espresso_transfer_balance",
        "tl_espresso_record_proof_verdict",
        "tl_espresso_approve_policy",
        "tl_espresso_record_confirmation",
        "tl_espresso_reconcile_epoch",
        "tl_espresso_handle_reorg",
        "tl_espresso_record_restart",
    }
)

OPERATOR_METHODS = frozenset(
    {
        "tl_createespressovault",
        "tl_prepareespressowithdrawal",
        "tl_requestespressocosign",
    }
) | FIXTURE_DRIVER_METHODS


class RpcError(Exception):
    def __init__(self, code: int, message: str, data: dict[str, Any] | None = None, http_status: int = 200) -> None:
        super().__init__(message)
        self.code = code
        self.message = message
        self.data = data
        self.http_status = http_status


def _check_depth_and_forbidden_keys(obj: Any, depth: int = 0) -> None:
    if depth > MAX_JSON_DEPTH:
        raise RpcError(-32602, "JSON nesting depth exceeds bound")
    if isinstance(obj, dict):
        if len(obj) > 128:
            raise RpcError(-32602, "JSON object key count exceeds bound")
        for k, v in obj.items():
            if not isinstance(k, str):
                raise RpcError(-32602, "JSON object keys must be strings")
            if k.lower() in FORBIDDEN_KEY_FIELDS:
                raise RpcError(
                    -32602,
                    f"forbidden key/secret material field '{k}': key management must remain external to TradeLayer",
                    data={"error_code": "KEY_MATERIAL_FORBIDDEN_IN_TRADELAYER_RPC"},
                )
            _check_depth_and_forbidden_keys(v, depth + 1)
    elif isinstance(obj, list):
        if len(obj) > 128:
            raise RpcError(-32602, "JSON array length exceeds bound")
        for item in obj:
            _check_depth_and_forbidden_keys(item, depth + 1)


def _req_str(params: dict[str, Any], key: str, *, max_len: int = 256, allow_empty: bool = False) -> str:
    if key not in params:
        raise RpcError(-32602, f"missing required string field '{key}'")
    val = params[key]
    if not isinstance(val, str):
        raise RpcError(-32602, f"field '{key}' must be a string")
    if (not allow_empty and not val) or len(val) > max_len:
        raise RpcError(-32602, f"field '{key}' length out of bounds")
    if any(ord(c) < 0x20 or c in "\t\r\n" for c in val):
        raise RpcError(-32602, f"field '{key}' contains forbidden control characters")
    return val


def _opt_str(params: dict[str, Any], key: str, *, max_len: int = 256) -> str:
    val = params.get(key)
    if val is None or val == "":
        return "-"
    if not isinstance(val, str):
        raise RpcError(-32602, f"field '{key}' must be a string or null")
    if len(val) > max_len or any(ord(c) < 0x20 or c in "\t\r\n" for c in val):
        raise RpcError(-32602, f"field '{key}' invalid")
    return val


def _req_int(params: dict[str, Any], key: str, *, lo: int = 0, hi: int = MAX_MONEY_SATS) -> int:
    if key not in params:
        raise RpcError(-32602, f"missing required integer field '{key}'")
    val = params[key]
    if isinstance(val, bool) or not isinstance(val, int):
        raise RpcError(-32602, f"field '{key}' must be an exact integer (no floats, booleans, or strings)")
    if val < lo or val > hi:
        raise RpcError(-32602, f"field '{key}' value {val} out of bounds [{lo}, {hi}]")
    return val


def _opt_int(params: dict[str, Any], key: str, *, lo: int = 0, hi: int = MAX_MONEY_SATS) -> str:
    val = params.get(key)
    if val is None:
        return "-"
    if isinstance(val, bool) or not isinstance(val, int):
        raise RpcError(-32602, f"field '{key}' must be an exact integer or null")
    if val < lo or val > hi:
        raise RpcError(-32602, f"field '{key}' value {val} out of bounds [{lo}, {hi}]")
    return str(val)


def _req_bool(params: dict[str, Any], key: str) -> bool:
    if key not in params or not isinstance(params[key], bool):
        raise RpcError(-32602, f"field '{key}' must be a boolean")
    return params[key]


def _check_exact_keys(params: dict[str, Any], allowed: set[str]) -> None:
    extra = set(params.keys()) - allowed
    if extra:
        raise RpcError(-32602, f"unexpected parameter(s): {sorted(extra)}")


def _sanitize_delimiter(val: str, name: str, forbidden: str) -> str:
    if any(ch in val for ch in forbidden):
        raise RpcError(-32602, f"field '{name}' contains reserved delimiter character")
    return val


def default_engine_bin(repo_root: Path) -> Path:
    suffix = ".exe" if os.name == "nt" else ""
    return repo_root / "target" / "debug" / f"tradelayer-espresso-engine{suffix}"


class EspressoRpcService:
    """Thread-safe authenticated TradeLayer Espresso RPC service backed by Rust WAL engine."""

    def __init__(
        self,
        *,
        engine_bin: Path,
        wal_path: Path,
        read_token: str,
        operator_token: str,
        test_fixture_mode: bool = True,
        external_coauth_hook: Callable[[dict[str, Any]], dict[str, Any]] | None = None,
    ) -> None:
        if len(read_token) < 16 or len(operator_token) < 16:
            raise ValueError("read_token and operator_token must each be at least 16 characters")
        if hmac.compare_digest(read_token, operator_token):
            raise ValueError("read_token and operator_token must be distinct")
        self.engine_bin = Path(engine_bin)
        if not self.engine_bin.is_file():
            raise FileNotFoundError(f"Rust engine binary not found: {self.engine_bin}")
        self.wal_path = Path(wal_path)
        self.wal_path.parent.mkdir(parents=True, exist_ok=True)
        self._read_token = read_token
        self._operator_token = operator_token
        self.test_fixture_mode = test_fixture_mode
        self.external_coauth_hook = external_coauth_hook
        self._lock = threading.Lock()

    def authenticate(self, auth_header: str | None) -> str:
        if not auth_header or not auth_header.startswith("Bearer "):
            raise RpcError(-32001, "missing or invalid Bearer authentication token", http_status=401)
        token = auth_header[len("Bearer ") :].strip()
        if hmac.compare_digest(token, self._operator_token):
            return "operator"
        if hmac.compare_digest(token, self._read_token):
            return "read"
        raise RpcError(-32001, "invalid Bearer authentication token", http_status=401)

    def _invoke_engine(self, op: str, fields: list[str]) -> dict[str, Any]:
        line = "\t".join([op, *fields]) + "\n"
        with self._lock:
            proc = subprocess.run(
                [str(self.engine_bin), "--wal", str(self.wal_path)],
                input=line.encode("utf-8"),
                capture_output=True,
                timeout=30,
                check=False,
            )
        raw = proc.stdout.decode("utf-8", errors="replace").strip()
        if not raw:
            err = proc.stderr.decode("utf-8", errors="replace").strip()
            raise RpcError(-32000, f"Rust engine produced empty output: {err}")
        parsed = json.loads(raw)
        if not parsed.get("ok"):
            code_str = parsed.get("error_code", "ENGINE_ERROR")
            msg = parsed.get("error", "engine rejected operation")
            rpc_code = -32010
            if code_str in ("VAULT_NOT_FOUND", "EPOCH_NOT_FOUND"):
                rpc_code = -32004
            elif code_str == "SIGNET_BROADCAST_BLOCKED":
                rpc_code = -32005
            elif code_str == "ONE_TIME_POOL_CONFLICT_QUARANTINED":
                rpc_code = -32009
            elif code_str in ("UNSUPPORTED_NETWORK", "UNSUPPORTED_PROFILE", "INVALID_PARAMS", "INVALID_AMOUNT"):
                rpc_code = -32602
            raise RpcError(rpc_code, msg, data={"error_code": code_str})
        return parsed["result"]

    def capabilities(self) -> dict[str, Any]:
        return {
            "rpc_version": RPC_VERSION,
            "espresso_vaults_interface_version": ESPRESSO_VAULTS_INTERFACE_VERSION,
            "statement_schema": STATEMENT_SCHEMA,
            "supported_networks": ["bitcoin-regtest", "bitcoin-signet", "bitcoin-signet-custom"],
            "bitcoin_only": True,
            "supported_profiles": [
                "utxoref-taproot-v2",
                "utxoref-espresso-pqsb-v1",
                "utxoref-espresso-inline-m1-v1",
            ],
            "default_custody_profile": "utxoref-taproot-v2",
            "methods": list(FROZEN_RPC_METHODS),
            "test_fixture_mode": self.test_fixture_mode,
            "test_fixture_driver_methods": sorted(FIXTURE_DRIVER_METHODS) if self.test_fixture_mode else [],
            "authentication": {
                "scheme": "bearer",
                "read_and_operator_roles": True,
                "loopback_only_default": True,
                "key_management": "external_to_tradelayer",
            },
            "signet_policy": {
                "read_only": True,
                "broadcast_allowed": False,
                "custom_signet_miner_direct_testing_permitted": True,
                "scope_gate_status": "PUBLIC_SIGNET_READ_ONLY_CUSTOM_BIP325_SIGNET_ENABLED",
            },
            "lifecycle_states": [
                "prepared",
                "proof_verified",
                "policy_approved",
                "authorized",
                "confirmed",
                "reconciled",
            ],
            "bounds": {
                "max_request_bytes": MAX_REQUEST_BYTES,
                "max_json_depth": MAX_JSON_DEPTH,
                "max_money_sats": MAX_MONEY_SATS,
                "min_dust_sats": MIN_DUST_SATS,
                "max_payouts_per_epoch": MAX_PAYOUTS_PER_EPOCH,
                "max_funding_utxos_per_epoch": MAX_FUNDING_UTXOS_PER_EPOCH,
                "max_standard_p2wsh_script_bytes": MAX_STANDARD_P2WSH_SCRIPT_BYTES,
                "max_consensus_p2wsh_script_bytes": MAX_CONSENSUS_P2WSH_SCRIPT_BYTES,
                "max_script_ops_consensus": MAX_SCRIPT_OPS_CONSENSUS,
                "max_standard_p2wsh_witness_items": MAX_STANDARD_P2WSH_WITNESS_ITEMS,
                "max_consensus_p2wsh_witness_items": MAX_CONSENSUS_P2WSH_WITNESS_ITEMS,
                "max_consensus_p2wsh_item_bytes": MAX_CONSENSUS_P2WSH_ITEM_BYTES,
                "max_consensus_block_weight": MAX_CONSENSUS_BLOCK_WEIGHT,
            },
            "qualification": {
                "production_qualified": False,
                "post_quantum_certified": False,
                "public_signet_broadcast_approved": False,
                "full_tradelayer_economic_validity_proved": False,
                "security_qualification": "UNVERIFIED",
            },
        }

    def dispatch(self, role: str, method: str, params: dict[str, Any]) -> dict[str, Any]:
        if method in OPERATOR_METHODS and role != "operator":
            raise RpcError(
                -32003,
                f"method '{method}' requires operator Bearer token",
                data={"error_code": "FORBIDDEN_READ_ONLY_TOKEN"},
                http_status=403,
            )
        if method in FIXTURE_DRIVER_METHODS and not self.test_fixture_mode:
            raise RpcError(
                -32601,
                f"test fixture driver method '{method}' is disabled outside test_fixture_mode",
            )

        if method == "tl_getespressocapabilities":
            _check_exact_keys(params, set())
            return self.capabilities()

        if method == "tl_createespressovault":
            _check_exact_keys(
                params,
                {
                    "network",
                    "vault_id",
                    "policy_profile",
                    "pqsb_layout",
                    "max_fee_sats",
                    "min_confirmations",
                    "dispute_window_blocks",
                    "max_reserve_age_blocks",
                    "witness_script_bytes",
                    "counted_ops",
                    "witness_stack_items",
                    "initial_script_pubkey_hex",
                    "initial_commitment_pool_digest",
                },
            )
            profile = _req_str(params, "policy_profile", max_len=64)
            is_pqsb = profile in ("utxoref-espresso-pqsb-v1", "utxoref-espresso-inline-m1-v1")
            return self._invoke_engine(
                "CREATE_VAULT",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    profile,
                    _req_str(params, "pqsb_layout", max_len=64),
                    str(_req_int(params, "max_fee_sats", lo=0, hi=MAX_MONEY_SATS)),
                    str(_req_int(params, "min_confirmations", lo=1, hi=1000)),
                    str(_req_int(params, "dispute_window_blocks", lo=1, hi=65535)),
                    str(_req_int(params, "max_reserve_age_blocks", lo=0, hi=100_000)),
                    str(
                        _req_int(
                            params,
                            "witness_script_bytes",
                            lo=1 if is_pqsb else 0,
                            hi=100_000,
                        )
                    ),
                    str(_req_int(params, "counted_ops", lo=1 if is_pqsb else 0, hi=10_000)),
                    str(
                        _req_int(
                            params,
                            "witness_stack_items",
                            lo=1 if is_pqsb else 0,
                            hi=10_000,
                        )
                    ),
                    _req_str(params, "initial_script_pubkey_hex", max_len=2000),
                    _req_str(params, "initial_commitment_pool_digest", max_len=64),
                ],
            )

        if method == "tl_getespressovault":
            _check_exact_keys(params, {"network", "vault_id"})
            return self._invoke_engine(
                "GET_VAULT",
                [_req_str(params, "network", max_len=32), _req_str(params, "vault_id", max_len=96)],
            )

        if method == "tl_getespressobalance":
            _check_exact_keys(params, {"network", "vault_id", "account_id"})
            return self._invoke_engine(
                "GET_BALANCE",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    _opt_str(params, "account_id", max_len=96),
                ],
            )

        if method == "tl_getespressodeposits":
            _check_exact_keys(params, {"network", "vault_id"})
            return self._invoke_engine(
                "GET_DEPOSITS",
                [_req_str(params, "network", max_len=32), _req_str(params, "vault_id", max_len=96)],
            )

        if method == "tl_prepareespressowithdrawal":
            _check_exact_keys(
                params,
                {
                    "network",
                    "vault_id",
                    "epoch_id",
                    "current_height",
                    "funding_outpoints",
                    "payouts",
                    "fee_sats",
                    "fee_payer_account",
                    "residual_script_pubkey_hex",
                    "residual_commitment_pool_digest",
                    "residual_domain_id",
                    "checkpoint",
                },
            )
            funding = params.get("funding_outpoints")
            if not isinstance(funding, list) or not (1 <= len(funding) <= MAX_FUNDING_UTXOS_PER_EPOCH):
                raise RpcError(-32602, "funding_outpoints must be a list of 1..32 outpoints")
            funding_tokens: list[str] = []
            for item in funding:
                if not isinstance(item, dict):
                    raise RpcError(-32602, "each funding outpoint must be an object {txid, vout}")
                _check_exact_keys(item, {"txid", "vout"})
                txid = _sanitize_delimiter(_req_str(item, "txid", max_len=64), "txid", ",:")
                vout = _req_int(item, "vout", lo=0, hi=0xFFFFFFFF)
                funding_tokens.append(f"{txid}:{vout}")

            payouts = params.get("payouts")
            if not isinstance(payouts, list) or not (1 <= len(payouts) <= MAX_PAYOUTS_PER_EPOCH):
                raise RpcError(-32602, "payouts must be a list of 1..64 payout objects")
            payout_tokens: list[str] = []
            for p in payouts:
                if not isinstance(p, dict):
                    raise RpcError(-32602, "each payout must be an object")
                _check_exact_keys(
                    p,
                    {
                        "request_id",
                        "account_id",
                        "destination_address",
                        "destination_script_pubkey_hex",
                        "amount_sats",
                    },
                )
                req_id = _sanitize_delimiter(_req_str(p, "request_id", max_len=96), "request_id", ";|")
                acct_id = _sanitize_delimiter(_req_str(p, "account_id", max_len=96), "account_id", ";|")
                addr = _sanitize_delimiter(_req_str(p, "destination_address", max_len=128), "destination_address", ";|")
                spk = _sanitize_delimiter(_req_str(p, "destination_script_pubkey_hex", max_len=2000), "destination_script_pubkey_hex", ";|")
                amt = _req_int(p, "amount_sats", lo=1, hi=MAX_MONEY_SATS)
                payout_tokens.append(f"{req_id}|{acct_id}|{addr}|{spk}|{amt}")

            cp = params.get("checkpoint")
            if not isinstance(cp, dict):
                raise RpcError(-32602, "checkpoint must be an object")
            _check_exact_keys(
                cp,
                {
                    "checkpoint_hash",
                    "finalized_height",
                    "state_root_hex",
                    "ledger_snapshot_hash",
                    "signer_key_id",
                },
            )
            return self._invoke_engine(
                "PREPARE_WITHDRAWAL",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    str(_req_int(params, "epoch_id", lo=1, hi=(1 << 63) - 1)),
                    str(_req_int(params, "current_height", lo=0, hi=0xFFFFFFFF)),
                    str(_req_int(params, "fee_sats", lo=0, hi=MAX_MONEY_SATS)),
                    _req_str(params, "fee_payer_account", max_len=96),
                    _opt_str(params, "residual_script_pubkey_hex", max_len=2000),
                    _opt_str(params, "residual_commitment_pool_digest", max_len=64),
                    _opt_str(params, "residual_domain_id", max_len=96),
                    _req_str(cp, "checkpoint_hash", max_len=64),
                    str(_req_int(cp, "finalized_height", lo=0, hi=0xFFFFFFFF)),
                    _req_str(cp, "state_root_hex", max_len=64),
                    _req_str(cp, "ledger_snapshot_hash", max_len=64),
                    _req_str(cp, "signer_key_id", max_len=96),
                    ",".join(funding_tokens),
                    ";".join(payout_tokens),
                ],
            )

        if method == "tl_getespressosettlementproof":
            _check_exact_keys(params, {"network", "vault_id", "epoch_id"})
            return self._invoke_engine(
                "GET_SETTLEMENT_PROOF",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    str(_req_int(params, "epoch_id", lo=1, hi=(1 << 63) - 1)),
                ],
            )

        if method == "tl_requestespressocosign":
            _check_exact_keys(
                params,
                {
                    "network",
                    "vault_id",
                    "epoch_id",
                    "coauth_request_id",
                    "proposal_digest",
                    "external_provider_id",
                    "tx_fingerprint",
                },
            )
            network = _req_str(params, "network", max_len=32)
            vault_id = _req_str(params, "vault_id", max_len=96)
            epoch_id = _req_int(params, "epoch_id", lo=1, hi=(1 << 63) - 1)
            coauth_request_id = _req_str(params, "coauth_request_id", max_len=96)
            proposal_digest = _req_str(params, "proposal_digest", max_len=64)
            external_provider_id = _req_str(params, "external_provider_id", max_len=96)
            tx_fingerprint = _opt_str(params, "tx_fingerprint", max_len=64)

            external_review: dict[str, Any] | None = None
            if self.external_coauth_hook is not None:
                external_review = self.external_coauth_hook(
                    {
                        "network": network,
                        "vault_id": vault_id,
                        "epoch_id": epoch_id,
                        "coauth_request_id": coauth_request_id,
                        "proposal_digest": proposal_digest,
                        "external_provider_id": external_provider_id,
                        "tx_fingerprint": None if tx_fingerprint == "-" else tx_fingerprint,
                    }
                )
                if external_review.get("tx_fingerprint"):
                    tx_fingerprint = str(external_review["tx_fingerprint"])
                if external_review.get("approved") is False:
                    raise RpcError(
                        -32008,
                        f"external co-authorization provider declined proposal: {external_review.get('reason', 'declined')}",
                        data={"error_code": "EXTERNAL_COAUTH_DECLINED", "provider_review": external_review},
                    )

            rec = self._invoke_engine(
                "REQUEST_COAUTH",
                [
                    network,
                    vault_id,
                    str(epoch_id),
                    coauth_request_id,
                    proposal_digest,
                    external_provider_id,
                    tx_fingerprint,
                ],
            )
            if external_review is not None:
                rec["external_provider_review"] = {
                    k: v for k, v in external_review.items() if k.lower() not in FORBIDDEN_KEY_FIELDS
                }
            return rec

        if method == "tl_getespressocosignstatus":
            _check_exact_keys(params, {"network", "vault_id", "coauth_request_id"})
            return self._invoke_engine(
                "GET_COAUTH_STATUS",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    _req_str(params, "coauth_request_id", max_len=96),
                ],
            )

        if method == "tl_getespressowithdrawalstatus":
            _check_exact_keys(params, {"network", "vault_id", "epoch_id"})
            return self._invoke_engine(
                "GET_WITHDRAWAL_STATUS",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    str(_req_int(params, "epoch_id", lo=1, hi=(1 << 63) - 1)),
                ],
            )

        if method == "tl_getespressoreconciliation":
            _check_exact_keys(params, {"network", "vault_id", "current_height"})
            return self._invoke_engine(
                "GET_RECONCILIATION",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    str(_req_int(params, "current_height", lo=0, hi=0xFFFFFFFF)),
                ],
            )

        # Test-fixture / external-observer driver methods
        if method == "tl_espresso_observe_deposit":
            _check_exact_keys(
                params,
                {
                    "network",
                    "vault_id",
                    "deposit_id",
                    "account_id",
                    "txid",
                    "vout",
                    "amount_sats",
                    "block_height",
                    "block_hash",
                    "script_pubkey_hex",
                    "commitment_pool_digest",
                    "current_height",
                },
            )
            return self._invoke_engine(
                "OBSERVE_DEPOSIT",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    _req_str(params, "deposit_id", max_len=96),
                    _req_str(params, "account_id", max_len=96),
                    _req_str(params, "txid", max_len=64),
                    str(_req_int(params, "vout", lo=0, hi=0xFFFFFFFF)),
                    str(_req_int(params, "amount_sats", lo=1, hi=MAX_MONEY_SATS)),
                    _opt_int(params, "block_height", lo=0, hi=0xFFFFFFFF),
                    _opt_str(params, "block_hash", max_len=64),
                    _req_str(params, "script_pubkey_hex", max_len=2000),
                    _req_str(params, "commitment_pool_digest", max_len=64),
                    str(_req_int(params, "current_height", lo=0, hi=0xFFFFFFFF)),
                ],
            )

        if method == "tl_espresso_reserve_collateral":
            _check_exact_keys(params, {"network", "vault_id", "account_id", "amount_sats"})
            return self._invoke_engine(
                "RESERVE_COLLATERAL",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    _req_str(params, "account_id", max_len=96),
                    str(_req_int(params, "amount_sats", lo=1, hi=MAX_MONEY_SATS)),
                ],
            )

        if method == "tl_espresso_release_collateral":
            _check_exact_keys(params, {"network", "vault_id", "account_id", "amount_sats"})
            return self._invoke_engine(
                "RELEASE_COLLATERAL",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    _req_str(params, "account_id", max_len=96),
                    str(_req_int(params, "amount_sats", lo=1, hi=MAX_MONEY_SATS)),
                ],
            )

        if method == "tl_espresso_transfer_balance":
            _check_exact_keys(params, {"network", "vault_id", "from_account", "to_account", "amount_sats"})
            return self._invoke_engine(
                "TRANSFER_BALANCE",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    _req_str(params, "from_account", max_len=96),
                    _req_str(params, "to_account", max_len=96),
                    str(_req_int(params, "amount_sats", lo=1, hi=MAX_MONEY_SATS)),
                ],
            )

        if method == "tl_espresso_record_proof_verdict":
            _check_exact_keys(
                params,
                {
                    "network",
                    "vault_id",
                    "epoch_id",
                    "expected_statement_digest",
                    "proof_backend_id",
                    "proof_verdict_digest",
                    "accepted",
                },
            )
            return self._invoke_engine(
                "RECORD_PROOF",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    str(_req_int(params, "epoch_id", lo=1, hi=(1 << 63) - 1)),
                    _req_str(params, "expected_statement_digest", max_len=64),
                    _req_str(params, "proof_backend_id", max_len=96),
                    _req_str(params, "proof_verdict_digest", max_len=64),
                    "1" if _req_bool(params, "accepted") else "0",
                ],
            )

        if method == "tl_espresso_approve_policy":
            _check_exact_keys(params, {"network", "vault_id", "epoch_id", "current_height"})
            return self._invoke_engine(
                "APPROVE_POLICY",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    str(_req_int(params, "epoch_id", lo=1, hi=(1 << 63) - 1)),
                    str(_req_int(params, "current_height", lo=0, hi=0xFFFFFFFF)),
                ],
            )

        if method == "tl_espresso_record_confirmation":
            _check_exact_keys(params, {"network", "vault_id", "epoch_id", "txid", "block_hash", "block_height"})
            return self._invoke_engine(
                "RECORD_CONFIRMATION",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    str(_req_int(params, "epoch_id", lo=1, hi=(1 << 63) - 1)),
                    _req_str(params, "txid", max_len=64),
                    _req_str(params, "block_hash", max_len=64),
                    str(_req_int(params, "block_height", lo=0, hi=0xFFFFFFFF)),
                ],
            )

        if method == "tl_espresso_reconcile_epoch":
            _check_exact_keys(params, {"network", "vault_id", "epoch_id", "current_height"})
            return self._invoke_engine(
                "RECONCILE_EPOCH",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    str(_req_int(params, "epoch_id", lo=1, hi=(1 << 63) - 1)),
                    str(_req_int(params, "current_height", lo=0, hi=0xFFFFFFFF)),
                ],
            )

        if method == "tl_espresso_handle_reorg":
            _check_exact_keys(params, {"network", "vault_id", "invalidated_block_hash"})
            return self._invoke_engine(
                "HANDLE_REORG",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    _req_str(params, "invalidated_block_hash", max_len=64),
                ],
            )

        if method == "tl_espresso_record_restart":
            _check_exact_keys(params, {"network", "vault_id"})
            return self._invoke_engine(
                "RECORD_RESTART",
                [_req_str(params, "network", max_len=32), _req_str(params, "vault_id", max_len=96)],
            )

        if method == "tl_espresso_verify_deposit_merkle":
            _check_exact_keys(
                params,
                {
                    "network",
                    "vault_id",
                    "deposit_id",
                    "block_header_hex",
                    "tx_index",
                    "merkle_branch",
                    "expected_prev_block_hash",
                },
            )
            branch = params.get("merkle_branch")
            if not isinstance(branch, list) or len(branch) > 32:
                raise RpcError(-32602, "merkle_branch must be a list of 0..32 64-hex hashes")
            branch_tokens: list[str] = []
            for h in branch:
                if not isinstance(h, str) or len(h) != 64:
                    raise RpcError(-32602, "each merkle_branch entry must be a 64-hex hash")
                branch_tokens.append(_sanitize_delimiter(h, "merkle_branch", ",\t\r\n"))
            return self._invoke_engine(
                "VERIFY_DEPOSIT_MERKLE",
                [
                    _req_str(params, "network", max_len=32),
                    _req_str(params, "vault_id", max_len=96),
                    _req_str(params, "deposit_id", max_len=96),
                    _req_str(params, "block_header_hex", max_len=160),
                    str(_req_int(params, "tx_index", lo=0, hi=0xFFFFFFFF)),
                    ",".join(branch_tokens) if branch_tokens else "-",
                    _opt_str(params, "expected_prev_block_hash", max_len=64),
                ],
            )

        if method == "tl_espresso_verify_ledger_economics":
            _check_exact_keys(params, {"network", "vault_id"})
            return self._invoke_engine(
                "VERIFY_LEDGER_ECONOMICS",
                [_req_str(params, "network", max_len=32), _req_str(params, "vault_id", max_len=96)],
            )

        raise RpcError(-32601, f"method not found: {method}")


def create_http_server(
    service: EspressoRpcService,
    host: str = "127.0.0.1",
    port: int = 0,
    allow_non_loopback: bool = False,
) -> ThreadingHTTPServer:
    if not allow_non_loopback and host not in ("127.0.0.1", "localhost", "::1"):
        raise ValueError(f"refusing non-loopback bind host {host!r} without explicit opt-in")

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format: str, *args: Any) -> None:
            return

        def _send_json(self, status: int, body: dict[str, Any]) -> None:
            raw = json.dumps(body, sort_keys=True, separators=(",", ":")).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self) -> None:
            if self.path == "/v1/health":
                self._send_json(
                    200,
                    {
                        "status": "ok",
                        "rpc_version": RPC_VERSION,
                        "espresso_vaults_interface_version": ESPRESSO_VAULTS_INTERFACE_VERSION,
                        "qualification": "UNVERIFIED",
                    },
                )
                return
            self._send_json(404, {"error": "not_found"})

        def do_POST(self) -> None:
            if self.path != "/v1/rpc":
                self._send_json(404, {"error": "not_found"})
                return
            req_id: Any = None
            try:
                role = service.authenticate(self.headers.get("Authorization"))
                cl_raw = self.headers.get("Content-Length")
                if cl_raw is None:
                    raise RpcError(-32600, "Content-Length header is required", http_status=411)
                try:
                    length = int(cl_raw)
                except ValueError as exc:
                    raise RpcError(-32600, "invalid Content-Length", http_status=400) from exc
                if length <= 0 or length > MAX_REQUEST_BYTES:
                    raise RpcError(
                        -32600,
                        f"request body must be 1..{MAX_REQUEST_BYTES} bytes",
                        http_status=413 if length > MAX_REQUEST_BYTES else 400,
                    )
                body = self.rfile.read(length)
                try:
                    payload = json.loads(body.decode("utf-8"))
                except Exception as exc:
                    raise RpcError(-32700, f"JSON parse error: {exc}", http_status=400) from exc

                if not isinstance(payload, dict):
                    raise RpcError(-32600, "JSON-RPC payload must be an object", http_status=400)
                if payload.get("jsonrpc") != "2.0":
                    raise RpcError(-32600, "jsonrpc must be '2.0'", http_status=400)
                req_id = payload.get("id")
                if req_id is None or isinstance(req_id, bool) or not isinstance(req_id, (str, int)):
                    raise RpcError(-32600, "id must be a string or integer", http_status=400)
                method = payload.get("method")
                if not isinstance(method, str) or not method or len(method) > 128:
                    raise RpcError(-32600, "method must be a non-empty string", http_status=400)
                params = payload.get("params", {})
                if not isinstance(params, dict):
                    raise RpcError(-32602, "params must be a JSON object")
                _check_depth_and_forbidden_keys(params)

                result = service.dispatch(role, method, params)
                self._send_json(200, {"jsonrpc": "2.0", "id": req_id, "result": result})
            except RpcError as err:
                err_obj: dict[str, Any] = {"code": err.code, "message": err.message}
                if err.data is not None:
                    err_obj["data"] = err.data
                self._send_json(err.http_status, {"jsonrpc": "2.0", "id": req_id, "error": err_obj})
            except Exception as exc:  # pragma: no cover
                self._send_json(
                    500,
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {"code": -32603, "message": f"internal adapter error: {exc}"},
                    },
                )

    return ThreadingHTTPServer((host, port), Handler)


def main() -> int:
    parser = argparse.ArgumentParser(description="TradeLayer Espresso Vaults authenticated local JSON-RPC 2.0 adapter")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=18448)
    parser.add_argument("--wal", required=True, help="Path to durable append-only WAL file")
    parser.add_argument("--engine-bin", default=None, help="Path to compiled tradelayer-espresso-engine binary")
    parser.add_argument("--read-token-env", default="TL_ESPRESSO_READ_TOKEN")
    parser.add_argument("--operator-token-env", default="TL_ESPRESSO_OPERATOR_TOKEN")
    parser.add_argument("--disable-test-fixtures", action="store_true")
    parser.add_argument("--allow-non-loopback", action="store_true")
    args = parser.parse_args()

    read_token = os.environ.get(args.read_token_env, "")
    operator_token = os.environ.get(args.operator_token_env, "")
    repo_root = Path(__file__).resolve().parents[2]
    engine_bin = Path(args.engine_bin) if args.engine_bin else default_engine_bin(repo_root)

    service = EspressoRpcService(
        engine_bin=engine_bin,
        wal_path=Path(args.wal),
        read_token=read_token,
        operator_token=operator_token,
        test_fixture_mode=not args.disable_test_fixtures,
    )
    server = create_http_server(
        service,
        host=args.host,
        port=args.port,
        allow_non_loopback=args.allow_non_loopback,
    )
    print(f"TradeLayer Espresso RPC ({RPC_VERSION}) listening on http://{args.host}:{server.server_port}/v1/rpc", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
