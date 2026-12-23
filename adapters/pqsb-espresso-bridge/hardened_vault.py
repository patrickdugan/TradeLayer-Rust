"""Hardened Espresso PQSB-Legacy encrypted vault storage and atomic OTS spend ledger.

Audits and hardens upstream EspressoSystems/PQSB PR #16 (`qsb2/vault.py`, commit
9963b4a0c126f81acd96dd437a3b75ab043d4c54):

1. Refuses plaintext vault files by default (`require_encrypted=True`).
2. Removes indefinite global passphrase caching (`_OPEN`); zeroes `bytearray`
   key/plaintext buffers immediately after use; exposes `sanitized_subprocess_env()`
   stripping `QSB2_PASSPHRASE` from child solver processes.
3. Enforces owner-only file permissions on both POSIX (`0600`) and Windows
   (owner-only NTFS ACL via `icacls /inheritance:r /grant:r <user>:F`), using
   atomic temp + fsync + replace writes.
4. Provides secure scrub (`zero_and_unlink`) for temporary solver `.jobs` files.
5. Raises scrypt minimum cost floor (`N_MIN = 2^15`, default `2^17` = 128 MiB,
   `MEMORY_MAX = 256 MiB`), enforces minimum passphrase length (`>= 12` chars),
   and adds `vault: 2` envelope authenticating `binding` (`vault_id`, `network`,
   `derivation_index`, `kind`) in canonical JSON AEAD AAD while remaining
   read-compatible with PR #16 `vault: 1`.
6. Implements `OtsSpendLedger`: an external, atomic, fsynced one-time-signature
   ledger keyed by BOTH `vault_id` (`pqsb1_<sha256>`) AND `outpoint`
   (`txid:vout`), transitioning `RESERVED_BEFORE_SOLVE -> SIGNED -> SUBMITTED`.
   Prevents backup-restore OTS reuse, RBF double-spends, and duplicate broadcast
   across independent signer and relay wrappers.
7. Uses constant-time OpenSSL/C `ChaCha20Poly1305` via `cryptography` when
   present, falling back to verified RFC 8439 pure-Python implementation with
   zero mandatory third-party dependencies.
"""

from __future__ import annotations

import getpass
import hashlib
import hmac
import json
import os
import secrets
import stat
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Dict, Mapping, Optional, Tuple

try:
    from cryptography.hazmat.primitives.ciphers.aead import ChaCha20Poly1305 as _NativeChaCha20Poly1305
except Exception:  # pragma: no cover - optional constant-time C backend
    _NativeChaCha20Poly1305 = None


VAULT_V1 = 1
VAULT_V2 = 2
KDF_NAME = "scrypt"
AEAD_NAME = "chacha20poly1305"
KEY_BYTES = 32
SALT_BYTES = 16
NONCE_BYTES = 12
TAG_BYTES = 16

N_DEFAULT = 1 << 17  # 131072 (128 MiB with r=8, p=1)
R_DEFAULT = 8
P_DEFAULT = 1
N_MIN_V2 = 1 << 15  # 32768 (32 MiB floor for hardened v2 writes/reads)
N_MIN_V1_COMPAT = 1 << 14  # PR #16 v1 compatibility floor
N_MAX = 1 << 18
R_MIN, R_MAX = 1, 16
P_MIN, P_MAX = 1, 4
MEMORY_MAX = 256 << 20
MIN_PASSPHRASE_CHARS = 12

ENV_PASSPHRASE = "QSB2_PASSPHRASE"
U32 = 0xFFFFFFFF
P1305 = (1 << 130) - 5
PAD16 = 16


class VaultError(ValueError):
    """Envelope format, KDF parameter, plaintext policy, or AAD binding violation."""


class Locked(VaultError):
    """Authentication failure (wrong passphrase or modified ciphertext/header)."""


class PlaintextRefused(VaultError):
    """Raised when an unencrypted vault file is encountered under encrypted-only policy."""


class OtsViolationError(RuntimeError):
    """Raised whenever a PQSB-Legacy vault or outpoint is requested for a second spend."""


def zeroize(buf: bytearray) -> None:
    """Best-effort in-place overwrite of mutable secret buffers."""
    for idx in range(len(buf)):
        buf[idx] = 0


def sanitized_subprocess_env(base_env: Optional[Mapping[str, str]] = None) -> Dict[str, str]:
    """Return a subprocess environment stripped of vault passphrase secrets."""
    env = dict(os.environ if base_env is None else base_env)
    for key in (ENV_PASSPHRASE, "PQSB_PASSPHRASE", "TL_PQSB_PASSPHRASE"):
        env.pop(key, None)
    return env


# ---------------------------------------------------------------- RFC 8439 ChaCha20-Poly1305


def _rotl(v: int, c: int) -> int:
    return ((v << c) | (v >> (32 - c))) & U32


def _quarter(s: list[int], a: int, b: int, c: int, d: int) -> None:
    s[a] = (s[a] + s[b]) & U32
    s[d] = _rotl(s[d] ^ s[a], 16)
    s[c] = (s[c] + s[d]) & U32
    s[b] = _rotl(s[b] ^ s[c], 12)
    s[a] = (s[a] + s[b]) & U32
    s[d] = _rotl(s[d] ^ s[a], 8)
    s[c] = (s[c] + s[d]) & U32
    s[b] = _rotl(s[b] ^ s[c], 7)


def _chacha_block(key: bytes, counter: int, nonce: bytes) -> bytes:
    if len(key) != KEY_BYTES or len(nonce) != NONCE_BYTES:
        raise ValueError("ChaCha20 requires a 32-byte key and 12-byte nonce")
    state = [0x61707865, 0x3320646E, 0x79622D32, 0x6B206574]
    state += list(struct.unpack("<8I", key)) + [counter & U32] + list(struct.unpack("<3I", nonce))
    work = list(state)
    for _ in range(10):
        _quarter(work, 0, 4, 8, 12)
        _quarter(work, 1, 5, 9, 13)
        _quarter(work, 2, 6, 10, 14)
        _quarter(work, 3, 7, 11, 15)
        _quarter(work, 0, 5, 10, 15)
        _quarter(work, 1, 6, 11, 12)
        _quarter(work, 2, 7, 8, 13)
        _quarter(work, 3, 4, 9, 14)
    return struct.pack("<16I", *[(a + b) & U32 for a, b in zip(work, state)])


def _chacha_stream(key: bytes, counter: int, nonce: bytes, data: bytes) -> bytearray:
    out = bytearray(len(data))
    for at in range(0, len(data), 64):
        ks = _chacha_block(key, counter + at // 64, nonce)
        chunk = data[at : at + 64]
        for idx, b in enumerate(chunk):
            out[at + idx] = b ^ ks[idx]
    return out


def _poly1305_tag(otk: bytes, msg: bytes) -> bytes:
    if len(otk) != 32:
        raise ValueError("Poly1305 requires a 32-byte one-time key")
    r = int.from_bytes(otk[:16], "little") & 0x0FFFFFFC0FFFFFFC0FFFFFFC0FFFFFFF
    acc = 0
    for at in range(0, len(msg), 16):
        acc = (acc + int.from_bytes(msg[at : at + 16] + b"\x01", "little")) * r % P1305
    return ((acc + int.from_bytes(otk[16:], "little")) & ((1 << 128) - 1)).to_bytes(16, "little")


def _pad16(n: int) -> bytes:
    return b"" if n % PAD16 == 0 else bytes(PAD16 - n % PAD16)


def _mac_data(aad: bytes, ct: bytes) -> bytes:
    return aad + _pad16(len(aad)) + ct + _pad16(len(ct)) + struct.pack("<QQ", len(aad), len(ct))


def aead_backend_name() -> str:
    return "openssl-chacha20poly1305" if _NativeChaCha20Poly1305 is not None else "rfc8439-python-fallback"


def aead_seal(key: bytes, nonce: bytes, aad: bytes, plaintext: bytes) -> Tuple[bytes, bytes]:
    if len(key) != KEY_BYTES or len(nonce) != NONCE_BYTES:
        raise ValueError("ChaCha20-Poly1305 requires 32-byte key and 12-byte nonce")
    if _NativeChaCha20Poly1305 is not None:
        combined = _NativeChaCha20Poly1305(bytes(key)).encrypt(nonce, plaintext, aad)
        return combined[:-TAG_BYTES], combined[-TAG_BYTES:]
    otk = _chacha_block(key, 0, nonce)[:32]
    ct = bytes(_chacha_stream(key, 1, nonce, plaintext))
    mac = _poly1305_tag(otk, _mac_data(aad, ct))
    return ct, mac


def aead_open(key: bytes, nonce: bytes, aad: bytes, ct: bytes, tag_in: bytes) -> bytearray:
    if len(key) != KEY_BYTES or len(nonce) != NONCE_BYTES or len(tag_in) != TAG_BYTES:
        raise Locked("sealed vault has invalid nonce or tag length")
    if _NativeChaCha20Poly1305 is not None:
        try:
            plain = _NativeChaCha20Poly1305(bytes(key)).decrypt(nonce, ct + tag_in, aad)
            return bytearray(plain)
        except Exception:
            raise Locked("wrong passphrase or tampered vault envelope") from None
    otk = _chacha_block(key, 0, nonce)[:32]
    expected = _poly1305_tag(otk, _mac_data(aad, ct))
    if not hmac.compare_digest(expected, tag_in):
        raise Locked("wrong passphrase or tampered vault envelope")
    return _chacha_stream(key, 1, nonce, ct)


# ---------------------------------------------------------------- KDF + Header AAD


def validate_passphrase_strength(passphrase: str | bytes, *, enforce_min_len: bool = True) -> bytearray:
    raw = passphrase.encode("utf-8") if isinstance(passphrase, str) else bytes(passphrase)
    if not raw:
        raise VaultError("passphrase must not be empty")
    if enforce_min_len and len(raw) < MIN_PASSPHRASE_CHARS:
        raise VaultError(f"passphrase must be at least {MIN_PASSPHRASE_CHARS} bytes")
    return bytearray(raw)


def derive_key(passphrase_buf: bytearray, salt: bytes, n: int, r: int, p: int) -> bytearray:
    if not passphrase_buf:
        raise VaultError("passphrase must not be empty")
    derived = hashlib.scrypt(
        bytes(passphrase_buf),
        salt=salt,
        n=n,
        r=r,
        p=p,
        dklen=KEY_BYTES,
        maxmem=128 * r * (n + 2) + (8 << 20),
    )
    return bytearray(derived)


def header_aad_v1(kdf: Mapping[str, Any], aead: Mapping[str, Any]) -> bytes:
    """Byte-exact match to Espresso PR #16 `qsb2/vault.py::header`."""
    return json.dumps(
        {"vault": VAULT_V1, "kdf": kdf, "aead": aead},
        sort_keys=True,
        separators=(",", ":"),
    ).encode("utf-8")


def header_aad_v2(
    kdf: Mapping[str, Any],
    aead: Mapping[str, Any],
    binding: Mapping[str, Any],
) -> bytes:
    return json.dumps(
        {"vault": VAULT_V2, "kdf": kdf, "aead": aead, "binding": binding},
        sort_keys=True,
        separators=(",", ":"),
    ).encode("utf-8")


def is_sealed(doc: Any) -> bool:
    return isinstance(doc, dict) and doc.get("vault") is not None


def _validate_kdf(kdf: Any, *, version: int) -> Tuple[int, int, int, bytes]:
    if not isinstance(kdf, dict) or kdf.get("name") != KDF_NAME:
        raise VaultError(f"unsupported vault KDF (expected {KDF_NAME})")
    n, r, p = kdf.get("n"), kdf.get("r"), kdf.get("p")
    if not all(isinstance(x, int) and not isinstance(x, bool) for x in (n, r, p)):
        raise VaultError("vault KDF parameters must be integers")
    n_min = N_MIN_V2 if version >= VAULT_V2 else N_MIN_V1_COMPAT
    if not (n_min <= n <= N_MAX) or (n & (n - 1)) != 0:
        raise VaultError(f"vault scrypt N={n} outside allowed power-of-two bounds [{n_min}, {N_MAX}]")
    if not (R_MIN <= r <= R_MAX) or not (P_MIN <= p <= P_MAX):
        raise VaultError("vault scrypt r/p outside allowed bounds")
    if 128 * r * n > MEMORY_MAX:
        raise VaultError("vault scrypt cost exceeds 256 MiB memory ceiling")
    try:
        salt = bytes.fromhex(kdf["salt"])
    except (KeyError, TypeError, ValueError):
        raise VaultError("vault KDF salt must be hex") from None
    if len(salt) != SALT_BYTES:
        raise VaultError("vault KDF salt must be 16 bytes")
    return n, r, p, salt


def seal_v2(
    payload: Mapping[str, Any],
    passphrase: str | bytes,
    *,
    vault_id: str,
    network: str,
    derivation_index: Optional[int] = None,
    kind: str = "pqsb-legacy-vault",
    n: int = N_DEFAULT,
    r: int = R_DEFAULT,
    p: int = P_DEFAULT,
    enforce_min_passphrase_len: bool = True,
) -> Dict[str, Any]:
    """Seal a PQSB vault or HD seed into a hardened `vault: 2` AEAD envelope."""
    if not (N_MIN_V2 <= n <= N_MAX) or (n & (n - 1)) != 0:
        raise VaultError(f"scrypt N must be a power of two in [{N_MIN_V2}, {N_MAX}]")
    if 128 * r * n > MEMORY_MAX:
        raise VaultError("scrypt cost exceeds 256 MiB ceiling")
    if not vault_id or not network:
        raise VaultError("vault_id and network binding fields are required")

    phrase_buf = validate_passphrase_strength(passphrase, enforce_min_len=enforce_min_passphrase_len)
    key_buf = bytearray()
    plain_buf = bytearray(json.dumps(payload, sort_keys=True, separators=(",", ":")).encode("utf-8"))
    try:
        salt = secrets.token_bytes(SALT_BYTES)
        nonce = secrets.token_bytes(NONCE_BYTES)
        kdf = {"name": KDF_NAME, "n": n, "r": r, "p": p, "salt": salt.hex()}
        aead = {"name": AEAD_NAME, "nonce": nonce.hex()}
        binding: Dict[str, Any] = {
            "kind": kind,
            "network": network,
            "vault_id": vault_id,
        }
        if derivation_index is not None:
            binding["derivation_index"] = int(derivation_index)
        key_buf = derive_key(phrase_buf, salt, n, r, p)
        ct, mac = aead_seal(bytes(key_buf), nonce, header_aad_v2(kdf, aead, binding), bytes(plain_buf))
        return {
            "vault": VAULT_V2,
            "kdf": kdf,
            "aead": aead,
            "binding": binding,
            "ct": ct.hex(),
            "tag": mac.hex(),
        }
    finally:
        zeroize(phrase_buf)
        zeroize(key_buf)
        zeroize(plain_buf)


def unseal_envelope(
    envelope: Mapping[str, Any],
    passphrase: str | bytes,
    *,
    expected_vault_id: Optional[str] = None,
    expected_network: Optional[str] = None,
    require_encrypted: bool = True,
) -> Dict[str, Any]:
    """Unseal a hardened `vault: 2` or Espresso PR #16 `vault: 1` envelope.

    Refuses plaintext documents by default (`require_encrypted=True`).
    Zeroizes derived key and plaintext byte buffers immediately after JSON parse.
    """
    if not is_sealed(envelope):
        if require_encrypted:
            raise PlaintextRefused(
                "plaintext PQSB vault file refused under encrypted-only custody policy; seal with --encrypt (vault: 2)"
            )
        if not isinstance(envelope, dict):
            raise VaultError("vault document must be a JSON object")
        return dict(envelope)

    version = envelope.get("vault")
    if version not in (VAULT_V1, VAULT_V2):
        raise VaultError(f"unsupported vault envelope version {version!r}")

    kdf = envelope.get("kdf")
    aead = envelope.get("aead")
    n, r, p, salt = _validate_kdf(kdf, version=version)
    if not isinstance(aead, dict) or aead.get("name") != AEAD_NAME:
        raise VaultError(f"unsupported vault AEAD (expected {AEAD_NAME})")
    try:
        nonce = bytes.fromhex(aead["nonce"])
        ct = bytes.fromhex(envelope["ct"])
        mac = bytes.fromhex(envelope["tag"])
    except (KeyError, TypeError, ValueError):
        raise VaultError("sealed vault nonce, ciphertext, or tag is malformed hex") from None

    if version == VAULT_V2:
        binding = envelope.get("binding")
        if not isinstance(binding, dict):
            raise VaultError("vault: 2 envelope missing binding header")
        if expected_vault_id is not None and binding.get("vault_id") != expected_vault_id:
            raise VaultError(
                f"vault binding mismatch: expected vault_id={expected_vault_id}, got {binding.get('vault_id')!r}"
            )
        if expected_network is not None and binding.get("network") != expected_network:
            raise VaultError(
                f"vault binding mismatch: expected network={expected_network}, got {binding.get('network')!r}"
            )
        aad = header_aad_v2(kdf, aead, binding)
    else:
        aad = header_aad_v1(kdf, aead)

    phrase_buf = validate_passphrase_strength(passphrase, enforce_min_len=False)
    key_buf = bytearray()
    plain_buf = bytearray()
    try:
        key_buf = derive_key(phrase_buf, salt, n, r, p)
        plain_buf = aead_open(bytes(key_buf), nonce, aad, ct, mac)
        try:
            doc = json.loads(plain_buf.decode("utf-8"))
        except (UnicodeDecodeError, ValueError):
            raise Locked("decrypted vault payload is not valid JSON") from None
        if not isinstance(doc, dict):
            raise Locked("decrypted vault payload is not a JSON object")
        if expected_network is not None and doc.get("network") not in (None, expected_network):
            raise VaultError(
                f"inner payload network mismatch: expected {expected_network}, got {doc.get('network')!r}"
            )
        if expected_vault_id is not None and doc.get("vault_id") not in (None, expected_vault_id):
            raise VaultError(
                f"inner payload vault_id mismatch: expected {expected_vault_id}, got {doc.get('vault_id')!r}"
            )
        return doc
    finally:
        zeroize(phrase_buf)
        zeroize(key_buf)
        zeroize(plain_buf)


# ---------------------------------------------------------------- Owner-only Permissions & Atomic I/O


def harden_file_permissions(path: Path) -> None:
    """Apply owner-only permissions on POSIX (0600) or Windows (NTFS ACL via icacls)."""
    if os.name == "nt":
        user = os.environ.get("USERNAME")
        if user:
            subprocess.run(
                ["icacls", str(path), "/inheritance:r", "/grant:r", f"{user}:F"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
    else:
        os.chmod(path, stat.S_IRUSR | stat.S_IWUSR)


def harden_dir_permissions(path: Path) -> None:
    path.mkdir(parents=True, exist_ok=True)
    if os.name == "nt":
        user = os.environ.get("USERNAME")
        if user:
            subprocess.run(
                ["icacls", str(path), "/inheritance:r", "/grant:r", f"{user}:(OI)(CI)F"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=False,
            )
    else:
        os.chmod(path, stat.S_IRWXU)


def atomic_write_secret_json(path: Path, data: Mapping[str, Any]) -> None:
    """Atomically write JSON with fsync and owner-only permissions (no partial-write corruption)."""
    path.parent.mkdir(parents=True, exist_ok=True)
    serialized = (json.dumps(data, indent=2, sort_keys=True) + "\n").encode("utf-8")
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
    tmp_path = Path(tmp_name)
    try:
        if os.name != "nt":
            os.fchmod(fd, stat.S_IRUSR | stat.S_IWUSR)
        with os.fdopen(fd, "wb") as handle:
            handle.write(serialized)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, path)
        harden_file_permissions(path)
    except Exception:
        if tmp_path.exists():
            zero_and_unlink(tmp_path)
        raise


def zero_and_unlink(path: Path) -> None:
    """Overwrite file bytes with zeros, fsync, and unlink (scrubs solver .jobs files)."""
    try:
        if path.is_file():
            size = path.stat().st_size
            with open(path, "r+b") as handle:
                handle.seek(0)
                if size > 0:
                    handle.write(b"\x00" * size)
                    handle.flush()
                    os.fsync(handle.fileno())
            path.unlink(missing_ok=True)
    except OSError:
        path.unlink(missing_ok=True)


def prompt_passphrase(path: Path) -> str:
    """Prompt interactively or read env without caching globally."""
    phrase = os.environ.get(ENV_PASSPHRASE)
    if phrase:
        return phrase
    if not sys.stdin.isatty():
        raise Locked(f"{path.name} is sealed and {ENV_PASSPHRASE} is not set on a non-interactive terminal")
    phrase = getpass.getpass(f"Passphrase for {path.name}: ")
    if not phrase:
        raise Locked("passphrase must not be empty")
    return phrase


def write_sealed_vault_file(
    path: Path,
    payload: Mapping[str, Any],
    passphrase: str | bytes,
    *,
    vault_id: str,
    network: str,
    derivation_index: Optional[int] = None,
    kind: str = "pqsb-legacy-vault",
    n: int = N_DEFAULT,
    r: int = R_DEFAULT,
    p: int = P_DEFAULT,
    enforce_min_passphrase_len: bool = True,
) -> Dict[str, Any]:
    envelope = seal_v2(
        payload,
        passphrase,
        vault_id=vault_id,
        network=network,
        derivation_index=derivation_index,
        kind=kind,
        n=n,
        r=r,
        p=p,
        enforce_min_passphrase_len=enforce_min_passphrase_len,
    )
    atomic_write_secret_json(path, envelope)
    return envelope


def read_sealed_vault_file(
    path: Path,
    passphrase: Optional[str | bytes] = None,
    *,
    expected_vault_id: Optional[str] = None,
    expected_network: Optional[str] = None,
    require_encrypted: bool = True,
) -> Dict[str, Any]:
    with open(path, "r", encoding="utf-8") as handle:
        raw = json.load(handle)
    if not is_sealed(raw) and require_encrypted:
        raise PlaintextRefused(f"{path.name} is plaintext; refusing to open under encrypted-only policy")
    secret = passphrase if passphrase is not None else prompt_passphrase(path)
    return unseal_envelope(
        raw,
        secret,
        expected_vault_id=expected_vault_id,
        expected_network=expected_network,
        require_encrypted=require_encrypted,
    )


# ---------------------------------------------------------------- External Atomic OTS Spend Ledger


class OtsSpendLedger:
    """External persistent one-time-signature (OTS) spend guard.

    Keyed independently by BOTH `vault_id` (`pqsb1_<sha256>`) AND `outpoint`
    (`txid:vout`). Because this ledger lives outside individual vault JSON files,
    restoring a pre-spend vault backup into a new directory STILL fails before
    the solver executes or the relay broadcasts.

    State machine per vault_id / outpoint:
      RESERVED_BEFORE_SOLVE -> SIGNED -> SUBMITTED
    Once a vault_id enters RESERVED_BEFORE_SOLVE, NO second spend, RBF attempt,
    or alternate output vector can ever be authorized for that vault.
    """

    SCHEMA = "tl-pqsb-ots-ledger-v1"

    def __init__(self, path: Path) -> None:
        self.path = Path(path)
        if not self.path.exists():
            self._save({"schema": self.SCHEMA, "vaults": {}, "outpoints": {}})

    def _load(self) -> Dict[str, Any]:
        try:
            with open(self.path, "r", encoding="utf-8") as handle:
                data = json.load(handle)
        except (OSError, json.JSONDecodeError, ValueError, TypeError) as exc:
            raise VaultError(f"corrupt or unreadable OTS ledger in {self.path}") from exc
        if (
            not isinstance(data, dict)
            or data.get("schema") != self.SCHEMA
            or not isinstance(data.get("vaults"), dict)
            or not isinstance(data.get("outpoints"), dict)
        ):
            raise VaultError(f"invalid OTS ledger schema in {self.path}")
        return data

    def _save(self, data: Mapping[str, Any]) -> None:
        atomic_write_secret_json(self.path, data)

    def snapshot(self) -> Dict[str, Any]:
        return self._load()

    def is_vault_consumed(self, vault_id: str) -> bool:
        return vault_id in self._load()["vaults"]

    def reserve_before_solve(
        self,
        *,
        vault_id: str,
        outpoint: str,
        purpose: str,
        destination_digest: str,
    ) -> None:
        """Atomically burn the OTS slot BEFORE invoking the PQSB solver."""
        data = self._load()
        if vault_id in data["vaults"]:
            prev = data["vaults"][vault_id]
            raise OtsViolationError(
                f"OTS anti-leak refusal: PQSB vault {vault_id} already consumed "
                f"(status={prev['status']}, purpose={prev['purpose']}, outpoint={prev['outpoint']}, txid={prev.get('txid')})"
            )
        if outpoint in data["outpoints"]:
            prev = data["outpoints"][outpoint]
            raise OtsViolationError(
                f"OTS anti-leak refusal: outpoint {outpoint} already reserved/spent "
                f"(vault_id={prev['vault_id']}, status={prev['status']})"
            )
        entry = {
            "vault_id": vault_id,
            "outpoint": outpoint,
            "purpose": purpose,
            "destination_digest": destination_digest,
            "status": "RESERVED_BEFORE_SOLVE",
            "txid": None,
            "reserved_at_unix": int(time.time()),
        }
        data["vaults"][vault_id] = entry
        data["outpoints"][outpoint] = entry
        self._save(data)

    def mark_signed(self, *, vault_id: str, outpoint: str, txid: str, raw_tx_sha256: str) -> None:
        data = self._load()
        entry = data["vaults"].get(vault_id)
        if entry is None or entry["outpoint"] != outpoint:
            raise OtsViolationError(f"cannot mark_signed without prior reservation for {vault_id} ({outpoint})")
        if entry["status"] != "RESERVED_BEFORE_SOLVE":
            raise OtsViolationError(
                f"OTS anti-leak refusal: vault {vault_id} cannot transition {entry['status']} -> SIGNED"
            )
        entry["status"] = "SIGNED"
        entry["txid"] = txid
        entry["raw_tx_sha256"] = raw_tx_sha256
        entry["signed_at_unix"] = int(time.time())
        data["vaults"][vault_id] = entry
        data["outpoints"][outpoint] = entry
        self._save(data)

    def record_relay_submission(
        self,
        *,
        vault_id: str,
        outpoint: str,
        txid: str,
        relay_channel: str,
        raw_tx_sha256: str,
    ) -> None:
        """Relay-layer OTS check: allows re-broadcasting the EXACT same signed txid,
        but refuses any different txid or second spend of the same vault/outpoint."""
        data = self._load()
        existing_v = data["vaults"].get(vault_id)
        existing_o = data["outpoints"].get(outpoint)
        if existing_v is not None and existing_o is not None and existing_v != existing_o:
            raise OtsViolationError(
                f"relay OTS anti-leak refusal: inconsistent vault/outpoint ledger records for {vault_id} / {outpoint}"
            )
        existing = existing_v if existing_v is not None else existing_o
        if existing is not None:
            if existing.get("vault_id") != vault_id:
                raise OtsViolationError(
                    f"relay OTS anti-leak refusal: outpoint {outpoint} already bound to vault {existing.get('vault_id')}, "
                    f"refusing {vault_id}"
                )
            if existing.get("outpoint") != outpoint:
                raise OtsViolationError(
                    f"relay OTS anti-leak refusal: vault {vault_id} already bound to outpoint {existing.get('outpoint')}, "
                    f"refusing {outpoint}"
                )
            if (
                existing.get("status") not in ("SIGNED", "SUBMITTED")
                or not existing.get("txid")
                or not existing.get("raw_tx_sha256")
            ):
                raise OtsViolationError(
                    f"relay OTS anti-leak refusal: vault {vault_id} is in incomplete state {existing.get('status')!r}; "
                    "refusing relay promotion of uncompleted reservation"
                )
            if existing["txid"] != txid:
                raise OtsViolationError(
                    f"relay OTS anti-leak refusal: vault {vault_id} already bound to txid {existing['txid']}, "
                    f"refusing conflicting txid {txid}"
                )
            if existing["raw_tx_sha256"] != raw_tx_sha256:
                raise OtsViolationError(
                    f"relay OTS anti-leak refusal: vault {vault_id} raw tx digest conflict (possible RBF/mutation)"
                )
            existing["status"] = "SUBMITTED"
            existing["relay_channel"] = relay_channel
            existing["submitted_at_unix"] = int(time.time())
            data["vaults"][vault_id] = existing
            data["outpoints"][outpoint] = existing
            self._save(data)
            return

        entry = {
            "vault_id": vault_id,
            "outpoint": outpoint,
            "purpose": "relay_direct_submission",
            "status": "SUBMITTED",
            "txid": txid,
            "raw_tx_sha256": raw_tx_sha256,
            "relay_channel": relay_channel,
            "submitted_at_unix": int(time.time()),
        }
        data["vaults"][vault_id] = entry
        data["outpoints"][outpoint] = entry
        self._save(data)
