#!/usr/bin/env python3
"""NEARHEAD01 W2: Independent stdlib-only Python Borsh, Ed25519, and NEAR light-client oracle.

Zero external dependencies (Python 3 stdlib only: hashlib, json, re, struct, pathlib).
Includes a pure-Python RFC 8032 Ed25519 verifier checked against RFC 8032 Section 7.1
test vectors before verifying frozen real NEAR testnet LightClientBlockView headers.

Pinned to nearcore 2.15.2 (commit 9f1d56366df7f77f2c3508336a602348ffda236a), protocol_version 89.
Research oracle only: native_near_finality_verified does NOT authorize custody or minting.
"""

from __future__ import annotations

import hashlib
import json
import re
import struct
import sys
from pathlib import Path

PINNED_PROTOCOL_VERSION = 89
PINNED_CHAIN_ID = "testnet"
INNER_LITE_BORSH_LEN = 208
APPROVAL_MSG_LEN = 41
MAX_PRODUCER_SET_SIZE = 256

U64_MAX = (1 << 64) - 1
U128_MAX = (1 << 128) - 1
BASE58_ALPHABET = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
BASE58_MAP = {ch: i for i, ch in enumerate(BASE58_ALPHABET)}
ACCOUNT_ID_RE = re.compile(r"^(([a-z0-9]+[-_])*[a-z0-9]+\.)*([a-z0-9]+[-_])*[a-z0-9]+$")
DECIMAL_UINT_RE = re.compile(r"^(0|[1-9][0-9]*)$")

# ---------------------------------------------------------------------------
# Pure-Python RFC 8032 Ed25519 (extended twisted Edwards coordinates, a = -1)
# ---------------------------------------------------------------------------
ED_P = (1 << 255) - 19
ED_L = (1 << 252) + 27742317777372353535851937790883648493
ED_D = (-121665 * pow(121666, ED_P - 2, ED_P)) % ED_P
ED_2D = (2 * ED_D) % ED_P
ED_SQRT_M1 = pow(2, (ED_P - 1) // 4, ED_P)

# RFC 8032 Base point B
_BY = (4 * pow(5, ED_P - 2, ED_P)) % ED_P
_BX_U = (_BY * _BY - 1) % ED_P
_BX_V = (ED_D * _BY * _BY + 1) % ED_P
_BX = (_BX_U * pow(_BX_V, 3, ED_P) * pow(_BX_U * pow(_BX_V, 7, ED_P), (ED_P - 5) // 8, ED_P)) % ED_P
if (_BX_V * _BX * _BX) % ED_P != _BX_U:
    _BX = (_BX * ED_SQRT_M1) % ED_P
if _BX & 1:
    _BX = ED_P - _BX
ED_BASE = (_BX, _BY, 1, (_BX * _BY) % ED_P)
ED_IDENTITY = (0, 1, 1, 0)


def _point_neg(pt: tuple[int, int, int, int]) -> tuple[int, int, int, int]:
    x, y, z, t = pt
    return ((-x) % ED_P, y, z, (-t) % ED_P)


def _point_add(
    p1: tuple[int, int, int, int], p2: tuple[int, int, int, int]
) -> tuple[int, int, int, int]:
    x1, y1, z1, t1 = p1
    x2, y2, z2, t2 = p2
    a = ((y1 - x1) * (y2 - x2)) % ED_P
    b = ((y1 + x1) * (y2 + x2)) % ED_P
    c = (t1 * ED_2D * t2) % ED_P
    d = (2 * z1 * z2) % ED_P
    e = (b - a) % ED_P
    f = (d - c) % ED_P
    g = (d + c) % ED_P
    h = (b + a) % ED_P
    return ((e * f) % ED_P, (g * h) % ED_P, (f * g) % ED_P, (e * h) % ED_P)


def _point_double(pt: tuple[int, int, int, int]) -> tuple[int, int, int, int]:
    x1, y1, z1, _ = pt
    a = (x1 * x1) % ED_P
    b = (y1 * y1) % ED_P
    c = (2 * z1 * z1) % ED_P
    h = (a + b) % ED_P
    s = (x1 + y1) % ED_P
    e = (h - (s * s)) % ED_P
    g = (a - b) % ED_P
    f = (c + g) % ED_P
    return ((e * f) % ED_P, (g * h) % ED_P, (f * g) % ED_P, (e * h) % ED_P)


def _point_equal(p1: tuple[int, int, int, int], p2: tuple[int, int, int, int]) -> bool:
    x1, y1, z1, _ = p1
    x2, y2, z2, _ = p2
    return (x1 * z2 - x2 * z1) % ED_P == 0 and (y1 * z2 - y2 * z1) % ED_P == 0


def _point_decode(enc: bytes) -> tuple[int, int, int, int] | None:
    if len(enc) != 32:
        return None
    y_raw = int.from_bytes(enc, "little")
    sign = y_raw >> 255
    y = y_raw & ((1 << 255) - 1)
    if y >= ED_P:
        return None
    y2 = (y * y) % ED_P
    u = (y2 - 1) % ED_P
    v = (ED_D * y2 + 1) % ED_P
    v3 = pow(v, 3, ED_P)
    v7 = (v3 * v3 * v) % ED_P
    x = (u * v3 * pow((u * v7) % ED_P, (ED_P - 5) // 8, ED_P)) % ED_P
    vx2 = (v * x * x) % ED_P
    if vx2 == u:
        pass
    elif vx2 == (-u) % ED_P:
        x = (x * ED_SQRT_M1) % ED_P
    else:
        return None
    if x == 0 and sign == 1:
        return None
    if (x & 1) != sign:
        x = ED_P - x
    return (x, y, 1, (x * y) % ED_P)


def _double_scalar_mul(
    s1: int, p1: tuple[int, int, int, int], s2: int, p2: tuple[int, int, int, int]
) -> tuple[int, int, int, int]:
    """Compute [s1]p1 + [s2]p2 via Shamir's trick."""
    p12 = _point_add(p1, p2)
    q = ED_IDENTITY
    bits = max(s1.bit_length(), s2.bit_length())
    for bit in range(bits - 1, -1, -1):
        q = _point_double(q)
        b1 = (s1 >> bit) & 1
        b2 = (s2 >> bit) & 1
        if b1 and b2:
            q = _point_add(q, p12)
        elif b1:
            q = _point_add(q, p1)
        elif b2:
            q = _point_add(q, p2)
    return q


def ed25519_verify(pk_bytes: bytes, message: bytes, sig_bytes: bytes) -> bool:
    """Strict RFC 8032 Ed25519 verification: [S]B == R + [k]A with canonical S < L."""
    if len(pk_bytes) != 32 or len(sig_bytes) != 64:
        return False
    r_bytes = sig_bytes[:32]
    s_scalar = int.from_bytes(sig_bytes[32:], "little")
    if s_scalar >= ED_L:
        return False
    pt_a = _point_decode(pk_bytes)
    pt_r = _point_decode(r_bytes)
    if pt_a is None or pt_r is None:
        return False
    h_digest = hashlib.sha512(r_bytes + pk_bytes + message).digest()
    k = int.from_bytes(h_digest, "little") % ED_L
    # Check [S]B - [k]A == R (strict un-cofactored equation matching RFC 8032 / ed25519-dalek strict).
    lhs = _double_scalar_mul(s_scalar, ED_BASE, k, _point_neg(pt_a))
    return _point_equal(lhs, pt_r)


def self_test_rfc8032() -> None:
    """Verify pure-Python Ed25519 against RFC 8032 Section 7.1 TV1, TV2, TV3 + negative tamper."""
    vectors = [
        # TV1: empty message
        (
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155"
            "5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        ),
        # TV2: 1-byte message 0x72
        (
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da"
            "085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        ),
        # TV3: 2-byte message 0xaf82
        (
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
            "af82",
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac"
            "18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        ),
    ]
    for idx, (pk_hex, msg_hex, sig_hex) in enumerate(vectors):
        pk = bytes.fromhex(pk_hex)
        msg = bytes.fromhex(msg_hex)
        sig = bytes.fromhex(sig_hex)
        if not ed25519_verify(pk, msg, sig):
            raise AssertionError(f"RFC 8032 TV{idx + 1} failed to verify")
        bad_sig = bytearray(sig)
        bad_sig[0] ^= 1
        if ed25519_verify(pk, msg, bytes(bad_sig)):
            raise AssertionError(f"RFC 8032 TV{idx + 1} accepted mutated signature")
        # Malleability test: S + L must be rejected
        s_val = int.from_bytes(sig[32:], "little") + ED_L
        if s_val < (1 << 256):
            mal_sig = sig[:32] + s_val.to_bytes(32, "little")
            if ed25519_verify(pk, msg, mal_sig):
                raise AssertionError(f"RFC 8032 TV{idx + 1} accepted S >= L malleable signature")


# ---------------------------------------------------------------------------
# Base58, Borsh, and exact nearcore LightClientBlockView consensus verifier
# ---------------------------------------------------------------------------
def req(cond: bool, msg: str) -> None:
    if not cond:
        raise ValueError(msg)


def sha256(*parts: bytes) -> bytes:
    h = hashlib.sha256()
    for p in parts:
        h.update(p)
    return h.digest()


def b58encode(data: bytes) -> str:
    n = int.from_bytes(data, "big")
    chars: list[str] = []
    while n > 0:
        n, rem = divmod(n, 58)
        chars.append(BASE58_ALPHABET[rem])
    for byte in data:
        if byte == 0:
            chars.append("1")
        else:
            break
    return "".join(reversed(chars)) or "1"


def b58decode(text: str, label: str = "base58") -> bytes:
    req(isinstance(text, str) and len(text) > 0, f"invalid {label}: expected non-empty base58 string")
    n = 0
    for ch in text:
        idx = BASE58_MAP.get(ch)
        req(idx is not None, f"invalid {label}: non-base58 character")
        n = n * 58 + idx
    raw = n.to_bytes((n.bit_length() + 7) // 8, "big") if n > 0 else b""
    leading_zeros = 0
    for ch in text:
        if ch == "1":
            leading_zeros += 1
        else:
            break
    out = (b"\x00" * leading_zeros) + raw
    req(b58encode(out) == text, f"invalid {label}: non-canonical base58")
    return out


def decode_digest32(text: str, label: str) -> bytes:
    buf = b58decode(text, label)
    req(len(buf) == 32, f"expected 32-byte digest for {label} (got {len(buf)})")
    return buf


def parse_u64(val: object, label: str) -> int:
    if isinstance(val, bool):
        raise ValueError(f"invalid {label}: bool is not u64")
    if isinstance(val, int):
        x = val
    elif isinstance(val, str):
        req(bool(DECIMAL_UINT_RE.match(val)), f"invalid {label}: expected canonical decimal integer")
        x = int(val)
    else:
        raise ValueError(f"invalid {label}: unexpected type")
    req(0 <= x <= U64_MAX, f"invalid {label}: out of u64 range")
    return x


def parse_u128(val: object, label: str) -> int:
    if isinstance(val, bool):
        raise ValueError(f"invalid {label}: bool is not u128")
    if isinstance(val, int):
        x = val
    elif isinstance(val, str):
        req(bool(DECIMAL_UINT_RE.match(val)), f"invalid {label}: expected canonical decimal u128 string")
        x = int(val)
    else:
        raise ValueError(f"invalid {label}: unexpected type")
    req(0 <= x <= U128_MAX, f"invalid {label}: out of u128 range")
    return x


def borsh_string(text: str, label: str) -> bytes:
    req(isinstance(text, str), f"invalid {label}: expected string")
    raw = text.encode("utf-8")
    return struct.pack("<I", len(raw)) + raw


def validate_account_id(account_id: object) -> str:
    req(
        isinstance(account_id, str)
        and 2 <= len(account_id) <= 64
        and bool(ACCOUNT_ID_RE.match(account_id)),
        f"invalid NEAR account_id: {account_id}",
    )
    return account_id


def parse_public_key(pk_str: object) -> tuple[str, int, bytes]:
    req(isinstance(pk_str, str), "invalid public_key: expected string")
    if pk_str.startswith("ed25519:"):
        raw = b58decode(pk_str[8:], "ed25519 public_key")
        req(len(raw) == 32, f"expected 32-byte ed25519 public key (got {len(raw)})")
        return ("ed25519", 0, raw)
    if pk_str.startswith("secp256k1:"):
        raw = b58decode(pk_str[10:], "secp256k1 public_key")
        req(len(raw) == 64, f"expected 64-byte secp256k1 public key (got {len(raw)})")
        return ("secp256k1", 1, raw)
    raise ValueError(f"unsupported public_key prefix: {pk_str[:16]}")


def parse_signature(sig_str: object) -> tuple[str, int, bytes]:
    req(isinstance(sig_str, str), "invalid signature: expected string")
    if sig_str.startswith("ed25519:"):
        raw = b58decode(sig_str[8:], "ed25519 signature")
        req(len(raw) == 64, f"expected 64-byte ed25519 signature (got {len(raw)})")
        return ("ed25519", 0, raw)
    if sig_str.startswith("secp256k1:"):
        raise ValueError("secp256k1 approval signatures unsupported in NEARHEAD01")
    raise ValueError(f"unsupported signature prefix: {sig_str[:16]}")


def borsh_inner_lite(inner_lite: dict) -> bytes:
    req(isinstance(inner_lite, dict), "missing inner_lite")
    req(
        inner_lite.get("chunk_execution_root") is None,
        "unsupported chunk_execution_root in protocol-89 non-SPICE profile",
    )
    height = parse_u64(inner_lite.get("height"), "inner_lite.height")
    req(height <= U64_MAX - 2, "inner_lite.height overflow on target_height")
    ts_str = inner_lite.get("timestamp_nanosec")
    req(
        isinstance(ts_str, str) and bool(DECIMAL_UINT_RE.match(ts_str)),
        "missing or malformed inner_lite.timestamp_nanosec",
    )
    ts = parse_u64(ts_str, "inner_lite.timestamp_nanosec")
    out = b"".join([
        struct.pack("<Q", height),
        decode_digest32(inner_lite["epoch_id"], "inner_lite.epoch_id"),
        decode_digest32(inner_lite["next_epoch_id"], "inner_lite.next_epoch_id"),
        decode_digest32(inner_lite["prev_state_root"], "inner_lite.prev_state_root"),
        decode_digest32(inner_lite["outcome_root"], "inner_lite.outcome_root"),
        struct.pack("<Q", ts),
        decode_digest32(inner_lite["next_bp_hash"], "inner_lite.next_bp_hash"),
        decode_digest32(inner_lite["block_merkle_root"], "inner_lite.block_merkle_root"),
    ])
    req(len(out) == INNER_LITE_BORSH_LEN, f"inner_lite Borsh length mismatch: {len(out)}")
    return out


def compute_approval_message(next_block_hash: bytes, target_height: int) -> bytes:
    req(len(next_block_hash) == 32, "next_block_hash must be 32 bytes")
    msg = b"\x00" + next_block_hash + struct.pack("<Q", parse_u64(target_height, "target_height"))
    req(len(msg) == APPROVAL_MSG_LEN, f"approval message length mismatch: {len(msg)}")
    return msg


def decode_and_hash_header(lcb: dict) -> dict:
    req(isinstance(lcb, dict), "missing LightClientBlockView")
    il = lcb.get("inner_lite")
    il_borsh = borsh_inner_lite(il)
    inner_rest = decode_digest32(lcb.get("inner_rest_hash"), "inner_rest_hash")
    prev_block = decode_digest32(lcb.get("prev_block_hash"), "prev_block_hash")
    next_block_inner = decode_digest32(lcb.get("next_block_inner_hash"), "next_block_inner_hash")

    inner_lite_hash = sha256(il_borsh)
    inner_hash = sha256(inner_lite_hash, inner_rest)
    block_hash = sha256(inner_hash, prev_block)
    next_block_hash = sha256(next_block_inner, block_hash)

    height = parse_u64(il["height"], "inner_lite.height")
    approval_msg = compute_approval_message(next_block_hash, height + 2)

    return {
        "height": height,
        "epoch_id": il["epoch_id"],
        "next_epoch_id": il["next_epoch_id"],
        "next_bp_hash": il["next_bp_hash"],
        "outcome_root": il["outcome_root"],
        "block_merkle_root": il["block_merkle_root"],
        "prev_state_root": il["prev_state_root"],
        "timestamp_nanosec": il["timestamp_nanosec"],
        "inner_lite_hash": inner_lite_hash,
        "inner_hash": inner_hash,
        "block_hash": block_hash,
        "block_hash_b58": b58encode(block_hash),
        "next_block_hash": next_block_hash,
        "next_block_hash_b58": b58encode(next_block_hash),
        "approval_msg": approval_msg,
        "approval_msg_sha256": sha256(approval_msg),
    }


def decode_and_hash_producer_set(bps: list, versioned: bool = True) -> dict:
    req(isinstance(bps, list) and len(bps) > 0, "producer set must be a non-empty list")
    req(len(bps) <= MAX_PRODUCER_SET_SIZE, f"producer set exceeds max size {MAX_PRODUCER_SET_SIZE}")
    seen: set[str] = set()
    parsed: list[dict] = []
    chunks = [struct.pack("<I", len(bps))]
    total_stake = 0
    for i, entry in enumerate(bps):
        req(isinstance(entry, dict), "invalid validator stake entry")
        req(
            entry.get("validator_stake_struct_version") == "V1",
            f"unsupported validator_stake_struct_version: {entry.get('validator_stake_struct_version')}",
        )
        account_id = validate_account_id(entry.get("account_id"))
        req(account_id not in seen, f"duplicate validator account_id: {account_id}")
        seen.add(account_id)
        key_type, key_tag, key_raw = parse_public_key(entry.get("public_key"))
        stake = parse_u128(entry.get("stake"), "validator.stake")
        total_stake += stake
        item_parts = []
        if versioned:
            item_parts.append(b"\x00")
        item_parts.extend([
            borsh_string(account_id, "validator.account_id"),
            bytes([key_tag]),
            key_raw,
            stake.to_bytes(16, "little"),
        ])
        chunks.append(b"".join(item_parts))
        parsed.append({
            "index": i,
            "account_id": account_id,
            "key_type": key_type,
            "key_raw": key_raw,
            "stake": stake,
        })
    req(total_stake > 0, "producer set total stake must be positive")
    bp_hash = sha256(b"".join(chunks))
    return {
        "parsed": parsed,
        "total_stake": total_stake,
        "hash": bp_hash,
        "hash_b58": b58encode(bp_hash),
    }


class NearLightClient:
    def __init__(
        self,
        checkpoint_lcb: dict,
        chain_id: str = PINNED_CHAIN_ID,
        protocol_version: int = PINNED_PROTOCOL_VERSION,
        versioned_bp_hash: bool = True,
    ) -> None:
        req(protocol_version == PINNED_PROTOCOL_VERSION, f"unsupported protocol_version: {protocol_version}")
        self.chain_id = chain_id
        self.protocol_version = protocol_version
        self.versioned_bp_hash = versioned_bp_hash
        self.epochs: dict[str, dict] = {}
        self.next_bp_hashes: dict[str, str] = {}
        self.by_height: dict[int, str] = {}
        self.frozen = False
        self.evidence: list[dict] = []

        h = decode_and_hash_header(checkpoint_lcb)
        self.next_bp_hashes[h["epoch_id"]] = h["next_bp_hash"]
        if checkpoint_lcb.get("next_bps") is not None:
            next_set = decode_and_hash_producer_set(
                checkpoint_lcb["next_bps"], versioned=self.versioned_bp_hash
            )
            req(next_set["hash_b58"] == h["next_bp_hash"], "checkpoint next_bp_hash mismatch")
            self.epochs[h["next_epoch_id"]] = next_set

        self.by_height[h["height"]] = h["block_hash_b58"]
        self.head = h

    def accept(self, lcb: dict) -> dict:
        req(not self.frozen, "light client frozen on equivocation")
        h = decode_and_hash_header(lcb)

        is_same_epoch = h["epoch_id"] == self.head["epoch_id"]
        is_next_epoch = h["epoch_id"] == self.head["next_epoch_id"]
        req(is_same_epoch or is_next_epoch, "epoch continuity: unexpected epoch_id")

        current_set = self.epochs.get(h["epoch_id"])
        req(current_set is not None, "unknown producer set for epoch")

        if is_same_epoch:
            req(h["next_epoch_id"] == self.head["next_epoch_id"], "next_epoch_id changed within epoch")
            req(h["next_bp_hash"] == self.head["next_bp_hash"], "next-set commitment changed within epoch")
        else:
            req(h["next_epoch_id"] != h["epoch_id"], "epoch continuity: next_epoch_id equals epoch_id")
            req(lcb.get("next_bps") is not None, "missing next_bps on epoch transition")

        known_next_bp = self.next_bp_hashes.get(h["epoch_id"])
        req(known_next_bp is None or known_next_bp == h["next_bp_hash"], "next-set commitment changed within epoch")

        next_set = None
        if lcb.get("next_bps") is not None:
            next_set = decode_and_hash_producer_set(lcb["next_bps"], versioned=self.versioned_bp_hash)
            req(next_set["hash_b58"] == h["next_bp_hash"], "next_bp_hash mismatch")

        approvals = lcb.get("approvals_after_next")
        req(isinstance(approvals, list), "missing approvals_after_next")
        req(
            len(approvals) == len(current_set["parsed"]),
            f"approval array length mismatch: expected {len(current_set['parsed'])}, got {len(approvals)}",
        )

        parsed_approvals: list[bytes | None] = [None] * len(current_set["parsed"])
        seen_sigs: set[bytes] = set()
        for i, ap in enumerate(approvals):
            if ap is None:
                continue
            _, _, sig_raw = parse_signature(ap)
            req(sig_raw not in seen_sigs, f"duplicate approval signature at index {i}")
            seen_sigs.add(sig_raw)
            parsed_approvals[i] = sig_raw

        signed_stake = 0
        valid_signatures = 0
        for i, bp in enumerate(current_set["parsed"]):
            sig_raw = parsed_approvals[i]
            if sig_raw is None:
                continue
            req(bp["key_type"] == "ed25519", f"non-ed25519 validator key at index {i}")
            req(
                ed25519_verify(bp["key_raw"], h["approval_msg"], sig_raw),
                f"invalid approval signature at validator index {i} ({bp['account_id']})",
            )
            signed_stake += bp["stake"]
            valid_signatures += 1

        req(signed_stake * 3 > current_set["total_stake"] * 2, "insufficient finality stake")

        prior = self.by_height.get(h["height"])
        if prior is not None and prior != h["block_hash_b58"]:
            self.frozen = True
            self.evidence.append({
                "height": str(h["height"]),
                "epoch_id": h["epoch_id"],
                "block_a": prior,
                "block_b": h["block_hash_b58"],
            })
            raise ValueError("conflicting finalized checkpoints")

        req(h["height"] > self.head["height"], "height regression")

        self.next_bp_hashes[h["epoch_id"]] = h["next_bp_hash"]
        if next_set is not None:
            self.epochs[h["next_epoch_id"]] = next_set
        self.by_height[h["height"]] = h["block_hash_b58"]
        self.head = h

        return {
            **h,
            "is_epoch_handoff": is_next_epoch,
            "producer_count": len(current_set["parsed"]),
            "valid_signatures": valid_signatures,
            "signed_stake": str(signed_stake),
            "total_stake": str(current_set["total_stake"]),
            "stake_bps_ratio": (signed_stake * 10000) // current_set["total_stake"],
        }


def run_oracle(base_dir: Path) -> dict:
    self_test_rfc8032()

    vector_path = base_dir / "vectors" / "testnet_epochs.json"
    manifest_path = base_dir / "vectors" / "manifest.json"
    evidence_path = base_dir / "evidence.json"

    vector_bytes = vector_path.read_bytes()
    vector_sha256 = hashlib.sha256(vector_bytes).hexdigest()
    vectors = json.loads(vector_bytes.decode("utf-8"))
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))

    req(
        manifest["vectors_sha256"] == vector_sha256,
        f"manifest vectors_sha256 mismatch: expected {manifest['vectors_sha256']}, got {vector_sha256}",
    )
    req(manifest["chain_id"] == vectors["chain_id"] == PINNED_CHAIN_ID, "chain_id mismatch")
    req(
        manifest["protocol_version"] == vectors["protocol_version"] == PINNED_PROTOCOL_VERSION,
        "protocol_version mismatch",
    )

    blocks = vectors["light_client_blocks"]
    req(isinstance(blocks, list) and len(blocks) >= 4, "need >= 4 captured light client blocks")

    lc = NearLightClient(
        blocks[0]["raw"],
        chain_id=vectors["chain_id"],
        protocol_version=vectors["protocol_version"],
    )
    if blocks[0].get("rpc_block_hash"):
        req(
            lc.head["block_hash_b58"] == blocks[0]["rpc_block_hash"],
            "checkpoint computed block_hash differs from RPC reference",
        )

    steps = [{
        "index": 0,
        "role": "checkpoint",
        "height": str(lc.head["height"]),
        "epoch_id": lc.head["epoch_id"],
        "next_epoch_id": lc.head["next_epoch_id"],
        "block_hash_b58": lc.head["block_hash_b58"],
        "block_hash_hex": lc.head["block_hash"].hex(),
        "inner_lite_hash_hex": lc.head["inner_lite_hash"].hex(),
        "next_block_hash_b58": lc.head["next_block_hash_b58"],
        "next_bp_hash": lc.head["next_bp_hash"],
        "approval_message_sha256_hex": lc.head["approval_msg_sha256"].hex(),
        "outcome_root": lc.head["outcome_root"],
        "block_merkle_root": lc.head["block_merkle_root"],
        "next_bps_count": len(blocks[0]["raw"]["next_bps"]) if blocks[0]["raw"].get("next_bps") else 0,
    }]

    epoch_handoffs = 0
    intra_epoch_advances = 0
    total_verified_signatures = 0

    for i in range(1, len(blocks)):
        entry = blocks[i]
        res = lc.accept(entry["raw"])
        if entry.get("rpc_block_hash"):
            req(
                res["block_hash_b58"] == entry["rpc_block_hash"],
                f"block[{i}] computed block_hash differs from RPC reference",
            )
        if res["is_epoch_handoff"]:
            epoch_handoffs += 1
        else:
            intra_epoch_advances += 1
        total_verified_signatures += res["valid_signatures"]
        steps.append({
            "index": i,
            "role": "epoch_handoff" if res["is_epoch_handoff"] else "intra_epoch",
            "height": str(res["height"]),
            "epoch_id": res["epoch_id"],
            "next_epoch_id": res["next_epoch_id"],
            "block_hash_b58": res["block_hash_b58"],
            "block_hash_hex": res["block_hash"].hex(),
            "inner_lite_hash_hex": res["inner_lite_hash"].hex(),
            "next_block_hash_b58": res["next_block_hash_b58"],
            "next_bp_hash": res["next_bp_hash"],
            "approval_message_sha256_hex": res["approval_msg_sha256"].hex(),
            "outcome_root": res["outcome_root"],
            "block_merkle_root": res["block_merkle_root"],
            "producer_count": res["producer_count"],
            "valid_signatures": res["valid_signatures"],
            "signed_stake": res["signed_stake"],
            "total_stake": res["total_stake"],
            "stake_bps_ratio": res["stake_bps_ratio"],
        })

    req(epoch_handoffs >= 3, f"expected >= 3 epoch hand-offs, verified {epoch_handoffs}")

    # Cross-check exact byte-for-byte parity with JS verifier evidence.json if present.
    js_parity_checked = False
    if evidence_path.is_file():
        ev = json.loads(evidence_path.read_text(encoding="utf-8"))
        req(ev["vectors_sha256"] == vector_sha256, "evidence.json vectors_sha256 mismatch")
        req(ev["steps"] == steps, "Python oracle steps diverged from JS verifier evidence.json!")
        req(ev["epoch_handoffs"] == epoch_handoffs, "epoch_handoffs mismatch with evidence.json")
        req(
            ev["total_verified_signatures"] == total_verified_signatures,
            "total_verified_signatures mismatch with evidence.json",
        )
        js_parity_checked = True

    return {
        "oracle": "nearhead01/oracle.py",
        "rfc8032_self_test": "PASS",
        "chain_id": vectors["chain_id"],
        "protocol_version": vectors["protocol_version"],
        "nearcore_version": vectors["nearcore_version"],
        "nearcore_commit": vectors["nearcore_commit"],
        "vectors_sha256": vector_sha256,
        "blocks_verified": len(steps),
        "epoch_handoffs": epoch_handoffs,
        "intra_epoch_advances": intra_epoch_advances,
        "total_verified_signatures": total_verified_signatures,
        "js_evidence_parity_verified": js_parity_checked,
        "steps": steps,
        "native_near_finality_verified": True,
        "nova_verified": False,
        "economic_authorized": False,
        "production_ready": False,
    }


def main() -> int:
    report = run_oracle(Path(__file__).resolve().parent)
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
