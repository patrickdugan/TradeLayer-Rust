"""Live Bitcoin Core v31.1.0 Regtest End-to-End Demo:
Pure EspressoVM Custody (Standard SegWit PQSB `p2wsh_tags`) gated on a Real
Pure-CPU ZK WHIR Proof (`shz-whir`) Incorporating the TradeLayer State Oracle.

Exercises with ZERO mocked cryptography or mocked consensus:
  - Live stock `bitcoind -regtest -acceptnonstdtxn=0` (Bitcoin Core v31.1.0)
  - Upstream read-only `EspressoSystems/PQSB` (`qsb2.p2wsh_tags.TagLock`, `2,686 B`, `201` ops)
  - Hardened `vault: 2` encrypted HD SegWit PQSB vault queue + external atomic `OtsSpendLedger`
  - Compiled `TradeLayer-Rust` (`tradelayer-pqsb-rollover`) canonical state roots, State Oracle
    checkpoint validation, conservation check, and timelocked unwind standardness guardrail
  - Real pure-CPU `shz-whir-prover` (`--backend cpu`, `0 MiB` GPU VRAM) generating `SHZW01` WHIR
    proofs (`r1_f6_4_p16`, `JohnsonBound`, `>= 100b` Layer-1 interactive soundness)
  - Separate pure-CPU OS process `shz-whir-verifier` (`verify`, `soundness-gate`, `parser-controls`)

Negative controls verified fail-closed (with `W_1` OTS ledger untouched until honest spend):
  1. Tampered WHIR proof envelope, tampered payout, and tampered `state_root_next` -> rejected
     by separate pure-CPU `shz-whir-verifier` (`exit 2/3`) -> custody refuses to sign.
  2. Fraud-halted and stale State Oracle checkpoints -> rejected by compiled Rust before solving.
  3. Bare Legacy PQSB (`LegacyBareV1`) requested on a timelocked unwind -> rejected with
     `TimelockedLegRequiresStandardProfile`.
  4. Second spend / RBF attempt on spent SegWit PQSB vault `W_1` -> `OtsViolationError`.
"""

from __future__ import annotations

import base64
import hashlib
import http.client
import json
import os
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

ROOT = Path(__file__).resolve().parents[2]
BRIDGE_DIR = ROOT / "adapters" / "pqsb-espresso-bridge"
if str(BRIDGE_DIR) not in sys.path:
    sys.path.insert(0, str(BRIDGE_DIR))

from espresso_whir_custody import (  # noqa: E402
    EspressoWhirCustodyController,
    REL_ESPRESSO_RELEASE_V1_ID,
    ShzWhirClient,
    StateOracleRejectedError,
    TimelockedProfileRejectedError,
    WhirProofRejectedError,
    build_espresso_whir_record,
    compute_ordered_payout_vector_hash_v2,
)
from hardened_vault import N_MIN_V2, OtsViolationError  # noqa: E402
from pqsb_bridge import (  # noqa: E402
    DirectMinerRelay,
    DirectMinerRelayError,
    HdSegWitPqsbVaultQueue,
    P2A_DEFAULT_SATS,
    P2A_SCRIPT_PUBKEY,
    PROFILE_LEGACY_BARE_V1,
    PROFILE_SEGWIT_P2WSH_TAGS_V1,
    _import_qsb2_segwit,
)

BITCOIND_BIN = Path(os.environ.get("BITCOIND_BIN") or shutil.which("bitcoind") or "bitcoind")
PQSB_APP_ENV = os.environ.get("PQSB_IMPLEMENTATION_APP", "")
PQSB_APP_DIR = Path(PQSB_APP_ENV) if PQSB_APP_ENV else None
TL_BIN = Path(
    os.environ.get(
        "TRADELAYER_PQSB_BIN",
        str(
            ROOT
            / "target"
            / "debug"
            / ("tradelayer-pqsb-rollover.exe" if os.name == "nt" else "tradelayer-pqsb-rollover")
        ),
    )
)
SHZ_WHIR_PROVER_BIN = Path(os.environ.get("SHZ_WHIR_PROVER_BIN", ""))
SHZ_WHIR_VERIFIER_BIN = Path(os.environ.get("SHZ_WHIR_VERIFIER_BIN", ""))
REPORT_PATH = ROOT / "fixtures" / "espresso_whir_oracle_custody_report.json"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


class BitcoinRpc:
    def __init__(self, port: int, user: str, password: str, wallet: Optional[str] = None) -> None:
        self.port = port
        self.auth = base64.b64encode(f"{user}:{password}".encode()).decode()
        self.path = f"/wallet/{wallet}" if wallet else "/"
        self._id = 0

    def call(self, method: str, *params: Any) -> Any:
        self._id += 1
        body = json.dumps({"jsonrpc": "1.0", "id": self._id, "method": method, "params": list(params)}).encode()
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=60)
        try:
            conn.request(
                "POST",
                self.path,
                body=body,
                headers={"Authorization": f"Basic {self.auth}", "Content-Type": "application/json"},
            )
            resp = conn.getresponse()
            raw = resp.read().decode("utf-8")
        finally:
            conn.close()
        parsed = json.loads(raw)
        if parsed.get("error"):
            raise RuntimeError(f"bitcoind RPC {method} failed: {parsed['error']}")
        return parsed["result"]


class RegtestBitcoind:
    def __init__(self) -> None:
        self.datadir = Path(tempfile.mkdtemp(prefix="tl-whir-regtest-"))
        self.rpc_port = free_port()
        self.p2p_port = free_port()
        self.rpc_user = "tlwhir"
        self.rpc_pass = secrets.token_hex(16)
        self.proc: Optional[subprocess.Popen] = None
        self.rpc = BitcoinRpc(self.rpc_port, self.rpc_user, self.rpc_pass)
        self.wallet_rpc = BitcoinRpc(self.rpc_port, self.rpc_user, self.rpc_pass, wallet="miner")
        self.miner_addr = ""
        self.version = ""
        self.genesis_hash = ""

    def start(self) -> None:
        if not BITCOIND_BIN.is_file():
            raise FileNotFoundError(f"bitcoind not found at {BITCOIND_BIN}")
        cmd = [
            str(BITCOIND_BIN),
            "-regtest",
            "-server=1",
            "-txindex=1",
            "-acceptnonstdtxn=0",
            "-listen=0",
            "-connect=0",
            "-dnsseed=0",
            "-fallbackfee=0.0002",
            f"-datadir={self.datadir}",
            f"-rpcport={self.rpc_port}",
            f"-port={self.p2p_port}",
            f"-rpcuser={self.rpc_user}",
            f"-rpcpassword={self.rpc_pass}",
        ]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 30
        while time.time() < deadline:
            try:
                info = self.rpc.call("getnetworkinfo")
                self.version = info["subversion"]
                break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("bitcoind regtest failed to start within 30s")

        self.rpc.call("createwallet", "miner")
        self.miner_addr = self.wallet_rpc.call("getnewaddress", "", "bech32")
        self.wallet_rpc.call("generatetoaddress", 110, self.miner_addr)
        self.genesis_hash = str(self.rpc.call("getblockhash", 0))

    def stop(self) -> None:
        if self.proc is not None:
            try:
                self.rpc.call("stop")
            except Exception:
                self.proc.terminate()
            try:
                self.proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.proc.kill()
            self.proc = None
        shutil.rmtree(self.datadir, ignore_errors=True)

    def height(self) -> int:
        return int(self.rpc.call("getblockcount"))

    def best_block_hash(self) -> str:
        return str(self.rpc.call("getbestblockhash"))

    def mine_blocks(self, n: int = 1) -> List[str]:
        return list(self.wallet_rpc.call("generatetoaddress", n, self.miner_addr))


class TradeLayerRustHarness:
    def __init__(self, binary: Path) -> None:
        if not binary.is_file():
            raise FileNotFoundError(f"tradelayer-pqsb-rollover binary not found at {binary}")
        self.proc = subprocess.Popen(
            [str(binary)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
        )

    def call(self, payload: Dict[str, Any]) -> Dict[str, Any]:
        assert self.proc.stdin and self.proc.stdout
        self.proc.stdin.write(json.dumps(payload) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            err = self.proc.stderr.read() if self.proc.stderr else ""
            raise RuntimeError(f"tradelayer-pqsb-rollover exited unexpectedly: {err}")
        return json.loads(line)

    def close(self) -> None:
        if self.proc.stdin:
            self.proc.stdin.close()
        self.proc.wait(timeout=10)


def _new_p2wpkh_recipient(node: RegtestBitcoind) -> Tuple[str, bytes]:
    addr = str(node.wallet_rpc.call("getnewaddress", "", "bech32"))
    info = node.rpc.call("validateaddress", addr)
    return addr, bytes.fromhex(info["scriptPubKey"])


def run_demo() -> Dict[str, Any]:
    _import_qsb2_segwit(PQSB_APP_DIR)
    node = RegtestBitcoind()
    tl = TradeLayerRustHarness(TL_BIN)
    whir = ShzWhirClient(prover_bin=SHZ_WHIR_PROVER_BIN, verifier_bin=SHZ_WHIR_VERIFIER_BIN)
    work_dir = Path(tempfile.mkdtemp(prefix="tl-whir-custody-"))
    passphrase = "espresso-whir-oracle-regtest-passphrase-v1"
    whir_profile = "r1_f6_4_p16"

    report: Dict[str, Any] = {
        "schema": "tl-espresso-whir-oracle-custody-report-v1",
        "network": "regtest",
        "acceptnonstdtxn": 0,
        "whir_profile": whir_profile,
        "whir_program_id": REL_ESPRESSO_RELEASE_V1_ID,
        "soundness_regime": "JohnsonBound",
        "qualification": {
            "fullReferenceParity": False,
            "transitionProofComplete": False,
            "ConsensusReady": False,
            "custody_authorized": False,
            "bitvm3_onchain_verified": False,
            "mainnet_funded_verdict_binding": False,
        },
        "segwit_pqsb_vaults": {},
        "state_oracle": {},
        "whir_proof": {},
        "settlement_transaction": {},
        "negative_controls": {},
    }

    try:
        node.start()
        report["bitcoind_subversion"] = node.version
        report["genesis_hash"] = node.genesis_hash

        # 1. Derive standard SegWit PQSB (p2wsh_tags) vaults W_1 (funding) & W_2 (residual)
        segwit_queue = HdSegWitPqsbVaultQueue(
            vault_dir=work_dir / "segwit_vaults",
            network="regtest",
            level=80,
            test_limits=True,
            pqsb_app_dir=PQSB_APP_DIR,
            ots_ledger_path=work_dir / "ots_spend_ledger.json",
            scrypt_n=N_MIN_V2,
        )
        segwit_queue.initialize_seed(passphrase, seed_bytes=bytes.fromhex("31" * 32))
        w1 = segwit_queue.derive_vault(0, passphrase)
        w2 = segwit_queue.derive_vault(1, passphrase)

        # Verify both SegWit PQSB witnessScripts through compiled TradeLayer-Rust!
        w1_rust = tl.call(
            {"cmd": "inspect_segwit_script", "network": "regtest", "witness_script_hex": w1.witness_script.hex()}
        )
        w2_rust = tl.call(
            {"cmd": "inspect_segwit_script", "network": "regtest", "witness_script_hex": w2.witness_script.hex()}
        )
        assert w1_rust["ok"] and w2_rust["ok"], f"Rust inspect_segwit_script failed: {w1_rust} {w2_rust}"
        assert w1_rust["vaultId"] == w1.vault_id
        assert w1_rust["bech32Address"] == w1.bech32_address
        assert w1_rust["p2wshScriptPubkeyHex"] == w1.script_pubkey.hex()
        assert w1_rust["mempoolStandard"] is True
        assert w1_rust["allowedOnTimelockedUnwind"] is True
        assert w2_rust["vaultId"] == w2.vault_id
        assert w2_rust["bech32Address"] == w2.bech32_address

        report["segwit_pqsb_vaults"] = {
            "profile": PROFILE_SEGWIT_P2WSH_TAGS_V1,
            "level": w1.level,
            "regtest_test_limits": w1.test_limits,
            "witness_script_bytes": w1_rust["witnessScriptLen"],
            "counted_ops": w1_rust["opCount"],
            "commitment_count": w1_rust["commitmentCount"],
            "tag_check_count": w1_rust["tagCheckCount"],
            "lookup_count": w1_rust["lookupCount"],
            "mempool_standard": True,
            "allowed_on_timelocked_unwind": True,
            "funding_vault_w1": {
                "vault_id": w1.vault_id,
                "bech32_address": w1.bech32_address,
                "p2wsh_script_pubkey_bytes": len(w1.script_pubkey),
                "sealed_vault_version": json.loads(w1.vault_file.read_text(encoding="utf-8"))["vault"],
            },
            "residual_vault_w2": {
                "vault_id": w2.vault_id,
                "bech32_address": w2.bech32_address,
                "p2wsh_script_pubkey_bytes": len(w2.script_pubkey),
                "sealed_vault_version": json.loads(w2.vault_file.read_text(encoding="utf-8"))["vault"],
            },
        }

        # 2. Fund standard SegWit PQSB vault W_1 (1,000,000 sats) via standard public mempool!
        funding_sats = 1_000_000
        fund_unsigned = node.wallet_rpc.call("createrawtransaction", [], [{w1.bech32_address: round(funding_sats / 1e8, 8)}])
        fund_funded = node.wallet_rpc.call("fundrawtransaction", fund_unsigned)["hex"]
        fund_signed = node.wallet_rpc.call("signrawtransactionwithwallet", fund_funded)
        assert fund_signed["complete"], "funding tx incomplete"
        fund_raw_hex = fund_signed["hex"]
        fund_accept = node.rpc.call("testmempoolaccept", [fund_raw_hex])[0]
        assert fund_accept["allowed"] is True, f"SegWit PQSB funding rejected by mempool: {fund_accept}"
        fund_txid = str(node.rpc.call("sendrawtransaction", fund_raw_hex))
        node.mine_blocks(1)
        fund_decoded = node.rpc.call("getrawtransaction", fund_txid, True)
        fund_vout = next(
            int(v["n"])
            for v in fund_decoded["vout"]
            if v["scriptPubKey"]["hex"] == w1.script_pubkey.hex()
        )
        assert int(round(fund_decoded["vout"][fund_vout]["value"] * 1e8)) == funding_sats
        utxo_w1 = node.rpc.call("gettxout", fund_txid, fund_vout)
        assert utxo_w1 is not None, "W_1 UTXO not found after funding block"

        # 3. Build canonical TradeLayer-Rust state roots (prev -> next) + State Oracle checkpoint
        alice_addr, alice_spk = _new_p2wpkh_recipient(node)
        bob_addr, bob_spk = _new_p2wpkh_recipient(node)
        carol_addr, _carol_spk = _new_p2wpkh_recipient(node)

        for acct, amt in [(alice_addr, 500_000), (bob_addr, 300_000), (carol_addr, 200_000)]:
            c_res = tl.call({"cmd": "credit", "account": acct, "property_id": 1, "atoms": amt})
            assert c_res["ok"], f"credit failed: {c_res}"

        deposit_receipt_w1 = hashlib.sha256(f"TL-DEPOSIT-RECEIPT-V1|{fund_txid}:{fund_vout}:{funding_sats}".encode()).hexdigest()
        prev_height = node.height()
        prev_block_hash = node.best_block_hash()
        root_prev_res = tl.call(
            {
                "cmd": "compute_state_root",
                "network": "regtest",
                "genesis_hash": node.genesis_hash,
                "block_height": prev_height,
                "block_hash": prev_block_hash,
                "deposit_receipt_hashes": [deposit_receipt_w1],
            }
        )
        assert root_prev_res["ok"], f"compute_state_root prev failed: {root_prev_res}"
        state_root_prev = root_prev_res["stateRoot"]

        # Advance 1 block and compute next canonical state root incorporating settlement epoch deposit receipt
        node.mine_blocks(1)
        next_height = node.height()
        next_block_hash = node.best_block_hash()
        epoch_receipt = hashlib.sha256(f"TL-EPOCH-SETTLEMENT-RECEIPT-V1|epoch=1|height={next_height}".encode()).hexdigest()
        root_next_res = tl.call(
            {
                "cmd": "compute_state_root",
                "network": "regtest",
                "genesis_hash": node.genesis_hash,
                "block_height": next_height,
                "block_hash": next_block_hash,
                "deposit_receipt_hashes": [deposit_receipt_w1, epoch_receipt],
            }
        )
        assert root_next_res["ok"], f"compute_state_root next failed: {root_next_res}"
        state_root_next = root_next_res["stateRoot"]

        # 4. Construct WhirOracleSettlementStatementV1 and validate via compiled TradeLayer-Rust
        payout_specs = [
            (300_000, alice_spk),
            (200_000, bob_spk),
            (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY),
        ]
        residual_sats = 497_260
        fee_sats = 2_500
        assert sum(a for a, _ in payout_specs) + residual_sats + fee_sats == funding_sats

        ordered_payout_hash_py = compute_ordered_payout_vector_hash_v2(payout_specs)
        funding_set_root = hashlib.sha256(
            f"TL-FUNDING-SET-V1|{fund_txid}:{fund_vout}|{funding_sats}|{w1.vault_id}".encode()
        ).hexdigest()
        attestation_root = hashlib.sha256(
            f"TL-STATE-ORACLE-QUORUM-2OF3-V1|epoch=1|{state_root_prev}|{state_root_next}".encode()
        ).hexdigest()

        statement_req: Dict[str, Any] = {
            "current_height": next_height,
            "expected_prev_state_root": state_root_prev,
            "expected_next_state_root": state_root_next,
            "oracle_epoch": 1,
            "state_root_prev": state_root_prev,
            "state_root_next": state_root_next,
            "oracle_mode": "multi-attestor-quorum",
            "oracle_quorum_id": "tl-oracle-quorum-2of3-v1",
            "attestation_root": attestation_root,
            "checkpoint_height": next_height,
            "freshness_max_blocks": 6,
            "fraud_halted": False,
            "funding_set_root": funding_set_root,
            "funding_total_sats": funding_sats,
            "payouts": [
                {"amount_sats": amt, "script_pubkey_hex": spk.hex()} for amt, spk in payout_specs
            ],
            "ordered_payout_vector_hash_v2": ordered_payout_hash_py,
            "residual_vault_id": w2.vault_id,
            "residual_profile": PROFILE_SEGWIT_P2WSH_TAGS_V1,
            "residual_sats": residual_sats,
            "fee_sats": fee_sats,
            "expiry_height": next_height + 12,
            "timelocked_unwind": True,
            "whir_program_id": REL_ESPRESSO_RELEASE_V1_ID,
            "soundness_regime": "JohnsonBound",
        }

        rust_stmt = tl.call({"cmd": "validate_whir_settlement_statement", **statement_req})
        assert rust_stmt["ok"], f"Rust statement validation failed: {rust_stmt}"
        assert rust_stmt["orderedPayoutVectorHashV2"] == ordered_payout_hash_py
        assert rust_stmt["qualification"]["custody_authorized"] is False
        assert rust_stmt["qualification"]["bitvm3_onchain_verified"] is False

        report["state_oracle"] = {
            "oracle_epoch": 1,
            "oracle_mode": "multi-attestor-quorum",
            "oracle_quorum_id": "tl-oracle-quorum-2of3-v1",
            "prev_block_height": prev_height,
            "checkpoint_height": next_height,
            "freshness_max_blocks": 6,
            "fraud_halted": False,
            "state_root_prev": state_root_prev,
            "state_root_next": state_root_next,
            "checkpoint_digest": rust_stmt["checkpointDigest"],
            "statement_digest": rust_stmt["statementDigest"],
            "ordered_payout_vector_hash_v2": rust_stmt["orderedPayoutVectorHashV2"],
            "funding_set_root": funding_set_root,
            "attestation_root": attestation_root,
        }

        # 5. Build ESPQGCSTMTv1 record & generate real pure-CPU SHZW01 WHIR proof
        record_bytes = build_espresso_whir_record(
            statement_digest_hex=rust_stmt["statementDigest"],
            checkpoint_digest_hex=rust_stmt["checkpointDigest"],
            state_root_prev_hex=state_root_prev,
            state_root_next_hex=state_root_next,
            ordered_payout_vector_hash_v2_hex=ordered_payout_hash_py,
            residual_vault_id=w2.vault_id,
            residual_profile=PROFILE_SEGWIT_P2WSH_TAGS_V1,
            funding_set_root_hex=funding_set_root,
            attestation_root_hex=attestation_root,
            funding_txid_hex=fund_txid,
            funding_vout=fund_vout,
            funded_sats=funding_sats,
            payouts_plus_residual_sats=funding_sats - fee_sats,
            max_fee_sats=fee_sats,
            csv_delay_blocks=144,
            dispute_window_blocks=7,
            oracle_epoch=1,
            checkpoint_height=next_height,
        )
        whir_dir = work_dir / "whir"
        whir_dir.mkdir(parents=True, exist_ok=True)
        record_path = whir_dir / "espresso_statement.bin"
        env_path = whir_dir / "settlement.shzw01"
        vk_path = whir_dir / "settlement.vk.bin"
        receipt_path = whir_dir / "settlement.receipt.json"
        record_path.write_bytes(record_bytes)

        prove_res = whir.prove_espresso(
            record_path=record_path,
            out_envelope_path=env_path,
            vk_out_path=vk_path,
            profile=whir_profile,
        )
        pinned_vk_sha = prove_res["vk_sha256"]

        # Run standalone soundness-gate (--strict-interactive!) and 16 parser-controls!
        sg_code, sg_report = whir.run_soundness_gate(
            vk_path=vk_path,
            relation_id=REL_ESPRESSO_RELEASE_V1_ID,
            profile_id=whir_profile,
            strict_interactive=True,
        )
        assert sg_code == 0 and sg_report.get("gate_passed") is True, f"soundness-gate failed: {sg_report}"
        pc_code, pc_report = whir.run_parser_controls(env_path)
        assert pc_code == 0 and pc_report.get("parser_negatives_rejected") == 16, f"parser-controls failed: {pc_report}"

        relay = DirectMinerRelay(
            relay_ledger_path=work_dir / "relay_ots_ledger.json",
            transport="dry_run",
            public_broadcast_fn=lambda hx: str(node.rpc.call("sendrawtransaction", hx)),
        )
        controller = EspressoWhirCustodyController(
            segwit_queue=segwit_queue,
            whir_client=whir,
            rust_validator_fn=tl.call,
            pinned_vk_sha256=pinned_vk_sha,
            relay=relay,
        )
        proposed_outputs: List[Tuple[int, bytes]] = list(payout_specs) + [(residual_sats, w2.script_pubkey)]

        # 6. NEGATIVE CONTROLS (all BEFORE honest spend, proving W_1 OTS ledger stays untouched!)

        # NC-1a: Tampered WHIR SHZW01 envelope bytes -> pure-CPU verifier rejects -> custody refuses
        tampered_env_path = whir_dir / "tampered.shzw01"
        env_mut = bytearray(env_path.read_bytes())
        env_mut[-17] ^= 0x55
        tampered_env_path.write_bytes(bytes(env_mut))
        try:
            controller.authorize_and_sign_settlement(
                statement_req=statement_req,
                funding_vault=w1,
                funding_txid=fund_txid,
                funding_vout=fund_vout,
                funding_sats=funding_sats,
                residual_vault=w2,
                proposed_outputs=proposed_outputs,
                envelope_path=tampered_env_path,
                vk_path=vk_path,
                passphrase=passphrase,
            )
            raise AssertionError("tampered WHIR envelope should have been rejected")
        except WhirProofRejectedError as exc:
            assert exc.exit_code in (2, 3), f"unexpected exit code {exc.exit_code}"
            assert not segwit_queue.ots_ledger.is_vault_consumed(w1.vault_id)
            report["negative_controls"]["tampered_whir_envelope"] = {
                "rejected": True,
                "verifier_exit_code": exc.exit_code,
                "verifier_status": exc.verifier_output.get("status"),
                "ots_ledger_untouched": not segwit_queue.ots_ledger.is_vault_consumed(w1.vault_id),
            }

        # NC-1b: Tampered payout (-1 sat to alice, +1 sat to fee) against original WHIR proof
        bad_payout_specs = [
            (299_999, alice_spk),
            (200_000, bob_spk),
            (P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY),
        ]
        bad_payout_stmt = dict(statement_req)
        bad_payout_stmt["payouts"] = [
            {"amount_sats": amt, "script_pubkey_hex": spk.hex()} for amt, spk in bad_payout_specs
        ]
        bad_payout_stmt["ordered_payout_vector_hash_v2"] = compute_ordered_payout_vector_hash_v2(bad_payout_specs)
        bad_payout_stmt["fee_sats"] = fee_sats + 1
        try:
            controller.authorize_and_sign_settlement(
                statement_req=bad_payout_stmt,
                funding_vault=w1,
                funding_txid=fund_txid,
                funding_vout=fund_vout,
                funding_sats=funding_sats,
                residual_vault=w2,
                proposed_outputs=list(bad_payout_specs) + [(residual_sats, w2.script_pubkey)],
                envelope_path=env_path,
                vk_path=vk_path,
                passphrase=passphrase,
                max_fee_sats=fee_sats + 1,
            )
            raise AssertionError("tampered payout should have been rejected by WHIR verifier")
        except WhirProofRejectedError as exc:
            assert exc.exit_code == 3
            assert not segwit_queue.ots_ledger.is_vault_consumed(w1.vault_id)
            report["negative_controls"]["tampered_payout_vector"] = {
                "rejected": True,
                "verifier_exit_code": exc.exit_code,
                "verifier_status": exc.verifier_output.get("status"),
                "ots_ledger_untouched": not segwit_queue.ots_ledger.is_vault_consumed(w1.vault_id),
            }

        # NC-1c: Tampered state_root_next against original WHIR proof
        bad_root_next = hashlib.sha256(b"tampered-state-root-next").hexdigest()
        bad_root_stmt = dict(statement_req)
        bad_root_stmt["state_root_next"] = bad_root_next
        bad_root_stmt["expected_next_state_root"] = bad_root_next
        try:
            controller.authorize_and_sign_settlement(
                statement_req=bad_root_stmt,
                funding_vault=w1,
                funding_txid=fund_txid,
                funding_vout=fund_vout,
                funding_sats=funding_sats,
                residual_vault=w2,
                proposed_outputs=proposed_outputs,
                envelope_path=env_path,
                vk_path=vk_path,
                passphrase=passphrase,
            )
            raise AssertionError("tampered state_root_next should have been rejected by WHIR verifier")
        except WhirProofRejectedError as exc:
            assert exc.exit_code == 3
            assert not segwit_queue.ots_ledger.is_vault_consumed(w1.vault_id)
            report["negative_controls"]["tampered_state_root_next"] = {
                "rejected": True,
                "verifier_exit_code": exc.exit_code,
                "verifier_status": exc.verifier_output.get("status"),
                "ots_ledger_untouched": not segwit_queue.ots_ledger.is_vault_consumed(w1.vault_id),
            }

        # NC-2a: Fraud-halted State Oracle checkpoint -> rejected before WHIR or solving
        halted_stmt = dict(statement_req)
        halted_stmt["fraud_halted"] = True
        try:
            controller.authorize_and_sign_settlement(
                statement_req=halted_stmt,
                funding_vault=w1,
                funding_txid=fund_txid,
                funding_vout=fund_vout,
                funding_sats=funding_sats,
                residual_vault=w2,
                proposed_outputs=proposed_outputs,
                envelope_path=env_path,
                vk_path=vk_path,
                passphrase=passphrase,
            )
            raise AssertionError("fraud-halted State Oracle checkpoint should have been rejected")
        except StateOracleRejectedError as exc:
            assert "OracleFraudHalted" in str(exc)
            assert not segwit_queue.ots_ledger.is_vault_consumed(w1.vault_id)
            report["negative_controls"]["fraud_halted_state_oracle"] = {
                "rejected": True,
                "error": str(exc),
                "ots_ledger_untouched": not segwit_queue.ots_ledger.is_vault_consumed(w1.vault_id),
            }

        # NC-2b: Stale State Oracle checkpoint -> rejected before WHIR or solving
        stale_stmt = dict(statement_req)
        stale_stmt["current_height"] = next_height + 7  # > freshness_max_blocks (6)
        stale_stmt["expiry_height"] = next_height + 20
        try:
            controller.authorize_and_sign_settlement(
                statement_req=stale_stmt,
                funding_vault=w1,
                funding_txid=fund_txid,
                funding_vout=fund_vout,
                funding_sats=funding_sats,
                residual_vault=w2,
                proposed_outputs=proposed_outputs,
                envelope_path=env_path,
                vk_path=vk_path,
                passphrase=passphrase,
            )
            raise AssertionError("stale State Oracle checkpoint should have been rejected")
        except StateOracleRejectedError as exc:
            assert "StaleOracleCheckpoint" in str(exc)
            assert not segwit_queue.ots_ledger.is_vault_consumed(w1.vault_id)
            report["negative_controls"]["stale_state_oracle"] = {
                "rejected": True,
                "error": str(exc),
                "ots_ledger_untouched": not segwit_queue.ots_ledger.is_vault_consumed(w1.vault_id),
            }

        # NC-3: Bare Legacy PQSB (`LegacyBareV1`) requested on a timelocked unwind -> refused!
        legacy_timelocked_stmt = dict(statement_req)
        legacy_timelocked_stmt["residual_profile"] = PROFILE_LEGACY_BARE_V1
        legacy_timelocked_stmt["residual_vault_id"] = "pqsb1_" + "aa" * 32
        legacy_timelocked_stmt["timelocked_unwind"] = True
        try:
            controller.authorize_and_sign_settlement(
                statement_req=legacy_timelocked_stmt,
                funding_vault=w1,
                funding_txid=fund_txid,
                funding_vout=fund_vout,
                funding_sats=funding_sats,
                residual_vault=w2,
                proposed_outputs=proposed_outputs,
                envelope_path=env_path,
                vk_path=vk_path,
                passphrase=passphrase,
            )
            raise AssertionError("LegacyBareV1 on timelocked unwind should have been rejected")
        except TimelockedProfileRejectedError as exc:
            assert "TimelockedLegRequiresStandardProfile" in str(exc)
            assert not segwit_queue.ots_ledger.is_vault_consumed(w1.vault_id)
            report["negative_controls"]["legacy_bare_on_timelocked_unwind"] = {
                "rejected": True,
                "error": str(exc),
                "ots_ledger_untouched": not segwit_queue.ots_ledger.is_vault_consumed(w1.vault_id),
            }

        # 7. HONEST SETTLEMENT: Verify WHIR proof in separate pure-CPU OS process -> unlock W_1 ->
        #    sign standard SegWit PQSB unwind tx -> accept in stock -acceptnonstdtxn=0 mempool -> mine!
        t_auth = time.perf_counter()
        auth_res = controller.authorize_and_sign_settlement(
            statement_req=statement_req,
            funding_vault=w1,
            funding_txid=fund_txid,
            funding_vout=fund_vout,
            funding_sats=funding_sats,
            residual_vault=w2,
            proposed_outputs=proposed_outputs,
            envelope_path=env_path,
            vk_path=vk_path,
            passphrase=passphrase,
            broadcast_public_mempool=False,
            out_receipt_path=receipt_path,
        )
        auth_wall_ms = (time.perf_counter() - t_auth) * 1000.0
        signed_tx = auth_res["signed_tx"]
        ver_json = auth_res["whir_verification"]

        # Prove stock Bitcoin Core -acceptnonstdtxn=0 accepts SegWit PQSB unwind in public mempool!
        mempool_verdict = node.rpc.call("testmempoolaccept", [signed_tx["raw_hex"]])[0]
        assert mempool_verdict["allowed"] is True, f"SegWit PQSB unwind rejected by mempool: {mempool_verdict}"

        relay_rec = relay.submit_segwit_pqsb_tx(
            vault_id=w1.vault_id,
            outpoint=signed_tx["outpoint"],
            txid=signed_tx["txid"],
            raw_hex=signed_tx["raw_hex"],
            use_public_mempool=True,
        )
        assert relay_rec["receipt"]["status"] == "public_mempool_accepted"
        assert relay_rec["receipt"]["txid"] == signed_tx["txid"]

        mined_block = node.mine_blocks(1)[0]
        mined_height = node.height()
        tx_onchain = node.rpc.call("getrawtransaction", signed_tx["txid"], True, mined_block)
        assert tx_onchain["confirmations"] == 1
        assert node.rpc.call("gettxout", fund_txid, fund_vout) is None  # W_1 spent!
        utxo_alice = node.rpc.call("gettxout", signed_tx["txid"], 0)
        utxo_bob = node.rpc.call("gettxout", signed_tx["txid"], 1)
        utxo_p2a = node.rpc.call("gettxout", signed_tx["txid"], 2)
        utxo_w2 = node.rpc.call("gettxout", signed_tx["txid"], 3)
        assert int(round(utxo_alice["value"] * 1e8)) == 300_000
        assert int(round(utxo_bob["value"] * 1e8)) == 200_000
        assert int(round(utxo_p2a["value"] * 1e8)) == P2A_DEFAULT_SATS
        assert int(round(utxo_w2["value"] * 1e8)) == residual_sats
        assert utxo_w2["scriptPubKey"]["hex"] == w2.script_pubkey.hex()

        # NC-4: Second spend / RBF attempt on spent SegWit PQSB vault W_1 -> OtsViolationError!
        try:
            controller.authorize_and_sign_settlement(
                statement_req=statement_req,
                funding_vault=w1,
                funding_txid=fund_txid,
                funding_vout=fund_vout,
                funding_sats=funding_sats,
                residual_vault=w2,
                proposed_outputs=proposed_outputs,
                envelope_path=env_path,
                vk_path=vk_path,
                passphrase=passphrase,
                purpose="second_spend_rbf_attempt",
            )
            raise AssertionError("second spend / RBF on W_1 should have raised OtsViolationError")
        except OtsViolationError as exc:
            report["negative_controls"]["segwit_ots_second_spend_rbf"] = {
                "rejected": True,
                "error": str(exc),
            }

        # Also confirm DirectMinerRelay still refuses public mempool for bare Legacy PQSB!
        try:
            relay.submit_pqsb_tx(
                vault_id="pqsb1_" + "bb" * 32,
                outpoint="11" * 32 + ":0",
                txid="22" * 32,
                raw_hex="02000000",
                allow_public_mempool=True,
            )
            raise AssertionError("bare Legacy PQSB public mempool should be refused")
        except DirectMinerRelayError as exc:
            report["negative_controls"]["legacy_bare_public_mempool_refused"] = {
                "rejected": True,
                "error": str(exc),
            }

        # Record exact measured WHIR + SegWit PQSB metrics (scrubbed of any local paths/secrets)
        sg_summary = ver_json["soundness_gate"]
        report["whir_proof"] = {
            "relation_id": prove_res["relation_id"],
            "profile_id": prove_res["profile_id"],
            "soundness_assumption": prove_res["soundness_assumption"],
            "prover_backend": prove_res["backend"],
            "prover_peak_vram_mib": prove_res["peak_vram_mib"],
            "pure_cpu_verifier_zero_cuda": ver_json["pure_cpu_verifier_zero_cuda"],
            "sha256_blocks": prove_res["sha256_blocks"],
            "r1cs_constraints": prove_res["num_cons"],
            "r1cs_variables": prove_res["num_vars"],
            "r1cs_nonzeros": prove_res["nnz"],
            "record_bytes": len(record_bytes),
            "envelope_bytes": prove_res["envelope_bytes"],
            "proof_bytes": prove_res["proof_bytes"],
            "public_inputs_bytes": prove_res["public_inputs_bytes"],
            "vk_bytes": prove_res["vk_bytes"],
            "vk_sha256": pinned_vk_sha,
            "statement_sha256": prove_res["statement_sha256"],
            "envelope_sha256": prove_res["envelope_sha256"],
            "synth_ms": round(float(prove_res["synth_ms"]), 3),
            "setup_ms": round(float(prove_res["setup_ms"]), 3),
            "prove_ms": round(float(prove_res["prove_ms_first"]), 3),
            "prover_wall_ms": round(float(prove_res["wall_ms"]), 3),
            "vk_auth_ms": round(float(ver_json["vk_auth_ms"]), 3),
            "verify_ms": round(float(ver_json["verify_ms"]), 3),
            "verifier_total_ms": round(float(ver_json["total_ms"]), 3),
            "verifier_wall_ms": round(float(ver_json["wall_ms"]), 3),
            "soundness_gate": {
                "gate_passed": sg_summary["gate_passed"],
                "strict_interactive_gate_passed": sg_report["gate_passed"],
                "policy": sg_summary["policy"],
                "regime": sg_summary["regime"],
                "theorem_backed": sg_summary["theorem_backed"],
                "layer1_interactive_union_bound_bits": round(float(sg_summary["interactive_union_bound_bits"]), 3),
                "layer2_rom_with_pow_union_bound_bits": round(float(sg_summary["rom_with_pow_union_bound_bits"]), 3),
                "layer3_classical_merkle_bits": round(float(sg_summary["composed_classical_merkle_bits"]), 3),
                "layer3_quantum_bht_merkle_bits": round(float(sg_summary["composed_quantum_bht_merkle_bits"]), 3),
                "unconditionally_sound_noninteractive": sg_summary["unconditionally_sound_noninteractive"],
            },
            "shzw01_parser_controls_rejected": pc_report["parser_negatives_rejected"],
            "shzw01_parser_controls_total": 16,
        }

        report["settlement_transaction"] = {
            "funding_txid": fund_txid,
            "funding_vout": fund_vout,
            "funding_sats": funding_sats,
            "funding_testmempoolaccept_allowed": fund_accept["allowed"],
            "settlement_txid": signed_tx["txid"],
            "mined_blockhash": mined_block,
            "mined_height": mined_height,
            "settlement_testmempoolaccept_allowed": mempool_verdict["allowed"],
            "settlement_public_mempool_broadcast": True,
            "settlement_byte_len": signed_tx["byte_len"],
            "settlement_vsize": signed_tx["vsize"],
            "witness_items": signed_tx["witness_items"],
            "witness_script_len": signed_tx["witness_script_len"],
            "counted_ops": signed_tx["op_count"],
            "pqsb_search_tries": signed_tx["tries"],
            "pqsb_arrangements_left": signed_tx["arrangements_left"],
            "pqsb_forgery_bound_log2_test_limits": round(float(signed_tx["forgery_bound_log2"]), 3),
            "controller_authorize_and_sign_wall_ms": round(auth_wall_ms, 3),
            "conservation_verified_sats": {
                "funding_input": funding_sats,
                "alice_payout": 300_000,
                "bob_payout": 200_000,
                "p2a_anchor": P2A_DEFAULT_SATS,
                "residual_segwit_pqsb_w2": residual_sats,
                "miner_fee": fee_sats,
                "exact_match": (300_000 + 200_000 + P2A_DEFAULT_SATS + residual_sats + fee_sats == funding_sats),
            },
        }
        report["status"] = "PASS"

        # Scrub check: verify zero local host paths appear anywhere in serialized report
        import re

        serialized = json.dumps(report, indent=2) + "\n"
        if re.search(r"[A-Za-z]:[/\\]", serialized) or ("/" + "home/") in serialized or ("/" + "Users/") in serialized:
            raise RuntimeError("forbidden local filesystem path found in scrubbed report")
        REPORT_PATH.parent.mkdir(parents=True, exist_ok=True)
        REPORT_PATH.write_text(serialized, encoding="utf-8")
        return report
    finally:
        tl.close()
        node.stop()
        shutil.rmtree(work_dir, ignore_errors=True)


if __name__ == "__main__":
    result = run_demo()
    print(json.dumps(result, indent=2))
