//! TradeLayer General Multi-Holder Block & Partial/Full Withdrawal Circuit (`tl/general-block-redemption/v2`).
//!
//! Proves in KoalaBear R1CS under a single witness-independent VK (`r1_f6_4_p16`):
//! 1. Canonical sorted `BTreeMap` pre-state (`0..=4` holders, `1..=4` receipts, `fee_sink`) hashes
//!    to public `pre_state_root` (`TL-STATE-ROOT-V1|`), with `deposit_receipt_id` matching
//!    `TL-RECEIPT-V1|signet-51|` and present in `pre_receipts`.
//! 2. Witnessed `1..=4` ordered block transactions (`NonTl`, `Send`, `Redeem` partial or full,
//!    `FeeSink`, `Issue`) hash to public `block_tx_batch_digest` (cryptographically bridging to
//!    `tl/block-inclusion/v2`), with slot 0 `NonTl` and pairwise distinct nonzero txids.
//! 3. Exact ordered execution of every block transaction over the multi-holder book + receipt set +
//!    fee sink with global supply conservation at every step, producing canonical sorted post-state
//!    matching public `post_state_root`.
//! 4. Exact partial or full L1 PQSB withdrawal (`unsigned_tx`, 210 bytes) with 1:1 satoshi backing
//!    (`post_supply == deposit.sats - paid` AND `residual_sats >= post_supply`), mandatory 1-sat
//!    `OP_RETURN OP_NOP <event_v2>` marker, and exact `checkpoint_digest` + `statement_digest`.

use p3_field::PrimeCharacteristicRing;
use sha2::{Digest, Sha256};
use spartan_whir::engine::F;

use crate::r1cs_ext::{Bit, Byte, R1csBuilder, reverse_bytes};

pub const BLOCK_STATE_RELATION_ID: &str = "tl/general-block-redemption/v2";
pub const BLOCK_STATE_PUBLIC_LEN: usize = 678;
pub const BLOCK_STATE_WITNESS_LEN: usize = 1011;

pub const MAX_HOLDERS: usize = 4;
pub const MAX_RECEIPTS: usize = 4;
pub const MAX_BLOCK_TXS: usize = 4;
pub const SIGNET_GENESIS_HEX: &str =
    "00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6";

fn sha256_native(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn c(raw: &[u8]) -> Vec<Byte> {
    R1csBuilder::constant_bytes(raw)
}
fn be32(n: u32) -> Vec<Byte> {
    c(&n.to_be_bytes())
}
fn le64(n: u64) -> Vec<Byte> {
    c(&n.to_le_bytes())
}
fn u128_be_from_u64_le(x: &[Byte]) -> Vec<Byte> {
    assert_eq!(x.len(), 8);
    [le64(0), reverse_bytes(x)].concat()
}
fn field_bytes(x: &[u8]) -> Vec<Byte> {
    [be32(x.len() as u32), c(x)].concat()
}
fn empty_root(domain: &[u8]) -> Vec<Byte> {
    c(&sha256_native(&[domain, &[0u8; 4]].concat()))
}

fn hex_decode_32(s: &str) -> [u8; 32] {
    assert_eq!(s.len(), 64);
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
    }
    out
}

fn u64_val_from_bytes(bs: &[Byte]) -> u64 {
    let raw = crate::r1cs_ext::byte_values(bs);
    u64::from_le_bytes(raw.try_into().unwrap())
}

/// Exact `a - b` in 64-bit unsigned arithmetic with conditional underflow guard (`active => a >= b`).
fn cond_sub_u64(b: &mut R1csBuilder, active: Bit, a: &[Byte], sub_amt: &[Byte]) -> Vec<Byte> {
    assert_eq!(a.len(), 8);
    assert_eq!(sub_amt.len(), 8);
    let av = u64_val_from_bytes(a);
    let bv = u64_val_from_bytes(sub_amt);
    let diff_v = if active.value && av >= bv {
        av - bv
    } else if active.value {
        0
    } else {
        av
    };
    let diff_b = b.input_bytes(&diff_v.to_le_bytes());
    let zero8 = le64(0);
    let masked_sub = b.select_bytes(active, sub_amt, &zero8);
    let sum = b.add_u64_bytes(&diff_b, &masked_sub);
    b.eq_bytes(&sum, a);
    diff_b
}

/// Conditional strict big-endian `<` (`cond => a < b`) via 16-bit limb subtraction (10x smaller than bit-by-bit).
fn cond_assert_lt_be(b: &mut R1csBuilder, cond: Bit, a: &[Byte], c_bytes: &[Byte]) {
    assert_eq!(a.len(), c_bytes.len());
    let zero = c(&vec![0u8; a.len()]);
    let mut one_be = vec![0u8; a.len()];
    one_be[a.len() - 1] = 1;
    let a_m = b.select_bytes(cond, a, &zero);
    let c_m = b.select_bytes(cond, c_bytes, &c(&one_be));
    b.assert_gt_bytes_le(&reverse_bytes(&c_m), &reverse_bytes(&a_m));
}

/// Computes canonical `TL-BALANCES-ROOT-V1|` for `0..=4` strictly sorted active P2WPKH holders.
/// Enforces: `count in 0..=4`, active holders have `spk[0..2] == [0, 20]`, `bal > 0`, strict
/// lexicographic ordering `spk[i] < spk[i+1]`, and inactive slots are zero.
fn constrain_balances_root(
    b: &mut R1csBuilder,
    count_byte: Byte,
    holders: &[(Vec<Byte>, Vec<Byte>)],
) -> (Vec<Byte>, [Bit; MAX_HOLDERS], Vec<Byte>) {
    assert_eq!(holders.len(), MAX_HOLDERS);
    let mut eq_cnt = [Bit::constant(false); MAX_HOLDERS + 1];
    let mut cnt_ok = Bit::constant(false);
    for (n, slot) in eq_cnt.iter_mut().enumerate() {
        *slot = b.bytes_eq_bit(&[count_byte], &c(&[n as u8]));
        cnt_ok = b.bit_or(cnt_ok, *slot);
    }
    b.equal(cnt_ok, Bit::constant(true));

    // `active[i] = (i < count)`
    let mut active = [Bit::constant(false); MAX_HOLDERS];
    for (i, slot) in active.iter_mut().enumerate() {
        let mut a = Bit::constant(false);
        for &eq_n in &eq_cnt[(i + 1)..] {
            a = b.bit_or(a, eq_n);
        }
        *slot = a;
    }

    let zero8 = le64(0);
    let zero22 = c(&[0u8; 22]);
    let mut total_bal = zero8.clone();

    for i in 0..MAX_HOLDERS {
        let (ref spk, ref bal) = holders[i];
        b.conditional_eq_bytes(active[i], &spk[0..2], &c(&[0, 20]));
        let bal_is_zero = b.bytes_eq_bit(bal, &zero8);
        let bal_nz = b.bit_not(bal_is_zero);
        b.conditional_assert_true(active[i], bal_nz);

        let not_act = b.bit_not(active[i]);
        b.conditional_eq_bytes(not_act, spk, &zero22);
        b.conditional_eq_bytes(not_act, bal, &zero8);

        if i + 1 < MAX_HOLDERS {
            cond_assert_lt_be(b, active[i + 1], spk, &holders[i + 1].0);
        }

        total_bal = b.add_u64_bytes(&total_bal, bal);
    }

    // Assemble exact 5-block SHA-256 buffer with fixed-position FIPS 180-4 padding for the 5 exact
    // byte lengths `{24, 92, 160, 228, 296}` (block counts `{1, 2, 3, 4, 5}`, zero dynamic byte loop!).
    let mut buf = Vec::with_capacity(320);
    buf.extend(c(b"TL-BALANCES-ROOT-V1|"));
    buf.extend(c(&[0, 0, 0]));
    buf.push(count_byte);
    for (i, (spk, bal)) in holders.iter().enumerate() {
        let act = active[i];
        let hex_spk = b.lowercase_hex(spk);
        let entry = [be32(44), hex_spk, be32(164), u128_be_from_u64_le(bal)].concat();
        assert_eq!(entry.len(), 68);
        let zero68 = c(&[0u8; 68]);
        let masked = b.select_bytes(act, &entry, &zero68);
        buf.extend(masked);
    }
    assert_eq!(buf.len(), 296);
    buf.extend(c(&[0u8; 320 - 296]));

    // Inject 0x80 and 16-bit BE bit-length at the exact 5 known stop positions:
    // n=0: len=24  (192 bits = 0x00c0), 0x80 at 24,  len at 62..64,   final block 0
    // n=1: len=92  (736 bits = 0x02e0), 0x80 at 92,  len at 126..128, final block 1
    // n=2: len=160 (1280 = 0x0500),     0x80 at 160, len at 190..192, final block 2
    // n=3: len=228 (1824 = 0x0720),     0x80 at 228, len at 254..256, final block 3
    // n=4: len=296 (2368 = 0x0940),     0x80 at 296, len at 318..320, final block 4
    let pad80 = c(&[0x80])[0];
    let stops: [(usize, u16); 5] = [
        (24, 24 * 8),
        (92, 92 * 8),
        (160, 160 * 8),
        (228, 228 * 8),
        (296, 296 * 8),
    ];
    for (n, &(pos, bit_len)) in stops.iter().enumerate() {
        let sel = eq_cnt[n];
        buf[pos] = b.select_bytes(sel, &[pad80], &[buf[pos]])[0];
        let end_off = (n + 1) * 64 - 2;
        let len_be = c(&bit_len.to_be_bytes());
        buf[end_off] = b.select_bytes(sel, &[len_be[0]], &[buf[end_off]])[0];
        buf[end_off + 1] = b.select_bytes(sel, &[len_be[1]], &[buf[end_off + 1]])[0];
    }

    let mut state = R1csBuilder::sha256_iv();
    let mut out_state = state;
    for blk in 0..5 {
        state = b.sha256_compress_block(state, &buf[blk * 64..(blk + 1) * 64]);
        let is_fin = eq_cnt[blk];
        for w in 0..8 {
            for j in 0..32 {
                out_state[w][j] = b.choose(is_fin, state[w][j], out_state[w][j]);
            }
        }
    }
    let root = R1csBuilder::sha256_state_to_bytes(out_state);
    (root, active, total_bal)
}

/// Computes canonical `TL-DEPOSIT-RECEIPTS-ROOT-V1|` for `1..=4` strictly sorted unique receipts.
fn constrain_receipts_root(
    b: &mut R1csBuilder,
    count_byte: Byte,
    receipts: &[Vec<Byte>],
) -> (Vec<Byte>, [Bit; MAX_RECEIPTS]) {
    assert_eq!(receipts.len(), MAX_RECEIPTS);
    let mut eq_cnt = [Bit::constant(false); MAX_RECEIPTS + 1];
    let mut cnt_ok = Bit::constant(false);
    for (n, slot) in eq_cnt.iter_mut().enumerate().skip(1) {
        *slot = b.bytes_eq_bit(&[count_byte], &c(&[n as u8]));
        cnt_ok = b.bit_or(cnt_ok, *slot);
    }
    b.equal(cnt_ok, Bit::constant(true));

    let mut active = [Bit::constant(false); MAX_RECEIPTS];
    for (i, slot) in active.iter_mut().enumerate() {
        let mut a = Bit::constant(false);
        for &eq_n in &eq_cnt[(i + 1)..] {
            a = b.bit_or(a, eq_n);
        }
        *slot = a;
    }

    let zero32 = c(&[0u8; 32]);
    for i in 0..MAX_RECEIPTS {
        let not_act = b.bit_not(active[i]);
        b.conditional_eq_bytes(not_act, &receipts[i], &zero32);
        if i + 1 < MAX_RECEIPTS {
            cond_assert_lt_be(b, active[i + 1], &receipts[i], &receipts[i + 1]);
        }
    }

    // Exact 3-block SHA-256 buffer with fixed-position padding for n in 1..=4:
    // n=1: len=64  (512 bits = 0x0200), 0x80 at 64,  len at 126..128, final block 1
    // n=2: len=96  (768 bits = 0x0300), 0x80 at 96,  len at 126..128, final block 1
    // n=3: len=128 (1024 = 0x0400),     0x80 at 128, len at 190..192, final block 2
    // n=4: len=160 (1280 = 0x0500),     0x80 at 160, len at 190..192, final block 2
    let mut buf = Vec::with_capacity(192);
    buf.extend(c(b"TL-DEPOSIT-RECEIPTS-ROOT-V1|"));
    buf.extend(c(&[0, 0, 0]));
    buf.push(count_byte);
    for r in receipts {
        buf.extend_from_slice(r);
    }
    assert_eq!(buf.len(), 160);
    buf.extend(c(&[0u8; 192 - 160]));

    let pad80 = c(&[0x80])[0];
    let stops: [(usize, usize, u16, usize); 4] = [
        (1, 64, 64 * 8, 1),
        (2, 96, 96 * 8, 1),
        (3, 128, 128 * 8, 2),
        (4, 160, 160 * 8, 2),
    ];
    for &(n, pos, bit_len, fin_blk) in &stops {
        let sel = eq_cnt[n];
        buf[pos] = b.select_bytes(sel, &[pad80], &[buf[pos]])[0];
        let end_off = (fin_blk + 1) * 64 - 2;
        let len_be = c(&bit_len.to_be_bytes());
        buf[end_off] = b.select_bytes(sel, &[len_be[0]], &[buf[end_off]])[0];
        buf[end_off + 1] = b.select_bytes(sel, &[len_be[1]], &[buf[end_off + 1]])[0];
    }

    let fin_is_blk1 = b.bit_or(eq_cnt[1], eq_cnt[2]);
    let fin_is_blk2 = b.bit_or(eq_cnt[3], eq_cnt[4]);
    let mut state = R1csBuilder::sha256_iv();
    let mut out_state = state;
    for blk in 0..3 {
        state = b.sha256_compress_block(state, &buf[blk * 64..(blk + 1) * 64]);
        if blk == 1 {
            for w in 0..8 {
                for j in 0..32 {
                    out_state[w][j] = b.choose(fin_is_blk1, state[w][j], out_state[w][j]);
                }
            }
        } else if blk == 2 {
            for w in 0..8 {
                for j in 0..32 {
                    out_state[w][j] = b.choose(fin_is_blk2, state[w][j], out_state[w][j]);
                }
            }
        }
    }
    let root = R1csBuilder::sha256_state_to_bytes(out_state);
    (root, active)
}

/// Computes canonical `TL-FEE-SINKS-ROOT-V1|` for optional property-164 fee sink (`0` or `> 0`).
fn constrain_fee_sink_root(b: &mut R1csBuilder, fee_sink: &[Byte]) -> Vec<Byte> {
    let is_zero = b.bytes_eq_bit(fee_sink, &le64(0));
    let nonempty_root = b.sha256(
        &[
            c(b"TL-FEE-SINKS-ROOT-V1|"),
            be32(1),
            be32(164),
            u128_be_from_u64_le(fee_sink),
        ]
        .concat(),
    );
    b.select_bytes(
        is_zero,
        &empty_root(b"TL-FEE-SINKS-ROOT-V1|"),
        &nonempty_root,
    )
}

#[allow(clippy::too_many_arguments)]
fn constrain_state_root(
    b: &mut R1csBuilder,
    genesis: &[Byte],
    height: &[Byte],
    block_hash: &[Byte],
    balances_root: &[Byte],
    receipts_root: &[Byte],
    fee_sinks_root: &[Byte],
    expected_root: &[Byte],
) {
    b.assert_bytes_neq(block_hash, &c(&[0u8; 32]));
    let computed = b.sha256(
        &[
            c(b"TL-STATE-ROOT-V1|"),
            field_bytes(b"testnet"),
            genesis.to_vec(),
            reverse_bytes(height),
            block_hash.to_vec(),
            balances_root.to_vec(),
            empty_root(b"TL-CHANNELS-ROOT-V1|"),
            empty_root(b"TL-PENDING-WITHDRAWALS-ROOT-V1|"),
            receipts_root.to_vec(),
            fee_sinks_root.to_vec(),
        ]
        .concat(),
    );
    b.eq_bytes(expected_root, &computed);
}

/// Debits `amount` from `sender` in the 4-slot in-circuit holder table when `active == 1`.
/// Removes slot (`h_used = false`) when balance hits 0; enforces `bal >= amount` and `amount > 0`.
fn debit_holder_r1cs(
    b: &mut R1csBuilder,
    active: Bit,
    sender: &[Byte],
    amount: &[Byte],
    h_used: &mut [Bit; MAX_HOLDERS],
    h_spk: &mut [Vec<Byte>; MAX_HOLDERS],
    h_bal: &mut [Vec<Byte>; MAX_HOLDERS],
) {
    let zero8 = le64(0);
    let zero22 = c(&[0u8; 22]);
    b.conditional_eq_bytes(active, &sender[0..2], &c(&[0, 20]));
    let amt_zero = b.bytes_eq_bit(amount, &zero8);
    let amt_nz = b.bit_not(amt_zero);
    b.conditional_assert_true(active, amt_nz);

    let mut hit = [Bit::constant(false); MAX_HOLDERS];
    let mut any_hit = Bit::constant(false);
    let mut matched_bal = zero8.clone();
    for i in 0..MAX_HOLDERS {
        let spk_eq = b.bytes_eq_bit(&h_spk[i], sender);
        let used_eq = b.bit_and(h_used[i], spk_eq);
        hit[i] = b.bit_and(active, used_eq);
        any_hit = b.bit_or(any_hit, hit[i]);
        matched_bal = b.select_bytes(hit[i], &h_bal[i], &matched_bal);
    }
    b.conditional_assert_true(active, any_hit);

    let new_bal = cond_sub_u64(b, active, &matched_bal, amount);
    let new_bal_zero = b.bytes_eq_bit(&new_bal, &zero8);
    let keep_slot = b.bit_not(new_bal_zero);

    for i in 0..MAX_HOLDERS {
        h_bal[i] = b.select_bytes(hit[i], &new_bal, &h_bal[i]);
        let clear_i = b.bit_and(hit[i], new_bal_zero);
        h_spk[i] = b.select_bytes(clear_i, &zero22, &h_spk[i]);
        h_used[i] = b.choose(hit[i], keep_slot, h_used[i]);
    }
}

/// Credits `amount` to `recipient` in the 4-slot in-circuit holder table when `active == 1`.
/// Updates existing slot or allocates first free slot; fails if all 4 slots are occupied by others.
fn credit_holder_r1cs(
    b: &mut R1csBuilder,
    active: Bit,
    recipient: &[Byte],
    amount: &[Byte],
    h_used: &mut [Bit; MAX_HOLDERS],
    h_spk: &mut [Vec<Byte>; MAX_HOLDERS],
    h_bal: &mut [Vec<Byte>; MAX_HOLDERS],
) {
    let zero8 = le64(0);
    b.conditional_eq_bytes(active, &recipient[0..2], &c(&[0, 20]));
    let amt_zero = b.bytes_eq_bit(amount, &zero8);
    let amt_nz = b.bit_not(amt_zero);
    b.conditional_assert_true(active, amt_nz);

    let mut exist = [Bit::constant(false); MAX_HOLDERS];
    let mut found_existing = Bit::constant(false);
    for i in 0..MAX_HOLDERS {
        let eq = b.bytes_eq_bit(&h_spk[i], recipient);
        exist[i] = b.bit_and(h_used[i], eq);
        found_existing = b.bit_or(found_existing, exist[i]);
    }

    let mut first_free = [Bit::constant(false); MAX_HOLDERS];
    let mut all_prev_used = Bit::constant(true);
    for i in 0..MAX_HOLDERS {
        let not_u = b.bit_not(h_used[i]);
        first_free[i] = b.bit_and(all_prev_used, not_u);
        all_prev_used = b.bit_and(all_prev_used, h_used[i]);
    }

    let not_found = b.bit_not(found_existing);
    let mut matched_base = zero8.clone();
    for i in 0..MAX_HOLDERS {
        matched_base = b.select_bytes(exist[i], &h_bal[i], &matched_base);
    }
    let add_amt = b.select_bytes(active, amount, &zero8);
    let sum_bal = b.add_u64_bytes(&matched_base, &add_amt);

    let mut any_tgt = Bit::constant(false);
    for i in 0..MAX_HOLDERS {
        let alloc_here = b.bit_and(not_found, first_free[i]);
        let sel_here = b.bit_or(exist[i], alloc_here);
        let tgt = b.bit_and(active, sel_here);
        any_tgt = b.bit_or(any_tgt, tgt);

        h_used[i] = b.bit_or(h_used[i], tgt);
        h_spk[i] = b.select_bytes(tgt, recipient, &h_spk[i]);
        h_bal[i] = b.select_bytes(tgt, &sum_bal, &h_bal[i]);
    }
    b.conditional_assert_true(active, any_tgt);
}

/// Inserts a unique 32-byte receipt hash into the 4-slot in-circuit receipt set when `active == 1`.
fn insert_receipt_r1cs(
    b: &mut R1csBuilder,
    active: Bit,
    hash: &[Byte],
    r_used: &mut [Bit; MAX_RECEIPTS],
    r_hash: &mut [Vec<Byte>; MAX_RECEIPTS],
) {
    let zero32 = c(&[0u8; 32]);
    let is_zero = b.bytes_eq_bit(hash, &zero32);
    let nz = b.bit_not(is_zero);
    b.conditional_assert_true(active, nz);

    // Must NOT already be present in `r_hash[0..4]`.
    for i in 0..MAX_RECEIPTS {
        let eq = b.bytes_eq_bit(&r_hash[i], hash);
        let dup = b.bit_and(r_used[i], eq);
        let not_dup = b.bit_not(dup);
        b.conditional_assert_true(active, not_dup);
    }

    let mut all_prev_used = Bit::constant(true);
    let mut inserted = Bit::constant(false);
    for i in 0..MAX_RECEIPTS {
        let not_u = b.bit_not(r_used[i]);
        let ff = b.bit_and(all_prev_used, not_u);
        all_prev_used = b.bit_and(all_prev_used, r_used[i]);
        let ins = b.bit_and(active, ff);
        inserted = b.bit_or(inserted, ins);
        r_used[i] = b.bit_or(r_used[i], ins);
        r_hash[i] = b.select_bytes(ins, hash, &r_hash[i]);
    }
    b.conditional_assert_true(active, inserted);
}

/// Enforces exact count equality `sum(bits) == expected_count_byte` in 1 linear constraint!
fn assert_bit_sum_eq_byte(b: &mut R1csBuilder, bits: &[Bit], count_byte: &Byte) {
    let mut expr = Vec::with_capacity(bits.len() + 8);
    for bt in bits {
        if let Some(t) = bt.term(F::ONE) {
            expr.push(t);
        }
    }
    for (k, bt) in count_byte.iter().enumerate() {
        if let Some(t) = bt.term(-F::from_u32(1u32 << k)) {
            expr.push(t);
        }
    }
    b.linear_zero(expr);
}

pub fn synth_general_block_redemption_v2(
    public_record: &[u8],
    witness_bytes: &[u8],
) -> (
    spartan_whir::R1csShape<F>,
    spartan_whir::R1csWitness<F>,
    Vec<F>,
) {
    assert_eq!(public_record.len(), BLOCK_STATE_PUBLIC_LEN);
    assert_eq!(witness_bytes.len(), BLOCK_STATE_WITNESS_LEN);

    let mut b = R1csBuilder::new();
    let pub_w = b.input_bytes(public_record);
    b.bind_public_bytes(&pub_w, public_record);

    let deposit = &pub_w[0..78];
    let guard = &pub_w[78..156];
    let dep_receipt_id = &pub_w[156..188];
    let prev_height = &pub_w[188..196];
    let prev_block = &pub_w[196..228];
    let pre_state_root = &pub_w[228..260];
    let ckpt_height = &pub_w[260..268];
    let ckpt_block = &pub_w[268..300];
    let post_state_root = &pub_w[300..332];
    let batch_digest_pub = &pub_w[332..364];
    let att_root = &pub_w[364..396];
    let expiry = &pub_w[396..404];
    let ckpt_digest_pub = &pub_w[404..436];
    let stmt_digest_pub = &pub_w[436..468];
    let tx = &pub_w[468..678];

    let wit = b.input_bytes(witness_bytes);
    let mut off = 0usize;
    let initial_holder = &wit[off..off + 22];
    off += 22;

    let pre_h_cnt = wit[off];
    off += 1;
    let mut pre_holders = Vec::with_capacity(MAX_HOLDERS);
    for _ in 0..MAX_HOLDERS {
        let spk = wit[off..off + 22].to_vec();
        let bal = wit[off + 22..off + 30].to_vec();
        off += 30;
        pre_holders.push((spk, bal));
    }

    let pre_r_cnt = wit[off];
    off += 1;
    let mut pre_receipts = Vec::with_capacity(MAX_RECEIPTS);
    for _ in 0..MAX_RECEIPTS {
        pre_receipts.push(wit[off..off + 32].to_vec());
        off += 32;
    }

    let pre_fee_sink = wit[off..off + 8].to_vec();
    off += 8;

    let tx_cnt = wit[off];
    off += 1;
    let mut tx_slots = Vec::with_capacity(MAX_BLOCK_TXS);
    for _ in 0..MAX_BLOCK_TXS {
        tx_slots.push(&wit[off..off + 118]);
        off += 118;
    }

    let post_h_cnt = wit[off];
    off += 1;
    let mut post_holders = Vec::with_capacity(MAX_HOLDERS);
    for _ in 0..MAX_HOLDERS {
        let spk = wit[off..off + 22].to_vec();
        let bal = wit[off + 22..off + 30].to_vec();
        off += 30;
        post_holders.push((spk, bal));
    }

    let post_r_cnt = wit[off];
    off += 1;
    let mut post_receipts = Vec::with_capacity(MAX_RECEIPTS);
    for _ in 0..MAX_RECEIPTS {
        post_receipts.push(wit[off..off + 32].to_vec());
        off += 32;
    }

    let post_fee_sink = wit[off..off + 8].to_vec();
    off += 8;
    assert_eq!(off, BLOCK_STATE_WITNESS_LEN);

    let genesis = c(&hex_decode_32(SIGNET_GENESIS_HEX));
    let dep_amount = &deposit[36..44];
    let guard_amount = &guard[36..44];

    // 1. Validate deposit receipt derivation (`TL-RECEIPT-V1|signet-51|`) and deposit/guardian scripts.
    b.assert_gt_bytes_le(dep_amount, &le64(0));
    b.assert_gt_bytes_le(guard_amount, &le64(0));
    b.constant_equal(&deposit[44..46], &[0, 32]);
    b.constant_equal(&guard[44..46], &[0, 32]);
    b.constant_equal(&initial_holder[0..2], &[0, 20]);
    let expected_dep_rid = b.sha256(
        &[
            c(b"TL-RECEIPT-V1|signet-51|"),
            genesis.clone(),
            deposit.to_vec(),
            be32(164),
            initial_holder.to_vec(),
        ]
        .concat(),
    );
    b.eq_bytes(dep_receipt_id, &expected_dep_rid);

    // 2. Authenticate canonical multi-holder PRE-STATE root (`TL-STATE-ROOT-V1|`).
    b.assert_gt_bytes_le(prev_height, &le64(0));
    let exp_ckpt_h = b.add_u64_bytes(prev_height, &le64(1));
    b.eq_bytes(ckpt_height, &exp_ckpt_h);
    b.assert_bytes_neq(prev_block, ckpt_block);
    b.assert_bytes_neq(pre_state_root, post_state_root);

    let (pre_bal_root, pre_h_act, pre_holders_sum) =
        constrain_balances_root(&mut b, pre_h_cnt, &pre_holders);
    let (pre_rcpt_root, pre_r_act) = constrain_receipts_root(&mut b, pre_r_cnt, &pre_receipts);
    let pre_fee_root = constrain_fee_sink_root(&mut b, &pre_fee_sink);
    constrain_state_root(
        &mut b,
        &genesis,
        prev_height,
        prev_block,
        &pre_bal_root,
        &pre_rcpt_root,
        &pre_fee_root,
        pre_state_root,
    );
    // `deposit_receipt_id` MUST exist in `pre_receipts`.
    {
        let mut has_dep_rid = Bit::constant(false);
        for i in 0..MAX_RECEIPTS {
            let eq = b.bytes_eq_bit(&pre_receipts[i], dep_receipt_id);
            let hit = b.bit_and(pre_r_act[i], eq);
            has_dep_rid = b.bit_or(has_dep_rid, hit);
        }
        b.equal(has_dep_rid, Bit::constant(true));
    }

    // 3. Recompute and bind `block_tx_batch_digest`, checking `tx_cnt in 1..=4`, slot 0 `NonTl`,
    //    distinct nonzero txids, and zeroed inactive slots.
    let tc1 = b.bytes_eq_bit(&[tx_cnt], &c(&[1]));
    let tc2 = b.bytes_eq_bit(&[tx_cnt], &c(&[2]));
    let tc3 = b.bytes_eq_bit(&[tx_cnt], &c(&[3]));
    let tc4 = b.bytes_eq_bit(&[tx_cnt], &c(&[4]));
    let tc12 = b.bit_or(tc1, tc2);
    let tc34 = b.bit_or(tc3, tc4);
    let tc_ok = b.bit_or(tc12, tc34);
    b.equal(tc_ok, Bit::constant(true));
    let slot_act = [Bit::constant(true), b.bit_or(tc2, tc34), tc34, tc4];

    let zero32 = c(&[0u8; 32]);
    let zero118 = c(&[0u8; 118]);
    // Slot 0 must be active `NonTl` (`[0]=1, [1]=0, [34..118]=0`).
    b.constant_equal(&tx_slots[0][0..2], &[1, 0]);
    b.constant_equal(&tx_slots[0][34..118], &[0u8; 84]);
    for s in 0..MAX_BLOCK_TXS {
        b.conditional_eq_bytes(slot_act[s], &tx_slots[s][0..1], &c(&[1]));
        let not_act = b.bit_not(slot_act[s]);
        b.conditional_eq_bytes(not_act, tx_slots[s], &zero118);
        let txid_z = b.bytes_eq_bit(&tx_slots[s][2..34], &zero32);
        let txid_nz = b.bit_not(txid_z);
        b.conditional_assert_true(slot_act[s], txid_nz);
        for t in (s + 1)..MAX_BLOCK_TXS {
            let both = b.bit_and(slot_act[s], slot_act[t]);
            let eq_st = b.bytes_eq_bit(&tx_slots[s][2..34], &tx_slots[t][2..34]);
            let neq_st = b.bit_not(eq_st);
            b.conditional_assert_true(both, neq_st);
        }
    }

    let mut batch_pre = Vec::with_capacity(21 + 4 + 4 * 118);
    batch_pre.extend(c(b"TL-BLOCK-TX-BATCH-V2|"));
    batch_pre.push(tx_cnt);
    batch_pre.extend(c(&[0, 0, 0]));
    for slot in &tx_slots {
        batch_pre.extend_from_slice(slot);
    }
    let computed_batch = b.sha256(&batch_pre);
    b.eq_bytes(&computed_batch, batch_digest_pub);

    // 4. Execute ordered block transactions `s = 1..4` over multi-holder state + receipt set + supply!
    let mut h_used = pre_h_act;
    let mut h_spk: [Vec<Byte>; MAX_HOLDERS] = std::array::from_fn(|i| pre_holders[i].0.clone());
    let mut h_bal: [Vec<Byte>; MAX_HOLDERS] = std::array::from_fn(|i| pre_holders[i].1.clone());
    let mut r_used = pre_r_act;
    let mut r_hash: [Vec<Byte>; MAX_RECEIPTS] = std::array::from_fn(|i| pre_receipts[i].clone());
    let mut fee_sink = pre_fee_sink.clone();
    let mut supply = b.add_u64_bytes(&pre_holders_sum, &pre_fee_sink);

    let mut redeemed_flag = Bit::constant(false);
    let mut w_holder = c(&[0u8; 22]);
    let mut w_amount = le64(0);
    let mut w_rid = zero32.clone();
    let mut w_txid = zero32.clone();
    let zero8 = le64(0);
    let zero22 = c(&[0u8; 22]);

    for s in 1..MAX_BLOCK_TXS {
        let act = slot_act[s];
        let slot = tx_slots[s];
        let op = slot[1];
        let txid = &slot[2..34];
        let sender = &slot[34..56];
        let recipient = &slot[56..78];
        let rid = &slot[78..110];
        let amt = &slot[110..118];

        let op0 = b.bytes_eq_bit(&[op], &c(&[0]));
        let op1 = b.bytes_eq_bit(&[op], &c(&[1]));
        let op2 = b.bytes_eq_bit(&[op], &c(&[2]));
        let op3 = b.bytes_eq_bit(&[op], &c(&[3]));
        let op4 = b.bytes_eq_bit(&[op], &c(&[4]));
        let op01 = b.bit_or(op0, op1);
        let op23 = b.bit_or(op2, op3);
        let op0123 = b.bit_or(op01, op23);
        let op_ok = b.bit_or(op0123, op4);
        b.conditional_assert_true(act, op_ok);

        let is_non_tl = b.bit_and(act, op0);
        let is_send = b.bit_and(act, op1);
        let is_redeem = b.bit_and(act, op2);
        let is_fee = b.bit_and(act, op3);
        let is_issue = b.bit_and(act, op4);

        // Enforce unused fields are canonical zeros per opcode (matching `encode_general_tx_slot`).
        b.conditional_eq_bytes(is_non_tl, &slot[34..118], &c(&[0u8; 84]));
        b.conditional_eq_bytes(is_send, rid, &zero32);
        b.conditional_eq_bytes(is_redeem, sender, recipient);
        b.conditional_eq_bytes(is_fee, recipient, &zero22);
        b.conditional_eq_bytes(is_fee, rid, &zero32);
        b.conditional_eq_bytes(is_issue, sender, &zero22);

        // Debit for `Send`, `Redeem`, `FeeSink`.
        let do_debit = {
            let sr = b.bit_or(is_send, is_redeem);
            b.bit_or(sr, is_fee)
        };
        debit_holder_r1cs(
            &mut b,
            do_debit,
            sender,
            amt,
            &mut h_used,
            &mut h_spk,
            &mut h_bal,
        );

        // Credit for `Send`, `Issue`.
        let do_credit = b.bit_or(is_send, is_issue);
        credit_holder_r1cs(
            &mut b,
            do_credit,
            recipient,
            amt,
            &mut h_used,
            &mut h_spk,
            &mut h_bal,
        );

        // FeeSink update.
        let fee_add = b.select_bytes(is_fee, amt, &zero8);
        fee_sink = b.add_u64_bytes(&fee_sink, &fee_add);

        // Issue receipt insertion & supply increase.
        insert_receipt_r1cs(&mut b, is_issue, rid, &mut r_used, &mut r_hash);
        let sup_add = b.select_bytes(is_issue, amt, &zero8);
        let sup_after_issue = b.add_u64_bytes(&supply, &sup_add);

        // Redeem checks: at most 1 redeem per block, `rid` MUST exist in current `r_hash`, supply decreases by `amt`.
        let not_yet_red = b.bit_not(redeemed_flag);
        b.conditional_assert_true(is_redeem, not_yet_red);
        let mut rid_found = Bit::constant(false);
        for i in 0..MAX_RECEIPTS {
            let eq = b.bytes_eq_bit(&r_hash[i], rid);
            let hit = b.bit_and(r_used[i], eq);
            rid_found = b.bit_or(rid_found, hit);
        }
        b.conditional_assert_true(is_redeem, rid_found);
        supply = cond_sub_u64(&mut b, is_redeem, &sup_after_issue, amt);

        redeemed_flag = b.bit_or(redeemed_flag, is_redeem);
        w_holder = b.select_bytes(is_redeem, sender, &w_holder);
        w_amount = b.select_bytes(is_redeem, amt, &w_amount);
        w_rid = b.select_bytes(is_redeem, rid, &w_rid);
        w_txid = b.select_bytes(is_redeem, txid, &w_txid);
    }

    // Must have executed exactly one valid redemption!
    b.equal(redeemed_flag, Bit::constant(true));

    // Compute exact V2 redemption event hash and insert into `r_hash` (with uniqueness check).
    let w_event = b.sha256(
        &[
            c(b"TL-REDEEM-V2|signet-51|"),
            w_rid,
            w_txid,
            pre_state_root.to_vec(),
            w_amount.clone(),
        ]
        .concat(),
    );
    insert_receipt_r1cs(
        &mut b,
        Bit::constant(true),
        &w_event,
        &mut r_used,
        &mut r_hash,
    );

    // 5. Authenticate canonical sorted POST-STATE and verify EXACT set bijection with executed state!
    let (post_bal_root, post_h_act, post_holders_sum) =
        constrain_balances_root(&mut b, post_h_cnt, &post_holders);
    let (post_rcpt_root, post_r_act) = constrain_receipts_root(&mut b, post_r_cnt, &post_receipts);
    b.eq_bytes(&fee_sink, &post_fee_sink);
    let post_fee_root = constrain_fee_sink_root(&mut b, &post_fee_sink);
    constrain_state_root(
        &mut b,
        &genesis,
        ckpt_height,
        ckpt_block,
        &post_bal_root,
        &post_rcpt_root,
        &post_fee_root,
        post_state_root,
    );

    // Holder set bijection (`sum(h_used) == post_h_cnt` + every used `(h_spk, h_bal)` matches an active `post_holder`).
    assert_bit_sum_eq_byte(&mut b, &h_used, &post_h_cnt);
    for i in 0..MAX_HOLDERS {
        let mut matched = Bit::constant(false);
        for j in 0..MAX_HOLDERS {
            let eq_s = b.bytes_eq_bit(&h_spk[i], &post_holders[j].0);
            let eq_b = b.bytes_eq_bit(&h_bal[i], &post_holders[j].1);
            let eq_both = b.bit_and(eq_s, eq_b);
            let hit = b.bit_and(post_h_act[j], eq_both);
            matched = b.bit_or(matched, hit);
        }
        b.conditional_assert_true(h_used[i], matched);
    }

    // Receipt set bijection (`sum(r_used) == post_r_cnt` + every used `r_hash` matches an active `post_receipt`).
    assert_bit_sum_eq_byte(&mut b, &r_used, &post_r_cnt);
    for i in 0..MAX_RECEIPTS {
        let mut matched = Bit::constant(false);
        for j in 0..MAX_RECEIPTS {
            let eq_r = b.bytes_eq_bit(&r_hash[i], &post_receipts[j]);
            let hit = b.bit_and(post_r_act[j], eq_r);
            matched = b.bit_or(matched, hit);
        }
        b.conditional_assert_true(r_used[i], matched);
    }

    // Conservation check on canonical post state: `supply == sum(post_holders) + post_fee_sink`.
    let post_total_supply = b.add_u64_bytes(&post_holders_sum, &post_fee_sink);
    b.eq_bytes(&supply, &post_total_supply);

    // 6. Partial or full PQSB L1 withdrawal template (210B) + exact 1:1 remaining-supply backing!
    //    `unredeemed_backing = deposit.sats - w_amount == post_total_supply`
    //    `residual_sats = (deposit.sats + guard.sats) - w_amount - 1 - 2500 >= unredeemed_backing`
    let paid = &tx[88..96];
    let residual = &tx[163..171];
    let vault = &tx[172..206];
    let lock = &tx[206..210];
    let fee = le64(2500);

    b.eq_bytes(paid, &w_amount);
    b.assert_gt_bytes_le(paid, &zero8);
    let dep_check = b.add_u64_bytes(paid, &post_total_supply);
    b.eq_bytes(dep_amount, &dep_check); // proves `paid <= deposit.sats` AND `post_supply == deposit.sats - paid`!

    b.assert_bytes_neq(&deposit[..36], &guard[..36]);
    b.assert_bytes_neq(&deposit[44..], &guard[44..]);
    b.assert_bytes_neq(&deposit[44..], vault);
    b.assert_bytes_neq(&guard[44..], vault);
    b.assert_gt_bytes_le(residual, &zero8);
    b.assert_ge_bytes_le(residual, &post_total_supply); // 1:1 remaining-supply backing in residual PQSB vault!

    let funded = b.add_u64_bytes(dep_amount, guard_amount);
    b.assert_gt_bytes_le(&le64(2_100_000_000_000_001), &funded);
    let paid_plus_1 = b.add_u64_bytes(paid, &le64(1));
    let paid_1_res = b.add_u64_bytes(&paid_plus_1, residual);
    let accounted = b.add_u64_bytes(&paid_1_res, &fee);
    b.eq_bytes(&funded, &accounted);

    b.assert_gt_bytes_le(lock, &c(&499_999_999u32.to_le_bytes()));
    b.assert_gt_bytes_le(&c(&1_036_870_912u32.to_le_bytes()), lock);
    b.constant_equal(&vault[..2], &[0, 32]);

    let marker = [c(&[0x6a, 0x61, 32]), w_event].concat();
    let expected_tx = [
        c(&[2, 0, 0, 0, 2]),
        deposit[..36].to_vec(),
        c(&[0, 1, 0, 0, 128]),
        guard[..36].to_vec(),
        c(&[0, 7, 0, 0, 0, 3]),
        paid.to_vec(),
        c(&[22]),
        w_holder.clone(),
        le64(1),
        c(&[35]),
        marker.clone(),
        residual.to_vec(),
        c(&[34]),
        vault.to_vec(),
        lock.to_vec(),
    ]
    .concat();
    assert_eq!(expected_tx.len(), 210);
    b.eq_bytes(tx, &expected_tx);

    // 7. Reconstruct exact `checkpoint_digest` and `statement_digest`!
    b.assert_gt_bytes_le(expiry, ckpt_height);
    let cp = b.sha256(
        &[
            c(b"TL-STATE-ORACLE-CHECKPOINT-V1|"),
            c(&1u64.to_be_bytes()),
            pre_state_root.to_vec(),
            post_state_root.to_vec(),
            field_bytes(b"multi-attestor-quorum"),
            field_bytes(b"tl-oracle-quorum-2of3-v1"),
            att_root.to_vec(),
            reverse_bytes(ckpt_height),
            c(&6u64.to_be_bytes()),
            c(&[0]),
        ]
        .concat(),
    );
    b.eq_bytes(ckpt_digest_pub, &cp);

    let funding = b.sha256(
        &[
            c(b"TL-FUNDING-SET-V2|signet-51|"),
            deposit.to_vec(),
            guard.to_vec(),
        ]
        .concat(),
    );
    let payouts = b.sha256(
        &[
            c(b"TL-PAYOUT-VECTOR-V2|"),
            be32(2),
            paid.to_vec(),
            be32(22),
            w_holder,
            le64(1),
            be32(35),
            marker,
        ]
        .concat(),
    );
    let vault_id = b.lowercase_hex(&vault[2..]);
    let economics = b.sha256(
        &[
            c(b"TL-WHIR-ORACLE-SETTLEMENT-V1|"),
            cp,
            funding,
            u128_be_from_u64_le(&funded),
            payouts,
            be32(71),
            c(b"pqsbw1_"),
            vault_id,
            field_bytes(b"segwit-p2wsh-tags-v1"),
            u128_be_from_u64_le(residual),
            u128_be_from_u64_le(&fee),
            reverse_bytes(expiry),
            c(&[1]),
            field_bytes(b"shz/espresso-release-pqgc05/v1"),
            field_bytes(b"JohnsonBound"),
        ]
        .concat(),
    );
    let raw_hash = b.sha256(tx);
    let bound = b.sha256(
        &[
            c(b"TL-WHIR-ORACLE-SETTLEMENT-V2|signet-51|r1_f6_4_p16|ALL|"),
            economics,
            ckpt_block.to_vec(),
            raw_hash,
        ]
        .concat(),
    );
    b.eq_bytes(stmt_digest_pub, &bound);

    b.finish()
}
