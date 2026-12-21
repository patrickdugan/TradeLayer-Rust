//! Standalone 3-way A/B/C balanced KoalaBear R1CS builder and Boolean/SHA-256 gadgets
//! targeting `spartan_whir::R1csShape<F>` directly with zero modifications to upstream `shz-whir`.
use p3_field::{Field, PrimeCharacteristicRing};
use spartan_whir::{R1csShape, R1csWitness, SparseMatEntry, SparseMatrix, engine::F};

pub const CONST_COL: usize = usize::MAX;
pub type Term = (usize, F);
pub type Word32 = [Bit; 32];
pub type Word64 = [Bit; 64];
pub type Byte = [Bit; 8];

#[derive(Clone, Copy, Debug)]
pub struct Bit {
    pub wire: Option<usize>,
    pub value: bool,
}

impl Bit {
    pub fn constant(value: bool) -> Self {
        Self { wire: None, value }
    }

    pub fn term(self, coefficient: F) -> Option<Term> {
        match self.wire {
            Some(wire) => Some((wire, coefficient)),
            None if self.value => Some((CONST_COL, coefficient)),
            None => None,
        }
    }
}

pub fn terms(bits: &[(Bit, F)]) -> Vec<Term> {
    bits.iter()
        .filter_map(|&(bit, coeff)| bit.term(coeff))
        .collect()
}

pub fn byte_values(bytes: &[Byte]) -> Vec<u8> {
    bytes
        .iter()
        .map(|bits| {
            bits.iter()
                .enumerate()
                .map(|(i, b)| (b.value as u8) << i)
                .sum()
        })
        .collect()
}

pub fn le_bits(bytes: &[Byte]) -> Vec<Bit> {
    bytes.iter().flatten().copied().collect()
}

pub fn reverse_bytes(x: &[Byte]) -> Vec<Byte> {
    x.iter().rev().copied().collect()
}

pub struct R1csBuilder {
    pub witness: Vec<F>,
    pub public: Vec<F>,
    pub a: Vec<SparseMatEntry<F>>,
    pub b: Vec<SparseMatEntry<F>>,
    pub c: Vec<SparseMatEntry<F>>,
    pub constraints: usize,
}

impl Default for R1csBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl R1csBuilder {
    pub fn new() -> Self {
        Self {
            witness: Vec::new(),
            public: Vec::new(),
            a: Vec::new(),
            b: Vec::new(),
            c: Vec::new(),
            constraints: 0,
        }
    }

    #[allow(dead_code)]
    pub fn num_constraints(&self) -> usize {
        self.constraints
    }

    pub fn alloc_wire(&mut self, value: F) -> usize {
        let idx = self.witness.len();
        self.witness.push(value);
        idx
    }

    pub fn constrain(&mut self, mut a: Vec<Term>, mut b: Vec<Term>, c: Vec<Term>) {
        // 3-way A/B/C NNZ balancing to minimize SPARK `value_domain_size` and prover RSS.
        if !a.is_empty() && !b.is_empty() {
            let a_bigger = a.len() > b.len();
            let b_bigger = b.len() > a.len();
            if (a_bigger && self.a.len() > self.b.len())
                || (b_bigger && self.b.len() > self.a.len())
            {
                std::mem::swap(&mut a, &mut b);
            }
        }
        let row = self.constraints;
        for (dst, src) in [(&mut self.a, a), (&mut self.b, b), (&mut self.c, c)] {
            dst.extend(
                src.into_iter()
                    .filter(|(_, val)| *val != F::ZERO)
                    .map(|(col, val)| SparseMatEntry { row, col, val }),
            );
        }
        self.constraints += 1;
    }

    pub fn linear_zero(&mut self, expr: Vec<Term>) {
        let (na, nb, nc) = (self.a.len(), self.b.len(), self.c.len());
        if nc <= na && nc <= nb {
            self.constrain(vec![], vec![], expr);
        } else if na <= nb {
            self.constrain(expr, vec![(CONST_COL, F::ONE)], vec![]);
        } else {
            self.constrain(vec![(CONST_COL, F::ONE)], expr, vec![]);
        }
    }

    pub fn allocate_bit(&mut self, value: bool, constrain_bool: bool) -> Bit {
        let wire = self.alloc_wire(if value { F::ONE } else { F::ZERO });
        if constrain_bool {
            self.constrain(
                vec![(wire, F::ONE)],
                vec![(wire, F::ONE), (CONST_COL, -F::ONE)],
                vec![],
            );
        }
        Bit {
            wire: Some(wire),
            value,
        }
    }

    pub fn input_bytes(&mut self, bytes: &[u8]) -> Vec<Byte> {
        bytes
            .iter()
            .map(|byte| std::array::from_fn(|bit| self.allocate_bit(byte & (1 << bit) != 0, true)))
            .collect()
    }

    pub fn constant_bytes(bytes: &[u8]) -> Vec<Byte> {
        bytes
            .iter()
            .map(|byte| std::array::from_fn(|bit| Bit::constant(byte & (1 << bit) != 0)))
            .collect()
    }

    pub fn bind_public_bytes(&mut self, bytes: &[Byte], expected: &[u8]) {
        assert_eq!(bytes.len(), expected.len());
        for (byte, expected_val) in bytes.iter().zip(expected) {
            let public_index = self.public.len();
            self.public.push(F::from_u8(*expected_val));
            let mut expression = terms(
                &byte
                    .iter()
                    .enumerate()
                    .map(|(i, bit)| (*bit, F::from_u32(1 << i)))
                    .collect::<Vec<_>>(),
            );
            expression.push((CONST_COL - 1 - public_index, -F::ONE));
            self.linear_zero(expression);
        }
    }

    pub fn equal(&mut self, a: Bit, b: Bit) {
        if a.wire.is_none() && b.wire.is_none() {
            if a.value == b.value {
                return;
            }
            // Deliberately unsatisfiable constraint when two unequal constants are asserted equal.
            self.linear_zero(vec![(CONST_COL, F::ONE)]);
            return;
        }
        self.linear_zero(terms(&[(a, F::ONE), (b, -F::ONE)]));
    }

    pub fn bind_equal_bits(&mut self, a: &[Bit], b: &[Bit]) {
        assert_eq!(a.len(), b.len());
        for (&x, &y) in a.iter().zip(b) {
            self.equal(x, y);
        }
    }

    pub fn eq_bytes(&mut self, a: &[Byte], b: &[Byte]) {
        assert_eq!(a.len(), b.len());
        self.bind_equal_bits(&le_bits(a), &le_bits(b));
    }

    pub fn constant_equal(&mut self, actual: &[Byte], expected: &[u8]) {
        assert_eq!(actual.len(), expected.len());
        let exp = Self::constant_bytes(expected);
        self.eq_bytes(actual, &exp);
    }

    pub fn conditional_eq_bytes(&mut self, cond: Bit, a: &[Byte], b: &[Byte]) {
        assert_eq!(a.len(), b.len());
        // Pack into 24-bit limbs (< 2^24 < P_KOALA) and enforce cond * (a_k - b_k) == 0.
        let a_bits = le_bits(a);
        let b_bits = le_bits(b);
        for (ac, bc) in a_bits.chunks(24).zip(b_bits.chunks(24)) {
            let mut diff = Vec::with_capacity(48);
            for (i, (&ab, &bb)) in ac.iter().zip(bc).enumerate() {
                let c = F::from_u32(1u32 << i);
                if let Some(t) = ab.term(c) {
                    diff.push(t);
                }
                if let Some(t) = bb.term(-c) {
                    diff.push(t);
                }
            }
            if !diff.is_empty() {
                self.constrain(terms(&[(cond, F::ONE)]), diff, vec![]);
            }
        }
    }

    pub fn conditional_assert_true(&mut self, cond: Bit, pred: Bit) {
        // cond * (1 - pred) == 0
        self.constrain(
            terms(&[(cond, F::ONE)]),
            terms(&[(Bit::constant(true), F::ONE), (pred, -F::ONE)]),
            vec![],
        );
    }

    pub fn xor(&mut self, a: Bit, b: Bit) -> Bit {
        if a.wire.is_none() && !a.value {
            return b;
        }
        if b.wire.is_none() && !b.value {
            return a;
        }
        if a.wire.is_none() && b.wire.is_none() {
            return Bit::constant(a.value ^ b.value);
        }
        let out = self.allocate_bit(a.value ^ b.value, false);
        self.constrain(
            terms(&[(a, F::TWO)]),
            terms(&[(b, F::ONE)]),
            terms(&[(a, F::ONE), (b, F::ONE), (out, -F::ONE)]),
        );
        out
    }

    pub fn bit_not(&mut self, a: Bit) -> Bit {
        self.xor(a, Bit::constant(true))
    }

    pub fn bit_and(&mut self, a: Bit, b: Bit) -> Bit {
        if a.wire.is_none() {
            return if a.value { b } else { Bit::constant(false) };
        }
        if b.wire.is_none() {
            return if b.value { a } else { Bit::constant(false) };
        }
        let out = self.allocate_bit(a.value & b.value, false);
        self.constrain(
            terms(&[(a, F::ONE)]),
            terms(&[(b, F::ONE)]),
            terms(&[(out, F::ONE)]),
        );
        out
    }

    pub fn bit_or(&mut self, a: Bit, b: Bit) -> Bit {
        if a.wire.is_none() {
            return if a.value { Bit::constant(true) } else { b };
        }
        if b.wire.is_none() {
            return if b.value { Bit::constant(true) } else { a };
        }
        let out = self.allocate_bit(a.value | b.value, false);
        // a * b == a + b - out
        self.constrain(
            terms(&[(a, F::ONE)]),
            terms(&[(b, F::ONE)]),
            terms(&[(a, F::ONE), (b, F::ONE), (out, -F::ONE)]),
        );
        out
    }

    pub fn choose(&mut self, sel: Bit, when_true: Bit, when_false: Bit) -> Bit {
        if sel.wire.is_none() {
            return if sel.value { when_true } else { when_false };
        }
        let out = self.allocate_bit(
            if sel.value {
                when_true.value
            } else {
                when_false.value
            },
            false,
        );
        self.constrain(
            terms(&[(sel, F::ONE)]),
            terms(&[(when_true, F::ONE), (when_false, -F::ONE)]),
            terms(&[(out, F::ONE), (when_false, -F::ONE)]),
        );
        out
    }

    pub fn majority(&mut self, a: Bit, b: Bit, c: Bit) -> Bit {
        let ab_xor = self.xor(a, b);
        let out = self.allocate_bit(
            (a.value & b.value) | (a.value & c.value) | (b.value & c.value),
            false,
        );
        let half = F::TWO.inverse();
        self.constrain(
            terms(&[(c, F::ONE)]),
            terms(&[(ab_xor, F::ONE)]),
            terms(&[(out, F::ONE), (a, -half), (b, -half), (ab_xor, half)]),
        );
        out
    }

    pub fn select_bytes(&mut self, sel: Bit, when_true: &[Byte], when_false: &[Byte]) -> Vec<Byte> {
        assert_eq!(when_true.len(), when_false.len());
        when_true
            .iter()
            .zip(when_false)
            .map(|(a, d)| std::array::from_fn(|i| self.choose(sel, a[i], d[i])))
            .collect()
    }

    /// Returns a boolean `Bit` equal to `1` iff `expr == 0` over KoalaBear.
    pub fn is_zero_expr(&mut self, expr: Vec<Term>, val: F) -> Bit {
        let is_z = val == F::ZERO;
        let out = self.allocate_bit(is_z, false);
        let inv_val = if is_z { F::ZERO } else { val.inverse() };
        let inv_w = self.alloc_wire(inv_val);
        // expr * inv == 1 - out
        self.constrain(
            expr.clone(),
            vec![(inv_w, F::ONE)],
            terms(&[(Bit::constant(true), F::ONE), (out, -F::ONE)]),
        );
        // expr * out == 0
        self.constrain(expr, terms(&[(out, F::ONE)]), vec![]);
        out
    }

    /// Returns a boolean `Bit` equal to `1` iff `x == y` (compact 24-bit packed comparison).
    pub fn bytes_eq_bit(&mut self, x: &[Byte], y: &[Byte]) -> Bit {
        assert_eq!(x.len(), y.len());
        let xb = le_bits(x);
        let yb = le_bits(y);
        let mut all_eq = Bit::constant(true);
        for (xc, yc) in xb.chunks(24).zip(yb.chunks(24)) {
            let mut diff_v: i64 = 0;
            let mut expr = Vec::with_capacity(48);
            for (i, (&a, &b)) in xc.iter().zip(yc).enumerate() {
                let c = F::from_u32(1u32 << i);
                if a.value {
                    diff_v += 1i64 << i;
                }
                if b.value {
                    diff_v -= 1i64 << i;
                }
                if let Some(t) = a.term(c) {
                    expr.push(t);
                }
                if let Some(t) = b.term(-c) {
                    expr.push(t);
                }
            }
            let fv = if diff_v >= 0 {
                F::from_u32(diff_v as u32)
            } else {
                -F::from_u32((-diff_v) as u32)
            };
            let chunk_eq = self.is_zero_expr(expr, fv);
            all_eq = self.bit_and(all_eq, chunk_eq);
        }
        all_eq
    }

    pub fn assert_bytes_neq(&mut self, x: &[Byte], y: &[Byte]) {
        let eq = self.bytes_eq_bit(x, y);
        self.equal(eq, Bit::constant(false));
    }

    /// Exact unsigned modular addition `sum(inputs) mod 2^width` (`2..=5` inputs, `width % 16 == 0`).
    pub fn add_mod(&mut self, inputs: &[Vec<Bit>]) -> Vec<Bit> {
        assert!((2..=5).contains(&inputs.len()));
        let width = inputs[0].len();
        assert!(width > 0 && width.is_multiple_of(16) && inputs.iter().all(|x| x.len() == width));
        let carry_width = (usize::BITS - (inputs.len() - 1).leading_zeros()) as usize;
        let mut carry: Vec<Bit> = Vec::new();
        let mut carry_value = 0u32;
        let mut output = Vec::with_capacity(width);
        for start in (0..width).step_by(16) {
            let mut sum = carry_value;
            let mut expression = Vec::new();
            for input in inputs {
                for bit in 0..16 {
                    if input[start + bit].value {
                        sum += 1 << bit;
                    }
                    if let Some(term) = input[start + bit].term(F::from_u32(1 << bit)) {
                        expression.push(term);
                    }
                }
            }
            for (bit, value) in carry.iter().enumerate() {
                if let Some(term) = value.term(F::from_u32(1 << bit)) {
                    expression.push(term);
                }
            }
            for bit in 0..16 {
                let out = self.allocate_bit(sum & (1 << bit) != 0, true);
                expression.push(out.term(-F::from_u32(1 << bit)).unwrap());
                output.push(out);
            }
            carry_value = sum >> 16;
            carry = (0..carry_width)
                .map(|bit| self.allocate_bit(carry_value & (1 << bit) != 0, true))
                .collect();
            for (bit, value) in carry.iter().enumerate() {
                expression.push(value.term(-F::from_u32(1 << (16 + bit))).unwrap());
            }
            self.linear_zero(expression);
        }
        output
    }

    /// Exact unsigned addition with carry-out constrained to `0` (`width % 16 == 0`).
    pub fn add_no_overflow(&mut self, a: &[Bit], b: &[Bit]) -> Vec<Bit> {
        let width = a.len();
        assert_eq!(width, b.len());
        assert!(width > 0 && width.is_multiple_of(16));
        let mut carry_bit = Bit::constant(false);
        let mut carry_val = 0u32;
        let mut out = Vec::with_capacity(width);
        for start in (0..width).step_by(16) {
            let mut sum = carry_val;
            let mut expr = Vec::new();
            for bit_i in 0..16 {
                if a[start + bit_i].value {
                    sum += 1 << bit_i;
                }
                if b[start + bit_i].value {
                    sum += 1 << bit_i;
                }
                if let Some(t) = a[start + bit_i].term(F::from_u32(1 << bit_i)) {
                    expr.push(t);
                }
                if let Some(t) = b[start + bit_i].term(F::from_u32(1 << bit_i)) {
                    expr.push(t);
                }
            }
            if let Some(t) = carry_bit.term(F::ONE) {
                expr.push(t);
            }
            for bit_i in 0..16 {
                let ob = self.allocate_bit((sum & (1 << bit_i)) != 0, true);
                expr.push(ob.term(-F::from_u32(1 << bit_i)).unwrap());
                out.push(ob);
            }
            carry_val = sum >> 16;
            if start + 16 < width {
                carry_bit = self.allocate_bit(carry_val != 0, true);
                expr.push(carry_bit.term(-F::from_u32(1 << 16)).unwrap());
            }
            self.linear_zero(expr);
        }
        out
    }

    pub fn add_u64_bytes(&mut self, a: &[Byte], b: &[Byte]) -> Vec<Byte> {
        assert_eq!(a.len(), 8);
        assert_eq!(b.len(), 8);
        self.add_no_overflow(&le_bits(a), &le_bits(b))
            .chunks_exact(8)
            .map(|c| c.try_into().unwrap())
            .collect()
    }

    /// Enforce `a > b` over exact `width`-bit unsigned LE integers (`width % 16 == 0`).
    pub fn assert_gt_wide(&mut self, a: &[Bit], b: &[Bit]) {
        let width = a.len();
        assert_eq!(width, b.len());
        assert!(width.is_multiple_of(16));
        let mut borrow = 1i64;
        let mut diff_bits = Vec::with_capacity(width);
        for i in 0..width {
            let sub = (a[i].value as i64) - (b[i].value as i64) - borrow;
            if sub < 0 {
                diff_bits.push(self.allocate_bit((sub + 2) != 0, true));
                borrow = 1;
            } else {
                diff_bits.push(self.allocate_bit(sub != 0, true));
                borrow = 0;
            }
        }
        let mut one_bits = vec![Bit::constant(false); width];
        one_bits[0] = Bit::constant(true);
        let b_plus_1 = self.add_no_overflow(b, &one_bits);
        let sum = self.add_no_overflow(&b_plus_1, &diff_bits);
        self.bind_equal_bits(&sum, a);
    }

    /// Enforce `a >= b` over exact `width`-bit unsigned LE integers (`width % 16 == 0`).
    pub fn assert_ge_wide(&mut self, a: &[Bit], b: &[Bit]) {
        let width = a.len();
        assert_eq!(width, b.len());
        assert!(width.is_multiple_of(16));
        let mut borrow = 0i64;
        let mut diff_bits = Vec::with_capacity(width);
        for i in 0..width {
            let sub = (a[i].value as i64) - (b[i].value as i64) - borrow;
            if sub < 0 {
                diff_bits.push(self.allocate_bit((sub + 2) != 0, true));
                borrow = 1;
            } else {
                diff_bits.push(self.allocate_bit(sub != 0, true));
                borrow = 0;
            }
        }
        let sum = self.add_no_overflow(b, &diff_bits);
        self.bind_equal_bits(&sum, a);
    }

    pub fn assert_gt_bytes_le(&mut self, a: &[Byte], b: &[Byte]) {
        assert_eq!(a.len(), b.len());
        let mut ab = le_bits(a);
        let mut bb = le_bits(b);
        if a.len() % 2 == 1 {
            ab.extend([Bit::constant(false); 8]);
            bb.extend([Bit::constant(false); 8]);
        }
        self.assert_gt_wide(&ab, &bb);
    }

    pub fn assert_ge_bytes_le(&mut self, a: &[Byte], b: &[Byte]) {
        assert_eq!(a.len(), b.len());
        let mut ab = le_bits(a);
        let mut bb = le_bits(b);
        if a.len() % 2 == 1 {
            ab.extend([Bit::constant(false); 8]);
            bb.extend([Bit::constant(false); 8]);
        }
        self.assert_ge_wide(&ab, &bb);
    }

    /// Exact unsigned `a < b` returning a constrained `Bit` for arbitrary byte-slice length (big-endian lexicographic).
    #[allow(dead_code)]
    pub fn bytes_lt_be_bit(&mut self, a: &[Byte], b: &[Byte]) -> Bit {
        assert_eq!(a.len(), b.len());
        let mut decided_lt = Bit::constant(false);
        let mut still_eq = Bit::constant(true);
        for (ab, bb) in a.iter().zip(b) {
            // Compare 8-bit unsigned integers MSB to LSB.
            for bit_idx in (0..8).rev() {
                let not_a = self.bit_not(ab[bit_idx]);
                let a_lt_b = self.bit_and(not_a, bb[bit_idx]);
                let add_lt = self.bit_and(still_eq, a_lt_b);
                decided_lt = self.bit_or(decided_lt, add_lt);
                let x = self.xor(ab[bit_idx], bb[bit_idx]);
                let bit_eq = self.bit_not(x);
                still_eq = self.bit_and(still_eq, bit_eq);
            }
        }
        decided_lt
    }

    /// Lowercase ASCII hex encoding (matches `TradeLayer-Rust` AccountId and `pqsbw1_` vault ID; 9 cons/nibble).
    pub fn lowercase_hex(&mut self, data: &[Byte]) -> Vec<Byte> {
        let mut result = Vec::with_capacity(data.len() * 2);
        for v in data {
            for nibble in [&v[4..8], &v[0..4]] {
                let (b0, b1, b2, b3) = (nibble[0], nibble[1], nibble[2], nibble[3]);
                let b1_or_b2 = self.bit_or(b2, b1);
                let h = self.bit_and(b3, b1_or_b2); // 1 iff nibble >= 10 ('a'..'f')
                let not_h = self.bit_not(h);
                let not_b0 = self.bit_not(b0);
                let out0 = self.choose(h, not_b0, b0);
                // For h==1 (n in 10..=15 -> n-9 in 1..=6): bit1 = !(b1 ^ b0), bit2 = b2 && (b1 || b0)
                let h1 = self.choose(b1, b0, not_b0);
                let out1 = self.choose(h, h1, b1);
                let b1_or_b0 = self.bit_or(b1, b0);
                let h2 = self.bit_and(b2, b1_or_b0);
                let out2 = self.choose(h, h2, b2);
                let out3 = self.bit_and(b3, not_h);
                result.push([
                    out0,
                    out1,
                    out2,
                    out3,
                    not_h,
                    Bit::constant(true),
                    h,
                    Bit::constant(false),
                ]);
            }
        }
        result
    }

    fn word32_sum(&mut self, inputs: &[Word32]) -> Word32 {
        self.add_mod(&inputs.iter().map(|x| x.to_vec()).collect::<Vec<_>>())
            .try_into()
            .unwrap()
    }

    fn sigma32(&mut self, a: Word32, x: usize, y: usize, z: usize, shift: bool) -> Word32 {
        std::array::from_fn(|i| {
            let first = self.xor(a[(i + x) % 32], a[(i + y) % 32]);
            let last = if shift && i + z >= 32 {
                Bit::constant(false)
            } else {
                a[(i + z) % 32]
            };
            self.xor(first, last)
        })
    }

    /// Single SHA-256 compression block `compress(state, block[64]) -> next_state`.
    pub fn sha256_compress_block(&mut self, mut state: [Word32; 8], block: &[Byte]) -> [Word32; 8] {
        assert_eq!(block.len(), 64);
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let word = |n: u32| std::array::from_fn(|i| Bit::constant(n & (1 << i) != 0));
        let mut schedule = Vec::<Word32>::with_capacity(64);
        for bytes in block.chunks_exact(4) {
            schedule.push(std::array::from_fn(|i| bytes[3 - i / 8][i % 8]));
        }
        for i in 16..64 {
            let s0 = self.sigma32(schedule[i - 15], 7, 18, 3, true);
            let s1 = self.sigma32(schedule[i - 2], 17, 19, 10, true);
            schedule.push(self.word32_sum(&[schedule[i - 16], s0, schedule[i - 7], s1]));
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let big_e = self.sigma32(e, 6, 11, 25, false);
            let ch = std::array::from_fn(|j| self.choose(e[j], f[j], g[j]));
            let t1 = self.word32_sum(&[h, big_e, ch, word(K[i]), schedule[i]]);
            let big_a = self.sigma32(a, 2, 13, 22, false);
            let maj = std::array::from_fn(|j| self.majority(a[j], b[j], c[j]));
            let t2 = self.word32_sum(&[big_a, maj]);
            h = g;
            g = f;
            f = e;
            e = self.word32_sum(&[d, t1]);
            d = c;
            c = b;
            b = a;
            a = self.word32_sum(&[t1, t2]);
        }
        for (previous, next) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *previous = self.word32_sum(&[*previous, next]);
        }
        state
    }

    pub fn sha256_state_to_bytes(state: [Word32; 8]) -> Vec<Byte> {
        state
            .into_iter()
            .flat_map(|word| (0..4).map(move |i| std::array::from_fn(|j| word[(3 - i) * 8 + j])))
            .collect()
    }

    pub fn sha256_iv() -> [Word32; 8] {
        const INITIAL: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];
        INITIAL.map(|n| std::array::from_fn(|i| Bit::constant(n & (1 << i) != 0)))
    }

    pub fn sha256(&mut self, message: &[Byte]) -> Vec<Byte> {
        let mut state = Self::sha256_iv();
        let mut padded = message.to_vec();
        padded.extend(Self::constant_bytes(&[0x80]));
        while padded.len() % 64 != 56 {
            padded.extend(Self::constant_bytes(&[0]));
        }
        padded.extend(Self::constant_bytes(
            &((message.len() as u64) * 8).to_be_bytes(),
        ));
        for block in padded.chunks_exact(64) {
            state = self.sha256_compress_block(state, block);
        }
        Self::sha256_state_to_bytes(state)
    }

    pub fn sha256d(&mut self, message: &[Byte]) -> Vec<Byte> {
        let first = self.sha256(message);
        self.sha256(&first)
    }

    /// Variable-length SHA-256 over a fixed-capacity buffer `buf[0..max_blocks * 64]` with exact
    /// dynamic byte length `msg_len` (`0 <= msg_len <= max_blocks * 64 - 9`).
    ///
    /// Enforces exact FIPS 180-4 padding (`0x80` at `msg_len`, zeros up to final 8 bytes of the
    /// active final block, 64-bit big-endian bit length `msg_len * 8` in the final 8 bytes of the
    /// active final block) and selects the digest after `active_blocks = (msg_len + 9 + 63) / 64`.
    pub fn sha256_varlen(&mut self, raw_buf: &[Byte], msg_len_u16: &[Bit]) -> Vec<Byte> {
        assert_eq!(msg_len_u16.len(), 16);
        assert!(raw_buf.len() >= 64 && raw_buf.len().is_multiple_of(64));
        let max_blocks = raw_buf.len() / 64;
        let max_msg_len = raw_buf.len() - 9;

        // Enforce msg_len <= max_msg_len.
        let max_bits: Vec<Bit> = (0..16)
            .map(|i| Bit::constant(((max_msg_len as u16) & (1 << i)) != 0))
            .collect();
        self.assert_ge_wide(&max_bits, msg_len_u16);

        // Compute concrete msg_len for witness allocation of active block selector.
        let mut msg_len_val = 0usize;
        for (i, bt) in msg_len_u16.iter().enumerate() {
            if bt.value {
                msg_len_val |= 1usize << i;
            }
        }
        let active_blocks_val = (msg_len_val + 9).div_ceil(64).clamp(1, max_blocks);

        // Allocate one-hot `is_final_block[blk]` for `blk in 0..max_blocks` and enforce:
        //   (1) sum(is_final_block) == 1
        //   (2) active_blocks * 64 - 9 >= msg_len  AND  msg_len + 9 > (active_blocks - 1) * 64
        let mut final_flags = Vec::with_capacity(max_blocks);
        let mut sum_expr = vec![(CONST_COL, -F::ONE)];
        let mut upper_expr = Vec::new();
        let mut lower_expr = Vec::new();
        for blk in 0..max_blocks {
            let f = self.allocate_bit(blk + 1 == active_blocks_val, true);
            sum_expr.push(f.term(F::ONE).unwrap());
            // max_len_in_blk = (blk + 1) * 64 - 9
            let max_in_blk = ((blk + 1) * 64 - 9) as u32;
            let min_in_blk = if blk == 0 { 0 } else { (blk * 64 - 8) as u32 };
            upper_expr.push((f, F::from_u32(max_in_blk)));
            lower_expr.push((f, F::from_u32(min_in_blk)));
            final_flags.push(f);
        }
        self.linear_zero(sum_expr);

        // Materialize `upper_bound` and `lower_bound` as 16-bit LE values and enforce
        // `lower_bound <= msg_len <= upper_bound`.
        let upper_val = (active_blocks_val * 64 - 9) as u16;
        let lower_val = if active_blocks_val == 1 {
            0u16
        } else {
            ((active_blocks_val - 1) * 64 - 8) as u16
        };
        let upper_bits: Vec<Bit> = (0..16)
            .map(|i| self.allocate_bit((upper_val & (1 << i)) != 0, true))
            .collect();
        let lower_bits: Vec<Bit> = (0..16)
            .map(|i| self.allocate_bit((lower_val & (1 << i)) != 0, true))
            .collect();
        {
            let mut e_up = terms(&upper_expr);
            for (i, bt) in upper_bits.iter().enumerate() {
                e_up.push(bt.term(-F::from_u32(1 << i)).unwrap());
            }
            self.linear_zero(e_up);
            let mut e_lo = terms(&lower_expr);
            for (i, bt) in lower_bits.iter().enumerate() {
                e_lo.push(bt.term(-F::from_u32(1 << i)).unwrap());
            }
            self.linear_zero(e_lo);
        }
        self.assert_ge_wide(&upper_bits, msg_len_u16);
        self.assert_ge_wide(msg_len_u16, &lower_bits);

        // Construct the exact padded block bytes in-circuit!
        // Compute bit length `bit_len_be[8]` = `(msg_len * 8).to_be_bytes()`.
        // Since msg_len is 16-bit (< 65536), `bit_len` is 19 bits (`msg_len << 3`),
        // occupying only the last 3 bytes `[5..8]` of the 8-byte BE length field!
        let mut bit_len_bits = vec![Bit::constant(false); 24];
        bit_len_bits[3..19].copy_from_slice(&msg_len_u16[..16]);
        let len_byte_5: Byte = std::array::from_fn(|i| bit_len_bits[16 + i]);
        let len_byte_6: Byte = std::array::from_fn(|i| bit_len_bits[8 + i]);
        let len_byte_7: Byte = std::array::from_fn(|i| bit_len_bits[i]);
        let zero_byte = Self::constant_bytes(&[0])[0];
        let pad80_byte = Self::constant_bytes(&[0x80])[0];

        // Build monotone flags `lt_len[pos]` = (pos < msg_len) and `eq_len[pos]` = (pos == msg_len).
        let mut padded_buf = Vec::with_capacity(raw_buf.len());
        let mut seen_eq = Bit::constant(false);
        for (pos, raw_b) in raw_buf.iter().enumerate() {
            let pos_val = pos as u16;
            let is_eq = self.is_zero_expr(
                {
                    let mut e = vec![(CONST_COL, -F::from_u32(pos_val as u32))];
                    for (i, bt) in msg_len_u16.iter().enumerate() {
                        if let Some(t) = bt.term(F::from_u32(1 << i)) {
                            e.push(t);
                        }
                    }
                    e
                },
                F::from_u32(msg_len_val as u32) - F::from_u32(pos_val as u32),
            );
            let before_end = self.bit_not(seen_eq);
            let not_eq = self.bit_not(is_eq);
            let is_data = self.bit_and(before_end, not_eq);
            seen_eq = self.bit_or(seen_eq, is_eq);

            let blk = pos / 64;
            let off = pos % 64;
            // Base byte: raw_b if pos < msg_len, 0x80 if pos == msg_len, else 0x00.
            let data_or_zero = self.select_bytes(is_data, &[*raw_b], &[zero_byte])[0];
            let mut final_b = self.select_bytes(is_eq, &[pad80_byte], &[data_or_zero])[0];
            // If this is the active final block and off in 61..64, inject the 64-bit BE bit length!
            if off >= 61 {
                let len_b = match off {
                    61 => len_byte_5,
                    62 => len_byte_6,
                    63 => len_byte_7,
                    _ => unreachable!(),
                };
                final_b = self.select_bytes(final_flags[blk], &[len_b], &[final_b])[0];
            }
            padded_buf.push(final_b);
        }

        let mut state = Self::sha256_iv();
        let mut chosen_digest = Self::constant_bytes(&[0u8; 32]);
        for (blk, block_bytes) in padded_buf.chunks_exact(64).enumerate() {
            state = self.sha256_compress_block(state, block_bytes);
            let digest_bytes = Self::sha256_state_to_bytes(state);
            chosen_digest = self.select_bytes(final_flags[blk], &digest_bytes, &chosen_digest);
        }
        chosen_digest
    }

    pub fn sha256d_varlen(&mut self, raw_buf: &[Byte], msg_len_u16: &[Bit]) -> Vec<Byte> {
        let first = self.sha256_varlen(raw_buf, msg_len_u16);
        self.sha256(&first)
    }

    pub fn finish(self) -> (R1csShape<F>, R1csWitness<F>, Vec<F>) {
        let num_vars = self.witness.len();
        let num_io = self.public.len();
        let matrix = |mut entries: Vec<SparseMatEntry<F>>| {
            for entry in &mut entries {
                if entry.col == CONST_COL {
                    entry.col = num_vars;
                } else if entry.col >= CONST_COL - num_io {
                    entry.col = num_vars + (CONST_COL - entry.col);
                }
            }
            SparseMatrix {
                num_rows: self.constraints,
                num_cols: num_vars + num_io + 1,
                entries,
            }
        };
        (
            R1csShape {
                num_cons: self.constraints,
                num_vars,
                num_io,
                a: matrix(self.a),
                b: matrix(self.b),
                c: matrix(self.c),
            },
            R1csWitness { w: self.witness },
            self.public,
        )
    }
}
