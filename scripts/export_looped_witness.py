#!/usr/bin/env python3
"""TradeLayer Slot 0x01: Hardened Quantized Looped-Layer Neural Network Witness Exporter.

Self-contained, zero-third-party-dependency Python 3 utility that:
  1. Implements original Keccak-256 (0x01 domain padding, NOT NIST SHA3-256).
  2. Vault Setup Mode (`--out-witness`, optional `--out-predicate`, `--out-linear-form`):
     Runs a deterministic 4-iteration quantized looped 64x64 int16->Goldilocks
     residual block (independent of vault_id/nonce/payouts) and emits a power-of-2
     witness + base-field-only fixed LinearForm (`c1 == 0 && c2 == 0`) + predicate
     JSON directly consumable by `tl-whir-slot01 commit`.
  3. Per-Settlement Mode (`--out-public-inputs` with `--vault-id`, `--nonce`,
     `--property-id`, `--payouts`):
     Emits clean hardened `PublicInputsJson` with canonical `payout_commitment`
     directly consumable by `tl-whir-slot01 prove`.
  4. Rogue Dummy-Witness Mode (`--dummy-witness`):
     Constructs a fabricated sparse witness whose dot product against the fixed
     base-field LinearForm matches the exact same passing evaluation `eval_c0`
     (for testing pinned commitment root rejection).
"""

from __future__ import annotations

import argparse
import json
import os
import struct
import sys
import time
from typing import Any, Dict, List, Optional, Sequence, Tuple

# ---------------------------------------------------------------------------
# Protocol Constants (byte-for-byte synced with tl-whir-slot01/src/lib.rs)
# ---------------------------------------------------------------------------

SLOT01_VERSION = 1
SLOT01_ID = 1

GOLDILOCKS_MODULUS = (1 << 64) - (1 << 32) + 1  # 0xFFFFFFFF00000001
GOLDILOCKS_HALF_MODULUS = (GOLDILOCKS_MODULUS - 1) // 2
MASK64 = (1 << 64) - 1

PAYOUT_COMMIT_DOMAIN = b"TL-SLOT01-PAYOUTS-V1\0"
SEEDED_COVECTOR_DOMAIN = b"TL-SLOT01-COVECTOR-V1\0"
LINEAR_FORM_HASH_DOMAIN = b"TL_SLOT01_LINEAR_FORM_V1"
MODEL_WEIGHTS_DOMAIN = b"TL-SLOT01-LOOPED-NET-V1\0"
MODEL_INPUT_DOMAIN = b"TL-SLOT01-LOOPED-INPUT-V1\0"
LINEAR_FORM_SEED_DOMAIN = b"TL-SLOT01-FIXED-LF-V1\0"

# ---------------------------------------------------------------------------
# Pure-Python Original Keccak-256 (0x01 padding, rate=136, capacity=64)
# ---------------------------------------------------------------------------

_KECCAK_RC = (
    0x0000000000000001, 0x0000000000008082, 0x800000000000808A, 0x8000000080008000,
    0x000000000000808B, 0x0000000080000001, 0x8000000080008081, 0x8000000000008009,
    0x000000000000008A, 0x0000000000000088, 0x0000000080008009, 0x000000008000000A,
    0x000000008000808B, 0x800000000000008B, 0x8000000000008089, 0x8000000000008003,
    0x8000000000008002, 0x8000000000000080, 0x000000000000800A, 0x800000008000000A,
    0x8000000080008081, 0x8000000000008080, 0x0000000080000001, 0x8000000080008008,
)

_UNPACK_17Q = struct.Struct("<17Q").unpack_from
_PACK_4Q = struct.Struct("<4Q").pack


def _keccak_f1600(s: List[int]) -> None:
    """In-place 24-round Keccak-f[1600] permutation (unrolled for CPython speed)."""
    mask = MASK64
    (
        a00, a01, a02, a03, a04,
        a05, a06, a07, a08, a09,
        a10, a11, a12, a13, a14,
        a15, a16, a17, a18, a19,
        a20, a21, a22, a23, a24,
    ) = s

    for rc in _KECCAK_RC:
        # Theta
        c0 = a00 ^ a05 ^ a10 ^ a15 ^ a20
        c1 = a01 ^ a06 ^ a11 ^ a16 ^ a21
        c2 = a02 ^ a07 ^ a12 ^ a17 ^ a22
        c3 = a03 ^ a08 ^ a13 ^ a18 ^ a23
        c4 = a04 ^ a09 ^ a14 ^ a19 ^ a24

        d0 = c4 ^ (((c1 << 1) | (c1 >> 63)) & mask)
        d1 = c0 ^ (((c2 << 1) | (c2 >> 63)) & mask)
        d2 = c1 ^ (((c3 << 1) | (c3 >> 63)) & mask)
        d3 = c2 ^ (((c4 << 1) | (c4 >> 63)) & mask)
        d4 = c3 ^ (((c0 << 1) | (c0 >> 63)) & mask)

        a00 ^= d0; a05 ^= d0; a10 ^= d0; a15 ^= d0; a20 ^= d0
        a01 ^= d1; a06 ^= d1; a11 ^= d1; a16 ^= d1; a21 ^= d1
        a02 ^= d2; a07 ^= d2; a12 ^= d2; a17 ^= d2; a22 ^= d2
        a03 ^= d3; a08 ^= d3; a13 ^= d3; a18 ^= d3; a23 ^= d3
        a04 ^= d4; a09 ^= d4; a14 ^= d4; a19 ^= d4; a24 ^= d4

        # Rho + Pi (fully unrolled)
        b00 = a00
        b10 = ((a01 << 1) | (a01 >> 63)) & mask
        b20 = ((a02 << 62) | (a02 >> 2)) & mask
        b05 = ((a03 << 28) | (a03 >> 36)) & mask
        b15 = ((a04 << 27) | (a04 >> 37)) & mask

        b16 = ((a05 << 36) | (a05 >> 28)) & mask
        b01 = ((a06 << 44) | (a06 >> 20)) & mask
        b11 = ((a07 << 6) | (a07 >> 58)) & mask
        b21 = ((a08 << 55) | (a08 >> 9)) & mask
        b06 = ((a09 << 20) | (a09 >> 44)) & mask

        b07 = ((a10 << 3) | (a10 >> 61)) & mask
        b17 = ((a11 << 10) | (a11 >> 54)) & mask
        b02 = ((a12 << 43) | (a12 >> 21)) & mask
        b12 = ((a13 << 25) | (a13 >> 39)) & mask
        b22 = ((a14 << 39) | (a14 >> 25)) & mask

        b23 = ((a15 << 41) | (a15 >> 23)) & mask
        b08 = ((a16 << 45) | (a16 >> 19)) & mask
        b18 = ((a17 << 15) | (a17 >> 49)) & mask
        b03 = ((a18 << 21) | (a18 >> 43)) & mask
        b13 = ((a19 << 8) | (a19 >> 56)) & mask

        b14 = ((a20 << 18) | (a20 >> 46)) & mask
        b24 = ((a21 << 2) | (a21 >> 62)) & mask
        b09 = ((a22 << 61) | (a22 >> 3)) & mask
        b19 = ((a23 << 56) | (a23 >> 8)) & mask
        b04 = ((a24 << 14) | (a24 >> 50)) & mask

        # Chi + Iota
        a00 = (b00 ^ ((~b01 & mask) & b02)) ^ rc
        a01 = b01 ^ ((~b02 & mask) & b03)
        a02 = b02 ^ ((~b03 & mask) & b04)
        a03 = b03 ^ ((~b04 & mask) & b00)
        a04 = b04 ^ ((~b00 & mask) & b01)

        a05 = b05 ^ ((~b06 & mask) & b07)
        a06 = b06 ^ ((~b07 & mask) & b08)
        a07 = b07 ^ ((~b08 & mask) & b09)
        a08 = b08 ^ ((~b09 & mask) & b05)
        a09 = b09 ^ ((~b05 & mask) & b06)

        a10 = b10 ^ ((~b11 & mask) & b12)
        a11 = b11 ^ ((~b12 & mask) & b13)
        a12 = b12 ^ ((~b13 & mask) & b14)
        a13 = b13 ^ ((~b14 & mask) & b10)
        a14 = b14 ^ ((~b10 & mask) & b11)

        a15 = b15 ^ ((~b16 & mask) & b17)
        a16 = b16 ^ ((~b17 & mask) & b18)
        a17 = b17 ^ ((~b18 & mask) & b19)
        a18 = b18 ^ ((~b19 & mask) & b15)
        a19 = b19 ^ ((~b15 & mask) & b16)

        a20 = b20 ^ ((~b21 & mask) & b22)
        a21 = b21 ^ ((~b22 & mask) & b23)
        a22 = b22 ^ ((~b23 & mask) & b24)
        a23 = b23 ^ ((~b24 & mask) & b20)
        a24 = b24 ^ ((~b20 & mask) & b21)

    s[:] = (
        a00, a01, a02, a03, a04,
        a05, a06, a07, a08, a09,
        a10, a11, a12, a13, a14,
        a15, a16, a17, a18, a19,
        a20, a21, a22, a23, a24,
    )


def _sponge_256(data: bytes, domain_byte: int) -> bytes:
    """Rate-136 Keccak-256 / SHA3-256 sponge with configurable domain byte."""
    rate = 136
    state = [0] * 25
    mv = memoryview(data)
    n = len(data)
    offset = 0

    while offset + rate <= n:
        lanes = _UNPACK_17Q(mv, offset)
        for i in range(17):
            state[i] ^= lanes[i]
        _keccak_f1600(state)
        offset += rate

    rem = n - offset
    block = bytearray(rate)
    if rem:
        block[:rem] = mv[offset:]
    block[rem] ^= domain_byte
    block[rate - 1] ^= 0x80

    lanes = _UNPACK_17Q(block, 0)
    for i in range(17):
        state[i] ^= lanes[i]
    _keccak_f1600(state)

    return _PACK_4Q(state[0], state[1], state[2], state[3])


def keccak256(data: bytes) -> bytes:
    """Original Keccak-256 (0x01 pad byte, NOT NIST SHA3-256's 0x06)."""
    return _sponge_256(data, 0x01)


# ---------------------------------------------------------------------------
# Field, Hex & Canonical Payout Helpers
# ---------------------------------------------------------------------------

def goldilocks_to_signed_i64(c0: int) -> int:
    """Canonical signed Goldilocks decoding matching `tl_whir_slot01::goldilocks_to_signed_i64`."""
    if c0 < 0 or c0 >= GOLDILOCKS_MODULUS:
        raise ValueError(f"non-canonical Goldilocks element: {c0}")
    if c0 <= GOLDILOCKS_HALF_MODULUS:
        return c0
    return -(GOLDILOCKS_MODULUS - c0)


def decode_hex_exact(name: str, value: str, expected_len: int) -> bytes:
    s = value.strip()
    if s.startswith(("0x", "0X")):
        s = s[2:]
    try:
        raw = bytes.fromhex(s)
    except ValueError as exc:
        raise ValueError(f"invalid hex for {name}: {exc}") from exc
    if len(raw) != expected_len:
        raise ValueError(
            f"invalid {name} length: expected {expected_len} bytes ({expected_len * 2} hex chars), got {len(raw)}"
        )
    return raw


def parse_payouts(spec: str, default_property_id: int) -> List[Dict[str, Any]]:
    """Parse `addr:amt,addr:amt,...` (or `addr:prop_id:amt`) into canonical payout dicts."""
    if not spec or not spec.strip():
        raise ValueError("payouts specification must not be empty")
    entries: List[Dict[str, Any]] = []
    for raw_item in spec.split(","):
        item = raw_item.strip()
        if not item:
            continue
        parts = item.rsplit(":", 2)
        if len(parts) == 2:
            addr, amt_s = parts[0].strip(), parts[1].strip()
            prop_id = default_property_id
        elif len(parts) == 3:
            addr, prop_s, amt_s = parts[0].strip(), parts[1].strip(), parts[2].strip()
            try:
                prop_id = int(prop_s, 10)
            except ValueError as exc:
                raise ValueError(f"invalid property_id in payout '{item}'") from exc
        else:
            raise ValueError(f"invalid payout entry '{item}': expected addr:amt")

        if not addr:
            raise ValueError(f"empty address in payout '{item}'")
        try:
            amount = int(amt_s, 10)
        except ValueError as exc:
            raise ValueError(f"invalid integer amount in payout '{item}'") from exc
        if prop_id < 0 or prop_id >= (1 << 32):
            raise ValueError(f"property_id out of u32 range: {prop_id}")
        if amount <= 0 or amount >= (1 << 64):
            raise ValueError(f"payout amount must be in 1..2^64-1, got {amount}")

        entries.append({
            "address": addr,
            "property_id": prop_id,
            "amount": amount,
        })

    if not entries:
        raise ValueError("payout list must not be empty")
    return entries


def canonical_sort_payouts(payouts: Sequence[Dict[str, Any]]) -> List[Dict[str, Any]]:
    return sorted(
        payouts,
        key=lambda p: (p["address"].encode("utf-8"), int(p["property_id"]), int(p["amount"])),
    )


def compute_payout_commitment(payouts: Sequence[Dict[str, Any]]) -> bytes:
    """Matches `tl_whir_slot01::compute_payout_commitment` byte-for-byte."""
    if not payouts:
        raise ValueError("payout list must not be empty")
    ordered = canonical_sort_payouts(payouts)
    buf = bytearray(PAYOUT_COMMIT_DOMAIN)
    buf += struct.pack(">I", len(ordered))
    for p in ordered:
        addr_bytes = p["address"].encode("utf-8")
        if not addr_bytes:
            raise ValueError("empty recipient address")
        amt = int(p["amount"])
        if amt <= 0 or amt >= (1 << 64):
            raise ValueError(f"invalid payout amount: {amt}")
        prop_id = int(p["property_id"])
        buf += struct.pack(">I", len(addr_bytes))
        buf += addr_bytes
        buf += struct.pack(">IQ", prop_id, amt)
    return keccak256(bytes(buf))


# ---------------------------------------------------------------------------
# Deterministic Quantized Looped-Layer Neural Network (Vault-Setup Witness)
# ---------------------------------------------------------------------------

def _keccak_stream(seed: bytes, n_bytes: int) -> bytes:
    out = bytearray()
    ctr = 0
    pack_q = struct.Struct(">Q").pack
    while len(out) < n_bytes:
        out += keccak256(seed + pack_q(ctr))
        ctr += 1
    return bytes(out[:n_bytes])


def _clamp_i16(x: int) -> int:
    if x < -32768:
        return -32768
    if x > 32767:
        return 32767
    return x


def _to_goldilocks(x: int) -> int:
    return x % GOLDILOCKS_MODULUS


def run_quantized_looped_network(
    model_seed_bytes: bytes,
    witness_size: int = 4096,
    layer_dim: int = 64,
    num_loops: int = 4,
) -> Tuple[List[int], Dict[str, Any]]:
    """Evaluate a deterministic 4-iteration quantized looped 64x64 residual block.

    Committed ONCE at vault setup (independent of settlement nonce or payouts).
    All arithmetic is exact fixed-point int16/int64 (Q10 matmul shift), mapped
    canonically into the Goldilocks prime field (p = 2^64 - 2^32 + 1).
    """
    if witness_size < 16 or (witness_size & (witness_size - 1)) != 0:
        raise ValueError(f"witness_size must be a power of 2 >= 16, got {witness_size}")

    # 1. Fixed quantized model weights W (64x64 int16 in [-512, 511]) and bias b ([-1024, 1023])
    w_seed = keccak256(MODEL_WEIGHTS_DOMAIN + struct.pack(">II", layer_dim, num_loops) + model_seed_bytes)
    w_raw = _keccak_stream(w_seed + b"W", layer_dim * layer_dim * 2)
    b_raw = _keccak_stream(w_seed + b"B", layer_dim * 2)

    w_unpack = struct.unpack(f"<{layer_dim * layer_dim}h", w_raw)
    weights: List[List[int]] = [
        [(w_unpack[r * layer_dim + c] >> 6) for c in range(layer_dim)]
        for r in range(layer_dim)
    ]
    bias: List[int] = [(x >> 5) for x in struct.unpack(f"<{layer_dim}h", b_raw)]

    # 2. Deterministic model calibration input h^(0) (64 int16 values in [-2048, 2047])
    in_seed = keccak256(MODEL_INPUT_DOMAIN + model_seed_bytes)
    h0_raw = _keccak_stream(in_seed, layer_dim * 2)
    h0: List[int] = [(x >> 4) for x in struct.unpack(f"<{layer_dim}h", h0_raw)]

    # 3. 4-iteration looped residual block:
    #    z^(t) = ((W * h^(t)) >> 10) + b
    #    h^(t+1) = clamp_i16(h^(t) + ReLU(z^(t)))
    pre_acts: List[List[int]] = []
    hidden_states: List[List[int]] = []
    h_cur = list(h0)
    for _loop in range(num_loops):
        z_next: List[int] = []
        h_next: List[int] = []
        for r in range(layer_dim):
            row = weights[r]
            acc = 0
            for c in range(layer_dim):
                acc += row[c] * h_cur[c]
            z_val = (acc >> 10) + bias[r]
            relu_z = z_val if z_val > 0 else 0
            h_val = _clamp_i16(h_cur[r] + relu_z)
            z_next.append(z_val)
            h_next.append(h_val)
        pre_acts.append(z_next)
        hidden_states.append(h_next)
        h_cur = h_next

    # 4. Readout logits & energy block (64 elements)
    final_h = hidden_states[-1]
    readout: List[int] = []
    for i in range(layer_dim):
        quad = final_h[i] * final_h[(i + 1) % layer_dim] + bias[i]
        readout.append(_to_goldilocks(quad))

    # 5. Assemble power-of-2 Goldilocks witness vector (all slots populated from real trace)
    trace: List[int] = []
    trace.extend(_to_goldilocks(x) for x in h0)
    for z in pre_acts:
        trace.extend(_to_goldilocks(x) for x in z)
    for h in hidden_states:
        trace.extend(_to_goldilocks(x) for x in h)
    trace.extend(readout)

    row_cursor = 0
    while len(trace) < witness_size:
        loop_idx = row_cursor % num_loops
        r = row_cursor % layer_dim
        h_vec = hidden_states[loop_idx]
        w_row = weights[r]
        needed = min(layer_dim, witness_size - len(trace))
        for c in range(needed):
            prod = (w_row[c] * h_vec[c]) + bias[(r + c) % layer_dim]
            trace.append(_to_goldilocks(prod))
        row_cursor += 1

    witness = trace[:witness_size]

    summary = {
        "architecture": f"{num_loops}x-looped-{layer_dim}x{layer_dim}-int16-residual",
        "witness_size": witness_size,
        "layer_dims": [layer_dim, layer_dim],
        "final_hidden_l1_norm": sum(abs(v) for v in final_h),
    }
    return witness, summary


# ---------------------------------------------------------------------------
# Fixed Base-Field LinearForm, Canonical Hashing, Predicate & Dummy Witness
# ---------------------------------------------------------------------------

def build_base_field_linear_form(
    kind: str,
    model_seed_bytes: bytes,
    witness_size: int,
) -> Tuple[Dict[str, Any], List[int]]:
    """Build a fixed base-field-only LinearFormSpec (`c1 == 0 && c2 == 0`).

    Returns `(spec_dict, weights_base)` where every weight is in `[0, GOLDILOCKS_MODULUS)`
    so `<witness, weights>` lies strictly in the Goldilocks base field as required by
    `ExactBaseField` and `SignedBaseFieldRange` predicates.
    """
    p = GOLDILOCKS_MODULUS
    lf_seed = keccak256(LINEAR_FORM_SEED_DOMAIN + struct.pack(">I", witness_size) + model_seed_bytes)

    if kind == "covector":
        raw = _keccak_stream(lf_seed + b"BASECOV", witness_size * 8)
        weights = [v % p for v in struct.unpack(f"<{witness_size}Q", raw)]
        if weights[0] == 0:
            weights[0] = 1
        return {"kind": "covector", "weights": weights}, weights

    if kind == "seeded_covector":
        spec = {
            "kind": "seeded_covector",
            "seed_hex": lf_seed.hex(),
            "size": witness_size,
            "base_field_only": True,
        }
        weights = expand_base_field_linear_form(spec, witness_size)
        return spec, weights

    raise ValueError(f"unsupported linear form kind '{kind}' (expected covector or seeded_covector)")


def expand_base_field_linear_form(spec: Dict[str, Any], expected_size: Optional[int] = None) -> List[int]:
    """Expand a `covector` or base-field `seeded_covector` JSON object into base-field u64 weights."""
    p = GOLDILOCKS_MODULUS
    kind = spec.get("kind")
    if kind == "covector":
        raw_weights = spec.get("weights")
        if not isinstance(raw_weights, list) or not raw_weights:
            raise ValueError("covector linear_form missing non-empty weights array")
        if expected_size is not None and len(raw_weights) != expected_size:
            raise ValueError(f"linear_form weight count {len(raw_weights)} != expected {expected_size}")
        out: List[int] = []
        for idx, item in enumerate(raw_weights):
            if isinstance(item, int) and not isinstance(item, bool):
                c0 = item
            elif isinstance(item, list) and len(item) == 3 and item[1] == 0 and item[2] == 0:
                c0 = int(item[0])
            else:
                raise ValueError(f"non-base-field covector weight at index {idx}: {item!r}")
            if c0 < 0 or c0 >= p:
                raise ValueError(f"non-canonical Goldilocks weight at index {idx}: {c0}")
            out.append(c0)
        return out

    if kind == "seeded_covector":
        size = int(spec["size"])
        if expected_size is not None and size != expected_size:
            raise ValueError(f"seeded_covector size {size} != expected {expected_size}")
        if not spec.get("base_field_only", False):
            raise ValueError("seeded_covector must set base_field_only=true for base-field predicates")
        seed = decode_hex_exact("linear_form.seed_hex", str(spec["seed_hex"]), 32)
        prefix = SEEDED_COVECTOR_DOMAIN + seed
        unpack_q = struct.Struct("<Q").unpack_from
        pack_be_q = struct.Struct(">Q").pack
        return [unpack_q(keccak256(prefix + pack_be_q(idx)), 0)[0] % p for idx in range(size)]

    raise ValueError(f"unsupported linear_form kind for base-field expansion: {kind!r}")


def compute_linear_form_hash(weights_base: Sequence[int]) -> bytes:
    """Matches `tl_whir_slot01::hash_query_vector` for base-field weights `[c0, 0, 0]`."""
    buf = bytearray(LINEAR_FORM_HASH_DOMAIN)
    buf += struct.pack(">I", len(weights_base))
    pack3 = struct.Struct(">QQQ").pack
    for c0 in weights_base:
        buf += pack3(c0, 0, 0)
    return keccak256(bytes(buf))


def evaluate_base_dot(witness: Sequence[int], weights_base: Sequence[int]) -> int:
    """Compute exact `<witness, weights_base> mod GOLDILOCKS_MODULUS` (`c1 == 0, c2 == 0`)."""
    if len(witness) != len(weights_base):
        raise ValueError(f"witness len {len(witness)} != weights len {len(weights_base)}")
    p = GOLDILOCKS_MODULUS
    acc = 0
    for w, c in zip(witness, weights_base):
        acc = (acc + w * c) % p
    return acc


def build_predicate(eval_c0: int, kind: str = "signed_base_field_range", range_margin: int = 1_000_000) -> Dict[str, Any]:
    """Construct a `Slot01Predicate` JSON object satisfied by `[eval_c0, 0, 0]`."""
    if kind == "exact_base_field":
        return {"kind": "exact_base_field", "target": eval_c0}
    if kind == "signed_base_field_range":
        if range_margin < 0:
            raise ValueError("range_margin must be >= 0")
        signed = goldilocks_to_signed_i64(eval_c0)
        lo = max(-GOLDILOCKS_HALF_MODULUS, signed - range_margin)
        hi = min(GOLDILOCKS_HALF_MODULUS, signed + range_margin)
        return {"kind": "signed_base_field_range", "min_i64": lo, "max_i64": hi}
    raise ValueError(f"unsupported predicate kind '{kind}'")


def build_dummy_witness(weights_base: Sequence[int], target_eval_c0: int) -> List[int]:
    """Fabricate a sparse dummy witness satisfying `<dummy, weights_base> == target_eval_c0 (mod p)`.

    Used to verify that Slot 0x01's pinned commitment root blocks arbitrary dummy witnesses
    even when their linear-form evaluation passes the exact same policy predicate.
    """
    p = GOLDILOCKS_MODULUS
    target = target_eval_c0 % p
    nz_idx = next((i for i, w in enumerate(weights_base) if (w % p) != 0), None)
    if nz_idx is None:
        raise ValueError("cannot fabricate dummy witness for all-zero linear form")
    inv_w = pow(weights_base[nz_idx] % p, p - 2, p)
    dummy = [0] * len(weights_base)
    dummy[nz_idx] = (target * inv_w) % p
    # Sanity invariant
    assert evaluate_base_dot(dummy, weights_base) == target
    return dummy


# ---------------------------------------------------------------------------
# Self-Test Suite
# ---------------------------------------------------------------------------

def run_selftest() -> int:
    # 1. Official Ethereum / Keccak-256 test vectors (NOT SHA3-256)
    vectors = [
        (b"", "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"),
        (b"abc", "4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45"),
        (
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
            "45d3b367a6904e6e8d502ee04999a7c27647f91fa845d456525fd352ae3d7371",
        ),
        (b"a" * 135, "34367dc248bbd832f4e3e69dfaac2f92638bd0bbd18f2912ba4ef454919cf446"),
        (b"a" * 136, "a6c4d403279fe3e0af03729caada8374b5ca54d8065329a3ebcaeb4b60aa386e"),
        (b"a" * 200, "96ea54061def936c4be90b518992fdc6f12f535068a256229aca54267b4d084d"),
    ]
    for msg, expected in vectors:
        got = keccak256(msg).hex()
        if got != expected:
            print(f"SELFTEST FAIL: keccak256(len={len(msg)}) = {got}, expected {expected}", file=sys.stderr)
            return 1

    import hashlib
    if keccak256(b"").hex() == hashlib.sha3_256(b"").hexdigest():
        print("SELFTEST FAIL: keccak256 matched sha3_256!", file=sys.stderr)
        return 1
    for length in (0, 1, 3, 56, 134, 135, 136, 137, 200, 271, 272, 273, 1000):
        sample = bytes((i * 37 + 11) & 0xFF for i in range(length))
        if _sponge_256(sample, 0x06) != hashlib.sha3_256(sample).digest():
            print(f"SELFTEST FAIL: sponge boundary mismatch at len={length}", file=sys.stderr)
            return 1

    # 2. Canonical payout commitment order-independence & +1 sensitivity
    p_a = [
        {"address": "bcrt1qpayee_a", "property_id": 1, "amount": 500},
        {"address": "bcrt1qpayee_b", "property_id": 1, "amount": 300},
        {"address": "bcrt1qpayee_c", "property_id": 1, "amount": 200},
    ]
    c1 = compute_payout_commitment(p_a)
    if c1 != compute_payout_commitment(list(reversed(p_a))):
        print("SELFTEST FAIL: payout commitment not order-independent", file=sys.stderr)
        return 1
    p_tampered = [dict(x) for x in p_a]
    p_tampered[0]["amount"] += 1
    if compute_payout_commitment(p_tampered) == c1:
        print("SELFTEST FAIL: payout commitment insensitive to +1 amount change", file=sys.stderr)
        return 1

    # 3. Vault-setup 2^12 looped-layer witness, base-field LinearForm, predicate, and dummy witness
    t0 = time.perf_counter()
    model_seed = keccak256(b"tl-slot01-looped-mlp-v1")
    witness, summary = run_quantized_looped_network(model_seed, witness_size=1 << 12)
    if len(witness) != 4096 or any(v < 0 or v >= GOLDILOCKS_MODULUS for v in witness):
        print("SELFTEST FAIL: invalid Goldilocks witness vector", file=sys.stderr)
        return 1

    cov_spec, cov_weights = build_base_field_linear_form("covector", model_seed, 4096)
    eval_c0 = evaluate_base_dot(witness, cov_weights)
    pred = build_predicate(eval_c0, "signed_base_field_range")
    signed_eval = goldilocks_to_signed_i64(eval_c0)
    if not (pred["min_i64"] <= signed_eval <= pred["max_i64"]):
        print("SELFTEST FAIL: predicate does not contain honest eval", file=sys.stderr)
        return 1

    lf_hash = compute_linear_form_hash(cov_weights)

    # Verify dummy witness hits EXACT same base-field eval while differing from honest witness
    dummy = build_dummy_witness(cov_weights, eval_c0)
    if dummy == witness or evaluate_base_dot(dummy, cov_weights) != eval_c0:
        print("SELFTEST FAIL: dummy witness invariant failed", file=sys.stderr)
        return 1

    # Also verify seeded_covector(base_field_only=True) expansion
    seeded_spec, seeded_weights = build_base_field_linear_form("seeded_covector", model_seed, 4096)
    if not seeded_spec.get("base_field_only") or len(seeded_weights) != 4096:
        print("SELFTEST FAIL: seeded_covector base_field_only check failed", file=sys.stderr)
        return 1

    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    result = {
        "selftest": "PASS",
        "keccak256_empty": keccak256(b"").hex(),
        "keccak256_abc": keccak256(b"abc").hex(),
        "payout_commitment": c1.hex(),
        "witness_size": len(witness),
        "layer_dims": summary["layer_dims"],
        "linear_form_kind": cov_spec["kind"],
        "linear_form_hash": lf_hash.hex(),
        "eval_c0": eval_c0,
        "eval_signed_i64": signed_eval,
        "predicate": pred,
        "dummy_eval_matches": evaluate_base_dot(dummy, cov_weights) == eval_c0,
        "elapsed_ms": round(elapsed_ms, 2),
    }
    print(json.dumps(result, indent=2))
    return 0


# ---------------------------------------------------------------------------
# JSON File Writer Helper
# ---------------------------------------------------------------------------

def _write_json(path_str: str, payload: Any) -> None:
    parent = os.path.dirname(os.path.abspath(path_str))
    if parent:
        os.makedirs(parent, exist_ok=True)
    with open(path_str, "w", encoding="utf-8", newline="\n") as fh:
        json.dump(payload, fh, indent=2)
        fh.write("\n")


# ---------------------------------------------------------------------------
# CLI Entry Point
# ---------------------------------------------------------------------------

def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Hardened TradeLayer Slot 0x01 looped-layer NN witness, predicate, and public-inputs exporter."
    )
    p.add_argument("--selftest", action="store_true", help="Run built-in Keccak-256, predicate, and dummy-witness self-tests.")

    # Vault-setup witness / linear-form / predicate options
    p.add_argument("--out-witness", help="Output path for WitnessJson (`tl-whir-slot01 commit --witness`).")
    p.add_argument("--out-predicate", help="Optional output path for Slot01Predicate JSON (`tl-whir-slot01 commit --predicate`).")
    p.add_argument("--out-linear-form", help="Optional output path for standalone base-field LinearFormSpec JSON.")
    p.add_argument("--num-vars", type=int, default=12, help="log2(witness_size), default 12 (2^12 = 4096).")
    p.add_argument("--model-seed", default="tl-slot01-looped-mlp-v1", help="Deterministic model seed label for vault-setup witness.")
    p.add_argument(
        "--linear-form",
        choices=("covector", "seeded_covector"),
        default="covector",
        help="Base-field LinearFormSpec encoding (default: covector).",
    )
    p.add_argument(
        "--predicate-kind",
        choices=("signed_base_field_range", "exact_base_field"),
        default="signed_base_field_range",
        help="Predicate type emitted to --out-predicate (default: signed_base_field_range).",
    )
    p.add_argument("--range-margin", type=int, default=1_000_000, help="Signed range +/- margin around honest eval_c0.")

    # Adversarial dummy-witness mode
    p.add_argument(
        "--dummy-witness",
        action="store_true",
        help="Emit a fabricated sparse dummy witness hitting the exact same passing base-field eval_c0.",
    )
    p.add_argument(
        "--linear-form-file",
        help="Existing fixed lf.json (from `tl-whir-slot01 commit`) used with --dummy-witness.",
    )
    p.add_argument(
        "--target-eval",
        type=int,
        default=None,
        help="Target Goldilocks base-field c0 for --dummy-witness (defaults to honest model eval).",
    )

    # Per-settlement PublicInputsJson options
    p.add_argument("--out-public-inputs", help="Output path for hardened PublicInputsJson (`tl-whir-slot01 prove --public-inputs`).")
    p.add_argument("--vault-id", help="Full 32-byte vault_id in hex (64 hex chars, optional 0x prefix).")
    p.add_argument("--nonce", type=int, help="Monotonic uint64 settlement nonce.")
    p.add_argument("--property-id", type=int, help="TradeLayer uint32 property_id.")
    p.add_argument("--payouts", help="Comma-separated payouts: addr:amt,addr:amt,... (or addr:prop_id:amt).")
    p.add_argument("--chain-id", default="REGT", help="4-char ASCII chain_id (default: REGT).")
    p.add_argument("--vk-hash", default=None, help="Optional 32-byte hardened Slot 0x01 vk_hash hex.")
    p.add_argument("--claimed-eval", type=int, default=None, help="Optional base-field claimed_eval u64.")
    return p


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    if args.selftest:
        return run_selftest()

    want_witness = bool(args.out_witness or args.out_predicate or args.out_linear_form or args.dummy_witness)
    want_pi = bool(args.out_public_inputs)

    if not want_witness and not want_pi:
        parser.error("specify --out-witness, --out-public-inputs, --dummy-witness, or --selftest")

    if args.num_vars < 4 or args.num_vars > 24:
        parser.error("--num-vars must be between 4 and 24")

    t0 = time.perf_counter()
    summary_out: Dict[str, Any] = {"ok": True}

    # --- Vault Setup or Rogue Dummy-Witness Emission ---
    if want_witness:
        witness_size = 1 << args.num_vars
        model_seed_bytes = keccak256(args.model_seed.encode("utf-8"))

        if args.dummy_witness:
            if not args.out_witness:
                parser.error("--dummy-witness requires --out-witness")
            if args.linear_form_file:
                with open(args.linear_form_file, "r", encoding="utf-8") as fh:
                    lf_spec = json.load(fh)
                weights_base = expand_base_field_linear_form(lf_spec)
                witness_size = len(weights_base)
            else:
                lf_spec, weights_base = build_base_field_linear_form(
                    args.linear_form, model_seed_bytes, witness_size
                )

            if args.target_eval is not None:
                target_eval = args.target_eval
            else:
                honest_w, _ = run_quantized_looped_network(model_seed_bytes, witness_size=witness_size)
                target_eval = evaluate_base_dot(honest_w, weights_base)

            witness = build_dummy_witness(weights_base, target_eval)
            eval_c0 = evaluate_base_dot(witness, weights_base)
            lf_hash = compute_linear_form_hash(weights_base)
            layer_dims = [64, 64]
            summary_out["mode"] = "dummy_witness"
        else:
            witness, model_summary = run_quantized_looped_network(
                model_seed_bytes, witness_size=witness_size
            )
            lf_spec, weights_base = build_base_field_linear_form(
                args.linear_form, model_seed_bytes, witness_size
            )
            eval_c0 = evaluate_base_dot(witness, weights_base)
            lf_hash = compute_linear_form_hash(weights_base)
            layer_dims = model_summary["layer_dims"]
            summary_out["mode"] = "vault_setup"
            summary_out["model"] = model_summary

        predicate = build_predicate(eval_c0, args.predicate_kind, args.range_margin)
        signed_eval = goldilocks_to_signed_i64(eval_c0)

        if args.out_witness:
            witness_json: Dict[str, Any] = {
                "witness": witness,
                "layer_dims": layer_dims,
                "linear_form": lf_spec,
            }
            _write_json(args.out_witness, witness_json)
            summary_out["out_witness"] = os.path.abspath(args.out_witness)

        if args.out_linear_form:
            _write_json(args.out_linear_form, lf_spec)
            summary_out["out_linear_form"] = os.path.abspath(args.out_linear_form)

        if args.out_predicate:
            _write_json(args.out_predicate, predicate)
            summary_out["out_predicate"] = os.path.abspath(args.out_predicate)

        summary_out["witness_size"] = witness_size
        summary_out["linear_form_kind"] = lf_spec["kind"]
        summary_out["linear_form_hash"] = lf_hash.hex()
        summary_out["eval_c0"] = eval_c0
        summary_out["eval_limbs"] = [eval_c0, 0, 0]
        summary_out["eval_signed_i64"] = signed_eval
        summary_out["predicate"] = predicate

    # --- Per-Settlement Hardened PublicInputsJson Emission ---
    if want_pi:
        missing = [
            flag
            for flag, val in (
                ("--vault-id", args.vault_id),
                ("--nonce", args.nonce),
                ("--property-id", args.property_id),
                ("--payouts", args.payouts),
            )
            if val is None
        ]
        if missing:
            parser.error(f"--out-public-inputs requires: {', '.join(missing)}")

        chain_id_bytes = args.chain_id.encode("ascii")
        if len(chain_id_bytes) != 4 or not all(0x21 <= b <= 0x7E for b in chain_id_bytes):
            parser.error("--chain-id must be exactly 4 printable non-whitespace ASCII bytes")
        if args.nonce < 0 or args.nonce >= (1 << 64):
            parser.error("--nonce must be a valid uint64")
        if args.property_id < 0 or args.property_id >= (1 << 32):
            parser.error("--property-id must be a valid uint32")

        vault_id_bytes = decode_hex_exact("vault_id", args.vault_id, 32)
        vk_hash_hex = decode_hex_exact("vk_hash", args.vk_hash, 32).hex() if args.vk_hash else None
        payouts = canonical_sort_payouts(parse_payouts(args.payouts, args.property_id))
        payout_commit = compute_payout_commitment(payouts)

        pi_json: Dict[str, Any] = {
            "version": SLOT01_VERSION,
            "slot_id": SLOT01_ID,
            "chain_id": args.chain_id,
            "vault_id": vault_id_bytes.hex(),
            "nonce": args.nonce,
            "payouts": payouts,
            "payout_commitment": payout_commit.hex(),
        }
        if vk_hash_hex is not None:
            pi_json["vk_hash"] = vk_hash_hex
        if args.claimed_eval is not None:
            if args.claimed_eval < 0 or args.claimed_eval >= GOLDILOCKS_MODULUS:
                parser.error("--claimed-eval must be < Goldilocks modulus")
            pi_json["claimed_eval"] = args.claimed_eval

        _write_json(args.out_public_inputs, pi_json)
        summary_out["chain_id"] = args.chain_id
        summary_out["vault_id"] = vault_id_bytes.hex()
        summary_out["nonce"] = args.nonce
        summary_out["payout_commitment"] = payout_commit.hex()
        summary_out["vk_hash"] = vk_hash_hex
        summary_out["out_public_inputs"] = os.path.abspath(args.out_public_inputs)

    summary_out["export_ms"] = round((time.perf_counter() - t0) * 1000.0, 2)
    print(json.dumps(summary_out, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
