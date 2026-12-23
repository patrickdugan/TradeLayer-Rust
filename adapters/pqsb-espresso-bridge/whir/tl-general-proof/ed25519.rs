//! Wrap-free KoalaBear R1CS RFC 8032 Ed25519 2-of-3 Oracle Quorum verifier.
//!
//! - Exact `F_{2^255 - 19}` arithmetic using 22 unsigned 12-bit limbs (`p(X) = 8*X^21 - 19`)
//!   with 43-point Lagrange polynomial identity checks over KoalaBear (`P_KOALA = 2,130,706,433`).
//! - Unconditional zero-wrap soundness over `\mathbb{Z}`: worst-case error-polynomial coeff
//!   `|e_k| <= 889,200,000 < 0.42 * P_KOALA`.
//! - Exact RFC 8032 point decompression (`y < P`, curve equation `-x^2 + y^2 == 1 + d*x^2*y^2`,
//!   `x[0] == sign`, rejecting identity and all 8 small-order torsion points on oracle keys).
//! - Exact FIPS 180-4 SHA-512 challenge hashing (`k = SHA512(R || A || msg) mod L`) and
//!   strict canonical scalar checks (`S < L`).
//! - Birational isomorphism `Ed25519 -> Curve25519 -> Short Weierstrass` enabling 3-mul affine
//!   addition, 4-mul doubling, and 5-mul fused `2P + Q`, combined with 128-bit in-circuit
//!   Fiat-Shamir batch challenge `z` for verifying ANY 2 distinct members of an unpinned 3-key
//!   Ed25519 oracle roster committed via `attestation_root`.
use p3_field::{Field, PrimeCharacteristicRing};
use sha2::{Digest, Sha256};
use spartan_whir::engine::F;

use crate::r1cs_ext::{Bit, Byte, CONST_COL, R1csBuilder, le_bits};
use crate::sha512::{sha512_native, sha512_r1cs};

/// `P = 2^255 - 19` in little-endian 64-bit limbs.
pub const ED_P: [u64; 4] = [
    0xffffffffffffffed,
    0xffffffffffffffff,
    0xffffffffffffffff,
    0x7fffffffffffffff,
];

/// Ed25519 prime subgroup order `L = 2^252 + 27742317777372353535851937790883648493`.
pub const ED_L: [u64; 4] = [
    0x5812631a5cf5d3ed,
    0x14def9dea2f79cd6,
    0x0000000000000000,
    0x1000000000000000,
];

/// `(P + 3) / 8 = 2^252 - 2` for square roots in `F_p` (`p = 5 mod 8`).
const SQRT_EXP: [u64; 4] = [
    0xfffffffffffffffe,
    0xffffffffffffffff,
    0xffffffffffffffff,
    0x0fffffffffffffff,
];

/// `(P - 1) / 4 = 2^253 - 5` for `sqrt(-1) = 2^((P-1)/4) mod P`.
const SQRT_M1_EXP: [u64; 4] = [
    0xfffffffffffffffb,
    0xffffffffffffffff,
    0xffffffffffffffff,
    0x1fffffffffffffff,
];

/// `P - 2` for Fermat inversion in `F_p`.
const P_MINUS_2: [u64; 4] = [
    0xffffffffffffffeb,
    0xffffffffffffffff,
    0xffffffffffffffff,
    0x7fffffffffffffff,
];

const ZERO256: [u64; 4] = [0, 0, 0, 0];
const ONE256: [u64; 4] = [1, 0, 0, 0];
const MONT_A: u64 = 486_662;

/// Proven carry bit-widths for `Fp25519` mul-add (`|c_k| < 2^(C_BITS[k]-1)`, `sum = 698`).
const C_BITS: [usize; 42] = [
    14, 15, 15, 16, 16, 16, 16, 17, 17, 17, 17, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 18, 18, 18,
    18, 18, 17, 17, 17, 17, 17, 17, 17, 17, 16, 16, 16, 16, 15, 15, 14, 12,
];

/// Proven carry bit-widths for 512-bit scalar reduction `q * L + k == h` (43 carries).
const C_BITS_L: [usize; 43] = [
    14, 15, 15, 16, 16, 16, 16, 17, 17, 17, 17, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 18, 18, 18,
    18, 18, 17, 17, 17, 17, 17, 17, 17, 17, 16, 16, 16, 16, 15, 15, 14, 14, 12,
];

pub const ORACLE_TOP_RELATION_ID: &str = "tl/oracle-ed25519-top/v2";
pub const ORACLE_TOP_PUBLIC_LEN: usize = 160; // genesis[32] || attestation_root[32] || checkpoint[32] || statement[32] || handoff_digest[32]
pub const ORACLE_TOP_WITNESS_LEN: usize = 226; // pk0[32] || pk1[32] || pk2[32] || idx0[1] || idx1[1] || sig0[64] || sig1[64]

pub const ORACLE_BOT_RELATION_ID: &str = "tl/oracle-ed25519-bot/v2";
pub const ORACLE_BOT_PUBLIC_LEN: usize = 32; // handoff_digest[32]
pub const ORACLE_BOT_WITNESS_LEN: usize = 438; // 6 SW points (384B) || k0_lo152 (19B) || k1p_lo152 (19B) || z_128 (16B)

const BOT_2BIT_STEPS: usize = 12; // 128 + 2*12 = 152 bits = 19 bytes exact
const HANDOFF_DOMAIN: &[u8] = b"TL-ED25519-HANDOFF-V2|";

// =============================================================================
// Pure-Rust 256/512-bit & Ed25519 / Short-Weierstrass Reference Arithmetic
// =============================================================================

#[inline]
pub fn cmp256(a: &[u64; 4], b: &[u64; 4]) -> std::cmp::Ordering {
    for i in (0..4).rev() {
        if a[i] != b[i] {
            return a[i].cmp(&b[i]);
        }
    }
    std::cmp::Ordering::Equal
}

#[inline]
fn is_zero256(a: &[u64; 4]) -> bool {
    (a[0] | a[1] | a[2] | a[3]) == 0
}

pub fn from_le_bytes_256(bs: &[u8; 32]) -> [u64; 4] {
    [
        u64::from_le_bytes(bs[0..8].try_into().unwrap()),
        u64::from_le_bytes(bs[8..16].try_into().unwrap()),
        u64::from_le_bytes(bs[16..24].try_into().unwrap()),
        u64::from_le_bytes(bs[24..32].try_into().unwrap()),
    ]
}

pub fn from_le_bytes_512(bs: &[u8; 64]) -> [u64; 8] {
    std::array::from_fn(|i| u64::from_le_bytes(bs[i * 8..(i + 1) * 8].try_into().unwrap()))
}

pub fn to_le_bytes_256(a: &[u64; 4]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for i in 0..4 {
        out[i * 8..(i + 1) * 8].copy_from_slice(&a[i].to_le_bytes());
    }
    out
}

fn add256(a: &[u64; 4], b: &[u64; 4]) -> ([u64; 4], u64) {
    let mut out = [0u64; 4];
    let mut carry = 0u128;
    for i in 0..4 {
        let s = (a[i] as u128) + (b[i] as u128) + carry;
        out[i] = s as u64;
        carry = s >> 64;
    }
    (out, carry as u64)
}

fn sub256(a: &[u64; 4], b: &[u64; 4]) -> ([u64; 4], u64) {
    let mut out = [0u64; 4];
    let mut borrow = 0u128;
    for i in 0..4 {
        let ai = a[i] as u128;
        let bi = (b[i] as u128) + borrow;
        if ai >= bi {
            out[i] = (ai - bi) as u64;
            borrow = 0;
        } else {
            out[i] = ((1u128 << 64) + ai - bi) as u64;
            borrow = 1;
        }
    }
    (out, borrow as u64)
}

fn mul256_wide(a: &[u64; 4], b: &[u64; 4]) -> [u64; 8] {
    let mut r = [0u64; 8];
    for i in 0..4 {
        let mut carry = 0u128;
        for j in 0..4 {
            let prod = (a[i] as u128) * (b[j] as u128) + (r[i + j] as u128) + carry;
            r[i + j] = prod as u64;
            carry = prod >> 64;
        }
        r[i + 4] = carry as u64;
    }
    r
}

fn add512(a: &[u64; 8], b: &[u64; 8]) -> [u64; 8] {
    let mut out = [0u64; 8];
    let mut carry = 0u128;
    for i in 0..8 {
        let s = (a[i] as u128) + (b[i] as u128) + carry;
        out[i] = s as u64;
        carry = s >> 64;
    }
    out
}

fn divrem512_by_256(x: &[u64; 8], m: &[u64; 4]) -> ([u64; 8], [u64; 4]) {
    let mut q = [0u64; 8];
    let mut rem = ZERO256;
    for limb_idx in (0..8).rev() {
        let limb = x[limb_idx];
        for bit in (0..64).rev() {
            let top = rem[3] >> 63;
            rem[3] = (rem[3] << 1) | (rem[2] >> 63);
            rem[2] = (rem[2] << 1) | (rem[1] >> 63);
            rem[1] = (rem[1] << 1) | (rem[0] >> 63);
            rem[0] = (rem[0] << 1) | ((limb >> bit) & 1);
            if top != 0 || cmp256(&rem, m) != std::cmp::Ordering::Less {
                rem = sub256(&rem, m).0;
                q[limb_idx] |= 1u64 << bit;
            }
        }
    }
    (q, rem)
}

fn fp_add(a: &[u64; 4], b: &[u64; 4]) -> [u64; 4] {
    let (s, c) = add256(a, b);
    if c != 0 || cmp256(&s, &ED_P) != std::cmp::Ordering::Less {
        sub256(&s, &ED_P).0
    } else {
        s
    }
}

fn fp_sub(a: &[u64; 4], b: &[u64; 4]) -> [u64; 4] {
    let (d, borrow) = sub256(a, b);
    if borrow != 0 { add256(&d, &ED_P).0 } else { d }
}

fn fp_neg(a: &[u64; 4]) -> [u64; 4] {
    if is_zero256(a) {
        ZERO256
    } else {
        sub256(&ED_P, a).0
    }
}

fn fp_mul(a: &[u64; 4], b: &[u64; 4]) -> [u64; 4] {
    divrem512_by_256(&mul256_wide(a, b), &ED_P).1
}

fn fp_sq(a: &[u64; 4]) -> [u64; 4] {
    fp_mul(a, a)
}

fn fp_pow(base: &[u64; 4], exp: &[u64; 4]) -> [u64; 4] {
    let mut res = ONE256;
    let mut cur = *base;
    for limb in exp {
        for bit in 0..64 {
            if ((limb >> bit) & 1) == 1 {
                res = fp_mul(&res, &cur);
            }
            cur = fp_sq(&cur);
        }
    }
    res
}

fn fp_inv(a: &[u64; 4]) -> [u64; 4] {
    fp_pow(a, &P_MINUS_2)
}

fn fp_sqrt_m1() -> [u64; 4] {
    fp_pow(&[2, 0, 0, 0], &SQRT_M1_EXP)
}

fn fp_sqrt(z: &[u64; 4]) -> Option<[u64; 4]> {
    if is_zero256(z) {
        return Some(ZERO256);
    }
    let r = fp_pow(z, &SQRT_EXP);
    let r2 = fp_sq(&r);
    if r2 == *z {
        return Some(r);
    }
    if r2 == fp_neg(z) {
        return Some(fp_mul(&r, &fp_sqrt_m1()));
    }
    None
}

fn ed_d() -> [u64; 4] {
    fp_mul(&fp_neg(&[121_665, 0, 0, 0]), &fp_inv(&[121_666, 0, 0, 0]))
}

fn ed_basepoint() -> ([u64; 4], [u64; 4]) {
    let y = fp_mul(&[4, 0, 0, 0], &fp_inv(&[5, 0, 0, 0]));
    let y2 = fp_sq(&y);
    let num = fp_sub(&y2, &ONE256);
    let den = fp_add(&fp_mul(&ed_d(), &y2), &ONE256);
    let x2 = fp_mul(&num, &fp_inv(&den));
    let mut x = fp_sqrt(&x2).expect("basepoint x^2 must be square");
    if (x[0] & 1) != 0 {
        x = fp_neg(&x);
    }
    (x, y)
}

fn sw_params() -> ([u64; 4], [u64; 4], [u64; 4], [u64; 4]) {
    // Returns (C_SQRT, A_DIV_3, a_sw, b_sw)
    let c_sqrt = fp_sqrt(&fp_neg(&[486_664, 0, 0, 0])).expect("-486664 is square mod P");
    let a = [MONT_A, 0, 0, 0];
    let inv3 = fp_inv(&[3, 0, 0, 0]);
    let inv27 = fp_inv(&[27, 0, 0, 0]);
    let a_div_3 = fp_mul(&a, &inv3);
    let a2 = fp_sq(&a);
    let a3 = fp_mul(&a2, &a);
    let a_sw = fp_sub(&ONE256, &fp_mul(&a2, &inv3));
    let two_a3 = fp_add(&a3, &a3);
    let nine_a = fp_mul(&[9, 0, 0, 0], &a);
    let b_sw = fp_mul(&fp_sub(&two_a3, &nine_a), &inv27);
    (c_sqrt, a_div_3, a_sw, b_sw)
}

pub fn ed_decompress(bytes: &[u8; 32]) -> Option<([u64; 4], [u64; 4])> {
    let mut y_bytes = *bytes;
    let sign = (y_bytes[31] >> 7) & 1;
    y_bytes[31] &= 0x7f;
    let y = from_le_bytes_256(&y_bytes);
    if cmp256(&y, &ED_P) != std::cmp::Ordering::Less {
        return None;
    }
    let y2 = fp_sq(&y);
    let u = fp_sub(&y2, &ONE256);
    let v = fp_add(&fp_mul(&ed_d(), &y2), &ONE256);
    let x2 = fp_mul(&u, &fp_inv(&v));
    let mut x = fp_sqrt(&x2)?;
    if is_zero256(&x) {
        if sign != 0 {
            return None;
        }
        return Some((ZERO256, y));
    }
    if (x[0] & 1) != u64::from(sign) {
        x = fp_neg(&x);
    }
    Some((x, y))
}

fn ed_to_sw(x: &[u64; 4], y: &[u64; 4]) -> Option<([u64; 4], [u64; 4])> {
    if is_zero256(x) || *y == ONE256 {
        return None;
    }
    let (c_sqrt, a_div_3, _, _) = sw_params();
    let u = fp_mul(&fp_add(&ONE256, y), &fp_inv(&fp_sub(&ONE256, y)));
    let v = fp_mul(&fp_mul(&c_sqrt, &u), &fp_inv(x));
    let sx = fp_add(&u, &a_div_3);
    Some((sx, v))
}

/// All 8 small-order torsion points on Ed25519 (order 1, 2, 4, 8).
fn ed_small_order_points() -> Vec<([u64; 4], [u64; 4])> {
    let i = fp_sqrt_m1();
    let ni = fp_neg(&i);
    let m1 = fp_neg(&ONE256);
    // Order-8 points have y^2 = (d + 1 - ...) -> find them directly via 4-torsion halving or known formula:
    // Actually on Ed25519: 2*(x, y) = (0, -1) -> (x^2 + y^2) = 0 -> x^2 = -y^2 -> y^2*(1 - d*y^2) = 1 - y^2 -> wait:
    // Order-4 points are (±i, 0). Double of (x, y) is (2xy/(y^2 - x^2), (y^2 + x^2)/(2 - y^2 + x^2)).
    // For double == (±i, 0), we need y^2 + x^2 = 0 => y^2 = -x^2 => y = ±i*x.
    // Substituting x^2 = -y^2 into -x^2 + y^2 = 1 + d*x^2*y^2:
    //   2*y^2 = 1 - d*y^4  =>  d*y^4 + 2*y^2 - 1 = 0  =>  y^2 = (-1 ± sqrt(1 + d)) / d!
    let d = ed_d();
    let s = fp_sqrt(&fp_add(&ONE256, &d)).expect("1 + d is square mod P");
    let inv_d = fp_inv(&d);
    let mut pts = vec![
        (ZERO256, ONE256),
        (ZERO256, m1),
        (i, ZERO256),
        (ni, ZERO256),
    ];
    for root in [fp_sub(&s, &ONE256), fp_sub(&fp_neg(&s), &ONE256)] {
        let y2 = fp_mul(&root, &inv_d);
        if let Some(y) = fp_sqrt(&y2) {
            let x = fp_mul(&i, &y);
            for (px, py) in [
                (x, y),
                (fp_neg(&x), y),
                (x, fp_neg(&y)),
                (fp_neg(&x), fp_neg(&y)),
            ] {
                if !pts.contains(&(px, py)) {
                    pts.push((px, py));
                }
            }
        }
    }
    assert_eq!(pts.len(), 8);
    pts
}

#[derive(Clone, Copy, Debug)]
struct SwPoint {
    x: [u64; 4],
    y: [u64; 4],
    inf: bool,
}

impl SwPoint {
    const INFINITY: Self = Self {
        x: ZERO256,
        y: ZERO256,
        inf: true,
    };

    fn affine(x: [u64; 4], y: [u64; 4]) -> Self {
        Self { x, y, inf: false }
    }

    fn neg(&self) -> Self {
        if self.inf {
            *self
        } else {
            Self::affine(self.x, fp_neg(&self.y))
        }
    }

    fn double(&self, a_sw: &[u64; 4]) -> Self {
        if self.inf || is_zero256(&self.y) {
            return Self::INFINITY;
        }
        let x2 = fp_sq(&self.x);
        let num = fp_add(&fp_add(&fp_add(&x2, &x2), &x2), a_sw);
        let den = fp_add(&self.y, &self.y);
        let lam = fp_mul(&num, &fp_inv(&den));
        let x3 = fp_sub(&fp_sub(&fp_sq(&lam), &self.x), &self.x);
        let y3 = fp_sub(&fp_mul(&lam, &fp_sub(&self.x, &x3)), &self.y);
        Self::affine(x3, y3)
    }

    fn add(&self, other: &Self, a_sw: &[u64; 4]) -> Self {
        if self.inf {
            return *other;
        }
        if other.inf {
            return *self;
        }
        if self.x == other.x {
            if self.y == other.y {
                return self.double(a_sw);
            }
            return Self::INFINITY;
        }
        let lam = fp_mul(
            &fp_sub(&other.y, &self.y),
            &fp_inv(&fp_sub(&other.x, &self.x)),
        );
        let x3 = fp_sub(&fp_sub(&fp_sq(&lam), &self.x), &other.x);
        let y3 = fp_sub(&fp_mul(&lam, &fp_sub(&self.x, &x3)), &self.y);
        Self::affine(x3, y3)
    }

    fn scalar_mul(&self, k: &[u64; 4], a_sw: &[u64; 4]) -> Self {
        let mut acc = Self::INFINITY;
        let mut cur = *self;
        for limb in k {
            for bit in 0..64 {
                if ((limb >> bit) & 1) == 1 {
                    acc = acc.add(&cur, a_sw);
                }
                cur = cur.double(a_sw);
            }
        }
        acc
    }
}

/// Nothing-up-my-sleeve hash-to-curve point on Short Weierstrass Curve25519 (prime-order subgroup via `* 8`).
fn sw_hash_to_curve(domain: &[u8]) -> ([u64; 4], [u64; 4]) {
    let (_, _, a_sw, b_sw) = sw_params();
    for ctr in 0u32..10_000 {
        let mut h = Sha256::new();
        h.update(domain);
        h.update(ctr.to_le_bytes());
        let mut xb: [u8; 32] = h.finalize().into();
        xb[31] &= 0x7f;
        let x = from_le_bytes_256(&xb);
        if cmp256(&x, &ED_P) != std::cmp::Ordering::Less {
            continue;
        }
        let rhs = fp_add(&fp_add(&fp_mul(&fp_sq(&x), &x), &fp_mul(&a_sw, &x)), &b_sw);
        if let Some(y) = fp_sqrt(&rhs) {
            let p = SwPoint::affine(x, y)
                .double(&a_sw)
                .double(&a_sw)
                .double(&a_sw);
            if !p.inf {
                return (p.x, p.y);
            }
        }
    }
    unreachable!("hash-to-curve always finds a point")
}

fn sw_to_ed_encode(pt: &SwPoint) -> [u8; 32] {
    if pt.inf {
        let mut out = [0u8; 32];
        out[0] = 1;
        return out;
    }
    let (c_sqrt, a_div_3, _, _) = sw_params();
    let u = fp_sub(&pt.x, &a_div_3);
    let x = fp_mul(&fp_mul(&c_sqrt, &u), &fp_inv(&pt.y));
    let y = fp_mul(&fp_sub(&u, &ONE256), &fp_inv(&fp_add(&u, &ONE256)));
    let mut out = to_le_bytes_256(&y);
    if (x[0] & 1) == 1 {
        out[31] |= 0x80;
    }
    out
}

/// Pure-Rust RFC 8032 Ed25519 public key derivation from 32-byte seed.
pub fn ed25519_pubkey_from_seed(seed: &[u8; 32]) -> [u8; 32] {
    let h = sha512_native(seed);
    let mut a_bytes = [0u8; 32];
    a_bytes.copy_from_slice(&h[..32]);
    a_bytes[0] &= 248;
    a_bytes[31] &= 127;
    a_bytes[31] |= 64;
    let a = from_le_bytes_256(&a_bytes);
    let (_, _, a_sw, _) = sw_params();
    let (bx, by) = ed_basepoint();
    let b_sw = ed_to_sw(&bx, &by).unwrap();
    let pub_pt = SwPoint::affine(b_sw.0, b_sw.1).scalar_mul(&a, &a_sw);
    sw_to_ed_encode(&pub_pt)
}

/// Pure-Rust RFC 8032 deterministic Ed25519 signing.
pub fn ed25519_sign(seed: &[u8; 32], msg: &[u8]) -> [u8; 64] {
    let h = sha512_native(seed);
    let mut a_bytes = [0u8; 32];
    a_bytes.copy_from_slice(&h[..32]);
    a_bytes[0] &= 248;
    a_bytes[31] &= 127;
    a_bytes[31] |= 64;
    let a = from_le_bytes_256(&a_bytes);
    let prefix = &h[32..64];
    let pk = ed25519_pubkey_from_seed(seed);

    let mut r_pre = Vec::with_capacity(32 + msg.len());
    r_pre.extend_from_slice(prefix);
    r_pre.extend_from_slice(msg);
    let r_hash = sha512_native(&r_pre);
    let (_, r) = divrem512_by_256(&from_le_bytes_512(&r_hash), &ED_L);

    let (_, _, a_sw, _) = sw_params();
    let (bx, by) = ed_basepoint();
    let b_sw = ed_to_sw(&bx, &by).unwrap();
    let r_pt = SwPoint::affine(b_sw.0, b_sw.1).scalar_mul(&r, &a_sw);
    let r_enc = sw_to_ed_encode(&r_pt);

    let mut k_pre = Vec::with_capacity(64 + msg.len());
    k_pre.extend_from_slice(&r_enc);
    k_pre.extend_from_slice(&pk);
    k_pre.extend_from_slice(msg);
    let k_hash = sha512_native(&k_pre);
    let (_, k) = divrem512_by_256(&from_le_bytes_512(&k_hash), &ED_L);

    let ka = mul256_wide(&k, &a);
    let r_plus_ka = add512(&[r[0], r[1], r[2], r[3], 0, 0, 0, 0], &ka);
    let (_, s) = divrem512_by_256(&r_plus_ka, &ED_L);

    let mut sig = [0u8; 64];
    sig[..32].copy_from_slice(&r_enc);
    sig[32..64].copy_from_slice(&to_le_bytes_256(&s));
    sig
}

/// Pure-Rust strict RFC 8032 Ed25519 verification (`[S]B == R + [k]A`, canonical `S < L`, non-torsion `A`).
pub fn ed25519_verify_native(pk: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    let Some((ax, ay)) = ed_decompress(pk) else {
        return false;
    };
    if ed_small_order_points().contains(&(ax, ay)) {
        return false;
    }
    let r_bytes: [u8; 32] = sig[..32].try_into().unwrap();
    let s_bytes: [u8; 32] = sig[32..64].try_into().unwrap();
    let Some((rx, ry)) = ed_decompress(&r_bytes) else {
        return false;
    };
    let s = from_le_bytes_256(&s_bytes);
    if cmp256(&s, &ED_L) != std::cmp::Ordering::Less {
        return false;
    }
    let mut preimage = Vec::with_capacity(64 + msg.len());
    preimage.extend_from_slice(&r_bytes);
    preimage.extend_from_slice(pk);
    preimage.extend_from_slice(msg);
    let h = sha512_native(&preimage);
    let (_, k) = divrem512_by_256(&from_le_bytes_512(&h), &ED_L);
    let (_, _, a_sw, _) = sw_params();
    let (bx, by) = ed_basepoint();
    let b_sw = ed_to_sw(&bx, &by).unwrap();
    let Some(a_pt) = ed_to_sw(&ax, &ay) else {
        return false;
    };
    let Some(r_pt) = ed_to_sw(&rx, &ry) else {
        return false;
    };
    let lhs = SwPoint::affine(b_sw.0, b_sw.1).scalar_mul(&s, &a_sw);
    let rhs = SwPoint::affine(r_pt.0, r_pt.1).add(
        &SwPoint::affine(a_pt.0, a_pt.1).scalar_mul(&k, &a_sw),
        &a_sw,
    );
    !lhs.inf && !rhs.inf && lhs.x == rhs.x && lhs.y == rhs.y
}

// =============================================================================
// Signed 512-bit Helper (Witness Quotient Calculation)
// =============================================================================

#[derive(Clone, Copy, Debug)]
struct I512 {
    neg: bool,
    mag: [u64; 8],
}

impl I512 {
    fn from_u256(a: [u64; 4], neg: bool) -> Self {
        let z = is_zero256(&a);
        Self {
            neg: neg && !z,
            mag: [a[0], a[1], a[2], a[3], 0, 0, 0, 0],
        }
    }

    fn cmp_mag(a: &[u64; 8], b: &[u64; 8]) -> std::cmp::Ordering {
        for i in (0..8).rev() {
            if a[i] != b[i] {
                return a[i].cmp(&b[i]);
            }
        }
        std::cmp::Ordering::Equal
    }

    fn add_mag(a: &[u64; 8], b: &[u64; 8]) -> [u64; 8] {
        add512(a, b)
    }

    fn sub_mag(a: &[u64; 8], b: &[u64; 8]) -> [u64; 8] {
        let mut out = [0u64; 8];
        let mut borrow = 0u128;
        for i in 0..8 {
            let ai = a[i] as u128;
            let bi = (b[i] as u128) + borrow;
            if ai >= bi {
                out[i] = (ai - bi) as u64;
                borrow = 0;
            } else {
                out[i] = ((1u128 << 64) + ai - bi) as u64;
                borrow = 1;
            }
        }
        out
    }

    fn add(self, other: Self) -> Self {
        if self.neg == other.neg {
            let mag = Self::add_mag(&self.mag, &other.mag);
            let z = mag.iter().all(|&x| x == 0);
            Self {
                neg: self.neg && !z,
                mag,
            }
        } else {
            match Self::cmp_mag(&self.mag, &other.mag) {
                std::cmp::Ordering::Greater => Self {
                    neg: self.neg,
                    mag: Self::sub_mag(&self.mag, &other.mag),
                },
                std::cmp::Ordering::Less => Self {
                    neg: other.neg,
                    mag: Self::sub_mag(&other.mag, &self.mag),
                },
                std::cmp::Ordering::Equal => Self {
                    neg: false,
                    mag: [0; 8],
                },
            }
        }
    }

    fn sub(self, other: Self) -> Self {
        let z = other.mag.iter().all(|&x| x == 0);
        self.add(Self {
            neg: !other.neg && !z,
            mag: other.mag,
        })
    }

    fn mul_u256(self, b: [u64; 4]) -> Self {
        let a4 = [self.mag[0], self.mag[1], self.mag[2], self.mag[3]];
        let mag = mul256_wide(&a4, &b);
        let z = mag.iter().all(|&x| x == 0);
        Self {
            neg: self.neg && !z,
            mag,
        }
    }
}

// =============================================================================
// KoalaBear R1CS `Fp25519` Non-Native Field & Short-Weierstrass EC Gadgets
// =============================================================================

#[derive(Clone, Copy, Debug)]
struct Fp25519 {
    limbs: [usize; 22],
    limb_vals: [u32; 22],
    val: [u64; 4],
}

fn u255_to_limbs12(v: &[u64; 4]) -> [u32; 22] {
    let mut out = [0u32; 22];
    for (k, slot) in out.iter_mut().enumerate() {
        let bit_pos = k * 12;
        let width = if k == 21 { 3 } else { 12 };
        let mut acc = 0u32;
        for bi in 0..width {
            let bp = bit_pos + bi;
            let bit = (v[bp / 64] >> (bp % 64)) & 1;
            acc |= (bit as u32) << bi;
        }
        *slot = acc;
    }
    out
}

fn bits_to_u256(bits: &[Bit]) -> [u64; 4] {
    assert!(bits.len() == 255 || bits.len() == 256);
    let mut v = [0u64; 4];
    for (i, bt) in bits.iter().enumerate() {
        if bt.value {
            v[i / 64] |= 1u64 << (i % 64);
        }
    }
    v
}

fn u256_const_bits(v: &[u64; 4]) -> Vec<Bit> {
    (0..256)
        .map(|i| Bit::constant(((v[i / 64] >> (i % 64)) & 1) != 0))
        .collect()
}

fn alloc_fp25519(b: &mut R1csBuilder, val: [u64; 4]) -> (Fp25519, Vec<Bit>) {
    let mut bits = Vec::with_capacity(255);
    for i in 0..255 {
        let bv = ((val[i / 64] >> (i % 64)) & 1) != 0;
        bits.push(b.allocate_bit(bv, true));
    }
    let fp = fp25519_from_bits255(b, &bits);
    (fp, bits)
}

fn fp25519_from_bits255(b: &mut R1csBuilder, bits: &[Bit]) -> Fp25519 {
    assert_eq!(bits.len(), 255);
    let val = bits_to_u256(bits);
    let limb_vals = u255_to_limbs12(&val);
    let mut limbs = [0usize; 22];
    for k in 0..22 {
        let w = b.alloc_wire(F::from_u32(limb_vals[k]));
        let start = k * 12;
        let width = if k == 21 { 3 } else { 12 };
        let mut expr = Vec::with_capacity(width + 1);
        for bi in 0..width {
            if let Some(t) = bits[start + bi].term(F::from_u32(1u32 << bi)) {
                expr.push(t);
            }
        }
        expr.push((w, -F::ONE));
        b.linear_zero(expr);
        limbs[k] = w;
    }
    Fp25519 {
        limbs,
        limb_vals,
        val,
    }
}

fn alloc_const_fp25519(b: &mut R1csBuilder, val: [u64; 4]) -> Fp25519 {
    let limb_vals = u255_to_limbs12(&val);
    let mut limbs = [0usize; 22];
    for k in 0..22 {
        let w = b.alloc_wire(F::from_u32(limb_vals[k]));
        b.linear_zero(vec![(w, F::ONE), (CONST_COL, -F::from_u32(limb_vals[k]))]);
        limbs[k] = w;
    }
    Fp25519 {
        limbs,
        limb_vals,
        val,
    }
}

/// Exact ~8-constraint check enforcing `x < 2^255 - 19` over 255 LE boolean bits.
///
/// `ED_P = 0x7fff...ffed`: bits `5..255` (250 bits) all 1, bits `0..5` == `13` (`0b01101`).
/// Thus `x >= ED_P` iff `top250_all_ones == 1` AND `lo5 >= 13`.
fn assert_lt_ed_p_bits255(b: &mut R1csBuilder, bits: &[Bit]) {
    assert_eq!(bits.len(), 255);
    let top_sum_v: u32 = bits[5..255].iter().map(|bt| bt.value as u32).sum();
    let top_gap_v = 250u32 - top_sum_v;
    let top_all_v = top_gap_v == 0;
    let top_all_w = b.alloc_wire(if top_all_v { F::ONE } else { F::ZERO });
    let top_inv_w = b.alloc_wire(if top_gap_v == 0 {
        F::ZERO
    } else {
        F::from_u32(top_gap_v).inverse()
    });
    let mut top_gap_expr = vec![(CONST_COL, F::from_u32(250))];
    for bt in &bits[5..255] {
        if let Some(t) = bt.term(-F::ONE) {
            top_gap_expr.push(t);
        }
    }
    b.constrain(
        top_gap_expr.clone(),
        vec![(top_inv_w, F::ONE)],
        vec![(CONST_COL, F::ONE), (top_all_w, -F::ONE)],
    );
    b.constrain(top_gap_expr, vec![(top_all_w, F::ONE)], vec![]);

    // If top_all == 1 then lo5 <= 12 (i.e. lo5 + rem4 == 12 with 4-bit rem4).
    let mut lo5_v = 0u32;
    let mut diff_expr = vec![(CONST_COL, -F::from_u32(12))];
    for (i, bt) in bits.iter().enumerate().take(5) {
        if bt.value {
            lo5_v |= 1u32 << i;
        }
        if let Some(t) = bt.term(F::from_u32(1u32 << i)) {
            diff_expr.push(t);
        }
    }
    let rem4_v = if top_all_v && lo5_v <= 12 {
        12 - lo5_v
    } else {
        0
    };
    for i in 0..4 {
        let rb = b.allocate_bit(((rem4_v >> i) & 1) != 0, true);
        if let Some(t) = rb.term(F::from_u32(1u32 << i)) {
            diff_expr.push(t);
        }
    }
    b.constrain(vec![(top_all_w, F::ONE)], diff_expr, vec![]);
}

/// Deterministic 11-constraint `a != x` check for canonical `Fp25519` values (`a, x < ED_P`).
fn assert_fp25519_neq(b: &mut R1csBuilder, a: &Fp25519, x: &Fp25519) {
    let f4096 = F::from_u32(4096);
    let mut diffs = [F::ZERO; 11];
    let mut first_nz: Option<usize> = None;
    for (k, diff) in diffs.iter_mut().enumerate() {
        let av = F::from_u32(a.limb_vals[2 * k] + 4096 * a.limb_vals[2 * k + 1]);
        let xv = F::from_u32(x.limb_vals[2 * k] + 4096 * x.limb_vals[2 * k + 1]);
        *diff = av - xv;
        if first_nz.is_none() && *diff != F::ZERO {
            first_nz = Some(k);
        }
    }
    let mut prod_wires = Vec::with_capacity(10);
    for (k, &diff) in diffs.iter().enumerate() {
        let wv = if first_nz == Some(k) {
            diff.inverse()
        } else {
            F::ZERO
        };
        let ww = b.alloc_wire(wv);
        let d_expr = vec![
            (a.limbs[2 * k], F::ONE),
            (a.limbs[2 * k + 1], f4096),
            (x.limbs[2 * k], -F::ONE),
            (x.limbs[2 * k + 1], -f4096),
        ];
        if k < 10 {
            let pv = wv * diff;
            let pw = b.alloc_wire(pv);
            b.constrain(vec![(ww, F::ONE)], d_expr, vec![(pw, F::ONE)]);
            prod_wires.push(pw);
        } else {
            let mut rhs = vec![(CONST_COL, F::ONE)];
            for &pw in &prod_wires {
                rhs.push((pw, -F::ONE));
            }
            b.constrain(vec![(ww, F::ONE)], d_expr, rhs);
        }
    }
}

fn assert_fp25519_eq(b: &mut R1csBuilder, a: &Fp25519, x: &Fp25519) {
    for k in 0..22 {
        b.linear_zero(vec![(a.limbs[k], F::ONE), (x.limbs[k], -F::ONE)]);
    }
}

/// Canonical modular addition `out = (a + b) mod ED_P` via 22-limb carries (~349 constraints).
fn fp25519_add_mod(b: &mut R1csBuilder, a_bits: &[Bit], b_bits: &[Bit]) -> (Fp25519, Vec<Bit>) {
    assert_eq!(a_bits.len(), 255);
    assert_eq!(b_bits.len(), 255);
    let a_fp = fp25519_from_bits255(b, a_bits);
    let b_fp = fp25519_from_bits255(b, b_bits);
    fp25519_add_mod_fp(b, &a_fp, &b_fp)
}

/// Canonical modular addition `out = (a + b) mod ED_P` directly on `Fp25519` limbs (`a + b + 19*q == out + 2^255*q`).
fn fp25519_add_mod_fp(b: &mut R1csBuilder, a_fp: &Fp25519, b_fp: &Fp25519) -> (Fp25519, Vec<Bit>) {
    let (sum_v, c_v) = add256(&a_fp.val, &b_fp.val);
    let overflow = c_v != 0 || cmp256(&sum_v, &ED_P) != std::cmp::Ordering::Less;
    let out_v = if overflow {
        sub256(&sum_v, &ED_P).0
    } else {
        sum_v
    };
    let q_bit = b.allocate_bit(overflow, true);
    let (out_fp, out_bits) = alloc_fp25519(b, out_v);
    assert_lt_ed_p_bits255(b, &out_bits);

    // Limb carry check: `a_k + b_k + carry_{k-1} + (19*q if k==0) == out_k + 4096 * carry_k` for k=0..20,
    // and `a_21 + b_21 + carry_20 == out_21 + 8 * q` for k=21. Every carry is in `{0, 1, 2}` (2 bits).
    let f4096 = F::from_u32(4096);
    let mut prev_carry_val = 0u32;
    let mut prev_carry_bits: Option<[Bit; 2]> = None;
    for k in 0..21 {
        let rhs_sum = a_fp.limb_vals[k]
            + b_fp.limb_vals[k]
            + prev_carry_val
            + if k == 0 && overflow { 19 } else { 0 };
        let ck = rhs_sum / 4096;
        let c_b0 = b.allocate_bit((ck & 1) != 0, true);
        let c_b1 = b.allocate_bit(((ck >> 1) & 1) != 0, true);
        let mut expr = vec![
            (a_fp.limbs[k], F::ONE),
            (b_fp.limbs[k], F::ONE),
            (out_fp.limbs[k], -F::ONE),
        ];
        if k == 0
            && let Some(t) = q_bit.term(F::from_u32(19))
        {
            expr.push(t);
        }
        if let Some([p0, p1]) = prev_carry_bits {
            if let Some(t) = p0.term(F::ONE) {
                expr.push(t);
            }
            if let Some(t) = p1.term(F::from_u32(2)) {
                expr.push(t);
            }
        }
        if let Some(t) = c_b0.term(-f4096) {
            expr.push(t);
        }
        if let Some(t) = c_b1.term(-F::from_u32(8192)) {
            expr.push(t);
        }
        b.linear_zero(expr);
        prev_carry_val = ck;
        prev_carry_bits = Some([c_b0, c_b1]);
    }
    let [p0, p1] = prev_carry_bits.unwrap();
    let mut top_expr = vec![
        (a_fp.limbs[21], F::ONE),
        (b_fp.limbs[21], F::ONE),
        (out_fp.limbs[21], -F::ONE),
    ];
    if let Some(t) = p0.term(F::ONE) {
        top_expr.push(t);
    }
    if let Some(t) = p1.term(F::from_u32(2)) {
        top_expr.push(t);
    }
    if let Some(t) = q_bit.term(-F::from_u32(8)) {
        top_expr.push(t);
    }
    b.linear_zero(top_expr);
    (out_fp, out_bits)
}

/// Convert a canonical `Fp25519` into 32 LE bytes (`bits[0..255] || 0`) bound to its 22 limbs.
fn fp25519_to_bytes32(b: &mut R1csBuilder, fp: &Fp25519) -> Vec<Byte> {
    let (chk, mut bits) = alloc_fp25519(b, fp.val);
    assert_lt_ed_p_bits255(b, &bits);
    assert_fp25519_eq(b, fp, &chk);
    bits.push(Bit::constant(false));
    bits.chunks_exact(8)
        .map(|c| c.try_into().unwrap())
        .collect()
}

/// Parse 32 LE bytes into a canonical `Fp25519` (`bit 255 == 0`, `val < ED_P`).
fn bytes32_to_fp25519(b: &mut R1csBuilder, bytes: &[Byte]) -> Fp25519 {
    assert_eq!(bytes.len(), 32);
    let bits = le_bits(bytes);
    b.equal(bits[255], Bit::constant(false));
    assert_lt_ed_p_bits255(b, &bits[..255]);
    fp25519_from_bits255(b, &bits[..255])
}

#[derive(Clone, Copy)]
struct SignedLimbs22 {
    wires: [usize; 22],
    vals: [i32; 22],
    int_val: I512,
}

fn mat_signed_lin_comb(
    b: &mut R1csBuilder,
    pos: &[&Fp25519],
    neg: &[&Fp25519],
    const_add: i32,
) -> SignedLimbs22 {
    let mut wires = [0usize; 22];
    let mut vals = [0i32; 22];
    for k in 0..22 {
        let mut v = if k == 0 { const_add } else { 0 };
        let mut expr = Vec::with_capacity(pos.len() + neg.len() + 2);
        if k == 0 && const_add != 0 {
            let cf = if const_add >= 0 {
                F::from_u32(const_add as u32)
            } else {
                -F::from_u32((-const_add) as u32)
            };
            expr.push((CONST_COL, cf));
        }
        for p in pos {
            v += p.limb_vals[k] as i32;
            expr.push((p.limbs[k], F::ONE));
        }
        for n in neg {
            v -= n.limb_vals[k] as i32;
            expr.push((n.limbs[k], -F::ONE));
        }
        let fv = if v >= 0 {
            F::from_u32(v as u32)
        } else {
            -F::from_u32((-v) as u32)
        };
        let w = b.alloc_wire(fv);
        expr.push((w, -F::ONE));
        b.linear_zero(expr);
        wires[k] = w;
        vals[k] = v;
    }
    let mut iv = if const_add >= 0 {
        I512::from_u256([const_add as u64, 0, 0, 0], false)
    } else {
        I512::from_u256([(-const_add) as u64, 0, 0, 0], true)
    };
    for p in pos {
        iv = iv.add(I512::from_u256(p.val, false));
    }
    for n in neg {
        iv = iv.sub(I512::from_u256(n.val, false));
    }
    SignedLimbs22 {
        wires,
        vals,
        int_val: iv,
    }
}

/// Core wrap-free KoalaBear R1CS modular equation over `ED_P = 2^255 - 19`:
/// Enforces `U(B) * V(B) + S(B) == 0 (mod ED_P)` over `\mathbb{Z}` via 43-point evaluation
/// (`x_j = 0..=42`) of `U(X)*V(X) + S(X) + (8*X^21 - q'(X))*(8*X^21 - 19) == C(X)*(4096 - X)`.
fn constrain_fp25519_mul_add(
    b: &mut R1csBuilder,
    u: &SignedLimbs22,
    v: &Fp25519,
    s: &SignedLimbs22,
) {
    let num = u.int_val.mul_u256(v.val).add(s.int_val);
    let (q_mag_512, _rem) = divrem512_by_256(&num.mag, &ED_P);
    let q_signed = I512 {
        neg: num.neg && !q_mag_512.iter().all(|&x| x == 0),
        mag: q_mag_512,
    };
    // Shift by +2^255 = 8 * 4096^21 (bit 255 = bit 63 of limb 3).
    let bias_2_255 = I512 {
        neg: false,
        mag: [0, 0, 0, 1u64 << 63, 0, 0, 0, 0],
    };
    let q_sh = q_signed.add(bias_2_255);

    // Extract 256 unsigned bits -> 22 limbs (21 x 12-bit + 1 x 4-bit) for `q'`.
    let mut q_limbs = [0usize; 22];
    let mut q_vals = [0i64; 22];
    for k in 0..22 {
        let start = k * 12;
        let width = if k == 21 { 4 } else { 12 };
        let mut lv = 0u32;
        let mut expr = Vec::with_capacity(width + 1);
        for bi in 0..width {
            let bp = start + bi;
            let bit_v = if !q_sh.neg {
                ((q_sh.mag[bp / 64] >> (bp % 64)) & 1) != 0
            } else {
                false
            };
            if bit_v {
                lv |= 1u32 << bi;
            }
            let bt = b.allocate_bit(bit_v, true);
            if let Some(t) = bt.term(F::from_u32(1u32 << bi)) {
                expr.push(t);
            }
        }
        let w = b.alloc_wire(F::from_u32(lv));
        expr.push((w, -F::ONE));
        b.linear_zero(expr);
        q_limbs[k] = w;
        q_vals[k] = lv as i64;
    }

    // Exact integer coefficients `d[0..43]` of `U(X)*V(X) + S(X) + (8*X^21 - q'(X))*(8*X^21 - 19)`.
    let mut d = [0i64; 43];
    for i in 0..22 {
        let ui = u.vals[i] as i64;
        for j in 0..22 {
            d[i + j] += ui * (v.limb_vals[j] as i64);
        }
    }
    for (dk, &sv) in d.iter_mut().zip(&s.vals) {
        *dk += sv as i64;
    }
    // +8 X^21 * (8 X^21 - 19)
    d[42] += 64;
    d[21] -= 152;
    // -q'(X) * (8 X^21 - 19)
    for i in 0..22 {
        let qi = q_vals[i];
        d[i + 21] -= 8 * qi;
        d[i] += 19 * qi;
    }

    let mut c_off_wires = [0usize; 42];
    let mut prev_c = 0i64;
    for k in 0..42 {
        let ck = (d[k] + prev_c).div_euclid(4096);
        prev_c = ck;
        let bits_k = C_BITS[k];
        let half_k = 1i64 << (bits_k - 1);
        let max_off = (1i64 << bits_k) - 1;
        let off_v = (ck + half_k).clamp(0, max_off) as u32;
        let mut expr = Vec::with_capacity(bits_k + 1);
        for bi in 0..bits_k {
            let bt = b.allocate_bit(((off_v >> bi) & 1) != 0, true);
            if let Some(t) = bt.term(F::from_u32(1u32 << bi)) {
                expr.push(t);
            }
        }
        let w = b.alloc_wire(F::from_u32(off_v));
        expr.push((w, -F::ONE));
        b.linear_zero(expr);
        c_off_wires[k] = w;
    }

    let f8 = F::from_u32(8);
    let f19 = F::from_u32(19);
    let f4096 = F::from_u32(4096);

    for x_u32 in 0u32..43 {
        let x = F::from_u32(x_u32);
        let mut xp = [F::ONE; 43];
        for k in 1..43 {
            xp[k] = xp[k - 1] * x;
        }
        let px = f8 * xp[21] - f19;
        let b_minus_x = f4096 - x;

        let mut a_terms = Vec::with_capacity(22);
        let mut b_terms = Vec::with_capacity(22);
        let mut c_terms = Vec::with_capacity(88);
        let mut const_rhs = -(f8 * xp[21] * px);

        for k in 0..22 {
            let pk = xp[k];
            if pk != F::ZERO {
                a_terms.push((u.wires[k], pk));
                b_terms.push((v.limbs[k], pk));
                c_terms.push((q_limbs[k], pk * px));
                c_terms.push((s.wires[k], -pk));
            }
        }
        for k in 0..42 {
            let coeff = xp[k] * b_minus_x;
            if coeff != F::ZERO {
                c_terms.push((c_off_wires[k], coeff));
                let half_f = F::from_u32(1u32 << (C_BITS[k] - 1));
                const_rhs -= half_f * coeff;
            }
        }
        if const_rhs != F::ZERO {
            c_terms.push((CONST_COL, const_rhs));
        }
        b.constrain(a_terms, b_terms, c_terms);
    }
}

/// Exact reduction `k = h mod ED_L` for a 512-bit unsigned LE integer `h_bits[512]` (from SHA-512),
/// returning canonical 256-bit `k_bits` (`k < ED_L`) enforced via wrap-free 44-point polynomial check
/// `Q(X)*L(X) + K(X) - H(X) == C(X)*(4096 - X)` over `\mathbb{Z}`!
fn reduce_512_mod_l_r1cs(b: &mut R1csBuilder, h_bits: &[Bit]) -> Vec<Bit> {
    assert_eq!(h_bits.len(), 512);
    let mut h_val = [0u64; 8];
    for (i, bt) in h_bits.iter().enumerate() {
        if bt.value {
            h_val[i / 64] |= 1u64 << (i % 64);
        }
    }
    let (q_val_512, k_val) = divrem512_by_256(&h_val, &ED_L);

    // Pack H into 43 unsigned 12-bit limbs (42*12 + 8 = 512).
    let mut h_limbs = [0usize; 43];
    let mut h_lvals = [0i64; 43];
    for k in 0..43 {
        let start = k * 12;
        let width = if k == 42 { 8 } else { 12 };
        let mut lv = 0u32;
        let mut expr = Vec::with_capacity(width + 1);
        for bi in 0..width {
            let bt = h_bits[start + bi];
            if bt.value {
                lv |= 1u32 << bi;
            }
            if let Some(t) = bt.term(F::from_u32(1u32 << bi)) {
                expr.push(t);
            }
        }
        let w = b.alloc_wire(F::from_u32(lv));
        expr.push((w, -F::ONE));
        b.linear_zero(expr);
        h_limbs[k] = w;
        h_lvals[k] = lv as i64;
    }

    // Allocate Q (260 bits -> 22 limbs: 21*12 + 8 = 260).
    let mut q_limbs = [0usize; 22];
    let mut q_lvals = [0i64; 22];
    for k in 0..22 {
        let start = k * 12;
        let width = if k == 21 { 8 } else { 12 };
        let mut lv = 0u32;
        let mut expr = Vec::with_capacity(width + 1);
        for bi in 0..width {
            let bp = start + bi;
            let bv = ((q_val_512[bp / 64] >> (bp % 64)) & 1) != 0;
            if bv {
                lv |= 1u32 << bi;
            }
            let bt = b.allocate_bit(bv, true);
            if let Some(t) = bt.term(F::from_u32(1u32 << bi)) {
                expr.push(t);
            }
        }
        let w = b.alloc_wire(F::from_u32(lv));
        expr.push((w, -F::ONE));
        b.linear_zero(expr);
        q_limbs[k] = w;
        q_lvals[k] = lv as i64;
    }

    // Allocate K (256 bits, enforced `< ED_L`, packed into 22 limbs).
    let k_bits: Vec<Bit> = (0..256)
        .map(|i| b.allocate_bit(((k_val[i / 64] >> (i % 64)) & 1) != 0, true))
        .collect();
    let l_const_bits = u256_const_bits(&ED_L);
    b.assert_gt_wide(&l_const_bits, &k_bits);

    let mut k_limbs = [0usize; 22];
    let mut k_lvals = [0i64; 22];
    for k in 0..22 {
        let start = k * 12;
        let width = if k == 21 { 4 } else { 12 };
        let mut lv = 0u32;
        let mut expr = Vec::with_capacity(width + 1);
        for bi in 0..width {
            let bt = k_bits[start + bi];
            if bt.value {
                lv |= 1u32 << bi;
            }
            if let Some(t) = bt.term(F::from_u32(1u32 << bi)) {
                expr.push(t);
            }
        }
        let w = b.alloc_wire(F::from_u32(lv));
        expr.push((w, -F::ONE));
        b.linear_zero(expr);
        k_limbs[k] = w;
        k_lvals[k] = lv as i64;
    }

    // Constant 22 limbs of ED_L (253 bits -> limb 21 == 1).
    let mut l_lvals = [0i64; 22];
    for (k, slot) in l_lvals.iter_mut().enumerate() {
        let start = k * 12;
        let width = if k == 21 { 4 } else { 12 };
        let mut lv = 0i64;
        for bi in 0..width {
            let bp = start + bi;
            if ((ED_L[bp / 64] >> (bp % 64)) & 1) != 0 {
                lv |= 1i64 << bi;
            }
        }
        *slot = lv;
    }

    // Exact coefficients `d[0..44]` of `Q(X)*L(X) + K(X) - H(X)`.
    let mut d = [0i64; 44];
    for i in 0..22 {
        for j in 0..22 {
            d[i + j] += q_lvals[i] * l_lvals[j];
        }
    }
    for k in 0..22 {
        d[k] += k_lvals[k];
    }
    for k in 0..43 {
        d[k] -= h_lvals[k];
    }

    let mut c_off_wires = [0usize; 43];
    let mut prev_c = 0i64;
    for k in 0..43 {
        let ck = (d[k] + prev_c).div_euclid(4096);
        prev_c = ck;
        let bits_k = C_BITS_L[k];
        let half_k = 1i64 << (bits_k - 1);
        let max_off = (1i64 << bits_k) - 1;
        let off_v = (ck + half_k).clamp(0, max_off) as u32;
        let mut expr = Vec::with_capacity(bits_k + 1);
        for bi in 0..bits_k {
            let bt = b.allocate_bit(((off_v >> bi) & 1) != 0, true);
            if let Some(t) = bt.term(F::from_u32(1u32 << bi)) {
                expr.push(t);
            }
        }
        let w = b.alloc_wire(F::from_u32(off_v));
        expr.push((w, -F::ONE));
        b.linear_zero(expr);
        c_off_wires[k] = w;
    }

    // 44-point linear evaluation (since L(x) is constant, `Q(x)*L(x) + K(x) - H(x) - C(x)*(4096-x) == 0` is purely linear!).
    let f4096 = F::from_u32(4096);
    for x_u32 in 0u32..44 {
        let x = F::from_u32(x_u32);
        let mut xp = [F::ONE; 44];
        for k in 1..44 {
            xp[k] = xp[k - 1] * x;
        }
        let mut lx = F::ZERO;
        for k in 0..22 {
            if l_lvals[k] != 0 {
                lx += F::from_u32(l_lvals[k] as u32) * xp[k];
            }
        }
        let b_minus_x = f4096 - x;
        let mut expr = Vec::with_capacity(130);
        let mut const_term = F::ZERO;
        for k in 0..22 {
            let pk = xp[k];
            if pk != F::ZERO {
                expr.push((q_limbs[k], pk * lx));
                expr.push((k_limbs[k], pk));
            }
        }
        for k in 0..43 {
            let pk = xp[k];
            if pk != F::ZERO {
                expr.push((h_limbs[k], -pk));
            }
            let coeff = pk * b_minus_x;
            if coeff != F::ZERO {
                expr.push((c_off_wires[k], -coeff));
                let half_f = F::from_u32(1u32 << (C_BITS_L[k] - 1));
                const_term += half_f * coeff;
            }
        }
        if const_term != F::ZERO {
            expr.push((CONST_COL, const_term));
        }
        b.linear_zero(expr);
    }

    k_bits
}

/// Exact scalar multiply-add modulo `ED_L`: returns `res = (add_opt + z_128 * x_256) mod ED_L`,
/// enforced wrap-free via `Z(X)*X(X) + A(X) - Q(X)*L(X) - R(X) == C(X)*(4096 - X)`!
fn scalar_mul_add_mod_l_r1cs(
    b: &mut R1csBuilder,
    z_bits128: &[Bit],
    x_bits256: &[Bit],
    add_bits256: Option<&[Bit]>,
) -> Vec<Bit> {
    assert_eq!(z_bits128.len(), 128);
    assert_eq!(x_bits256.len(), 256);
    let mut z_val = [0u64; 4];
    for (i, bt) in z_bits128.iter().enumerate() {
        if bt.value {
            z_val[i / 64] |= 1u64 << (i % 64);
        }
    }
    let x_val = bits_to_u256(x_bits256);
    let add_val = add_bits256.map(bits_to_u256).unwrap_or(ZERO256);
    let prod = mul256_wide(&z_val, &x_val);
    let total = add512(
        &prod,
        &[add_val[0], add_val[1], add_val[2], add_val[3], 0, 0, 0, 0],
    );

    // Witness the exact 512-bit integer `total` and verify `Z * X + A == total`, then reduce `total mod L`.
    let total_bits: Vec<Bit> = (0..512)
        .map(|i| b.allocate_bit(((total[i / 64] >> (i % 64)) & 1) != 0, true))
        .collect();

    // Pack Z (11 limbs), X (22 limbs), A (22 limbs), total (43 limbs) and check `Z(X)*X(X) + A(X) - T(X) == C(X)*(4096-X)` at 33 points!
    let pack = |b: &mut R1csBuilder, bits: &[Bit], num_limbs: usize| -> (Vec<usize>, Vec<i64>) {
        let mut ws = Vec::with_capacity(num_limbs);
        let mut vs = Vec::with_capacity(num_limbs);
        for k in 0..num_limbs {
            let start = k * 12;
            let end = (start + 12).min(bits.len());
            let mut lv = 0u32;
            let mut expr = Vec::with_capacity(end - start + 1);
            for bi in 0..(end - start) {
                let bt = bits[start + bi];
                if bt.value {
                    lv |= 1u32 << bi;
                }
                if let Some(t) = bt.term(F::from_u32(1u32 << bi)) {
                    expr.push(t);
                }
            }
            let w = b.alloc_wire(F::from_u32(lv));
            expr.push((w, -F::ONE));
            b.linear_zero(expr);
            ws.push(w);
            vs.push(lv as i64);
        }
        (ws, vs)
    };

    let (z_w, z_v) = pack(b, z_bits128, 11);
    let (x_w, x_v) = pack(b, x_bits256, 22);
    let (a_w, a_v) = if let Some(ab) = add_bits256 {
        let (w, v) = pack(b, ab, 22);
        (Some(w), v)
    } else {
        (None, vec![0i64; 22])
    };
    let (t_w, t_v) = pack(b, &total_bits, 43);

    // Since Z < 2^128 and X < 2^253 and A < 2^253, total < 2^382 -> high bits 384..512 are 0!
    for bt in &total_bits[384..512] {
        b.equal(*bt, Bit::constant(false));
    }

    let mut d = [0i64; 33];
    for i in 0..11 {
        for j in 0..22 {
            d[i + j] += z_v[i] * x_v[j];
        }
    }
    for k in 0..22 {
        d[k] += a_v[k];
    }
    for k in 0..32 {
        d[k] -= t_v[k];
    }

    let mut c_off_wires = [0usize; 32];
    let mut prev_c = 0i64;
    for k in 0..32 {
        let ck = (d[k] + prev_c).div_euclid(4096);
        prev_c = ck;
        let bits_k = 18usize;
        let half_k = 1i64 << (bits_k - 1);
        let max_off = (1i64 << bits_k) - 1;
        let off_v = (ck + half_k).clamp(0, max_off) as u32;
        let mut expr = Vec::with_capacity(bits_k + 1);
        for bi in 0..bits_k {
            let bt = b.allocate_bit(((off_v >> bi) & 1) != 0, true);
            if let Some(t) = bt.term(F::from_u32(1u32 << bi)) {
                expr.push(t);
            }
        }
        let w = b.alloc_wire(F::from_u32(off_v));
        expr.push((w, -F::ONE));
        b.linear_zero(expr);
        c_off_wires[k] = w;
    }

    let f4096 = F::from_u32(4096);
    for x_u32 in 0u32..33 {
        let x = F::from_u32(x_u32);
        let mut xp = [F::ONE; 33];
        for k in 1..33 {
            xp[k] = xp[k - 1] * x;
        }
        let b_minus_x = f4096 - x;
        let mut a_terms = Vec::with_capacity(11);
        let mut b_terms = Vec::with_capacity(22);
        let mut c_terms = Vec::with_capacity(88);
        let mut const_rhs = F::ZERO;
        for k in 0..11 {
            if xp[k] != F::ZERO {
                a_terms.push((z_w[k], xp[k]));
            }
        }
        for k in 0..22 {
            if xp[k] != F::ZERO {
                b_terms.push((x_w[k], xp[k]));
                if let Some(aw) = &a_w {
                    c_terms.push((aw[k], -xp[k]));
                }
            }
        }
        for k in 0..32 {
            if xp[k] != F::ZERO {
                c_terms.push((t_w[k], xp[k]));
            }
            let coeff = xp[k] * b_minus_x;
            if coeff != F::ZERO {
                c_terms.push((c_off_wires[k], coeff));
                const_rhs -= F::from_u32(1u32 << 17) * coeff;
            }
        }
        if const_rhs != F::ZERO {
            c_terms.push((CONST_COL, const_rhs));
        }
        b.constrain(a_terms, b_terms, c_terms);
    }

    reduce_512_mod_l_r1cs(b, &total_bits)
}

// =============================================================================
// Short Weierstrass Curve25519 Affine Point Ops in KoalaBear R1CS
// =============================================================================

#[derive(Clone, Copy, Debug)]
struct SwPointR1cs {
    x: Fp25519,
    y: Fp25519,
}

/// Complete affine Short Weierstrass addition `P1 + P2 = P3` (`X1 != X2`, 3 field muls).
fn sw_add_r1cs(b: &mut R1csBuilder, p1: &SwPointR1cs, p2: &SwPointR1cs) -> SwPointR1cs {
    assert_fp25519_neq(b, &p1.x, &p2.x);
    let dx = fp_sub(&p2.x.val, &p1.x.val);
    let dy = fp_sub(&p2.y.val, &p1.y.val);
    let lam_v = if is_zero256(&dx) {
        ZERO256
    } else {
        fp_mul(&dy, &fp_inv(&dx))
    };
    let x3_v = fp_sub(&fp_sub(&fp_sq(&lam_v), &p1.x.val), &p2.x.val);
    let y3_v = fp_sub(&fp_mul(&lam_v, &fp_sub(&p1.x.val, &x3_v)), &p1.y.val);

    let (lam, _) = alloc_fp25519(b, lam_v);
    let (x3, x3_bits) = alloc_fp25519(b, x3_v);
    let (y3, y3_bits) = alloc_fp25519(b, y3_v);
    assert_lt_ed_p_bits255(b, &x3_bits);
    assert_lt_ed_p_bits255(b, &y3_bits);

    // 1. (x2 - x1) * lam + (y1 - y2) == 0 (mod P)
    let u1 = mat_signed_lin_comb(b, &[&p2.x], &[&p1.x], 0);
    let s1 = mat_signed_lin_comb(b, &[&p1.y], &[&p2.y], 0);
    constrain_fp25519_mul_add(b, &u1, &lam, &s1);

    // 2. lam * lam + (-x1 - x2 - x3) == 0 (mod P)
    let u2 = SignedLimbs22 {
        wires: lam.limbs,
        vals: lam.limb_vals.map(|v| v as i32),
        int_val: I512::from_u256(lam.val, false),
    };
    let s2 = mat_signed_lin_comb(b, &[], &[&p1.x, &p2.x, &x3], 0);
    constrain_fp25519_mul_add(b, &u2, &lam, &s2);

    // 3. (x1 - x3) * lam + (-y1 - y3) == 0 (mod P)
    let u3 = mat_signed_lin_comb(b, &[&p1.x], &[&x3], 0);
    let s3 = mat_signed_lin_comb(b, &[], &[&p1.y, &y3], 0);
    constrain_fp25519_mul_add(b, &u3, &lam, &s3);

    SwPointR1cs { x: x3, y: y3 }
}

/// Complete affine Short Weierstrass doubling `2 * P1 = P3` (`Y1 != 0`, 4 field muls + 1 cheap add_mod).
fn sw_double_r1cs(
    b: &mut R1csBuilder,
    p1: &SwPointR1cs,
    a_sw_fp: &Fp25519,
    zero_fp: &Fp25519,
) -> SwPointR1cs {
    assert_fp25519_neq(b, &p1.y, zero_fp);
    let x1_sq_v = fp_sq(&p1.x.val);
    let three_x1_sq_plus_a = fp_add(&fp_add(&fp_add(&x1_sq_v, &x1_sq_v), &x1_sq_v), &a_sw_fp.val);
    let two_y1_v = fp_add(&p1.y.val, &p1.y.val);
    let lam_v = if is_zero256(&two_y1_v) {
        ZERO256
    } else {
        fp_mul(&three_x1_sq_plus_a, &fp_inv(&two_y1_v))
    };
    let x3_v = fp_sub(&fp_sub(&fp_sq(&lam_v), &p1.x.val), &p1.x.val);
    let y3_v = fp_sub(&fp_mul(&lam_v, &fp_sub(&p1.x.val, &x3_v)), &p1.y.val);

    let (x1_sq, _) = alloc_fp25519(b, x1_sq_v);
    let (lam, lam_bits) = alloc_fp25519(b, lam_v);
    assert_lt_ed_p_bits255(b, &lam_bits);
    let (two_lam, _) = fp25519_add_mod_fp(b, &lam, &lam);
    let (x3, x3_bits) = alloc_fp25519(b, x3_v);
    let (y3, y3_bits) = alloc_fp25519(b, y3_v);
    assert_lt_ed_p_bits255(b, &x3_bits);
    assert_lt_ed_p_bits255(b, &y3_bits);

    // 1. x1 * x1 - x1_sq == 0 (mod P)
    let u1 = SignedLimbs22 {
        wires: p1.x.limbs,
        vals: p1.x.limb_vals.map(|v| v as i32),
        int_val: I512::from_u256(p1.x.val, false),
    };
    let s1 = mat_signed_lin_comb(b, &[], &[&x1_sq], 0);
    constrain_fp25519_mul_add(b, &u1, &p1.x, &s1);

    // 2. y1 * two_lam - 3*x1_sq - a_sw == 0 (mod P)
    let u2 = SignedLimbs22 {
        wires: p1.y.limbs,
        vals: p1.y.limb_vals.map(|v| v as i32),
        int_val: I512::from_u256(p1.y.val, false),
    };
    let s2 = mat_signed_lin_comb(b, &[], &[&x1_sq, &x1_sq, &x1_sq, a_sw_fp], 0);
    constrain_fp25519_mul_add(b, &u2, &two_lam, &s2);

    // 3. lam * lam - 2*x1 - x3 == 0 (mod P)
    let u3 = SignedLimbs22 {
        wires: lam.limbs,
        vals: lam.limb_vals.map(|v| v as i32),
        int_val: I512::from_u256(lam.val, false),
    };
    let s3 = mat_signed_lin_comb(b, &[], &[&p1.x, &p1.x, &x3], 0);
    constrain_fp25519_mul_add(b, &u3, &lam, &s3);

    // 4. (x1 - x3) * lam - y1 - y3 == 0 (mod P)
    let u4 = mat_signed_lin_comb(b, &[&p1.x], &[&x3], 0);
    let s4 = mat_signed_lin_comb(b, &[], &[&p1.y, &y3], 0);
    constrain_fp25519_mul_add(b, &u4, &lam, &s4);

    SwPointR1cs { x: x3, y: y3 }
}

/// Fused Short Weierstrass double-and-add `2*P + Q = (P + Q) + P` in ONLY 5 field muls!
fn sw_double_and_add_r1cs(b: &mut R1csBuilder, p: &SwPointR1cs, q: &SwPointR1cs) -> SwPointR1cs {
    assert_fp25519_neq(b, &p.x, &q.x);
    let dx1 = fp_sub(&q.x.val, &p.x.val);
    let dy1 = fp_sub(&q.y.val, &p.y.val);
    let lam1_v = if is_zero256(&dx1) {
        ZERO256
    } else {
        fp_mul(&dy1, &fp_inv(&dx1))
    };
    let xr_v = fp_sub(&fp_sub(&fp_sq(&lam1_v), &p.x.val), &q.x.val);

    let dx2 = fp_sub(&xr_v, &p.x.val);
    let two_yp = fp_add(&p.y.val, &p.y.val);
    // lam1 + lam2 = -2*y_p / (x_r - x_p) => lam2 = -lam1 - 2*y_p/(x_r - x_p)
    let lam1_plus_lam2_v = if is_zero256(&dx2) {
        ZERO256
    } else {
        fp_neg(&fp_mul(&two_yp, &fp_inv(&dx2)))
    };
    let lam2_v = fp_sub(&lam1_plus_lam2_v, &lam1_v);
    let x3_v = fp_sub(&fp_sub(&fp_sq(&lam2_v), &p.x.val), &xr_v);
    let y3_v = fp_sub(&fp_mul(&lam2_v, &fp_sub(&p.x.val, &x3_v)), &p.y.val);

    let (lam1, lam1_bits) = alloc_fp25519(b, lam1_v);
    let (xr, xr_bits) = alloc_fp25519(b, xr_v);
    let (lam2, lam2_bits) = alloc_fp25519(b, lam2_v);
    assert_lt_ed_p_bits255(b, &lam1_bits);
    assert_lt_ed_p_bits255(b, &lam2_bits);
    assert_lt_ed_p_bits255(b, &xr_bits);
    assert_fp25519_neq(b, &xr, &p.x);
    let (lam_sum, _) = fp25519_add_mod_fp(b, &lam1, &lam2);
    let (x3, x3_bits) = alloc_fp25519(b, x3_v);
    let (y3, y3_bits) = alloc_fp25519(b, y3_v);
    assert_lt_ed_p_bits255(b, &x3_bits);
    assert_lt_ed_p_bits255(b, &y3_bits);

    // 1. (q.x - p.x) * lam1 + (p.y - q.y) == 0 (mod P)
    let u1 = mat_signed_lin_comb(b, &[&q.x], &[&p.x], 0);
    let s1 = mat_signed_lin_comb(b, &[&p.y], &[&q.y], 0);
    constrain_fp25519_mul_add(b, &u1, &lam1, &s1);

    // 2. lam1 * lam1 + (-p.x - q.x - xr) == 0 (mod P)
    let u2 = SignedLimbs22 {
        wires: lam1.limbs,
        vals: lam1.limb_vals.map(|v| v as i32),
        int_val: I512::from_u256(lam1.val, false),
    };
    let s2 = mat_signed_lin_comb(b, &[], &[&p.x, &q.x, &xr], 0);
    constrain_fp25519_mul_add(b, &u2, &lam1, &s2);

    // 3. (xr - p.x) * lam_sum + 2*p.y == 0 (mod P)
    let u3 = mat_signed_lin_comb(b, &[&xr], &[&p.x], 0);
    let s3 = mat_signed_lin_comb(b, &[&p.y, &p.y], &[], 0);
    constrain_fp25519_mul_add(b, &u3, &lam_sum, &s3);

    // 4. lam2 * lam2 + (-p.x - xr - x3) == 0 (mod P)
    let u4 = SignedLimbs22 {
        wires: lam2.limbs,
        vals: lam2.limb_vals.map(|v| v as i32),
        int_val: I512::from_u256(lam2.val, false),
    };
    let s4 = mat_signed_lin_comb(b, &[], &[&p.x, &xr, &x3], 0);
    constrain_fp25519_mul_add(b, &u4, &lam2, &s4);

    // 5. (p.x - x3) * lam2 + (-p.y - y3) == 0 (mod P)
    let u5 = mat_signed_lin_comb(b, &[&p.x], &[&x3], 0);
    let s5 = mat_signed_lin_comb(b, &[], &[&p.y, &y3], 0);
    constrain_fp25519_mul_add(b, &u5, &lam2, &s5);

    SwPointR1cs { x: x3, y: y3 }
}

/// Decompress 32-byte RFC 8032 Ed25519 point and convert via exact birational map to Short Weierstrass.
#[allow(clippy::too_many_arguments)]
fn decompress_ed_to_sw_r1cs(
    b: &mut R1csBuilder,
    encoded: &[Byte],
    reject_all_torsion: bool,
    d_fp: &Fp25519,
    c_sqrt_fp: &Fp25519,
    a_div_3_bits: &[Bit],
    zero_fp: &Fp25519,
    one_fp: &Fp25519,
) -> SwPointR1cs {
    assert_eq!(encoded.len(), 32);
    let all_bits = le_bits(encoded);
    let y_bits = &all_bits[..255];
    let sign_bit = all_bits[255];
    assert_lt_ed_p_bits255(b, y_bits);
    let y_fp = fp25519_from_bits255(b, y_bits);

    // Witness x from native decompression.
    let enc_val: [u8; 32] = crate::r1cs_ext::byte_values(encoded).try_into().unwrap();
    let x_val = ed_decompress(&enc_val).map(|(x, _)| x).unwrap_or(ZERO256);
    let (x_fp, x_bits) = alloc_fp25519(b, x_val);
    assert_lt_ed_p_bits255(b, &x_bits);
    b.equal(x_bits[0], sign_bit);

    // Reject singular points (x == 0 or y == 1); for oracle pubkeys reject ALL 8 torsion points!
    assert_fp25519_neq(b, &x_fp, zero_fp);
    assert_fp25519_neq(b, &y_fp, one_fp);
    if reject_all_torsion {
        for (tx, ty) in ed_small_order_points() {
            if tx == ZERO256 {
                continue; // already covered by x != 0
            }
            // Enforce (x, y) != (tx, ty): check x != tx OR y != ty -> in fact all 6 remaining torsion points have distinct x or y;
            // even simpler: assert_fp25519_neq(x, tx) is safe for all valid prime-order keys (only 6 x values out of 2^255!).
            let tx_fp = alloc_const_fp25519(b, tx);
            let _ = ty;
            assert_fp25519_neq(b, &x_fp, &tx_fp);
        }
    }

    // Curve equation: -x^2 + y^2 == 1 + d * x^2 * y^2 (mod P)
    // => x2 = x*x, y2 = y*y, dy2 = d*y2, x2 * (1 + dy2) - y2 + 1 == 0 (mod P).
    let x2_v = fp_sq(&x_fp.val);
    let y2_v = fp_sq(&y_fp.val);
    let dy2_v = fp_mul(&d_fp.val, &y2_v);
    let (x2, _) = alloc_fp25519(b, x2_v);
    let (y2, _) = alloc_fp25519(b, y2_v);
    let (dy2, dy2_bits) = alloc_fp25519(b, dy2_v);
    assert_lt_ed_p_bits255(b, &dy2_bits);

    let ux = SignedLimbs22 {
        wires: x_fp.limbs,
        vals: x_fp.limb_vals.map(|v| v as i32),
        int_val: I512::from_u256(x_fp.val, false),
    };
    let snx2 = mat_signed_lin_comb(b, &[], &[&x2], 0);
    constrain_fp25519_mul_add(b, &ux, &x_fp, &snx2);

    let uy = SignedLimbs22 {
        wires: y_fp.limbs,
        vals: y_fp.limb_vals.map(|v| v as i32),
        int_val: I512::from_u256(y_fp.val, false),
    };
    let sny2 = mat_signed_lin_comb(b, &[], &[&y2], 0);
    constrain_fp25519_mul_add(b, &uy, &y_fp, &sny2);

    let ud = SignedLimbs22 {
        wires: d_fp.limbs,
        vals: d_fp.limb_vals.map(|v| v as i32),
        int_val: I512::from_u256(d_fp.val, false),
    };
    let sndy2 = mat_signed_lin_comb(b, &[], &[&dy2], 0);
    constrain_fp25519_mul_add(b, &ud, &y2, &sndy2);

    // (dy2 + 1) * x2 + (1 - y2) == 0 (mod P) -> use `dy2_p1 = (dy2 + 1) mod P` so `|u_k| <= 4095`.
    let mut one_bits = vec![Bit::constant(false); 255];
    one_bits[0] = Bit::constant(true);
    let (dy2_p1, _) = fp25519_add_mod(b, &dy2_bits, &one_bits);
    let u_curve = SignedLimbs22 {
        wires: dy2_p1.limbs,
        vals: dy2_p1.limb_vals.map(|v| v as i32),
        int_val: I512::from_u256(dy2_p1.val, false),
    };
    let s_curve = mat_signed_lin_comb(b, &[], &[&y2], 1);
    constrain_fp25519_mul_add(b, &u_curve, &x2, &s_curve);

    // Birational map to Montgomery (u, v) and Short Weierstrass (X = u + A/3, Y = v):
    // 1. (1 - y) * u + (-1 - y) == 0 (mod P)
    // 2. cu = C_SQRT * u (mod P)
    // 3. x * v - cu == 0 (mod P)
    let one_minus_y = fp_sub(&ONE256, &y_fp.val);
    let u_v = if is_zero256(&one_minus_y) {
        ZERO256
    } else {
        fp_mul(&fp_add(&ONE256, &y_fp.val), &fp_inv(&one_minus_y))
    };
    let cu_v = fp_mul(&c_sqrt_fp.val, &u_v);
    let v_v = if is_zero256(&x_fp.val) {
        ZERO256
    } else {
        fp_mul(&cu_v, &fp_inv(&x_fp.val))
    };
    let (u_fp, u_bits) = alloc_fp25519(b, u_v);
    let (cu_fp, _) = alloc_fp25519(b, cu_v);
    let (v_fp, v_bits) = alloc_fp25519(b, v_v);
    assert_lt_ed_p_bits255(b, &u_bits);
    assert_lt_ed_p_bits255(b, &v_bits);

    let u_1my = mat_signed_lin_comb(b, &[], &[&y_fp], 1);
    let s_m1my = mat_signed_lin_comb(b, &[], &[&y_fp], -1);
    constrain_fp25519_mul_add(b, &u_1my, &u_fp, &s_m1my);

    let u_cs = SignedLimbs22 {
        wires: c_sqrt_fp.limbs,
        vals: c_sqrt_fp.limb_vals.map(|v| v as i32),
        int_val: I512::from_u256(c_sqrt_fp.val, false),
    };
    let s_ncu = mat_signed_lin_comb(b, &[], &[&cu_fp], 0);
    constrain_fp25519_mul_add(b, &u_cs, &u_fp, &s_ncu);

    let u_xv = SignedLimbs22 {
        wires: x_fp.limbs,
        vals: x_fp.limb_vals.map(|v| v as i32),
        int_val: I512::from_u256(x_fp.val, false),
    };
    constrain_fp25519_mul_add(b, &u_xv, &v_fp, &s_ncu);

    let (sw_x, _) = fp25519_add_mod(b, &u_bits, a_div_3_bits);
    SwPointR1cs { x: sw_x, y: v_fp }
}

fn build_one_hot(b: &mut R1csBuilder, bits: &[Bit]) -> Vec<(usize, bool)> {
    let k = bits.len();
    assert!((1..=7).contains(&k));
    if k == 1 {
        let bv = bits[0].value;
        let w1 = b.alloc_wire(if bv { F::ONE } else { F::ZERO });
        let mut e1 = vec![(w1, -F::ONE)];
        if let Some(t) = bits[0].term(F::ONE) {
            e1.push(t);
        }
        b.linear_zero(e1);
        let w0 = b.alloc_wire(if !bv { F::ONE } else { F::ZERO });
        b.linear_zero(vec![(w0, F::ONE), (w1, F::ONE), (CONST_COL, -F::ONE)]);
        return vec![(w0, !bv), (w1, bv)];
    }
    let split = k / 2;
    let lo = build_one_hot(b, &bits[..split]);
    let hi = build_one_hot(b, &bits[split..]);
    let mut out = Vec::with_capacity(lo.len() * hi.len());
    for &(wh, vh) in &hi {
        for &(wl, vl) in &lo {
            let v = vh && vl;
            let w = b.alloc_wire(if v { F::ONE } else { F::ZERO });
            b.constrain(vec![(wh, F::ONE)], vec![(wl, F::ONE)], vec![(w, F::ONE)]);
            out.push((w, v));
        }
    }
    out
}

fn lookup_const_sw_point(
    b: &mut R1csBuilder,
    chunk_bits: &[Bit],
    table: &[([u64; 4], [u64; 4])],
) -> SwPointR1cs {
    assert_eq!(table.len(), 1usize << chunk_bits.len());
    let one_hot = build_one_hot(b, chunk_bits);
    let mut sel_idx = 0usize;
    for (i, bt) in chunk_bits.iter().enumerate() {
        if bt.value {
            sel_idx |= 1usize << i;
        }
    }
    let (sel_x, sel_y) = table[sel_idx];
    let tx: Vec<[u32; 22]> = table.iter().map(|(x, _)| u255_to_limbs12(x)).collect();
    let ty: Vec<[u32; 22]> = table.iter().map(|(_, y)| u255_to_limbs12(y)).collect();
    let mut x_limbs = [0usize; 22];
    let mut y_limbs = [0usize; 22];
    for k in 0..22 {
        let wx = b.alloc_wire(F::from_u32(tx[sel_idx][k]));
        let mut ex = Vec::with_capacity(table.len() + 1);
        for (m, &(sw, _)) in one_hot.iter().enumerate() {
            if tx[m][k] != 0 {
                ex.push((sw, F::from_u32(tx[m][k])));
            }
        }
        ex.push((wx, -F::ONE));
        b.linear_zero(ex);
        x_limbs[k] = wx;

        let wy = b.alloc_wire(F::from_u32(ty[sel_idx][k]));
        let mut ey = Vec::with_capacity(table.len() + 1);
        for (m, &(sw, _)) in one_hot.iter().enumerate() {
            if ty[m][k] != 0 {
                ey.push((sw, F::from_u32(ty[m][k])));
            }
        }
        ey.push((wy, -F::ONE));
        b.linear_zero(ey);
        y_limbs[k] = wy;
    }
    SwPointR1cs {
        x: Fp25519 {
            limbs: x_limbs,
            limb_vals: tx[sel_idx],
            val: sel_x,
        },
        y: Fp25519 {
            limbs: y_limbs,
            limb_vals: ty[sel_idx],
            val: sel_y,
        },
    }
}

fn lookup_witness_sw_point(
    b: &mut R1csBuilder,
    sel_bits: &[Bit],
    table: &[SwPointR1cs],
) -> SwPointR1cs {
    assert_eq!(table.len(), 1usize << sel_bits.len());
    let one_hot = build_one_hot(b, sel_bits);
    let mut sel_idx = 0usize;
    for (i, bt) in sel_bits.iter().enumerate() {
        if bt.value {
            sel_idx |= 1usize << i;
        }
    }
    let sel_pt = table[sel_idx];
    let mut x_limbs = [0usize; 22];
    let mut y_limbs = [0usize; 22];
    for k in 0..22 {
        let mut x_prods = Vec::with_capacity(table.len() + 1);
        let mut y_prods = Vec::with_capacity(table.len() + 1);
        for (m, &(sw, sv)) in one_hot.iter().enumerate() {
            let pxw = b.alloc_wire(if sv {
                F::from_u32(table[m].x.limb_vals[k])
            } else {
                F::ZERO
            });
            b.constrain(
                vec![(sw, F::ONE)],
                vec![(table[m].x.limbs[k], F::ONE)],
                vec![(pxw, F::ONE)],
            );
            x_prods.push((pxw, F::ONE));

            let pyw = b.alloc_wire(if sv {
                F::from_u32(table[m].y.limb_vals[k])
            } else {
                F::ZERO
            });
            b.constrain(
                vec![(sw, F::ONE)],
                vec![(table[m].y.limbs[k], F::ONE)],
                vec![(pyw, F::ONE)],
            );
            y_prods.push((pyw, F::ONE));
        }
        let wx = b.alloc_wire(F::from_u32(sel_pt.x.limb_vals[k]));
        x_prods.push((wx, -F::ONE));
        b.linear_zero(x_prods);
        x_limbs[k] = wx;

        let wy = b.alloc_wire(F::from_u32(sel_pt.y.limb_vals[k]));
        y_prods.push((wy, -F::ONE));
        b.linear_zero(y_prods);
        y_limbs[k] = wy;
    }
    SwPointR1cs {
        x: Fp25519 {
            limbs: x_limbs,
            limb_vals: sel_pt.x.limb_vals,
            val: sel_pt.x.val,
        },
        y: Fp25519 {
            limbs: y_limbs,
            limb_vals: sel_pt.y.limb_vals,
            val: sel_pt.y.val,
        },
    }
}

/// Fixed-base `w = 7` scalar multiplication on Short Weierstrass Curve25519 for 253-bit scalar `k`:
/// computes `[k] * base + (2^37 - 1) * offset_h` with zero doublings (36 additions)!
fn fixed_base_sw_mul_w7(
    b: &mut R1csBuilder,
    scalar_bits253: &[Bit],
    base_pt: SwPoint,
    offset_h: SwPoint,
    a_sw: &[u64; 4],
) -> SwPointR1cs {
    assert_eq!(scalar_bits253.len(), 253);
    let mut acc: Option<SwPointR1cs> = None;
    let mut chunk_base = base_pt;
    let mut chunk_off = offset_h;
    for j in 0..37 {
        let start = j * 7;
        let end = (start + 7).min(253);
        let w = end - start;
        let entries = 1usize << w;
        let mut table = Vec::with_capacity(entries);
        let mut cur = chunk_off;
        for _ in 0..entries {
            assert!(!cur.inf);
            table.push((cur.x, cur.y));
            cur = cur.add(&chunk_base, a_sw);
        }
        let looked_up = lookup_const_sw_point(b, &scalar_bits253[start..end], &table);
        acc = Some(match acc {
            None => looked_up,
            Some(prev) => sw_add_r1cs(b, &prev, &looked_up),
        });
        for _ in 0..w {
            chunk_base = chunk_base.double(a_sw);
        }
        chunk_off = chunk_off.double(a_sw);
    }
    acc.unwrap()
}

// =============================================================================
// Split 2-of-3 Unpinned Oracle Ed25519 Quorum Circuits (`top` + `bot`, <= 2^22 NNZ each!)
// =============================================================================

fn build_t_top(
    b: &mut R1csBuilder,
    hd_r1cs: SwPointR1cs,
    a0_pt: &SwPointR1cs,
    a1_pt: &SwPointR1cs,
) -> [SwPointR1cs; 16] {
    let mut t_top = [hd_r1cs; 16];
    for a in 1..4 {
        t_top[a] = sw_add_r1cs(b, &t_top[a - 1], a0_pt);
    }
    for bb in 1..4 {
        t_top[bb * 4] = sw_add_r1cs(b, &t_top[(bb - 1) * 4], a1_pt);
        for a in 1..4 {
            t_top[bb * 4 + a] = sw_add_r1cs(b, &t_top[bb * 4 + a - 1], a0_pt);
        }
    }
    t_top
}

fn oracle_offset_points() -> (SwPoint, SwPoint, SwPoint) {
    let (_, _, a_sw, _) = sw_params();
    let (hb_x, hb_y) = sw_hash_to_curve(b"TL-ED25519-R1CS-OFFSET-HB/v2");
    let (hd_x, hd_y) = sw_hash_to_curve(b"TL-ED25519-R1CS-OFFSET-HD/v2");
    let hb = SwPoint::affine(hb_x, hb_y);
    let hd = SwPoint::affine(hd_x, hd_y);
    let k_total_hd: [u64; 4] = [
        0xffffffffffffffff,
        0xffffffffffffffff,
        0x5555555555555555,
        0x1555555555555555,
    ];
    let mult_2p37_m1: [u64; 4] = [(1u64 << 37) - 1, 0, 0, 0];
    let c_cancel_sw = hd
        .scalar_mul(&k_total_hd, &a_sw)
        .add(&hb.scalar_mul(&mult_2p37_m1, &a_sw).neg(), &a_sw);
    assert!(!c_cancel_sw.inf);
    (hb, hd, c_cancel_sw)
}

/// Pure-Rust native computation of the exact `(handoff_digest[32], bot_witness[438])` bridging
/// `tl/oracle-ed25519-top/v2` and `tl/oracle-ed25519-bot/v2`.
pub fn compute_oracle_handoff(pub128: &[u8], wit226: &[u8]) -> Result<([u8; 32], Vec<u8>), String> {
    if pub128.len() != 128 || wit226.len() != ORACLE_TOP_WITNESS_LEN {
        return Err("invalid oracle handoff input lengths".into());
    }
    let genesis = &pub128[0..32];
    let checkpoint = &pub128[64..96];
    let statement = &pub128[96..128];
    let pks = [&wit226[0..32], &wit226[32..64], &wit226[64..96]];
    let idx0 = wit226[96] as usize;
    let idx1 = wit226[97] as usize;
    if !(idx0 < idx1 && idx1 < 3) {
        return Err("invalid signer index pair".into());
    }
    let a0_b: [u8; 32] = pks[idx0].try_into().unwrap();
    let a1_b: [u8; 32] = pks[idx1].try_into().unwrap();
    let sig0 = &wit226[98..162];
    let sig1 = &wit226[162..226];
    let r0_b: [u8; 32] = sig0[..32].try_into().unwrap();
    let s0_b: [u8; 32] = sig0[32..64].try_into().unwrap();
    let r1_b: [u8; 32] = sig1[..32].try_into().unwrap();
    let s1_b: [u8; 32] = sig1[32..64].try_into().unwrap();

    let mut msg = Vec::with_capacity(117);
    msg.extend_from_slice(b"TL-ORACLE-RELEASE-V2|");
    msg.extend_from_slice(genesis);
    msg.extend_from_slice(checkpoint);
    msg.extend_from_slice(statement);

    let h0 = sha512_native(&[&r0_b[..], &a0_b[..], &msg].concat());
    let h1 = sha512_native(&[&r1_b[..], &a1_b[..], &msg].concat());
    let (_, k0) = divrem512_by_256(&from_le_bytes_512(&h0), &ED_L);
    let (_, k1) = divrem512_by_256(&from_le_bytes_512(&h1), &ED_L);

    let mut zh = Sha256::new();
    zh.update(b"TL-ED25519-BATCH-V1|");
    zh.update(r0_b);
    zh.update(s0_b);
    zh.update(a0_b);
    zh.update(r1_b);
    zh.update(s1_b);
    zh.update(a1_b);
    zh.update(&msg);
    let z_full: [u8; 32] = zh.finalize().into();
    let mut z_arr = [0u8; 32];
    z_arr[..16].copy_from_slice(&z_full[..16]);
    let z_u256 = from_le_bytes_256(&z_arr);

    let s0_u256 = from_le_bytes_256(&s0_b);
    let s1_u256 = from_le_bytes_256(&s1_b);
    let z_s1 = mul256_wide(&z_u256, &s1_u256);
    let (_, s_comb) = divrem512_by_256(
        &add512(
            &z_s1,
            &[s0_u256[0], s0_u256[1], s0_u256[2], s0_u256[3], 0, 0, 0, 0],
        ),
        &ED_L,
    );
    let (_, k1_prime) = divrem512_by_256(&mul256_wide(&z_u256, &k1), &ED_L);

    let (_, _, a_sw, _) = sw_params();
    let (a0x, a0y) = ed_decompress(&a0_b)
        .and_then(|(x, y)| ed_to_sw(&x, &y))
        .ok_or("bad A0")?;
    let (a1x, a1y) = ed_decompress(&a1_b)
        .and_then(|(x, y)| ed_to_sw(&x, &y))
        .ok_or("bad A1")?;
    let (r0x, r0y) = ed_decompress(&r0_b)
        .and_then(|(x, y)| ed_to_sw(&x, &y))
        .ok_or("bad R0")?;
    let (r1x, r1y) = ed_decompress(&r1_b)
        .and_then(|(x, y)| ed_to_sw(&x, &y))
        .ok_or("bad R1")?;
    let a0 = SwPoint::affine(a0x, a0y);
    let a1 = SwPoint::affine(a1x, a1y);

    let (hb, hd, c_cancel) = oracle_offset_points();
    let (bx, by) = ed_basepoint();
    let (b_sw_x, b_sw_y) = ed_to_sw(&bx, &by).unwrap();
    let mult_2p37_m1: [u64; 4] = [(1u64 << 37) - 1, 0, 0, 0];
    let lhs_raw = SwPoint::affine(b_sw_x, b_sw_y)
        .scalar_mul(&s_comb, &a_sw)
        .add(&hb.scalar_mul(&mult_2p37_m1, &a_sw), &a_sw);
    let lhs_aligned = lhs_raw.add(&c_cancel, &a_sw);

    // Native top half of shared-doubling MSM (`w = 62` down to `BOT_2BIT_STEPS`).
    let mut t_top = [hd; 16];
    for a in 1..4 {
        t_top[a] = t_top[a - 1].add(&a0, &a_sw);
    }
    for bb in 1..4 {
        t_top[bb * 4] = t_top[(bb - 1) * 4].add(&a1, &a_sw);
        for a in 1..4 {
            t_top[bb * 4 + a] = t_top[bb * 4 + a - 1].add(&a0, &a_sw);
        }
    }
    let bit_at = |v: &[u64; 4], i: usize| -> usize {
        if i >= 253 {
            0
        } else {
            ((v[i / 64] >> (i % 64)) & 1) as usize
        }
    };
    let init_idx = bit_at(&k0, 252) + 4 * bit_at(&k1_prime, 252);
    let mut acc = t_top[init_idx];
    for w in (BOT_2BIT_STEPS..62).rev() {
        let base = 128 + 2 * w;
        let idx = bit_at(&k0, base)
            + 2 * bit_at(&k0, base + 1)
            + 4 * bit_at(&k1_prime, base)
            + 8 * bit_at(&k1_prime, base + 1);
        acc = acc.double(&a_sw).double(&a_sw).add(&t_top[idx], &a_sw);
    }

    let mut wit_bot = Vec::with_capacity(ORACLE_BOT_WITNESS_LEN);
    for pt in [
        (lhs_aligned.x, lhs_aligned.y),
        (acc.x, acc.y),
        (a0x, a0y),
        (a1x, a1y),
        (r0x, r0y),
        (r1x, r1y),
    ] {
        wit_bot.extend_from_slice(&to_le_bytes_256(&pt.0));
        wit_bot.extend_from_slice(&to_le_bytes_256(&pt.1));
    }
    wit_bot.extend_from_slice(&to_le_bytes_256(&k0)[..19]);
    wit_bot.extend_from_slice(&to_le_bytes_256(&k1_prime)[..19]);
    wit_bot.extend_from_slice(&z_full[..16]);
    assert_eq!(wit_bot.len(), ORACLE_BOT_WITNESS_LEN);

    let mut hh = Sha256::new();
    hh.update(HANDOFF_DOMAIN);
    hh.update(&wit_bot);
    let handoff: [u8; 32] = hh.finalize().into();
    Ok((handoff, wit_bot))
}

/// Top half (`tl/oracle-ed25519-top/v2`): roster binding, SHA-512 challenges, Fiat-Shamir batch,
/// decompression, `[s_comb]B + C_cancel`, top 50 2-bit MSM windows -> `handoff_digest`.
pub fn synth_oracle_ed25519_top_v2(
    public_record: &[u8],
    witness_bytes: &[u8],
) -> (
    spartan_whir::R1csShape<F>,
    spartan_whir::R1csWitness<F>,
    Vec<F>,
) {
    assert_eq!(public_record.len(), ORACLE_TOP_PUBLIC_LEN);
    assert_eq!(witness_bytes.len(), ORACLE_TOP_WITNESS_LEN);

    let mut b = R1csBuilder::new();
    let pub_w = b.input_bytes(public_record);
    b.bind_public_bytes(&pub_w, public_record);
    let genesis = &pub_w[0..32];
    let attestation_root = &pub_w[32..64];
    let checkpoint = &pub_w[64..96];
    let statement = &pub_w[96..128];
    let handoff_digest = &pub_w[128..160];

    let wit = b.input_bytes(witness_bytes);
    let pk0 = &wit[0..32];
    let pk1 = &wit[32..64];
    let pk2 = &wit[64..96];
    let idx0 = wit[96];
    let idx1 = wit[97];
    let sig0 = &wit[98..162];
    let sig1 = &wit[162..226];

    // 1. Enforce all 3 oracle keys are pairwise distinct and match `attestation_root`.
    b.assert_bytes_neq(pk0, pk1);
    b.assert_bytes_neq(pk0, pk2);
    b.assert_bytes_neq(pk1, pk2);
    let expected_root = b.sha256(
        &[
            R1csBuilder::constant_bytes(b"TL-ORACLE-2OF3-ED25519-V2|"),
            pk0.to_vec(),
            pk1.to_vec(),
            pk2.to_vec(),
        ]
        .concat(),
    );
    b.eq_bytes(attestation_root, &expected_root);

    // 2. Enforce strict distinct signer pair `0 <= idx0 < idx1 <= 2`.
    let is_01 = {
        let e0 = b.bytes_eq_bit(&[idx0], &R1csBuilder::constant_bytes(&[0]));
        let e1 = b.bytes_eq_bit(&[idx1], &R1csBuilder::constant_bytes(&[1]));
        b.bit_and(e0, e1)
    };
    let is_02 = {
        let e0 = b.bytes_eq_bit(&[idx0], &R1csBuilder::constant_bytes(&[0]));
        let e1 = b.bytes_eq_bit(&[idx1], &R1csBuilder::constant_bytes(&[2]));
        b.bit_and(e0, e1)
    };
    let is_12 = {
        let e0 = b.bytes_eq_bit(&[idx0], &R1csBuilder::constant_bytes(&[1]));
        let e1 = b.bytes_eq_bit(&[idx1], &R1csBuilder::constant_bytes(&[2]));
        b.bit_and(e0, e1)
    };
    let ok01_02 = b.bit_or(is_01, is_02);
    let ok_pair = b.bit_or(ok01_02, is_12);
    b.equal(ok_pair, Bit::constant(true));

    let a0_bytes = b.select_bytes(is_12, pk1, pk0);
    let a1_bytes = b.select_bytes(is_01, pk1, pk2);

    // 3. Reconstruct exact 117-byte `TL-ORACLE-RELEASE-V2|` message.
    let msg = [
        R1csBuilder::constant_bytes(b"TL-ORACLE-RELEASE-V2|"),
        genesis.to_vec(),
        checkpoint.to_vec(),
        statement.to_vec(),
    ]
    .concat();
    assert_eq!(msg.len(), 117);

    // 4. Parse both signatures `(R_i, S_i)` and enforce canonical `S_i < ED_L`.
    let r0_bytes = &sig0[..32];
    let s0_bytes = &sig0[32..64];
    let r1_bytes = &sig1[..32];
    let s1_bytes = &sig1[32..64];
    let s0_bits = le_bits(s0_bytes);
    let s1_bits = le_bits(s1_bytes);
    let l_bits = u256_const_bits(&ED_L);
    b.assert_gt_wide(&l_bits, &s0_bits);
    b.assert_gt_wide(&l_bits, &s1_bits);

    // 5. Compute BOTH exact RFC 8032 SHA-512 challenges `k_i = SHA512(R_i || A_i || msg) mod L`.
    let h0 = sha512_r1cs(&mut b, &[r0_bytes, &a0_bytes, &msg].concat());
    let h1 = sha512_r1cs(&mut b, &[r1_bytes, &a1_bytes, &msg].concat());
    let k0_bits = reduce_512_mod_l_r1cs(&mut b, &le_bits(&h0));
    let k1_bits = reduce_512_mod_l_r1cs(&mut b, &le_bits(&h1));

    // 6. Compute 128-bit in-circuit Fiat-Shamir batch challenge `z != 0`.
    let z_hash = b.sha256(
        &[
            R1csBuilder::constant_bytes(b"TL-ED25519-BATCH-V1|"),
            r0_bytes.to_vec(),
            s0_bytes.to_vec(),
            a0_bytes.clone(),
            r1_bytes.to_vec(),
            s1_bytes.to_vec(),
            a1_bytes.clone(),
            msg,
        ]
        .concat(),
    );
    let z_bytes16 = &z_hash[..16];
    b.assert_bytes_neq(z_bytes16, &R1csBuilder::constant_bytes(&[0u8; 16]));
    let z_bits128 = le_bits(z_bytes16);

    // 7. Batched scalars mod L.
    let s_comb_bits = scalar_mul_add_mod_l_r1cs(&mut b, &z_bits128, &s1_bits, Some(&s0_bits));
    let k1_prime_bits = scalar_mul_add_mod_l_r1cs(&mut b, &z_bits128, &k1_bits, None);

    // 8. Decompress and map `A_0, A_1, R_0, R_1` to Short Weierstrass.
    let (c_sqrt, a_div_3, a_sw, _) = sw_params();
    let d_fp = alloc_const_fp25519(&mut b, ed_d());
    let c_sqrt_fp = alloc_const_fp25519(&mut b, c_sqrt);
    let a_sw_fp = alloc_const_fp25519(&mut b, a_sw);
    let zero_fp = alloc_const_fp25519(&mut b, ZERO256);
    let one_fp = alloc_const_fp25519(&mut b, ONE256);
    let a_div_3_bits: Vec<Bit> = (0..255)
        .map(|i| Bit::constant(((a_div_3[i / 64] >> (i % 64)) & 1) != 0))
        .collect();

    let a0_pt = decompress_ed_to_sw_r1cs(
        &mut b,
        &a0_bytes,
        true,
        &d_fp,
        &c_sqrt_fp,
        &a_div_3_bits,
        &zero_fp,
        &one_fp,
    );
    let a1_pt = decompress_ed_to_sw_r1cs(
        &mut b,
        &a1_bytes,
        true,
        &d_fp,
        &c_sqrt_fp,
        &a_div_3_bits,
        &zero_fp,
        &one_fp,
    );
    let r0_pt = decompress_ed_to_sw_r1cs(
        &mut b,
        r0_bytes,
        false,
        &d_fp,
        &c_sqrt_fp,
        &a_div_3_bits,
        &zero_fp,
        &one_fp,
    );
    let r1_pt = decompress_ed_to_sw_r1cs(
        &mut b,
        r1_bytes,
        false,
        &d_fp,
        &c_sqrt_fp,
        &a_div_3_bits,
        &zero_fp,
        &one_fp,
    );

    // 9. LHS = [s_comb] B + (2^37 - 1) H_B + C_cancel.
    let (hb, hd, c_cancel_sw) = oracle_offset_points();
    let (bx, by) = ed_basepoint();
    let (b_sw_x, b_sw_y) = ed_to_sw(&bx, &by).unwrap();
    let lhs = fixed_base_sw_mul_w7(
        &mut b,
        &s_comb_bits[..253],
        SwPoint::affine(b_sw_x, b_sw_y),
        hb,
        &a_sw,
    );
    let c_cancel_r1cs = SwPointR1cs {
        x: alloc_const_fp25519(&mut b, c_cancel_sw.x),
        y: alloc_const_fp25519(&mut b, c_cancel_sw.y),
    };
    let lhs_aligned = sw_add_r1cs(&mut b, &lhs, &c_cancel_r1cs);

    // 10. Top 50 2-bit MSM windows (`w = 62` down to `BOT_2BIT_STEPS`).
    let hd_r1cs = SwPointR1cs {
        x: alloc_const_fp25519(&mut b, hd.x),
        y: alloc_const_fp25519(&mut b, hd.y),
    };
    let t_top = build_t_top(&mut b, hd_r1cs, &a0_pt, &a1_pt);

    let mut k0_254 = k0_bits[..253].to_vec();
    k0_254.push(Bit::constant(false));
    let mut k1_254 = k1_prime_bits[..253].to_vec();
    k1_254.push(Bit::constant(false));

    let mut acc = {
        let sel = [k0_254[252], k0_254[253], k1_254[252], k1_254[253]];
        lookup_witness_sw_point(&mut b, &sel, &t_top)
    };
    for w in (BOT_2BIT_STEPS..62).rev() {
        let base = 128 + 2 * w;
        let sel = [
            k0_254[base],
            k0_254[base + 1],
            k1_254[base],
            k1_254[base + 1],
        ];
        let step_pt = lookup_witness_sw_point(&mut b, &sel, &t_top);
        acc = sw_double_r1cs(&mut b, &acc, &a_sw_fp, &zero_fp);
        acc = sw_double_and_add_r1cs(&mut b, &acc, &step_pt);
    }

    // 11. Bind exact `handoff_digest = SHA256(HANDOFF_DOMAIN || 6 SW points || k0_lo152 || k1p_lo152 || z_128)`.
    let mut pre = R1csBuilder::constant_bytes(HANDOFF_DOMAIN);
    for pt in [lhs_aligned, acc, a0_pt, a1_pt, r0_pt, r1_pt] {
        pre.extend(fp25519_to_bytes32(&mut b, &pt.x));
        pre.extend(fp25519_to_bytes32(&mut b, &pt.y));
    }
    let k0_lo152: Vec<Byte> = k0_bits[..152]
        .chunks_exact(8)
        .map(|c| c.try_into().unwrap())
        .collect();
    let k1p_lo152: Vec<Byte> = k1_prime_bits[..152]
        .chunks_exact(8)
        .map(|c| c.try_into().unwrap())
        .collect();
    pre.extend(k0_lo152);
    pre.extend(k1p_lo152);
    pre.extend_from_slice(z_bytes16);
    assert_eq!(pre.len(), HANDOFF_DOMAIN.len() + ORACLE_BOT_WITNESS_LEN);

    let computed_handoff = b.sha256(&pre);
    b.eq_bytes(handoff_digest, &computed_handoff);

    b.finish()
}

/// Bottom half (`tl/oracle-ed25519-bot/v2`): unpacks `handoff_digest`, runs remaining 12 2-bit
/// windows + 128 1-bit steps + `+ R_0`, and checks `rhs == lhs_aligned`.
pub fn synth_oracle_ed25519_bot_v2(
    public_record: &[u8],
    witness_bytes: &[u8],
) -> (
    spartan_whir::R1csShape<F>,
    spartan_whir::R1csWitness<F>,
    Vec<F>,
) {
    assert_eq!(public_record.len(), ORACLE_BOT_PUBLIC_LEN);
    assert_eq!(witness_bytes.len(), ORACLE_BOT_WITNESS_LEN);

    let mut b = R1csBuilder::new();
    let handoff_digest = b.input_bytes(public_record);
    b.bind_public_bytes(&handoff_digest, public_record);

    let wit = b.input_bytes(witness_bytes);
    let mut pre = R1csBuilder::constant_bytes(HANDOFF_DOMAIN);
    pre.extend_from_slice(&wit);
    let computed_handoff = b.sha256(&pre);
    b.eq_bytes(&handoff_digest, &computed_handoff);

    let read_pt = |b: &mut R1csBuilder, off: usize| -> SwPointR1cs {
        SwPointR1cs {
            x: bytes32_to_fp25519(b, &wit[off..off + 32]),
            y: bytes32_to_fp25519(b, &wit[off + 32..off + 64]),
        }
    };
    let lhs_aligned = read_pt(&mut b, 0);
    let mut acc = read_pt(&mut b, 64);
    let a0_pt = read_pt(&mut b, 128);
    let a1_pt = read_pt(&mut b, 192);
    let r0_pt = read_pt(&mut b, 256);
    let r1_pt = read_pt(&mut b, 320);

    let k0_lo = le_bits(&wit[384..403]);
    let k1p_lo = le_bits(&wit[403..422]);
    let z_bits128 = le_bits(&wit[422..438]);

    let (_, _, a_sw, _) = sw_params();
    let a_sw_fp = alloc_const_fp25519(&mut b, a_sw);
    let zero_fp = alloc_const_fp25519(&mut b, ZERO256);
    let (_, hd, _) = oracle_offset_points();
    let hd_r1cs = SwPointR1cs {
        x: alloc_const_fp25519(&mut b, hd.x),
        y: alloc_const_fp25519(&mut b, hd.y),
    };
    let t_top = build_t_top(&mut b, hd_r1cs, &a0_pt, &a1_pt);

    // Remaining `BOT_2BIT_STEPS` 2-bit windows (`w = 11` down to `0`).
    for w in (0..BOT_2BIT_STEPS).rev() {
        let base = 128 + 2 * w;
        let sel = [k0_lo[base], k0_lo[base + 1], k1p_lo[base], k1p_lo[base + 1]];
        let step_pt = lookup_witness_sw_point(&mut b, &sel, &t_top);
        acc = sw_double_r1cs(&mut b, &acc, &a_sw_fp, &zero_fp);
        acc = sw_double_and_add_r1cs(&mut b, &acc, &step_pt);
    }

    // Build 8-entry bottom table reusing `t_top[0], t_top[1], t_top[4], t_top[5]` + 4 adds with `R_1`.
    let mut t_bot = [hd_r1cs; 8];
    t_bot[0] = t_top[0];
    t_bot[1] = t_top[1];
    t_bot[2] = t_top[4];
    t_bot[3] = t_top[5];
    for i in 0..4 {
        t_bot[4 + i] = sw_add_r1cs(&mut b, &t_bot[i], &r1_pt);
    }

    // Bottom 128 bits (128 steps of 1-bit fused `2*acc + Q`).
    for bit_i in (0..128).rev() {
        let sel = [k0_lo[bit_i], k1p_lo[bit_i], z_bits128[bit_i]];
        let step_pt = lookup_witness_sw_point(&mut b, &sel, &t_bot);
        acc = sw_double_and_add_r1cs(&mut b, &acc, &step_pt);
    }

    // Add R_0 and enforce final batch equation `rhs == lhs_aligned`.
    let rhs = sw_add_r1cs(&mut b, &acc, &r0_pt);
    assert_fp25519_eq(&mut b, &lhs_aligned.x, &rhs.x);
    assert_fp25519_eq(&mut b, &lhs_aligned.y, &rhs.y);

    b.finish()
}
