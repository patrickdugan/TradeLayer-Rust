"""Pure EspressoVM Custody Controller gated on real ZK WHIR proofs (`shz-whir`)
incorporating the TradeLayer State Oracle and standard SegWit PQSB (`p2wsh_tags`).

Architecture & explicit security boundary:
- Canonical `TradeLayer-Rust` (`tradelayer-pqsb-rollover`) validates the State Oracle
  checkpoint (freshness, continuity, non-halted), exact `u128` conservation, ordered
  payout vector hash v2, theorem-backed soundness regime, and timelocked unwind
  standardness (`LegacyBareV1` refused with `TimelockedLegRequiresStandardProfile`).
- `build_espresso_whir_record` binds the Rust-validated `statementDigest`,
  `checkpointDigest`, `state_root_prev`, `state_root_next`, `orderedPayoutVectorHashV2`,
  residual SegWit PQSB vault commitment, funding outpoint, and conservation bounds into
  an exact `ESPQGCSTMTv1` binary record (`8` SHA-256 blocks, `576 B` public header).
- `ShzWhirClient` invokes pure-CPU `shz-whir-prover` (`--backend cpu`, `0 MiB` GPU VRAM)
  and verifies every `SHZW01` envelope in a **separate pure-CPU OS process**
  (`shz-whir-verifier verify --espresso-record ...`) with pinned VK SHA-256 and the
  4-layer theorem-backed soundness release gate.
- `EspressoWhirCustodyController` unlocks the hardened `vault: 2` SegWit PQSB
  (`p2wsh_tags`) vault via `OtsSpendLedger` ONLY after Rust validation, exact Bitcoin
  output matching, and separate pure-CPU WHIR verification all pass.
- All qualification flags (`fullReferenceParity`, `transitionProofComplete`,
  `ConsensusReady`, `custody_authorized`, `bitvm3_onchain_verified`) remain `false`.
"""

from __future__ import annotations

import hashlib
import json
import os
import struct
import subprocess
import tempfile
import time
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple

from hardened_vault import OtsViolationError, sanitized_subprocess_env
from pqsb_bridge import (
    DirectMinerRelay,
    DerivedSegWitVaultRecord,
    HdSegWitPqsbVaultQueue,
    PROFILE_LEGACY_BARE_V1,
    PROFILE_SEGWIT_P2WSH_TAGS_V1,
)

ESP_TAG = b"ESPQGCSTMTv1\x00\x00\x00\x00"
ESP_HEADER_BYTES = 36 * 16  # 576 bytes
REL_ESPRESSO_RELEASE_V1_ID = "shz/espresso-release-pqgc05/v1"
PAYOUT_VECTOR_V2_DOMAIN = b"TL-PAYOUT-VECTOR-V2|"


class WhirCustodyError(RuntimeError):
    """Base error for fail-closed EspressoVM WHIR custody gating."""


class TimelockedProfileRejectedError(WhirCustodyError):
    """Raised when bare Legacy PQSB is requested on a timelocked unwind/CET/challenge leg."""


class StateOracleRejectedError(WhirCustodyError):
    """Raised when the State Oracle checkpoint or Rust statement validation fails."""


class WhirProofRejectedError(WhirCustodyError):
    """Raised when separate pure-CPU `shz-whir-verifier` rejects an envelope or soundness gate."""

    def __init__(self, message: str, *, exit_code: int = 3, verifier_output: Optional[Dict[str, Any]] = None) -> None:
        super().__init__(message)
        self.exit_code = int(exit_code)
        self.verifier_output = verifier_output or {}


class OutputVectorMismatchError(WhirCustodyError):
    """Raised when proposed Bitcoin transaction outputs do not match the WHIR-committed vector."""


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


def _parse_last_json_object(stdout: str) -> Dict[str, Any]:
    text = stdout.strip()
    if not text:
        return {}
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        for line in reversed(text.splitlines()):
            s = line.strip()
            if s.startswith("{") and s.endswith("}"):
                try:
                    return json.loads(s)
                except json.JSONDecodeError:
                    continue
    return {"raw_stdout": text}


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
        if not self.prover_bin.is_file():
            raise FileNotFoundError(f"shz-whir-prover binary not found: {self.prover_bin}")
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
        parsed = _parse_last_json_object(res.stdout)
        parsed["wall_ms"] = round(wall_ms, 3)
        parsed["exit_code"] = res.returncode
        if res.returncode != 0 or parsed.get("status") != "proved":
            raise WhirProofRejectedError(
                f"shz-whir-prover failed (exit {res.returncode}): {parsed.get('error') or res.stderr.strip()}",
                exit_code=res.returncode,
                verifier_output=parsed,
            )
        return parsed

    def verify_espresso(
        self,
        *,
        envelope_path: Path,
        vk_path: Path,
        record_path: Path,
        expected_vk_sha256: Optional[str] = None,
        out_receipt_path: Optional[Path] = None,
    ) -> Tuple[int, Dict[str, Any]]:
        """Verify an `SHZW01` WHIR proof in a separate pure-CPU OS process (`shz-whir-verifier`)."""
        cmd = [
            str(self.verifier_bin),
            "verify",
            str(envelope_path),
            "--vk",
            str(vk_path),
            "--espresso-record",
            str(record_path),
        ]
        if expected_vk_sha256:
            cmd.extend(["--expected-vk-sha256", expected_vk_sha256])
        if out_receipt_path is not None:
            cmd.extend(["--out-receipt", str(out_receipt_path)])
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
        parsed = _parse_last_json_object(res.stdout)
        parsed["wall_ms"] = round(wall_ms, 3)
        parsed["exit_code"] = res.returncode
        if res.stderr.strip() and "error" not in parsed:
            parsed["stderr"] = res.stderr.strip()
        return res.returncode, parsed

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
        return res.returncode, _parse_last_json_object(res.stdout)

    def run_parser_controls(self, envelope_path: Path) -> Tuple[int, Dict[str, Any]]:
        res = subprocess.run(
            [str(self.verifier_bin), "parser-controls", str(envelope_path)],
            capture_output=True,
            text=True,
            env=sanitized_subprocess_env(),
            timeout=self.timeout_secs,
            check=False,
        )
        return res.returncode, _parse_last_json_object(res.stdout)


class EspressoWhirCustodyController:
    """Pure EspressoVM Custody Controller gated on compiled `TradeLayer-Rust` State Oracle
    validation + real separate-process pure-CPU ZK WHIR proof verification.

    Enforces fail-closed ordering:
      1. Timelocked unwind standardness & compiled Rust `validate_whir_settlement_statement`
      2. Exact Bitcoin output vector & residual SegWit PQSB vault match
      3. Deterministic `ESPQGCSTMTv1` reconstruction & separate pure-CPU `shz-whir-verifier`
         acceptance (with pinned VK SHA-256 and theorem-backed 4-layer soundness gate)
      4. ONLY THEN unlocks the `vault: 2` SegWit PQSB (`p2wsh_tags`) vault via `OtsSpendLedger`
         to sign the standard-policy settlement transaction!
    """

    def __init__(
        self,
        *,
        segwit_queue: HdSegWitPqsbVaultQueue,
        whir_client: ShzWhirClient,
        rust_validator_fn: Callable[[Dict[str, Any]], Dict[str, Any]],
        pinned_vk_sha256: Optional[str] = None,
        relay: Optional[DirectMinerRelay] = None,
    ) -> None:
        self.segwit_queue = segwit_queue
        self.whir_client = whir_client
        self.rust_validator_fn = rust_validator_fn
        self.pinned_vk_sha256 = pinned_vk_sha256
        self.relay = relay

    def validate_statement_via_rust(self, statement_req: Dict[str, Any]) -> Dict[str, Any]:
        """Validate settlement statement + State Oracle checkpoint via compiled `TradeLayer-Rust`."""
        req = dict(statement_req)
        req["cmd"] = "validate_whir_settlement_statement"
        resp = self.rust_validator_fn(req)
        if not resp.get("ok"):
            err_msg = str(resp.get("error", "unknown rust validation error"))
            if "TimelockedLegRequiresStandardProfile" in err_msg:
                raise TimelockedProfileRejectedError(err_msg)
            raise StateOracleRejectedError(err_msg)
        return resp

    def authorize_and_sign_settlement(
        self,
        *,
        statement_req: Dict[str, Any],
        funding_vault: DerivedSegWitVaultRecord,
        funding_txid: str,
        funding_vout: int,
        funding_sats: int,
        residual_vault: DerivedSegWitVaultRecord,
        proposed_outputs: Sequence[Tuple[int, bytes]],
        envelope_path: Path,
        vk_path: Path,
        passphrase: str,
        csv_delay_blocks: int = 144,
        dispute_window_blocks: int = 7,
        max_fee_sats: Optional[int] = None,
        purpose: str = "espresso_whir_oracle_settlement",
        solver_how: str = "python",
        broadcast_public_mempool: bool = False,
        out_receipt_path: Optional[Path] = None,
    ) -> Dict[str, Any]:
        """Execute all four fail-closed custody gates and sign the SegWit PQSB settlement tx."""
        # --- GATE 1: Compiled TradeLayer-Rust State Oracle + Conservation + Timelock Guardrail ---
        if (
            bool(statement_req.get("timelocked_unwind", True))
            and statement_req.get("residual_profile") == PROFILE_LEGACY_BARE_V1
        ):
            # Call through Rust as well so the Rust error path is exercised canonically.
            self.validate_statement_via_rust(statement_req)
            raise TimelockedProfileRejectedError(
                "TimelockedLegRequiresStandardProfile: bare Legacy PQSB forbidden on timelocked unwind"
            )

        rust_val = self.validate_statement_via_rust(statement_req)
        stmt_digest = rust_val["statementDigest"]
        chk_digest = rust_val["checkpointDigest"]
        ordered_hash = rust_val["orderedPayoutVectorHashV2"]

        # --- GATE 2: Exact Bitcoin Output Vector & Residual SegWit PQSB Vault Match ---
        if funding_vault.profile != PROFILE_SEGWIT_P2WSH_TAGS_V1:
            raise TimelockedProfileRejectedError(
                f"funding vault must use standard SegWit PQSB, got {funding_vault.profile}"
            )
        residual_sats = int(statement_req["residual_sats"])
        fee_sats = int(statement_req["fee_sats"])
        declared_funding_sats = int(statement_req["funding_total_sats"])
        if int(funding_sats) != declared_funding_sats:
            raise OutputVectorMismatchError(
                f"funding_sats mismatch: tx input {funding_sats} != statement {declared_funding_sats}"
            )

        expected_outputs: List[Tuple[int, bytes]] = []
        for p in statement_req["payouts"]:
            expected_outputs.append((int(p["amount_sats"]), bytes.fromhex(p["script_pubkey_hex"])))
        if residual_sats > 0:
            if residual_vault.vault_id != statement_req["residual_vault_id"]:
                raise OutputVectorMismatchError(
                    f"residual vault ID mismatch: {residual_vault.vault_id} != {statement_req['residual_vault_id']}"
                )
            if residual_vault.vault_id == funding_vault.vault_id:
                raise OtsViolationError("residual vault must be fresh and distinct from funding vault")
            expected_outputs.append((residual_sats, residual_vault.script_pubkey))

        if list(proposed_outputs) != expected_outputs:
            raise OutputVectorMismatchError(
                "proposed Bitcoin transaction outputs do not exactly match WHIR-committed payout + residual vector"
            )
        payouts_plus_residual = sum(s for s, _ in expected_outputs)
        if declared_funding_sats - payouts_plus_residual != fee_sats:
            raise OutputVectorMismatchError(
                f"output sum conservation mismatch: {declared_funding_sats} - {payouts_plus_residual} != {fee_sats}"
            )

        # --- GATE 3: Authoritative ESPQGCSTMTv1 Record + Separate Pure-CPU shz-whir-verifier ---
        eff_max_fee = fee_sats if max_fee_sats is None else int(max_fee_sats)
        auth_record = build_espresso_whir_record(
            statement_digest_hex=stmt_digest,
            checkpoint_digest_hex=chk_digest,
            state_root_prev_hex=statement_req["state_root_prev"],
            state_root_next_hex=statement_req["state_root_next"],
            ordered_payout_vector_hash_v2_hex=ordered_hash,
            residual_vault_id=statement_req["residual_vault_id"],
            residual_profile=statement_req["residual_profile"],
            funding_set_root_hex=statement_req["funding_set_root"],
            attestation_root_hex=statement_req["attestation_root"],
            funding_txid_hex=funding_txid.lower(),
            funding_vout=int(funding_vout),
            funded_sats=declared_funding_sats,
            payouts_plus_residual_sats=payouts_plus_residual,
            max_fee_sats=eff_max_fee,
            csv_delay_blocks=int(csv_delay_blocks),
            dispute_window_blocks=int(dispute_window_blocks),
            oracle_epoch=int(statement_req["oracle_epoch"]),
            checkpoint_height=int(statement_req["checkpoint_height"]),
        )

        with tempfile.TemporaryDirectory(prefix="tl-whir-auth-") as td:
            auth_rec_path = Path(td) / "authoritative_statement.bin"
            auth_rec_path.write_bytes(auth_record)
            exit_code, verify_json = self.whir_client.verify_espresso(
                envelope_path=envelope_path,
                vk_path=vk_path,
                record_path=auth_rec_path,
                expected_vk_sha256=self.pinned_vk_sha256,
                out_receipt_path=out_receipt_path,
            )

        if exit_code != 0 or verify_json.get("status") != "accepted":
            raise WhirProofRejectedError(
                f"shz-whir-verifier rejected proof (exit {exit_code}): {verify_json.get('error', verify_json.get('status'))}",
                exit_code=exit_code,
                verifier_output=verify_json,
            )
        if not verify_json.get("pure_cpu_verifier_zero_cuda"):
            raise WhirProofRejectedError(
                "verifier did not report pure_cpu_verifier_zero_cuda == true",
                exit_code=3,
                verifier_output=verify_json,
            )
        sg = verify_json.get("soundness_gate") or {}
        if not sg.get("gate_passed") or not sg.get("theorem_backed"):
            raise WhirProofRejectedError(
                f"WHIR soundness release gate failed: {sg}",
                exit_code=4,
                verifier_output=verify_json,
            )
        # Verify honesty/qualification flags remain strictly false.
        receipt = verify_json.get("receipt") or {}
        honesty = receipt.get("honesty") or {}
        if honesty.get("custody_authorized") is not False or honesty.get("bitvm3_onchain_verified") is not False:
            raise WhirProofRejectedError(
                "unexpected non-false qualification flag in WHIR verifier receipt",
                exit_code=4,
                verifier_output=verify_json,
            )

        # --- GATE 4: Unlock vault: 2 SegWit PQSB Vault via OtsSpendLedger & Sign ---
        signed = self.segwit_queue.sign_single_use_spend(
            vault_record=funding_vault,
            funding_txid=funding_txid,
            funding_vout=funding_vout,
            funding_sats=declared_funding_sats,
            outputs=expected_outputs,
            passphrase=passphrase,
            purpose=purpose,
            solver_how=solver_how,
        )

        relay_receipt = None
        if broadcast_public_mempool and self.relay is not None:
            relay_receipt = self.relay.submit_segwit_pqsb_tx(
                vault_id=funding_vault.vault_id,
                outpoint=signed["outpoint"],
                txid=signed["txid"],
                raw_hex=signed["raw_hex"],
                use_public_mempool=True,
            )

        return {
            "status": "authorized_and_signed",
            "rust_validation": rust_val,
            "whir_verification": verify_json,
            "signed_tx": signed,
            "relay_receipt": relay_receipt,
            "authoritative_record_bytes": len(auth_record),
            "authoritative_record_sha256": hashlib.sha256(auth_record).hexdigest(),
        }
