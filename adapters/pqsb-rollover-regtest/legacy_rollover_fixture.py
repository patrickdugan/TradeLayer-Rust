"""Historical bare script fixtures for the isolated rollover regression suite only."""
from __future__ import annotations

import hashlib
import json
import os
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Dict, Iterable, List, Optional, Sequence, Tuple

from hardened_vault import (
    N_DEFAULT, OtsSpendLedger, OtsViolationError, VaultError, harden_dir_permissions,
    read_sealed_vault_file, write_sealed_vault_file, zero_and_unlink, zeroize,
)
from pqsb_bridge import (
    P2A_DEFAULT_SATS, P2A_SCRIPT_PUBKEY, _DeterministicStream, encode_positional_commit_payload,
    encode_positional_withdrawal_payload, op_return_script, pqsb_vault_id,
)


def _import_qsb2(pqsb_app_dir: Optional[Path] = None):
    """Load upstream `qsb2` as a strictly read-only black-box module."""
    candidate = pqsb_app_dir or os.environ.get("PQSB_IMPLEMENTATION_APP")
    if candidate:
        p = str(Path(candidate).resolve())
        if p not in sys.path:
            sys.path.insert(0, p)
    from qsb2 import cli as qsb_cli  # type: ignore
    from qsb2 import ecc as qsb_ecc  # type: ignore
    from qsb2 import legacy_four as qsb_legacy_four  # type: ignore
    from qsb2 import model as qsb_model  # type: ignore
    from qsb2 import predicate as qsb_predicate  # type: ignore
    from qsb2 import script as qsb_script  # type: ignore
    from qsb2 import tx as qsb_tx  # type: ignore

    return qsb_cli, qsb_ecc, qsb_legacy_four, qsb_model, qsb_predicate, qsb_script, qsb_tx


@dataclass(frozen=True)
class DerivedVaultRecord:
    index: int
    vault_id: str
    script_pubkey: bytes
    cosig_pubkey: bytes
    level: int
    D: Tuple[int, int, int, int]
    op_count: int
    vault_file: Path


class HdPqsbVaultQueue:
    """Encrypted HD PQSB-Legacy vault queue + black-box Espresso solver bridge.

    Pre-derives `V_{n+1}` ahead of every `Commit` (`vout[1]`) and `Withdraw` (`vout[0]`),
    persists every derived lock under hardened `vault: 2` AEAD encryption, and enforces
    atomic OTS anti-leak guards BEFORE calling upstream `qsb2` to solve a spend.
    """

    def __init__(
        self,
        *,
        vault_dir: Path,
        network: str,
        level: int = 124,
        D: Optional[Tuple[int, int, int, int]] = None,
        account: int = 0,
        pqsb_app_dir: Optional[Path] = None,
        ots_ledger_path: Optional[Path] = None,
        scrypt_n: int = N_DEFAULT,
    ) -> None:
        if network != "regtest":
            raise VaultError("historical rollover fixtures require regtest")
        self.vault_dir = Path(vault_dir)
        harden_dir_permissions(self.vault_dir)
        self.network = network
        self.level = int(level)
        self.D = tuple(D) if D is not None else None
        self.account = int(account)
        self.pqsb_app_dir = pqsb_app_dir
        self.scrypt_n = int(scrypt_n)
        self.seed_file = self.vault_dir / "hd_master_seed.vault.json"
        self.queue_index_file = self.vault_dir / "queue_state.json"
        self.ots_ledger = OtsSpendLedger(ots_ledger_path or (self.vault_dir / "ots_spend_ledger.json"))
        self._qsb = _import_qsb2(pqsb_app_dir)

        _, _, legacy_four, _, _, _, _ = self._qsb
        if self.level not in legacy_four.LEVELS:
            raise ValueError(f"unsupported PQSB-Legacy level {self.level}")

    def initialize_seed(self, passphrase: str, *, seed_bytes: Optional[bytes] = None) -> Path:
        """Create and seal the encrypted HD master seed (`vault: 2`)."""
        if self.seed_file.exists():
            raise VaultError(f"HD seed already exists at {self.seed_file}")
        raw_seed = bytearray(seed_bytes if seed_bytes is not None else os.urandom(32))
        if len(raw_seed) != 32:
            zeroize(raw_seed)
            raise ValueError("HD master seed must be 32 bytes")
        try:
            seed_fp = hashlib.sha256(b"TL-PQSB-SEED-FP" + bytes(raw_seed)).hexdigest()
            payload = {
                "schema": "tl-pqsb-hd-seed-v1",
                "network": self.network,
                "account": self.account,
                "level": self.level,
                "D": list(self.D) if self.D is not None else None,
                "seed_hex": bytes(raw_seed).hex(),
                "vault_id": f"hdseed_{seed_fp}",
            }
            write_sealed_vault_file(
                self.seed_file,
                payload,
                passphrase,
                vault_id=f"hdseed_{seed_fp}",
                network=self.network,
                derivation_index=0,
                kind="pqsb-hd-seed",
                n=self.scrypt_n,
            )
            self._save_queue_state({"next_index": 0, "derived": {}, "pre_derived_reserve": []})
            return self.seed_file
        finally:
            zeroize(raw_seed)

    def _load_queue_state(self) -> Dict[str, Any]:
        if not self.queue_index_file.exists():
            return {"next_index": 0, "derived": {}, "pre_derived_reserve": []}
        with open(self.queue_index_file, "r", encoding="utf-8") as handle:
            return json.load(handle)

    def _save_queue_state(self, state: Dict[str, Any]) -> None:
        from hardened_vault import atomic_write_secret_json

        atomic_write_secret_json(self.queue_index_file, state)

    def _derive_lock_from_seed(self, seed_bytes: bytes, index: int):
        """Deterministically construct an upstream `qsb2.legacy_four.Lock` without modifying its script."""
        _, ecc, legacy_four, _, predicate, script_mod, _ = self._qsb
        default_d, t, K, Ns = legacy_four.LEVELS[self.level]
        D = self.D if self.D is not None else default_d

        info = (
            f"TL-PQSB-LEGACY-FOUR-V1|{self.network}|acct={self.account}|"
            f"level={self.level}|D={','.join(map(str, D))}|idx={index}"
        ).encode("ascii")
        stream = _DeterministicStream(seed_bytes, info)

        L = predicate.bounds(max(D))[1]
        lo, hi = L + 1, (ecc.N - 1) // 2 - L
        seen = set()
        vectors: List[List[int]] = []
        for n_count in Ns:
            width = (hi - lo + 1) // n_count
            if width - 2 * L - 1 < (1 << 200):
                raise ValueError("PQSB scalar cell width too narrow")
            cells = list(range(n_count))
            stream.shuffle(cells)
            vec: List[int] = []
            for cell in cells:
                while True:
                    s = lo + cell * width + stream.randbelow(width - 2 * L - 1)
                    h = hashlib.sha1(ecc.der(predicate.r, s)).digest()
                    if not script_mod.is_strict_der(h) and h not in seen:
                        break
                seen.add(h)
                vec.append(s)
            vectors.append(vec)

        xs: List[bytes] = []
        while len(xs) < K:
            x = stream.read(32)
            c = script_mod.hash160(hashlib.sha256(x).digest())
            if not script_mod.is_strict_der(c) and c not in seen:
                xs.append(x)
                seen.add(c)

        cosig_key = 1 + stream.randbelow(ecc.N - 1)
        return legacy_four.Lock(D, t, vectors, xs, cosig_key)

    def _vault_path(self, index: int) -> Path:
        return self.vault_dir / f"v{index:04d}.vault.json"

    def derive_vault(self, index: int, passphrase: str) -> DerivedVaultRecord:
        """Derive and seal PQSB-Legacy vault `V_{index}` under `vault: 2` encryption."""
        _, _, legacy_four, _, _, _, _ = self._qsb
        seed_doc = read_sealed_vault_file(
            self.seed_file,
            passphrase,
            expected_network=self.network,
            require_encrypted=True,
        )
        seed_buf = bytearray(bytes.fromhex(seed_doc["seed_hex"]))
        try:
            lock = self._derive_lock_from_seed(bytes(seed_buf), index)
        finally:
            zeroize(seed_buf)

        vid = pqsb_vault_id(lock.script)
        lock_doc = legacy_four.to_json(lock, self.network)
        lock_doc["vault_id"] = vid
        lock_doc["derivation_index"] = index
        lock_doc["level"] = self.level

        vpath = self._vault_path(index)
        if not vpath.exists():
            write_sealed_vault_file(
                vpath,
                lock_doc,
                passphrase,
                vault_id=vid,
                network=self.network,
                derivation_index=index,
                kind="pqsb-legacy-vault",
                n=self.scrypt_n,
            )

        state = self._load_queue_state()
        state["derived"][str(index)] = {
            "index": index,
            "vault_id": vid,
            "script_pubkey_hex": lock.script.hex(),
            "cosig_pubkey_hex": lock.pub.hex(),
            "level": self.level,
            "D": list(lock.D),
            "op_count": lock.ops(),
            "vault_file": vpath.name,
        }
        if index >= state["next_index"]:
            state["next_index"] = index + 1
        self._save_queue_state(state)

        return DerivedVaultRecord(
            index=index,
            vault_id=vid,
            script_pubkey=lock.script,
            cosig_pubkey=lock.pub,
            level=self.level,
            D=tuple(lock.D),
            op_count=lock.ops(),
            vault_file=vpath,
        )

    def ensure_pre_derived_reserve(self, passphrase: str, *, min_ready: int = 2) -> List[DerivedVaultRecord]:
        """Ensure at least `min_ready` fresh unconsumed PQSB-Legacy vaults are pre-derived."""
        state = self._load_queue_state()
        ready: List[DerivedVaultRecord] = []
        for idx_str in sorted(state["derived"].keys(), key=int):
            meta = state["derived"][idx_str]
            if not self.ots_ledger.is_vault_consumed(meta["vault_id"]):
                ready.append(
                    DerivedVaultRecord(
                        index=int(meta["index"]),
                        vault_id=meta["vault_id"],
                        script_pubkey=bytes.fromhex(meta["script_pubkey_hex"]),
                        cosig_pubkey=bytes.fromhex(meta["cosig_pubkey_hex"]),
                        level=int(meta["level"]),
                        D=tuple(meta["D"]),
                        op_count=int(meta["op_count"]),
                        vault_file=self.vault_dir / meta["vault_file"],
                    )
                )
        while len(ready) < min_ready:
            next_idx = self._load_queue_state()["next_index"]
            ready.append(self.derive_vault(next_idx, passphrase))
        return ready

    def next_fresh_vault(self, passphrase: str, *, exclude_vault_ids: Iterable[str] = ()) -> DerivedVaultRecord:
        """Return the next unconsumed pre-derived vault (and replenish queue ahead of spend)."""
        excluded = set(exclude_vault_ids)
        ready = self.ensure_pre_derived_reserve(passphrase, min_ready=len(excluded) + 2)
        for rec in ready:
            if rec.vault_id not in excluded and not self.ots_ledger.is_vault_consumed(rec.vault_id):
                return rec
        next_idx = self._load_queue_state()["next_index"]
        return self.derive_vault(next_idx, passphrase)

    def _load_lock_for_spend(self, vault_file: Path, expected_vault_id: str, passphrase: str):
        _, _, legacy_four, _, _, _, _ = self._qsb
        doc = read_sealed_vault_file(
            vault_file,
            passphrase,
            expected_vault_id=expected_vault_id,
            expected_network=self.network,
            require_encrypted=True,
        )
        lock = legacy_four.from_json(doc)
        actual_vid = pqsb_vault_id(lock.script)
        if actual_vid != expected_vault_id:
            raise VaultError(f"decrypted lock script mismatch: {actual_vid} != {expected_vault_id}")
        return lock

    def _scrub_job_dir(self, vault_file: Path) -> None:
        jobs_dir = Path(str(vault_file) + ".jobs")
        if jobs_dir.is_dir():
            for child in jobs_dir.iterdir():
                zero_and_unlink(child)
            try:
                jobs_dir.rmdir()
            except OSError:
                pass

    def sign_single_use_spend(
        self,
        *,
        vault_record: DerivedVaultRecord,
        funding_txid: str,
        funding_vout: int,
        outputs: Sequence[Tuple[int, bytes]],
        passphrase: str,
        purpose: str,
        solver_how: str = "python",
        log: Callable[[str], None] = lambda _msg: None,
    ) -> Dict[str, Any]:
        """Sign a single-use bare PQSB-Legacy transaction via upstream `qsb2` black-box solver.

        HARD INVARIANT: Reserves the OTS slot in `self.ots_ledger` BEFORE invoking the solver.
        Any second attempt on the same `vault_id` or `outpoint` raises `OtsViolationError`
        even if the caller restored an earlier vault backup file!
        """
        if self.network != "regtest":
            raise VaultError("historical bare rollover fixture is regtest only")
        qsb_cli, _, _, qsb_model, _, qsb_script, _ = self._qsb
        outpoint_str = f"{funding_txid.lower()}:{int(funding_vout)}"
        dest_digest = hashlib.sha256(
            b"".join(int(sats).to_bytes(8, "little") + spk for sats, spk in outputs)
        ).hexdigest()

        # Refuse reusing the spent vault script in any output (V_2 != V_1, V_3 != V_2).
        for idx, (_sats, spk) in enumerate(outputs):
            if spk == vault_record.script_pubkey:
                raise OtsViolationError(
                    f"OTS anti-leak refusal: output[{idx}] reuses spent PQSB vault {vault_record.vault_id}"
                )

        # ATOMIC OTS RESERVATION BEFORE SOLVING BEGINS
        self.ots_ledger.reserve_before_solve(
            vault_id=vault_record.vault_id,
            outpoint=outpoint_str,
            purpose=purpose,
            destination_digest=dest_digest,
        )

        # Ensure child solver processes cannot inherit vault passphrases via env.
        old_env_phrase = os.environ.pop("QSB2_PASSPHRASE", None)
        try:
            lock = self._load_lock_for_spend(vault_record.vault_file, vault_record.vault_id, passphrase)
            tx, sol = qsb_cli.legacy_build_spend(
                lock,
                (funding_txid.lower(), int(funding_vout)),
                list(outputs),
                log=log,
                how=solver_how,
            )
            raw_bytes = tx.serialize()
            raw_hex = raw_bytes.hex()
            txid = tx.txid()

            # Verify witness with upstream qsb2 script model before returning.
            stack = [qsb_script.push_value(o, it) for o, it in qsb_script.parse(tx.inputs[0].script_sig)]
            ok, why, peak = qsb_model.run(lock.script, stack, tx, 0)
            if not ok:
                raise RuntimeError(f"upstream qsb2 model rejected signed PQSB-Legacy spend: {why}")

            self.ots_ledger.mark_signed(
                vault_id=vault_record.vault_id,
                outpoint=outpoint_str,
                txid=txid,
                raw_tx_sha256=hashlib.sha256(raw_bytes).hexdigest(),
            )
            return {
                "txid": txid,
                "raw_hex": raw_hex,
                "byte_len": len(raw_bytes),
                "vault_id": vault_record.vault_id,
                "outpoint": outpoint_str,
                "purpose": purpose,
                "model_verdict": why,
                "peak_stack": peak,
                "search_figures": getattr(tx, "search_figures", None),
                "selected_scalars": sol.get("pick"),
            }
        finally:
            self._scrub_job_dir(vault_record.vault_file)
            if old_env_phrase is not None:
                os.environ["QSB2_PASSPHRASE"] = old_env_phrase

    def sign_commit_tx(
        self,
        *,
        funding_vault: DerivedVaultRecord,
        funding_txid: str,
        funding_vout: int,
        funding_sats: int,
        channel_p2wsh_script: bytes,
        channel_sats: int,
        rotated_vault_v2: DerivedVaultRecord,
        rotated_vault_sats: int,
        property_id: int,
        amount_atoms: int,
        passphrase: str,
        p2a_sats: int = P2A_DEFAULT_SATS,
        pay_enabled: bool = False,
        solver_how: str = "python",
    ) -> Dict[str, Any]:
        """Construct & sign bare PQSB-Legacy `Commit`:
        `vin[0]=V_1`, `vout[0]=C_1 (P2WSH)`, `vout[1]=V_2 (bare PQSB)`, tail `OP_RETURN`, tail `P2A`.
        """
        if rotated_vault_v2.vault_id == funding_vault.vault_id:
            raise OtsViolationError("Commit rotated withdrawAuthority V_2 must be distinct from V_1")
        if len(channel_p2wsh_script) != 34 or channel_p2wsh_script[:2] != b"\x00\x20":
            raise ValueError("Commit vout[0] must be a 34-byte P2WSH scriptPubKey")

        fee = funding_sats - channel_sats - rotated_vault_sats - p2a_sats
        if fee < 0:
            raise ValueError(f"Commit outputs exceed funding input ({funding_sats} sats)")

        payload = encode_positional_commit_payload(property_id, amount_atoms, pay_enabled=pay_enabled)
        outputs: List[Tuple[int, bytes]] = [
            (channel_sats, channel_p2wsh_script),
            (rotated_vault_sats, rotated_vault_v2.script_pubkey),
            (0, op_return_script(payload)),
        ]
        if p2a_sats > 0:
            outputs.append((p2a_sats, P2A_SCRIPT_PUBKEY))

        result = self.sign_single_use_spend(
            vault_record=funding_vault,
            funding_txid=funding_txid,
            funding_vout=funding_vout,
            outputs=outputs,
            passphrase=passphrase,
            purpose=f"commit_prop_{property_id}",
            solver_how=solver_how,
        )
        result["fee_sats"] = fee
        result["p2a_vout"] = 3 if p2a_sats > 0 else None
        result["withdraw_authority_v2"] = rotated_vault_v2.vault_id
        result["op_return_ascii"] = payload.decode("ascii")
        return result

    def sign_withdraw_tx(
        self,
        *,
        authority_vault_v2: DerivedVaultRecord,
        funding_txid: str,
        funding_vout: int,
        funding_sats: int,
        destination_vault_v3: DerivedVaultRecord,
        destination_sats: int,
        withdraw_all: bool,
        property_id: int,
        amount_atoms: int,
        column: str,
        passphrase: str,
        p2a_sats: int = P2A_DEFAULT_SATS,
        solver_how: str = "python",
    ) -> Dict[str, Any]:
        """Construct & sign bare PQSB-Legacy `Withdraw`:
        `vin[0]=V_2`, `vout[0]=V_3 (fresh bare PQSB)`, tail `OP_RETURN`, tail `P2A`.
        """
        if destination_vault_v3.vault_id == authority_vault_v2.vault_id:
            raise OtsViolationError("Withdraw destination vault V_3 must be distinct from V_2")

        fee = funding_sats - destination_sats - p2a_sats
        if fee < 0:
            raise ValueError(f"Withdraw outputs exceed V_2 input ({funding_sats} sats)")

        payload = encode_positional_withdrawal_payload(
            withdraw_all=withdraw_all,
            property_id=property_id,
            amount_atoms=amount_atoms,
            column=column,
        )
        outputs: List[Tuple[int, bytes]] = [
            (destination_sats, destination_vault_v3.script_pubkey),
            (0, op_return_script(payload)),
        ]
        if p2a_sats > 0:
            outputs.append((p2a_sats, P2A_SCRIPT_PUBKEY))

        result = self.sign_single_use_spend(
            vault_record=authority_vault_v2,
            funding_txid=funding_txid,
            funding_vout=funding_vout,
            outputs=outputs,
            passphrase=passphrase,
            purpose=f"withdraw_prop_{property_id}_col_{column}",
            solver_how=solver_how,
        )
        result["fee_sats"] = fee
        result["p2a_vout"] = 2 if p2a_sats > 0 else None
        result["destination_vault_v3"] = destination_vault_v3.vault_id
        result["op_return_ascii"] = payload.decode("ascii")
        return result
