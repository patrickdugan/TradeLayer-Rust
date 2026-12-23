"""PQSB key derivation and relay helpers.

Only espresso_whir_custody owns SegWit witness release. The old bare
rollover fixture is restricted to its isolated regtest compatibility suite.
"""

from __future__ import annotations

import hashlib
import hmac
import json
import os
import sys
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Dict, Iterable, List, Optional, Sequence, Tuple

from hardened_vault import (
    N_DEFAULT,
    OtsSpendLedger,
    OtsViolationError,
    VaultError,
    harden_dir_permissions,
    read_sealed_vault_file,
    sanitized_subprocess_env,
    write_sealed_vault_file,
    zero_and_unlink,
    zeroize,
)

# Canonical Pay-to-Anchor (P2A) scriptPubKey: OP_1 PUSH2 0x4e73
P2A_SCRIPT_PUBKEY = bytes.fromhex("51024e73")
P2A_DEFAULT_SATS = 240
PQSB_VAULT_ID_PREFIX = "pqsb1_"
PQSB_SEGWIT_VAULT_ID_PREFIX = "pqsbw1_"
PROFILE_LEGACY_BARE_V1 = "legacy-bare-v1"
PROFILE_SEGWIT_P2WSH_TAGS_V1 = "segwit-p2wsh-tags-v1"


def _import_qsb2_segwit(pqsb_app_dir: Optional[Path] = None):
    """Load upstream `qsb2.p2wsh_tags` as a strictly read-only black-box module."""
    candidate = pqsb_app_dir or os.environ.get("PQSB_IMPLEMENTATION_APP")
    if candidate:
        p = str(Path(candidate).resolve())
        if p not in sys.path:
            sys.path.insert(0, p)
    from qsb2 import cli as qsb_cli  # type: ignore
    from qsb2 import ecc as qsb_ecc  # type: ignore
    from qsb2 import model as qsb_model  # type: ignore
    from qsb2 import p2wsh_tags as qsb_p2wsh_tags  # type: ignore
    from qsb2 import predicate as qsb_predicate  # type: ignore
    from qsb2 import script as qsb_script  # type: ignore
    from qsb2 import solver as qsb_solver  # type: ignore
    from qsb2 import tx as qsb_tx  # type: ignore

    return qsb_cli, qsb_ecc, qsb_p2wsh_tags, qsb_model, qsb_predicate, qsb_script, qsb_solver, qsb_tx


def pqsb_vault_id(script_pubkey: bytes) -> str:
    return PQSB_VAULT_ID_PREFIX + hashlib.sha256(script_pubkey).hexdigest()


def pqsb_segwit_vault_id(witness_script: bytes) -> str:
    return PQSB_SEGWIT_VAULT_ID_PREFIX + hashlib.sha256(witness_script).hexdigest()


def p2wsh_script_pubkey(witness_script: bytes) -> bytes:
    return b"\x00\x20" + hashlib.sha256(witness_script).digest()


def encode_base36(value: int) -> str:
    if value < 0:
        return "-" + encode_base36(-value)
    if value == 0:
        return "0"
    digits = "0123456789abcdefghijklmnopqrstuvwxyz"
    out: List[str] = []
    n = value
    while n:
        n, rem = divmod(n, 36)
        out.append(digits[rem])
    return "".join(reversed(out))


def op_return_script(payload: bytes) -> bytes:
    n = len(payload)
    if n < 76:
        return bytes([0x6A, n]) + payload
    if n <= 0xFF:
        return bytes([0x6A, 0x4C, n]) + payload
    if n <= 0xFFFF:
        return b"\x6a\x4d" + n.to_bytes(2, "little") + payload
    raise ValueError("OP_RETURN payload exceeds 65535 bytes")


def encode_positional_commit_payload(property_id: int, amount_atoms: int, pay_enabled: bool = False) -> bytes:
    """Minimal positional Commit (Type 4) payload with zero vault/channel addresses."""
    text = f"tl4{encode_base36(property_id)},{encode_base36(amount_atoms)},,{'1' if pay_enabled else '0'},,0"
    return text.encode("ascii")


def encode_positional_withdrawal_payload(
    *,
    withdraw_all: bool,
    property_id: int,
    amount_atoms: int,
    column: str,
) -> bytes:
    """Minimal positional Withdraw (Type 21) payload with zero vault/channel addresses."""
    col_bit = "0" if column.upper() == "A" else "1"
    text = (
        f"tll{'1' if withdraw_all else '0'},"
        f"{encode_base36(property_id)},{encode_base36(amount_atoms)},{col_bit}"
    )
    return text.encode("ascii")


def encode_channel_rollover_payload(
    *,
    rollover_seq: int,
    deltas: Sequence[Tuple[int, int, int, int]],
    pq_attestation_hook: Optional[str] = None,
) -> bytes:
    """Minimal bilateral Channel Rollover (Type 37: `tl~11,<seq36>,<deltas>[,<pqHook>]`).

    Each entry in `deltas` is `(property_id, delta_a_atoms, delta_b_atoms, fee_sink_atoms)`.
    """
    if rollover_seq <= 0:
        raise ValueError("rollover_seq must be >= 1")
    parts: List[str] = []
    for prop_id, da, db, fee in deltas:
        p = encode_base36(prop_id)
        if fee == 0 and db == -da:
            parts.append(f"{p}:{encode_base36(da)}")
        elif fee == 0:
            parts.append(f"{p}:{encode_base36(da)}:{encode_base36(db)}")
        else:
            parts.append(f"{p}:{encode_base36(da)}:{encode_base36(db)}:{encode_base36(fee)}")
    base = f"tl~11,{encode_base36(rollover_seq)},{';'.join(parts)}"
    if pq_attestation_hook:
        base = f"{base},{pq_attestation_hook}"
    return base.encode("ascii")


# ---------------------------------------------------------------- Deterministic HKDF Stream for HD PQSB Vaults


class _DeterministicStream:
    """Deterministic HKDF-SHA256 CTR stream for reproducible HD PQSB-Legacy vault derivation."""

    def __init__(self, master_seed: bytes, info: bytes) -> None:
        prk = hmac.new(b"TL-PQSB-HD-VAULT-SALT-V1", master_seed, hashlib.sha256).digest()
        self._key = hmac.new(prk, info + b"\x01", hashlib.sha256).digest()
        self._counter = 0
        self._buf = bytearray()

    def _refill(self) -> None:
        self._counter += 1
        block = hmac.new(self._key, self._counter.to_bytes(8, "big"), hashlib.sha256).digest()
        self._buf.extend(block)

    def read(self, n: int) -> bytes:
        while len(self._buf) < n:
            self._refill()
        out = bytes(self._buf[:n])
        del self._buf[:n]
        return out

    def randbelow(self, upper: int) -> int:
        if upper <= 0:
            raise ValueError("upper bound must be positive")
        n_bytes = (upper.bit_length() + 7) // 8
        mask = (1 << upper.bit_length()) - 1
        while True:
            cand = int.from_bytes(self.read(n_bytes), "big") & mask
            if cand < upper:
                return cand

    def shuffle(self, seq: list[int]) -> None:
        for i in range(len(seq) - 1, 0, -1):
            j = self.randbelow(i + 1)
            seq[i], seq[j] = seq[j], seq[i]


# ---------------------------------------------------------------- Standard SegWit PQSB (p2wsh_tags) HD Vault Queue


@dataclass(frozen=True)
class DerivedSegWitVaultRecord:
    index: int
    vault_id: str
    profile: str
    witness_script: bytes
    script_pubkey: bytes
    bech32_address: str
    cosig_pubkey: bytes
    level: int
    limits: Tuple[int, ...]
    schedule: str
    joins: str
    cutoff: int
    commitment_count: int
    op_count: int
    test_limits: bool
    vault_file: Path


class HdSegWitPqsbVaultQueue:
    """Encrypted HD SegWit PQSB (`qsb2.p2wsh_tags.TagLock`) vault queue + black-box solver bridge.

    Uses upstream `EspressoSystems/PQSB` `p2wsh_tags.TagLock` verbatim (zero script rewriting),
    produces 100%-mempool-standard P2WSH (`0x00 0x20 <sha256(witnessScript)>`, `2,686 B`, `201 ops`
    at L64/L72/L80/L88), seals every vault at rest under `vault: 2` AEAD encryption, and gates every
    spend on the external atomic `OtsSpendLedger` BEFORE solving begins.
    """

    def __init__(
        self,
        *,
        vault_dir: Path,
        network: str,
        level: int = 80,
        test_limits: bool = False,
        account: int = 0,
        pqsb_app_dir: Optional[Path] = None,
        ots_ledger_path: Optional[Path] = None,
        scrypt_n: int = N_DEFAULT,
    ) -> None:
        self.vault_dir = Path(vault_dir)
        harden_dir_permissions(self.vault_dir)
        self.network = network
        self.level = int(level)
        self.test_limits = bool(test_limits)
        self.account = int(account)
        self.pqsb_app_dir = pqsb_app_dir
        self.scrypt_n = int(scrypt_n)
        self.seed_file = self.vault_dir / "hd_segwit_master_seed.vault.json"
        self.queue_index_file = self.vault_dir / "segwit_queue_state.json"
        self.ots_ledger = OtsSpendLedger(ots_ledger_path or (self.vault_dir / "ots_spend_ledger.json"))
        self._qsb = _import_qsb2_segwit(pqsb_app_dir)

        _, _, p2wsh_tags, _, _, _, _, _ = self._qsb
        if self.level not in p2wsh_tags.LEVELS:
            raise ValueError(f"unsupported SegWit PQSB p2wsh_tags level {self.level}")
        if self.network == "main" and self.test_limits:
            raise ValueError("test_limits=True is strictly prohibited on Bitcoin mainnet")

    def initialize_seed(self, passphrase: str, *, seed_bytes: Optional[bytes] = None) -> Path:
        """Create and seal the encrypted HD master seed (`vault: 2`) for SegWit PQSB vaults."""
        if self.seed_file.exists():
            raise VaultError(f"SegWit HD seed already exists at {self.seed_file}")
        raw_seed = bytearray(seed_bytes if seed_bytes is not None else os.urandom(32))
        if len(raw_seed) != 32:
            zeroize(raw_seed)
            raise ValueError("HD master seed must be 32 bytes")
        try:
            seed_fp = hashlib.sha256(b"TL-PQSB-SEGWIT-SEED-FP" + bytes(raw_seed)).hexdigest()
            payload = {
                "schema": "tl-pqsb-segwit-hd-seed-v1",
                "profile": PROFILE_SEGWIT_P2WSH_TAGS_V1,
                "network": self.network,
                "account": self.account,
                "level": self.level,
                "test_limits": self.test_limits,
                "seed_hex": bytes(raw_seed).hex(),
                "vault_id": f"hdsegwit_{seed_fp}",
            }
            write_sealed_vault_file(
                self.seed_file,
                payload,
                passphrase,
                vault_id=f"hdsegwit_{seed_fp}",
                network=self.network,
                derivation_index=0,
                kind="pqsb-segwit-hd-seed",
                n=self.scrypt_n,
            )
            self._save_queue_state({"next_index": 0, "derived": {}})
            return self.seed_file
        finally:
            zeroize(raw_seed)

    def _load_queue_state(self) -> Dict[str, Any]:
        if not self.queue_index_file.exists():
            return {"next_index": 0, "derived": {}}
        with open(self.queue_index_file, "r", encoding="utf-8") as handle:
            return json.load(handle)

    def _save_queue_state(self, state: Dict[str, Any]) -> None:
        from hardened_vault import atomic_write_secret_json

        atomic_write_secret_json(self.queue_index_file, state)

    def _derive_tag_lock_from_seed(self, seed_bytes: bytes, index: int):
        """Deterministically construct an upstream `qsb2.p2wsh_tags.TagLock` without modifying its script."""
        _, ecc, p2wsh_tags, _, predicate, _, _, _ = self._qsb
        default_limits, n_count, sched, sizes, cap = p2wsh_tags.LEVELS[self.level]
        limits = (59,) * len(default_limits) if self.test_limits else default_limits

        info = (
            f"TL-PQSB-P2WSH-TAGS-V1|{self.network}|acct={self.account}|"
            f"level={self.level}|test={int(self.test_limits)}|idx={index}"
        ).encode("ascii")
        stream = _DeterministicStream(seed_bytes, info)

        L = predicate.bounds(max(limits))[1]
        lo, hi = L + 1, (ecc.N - 1) // 2 - L
        width = (hi - lo + 1) // n_count
        spread = width - 2 * L - 1
        if spread < (1 << 200):
            raise ValueError("SegWit PQSB scalar cell width too narrow")
        cells = list(range(n_count))
        stream.shuffle(cells)
        scalars = [lo + c * width + stream.randbelow(spread) for c in cells]
        cosig_key = 1 + stream.randbelow(ecc.N - 1)
        return p2wsh_tags.TagLock(scalars, cosig_key, limits, sched, sizes, cap)

    def _vault_path(self, index: int) -> Path:
        return self.vault_dir / f"w{index:04d}.vault.json"

    def derive_vault(self, index: int, passphrase: str) -> DerivedSegWitVaultRecord:
        """Derive and seal standard SegWit PQSB (`p2wsh_tags`) vault `W_{index}` under `vault: 2` encryption."""
        _, _, p2wsh_tags, _, _, _, _, qsb_tx = self._qsb
        seed_doc = read_sealed_vault_file(
            self.seed_file,
            passphrase,
            expected_network=self.network,
            require_encrypted=True,
        )
        seed_buf = bytearray(bytes.fromhex(seed_doc["seed_hex"]))
        try:
            lock = self._derive_tag_lock_from_seed(bytes(seed_buf), index)
        finally:
            zeroize(seed_buf)

        if len(lock.script) > 3600 or lock.ops() > 201:
            raise VaultError(
                f"SegWit PQSB witnessScript exceeds standardness limit: {len(lock.script)} B, {lock.ops()} ops"
            )
        vid = pqsb_segwit_vault_id(lock.script)
        spk = p2wsh_script_pubkey(lock.script)
        addr = qsb_tx.p2wsh_address(self.network, lock.script)
        lock_doc = p2wsh_tags.to_json(lock, self.network)
        lock_doc["vault_id"] = vid
        lock_doc["profile"] = PROFILE_SEGWIT_P2WSH_TAGS_V1
        lock_doc["derivation_index"] = index
        lock_doc["level"] = self.level
        lock_doc["test_limits"] = self.test_limits
        lock_doc["bech32_address"] = addr

        vpath = self._vault_path(index)
        if not vpath.exists():
            write_sealed_vault_file(
                vpath,
                lock_doc,
                passphrase,
                vault_id=vid,
                network=self.network,
                derivation_index=index,
                kind="pqsb-segwit-tags-vault",
                n=self.scrypt_n,
            )

        state = self._load_queue_state()
        state["derived"][str(index)] = {
            "index": index,
            "vault_id": vid,
            "profile": PROFILE_SEGWIT_P2WSH_TAGS_V1,
            "witness_script_hex": lock.script.hex(),
            "script_pubkey_hex": spk.hex(),
            "bech32_address": addr,
            "cosig_pubkey_hex": lock.pub.hex(),
            "level": self.level,
            "limits": list(lock.D),
            "schedule": lock.sched,
            "joins": lock.sizes,
            "cutoff": int(lock.cutoff),
            "commitment_count": int(lock.n),
            "op_count": int(lock.ops()),
            "test_limits": self.test_limits,
            "vault_file": vpath.name,
        }
        if index >= state["next_index"]:
            state["next_index"] = index + 1
        self._save_queue_state(state)

        return DerivedSegWitVaultRecord(
            index=index,
            vault_id=vid,
            profile=PROFILE_SEGWIT_P2WSH_TAGS_V1,
            witness_script=lock.script,
            script_pubkey=spk,
            bech32_address=addr,
            cosig_pubkey=lock.pub,
            level=self.level,
            limits=tuple(lock.D),
            schedule=lock.sched,
            joins=lock.sizes,
            cutoff=int(lock.cutoff),
            commitment_count=int(lock.n),
            op_count=int(lock.ops()),
            test_limits=self.test_limits,
            vault_file=vpath,
        )

    def _record_from_meta(self, meta: Dict[str, Any]) -> DerivedSegWitVaultRecord:
        return DerivedSegWitVaultRecord(
            index=int(meta["index"]),
            vault_id=meta["vault_id"],
            profile=meta["profile"],
            witness_script=bytes.fromhex(meta["witness_script_hex"]),
            script_pubkey=bytes.fromhex(meta["script_pubkey_hex"]),
            bech32_address=meta["bech32_address"],
            cosig_pubkey=bytes.fromhex(meta["cosig_pubkey_hex"]),
            level=int(meta["level"]),
            limits=tuple(int(x) for x in meta["limits"]),
            schedule=meta["schedule"],
            joins=meta["joins"],
            cutoff=int(meta["cutoff"]),
            commitment_count=int(meta["commitment_count"]),
            op_count=int(meta["op_count"]),
            test_limits=bool(meta["test_limits"]),
            vault_file=self.vault_dir / meta["vault_file"],
        )

    def ensure_pre_derived_reserve(
        self, passphrase: str, *, min_ready: int = 2
    ) -> List[DerivedSegWitVaultRecord]:
        """Ensure at least `min_ready` fresh unconsumed SegWit PQSB vaults are pre-derived."""
        state = self._load_queue_state()
        ready: List[DerivedSegWitVaultRecord] = []
        for idx_str in sorted(state["derived"].keys(), key=int):
            meta = state["derived"][idx_str]
            if not self.ots_ledger.is_vault_consumed(meta["vault_id"]):
                ready.append(self._record_from_meta(meta))
        while len(ready) < min_ready:
            next_idx = self._load_queue_state()["next_index"]
            ready.append(self.derive_vault(next_idx, passphrase))
        return ready

    def next_fresh_vault(
        self, passphrase: str, *, exclude_vault_ids: Iterable[str] = ()
    ) -> DerivedSegWitVaultRecord:
        excluded = set(exclude_vault_ids)
        ready = self.ensure_pre_derived_reserve(passphrase, min_ready=len(excluded) + 2)
        for rec in ready:
            if rec.vault_id not in excluded and not self.ots_ledger.is_vault_consumed(rec.vault_id):
                return rec
        next_idx = self._load_queue_state()["next_index"]
        return self.derive_vault(next_idx, passphrase)

    def _load_lock_for_spend(self, vault_file: Path, expected_vault_id: str, passphrase: str):
        _, _, p2wsh_tags, _, _, _, _, _ = self._qsb
        doc = read_sealed_vault_file(
            vault_file,
            passphrase,
            expected_vault_id=expected_vault_id,
            expected_network=self.network,
            require_encrypted=True,
        )
        lock = p2wsh_tags.from_json(doc)
        actual_vid = pqsb_segwit_vault_id(lock.script)
        if actual_vid != expected_vault_id:
            raise VaultError(f"decrypted SegWit lock mismatch: {actual_vid} != {expected_vault_id}")
        return lock


# ---------------------------------------------------------------- Direct-to-Miner Relay Wrapper


class DirectMinerRelayError(RuntimeError):
    """Raised when a bare PQSB-Legacy tx attempts public broadcast, a timelocked leg uses a
    non-standard profile, or miner relay fails."""


def enforce_unwind_profile(profile: str, *, timelocked_unwind: bool) -> None:
    """Fail-closed policy guardrail mirroring Rust `TimelockedLegRequiresStandardProfile`."""
    if timelocked_unwind and profile == PROFILE_LEGACY_BARE_V1:
        raise DirectMinerRelayError(
            "TimelockedLegRequiresStandardProfile: bare PQSB-Legacy (`legacy-bare-v1`) is "
            "forbidden on timelocked settlement or challenge-window legs. "
            "use standard SegWit PQSB (`segwit-p2wsh-tags-v1`)"
        )
    if profile not in (PROFILE_LEGACY_BARE_V1, PROFILE_SEGWIT_P2WSH_TAGS_V1):
        raise DirectMinerRelayError(f"unsupported PQSB custody profile: {profile}")


class DirectMinerRelay:
    """Direct-to-miner & standard-mempool submission wrapper with independent OTS anti-leak guard.

    - Bare PQSB-Legacy (`pqsb1_...`) transactions are NEVER allowed to hit public mempool
      (`sendrawtransaction`).
    - Standard SegWit PQSB (`pqsbw1_...`, `p2wsh_tags`) transactions CAN broadcast over standard
      public mempool (`sendrawtransaction`) OR optional private direct-to-miner relay.
    - Maintains its own persistent `OtsSpendLedger` so even a compromised/bypassed signer cannot
      broadcast a conflicting second spend of any PQSB vault.
    - Supports `private_relay_rollovers=True` to route secp256k1 2-of-2 P2WSH `C_i -> C_{i+1}`
      rollovers through the same private miner transport (preventing mempool pubkey exposure).
    """

    def __init__(
        self,
        *,
        relay_ledger_path: Path,
        transport: str = "dry_run",
        private_relay_rollovers: bool = True,
        slipstream_url: Optional[str] = None,
        slipstream_api_key: Optional[str] = None,
        regtest_submit_fn: Optional[Callable[[List[str], bool], Dict[str, Any]]] = None,
        public_broadcast_fn: Optional[Callable[[str], str]] = None,
    ) -> None:
        self.ots_ledger = OtsSpendLedger(relay_ledger_path)
        self.transport = transport
        self.private_relay_rollovers = bool(private_relay_rollovers)
        self.slipstream_url = slipstream_url
        self.slipstream_api_key = slipstream_api_key
        self.regtest_submit_fn = regtest_submit_fn
        self.public_broadcast_fn = public_broadcast_fn
        self.audit_log: List[Dict[str, Any]] = []

    def submit_pqsb_tx(
        self,
        *,
        vault_id: str,
        outpoint: str,
        txid: str,
        raw_hex: str,
        cpfp_child_raw_hex: Optional[str] = None,
        allow_public_mempool: bool = False,
    ) -> Dict[str, Any]:
        """Submit a non-standard bare PQSB-Legacy transaction exclusively via direct-to-miner relay."""
        if allow_public_mempool:
            raise DirectMinerRelayError(
                "policy refusal: bare PQSB-Legacy transactions must NEVER use public mempool broadcast"
            )
        raw_bytes = bytes.fromhex(raw_hex)
        raw_digest = hashlib.sha256(raw_bytes).hexdigest()

        # Independent relay-layer OTS anti-leak guard.
        self.ots_ledger.record_relay_submission(
            vault_id=vault_id,
            outpoint=outpoint,
            txid=txid.lower(),
            relay_channel=self.transport,
            raw_tx_sha256=raw_digest,
        )

        package = [raw_hex] + ([cpfp_child_raw_hex] if cpfp_child_raw_hex else [])
        receipt = self._dispatch_direct(package, label="pqsb_bare_legacy")
        record = {
            "kind": "pqsb_bare_legacy",
            "vault_id": vault_id,
            "outpoint": outpoint,
            "txid": txid.lower(),
            "transport": self.transport,
            "package_len": len(package),
            "receipt": receipt,
        }
        self.audit_log.append(record)
        return record

    def submit_segwit_pqsb_tx(
        self,
        *,
        vault_id: str,
        outpoint: str,
        txid: str,
        raw_hex: str,
        use_public_mempool: bool = True,
        cpfp_child_raw_hex: Optional[str] = None,
    ) -> Dict[str, Any]:
        """Submit a standard SegWit PQSB (`p2wsh_tags`, `pqsbw1_...`) transaction via standard
        public mempool (`sendrawtransaction`) or optional private direct-to-miner relay."""
        if not vault_id.startswith(PQSB_SEGWIT_VAULT_ID_PREFIX):
            raise DirectMinerRelayError(
                f"policy refusal: submit_segwit_pqsb_tx requires standard SegWit vault ID (`pqsbw1_...`), got {vault_id}"
            )
        raw_bytes = bytes.fromhex(raw_hex)
        raw_digest = hashlib.sha256(raw_bytes).hexdigest()
        route_label = "public_mempool" if use_public_mempool else f"direct:{self.transport}"

        # Independent relay-layer OTS anti-leak guard.
        self.ots_ledger.record_relay_submission(
            vault_id=vault_id,
            outpoint=outpoint,
            txid=txid.lower(),
            relay_channel=route_label,
            raw_tx_sha256=raw_digest,
        )

        if use_public_mempool:
            if self.public_broadcast_fn is None:
                receipt: Dict[str, Any] = {"status": "dry_run_public_mempool", "txid": txid.lower()}
            else:
                broadcast_txid = self.public_broadcast_fn(raw_hex)
                receipt = {"status": "public_mempool_accepted", "txid": broadcast_txid}
            package_len = 1
        else:
            package = [raw_hex] + ([cpfp_child_raw_hex] if cpfp_child_raw_hex else [])
            receipt = self._dispatch_direct(package, label="pqsb_segwit_tags_private")
            package_len = len(package)

        record = {
            "kind": "pqsb_segwit_tags",
            "profile": PROFILE_SEGWIT_P2WSH_TAGS_V1,
            "vault_id": vault_id,
            "outpoint": outpoint,
            "txid": txid.lower(),
            "route": route_label,
            "public_mempool": bool(use_public_mempool),
            "package_len": package_len,
            "receipt": receipt,
        }
        self.audit_log.append(record)
        return record

    def submit_channel_rollover(
        self,
        *,
        txid: str,
        raw_hex: str,
        force_private: Optional[bool] = None,
    ) -> Dict[str, Any]:
        """Submit a secp256k1 2-of-2 P2WSH `C_i -> C_{i+1}` rollover via private relay or public mempool."""
        use_private = self.private_relay_rollovers if force_private is None else bool(force_private)
        if use_private:
            receipt = self._dispatch_direct([raw_hex], label="channel_rollover_private")
            route = f"direct:{self.transport}"
        else:
            if self.public_broadcast_fn is None:
                receipt = {"status": "dry_run_public_mempool", "txid": txid.lower()}
            else:
                broadcast_txid = self.public_broadcast_fn(raw_hex)
                receipt = {"status": "public_mempool_accepted", "txid": broadcast_txid}
            route = "public_mempool"

        record = {
            "kind": "channel_rollover",
            "txid": txid.lower(),
            "route": route,
            "private_relay": use_private,
            "receipt": receipt,
        }
        self.audit_log.append(record)
        return record

    def _dispatch_direct(self, raw_hex_package: List[str], *, label: str) -> Dict[str, Any]:
        if self.transport == "regtest_miner":
            if self.regtest_submit_fn is None:
                raise DirectMinerRelayError("regtest_miner transport requires regtest_submit_fn")
            return self.regtest_submit_fn(raw_hex_package, True)

        if self.transport == "slipstream":
            if not self.slipstream_url:
                raise DirectMinerRelayError("slipstream transport requires slipstream_url")
            body = json.dumps({"transactions": raw_hex_package, "label": label}).encode("utf-8")
            headers = {"Content-Type": "application/json"}
            if self.slipstream_api_key:
                headers["Authorization"] = f"Bearer {self.slipstream_api_key}"
            req = urllib.request.Request(self.slipstream_url, data=body, headers=headers, method="POST")
            with urllib.request.urlopen(req, timeout=30) as resp:
                return {"status": resp.status, "body": resp.read().decode("utf-8", errors="replace")}

        if self.transport == "dry_run":
            return {"status": "dry_run_direct_miner_accepted", "tx_count": len(raw_hex_package), "label": label}

        raise DirectMinerRelayError(f"unsupported direct-to-miner transport: {self.transport}")


def check_sanitized_env_helper() -> Dict[str, str]:
    """Export helper for callers launching external native PQSB C/CUDA solvers safely."""
    return sanitized_subprocess_env()
