#!/usr/bin/env python3
"""TradeLayer Slot 0x01: Quantized Looped-Layer Neural Network Witness Exporter.

Self-contained, zero-third-party-dependency Python 3 exporter that:
  1. Implements original Keccak-256 (0x01 domain padding, NOT NIST SHA3-256).
  2. Runs a deterministic 4-iteration quantized looped 64x64 int16->Goldilocks
     residual block over the settlement context and payout batch.
  3. Emits canonical WitnessJson and PublicInputsJson files directly consumable
     by `tl-whir-slot01 prove` and `tl-whir-slot01 verify`.
"""

from __future__ import annotations

import argparse
import json
import os
import struct
import sys
import time
from typing import Any, Dict, List, Sequence, Tuple

# ---------------------------------------------------------------------------
# Protocol Constants (must stay byte-for-byte synced with tl-whir-slot01/src/lib.rs)
# ---------------------------------------------------------------------------

SLOT01_VERSION = 1
SLOT01_ID = 1
SLOT01_DEFAULT_POW_BITS = 20
SLOT01_DEFAULT_RATE = 4

GOLDILOCKS_MODULUS = (1 << 64) - (1 << 32) + 1  # 0xFFFFFFFF00000001
MASK64 = (1 << 64) - 1

PAYOUT_COMMIT_DOMAIN = b"TL-SLOT01-PAYOUTS-V1\0"
SEEDED_COVECTOR_DOMAIN = b"TL-SLOT01-COVECTOR-V1\0"
MODEL_WEIGHTS_DOMAIN = b"TL-SLOT01-LOOPED-NET-V1\0"
QUERY_SEED_DOMAIN = b"TL-SLOT01-QUERY-SEED-V1\0"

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

    # Final padded block (pad10*1 with domain separator)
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
# Canonical Payout Parsing & Commitment
# ---------------------------------------------------------------------------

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
# Deterministic Quantized Looped-Layer Neural Network (int16 -> Goldilocks)
# ---------------------------------------------------------------------------

def _keccak_stream(seed: bytes, n_bytes: int) -> bytes:
    out = bytearray()
    ctr = 0
    while len(out) < n_bytes:
        out += keccak256(seed + struct.pack(">Q", ctr))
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
    chain_id: bytes,
    vault_id: bytes,
    nonce: int,
    property_id: int,
    payouts: Sequence[Dict[str, Any]],
    payout_commitment: bytes,
    witness_size: int,
    layer_dim: int = 64,
    num_loops: int = 4,
) -> Tuple[List[int], Dict[str, Any]]:
    """Evaluate a deterministic 4-iteration quantized looped 64x64 residual block.

    All arithmetic is exact fixed-point int16/int64 (Q10 matmul shift), mapped
    canonically into the Goldilocks prime field (p = 2^64 - 2^32 + 1).
    """
    if witness_size < 16 or (witness_size & (witness_size - 1)) != 0:
        raise ValueError(f"witness_size must be a power of 2 >= 16, got {witness_size}")

    ordered = canonical_sort_payouts(payouts)
    total_payout = sum(int(p["amount"]) for p in ordered)
    if total_payout <= 0 or total_payout >= (1 << 64):
        raise ValueError(f"total payout out of u64 range: {total_payout}")

    # 1. Fixed model weights W (64x64 int16 in [-512, 511]) and bias b (64 int16 in [-1024, 1023])
    model_seed = keccak256(MODEL_WEIGHTS_DOMAIN + struct.pack(">II", layer_dim, num_loops))
    w_raw = _keccak_stream(model_seed + b"W", layer_dim * layer_dim * 2)
    b_raw = _keccak_stream(model_seed + b"B", layer_dim * 2)

    w_unpack = struct.unpack(f"<{layer_dim * layer_dim}h", w_raw)
    weights: List[List[int]] = [
        [(w_unpack[r * layer_dim + c] >> 6) for c in range(layer_dim)]
        for r in range(layer_dim)
    ]
    bias: List[int] = [(x >> 5) for x in struct.unpack(f"<{layer_dim}h", b_raw)]

    # 2. Deterministic settlement context feature vector h^(0) (64 int16 values in [-2048, 2047])
    ctx_preimage = (
        b"TL-SLOT01-CTX-V1\0"
        + chain_id
        + vault_id
        + struct.pack(">QIQ", nonce, property_id, total_payout)
        + payout_commitment
    )
    ctx_seed = keccak256(ctx_preimage)
    h0_raw = _keccak_stream(ctx_seed, layer_dim * 2)
    h0: List[int] = [(x >> 4) for x in struct.unpack(f"<{layer_dim}h", h0_raw)]
    # Inject explicit normalized payout basis-point features into the leading input channels
    for idx, p in enumerate(ordered[: min(len(ordered), layer_dim // 2)]):
        bps = (int(p["amount"]) * 10_000) // total_payout
        h0[idx] = _clamp_i16((h0[idx] // 2) + (bps - 3333) // 4)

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

    # 4. Readout logits & payout batch validation summary (64 elements)
    final_h = hidden_states[-1]
    readout: List[int] = [0] * layer_dim
    # First 4 limbs: payout_commitment as little-endian u64 mod p
    pc_limbs = struct.unpack("<4Q", payout_commitment)
    for i in range(4):
        readout[i] = pc_limbs[i] % GOLDILOCKS_MODULUS
    # Metadata & totals
    readout[4] = len(ordered)
    readout[5] = property_id
    readout[6] = nonce % GOLDILOCKS_MODULUS
    readout[7] = total_payout % GOLDILOCKS_MODULUS

    # Deterministic per-payee logits and validated allocation shares
    payee_logits: List[int] = []
    for idx, p in enumerate(ordered):
        # Fold 8 final hidden units per payout slot into a deterministic quantized logit
        base = (idx * 8) % layer_dim
        logit = sum(final_h[(base + k) % layer_dim] for k in range(8))
        payee_logits.append(logit)
        slot = 8 + idx * 3
        if slot + 2 < layer_dim:
            readout[slot] = _to_goldilocks(logit)
            readout[slot + 1] = int(p["amount"]) % GOLDILOCKS_MODULUS
            readout[slot + 2] = (int(p["amount"]) * 10_000) // total_payout

    # Remaining readout slots capture final looped state energy
    for i in range(8 + len(ordered) * 3, layer_dim):
        readout[i] = _to_goldilocks(final_h[i] * final_h[(i + 1) % layer_dim])

    # 5. Assemble power-of-2 Goldilocks witness vector
    trace: List[int] = []
    trace.extend(_to_goldilocks(x) for x in h0)
    for z in pre_acts:
        trace.extend(_to_goldilocks(x) for x in z)
    for h in hidden_states:
        trace.extend(_to_goldilocks(x) for x in h)
    trace.extend(_to_goldilocks(x) for x in readout)

    # Populate remaining slots up to witness_size with looped weight-activation products
    # (for 2^12 = 4096 and dim=64, trace currently has 64 + 256 + 256 + 64 = 640 elements,
    # leaving 3456 = 54 * 64 quantized weight-activation trace elements).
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
        "num_payouts": len(ordered),
        "total_payout": total_payout,
        "payee_logits": payee_logits,
        "final_hidden_l1_norm": sum(abs(v) for v in final_h),
    }
    return witness, summary


# ---------------------------------------------------------------------------
# LinearForm Construction & Exact Field64_3 Claimed Evaluation
# ---------------------------------------------------------------------------

def build_linear_form_and_eval(
    kind: str,
    chain_id: bytes,
    vault_id: bytes,
    nonce: int,
    payout_commitment: bytes,
    witness: Sequence[int],
    compute_eval: bool = True,
) -> Tuple[Dict[str, Any], List[int] | None]:
    """Build LinearFormSpec matching `tl-whir-slot01` and optionally compute claimed_eval."""
    n = len(witness)
    seed = keccak256(
        QUERY_SEED_DOMAIN
        + chain_id
        + vault_id
        + struct.pack(">Q", nonce)
        + payout_commitment
    )
    p = GOLDILOCKS_MODULUS

    if kind == "seeded_covector":
        spec: Dict[str, Any] = {
            "kind": "seeded_covector",
            "seed_hex": seed.hex(),
            "size": n,
        }
        if not compute_eval:
            return spec, None
        # Exact match to `tl_whir_slot01::LinearFormSpec::SeededCovector::compile`
        # + `Covector::evaluate` (mixed_dot over BaseField witness & ExtField covector).
        e0 = 0
        e1 = 0
        e2 = 0
        prefix = SEEDED_COVECTOR_DOMAIN + seed
        unpack3 = struct.Struct("<3Q").unpack_from
        pack_u64_be = struct.Struct(">Q").pack
        for idx, w in enumerate(witness):
            digest = keccak256(prefix + pack_u64_be(idx))
            c0, c1, c2 = unpack3(digest, 0)
            e0 = (e0 + (c0 % p) * w) % p
            e1 = (e1 + (c1 % p) * w) % p
            e2 = (e2 + (c2 % p) * w) % p
        return spec, [e0, e1, e2]

    if kind == "covector":
        # Compact deterministic base-field weights (embedded as [weight, 0, 0] in Field64_3)
        raw = _keccak_stream(seed + b"COV", n * 8)
        weights = [v % p for v in struct.unpack(f"<{n}Q", raw)]
        spec = {
            "kind": "covector",
            "weights": weights,
        }
        if not compute_eval:
            return spec, None
        e0 = 0
        for c0, w in zip(weights, witness):
            e0 = (e0 + c0 * w) % p
        return spec, [e0, 0, 0]

    raise ValueError(f"unsupported linear form kind '{kind}' (expected seeded_covector or covector)")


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
        # Multi-block & exact rate=136 boundary vectors
        (
            b"a" * 135,
            "34367dc248bbd832f4e3e69dfaac2f92638bd0bbd18f2912ba4ef454919cf446",
        ),
        (
            b"a" * 136,
            "a6c4d403279fe3e0af03729caada8374b5ca54d8065329a3ebcaeb4b60aa386e",
        ),
        (
            b"a" * 200,
            "96ea54061def936c4be90b518992fdc6f12f535068a256229aca54267b4d084d",
        ),
    ]
    for msg, expected in vectors:
        got = keccak256(msg).hex()
        if got != expected:
            print(f"SELFTEST FAIL: keccak256(len={len(msg)}) = {got}, expected {expected}", file=sys.stderr)
            return 1

    # Cross-check sponge multi-block absorb + pad10*1 boundaries against stdlib FIPS-202 SHA3-256 (0x06)
    import hashlib
    if keccak256(b"").hex() == hashlib.sha3_256(b"").hexdigest():
        print("SELFTEST FAIL: keccak256 matched sha3_256!", file=sys.stderr)
        return 1
    for length in (0, 1, 3, 56, 134, 135, 136, 137, 200, 271, 272, 273, 1000):
        sample = bytes((i * 37 + 11) & 0xFF for i in range(length))
        if _sponge_256(sample, 0x06) != hashlib.sha3_256(sample).digest():
            print(f"SELFTEST FAIL: sponge boundary mismatch at len={length}", file=sys.stderr)
            return 1

    # 2. Verify canonical payout commitment is order-independent and +1-sensitive
    p_a = [
        {"address": "bcrt1qpayee_a", "property_id": 1, "amount": 500},
        {"address": "bcrt1qpayee_b", "property_id": 1, "amount": 300},
        {"address": "bcrt1qpayee_c", "property_id": 1, "amount": 200},
    ]
    p_rev = list(reversed(p_a))
    c1 = compute_payout_commitment(p_a)
    c2 = compute_payout_commitment(p_rev)
    if c1 != c2:
        print("SELFTEST FAIL: payout commitment not order-independent", file=sys.stderr)
        return 1
    p_tampered = [dict(x) for x in p_a]
    p_tampered[0]["amount"] += 1
    if compute_payout_commitment(p_tampered) == c1:
        print("SELFTEST FAIL: payout commitment insensitive to +1 amount change", file=sys.stderr)
        return 1

    # 3. Verify 2^12 looped-layer witness generation and Goldilocks canonical range
    t0 = time.perf_counter()
    vault_id = keccak256(b"selftest-vault-0001")
    witness, summary = run_quantized_looped_network(
        chain_id=b"REGT",
        vault_id=vault_id,
        nonce=1,
        property_id=1,
        payouts=p_a,
        payout_commitment=c1,
        witness_size=1 << 12,
    )
    if len(witness) != 4096:
        print(f"SELFTEST FAIL: expected 4096 witness elements, got {len(witness)}", file=sys.stderr)
        return 1
    if any(v < 0 or v >= GOLDILOCKS_MODULUS for v in witness):
        print("SELFTEST FAIL: witness element outside Goldilocks modulus", file=sys.stderr)
        return 1
    lf_spec, claimed = build_linear_form_and_eval(
        "seeded_covector", b"REGT", vault_id, 1, c1, witness, compute_eval=True
    )
    if lf_spec["kind"] != "seeded_covector" or lf_spec["size"] != 4096 or claimed is None:
        print("SELFTEST FAIL: invalid seeded_covector output", file=sys.stderr)
        return 1
    elapsed_ms = (time.perf_counter() - t0) * 1000.0

    result = {
        "selftest": "PASS",
        "keccak256_empty": keccak256(b"").hex(),
        "keccak256_abc": keccak256(b"abc").hex(),
        "keccak256_135a": keccak256(b"a" * 135).hex(),
        "keccak256_136a": keccak256(b"a" * 136).hex(),
        "keccak256_200a": keccak256(b"a" * 200).hex(),
        "payout_commitment": c1.hex(),
        "witness_size": len(witness),
        "layer_dims": summary["layer_dims"],
        "claimed_eval_limbs": claimed,
        "elapsed_ms": round(elapsed_ms, 2),
    }
    print(json.dumps(result, indent=2))
    return 0


# ---------------------------------------------------------------------------
# CLI Entry Point
# ---------------------------------------------------------------------------

def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Export quantized looped-layer neural network witness and Slot 0x01 public inputs."
    )
    p.add_argument("--selftest", action="store_true", help="Run built-in Keccak-256 and witness self-tests and exit.")
    p.add_argument("--vault-id", help="32-byte vault_id in hex (64 hex chars, optional 0x prefix).")
    p.add_argument("--nonce", type=int, help="Monotonic uint64 settlement nonce.")
    p.add_argument("--property-id", type=int, help="TradeLayer uint32 property_id.")
    p.add_argument("--payouts", help="Comma-separated payouts: addr:amt,addr:amt,... (or addr:prop_id:amt).")
    p.add_argument("--out-witness", help="Output path for WitnessJson.")
    p.add_argument("--out-public-inputs", help="Output path for PublicInputsJson.")
    p.add_argument("--chain-id", default="REGT", help="4-char ASCII chain_id (default: REGT).")
    p.add_argument("--num-vars", type=int, default=12, help="log2(witness_size), default 12 (2^12 = 4096).")
    p.add_argument("--vk-hash", default=None, help="Optional 32-byte Slot 0x01 vk_hash hex.")
    p.add_argument("--zk", action="store_true", help="Enable Mode::ZeroKnowledge in emitted public inputs.")
    p.add_argument("--pow-bits", type=int, default=SLOT01_DEFAULT_POW_BITS, help="WHIR PoW grinding bits (default: 20).")
    p.add_argument("--rate", type=int, default=SLOT01_DEFAULT_RATE, help="WHIR starting log2 inverse rate (default: 4).")
    p.add_argument(
        "--linear-form",
        choices=("seeded_covector", "covector"),
        default="seeded_covector",
        help="LinearFormSpec encoding (default: seeded_covector).",
    )
    p.add_argument(
        "--skip-claimed-eval",
        action="store_true",
        help="Omit claimed_eval from PublicInputsJson (tl-whir-slot01 prove computes it automatically).",
    )
    return p


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    if args.selftest:
        return run_selftest()

    missing = [
        flag
        for flag, val in (
            ("--vault-id", args.vault_id),
            ("--nonce", args.nonce),
            ("--property-id", args.property_id),
            ("--payouts", args.payouts),
            ("--out-witness", args.out_witness),
            ("--out-public-inputs", args.out_public_inputs),
        )
        if val is None
    ]
    if missing:
        parser.error(f"missing required arguments: {', '.join(missing)}")

    chain_id_bytes = args.chain_id.encode("ascii")
    if len(chain_id_bytes) != 4 or not all(0x21 <= b <= 0x7E for b in chain_id_bytes):
        parser.error("--chain-id must be exactly 4 printable non-whitespace ASCII bytes")

    if args.nonce < 0 or args.nonce >= (1 << 64):
        parser.error("--nonce must be a valid uint64")
    if args.property_id < 0 or args.property_id >= (1 << 32):
        parser.error("--property-id must be a valid uint32")
    if args.num_vars < 4 or args.num_vars > 24:
        parser.error("--num-vars must be between 4 and 24")

    vault_id_bytes = decode_hex_exact("vault_id", args.vault_id, 32)
    vk_hash_hex = decode_hex_exact("vk_hash", args.vk_hash, 32).hex() if args.vk_hash else None
    payouts = canonical_sort_payouts(parse_payouts(args.payouts, args.property_id))
    payout_commit = compute_payout_commitment(payouts)
    witness_size = 1 << args.num_vars

    t0 = time.perf_counter()
    witness, model_summary = run_quantized_looped_network(
        chain_id=chain_id_bytes,
        vault_id=vault_id_bytes,
        nonce=args.nonce,
        property_id=args.property_id,
        payouts=payouts,
        payout_commitment=payout_commit,
        witness_size=witness_size,
    )
    linear_form, claimed_eval = build_linear_form_and_eval(
        kind=args.linear_form,
        chain_id=chain_id_bytes,
        vault_id=vault_id_bytes,
        nonce=args.nonce,
        payout_commitment=payout_commit,
        witness=witness,
        compute_eval=not args.skip_claimed_eval,
    )
    eval_ms = (time.perf_counter() - t0) * 1000.0

    layer_dims = model_summary["layer_dims"]

    witness_json: Dict[str, Any] = {
        "witness": witness,
        "layer_dims": layer_dims,
        "linear_form": linear_form,
    }

    public_inputs_json: Dict[str, Any] = {
        "version": SLOT01_VERSION,
        "slot_id": SLOT01_ID,
        "chain_id": args.chain_id,
        "vault_id": vault_id_bytes.hex(),
        "nonce": args.nonce,
        "payouts": payouts,
        "payout_commitment": payout_commit.hex(),
        "witness_size": witness_size,
        "layer_dims": layer_dims,
        "pow_bits": args.pow_bits,
        "starting_rate": args.rate,
        "zk": bool(args.zk),
        "linear_form": linear_form,
    }
    if vk_hash_hex is not None:
        public_inputs_json["vk_hash"] = vk_hash_hex
    if claimed_eval is not None:
        public_inputs_json["claimed_eval"] = claimed_eval

    for path_str, payload in (
        (args.out_witness, witness_json),
        (args.out_public_inputs, public_inputs_json),
    ):
        parent = os.path.dirname(os.path.abspath(path_str))
        if parent:
            os.makedirs(parent, exist_ok=True)
        with open(path_str, "w", encoding="utf-8", newline="\n") as fh:
            json.dump(payload, fh, indent=2)
            fh.write("\n")

    summary_out = {
        "ok": True,
        "model": model_summary,
        "chain_id": args.chain_id,
        "vault_id": vault_id_bytes.hex(),
        "nonce": args.nonce,
        "payout_commitment": payout_commit.hex(),
        "vk_hash": vk_hash_hex,
        "claimed_eval": claimed_eval,
        "linear_form_kind": linear_form["kind"],
        "out_witness": os.path.abspath(args.out_witness),
        "out_public_inputs": os.path.abspath(args.out_public_inputs),
        "export_ms": round(eval_ms, 2),
    }
    print(json.dumps(summary_out, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
