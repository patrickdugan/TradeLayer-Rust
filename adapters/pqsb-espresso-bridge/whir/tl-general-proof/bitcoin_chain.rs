//! Bitcoin L1 Chain Inclusion (`tl/block-inclusion/v2`) & Live Freshness (`tl/chain-freshness/v2`)
//! KoalaBear R1CS Circuits for TradeLayer Private Challenge-51 Signet.
//!
//! - `tl/chain-freshness/v2`: proves real 80-byte Bitcoin header chain (`deposit` -> 6..=8 confs ->
//!   `prev` -> `checkpoint` -> 0..=6 freshness headers -> `live_tip`) with canonical compact PoW
//!   target decoding `<= SIGNET_POW_LIMIT (0x1e0377ae)`, parent links, `live_tip_height <= expiry`,
//!   and `500_000_000 <= tx_locktime < live_tip_timestamp`.
//! - `tl/block-inclusion/v2`: proves deposit raw non-witness tx + P2WSH deposit/guardian output
//!   extraction + non-malleable depth-4 Bitcoin Merkle branch == `deposit_merkle_root`; proves
//!   complete checkpoint block (`1..=4` raw non-witness txs) + complete Bitcoin Merkle root ==
//!   `checkpoint_merkle_root`; runs an exact sequential Bitcoin wire parser over every tx enforcing
//!   coinbase null prevout on slot 0, anti-censorship (zero `"tl"` `OP_RETURN` on `NonTl` txs),
//!   canonical `tlS2`/`tlR2`/`tlF2`/`tlI2` extraction, and `SHA256d(parent_tx) == vin[0].prev_txid`
//!   sender authentication; binds public `block_tx_batch_digest`.

use p3_field::{Field, PrimeCharacteristicRing};
use sha2::{Digest, Sha256};
use spartan_whir::engine::F;

use crate::r1cs_ext::{Bit, Byte, CONST_COL, R1csBuilder, le_bits, reverse_bytes};

pub const CHAIN_FRESHNESS_RELATION_ID: &str = "tl/chain-freshness/v2";
pub const CHAIN_FRESHNESS_PUBLIC_LEN: usize = 240;
pub const MAX_CHAIN_HEADERS: usize = 16;
pub const CHAIN_FRESHNESS_WITNESS_LEN: usize = MAX_CHAIN_HEADERS * 80 + 2; // 1282

pub const BLOCK_INCLUSION_RELATION_ID: &str = "tl/block-inclusion/v2";
pub const CLEARING_INCLUSION_RELATION_ID: &str = "tl/clearing-inclusion/v3";
pub const BLOCK_INCLUSION_PUBLIC_LEN: usize = 252;
pub const MAX_DEP_TX_BYTES: usize = 247; // 247 + 9 = 256 -> exact 4 SHA-256 inner blocks!
pub const MAX_BLOCK_TX_BYTES: usize = 183; // 183 + 9 = 192 -> exact 3 SHA-256 inner blocks!
pub const MAX_TX_OUTS: usize = 4;
pub const MAX_DEP_MERKLE_DEPTH: usize = 4;
pub const DEP_TX_WIT_REC_LEN: usize = MAX_DEP_TX_BYTES + 2 + MAX_TX_OUTS; // 253
pub const BLOCK_TX_WIT_REC_LEN: usize = MAX_BLOCK_TX_BYTES + 2 + MAX_TX_OUTS; // 189
pub const BLOCK_INCLUSION_WITNESS_LEN: usize = DEP_TX_WIT_REC_LEN
    + (2 + MAX_DEP_MERKLE_DEPTH * 32)
    + (1 + 4 * BLOCK_TX_WIT_REC_LEN)
    + 3 * (2 + BLOCK_TX_WIT_REC_LEN); // 1713

pub const SIGNET_GENERAL_PROPERTY_ID: u32 = 164;

/// Challenge-51 Signet PoW limit (`0x1e0377ae`) in 32-byte little-endian target format.
pub const SIGNET_POW_LIMIT_TARGET_LE: [u8; 32] = {
    let mut t = [0u8; 32];
    t[27] = 0xae;
    t[28] = 0x77;
    t[29] = 0x03;
    t
};

// =============================================================================
// KoalaBear Field-Wire Helper & 8-Stage Barrel Shifter (O(N) wire parsing!)
// =============================================================================

#[derive(Clone, Copy)]
struct FWire {
    col: usize,
    val: F,
    u8_val: u8,
}

fn byte_to_fwire(b: &mut R1csBuilder, byte: &Byte) -> FWire {
    let mut v = 0u8;
    let mut expr = Vec::with_capacity(9);
    for (i, bt) in byte.iter().enumerate() {
        if bt.value {
            v |= 1u8 << i;
        }
        if let Some(t) = bt.term(F::from_u32(1u32 << i)) {
            expr.push(t);
        }
    }
    let fv = F::from_u8(v);
    let col = b.alloc_wire(fv);
    expr.push((col, -F::ONE));
    b.linear_zero(expr);
    FWire {
        col,
        val: fv,
        u8_val: v,
    }
}

fn fwire_to_byte(b: &mut R1csBuilder, fw: FWire) -> Byte {
    let mut bits = [Bit::constant(false); 8];
    let mut expr = vec![(fw.col, -F::ONE)];
    for (i, slot) in bits.iter_mut().enumerate() {
        let bt = b.allocate_bit(((fw.u8_val >> i) & 1) != 0, true);
        if let Some(t) = bt.term(F::from_u32(1u32 << i)) {
            expr.push(t);
        }
        *slot = bt;
    }
    b.linear_zero(expr);
    bits
}

fn fwire_const(b: &mut R1csBuilder, v: u8) -> FWire {
    let fv = F::from_u8(v);
    let col = b.alloc_wire(fv);
    b.linear_zero(vec![(col, F::ONE), (CONST_COL, -fv)]);
    FWire {
        col,
        val: fv,
        u8_val: v,
    }
}

fn fwire_choose(b: &mut R1csBuilder, sel: Bit, when_true: FWire, when_false: FWire) -> FWire {
    let u8_val = if sel.value {
        when_true.u8_val
    } else {
        when_false.u8_val
    };
    let val = if sel.value {
        when_true.val
    } else {
        when_false.val
    };
    let out = b.alloc_wire(val);
    // sel * (when_true - when_false) == out - when_false
    let mut a_terms = Vec::with_capacity(1);
    if let Some(t) = sel.term(F::ONE) {
        a_terms.push(t);
    }
    b.constrain(
        a_terms,
        vec![(when_true.col, F::ONE), (when_false.col, -F::ONE)],
        vec![(out, F::ONE), (when_false.col, -F::ONE)],
    );
    FWire {
        col: out,
        val,
        u8_val,
    }
}

/// 1-constraint `fw == expected_const` returning a boolean `Bit`!
fn fwire_eq_const_bit(b: &mut R1csBuilder, fw: FWire, expected: u8) -> Bit {
    let diff_v = fw.val - F::from_u8(expected);
    let is_eq_v = diff_v == F::ZERO;
    let is_eq = b.allocate_bit(is_eq_v, false);
    let inv_v = if is_eq_v { F::ZERO } else { diff_v.inverse() };
    let inv_w = b.alloc_wire(inv_v);
    let diff_expr = vec![(fw.col, F::ONE), (CONST_COL, -F::from_u8(expected))];
    let mut one_minus = vec![(CONST_COL, F::ONE)];
    if let Some(t) = is_eq.term(-F::ONE) {
        one_minus.push(t);
    }
    b.constrain(diff_expr.clone(), vec![(inv_w, F::ONE)], one_minus);
    let mut eq_a = Vec::with_capacity(1);
    if let Some(t) = is_eq.term(F::ONE) {
        eq_a.push(t);
    }
    b.constrain(diff_expr, eq_a, vec![]);
    is_eq
}

fn cond_assert_fwire_eq(b: &mut R1csBuilder, cond: Bit, a: FWire, c: FWire) {
    let mut a_terms = Vec::with_capacity(1);
    if let Some(t) = cond.term(F::ONE) {
        a_terms.push(t);
    }
    b.constrain(a_terms, vec![(a.col, F::ONE), (c.col, -F::ONE)], vec![]);
}

fn cond_assert_fwire_const(b: &mut R1csBuilder, cond: Bit, a: FWire, expected: u8) {
    let mut a_terms = Vec::with_capacity(1);
    if let Some(t) = cond.term(F::ONE) {
        a_terms.push(t);
    }
    b.constrain(
        a_terms,
        vec![(a.col, F::ONE), (CONST_COL, -F::from_u8(expected))],
        vec![],
    );
}

/// 8-stage field-element barrel shifter: extracts `slice_len` consecutive bytes starting at
/// `off_bits` (8-bit LE offset `0..=255`) from `buf` (`MAX_TX_BYTES`, padded with zero beyond end).
/// Costs only ~`sum_{k=0..8} min(buf.len(), slice_len + (1<<k))` constraints (~750 for 81B slice)!
fn barrel_extract_fwires(
    b: &mut R1csBuilder,
    buf: &[FWire],
    off_bits: &[Bit; 8],
    slice_len: usize,
    zero_fw: FWire,
) -> Vec<FWire> {
    // Stage 7 (shift 128) down to Stage 0 (shift 1).
    // At stage s (shift = 1 << s), we only need `need = (slice_len + (1 << s) - 1).min(n)` outputs!
    let mut cur: Vec<FWire> = buf.to_vec();
    for s in (0..8).rev() {
        let shift = 1usize << s;
        let need = (slice_len + shift - 1).min(cur.len());
        let mut next = Vec::with_capacity(need);
        let sel = off_bits[s];
        for i in 0..need {
            let shifted = if i + shift < cur.len() {
                cur[i + shift]
            } else {
                zero_fw
            };
            next.push(fwire_choose(b, sel, shifted, cur[i]));
        }
        cur = next;
    }
    while cur.len() < slice_len {
        cur.push(zero_fw);
    }
    cur.truncate(slice_len);
    cur
}

// =============================================================================
// Circuit 1: `tl/chain-freshness/v2` (Real 80B Bitcoin Headers + PoW + Freshness)
// =============================================================================

/// Exact canonical Bitcoin compact target decoder matching `src/bitcoin_inclusion.rs::compact_target_unbounded`.
/// Enforces (when `active`): `sign == 0`, `4 <= size <= 32`, minimal canonicality (`m2 != 0 || m1 >= 0x80`),
/// `target_le <= SIGNET_POW_LIMIT_TARGET_LE`, and `hash_le <= target_le`.
fn enforce_header_pow_r1cs(
    b: &mut R1csBuilder,
    active: Bit,
    nbits: &[Byte],
    hash_le: &[Byte],
    pow_limit_le: &[Byte],
) {
    assert_eq!(nbits.len(), 4);
    assert_eq!(hash_le.len(), 32);
    let m0 = nbits[0];
    let m1 = nbits[1];
    let m2 = nbits[2];
    let size = nbits[3];

    // 1. Sign bit (bit 7 of m2) must be 0 when active.
    let sign_clear = b.bit_not(m2[7]);
    b.conditional_assert_true(active, sign_clear);

    // 2. Minimal canonicality: `(m2 != 0) || (m1[7] == 1)`.
    let m2_is_zero = b.bytes_eq_bit(&[m2], &R1csBuilder::constant_bytes(&[0]));
    let m2_nz = b.bit_not(m2_is_zero);
    let minimal = b.bit_or(m2_nz, m1[7]);
    b.conditional_assert_true(active, minimal);

    // 3. `4 <= size <= 32` via one-hot over `s in 4..=32`.
    let mut eq_size = [Bit::constant(false); 33];
    let mut size_ok = Bit::constant(false);
    for (s, slot) in eq_size.iter_mut().enumerate().skip(4) {
        let eq_s = b.bytes_eq_bit(&[size], &R1csBuilder::constant_bytes(&[s as u8]));
        *slot = eq_s;
        size_ok = b.bit_or(size_ok, eq_s);
    }
    b.conditional_assert_true(active, size_ok);

    // 4. Construct exact 32-byte `target_le`:
    //    `target_le[p]` = `m0` if `size == p+3`, `m1` if `size == p+2`, `m2` if `size == p+1`, else 0.
    let zero_b = R1csBuilder::constant_bytes(&[0])[0];
    let mut target_le = Vec::with_capacity(32);
    for p in 0..32 {
        let mut cur = zero_b;
        if p + 3 >= 4 && p + 3 <= 32 {
            cur = b.select_bytes(eq_size[p + 3], &[m0], &[cur])[0];
        }
        if p + 2 >= 4 && p + 2 <= 32 {
            cur = b.select_bytes(eq_size[p + 2], &[m1], &[cur])[0];
        }
        if p + 1 >= 4 && p < 32 {
            cur = b.select_bytes(eq_size[p + 1], &[m2], &[cur])[0];
        }
        target_le.push(cur);
    }

    // 5. Enforce `target_le <= SIGNET_POW_LIMIT_TARGET_LE` and `hash_le <= target_le` when `active`.
    //    Use masked operands (`active ? actual : zero`) so inactive slots trivially satisfy `0 <= target <= limit`.
    let zero32 = R1csBuilder::constant_bytes(&[0u8; 32]);
    let masked_target = b.select_bytes(active, &target_le, &zero32);
    let masked_hash = b.select_bytes(active, hash_le, &zero32);
    b.assert_ge_bytes_le(pow_limit_le, &masked_target);
    b.assert_ge_bytes_le(&masked_target, &masked_hash);
}

pub fn synth_chain_freshness_v2(
    public_record: &[u8],
    witness_bytes: &[u8],
) -> (
    spartan_whir::R1csShape<F>,
    spartan_whir::R1csWitness<F>,
    Vec<F>,
) {
    assert_eq!(public_record.len(), CHAIN_FRESHNESS_PUBLIC_LEN);
    assert_eq!(witness_bytes.len(), CHAIN_FRESHNESS_WITNESS_LEN);

    let mut b = R1csBuilder::new();
    let pub_w = b.input_bytes(public_record);
    b.bind_public_bytes(&pub_w, public_record);

    let dep_height = &pub_w[0..8];
    let dep_hash_disp = &pub_w[8..40];
    let prev_height = &pub_w[40..48];
    let prev_hash_disp = &pub_w[48..80];
    let ckpt_height = &pub_w[80..88];
    let ckpt_hash_disp = &pub_w[88..120];
    let tip_height = &pub_w[120..128];
    let tip_hash_disp = &pub_w[128..160];
    let tip_time = &pub_w[160..164];
    let expiry_height = &pub_w[164..172];
    let tx_locktime = &pub_w[172..176];
    let dep_merkle_pub = &pub_w[176..208];
    let ckpt_merkle_pub = &pub_w[208..240];

    let wit = b.input_bytes(witness_bytes);
    let conf_count = wit[MAX_CHAIN_HEADERS * 80];
    let fresh_delta = wit[MAX_CHAIN_HEADERS * 80 + 1];

    // 1. Validate `dep_height > 0`, `conf_count in 6..=8`, `fresh_delta in 0..=6`.
    b.assert_gt_bytes_le(
        dep_height,
        &R1csBuilder::constant_bytes(&0u64.to_le_bytes()),
    );

    let conf_eq6 = b.bytes_eq_bit(&[conf_count], &R1csBuilder::constant_bytes(&[6]));
    let conf_eq7 = b.bytes_eq_bit(&[conf_count], &R1csBuilder::constant_bytes(&[7]));
    let conf_eq8 = b.bytes_eq_bit(&[conf_count], &R1csBuilder::constant_bytes(&[8]));
    let conf_67 = b.bit_or(conf_eq6, conf_eq7);
    let conf_ok = b.bit_or(conf_67, conf_eq8);
    b.equal(conf_ok, Bit::constant(true));

    let mut fresh_eq = [Bit::constant(false); 7];
    let mut fresh_ok = Bit::constant(false);
    for (d, slot) in fresh_eq.iter_mut().enumerate() {
        let eq_d = b.bytes_eq_bit(&[fresh_delta], &R1csBuilder::constant_bytes(&[d as u8]));
        *slot = eq_d;
        fresh_ok = b.bit_or(fresh_ok, eq_d);
    }
    b.equal(fresh_ok, Bit::constant(true));

    // 2. Enforce exact height progression & live freshness bounds.
    let zero7 = R1csBuilder::constant_bytes(&[0u8; 7]);
    let mut conf_u64 = vec![conf_count];
    conf_u64.extend_from_slice(&zero7);
    let mut fresh_u64 = vec![fresh_delta];
    fresh_u64.extend_from_slice(&zero7);

    let exp_prev_h = b.add_u64_bytes(dep_height, &conf_u64);
    b.eq_bytes(prev_height, &exp_prev_h);
    let exp_ckpt_h = b.add_u64_bytes(
        prev_height,
        &R1csBuilder::constant_bytes(&1u64.to_le_bytes()),
    );
    b.eq_bytes(ckpt_height, &exp_ckpt_h);
    let exp_tip_h = b.add_u64_bytes(ckpt_height, &fresh_u64);
    b.eq_bytes(tip_height, &exp_tip_h);

    // `live_tip_height <= expiry_height`
    b.assert_ge_bytes_le(expiry_height, tip_height);

    // `500_000_000 <= tx_locktime < 1_036_870_912` AND `tx_locktime < live_tip_timestamp`
    b.assert_ge_bytes_le(
        tx_locktime,
        &R1csBuilder::constant_bytes(&500_000_000u32.to_le_bytes()),
    );
    b.assert_gt_bytes_le(
        &R1csBuilder::constant_bytes(&1_036_870_912u32.to_le_bytes()),
        tx_locktime,
    );
    b.assert_gt_bytes_le(tip_time, tx_locktime);

    // 3. Compute exact active indicators `tip_idx = conf_count + 1 + fresh_delta in 7..=15`.
    //    Build 1-hot `is_tip[idx]` for `idx in 0..16`.
    let mut is_tip = [Bit::constant(false); MAX_CHAIN_HEADERS];
    for (ci, &c_bit) in [(6usize, &conf_eq6), (7, &conf_eq7), (8, &conf_eq8)] {
        for (d, &f_bit) in fresh_eq.iter().enumerate() {
            let idx = ci + 1 + d;
            let both = b.bit_and(c_bit, f_bit);
            is_tip[idx] = b.bit_or(is_tip[idx], both);
        }
    }
    // `active[i] = (i <= tip_idx)`: compute backwards from `i = 15` down to `0`!
    let mut active = [Bit::constant(false); MAX_CHAIN_HEADERS];
    let mut seen_tip = Bit::constant(false);
    for i in (0..MAX_CHAIN_HEADERS).rev() {
        seen_tip = b.bit_or(seen_tip, is_tip[i]);
        active[i] = seen_tip;
    }

    // 4. Hash all 16 80-byte headers, check canonical PoW <= Signet limit, and check parent links.
    let pow_limit = R1csBuilder::constant_bytes(&SIGNET_POW_LIMIT_TARGET_LE);
    let mut hashes_le: Vec<Vec<Byte>> = Vec::with_capacity(MAX_CHAIN_HEADERS);
    for i in 0..MAX_CHAIN_HEADERS {
        let hdr = &wit[i * 80..(i + 1) * 80];
        let h_le = b.sha256d(hdr);
        enforce_header_pow_r1cs(&mut b, active[i], &hdr[72..76], &h_le, &pow_limit);
        if i > 0 {
            b.conditional_eq_bytes(active[i], &hdr[4..36], &hashes_le[i - 1]);
        }
        hashes_le.push(h_le);
    }

    // 5. Bind deposit (idx 0), prev (idx 6..=8), checkpoint (idx 7..=9), and live_tip (idx 7..=15).
    b.eq_bytes(&reverse_bytes(&hashes_le[0]), dep_hash_disp);
    b.eq_bytes(&wit[36..68], dep_merkle_pub);

    let prev_hash_le = {
        let tmp = b.select_bytes(conf_eq7, &hashes_le[7], &hashes_le[6]);
        b.select_bytes(conf_eq8, &hashes_le[8], &tmp)
    };
    b.eq_bytes(&reverse_bytes(&prev_hash_le), prev_hash_disp);

    let ckpt_hash_le = {
        let tmp = b.select_bytes(conf_eq7, &hashes_le[8], &hashes_le[7]);
        b.select_bytes(conf_eq8, &hashes_le[9], &tmp)
    };
    b.eq_bytes(&reverse_bytes(&ckpt_hash_le), ckpt_hash_disp);

    let ckpt_merkle = {
        let tmp = b.select_bytes(
            conf_eq7,
            &wit[8 * 80 + 36..8 * 80 + 68],
            &wit[7 * 80 + 36..7 * 80 + 68],
        );
        b.select_bytes(conf_eq8, &wit[9 * 80 + 36..9 * 80 + 68], &tmp)
    };
    b.eq_bytes(&ckpt_merkle, ckpt_merkle_pub);

    let mut sel_tip_hash = R1csBuilder::constant_bytes(&[0u8; 32]);
    let mut sel_tip_time = R1csBuilder::constant_bytes(&[0u8; 4]);
    for i in 7..MAX_CHAIN_HEADERS {
        sel_tip_hash = b.select_bytes(is_tip[i], &hashes_le[i], &sel_tip_hash);
        sel_tip_time = b.select_bytes(is_tip[i], &wit[i * 80 + 68..i * 80 + 72], &sel_tip_time);
    }
    b.eq_bytes(&reverse_bytes(&sel_tip_hash), tip_hash_disp);
    b.eq_bytes(&sel_tip_time, tip_time);

    b.finish()
}

// =============================================================================
// Circuit 2: `tl/block-inclusion/v2` (Real Bitcoin Wire Parser + Merkle + Batch)
// =============================================================================

struct ParsedOut {
    active: Bit,
    amount_fw: [FWire; 8],
    spk_len_fw: FWire,
    spk_fw: [FWire; 72],
    is_tl_opret: Bit,
}

struct ParsedTx {
    txid_wire: Vec<Byte>,
    vin0_prev_txid: Vec<Byte>,
    vin0_prev_vout: Vec<Byte>,
    outs: [ParsedOut; MAX_TX_OUTS],
}

/// Strictly parses a non-witness Bitcoin transaction (`<= max_tx_bytes`, `1..=2` inputs, `1..=4` outputs)
/// inside KoalaBear R1CS using the 8-stage field-wire barrel shifter, enforcing exact sequential
/// output offsets ending at `len - 4` (locktime) so zero inputs or outputs can be skipped or spoofed.
#[allow(clippy::too_many_arguments)]
fn parse_nonwitness_tx_r1cs(
    b: &mut R1csBuilder,
    rec: &[Byte],
    max_tx_bytes: usize,
    extract_spk_bytes: usize,
    detect_tl_opret: bool,
    active: Bit,
    must_be_coinbase: bool,
    zero_fw: FWire,
) -> ParsedTx {
    assert_eq!(rec.len(), max_tx_bytes + 2 + MAX_TX_OUTS);
    assert!(extract_spk_bytes <= 72);
    let padded_sha_len = (max_tx_bytes + 9).div_ceil(64) * 64;
    let raw = &rec[0..max_tx_bytes];
    let len_bytes = &rec[max_tx_bytes..max_tx_bytes + 2];
    let out_offs = &rec[max_tx_bytes + 2..max_tx_bytes + 2 + MAX_TX_OUTS];

    let len_bits = le_bits(len_bytes);
    let mut raw_sha = raw.to_vec();
    raw_sha.extend(R1csBuilder::constant_bytes(&vec![
        0u8;
        padded_sha_len
            - max_tx_bytes
    ]));
    let txid_wire = b.sha256d_varlen(&raw_sha, &len_bits);

    // Enforce `60 <= len <= max_tx_bytes` when active.
    let masked_len = b.select_bytes(
        active,
        len_bytes,
        &R1csBuilder::constant_bytes(&60u16.to_le_bytes()),
    );
    b.assert_ge_bytes_le(
        &R1csBuilder::constant_bytes(&(max_tx_bytes as u16).to_le_bytes()),
        &masked_len,
    );
    b.assert_ge_bytes_le(
        &masked_len,
        &R1csBuilder::constant_bytes(&60u16.to_le_bytes()),
    );

    let raw_fw: Vec<FWire> = raw.iter().map(|by| byte_to_fwire(b, by)).collect();

    // Check `vin_count` at byte 4 and compute exact `vout_start` (8-bit offset into `raw`).
    let vin_cnt_fw = raw_fw[4];
    let vin1 = fwire_eq_const_bit(b, vin_cnt_fw, 1);
    let vin2 = fwire_eq_const_bit(b, vin_cnt_fw, 2);
    let ss0_len_byte = raw[41];
    let ss0_len_fw = raw_fw[41];

    let vout_start_byte: Byte = if must_be_coinbase {
        b.conditional_assert_true(active, vin1);
        // Coinbase null prevout: `prev_txid == 0x00*32`, `prev_vout == 0xffffffff`
        b.conditional_eq_bytes(
            active,
            &raw[5..37],
            &R1csBuilder::constant_bytes(&[0u8; 32]),
        );
        b.conditional_eq_bytes(
            active,
            &raw[37..41],
            &R1csBuilder::constant_bytes(&[0xffu8; 4]),
        );
        // `2 <= scriptSig_len <= 100`
        let masked_ss =
            b.select_bytes(active, &[ss0_len_byte], &R1csBuilder::constant_bytes(&[2]))[0];
        b.assert_ge_bytes_le(
            &masked_ss_slice(&masked_ss),
            &R1csBuilder::constant_bytes(&[2]),
        );
        b.assert_ge_bytes_le(
            &R1csBuilder::constant_bytes(&[100]),
            &masked_ss_slice(&masked_ss),
        );
        // `vout_start = 46 + ss0_len`
        let sum_bits = add_bits_small(b, &ss0_len_byte, &R1csBuilder::constant_bytes(&[46])[0]);
        sum_bits.try_into().unwrap()
    } else {
        let vin_ok = b.bit_or(vin1, vin2);
        b.conditional_assert_true(active, vin_ok);
        // If `vin_count == 1`: `ss0_len <= 100`, `vout_start = 46 + ss0_len`.
        let active_v1 = b.bit_and(active, vin1);
        let masked_ss = b.select_bytes(
            active_v1,
            &[ss0_len_byte],
            &R1csBuilder::constant_bytes(&[0]),
        )[0];
        b.assert_ge_bytes_le(
            &R1csBuilder::constant_bytes(&[100]),
            &masked_ss_slice(&masked_ss),
        );
        // If `vin_count == 2`: enforce BOTH `raw[41] == 0` AND `raw[82] == 0`, `vout_start = 87`.
        let active_v2 = b.bit_and(active, vin2);
        cond_assert_fwire_const(b, active_v2, ss0_len_fw, 0);
        cond_assert_fwire_const(b, active_v2, raw_fw[82], 0);
        let vs1: Byte = add_bits_small(b, &ss0_len_byte, &R1csBuilder::constant_bytes(&[46])[0])
            .try_into()
            .unwrap();
        let vs2 = R1csBuilder::constant_bytes(&[87])[0];
        b.select_bytes(vin2, &[vs2], &[vs1])[0]
    };

    // Read `vout_count = raw[vout_start]` via barrel shifter (1-byte slice!).
    let vout_count_fw = barrel_extract_fwires(b, &raw_fw, &vout_start_byte, 1, zero_fw)[0];
    let vc1 = fwire_eq_const_bit(b, vout_count_fw, 1);
    let vc2 = fwire_eq_const_bit(b, vout_count_fw, 2);
    let vc3 = fwire_eq_const_bit(b, vout_count_fw, 3);
    let vc4 = fwire_eq_const_bit(b, vout_count_fw, 4);
    let vc12 = b.bit_or(vc1, vc2);
    let vc34 = b.bit_or(vc3, vc4);
    let vc_ok = b.bit_or(vc12, vc34);
    b.conditional_assert_true(active, vc_ok);

    // `out_active[k]` for `k = 0..4`:
    let ge2 = b.bit_or(vc2, vc34);
    let out_active = [
        active,
        b.bit_and(active, ge2),
        b.bit_and(active, vc34),
        b.bit_and(active, vc4),
    ];

    // Enforce `out_offs[0] == vout_start + 1` (when active).
    let vout_start_fw = byte_to_fwire(b, &vout_start_byte);
    let out_off_fws: [FWire; MAX_TX_OUTS] = std::array::from_fn(|k| byte_to_fwire(b, &out_offs[k]));
    {
        let mut a_terms = Vec::with_capacity(1);
        if let Some(t) = active.term(F::ONE) {
            a_terms.push(t);
        }
        b.constrain(
            a_terms,
            vec![
                (out_off_fws[0].col, F::ONE),
                (vout_start_fw.col, -F::ONE),
                (CONST_COL, -F::ONE),
            ],
            vec![],
        );
    }

    let mut outs_vec = Vec::with_capacity(MAX_TX_OUTS);
    for k in 0..MAX_TX_OUTS {
        let slice = barrel_extract_fwires(b, &raw_fw, &out_offs[k], 9 + extract_spk_bytes, zero_fw);
        let amount_fw: [FWire; 8] = slice[0..8].try_into().unwrap();
        let spk_len_fw = slice[8];
        let mut spk_fw = [zero_fw; 72];
        spk_fw[..extract_spk_bytes].copy_from_slice(&slice[9..9 + extract_spk_bytes]);

        // Enforce `spk_len <= 72` when `out_active[k]` (so 1-byte varint & fits in `spk_fw[72]`).
        let spk_len_byte = fwire_to_byte(b, spk_len_fw);
        let masked_sl = b.select_bytes(
            out_active[k],
            &[spk_len_byte],
            &R1csBuilder::constant_bytes(&[0]),
        )[0];
        b.assert_ge_bytes_le(
            &R1csBuilder::constant_bytes(&[72]),
            &masked_ss_slice(&masked_sl),
        );

        // Enforce exact sequential offset progression (in KoalaBear field, max value < 256, zero wrap!):
        // `next_off == out_offs[k] + out_active[k] * (9 + spk_len)`
        let step_v = if out_active[k].value {
            F::from_u32(9 + spk_len_fw.u8_val as u32)
        } else {
            F::ZERO
        };
        let step_w = b.alloc_wire(step_v);
        {
            let mut a_t = Vec::with_capacity(1);
            if let Some(t) = out_active[k].term(F::ONE) {
                a_t.push(t);
            }
            b.constrain(
                a_t,
                vec![(spk_len_fw.col, F::ONE), (CONST_COL, F::from_u32(9))],
                vec![(step_w, F::ONE)],
            );
        }
        if k + 1 < MAX_TX_OUTS {
            let mut a_t = Vec::with_capacity(1);
            if let Some(t) = active.term(F::ONE) {
                a_t.push(t);
            }
            b.constrain(
                a_t,
                vec![
                    (out_off_fws[k + 1].col, F::ONE),
                    (out_off_fws[k].col, -F::ONE),
                    (step_w, -F::ONE),
                ],
                vec![],
            );
        } else {
            // Final completeness check: `out_offs[3] + step_3 + 4 == len` (when active)!
            let len_lo_fw = byte_to_fwire(b, &len_bytes[0]);
            let mut a_t = Vec::with_capacity(1);
            if let Some(t) = active.term(F::ONE) {
                a_t.push(t);
            }
            b.constrain(
                a_t,
                vec![
                    (out_off_fws[3].col, F::ONE),
                    (step_w, F::ONE),
                    (CONST_COL, F::from_u32(4)),
                    (len_lo_fw.col, -F::ONE),
                ],
                vec![],
            );
        }

        // Anti-censorship TradeLayer OP_RETURN detector (only needed on checkpoint block txs):
        let is_tl_opret = if detect_tl_opret {
            let is_opret = fwire_eq_const_bit(b, spk_fw[0], 0x6a);
            let direct_t = fwire_eq_const_bit(b, spk_fw[2], b't');
            let direct_l = fwire_eq_const_bit(b, spk_fw[3], b'l');
            let direct_tl = b.bit_and(direct_t, direct_l);
            let is_pd1 = fwire_eq_const_bit(b, spk_fw[1], 0x4c);
            let pd1_t = fwire_eq_const_bit(b, spk_fw[3], b't');
            let pd1_l = fwire_eq_const_bit(b, spk_fw[4], b'l');
            let pd1_tl_inner = b.bit_and(pd1_t, pd1_l);
            let pd1_tl = b.bit_and(is_pd1, pd1_tl_inner);
            let any_tl_magic = b.bit_or(direct_tl, pd1_tl);
            let sl_lt4 = {
                let e0 = fwire_eq_const_bit(b, spk_len_fw, 0);
                let e1 = fwire_eq_const_bit(b, spk_len_fw, 1);
                let e2 = fwire_eq_const_bit(b, spk_len_fw, 2);
                let e3 = fwire_eq_const_bit(b, spk_len_fw, 3);
                let e01 = b.bit_or(e0, e1);
                let e23 = b.bit_or(e2, e3);
                b.bit_or(e01, e23)
            };
            let sl_ge4 = b.bit_not(sl_lt4);
            let opret_and_len = b.bit_and(is_opret, sl_ge4);
            let tl_magic_ok = b.bit_and(opret_and_len, any_tl_magic);
            b.bit_and(out_active[k], tl_magic_ok)
        } else {
            Bit::constant(false)
        };

        outs_vec.push(ParsedOut {
            active: out_active[k],
            amount_fw,
            spk_len_fw,
            spk_fw,
            is_tl_opret,
        });
    }

    ParsedTx {
        txid_wire,
        vin0_prev_txid: raw[5..37].to_vec(),
        vin0_prev_vout: raw[37..41].to_vec(),
        outs: outs_vec.try_into().ok().unwrap(),
    }
}

fn add_bits_small(b: &mut R1csBuilder, a: &[Bit], c: &[Bit]) -> Vec<Bit> {
    assert_eq!(a.len(), c.len());
    assert!(a.len() <= 16);
    let mut a16 = a.to_vec();
    let mut c16 = c.to_vec();
    a16.resize(16, Bit::constant(false));
    c16.resize(16, Bit::constant(false));
    let s16 = b.add_mod(&[a16, c16]);
    s16[..a.len()].to_vec()
}

fn masked_ss_slice(b: &Byte) -> [Byte; 1] {
    [*b]
}

fn select_out_fwires(
    b: &mut R1csBuilder,
    idx_fw: FWire,
    outs: &[ParsedOut; MAX_TX_OUTS],
    active_check: Bit,
) -> (Bit, [FWire; 8], FWire, [FWire; 72], Bit) {
    let e0 = fwire_eq_const_bit(b, idx_fw, 0);
    let e1 = fwire_eq_const_bit(b, idx_fw, 1);
    let e2 = fwire_eq_const_bit(b, idx_fw, 2);
    let e3 = fwire_eq_const_bit(b, idx_fw, 3);
    let e01 = b.bit_or(e0, e1);
    let e23 = b.bit_or(e2, e3);
    let idx_ok = b.bit_or(e01, e23);
    b.conditional_assert_true(active_check, idx_ok);

    let sel_bit = |b: &mut R1csBuilder, vals: [Bit; 4]| -> Bit {
        let t1 = b.choose(e1, vals[1], vals[0]);
        let t2 = b.choose(e2, vals[2], t1);
        b.choose(e3, vals[3], t2)
    };
    let sel_fw = |b: &mut R1csBuilder, vals: [FWire; 4]| -> FWire {
        let t1 = fwire_choose(b, e1, vals[1], vals[0]);
        let t2 = fwire_choose(b, e2, vals[2], t1);
        fwire_choose(b, e3, vals[3], t2)
    };

    let out_act = sel_bit(
        b,
        [
            outs[0].active,
            outs[1].active,
            outs[2].active,
            outs[3].active,
        ],
    );
    b.conditional_assert_true(active_check, out_act);

    let amt: [FWire; 8] = std::array::from_fn(|j| {
        sel_fw(
            b,
            [
                outs[0].amount_fw[j],
                outs[1].amount_fw[j],
                outs[2].amount_fw[j],
                outs[3].amount_fw[j],
            ],
        )
    });
    let spk_len = sel_fw(
        b,
        [
            outs[0].spk_len_fw,
            outs[1].spk_len_fw,
            outs[2].spk_len_fw,
            outs[3].spk_len_fw,
        ],
    );
    let spk: [FWire; 72] = std::array::from_fn(|j| {
        sel_fw(
            b,
            [
                outs[0].spk_fw[j],
                outs[1].spk_fw[j],
                outs[2].spk_fw[j],
                outs[3].spk_fw[j],
            ],
        )
    });
    let is_tl = sel_bit(
        b,
        [
            outs[0].is_tl_opret,
            outs[1].is_tl_opret,
            outs[2].is_tl_opret,
            outs[3].is_tl_opret,
        ],
    );
    (out_act, amt, spk_len, spk, is_tl)
}

/// Exact non-malleable depth-4 Bitcoin Merkle branch (CVE-2012-2459 safe, matching `src/bitcoin_inclusion.rs`).
fn enforce_deposit_merkle_r1cs(
    b: &mut R1csBuilder,
    leaf_txid_wire: &[Byte],
    tx_index: Byte,
    tx_count: Byte,
    siblings: &[Byte],
    expected_root: &[Byte],
) {
    assert_eq!(siblings.len(), MAX_DEP_MERKLE_DEPTH * 32);
    // Enforce `1 <= tx_count <= 16` and `tx_index < tx_count`.
    b.assert_ge_bytes_le(&[tx_count], &R1csBuilder::constant_bytes(&[1]));
    b.assert_ge_bytes_le(&R1csBuilder::constant_bytes(&[16]), &[tx_count]);
    b.assert_gt_bytes_le(&[tx_count], &[tx_index]);

    let mut cur = leaf_txid_wire.to_vec();
    let mut idx_bits = tx_index[..5].to_vec();
    let mut cnt_bits = tx_count[..5].to_vec();
    let one5 = [
        Bit::constant(true),
        Bit::constant(false),
        Bit::constant(false),
        Bit::constant(false),
        Bit::constant(false),
    ];

    for level in 0..MAX_DEP_MERKLE_DEPTH {
        let sib = &siblings[level * 32..(level + 1) * 32];
        // Level is active iff `cnt > 1`.
        let cnt_is_1 = b.bytes_eq_bit(
            &[[
                cnt_bits[0],
                cnt_bits[1],
                cnt_bits[2],
                cnt_bits[3],
                cnt_bits[4],
                Bit::constant(false),
                Bit::constant(false),
                Bit::constant(false),
            ]],
            &R1csBuilder::constant_bytes(&[1]),
        );
        let level_active = b.bit_not(cnt_is_1);

        // `actual_sibling_exists = (idx % 2 == 1) || (idx + 1 < cnt)`.
        let idx_odd = idx_bits[0];
        let idx_plus_1 = add_bits_small(b, &idx_bits, &one5);
        // `idx + 1 < cnt` iff NOT `idx + 1 == cnt` (since `idx < cnt`, `idx + 1 <= cnt` always holds!).
        let idx_p1_eq_cnt = {
            let mut acc = Bit::constant(true);
            for bi in 0..5 {
                let n_b = b.bit_not(cnt_bits[bi]);
                let eq_i = b.choose(idx_plus_1[bi], cnt_bits[bi], n_b);
                acc = b.bit_and(acc, eq_i);
            }
            acc
        };
        let idx_p1_lt_cnt = b.bit_not(idx_p1_eq_cnt);
        let actual_sib = b.bit_or(idx_odd, idx_p1_lt_cnt);
        let sib_eq_cur = b.bytes_eq_bit(sib, &cur);

        // If `level_active && !actual_sib`: MUST have `sib == cur` (odd-level tail duplicate).
        let not_actual = b.bit_not(actual_sib);
        let must_dup = b.bit_and(level_active, not_actual);
        b.conditional_assert_true(must_dup, sib_eq_cur);

        // If `level_active && actual_sib`: MUST have `sib != cur` (CVE-2012-2459 non-malleability!).
        let must_diff = b.bit_and(level_active, actual_sib);
        let sib_neq_cur = b.bit_not(sib_eq_cur);
        b.conditional_assert_true(must_diff, sib_neq_cur);

        let left = b.select_bytes(idx_odd, sib, &cur);
        let right = b.select_bytes(idx_odd, &cur, sib);
        let parent = b.sha256d(&[left, right].concat());
        cur = b.select_bytes(level_active, &parent, &cur);

        // `idx = idx >> 1`, `cnt = (cnt + 1) >> 1` (preserving `cnt == 1` when already 1).
        let next_idx = [
            idx_bits[1],
            idx_bits[2],
            idx_bits[3],
            idx_bits[4],
            Bit::constant(false),
        ];
        let cnt_plus_1 = add_bits_small(b, &cnt_bits, &one5);
        let next_cnt = [
            cnt_plus_1[1],
            cnt_plus_1[2],
            cnt_plus_1[3],
            cnt_plus_1[4],
            Bit::constant(false),
        ];
        idx_bits = (0..5)
            .map(|bi| b.choose(level_active, next_idx[bi], idx_bits[bi]))
            .collect();
        cnt_bits = (0..5)
            .map(|bi| b.choose(level_active, next_cnt[bi], cnt_bits[bi]))
            .collect();
    }

    b.eq_bytes(&cur, expected_root);
}

pub fn synth_block_inclusion_v2(
    public_record: &[u8],
    witness_bytes: &[u8],
) -> (
    spartan_whir::R1csShape<F>,
    spartan_whir::R1csWitness<F>,
    Vec<F>,
) {
    synth_block_inclusion_inner(public_record, witness_bytes, false)
}

/// V3 Bitcoin L1 block inclusion circuit extending `tl/block-inclusion/v2` with exact
/// on-chain `tlK2` clearing-settlement OP_RETURN parsing (`op_code = 5`) and `vin[0]`
/// parent-tx counterparty authentication while preserving all anti-censorship & Merkle proofs.
pub fn synth_clearing_inclusion_v3(
    public_record: &[u8],
    witness_bytes: &[u8],
) -> (
    spartan_whir::R1csShape<F>,
    spartan_whir::R1csWitness<F>,
    Vec<F>,
) {
    synth_block_inclusion_inner(public_record, witness_bytes, true)
}

fn synth_block_inclusion_inner(
    public_record: &[u8],
    witness_bytes: &[u8],
    allow_clearing_v3: bool,
) -> (
    spartan_whir::R1csShape<F>,
    spartan_whir::R1csWitness<F>,
    Vec<F>,
) {
    assert_eq!(public_record.len(), BLOCK_INCLUSION_PUBLIC_LEN);
    assert_eq!(witness_bytes.len(), BLOCK_INCLUSION_WITNESS_LEN);

    let mut b = R1csBuilder::new();
    let pub_w = b.input_bytes(public_record);
    b.bind_public_bytes(&pub_w, public_record);

    let dep_merkle_root = &pub_w[0..32];
    let ckpt_merkle_root = &pub_w[32..64];
    let dep_coin = &pub_w[64..142]; // txid_wire[32] || vout[4] || sats[8] || spk[34]
    let guard_coin = &pub_w[142..220];
    let batch_digest_pub = &pub_w[220..252];

    let wit = b.input_bytes(witness_bytes);
    let mut off = 0usize;
    let dep_tx_rec = &wit[off..off + DEP_TX_WIT_REC_LEN];
    off += DEP_TX_WIT_REC_LEN;
    let dep_tx_idx = wit[off];
    let dep_tx_cnt = wit[off + 1];
    off += 2;
    let dep_siblings = &wit[off..off + MAX_DEP_MERKLE_DEPTH * 32];
    off += MAX_DEP_MERKLE_DEPTH * 32;

    let ckpt_tx_cnt = wit[off];
    off += 1;
    let mut ckpt_recs = [&wit[0..0]; 4];
    for slot in &mut ckpt_recs {
        *slot = &wit[off..off + BLOCK_TX_WIT_REC_LEN];
        off += BLOCK_TX_WIT_REC_LEN;
    }
    let mut slot_ops = [wit[0]; 3];
    let mut slot_tl_idx = [wit[0]; 3];
    let mut parent_recs = [&wit[0..0]; 3];
    for s in 0..3 {
        slot_ops[s] = wit[off];
        slot_tl_idx[s] = wit[off + 1];
        off += 2;
        parent_recs[s] = &wit[off..off + BLOCK_TX_WIT_REC_LEN];
        off += BLOCK_TX_WIT_REC_LEN;
    }
    assert_eq!(off, BLOCK_INCLUSION_WITNESS_LEN);

    let zero_fw = fwire_const(&mut b, 0);

    // 1. Parse deposit tx, verify TXID == deposit.txid == guard.txid, extract both outputs, verify Merkle branch!
    let dep_tx = parse_nonwitness_tx_r1cs(
        &mut b,
        dep_tx_rec,
        MAX_DEP_TX_BYTES,
        34,
        false,
        Bit::constant(true),
        false,
        zero_fw,
    );
    b.eq_bytes(&dep_tx.txid_wire, &dep_coin[0..32]);
    b.eq_bytes(&dep_tx.txid_wire, &guard_coin[0..32]);
    // Both deposit and guardian vouts fit in byte 0 (< 4) and are distinct.
    b.constant_equal(&dep_coin[33..36], &[0, 0, 0]);
    b.constant_equal(&guard_coin[33..36], &[0, 0, 0]);
    b.assert_bytes_neq(&dep_coin[32..36], &guard_coin[32..36]);

    let dep_vout_fw = byte_to_fwire(&mut b, &dep_coin[32]);
    let (_, d_amt, d_slen, d_spk, _) =
        select_out_fwires(&mut b, dep_vout_fw, &dep_tx.outs, Bit::constant(true));
    for j in 0..8 {
        let exp_fw = byte_to_fwire(&mut b, &dep_coin[36 + j]);
        cond_assert_fwire_eq(&mut b, Bit::constant(true), d_amt[j], exp_fw);
    }
    cond_assert_fwire_const(&mut b, Bit::constant(true), d_slen, 34);
    for j in 0..34 {
        let exp_fw = byte_to_fwire(&mut b, &dep_coin[44 + j]);
        cond_assert_fwire_eq(&mut b, Bit::constant(true), d_spk[j], exp_fw);
    }

    let guard_vout_fw = byte_to_fwire(&mut b, &guard_coin[32]);
    let (_, g_amt, g_slen, g_spk, _) =
        select_out_fwires(&mut b, guard_vout_fw, &dep_tx.outs, Bit::constant(true));
    for j in 0..8 {
        let exp_fw = byte_to_fwire(&mut b, &guard_coin[36 + j]);
        cond_assert_fwire_eq(&mut b, Bit::constant(true), g_amt[j], exp_fw);
    }
    cond_assert_fwire_const(&mut b, Bit::constant(true), g_slen, 34);
    for j in 0..34 {
        let exp_fw = byte_to_fwire(&mut b, &guard_coin[44 + j]);
        cond_assert_fwire_eq(&mut b, Bit::constant(true), g_spk[j], exp_fw);
    }

    enforce_deposit_merkle_r1cs(
        &mut b,
        &dep_tx.txid_wire,
        dep_tx_idx,
        dep_tx_cnt,
        dep_siblings,
        dep_merkle_root,
    );

    // 2. Parse ALL 1..=4 transactions in the complete checkpoint block!
    let tc1 = b.bytes_eq_bit(&[ckpt_tx_cnt], &R1csBuilder::constant_bytes(&[1]));
    let tc2 = b.bytes_eq_bit(&[ckpt_tx_cnt], &R1csBuilder::constant_bytes(&[2]));
    let tc3 = b.bytes_eq_bit(&[ckpt_tx_cnt], &R1csBuilder::constant_bytes(&[3]));
    let tc4 = b.bytes_eq_bit(&[ckpt_tx_cnt], &R1csBuilder::constant_bytes(&[4]));
    let tc12 = b.bit_or(tc1, tc2);
    let tc34 = b.bit_or(tc3, tc4);
    let tc_ok = b.bit_or(tc12, tc34);
    b.equal(tc_ok, Bit::constant(true));

    let slot_active = [Bit::constant(true), b.bit_or(tc2, tc34), tc34, tc4];

    let tx0 = parse_nonwitness_tx_r1cs(
        &mut b,
        ckpt_recs[0],
        MAX_BLOCK_TX_BYTES,
        6,
        true,
        slot_active[0],
        true,
        zero_fw,
    );
    let tx1 = parse_nonwitness_tx_r1cs(
        &mut b,
        ckpt_recs[1],
        MAX_BLOCK_TX_BYTES,
        72,
        true,
        slot_active[1],
        false,
        zero_fw,
    );
    let tx2 = parse_nonwitness_tx_r1cs(
        &mut b,
        ckpt_recs[2],
        MAX_BLOCK_TX_BYTES,
        72,
        true,
        slot_active[2],
        false,
        zero_fw,
    );
    let tx3 = parse_nonwitness_tx_r1cs(
        &mut b,
        ckpt_recs[3],
        MAX_BLOCK_TX_BYTES,
        72,
        true,
        slot_active[3],
        false,
        zero_fw,
    );
    let txs = [tx0, tx1, tx2, tx3];

    // Enforce pairwise distinct txids for all active slots!
    for i in 0..4 {
        for j in (i + 1)..4 {
            let both_act = b.bit_and(slot_active[i], slot_active[j]);
            let eq_ij = b.bytes_eq_bit(&txs[i].txid_wire, &txs[j].txid_wire);
            let neq_ij = b.bit_not(eq_ij);
            b.conditional_assert_true(both_act, neq_ij);
        }
    }

    // Complete exact Bitcoin Merkle root over `tx[0..ckpt_tx_cnt]`:
    //   n==1: h0
    //   n==2: SHA256d(h0 || h1)
    //   n==3: SHA256d(SHA256d(h0 || h1) || SHA256d(h2 || h2))
    //   n==4: SHA256d(SHA256d(h0 || h1) || SHA256d(h2 || h3))
    let l0 = b.sha256d(&[txs[0].txid_wire.clone(), txs[1].txid_wire.clone()].concat());
    let r2 = b.select_bytes(tc4, &txs[3].txid_wire, &txs[2].txid_wire);
    let l1 = b.sha256d(&[txs[2].txid_wire.clone(), r2].concat());
    let root34 = b.sha256d(&[l0.clone(), l1].concat());
    let root12 = b.select_bytes(tc2, &l0, &txs[0].txid_wire);
    let computed_ckpt_merkle = b.select_bytes(tc34, &root34, &root12);
    b.eq_bytes(&computed_ckpt_merkle, ckpt_merkle_root);

    // 3. Build canonical 118-byte `TxSlotSummary` for all 4 slots + anti-censorship + parent auth!
    let mut batch_pre = R1csBuilder::constant_bytes(b"TL-BLOCK-TX-BATCH-V2|");
    batch_pre.push(ckpt_tx_cnt);
    batch_pre.extend(R1csBuilder::constant_bytes(&[0u8; 3]));

    // Slot 0 (coinbase): MUST have zero TL OP_RETURN outputs!
    for k in 0..MAX_TX_OUTS {
        let not_tl = b.bit_not(txs[0].outs[k].is_tl_opret);
        b.equal(not_tl, Bit::constant(true));
    }
    // Encode slot 0: active=1, op=0, txid_display=rev(tx0.txid_wire), zeros[84]
    batch_pre.extend(R1csBuilder::constant_bytes(&[1, 0]));
    batch_pre.extend(reverse_bytes(&txs[0].txid_wire));
    batch_pre.extend(R1csBuilder::constant_bytes(&[0u8; 84]));

    let zero22 = R1csBuilder::constant_bytes(&[0u8; 22]);
    let zero32 = R1csBuilder::constant_bytes(&[0u8; 32]);
    let zero8 = R1csBuilder::constant_bytes(&[0u8; 8]);
    let zero118 = R1csBuilder::constant_bytes(&[0u8; 118]);

    // Slots 1..4:
    for s in 1..4 {
        let act = slot_active[s];
        let op_b = slot_ops[s - 1];
        let op0 = b.bytes_eq_bit(&[op_b], &R1csBuilder::constant_bytes(&[0]));
        let op1 = b.bytes_eq_bit(&[op_b], &R1csBuilder::constant_bytes(&[1]));
        let op2 = b.bytes_eq_bit(&[op_b], &R1csBuilder::constant_bytes(&[2]));
        let op3 = b.bytes_eq_bit(&[op_b], &R1csBuilder::constant_bytes(&[3]));
        let op4 = b.bytes_eq_bit(&[op_b], &R1csBuilder::constant_bytes(&[4]));
        let op01 = b.bit_or(op0, op1);
        let op23 = b.bit_or(op2, op3);
        let op0123 = b.bit_or(op01, op23);
        let op01234 = b.bit_or(op0123, op4);
        let op5 = if allow_clearing_v3 {
            b.bytes_eq_bit(&[op_b], &R1csBuilder::constant_bytes(&[5]))
        } else {
            Bit::constant(false)
        };
        let op_ok = if allow_clearing_v3 {
            b.bit_or(op01234, op5)
        } else {
            op01234
        };
        b.conditional_assert_true(act, op_ok);

        let not_op0 = b.bit_not(op0);
        let is_tl_op = b.bit_and(act, not_op0);
        let is_non_tl = b.bit_and(act, op0);
        let is_send = b.bit_and(act, op1);
        let is_redeem = b.bit_and(act, op2);
        let is_fee = b.bit_and(act, op3);
        let is_issue = b.bit_and(act, op4);
        let is_clear = if allow_clearing_v3 {
            b.bit_and(act, op5)
        } else {
            Bit::constant(false)
        };

        // Count TL OP_RETURN outputs in `txs[s]`:
        // - If `NonTl`: MUST be 0 (anti-censorship!)
        // - If TL op: MUST be 1 (no ambiguous multi-carrier tx!), and `slot_tl_idx` selects it!
        let mut tl_cnt_expr = Vec::with_capacity(5);
        for k in 0..MAX_TX_OUTS {
            if let Some(t) = txs[s].outs[k].is_tl_opret.term(F::ONE) {
                tl_cnt_expr.push(t);
            }
        }
        // `is_non_tl * (sum is_tl_opret) == 0`
        {
            let mut a_t = Vec::with_capacity(1);
            if let Some(t) = is_non_tl.term(F::ONE) {
                a_t.push(t);
            }
            b.constrain(a_t, tl_cnt_expr.clone(), vec![]);
        }
        // `is_tl_op * (sum is_tl_opret - 1) == 0`
        {
            let mut a_t = Vec::with_capacity(1);
            if let Some(t) = is_tl_op.term(F::ONE) {
                a_t.push(t);
            }
            let mut b_t = tl_cnt_expr;
            b_t.push((CONST_COL, -F::ONE));
            b.constrain(a_t, b_t, vec![]);
        }

        let tl_idx_fw = byte_to_fwire(&mut b, &slot_tl_idx[s - 1]);
        let (_, _, tl_slen, tl_spk, tl_is_opret) =
            select_out_fwires(&mut b, tl_idx_fw, &txs[s].outs, is_tl_op);
        b.conditional_assert_true(is_tl_op, tl_is_opret);

        // Common header checks on selected TL OP_RETURN output:
        // `spk[0] == 0x6a`, `spk[2] == 't'`, `spk[3] == 'l'`, `spk[5] == '2'`, `spk[6..10] == be32(164)`
        cond_assert_fwire_const(&mut b, is_tl_op, tl_spk[0], 0x6a);
        cond_assert_fwire_const(&mut b, is_tl_op, tl_spk[2], b't');
        cond_assert_fwire_const(&mut b, is_tl_op, tl_spk[3], b'l');
        cond_assert_fwire_const(&mut b, is_tl_op, tl_spk[5], b'2');
        cond_assert_fwire_const(&mut b, is_tl_op, tl_spk[6], 0x00);
        cond_assert_fwire_const(&mut b, is_tl_op, tl_spk[7], 0x00);
        cond_assert_fwire_const(&mut b, is_tl_op, tl_spk[8], 0x00);
        cond_assert_fwire_const(
            &mut b,
            is_tl_op,
            tl_spk[9],
            SIGNET_GENERAL_PROPERTY_ID as u8,
        );

        // Per-opcode length, pushbyte, tag byte `spk[4]`, and flags==0 checks:
        // - Send (`tlS2`): spk_len=41, push=0x27 (39), tag='S', recipient=spk[10..32], amt=spk[32..40], flags=spk[40]==0
        cond_assert_fwire_const(&mut b, is_send, tl_slen, 41);
        cond_assert_fwire_const(&mut b, is_send, tl_spk[1], 39);
        cond_assert_fwire_const(&mut b, is_send, tl_spk[4], b'S');
        cond_assert_fwire_const(&mut b, is_send, tl_spk[40], 0);

        // - Redeem (`tlR2`): spk_len=51, push=0x31 (49), tag='R', receipt_id=spk[10..42], amt=spk[42..50], flags=spk[50]==0
        cond_assert_fwire_const(&mut b, is_redeem, tl_slen, 51);
        cond_assert_fwire_const(&mut b, is_redeem, tl_spk[1], 49);
        cond_assert_fwire_const(&mut b, is_redeem, tl_spk[4], b'R');
        cond_assert_fwire_const(&mut b, is_redeem, tl_spk[50], 0);

        // - FeeSink (`tlF2`): spk_len=19, push=0x11 (17), tag='F', amt=spk[10..18], flags=spk[18]==0
        cond_assert_fwire_const(&mut b, is_fee, tl_slen, 19);
        cond_assert_fwire_const(&mut b, is_fee, tl_spk[1], 17);
        cond_assert_fwire_const(&mut b, is_fee, tl_spk[4], b'F');
        cond_assert_fwire_const(&mut b, is_fee, tl_spk[18], 0);

        // - Issue (`tlI2`): spk_len=72, push=0x46 (70), tag='I', receipt_id=spk[10..42], recipient=spk[42..64], amt=spk[64..72]
        cond_assert_fwire_const(&mut b, is_issue, tl_slen, 72);
        cond_assert_fwire_const(&mut b, is_issue, tl_spk[1], 70);
        cond_assert_fwire_const(&mut b, is_issue, tl_spk[4], b'I');

        // - ClearingSettle (`tlK2`, V3 only): spk_len=72, push=0x46 (70), tag='K',
        //   long=spk[10..32], short=spk[32..54], contract_id=spk[54..58], open=spk[58..62],
        //   close=spk[62..66], qty=spk[66..70], flags=spk[70..72]==0.
        if allow_clearing_v3 {
            cond_assert_fwire_const(&mut b, is_clear, tl_slen, 72);
            cond_assert_fwire_const(&mut b, is_clear, tl_spk[1], 70);
            cond_assert_fwire_const(&mut b, is_clear, tl_spk[4], b'K');
            cond_assert_fwire_const(&mut b, is_clear, tl_spk[70], 0);
            cond_assert_fwire_const(&mut b, is_clear, tl_spk[71], 0);
        }

        // Parent transaction sender authentication for `Send`, `Redeem`, `FeeSink` (and `ClearingSettle` in V3)!
        let needs_parent = {
            let sr = b.bit_or(is_send, is_redeem);
            let srf = b.bit_or(sr, is_fee);
            if allow_clearing_v3 {
                b.bit_or(srf, is_clear)
            } else {
                srf
            }
        };
        let parent_tx = parse_nonwitness_tx_r1cs(
            &mut b,
            parent_recs[s - 1],
            MAX_BLOCK_TX_BYTES,
            22,
            false,
            needs_parent,
            false,
            zero_fw,
        );
        b.conditional_eq_bytes(needs_parent, &parent_tx.txid_wire, &txs[s].vin0_prev_txid);
        // `vin0_prev_vout` must be `< 4` (upper 3 bytes == 0).
        b.conditional_eq_bytes(
            needs_parent,
            &txs[s].vin0_prev_vout[1..4],
            &R1csBuilder::constant_bytes(&[0, 0, 0]),
        );
        let p_vout_fw = byte_to_fwire(&mut b, &txs[s].vin0_prev_vout[0]);
        let (_, _, p_slen, p_spk, _) =
            select_out_fwires(&mut b, p_vout_fw, &parent_tx.outs, needs_parent);
        cond_assert_fwire_const(&mut b, needs_parent, p_slen, 22);
        cond_assert_fwire_const(&mut b, needs_parent, p_spk[0], 0x00);
        cond_assert_fwire_const(&mut b, needs_parent, p_spk[1], 0x14);

        let parent_sender_bytes: Vec<Byte> =
            (0..22).map(|j| fwire_to_byte(&mut b, p_spk[j])).collect();
        let tl_spk_bytes: Vec<Byte> = (10..72).map(|j| fwire_to_byte(&mut b, tl_spk[j])).collect();
        // Map `tl_spk_bytes[idx - 10] == tl_spk[idx]` for clean indexing:
        let send_rcpt = &tl_spk_bytes[0..22]; // spk[10..32]
        let send_amt = &tl_spk_bytes[22..30]; // spk[32..40]
        let redeem_rid = &tl_spk_bytes[0..32]; // spk[10..42]
        let redeem_amt = &tl_spk_bytes[32..40]; // spk[42..50]
        let fee_amt = &tl_spk_bytes[0..8]; // spk[10..18]
        let issue_rid = &tl_spk_bytes[0..32]; // spk[10..42]
        let issue_rcpt = &tl_spk_bytes[32..54]; // spk[42..64]
        let issue_amt = &tl_spk_bytes[54..62]; // spk[64..72]

        // Assemble canonical 118-byte `TxSlotSummary` matching `encode_general_tx_slot`:
        // [0]=1, [1]=op, [2..34]=txid_display, [34..56]=sender, [56..78]=recipient, [78..110]=receipt_id, [110..118]=amount
        let (slot_sender, slot_rcpt, slot_rid, slot_amt) = if allow_clearing_v3 {
            let clear_long = &tl_spk_bytes[0..22]; // spk[10..32]
            let clear_short = &tl_spk_bytes[22..44]; // spk[32..54]
            let clear_params16 = &tl_spk_bytes[44..60]; // spk[54..70]
            // Authenticate that `vin[0]` spent `short_holder`'s L1 P2WPKH UTXO for `tlK2`!
            b.conditional_eq_bytes(is_clear, &parent_sender_bytes, clear_short);
            let mut clear_rid32 = clear_params16.to_vec();
            clear_rid32.extend(R1csBuilder::constant_bytes(&100_000u64.to_le_bytes()));
            clear_rid32.extend(R1csBuilder::constant_bytes(&[0u8; 8]));

            let base_sender = b.select_bytes(needs_parent, &parent_sender_bytes, &zero22);
            let s_sender = b.select_bytes(is_clear, clear_long, &base_sender);
            let s_rcpt = {
                let t1 = b.select_bytes(is_send, send_rcpt, &zero22);
                let t2 = b.select_bytes(is_redeem, &parent_sender_bytes, &t1);
                let t3 = b.select_bytes(is_issue, issue_rcpt, &t2);
                b.select_bytes(is_clear, clear_short, &t3)
            };
            let s_rid = {
                let t1 = b.select_bytes(is_redeem, redeem_rid, &zero32);
                let t2 = b.select_bytes(is_issue, issue_rid, &t1);
                b.select_bytes(is_clear, &clear_rid32, &t2)
            };
            let s_amt = {
                let t1 = b.select_bytes(is_send, send_amt, &zero8);
                let t2 = b.select_bytes(is_redeem, redeem_amt, &t1);
                let t3 = b.select_bytes(is_fee, fee_amt, &t2);
                b.select_bytes(is_issue, issue_amt, &t3)
            };
            (s_sender, s_rcpt, s_rid, s_amt)
        } else {
            let s_sender = b.select_bytes(needs_parent, &parent_sender_bytes, &zero22);
            let s_rcpt = {
                let t1 = b.select_bytes(is_send, send_rcpt, &zero22);
                let t2 = b.select_bytes(is_redeem, &parent_sender_bytes, &t1);
                b.select_bytes(is_issue, issue_rcpt, &t2)
            };
            let s_rid = {
                let t1 = b.select_bytes(is_redeem, redeem_rid, &zero32);
                b.select_bytes(is_issue, issue_rid, &t1)
            };
            let s_amt = {
                let t1 = b.select_bytes(is_send, send_amt, &zero8);
                let t2 = b.select_bytes(is_redeem, redeem_amt, &t1);
                let t3 = b.select_bytes(is_fee, fee_amt, &t2);
                b.select_bytes(is_issue, issue_amt, &t3)
            };
            (s_sender, s_rcpt, s_rid, s_amt)
        };

        let mut active_slot = Vec::with_capacity(118);
        active_slot.push(R1csBuilder::constant_bytes(&[1])[0]);
        active_slot.push(op_b);
        active_slot.extend(reverse_bytes(&txs[s].txid_wire));
        active_slot.extend(slot_sender);
        active_slot.extend(slot_rcpt);
        active_slot.extend(slot_rid);
        active_slot.extend(slot_amt);
        assert_eq!(active_slot.len(), 118);

        let final_slot = b.select_bytes(act, &active_slot, &zero118);
        batch_pre.extend(final_slot);
    }

    assert_eq!(batch_pre.len(), 21 + 4 + 4 * 118);
    let computed_batch = b.sha256(&batch_pre);
    b.eq_bytes(&computed_batch, batch_digest_pub);

    b.finish()
}

// =============================================================================
// Pure-Rust Native Helpers for Self-Testing `chain-freshness` & `block-inclusion`
// =============================================================================

pub fn sha256d_native(data: &[u8]) -> [u8; 32] {
    let h1: [u8; 32] = Sha256::digest(data).into();
    Sha256::digest(h1).into()
}

pub fn mine_signet_header_native(
    prev_hash_le: [u8; 32],
    merkle_root_wire: [u8; 32],
    timestamp: u32,
    nbits: u32,
) -> ([u8; 80], [u8; 32]) {
    let mut hdr = [0u8; 80];
    hdr[0..4].copy_from_slice(&0x2000_0000u32.to_le_bytes());
    hdr[4..36].copy_from_slice(&prev_hash_le);
    hdr[36..68].copy_from_slice(&merkle_root_wire);
    hdr[68..72].copy_from_slice(&timestamp.to_le_bytes());
    hdr[72..76].copy_from_slice(&nbits.to_le_bytes());
    // Decode target for native comparison
    let size = (nbits >> 24) as usize;
    let mant = nbits & 0x007f_ffff;
    let mut target = [0u8; 32];
    target[size - 3] = (mant & 0xff) as u8;
    target[size - 2] = ((mant >> 8) & 0xff) as u8;
    target[size - 1] = ((mant >> 16) & 0xff) as u8;

    for nonce in 0u32..u32::MAX {
        hdr[76..80].copy_from_slice(&nonce.to_le_bytes());
        let h = sha256d_native(&hdr);
        let mut ok = true;
        for i in (0..32).rev() {
            if h[i] < target[i] {
                break;
            }
            if h[i] > target[i] {
                ok = false;
                break;
            }
        }
        if ok {
            return (hdr, h);
        }
    }
    unreachable!("mining always succeeds")
}

/// Computes exact output offsets `[off0, off1, off2, off3]` for a non-witness tx `<= max_tx_bytes`.
pub fn pack_tx_witness_record_sized(raw_tx: &[u8], max_tx_bytes: usize) -> Result<Vec<u8>, String> {
    if raw_tx.len() < 60 || raw_tx.len() > max_tx_bytes {
        return Err(format!(
            "tx len {} out of bounds [60..={max_tx_bytes}]",
            raw_tx.len()
        ));
    }
    let vin_cnt = raw_tx[4];
    let vout_start = match vin_cnt {
        1 => 46 + raw_tx[41] as usize,
        2 => {
            if raw_tx[41] != 0 || raw_tx[82] != 0 {
                return Err("2-input tx must have empty SegWit scriptSigs".into());
            }
            87
        }
        _ => return Err(format!("unsupported vin_cnt {vin_cnt}")),
    };
    if vout_start >= raw_tx.len() {
        return Err("vout_start past end".into());
    }
    let vout_cnt = raw_tx[vout_start] as usize;
    if vout_cnt == 0 || vout_cnt > MAX_TX_OUTS {
        return Err(format!(
            "vout_cnt {vout_cnt} out of bounds 1..={MAX_TX_OUTS}"
        ));
    }
    let mut offs = [0u8; MAX_TX_OUTS];
    let mut cur = vout_start + 1;
    for (k, slot) in offs.iter_mut().enumerate() {
        *slot = cur as u8;
        if k < vout_cnt {
            if cur + 9 > raw_tx.len() {
                return Err("truncated output".into());
            }
            let spk_len = raw_tx[cur + 8] as usize;
            if spk_len > 72 || cur + 9 + spk_len > raw_tx.len() {
                return Err("invalid output spk_len".into());
            }
            cur += 9 + spk_len;
        }
    }
    if cur + 4 != raw_tx.len() {
        return Err(format!(
            "trailing bytes: cur+4={} != len={}",
            cur + 4,
            raw_tx.len()
        ));
    }
    let mut out = vec![0u8; max_tx_bytes + 2 + MAX_TX_OUTS];
    out[..raw_tx.len()].copy_from_slice(raw_tx);
    out[max_tx_bytes..max_tx_bytes + 2].copy_from_slice(&(raw_tx.len() as u16).to_le_bytes());
    out[max_tx_bytes + 2..].copy_from_slice(&offs);
    Ok(out)
}

pub fn pack_dep_tx_witness_record(raw_tx: &[u8]) -> Result<Vec<u8>, String> {
    pack_tx_witness_record_sized(raw_tx, MAX_DEP_TX_BYTES)
}

pub fn pack_block_tx_witness_record(raw_tx: &[u8]) -> Result<Vec<u8>, String> {
    pack_tx_witness_record_sized(raw_tx, MAX_BLOCK_TX_BYTES)
}
