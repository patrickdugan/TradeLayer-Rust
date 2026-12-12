#!/usr/bin/env python3
"""Minimal authenticated client example for TradeLayer Espresso RPC (`tl-espresso-rpc/v1`).

Demonstrates:
- Bearer authentication over loopback HTTP JSON-RPC 2.0 (`POST /v1/rpc`)
- Inspecting capabilities (`tl_getespressocapabilities`)
- Creating a separated-domain Espresso PQSB vault (`tl_createespressovault`)
- Observing deposits, collateral reservation, withdrawal preparation, proof status,
  external co-authorization submission/tracking, and independent reserve reconciliation.
- Zero private keys ever sent to TradeLayer.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import tempfile
import threading
from typing import Any
import urllib.error
import urllib.request

from server import EspressoRpcService, create_http_server, default_engine_bin


class TradeLayerEspressoClient:
    """Thin stdlib HTTP JSON-RPC 2.0 client for `tl-espresso-rpc/v1`."""

    def __init__(self, url: str, bearer_token: str, timeout: float = 15.0) -> None:
        self.url = url
        self.bearer_token = bearer_token
        self.timeout = timeout
        self._next_id = 1

    def call(self, method: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
        req_id = self._next_id
        self._next_id += 1
        body = json.dumps(
            {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params or {}},
            separators=(",", ":"),
        ).encode("utf-8")
        req = urllib.request.Request(
            self.url,
            data=body,
            method="POST",
            headers={
                "Content-Type": "application/json",
                "Authorization": f"Bearer {self.bearer_token}",
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                data = json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as exc:
            data = json.loads(exc.read().decode("utf-8"))
            raise RuntimeError(f"HTTP {exc.code}: {data}") from exc
        if "error" in data:
            raise RuntimeError(f"JSON-RPC error {data['error']}")
        return data["result"]


def _h(label: str) -> str:
    return hashlib.sha256(label.encode("utf-8")).hexdigest()


def run_self_contained_example() -> dict[str, Any]:
    repo_root = Path(__file__).resolve().parents[2]
    engine_bin = default_engine_bin(repo_root)
    read_token = "tl-example-read-token-0123456789abcdef"
    op_token = "tl-example-oper-token-fedcba9876543210"

    with tempfile.TemporaryDirectory(prefix="tl-espresso-client-") as tmp:
        wal_path = Path(tmp) / "espresso.wal"
        service = EspressoRpcService(
            engine_bin=engine_bin,
            wal_path=wal_path,
            read_token=read_token,
            operator_token=op_token,
            test_fixture_mode=True,
        )
        httpd = create_http_server(service, host="127.0.0.1", port=0)
        thread = threading.Thread(target=httpd.serve_forever, daemon=True)
        thread.start()
        try:
            url = f"http://127.0.0.1:{httpd.server_port}/v1/rpc"
            reader = TradeLayerEspressoClient(url, read_token)
            operator = TradeLayerEspressoClient(url, op_token)

            caps = reader.call("tl_getespressocapabilities")
            pool1 = _h("client-example-pool-1")
            pool2 = _h("client-example-pool-2")
            spk1 = "0020" + _h("client-example-spk-1")
            spk2 = "0020" + _h("client-example-spk-2")
            alice_spk = "0014" + _h("alice-dest")[:40]

            vault = operator.call(
                "tl_createespressovault",
                {
                    "network": "bitcoin-regtest",
                    "vault_id": "tl_example_vault",
                    "policy_profile": "utxoref-espresso-pqsb-v1",
                    "pqsb_layout": "pqsb_l64_2686b_201ops_separated_domain",
                    "max_fee_sats": 10_000,
                    "min_confirmations": 1,
                    "dispute_window_blocks": 6,
                    "max_reserve_age_blocks": 6,
                    "witness_script_bytes": 2686,
                    "counted_ops": 201,
                    "witness_stack_items": 44,
                    "initial_script_pubkey_hex": spk1,
                    "initial_commitment_pool_digest": pool1,
                },
            )
            tx_dep = _h("example-deposit-tx")
            operator.call(
                "tl_espresso_observe_deposit",
                {
                    "network": "bitcoin-regtest",
                    "vault_id": "tl_example_vault",
                    "deposit_id": "dep_1",
                    "account_id": "alice",
                    "txid": tx_dep,
                    "vout": 0,
                    "amount_sats": 500_000,
                    "block_height": 110,
                    "block_hash": _h("blk-110"),
                    "script_pubkey_hex": spk1,
                    "commitment_pool_digest": pool1,
                    "current_height": 110,
                },
            )
            epoch = operator.call(
                "tl_prepareespressowithdrawal",
                {
                    "network": "bitcoin-regtest",
                    "vault_id": "tl_example_vault",
                    "epoch_id": 1,
                    "current_height": 111,
                    "funding_outpoints": [{"txid": tx_dep, "vout": 0}],
                    "payouts": [
                        {
                            "request_id": "wd_alice_1",
                            "account_id": "alice",
                            "destination_address": "bcrt1qexamplealice00000000000000000000000",
                            "destination_script_pubkey_hex": alice_spk,
                            "amount_sats": 200_000,
                        }
                    ],
                    "fee_sats": 2_500,
                    "fee_payer_account": "alice",
                    "residual_script_pubkey_hex": spk2,
                    "residual_commitment_pool_digest": pool2,
                    "residual_domain_id": "domain_pool_2",
                    "checkpoint": {
                        "checkpoint_hash": _h("cp-111"),
                        "finalized_height": 111,
                        "state_root_hex": _h("sr-111"),
                        "ledger_snapshot_hash": _h("ls-111"),
                        "signer_key_id": "tl_checkpoint_signer_v1",
                    },
                },
            )
            stmt_digest = epoch["statement"]["statement_digest"]
            proposal_digest = epoch["statement"]["proposal_digest"]

            operator.call(
                "tl_espresso_record_proof_verdict",
                {
                    "network": "bitcoin-regtest",
                    "vault_id": "tl_example_vault",
                    "epoch_id": 1,
                    "expected_statement_digest": stmt_digest,
                    "proof_backend_id": "espressovm_whir_reference_and_rust_sidecar",
                    "proof_verdict_digest": _h("verdict-1"),
                    "accepted": True,
                },
            )
            operator.call(
                "tl_espresso_approve_policy",
                {"network": "bitcoin-regtest", "vault_id": "tl_example_vault", "epoch_id": 1, "current_height": 111},
            )
            proof_view = reader.call(
                "tl_getespressosettlementproof",
                {"network": "bitcoin-regtest", "vault_id": "tl_example_vault", "epoch_id": 1},
            )
            coauth = operator.call(
                "tl_requestespressocosign",
                {
                    "network": "bitcoin-regtest",
                    "vault_id": "tl_example_vault",
                    "epoch_id": 1,
                    "coauth_request_id": "coauth_example_1",
                    "proposal_digest": proposal_digest,
                    "external_provider_id": "espresso_pqsb_external_signer_v1",
                    "tx_fingerprint": _h("tx-fp-1"),
                },
            )
            coauth_status = reader.call(
                "tl_getespressocosignstatus",
                {"network": "bitcoin-regtest", "vault_id": "tl_example_vault", "coauth_request_id": "coauth_example_1"},
            )
            operator.call(
                "tl_espresso_record_confirmation",
                {
                    "network": "bitcoin-regtest",
                    "vault_id": "tl_example_vault",
                    "epoch_id": 1,
                    "txid": _h("wd-tx-1"),
                    "block_hash": _h("blk-112"),
                    "block_height": 112,
                },
            )
            rec = operator.call(
                "tl_espresso_reconcile_epoch",
                {"network": "bitcoin-regtest", "vault_id": "tl_example_vault", "epoch_id": 1, "current_height": 112},
            )
            wd_status = reader.call(
                "tl_getespressowithdrawalstatus",
                {"network": "bitcoin-regtest", "vault_id": "tl_example_vault", "epoch_id": 1},
            )
            return {
                "rpc_version": caps["rpc_version"],
                "vault_policy_digest": vault["policy_digest"],
                "proof_utxoref_verified": proof_view["statement"]["claims"]["utxoref_conformance_verified"],
                "proof_tradelayer_economic_verified": proof_view["statement"]["claims"][
                    "tradelayer_economic_validity_verified"
                ],
                "coauth_status": coauth_status["status"],
                "coauth_provider": coauth["external_provider_id"],
                "final_withdrawal_state": wd_status["state"],
                "reconciled_remaining_reserve_sats": rec["remaining_reserve_sats"],
                "exact_conservation": rec["exact_conservation"],
                "qualification": rec["qualification"],
            }
        finally:
            httpd.shutdown()
            httpd.server_close()


def main() -> int:
    parser = argparse.ArgumentParser(description="Run TradeLayer Espresso RPC client example")
    parser.add_argument("--url", default=None, help="Existing server URL (omit for self-contained local demo)")
    parser.add_argument("--token-env", default="TL_ESPRESSO_READ_TOKEN")
    args = parser.parse_args()

    if args.url:
        client = TradeLayerEspressoClient(args.url, os.environ.get(args.token_env, ""))
        print(json.dumps(client.call("tl_getespressocapabilities"), indent=2, sort_keys=True))
    else:
        summary = run_self_contained_example()
        print(json.dumps(summary, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
