//! End-to-end integration tests for TradeLayer-Rust PQSB-Legacy custody,
//! rotating `withdrawAuthority`, P2A/OP_RETURN exclusion, bilateral Type-37
//! `Channel Rollover` (`C_1 -> C_2 -> C_3`), 7-block cold withdrawal, and
//! adversarial negative consensus checks.

use tradelayer_core::admission::{AdmissionNetwork, ParentOutput};
use tradelayer_core::channel_bip143_audit::audit_native_p2wsh_bip143_sighash_all_unverified;
use tradelayer_core::channel_witness_audit::ClaimedTwoOfTwoPubkeys;
use tradelayer_core::ledger::{AccountId, ChannelSide, PropertyId};
use tradelayer_core::network_profile::TradeLayerMainnet;
use tradelayer_core::pqsb_channel_rollover::{
    encode_channel_rollover, encode_positional_commit, encode_positional_withdrawal,
    encode_ref_commit, AppliedPqsbTx, ChannelRolloverPayload, OffChainChannelTrade,
    PqsbChannelBook, RolloverDelta, RolloverError, DISPUTE_WINDOW_BLOCKS,
};
use tradelayer_core::pqsb_vault::{
    bech32_v0_program_address, compute_pq_balance_shift_digest, extract_positional_io, hex_lower,
    inspect_bare_pqsb_legacy_script, is_p2a_script, OutputScriptKind, PqAttestationHook,
    PqsbScriptError, PqsbVaultId, P2A_SCRIPT_PUBKEY, SIGHASH_ALL,
};

// ---------------------------------------------------------------------------
// Minimal zero-dependency test-only secp256k1 & SHA-256 helpers
// ---------------------------------------------------------------------------

mod test_crypto {
    const H0: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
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

    pub fn sha256(input: &[u8]) -> [u8; 32] {
        let mut s = H0;
        let mut exact = input.chunks_exact(64);
        for blk in &mut exact {
            compress(&mut s, blk.try_into().unwrap());
        }
        let rest = exact.remainder();
        let mut tail = [0u8; 128];
        tail[..rest.len()].copy_from_slice(rest);
        tail[rest.len()] = 0x80;
        let len = if rest.len() >= 56 { 128 } else { 64 };
        tail[len - 8..len].copy_from_slice(&((input.len() as u64) * 8).to_be_bytes());
        for blk in tail[..len].chunks_exact(64) {
            compress(&mut s, blk.try_into().unwrap());
        }
        let mut out = [0u8; 32];
        for (dst, w) in out.chunks_exact_mut(4).zip(s) {
            dst.copy_from_slice(&w.to_be_bytes());
        }
        out
    }

    pub fn double_sha256(input: &[u8]) -> [u8; 32] {
        sha256(&sha256(input))
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, b) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes(b.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (dst, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *dst = dst.wrapping_add(v);
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub struct U256(pub [u64; 4]); // little-endian limbs

    pub const P: U256 = U256([
        0xfffffffefffffc2f,
        0xffffffffffffffff,
        0xffffffffffffffff,
        0xffffffffffffffff,
    ]);
    pub const N: U256 = U256([
        0xbfd25e8cd0364141,
        0xbaaedce6af48a03b,
        0xfffffffffffffffe,
        0xffffffffffffffff,
    ]);
    const GX: U256 = U256([
        0x59f2815b16f81798,
        0x029bfcdb2dce28d9,
        0x55a06295ce870b07,
        0x79be667ef9dcbbac,
    ]);
    const GY: U256 = U256([
        0x9c47d08ffb10d4b8,
        0xfd17b448a6855419,
        0x5da4fbfc0e1108a8,
        0x483ada7726a3c465,
    ]);

    impl U256 {
        pub const ZERO: Self = Self([0; 4]);
        pub const ONE: Self = Self([1, 0, 0, 0]);
        pub fn from_be(b: &[u8; 32]) -> Self {
            Self([
                u64::from_be_bytes(b[24..32].try_into().unwrap()),
                u64::from_be_bytes(b[16..24].try_into().unwrap()),
                u64::from_be_bytes(b[8..16].try_into().unwrap()),
                u64::from_be_bytes(b[0..8].try_into().unwrap()),
            ])
        }
        pub fn to_be(self) -> [u8; 32] {
            let mut out = [0u8; 32];
            out[0..8].copy_from_slice(&self.0[3].to_be_bytes());
            out[8..16].copy_from_slice(&self.0[2].to_be_bytes());
            out[16..24].copy_from_slice(&self.0[1].to_be_bytes());
            out[24..32].copy_from_slice(&self.0[0].to_be_bytes());
            out
        }
        fn ge(self, other: Self) -> bool {
            for i in (0..4).rev() {
                if self.0[i] != other.0[i] {
                    return self.0[i] > other.0[i];
                }
            }
            true
        }
        fn add_raw(self, other: Self) -> (Self, bool) {
            let mut out = [0u64; 4];
            let mut carry = 0u128;
            for (dst, (a, b)) in out.iter_mut().zip(self.0.iter().zip(other.0.iter())) {
                let s = u128::from(*a) + u128::from(*b) + carry;
                *dst = s as u64;
                carry = s >> 64;
            }
            (Self(out), carry != 0)
        }
        fn sub_raw(self, other: Self) -> (Self, bool) {
            let mut out = [0u64; 4];
            let mut borrow = 0u64;
            for (dst, (a, b)) in out.iter_mut().zip(self.0.iter().zip(other.0.iter())) {
                let (d1, b1) = a.overflowing_sub(*b);
                let (d2, b2) = d1.overflowing_sub(borrow);
                *dst = d2;
                borrow = u64::from(b1 || b2);
            }
            (Self(out), borrow != 0)
        }
        fn bit(self, i: usize) -> bool {
            (self.0[i / 64] >> (i % 64)) & 1 == 1
        }
    }

    fn add_mod(a: U256, b: U256, m: U256) -> U256 {
        let (s, c) = a.add_raw(b);
        if c || s.ge(m) {
            s.sub_raw(m).0
        } else {
            s
        }
    }
    fn sub_mod(a: U256, b: U256, m: U256) -> U256 {
        let (d, borrow) = a.sub_raw(b);
        if borrow {
            d.add_raw(m).0
        } else {
            d
        }
    }
    fn mul_mod(a: U256, b: U256, m: U256) -> U256 {
        let mut res = U256::ZERO;
        let mut cur = if a.ge(m) { a.sub_raw(m).0 } else { a };
        for bit in 0..256 {
            if b.bit(bit) {
                res = add_mod(res, cur, m);
            }
            cur = add_mod(cur, cur, m);
        }
        res
    }
    fn pow_mod(mut base: U256, exp: U256, m: U256) -> U256 {
        let mut acc = U256::ONE;
        for bit in 0..256 {
            if exp.bit(bit) {
                acc = mul_mod(acc, base, m);
            }
            base = mul_mod(base, base, m);
        }
        acc
    }
    fn inv_mod(a: U256, m: U256) -> U256 {
        let exp = m.sub_raw(U256([2, 0, 0, 0])).0;
        pow_mod(a, exp, m)
    }

    #[derive(Clone, Copy)]
    struct Jac {
        x: U256,
        y: U256,
        z: U256,
        inf: bool,
    }

    impl Jac {
        const INF: Self = Self {
            x: U256::ZERO,
            y: U256::ONE,
            z: U256::ZERO,
            inf: true,
        };
    }

    fn jac_double(p: Jac) -> Jac {
        if p.inf || p.y == U256::ZERO {
            return Jac::INF;
        }
        let s = mul_mod(U256([4, 0, 0, 0]), mul_mod(p.x, mul_mod(p.y, p.y, P), P), P);
        let m = mul_mod(U256([3, 0, 0, 0]), mul_mod(p.x, p.x, P), P);
        let x3 = sub_mod(sub_mod(mul_mod(m, m, P), s, P), s, P);
        let y2 = mul_mod(p.y, p.y, P);
        let y4 = mul_mod(y2, y2, P);
        let y3 = sub_mod(
            mul_mod(m, sub_mod(s, x3, P), P),
            mul_mod(U256([8, 0, 0, 0]), y4, P),
            P,
        );
        let z3 = mul_mod(U256([2, 0, 0, 0]), mul_mod(p.y, p.z, P), P);
        Jac {
            x: x3,
            y: y3,
            z: z3,
            inf: false,
        }
    }

    fn jac_add(p: Jac, q: Jac) -> Jac {
        if p.inf {
            return q;
        }
        if q.inf {
            return p;
        }
        let z1z1 = mul_mod(p.z, p.z, P);
        let z2z2 = mul_mod(q.z, q.z, P);
        let u1 = mul_mod(p.x, z2z2, P);
        let u2 = mul_mod(q.x, z1z1, P);
        let s1 = mul_mod(p.y, mul_mod(q.z, z2z2, P), P);
        let s2 = mul_mod(q.y, mul_mod(p.z, z1z1, P), P);
        if u1 == u2 {
            if s1 == s2 {
                return jac_double(p);
            }
            return Jac::INF;
        }
        let h = sub_mod(u2, u1, P);
        let r = sub_mod(s2, s1, P);
        let hh = mul_mod(h, h, P);
        let hhh = mul_mod(h, hh, P);
        let v = mul_mod(u1, hh, P);
        let x3 = sub_mod(sub_mod(sub_mod(mul_mod(r, r, P), hhh, P), v, P), v, P);
        let y3 = sub_mod(mul_mod(r, sub_mod(v, x3, P), P), mul_mod(s1, hhh, P), P);
        let z3 = mul_mod(h, mul_mod(p.z, q.z, P), P);
        Jac {
            x: x3,
            y: y3,
            z: z3,
            inf: false,
        }
    }

    fn pt_mul(k: U256) -> (U256, U256) {
        let mut top = 256usize;
        while top > 0 && !k.bit(top - 1) {
            top -= 1;
        }
        assert!(top > 0, "zero scalar");
        let mut acc = Jac::INF;
        let mut cur = Jac {
            x: GX,
            y: GY,
            z: U256::ONE,
            inf: false,
        };
        for bit in 0..top {
            if k.bit(bit) {
                acc = jac_add(acc, cur);
            }
            if bit + 1 < top {
                cur = jac_double(cur);
            }
        }
        assert!(!acc.inf, "point at infinity");
        let z_inv = inv_mod(acc.z, P);
        let z_inv2 = mul_mod(z_inv, z_inv, P);
        let z_inv3 = mul_mod(z_inv2, z_inv, P);
        (mul_mod(acc.x, z_inv2, P), mul_mod(acc.y, z_inv3, P))
    }

    pub fn pubkey_compressed(privkey: u64) -> [u8; 33] {
        let (x, y) = pt_mul(U256([privkey, 0, 0, 0]));
        let mut out = [0u8; 33];
        out[0] = if y.0[0] & 1 == 1 { 0x03 } else { 0x02 };
        out[1..].copy_from_slice(&x.to_be());
        out
    }

    pub fn sign_der_all(privkey: u64, digest: &[u8; 32], nonce_k: u64) -> Vec<u8> {
        let k = U256([nonce_k, 0, 0, 0]);
        let (rx, _) = pt_mul(k);
        let r = if rx.ge(N) { rx.sub_raw(N).0 } else { rx };
        let z_raw = U256::from_be(digest);
        let z = if z_raw.ge(N) {
            z_raw.sub_raw(N).0
        } else {
            z_raw
        };
        let d = U256([privkey, 0, 0, 0]);
        let s = mul_mod(inv_mod(k, N), add_mod(z, mul_mod(r, d, N), N), N);
        let half_n = U256([
            0xdfe92f46681b20a0,
            0x5d576e7357a4501d,
            0xffffffffffffffff,
            0x7fffffffffffffff,
        ]);
        let s = if s.ge(half_n) && s != half_n {
            N.sub_raw(s).0
        } else {
            s
        };
        let encode_int = |v: [u8; 32]| -> Vec<u8> {
            let mut slice = &v[..];
            while slice.len() > 1 && slice[0] == 0 {
                slice = &slice[1..];
            }
            let mut res = Vec::new();
            if slice[0] & 0x80 != 0 {
                res.push(0x00);
            }
            res.extend_from_slice(slice);
            res
        };
        let rb = encode_int(r.to_be());
        let sb = encode_int(s.to_be());
        let mut der = vec![
            0x30,
            (2 + rb.len() + 2 + sb.len()) as u8,
            0x02,
            rb.len() as u8,
        ];
        der.extend_from_slice(&rb);
        der.push(0x02);
        der.push(sb.len() as u8);
        der.extend_from_slice(&sb);
        der.push(super::SIGHASH_ALL);
        der
    }
}

// ---------------------------------------------------------------------------
// Synthetic script & raw Bitcoin transaction builders for Rust unit tests
// ---------------------------------------------------------------------------

fn push_varint(out: &mut Vec<u8>, v: usize) {
    if v < 0xfd {
        out.push(v as u8);
    } else if v <= 0xffff {
        out.push(0xfd);
        out.extend_from_slice(&(v as u16).to_le_bytes());
    } else {
        out.push(0xfe);
        out.extend_from_slice(&(v as u32).to_le_bytes());
    }
}

fn push_data(out: &mut Vec<u8>, data: &[u8]) {
    if data.len() < 0x4c {
        out.push(data.len() as u8);
    } else if data.len() <= 0xff {
        out.push(0x4c);
        out.push(data.len() as u8);
    } else {
        out.push(0x4d);
        out.extend_from_slice(&(data.len() as u16).to_le_bytes());
    }
    out.extend_from_slice(data);
}

/// Builds a structurally valid canonical bare PQSB-Legacy scriptPubKey
/// (OP_DEPTH <57> OP_EQUALVERIFY <cosig_pub> OP_CHECKSIGVERIFY ... OP_CHECKSIG).
fn build_bare_pqsb_script(cosig_privkey: u64, salt: u8) -> Vec<u8> {
    let pubkey = test_crypto::pubkey_compressed(cosig_privkey);
    let mut s = Vec::new();
    // OP_DEPTH 0x01 0x39 (57) OP_EQUALVERIFY <33B pubkey> OP_CHECKSIGVERIFY
    s.extend_from_slice(&[0x74, 0x01, 0x39, 0x88, 0x21]);
    s.extend_from_slice(&pubkey);
    s.push(0xad);
    for i in 0..4u8 {
        s.extend_from_slice(&[0xab, 0xa3, 0xa7]); // OP_CODESEPARATOR OP_MIN OP_SHA1
        if i < 3 {
            s.push(0xaf); // OP_CHECKMULTISIGVERIFY
        }
        let h = test_crypto::sha256(&[salt, i]);
        push_data(&mut s, &h);
    }
    for k in 0..12u8 {
        let h = test_crypto::sha256(&[salt, 0xee, k]);
        push_data(&mut s, &h[..20]);
    }
    s.push(0xac); // trailing OP_CHECKSIG
    s
}

fn build_op_return(payload: &[u8]) -> Vec<u8> {
    let mut s = vec![0x6a];
    push_data(&mut s, payload);
    s
}

fn build_2of2_p2wsh(priv_a: u64, priv_b: u64) -> (Vec<u8>, Vec<u8>, String) {
    let pub_a = test_crypto::pubkey_compressed(priv_a);
    let pub_b = test_crypto::pubkey_compressed(priv_b);
    let mut witness_script = Vec::with_capacity(71);
    witness_script.push(0x52); // OP_2
    witness_script.push(0x21);
    witness_script.extend_from_slice(&pub_a);
    witness_script.push(0x21);
    witness_script.extend_from_slice(&pub_b);
    witness_script.push(0x52); // OP_2
    witness_script.push(0xae); // OP_CHECKMULTISIG
    let prog = test_crypto::sha256(&witness_script);
    let mut spk = Vec::with_capacity(34);
    spk.extend_from_slice(&[0x00, 0x20]);
    spk.extend_from_slice(&prog);
    let addr = bech32_v0_program_address(AdmissionNetwork::Regtest, &prog).unwrap();
    (witness_script, spk, addr)
}

fn serialize_legacy_tx(
    prev_txid_raw: [u8; 32],
    prev_vout: u32,
    script_sig: &[u8],
    outputs: &[(u64, Vec<u8>)],
) -> Vec<u8> {
    let mut raw = Vec::new();
    raw.extend_from_slice(&1u32.to_le_bytes());
    raw.push(1); // 1 input
    raw.extend_from_slice(&prev_txid_raw);
    raw.extend_from_slice(&prev_vout.to_le_bytes());
    push_varint(&mut raw, script_sig.len());
    raw.extend_from_slice(script_sig);
    raw.extend_from_slice(&0xffff_fffe_u32.to_le_bytes());
    push_varint(&mut raw, outputs.len());
    for (val, spk) in outputs {
        raw.extend_from_slice(&val.to_le_bytes());
        push_varint(&mut raw, spk.len());
        raw.extend_from_slice(spk);
    }
    raw.extend_from_slice(&0u32.to_le_bytes());
    raw
}

fn strip_seps_simple(script: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < script.len() {
        let op = script[i];
        if (1..0x4c).contains(&op) {
            let end = i + 1 + usize::from(op);
            out.extend_from_slice(&script[i..end]);
            i = end;
        } else if op == 0xab {
            i += 1;
        } else {
            out.push(op);
            i += 1;
        }
    }
    out
}

/// Builds a bare PQSB-Legacy spend tx with 57 push-only items and a valid
/// ECDSA co-signature at top of scriptSig (digest `W`).
fn build_signed_pqsb_tx(
    prev_txid_raw: [u8; 32],
    prev_vout: u32,
    prev_pqsb_script: &[u8],
    cosig_privkey: u64,
    nonce_k: u64,
    outputs: &[(u64, Vec<u8>)],
) -> Vec<u8> {
    let script_code = strip_seps_simple(prev_pqsb_script);
    let mut preimage = serialize_legacy_tx(prev_txid_raw, prev_vout, &script_code, outputs);
    preimage.extend_from_slice(&u32::from(SIGHASH_ALL).to_le_bytes());
    let digest = test_crypto::double_sha256(&preimage);
    let cosig = test_crypto::sign_der_all(cosig_privkey, &digest, nonce_k);

    let mut script_sig = vec![0x00; 56]; // 56 placeholder items for PQSB reps
    push_data(&mut script_sig, &cosig);
    serialize_legacy_tx(prev_txid_raw, prev_vout, &script_sig, outputs)
}

/// Builds a cryptographically signed SegWit 2-of-2 P2WSH spend tx verified by
/// `bitcoin_p2wsh_verify::verify_bitcoin_native_two_of_two_input`.
#[allow(clippy::too_many_arguments)]
fn build_signed_p2wsh_tx(
    funding_raw: &[u8],
    funding_vout: u32,
    witness_script: &[u8],
    priv_a: u64,
    priv_b: u64,
    nonce_a: u64,
    nonce_b: u64,
    outputs: &[(u64, Vec<u8>)],
) -> Vec<u8> {
    let funding_obs = tradelayer_core::read_only::inspect_transaction(funding_raw).unwrap();
    let pub_a = test_crypto::pubkey_compressed(priv_a);
    let pub_b = test_crypto::pubkey_compressed(priv_b);

    let make_segwit = |sig_a: &[u8], sig_b: &[u8]| -> Vec<u8> {
        let mut raw = Vec::new();
        raw.extend_from_slice(&2u32.to_le_bytes());
        raw.extend_from_slice(&[0x00, 0x01]); // witness marker/flag
        raw.push(1);
        raw.extend_from_slice(&funding_obs.txid);
        raw.extend_from_slice(&funding_vout.to_le_bytes());
        raw.push(0); // empty scriptSig
        raw.extend_from_slice(&0xffff_fffe_u32.to_le_bytes());
        push_varint(&mut raw, outputs.len());
        for (val, spk) in outputs {
            raw.extend_from_slice(&val.to_le_bytes());
            push_varint(&mut raw, spk.len());
            raw.extend_from_slice(spk);
        }
        // Witness: 4 items: "", sig_a, sig_b, witness_script
        raw.push(4);
        raw.push(0);
        push_varint(&mut raw, sig_a.len());
        raw.extend_from_slice(sig_a);
        push_varint(&mut raw, sig_b.len());
        raw.extend_from_slice(sig_b);
        push_varint(&mut raw, witness_script.len());
        raw.extend_from_slice(witness_script);
        raw.extend_from_slice(&0u32.to_le_bytes());
        raw
    };

    // Build placeholder tx to extract exact BIP-143 sighash digest via TradeLayer-Rust's own BIP-143 engine.
    let dummy_sig_a = vec![0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01, 0x01];
    let dummy_sig_b = vec![0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x02, 0x01];
    let draft = make_segwit(&dummy_sig_a, &dummy_sig_b);
    let audit = audit_native_p2wsh_bip143_sighash_all_unverified(
        TradeLayerMainnet::Bitcoin,
        funding_raw,
        funding_vout,
        &draft,
        0,
        ClaimedTwoOfTwoPubkeys {
            participant_a: pub_a,
            participant_b: pub_b,
        },
    )
    .unwrap();
    let digest = audit.digest_raw();
    let sig_a = test_crypto::sign_der_all(priv_a, &digest, nonce_a);
    let sig_b = test_crypto::sign_der_all(priv_b, &digest, nonce_b);
    make_segwit(&sig_a, &sig_b)
}

#[test]
fn bare_pqsb_recognizer_and_p2a_exclusion_invariants() {
    let v1_spk = build_bare_pqsb_script(101, 1);
    let info = inspect_bare_pqsb_legacy_script(&v1_spk).unwrap();
    assert_eq!(info.expected_scriptsig_items, 57);
    assert!(info.op_count <= 201);
    let vid = PqsbVaultId::from_bare_script(&v1_spk).unwrap();
    assert!(PqsbVaultId::is_valid_str(vid.as_str()));

    // Wrapped P2SH, P2TR, P2WSH MUST be rejected
    let p2sh = [vec![0xa9, 20], vec![0x11; 20], vec![0x87]].concat();
    let p2tr = [vec![0x51, 32], vec![0x22; 32]].concat();
    let p2wsh = [vec![0x00, 32], vec![0x33; 32]].concat();
    assert!(matches!(
        inspect_bare_pqsb_legacy_script(&p2sh),
        Err(PqsbScriptError::WrappedScriptForbidden(_))
    ));
    assert!(matches!(
        inspect_bare_pqsb_legacy_script(&p2tr),
        Err(PqsbScriptError::WrappedScriptForbidden(_))
    ));
    assert!(matches!(
        inspect_bare_pqsb_legacy_script(&p2wsh),
        Err(PqsbScriptError::WrappedScriptForbidden(_))
    ));
    assert!(is_p2a_script(&P2A_SCRIPT_PUBKEY));

    // Adversarial P2A placed at vout[0] and OP_RETURN at vout[1] MUST be skipped cleanly
    let (_, c1_spk, c1_addr) = build_2of2_p2wsh(201, 202);
    let v2_spk = build_bare_pqsb_script(102, 2);
    let v2_id = PqsbVaultId::from_bare_script(&v2_spk).unwrap();
    let tx = build_signed_pqsb_tx(
        [0xaa; 32],
        0,
        &v1_spk,
        101,
        5001,
        &[
            (240, P2A_SCRIPT_PUBKEY.to_vec()),
            (0, build_op_return(b"tl45,1,,0,,0")),
            (500_000, c1_spk),
            (400_000, v2_spk),
            (240, P2A_SCRIPT_PUBKEY.to_vec()),
        ],
    );
    let io = extract_positional_io(
        AdmissionNetwork::Regtest,
        &tx,
        &ParentOutput {
            amount_satoshis: 1_000_000,
            script_pubkey: v1_spk,
        },
    )
    .unwrap();
    assert_eq!(io.p2a_vouts, vec![0, 4]);
    assert_eq!(io.spendable_outputs.len(), 2);
    assert_eq!(io.spendable_outputs[0].identifier, c1_addr);
    assert_eq!(io.spendable_outputs[0].kind, OutputScriptKind::P2wsh);
    assert_eq!(io.spendable_outputs[1].identifier, v2_id.as_str());
    assert_eq!(
        io.spendable_outputs[1].kind,
        OutputScriptKind::PqsbLegacyBare
    );
}

#[test]
fn full_commit_rollover_c1_c2_c3_withdraw_and_negative_consensus_tests() {
    let prop = PropertyId::try_from(5).unwrap();
    let mut book = PqsbChannelBook::new();

    // Party A vaults: V1 -> Commit -> V2 -> Withdraw -> V3
    let v1_a_spk = build_bare_pqsb_script(101, 0x11);
    let v2_a_spk = build_bare_pqsb_script(102, 0x12);
    let v3_a_spk = build_bare_pqsb_script(103, 0x13);
    let v1_a =
        AccountId::try_from(PqsbVaultId::from_bare_script(&v1_a_spk).unwrap().as_str()).unwrap();
    let v2_a =
        AccountId::try_from(PqsbVaultId::from_bare_script(&v2_a_spk).unwrap().as_str()).unwrap();
    let v3_a =
        AccountId::try_from(PqsbVaultId::from_bare_script(&v3_a_spk).unwrap().as_str()).unwrap();

    // Party B vaults
    let v1_b_spk = build_bare_pqsb_script(201, 0x21);
    let v2_b_spk = build_bare_pqsb_script(202, 0x22);
    let v1_b =
        AccountId::try_from(PqsbVaultId::from_bare_script(&v1_b_spk).unwrap().as_str()).unwrap();
    let v2_b =
        AccountId::try_from(PqsbVaultId::from_bare_script(&v2_b_spk).unwrap().as_str()).unwrap();

    // Seed initial balances (10.0 tokens = 1_000_000_000 atoms each)
    book.credit_available(v1_a.clone(), prop, 1_000_000_000)
        .unwrap();
    book.credit_available(v1_b.clone(), prop, 1_000_000_000)
        .unwrap();

    // Ephemeral secp256k1 2-of-2 P2WSH channels C1 -> C2 -> C3
    let (c1_ws, c1_spk, c1_str) = build_2of2_p2wsh(301, 302);
    let (c2_ws, c2_spk, c2_str) = build_2of2_p2wsh(401, 402);
    let (_c3_ws, c3_spk, c3_str) = build_2of2_p2wsh(501, 502);
    let c1_id = AccountId::try_from(c1_str.as_str()).unwrap();
    let c2_id = AccountId::try_from(c2_str.as_str()).unwrap();
    let c3_id = AccountId::try_from(c3_str.as_str()).unwrap();

    // --- 1. Positional Commits (vin[0]=V_1, vout[0]=C_1, vout[1]=V_2, tail OP_RETURN + P2A) ---
    let commit_payload = encode_positional_commit(5, 1_000_000_000, false);
    assert!(!commit_payload.contains(c1_str.as_str()));
    assert!(!commit_payload.contains(v1_a.as_str()));
    assert!(!commit_payload.contains(v2_a.as_str()));

    let commit_a_tx = build_signed_pqsb_tx(
        [0x11; 32],
        0,
        &v1_a_spk,
        101,
        7001,
        &[
            (500_000, c1_spk.clone()),
            (400_000, v2_a_spk.clone()),
            (0, build_op_return(commit_payload.as_bytes())),
            (240, P2A_SCRIPT_PUBKEY.to_vec()),
        ],
    );
    let commit_a_res = book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            100,
            &commit_a_tx,
            &ParentOutput {
                amount_satoshis: 1_000_000,
                script_pubkey: v1_a_spk.clone(),
            },
            None,
        )
        .unwrap();
    let col_a = match commit_a_res {
        AppliedPqsbTx::Commit {
            side,
            withdraw_authority,
            ..
        } => {
            assert_eq!(withdraw_authority, v2_a);
            side
        }
        other => panic!("unexpected: {other:?}"),
    };

    // Negative OTS check: spending V1_A a second time MUST be rejected!
    let replay_v1_tx = build_signed_pqsb_tx(
        [0x11; 32],
        0,
        &v1_a_spk,
        101,
        7002,
        &[
            (500_000, c1_spk.clone()),
            (400_000, v2_a_spk.clone()),
            (0, build_op_return(commit_payload.as_bytes())),
        ],
    );
    assert!(matches!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            100,
            &replay_v1_tx,
            &ParentOutput {
                amount_satoshis: 1_000_000,
                script_pubkey: v1_a_spk.clone(),
            },
            None,
        ),
        Err(RolloverError::OtsVaultAlreadySpent(_))
    ));

    // Commit B into C1
    let commit_b_tx = build_signed_pqsb_tx(
        [0x22; 32],
        0,
        &v1_b_spk,
        201,
        7003,
        &[
            (500_000, c1_spk.clone()),
            (400_000, v2_b_spk.clone()),
            (0, build_op_return(commit_payload.as_bytes())),
            (240, P2A_SCRIPT_PUBKEY.to_vec()),
        ],
    );
    let commit_b_res = book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            100,
            &commit_b_tx,
            &ParentOutput {
                amount_satoshis: 1_000_000,
                script_pubkey: v1_b_spk.clone(),
            },
            None,
        )
        .unwrap();
    let col_b = match commit_b_res {
        AppliedPqsbTx::Commit {
            side,
            withdraw_authority,
            ..
        } => {
            assert_eq!(withdraw_authority, v2_b);
            side
        }
        other => panic!("unexpected: {other:?}"),
    };
    assert_ne!(col_a, col_b);

    // Check /tl_getChannelColumn JSON exposes withdrawAuthority == V2
    let col_json = book.channel_column_view_json(c1_id.as_str(), Some(v1_a.as_str()));
    assert!(col_json.contains(&format!("\"withdrawAuthority\":\"{}\"", v2_a.as_str())));

    // Negative P2A explicit ref:0 collision check
    let bad_p2a_payload = encode_ref_commit(5, 100, 0);
    let v_extra_spk = build_bare_pqsb_script(109, 0x99);
    let v_extra = AccountId::try_from(
        PqsbVaultId::from_bare_script(&v_extra_spk)
            .unwrap()
            .as_str(),
    )
    .unwrap();
    book.credit_available(v_extra, prop, 1000).unwrap();
    let bad_p2a_tx = build_signed_pqsb_tx(
        [0x99; 32],
        0,
        &v_extra_spk,
        109,
        7009,
        &[
            (240, P2A_SCRIPT_PUBKEY.to_vec()),
            (500_000, c1_spk.clone()),
            (0, build_op_return(bad_p2a_payload.as_bytes())),
        ],
    );
    assert!(matches!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            100,
            &bad_p2a_tx,
            &ParentOutput {
                amount_satoshis: 1_000_000,
                script_pubkey: v_extra_spk,
            },
            None,
        ),
        Err(RolloverError::ExplicitRefTargetsIgnoredOutput { raw_vout: 0 })
    ));

    // --- 2. Negative conservation test on Rollover 1 ---
    let bad_roll_payload = encode_channel_rollover(&ChannelRolloverPayload {
        rollover_seq: 1,
        deltas: vec![RolloverDelta {
            property_id: 5,
            delta_a_atoms: 300_000_000,
            delta_b_atoms: 0, // Inflation!
            fee_sink_atoms: 0,
        }],
        pq_attestation_hook: None,
    })
    .unwrap();
    let bad_roll_tx = build_signed_p2wsh_tx(
        &commit_a_tx,
        0,
        &c1_ws,
        301,
        302,
        8001,
        8002,
        &[
            (490_000, c2_spk.clone()),
            (0, build_op_return(bad_roll_payload.as_bytes())),
        ],
    );
    assert!(matches!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            101,
            &bad_roll_tx,
            &ParentOutput {
                amount_satoshis: 500_000,
                script_pubkey: c1_spk.clone(),
            },
            Some(&commit_a_tx),
        ),
        Err(RolloverError::ConservationViolation { property_id: 5, .. })
    ));

    // --- 3. Valid Bilateral Rollover 1: C1 -> C2 (with decoy bare PQSB V3 at vout[1] that MUST NOT mutate withdrawAuthority!) ---
    let delta_a_1 = if col_a == ChannelSide::A {
        250_000_000
    } else {
        -250_000_000
    };
    let hook_digest = compute_pq_balance_shift_digest(
        c1_id.as_str(),
        c2_id.as_str(),
        1,
        &[(5, delta_a_1, -delta_a_1, 0)],
        book.channel(&c1_id)
            .unwrap()
            .withdraw_authority(ChannelSide::A)
            .unwrap()
            .as_str(),
        book.channel(&c1_id)
            .unwrap()
            .withdraw_authority(ChannelSide::B)
            .unwrap()
            .as_str(),
    );
    let hook = PqAttestationHook::parse(&format!("mldsa44:{}", &hex_lower(&hook_digest)[..32]))
        .unwrap()
        .unwrap();
    let roll1_payload = encode_channel_rollover(&ChannelRolloverPayload {
        rollover_seq: 1,
        deltas: vec![RolloverDelta {
            property_id: 5,
            delta_a_atoms: delta_a_1,
            delta_b_atoms: -delta_a_1,
            fee_sink_atoms: 0,
        }],
        pq_attestation_hook: Some(hook.clone()),
    })
    .unwrap();
    assert!(roll1_payload.len() <= 80);

    let roll1_tx = build_signed_p2wsh_tx(
        &commit_a_tx,
        0,
        &c1_ws,
        301,
        302,
        8011,
        8012,
        &[
            (490_000, c2_spk.clone()),
            (10_000, v3_a_spk.clone()), // Decoy bare PQSB output: secp256k1 keys MUST NOT mutate withdrawAuthority!
            (0, build_op_return(roll1_payload.as_bytes())),
            (240, P2A_SCRIPT_PUBKEY.to_vec()),
        ],
    );
    let r1 = book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            101,
            &roll1_tx,
            &ParentOutput {
                amount_satoshis: 500_000,
                script_pubkey: c1_spk.clone(),
            },
            Some(&commit_a_tx),
        )
        .unwrap();
    assert!(matches!(
        r1,
        AppliedPqsbTx::ChannelRollover {
            rollover_seq: 1,
            ..
        }
    ));

    // Assert C1 is immediately retired, C2 holds exact updated balances & UNCHANGED withdrawAuthority!
    assert!(book.channel(&c1_id).unwrap().retired);
    let c2 = book.channel(&c2_id).unwrap();
    assert!(!c2.retired);
    assert_eq!(c2.balance_atoms(col_a, prop), 1_250_000_000);
    assert_eq!(c2.balance_atoms(col_b, prop), 750_000_000);
    assert_eq!(c2.withdraw_authority(col_a), Some(&v2_a));
    assert_eq!(c2.withdraw_authority(col_b), Some(&v2_b));
    assert_eq!(c2.pq_attestation_hook, Some(hook));

    // Stale off-chain C1 trade MUST be rejected!
    assert!(matches!(
        book.validate_channel_trade(&OffChainChannelTrade {
            channel: c1_id.clone(),
            property_id: prop,
            delta_a_atoms: 10_000,
            trade_nonce: 1,
        }),
        Err(RolloverError::ChannelRetired(_))
    ));

    // --- 4. Valid Bilateral Rollover 2: C2 -> C3 (with 0.05 protocol fee sink) ---
    let (da2, db2) = if col_a == ChannelSide::A {
        (150_000_000, -155_000_000)
    } else {
        (-155_000_000, 150_000_000)
    };
    let roll2_payload = encode_channel_rollover(&ChannelRolloverPayload {
        rollover_seq: 2,
        deltas: vec![RolloverDelta {
            property_id: 5,
            delta_a_atoms: da2,
            delta_b_atoms: db2,
            fee_sink_atoms: 5_000_000,
        }],
        pq_attestation_hook: None,
    })
    .unwrap();
    let roll2_tx = build_signed_p2wsh_tx(
        &roll1_tx,
        0,
        &c2_ws,
        401,
        402,
        8021,
        8022,
        &[
            (480_000, c3_spk.clone()),
            (0, build_op_return(roll2_payload.as_bytes())),
            (240, P2A_SCRIPT_PUBKEY.to_vec()),
        ],
    );
    book.apply_raw_bitcoin_tx(
        AdmissionNetwork::Regtest,
        102,
        &roll2_tx,
        &ParentOutput {
            amount_satoshis: 490_000,
            script_pubkey: c2_spk.clone(),
        },
        Some(&roll1_tx),
    )
    .unwrap();

    assert!(book.channel(&c2_id).unwrap().retired);
    let c3 = book.channel(&c3_id).unwrap();
    assert_eq!(c3.rollover_seq, 2);
    assert_eq!(c3.balance_atoms(col_a, prop), 1_400_000_000);
    assert_eq!(c3.balance_atoms(col_b, prop), 595_000_000);
    assert_eq!(book.fee_sink_atoms(prop), 5_000_000);
    assert_eq!(c3.withdraw_authority(col_a), Some(&v2_a));
    assert_eq!(c3.withdraw_authority(col_b), Some(&v2_b));

    // --- 5. Negative check: ephemeral secp256k1 channel keys (C3) CANNOT authorize Withdraw to Available! ---
    let wd_payload = encode_positional_withdrawal(true, 5, 0, col_a);
    assert!(!wd_payload.contains(c3_str.as_str()));
    assert!(!wd_payload.contains(v2_a.as_str()));
    assert!(!wd_payload.contains(v3_a.as_str()));

    let bad_secp_wd = build_signed_p2wsh_tx(
        &roll2_tx,
        0,
        &_c3_ws,
        501,
        502,
        8031,
        8032,
        &[
            (470_000, v3_a_spk.clone()),
            (0, build_op_return(wd_payload.as_bytes())),
        ],
    );
    assert!(matches!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            103,
            &bad_secp_wd,
            &ParentOutput {
                amount_satoshis: 480_000,
                script_pubkey: c3_spk.clone(),
            },
            Some(&roll2_tx),
        ),
        Err(RolloverError::EphemeralKeyCannotWithdraw(_))
    ));

    // --- 6. Valid positional Withdraw by V2_A (vin[0]=V2_A, vout[0]=V3_A, tail P2A) -> 7 blocks -> credits V3_A ---
    let commit_a_obs = tradelayer_core::read_only::inspect_transaction(&commit_a_tx).unwrap();
    let wd_tx = build_signed_pqsb_tx(
        commit_a_obs.txid,
        1,
        &v2_a_spk,
        102,
        9001,
        &[
            (380_000, v3_a_spk.clone()),
            (0, build_op_return(wd_payload.as_bytes())),
            (240, P2A_SCRIPT_PUBKEY.to_vec()),
        ],
    );
    let wd_res = book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            103,
            &wd_tx,
            &ParentOutput {
                amount_satoshis: 400_000,
                script_pubkey: v2_a_spk.clone(),
            },
            None,
        )
        .unwrap();
    match wd_res {
        AppliedPqsbTx::WithdrawQueued {
            channel,
            authority,
            credit_target,
            unlock_height,
            ..
        } => {
            assert_eq!(channel, c3_id);
            assert_eq!(authority, v2_a);
            assert_eq!(credit_target, v3_a);
            assert_eq!(unlock_height, 103 + DISPUTE_WINDOW_BLOCKS);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Before 7-block window expires (height 109): V3_A has 0 Available
    assert!(book.settle_due_withdrawals(109).unwrap().is_empty());
    assert_eq!(book.available_atoms(&v3_a, prop), 0);

    // At height 110 (103 + 7): V3_A receives full 1_400_000_000 atoms!
    let settled = book.settle_due_withdrawals(110).unwrap();
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].credit_target, v3_a);
    assert_eq!(book.available_atoms(&v3_a, prop), 1_400_000_000);
    assert_eq!(book.available_atoms(&v2_a, prop), 0);
    assert_eq!(book.available_atoms(&v1_a, prop), 0);
    book.verify_conservation().unwrap();
}
