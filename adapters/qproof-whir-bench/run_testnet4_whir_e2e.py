"""TL-QPROOF-WHIR-03 — Genuine Bitcoin Testnet4 End-to-End WHIR-Gated Channel Consensus
Demonstration & Two-Node Independent Public-Chain Replay Harness.

Operates in TWO strictly separated phases to enforce explicit human approval before
any public-chain broadcast:

  Phase 1 (`--prepare-only`, ZERO broadcast):
    - Reads synced local Bitcoin Core v31.1.0 Testnet4 full node (`--datadir` / `$BITCOIN_TESTNET4_DATADIR`).
    - Selects authorized test-only UTXO from wallet `lt-dlc-batcher`.
    - Constructs 5 standard BIP-141/BIP-341 Testnet4 transactions:
        1. `funding_split`: splits test-only UTXO into Alice & Bob P2WPKH + change back to `lt-dlc-batcher`
        2. `commit_a`: Type-4 Commit (100,000,000 atoms Property 1) into Taproot `C_0` (`tb1p...`)
        3. `commit_b`: Type-4 Commit (100,000,000 atoms Property 1) into Taproot `C_0` (`tb1p...`)
        4. `rollover_1`: Type-37 Channel Rollover (`C_0 -> C_1`, seq=1, +250k/-251k/fee 1k, `qptap1:` hook)
        5. `rollover_2`: Type-37 Channel Rollover (`C_1 -> C_2`, seq=2, -120k/+119k/fee 1k, `qptap1:` hook)
    - Generates TWO actual Spartan-WHIR SPARK proofs (`tl/qproof-channel-transition-whir/v1`,
      `r1_f6_4_p16`, pure-CPU) bound to official Testnet4 genesis hash
      `00000000da84f2bafbbc53dee25a72ae507ff4914b867c565be350b0da8bf043`.
    - Validates all 5 transactions against the live Testnet4 node's mempool via
      `testmempoolaccept` (ZERO broadcast!) and runs a local dry-run verification through
      `tradelayer-pqsb-rollover`.
    - Writes a staging bundle for explicit human review.

  Phase 2 (`--broadcast-approved`, ONLY after explicit human approval of the prepared txs):
    - Broadcasts Phase A (`funding_split`, `commit_a`, `commit_b`) to public Testnet4 and
      waits for on-chain block confirmation (ensuring deterministic commit ordering before rollovers).
    - Broadcasts Phase B (`rollover_1`, `rollover_2`) to public Testnet4 and waits for on-chain
      block confirmation, recording exact block heights, block hashes, and Bitcoin confirmation
      latencies (kept strictly separate from TradeLayer computation).
    - Launches TWO independent isolated TradeLayer nodes (`Node A` and `Node B`, each with its
      own `tradelayer-pqsb-rollover` and `tl-whir-channel serve-verifier` process) that fetch
      every raw transaction and block header directly from public Testnet4 RPC, independently
      verify every Spartan-WHIR + LMS + QPVM-TAP-01 proof, and assert bit-for-bit agreement on
      `finalizedStateRoot`, `priorStateCommitment`, `resultingStateCommitment`,
      `authTransitionCommitment`, and exact accounting balances.
    - Writes scrubbed receipt `fixtures/tl_qproof_whir_03_testnet4_receipt.json`.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import platform
import shutil
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

WHIR_BENCH_DIR = Path(__file__).resolve().parent
ROOT = WHIR_BENCH_DIR.parents[1]
CHANNEL_BENCH_DIR = ROOT / "adapters" / "qproof-channel-bench"
VERIFIER_BENCH_DIR = ROOT / "adapters" / "qproof-verifier-bench"
for _p in (str(CHANNEL_BENCH_DIR), str(VERIFIER_BENCH_DIR), str(WHIR_BENCH_DIR)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

from run_optimistic_finality_benchmark import (  # noqa: E402
    ARM_STR,
    EXPIRY_WINDOW_BLOCKS,
    LMS_WORKER,
    TL_BIN,
    compute_provisional_hook_digest,
    format_qproof_hook,
    init_lms_pair,
    last_char_side,
    prove_lms_pair,
)
from run_qproof_channel_benchmark import (  # noqa: E402
    INITIAL_BALANCE_ATOMS,
    NODE_BIN,
    PROPERTY_ID,
    JsonLineProcess,
    compute_transition_digest,
    encode_commit_op_return,
    encode_rollover_op_return,
)
from taproot_crypto import (  # noqa: E402
    bech32_encode,
    compress_pubkey,
    compute_qproof_shadow_authority_id,
    hash160,
    make_taproot_qproof_channel,
    op_return_script,
    point_mul,
    sha256,
    sign_2of2_p2tr_keypath_rollover,
    sign_p2wpkh_tx,
)
from whir_wire import (  # noqa: E402
    BITCOIN_TESTNET4_GENESIS_HEX,
    WHIR_CHANNEL_PROFILE,
    WHIR_CHANNEL_RELATION_ID,
    WHIR_CHANNEL_VERIFIER_VERSION,
    WhirProverClient,
    compute_whir_auth_policy_hash,
    compute_whir_auth_transition_commitment,
    compute_whir_domain_root,
    compute_whir_lms_pubkeys_hash,
    compute_whir_state_commitment,
    encode_whir_taproot_proof_envelope,
    resolve_whir_channel_bin,
)

_TMP_WORK = Path(tempfile.gettempdir()) / "tl-qproof-whir-03-testnet4"
DEFAULT_TESTNET4_DATADIR = Path(
    os.environ.get("BITCOIN_TESTNET4_DATADIR", str(Path.home() / ".bitcoin"))
)
DEFAULT_WALLET = os.environ.get("BITCOIN_TESTNET4_WALLET", "lt-dlc-batcher")
DEFAULT_STAGING_BUNDLE = Path(
    os.environ.get("TL_WHIR_TESTNET4_BUNDLE", str(_TMP_WORK / "testnet4_prepared_bundle.json"))
)
DEFAULT_VK_PATH = Path(
    os.environ.get("TL_WHIR_TESTNET4_VK", str(_TMP_WORK / "tl_qproof_channel_testnet4.vk.bin"))
)
DEFAULT_KEY_CACHE = Path(
    os.environ.get("TL_WHIR_KEY_CACHE", str(_TMP_WORK / "whir_key_cache"))
)
TESTNET4_RECEIPT_PATH = ROOT / "fixtures" / "tl_qproof_whir_03_testnet4_receipt.json"

TESTNET4_DELTAS = [
    (250_000, -251_000, 1_000),   # seq 1: A=100,250,000  B=99,749,000  fee_sink=1,000
    (-120_000, 119_000, 1_000),   # seq 2: A=100,130,000  B=99,868,000  fee_sink=2,000
]

# Conservative Testnet4 fee budget (all standard >= 2.5 sat/vB)
ALICE_FUND_SATS = 6_000
BOB_FUND_SATS = 2_500
SPLIT_FEE_SATS = 400
COMMIT_FEE_SATS = 500
ROLLOVER_FEE_SATS = 600


class Testnet4Rpc:
    """Minimal cookie-authenticated Bitcoin Core JSON-RPC client for local Testnet4 node."""

    def __init__(self, datadir: Path, port: int = 48332, wallet: Optional[str] = None) -> None:
        cookie_path = datadir / "testnet4" / ".cookie"
        if not cookie_path.is_file():
            raise FileNotFoundError(f"Testnet4 RPC cookie not found: {cookie_path}")
        cookie = cookie_path.read_text(encoding="utf-8").strip()
        auth = base64.b64encode(cookie.encode("utf-8")).decode("ascii")
        self.headers = {
            "Authorization": f"Basic {auth}",
            "Content-Type": "application/json",
        }
        self.url = f"http://127.0.0.1:{port}/"
        if wallet:
            self.url = f"http://127.0.0.1:{port}/wallet/{wallet}"
        self._id = 0

    def call(self, method: str, *params: Any) -> Any:
        self._id += 1
        payload = json.dumps(
            {"jsonrpc": "1.0", "id": self._id, "method": method, "params": list(params)}
        ).encode("utf-8")
        req = urllib.request.Request(self.url, data=payload, headers=self.headers, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=60) as resp:
                data = json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as e:
            body = e.read().decode("utf-8", errors="replace")
            raise RuntimeError(f"Testnet4 RPC {method} HTTP {e.code}: {body}") from e
        if data.get("error"):
            raise RuntimeError(f"Testnet4 RPC {method} error: {data['error']}")
        return data["result"]


def derive_p2wpkh_testnet(priv: int) -> Tuple[bytes, str]:
    pub = compress_pubkey(point_mul(priv))  # type: ignore[arg-type]
    h160 = hash160(pub)
    spk = b"\x00\x14" + h160
    addr = bech32_encode("tb", 0, h160)
    return spk, addr


def pick_ab_privkeys() -> Tuple[int, bytes, str, int, bytes, str]:
    """Deterministic test-only P2WPKH keys with last_char_side(A)=='A' and last_char_side(B)=='B'."""
    priv_a = spk_a = addr_a = None
    priv_b = spk_b = addr_b = None
    for i in range(1, 500):
        k = int.from_bytes(sha256(f"TL-QPROOF-WHIR-03/testnet4/key/{i}".encode()), "big") % (
            0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141 - 1
        ) + 1
        spk, addr = derive_p2wpkh_testnet(k)
        side = last_char_side(addr)
        if side == "A" and priv_a is None:
            priv_a, spk_a, addr_a = k, spk, addr
        elif side == "B" and priv_b is None:
            priv_b, spk_b, addr_b = k, spk, addr
        if priv_a is not None and priv_b is not None:
            break
    assert priv_a is not None and spk_a is not None and addr_a is not None
    assert priv_b is not None and spk_b is not None and addr_b is not None
    return priv_a, spk_a, addr_a, priv_b, spk_b, addr_b


def derive_testnet4_taproot_channel(
    *,
    epoch_idx: int,
    network_id: bytes,
    shadow_auth_id: bytes,
    policy_id: bytes,
) -> Dict[str, Any]:
    ka = int.from_bytes(sha256(f"TL-QPROOF-WHIR-03/t4/chA/{epoch_idx}".encode()), "big")
    kb = int.from_bytes(sha256(f"TL-QPROOF-WHIR-03/t4/chB/{epoch_idx}".encode()), "big")
    nonce = sha256(f"TL-QPROOF-WHIR-03/testnet4/epoch/{epoch_idx}".encode("ascii"))
    return make_taproot_qproof_channel(
        ka,
        kb,
        network_id=network_id,
        contract_nonce=nonce,
        shadow_authority_id=shadow_auth_id,
        policy_id=policy_id,
        backend_id=1,
        hrp="tb",
    )


def prepare_testnet4_bundle(
    *,
    datadir: Path,
    wallet_name: str,
    bundle_out: Path,
    vk_path: Path,
    key_cache: Path,
) -> Dict[str, Any]:
    """Phase 1 (ZERO BROADCAST): builds, signs, proves (real Spartan-WHIR), and dry-runs
    all 5 Testnet4 transactions via `testmempoolaccept` and local TradeLayer verification."""
    if not TL_BIN.is_file():
        raise FileNotFoundError(f"TradeLayer binary not found: {TL_BIN}")
    whir_bin = resolve_whir_channel_bin()

    rpc_base = Testnet4Rpc(datadir)
    chain_info = rpc_base.call("getblockchaininfo")
    net_info = rpc_base.call("getnetworkinfo")
    assert chain_info["chain"] == "testnet4", chain_info
    assert chain_info["initialblockdownload"] is False, chain_info
    genesis_hash = rpc_base.call("getblockhash", 0)
    assert genesis_hash == BITCOIN_TESTNET4_GENESIS_HEX, (genesis_hash, BITCOIN_TESTNET4_GENESIS_HEX)

    # Ensure wallet is loaded
    loaded = rpc_base.call("listwallets")
    if wallet_name not in loaded:
        rpc_base.call("loadwallet", wallet_name)
    rpc_w = Testnet4Rpc(datadir, wallet=wallet_name)

    unspent = rpc_w.call("listunspent", 1)
    # Pick largest spendable confirmed UTXO with >= 20,000 sats
    candidates = [u for u in unspent if u.get("spendable") and int(round(u["amount"] * 1e8)) >= 20_000]
    if not candidates:
        raise RuntimeError(f"No confirmed spendable UTXO >= 20,000 sats in wallet {wallet_name}")
    src = max(candidates, key=lambda u: int(round(u["amount"] * 1e8)))
    src_txid = src["txid"]
    src_vout = int(src["vout"])
    src_sats = int(round(src["amount"] * 1e8))
    src_addr = src["address"]
    src_confs = int(src["confirmations"])

    change_addr = rpc_w.call("getrawchangeaddress", "bech32")
    change_sats = src_sats - ALICE_FUND_SATS - BOB_FUND_SATS - SPLIT_FEE_SATS
    assert change_sats > 1_000

    priv_a, spk_a, addr_a, priv_b, spk_b, addr_b = pick_ab_privkeys()
    assert last_char_side(addr_a) == "A" and last_char_side(addr_b) == "B"

    # Build & sign Tx 1 (funding_split) using wallet keys (NO broadcast!)
    raw_split_unsigned = rpc_w.call(
        "createrawtransaction",
        [{"txid": src_txid, "vout": src_vout}],
        [
            {addr_a: round(ALICE_FUND_SATS / 1e8, 8)},
            {addr_b: round(BOB_FUND_SATS / 1e8, 8)},
            {change_addr: round(change_sats / 1e8, 8)},
        ],
    )
    signed_split = rpc_w.call("signrawtransactionwithwallet", raw_split_unsigned)
    assert signed_split["complete"] is True, signed_split
    split_hex = signed_split["hex"]
    split_decoded = rpc_base.call("decoderawtransaction", split_hex)
    split_txid = split_decoded["txid"]
    split_vsize = int(split_decoded["vsize"])

    # Initialize LMS tree pair and Spartan-WHIR prover
    lms_worker = JsonLineProcess([NODE_BIN, str(LMS_WORKER)])
    key_cache.mkdir(parents=True, exist_ok=True)
    vk_path.parent.mkdir(parents=True, exist_ok=True)
    whir_prover = WhirProverClient(
        binary=whir_bin,
        vk_out=vk_path,
        key_cache=key_cache,
        profile=WHIR_CHANNEL_PROFILE,
    )
    try:
        tree_a, tree_b, lms_pub_a, lms_pub_b, lms_keygen_ms = init_lms_pair(
            lms_worker, "tl_qproof_whir_03_testnet4_e2e"
        )
        policy_id = sha256(b"TL-QPROOF-WHIR-03/testnet4/policy/v1")
        anchor = sha256(b"TL-QPROOF-WHIR-03/testnet4/anchor/v1")
        genesis_bytes = bytes.fromhex(genesis_hash)
        shadow_auth_id = compute_qproof_shadow_authority_id(lms_pub_a, lms_pub_b, addr_a, addr_b)
        auth_policy_hash = compute_whir_auth_policy_hash(addr_a, addr_b, policy_id)
        lms_pubkeys_hash = compute_whir_lms_pubkeys_hash(lms_pub_a, lms_pub_b)
        domain_root = compute_whir_domain_root(genesis_bytes, auth_policy_hash, lms_pubkeys_hash)

        c0 = derive_testnet4_taproot_channel(
            epoch_idx=0, network_id=genesis_bytes, shadow_auth_id=shadow_auth_id, policy_id=policy_id
        )
        c1 = derive_testnet4_taproot_channel(
            epoch_idx=1, network_id=genesis_bytes, shadow_auth_id=shadow_auth_id, policy_id=policy_id
        )
        c2 = derive_testnet4_taproot_channel(
            epoch_idx=2, network_id=genesis_bytes, shadow_auth_id=shadow_auth_id, policy_id=policy_id
        )

        # Tx 2 (commit_a): Alice commits 100M atoms Property 1 to C_0
        c0_a_sats = ALICE_FUND_SATS - COMMIT_FEE_SATS  # 5,500 sats
        commit_a_opret = encode_commit_op_return(PROPERTY_ID, INITIAL_BALANCE_ATOMS)
        commit_a_tx = sign_p2wpkh_tx(
            in_txid=split_txid,
            in_vout=0,
            in_sats=ALICE_FUND_SATS,
            privkey=priv_a,
            outputs=[
                (c0_a_sats, c0["script_pubkey"]),
                (0, op_return_script(commit_a_opret)),
            ],
        )
        commit_a_hex = commit_a_tx.serialize().hex()
        commit_a_txid = commit_a_tx.txid()

        # Tx 3 (commit_b): Bob commits 100M atoms Property 1 to C_0
        c0_b_sats = BOB_FUND_SATS - COMMIT_FEE_SATS  # 2,000 sats
        commit_b_opret = encode_commit_op_return(PROPERTY_ID, INITIAL_BALANCE_ATOMS)
        commit_b_tx = sign_p2wpkh_tx(
            in_txid=split_txid,
            in_vout=1,
            in_sats=BOB_FUND_SATS,
            privkey=priv_b,
            outputs=[
                (c0_b_sats, c0["script_pubkey"]),
                (0, op_return_script(commit_b_opret)),
            ],
        )
        commit_b_hex = commit_b_tx.serialize().hex()
        commit_b_txid = commit_b_tx.txid()

        # Tx 4 (rollover_1: C_0 -> C_1) and Tx 5 (rollover_2: C_1 -> C_2) + REAL Spartan-WHIR proofs!
        channels = [c0, c1, c2]
        curr_txid = commit_a_txid
        curr_sats = c0_a_sats
        bal_a = INITIAL_BALANCE_ATOMS
        bal_b = INITIAL_BALANCE_ATOMS
        fee_total = 0
        rollovers: List[Dict[str, Any]] = []

        for seq, (da, db, fee) in enumerate(TESTNET4_DELTAS, start=1):
            slot = seq - 1
            seq_before = seq - 1
            prev_ch = channels[seq - 1]
            next_ch = channels[seq]
            next_sats = curr_sats - ROLLOVER_FEE_SATS
            bal_a_after = bal_a + da
            bal_b_after = bal_b + db
            fee_after = fee_total + fee

            td = compute_transition_digest(
                network="testnet4",
                arm_str=ARM_STR,
                prev_txid_display=curr_txid,
                prev_vout=0,
                prev_channel_spk=prev_ch["script_pubkey"],
                next_channel_spk=next_ch["script_pubkey"],
                rollover_seq=seq,
                property_id=PROPERTY_ID,
                balance_a_before=bal_a,
                balance_b_before=bal_b,
                delta_a=da,
                delta_b=db,
                fee_sink=fee,
                balance_a_after=bal_a_after,
                balance_b_after=bal_b_after,
                withdraw_authority_a=addr_a,
                withdraw_authority_b=addr_b,
                lms_pubkey_a=lms_pub_a,
                lms_pubkey_b=lms_pub_b,
                tap_manifest_next_commitment=next_ch["manifest_commitment"],
            )
            hook_digest = compute_provisional_hook_digest(td, next_ch["manifest_commitment"])
            hook_str = format_qproof_hook(hook_digest)
            opret = encode_rollover_op_return(seq, PROPERTY_ID, da, db, fee, hook=hook_str)

            t_cs0 = time.perf_counter_ns()
            r_tx = sign_2of2_p2tr_keypath_rollover(
                in_txid=curr_txid,
                in_vout=0,
                in_sats=curr_sats,
                channel=prev_ch,
                outputs=[
                    (next_sats, next_ch["script_pubkey"]),
                    (0, op_return_script(opret)),
                ],
                nonce_salt=f"tl_qproof_whir_03_testnet4_seq{seq}".encode(),
            )
            r_hex = r_tx.serialize().hex()
            r_txid = r_tx.txid()
            cosign_ms = (time.perf_counter_ns() - t_cs0) / 1e6

            sig_a, sig_b, lms_node_ms, lms_ipc_ms = prove_lms_pair(
                lms_worker, tree_a, tree_b, slot, td, f"t4_seq{seq}"
            )
            shzw01, whir_resp, whir_wall_ms = whir_prover.prove(
                chain_genesis_hash=genesis_bytes,
                auth_policy_hash=auth_policy_hash,
                lms_pubkeys_hash=lms_pubkeys_hash,
                prev_spk=prev_ch["script_pubkey"],
                next_spk=next_ch["script_pubkey"],
                bal_a_before=bal_a,
                bal_b_before=bal_b,
                fee_sink_before=fee_total,
                seq_before=seq_before,
                bal_a_after=bal_a_after,
                bal_b_after=bal_b_after,
                fee_sink_after=fee_after,
                seq_after=seq,
                fee_atoms=fee,
                qproof_transition_digest=td,
                lms_slot_a=slot,
                lms_slot_b=slot,
            )
            proof_env = encode_whir_taproot_proof_envelope(sig_a, sig_b, prev_ch, next_ch, shzw01)

            prior_c = compute_whir_state_commitment(
                domain_root, sha256(prev_ch["script_pubkey"]), bal_a, bal_b, fee_total, seq_before
            )
            next_c = compute_whir_state_commitment(
                domain_root, sha256(next_ch["script_pubkey"]), bal_a_after, bal_b_after, fee_after, seq
            )
            auth_c = compute_whir_auth_transition_commitment(prior_c, next_c, td, slot, slot)
            assert whir_resp["prior_state_commitment"] == prior_c.hex()
            assert whir_resp["resulting_state_commitment"] == next_c.hex()
            assert whir_resp["auth_transition_commitment"] == auth_c.hex()

            rollovers.append(
                {
                    "seq": seq,
                    "slot": slot,
                    "txid": r_txid,
                    "raw_tx_hex": r_hex,
                    "from_channel": prev_ch["address"],
                    "to_channel": next_ch["address"],
                    "parent_txid": curr_txid,
                    "parent_vout": 0,
                    "parent_satoshis": curr_sats,
                    "parent_script_hex": prev_ch["script_pubkey"].hex(),
                    "next_satoshis": next_sats,
                    "fee_sats": ROLLOVER_FEE_SATS,
                    "op_return_ascii": opret.decode("ascii"),
                    "delta_a_atoms": da,
                    "delta_b_atoms": db,
                    "fee_sink_atoms": fee,
                    "balance_a_after": bal_a_after,
                    "balance_b_after": bal_b_after,
                    "fee_sink_after": fee_after,
                    "tap_manifest_next_commitment_hex": next_ch["manifest_commitment"].hex(),
                    "transition_digest_hex": td.hex(),
                    "hook_digest_hex": hook_digest.hex(),
                    "prior_state_commitment": prior_c.hex(),
                    "resulting_state_commitment": next_c.hex(),
                    "auth_transition_commitment": auth_c.hex(),
                    "whir_statement_sha256": whir_resp["statement_sha256"],
                    "whir_envelope_sha256": whir_resp["envelope_sha256"],
                    "whir_proof_bytes": int(whir_resp["proof_bytes"]),
                    "whir_shzw01_bytes": len(shzw01),
                    "total_proof_envelope_bytes": len(proof_env),
                    "prove_metrics": {
                        "cosign_ms": round(cosign_ms, 3),
                        "lms_prove_ms": round(lms_ipc_ms, 3),
                        "whir_synth_ms": round(whir_resp["synth_us"] / 1000.0, 3),
                        "whir_prove_ms": round(whir_resp["prove_us"] / 1000.0, 3),
                        "whir_prove_wall_ms": round(whir_wall_ms, 3),
                    },
                    "proof_envelope_hex": proof_env.hex(),
                }
            )
            curr_txid = r_txid
            curr_sats = next_sats
            bal_a = bal_a_after
            bal_b = bal_b_after
            fee_total = fee_after

        # Live Bitcoin Core 31.1 Testnet4 ZERO-BROADCAST package dry-run (`testmempoolaccept`)!
        pkg_hexes = [split_hex, commit_a_hex, commit_b_hex, rollovers[0]["raw_tx_hex"], rollovers[1]["raw_tx_hex"]]
        tma = rpc_base.call("testmempoolaccept", pkg_hexes)
        all_allowed = all(entry.get("allowed") is True for entry in tma)
        if not all_allowed:
            raise RuntimeError(f"Testnet4 testmempoolaccept dry-run failed: {tma}")

        # Dry-run verify inside local TradeLayer-Rust (simulated tip height/hash ONLY for pre-broadcast sanity check!)
        tip_h = int(chain_info["blocks"])
        tip_hash = chain_info["bestblockhash"]
        tl = JsonLineProcess([str(TL_BIN)])
        try:
            assert tl.call(
                {
                    "cmd": "opt_init",
                    "network": "testnet4",
                    "genesis_hash": genesis_hash,
                    "anchor": anchor.hex(),
                    "require_actual_verification": True,
                }
            )["ok"]
            assert tl.call(
                {
                    "cmd": "opt_configure_whir_verifier",
                    "binary_path": str(whir_bin),
                    "vk_path": str(vk_path),
                    "expected_vk_sha256": whir_prover.vk_sha256,
                }
            )["ok"]
            reg = tl.call(
                {
                    "cmd": "opt_register_whir_program",
                    "height": 2,
                    "arm": ARM_STR,
                    "chain_genesis_hash_hex": genesis_hash,
                    "whir_vk_sha256_hex": whir_prover.vk_sha256,
                    "lms_pubkey_a_hex": lms_pub_a.hex(),
                    "lms_pubkey_b_hex": lms_pub_b.hex(),
                    "shadow_authority_id_hex": shadow_auth_id.hex(),
                    "policy_id_hex": policy_id.hex(),
                    "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                    "max_verify_ms": "500",
                }
            )
            assert reg["ok"], reg
            pid = reg["programId"]
            for acct in (addr_a, addr_b):
                assert tl.call({"cmd": "opt_credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})["ok"]
            assert tl.call({"cmd": "opt_apply_commit", "block_height": tip_h + 1, "raw_tx_hex": commit_a_hex, "parent_satoshis": ALICE_FUND_SATS, "parent_script_hex": spk_a.hex()})["ok"]
            assert tl.call({"cmd": "opt_apply_commit", "block_height": tip_h + 1, "raw_tx_hex": commit_b_hex, "parent_satoshis": BOB_FUND_SATS, "parent_script_hex": spk_b.hex()})["ok"]
            for r in rollovers:
                ack = tl.call(
                    {
                        "cmd": "opt_submit_provisional",
                        "block_height": tip_h + 2,
                        "block_hash": tip_hash,
                        "raw_tx_hex": r["raw_tx_hex"],
                        "parent_satoshis": r["parent_satoshis"],
                        "parent_script_hex": r["parent_script_hex"],
                        "program_id_hex": pid,
                        "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                        "expiry_height": tip_h + 2 + EXPIRY_WINDOW_BLOCKS,
                        "property_id": PROPERTY_ID,
                        "tap_manifest_next_commitment_hex": r["tap_manifest_next_commitment_hex"],
                    }
                )
                assert ack["ok"] and ack["priorStateCommitment"] == r["prior_state_commitment"], ack
                assert ack["resultingStateCommitment"] == r["resulting_state_commitment"], ack
                fin = tl.call(
                    {
                        "cmd": "opt_finalize_with_proof",
                        "transition_txid": r["txid"],
                        "proof_txid": sha256(f"t4_dryrun_proof:{r['txid']}".encode()).hex(),
                        "actor": addr_a,
                        "current_height": tip_h + 2,
                        "block_hash": tip_hash,
                        "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                        "transition_digest_hex": r["transition_digest_hex"],
                        "hook_digest_hex": r["hook_digest_hex"],
                        "proof_envelope_hex": r["proof_envelope_hex"],
                        "verifier_mode": "registry_dispatcher",
                    }
                )
                assert fin["ok"] and fin["status"] == "Finalized", fin
                assert fin["authTransitionCommitment"] == r["auth_transition_commitment"]
            dry_ch = tl.call({"cmd": "opt_channel_balances", "channel": c2["address"]})
            assert int(dry_ch["A"]["1"]) == bal_a and int(dry_ch["B"]["1"]) == bal_b
        finally:
            tl.close()

        bundle = {
            "schema_version": "tl-qproof-whir-03-testnet4-prepared-bundle/v1",
            "broadcasted": False,
            "network": "testnet4",
            "genesis_hash": genesis_hash,
            "bitcoin_core_subversion": net_info["subversion"],
            "prepared_at_tip_height": tip_h,
            "prepared_at_tip_hash": tip_hash,
            "anchor_hex": anchor.hex(),
            "policy_id_hex": policy_id.hex(),
            "shadow_authority_id_hex": shadow_auth_id.hex(),
            "program_id_hex": pid,
            "whir_vk_sha256": whir_prover.vk_sha256,
            "whir_setup": {k: v for k, v in whir_prover.setup_meta.items() if k != "vk_path"},
            "lms_pubkey_a_hex": lms_pub_a.hex(),
            "lms_pubkey_b_hex": lms_pub_b.hex(),
            "lms_keygen_ms": round(lms_keygen_ms, 3),
            "source_utxo": {
                "wallet": wallet_name,
                "txid": src_txid,
                "vout": src_vout,
                "amount_sats": src_sats,
                "address": src_addr,
                "confirmations": src_confs,
            },
            "participants": {
                "alice_col_a": {"address": addr_a, "script_hex": spk_a.hex()},
                "bob_col_b": {"address": addr_b, "script_hex": spk_b.hex()},
                "change_returned_to_wallet": {"address": change_addr, "amount_sats": change_sats},
            },
            "channels": {
                "c0": {"address": c0["address"], "script_hex": c0["script_pubkey"].hex()},
                "c1": {"address": c1["address"], "script_hex": c1["script_pubkey"].hex()},
                "c2": {"address": c2["address"], "script_hex": c2["script_pubkey"].hex()},
            },
            "txs": {
                "funding_split": {
                    "txid": split_txid,
                    "vsize": split_vsize,
                    "fee_sats": SPLIT_FEE_SATS,
                    "raw_tx_hex": split_hex,
                },
                "commit_a": {
                    "txid": commit_a_txid,
                    "vsize": int(tma[1]["vsize"]),
                    "fee_sats": COMMIT_FEE_SATS,
                    "parent_satoshis": ALICE_FUND_SATS,
                    "parent_script_hex": spk_a.hex(),
                    "op_return_ascii": commit_a_opret.decode("ascii"),
                    "raw_tx_hex": commit_a_hex,
                },
                "commit_b": {
                    "txid": commit_b_txid,
                    "vsize": int(tma[2]["vsize"]),
                    "fee_sats": COMMIT_FEE_SATS,
                    "parent_satoshis": BOB_FUND_SATS,
                    "parent_script_hex": spk_b.hex(),
                    "op_return_ascii": commit_b_opret.decode("ascii"),
                    "raw_tx_hex": commit_b_hex,
                },
                "rollovers": rollovers,
            },
            "testmempoolaccept_dryrun": tma,
            "total_miner_fees_sats": SPLIT_FEE_SATS + 2 * COMMIT_FEE_SATS + 2 * ROLLOVER_FEE_SATS,
            "expected_final_balances": {
                "col_a_atoms": bal_a,
                "col_b_atoms": bal_b,
                "fee_sink_atoms": fee_total,
                "total_conserved_atoms": bal_a + bal_b + fee_total,
            },
        }
        bundle_out.parent.mkdir(parents=True, exist_ok=True)
        bundle_out.write_text(json.dumps(bundle, indent=2) + "\n", encoding="utf-8")

        summary = {
            "ok": True,
            "phase": "prepare_only_ZERO_BROADCAST",
            "network": "testnet4",
            "genesis_hash": genesis_hash,
            "prepared_at_tip_height": tip_h,
            "source_utxo": f"{src_txid}:{src_vout} ({src_sats} test-only sats, {src_confs} confs)",
            "change_returned_sats": change_sats,
            "total_miner_fees_sats": bundle["total_miner_fees_sats"],
            "whir_vk_sha256": whir_prover.vk_sha256,
            "program_id": pid,
            "all_5_txs_testmempoolaccept_allowed": all_allowed,
            "dryrun_tradelayer_whir_verified": True,
            "transactions": [
                {"name": "1_funding_split", "txid": split_txid, "vsize": tma[0]["vsize"], "fee_sats": SPLIT_FEE_SATS, "allowed": tma[0]["allowed"]},
                {"name": "2_commit_a", "txid": commit_a_txid, "vsize": tma[1]["vsize"], "fee_sats": COMMIT_FEE_SATS, "op_return": commit_a_opret.decode("ascii"), "allowed": tma[1]["allowed"]},
                {"name": "3_commit_b", "txid": commit_b_txid, "vsize": tma[2]["vsize"], "fee_sats": COMMIT_FEE_SATS, "op_return": commit_b_opret.decode("ascii"), "allowed": tma[2]["allowed"]},
                {"name": "4_rollover_1", "txid": rollovers[0]["txid"], "vsize": tma[3]["vsize"], "fee_sats": ROLLOVER_FEE_SATS, "op_return": rollovers[0]["op_return_ascii"], "whir_prove_ms": rollovers[0]["prove_metrics"]["whir_prove_ms"], "whir_shzw01_bytes": rollovers[0]["whir_shzw01_bytes"], "allowed": tma[3]["allowed"]},
                {"name": "5_rollover_2", "txid": rollovers[1]["txid"], "vsize": tma[4]["vsize"], "fee_sats": ROLLOVER_FEE_SATS, "op_return": rollovers[1]["op_return_ascii"], "whir_prove_ms": rollovers[1]["prove_metrics"]["whir_prove_ms"], "whir_shzw01_bytes": rollovers[1]["whir_shzw01_bytes"], "allowed": tma[4]["allowed"]},
            ],
        }
        print(json.dumps(summary, indent=2), flush=True)
        return summary
    finally:
        lms_worker.close()
        whir_prover.close()


def wait_for_confirmations(
    rpc: Testnet4Rpc,
    txids: List[str],
    poll_secs: float = 15.0,
    timeout_secs: float = 7200.0,
) -> Dict[str, Dict[str, Any]]:
    """Polls local synced Testnet4 node until every txid has >= 1 on-chain confirmation."""
    t_start = time.monotonic()
    confirmed: Dict[str, Dict[str, Any]] = {}
    while len(confirmed) < len(txids):
        for txid in txids:
            if txid in confirmed:
                continue
            info = rpc.call("getrawtransaction", txid, True)
            confs = int(info.get("confirmations", 0))
            if confs >= 1 and info.get("blockhash"):
                hdr = rpc.call("getblockheader", info["blockhash"], True)
                confirmed[txid] = {
                    "txid": txid,
                    "block_height": int(hdr["height"]),
                    "block_hash": info["blockhash"],
                    "block_time": int(hdr["time"]),
                    "confirmations": confs,
                    "confirmation_wait_secs": round(time.monotonic() - t_start, 2),
                }
                print(
                    f"[CONFIRMED] {txid} in Testnet4 block {hdr['height']} ({info['blockhash'][:16]}...) after {confirmed[txid]['confirmation_wait_secs']}s",
                    flush=True,
                )
        if len(confirmed) < len(txids):
            if time.monotonic() - t_start > timeout_secs:
                raise TimeoutError(f"Timed out waiting for Testnet4 confirmation: pending={[t for t in txids if t not in confirmed]}")
            time.sleep(poll_secs)
    return confirmed


def replay_from_public_testnet4_node(
    *,
    node_label: str,
    rpc: Testnet4Rpc,
    bundle: Dict[str, Any],
    confirmed: Dict[str, Dict[str, Any]],
    whir_bin: Path,
    vk_path: Path,
) -> Dict[str, Any]:
    """Independent isolated TradeLayer node fetching raw txs & block headers directly
    from public Testnet4 RPC and verifying every Spartan-WHIR + LMS proof from scratch."""
    tl = JsonLineProcess([str(TL_BIN)])
    try:
        t0 = time.perf_counter_ns()
        genesis = rpc.call("getblockhash", 0)
        assert genesis == BITCOIN_TESTNET4_GENESIS_HEX == bundle["genesis_hash"]

        assert tl.call(
            {
                "cmd": "opt_init",
                "network": "testnet4",
                "genesis_hash": genesis,
                "anchor": bundle["anchor_hex"],
                "require_actual_verification": True,
            }
        )["ok"]
        assert tl.call(
            {
                "cmd": "opt_configure_whir_verifier",
                "binary_path": str(whir_bin),
                "vk_path": str(vk_path),
                "expected_vk_sha256": bundle["whir_vk_sha256"],
            }
        )["ok"]
        reg = tl.call(
            {
                "cmd": "opt_register_whir_program",
                "height": 2,
                "arm": ARM_STR,
                "chain_genesis_hash_hex": genesis,
                "whir_vk_sha256_hex": bundle["whir_vk_sha256"],
                "lms_pubkey_a_hex": bundle["lms_pubkey_a_hex"],
                "lms_pubkey_b_hex": bundle["lms_pubkey_b_hex"],
                "shadow_authority_id_hex": bundle["shadow_authority_id_hex"],
                "policy_id_hex": bundle["policy_id_hex"],
                "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                "max_verify_ms": "500",
            }
        )
        assert reg["ok"] and reg["programId"] == bundle["program_id_hex"]
        pid = reg["programId"]

        addr_a = bundle["participants"]["alice_col_a"]["address"]
        addr_b = bundle["participants"]["bob_col_b"]["address"]
        for acct in (addr_a, addr_b):
            assert tl.call({"cmd": "opt_credit", "account": acct, "property_id": PROPERTY_ID, "atoms": str(INITIAL_BALANCE_ATOMS)})["ok"]

        # Fetch raw commit_a and commit_b directly from public Testnet4 chain and verify block inclusion!
        for cname in ("commit_a", "commit_b"):
            ct = bundle["txs"][cname]
            raw_onchain = rpc.call("getrawtransaction", ct["txid"], False)
            assert raw_onchain == ct["raw_tx_hex"]
            c_meta = confirmed[ct["txid"]]
            blk = rpc.call("getblock", c_meta["block_hash"], 1)
            assert ct["txid"] in blk["tx"], f"{cname} missing from Testnet4 block {c_meta['block_hash']}"
            assert int(blk["height"]) == c_meta["block_height"]
            r_cm = tl.call(
                {
                    "cmd": "opt_apply_commit",
                    "block_height": c_meta["block_height"],
                    "raw_tx_hex": raw_onchain,
                    "parent_satoshis": ct["parent_satoshis"],
                    "parent_script_hex": ct["parent_script_hex"],
                }
            )
            assert r_cm["ok"], r_cm

        # Fetch raw rollovers directly from public Testnet4 chain and run optimistic -> WHIR finality!
        step_receipts: List[Dict[str, Any]] = []
        last_h = 0
        last_hash = ""
        for r in bundle["txs"]["rollovers"]:
            raw_onchain = rpc.call("getrawtransaction", r["txid"], False)
            assert raw_onchain == r["raw_tx_hex"]
            r_meta = confirmed[r["txid"]]
            blk_h = r_meta["block_height"]
            blk_hash = r_meta["block_hash"]
            blk = rpc.call("getblock", blk_hash, 1)
            assert r["txid"] in blk["tx"], f"rollover_{r['seq']} missing from Testnet4 block {blk_hash}"
            assert int(blk["height"]) == blk_h
            last_h = blk_h
            last_hash = blk_hash

            ack = tl.call(
                {
                    "cmd": "opt_submit_provisional",
                    "block_height": blk_h,
                    "block_hash": blk_hash,
                    "raw_tx_hex": raw_onchain,
                    "parent_satoshis": r["parent_satoshis"],
                    "parent_script_hex": r["parent_script_hex"],
                    "program_id_hex": pid,
                    "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                    "expiry_height": blk_h + EXPIRY_WINDOW_BLOCKS,
                    "property_id": PROPERTY_ID,
                    "tap_manifest_next_commitment_hex": r["tap_manifest_next_commitment_hex"],
                }
            )
            assert ack["ok"] and ack["status"] == "Pending", ack
            assert ack["priorStateCommitment"] == r["prior_state_commitment"]
            assert ack["resultingStateCommitment"] == r["resulting_state_commitment"]

            fin = tl.call(
                {
                    "cmd": "opt_finalize_with_proof",
                    "transition_txid": r["txid"],
                    "proof_txid": sha256(f"testnet4_replay:{r['txid']}".encode()).hex(),
                    "actor": addr_a,
                    "current_height": blk_h,
                    "block_hash": blk_hash,
                    "verifier_version": WHIR_CHANNEL_VERIFIER_VERSION,
                    "transition_digest_hex": r["transition_digest_hex"],
                    "hook_digest_hex": r["hook_digest_hex"],
                    "proof_envelope_hex": r["proof_envelope_hex"],
                    "verifier_mode": "registry_dispatcher",
                }
            )
            assert fin["ok"] and fin["status"] == "Finalized", fin
            assert fin["systemCode"] == 4 and fin["assuranceKind"] == "actual_cryptographic"
            assert fin["authTransitionCommitment"] == r["auth_transition_commitment"]
            step_receipts.append(
                {
                    "seq": r["seq"],
                    "txid": r["txid"],
                    "block_height": blk_h,
                    "block_hash": blk_hash,
                    "prior_state_commitment": fin["priorStateCommitment"],
                    "resulting_state_commitment": fin["resultingStateCommitment"],
                    "auth_transition_commitment": fin["authTransitionCommitment"],
                    "state_root_before": fin["stateRootBefore"],
                    "state_root_after": fin["stateRootAfter"],
                    "dispatch_ms": round(fin["dispatchUs"] / 1000.0, 3),
                    "native_auth_ms": round(fin["nativeAuthUs"] / 1000.0, 3),
                    "whir_verify_ms": round(fin["whirVerifyUs"] / 1000.0, 3),
                    "whir_ipc_ms": round(fin["whirIpcUs"] / 1000.0, 3),
                    "commit_ms": round(fin["commitUs"] / 1000.0, 3),
                }
            )

        snap = tl.call({"cmd": "opt_snapshot", "block_height": last_h, "block_hash": last_hash})
        ch_final = tl.call({"cmd": "opt_channel_balances", "channel": bundle["channels"]["c2"]["address"]})
        bal_sink = tl.call({"cmd": "opt_balance", "account": addr_a, "property_id": PROPERTY_ID})
        total_replay_ms = (time.perf_counter_ns() - t0) / 1e6
        tl_m = tl.close()

        assert int(ch_final["A"]["1"]) == bundle["expected_final_balances"]["col_a_atoms"]
        assert int(ch_final["B"]["1"]) == bundle["expected_final_balances"]["col_b_atoms"]
        assert int(bal_sink["feeSinkAtoms"]) == bundle["expected_final_balances"]["fee_sink_atoms"]
        assert snap["pendingCount"] == 0 and snap["finalizedCount"] == 2 and snap["zkReceiptCount"] == 2 and snap["spentLmsSlotCount"] == 4

        return {
            "node_label": node_label,
            "finalized_state_root": snap["finalizedStateRoot"],
            "final_channel": bundle["channels"]["c2"]["address"],
            "col_a_atoms": int(ch_final["A"]["1"]),
            "col_b_atoms": int(ch_final["B"]["1"]),
            "fee_sink_atoms": int(bal_sink["feeSinkAtoms"]),
            "zk_receipt_count": snap["zkReceiptCount"],
            "spent_lms_slot_count": snap["spentLmsSlotCount"],
            "total_replay_compute_ms": round(total_replay_ms, 2),
            "steps": step_receipts,
            "rust_process_metrics": tl_m,
        }
    finally:
        if tl.proc.poll() is None:
            tl.close()


def broadcast_approved_and_replay(
    *,
    datadir: Path,
    bundle_path: Path,
    vk_path: Path,
) -> Dict[str, Any]:
    """Phase 2 (ONLY AFTER EXPLICIT HUMAN APPROVAL): broadcasts the 5 approved Testnet4
    transactions in 2 confirmation waves, waits for public Testnet4 confirmation, and
    verifies bit-for-bit agreement across TWO independent isolated TradeLayer nodes."""
    bundle = json.loads(bundle_path.read_text(encoding="utf-8"))
    rpc = Testnet4Rpc(datadir)
    whir_bin = resolve_whir_channel_bin()

    # Wave 1: funding_split -> commit_a & commit_b
    print("[Testnet4 Wave 1] Broadcasting funding_split, commit_a, commit_b...", flush=True)
    t_w1 = time.monotonic()
    for name in ("funding_split", "commit_a", "commit_b"):
        tx_obj = bundle["txs"][name]
        try:
            rpc.call("getrawtransaction", tx_obj["txid"], False)
            print(f"  already known in node: {name} {tx_obj['txid']}", flush=True)
        except RuntimeError:
            sent = rpc.call("sendrawtransaction", tx_obj["raw_tx_hex"])
            assert sent == tx_obj["txid"]
            print(f"  broadcasted {name}: {sent}", flush=True)

    conf_w1 = wait_for_confirmations(
        rpc,
        [
            bundle["txs"]["funding_split"]["txid"],
            bundle["txs"]["commit_a"]["txid"],
            bundle["txs"]["commit_b"]["txid"],
        ],
    )
    w1_secs = round(time.monotonic() - t_w1, 2)

    # Wave 2: rollover_1 (C_0 -> C_1) -> rollover_2 (C_1 -> C_2)
    print("[Testnet4 Wave 2] Broadcasting rollover_1 and rollover_2...", flush=True)
    t_w2 = time.monotonic()
    for r in bundle["txs"]["rollovers"]:
        try:
            rpc.call("getrawtransaction", r["txid"], False)
            print(f"  already known in node: rollover_{r['seq']} {r['txid']}", flush=True)
        except RuntimeError:
            sent = rpc.call("sendrawtransaction", r["raw_tx_hex"])
            assert sent == r["txid"]
            print(f"  broadcasted rollover_{r['seq']}: {sent}", flush=True)

    conf_w2 = wait_for_confirmations(rpc, [r["txid"] for r in bundle["txs"]["rollovers"]])
    w2_secs = round(time.monotonic() - t_w2, 2)

    confirmed_all = {**conf_w1, **conf_w2}

    # Independent TWO-NODE public-chain replay!
    print("[Replay] Running independent TradeLayer Node A & Node B from public Testnet4...", flush=True)
    node_a = replay_from_public_testnet4_node(
        node_label="isolated_node_a",
        rpc=rpc,
        bundle=bundle,
        confirmed=confirmed_all,
        whir_bin=whir_bin,
        vk_path=vk_path,
    )
    node_b = replay_from_public_testnet4_node(
        node_label="isolated_node_b",
        rpc=rpc,
        bundle=bundle,
        confirmed=confirmed_all,
        whir_bin=whir_bin,
        vk_path=vk_path,
    )

    agreement = (
        node_a["finalized_state_root"] == node_b["finalized_state_root"]
        and node_a["col_a_atoms"] == node_b["col_a_atoms"]
        and node_a["col_b_atoms"] == node_b["col_b_atoms"]
        and node_a["fee_sink_atoms"] == node_b["fee_sink_atoms"]
        and [
            (s["prior_state_commitment"], s["resulting_state_commitment"], s["auth_transition_commitment"], s["state_root_after"])
            for s in node_a["steps"]
        ]
        == [
            (s["prior_state_commitment"], s["resulting_state_commitment"], s["auth_transition_commitment"], s["state_root_after"])
            for s in node_b["steps"]
        ]
    )
    assert agreement, (node_a, node_b)

    receipt = {
        "schema_version": "tl-qproof-whir-03-testnet4-receipt/v1",
        "network": "testnet4",
        "genesis_hash": bundle["genesis_hash"],
        "bitcoin_core_subversion": bundle["bitcoin_core_subversion"],
        "pure_cpu_zero_cuda": True,
        "program_id": bundle["program_id_hex"],
        "whir_relation_id": WHIR_CHANNEL_RELATION_ID,
        "whir_profile_id": WHIR_CHANNEL_PROFILE,
        "whir_vk_sha256": bundle["whir_vk_sha256"],
        "whir_setup": bundle["whir_setup"],
        "participants": {
            "col_a_address": bundle["participants"]["alice_col_a"]["address"],
            "col_b_address": bundle["participants"]["bob_col_b"]["address"],
            "change_returned_sats": bundle["participants"]["change_returned_to_wallet"]["amount_sats"],
        },
        "channels": {k: v["address"] for k, v in bundle["channels"].items()},
        "total_miner_fees_sats": bundle["total_miner_fees_sats"],
        "bitcoin_testnet4_confirmation": {
            "wave1_commit_confirmation_secs": w1_secs,
            "wave2_rollover_confirmation_secs": w2_secs,
            "transactions": {
                "funding_split": {
                    **confirmed_all[bundle["txs"]["funding_split"]["txid"]],
                    "vsize": bundle["txs"]["funding_split"]["vsize"],
                    "fee_sats": bundle["txs"]["funding_split"]["fee_sats"],
                },
                "commit_a": {
                    **confirmed_all[bundle["txs"]["commit_a"]["txid"]],
                    "vsize": bundle["txs"]["commit_a"]["vsize"],
                    "fee_sats": bundle["txs"]["commit_a"]["fee_sats"],
                    "op_return": bundle["txs"]["commit_a"]["op_return_ascii"],
                },
                "commit_b": {
                    **confirmed_all[bundle["txs"]["commit_b"]["txid"]],
                    "vsize": bundle["txs"]["commit_b"]["vsize"],
                    "fee_sats": bundle["txs"]["commit_b"]["fee_sats"],
                    "op_return": bundle["txs"]["commit_b"]["op_return_ascii"],
                },
                "rollover_1": {
                    **confirmed_all[bundle["txs"]["rollovers"][0]["txid"]],
                    "fee_sats": bundle["txs"]["rollovers"][0]["fee_sats"],
                    "op_return": bundle["txs"]["rollovers"][0]["op_return_ascii"],
                    "whir_statement_sha256": bundle["txs"]["rollovers"][0]["whir_statement_sha256"],
                    "whir_envelope_sha256": bundle["txs"]["rollovers"][0]["whir_envelope_sha256"],
                    "whir_shzw01_bytes": bundle["txs"]["rollovers"][0]["whir_shzw01_bytes"],
                    "prove_metrics": bundle["txs"]["rollovers"][0]["prove_metrics"],
                },
                "rollover_2": {
                    **confirmed_all[bundle["txs"]["rollovers"][1]["txid"]],
                    "fee_sats": bundle["txs"]["rollovers"][1]["fee_sats"],
                    "op_return": bundle["txs"]["rollovers"][1]["op_return_ascii"],
                    "whir_statement_sha256": bundle["txs"]["rollovers"][1]["whir_statement_sha256"],
                    "whir_envelope_sha256": bundle["txs"]["rollovers"][1]["whir_envelope_sha256"],
                    "whir_shzw01_bytes": bundle["txs"]["rollovers"][1]["whir_shzw01_bytes"],
                    "prove_metrics": bundle["txs"]["rollovers"][1]["prove_metrics"],
                },
            },
        },
        "two_node_independent_replay": {
            "exact_agreement": agreement,
            "agreed_finalized_state_root": node_a["finalized_state_root"],
            "agreed_balances": bundle["expected_final_balances"],
            "node_a": node_a,
            "node_b": node_b,
        },
        "qualification": {
            "productionQualified": False,
            "mainnetQualified": False,
            "l1ScriptPqVerified": False,
            "publicTestnet4ConsensusReplayVerified": True,
        },
    }
    TESTNET4_RECEIPT_PATH.parent.mkdir(parents=True, exist_ok=True)
    TESTNET4_RECEIPT_PATH.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote scrubbed Testnet4 receipt: {TESTNET4_RECEIPT_PATH.name}", flush=True)
    print(
        json.dumps(
            {
                "ok": True,
                "network": "testnet4",
                "exact_two_node_agreement": agreement,
                "agreed_finalized_state_root": node_a["finalized_state_root"],
                "txids": {k: v["txid"] for k, v in receipt["bitcoin_testnet4_confirmation"]["transactions"].items()},
                "blocks": {k: v["block_height"] for k, v in receipt["bitcoin_testnet4_confirmation"]["transactions"].items()},
            },
            indent=2,
        ),
        flush=True,
    )
    return receipt


def main() -> None:
    ap = argparse.ArgumentParser(description="TL-QPROOF-WHIR-03 Testnet4 E2E harness")
    g = ap.add_mutually_exclusive_group(required=True)
    g.add_argument("--prepare-only", action="store_true", help="Build, prove, and dry-run via testmempoolaccept (ZERO broadcast)")
    g.add_argument("--broadcast-approved", action="store_true", help="Broadcast pre-approved bundle on Testnet4 and run 2-node replay")
    ap.add_argument("--datadir", type=Path, default=DEFAULT_TESTNET4_DATADIR)
    ap.add_argument("--wallet", type=str, default=DEFAULT_WALLET)
    ap.add_argument("--bundle", type=Path, default=DEFAULT_STAGING_BUNDLE)
    ap.add_argument("--vk", type=Path, default=DEFAULT_VK_PATH)
    ap.add_argument("--key-cache", type=Path, default=DEFAULT_KEY_CACHE)
    args = ap.parse_args()

    if args.prepare_only:
        prepare_testnet4_bundle(
            datadir=args.datadir,
            wallet_name=args.wallet,
            bundle_out=args.bundle,
            vk_path=args.vk,
            key_cache=args.key_cache,
        )
    else:
        broadcast_approved_and_replay(
            datadir=args.datadir,
            bundle_path=args.bundle,
            vk_path=args.vk,
        )


if __name__ == "__main__":
    main()
