"""Isolated test chains only. EspressoVM disclosure, authenticated State Oracle and CPU WHIR."""

from __future__ import annotations

import hashlib
import json
import os
import queue
import select
import sqlite3
import struct
import subprocess
import tempfile
import threading
import time
from contextlib import closing, contextmanager
from pathlib import Path
from decimal import Decimal
from typing import Any, Dict, Optional, Sequence, Tuple

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey
from cryptography.hazmat.primitives.asymmetric import ec, utils
from cryptography.hazmat.primitives import hashes, serialization
from espressovm.disclosure import DomainState, DurableSQLiteLedger
from qsb2 import model, tx as bitcoin

from hardened_vault import sanitized_subprocess_env
from redemption_record import REDEMPTION_PIN, REL_REDEMPTION, redemption_record
from general_proof_record import (
    V2_PROOF_ORDER,
    V2_PROOF_SPECS,
    V3_PROOF_ORDER,
    V3_PROOF_SPECS,
    build_block_inclusion_public,
    build_block_state_public,
    build_chain_freshness_public,
    build_clearing_settlement_public,
    build_oracle_public128,
    compute_block_tx_batch_digest,
    parse_general_block_txs,
    strip_segwit,
)
from pqsb_bridge import (
    HdSegWitPqsbVaultQueue, PROFILE_SEGWIT_P2WSH_TAGS_V1,
    p2wsh_script_pubkey, pqsb_segwit_vault_id,
)

ESP_TAG = b"ESPQGCSTMTv1\x00\x00\x00\x00"
ESP_HEADER_BYTES = 36 * 16  # 576 bytes
REL_ESPRESSO_RELEASE_V1_ID = "shz/espresso-release-pqgc05/v1"
PAYOUT_VECTOR_V2_DOMAIN = b"TL-PAYOUT-VECTOR-V2|"


class WhirCustodyError(RuntimeError):
    """Base error for fail-closed EspressoVM WHIR custody gating."""


class StateOracleRejectedError(WhirCustodyError):
    """Raised when the State Oracle checkpoint or Rust statement validation fails."""


class WhirProofRejectedError(WhirCustodyError):
    """Raised when separate pure-CPU `shz-whir-verifier` rejects an envelope or soundness gate."""

    def __init__(self, message: str, *, exit_code: int = 3, verifier_output: Optional[Dict[str, Any]] = None) -> None:
        super().__init__(message)
        self.exit_code = int(exit_code)
        self.verifier_output = verifier_output or {}


def compute_ordered_payout_vector_hash_v2(payouts: Sequence[Tuple[int, bytes]]) -> str:
    """Exact Python mirror of Rust `compute_ordered_payout_vector_hash_v2` (`TL-PAYOUT-VECTOR-V2|`)."""
    buf = bytearray(PAYOUT_VECTOR_V2_DOMAIN)
    buf.extend(len(payouts).to_bytes(4, "big"))
    for amount_sats, spk in payouts:
        buf.extend(int(amount_sats).to_bytes(8, "little"))
        buf.extend(len(spk).to_bytes(4, "big"))
        buf.extend(spk)
    return hashlib.sha256(bytes(buf)).hexdigest()


def build_espresso_whir_record(
    *,
    statement_digest_hex: str,
    checkpoint_digest_hex: str,
    state_root_prev_hex: str,
    state_root_next_hex: str,
    ordered_payout_vector_hash_v2_hex: str,
    residual_vault_id: str,
    residual_profile: str,
    funding_set_root_hex: str,
    attestation_root_hex: str,
    funding_txid_hex: str,
    funding_vout: int,
    funded_sats: int,
    payouts_plus_residual_sats: int,
    max_fee_sats: int,
    csv_delay_blocks: int,
    dispute_window_blocks: int,
    oracle_epoch: int,
    checkpoint_height: int,
) -> bytes:
    """Construct a canonical 848-byte (`576 B` public header + `4 x 64 B` SHA-256 chains =
    `8` SHA-256 blocks) `ESPQGCSTMTv1` binary record accepted by `shz-whir-prover prove-espresso`
    and `shz-whir-verifier verify --espresso-record`.

    Every SHA-256 digest, cross-digest equality, dual-copy outpoint relay word (`words 23..28 ==
    28..33`), fee bound (`funded - payout <= max_fee`), and CSV bound (`csv >= dispute_window`)
    is enforced directly in KoalaBear R1CS constraints by `shz-whir`.
    """
    stmt_dig = bytes.fromhex(statement_digest_hex)
    chk_dig = bytes.fromhex(checkpoint_digest_hex)
    prev_root = bytes.fromhex(state_root_prev_hex)
    next_root = bytes.fromhex(state_root_next_hex)
    payout_hash = bytes.fromhex(ordered_payout_vector_hash_v2_hex)
    funding_root = bytes.fromhex(funding_set_root_hex)
    attest_root = bytes.fromhex(attestation_root_hex)
    funding_txid_b = bytes.fromhex(funding_txid_hex)
    for name, b in [
        ("statement_digest", stmt_dig),
        ("checkpoint_digest", chk_dig),
        ("state_root_prev", prev_root),
        ("state_root_next", next_root),
        ("ordered_payout_vector_hash_v2", payout_hash),
        ("funding_set_root", funding_root),
        ("attestation_root", attest_root),
        ("funding_txid", funding_txid_b),
    ]:
        if len(b) != 32:
            raise ValueError(f"{name} must be 32 bytes, got {len(b)}")

    residual_commit = hashlib.sha256(
        f"TL-RESIDUAL-VAULT-V1|{residual_vault_id}|{residual_profile}".encode("ascii")
    ).digest()

    # Four 64-byte messages -> 2 SHA-256 compression blocks each -> 8 SHA-256 blocks total
    messages = [
        stmt_dig + chk_dig,
        prev_root + next_root,
        payout_hash + residual_commit,
        funding_root + attest_root,
    ]
    digests = [hashlib.sha256(m).digest() for m in messages]

    hdr = bytearray(ESP_HEADER_BYTES)

    def set_word(idx: int, data16: bytes) -> None:
        assert len(data16) == 16
        hdr[idx * 16 : (idx + 1) * 16] = data16

    def set_digest(idx: int, dig32: bytes) -> None:
        assert len(dig32) == 32
        hdr[idx * 16 : (idx + 2) * 16] = dig32

    def set_u64(idx: int, val: int) -> None:
        set_word(idx, struct.pack("<QQ", int(val), 0))

    recovery_sats = int(payouts_plus_residual_sats)

    set_word(0, ESP_TAG)
    set_digest(1, digests[0])
    set_digest(3, digests[1])
    set_digest(5, digests[2])
    set_digest(7, digests[3])
    set_digest(9, digests[3])
    set_u64(11, payouts_plus_residual_sats)
    set_digest(12, digests[3])
    set_digest(14, digests[2])
    set_u64(16, payouts_plus_residual_sats)
    set_u64(17, payouts_plus_residual_sats)
    set_u64(18, funded_sats)
    set_u64(19, recovery_sats)
    set_u64(20, max_fee_sats)
    set_u64(21, csv_delay_blocks)
    set_u64(22, dispute_window_blocks)

    # 80-byte dual-copy outpoint + statement + oracle epoch relay (words 23..28 == words 28..33)
    relay80 = (
        funding_txid_b
        + struct.pack("<I", int(funding_vout))
        + stmt_dig
        + struct.pack("<QI", int(oracle_epoch), int(checkpoint_height))
    )
    assert len(relay80) == 80
    for i in range(5):
        chunk = relay80[i * 16 : (i + 1) * 16]
        set_word(23 + i, chunk)
        set_word(28 + i, chunk)

    for i, role in enumerate((b"terminal", b"terminal", b"release")):
        set_word(33 + i, role.ljust(16, b"\x00"))

    raw = bytearray(hdr)
    for m in messages:
        raw.extend(struct.pack("<I", len(m)))
        raw.extend(m)
    return bytes(raw)


def strict_json(raw):
    def unique(pairs):
        obj = dict(pairs)
        if len(obj) != len(pairs):
            raise WhirCustodyError("duplicate JSON field")
        return obj

    def invalid(_):
        raise WhirCustodyError("non-finite JSON number")

    result = json.loads(raw, object_pairs_hook=unique, parse_constant=invalid)
    if type(result) is not dict:
        raise WhirCustodyError("expected JSON object")
    return result


class ShzWhirClient:
    """Subprocess client for pure-CPU `shz-whir-prover` and separate pure-CPU `shz-whir-verifier`."""

    def __init__(
        self,
        *,
        prover_bin: Optional[Path] = None,
        verifier_bin: Optional[Path] = None,
        timeout_secs: int = 300,
    ) -> None:
        p_env = os.environ.get("SHZ_WHIR_PROVER_BIN", "")
        v_env = os.environ.get("SHZ_WHIR_VERIFIER_BIN", "")
        self.prover_bin = Path(prover_bin) if prover_bin else Path(p_env)
        self.verifier_bin = Path(verifier_bin) if verifier_bin else Path(v_env)
        self.timeout_secs = int(timeout_secs)
        if not self.verifier_bin.is_file():
            raise FileNotFoundError(f"shz-whir-verifier binary not found: {self.verifier_bin}")

    def prove_espresso(
        self,
        *,
        record_path: Path,
        out_envelope_path: Path,
        vk_out_path: Path,
        profile: str = "r1_f6_4_p16",
        key_cache: Optional[Path] = None,
    ) -> Dict[str, Any]:
        """Generate a real `SHZW01` WHIR proof strictly on pure CPU (`--backend cpu`, `0 MiB` VRAM)."""
        cmd = [
            str(self.prover_bin),
            "prove-espresso",
            str(record_path),
            str(out_envelope_path),
            "--vk-out",
            str(vk_out_path),
            "--profile",
            profile,
            "--backend",
            "cpu",
        ]
        if key_cache is not None:
            cmd.extend(["--key-cache", str(key_cache)])
        t0 = time.perf_counter()
        res = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            env=sanitized_subprocess_env(),
            timeout=self.timeout_secs,
            check=False,
        )
        wall_ms = (time.perf_counter() - t0) * 1000.0
        parsed = strict_json(res.stdout)
        parsed["wall_ms"] = round(wall_ms, 3)
        parsed["exit_code"] = res.returncode
        if res.returncode != 0 or parsed.get("status") != "proved":
            raise WhirProofRejectedError(
                f"shz-whir-prover failed (exit {res.returncode}): {parsed.get('error') or res.stderr.strip()}",
                exit_code=res.returncode,
                verifier_output=parsed,
            )
        return parsed

    def run_soundness_gate(
        self,
        *,
        vk_path: Path,
        relation_id: str = REL_ESPRESSO_RELEASE_V1_ID,
        profile_id: str = "r1_f6_4_p16",
        strict_interactive: bool = False,
    ) -> Tuple[int, Dict[str, Any]]:
        cmd = [
            str(self.verifier_bin),
            "soundness-gate",
            "--vk",
            str(vk_path),
            "--relation",
            relation_id,
            "--profile",
            profile_id,
        ]
        if strict_interactive:
            cmd.append("--strict-interactive")
        res = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            env=sanitized_subprocess_env(),
            timeout=self.timeout_secs,
            check=False,
        )
        return res.returncode, strict_json(res.stdout)

    def run_parser_controls(self, envelope_path: Path) -> Tuple[int, Dict[str, Any]]:
        res = subprocess.run(
            [str(self.verifier_bin), "parser-controls", str(envelope_path)],
            capture_output=True,
            text=True,
            env=sanitized_subprocess_env(),
            timeout=self.timeout_secs,
            check=False,
        )
        return res.returncode, strict_json(res.stdout)


GENESIS = "0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206"
SIGNET_GENESIS = "00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6"
SIGNET_CONTEXT = {"network": "signet", "genesis_hash": SIGNET_GENESIS, "signet_challenge": "51"}
# Reviewed pin from the pre-existing 8-block CPU fixture. Never learn it from prove-espresso.
VK_PIN = "ee146cd80b0ec03b78ecbcbb0c86dfcfcb524f65507dbc104b7f5a4e5d9eb39a"
PROFILE = "r1_f6_4_p16"
FLAGS = ("fullReferenceParity", "transitionProofComplete", "ConsensusReady",
         "custody_authorized", "bitvm3_onchain_verified")
SIGHASH = ec.ECDSA(utils.Prehashed(hashes.SHA256()))
LOCKTIME_THRESHOLD = 500_000_000


def verify_locktime_finality(rpc, tip_hash, tip_height, locktime):
    """Enforce Bitcoin Core BIP-113 IsFinalTx consensus finality before signing."""
    tip_hdr = rpc.call("getblockheader", tip_hash, True)
    tip_mediantime = int(tip_hdr["mediantime"])
    if locktime >= LOCKTIME_THRESHOLD:
        require(locktime < tip_mediantime, "non-final locktime (BIP-113 MTP)")
    elif locktime > 0:
        require(locktime <= tip_height, "non-final height locktime")
    return tip_mediantime


@contextmanager
def _exclusive_journal_lock(journal_path: Path):
    """Serialize read-modify-write across workers without blocking (fail-closed)."""
    if os.name != "nt":
        import fcntl

        with journal_path.open("rb") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as exc:
                raise WhirCustodyError("journal locked") from exc
            yield
    else:
        import msvcrt

        key = hashlib.sha256(str(journal_path.resolve()).encode("utf-8")).hexdigest()
        lock_path = Path(tempfile.gettempdir()) / f"tl-espresso-journal-{key}.lock"
        with lock_path.open("a+b") as lock:
            lock.seek(0, os.SEEK_END)
            if lock.tell() == 0:
                lock.write(b"\x00")
                lock.flush()
            lock.seek(0)
            try:
                msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
            except OSError as exc:
                raise WhirCustodyError("journal locked") from exc
            try:
                yield
            finally:
                lock.seek(0)
                try:
                    msvcrt.locking(lock.fileno(), msvcrt.LK_UNLCK, 1)
                except OSError:
                    pass


def digest(data):
    return hashlib.sha256(data).hexdigest()


def require(condition, reason):
    if not condition:
        raise WhirCustodyError(reason)


def canonical_hex(value, size):
    data = bytes.fromhex(value)
    require(len(data) == size and data.hex() == value, "invalid hex field")
    return data


def quorum_root(keys):
    require(len(keys) == len(set(keys)) == 3, "three distinct oracle pins required")
    return digest(b"TL-ORACLE-2OF3-ED25519-V2|" + b"".join(canonical_hex(k, 32) for k in keys))


def attested_message(validated, genesis=GENESIS):
    require(genesis in (GENESIS, SIGNET_GENESIS), "unsupported network")
    return (b"TL-ORACLE-RELEASE-V2|" + bytes.fromhex(genesis)
            + canonical_hex(validated["checkpointDigest"], 32)
            + canonical_hex(validated["statementDigest"], 32))


def authenticate(keys, signatures, validated, genesis=GENESIS):
    quorum_root(keys)
    require(type(signatures) is list and 2 <= len(signatures) <= 3, "missing quorum")
    seen = set()
    for vote in signatures:
        require(set(vote) == {"index", "signature"}, "unexpected vote fields")
        index = vote["index"]
        require(type(index) is int and 0 <= index < 3 and index not in seen, "invalid oracle member")
        seen.add(index)
        try:
            Ed25519PublicKey.from_public_bytes(bytes.fromhex(keys[index])).verify(
                canonical_hex(vote["signature"], 64), attested_message(validated, genesis))
        except InvalidSignature as exc:
            raise StateOracleRejectedError("unauthenticated checkpoint") from exc


def guardian_script(keys):
    require(len(keys) == len(set(keys)) == 2, "two distinct guardians required")
    for key in keys:
        ec.EllipticCurvePublicKey.from_encoded_point(ec.SECP256K1(), canonical_hex(key, 33))
    # OP_7 CSV DROP OP_2 <key0> <key1> OP_2 CHECKMULTISIG
    return b"\x57\xb2\x75\x52" + b"".join(b"\x21" + bytes.fromhex(k) for k in keys) + b"\x52\xae"


def funding_root(prevouts, network="regtest"):
    require(network in ("regtest", "signet"), "unsupported network")
    buf = bytearray(b"TL-FUNDING-SET-V2|signet-51|" if network == "signet"
                    else b"TL-FUNDING-SET-V2|regtest|")
    for item in prevouts:
        buf += canonical_hex(item["txid"], 32)[::-1] + struct.pack("<IQ", item["vout"], item["sats"])
        buf += canonical_hex(item["script"], 34)
    return digest(buf)


def isolated_chain(rpc, chain):
    network = rpc.call("getnetworkinfo")
    info = rpc.call("getblockchaininfo")
    genesis = {"regtest": GENESIS, "signet": SIGNET_GENESIS}[chain]
    require(network["networkactive"] is False and network["connections"] == 0
            and info["chain"] == chain and rpc.call("getblockhash", 0) == genesis
            and (chain == "regtest" or info.get("signet_challenge") == "51"),
            "isolated test chain required")
    return genesis


def live_height(rpc, policy):
    require(policy["genesis"] == isolated_chain(rpc, policy["network"]), "wrong genesis")
    tip = rpc.call("getbestblockhash")
    height = rpc.call("getblockcount")
    require(rpc.call("getblockhash", policy["checkpoint_height"]) == policy["checkpoint_block"],
            "checkpoint off active chain")
    if policy.get("mode") in ("signet_general_v2", "testnet_clearing_v3"):
        issued = policy["general"]["issued"]
        require(issued["blockHeight"] + 1 == policy["checkpoint_height"]
                and rpc.call("getblockhash", issued["blockHeight"]) == issued["blockHash"],
                "issuance off active chain")
    elif policy["network"] == "signet":
        issued = policy["redemption"]["issued"]
        require(issued["blockHeight"] + 1 == policy["checkpoint_height"]
                and rpc.call("getblockhash", issued["blockHeight"]) == issued["blockHash"],
                "issuance off active chain")
    for item in policy["prevouts"]:
        coin = rpc.call("gettxout", item["txid"], item["vout"], True)
        require(coin and coin["bestblock"] == tip and coin["confirmations"] >= 7
                and height - coin["confirmations"] + 1 <= policy["checkpoint_height"] - 6
                and Decimal(str(coin["value"])) * 100_000_000 == item["sats"]
                and coin["scriptPubKey"]["hex"] == item["script"], "missing or changed prevout")
    require(tip == rpc.call("getbestblockhash"), "chain moved")
    return height


def live_general_v2_context(rpc, policy):
    """Independently gather all live Bitcoin L1 evidence from this signer's own isolated Core RPC."""
    mode = policy.get("mode")
    require(mode in ("signet_general_v2", "testnet_clearing_v3") and policy["network"] == "signet",
            "signet_general_v2 or testnet_clearing_v3 required")
    require(policy["genesis"] == isolated_chain(rpc, "signet"), "wrong genesis")
    tip_hash = rpc.call("getbestblockhash")
    tip_height = int(rpc.call("getblockcount"))
    tip_hdr = rpc.call("getblockheader", tip_hash, True)
    tip_time = int(tip_hdr["time"])
    tip_mediantime = int(tip_hdr["mediantime"])

    gen = policy["general"]
    dep_height = int(gen["deposit_height"])
    prev_height = int(gen["issued"]["blockHeight"])
    ckpt_height = int(policy["checkpoint_height"])
    require(dep_height > 0 and 6 <= prev_height - dep_height <= 8
            and ckpt_height == prev_height + 1, "invalid general height progression")
    require(0 <= tip_height - ckpt_height <= 6, "stale checkpoint")

    dep_hash = rpc.call("getblockhash", dep_height)
    prev_hash = rpc.call("getblockhash", prev_height)
    ckpt_hash = rpc.call("getblockhash", ckpt_height)
    require(dep_hash == gen["deposit_block"]
            and prev_hash == gen["issued"]["blockHash"]
            and ckpt_hash == policy["checkpoint_block"], "general blocks off active chain")
    dep_hdr = rpc.call("getblockheader", dep_hash, True)
    ckpt_hdr = rpc.call("getblockheader", ckpt_hash, True)

    for item in policy["prevouts"]:
        coin = rpc.call("gettxout", item["txid"], item["vout"], True)
        require(coin and coin["bestblock"] == tip_hash and coin["confirmations"] >= 7
                and tip_height - coin["confirmations"] + 1 == dep_height
                and Decimal(str(coin["value"])) * 100_000_000 == item["sats"]
                and coin["scriptPubKey"]["hex"] == item["script"], "missing or changed prevout")

    ckpt_blk = rpc.call("getblock", ckpt_hash, 2)
    nonwit_txs = [strip_segwit(bytes.fromhex(tx["hex"])) for tx in ckpt_blk["tx"]]
    parent_by_txid = {}
    for tx in ckpt_blk["tx"][1:]:
        vin0 = tx["vin"][0]
        p_txid = vin0["txid"]
        if p_txid not in parent_by_txid:
            p_raw = bytes.fromhex(rpc.call("getrawtransaction", p_txid, False))
            parent_by_txid[p_txid] = strip_segwit(p_raw)
    rust_txs, _ = parse_general_block_txs(
        nonwit_txs, parent_by_txid, allow_clearing=(mode == "testnet_clearing_v3")
    )
    batch_digest = compute_block_tx_batch_digest(rust_txs)
    require(tip_hash == rpc.call("getbestblockhash"), "chain moved")
    return {
        "tip_height": tip_height,
        "tip_hash": tip_hash,
        "tip_time": tip_time,
        "tip_mediantime": tip_mediantime,
        "dep_height": dep_height,
        "dep_hash": dep_hash,
        "dep_merkle_wire": bytes.fromhex(dep_hdr["merkleroot"])[::-1],
        "prev_height": prev_height,
        "prev_hash": prev_hash,
        "ckpt_height": ckpt_height,
        "ckpt_hash": ckpt_hash,
        "ckpt_merkle_wire": bytes.fromhex(ckpt_hdr["merkleroot"])[::-1],
        "rust_txs": rust_txs,
        "batch_digest": batch_digest,
    }


def replay_general_v2(policy, rpc, rust):
    """Execute the multi-holder deposit issuance and full mined general block in this signer's Rust book."""
    ctx = live_general_v2_context(rpc, policy)
    gen = policy["general"]
    issued, applied = gen["issued"], gen["applied"]
    deposit = policy["prevouts"][0]
    require(issued["stateRoot"] == policy["previous"] and applied["stateRoot"] == policy["next"]
            and issued["depositReceiptId"] == applied["depositReceiptId"]
            and applied["lastBlock"]["blockTxBatchDigest"] == ctx["batch_digest"].hex(),
            "invalid general v2 state context")
    res_issue = rust(dict(
        SIGNET_CONTEXT,
        cmd="general_issue_deposit",
        vault_prevout=deposit,
        destination=gen["initial_holder"],
        block_height=ctx["prev_height"],
        block_hash=ctx["prev_hash"],
    ))
    require(res_issue == issued and res_issue["ok"] is True, "general issuance replay mismatch")
    res_block = rust(dict(
        SIGNET_CONTEXT,
        cmd="general_apply_block",
        block_height=ctx["ckpt_height"],
        block_hash=ctx["ckpt_hash"],
        txs=ctx["rust_txs"],
    ))
    require(res_block == applied and res_block["ok"] is True, "general block replay mismatch")


def replay_clearing_v3(policy, rpc, rust):
    """Replay multi-depositor issuance, real EconomicState clearing session, and mined clearing block."""
    ctx = live_general_v2_context(rpc, policy)
    gen = policy["general"]
    clr = policy["clearing"]
    issued, applied = gen["issued"], gen["applied"]
    deposit = policy["prevouts"][0]
    require(issued["stateRoot"] == policy["previous"] and applied["stateRoot"] == policy["next"]
            and issued["depositReceiptId"] == applied["depositReceiptId"]
            and applied["lastBlock"]["blockTxBatchDigest"] == ctx["batch_digest"].hex(),
            "invalid clearing v3 state context")
    res_issue = rust(dict(
        SIGNET_CONTEXT,
        cmd="general_issue_multi_depositor",
        vault_prevout=deposit,
        depositors=gen["depositors"],
        block_height=ctx["prev_height"],
        block_hash=ctx["prev_hash"],
    ))
    require(res_issue == issued and res_issue["ok"] is True, "multi-depositor issuance replay mismatch")
    res_sess = rust(dict(
        SIGNET_CONTEXT,
        cmd="run_clearing_session",
        depositors=gen["depositors"],
        trades=clr["trades"],
    ))
    require(res_sess == clr["session"] and res_sess["ok"] is True
            and res_sess["openPositionsAfterClose"] == 0
            and res_sess["lockedMarginAfterClose"] == 0
            and res_sess["unfundedLossAtoms"] == 0
            and res_sess["conservationVerified"] is True,
            "clearing engine replay mismatch")
    res_block = rust(dict(
        SIGNET_CONTEXT,
        cmd="general_apply_block",
        block_height=ctx["ckpt_height"],
        block_hash=ctx["ckpt_hash"],
        txs=ctx["rust_txs"],
    ))
    require(res_block == applied and res_block["ok"] is True, "clearing block replay mismatch")


def replay_redemption(policy, rpc, rust):
    """Execute the two TL transitions in this signer's own fresh Rust book."""
    live_height(rpc, policy)
    evidence = policy["redemption"]
    issued, burned = evidence["issued"], evidence["redeemed"]
    deposit = policy["prevouts"][0]
    require(issued["stateRoot"] == policy["previous"] and burned["stateRoot"] == policy["next"]
            and issued["receiptId"] == burned["receiptId"]
            and issued["availableAtoms"] == issued["supplyAtoms"] == str(deposit["sats"])
            and burned["availableAtoms"] == burned["supplyAtoms"] == "0", "invalid redemption")
    result = rust(dict(SIGNET_CONTEXT, cmd="issue_private_signet_receipt",
                       vault_prevout=deposit, destination=evidence["destination"],
                       block_height=issued["blockHeight"], block_hash=issued["blockHash"]))
    require(result == issued and result["ok"] is True, "issuance replay mismatch")
    result = rust(dict(SIGNET_CONTEXT, cmd="redeem_private_signet_receipt", receipt_id=issued["receiptId"],
                       block_height=policy["checkpoint_height"], block_hash=policy["checkpoint_block"]))
    require(result == burned and result["ok"] is True, "redemption replay mismatch")


def check_verdict(v, record, envelope, *, redemption=False):
    common = dict(status="accepted", relation_id=REL_REDEMPTION if redemption else REL_ESPRESSO_RELEASE_V1_ID,
                  profile_id=PROFILE, soundness_assumption="JohnsonBound",
                  vk_sha256=REDEMPTION_PIN if redemption else VK_PIN,
                  envelope_sha256=digest(envelope), statement_sha256=digest(record),
                  envelope_bytes=len(envelope))
    receipt = v["receipt"]
    if redemption:
        require(v["public_inputs_count"] == len(record) == 828, "wrong redemption input count")
    for source in (v, receipt):
        require(all(source[k] == value for k, value in common.items()), "unbound WHIR receipt")
    require(v["action"] == "verify" and type(v["exit_code"]) is int and v["exit_code"] == 0
            and v["pure_cpu_verifier_zero_cuda"] is True
            and receipt["schema"] == "shz-whir-proof-receipt/v1"
            and receipt["backend"] == "pure-cpu-verifier" and receipt["honest_verdict"] == "accepted",
            "invalid verifier identity")
    gate = v["soundness_gate"]
    require(gate["gate_passed"] is True and gate["theorem_backed"] is True
            and gate["regime"] == "JohnsonBound" and gate["policy"] == "shz-whir-production-gate/v1"
            and 100 <= gate["interactive_union_bound_bits"] < float("inf"), "soundness gate")
    flags = receipt["honesty"]
    require(all(flags[k] is True for k in ("native_statement_verified", "offchain_whir_proof_verified",
                                          "vk_authenticated", "pure_cpu_verifier_zero_cuda"))
            and all(flags[k] is False for k in ("custody_authorized", "bitvm3_onchain_verified",
                                               "mainnet_funded_verdict_binding")), "qualification mismatch")


def check_verdict_v2(v, spec, record, envelope):
    common = dict(
        status="accepted",
        relation_id=spec["relation_id"],
        profile_id=PROFILE,
        soundness_assumption="JohnsonBound",
        vk_sha256=spec["vk_pin"],
        envelope_sha256=digest(envelope),
        statement_sha256=digest(record),
        envelope_bytes=len(envelope),
    )
    receipt = v["receipt"]
    require(v["public_inputs_count"] == len(record) == spec["public_bytes"],
            f"wrong {spec['cli']} public input count")
    for source in (v, receipt):
        require(all(source[k] == value for k, value in common.items()), "unbound WHIR v2 receipt")
    require(v["action"] == "verify" and type(v["exit_code"]) is int and v["exit_code"] == 0
            and v["pure_cpu_verifier_zero_cuda"] is True
            and receipt["schema"] == "shz-whir-proof-receipt/v1"
            and receipt["backend"] == "pure-cpu-verifier" and receipt["honest_verdict"] == "accepted",
            "invalid verifier identity")
    gate = v["soundness_gate"]
    require(gate["gate_passed"] is True and gate["theorem_backed"] is True
            and gate["regime"] == "JohnsonBound" and gate["policy"] == "shz-whir-production-gate/v1"
            and 100 <= gate["interactive_union_bound_bits"] < float("inf"), "soundness gate")
    flags = receipt["honesty"]
    require(all(flags[k] is True for k in ("native_statement_verified", "offchain_whir_proof_verified",
                                          "vk_authenticated", "pure_cpu_verifier_zero_cuda"))
            and all(flags[k] is False for k in ("custody_authorized", "bitvm3_onchain_verified",
                                               "mainnet_funded_verdict_binding")), "qualification mismatch")


class CpuVerifier:
    """One private shz-whir-verifier subprocess per signer. Cache only the two VKs.

    A transport failure ends this session. Never reuse a possibly delayed
    response after a timeout. An explicit proof refusal is a complete reply.
    """

    def __init__(self):
        self.temp = tempfile.TemporaryDirectory(prefix="tl-whir-")
        self.folder = Path(self.temp.name)
        self.proc = None
        self.identity = None
        self.failed = False

    def close(self):
        self.failed = True
        if self.proc is not None:
            self.proc.kill()
            self.proc.wait()
            self.proc.stdout.close()
            self.proc.stdin.close()
        self.temp.cleanup()

    def _reply(self):
        deadline = time.monotonic() + 1200
        data = bytearray()
        while len(data) < 65536:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise WhirProofRejectedError("verifier timeout", exit_code=-1)
            if os.name != "nt":
                if not select.select([self.proc.stdout], [], [], remaining)[0]:
                    raise WhirProofRejectedError("verifier timeout", exit_code=-1)
                chunk = os.read(self.proc.stdout.fileno(), 65536)
            else:
                result_q: queue.Queue = queue.Queue(maxsize=1)
                fd = self.proc.stdout.fileno()

                def _read_chunk():
                    try:
                        result_q.put((True, os.read(fd, 65536)))
                    except BaseException as exc:
                        result_q.put((False, exc))

                reader = threading.Thread(target=_read_chunk, daemon=True)
                reader.start()
                try:
                    ok, payload = result_q.get(timeout=remaining)
                except queue.Empty:
                    raise WhirProofRejectedError("verifier timeout", exit_code=-1)
                if not ok:
                    raise payload
                chunk = payload
            require(chunk and self.proc.poll() is None, "verifier stopped")
            data.extend(chunk)
            if b"\n" in data:
                require(data.endswith(b"\n") and data.count(b"\n") == 1, "ambiguous verifier response")
                return strict_json(data)
        raise WhirCustodyError("verifier response too long")

    def verify(self, policy, record, envelope, *, redemption=False):
        require(not self.failed, "verifier unavailable")
        require(0 < len(envelope) <= 4_000_000, "missing or oversized proof")
        verifier = Path(policy["verifier"])
        require(verifier.is_absolute() and digest(verifier.read_bytes()) == policy["verifier_sha256"],
                "untrusted verifier")
        field, pin = ("redemption_vk", REDEMPTION_PIN) if redemption else ("vk", VK_PIN)
        vk = Path(policy[field]).read_bytes()
        require(policy[field + "_sha256"] == digest(vk) == pin, "untrusted verification key")
        local_key = self.folder / field
        if not local_key.exists():
            local_key.write_bytes(vk)
        identity = (verifier, policy["verifier_sha256"])
        max_cached = "6" if policy.get("mode") in ("signet_general_v2", "testnet_clearing_v3") else "2"
        if self.proc is None:
            self.identity = identity
            self.proc = subprocess.Popen(
                [str(verifier), "serve", "--max-cached-vks", max_cached],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                env=sanitized_subprocess_env(), bufsize=0)
        require(identity == self.identity, "verifier changed")
        # Keep the authenticated VK path stable. No result or proof is cached.
        with tempfile.TemporaryDirectory(dir=self.folder) as tmp:
            proof = Path(tmp) / "proof"
            statement = Path(tmp) / "record"
            proof.write_bytes(envelope)
            statement.write_bytes(record)
            request = dict(op="verify", envelope=str(proof), vk=str(local_key), expected_vk_sha256=pin)
            if redemption:
                # The stock verifier accepts generic public inputs. First require its
                # *exact* envelope to carry our local field vector, including the tx.
                binder = Path(policy["redemption_bin"])
                require(binder.is_absolute() and digest(binder.read_bytes()) == policy["redemption_bin_sha256"],
                        "untrusted redemption binder")
                bound = subprocess.run([str(binder), "bind", str(statement), str(proof)],
                                       capture_output=True, env=sanitized_subprocess_env(), timeout=30)
                require(bound.returncode == 0 and bound.stdout.strip() == digest(envelope).encode(),
                        "redemption public inputs mismatch")
            else:
                request["espresso_record"] = str(statement)
            try:
                line = json.dumps(request).encode() + b"\n"
                require(self.proc.stdin.write(line) == len(line), "incomplete verifier request")
                verdict = self._reply()
                code = verdict["exit_code"]
                require(type(code) is int, "missing verifier result")
                if code == 0:
                    check_verdict(verdict, record, envelope, redemption=redemption)
                    return verdict
            except Exception:
                self.close()
                raise
            raise WhirProofRejectedError("WHIR verifier refused", exit_code=code)

    def verify_v2(self, policy, circuit_key, record, envelope):
        """Authenticate and verify one of the 5 V2 WHIR proofs under its distinct pinned VK."""
        return self._verify_named(policy, V2_PROOF_SPECS, "v2_vks", "v2_vk_sha256", circuit_key, record, envelope)

    def verify_v3(self, policy, circuit_key, record, envelope):
        """Authenticate and verify one of the 5 V3 WHIR proofs under its distinct pinned VK."""
        return self._verify_named(policy, V3_PROOF_SPECS, "v3_vks", "v3_vk_sha256", circuit_key, record, envelope)

    def _verify_named(self, policy, specs, vks_field, pins_field, circuit_key, record, envelope):
        require(not self.failed, "verifier unavailable")
        require(circuit_key in specs, "unknown circuit")
        spec = specs[circuit_key]
        require(len(record) == spec["public_bytes"], f"{circuit_key} wrong record size")
        require(0 < len(envelope) <= 4_000_000, "missing or oversized proof")
        verifier = Path(policy["verifier"])
        require(verifier.is_absolute() and digest(verifier.read_bytes()) == policy["verifier_sha256"],
                "untrusted verifier")
        vk_path = Path(policy[vks_field][circuit_key])
        vk = vk_path.read_bytes()
        pin = spec["vk_pin"]
        require(policy[pins_field][circuit_key] == digest(vk) == pin, "untrusted verification key")
        local_key = self.folder / f"vk_{vks_field}_{circuit_key}"
        if not local_key.exists():
            local_key.write_bytes(vk)
        identity = (verifier, policy["verifier_sha256"])
        if self.proc is None:
            self.identity = identity
            self.proc = subprocess.Popen(
                [str(verifier), "serve", "--max-cached-vks", "6"],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                env=sanitized_subprocess_env(), bufsize=0)
        require(identity == self.identity, "verifier changed")
        binder = Path(policy["general_proof_bin"])
        require(binder.is_absolute() and digest(binder.read_bytes()) == policy["general_proof_bin_sha256"],
                "untrusted general proof binder")
        with tempfile.TemporaryDirectory(dir=self.folder) as tmp:
            proof = Path(tmp) / "proof"
            statement = Path(tmp) / "record"
            proof.write_bytes(envelope)
            statement.write_bytes(record)
            bound = subprocess.run([str(binder), spec["cli"], "bind", str(statement), str(proof)],
                                   capture_output=True, env=sanitized_subprocess_env(), timeout=30)
            require(bound.returncode == 0 and bound.stdout.strip() == digest(envelope).encode(),
                    f"{circuit_key} public inputs mismatch")
            request = dict(op="verify", envelope=str(proof), vk=str(local_key), expected_vk_sha256=pin)
            try:
                line = json.dumps(request).encode() + b"\n"
                require(self.proc.stdin.write(line) == len(line), "incomplete verifier request")
                verdict = self._reply()
                code = verdict["exit_code"]
                require(type(code) is int, "missing verifier result")
                if code == 0:
                    check_verdict_v2(verdict, spec, record, envelope)
                    return verdict
            except Exception:
                self.close()
                raise
            raise WhirProofRejectedError("WHIR verifier refused", exit_code=code)


STATEMENT_FIELDS = set("""
oracle_epoch state_root_prev state_root_next oracle_mode oracle_quorum_id attestation_root
checkpoint_height freshness_max_blocks fraud_halted funding_set_root funding_total_sats payouts
ordered_payout_vector_hash_v2 residual_vault_id residual_profile residual_sats fee_sats expiry_height
timelocked_unwind whir_program_id soundness_regime
""".split())


def reconstruct(policy, stmt, raw, height, rust):
    """Derive trusted inputs locally. The sender cannot set tip, pins, prevouts or expected roots."""
    require(set(stmt) == STATEMENT_FIELDS, "missing or unexpected evidence")
    signet = policy["network"] == "signet"
    require((signet and policy["genesis"] == SIGNET_GENESIS and policy["signet_challenge"] == "51")
            or (policy["network"] == "regtest" and policy["genesis"] == GENESIS), "wrong network")
    require(stmt["fraud_halted"] is False and policy["halted"] is False
            and stmt["timelocked_unwind"] is True, "halted or invalid profile")
    for field in ("oracle_epoch", "checkpoint_height", "freshness_max_blocks", "funding_total_sats",
                  "residual_sats", "fee_sats", "expiry_height"):
        require(type(stmt[field]) is int, "integer required")
    require(stmt["oracle_epoch"] == policy["epoch"] and stmt["checkpoint_height"] == policy["checkpoint_height"]
            and stmt["attestation_root"] == quorum_root(policy["oracle_keys"]), "wrong oracle context")
    require(stmt["oracle_mode"] == "multi-attestor-quorum" and stmt["residual_profile"] == PROFILE_SEGWIT_P2WSH_TAGS_V1
            and stmt["whir_program_id"] == REL_ESPRESSO_RELEASE_V1_ID
            and stmt["soundness_regime"] == "JohnsonBound", "unsupported profile")
    vault, guardian = policy["prevouts"]
    script = guardian_script(policy["guardians"])
    require(guardian["script"] == p2wsh_script_pubkey(script).hex()
            and vault["script"] == p2wsh_script_pubkey(bytes.fromhex(policy["vault_script"])).hex()
            and stmt["funding_set_root"] == funding_root([vault, guardian], policy["network"]), "wrong funding")
    require(stmt["residual_vault_id"] == pqsb_segwit_vault_id(bytes.fromhex(policy["residual_script"])),
            "wrong residual")
    require(all(set(p) == {"amount_sats", "script_pubkey_hex"} and type(p["amount_sats"]) is int
                for p in stmt["payouts"]), "malformed payout")
    mode = policy.get("mode")
    general_v2 = mode == "signet_general_v2"
    clearing_v3 = mode == "testnet_clearing_v3"
    cmd_name = (
        "validate_testnet_clearing_withdrawal"
        if clearing_v3
        else (
            "validate_general_signet_withdrawal"
            if general_v2
            else ("validate_private_signet_redemption" if signet else "validate_whir_settlement_statement")
        )
    )
    result = rust({
        **stmt, **(SIGNET_CONTEXT if signet else {"network": "regtest"}),
        "cmd": cmd_name,
        "current_height": height, "expected_prev_state_root": policy["previous"],
        "expected_next_state_root": policy["next"], "checkpoint_block": policy["checkpoint_block"],
        "residual_witness_script": policy["residual_script"], "vault_prevout": vault,
        "guardian_prevout": guardian, "unsigned_tx": raw.hex(), "lock_time": policy["lock_time"],
    })
    if result.get("ok") is not True:
        raise StateOracleRejectedError(result.get("error", "validator failed").split(" ")[0])
    if clearing_v3:
        require(result.get("mempoolStandard") is True, "non-standard clearing withdrawal")
    require(all(result["qualification"][flag] is False for flag in FLAGS)
            and result["orderedPayoutVectorHashV2"] == stmt["ordered_payout_vector_hash_v2"],
            "invalid Rust verdict")
    record = build_espresso_whir_record(
        statement_digest_hex=result["statementDigest"], checkpoint_digest_hex=result["checkpointDigest"],
        state_root_prev_hex=policy["previous"], state_root_next_hex=policy["next"],
        ordered_payout_vector_hash_v2_hex=result["orderedPayoutVectorHashV2"],
        residual_vault_id=stmt["residual_vault_id"], residual_profile=stmt["residual_profile"],
        funding_set_root_hex=stmt["funding_set_root"], attestation_root_hex=stmt["attestation_root"],
        funding_txid_hex=vault["txid"], funding_vout=vault["vout"], funded_sats=stmt["funding_total_sats"],
        payouts_plus_residual_sats=stmt["funding_total_sats"] - stmt["fee_sats"],
        max_fee_sats=2500, csv_delay_blocks=7, dispute_window_blocks=7,
        oracle_epoch=policy["epoch"], checkpoint_height=policy["checkpoint_height"])
    return result, record


def signing_hash(tx, policy):
    return tx.bip143_digest(1, guardian_script(policy["guardians"]),
                            policy["prevouts"][1]["sats"]).to_bytes(32, "big")


def verify_guardians(policy, tx, signatures):
    from qsb2.ecc import N

    require(isinstance(signatures, (list, tuple)) and len(signatures) == 2, "both guardians required")
    sighash = signing_hash(tx, policy)
    for public, sig in zip(policy["guardians"], signatures):
        require(isinstance(sig, (bytes, bytearray)) and len(sig) >= 9 and sig[-1:] == b"\x01",
                "SIGHASH_ALL required")
        der = bytes(sig[:-1])
        try:
            r, s = utils.decode_dss_signature(der)
        except ValueError as exc:
            raise WhirCustodyError("non-canonical DER signature") from exc
        require(utils.encode_dss_signature(r, s) == der, "non-canonical DER signature")
        require(1 <= r < N, "invalid signature r")
        require(1 <= s <= N // 2, "non-canonical High-S signature")
        key = ec.EllipticCurvePublicKey.from_encoded_point(ec.SECP256K1(), bytes.fromhex(public))
        key.verify(der, sighash, SIGHASH)


def public_key(key):
    return key.public_key().public_bytes(serialization.Encoding.X962,
                                         serialization.PublicFormat.CompressedPoint).hex()


class EspressoWhirCustodyController:
    """One local signer. Keep the verified bytes private until the release barrier.

    The transport supplies only evidence, never a policy, verifier verdict, RPC URL,
    signing path, key, or journal. All three processes run the same checks.
    """

    def __init__(self, directory: Path, rpc, rust, verifier: CpuVerifier):
        self.verifier = verifier
        self.directory = directory
        encoded = (directory / "policy.json").read_bytes()
        self.policy = strict_json(encoded)
        self.policy_digest = digest(encoded)
        require(directory.name == self.policy["role"], "wrong signer directory")
        self.rpc = rpc
        self.rust = rust
        self.domain = pqsb_segwit_vault_id(bytes.fromhex(self.policy["vault_script"]))
        self.journal = directory / "espresso.sqlite"
        self.releases = 0

    def _chain(self, stmt, locktime=None):
        tip = self.rpc.call("getbestblockhash")
        height = live_height(self.rpc, self.policy)
        require(0 <= height - stmt["checkpoint_height"] <= 6, "stale checkpoint")
        require(height <= stmt["expiry_height"], "expired statement")
        if locktime is not None:
            verify_locktime_finality(self.rpc, tip, height, locktime)
        require(self.rpc.call("getbestblockhash") == tip, "tip changed")
        return height, tip

    def _registration(self):
        # DisclosureRecord does not expose the two registration commitments.
        # Read them without creating a database, creating spurious -wal files,
        # or registering an absent domain.
        wal_exists = self.journal.with_name(self.journal.name + "-wal").exists()
        uri = self.journal.resolve().as_uri() + ("?mode=ro" if wal_exists else "?mode=ro&immutable=1")
        try:
            with closing(sqlite3.connect(uri, uri=True)) as db:
                row = db.execute("SELECT script_sha256, policy_digest, state, reserved_fingerprint, "
                                 "confirmed_bytes_sha256, quarantine_reason FROM domains WHERE domain_id = ?",
                                 (self.domain,)).fetchone()
        except sqlite3.Error as exc:
            raise WhirCustodyError("corrupt disclosure journal") from exc
        require(row and row[0] == digest(bytes.fromhex(self.policy["vault_script"])), "unregistered vault")
        require(row[2] != DomainState.QUARANTINED.value, "quarantined vault")
        require(row[2:] == (DomainState.UNRESERVED.value, None, None, None), "already reserved")
        return row[1]

    def _check_policy(self):
        require(digest((self.directory / "policy.json").read_bytes()) == self.policy_digest,
                "local policy changed")

    def _check_ots(self, queue, outpoint, residual):
        snapshot = queue.ots_ledger.snapshot()
        require(self.domain not in snapshot["vaults"] and residual not in snapshot["vaults"]
                and outpoint not in snapshot["outpoints"], "spent vault or outpoint")

    def authorize_and_sign_settlement(
        self, request, envelope, barrier, *, transition=b"", v2_proofs=None, v3_proofs=None
    ):
        # The existing ledger's read/modify/write must be serialized across workers.
        require(self.journal.is_file(), "missing disclosure journal")
        with _exclusive_journal_lock(self.journal):
            self._check_policy()
            # Inspect read-only BEFORE opening DurableSQLiteLedger (which runs CREATE TABLE IF NOT EXISTS).
            registered = self._registration()
            ledger = DurableSQLiteLedger(self.journal)
            try:
                require(ledger.get_record(self.domain).state == DomainState.UNRESERVED, "already reserved")
                return self._authorize(
                    request, envelope, transition, v2_proofs, v3_proofs, barrier, ledger, registered
                )
            finally:
                ledger.close()

    def _authorize(self, request, envelope, transition, v2_proofs, v3_proofs, barrier, ledger, registered):
        p = self.policy
        mode = p.get("mode")
        general_v2 = mode == "signet_general_v2"
        clearing_v3 = mode == "testnet_clearing_v3"
        data = strict_json(request)
        expected_fields = (
            {"unsigned_tx", "statement", "attestations", "oracle_handoff_digest"}
            if (general_v2 or clearing_v3)
            else {"unsigned_tx", "statement", "attestations"}
        )
        require(set(data) == expected_fields, "unexpected request fields")
        stmt = data["statement"]
        raw = bytes.fromhex(data["unsigned_tx"])
        require(0 < len(raw) <= 100_000 and raw.hex() == data["unsigned_tx"], "invalid raw transaction")
        v2_ctx = None
        if general_v2 or clearing_v3:
            v2_ctx = live_general_v2_context(self.rpc, p)
            height = v2_ctx["tip_height"]
            expected_tip = v2_ctx["tip_hash"]
            require(height <= stmt["expiry_height"], "expired statement")
        else:
            height, expected_tip = self._chain(stmt)
        result, record = reconstruct(p, stmt, raw, height, self.rust)
        authenticate(p["oracle_keys"], data["attestations"], result, p["genesis"])
        tx = bitcoin.parse_tx(raw)
        require(tx.serialize(False) == raw, "noncanonical or witnessed proposal")
        if general_v2 or clearing_v3:
            require(tx.locktime < v2_ctx["tip_mediantime"], "non-final locktime (BIP-113 MTP)")
        else:
            verify_locktime_finality(self.rpc, expected_tip, height, tx.locktime)
        verdict = self.verifier.verify(p, record, envelope)
        evidence = {}
        if clearing_v3:
            require(not transition and v2_proofs is None, "unexpected legacy transition proof")
            require(isinstance(v3_proofs, dict) and set(v3_proofs) == set(V3_PROOF_ORDER),
                    "missing v3 clearing proof suite")
            require(tx.locktime < v2_ctx["tip_time"], "locktime not satisfied by live tip")
            handoff = canonical_hex(data["oracle_handoff_digest"], 32)
            gen = p["general"]
            v3_records = {
                "oracle_top": build_oracle_public128(
                    genesis_hex=p["genesis"],
                    attestation_root_hex=stmt["attestation_root"],
                    checkpoint_digest_hex=result["checkpointDigest"],
                    statement_digest_hex=result["statementDigest"],
                ) + handoff,
                "oracle_bot": handoff,
                "chain_freshness": build_chain_freshness_public(
                    deposit_height=v2_ctx["dep_height"],
                    deposit_block_hash=v2_ctx["dep_hash"],
                    prev_height=v2_ctx["prev_height"],
                    prev_block_hash=v2_ctx["prev_hash"],
                    checkpoint_height=v2_ctx["ckpt_height"],
                    checkpoint_block_hash=v2_ctx["ckpt_hash"],
                    live_tip_height=v2_ctx["tip_height"],
                    live_tip_hash=v2_ctx["tip_hash"],
                    live_tip_timestamp=v2_ctx["tip_time"],
                    expiry_height=stmt["expiry_height"],
                    tx_locktime=tx.locktime,
                    deposit_merkle_root_wire=v2_ctx["dep_merkle_wire"],
                    checkpoint_merkle_root_wire=v2_ctx["ckpt_merkle_wire"],
                ),
                "clearing_inclusion": build_block_inclusion_public(
                    deposit_merkle_root_wire=v2_ctx["dep_merkle_wire"],
                    checkpoint_merkle_root_wire=v2_ctx["ckpt_merkle_wire"],
                    prevouts=p["prevouts"],
                    block_tx_batch_digest=v2_ctx["batch_digest"],
                ),
                "clearing_settlement": build_clearing_settlement_public(
                    prevouts=p["prevouts"],
                    deposit_receipt_id_hex=gen["issued"]["depositReceiptId"],
                    prev_height=v2_ctx["prev_height"],
                    prev_block_hash=v2_ctx["prev_hash"],
                    pre_state_root_hex=p["previous"],
                    checkpoint_height=v2_ctx["ckpt_height"],
                    checkpoint_block_hash=v2_ctx["ckpt_hash"],
                    post_state_root_hex=p["next"],
                    block_tx_batch_digest_hex=v2_ctx["batch_digest"].hex(),
                    attestation_root_hex=stmt["attestation_root"],
                    expiry_height=stmt["expiry_height"],
                    checkpoint_digest_hex=result["checkpointDigest"],
                    statement_digest_hex=result["statementDigest"],
                    unsigned_tx=raw,
                ),
            }
            v3_receipts = {}
            v3_record_hashes = {}
            v3_gates = {}
            fp_buf = bytearray(b"TL-ESPRESSO-CLEARING-V3|" + hashlib.sha256(record).digest())
            for k in V3_PROOF_ORDER:
                v3_ver = self.verifier.verify_v3(p, k, v3_records[k], v3_proofs[k])
                v3_record_hashes[k] = digest(v3_records[k])
                v3_receipts[k] = v3_ver["receipt"]
                v3_gates[k] = v3_ver["soundness_gate"]
                fp_buf.extend(hashlib.sha256(v3_records[k]).digest())
            fp_buf.extend(raw)
            evidence = dict(
                v3_record_sha256=v3_record_hashes,
                v3_receipts=v3_receipts,
                v3_soundness_gates=v3_gates,
                live_tip_height=v2_ctx["tip_height"],
                live_tip_hash=v2_ctx["tip_hash"],
                live_tip_timestamp=v2_ctx["tip_time"],
            )
            fingerprint = digest(bytes(fp_buf))
        elif general_v2:
            require(not transition, "unexpected legacy v1 transition proof")
            require(isinstance(v2_proofs, dict) and set(v2_proofs) == set(V2_PROOF_ORDER),
                    "missing v2 proof suite")
            require(tx.locktime < v2_ctx["tip_time"], "locktime not satisfied by live tip")
            handoff = canonical_hex(data["oracle_handoff_digest"], 32)
            gen = p["general"]
            v2_records = {
                "oracle_top": build_oracle_public128(
                    genesis_hex=p["genesis"],
                    attestation_root_hex=stmt["attestation_root"],
                    checkpoint_digest_hex=result["checkpointDigest"],
                    statement_digest_hex=result["statementDigest"],
                ) + handoff,
                "oracle_bot": handoff,
                "chain_freshness": build_chain_freshness_public(
                    deposit_height=v2_ctx["dep_height"],
                    deposit_block_hash=v2_ctx["dep_hash"],
                    prev_height=v2_ctx["prev_height"],
                    prev_block_hash=v2_ctx["prev_hash"],
                    checkpoint_height=v2_ctx["ckpt_height"],
                    checkpoint_block_hash=v2_ctx["ckpt_hash"],
                    live_tip_height=v2_ctx["tip_height"],
                    live_tip_hash=v2_ctx["tip_hash"],
                    live_tip_timestamp=v2_ctx["tip_time"],
                    expiry_height=stmt["expiry_height"],
                    tx_locktime=tx.locktime,
                    deposit_merkle_root_wire=v2_ctx["dep_merkle_wire"],
                    checkpoint_merkle_root_wire=v2_ctx["ckpt_merkle_wire"],
                ),
                "block_inclusion": build_block_inclusion_public(
                    deposit_merkle_root_wire=v2_ctx["dep_merkle_wire"],
                    checkpoint_merkle_root_wire=v2_ctx["ckpt_merkle_wire"],
                    prevouts=p["prevouts"],
                    block_tx_batch_digest=v2_ctx["batch_digest"],
                ),
                "block_state": build_block_state_public(
                    prevouts=p["prevouts"],
                    deposit_receipt_id_hex=gen["issued"]["depositReceiptId"],
                    prev_height=v2_ctx["prev_height"],
                    prev_block_hash=v2_ctx["prev_hash"],
                    pre_state_root_hex=p["previous"],
                    checkpoint_height=v2_ctx["ckpt_height"],
                    checkpoint_block_hash=v2_ctx["ckpt_hash"],
                    post_state_root_hex=p["next"],
                    block_tx_batch_digest_hex=v2_ctx["batch_digest"].hex(),
                    attestation_root_hex=stmt["attestation_root"],
                    expiry_height=stmt["expiry_height"],
                    checkpoint_digest_hex=result["checkpointDigest"],
                    statement_digest_hex=result["statementDigest"],
                    unsigned_tx=raw,
                ),
            }
            v2_receipts = {}
            v2_record_hashes = {}
            v2_gates = {}
            fp_buf = bytearray(b"TL-ESPRESSO-GENERAL-V2|" + hashlib.sha256(record).digest())
            for k in V2_PROOF_ORDER:
                v2_ver = self.verifier.verify_v2(p, k, v2_records[k], v2_proofs[k])
                v2_record_hashes[k] = digest(v2_records[k])
                v2_receipts[k] = v2_ver["receipt"]
                v2_gates[k] = v2_ver["soundness_gate"]
                fp_buf.extend(hashlib.sha256(v2_records[k]).digest())
            fp_buf.extend(raw)
            evidence = dict(
                v2_record_sha256=v2_record_hashes,
                v2_receipts=v2_receipts,
                v2_soundness_gates=v2_gates,
                live_tip_height=v2_ctx["tip_height"],
                live_tip_hash=v2_ctx["tip_hash"],
                live_tip_timestamp=v2_ctx["tip_time"],
            )
            fingerprint = digest(bytes(fp_buf))
        elif p["network"] == "signet":
            public = redemption_record(p["prevouts"], p["redemption"], stmt, raw,
                                       result["checkpointDigest"], result["statementDigest"])
            verified = self.verifier.verify(p, public, transition, redemption=True)
            evidence = dict(redemption_record_sha256=digest(public), redemption_receipt=verified["receipt"],
                            redemption_soundness_gate=verified["soundness_gate"])
            fingerprint = digest(b"TL-ESPRESSO-REDEEM-V1|" + hashlib.sha256(record).digest()
                                 + hashlib.sha256(public).digest() + raw)
        else:
            require(not transition, "unexpected redemption proof")
            fingerprint = digest(b"TL-ESPRESSO-RESERVE-V2|" + bytes.fromhex(digest(record)) + raw)
        require(registered == self.policy_digest, "policy registration mismatch")
        role = p["role"]
        if role == "pqsb":
            require((self.directory / "ots.json").is_file(), "missing OTS journal")
            queue = HdSegWitPqsbVaultQueue(vault_dir=self.directory / "vaults", network=p["network"],
                                          level=80, test_limits=True, ots_ledger_path=self.directory / "ots.json")
            point = p["prevouts"][0]
            outpoint = f"{point['txid']}:{point['vout']}"
            self._check_ots(queue, outpoint, stmt["residual_vault_id"])
        else:
            require(role in ("guardian0", "guardian1"), "unknown signer")
            key = serialization.load_pem_private_key((self.directory / "guardian.pem").read_bytes(), None)
            require(public_key(key) == p["guardians"][int(role[-1])], "wrong guardian key")
        decision = barrier({**evidence, "role": role, "policy_sha256": self.policy_digest,
                            "fingerprint": fingerprint, "record_sha256": digest(record),
                            "unsigned_sha256": digest(raw), "bip143_all": signing_hash(tx, p).hex(),
                            "receipt": verdict["receipt"], "soundness_gate": verdict["soundness_gate"],
                            "vk_in_memory_hit": verdict["vk_in_memory_hit"], "verify_ms": verdict["verify_ms"]})
        require(decision.get("release") == fingerprint, "aborted")
        if role == "pqsb":
            raw_sigs = decision.get("signatures")
            require(type(raw_sigs) is list and len(raw_sigs) == 2 and all(type(s) is str for s in raw_sigs),
                    "both guardians required")
            signatures = []
            for s in raw_sigs:
                b = bytes.fromhex(s)
                require(b.hex() == s, "invalid hex field")
                signatures.append(b)
            verify_guardians(p, tx, signatures)
            tx.inputs[1].witness = [b"", *signatures, guardian_script(p["guardians"])]
        # Never reserve on a refusal, including a tip change during a slow verifier.
        if general_v2 or clearing_v3:
            require(self.rpc.call("getbestblockhash") == v2_ctx["tip_hash"], "tip changed")
        barrier_height, barrier_tip = self._chain(stmt, tx.locktime)
        require(barrier_height == height and barrier_tip == expected_tip, "tip changed")
        self._check_policy()
        require(self._registration() == self.policy_digest, "policy registration mismatch")
        if role == "pqsb":
            self._check_ots(queue, outpoint, stmt["residual_vault_id"])
        reserved = ledger.reserve(self.domain, fingerprint)
        require(reserved.state == DomainState.RESERVED and reserved.reserved_fingerprint == fingerprint,
                "reservation mismatch")
        if role != "pqsb":
            self.releases += 1
            der = key.sign(signing_hash(tx, p), SIGHASH)
            r, s = utils.decode_dss_signature(der)
            from qsb2.ecc import N
            return {"signature": (utils.encode_dss_signature(r, min(s, N - s)) + b"\x01").hex()}

        # The controller never runs a mutable search. Recompute the solution for
        # the verified bytes only after reserving, then check the final witness.
        queue.ots_ledger.reserve_before_solve(vault_id=self.domain, outpoint=outpoint,
                                              purpose="espresso_v2", destination_digest=fingerprint)
        lock = queue._load_lock_for_spend(queue._vault_path(0), self.domain,
                                          (self.directory / "passphrase").read_text())
        amount = point["sats"]
        solution = lock.try_tx(tx, amount)
        require(solution and tx.serialize(False) == raw, "no exact PQSB solution")
        self.releases += 1
        witness = lock.witness(tx, amount, solution)
        ok, _, _ = model.run(lock.script, witness[:-1], tx, 0, amount, legacy=False)
        require(ok and not model.p2wsh_relay_rules(witness), "invalid PQSB witness")
        tx.inputs[0].witness = witness
        signed = tx.serialize()
        require(bitcoin.parse_tx(signed).serialize(False) == raw, "signed transaction changed")
        queue.ots_ledger.mark_signed(vault_id=self.domain, outpoint=outpoint, txid=tx.txid(),
                                     raw_tx_sha256=digest(signed))
        return {"signed_tx": signed.hex()}
