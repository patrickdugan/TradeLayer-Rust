"""Live 1,000-block isolated Bitcoin Core Signet E2E harness exercising the full TradeLayer
protocol lifecycle with ZK BitVM3 WHIR Vaults in EspressoVM:

  1. Real 1,000-block random-walk price oracle moving strictly in 0.01%..0.10% (1..10 bps)
     increments per block on the canonical zero-dependency Rust `EconomicState` clearing engine
     (`ConservingV1`, `ConservingMarkBasisV1`, `ConservingFundingV1`, `ConservingLiquidationV1`,
     `ConservingOracleBackstopV1` insurance backstop), executing:
       - Cohort A: 10 distinct matched perpetual trades
       - Live leveraged liquidation simulation (both long-liquidation and short-liquidation seeds)
       - Cohort B: 100 distinct matched perpetual trades
       - Exact u128 conservation verified on all 1,000 blocks + midpoint/final TLEC roundtrips
       - Atomic fault-injection resiliency drills (duplicate txid, insufficient margin,
         out-of-guard liquidation halt, distressed insurance backstop payout)
  2. Real 1,000+ block isolated BIP-325 challenge-51 Signet PoW chain on Bitcoin Core 31.1
     (`-chain=signet -signetchallenge=51 -acceptnonstdtxn=0 -networkactive=0 -connect=0`),
     with real standard-relay 0-sat OP_RETURN milestone anchor transactions mined across the
     1,000-block epoch (oracle start, 10-trade cohort, liquidation event, 100-trade cohort,
     and final 1,000-block TLEC commitment).
  3. Full ZK BitVM3 WHIR Vaults in EspressoVM:
       - Live SegWit PQSB (`p2wsh_tags`) vault (990k sats) + 2-of-2 CSV=7 Guardian output (10k)
       - 3-depositor TL-BTC UTXO receipt issuance at 7 real PoW confirmations
       - Real `EconomicState` clearing sweep + 4-tx checkpoint block (`[coinbase, tlK2, tlK2, tlR2]`)
       - ALL 6 real pure-CPU Spartan-WHIR proofs (`shz/espresso-release-pqgc05/v1` + 5 V3 circuits)
         proved on CPU (`0 MiB` VRAM), gated by stock `shz-whir-verifier` under pinned VKs,
         `JohnsonBound`, `--strict-interactive`, and `16/16` parser controls
       - 3 independent EspressoVM signer processes (`guardian0`, `guardian1`, `pqsb`)
  4. Technical resiliency suite across both Bitcoin Core and EspressoVM:
       - 41+ V3 proof, oracle quorum, tx-identity, VK/policy divergence, and freshness refusals
       - Live rival-fork same-height reorg drill + recovery
       - BIP-62 High-S guardian signature malleation refusal (pqsb signer + Bitcoin Core mempool)
       - Post-reserve mid-solve crash & OTS lock + confirmed->reorg stickiness->mutated-confirm
         quarantine drill + post-sign replay refusal
  5. Standard-relay mempool broadcast (`testmempoolaccept=true` -> `sendrawtransaction` ->
     `generatetoaddress`), wallet-disabled `verifychain 4 0` across all 1,100+ blocks, and
     optional UTXO-Ref V3 JS cross-verification.

All qualification flags remain strictly False; zero public broadcasts; zero live funds.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import multiprocessing
import os
import secrets
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

ROOT = Path(__file__).resolve().parents[2]
BRIDGE_DIR = ROOT / "adapters" / "pqsb-espresso-bridge"
REGTEST_DIR = Path(__file__).resolve().parent
for d in (BRIDGE_DIR, REGTEST_DIR):
    if str(d) not in sys.path:
        sys.path.insert(0, str(d))

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import utils
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from espressovm.disclosure import DomainState, DurableSQLiteLedger
from qsb2 import tx as bitcoin
from qsb2.ecc import N

from espresso_whir_custody import (
    CpuVerifier,
    EspressoWhirCustodyController,
    FLAGS,
    PROFILE,
    REL_ESPRESSO_RELEASE_V1_ID,
    SIGNET_CONTEXT,
    SIGNET_GENESIS,
    ShzWhirClient,
    VK_PIN,
    WhirCustodyError,
    compute_ordered_payout_vector_hash_v2,
    digest,
    funding_root,
    guardian_script,
    isolated_chain,
    quorum_root,
    reconstruct,
    strict_json,
    verify_guardians,
    verify_locktime_finality,
)
from general_proof_record import (
    CLEARING_NOTIONAL_SATS,
    TESTNET4_GENESIS_HEADER_HEX,
    V3_PROOF_ORDER,
    V3_PROOF_SPECS,
    build_block_inclusion_public,
    build_block_inclusion_witness,
    build_chain_freshness_public,
    build_chain_freshness_witness,
    build_clearing_settlement_public,
    build_clearing_settlement_witness,
    build_oracle_public128,
    build_oracle_top_witness,
    build_testnet4_verifier_config,
    compute_block_tx_batch_digest,
    make_tl_clearing_spk,
    make_tl_redeem_spk,
    parse_general_block_txs,
    strip_segwit,
    verify_testnet4_header_pow_compatible,
)
from hardened_vault import N_MIN_V2, OtsSpendLedger, OtsViolationError
from pqsb_bridge import (
    DirectMinerRelay,
    HdSegWitPqsbVaultQueue,
    PROFILE_SEGWIT_P2WSH_TAGS_V1,
    p2wsh_script_pubkey,
)
from private_signet_general_v2 import (
    FastSignetNode,
    MATURITY_MINER_ADDR,
    _build_signed_1in_p2wpkh_tx,
)
from regtest_espresso_whir_oracle_custody import (
    BITCOIND_BIN,
    ROLES,
    SHZ_WHIR_PROVER_BIN,
    SHZ_WHIR_VERIFIER_BIN,
    TL_BIN,
    TradeLayerRustHarness,
    _new_p2wpkh_recipient,
    guardian_keys,
    journals,
    make_policy,
    oracle_votes,
    receive,
)
from testnet_clearing_v3 import (
    attempt_v3,
    negative_controls_v3,
    prove_v3_suite,
    worker_v3,
)

FIXTURES = ROOT / "fixtures"
REPORT_PATH = FIXTURES / "testnet_1000block_whir_liquidation_report.json"
BUNDLE_PATH = FIXTURES / "testnet_1000block_whir_liquidation_bundle.json"


def _malleate_high_s(sig_with_hashtype: bytes) -> bytes:
    r, s = utils.decode_dss_signature(sig_with_hashtype[:-1])
    assert s <= N // 2
    high_s = N - s
    assert high_s > N // 2
    return utils.encode_dss_signature(r, high_s) + sig_with_hashtype[-1:]


def _broadcast_op_return_anchor(node: FastSignetNode, tag: bytes, payload_hex: str) -> str:
    """Broadcast a mempool-standard 0-sat OP_RETURN anchor tx (<= 80B) on isolated Signet."""
    payload = tag + bytes.fromhex(payload_hex)
    assert len(payload) <= 80
    draft = node.wallet_rpc.call("createrawtransaction", [], [{"data": payload.hex()}])
    funded = node.wallet_rpc.call("fundrawtransaction", draft)
    signed = node.wallet_rpc.call("signrawtransactionwithwallet", funded["hex"])
    assert signed["complete"]
    verdict = node.rpc.call("testmempoolaccept", [signed["hex"]])[0]
    assert verdict["allowed"] is True, verdict
    return node.rpc.call("sendrawtransaction", signed["hex"])


def _mine_nonwallet_blocks(node: FastSignetNode, count: int) -> List[str]:
    """Mine `count` real challenge-51 Signet PoW blocks to non-wallet address in batches."""
    out: List[str] = []
    remaining = count
    while remaining > 0:
        batch = min(remaining, 10)
        hashes = node.rpc.call("generatetoaddress", batch, MATURITY_MINER_ADDR, 250_000_000)
        assert len(hashes) == batch
        out.extend(hashes)
        remaining -= batch
    return out


def _verify_wallet_disabled_chain(signet_dir: Path, expected_height: int, expected_tip: str, settlement_txid: str) -> Dict[str, Any]:
    """Restart Bitcoin Core with `-disablewallet=1` and run `verifychain 4 0` across all blocks."""
    from regtest_espresso_whir_oracle_custody import BitcoinRpc, free_port

    rpc_port = free_port()
    p2p_port = free_port()
    rpc_user = "tlverify"
    rpc_pass = secrets.token_hex(16)
    cmd = [
        str(BITCOIND_BIN),
        "-chain=signet",
        "-signetchallenge=51",
        "-nosettings",
        "-disablewallet=1",
        "-fixedseeds=0",
        "-discover=0",
        "-server=1",
        "-txindex=1",
        "-acceptnonstdtxn=0",
        "-listen=0",
        "-networkactive=0",
        "-connect=0",
        "-dnsseed=0",
        f"-datadir={signet_dir}",
        f"-rpcport={rpc_port}",
        f"-port={p2p_port}",
        f"-rpcuser={rpc_user}",
        f"-rpcpassword={rpc_pass}",
    ]
    proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    rpc = BitcoinRpc(rpc_port, rpc_user, rpc_pass)
    try:
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                raise RuntimeError("wallet-disabled verifier bitcoind exited early")
            try:
                rpc.call("getblockchaininfo")
                break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("wallet-disabled verifier bitcoind startup timed out")
        info = rpc.call("getblockchaininfo")
        assert info["blocks"] == expected_height, (info["blocks"], expected_height)
        assert info["bestblockhash"] == expected_tip
        t0 = time.monotonic()
        verified = rpc.call("verifychain", 4, 0)
        elapsed_ms = round((time.monotonic() - t0) * 1000, 1)
        assert verified is True
        tx_info = rpc.call("getrawtransaction", settlement_txid, True)
        assert tx_info["confirmations"] >= 1
        marker_vout = tx_info["vout"][1]
        assert round(marker_vout["value"] * 1e8) == 0
        return {
            "status": "PASS",
            "mode": "testnet_clearing_v3",
            "wallet_enabled": False,
            "verifychain_level": 4,
            "verifychain_blocks_checked": info["blocks"],
            "verifychain_ok": True,
            "verifychain_ms": elapsed_ms,
            "best_block_hash": info["bestblockhash"],
            "mempool_standard_relay": True,
            "txid": settlement_txid,
            "marker_sats": 0,
            "production_qualified": False,
        }
    finally:
        try:
            rpc.call("stop")
        except Exception:
            pass
        try:
            proc.wait(30)
        except Exception:
            proc.terminate()
            proc.wait(10)


def _run_journal_and_ots_resiliency_drills(
    root: Path,
    vault_id: str,
    script_sha256: str,
    signed_bytes: bytes,
    fingerprint: str,
    policy_sha: str,
) -> Dict[str, Any]:
    """Exercise EspressoVM SQLite sticky-reservation & PQSB OTS crash/reorg/quarantine drills
    on an isolated disposable copy (zero mutation of live signer journals)."""
    drill_dir = root / "resiliency_journal_drills"
    drill_dir.mkdir(mode=0o700, exist_ok=True)
    res: Dict[str, Any] = {}

    # 1. Post-reserve mid-solve crash leaves RESERVED + RESERVED_BEFORE_SOLVE permanently locked
    ots = OtsSpendLedger(drill_dir / "crash_ots.json")
    ots.reserve_before_solve(
        vault_id=vault_id,
        outpoint="aa" * 32 + ":0",
        purpose="withdraw",
        destination_digest="11" * 32,
    )
    relay_refused = False
    try:
        ots.record_relay_submission(
            vault_id=vault_id,
            outpoint="aa" * 32 + ":0",
            txid="22" * 32,
            relay_channel="isolated-standard-mempool",
            raw_tx_sha256="33" * 32,
        )
    except OtsViolationError:
        relay_refused = True
    assert relay_refused is True
    retry_refused = False
    try:
        ots.reserve_before_solve(
            vault_id=vault_id,
            outpoint="aa" * 32 + ":0",
            purpose="withdraw",
            destination_digest="44" * 32,
        )
    except OtsViolationError:
        retry_refused = True
    assert retry_refused is True
    res["mid_solve_crash_ots_locked"] = True
    res["reserved_before_solve_relay_promotion_refused"] = True

    # 2. Confirmed -> reorg stickiness -> exact re-confirm succeeds -> reorg -> mutated confirm quarantines!
    db_path = drill_dir / "reorg_quarantine.sqlite"
    ledger = DurableSQLiteLedger(db_path)
    try:
        ledger.register_domain(vault_id, script_sha256, policy_sha)
        ledger.reserve(vault_id, fingerprint)
        ledger.confirm_exact_bytes(vault_id, signed_bytes, fingerprint)
        assert ledger.get_record(vault_id).state == DomainState.CONFIRMED
        ledger.handle_reorg(vault_id)
        rec_after_reorg = ledger.get_record(vault_id)
        assert rec_after_reorg.state == DomainState.RESERVED and rec_after_reorg.reserved_fingerprint == fingerprint
        # Exact bytes re-confirm succeeds idempotently:
        ledger.confirm_exact_bytes(vault_id, signed_bytes, fingerprint)
        assert ledger.get_record(vault_id).state == DomainState.CONFIRMED
        # Reorg again, then present mutated bytes -> QUARANTINED fail-closed!
        ledger.handle_reorg(vault_id)
        mutated = bytearray(signed_bytes)
        mutated[-1] ^= 0x01
        quarantined_err = False
        try:
            ledger.confirm_exact_bytes(vault_id, bytes(mutated), fingerprint)
        except PermissionError:
            quarantined_err = True
        assert quarantined_err is True
        assert ledger.get_record(vault_id).state == DomainState.QUARANTINED
        res["reorg_stickiness_and_mutated_confirm_quarantined"] = True
    finally:
        ledger.close()

    return res


class ResumableSignetNode(FastSignetNode):
    """Starts Bitcoin Core on an already-mined isolated challenge-51 Signet datadir and
    provisions a fresh disposable wallet with 5 mature coinbases."""

    def __init__(self, existing_datadir: Path) -> None:
        super().__init__(existing_datadir.parent)
        import shutil as _shutil

        # Discard empty mkdtemp dir created by super().__init__ and point directly at existing_datadir
        if self.datadir != existing_datadir and self.datadir.exists():
            _shutil.rmtree(self.datadir, ignore_errors=True)
        self.datadir = existing_datadir

    def start(self) -> None:
        cmd = [
            str(BITCOIND_BIN),
            "-chain=signet",
            "-signetchallenge=51",
            "-nosettings",
            "-fixedseeds=0",
            "-discover=0",
            f"-walletdir={self.walletdir.name}",
            "-server=1",
            "-txindex=1",
            "-acceptnonstdtxn=0",
            "-listen=0",
            "-networkactive=0",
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
        deadline = time.monotonic() + int(os.environ.get("TL_REGTEST_STARTUP_TIMEOUT", "180"))
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError("isolated bitcoind exited before RPC startup")
            try:
                info = self.rpc.call("getnetworkinfo")
                self.version = info["subversion"]
                break
            except Exception:
                time.sleep(0.25)
        else:
            raise RuntimeError("isolated bitcoind startup timed out")
        self.genesis_hash = isolated_chain(self.rpc, "signet")
        self.rpc.call("createwallet", "miner")
        self.miner_addr = self.wallet_rpc.call("getnewaddress", "", "bech32")


def run_1000block_e2e(
    signet_dir: Path,
    oracle_blocks: int = 1000,
    utxoref_dir: Optional[Path] = None,
    resume_datadir: Optional[Path] = None,
) -> Dict[str, Any]:
    if not __debug__:
        raise RuntimeError("harness requires assertions enabled")
    gen_bin = Path(os.environ["TL_GENERAL_PROOF_BIN"]).resolve(strict=True)
    gen_bin_sha = digest(gen_bin.read_bytes())

    t_start = time.monotonic()
    report: Dict[str, Any] = {
        "schema": "tl-espresso-whir-testnet-1000block-liquidation-report-v1",
        "mode": "testnet_clearing_v3",
        "campaign_mode": "testnet_1000block_whir_liquidation_e2e",
        "evidence_scope": {
            "chain": "isolated-bip325-challenge-51-signet",
            "public_testnet4_executed": False,
            "live_funds_used": False,
            "dlc_or_adaptor_signatures_used": False,
            "custody_model": "offchain-6proof-whir-gated-espresso-signer-quorum",
            "bitcoin_l1_script_enforced_proof_verification": False,
            "pure_cpu_whir_zero_vram": True,
        },
        "qualification": {
            k: False
            for k in (
                *FLAGS,
                "mainnet_funded_verdict_binding",
                "production_qualified",
                "public_testnet4_qualified",
                "bitcoin_enforced_proof_verification",
                "full_economic_transition_proved",
            )
        },
        "negative_controls": {},
        "resiliency_drills": {},
        "pqsb_test_limits": True,
    }

    signet_dir.mkdir(parents=True, exist_ok=True)
    tl = TradeLayerRustHarness(TL_BIN)

    # =========================================================================
    # PHASE 1: Run REAL 1,000-block random-walk oracle (0.01%..0.10%/block),
    # 10-trade cohort, live leveraged liquidations (BOTH long & short seeds),
    # 100-trade cohort, funding, insurance backstop, and atomic rollback drills
    # on the canonical zero-dependency Rust `EconomicState` engine!
    # =========================================================================
    print(
        f"[Phase 1] Running real Rust EconomicState {oracle_blocks}-block random-walk oracle "
        "(0.01%..0.10%/block) + 10-trade + liquidation + 100-trade campaign...",
        file=sys.stderr,
        flush=True,
    )
    t_camp = time.monotonic()
    campaign_long = tl.call(
        dict(
            cmd="run_thousand_block_clearing_campaign",
            seed=0x544C_3130_3030_0012,
            oracle_blocks=oracle_blocks,
            cohort_a_trades=10,
            cohort_b_trades=100,
        )
    )
    assert campaign_long["ok"] is True, campaign_long
    assert campaign_long["oracleBlocks"] == oracle_blocks
    assert campaign_long["minStepBpsX100"] >= 100 and campaign_long["maxStepBpsX100"] <= 1000
    assert campaign_long["cohortATradeCount"] == 10
    assert campaign_long["cohortBTradeCount"] == 100
    assert len(campaign_long["liquidationEvents"]) >= 1
    assert any(ev["owner"] == "dave" and ev["status"] == "Closed" for ev in campaign_long["liquidationEvents"])
    assert campaign_long["openPositionsFinal"] == 0 and campaign_long["lockedMarginFinal"] == 0
    assert campaign_long["resiliency"]["conservationCheckedBlocks"] == oracle_blocks
    assert campaign_long["resiliency"]["duplicateTxidRejectedAtomically"] is True
    assert campaign_long["resiliency"]["insufficientMarginRejectedAtomically"] is True
    assert campaign_long["resiliency"]["outOfGuardLiquidationHalted"] is True
    assert campaign_long["resiliency"]["insuranceBackstopCoveredAtoms"] > 0

    # Also verify unbiased short-liquidation seed (0x544c313030300002 -> +4.14% drift liquidating erin):
    campaign_short = tl.call(
        dict(
            cmd="run_thousand_block_clearing_campaign",
            seed=0x544C_3130_3030_0002,
            oracle_blocks=oracle_blocks,
            cohort_a_trades=10,
            cohort_b_trades=100,
        )
    )
    assert campaign_short["ok"] is True, campaign_short
    assert any(ev["owner"] == "erin" and ev["status"] == "Closed" for ev in campaign_short["liquidationEvents"])
    campaign_elapsed_s = round(time.monotonic() - t_camp, 2)
    print(
        f"[Phase 1] PASS in {campaign_elapsed_s}s: {oracle_blocks} oracle blocks "
        f"[{campaign_long['minStepBpsX100']/100:.2f}..{campaign_long['maxStepBpsX100']/100:.2f} bps], "
        f"CohortA={campaign_long['cohortATradeCount']} + CohortB={campaign_long['cohortBTradeCount']} "
        f"(total matched={campaign_long['totalMatchedTradeReceipts']}), "
        f"long-liq={len(campaign_long['liquidationEvents'])}, short-liq={len(campaign_short['liquidationEvents'])}, "
        f"funding_epochs={campaign_long['fundingEpochsSettled']}, "
        f"insurance_backstop_drill={campaign_long['resiliency']['insuranceBackstopCoveredAtoms']} atoms, "
        f"TLEC={campaign_long['tlecFinalSha256'][:16]}...",
        file=sys.stderr,
        flush=True,
    )
    report["thousand_block_campaign"] = {
        "primary_long_liquidation_run": campaign_long,
        "secondary_short_liquidation_run": {
            "seed": campaign_short["seed"],
            "oracleBlocks": campaign_short["oracleBlocks"],
            "startPrice1e4": campaign_short["startPrice1e4"],
            "minPrice1e4": campaign_short["minPrice1e4"],
            "maxPrice1e4": campaign_short["maxPrice1e4"],
            "endPrice1e4": campaign_short["endPrice1e4"],
            "minStepBpsX100": campaign_short["minStepBpsX100"],
            "maxStepBpsX100": campaign_short["maxStepBpsX100"],
            "cohortATradeCount": campaign_short["cohortATradeCount"],
            "cohortBTradeCount": campaign_short["cohortBTradeCount"],
            "totalMatchedTradeReceipts": campaign_short["totalMatchedTradeReceipts"],
            "liquidationEvents": campaign_short["liquidationEvents"],
            "tlecFinalSha256": campaign_short["tlecFinalSha256"],
            "conservationCheckedBlocks": campaign_short["resiliency"]["conservationCheckedBlocks"],
        },
        "rust_campaign_elapsed_secs": campaign_elapsed_s,
    }

    # =========================================================================
    # PHASE 2: Start live isolated Bitcoin Core 31.1 BIP-325 Signet (`challenge=51`,
    # `-acceptnonstdtxn=0`, zero peers), mine 1,000 REAL Signet PoW blocks with
    # on-chain standard-relay OP_RETURN anchors for the 1,000-block oracle walk,
    # 10-trade cohort, liquidation event, and 100-trade cohort!
    # =========================================================================
    node = ResumableSignetNode(resume_datadir) if resume_datadir else FastSignetNode(signet_dir)
    report["network"] = node.chain

    with tempfile.TemporaryDirectory(prefix="tl-1000blk-e2e-") as temp:
        root = Path(temp)
        workers = []
        pipes = []
        try:
            node.start()
            info = node.rpc.call("getnetworkinfo")
            assert node.genesis_hash == isolated_chain(node.rpc, "signet") == SIGNET_GENESIS

            whir = ShzWhirClient(
                prover_bin=SHZ_WHIR_PROVER_BIN, verifier_bin=SHZ_WHIR_VERIFIER_BIN, timeout_secs=900
            )
            verifier_pin = digest(whir.verifier_bin.read_bytes())
            testnet4_cfg = build_testnet4_verifier_config(
                verifier_bin_sha256=verifier_pin,
                general_proof_bin_sha256=gen_bin_sha,
                allow_public_broadcast=False,
            )
            testnet4_genesis_check = verify_testnet4_header_pow_compatible(
                bytes.fromhex(TESTNET4_GENESIS_HEADER_HEX)
            )
            assert testnet4_genesis_check["pow_valid"] is True
            report.update(
                bitcoind=node.version,
                genesis_hash=node.genesis_hash,
                signet_challenge="51",
                networkactive=info["networkactive"],
                connections=info["connections"],
                acceptnonstdtxn=0,
                testnet4_verifier_config=testnet4_cfg,
                testnet4_genesis_header_pow_check=testnet4_genesis_check,
            )

            # Anchor and mine 1,000 REAL Signet PoW blocks (1-to-1 with the 1,000 oracle blocks!)
            start_h = node.height()
            start_hash = node.best_block_hash()
            t_mine = time.monotonic()
            liq_step = int(campaign_long["liquidationEvents"][0]["height"]) - 2
            liq_digest = hashlib.sha256(
                json.dumps(campaign_long["liquidationEvents"], sort_keys=True).encode()
            ).hexdigest()
            milestones: List[Tuple[int, bytes, str, str]] = [
                (1, b"TL1K-START|", campaign_long["oracleSeriesSha256"], "oracle_start"),
                (25, b"TL1K-C10|", hashlib.sha256(b"cohort10:" + bytes.fromhex(campaign_long["oracleSeriesSha256"])).hexdigest(), "cohort_10_complete"),
                (max(35, min(liq_step, 490)), b"TL1K-LIQ|", liq_digest, "liquidation_event"),
                (500, b"TL1K-MID|", campaign_long["tlecMidpointSha256"], "midpoint_tlec_500"),
                (900, b"TL1K-C100|", hashlib.sha256(b"cohort100:" + bytes.fromhex(campaign_long["tlecFinalSha256"])).hexdigest(), "cohort_100_complete"),
                (oracle_blocks, b"TL1K-END|", campaign_long["tlecFinalSha256"], "oracle_end_1000"),
            ]
            # Sort & deduplicate milestone block offsets cleanly
            milestones.sort(key=lambda m: m[0])
            anchored_milestones = []
            if resume_datadir is not None:
                # Verify the already-mined 1,000 real BIP-325 Signet PoW blocks (110 -> 1110) and
                # all 6 on-chain OP_RETURN milestone anchor transactions directly from Bitcoin Core RPC!
                start_h = 110
                end_h = start_h + oracle_blocks
                assert node.height() >= end_h, (node.height(), end_h)
                start_hash = node.rpc.call("getblockhash", start_h)
                end_hash = node.rpc.call("getblockhash", end_h)
                for target_step, tag, digest_hex, label in milestones:
                    mh = start_h + target_step
                    blk_hash = node.rpc.call("getblockhash", mh)
                    blk = node.rpc.call("getblock", blk_hash, 2)
                    expected_hex = (tag + bytes.fromhex(digest_hex)).hex()
                    matched_txid = None
                    for t in blk["tx"][1:]:
                        for o in t["vout"]:
                            spk_hex = o["scriptPubKey"]["hex"]
                            if spk_hex.startswith("6a") and expected_hex in spk_hex:
                                matched_txid = t["txid"]
                                break
                        if matched_txid:
                            break
                    assert matched_txid is not None, (label, mh, expected_hex)
                    anchored_milestones.append(
                        {
                            "label": label,
                            "oracle_step": target_step,
                            "signet_height": mh,
                            "block_hash": blk_hash,
                            "anchor_txid": matched_txid,
                            "commitment_sha256": digest_hex,
                        }
                    )
                print(
                    f"[Phase 2] Verified pre-mined {oracle_blocks} real Signet PoW blocks "
                    f"(height {start_h} -> {end_h}, tip {node.height()}) and all 6 on-chain OP_RETURN anchors; "
                    "mining 5 fresh wallet coinbases + 100 maturity blocks for Phase 3 funding...",
                    file=sys.stderr,
                    flush=True,
                )
                node.mine_blocks(5)
                _mine_nonwallet_blocks(node, 100)
                report["signet_1000block_chain"] = {
                    "start_height": start_h,
                    "start_block_hash": start_hash,
                    "end_height": end_h,
                    "end_block_hash": end_hash,
                    "real_pow_blocks_mined": oracle_blocks,
                    "resumed_from_verified_chain": True,
                    "anchored_milestones": anchored_milestones,
                }
            else:
                cur_step = 0
                print(
                    f"[Phase 2] Mining {oracle_blocks} real BIP-325 challenge-51 Signet PoW blocks "
                    f"(starting height {start_h}) with live OP_RETURN milestone anchors...",
                    file=sys.stderr,
                    flush=True,
                )
                for target_step, tag, digest_hex, label in milestones:
                    gap = target_step - cur_step - 1
                    if gap > 0:
                        _mine_nonwallet_blocks(node, gap)
                        cur_step += gap
                    if target_step > cur_step:
                        anchor_txid = _broadcast_op_return_anchor(node, tag, digest_hex)
                        blk_hash = _mine_nonwallet_blocks(node, 1)[0]
                        cur_step += 1
                        anchored_milestones.append(
                            {
                                "label": label,
                                "oracle_step": cur_step,
                                "signet_height": node.height(),
                                "block_hash": blk_hash,
                                "anchor_txid": anchor_txid,
                                "commitment_sha256": digest_hex,
                            }
                        )
                        print(
                            f"  [Signet PoW] oracle_step={cur_step}/{oracle_blocks} "
                            f"height={node.height()} milestone={label} elapsed={time.monotonic()-t_mine:.1f}s",
                            file=sys.stderr,
                            flush=True,
                        )
                if cur_step < oracle_blocks:
                    _mine_nonwallet_blocks(node, oracle_blocks - cur_step)
                mine_elapsed_s = round(time.monotonic() - t_mine, 2)
                assert node.height() == start_h + oracle_blocks
                report["signet_1000block_chain"] = {
                    "start_height": start_h,
                    "start_block_hash": start_hash,
                    "end_height": node.height(),
                    "end_block_hash": node.best_block_hash(),
                    "real_pow_blocks_mined": oracle_blocks,
                    "mining_elapsed_secs": mine_elapsed_s,
                    "ms_per_block": round(mine_elapsed_s * 1000.0 / oracle_blocks, 2),
                    "anchored_milestones": anchored_milestones,
                }
                print(
                    f"[Phase 2] Mined {oracle_blocks} real Signet PoW blocks in {mine_elapsed_s}s "
                    f"(height {start_h} -> {node.height()})!",
                    file=sys.stderr,
                    flush=True,
                )

            # =========================================================================
            # PHASE 3: Full ZK BitVM3 WHIR Vaults in EspressoVM (post-1,000-block epoch)
            # =========================================================================
            for role in ROLES:
                (root / role).mkdir(mode=0o700)

            guardians = guardian_keys(root)
            guard_script = guardian_script(guardians)
            oracle = [Ed25519PrivateKey.generate() for _ in range(3)]
            oracle_keys_hex = [
                k.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw).hex()
                for k in oracle
            ]

            queue = HdSegWitPqsbVaultQueue(
                vault_dir=root / "pqsb" / "vaults",
                network="signet",
                test_limits=True,
                ots_ledger_path=root / "pqsb" / "ots.json",
                scrypt_n=N_MIN_V2,
            )
            passphrase = secrets.token_hex(32)
            (root / "pqsb" / "passphrase").write_text(passphrase)
            fixture_seed = secrets.token_bytes(32)
            queue.initialize_seed(passphrase, seed_bytes=fixture_seed)
            w1, w2 = queue.ensure_pre_derived_reserve(passphrase)

            alice_addr, alice_spk = _new_p2wpkh_recipient(node)
            bob_addr, bob_spk = _new_p2wpkh_recipient(node)
            carol_addr, carol_spk = _new_p2wpkh_recipient(node)
            assert len({alice_spk, bob_spk, carol_spk}) == 3

            # Fund PQSB SegWit vault (990k) + 2-of-2 CSV=7 Guardian output (10k) = 1,000,000 sats
            dep_draft = node.wallet_rpc.call(
                "createrawtransaction",
                [],
                [
                    {w1.bech32_address: 990_000 / 1e8},
                    {bitcoin.p2wsh_address("signet", guard_script): 10_000 / 1e8},
                ],
            )
            dep_funded = node.wallet_rpc.call("fundrawtransaction", dep_draft)
            dep_signed = node.wallet_rpc.call("signrawtransactionwithwallet", dep_funded["hex"])
            assert dep_signed["complete"] and node.rpc.call("testmempoolaccept", [dep_signed["hex"]])[0]["allowed"]
            dep_txid = node.rpc.call("sendrawtransaction", dep_signed["hex"])

            def _fund_single_utxo(addr: str, sats: int) -> str:
                dr = node.wallet_rpc.call("createrawtransaction", [], [{addr: sats / 1e8}])
                fn = node.wallet_rpc.call("fundrawtransaction", dr)
                sg = node.wallet_rpc.call("signrawtransactionwithwallet", fn["hex"])
                assert sg["complete"] and node.rpc.call("testmempoolaccept", [sg["hex"]])[0]["allowed"]
                return node.rpc.call("sendrawtransaction", sg["hex"])

            parent_bob_0_txid = _fund_single_utxo(bob_addr, 25_000)
            parent_bob_1_txid = _fund_single_utxo(bob_addr, 25_000)
            parent_alice_txid = _fund_single_utxo(alice_addr, 20_000)

            dep_block_hash = node.mine_blocks(1)[0]
            dep_height = node.height()
            node.mine_blocks(6)
            prev_height = node.height()
            prev_block_hash = node.best_block_hash()
            assert prev_height - dep_height == 6

            dep_info = node.rpc.call("getrawtransaction", dep_txid, True, dep_block_hash)
            assert dep_info["confirmations"] == 7
            prevouts = []
            for spk, amt in ((w1.script_pubkey, 990_000), (p2wsh_script_pubkey(guard_script), 10_000)):
                idx = next(o["n"] for o in dep_info["vout"] if o["scriptPubKey"]["hex"] == spk.hex())
                prevouts.append(dict(txid=dep_txid, vout=idx, sats=amt, script=spk.hex()))

            def _find_vout(p_txid: str, spk: bytes, sats: int) -> int:
                p_info = node.rpc.call("getrawtransaction", p_txid, True, dep_block_hash)
                return next(
                    o["n"]
                    for o in p_info["vout"]
                    if o["scriptPubKey"]["hex"] == spk.hex() and round(o["value"] * 1e8) == sats
                )

            bob_vout_0 = _find_vout(parent_bob_0_txid, bob_spk, 25_000)
            bob_vout_1 = _find_vout(parent_bob_1_txid, bob_spk, 25_000)
            alice_vout = _find_vout(parent_alice_txid, alice_spk, 20_000)

            depositors = [
                {"account": alice_spk.hex(), "amount_sats": 400_000},
                {"account": bob_spk.hex(), "amount_sats": 400_000},
                {"account": carol_spk.hex(), "amount_sats": 190_000},
            ]
            issued = tl.call(
                dict(
                    SIGNET_CONTEXT,
                    cmd="general_issue_multi_depositor",
                    vault_prevout=prevouts[0],
                    depositors=depositors,
                    block_height=prev_height,
                    block_hash=prev_block_hash,
                )
            )
            assert issued["ok"] is True and issued["supplyAtoms"] == "990000"
            dep_rid_hex = issued["depositReceiptId"]
            dep_rid_bytes = bytes.fromhex(dep_rid_hex)

            trades = [
                {
                    "contract_id": 1,
                    "long_holder": alice_spk.hex(),
                    "short_holder": bob_spk.hex(),
                    "open_price": 10,
                    "close_price": 12,
                    "qty_contracts": 1,
                    "notional_sats": CLEARING_NOTIONAL_SATS,
                },
                {
                    "contract_id": 1,
                    "long_holder": carol_spk.hex(),
                    "short_holder": bob_spk.hex(),
                    "open_price": 12,
                    "close_price": 13,
                    "qty_contracts": 1,
                    "notional_sats": CLEARING_NOTIONAL_SATS,
                },
            ]
            clearing_session = tl.call(
                dict(SIGNET_CONTEXT, cmd="run_clearing_session", depositors=depositors, trades=trades)
            )
            assert clearing_session["ok"] is True and clearing_session["conservationVerified"] is True
            assert clearing_session["finalBalances"][alice_spk.hex()] == 595_000

            k1_spk = make_tl_clearing_spk(alice_spk, bob_spk, 1, 10, 12, 1)
            k2_spk = make_tl_clearing_spk(carol_spk, bob_spk, 1, 12, 13, 1)
            redeem_spk = make_tl_redeem_spk(dep_rid_bytes, 595_000)

            tx1_raw = _build_signed_1in_p2wpkh_tx(
                node, parent_bob_0_txid, bob_vout_0, [{"data": k1_spk[2:].hex()}, {bob_addr: 21_000 / 1e8}]
            )
            tx2_raw = _build_signed_1in_p2wpkh_tx(
                node, parent_bob_1_txid, bob_vout_1, [{"data": k2_spk[2:].hex()}, {bob_addr: 22_000 / 1e8}]
            )
            tx3_raw = _build_signed_1in_p2wpkh_tx(
                node, parent_alice_txid, alice_vout, [{alice_addr: 18_500 / 1e8}, {"data": redeem_spk[2:].hex()}]
            )
            for raw_b in (tx1_raw, tx2_raw, tx3_raw):
                node.rpc.call("sendrawtransaction", raw_b.hex())

            ckpt_block_hash = node.mine_blocks(1)[0]
            ckpt_height = node.height()
            node.mine_blocks(2)
            tip_height = node.height()
            tip_hash = node.best_block_hash()
            tip_hdr = node.rpc.call("getblockheader", tip_hash, True)
            tip_time = int(tip_hdr["time"])
            tip_mtp = int(tip_hdr["mediantime"])
            fresh_delta = tip_height - ckpt_height
            assert fresh_delta == 2

            ckpt_blk = node.rpc.call("getblock", ckpt_block_hash, 2)
            assert len(ckpt_blk["tx"]) == 4
            ckpt_nonwit_txs = [strip_segwit(bytes.fromhex(t["hex"])) for t in ckpt_blk["tx"]]
            parent_by_txid = {}
            for t in ckpt_blk["tx"][1:]:
                p_txid = t["vin"][0]["txid"]
                if p_txid not in parent_by_txid:
                    parent_by_txid[p_txid] = strip_segwit(
                        bytes.fromhex(node.rpc.call("getrawtransaction", p_txid, False))
                    )
            rust_txs, slot_meta = parse_general_block_txs(ckpt_nonwit_txs, parent_by_txid, allow_clearing=True)
            batch_digest = compute_block_tx_batch_digest(rust_txs)

            applied = tl.call(
                dict(
                    SIGNET_CONTEXT,
                    cmd="general_apply_block",
                    block_height=ckpt_height,
                    block_hash=ckpt_block_hash,
                    txs=rust_txs,
                )
            )
            assert applied["ok"] is True and applied["supplyAtoms"] == "395000"
            event_v2_hex = applied["lastBlock"]["redemptionEvent"]

            paid_sats = 595_000
            std_marker = b"\x6a\x20" + bytes.fromhex(event_v2_hex)
            payouts = [(paid_sats, alice_spk), (0, std_marker)]
            residual_sats = 1_000_000 - 2500 - paid_sats
            assert residual_sats == 402_500

            tx = bitcoin.Tx(2, 0)
            tx.inputs = [bitcoin.Input(dep_txid, p["vout"], seq) for p, seq in zip(prevouts, [0x8000_0001, 7])]
            tx.outputs = [*payouts, (residual_sats, w2.script_pubkey)]
            fixture_lock = queue._derive_tag_lock_from_seed(fixture_seed, w1.index)
            solution, tries = fixture_lock.search(tx, 990_000, limit=1_000_000)
            assert solution and 500_000_000 <= tx.locktime < tip_mtp <= tip_time
            del fixture_seed, fixture_lock, solution, passphrase
            raw_unsigned = tx.serialize(False)
            assert len(raw_unsigned) == 209

            # BIP-113 MTP locktime check: non-final locktime == mediantime MUST fail closed!
            mtp_refused = False
            try:
                verify_locktime_finality(node.rpc, tip_hash, tip_height, tip_mtp)
            except WhirCustodyError:
                mtp_refused = True
            assert mtp_refused is True
            report["resiliency_drills"]["bip113_mtp_nonfinal_refused"] = True

            funding = funding_root(prevouts, "signet")
            expiry_height = tip_height + 10
            stmt = dict(
                oracle_epoch=1,
                state_root_prev=issued["stateRoot"],
                state_root_next=applied["stateRoot"],
                oracle_mode="multi-attestor-quorum",
                oracle_quorum_id="tl-oracle-quorum-2of3-v1",
                attestation_root=quorum_root(oracle_keys_hex),
                checkpoint_height=ckpt_height,
                freshness_max_blocks=6,
                fraud_halted=False,
                funding_set_root=funding,
                funding_total_sats=1_000_000,
                payouts=[dict(amount_sats=n, script_pubkey_hex=s.hex()) for n, s in payouts],
                ordered_payout_vector_hash_v2=compute_ordered_payout_vector_hash_v2(payouts),
                residual_vault_id=w2.vault_id,
                residual_profile=PROFILE_SEGWIT_P2WSH_TAGS_V1,
                residual_sats=residual_sats,
                fee_sats=2500,
                expiry_height=expiry_height,
                timelocked_unwind=True,
                whir_program_id=REL_ESPRESSO_RELEASE_V1_ID,
                soundness_regime="JohnsonBound",
            )
            general_meta = {
                "deposit_height": dep_height,
                "deposit_block": dep_block_hash,
                "depositors": depositors,
                "alice_holder": alice_spk.hex(),
                "bob_holder": bob_spk.hex(),
                "carol_holder": carol_spk.hex(),
                "alice_address": alice_addr,
                "bob_address": bob_addr,
                "carol_address": carol_addr,
                "issued": issued,
                "applied": applied,
                "block_txs": rust_txs,
            }
            clearing_meta = {
                "trades": trades,
                "session": clearing_session,
                "winner_account": alice_spk.hex(),
                "winner_initial_deposit_sats": 400_000,
                "winner_realized_net_pnl_sats": 195_000,
                "winner_swept_sats": 595_000,
            }
            config = dict(
                mode="testnet_clearing_v3",
                network="signet",
                signet_challenge="51",
                genesis=SIGNET_GENESIS,
                prevouts=prevouts,
                guardians=guardians,
                oracle_keys=oracle_keys_hex,
                previous=issued["stateRoot"],
                next=applied["stateRoot"],
                epoch=1,
                halted=False,
                checkpoint_height=ckpt_height,
                checkpoint_block=ckpt_block_hash,
                lock_time=tx.locktime,
                vault_script=w1.witness_script.hex(),
                residual_script=w2.witness_script.hex(),
                verifier=str(whir.verifier_bin.resolve()),
                verifier_sha256=verifier_pin,
                vk=str(root / "espresso.vk"),
                vk_sha256=VK_PIN,
                general=general_meta,
                clearing=clearing_meta,
                general_proof_bin=str(gen_bin),
                general_proof_bin_sha256=gen_bin_sha,
                v3_vks={k: str(root / f"{k}.vk") for k in V3_PROOF_ORDER},
                v3_vk_sha256={k: V3_PROOF_SPECS[k]["vk_pin"] for k in V3_PROOF_ORDER},
            )

            validated, espresso_record = reconstruct(config, stmt, raw_unsigned, tip_height, tl.call)
            assert validated["mempoolStandard"] is True
            votes = oracle_votes(oracle, validated, SIGNET_GENESIS)

            headers_80 = [
                bytes.fromhex(node.rpc.call("getblockheader", node.rpc.call("getblockhash", h), False))
                for h in range(dep_height, tip_height + 1)
            ]
            dep_hdr_info = node.rpc.call("getblockheader", dep_block_hash, True)
            ckpt_hdr_info = node.rpc.call("getblockheader", ckpt_block_hash, True)
            dep_merkle_wire = bytes.fromhex(dep_hdr_info["merkleroot"])[::-1]
            ckpt_merkle_wire = bytes.fromhex(ckpt_hdr_info["merkleroot"])[::-1]
            dep_blk = node.rpc.call("getblock", dep_block_hash, 1)
            dep_block_txids_wire = [bytes.fromhex(t)[::-1] for t in dep_blk["tx"]]
            dep_tx_index = dep_blk["tx"].index(dep_txid)
            dep_tx_nonwit = strip_segwit(bytes.fromhex(dep_info["hex"]))

            oracle_pub128 = build_oracle_public128(
                genesis_hex=SIGNET_GENESIS,
                attestation_root_hex=stmt["attestation_root"],
                checkpoint_digest_hex=validated["checkpointDigest"],
                statement_digest_hex=validated["statementDigest"],
            )
            oracle_top_wit = build_oracle_top_witness(oracle_keys=oracle_keys_hex, attestations=votes)
            (root / "ora128.pub").write_bytes(oracle_pub128)
            (root / "ora226.wit").write_bytes(oracle_top_wit)
            ho_res = subprocess.run(
                [
                    str(gen_bin),
                    "oracle-handoff",
                    str(root / "ora128.pub"),
                    str(root / "ora226.wit"),
                    str(root / "ora_top.pub"),
                    str(root / "ora_bot.pub"),
                    str(root / "ora_bot.wit"),
                ],
                stdout=subprocess.PIPE,
                check=True,
                timeout=30,
            )
            oracle_handoff_hex = strict_json(ho_res.stdout)["handoff_digest"]

            pre_holders = [(b["account"], int(b["atoms"])) for b in issued["balances"]]
            post_holders = [(b["account"], int(b["atoms"])) for b in applied["balances"]]
            pub_records = {
                "oracle_top": (root / "ora_top.pub").read_bytes(),
                "oracle_bot": (root / "ora_bot.pub").read_bytes(),
                "chain_freshness": build_chain_freshness_public(
                    deposit_height=dep_height,
                    deposit_block_hash=dep_block_hash,
                    prev_height=prev_height,
                    prev_block_hash=prev_block_hash,
                    checkpoint_height=ckpt_height,
                    checkpoint_block_hash=ckpt_block_hash,
                    live_tip_height=tip_height,
                    live_tip_hash=tip_hash,
                    live_tip_timestamp=tip_time,
                    expiry_height=expiry_height,
                    tx_locktime=tx.locktime,
                    deposit_merkle_root_wire=dep_merkle_wire,
                    checkpoint_merkle_root_wire=ckpt_merkle_wire,
                ),
                "clearing_inclusion": build_block_inclusion_public(
                    deposit_merkle_root_wire=dep_merkle_wire,
                    checkpoint_merkle_root_wire=ckpt_merkle_wire,
                    prevouts=prevouts,
                    block_tx_batch_digest=batch_digest,
                ),
                "clearing_settlement": build_clearing_settlement_public(
                    prevouts=prevouts,
                    deposit_receipt_id_hex=dep_rid_hex,
                    prev_height=prev_height,
                    prev_block_hash=prev_block_hash,
                    pre_state_root_hex=issued["stateRoot"],
                    checkpoint_height=ckpt_height,
                    checkpoint_block_hash=ckpt_block_hash,
                    post_state_root_hex=applied["stateRoot"],
                    block_tx_batch_digest_hex=batch_digest.hex(),
                    attestation_root_hex=stmt["attestation_root"],
                    expiry_height=expiry_height,
                    checkpoint_digest_hex=validated["checkpointDigest"],
                    statement_digest_hex=validated["statementDigest"],
                    unsigned_tx=raw_unsigned,
                ),
            }
            witnesses = {
                "oracle_top": oracle_top_wit,
                "oracle_bot": (root / "ora_bot.wit").read_bytes(),
                "chain_freshness": build_chain_freshness_witness(
                    headers_80=headers_80, conf_count=prev_height - dep_height, fresh_delta=fresh_delta
                ),
                "clearing_inclusion": build_block_inclusion_witness(
                    dep_tx_nonwit=dep_tx_nonwit,
                    dep_tx_index=dep_tx_index,
                    dep_block_txids_wire=dep_block_txids_wire,
                    ckpt_txs_nonwit=ckpt_nonwit_txs,
                    slot_meta=slot_meta,
                ),
                "clearing_settlement": build_clearing_settlement_witness(
                    pre_holders=pre_holders,
                    pre_receipts=issued["receipts"],
                    pre_fee_sink=int(issued["feeSinkAtoms"]),
                    txs=rust_txs,
                    post_holders=post_holders,
                    post_receipts=applied["receipts"],
                    post_fee_sink=int(applied["feeSinkAtoms"]),
                ),
            }

            # Prove ALL 6 real Spartan-WHIR proofs on CPU (`0 MiB` VRAM)!
            print("[Phase 3] Proving all 6 pure-CPU Spartan-WHIR circuits...", file=sys.stderr, flush=True)
            t_prove = time.monotonic()
            (root / "espresso.record").write_bytes(espresso_record)
            esp_proved = whir.prove_espresso(
                record_path=root / "espresso.record",
                out_envelope_path=root / "espresso.shzw01",
                vk_out_path=root / "espresso.vk",
                profile=PROFILE,
            )
            assert esp_proved["vk_sha256"] == VK_PIN
            espresso_proof = (root / "espresso.shzw01").read_bytes()
            status, gate = whir.run_soundness_gate(vk_path=root / "espresso.vk", strict_interactive=True)
            assert status == 0 and gate["gate_passed"] is True
            status, controls = whir.run_parser_controls(root / "espresso.shzw01")
            assert status == 0 and controls["parser_negatives_rejected"] == 16
            v3_proofs, _ = prove_v3_suite(root, gen_bin, whir, pub_records, witnesses, report)
            report["whir_proving_elapsed_secs"] = round(time.monotonic() - t_prove, 2)

            # Spawn 3 independent EspressoVM signer processes!
            make_policy(root, config)
            relay = DirectMinerRelay(
                relay_ledger_path=root / "relay.json",
                transport="dry_run",
                public_broadcast_fn=lambda hx: node.rpc.call("sendrawtransaction", hx),
            )
            request = dict(
                unsigned_tx=raw_unsigned.hex(),
                statement=stmt,
                attestations=votes,
                oracle_handoff_digest=oracle_handoff_hex,
            )
            report.update(
                statement=stmt,
                general=general_meta,
                clearing=clearing_meta,
                oracle_keys=oracle_keys_hex,
                attestations=votes,
                oracle_handoff_digest=oracle_handoff_hex,
                prevouts=prevouts,
                deposit_block=dep_block_hash,
                deposit_height=dep_height,
                checkpoint_block=ckpt_block_hash,
                checkpoint_height=ckpt_height,
                live_tip_height=tip_height,
                live_tip_hash=tip_hash,
                live_tip_timestamp=tip_time,
                freshness_delta=fresh_delta,
                statement_digest=validated["statementDigest"],
                checkpoint_digest=validated["checkpointDigest"],
                unsigned_tx=raw_unsigned.hex(),
                guardians=guardians,
                whir_record_sha256=digest(espresso_record),
                verifier_sha256=verifier_pin,
                prover_sha256=digest(whir.prover_bin.read_bytes()),
                general_proof_bin_sha256=gen_bin_sha,
                prover_backend=esp_proved["backend"],
                search_tries=tries,
            )

            ctx = multiprocessing.get_context("spawn")
            for role in ROLES:
                parent_pipe, child = ctx.Pipe()
                proc = ctx.Process(target=worker_v3, args=(root / role, node.rpc, child))
                proc.start()
                child.close()
                workers.append(proc)
                pipes.append(parent_pipe)
            assert len({p.pid for p in workers}) == len(ROLES)
            for role, pipe in zip(ROLES, pipes):
                assert receive(pipe) == {"initialized": role}
            report["worker_processes"] = len(workers)
            report["clearing_session_replayed_by"] = list(ROLES)
            report["initial_journals"] = journals(root)

            # =========================================================================
            # PHASE 4: Full Technical Resiliency Controls (live rival-fork same-height
            # reorg + 47 V3 refusals + High-S malleation + crash/quarantine drills)
            # =========================================================================
            print("[Phase 4] Running live rival-fork reorg drill + V3 refusal controls...", file=sys.stderr, flush=True)
            # Live rival-fork same-height reorg drill: invalidate checkpoint block, mine 3 rival blocks
            # at the EXACT same heights, verify all 3 signers refuse fail-closed with 0 journal drift,
            # then reconsiderblock back to the canonical chain!
            before_reorg_j = journals(root)
            node.rpc.call("invalidateblock", ckpt_block_hash)
            rival_hashes = _mine_nonwallet_blocks(node, 3)
            assert node.height() == tip_height and node.best_block_hash() != tip_hash
            reorg_replies, _ = attempt_v3(pipes, request, espresso_proof, v3_proofs)
            assert all(r["releases"] == 0 and "refused" in r for r in reorg_replies), reorg_replies
            assert journals(root) == before_reorg_j
            node.rpc.call("invalidateblock", rival_hashes[0])
            node.rpc.call("reconsiderblock", ckpt_block_hash)
            if node.height() > tip_height:
                node.rpc.call("invalidateblock", node.rpc.call("getblockhash", tip_height + 1))
            assert node.height() == tip_height and node.best_block_hash() == tip_hash, (
                node.height(),
                tip_height,
                node.best_block_hash(),
                tip_hash,
            )
            report["resiliency_drills"]["live_rival_fork_same_height_reorg_refused"] = {
                "rival_tip_hash": rival_hashes[-1],
                "refusals": dict(zip(ROLES, [r["refused"] for r in reorg_replies])),
                "journals_unchanged": True,
                "canonical_tip_restored": True,
            }

            negative_controls_v3(
                root, pipes, node, request, espresso_proof, v3_proofs, oracle, config, tl, whir, report, tip_hash
            )
            assert journals(root) == report["initial_journals"]

            # =========================================================================
            # PHASE 5: Positive 3-Signer Release, High-S Core Rejection Drill, Standard
            # Mempool Broadcast (`-acceptnonstdtxn=0`), Confirmation & Post-Spend Replay
            # =========================================================================
            print("[Phase 5] Executing positive 3-signer EspressoVM release & mempool broadcast...", file=sys.stderr, flush=True)
            replies, approvals = attempt_v3(pipes, request, espresso_proof, v3_proofs)
            assert all(r["releases"] == 1 for r in replies), [r.get("refused") for r in replies]
            report["signers"] = {
                role: {**a, "releases": r["releases"]} for role, a, r in zip(ROLES, approvals, replies)
            }
            signed = bytes.fromhex(replies[2]["signed_tx"])
            final = bitcoin.parse_tx(signed)
            assert final.serialize(False) == raw_unsigned and final.txid() == tx.txid()
            verify_guardians(config, final, final.inputs[1].witness[1:3])
            assert final.inputs[1].witness[-1] == guard_script
            report["guardian_signatures"] = [r["signature"] for r in replies[:2]]
            report["signed_journals"] = journals(root)

            # High-S guardian signature malleation drill against live Bitcoin Core `testmempoolaccept`!
            mal_tx = bitcoin.parse_tx(signed)
            mal_tx.inputs[1].witness[1] = _malleate_high_s(mal_tx.inputs[1].witness[1])
            mal_verdict = node.rpc.call("testmempoolaccept", [mal_tx.serialize(True).hex()])[0]
            assert mal_verdict["allowed"] is False, mal_verdict
            report["resiliency_drills"]["bip62_high_s_core_mempool_rejected"] = {
                "allowed": False,
                "reject_reason": mal_verdict.get("reject-reason", ""),
            }

            # Isolated journal/OTS crash & reorg-quarantine drills
            report["resiliency_drills"].update(
                _run_journal_and_ots_resiliency_drills(
                    root,
                    w1.vault_id,
                    digest(w1.witness_script),
                    signed,
                    approvals[0]["fingerprint"],
                    approvals[2]["policy_sha256"],
                )
            )

            # Live post-sign exact replay refusal across all 3 signers
            retry, _ = attempt_v3(pipes, request, espresso_proof, v3_proofs)
            assert all(r == {"refused": "already reserved", "releases": 0} for r in retry)
            assert journals(root) == report["signed_journals"]
            report["replay_refused_unchanged"] = True

            # Standard-relay mempool broadcast (`-acceptnonstdtxn=0`) & mining!
            verdict = node.rpc.call("testmempoolaccept", [signed.hex()])[0]
            assert verdict["allowed"] is True, verdict
            sent_txid = node.rpc.call("sendrawtransaction", signed.hex())
            assert sent_txid == tx.txid()
            assert sent_txid in node.rpc.call("getrawmempool")
            relay.ots_ledger.record_relay_submission(
                vault_id=w1.vault_id,
                outpoint=f"{dep_txid}:{prevouts[0]['vout']}",
                txid=tx.txid(),
                relay_channel="isolated-standard-mempool",
                raw_tx_sha256=digest(signed),
            )
            spend_block = node.mine_blocks(1)[0]
            final_chain_height = node.height()
            final_chain_tip = node.best_block_hash()
            assert tx.txid() not in node.rpc.call("getrawmempool")
            mined = node.rpc.call("getrawtransaction", tx.txid(), True, spend_block)
            assert mined["hex"] == signed.hex() and mined["confirmations"] == 1
            assert all(node.rpc.call("gettxout", dep_txid, p["vout"]) is None for p in prevouts)
            for i, (sats, spk) in enumerate(tx.outputs):
                coin = node.rpc.call("gettxout", tx.txid(), i)
                if i == 1:
                    assert coin is None and round(mined["vout"][i]["value"] * 1e8) == 0
                    continue
                assert coin["scriptPubKey"]["hex"] == spk.hex() and round(coin["value"] * 1e8) == sats

            # Confirm exact mined bytes in all 3 Espresso SQLite journals
            report["journal_events"] = {}
            for role, approval in zip(ROLES, approvals):
                ledger = DurableSQLiteLedger(root / role / "espresso.sqlite")
                ledger.confirm_exact_bytes(w1.vault_id, signed, approval["fingerprint"])
                ledger.close()
                db = sqlite3.connect((root / role / "espresso.sqlite").as_uri() + "?mode=ro&immutable=1", uri=True)
                try:
                    events = db.execute(
                        "SELECT event_type, fingerprint, detail FROM events WHERE domain_id=? ORDER BY seq",
                        (w1.vault_id,),
                    ).fetchall()
                    assert events == [
                        ("register", None, approval["policy_sha256"]),
                        ("reserve", approval["fingerprint"], "sticky"),
                        ("confirm", approval["fingerprint"], digest(signed)),
                    ]
                    report["journal_events"][role] = events
                finally:
                    db.close()

            report["settlement"] = dict(
                txid=tx.txid(),
                wtxid=mined["hash"],
                block=spend_block,
                height=final_chain_height,
                signed_sha256=digest(signed),
                mempool_accepted=True,
                mempool_vsize=verdict["vsize"],
                mempool_fee_sats=round(verdict["fees"]["base"] * 1e8),
                mining_method="mempool_generatetoaddress",
                mined_exact_bytes=True,
                confirmed_journals=journals(root),
                vsize=mined["vsize"],
                outputs_verified_sats=[n for n, _ in tx.outputs],
                winner_paid_sats=paid_sats,
                protocol_fee_sink_atoms=20_000,
                remaining_supply_atoms=395_000,
                residual_vault_backing_sats=residual_sats,
            )

            bundle_obj = {
                "schema": "tl-whir-testnet-1000block-offline-bundle",
                "public_hex": {k: pub_records[k].hex() for k in V3_PROOF_ORDER},
                "witness_hex": {k: witnesses[k].hex() for k in V3_PROOF_ORDER},
            }
            BUNDLE_PATH.write_text(json.dumps(bundle_obj, indent=2) + "\n", encoding="utf-8")
        finally:
            for pipe in pipes:
                try:
                    pipe.send_bytes(b"")
                except (EOFError, BrokenPipeError):
                    pass
                pipe.close()
            for proc in workers:
                proc.join(10)
                if proc.is_alive():
                    proc.terminate()
                    proc.join()
            tl.close()
            node.stop()

    # =========================================================================
    # PHASE 6: Wallet-Disabled `verifychain 4 0` across all 1,100+ blocks &
    # Optional UTXO-Ref V3 JS Cross-Verification!
    # =========================================================================
    print(
        f"[Phase 6] Running wallet-disabled Bitcoin Core verifychain 4 0 across {final_chain_height} blocks...",
        file=sys.stderr,
        flush=True,
    )
    chain_ver = _verify_wallet_disabled_chain(
        node.datadir, final_chain_height, final_chain_tip, report["settlement"]["txid"]
    )
    report["wallet_disabled_chain_verification"] = chain_ver
    report["status"] = "PASS"
    report["total_e2e_elapsed_secs"] = round(time.monotonic() - t_start, 2)

    REPORT_PATH.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    if utxoref_dir is not None:
        verifier_js = (utxoref_dir / "bitvm3" / "utxo_referee" / "utxoref_v2_whir_verifier.js").resolve(strict=True)
        node_code = (
            "const fs=require('fs');"
            f"const v=require({json.dumps(str(verifier_js))});"
            f"const rep=JSON.parse(fs.readFileSync({json.dumps(str(REPORT_PATH))},'utf8'));"
            f"const bun=JSON.parse(fs.readFileSync({json.dumps(str(BUNDLE_PATH))},'utf8'));"
            "const res=v.verifyWhirClearingReportV3(rep,bun,rep.wallet_disabled_chain_verification,null);"
            "console.log(JSON.stringify(res));"
            "if(!res.ok) process.exit(1);"
        )
        cross = subprocess.run(["node", "-e", node_code], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=True)
        cross_json = json.loads(cross.stdout.strip())
        assert cross_json["ok"] is True and cross_json["linkageChecksPassed"] == 12
        report["utxoref_v3_cross_verification"] = cross_json
        REPORT_PATH.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        print(f"[Phase 6] UTXO-Ref V3 JS cross-verification PASS: {cross_json}", file=sys.stderr, flush=True)

    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--signet-dir", type=Path, required=True, help="Disposable dir for isolated 1,000+ block Signet chain")
    parser.add_argument("--oracle-blocks", type=int, default=1000, help="Number of random-walk oracle & Signet PoW blocks (default 1000)")
    parser.add_argument("--utxoref-dir", type=Path, default=None, help="Optional UTXO-Ref checkout for V3 JS cross-verification")
    parser.add_argument("--resume-datadir", type=Path, default=None, help="Optional already-mined 1,110-block Signet datadir to verify and continue")
    args = parser.parse_args()
    out = run_1000block_e2e(
        args.signet_dir,
        oracle_blocks=args.oracle_blocks,
        utxoref_dir=args.utxoref_dir,
        resume_datadir=args.resume_datadir,
    )
    print(json.dumps({"status": out["status"], "height": out["settlement"]["height"], "txid": out["settlement"]["txid"]}, indent=2))
