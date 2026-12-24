"""Pure-Python stdlib secp256k1 + BIP-143 P2WSH/P2WPKH + BIP-340 Schnorr +
BIP-341/342 Taproot + QPVM-TAP-01 adjunct builder for TL-QPROOF-CHANNEL-01.

Pinned upstream reference formulas:
- QPVM-TAP-01 (`QproofVM` PR #26 @ `b9860068edbcfff7f54fd21c96341a16debe605f`,
  `research/qpvm-tap-01/tap_adjunct.py`): 194-byte fixed-width manifest,
  34-byte unspendable `OP_RETURN PUSH32 C` leaf, depth-1 65-byte control block.
- BIP-340 / BIP-341 / BIP-342 Taproot key-path (2-of-2 MuSig2-style aggregated
  Schnorr) and script-path (`<xpk_A> OP_CHECKSIG <xpk_B> OP_CHECKSIGADD OP_2 OP_EQUAL`).

Synthetic isolated regtest fixture keys only; variable-time reference arithmetic.
"""

from __future__ import annotations

import hashlib
import struct
from dataclasses import dataclass
from typing import Any, Dict, List, Optional, Sequence, Tuple

P = 2**256 - 2**32 - 977
N = 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141
G = (
    0x79BE667EF9DCBBAC55A06295CE870B07029BFCDB2DCE28D959F2815B16F81798,
    0x483ADA7726A3C4655DA4FBFC0E1108A8FD17B448A68554199C47D08FFB10D4B8,
)

P2A_SCRIPT_PUBKEY = bytes.fromhex("51024e73")
P2A_DEFAULT_SATS = 240
TAPSCRIPT_LEAF_VERSION = 0xC0


# ------------------------------------------------------------------ Hashes & Varint


def sha256(data: bytes) -> bytes:
    return hashlib.sha256(data).digest()


def hash256(data: bytes) -> bytes:
    return sha256(sha256(data))


def hash160(data: bytes) -> bytes:
    return hashlib.new("ripemd160", sha256(data)).digest()


def tagged_hash(tag: str, data: bytes) -> bytes:
    t = sha256(tag.encode("ascii"))
    return sha256(t + t + data)


def compact_size(n: int) -> bytes:
    if n < 0xFD:
        return bytes([n])
    if n <= 0xFFFF:
        return b"\xfd" + struct.pack("<H", n)
    if n <= 0xFFFFFFFF:
        return b"\xfe" + struct.pack("<I", n)
    return b"\xff" + struct.pack("<Q", n)


def op_return_script(payload: bytes) -> bytes:
    if len(payload) < 0x4C:
        return b"\x6a" + bytes([len(payload)]) + payload
    if len(payload) <= 0xFF:
        return b"\x6a\x4c" + bytes([len(payload)]) + payload
    return b"\x6a\x4d" + struct.pack("<H", len(payload)) + payload


# ------------------------------------------------------------------ secp256k1 Math


Point = Optional[Tuple[int, int]]


def point_add(a: Point, b: Point) -> Point:
    if a is None:
        return b
    if b is None:
        return a
    x1, y1 = a
    x2, y2 = b
    if x1 == x2:
        if (y1 + y2) % P == 0:
            return None
        lam = (3 * x1 * x1) * pow(2 * y1, -1, P) % P
    else:
        lam = (y2 - y1) * pow(x2 - x1, -1, P) % P
    x3 = (lam * lam - x1 - x2) % P
    y3 = (lam * (x1 - x3) - y1) % P
    return (x3, y3)


def point_mul(k: int, pt: Point = G) -> Point:
    k %= N
    if k == 0 or pt is None:
        return None
    res: Point = None
    addend: Point = pt
    while k:
        if k & 1:
            res = point_add(res, addend)
        addend = point_add(addend, addend)
        k >>= 1
    return res


def compress_pubkey(pt: Tuple[int, int]) -> bytes:
    x, y = pt
    return bytes([0x02 | (y & 1)]) + x.to_bytes(32, "big")


def lift_x(xb: bytes) -> Tuple[int, int]:
    if len(xb) != 32:
        raise ValueError("expected 32-byte x-only pubkey")
    x = int.from_bytes(xb, "big")
    if x >= P:
        raise ValueError("x out of field range")
    c = (x * x * x + 7) % P
    y = pow(c, (P + 1) // 4, P)
    if (y * y) % P != c:
        raise ValueError("x not on secp256k1")
    return (x, y if y % 2 == 0 else P - y)


def normalize_even_y(priv: int) -> Tuple[int, Tuple[int, int], bytes]:
    priv %= N
    pt = point_mul(priv)
    assert pt is not None
    if pt[1] & 1:
        priv = N - priv
        pt = (pt[0], P - pt[1])
    return priv, pt, pt[0].to_bytes(32, "big")


# ------------------------------------------------------------------ ECDSA (BIP-143 / Low-S)


def ecdsa_sign_der_all(priv: int, digest32: bytes) -> bytes:
    """Deterministic RFC-6979-style low-S ECDSA signature with SIGHASH_ALL (0x01)."""
    z = int.from_bytes(digest32, "big") % N
    counter = 0
    while True:
        k_bytes = sha256(
            b"TL-BENCH-ECDSA-K|"
            + priv.to_bytes(32, "big")
            + digest32
            + counter.to_bytes(4, "big")
        )
        k = int.from_bytes(k_bytes, "big") % N
        counter += 1
        if k == 0:
            continue
        pt = point_mul(k)
        assert pt is not None
        r = pt[0] % N
        if r == 0:
            continue
        s = (pow(k, -1, N) * (z + r * priv)) % N
        if s == 0:
            continue
        if s > N // 2:
            s = N - s
        return _der_encode(r, s) + b"\x01"


def _der_int(v: int) -> bytes:
    b = v.to_bytes((v.bit_length() + 7) // 8 or 1, "big")
    if b[0] & 0x80:
        b = b"\x00" + b
    return b"\x02" + bytes([len(b)]) + b


def _der_encode(r: int, s: int) -> bytes:
    body = _der_int(r) + _der_int(s)
    return b"\x30" + bytes([len(body)]) + body


# ------------------------------------------------------------------ BIP-340 Schnorr & BIP-341 Taproot


def schnorr_sign_bip340(
    priv: int,
    msg32: bytes,
    aux32: bytes = b"\x00" * 32,
    *,
    even_priv_and_xonly: Optional[Tuple[int, bytes]] = None,
) -> bytes:
    """Exact BIP-340 Schnorr signing (64 bytes, SIGHASH_DEFAULT)."""
    if even_priv_and_xonly is not None:
        d, px = even_priv_and_xonly
    else:
        d, _, px = normalize_even_y(priv)
    t_xor = bytes(a ^ b for a, b in zip(d.to_bytes(32, "big"), tagged_hash("BIP0340/aux", aux32)))
    rand = tagged_hash("BIP0340/nonce", t_xor + px + msg32)
    k0 = int.from_bytes(rand, "big") % N
    if k0 == 0:
        raise ValueError("zero nonce")
    r_pt = point_mul(k0)
    assert r_pt is not None
    k = k0 if (r_pt[1] & 1) == 0 else (N - k0)
    rx = r_pt[0].to_bytes(32, "big")
    e = int.from_bytes(tagged_hash("BIP0340/challenge", rx + px + msg32), "big") % N
    s = (k + e * d) % N
    return rx + s.to_bytes(32, "big")


def schnorr_sign_2of2_keypath(
    priv_a_even: int,
    priv_b_even: int,
    coeff_a: int,
    coeff_b: int,
    agg_negated: bool,
    tweak_scalar: int,
    output_parity: int,
    output_xonly: bytes,
    msg32: bytes,
    nonce_salt: bytes,
) -> bytes:
    """Bilateral 2-party MuSig2-style aggregated BIP-340 Schnorr signature for Taproot key-path.

    Executes genuine two-party partial signing:
      1. Party A and Party B independently derive nonces k_a, k_b and R_a = k_a*G, R_b = k_b*G.
      2. Aggregate R = R_a + R_b (flip both k_a, k_b if R.y is odd).
      3. Party A computes partial s_a = k_a + e * d_a'; Party B computes partial s_b = k_b + e * d_b'.
      4. Aggregator combines s = (s_a + s_b + e * t') mod N -> single 64-byte BIP-340 signature.
    """
    # Effective key shares summing to tweaked even-Y secret key d_q:
    # P_agg = (-1 if agg_negated else +1) * (coeff_a*sk_a + coeff_b*sk_b)*G (even Y)
    # Q = P_agg + tweak*G; if Q.y is odd (output_parity == 1), negate entire sum.
    sign_agg = -1 if agg_negated else 1
    sign_out = -1 if output_parity == 1 else 1
    d_a_eff = (sign_out * sign_agg * coeff_a * priv_a_even) % N
    d_b_eff = (sign_out * sign_agg * coeff_b * priv_b_even) % N
    t_eff = (sign_out * tweak_scalar) % N

    k_a = int.from_bytes(tagged_hash("TL/MuSig2/nonceA", priv_a_even.to_bytes(32, "big") + msg32 + nonce_salt), "big") % N
    k_b = int.from_bytes(tagged_hash("TL/MuSig2/nonceB", priv_b_even.to_bytes(32, "big") + msg32 + nonce_salt), "big") % N
    if k_a == 0:
        k_a = 1
    if k_b == 0:
        k_b = 1
    r_a = point_mul(k_a)
    r_b = point_mul(k_b)
    r_pt = point_add(r_a, r_b)
    assert r_pt is not None
    if r_pt[1] & 1:
        k_a = (N - k_a) % N
        k_b = (N - k_b) % N
    rx = r_pt[0].to_bytes(32, "big")
    e = int.from_bytes(tagged_hash("BIP0340/challenge", rx + output_xonly + msg32), "big") % N
    s_a = (k_a + e * d_a_eff) % N
    s_b = (k_b + e * d_b_eff) % N
    s = (s_a + s_b + e * t_eff) % N
    return rx + s.to_bytes(32, "big")


def tapleaf_hash(script: bytes, leaf_version: int = TAPSCRIPT_LEAF_VERSION) -> bytes:
    return tagged_hash("TapLeaf", bytes([leaf_version]) + compact_size(len(script)) + script)


def tapbranch_hash(a: bytes, b: bytes) -> bytes:
    assert len(a) == 32 and len(b) == 32
    return tagged_hash("TapBranch", a + b if a <= b else b + a)


def taproot_output_from_tree(internal_xonly: bytes, merkle_root: bytes) -> Tuple[bytes, int, int]:
    t = int.from_bytes(tagged_hash("TapTweak", internal_xonly + merkle_root), "big")
    if t >= N:
        raise ValueError("tweak out of range")
    q = point_add(lift_x(internal_xonly), point_mul(t))
    if q is None:
        raise ValueError("point at infinity")
    return b"\x51\x20" + q[0].to_bytes(32, "big"), q[1] & 1, t


def build_two_of_two_tapscript(xpk_a: bytes, xpk_b: bytes) -> bytes:
    assert len(xpk_a) == 32 and len(xpk_b) == 32
    return b"\x20" + xpk_a + b"\xac" + b"\x20" + xpk_b + b"\xba\x52\x87"


# ------------------------------------------------------------------ Exact QPVM-TAP-01 Graft


def qpvm_tap_manifest(
    network_id: bytes,
    contract_nonce: bytes,
    backend_id: int,
    internal_xonly: bytes,
    base_tree_root: bytes,
    shadow_authority_id: bytes,
    policy_id: bytes,
) -> bytes:
    """Exact 194-byte QPVM-TAP-01 v1 manifest."""
    if backend_id not in (1, 2):
        raise ValueError("backend_id must be 1 (WHIR) or 2 (Flock)")
    m = (
        b"\x01"
        + network_id
        + contract_nonce
        + bytes([backend_id])
        + internal_xonly
        + base_tree_root
        + shadow_authority_id
        + policy_id
    )
    assert len(m) == 194
    return m


def qpvm_tap_adjunct_script(manifest: bytes) -> Tuple[bytes, bytes]:
    assert len(manifest) == 194 and manifest[0] == 1 and manifest[65] in (1, 2)
    commitment = tagged_hash("QPVM/TAP/manifest/v1", manifest)
    return b"\x6a\x20" + commitment, commitment


def qpvm_tap_check_adjunct(manifest: bytes, control_block: bytes, spk: bytes) -> bool:
    """Exact QPVM-TAP-01 top-level depth-1 adjunct opening verifier."""
    try:
        if len(spk) != 34 or spk[:2] != b"\x51\x20" or len(control_block) != 65:
            return False
        if control_block[0] not in (0xC0, 0xC1):
            return False
        script, _ = qpvm_tap_adjunct_script(manifest)
        internal = manifest[66:98]
        base_root = manifest[98:130]
        if control_block[1:33] != internal or control_block[33:65] != base_root:
            return False
        top_root = tapbranch_hash(tapleaf_hash(script), base_root)
        expected_spk, parity, _ = taproot_output_from_tree(internal, top_root)
        return expected_spk == spk and parity == (control_block[0] & 1)
    except Exception:
        return False


def compute_qproof_shadow_authority_id(
    lms_pubkey_a: bytes,
    lms_pubkey_b: bytes,
    withdraw_authority_a: str,
    withdraw_authority_b: str,
) -> bytes:
    assert len(lms_pubkey_a) == 56 and len(lms_pubkey_b) == 56
    return sha256(
        b"QPVM/TL-SHADOW-AUTH/v1|"
        + lms_pubkey_a
        + b"|"
        + lms_pubkey_b
        + b"|"
        + withdraw_authority_a.encode("ascii")
        + b"|"
        + withdraw_authority_b.encode("ascii")
    )


def make_taproot_qproof_channel(
    priv_a: int,
    priv_b: int,
    *,
    network_id: bytes,
    contract_nonce: bytes,
    shadow_authority_id: bytes,
    policy_id: bytes,
    backend_id: int = 1,
    hrp: str = "bcrt",
) -> Dict[str, Any]:
    """Constructs a BIP-341/342 2-of-2 P2TR channel output with QPVM-TAP-01 top-level adjunct."""
    sk_a, pt_a, xpk_a = normalize_even_y(priv_a)
    sk_b, pt_b, xpk_b = normalize_even_y(priv_b)
    cpub_a = compress_pubkey(pt_a)
    cpub_b = compress_pubkey(pt_b)

    # MuSig2-style KeyAgg internal key P = coeff_a * P_a + coeff_b * P_b
    key_list = tagged_hash("KeyAgg list", cpub_a + cpub_b)
    coeff_a = int.from_bytes(tagged_hash("KeyAgg coefficient", key_list + cpub_a), "big") % N
    coeff_b = int.from_bytes(tagged_hash("KeyAgg coefficient", key_list + cpub_b), "big") % N
    d_agg = (coeff_a * sk_a + coeff_b * sk_b) % N
    p_agg = point_mul(d_agg)
    assert p_agg is not None
    agg_negated = bool(p_agg[1] & 1)
    if agg_negated:
        d_agg = (N - d_agg) % N
        p_agg = (p_agg[0], P - p_agg[1])
    internal_xonly = p_agg[0].to_bytes(32, "big")

    # Base tree T: single 70-byte 2-of-2 BIP-342 Tapscript leaf
    tapscript_2of2 = build_two_of_two_tapscript(xpk_a, xpk_b)
    base_tree_root = tapleaf_hash(tapscript_2of2)

    # QPVM-TAP-01 top-level graft: TapBranch(TapLeaf(adjunct), base_tree_root)
    manifest = qpvm_tap_manifest(
        network_id=network_id,
        contract_nonce=contract_nonce,
        backend_id=backend_id,
        internal_xonly=internal_xonly,
        base_tree_root=base_tree_root,
        shadow_authority_id=shadow_authority_id,
        policy_id=policy_id,
    )
    adjunct_script, manifest_commitment = qpvm_tap_adjunct_script(manifest)
    adjunct_leaf = tapleaf_hash(adjunct_script)
    top_root = tapbranch_hash(adjunct_leaf, base_tree_root)
    spk, output_parity, tweak_scalar = taproot_output_from_tree(internal_xonly, top_root)
    output_xonly = spk[2:34]

    adjunct_cb = bytes([TAPSCRIPT_LEAF_VERSION | output_parity]) + internal_xonly + base_tree_root
    script_cb = bytes([TAPSCRIPT_LEAF_VERSION | output_parity]) + internal_xonly + adjunct_leaf
    assert qpvm_tap_check_adjunct(manifest, adjunct_cb, spk)

    return {
        "sk_a": sk_a,
        "sk_b": sk_b,
        "xpk_a": xpk_a,
        "xpk_b": xpk_b,
        "coeff_a": coeff_a,
        "coeff_b": coeff_b,
        "agg_negated": agg_negated,
        "internal_xonly": internal_xonly,
        "tweak_scalar": tweak_scalar,
        "output_xonly": output_xonly,
        "output_parity": output_parity,
        "tapscript_2of2": tapscript_2of2,
        "base_tree_root": base_tree_root,
        "manifest": manifest,
        "manifest_commitment": manifest_commitment,
        "adjunct_script": adjunct_script,
        "adjunct_leaf": adjunct_leaf,
        "adjunct_control_block": adjunct_cb,
        "script_control_block": script_cb,
        "script_pubkey": spk,
        "address": bech32m_encode(hrp, 1, output_xonly),
    }


def make_2of2_p2wsh_channel(priv_a: int, priv_b: int) -> Dict[str, Any]:
    pub_a = compress_pubkey(point_mul(priv_a))  # type: ignore[arg-type]
    pub_b = compress_pubkey(point_mul(priv_b))  # type: ignore[arg-type]
    if pub_a <= pub_b:
        pubs = [pub_a, pub_b]
        sorted_privs = [priv_a, priv_b]
    else:
        pubs = [pub_b, pub_a]
        sorted_privs = [priv_b, priv_a]
    ws = bytes([0x52, 0x21]) + pubs[0] + bytes([0x21]) + pubs[1] + bytes([0x52, 0xAE])
    prog = sha256(ws)
    spk = b"\x00\x20" + prog
    return {
        "priv_a": priv_a,
        "priv_b": priv_b,
        "pub_a": pub_a,
        "pub_b": pub_b,
        "sorted_privs": sorted_privs,
        "witness_script": ws,
        "script_pubkey": spk,
        "address": bech32_encode("bcrt", 0, prog),
    }


# ------------------------------------------------------------------ Bech32 / Bech32m


_BECH32_CHARSET = "qpzry9x8gf2tvdw0s3jn54khce6mua7l"


def _bech32_polymod(values: List[int]) -> int:
    gen = [0x3B6A57B2, 0x26508E6D, 0x1EA119FA, 0x3D4233DD, 0x2A1462B3]
    chk = 1
    for v in values:
        b = chk >> 25
        chk = ((chk & 0x1FFFFFF) << 5) ^ v
        for i in range(5):
            chk ^= gen[i] if ((b >> i) & 1) else 0
    return chk


def _bech32_hrp_expand(hrp: str) -> List[int]:
    return [ord(x) >> 5 for x in hrp] + [0] + [ord(x) & 31 for x in hrp]


def _convert_bits(data: bytes, frombits: int, tobits: int) -> List[int]:
    acc = 0
    bits = 0
    ret: List[int] = []
    maxv = (1 << tobits) - 1
    for value in data:
        acc = (acc << frombits) | value
        bits += frombits
        while bits >= tobits:
            bits -= tobits
            ret.append((acc >> bits) & maxv)
    if bits:
        ret.append((acc << (tobits - bits)) & maxv)
    return ret


def _encode_segwit(hrp: str, witver: int, witprog: bytes, const: int) -> str:
    data = [witver] + _convert_bits(witprog, 8, 5)
    polymod = _bech32_polymod(_bech32_hrp_expand(hrp) + data + [0, 0, 0, 0, 0, 0]) ^ const
    checksum = [(polymod >> 5 * (5 - i)) & 31 for i in range(6)]
    return hrp + "1" + "".join(_BECH32_CHARSET[d] for d in data + checksum)


def bech32_encode(hrp: str, witver: int, witprog: bytes) -> str:
    return _encode_segwit(hrp, witver, witprog, 1)


def bech32m_encode(hrp: str, witver: int, witprog: bytes) -> str:
    return _encode_segwit(hrp, witver, witprog, 0x2BC830A3)


# ------------------------------------------------------------------ SegWit / Taproot Tx Serialization


@dataclass
class TxIn:
    txid_hex: str
    vout: int
    sequence: int = 0xFFFFFFFD
    script_sig: bytes = b""
    witness: List[bytes] = None  # type: ignore[assignment]

    def __post_init__(self) -> None:
        if self.witness is None:
            self.witness = []

    def outpoint_bytes(self) -> bytes:
        return bytes.fromhex(self.txid_hex)[::-1] + struct.pack("<I", self.vout)


@dataclass
class Tx:
    version: int
    inputs: List[TxIn]
    outputs: List[Tuple[int, bytes]]
    locktime: int = 0

    def serialize_legacy(self) -> bytes:
        out = bytearray(struct.pack("<I", self.version))
        out += compact_size(len(self.inputs))
        for inp in self.inputs:
            out += inp.outpoint_bytes()
            out += compact_size(len(inp.script_sig)) + inp.script_sig
            out += struct.pack("<I", inp.sequence)
        out += compact_size(len(self.outputs))
        for sats, spk in self.outputs:
            out += struct.pack("<Q", sats) + compact_size(len(spk)) + spk
        out += struct.pack("<I", self.locktime)
        return bytes(out)

    def serialize(self) -> bytes:
        has_wit = any(inp.witness for inp in self.inputs)
        if not has_wit:
            return self.serialize_legacy()
        out = bytearray(struct.pack("<I", self.version))
        out += b"\x00\x01"
        out += compact_size(len(self.inputs))
        for inp in self.inputs:
            out += inp.outpoint_bytes()
            out += compact_size(len(inp.script_sig)) + inp.script_sig
            out += struct.pack("<I", inp.sequence)
        out += compact_size(len(self.outputs))
        for sats, spk in self.outputs:
            out += struct.pack("<Q", sats) + compact_size(len(spk)) + spk
        for inp in self.inputs:
            out += compact_size(len(inp.witness))
            for item in inp.witness:
                out += compact_size(len(item)) + item
        out += struct.pack("<I", self.locktime)
        return bytes(out)

    def txid(self) -> str:
        return hash256(self.serialize_legacy())[::-1].hex()

    def witness_bytes(self) -> int:
        has_wit = any(inp.witness for inp in self.inputs)
        if not has_wit:
            return 0
        # Marker (2 B) + witness stacks serialized bytes
        return len(self.serialize()) - len(self.serialize_legacy())

    def bip143_sighash_all(self, vin: int, script_code: bytes, amount_sats: int) -> bytes:
        hash_prevouts = hash256(b"".join(inp.outpoint_bytes() for inp in self.inputs))
        hash_sequence = hash256(b"".join(struct.pack("<I", inp.sequence) for inp in self.inputs))
        hash_outputs = hash256(
            b"".join(struct.pack("<Q", sats) + compact_size(len(spk)) + spk for sats, spk in self.outputs)
        )
        inp = self.inputs[vin]
        preimage = (
            struct.pack("<I", self.version)
            + hash_prevouts
            + hash_sequence
            + inp.outpoint_bytes()
            + compact_size(len(script_code))
            + script_code
            + struct.pack("<Q", amount_sats)
            + struct.pack("<I", inp.sequence)
            + hash_outputs
            + struct.pack("<I", self.locktime)
            + struct.pack("<I", 1)
        )
        return hash256(preimage)

    def bip341_sighash(
        self,
        vin: int,
        prevouts: Sequence[Tuple[int, bytes]],
        hash_type: int = 0x00,
        tapleaf: Optional[bytes] = None,
    ) -> bytes:
        assert len(prevouts) == len(self.inputs)
        sha_prevouts = sha256(b"".join(inp.outpoint_bytes() for inp in self.inputs))
        sha_amounts = sha256(b"".join(struct.pack("<Q", sats) for sats, _ in prevouts))
        sha_spks = sha256(b"".join(compact_size(len(spk)) + spk for _, spk in prevouts))
        sha_seqs = sha256(b"".join(struct.pack("<I", inp.sequence) for inp in self.inputs))
        sha_outs = sha256(
            b"".join(struct.pack("<Q", sats) + compact_size(len(spk)) + spk for sats, spk in self.outputs)
        )
        spend_type = 0x02 if tapleaf is not None else 0x00
        msg = bytearray()
        msg += bytes([0x00, hash_type])
        msg += struct.pack("<I", self.version)
        msg += struct.pack("<I", self.locktime)
        msg += sha_prevouts + sha_amounts + sha_spks + sha_seqs + sha_outs
        msg += bytes([spend_type])
        msg += struct.pack("<I", vin)
        if tapleaf is not None:
            msg += tapleaf + b"\x00" + struct.pack("<I", 0xFFFFFFFF)
        return tagged_hash("TapSighash", bytes(msg))


def sign_p2wpkh_tx(
    *,
    in_txid: str,
    in_vout: int,
    in_sats: int,
    privkey: int,
    outputs: Sequence[Tuple[int, bytes]],
) -> Tx:
    pub = compress_pubkey(point_mul(privkey))  # type: ignore[arg-type]
    h160 = hash160(pub)
    tx = Tx(2, [TxIn(in_txid, in_vout)], list(outputs))
    script_code = b"\x76\xa9\x14" + h160 + b"\x88\xac"
    digest = tx.bip143_sighash_all(0, script_code, in_sats)
    tx.inputs[0].witness = [ecdsa_sign_der_all(privkey, digest), pub]
    return tx


def sign_2of2_p2wsh_rollover(
    *,
    in_txid: str,
    in_vout: int,
    in_sats: int,
    channel: Dict[str, Any],
    outputs: Sequence[Tuple[int, bytes]],
) -> Tx:
    tx = Tx(2, [TxIn(in_txid, in_vout)], list(outputs))
    ws = channel["witness_script"]
    digest = tx.bip143_sighash_all(0, ws, in_sats)
    sig0 = ecdsa_sign_der_all(channel["sorted_privs"][0], digest)
    sig1 = ecdsa_sign_der_all(channel["sorted_privs"][1], digest)
    tx.inputs[0].witness = [b"", sig0, sig1, ws]
    return tx


def sign_2of2_p2tr_keypath_rollover(
    *,
    in_txid: str,
    in_vout: int,
    in_sats: int,
    channel: Dict[str, Any],
    outputs: Sequence[Tuple[int, bytes]],
    nonce_salt: bytes = b"rollover",
) -> Tx:
    tx = Tx(2, [TxIn(in_txid, in_vout)], list(outputs))
    sighash = tx.bip341_sighash(0, [(in_sats, channel["script_pubkey"])], hash_type=0x00, tapleaf=None)
    sig = schnorr_sign_2of2_keypath(
        channel["sk_a"],
        channel["sk_b"],
        channel["coeff_a"],
        channel["coeff_b"],
        channel["agg_negated"],
        channel["tweak_scalar"],
        channel["output_parity"],
        channel["output_xonly"],
        sighash,
        nonce_salt,
    )
    tx.inputs[0].witness = [sig]
    return tx


def sign_2of2_p2tr_scriptpath_rollover(
    *,
    in_txid: str,
    in_vout: int,
    in_sats: int,
    channel: Dict[str, Any],
    outputs: Sequence[Tuple[int, bytes]],
) -> Tx:
    tx = Tx(2, [TxIn(in_txid, in_vout)], list(outputs))
    tapleaf = tapleaf_hash(channel["tapscript_2of2"])
    sighash = tx.bip341_sighash(0, [(in_sats, channel["script_pubkey"])], hash_type=0x00, tapleaf=tapleaf)
    sig_a = schnorr_sign_bip340(
        channel["sk_a"], sighash, b"\x01" * 32, even_priv_and_xonly=(channel["sk_a"], channel["xpk_a"])
    )
    sig_b = schnorr_sign_bip340(
        channel["sk_b"], sighash, b"\x02" * 32, even_priv_and_xonly=(channel["sk_b"], channel["xpk_b"])
    )
    # BIP-342 stack bottom->top: [sig_b, sig_a, tapscript, control_block]
    tx.inputs[0].witness = [sig_b, sig_a, channel["tapscript_2of2"], channel["script_control_block"]]
    return tx
