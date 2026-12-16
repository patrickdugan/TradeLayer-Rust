//! Public-input secp256k1 ECDSA verification. Fixed-size, variable-time math;
//! no private-key operation, signing, hashing or transaction authorization.
use core::cmp::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecpError {
    InvalidPublicKey,
    InvalidSignature,
    Arithmetic,
}
impl core::fmt::Display for SecpError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for SecpError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Uint([u64; 4]);
impl Uint {
    const ZERO: Self = Self([0; 4]);
    const ONE: Self = Self([1, 0, 0, 0]);
    fn from_be(bytes: &[u8; 32]) -> Self {
        let mut limbs = [0; 4];
        for (i, limb) in limbs.iter_mut().enumerate() {
            let mut word = [0; 8];
            word.copy_from_slice(&bytes[(3 - i) * 8..(4 - i) * 8]);
            *limb = u64::from_be_bytes(word);
        }
        Self(limbs)
    }
    fn to_be(self) -> [u8; 32] {
        let mut out = [0; 32];
        for (i, limb) in self.0.iter().enumerate() {
            out[(3 - i) * 8..(4 - i) * 8].copy_from_slice(&limb.to_be_bytes());
        }
        out
    }
    fn compare(self, other: Self) -> Ordering {
        for i in (0..4).rev() {
            let order = self.0[i].cmp(&other.0[i]);
            if order != Ordering::Equal {
                return order;
            }
        }
        Ordering::Equal
    }
    fn bit(self, bit: usize) -> bool {
        self.0[bit / 64] & (1u64 << (bit % 64)) != 0
    }
    fn subtract(self, other: Self) -> (Self, bool) {
        let mut out = [0; 4];
        let mut borrow = false;
        for (i, word) in out.iter_mut().enumerate() {
            let (a, b1) = self.0[i].overflowing_sub(other.0[i]);
            let (b, b2) = a.overflowing_sub(u64::from(borrow));
            *word = b;
            borrow = b1 || b2;
        }
        (Self(out), borrow)
    }
}
const P: Uint = Uint([
    0xfffffffefffffc2f,
    0xffffffffffffffff,
    0xffffffffffffffff,
    0xffffffffffffffff,
]);
const N: Uint = Uint([
    0xbfd25e8cd0364141,
    0xbaaedce6af48a03b,
    0xfffffffffffffffe,
    0xffffffffffffffff,
]);
const HALF_N: Uint = Uint([
    0xdfe92f46681b20a0,
    0x5d576e7357a4501d,
    0xffffffffffffffff,
    0x7fffffffffffffff,
]);
const SQRT_EXP: Uint = Uint([
    0xffffffffbfffff0c,
    0xffffffffffffffff,
    0xffffffffffffffff,
    0x3fffffffffffffff,
]);
struct Modulus {
    modulus: Uint,
    r2: Uint,
    one: Uint,
    neg_inverse: u64,
}
const FIELD: Modulus = Modulus {
    modulus: P,
    r2: Uint([0x000007a2000e90a1, 1, 0, 0]),
    one: Uint([0x1000003d1, 0, 0, 0]),
    neg_inverse: 0xd838091dd2253531,
};
const SCALAR: Modulus = Modulus {
    modulus: N,
    r2: Uint([
        0x896cf21467d7d140,
        0x741496c20e7cf878,
        0xe697f5e45bcd07c6,
        0x9d671cd581c69bc5,
    ]),
    one: Uint([0x402da1732fc9bebf, 0x4551231950b75fc4, 1, 0]),
    neg_inverse: 0x4b0dff665588b13f,
};
impl Modulus {
    fn reduce_once(&self, a: Uint) -> Uint {
        if a.compare(self.modulus) != Ordering::Less {
            a.subtract(self.modulus).0
        } else {
            a
        }
    }
    fn add(&self, a: Uint, b: Uint) -> Uint {
        let mut out = [0; 4];
        let mut carry = 0u128;
        for (i, word) in out.iter_mut().enumerate() {
            let sum = u128::from(a.0[i]) + u128::from(b.0[i]) + carry;
            *word = sum as u64;
            carry = sum >> 64;
        }
        let value = Uint(out);
        if carry != 0 || value.compare(self.modulus) != Ordering::Less {
            value.subtract(self.modulus).0
        } else {
            value
        }
    }
    fn sub(&self, a: Uint, b: Uint) -> Uint {
        let (difference, borrow) = a.subtract(b);
        if borrow {
            let mut out = [0; 4];
            let mut carry = 0u128;
            for (i, word) in out.iter_mut().enumerate() {
                let sum = u128::from(difference.0[i]) + u128::from(self.modulus.0[i]) + carry;
                *word = sum as u64;
                carry = sum >> 64;
            }
            Uint(out)
        } else {
            difference
        }
    }
    /// REDC(a*b), R=2^256, a,b<m. Each inner accumulation is at most
    /// (2^64-1)^2+2*(2^64-1)=2^128-1. Nine words retain every carry.
    fn mul(&self, a: Uint, b: Uint) -> Uint {
        let mut t = [0u64; 9];
        for i in 0..4 {
            let mut carry = 0u128;
            for j in 0..4 {
                let product =
                    u128::from(a.0[i]) * u128::from(b.0[j]) + u128::from(t[i + j]) + carry;
                t[i + j] = product as u64;
                carry = product >> 64;
            }
            for word in &mut t[i + 4..] {
                let sum = u128::from(*word) + carry;
                *word = sum as u64;
                carry = sum >> 64;
            }
            debug_assert_eq!(carry, 0);
        }
        for i in 0..4 {
            let q = t[i].wrapping_mul(self.neg_inverse);
            let mut carry = 0u128;
            for j in 0..4 {
                let product =
                    u128::from(q) * u128::from(self.modulus.0[j]) + u128::from(t[i + j]) + carry;
                t[i + j] = product as u64;
                carry = product >> 64;
            }
            for word in &mut t[i + 4..] {
                let sum = u128::from(*word) + carry;
                *word = sum as u64;
                carry = sum >> 64;
            }
            debug_assert_eq!(carry, 0);
            debug_assert_eq!(t[i], 0);
        }
        // a*b<m^2 implies REDC(a*b)<2m, so at most one subtraction.
        debug_assert!(t[8] <= 1);
        let value = Uint([t[4], t[5], t[6], t[7]]);
        if t[8] != 0 || value.compare(self.modulus) != Ordering::Less {
            value.subtract(self.modulus).0
        } else {
            value
        }
    }
    fn encode(&self, a: Uint) -> Uint {
        self.mul(self.reduce_once(a), self.r2)
    }
    fn decode(&self, a: Uint) -> Uint {
        self.mul(a, Uint::ONE)
    }
    fn pow(&self, a: Uint, exponent: Uint) -> Uint {
        let mut out = self.one;
        for bit in (0..256).rev() {
            out = self.mul(out, out);
            if exponent.bit(bit) {
                out = self.mul(out, a);
            }
        }
        out
    }
    fn inverse(&self, a: Uint) -> Option<Uint> {
        if a == Uint::ZERO {
            None
        } else {
            Some(self.pow(a, self.modulus.subtract(Uint([2, 0, 0, 0])).0))
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Field(Uint);
impl Field {
    const ZERO: Self = Self(Uint::ZERO);
    const ONE: Self = Self(FIELD.one);
    fn from_raw(a: Uint) -> Self {
        Self(FIELD.encode(a))
    }
    fn raw(self) -> Uint {
        FIELD.decode(self.0)
    }
    fn add(self, b: Self) -> Self {
        Self(FIELD.add(self.0, b.0))
    }
    fn sub(self, b: Self) -> Self {
        Self(FIELD.sub(self.0, b.0))
    }
    fn mul(self, b: Self) -> Self {
        Self(FIELD.mul(self.0, b.0))
    }
    fn square(self) -> Self {
        self.mul(self)
    }
    fn double(self) -> Self {
        self.add(self)
    }
    fn neg(self) -> Self {
        Self::ZERO.sub(self)
    }
    fn inverse(self) -> Option<Self> {
        FIELD.inverse(self.0).map(Self)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Point {
    x: Field,
    y: Field,
    z: Field,
}
impl Point {
    const INFINITY: Self = Self {
        x: Field::ZERO,
        y: Field::ONE,
        z: Field::ZERO,
    };
    fn affine(x: Field, y: Field) -> Self {
        Self {
            x,
            y,
            z: Field::ONE,
        }
    }
    fn generator() -> Self {
        Self::affine(
            Field::from_raw(Uint([
                0x59f2815b16f81798,
                0x029bfcdb2dce28d9,
                0x55a06295ce870b07,
                0x79be667ef9dcbbac,
            ])),
            Field::from_raw(Uint([
                0x9c47d08ffb10d4b8,
                0xfd17b448a6855419,
                0x5da4fbfc0e1108a8,
                0x483ada7726a3c465,
            ])),
        )
    }
    fn is_infinity(self) -> bool {
        self.z == Field::ZERO
    }
    fn double(self) -> Self {
        if self.is_infinity() || self.y == Field::ZERO {
            return Self::INFINITY;
        }
        let a = self.x.square();
        let b = self.y.square();
        let c = b.square();
        let d = self.x.add(b).square().sub(a).sub(c).double();
        let e = a.double().add(a);
        let f = e.square();
        let x = f.sub(d.double());
        let y = e.mul(d.sub(x)).sub(c.double().double().double());
        let z = self.y.mul(self.z).double();
        Self { x, y, z }
    }
    fn add(self, other: Self) -> Self {
        if self.is_infinity() {
            return other;
        }
        if other.is_infinity() {
            return self;
        }
        let z1z1 = self.z.square();
        let z2z2 = other.z.square();
        let u1 = self.x.mul(z2z2);
        let u2 = other.x.mul(z1z1);
        let s1 = self.y.mul(other.z).mul(z2z2);
        let s2 = other.y.mul(self.z).mul(z1z1);
        if u1 == u2 {
            return if s1 == s2 {
                self.double()
            } else {
                Self::INFINITY
            };
        }
        let h = u2.sub(u1);
        let i = h.double().square();
        let j = h.mul(i);
        let r = s2.sub(s1).double();
        let v = u1.mul(i);
        let x = r.square().sub(j).sub(v.double());
        let y = r.mul(v.sub(x)).sub(s1.mul(j).double());
        let z = self.z.add(other.z).square().sub(z1z1).sub(z2z2).mul(h);
        Self { x, y, z }
    }
    fn x_affine(self) -> Option<Uint> {
        let inverse = self.z.inverse()?;
        Some(self.x.mul(inverse.square()).raw())
    }
}
fn parse_key(key: &[u8]) -> Result<Point, SecpError> {
    let mut xb = [0; 32];
    let mut yb = [0; 32];
    let compressed = match (key.len(), key.first()) {
        (33, Some(2 | 3)) => true,
        (65, Some(4)) => false,
        _ => return Err(SecpError::InvalidPublicKey),
    };
    xb.copy_from_slice(&key[1..33]);
    let xr = Uint::from_be(&xb);
    if xr.compare(P) != Ordering::Less {
        return Err(SecpError::InvalidPublicKey);
    }
    let x = Field::from_raw(xr);
    let rhs = x.square().mul(x).add(Field::from_raw(Uint([7, 0, 0, 0])));
    let y = if compressed {
        let mut y = Field(FIELD.pow(rhs.0, SQRT_EXP));
        if y.square() != rhs {
            return Err(SecpError::InvalidPublicKey);
        }
        if y.raw().0[0] & 1 != u64::from(key[0] & 1) {
            y = y.neg();
        }
        if y.raw().0[0] & 1 != u64::from(key[0] & 1) {
            return Err(SecpError::InvalidPublicKey);
        }
        y
    } else {
        yb.copy_from_slice(&key[33..65]);
        let yr = Uint::from_be(&yb);
        if yr.compare(P) != Ordering::Less {
            return Err(SecpError::InvalidPublicKey);
        }
        let y = Field::from_raw(yr);
        if y.square() != rhs {
            return Err(SecpError::InvalidPublicKey);
        }
        y
    };
    // SEC2's secp256k1 has cofactor one and prime order n: every finite curve
    // point is in the required subgroup. Infinity has no accepted encoding.
    Ok(Point::affine(x, y))
}

/// Strict SEC1 compressed/uncompressed parsing and canonical compressed output.
/// Hybrid, x-only, infinity and noncanonical field coordinates are rejected.
pub fn canonical_compressed_public_key(public_key: &[u8]) -> Result<[u8; 33], SecpError> {
    let point = parse_key(public_key)?;
    let mut output = [0; 33];
    output[0] = 2 | (point.y.raw().0[0] as u8 & 1);
    output[1..].copy_from_slice(&point.x.raw().to_be());
    Ok(output)
}
/// Add `tweak * G` to a public SEC1 point, returning compressed SEC1 output.
/// The tweak is a public BIP32 derivation value, not secret key material. This
/// reuses the variable-time public-input group arithmetic used by verification.
/// Zero is valid (the point is unchanged); a tweak >= the group order is an
/// arithmetic error. `None` denotes the point at infinity.
pub fn public_key_tweak_add(
    public_key: &[u8],
    tweak: &[u8; 32],
) -> Result<Option<[u8; 33]>, SecpError> {
    let parent = parse_key(public_key)?;
    let scalar = Uint::from_be(tweak);
    if scalar.compare(N) != Ordering::Less {
        return Err(SecpError::Arithmetic);
    }
    let generator = Point::generator();
    let mut offset = Point::INFINITY;
    for bit in (0..256).rev() {
        offset = offset.double();
        if scalar.bit(bit) {
            offset = offset.add(generator);
        }
    }
    let result = parent.add(offset);
    if result.is_infinity() {
        return Ok(None);
    }
    let inverse = result.z.inverse().ok_or(SecpError::Arithmetic)?;
    let mut output = [0; 33];
    output[0] = 2 | (result.y.mul(inverse.square().mul(inverse)).raw().0[0] as u8 & 1);
    output[1..].copy_from_slice(&result.x.mul(inverse.square()).raw().to_be());
    Ok(Some(output))
}
/// ECDSA over an already-computed 32-byte digest. Like tiny-secp256k1's
/// default verify, mathematically valid high-S signatures are accepted.
/// Noncanonical or zero signature scalars are explicit parse errors.
pub fn verify_ecdsa_digest(
    digest: &[u8; 32],
    public_key: &[u8],
    compact_signature: &[u8; 64],
) -> Result<bool, SecpError> {
    verify_inner(digest, public_key, compact_signature, false)
}
/// The same operation with S<=floor(n/2). High R is not restricted.
pub fn verify_ecdsa_digest_strict(
    digest: &[u8; 32],
    public_key: &[u8],
    compact_signature: &[u8; 64],
) -> Result<bool, SecpError> {
    verify_inner(digest, public_key, compact_signature, true)
}
fn verify_inner(
    digest: &[u8; 32],
    key: &[u8],
    signature: &[u8; 64],
    low_s: bool,
) -> Result<bool, SecpError> {
    let q = parse_key(key)?;
    let mut rb = [0; 32];
    let mut sb = [0; 32];
    rb.copy_from_slice(&signature[..32]);
    sb.copy_from_slice(&signature[32..]);
    let r = Uint::from_be(&rb);
    let s = Uint::from_be(&sb);
    if r == Uint::ZERO
        || s == Uint::ZERO
        || r.compare(N) != Ordering::Less
        || s.compare(N) != Ordering::Less
    {
        return Err(SecpError::InvalidSignature);
    }
    if low_s && s.compare(HALF_N) == Ordering::Greater {
        return Ok(false);
    }
    let inverse = SCALAR
        .inverse(SCALAR.encode(s))
        .ok_or(SecpError::Arithmetic)?;
    let u1 = SCALAR.decode(SCALAR.mul(SCALAR.encode(Uint::from_be(digest)), inverse));
    let u2 = SCALAR.decode(SCALAR.mul(SCALAR.encode(r), inverse));
    let g = Point::generator();
    let sum = g.add(q);
    let mut result = Point::INFINITY;
    // Joint double-and-add shares doublings and uses only fixed-sized stack
    // values. Branches depend exclusively on public verification inputs.
    for bit in (0..256).rev() {
        result = result.double();
        result = match (u1.bit(bit), u2.bit(bit)) {
            (true, true) => result.add(sum),
            (true, false) => result.add(g),
            (false, true) => result.add(q),
            (false, false) => result,
        };
    }
    let Some(x) = result.x_affine() else {
        return Ok(false);
    };
    Ok(SCALAR.reduce_once(x) == r)
}

// ---------------------------------------------------------------------------
// Internal PQSB-Legacy algebraic & RFC 6979 helpers (crate-private)
// ---------------------------------------------------------------------------

/// `r = X(((n + 1) / 2) * G)` — 21-byte DER x-coordinate for PQSB distance predicates.
pub(crate) const PQSB_FIXED_R_BE: [u8; 32] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3b, 0x78, 0xce, 0x56, 0x3f,
    0x89, 0xa0, 0xed, 0x94, 0x14, 0xf5, 0xaa, 0x28, 0xad, 0x0d, 0x96, 0xd6, 0x79, 0x5f, 0x9c, 0x63,
];

/// `k = (n + 1) / 2` (inverse of 2 mod n).
const PQSB_K_HALF_PLUS_ONE: Uint = Uint([
    0xdfe92f46681b20a1,
    0x5d576e7357a4501d,
    0xffffffffffffffff,
    0x7fffffffffffffff,
]);

impl Point {
    fn mul_scalar(self, scalar: Uint) -> Self {
        let mut out = Self::INFINITY;
        for bit in (0..256).rev() {
            out = out.double();
            if scalar.bit(bit) {
                out = out.add(self);
            }
        }
        out
    }

    fn compress(self) -> Option<[u8; 33]> {
        if self.is_infinity() {
            return None;
        }
        let inv_z = self.z.inverse()?;
        let z2 = inv_z.square();
        let z3 = z2.mul(inv_z);
        let x = self.x.mul(z2).raw();
        let y = self.y.mul(z3).raw();
        let mut out = [0u8; 33];
        out[0] = 2 | (y.0[0] as u8 & 1);
        out[1..].copy_from_slice(&x.to_be());
        Some(out)
    }
}

pub(crate) fn der_encode_uint_be(val_be: &[u8; 32]) -> Vec<u8> {
    let first = val_be.iter().position(|&b| b != 0).unwrap_or(31);
    let slice = &val_be[first..];
    if slice[0] & 0x80 != 0 {
        let mut out = Vec::with_capacity(slice.len() + 1);
        out.push(0x00);
        out.extend_from_slice(slice);
        out
    } else {
        slice.to_vec()
    }
}

pub(crate) fn encode_der_signature(r_be: &[u8; 32], s_be: &[u8; 32], hashtype: u8) -> Vec<u8> {
    let rb = der_encode_uint_be(r_be);
    let sb = der_encode_uint_be(s_be);
    let body_len = 2 + rb.len() + 2 + sb.len();
    let mut out = Vec::with_capacity(2 + body_len + 1);
    out.push(0x30);
    out.push(body_len as u8);
    out.push(0x02);
    out.push(rb.len() as u8);
    out.extend_from_slice(&rb);
    out.push(0x02);
    out.push(sb.len() as u8);
    out.extend_from_slice(&sb);
    out.push(hashtype);
    out
}

pub(crate) fn scalar_mul_g_compressed(scalar_be: &[u8; 32]) -> Result<[u8; 33], SecpError> {
    let k = Uint::from_be(scalar_be);
    if k == Uint::ZERO || k.compare(N) != Ordering::Less {
        return Err(SecpError::Arithmetic);
    }
    Point::generator()
        .mul_scalar(k)
        .compress()
        .ok_or(SecpError::Arithmetic)
}

/// Computes `d = 2 * (z0 - z1) mod n` for 32-byte big-endian digests.
pub(crate) fn pqsb_double_diff_be(z0_be: &[u8; 32], z1_be: &[u8; 32]) -> [u8; 32] {
    let z0 = SCALAR.reduce_once(Uint::from_be(z0_be));
    let z1 = SCALAR.reduce_once(Uint::from_be(z1_be));
    let diff = SCALAR.sub(z0, z1);
    SCALAR.add(diff, diff).to_be()
}

/// Exact DER length bounds `(a, L)` for `T = (PQSB_FIXED_R, u)` of `d_len` bytes.
pub(crate) fn pqsb_length_bounds(d_len: usize) -> Option<([u8; 32], [u8; 32])> {
    if !(30..=60).contains(&d_len) {
        return None;
    }
    let b = d_len - 28; // DER integer bytes of u (2..=32)
    let lo_bit = 8 * b - 9; // a = 1 << (8*b - 9)
    let hi_bit = 8 * b - 1; // L = (1 << (8*b - 1)) - 1
    let mut a = [0u64; 4];
    a[lo_bit / 64] = 1u64 << (lo_bit % 64);
    let mut l = [0u64; 4];
    for bit in 0..hi_bit {
        l[bit / 64] |= 1u64 << (bit % 64);
    }
    Some((Uint(a).to_be(), Uint(l).to_be()))
}

/// Returns `Some(1)` or `Some(-1)` if opening `(r, s)` produces `T` of exact
/// DER+SIGHASH_ALL length `d_len` for `(z0, z1)`.
pub(crate) fn pqsb_distance_sign(
    z0_be: &[u8; 32],
    z1_be: &[u8; 32],
    s_be: &[u8; 32],
    d_len: usize,
) -> Option<i8> {
    let (a_be, l_be) = pqsb_length_bounds(d_len)?;
    let a = Uint::from_be(&a_be);
    let l = Uint::from_be(&l_be);
    let d = Uint::from_be(&pqsb_double_diff_be(z0_be, z1_be));
    let s = SCALAR.reduce_once(Uint::from_be(s_be));
    for sign in [1i8, -1i8] {
        let t = if sign > 0 {
            SCALAR.add(d, s)
        } else {
            SCALAR.sub(d, s)
        };
        let neg_t = SCALAR.sub(Uint::ZERO, t);
        let u = if t.compare(neg_t) != Ordering::Greater {
            t
        } else {
            neg_t
        };
        if u.compare(a) != Ordering::Less && u.compare(l) != Ordering::Greater {
            return Some(sign);
        }
    }
    None
}

pub(crate) type PqsbDistanceItems = (Vec<u8>, [u8; 33], [u8; 33]);

/// Computes `(T, A, B)` for an opening `(r, s)` that passes with `sign` (`1` or `-1`).
/// Returns `Ok(None)` in the negligible zero-key case (`a == 0 || b == 0`).
pub(crate) fn pqsb_distance_items(
    z0_be: &[u8; 32],
    z1_be: &[u8; 32],
    s_be: &[u8; 32],
    sign: i8,
) -> Result<Option<PqsbDistanceItems>, SecpError> {
    if sign != 1 && sign != -1 {
        return Err(SecpError::Arithmetic);
    }
    let z0 = SCALAR.reduce_once(Uint::from_be(z0_be));
    let z1 = SCALAR.reduce_once(Uint::from_be(z1_be));
    let s = SCALAR.reduce_once(Uint::from_be(s_be));
    let diff = SCALAR.sub(z0, z1);
    let d = SCALAR.add(diff, diff);
    let t = if sign > 0 {
        SCALAR.add(d, s)
    } else {
        SCALAR.sub(d, s)
    };
    let neg_t = SCALAR.sub(Uint::ZERO, t);
    let u = if t.compare(neg_t) != Ordering::Greater {
        t
    } else {
        neg_t
    };

    let s_signed = if sign > 0 { s } else { SCALAR.sub(Uint::ZERO, s) };
    let c = SCALAR.decode(SCALAR.mul(
        SCALAR.encode(s_signed),
        SCALAR.encode(PQSB_K_HALF_PLUS_ONE),
    ));
    let r_inv = SCALAR
        .inverse(SCALAR.encode(Uint::from_be(&PQSB_FIXED_R_BE)))
        .ok_or(SecpError::Arithmetic)?;

    let a_sc = SCALAR.decode(SCALAR.mul(SCALAR.encode(SCALAR.sub(c, z1)), r_inv));
    let neg_c = SCALAR.sub(Uint::ZERO, c);
    let b_sc = SCALAR.decode(SCALAR.mul(SCALAR.encode(SCALAR.sub(neg_c, z0)), r_inv));
    if a_sc == Uint::ZERO || b_sc == Uint::ZERO {
        return Ok(None);
    }
    let g = Point::generator();
    let pub_a = g.mul_scalar(a_sc).compress().ok_or(SecpError::Arithmetic)?;
    let pub_b = g.mul_scalar(b_sc).compress().ok_or(SecpError::Arithmetic)?;
    let sig_t = encode_der_signature(&PQSB_FIXED_R_BE, &u.to_be(), 0x01);
    Ok(Some((sig_t, pub_a, pub_b)))
}

/// Recovers the compressed public key `Q` under which the 9-byte dummy signature
/// `(r_u8, s_u8, SIGHASH_ALL)` verifies against `digest_be`:
/// `Q = r^{-1} * (s * lift_x(r, even) - z * G)`.
pub(crate) fn pqsb_recover_dummy_pubkey(
    r_u8: u8,
    s_u8: u8,
    digest_be: &[u8; 32],
) -> Result<[u8; 33], SecpError> {
    if r_u8 == 0 || s_u8 == 0 {
        return Err(SecpError::InvalidSignature);
    }
    let mut key_even = [0u8; 33];
    key_even[0] = 0x02;
    key_even[32] = r_u8;
    let pt_r = parse_key(&key_even)?;
    let z = SCALAR.reduce_once(Uint::from_be(digest_be));
    let s_sc = Uint([u64::from(s_u8), 0, 0, 0]);
    let r_sc = Uint([u64::from(r_u8), 0, 0, 0]);
    let r_inv = SCALAR
        .inverse(SCALAR.encode(r_sc))
        .ok_or(SecpError::Arithmetic)?;
    let r_inv_raw = SCALAR.decode(r_inv);

    let sr = pt_r.mul_scalar(s_sc);
    let zg = Point::generator().mul_scalar(z);
    let neg_zg = if zg.is_infinity() {
        Point::INFINITY
    } else {
        Point {
            x: zg.x,
            y: zg.y.neg(),
            z: zg.z,
        }
    };
    let q = sr.add(neg_zg).mul_scalar(r_inv_raw);
    q.compress().ok_or(SecpError::Arithmetic)
}

/// Deterministic RFC 6979 low-S ECDSA signature (strict DER + `SIGHASH_ALL`).
pub(crate) fn sign_ecdsa_rfc6979_low_s(
    privkey_be: &[u8; 32],
    digest_be: &[u8; 32],
) -> Result<Vec<u8>, SecpError> {
    use crate::aes_gcm::{hmac_sha256, zeroize_bytes};
    let x = Uint::from_be(privkey_be);
    if x == Uint::ZERO || x.compare(N) != Ordering::Less {
        return Err(SecpError::Arithmetic);
    }
    let z = SCALAR.reduce_once(Uint::from_be(digest_be));
    let z_bytes = z.to_be();

    let mut v = [0x01u8; 32];
    let mut k = [0x00u8; 32];
    let mut msg = Vec::with_capacity(97);
    msg.extend_from_slice(&v);
    msg.push(0x00);
    msg.extend_from_slice(privkey_be);
    msg.extend_from_slice(&z_bytes);
    k = hmac_sha256(&k, &msg);
    v = hmac_sha256(&k, &v);
    msg[32] = 0x01;
    k = hmac_sha256(&k, &msg);
    v = hmac_sha256(&k, &v);
    zeroize_bytes(&mut msg);

    let g = Point::generator();
    loop {
        v = hmac_sha256(&k, &v);
        let cand = Uint::from_be(&v);
        if cand != Uint::ZERO && cand.compare(N) == Ordering::Less {
            if let Some(rx) = g.mul_scalar(cand).x_affine() {
                let r = SCALAR.reduce_once(rx);
                if r != Uint::ZERO {
                    if let Some(k_inv) = SCALAR.inverse(SCALAR.encode(cand)) {
                        let rx_mod = SCALAR.decode(SCALAR.mul(SCALAR.encode(r), SCALAR.encode(x)));
                        let num = SCALAR.add(z, rx_mod);
                        let mut s = SCALAR.decode(SCALAR.mul(k_inv, SCALAR.encode(num)));
                        if s != Uint::ZERO {
                            if s.compare(HALF_N) == Ordering::Greater {
                                s = SCALAR.sub(Uint::ZERO, s);
                            }
                            zeroize_bytes(&mut k);
                            zeroize_bytes(&mut v);
                            return Ok(encode_der_signature(&r.to_be(), &s.to_be(), 0x01));
                        }
                    }
                }
            }
        }
        let mut retry = [0u8; 33];
        retry[..32].copy_from_slice(&v);
        retry[32] = 0x00;
        k = hmac_sha256(&k, &retry);
        v = hmac_sha256(&k, &v);
    }
}

/// Scalar arithmetic helper for PQSB-Legacy sorted table construction (`e * s mod n`).
pub(crate) fn scalar_neg_mod_n(s_be: &[u8; 32]) -> [u8; 32] {
    let s = SCALAR.reduce_once(Uint::from_be(s_be));
    SCALAR.sub(Uint::ZERO, s).to_be()
}

pub(crate) fn scalar_sub_mod_n(a_be: &[u8; 32], b_be: &[u8; 32]) -> [u8; 32] {
    let a = SCALAR.reduce_once(Uint::from_be(a_be));
    let b = SCALAR.reduce_once(Uint::from_be(b_be));
    SCALAR.sub(a, b).to_be()
}

pub(crate) const SECP256K1_N_BE: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
    0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36, 0x41, 0x41,
];

pub(crate) const SECP256K1_HALF_N_BE: [u8; 32] = [
    0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0x5d, 0x57, 0x6e, 0x73, 0x57, 0xa4, 0x50, 0x1d, 0xdf, 0xe9, 0x2f, 0x46, 0x68, 0x1b, 0x20, 0xa0,
];

#[cfg(test)]
mod arithmetic_tests {
    use super::*;
    fn parse(raw: &str) -> Uint {
        let mut bytes = [0; 32];
        for (i, pair) in raw.as_bytes().chunks_exact(2).enumerate() {
            bytes[i] = u8::from_str_radix(core::str::from_utf8(pair).unwrap(), 16).unwrap();
        }
        Uint::from_be(&bytes)
    }
    #[test]
    fn independent_bigint_modular_corpus() {
        let mut count = 0;
        for line in include_str!("../fixtures/secp256k1_vectors.tsv")
            .lines()
            .filter(|line| line.starts_with("M\t"))
        {
            let f: Vec<_> = line.split('\t').collect();
            let modulus = if f[2] == "p" { &FIELD } else { &SCALAR };
            let a = parse(f[3]);
            let b = parse(f[4]);
            let am = modulus.encode(a);
            let bm = modulus.encode(b);
            assert_eq!(modulus.decode(am), a, "{} encoding", f[1]);
            assert_eq!(
                modulus.decode(modulus.add(am, bm)),
                parse(f[5]),
                "{} add",
                f[1]
            );
            assert_eq!(
                modulus.decode(modulus.sub(am, bm)),
                parse(f[6]),
                "{} sub",
                f[1]
            );
            assert_eq!(
                modulus.decode(modulus.mul(am, bm)),
                parse(f[7]),
                "{} mul",
                f[1]
            );
            if f[8] != "-" {
                assert_eq!(
                    modulus.decode(modulus.inverse(am).unwrap()),
                    parse(f[8]),
                    "{} inv",
                    f[1]
                );
            }
            count += 1;
        }
        assert_eq!(count, 1090);
    }
    #[test]
    fn group_exceptional_cases() {
        let g = Point::generator();
        let negative = Point {
            x: g.x,
            y: g.y.neg(),
            z: g.z,
        };
        assert!(g.add(negative).is_infinity());
        assert_eq!(g.add(Point::INFINITY), g);
        assert_eq!(Point::INFINITY.add(g), g);
        assert_eq!(g.add(g), g.double());
        assert!(Point::INFINITY.double().is_infinity());
        let mut n_g = Point::INFINITY;
        for bit in (0..256).rev() {
            n_g = n_g.double();
            if N.bit(bit) {
                n_g = n_g.add(g);
            }
        }
        assert!(n_g.is_infinity());
        // Projectively equivalent inputs trigger the equal-point branch.
        let z = Field::from_raw(Uint([17, 0, 0, 0]));
        let alternate = Point {
            x: g.x.mul(z.square()),
            y: g.y.mul(z.square().mul(z)),
            z,
        };
        assert_eq!(alternate.x_affine(), g.x_affine());
        assert_eq!(alternate.add(g).x_affine(), g.double().x_affine());
    }
}
