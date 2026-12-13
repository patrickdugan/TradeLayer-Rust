#!/usr/bin/env python3
"""Black-box integration tests for the authenticated TradeLayer Espresso RPC adapter."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.request

ADAPTER_DIR = Path(__file__).resolve().parent
REPO_ROOT = ADAPTER_DIR.parents[1]
if str(ADAPTER_DIR) not in sys.path:
    sys.path.insert(0, str(ADAPTER_DIR))

from client_example import run_self_contained_example
from server import EspressoRpcService, FROZEN_RPC_METHODS, create_http_server, default_engine_bin


def _h(label: str) -> str:
    return hashlib.sha256(label.encode("utf-8")).hexdigest()


def _post_raw(url: str, body: bytes, token: str | None = None) -> tuple[int, dict]:
    headers = {"Content-Type": "application/json"}
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, data=body, method="POST", headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            return resp.status, json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        return exc.code, json.loads(exc.read().decode("utf-8"))


def _rpc(url: str, token: str | None, method: str, params: dict | None = None, req_id: int = 1) -> tuple[int, dict]:
    payload = json.dumps({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params or {}}).encode("utf-8")
    return _post_raw(url, payload, token=token)


class TradeLayerEspressoRpcTests(unittest.TestCase):
    READ_TOKEN = "tl-test-read-token-0123456789abcdef"
    OP_TOKEN = "tl-test-oper-token-fedcba9876543210"

    def setUp(self) -> None:
        self.engine_bin = default_engine_bin(REPO_ROOT)
        self.assertTrue(
            self.engine_bin.is_file(),
            f"Build tradelayer-espresso-engine first: {self.engine_bin}",
        )
        self.tmpdir = tempfile.TemporaryDirectory(prefix="tl-espresso-rpc-test-")
        self.wal_path = Path(self.tmpdir.name) / "espresso.wal"
        self.httpd = None
        self.url = ""
        self._start_server()

    def _start_server(self) -> None:
        service = EspressoRpcService(
            engine_bin=self.engine_bin,
            wal_path=self.wal_path,
            read_token=self.READ_TOKEN,
            operator_token=self.OP_TOKEN,
            test_fixture_mode=True,
        )
        self.httpd = create_http_server(service, host="127.0.0.1", port=0)
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()
        self.url = f"http://127.0.0.1:{self.httpd.server_port}/v1/rpc"

    def _stop_server(self) -> None:
        if self.httpd is not None:
            self.httpd.shutdown()
            self.httpd.server_close()
            self.httpd = None

    def tearDown(self) -> None:
        self._stop_server()
        self.tmpdir.cleanup()

    def test_authentication_roles_and_input_bounds(self) -> None:
        # 1. Missing token -> 401
        status, body = _rpc(self.url, None, "tl_getespressocapabilities")
        self.assertEqual(status, 401)
        self.assertEqual(body["error"]["code"], -32001)

        # 2. Invalid token -> 401
        status, body = _rpc(self.url, "wrong-token-00000000000000", "tl_getespressocapabilities")
        self.assertEqual(status, 401)

        # 3. Read token allowed on capabilities
        status, body = _rpc(self.url, self.READ_TOKEN, "tl_getespressocapabilities")
        self.assertEqual(status, 200)
        caps = body["result"]
        self.assertEqual(caps["methods"], list(FROZEN_RPC_METHODS))
        self.assertEqual(caps["default_custody_profile"], "utxoref-taproot-v2")
        self.assertTrue(caps["bitcoin_only"])
        self.assertFalse(caps["qualification"]["production_qualified"])
        self.assertFalse(caps["qualification"]["public_signet_broadcast_approved"])

        # 4. Read token rejected on mutating operator method -> 403
        status, body = _rpc(self.url, self.READ_TOKEN, "tl_createespressovault", {"network": "bitcoin-regtest"})
        self.assertEqual(status, 403)
        self.assertEqual(body["error"]["code"], -32003)

        # 5. Private key / secret material forbidden anywhere in params
        status, body = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_createespressovault",
            {"network": "bitcoin-regtest", "private_key": "deadbeef"},
        )
        self.assertEqual(status, 200)
        self.assertEqual(body["error"]["data"]["error_code"], "KEY_MATERIAL_FORBIDDEN_IN_TRADELAYER_RPC")

        # 6. Float / bool / negative / >MAX_MONEY_SATS rejected
        status, body = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_createespressovault",
            {
                "network": "bitcoin-regtest",
                "vault_id": "v_bad",
                "policy_profile": "utxoref-espresso-pqsb-v1",
                "pqsb_layout": "pqsb_l64",
                "max_fee_sats": 1000.5,
                "min_confirmations": 1,
                "dispute_window_blocks": 6,
                "max_reserve_age_blocks": 6,
                "witness_script_bytes": 2686,
                "counted_ops": 201,
                "witness_stack_items": 44,
                "initial_script_pubkey_hex": "0020" + _h("spk"),
                "initial_commitment_pool_digest": _h("pool"),
            },
        )
        self.assertEqual(body["error"]["code"], -32602)

        # 7. Request > 64 KiB rejected with HTTP 413
        oversized = b'{"jsonrpc":"2.0","id":1,"method":"tl_getespressocapabilities","params":{"pad":"' + (b"a" * 70_000) + b'"}}'
        status, _ = _post_raw(self.url, oversized, token=self.OP_TOKEN)
        self.assertEqual(status, 413)

        # 8. Non-loopback bind refused by default
        service = EspressoRpcService(
            engine_bin=self.engine_bin,
            wal_path=self.wal_path,
            read_token=self.READ_TOKEN,
            operator_token=self.OP_TOKEN,
        )
        with self.assertRaises(ValueError):
            create_http_server(service, host="0.0.0.0", port=0)

    def test_three_participant_two_epoch_lifecycle_restart_reorg_and_signet_isolation(self) -> None:
        pool1 = _h("rpc-pool-1")
        pool2 = _h("rpc-pool-2")
        pool3 = _h("rpc-pool-3")
        spk1 = "0020" + _h("rpc-spk-1")
        spk2 = "0020" + _h("rpc-spk-2")
        spk3 = "0020" + _h("rpc-spk-3")
        alice_spk = "0014" + _h("alice-out")[:40]
        bob_spk = "0014" + _h("bob-out")[:40]
        carol_spk = "0014" + _h("carol-out")[:40]

        # Create vault on regtest AND same vault_id on signet to verify namespace isolation
        for net in ("bitcoin-regtest", "bitcoin-signet"):
            st, res = _rpc(
                self.url,
                self.OP_TOKEN,
                "tl_createespressovault",
                {
                    "network": net,
                    "vault_id": "tl_esp_v1",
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
            self.assertEqual(st, 200)
            self.assertNotIn("error", res)

        # Reject non-Bitcoin network
        _, bad_net = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_createespressovault",
            {
                "network": "litecoin-mainnet",
                "vault_id": "ltc_v1",
                "policy_profile": "utxoref-espresso-pqsb-v1",
                "pqsb_layout": "pqsb_l64",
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
        self.assertEqual(bad_net["error"]["data"]["error_code"], "UNSUPPORTED_NETWORK")

        # Observe 3 participant deposits on regtest: 500k + 400k + 300k = 1,200,000 sats
        tx_dep_a = _h("dep-tx-alice")
        tx_dep_b = _h("dep-tx-bob")
        tx_dep_c = _h("dep-tx-carol")
        for dep_id, acct, txid, amt in (
            ("dep_alice", "alice", tx_dep_a, 500_000),
            ("dep_bob", "bob", tx_dep_b, 400_000),
            ("dep_carol", "carol", tx_dep_c, 300_000),
        ):
            _, r = _rpc(
                self.url,
                self.OP_TOKEN,
                "tl_espresso_observe_deposit",
                {
                    "network": "bitcoin-regtest",
                    "vault_id": "tl_esp_v1",
                    "deposit_id": dep_id,
                    "account_id": acct,
                    "txid": txid,
                    "vout": 0,
                    "amount_sats": amt,
                    "block_height": 105,
                    "block_hash": _h("blk-105"),
                    "script_pubkey_hex": spk1,
                    "commitment_pool_digest": pool1,
                    "current_height": 105,
                },
            )
            self.assertEqual(r["result"]["status"], "credited")

        # Verify Signet namespace remains untouched (0 deposits)
        _, sig_deps = _rpc(
            self.url, self.READ_TOKEN, "tl_getespressodeposits", {"network": "bitcoin-signet", "vault_id": "tl_esp_v1"}
        )
        self.assertEqual(sig_deps["result"]["deposit_count"], 0)
        self.assertEqual(sig_deps["result"]["total_credited_deposits_sats"], 0)

        # Collateral reserve/release + TradeLayer balance updates
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_reserve_collateral",
            {"network": "bitcoin-regtest", "vault_id": "tl_esp_v1", "account_id": "alice", "amount_sats": 150_000},
        )
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_release_collateral",
            {"network": "bitcoin-regtest", "vault_id": "tl_esp_v1", "account_id": "alice", "amount_sats": 50_000},
        )
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_transfer_balance",
            {
                "network": "bitcoin-regtest",
                "vault_id": "tl_esp_v1",
                "from_account": "bob",
                "to_account": "carol",
                "amount_sats": 75_000,
            },
        )
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_transfer_balance",
            {
                "network": "bitcoin-regtest",
                "vault_id": "tl_esp_v1",
                "from_account": "alice",
                "to_account": "bob",
                "amount_sats": 25_000,
            },
        )

        # Epoch 1 preparation: alice 120k + carol 180k = 300k, fee 2,500 (alice), residual 897,500 -> pool2
        _, ep1_resp = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_prepareespressowithdrawal",
            {
                "network": "bitcoin-regtest",
                "vault_id": "tl_esp_v1",
                "epoch_id": 1,
                "current_height": 106,
                "funding_outpoints": [
                    {"txid": tx_dep_a, "vout": 0},
                    {"txid": tx_dep_b, "vout": 0},
                    {"txid": tx_dep_c, "vout": 0},
                ],
                "payouts": [
                    {
                        "request_id": "wd_ep1_alice",
                        "account_id": "alice",
                        "destination_address": "bcrt1qalice000000000000000000000000000000",
                        "destination_script_pubkey_hex": alice_spk,
                        "amount_sats": 120_000,
                    },
                    {
                        "request_id": "wd_ep1_carol",
                        "account_id": "carol",
                        "destination_address": "bcrt1qcarol000000000000000000000000000000",
                        "destination_script_pubkey_hex": carol_spk,
                        "amount_sats": 180_000,
                    },
                ],
                "fee_sats": 2_500,
                "fee_payer_account": "alice",
                "residual_script_pubkey_hex": spk2,
                "residual_commitment_pool_digest": pool2,
                "residual_domain_id": "domain_pool_2",
                "checkpoint": {
                    "checkpoint_hash": _h("cp-106"),
                    "finalized_height": 106,
                    "state_root_hex": _h("sr-106"),
                    "ledger_snapshot_hash": _h("ls-106"),
                    "signer_key_id": "tl_cp_key_1",
                },
            },
        )
        ep1 = ep1_resp["result"]
        self.assertEqual(ep1["state"], "prepared")
        self.assertEqual(ep1["residual"]["amount_sats"], 897_500)
        ep1_stmt_digest = ep1["statement"]["statement_digest"]
        ep1_prop_digest = ep1["statement"]["proposal_digest"]

        # Premature co-auth before proof_verified & policy_approved MUST fail!
        _, premature = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_requestespressocosign",
            {
                "network": "bitcoin-regtest",
                "vault_id": "tl_esp_v1",
                "epoch_id": 1,
                "coauth_request_id": "coauth_premature",
                "proposal_digest": ep1_prop_digest,
                "external_provider_id": "espresso_signer",
                "tx_fingerprint": _h("fp1"),
            },
        )
        self.assertEqual(premature["error"]["data"]["error_code"], "INVALID_STATE_TRANSITION")

        # Advance Epoch 1 through all 6 states
        _, pv1 = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_record_proof_verdict",
            {
                "network": "bitcoin-regtest",
                "vault_id": "tl_esp_v1",
                "epoch_id": 1,
                "expected_statement_digest": ep1_stmt_digest,
                "proof_backend_id": "espressovm_whir_and_sidecar",
                "proof_verdict_digest": _h("verdict-ep1"),
                "accepted": True,
            },
        )
        self.assertEqual(pv1["result"]["state"], "proof_verified")
        self.assertTrue(pv1["result"]["statement"]["claims"]["utxoref_conformance_verified"])
        self.assertFalse(pv1["result"]["statement"]["claims"]["tradelayer_economic_validity_verified"])

        _, pa1 = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_approve_policy",
            {"network": "bitcoin-regtest", "vault_id": "tl_esp_v1", "epoch_id": 1, "current_height": 106},
        )
        self.assertEqual(pa1["result"]["state"], "policy_approved")

        _, ca1 = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_requestespressocosign",
            {
                "network": "bitcoin-regtest",
                "vault_id": "tl_esp_v1",
                "epoch_id": 1,
                "coauth_request_id": "coauth_ep1",
                "proposal_digest": ep1_prop_digest,
                "external_provider_id": "espresso_signer",
                "tx_fingerprint": _h("ep1-tx-fp"),
            },
        )
        self.assertEqual(ca1["result"]["status"], "authorized")

        tx_ep1 = _h("ep1-confirmed-txid")
        _, c1 = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_record_confirmation",
            {
                "network": "bitcoin-regtest",
                "vault_id": "tl_esp_v1",
                "epoch_id": 1,
                "txid": tx_ep1,
                "block_hash": _h("blk-107"),
                "block_height": 107,
            },
        )
        self.assertEqual(c1["result"]["state"], "confirmed")

        _, rec1 = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_reconcile_epoch",
            {"network": "bitcoin-regtest", "vault_id": "tl_esp_v1", "epoch_id": 1, "current_height": 107},
        )
        self.assertTrue(rec1["result"]["exact_conservation"])
        self.assertEqual(rec1["result"]["remaining_reserve_sats"], 897_500)

        # TRUE SERVER STOP + RESTART RECOVERY across fsynced WAL
        self._stop_server()
        self._start_server()
        _, restart_res = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_record_restart",
            {"network": "bitcoin-regtest", "vault_id": "tl_esp_v1"},
        )
        self.assertEqual(restart_res["result"]["restart_count"], 1)
        self.assertTrue(restart_res["result"]["exact_conservation"])

        _, vault_after_restart = _rpc(
            self.url, self.READ_TOKEN, "tl_getespressovault", {"network": "bitcoin-regtest", "vault_id": "tl_esp_v1"}
        )
        self.assertEqual(vault_after_restart["result"]["remaining_reserve_sats"], 897_500)
        self.assertEqual(vault_after_restart["result"]["active_utxos"][0]["outpoint"], f"{tx_ep1}:2")

        # Epoch 2: release alice's remaining 100k, carol -> alice 40k, withdraw alice 200k + bob 250k, fee 2,500 (bob), residual 445k -> pool3
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_release_collateral",
            {"network": "bitcoin-regtest", "vault_id": "tl_esp_v1", "account_id": "alice", "amount_sats": 100_000},
        )
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_transfer_balance",
            {
                "network": "bitcoin-regtest",
                "vault_id": "tl_esp_v1",
                "from_account": "carol",
                "to_account": "alice",
                "amount_sats": 40_000,
            },
        )
        _, ep2_resp = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_prepareespressowithdrawal",
            {
                "network": "bitcoin-regtest",
                "vault_id": "tl_esp_v1",
                "epoch_id": 2,
                "current_height": 108,
                "funding_outpoints": [{"txid": tx_ep1, "vout": 2}],
                "payouts": [
                    {
                        "request_id": "wd_ep2_alice",
                        "account_id": "alice",
                        "destination_address": "bcrt1qalice000000000000000000000000000000",
                        "destination_script_pubkey_hex": alice_spk,
                        "amount_sats": 200_000,
                    },
                    {
                        "request_id": "wd_ep2_bob",
                        "account_id": "bob",
                        "destination_address": "bcrt1qbob00000000000000000000000000000000",
                        "destination_script_pubkey_hex": bob_spk,
                        "amount_sats": 250_000,
                    },
                ],
                "fee_sats": 2_500,
                "fee_payer_account": "bob",
                "residual_script_pubkey_hex": spk3,
                "residual_commitment_pool_digest": pool3,
                "residual_domain_id": "domain_pool_3",
                "checkpoint": {
                    "checkpoint_hash": _h("cp-108"),
                    "finalized_height": 108,
                    "state_root_hex": _h("sr-108"),
                    "ledger_snapshot_hash": _h("ls-108"),
                    "signer_key_id": "tl_cp_key_1",
                },
            },
        )
        ep2 = ep2_resp["result"]
        self.assertEqual(ep2["residual"]["amount_sats"], 445_000)

        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_record_proof_verdict",
            {
                "network": "bitcoin-regtest",
                "vault_id": "tl_esp_v1",
                "epoch_id": 2,
                "expected_statement_digest": ep2["statement"]["statement_digest"],
                "proof_backend_id": "espressovm_whir_and_sidecar",
                "proof_verdict_digest": _h("verdict-ep2"),
                "accepted": True,
            },
        )
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_approve_policy",
            {"network": "bitcoin-regtest", "vault_id": "tl_esp_v1", "epoch_id": 2, "current_height": 108},
        )
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_requestespressocosign",
            {
                "network": "bitcoin-regtest",
                "vault_id": "tl_esp_v1",
                "epoch_id": 2,
                "coauth_request_id": "coauth_ep2",
                "proposal_digest": ep2["statement"]["proposal_digest"],
                "external_provider_id": "espresso_signer",
                "tx_fingerprint": _h("ep2-tx-fp"),
            },
        )
        tx_ep2 = _h("ep2-confirmed-txid")
        blk_109_a = _h("blk-109-a")
        blk_109_b = _h("blk-109-b")
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_record_confirmation",
            {
                "network": "bitcoin-regtest",
                "vault_id": "tl_esp_v1",
                "epoch_id": 2,
                "txid": tx_ep2,
                "block_hash": blk_109_a,
                "block_height": 109,
            },
        )
        # Forced reorg invalidates blk_109_a -> state becomes reorg_pending while keeping sticky reservation
        _, reorg_res = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_handle_reorg",
            {"network": "bitcoin-regtest", "vault_id": "tl_esp_v1", "invalidated_block_hash": blk_109_a},
        )
        self.assertEqual(reorg_res["result"]["affected_epochs"], [2])
        _, wd2_reorg = _rpc(
            self.url,
            self.READ_TOKEN,
            "tl_getespressowithdrawalstatus",
            {"network": "bitcoin-regtest", "vault_id": "tl_esp_v1", "epoch_id": 2},
        )
        self.assertEqual(wd2_reorg["result"]["state"], "reorg_pending")

        # Reconfirm exact same txid on replacement block blk_109_b and reconcile
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_record_confirmation",
            {
                "network": "bitcoin-regtest",
                "vault_id": "tl_esp_v1",
                "epoch_id": 2,
                "txid": tx_ep2,
                "block_hash": blk_109_b,
                "block_height": 109,
            },
        )
        _, rec2 = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_reconcile_epoch",
            {"network": "bitcoin-regtest", "vault_id": "tl_esp_v1", "epoch_id": 2, "current_height": 109},
        )
        self.assertTrue(rec2["result"]["exact_conservation"])
        self.assertEqual(rec2["result"]["credited_deposits_sats"], 1_200_000)
        self.assertEqual(rec2["result"]["confirmed_withdrawals_sats"], 750_000)
        self.assertEqual(rec2["result"]["confirmed_fees_sats"], 5_000)
        self.assertEqual(rec2["result"]["remaining_reserve_sats"], 445_000)

        # Read-only balance + reconciliation queries
        _, bal_all = _rpc(
            self.url, self.READ_TOKEN, "tl_getespressobalance", {"network": "bitcoin-regtest", "vault_id": "tl_esp_v1"}
        )
        self.assertEqual(bal_all["result"]["remaining_reserve_sats"], 445_000)
        _, rec_q = _rpc(
            self.url,
            self.READ_TOKEN,
            "tl_getespressoreconciliation",
            {"network": "bitcoin-regtest", "vault_id": "tl_esp_v1", "current_height": 109},
        )
        self.assertEqual(rec_q["result"]["reconciliation_hash"], rec2["result"]["reconciliation_hash"])

        # Signet co-auth request MUST be blocked even after proof & policy approval
        sig_dep = _h("signet-dep")
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_observe_deposit",
            {
                "network": "bitcoin-signet",
                "vault_id": "tl_esp_v1",
                "deposit_id": "sdep_1",
                "account_id": "alice",
                "txid": sig_dep,
                "vout": 0,
                "amount_sats": 100_000,
                "block_height": 200_000,
                "block_hash": _h("sblk-200000"),
                "script_pubkey_hex": spk1,
                "commitment_pool_digest": pool1,
                "current_height": 200_000,
            },
        )
        _, sep = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_prepareespressowithdrawal",
            {
                "network": "bitcoin-signet",
                "vault_id": "tl_esp_v1",
                "epoch_id": 1,
                "current_height": 200_001,
                "funding_outpoints": [{"txid": sig_dep, "vout": 0}],
                "payouts": [
                    {
                        "request_id": "swd_1",
                        "account_id": "alice",
                        "destination_address": "tb1qalice00000000000000000000000000000000",
                        "destination_script_pubkey_hex": alice_spk,
                        "amount_sats": 98_000,
                    }
                ],
                "fee_sats": 2_000,
                "fee_payer_account": "alice",
                "residual_script_pubkey_hex": None,
                "residual_commitment_pool_digest": None,
                "residual_domain_id": None,
                "checkpoint": {
                    "checkpoint_hash": _h("scp-1"),
                    "finalized_height": 200_001,
                    "state_root_hex": _h("ssr-1"),
                    "ledger_snapshot_hash": _h("sls-1"),
                    "signer_key_id": "tl_cp_key_1",
                },
            },
        )
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_record_proof_verdict",
            {
                "network": "bitcoin-signet",
                "vault_id": "tl_esp_v1",
                "epoch_id": 1,
                "expected_statement_digest": sep["result"]["statement"]["statement_digest"],
                "proof_backend_id": "espressovm_whir",
                "proof_verdict_digest": _h("sverdict-1"),
                "accepted": True,
            },
        )
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_approve_policy",
            {"network": "bitcoin-signet", "vault_id": "tl_esp_v1", "epoch_id": 1, "current_height": 200_001},
        )
        _, sig_coauth = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_requestespressocosign",
            {
                "network": "bitcoin-signet",
                "vault_id": "tl_esp_v1",
                "epoch_id": 1,
                "coauth_request_id": "coauth_signet_1",
                "proposal_digest": sep["result"]["statement"]["proposal_digest"],
                "external_provider_id": "espresso_signer",
                "tx_fingerprint": _h("sfp-1"),
            },
        )
        self.assertEqual(sig_coauth["error"]["data"]["error_code"], "SIGNET_BROADCAST_BLOCKED")
        _, sig_status = _rpc(
            self.url,
            self.READ_TOKEN,
            "tl_getespressocosignstatus",
            {"network": "bitcoin-signet", "vault_id": "tl_esp_v1", "coauth_request_id": "coauth_signet_1"},
        )
        self.assertEqual(sig_status["result"]["status"], "blocked_signet_read_only")

    def test_conflicting_coauth_quarantines_durably_across_restart(self) -> None:
        pool1 = _h("q-pool-1")
        spk1 = "0020" + _h("q-spk-1")
        alice_spk = "0014" + _h("q-alice")[:40]
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_createespressovault",
            {
                "network": "bitcoin-regtest",
                "vault_id": "q_vault",
                "policy_profile": "utxoref-espresso-pqsb-v1",
                "pqsb_layout": "pqsb_l64",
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
        tx_dep = _h("q-dep")
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_observe_deposit",
            {
                "network": "bitcoin-regtest",
                "vault_id": "q_vault",
                "deposit_id": "qdep_1",
                "account_id": "alice",
                "txid": tx_dep,
                "vout": 0,
                "amount_sats": 100_000,
                "block_height": 101,
                "block_hash": _h("qblk-101"),
                "script_pubkey_hex": spk1,
                "commitment_pool_digest": pool1,
                "current_height": 101,
            },
        )
        _, ep = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_prepareespressowithdrawal",
            {
                "network": "bitcoin-regtest",
                "vault_id": "q_vault",
                "epoch_id": 1,
                "current_height": 102,
                "funding_outpoints": [{"txid": tx_dep, "vout": 0}],
                "payouts": [
                    {
                        "request_id": "qwd_1",
                        "account_id": "alice",
                        "destination_address": "bcrt1qalice000000000000000000000000000000",
                        "destination_script_pubkey_hex": alice_spk,
                        "amount_sats": 98_000,
                    }
                ],
                "fee_sats": 2_000,
                "fee_payer_account": "alice",
                "residual_script_pubkey_hex": None,
                "residual_commitment_pool_digest": None,
                "residual_domain_id": None,
                "checkpoint": {
                    "checkpoint_hash": _h("qcp-1"),
                    "finalized_height": 102,
                    "state_root_hex": _h("qsr-1"),
                    "ledger_snapshot_hash": _h("qls-1"),
                    "signer_key_id": "tl_cp_key_1",
                },
            },
        )
        stmt_d = ep["result"]["statement"]["statement_digest"]
        prop_d = ep["result"]["statement"]["proposal_digest"]
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_record_proof_verdict",
            {
                "network": "bitcoin-regtest",
                "vault_id": "q_vault",
                "epoch_id": 1,
                "expected_statement_digest": stmt_d,
                "proof_backend_id": "espressovm_whir",
                "proof_verdict_digest": _h("qverdict"),
                "accepted": True,
            },
        )
        _, _ = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_approve_policy",
            {"network": "bitcoin-regtest", "vault_id": "q_vault", "epoch_id": 1, "current_height": 102},
        )
        _, ok_ca = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_requestespressocosign",
            {
                "network": "bitcoin-regtest",
                "vault_id": "q_vault",
                "epoch_id": 1,
                "coauth_request_id": "q_coauth_1",
                "proposal_digest": prop_d,
                "external_provider_id": "espresso_signer",
                "tx_fingerprint": _h("qfp-1"),
            },
        )
        self.assertEqual(ok_ca["result"]["status"], "authorized")

        # Conflicting proposal_digest on the same PQSB pool MUST quarantine durably
        _, conflict = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_requestespressocosign",
            {
                "network": "bitcoin-regtest",
                "vault_id": "q_vault",
                "epoch_id": 1,
                "coauth_request_id": "q_coauth_conflict",
                "proposal_digest": _h("conflicting-proposal-digest"),
                "external_provider_id": "espresso_signer",
                "tx_fingerprint": _h("qfp-2"),
            },
        )
        self.assertEqual(conflict["error"]["data"]["error_code"], "ONE_TIME_POOL_CONFLICT_QUARANTINED")

        # Restart server and verify quarantine survived WAL replay!
        self._stop_server()
        self._start_server()
        _, after_restart = _rpc(
            self.url,
            self.READ_TOKEN,
            "tl_getespressowithdrawalstatus",
            {"network": "bitcoin-regtest", "vault_id": "q_vault", "epoch_id": 1},
        )
        self.assertEqual(after_restart["result"]["state"], "quarantined")
        self.assertEqual(after_restart["result"]["coauth"]["status"], "quarantined_conflict")

    def test_client_example_runs_cleanly(self) -> None:
        summary = run_self_contained_example()
        self.assertEqual(summary["rpc_version"], "tl-espresso-rpc/v1")
        self.assertTrue(summary["exact_conservation"])
        self.assertEqual(summary["final_withdrawal_state"], "reconciled")
        self.assertEqual(summary["reconciled_remaining_reserve_sats"], 297_500)
        self.assertTrue(summary["proof_utxoref_verified"])
        self.assertFalse(summary["proof_tradelayer_economic_verified"])
        self.assertFalse(summary["qualification"]["production_qualified"])

    def test_inline_m1_custom_signet_merkle_and_ledger_economics_rpc(self) -> None:
        import struct

        def dsha256(data: bytes) -> bytes:
            return hashlib.sha256(hashlib.sha256(data).digest()).digest()

        pool1 = _h("m1-pool-1")
        pool2 = _h("m1-pool-2")
        spk1 = "0020" + _h("m1-spk-1")
        spk2 = "0020" + _h("m1-spk-2")
        alice_spk = "0014" + _h("m1-alice")[:40]

        st, created = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_createespressovault",
            {
                "network": "bitcoin-signet-custom",
                "vault_id": "m1_sig_v1",
                "policy_profile": "utxoref-espresso-inline-m1-v1",
                "pqsb_layout": "dual_pool_224_n74_inline_2of3_guardian_3679b_200ops",
                "max_fee_sats": 10_000,
                "min_confirmations": 1,
                "dispute_window_blocks": 6,
                "max_reserve_age_blocks": 6,
                "witness_script_bytes": 3679,
                "counted_ops": 200,
                "witness_stack_items": 49,
                "initial_script_pubkey_hex": spk1,
                "initial_commitment_pool_digest": pool1,
            },
        )
        self.assertEqual(st, 200)
        self.assertTrue(created["result"]["inline_pqsb_guardian_enforced_by_consensus"])
        self.assertTrue(created["result"]["requires_miner_direct_inclusion"])
        self.assertTrue(created["result"]["public_broadcast_permitted"])

        # Synthetic 2-tx block (coinbase + deposit at tx_index=1)
        cb_le = bytes.fromhex("11" * 32)
        dep_le = bytes.fromhex("22" * 32)
        dep_txid = dep_le[::-1].hex()
        cb_txid = cb_le[::-1].hex()
        merkle_root_le = dsha256(cb_le + dep_le)
        prev_bh_le = bytes.fromhex("44" * 32)
        prev_bh = prev_bh_le[::-1].hex()
        hdr = (
            struct.pack("<I", 0x20000000)
            + prev_bh_le
            + merkle_root_le
            + struct.pack("<III", 1700000000, 0x1E0377AE, 7)
        )
        bh = dsha256(hdr)[::-1].hex()

        _, dep_res = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_observe_deposit",
            {
                "network": "bitcoin-signet-custom",
                "vault_id": "m1_sig_v1",
                "deposit_id": "dep_m1_1",
                "account_id": "alice",
                "txid": dep_txid,
                "vout": 0,
                "amount_sats": 400_000,
                "block_height": 105,
                "block_hash": bh,
                "script_pubkey_hex": spk1,
                "commitment_pool_digest": pool1,
                "current_height": 105,
            },
        )
        self.assertEqual(dep_res["result"]["status"], "credited")

        # Tampered branch rejected
        _, bad_m = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_verify_deposit_merkle",
            {
                "network": "bitcoin-signet-custom",
                "vault_id": "m1_sig_v1",
                "deposit_id": "dep_m1_1",
                "block_header_hex": hdr.hex(),
                "tx_index": 1,
                "merkle_branch": ["ff" * 32],
                "expected_prev_block_hash": prev_bh,
            },
        )
        self.assertEqual(bad_m["error"]["data"]["error_code"], "MERKLE_PROOF_INVALID")

        # Valid 80-byte header + SHA-256d Merkle branch accepted
        _, ok_m = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_espresso_verify_deposit_merkle",
            {
                "network": "bitcoin-signet-custom",
                "vault_id": "m1_sig_v1",
                "deposit_id": "dep_m1_1",
                "block_header_hex": hdr.hex(),
                "tx_index": 1,
                "merkle_branch": [cb_txid],
                "expected_prev_block_hash": prev_bh,
            },
        )
        self.assertTrue(ok_m["result"]["header_verified"])
        self.assertTrue(ok_m["result"]["merkle_inclusion_verified"])

        # Prepare epoch and verify real tradelayer_core::ledger::Ledger replay economics
        _, ep = _rpc(
            self.url,
            self.OP_TOKEN,
            "tl_prepareespressowithdrawal",
            {
                "network": "bitcoin-signet-custom",
                "vault_id": "m1_sig_v1",
                "epoch_id": 1,
                "current_height": 106,
                "funding_outpoints": [{"txid": dep_txid, "vout": 0}],
                "payouts": [
                    {
                        "request_id": "m1_wd_1",
                        "account_id": "alice",
                        "destination_address": "tb1qalice00000000000000000000000000000000",
                        "destination_script_pubkey_hex": alice_spk,
                        "amount_sats": 100_000,
                    }
                ],
                "fee_sats": 2_500,
                "fee_payer_account": "alice",
                "residual_script_pubkey_hex": spk2,
                "residual_commitment_pool_digest": pool2,
                "residual_domain_id": "m1_sig_v1_e2",
                "checkpoint": {
                    "checkpoint_hash": _h("m1-cp-1"),
                    "finalized_height": 106,
                    "state_root_hex": _h("m1-sr-1"),
                    "ledger_snapshot_hash": _h("m1-ls-1"),
                    "signer_key_id": "tl_cp_key_1",
                },
            },
        )
        claims = ep["result"]["statement"]["claims"]
        self.assertTrue(claims["ledger_replay_economic_validity_verified"])
        self.assertTrue(claims["deposit_merkle_inclusion_verified"])
        self.assertFalse(claims["tradelayer_economic_validity_verified"])

        _, econ = _rpc(
            self.url,
            self.READ_TOKEN,
            "tl_espresso_verify_ledger_economics",
            {"network": "bitcoin-signet-custom", "vault_id": "m1_sig_v1"},
        )
        self.assertTrue(econ["result"]["ledger_conservation_ok"])
        self.assertTrue(econ["result"]["account_bisimulation_ok"])
        self.assertTrue(econ["result"]["all_credited_deposits_merkle_verified"])
        self.assertEqual(econ["result"]["total_supply_sats"], 400_000)

    def test_compatibility_vectors_match_live_server(self) -> None:
        vec_path = REPO_ROOT / "fixtures" / "espresso_rpc_compatibility_vectors.json"
        doc = json.loads(vec_path.read_text(encoding="utf-8"))
        self.assertEqual(doc["schema"], "tl-espresso-rpc-compatibility-vectors/v1")
        self.assertFalse(doc["qualification"]["production_qualified"])
        for vec in doc["vectors"]:
            role = vec["role"]
            tok = None if role == "none" else (self.READ_TOKEN if role == "read" else self.OP_TOKEN)
            req = vec["request"]
            st, body = _rpc(self.url, tok, req["method"], req["params"], req_id=req["id"])
            self.assertEqual(st, vec["expected_http_status"], f"HTTP status mismatch in {vec['name']}")
            self.assertEqual(body, vec["expected_response"], f"Response mismatch in {vec['name']}")


if __name__ == "__main__":
    unittest.main()
