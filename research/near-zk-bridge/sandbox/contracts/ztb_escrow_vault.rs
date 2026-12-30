#![no_std]

extern crate alloc;

#[path = "near_sys.rs"]
mod near_sys;

use alloc::string::String;
use alloc::vec::Vec;
use near_sys::*;

// Strictly allowlisted W9/W10 exports (ZERO admin transfer/withdraw/upgrade/unpause methods):
//   new, ft_on_transfer, vault_state, get_candidate, get_exit,
//   submit_btc_header, anchor_tl_statement, anchor_whir_tl_statement,
//   on_whir_anchor_verified, register_verified_exit,
//   begin_payout, on_payout_complete, recover_payout_from_receipt,
//   pause, reconcile_reserve

const TRANSFER_GAS: u64 = 20_000_000_000_000; // 20 TGas for usdc.ft_transfer
const MAX_CALLBACK_GAS: u64 = 25_000_000_000_000; // 25 TGas for on_payout_complete
const LOCAL_GAS_RESERVE: u64 = 3_000_000_000_000; // 3 TGas headroom to finish begin_payout
const WHIR_CALLBACK_GAS: u64 = 15_000_000_000_000; // 15 TGas for on_whir_anchor_verified
const WHIR_LOCAL_RESERVE: u64 = 12_000_000_000_000; // 12 TGas headroom for 2 cross-contract calls (up to 97 KB ZK proof)
const WHIR_MIN_VERIFIER_GAS: u64 = 40_000_000_000_000; // 40 TGas minimum for near_whir_verifier
const WHIR_CHAIN_ID: &str = "TLBT";
const MAX_WHIR_PROOF_BYTES: usize = 262_144;
const MAX_BTC_TX_BYTES: usize = 200_000;

const KEY_INIT: &[u8] = b"v:init";
const KEY_DOMAIN: &[u8] = b"v:domain";
const KEY_TOKEN: &[u8] = b"v:token";
const KEY_GUARDIAN: &[u8] = b"v:guardian";
const KEY_MIN_CONF: &[u8] = b"v:min_conf";
const KEY_WINDOW_CAP: &[u8] = b"v:win_cap";
const KEY_WINDOW_USED: &[u8] = b"v:win_used";
const KEY_ALLOW_PARTIAL: &[u8] = b"v:partial";
const KEY_PAUSED: &[u8] = b"v:paused";
const KEY_QUARANTINED: &[u8] = b"v:quarantined";
const KEY_CAND_SEQ: &[u8] = b"v:cand_seq";
const KEY_RESERVED: &[u8] = b"v:reserved";
const KEY_PAID_TOTAL: &[u8] = b"v:paid_total";
const KEY_TL_ROOT: &[u8] = b"v:tl_root";
const KEY_BTC_BEST_HASH: &[u8] = b"v:btc_best";
const KEY_BTC_BEST_HEIGHT: &[u8] = b"v:btc_height";
const KEY_BTC_BEST_WORK: &[u8] = b"v:btc_work";
const KEY_WHIR_VERIFIER: &[u8] = b"v:whir_ver";
const KEY_WHIR_VK_HASH: &[u8] = b"v:whir_vk";
const KEY_PENDING_ANCHOR: &[u8] = b"v:pend_anc";

const EXIT_PENDING: u8 = 0;
const EXIT_INFLIGHT: u8 = 1;
const EXIT_PAID: u8 = 2;

const MAX_CANONICAL_WALK: u64 = 4096;
const MAX_EXIT_COUNT: u64 = 65536;

fn assert_init() {
    require(storage_has(KEY_INIT), "vault not initialized");
}

fn read_32(key: &[u8]) -> [u8; 32] {
    let v = storage_read(key).unwrap_or_else(|| panic_str("missing 32B state"));
    require(v.len() == 32, "corrupt 32B state");
    let mut out = [0u8; 32];
    out.copy_from_slice(&v);
    out
}

fn key_prefixed(prefix: &[u8], body: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(prefix.len() + body.len());
    k.extend_from_slice(prefix);
    k.extend_from_slice(body);
    k
}

// ---------- Tagged Hashing (matches ZTB02_ABI / BRIDGE-SEC-02) ----------

fn tagged_hash(tag: &str, parts: &[&[u8]]) -> [u8; 32] {
    let mut total = tag.len() + 1;
    for p in parts {
        total += p.len();
    }
    let mut buf = Vec::with_capacity(total);
    buf.extend_from_slice(tag.as_bytes());
    buf.push(0);
    for p in parts {
        buf.extend_from_slice(p);
    }
    sha256(&buf)
}

fn named_hash(tag: &str, account: &str) -> [u8; 32] {
    let b = account.as_bytes();
    require(b.len() <= 255, "account len");
    let len_b = [b.len() as u8];
    tagged_hash(tag, &[&len_b, b])
}

fn exit_leaf_hash(domain: &[u8; 32], exit_id: &[u8; 32], dest: &str, amount: u64) -> [u8; 32] {
    let nd = named_hash("TLBRIDGE/NEAR-DEST/V1", dest);
    let amt = amount.to_le_bytes();
    tagged_hash("TLBRIDGE/EXIT-LEAF/V1", &[domain, exit_id, &nd, &amt])
}

fn exit_node_hash(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    tagged_hash("TLBRIDGE/EXIT-NODE/V1", &[left, right])
}

// ---------- Bitcoin Header Storage & PoW / Chainwork ----------

struct BtcHeaderRec {
    height: u64,
    prev: [u8; 32],
    merkle_root: [u8; 32],
    work: u128,
}

fn encode_btc_rec(r: &BtcHeaderRec) -> [u8; 88] {
    let mut b = [0u8; 88];
    b[0..8].copy_from_slice(&r.height.to_le_bytes());
    b[8..40].copy_from_slice(&r.prev);
    b[40..72].copy_from_slice(&r.merkle_root);
    b[72..88].copy_from_slice(&r.work.to_le_bytes());
    b
}

fn decode_btc_rec(b: &[u8]) -> BtcHeaderRec {
    require(b.len() == 88, "corrupt btc header rec");
    let mut prev = [0u8; 32];
    let mut merkle_root = [0u8; 32];
    prev.copy_from_slice(&b[8..40]);
    merkle_root.copy_from_slice(&b[40..72]);
    BtcHeaderRec {
        height: u64::from_le_bytes(b[0..8].try_into().unwrap()),
        prev,
        merkle_root,
        work: u128::from_le_bytes(b[72..88].try_into().unwrap()),
    }
}

fn get_btc_header(hash: &[u8; 32]) -> Option<BtcHeaderRec> {
    storage_read(&key_prefixed(b"bh:", hash)).map(|v| decode_btc_rec(&v))
}

fn put_btc_header(hash: &[u8; 32], rec: &BtcHeaderRec) {
    storage_write(&key_prefixed(b"bh:", hash), &encode_btc_rec(rec));
}

fn compact_to_target_le(nbits: u32) -> Option<[u8; 32]> {
    let exp = (nbits >> 24) as usize;
    let mant = nbits & 0x007f_ffff;
    if (nbits & 0x0080_0000) != 0 || mant == 0 || exp > 32 {
        return None;
    }
    let mut target = [0u8; 32];
    if exp >= 3 {
        let shift = exp - 3;
        for k in 0..3 {
            let byte = ((mant >> (8 * k)) & 0xff) as u8;
            if byte != 0 {
                if shift + k >= 32 {
                    return None;
                }
                target[shift + k] = byte;
            }
        }
    } else {
        let v = mant >> (8 * (3 - exp));
        target[0] = (v & 0xff) as u8;
        target[1] = ((v >> 8) & 0xff) as u8;
    }
    Some(target)
}

fn le256_lte(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut i = 32;
    while i > 0 {
        i -= 1;
        if a[i] < b[i] {
            return true;
        }
        if a[i] > b[i] {
            return false;
        }
    }
    true
}

fn bytes_to_u256(b: &[u8; 32]) -> [u64; 4] {
    [
        u64::from_le_bytes(b[0..8].try_into().unwrap()),
        u64::from_le_bytes(b[8..16].try_into().unwrap()),
        u64::from_le_bytes(b[16..24].try_into().unwrap()),
        u64::from_le_bytes(b[24..32].try_into().unwrap()),
    ]
}

fn u256_add1(a: [u64; 4]) -> ([u64; 4], bool) {
    let mut out = a;
    let mut carry = 1u64;
    for i in 0..4 {
        let (s, ov) = out[i].overflowing_add(carry);
        out[i] = s;
        carry = if ov { 1 } else { 0 };
        if carry == 0 {
            break;
        }
    }
    (out, carry != 0)
}

fn u256_gte(a: [u64; 4], b: [u64; 4]) -> bool {
    let mut i = 4;
    while i > 0 {
        i -= 1;
        if a[i] > b[i] {
            return true;
        }
        if a[i] < b[i] {
            return false;
        }
    }
    true
}

fn u256_sub(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    let mut out = [0u64; 4];
    let mut borrow = 0u64;
    for i in 0..4 {
        let (d1, b1) = a[i].overflowing_sub(b[i]);
        let (d2, b2) = d1.overflowing_sub(borrow);
        out[i] = d2;
        borrow = if b1 || b2 { 1 } else { 0 };
    }
    out
}

fn u256_shl1(a: [u64; 4]) -> [u64; 4] {
    [
        a[0] << 1,
        (a[1] << 1) | (a[0] >> 63),
        (a[2] << 1) | (a[1] >> 63),
        (a[3] << 1) | (a[2] >> 63),
    ]
}

fn u256_div(num: [u64; 4], den: [u64; 4]) -> [u64; 4] {
    let mut q = [0u64; 4];
    let mut r = [0u64; 4];
    let mut bit = 256usize;
    while bit > 0 {
        bit -= 1;
        r = u256_shl1(r);
        let limb = bit / 64;
        let off = bit % 64;
        r[0] |= (num[limb] >> off) & 1;
        if u256_gte(r, den) {
            r = u256_sub(r, den);
            q[limb] |= 1u64 << off;
        }
    }
    q
}

fn work_from_target_le(target_le: &[u8; 32]) -> u128 {
    let t = bytes_to_u256(target_le);
    let (tp1, ov) = u256_add1(t);
    if ov {
        return 1;
    }
    let not_t = [!t[0], !t[1], !t[2], !t[3]];
    let q = u256_div(not_t, tp1);
    let (w, w_ov) = u256_add1(q);
    if w_ov || w[2] != 0 || w[3] != 0 {
        return u128::MAX;
    }
    (w[0] as u128) | ((w[1] as u128) << 64)
}

/// Returns Some(confirmations) if `target_hash` lies on the canonical best chain.
/// Confirmations = best_height - target_height + 1 (>= 1).
fn canonical_confirmations(target_hash: &[u8; 32]) -> Option<u64> {
    let target = get_btc_header(target_hash)?;
    let best_hash = read_32(KEY_BTC_BEST_HASH);
    let best_height = storage_read_u64(KEY_BTC_BEST_HEIGHT);
    if target.height > best_height {
        return None;
    }
    let mut cur_hash = best_hash;
    let mut steps = 0u64;
    loop {
        let cur = get_btc_header(&cur_hash)?;
        if cur.height == target.height {
            if cur_hash == *target_hash {
                return Some(best_height - target.height + 1);
            }
            return None;
        }
        if cur.height < target.height || steps >= MAX_CANONICAL_WALK {
            return None;
        }
        cur_hash = cur.prev;
        steps += 1;
    }
}

// ---------- Bitcoin Non-Witness Transaction Parser ----------

fn read_varint(b: &[u8], pos: &mut usize) -> Option<u64> {
    let first = *b.get(*pos)?;
    *pos += 1;
    match first {
        0..=0xfc => Some(first as u64),
        0xfd => {
            if *pos + 2 > b.len() {
                return None;
            }
            let v = u16::from_le_bytes(b[*pos..*pos + 2].try_into().unwrap()) as u64;
            *pos += 2;
            Some(v)
        }
        0xfe => {
            if *pos + 4 > b.len() {
                return None;
            }
            let v = u32::from_le_bytes(b[*pos..*pos + 4].try_into().unwrap()) as u64;
            *pos += 4;
            Some(v)
        }
        0xff => {
            if *pos + 8 > b.len() {
                return None;
            }
            let v = u64::from_le_bytes(b[*pos..*pos + 8].try_into().unwrap());
            *pos += 8;
            Some(v)
        }
    }
}

fn tx_contains_op_return_packet(tx_bytes: &[u8], expected_packet: &[u8; 40]) -> bool {
    let mut pos = 0usize;
    if tx_bytes.len() < 10 {
        return false;
    }
    pos += 4; // version
    let txin_count = match read_varint(tx_bytes, &mut pos) {
        Some(n) if n > 0 && n <= 1024 => n,
        _ => return false, // rejects SegWit marker 0x00 as well
    };
    for _ in 0..txin_count {
        if pos + 36 > tx_bytes.len() {
            return false;
        }
        pos += 36; // prev txid (32) + prev vout (4)
        let script_len = match read_varint(tx_bytes, &mut pos) {
            Some(n) if n <= 100_000 => n as usize,
            _ => return false,
        };
        if pos + script_len + 4 > tx_bytes.len() {
            return false;
        }
        pos += script_len + 4; // scriptSig + sequence
    }
    let txout_count = match read_varint(tx_bytes, &mut pos) {
        Some(n) if n > 0 && n <= 1024 => n,
        _ => return false,
    };
    let mut found = false;
    for _ in 0..txout_count {
        if pos + 8 > tx_bytes.len() {
            return false;
        }
        pos += 8; // value
        let spk_len = match read_varint(tx_bytes, &mut pos) {
            Some(n) if n <= 100_000 => n as usize,
            _ => return false,
        };
        if pos + spk_len > tx_bytes.len() {
            return false;
        }
        let spk = &tx_bytes[pos..pos + spk_len];
        pos += spk_len;
        if spk.len() == 42 && spk[0] == 0x6a && spk[1] == 0x28 && &spk[2..42] == expected_packet {
            found = true;
        }
    }
    if pos + 4 != tx_bytes.len() {
        return false; // locktime (4B), no trailing data
    }
    found
}

// ---------- Anchor, Candidate, and Exit Storage Encodings ----------

struct AnchorRec {
    block_hash: [u8; 32],
    exit_count: u64,
    statement_hash: [u8; 32],
    stmt_version: u8,
}

fn put_anchor(exit_root: &[u8; 32], a: &AnchorRec) {
    let mut b = [0u8; 73];
    b[0..32].copy_from_slice(&a.block_hash);
    b[32..40].copy_from_slice(&a.exit_count.to_le_bytes());
    b[40..72].copy_from_slice(&a.statement_hash);
    b[72] = a.stmt_version;
    storage_write(&key_prefixed(b"anc:", exit_root), &b);
}

fn get_anchor(exit_root: &[u8; 32]) -> Option<AnchorRec> {
    let b = storage_read(&key_prefixed(b"anc:", exit_root))?;
    if b.len() != 73 {
        return None;
    }
    let mut block_hash = [0u8; 32];
    let mut statement_hash = [0u8; 32];
    block_hash.copy_from_slice(&b[0..32]);
    statement_hash.copy_from_slice(&b[40..72]);
    Some(AnchorRec {
        block_hash,
        exit_count: u64::from_le_bytes(b[32..40].try_into().unwrap()),
        statement_hash,
        stmt_version: b[72],
    })
}

struct ExitRec {
    dest: String,
    amount: u64,
    status: u8,
    attempt: u64,
    anchor_block: [u8; 32],
}

fn put_exit(exit_id: &[u8; 32], e: &ExitRec) {
    let db = e.dest.as_bytes();
    require(db.len() <= 64, "dest len");
    let mut out = Vec::with_capacity(50 + db.len());
    out.push(e.status);
    out.extend_from_slice(&e.amount.to_le_bytes());
    out.extend_from_slice(&e.attempt.to_le_bytes());
    out.extend_from_slice(&e.anchor_block);
    out.push(db.len() as u8);
    out.extend_from_slice(db);
    storage_write(&key_prefixed(b"ex:", exit_id), &out);
}

fn get_exit_rec(exit_id: &[u8; 32]) -> Option<ExitRec> {
    let b = storage_read(&key_prefixed(b"ex:", exit_id))?;
    if b.len() < 50 {
        return None;
    }
    let status = b[0];
    let amount = u64::from_le_bytes(b[1..9].try_into().unwrap());
    let attempt = u64::from_le_bytes(b[9..17].try_into().unwrap());
    let mut anchor_block = [0u8; 32];
    anchor_block.copy_from_slice(&b[17..49]);
    let dlen = b[49] as usize;
    if b.len() != 50 + dlen {
        return None;
    }
    let dest = String::from_utf8(b[50..50 + dlen].to_vec()).ok()?;
    Some(ExitRec {
        dest,
        amount,
        status,
        attempt,
        anchor_block,
    })
}

fn status_name(s: u8) -> &'static str {
    match s {
        EXIT_PENDING => "Pending",
        EXIT_INFLIGHT => "InFlight",
        EXIT_PAID => "Paid",
        _ => "Unknown",
    }
}

fn parse_deposit_msg(
    msg: &str,
    expected_domain_hex: &str,
    amount: u64,
    allow_partial: bool,
) -> Option<(String, u64)> {
    let mut parts = msg.split(':');
    let prefix = parts.next()?;
    let dom = parts.next()?;
    let script_hash = parts.next()?;
    let mode = parts.next()?;
    if prefix != "ZTB_DEPOSIT_MSG_V1" {
        return None;
    }
    if dom != expected_domain_hex {
        return None;
    }
    hex_decode_32(script_hash)?;
    match mode {
        "full" => {
            if parts.next().is_some() {
                return None;
            }
            Some((String::from(script_hash), amount))
        }
        "partial" => {
            if !allow_partial {
                return None;
            }
            let retain_str = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            let retain = parse_u64_strict(retain_str)?;
            if retain == 0 || retain > amount {
                return None;
            }
            Some((String::from(script_hash), retain))
        }
        _ => None,
    }
}

// ---------- Export 1: new ----------

#[no_mangle]
pub extern "C" fn new() {
    require(!storage_has(KEY_INIT), "vault already initialized");
    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));

    let domain_hex = args.get_str("domain_hex").unwrap_or_else(|| panic_str("missing domain_hex"));
    let domain = hex_decode_32(domain_hex).unwrap_or_else(|| panic_str("invalid domain_hex"));

    let token = args.get_str("token_account").unwrap_or_else(|| panic_str("missing token_account"));
    require(is_valid_account_id(token), "invalid token_account");

    let guardian = args.get_str("guardian").unwrap_or_else(|| panic_str("missing guardian"));
    require(is_valid_account_id(guardian), "invalid guardian");

    let btc_gen_hex =
        args.get_str("btc_genesis_hash").unwrap_or_else(|| panic_str("missing btc_genesis_hash"));
    let btc_gen =
        hex_decode_32(btc_gen_hex).unwrap_or_else(|| panic_str("invalid btc_genesis_hash"));

    let btc_gen_height = args.get_u64("btc_genesis_height").unwrap_or(0);
    let btc_min_conf = args.get_u64("btc_min_conf").unwrap_or(3);
    require(btc_min_conf >= 1 && btc_min_conf <= 1000, "invalid btc_min_conf");

    let window_cap = args.get_u64("window_cap").unwrap_or_else(|| panic_str("missing window_cap"));
    require(window_cap > 0, "window_cap must be positive");

    let tl_root_hex =
        args.get_str("initial_tl_root").unwrap_or_else(|| panic_str("missing initial_tl_root"));
    let tl_root =
        hex_decode_32(tl_root_hex).unwrap_or_else(|| panic_str("invalid initial_tl_root"));

    let allow_partial = args.get_bool("allow_partial_test").unwrap_or(false);

    let whir_verifier_opt = match args.get("whir_verifier_account") {
        None | Some(JsonVal::Null) => None,
        Some(JsonVal::Str(s)) => {
            require(is_valid_account_id(s), "invalid whir_verifier_account");
            require(s.as_str() != current_account_id().as_str(), "whir_verifier_account cannot be self");
            Some(s.as_str())
        }
        _ => panic_str("invalid whir_verifier_account"),
    };
    let whir_vk_opt = match args.get("whir_vk_hash_hex") {
        None | Some(JsonVal::Null) => None,
        Some(JsonVal::Str(s)) => {
            let vk = hex_decode_32(s).unwrap_or_else(|| panic_str("invalid whir_vk_hash_hex"));
            require(vk != [0u8; 32], "whir_vk_hash_hex must be non-zero");
            Some(vk)
        }
        _ => panic_str("invalid whir_vk_hash_hex"),
    };
    require(
        whir_verifier_opt.is_some() == whir_vk_opt.is_some(),
        "whir_verifier_account and whir_vk_hash_hex must be configured together",
    );

    storage_write(KEY_DOMAIN, &domain);
    storage_write_string(KEY_TOKEN, token);
    storage_write_string(KEY_GUARDIAN, guardian);
    storage_write_u64(KEY_MIN_CONF, btc_min_conf);
    storage_write_u64(KEY_WINDOW_CAP, window_cap);
    storage_write_u64(KEY_WINDOW_USED, 0);
    storage_write_bool(KEY_ALLOW_PARTIAL, allow_partial);
    storage_write_bool(KEY_PAUSED, false);
    storage_write_bool(KEY_QUARANTINED, false);
    storage_write_u64(KEY_CAND_SEQ, 0);
    storage_write_u64(KEY_RESERVED, 0);
    storage_write_u64(KEY_PAID_TOTAL, 0);
    storage_write(KEY_TL_ROOT, &tl_root);
    if let (Some(whir_ver), Some(whir_vk)) = (whir_verifier_opt, whir_vk_opt) {
        storage_write_string(KEY_WHIR_VERIFIER, whir_ver);
        storage_write(KEY_WHIR_VK_HASH, &whir_vk);
    }

    let gen_rec = BtcHeaderRec {
        height: btc_gen_height,
        prev: [0u8; 32],
        merkle_root: [0u8; 32],
        work: 0,
    };
    put_btc_header(&btc_gen, &gen_rec);
    storage_write(KEY_BTC_BEST_HASH, &btc_gen);
    storage_write_u64(KEY_BTC_BEST_HEIGHT, btc_gen_height);
    storage_write_u128(KEY_BTC_BEST_WORK, 0);
    storage_write(KEY_INIT, &[1]);

    value_return_str("{\"ok\":true}");
}

// ---------- Export 2: ft_on_transfer ----------

#[no_mangle]
pub extern "C" fn ft_on_transfer() {
    assert_init();
    let token = storage_read_string(KEY_TOKEN).unwrap_or_else(|| panic_str("no token pin"));
    require(predecessor_account_id() == token, "unauthorized token predecessor");

    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let sender = args.get_str("sender_id").unwrap_or_else(|| panic_str("missing sender_id"));
    let amount_u128 = args.get_u128("amount").unwrap_or_else(|| panic_str("invalid amount"));
    let msg = args.get_str("msg").unwrap_or("");

    let refund_all = || {
        value_return_str(&json_u128_str(amount_u128));
    };

    if storage_read_bool(KEY_PAUSED)
        || storage_read_bool(KEY_QUARANTINED)
        || amount_u128 == 0
        || amount_u128 > (u64::MAX as u128)
        || !is_valid_account_id(sender)
    {
        refund_all();
        return;
    }

    let amount = amount_u128 as u64;
    let domain = read_32(KEY_DOMAIN);
    let domain_hex = hex_encode(&domain);
    let allow_partial = storage_read_bool(KEY_ALLOW_PARTIAL);

    let (script_hash, retain) = match parse_deposit_msg(msg, &domain_hex, amount, allow_partial) {
        Some(v) => v,
        None => {
            refund_all();
            return;
        }
    };

    let win_used = storage_read_u64(KEY_WINDOW_USED);
    let win_cap = storage_read_u64(KEY_WINDOW_CAP);
    let new_win_used = match win_used.checked_add(retain) {
        Some(v) if v <= win_cap => v,
        _ => {
            refund_all();
            return;
        }
    };

    let unused = amount - retain;
    let seq = storage_read_u64(KEY_CAND_SEQ)
        .checked_add(1)
        .unwrap_or_else(|| panic_str("candidate seq overflow"));

    storage_write_u64(KEY_CAND_SEQ, seq);
    storage_write_u64(KEY_WINDOW_USED, new_win_used);

    // Store candidate JSON for inspectability
    let mut cand = String::from("{\"seq\":");
    cand.push_str(&u64_to_string(seq));
    cand.push_str(",\"sender\":");
    cand.push_str(&json_escape(sender));
    cand.push_str(",\"script_hash\":");
    cand.push_str(&json_escape(&script_hash));
    cand.push_str(",\"requested\":");
    cand.push_str(&json_u128_str(amount as u128));
    cand.push_str(",\"retain\":");
    cand.push_str(&json_u128_str(retain as u128));
    cand.push_str(",\"unused\":");
    cand.push_str(&json_u128_str(unused as u128));
    cand.push('}');
    storage_write(&key_prefixed(b"cand:", &seq.to_be_bytes()), cand.as_bytes());

    // Emit EXACT canonical deposit log matching NEARPAY01 / BRIDGE-SEC-02
    let mut log = String::from("ZTB_DEPOSIT_V1:");
    log.push_str(&domain_hex);
    log.push(':');
    log.push_str(&u64_to_string(seq));
    log.push(':');
    log.push_str(sender);
    log.push(':');
    log.push_str(&script_hash);
    log.push(':');
    log.push_str(&u64_to_string(amount));
    log.push(':');
    log.push_str(&u64_to_string(unused));
    log_str(&log);

    value_return_str(&json_u128_str(unused as u128));
}

// ---------- Export 3: vault_state ----------

#[no_mangle]
pub extern "C" fn vault_state() {
    assert_init();
    let domain_hex = hex_encode(&read_32(KEY_DOMAIN));
    let token = storage_read_string(KEY_TOKEN).unwrap_or_default();
    let guardian = storage_read_string(KEY_GUARDIAN).unwrap_or_default();
    let best_hash = hex_encode(&read_32(KEY_BTC_BEST_HASH));
    let best_height = storage_read_u64(KEY_BTC_BEST_HEIGHT);
    let best_work = storage_read_u128(KEY_BTC_BEST_WORK);
    let min_conf = storage_read_u64(KEY_MIN_CONF);
    let tl_root = hex_encode(&read_32(KEY_TL_ROOT));
    let cand_seq = storage_read_u64(KEY_CAND_SEQ);
    let win_used = storage_read_u64(KEY_WINDOW_USED);
    let win_cap = storage_read_u64(KEY_WINDOW_CAP);
    let reserved = storage_read_u64(KEY_RESERVED);
    let paid_total = storage_read_u64(KEY_PAID_TOTAL);
    let paused = storage_read_bool(KEY_PAUSED);
    let quarantined = storage_read_bool(KEY_QUARANTINED);
    let allow_partial = storage_read_bool(KEY_ALLOW_PARTIAL);

    let mut s = String::from("{\"domain_hex\":");
    s.push_str(&json_escape(&domain_hex));
    s.push_str(",\"token_account\":");
    s.push_str(&json_escape(&token));
    s.push_str(",\"guardian\":");
    s.push_str(&json_escape(&guardian));
    s.push_str(",\"btc_best_hash\":");
    s.push_str(&json_escape(&best_hash));
    s.push_str(",\"btc_best_height\":");
    s.push_str(&u64_to_string(best_height));
    s.push_str(",\"btc_best_work\":");
    s.push_str(&json_u128_str(best_work));
    s.push_str(",\"btc_min_conf\":");
    s.push_str(&u64_to_string(min_conf));
    s.push_str(",\"current_tl_root\":");
    s.push_str(&json_escape(&tl_root));
    s.push_str(",\"candidate_seq\":");
    s.push_str(&u64_to_string(cand_seq));
    s.push_str(",\"window_used\":");
    s.push_str(&json_u128_str(win_used as u128));
    s.push_str(",\"window_cap\":");
    s.push_str(&json_u128_str(win_cap as u128));
    s.push_str(",\"reserved\":");
    s.push_str(&json_u128_str(reserved as u128));
    s.push_str(",\"paid_total\":");
    s.push_str(&json_u128_str(paid_total as u128));
    s.push_str(",\"paused\":");
    s.push_str(if paused { "true" } else { "false" });
    s.push_str(",\"quarantined\":");
    s.push_str(if quarantined { "true" } else { "false" });
    s.push_str(",\"allow_partial_test\":");
    s.push_str(if allow_partial { "true" } else { "false" });
    let whir_ver = storage_read_string(KEY_WHIR_VERIFIER);
    s.push_str(",\"whir_decider_required\":");
    s.push_str(if whir_ver.is_some() { "true" } else { "false" });
    s.push_str(",\"whir_verifier_account\":");
    match &whir_ver {
        Some(v) => s.push_str(&json_escape(v)),
        None => s.push_str("null"),
    }
    s.push_str(",\"whir_vk_hash_hex\":");
    if storage_has(KEY_WHIR_VK_HASH) {
        s.push_str(&json_escape(&hex_encode(&read_32(KEY_WHIR_VK_HASH))));
    } else {
        s.push_str("null");
    }
    s.push_str(",\"pending_whir_anchor\":");
    s.push_str(if storage_has(KEY_PENDING_ANCHOR) { "true" } else { "false" });
    s.push('}');
    value_return_str(&s);
}

// ---------- Export 4: get_candidate ----------

#[no_mangle]
pub extern "C" fn get_candidate() {
    assert_init();
    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let seq = args.get_u64("seq").unwrap_or_else(|| panic_str("missing seq"));
    match storage_read(&key_prefixed(b"cand:", &seq.to_be_bytes())) {
        Some(v) => value_return_bytes(&v),
        None => value_return_str("null"),
    }
}

// ---------- Export 5: get_exit ----------

#[no_mangle]
pub extern "C" fn get_exit() {
    assert_init();
    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let id_hex = args.get_str("exit_id_hex").unwrap_or_else(|| panic_str("missing exit_id_hex"));
    let exit_id = hex_decode_32(id_hex).unwrap_or_else(|| panic_str("invalid exit_id_hex"));
    match get_exit_rec(&exit_id) {
        Some(e) => {
            let mut s = String::from("{\"exit_id_hex\":");
            s.push_str(&json_escape(id_hex));
            s.push_str(",\"dest\":");
            s.push_str(&json_escape(&e.dest));
            s.push_str(",\"amount\":");
            s.push_str(&json_u128_str(e.amount as u128));
            s.push_str(",\"status\":");
            s.push_str(&json_escape(status_name(e.status)));
            s.push_str(",\"attempt\":");
            s.push_str(&u64_to_string(e.attempt));
            s.push_str(",\"anchor_block_hash\":");
            s.push_str(&json_escape(&hex_encode(&e.anchor_block)));
            s.push('}');
            value_return_str(&s);
        }
        None => value_return_str("null"),
    }
}

// ---------- Export 6: submit_btc_header ----------

#[no_mangle]
pub extern "C" fn submit_btc_header() {
    assert_init();
    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let header_hex = args.get_str("header_hex").unwrap_or_else(|| panic_str("missing header_hex"));
    let header = hex_decode_lower(header_hex).unwrap_or_else(|| panic_str("invalid header_hex"));
    require(header.len() == 80, "btc header must be 80 bytes");

    let mut prev = [0u8; 32];
    let mut merkle_root = [0u8; 32];
    prev.copy_from_slice(&header[4..36]);
    merkle_root.copy_from_slice(&header[36..68]);
    let nbits = u32::from_le_bytes(header[72..76].try_into().unwrap());

    let block_hash = dsha256(&header);
    require(get_btc_header(&block_hash).is_none(), "btc header already exists");
    let parent = get_btc_header(&prev).unwrap_or_else(|| panic_str("unknown parent btc header"));

    let target = compact_to_target_le(nbits).unwrap_or_else(|| panic_str("invalid nBits target"));
    require(le256_lte(&block_hash, &target), "insufficient btc proof of work");

    let delta_work = work_from_target_le(&target);
    let new_work = parent.work.checked_add(delta_work).unwrap_or_else(|| panic_str("work overflow"));
    let new_height = parent.height.checked_add(1).unwrap_or_else(|| panic_str("height overflow"));

    let rec = BtcHeaderRec {
        height: new_height,
        prev,
        merkle_root,
        work: new_work,
    };
    put_btc_header(&block_hash, &rec);

    let best_work = storage_read_u128(KEY_BTC_BEST_WORK);
    let is_best = new_work > best_work;
    if is_best {
        storage_write(KEY_BTC_BEST_HASH, &block_hash);
        storage_write_u64(KEY_BTC_BEST_HEIGHT, new_height);
        storage_write_u128(KEY_BTC_BEST_WORK, new_work);
    }

    let mut s = String::from("{\"block_hash\":");
    s.push_str(&json_escape(&hex_encode(&block_hash)));
    s.push_str(",\"height\":");
    s.push_str(&u64_to_string(new_height));
    s.push_str(",\"work\":");
    s.push_str(&json_u128_str(new_work));
    s.push_str(",\"is_best\":");
    s.push_str(if is_best { "true" } else { "false" });
    s.push('}');
    value_return_str(&s);
}

// ---------- Shared BTC SPV + TLSTMT01/02 Validation & Borsh/WHIR Helpers ----------

struct ValidatedAnchor {
    block_hash: [u8; 32],
    conf: u64,
    stmt_version: u8,
    stmt_epoch: u64,
    stmt_hash: [u8; 32],
    prev_root: [u8; 32],
    next_root: [u8; 32],
    exit_root: [u8; 32],
    exit_count: u64,
}

fn validate_btc_and_statement(
    block_hash: [u8; 32],
    tx_bytes: &[u8],
    tx_index: u64,
    merkle_branch: &[[u8; 32]],
    stmt_bytes: &[u8],
    require_v2: bool,
) -> ValidatedAnchor {
    require(tx_bytes.len() != 64, "64-byte stripped btc tx forbidden");
    require(merkle_branch.len() <= 32, "merkle branch too deep");

    // 1. Canonical BTC chain & confirmation depth check
    let min_conf = storage_read_u64(KEY_MIN_CONF);
    let conf = canonical_confirmations(&block_hash)
        .unwrap_or_else(|| panic_str("btc block not on canonical chain"));
    require(conf >= min_conf, "insufficient btc confirmations");
    let hdr = get_btc_header(&block_hash).unwrap_or_else(|| panic_str("missing btc header"));

    // 2. Verify BTC tx SHA-256d Merkle inclusion into header.merkle_root
    let mut cur = dsha256(tx_bytes);
    let mut idx = tx_index;
    for sib in merkle_branch {
        let mut pair = [0u8; 64];
        if (idx & 1) == 1 {
            pair[0..32].copy_from_slice(sib);
            pair[32..64].copy_from_slice(&cur);
        } else {
            pair[0..32].copy_from_slice(&cur);
            pair[32..64].copy_from_slice(sib);
        }
        cur = dsha256(&pair);
        idx >>= 1;
    }
    require(cur == hdr.merkle_root, "invalid btc merkle proof");

    // 3. Parse TLSTMT01 (392 bytes) or TLSTMT02 (576 bytes, frozen Statement ABI v2)
    require(stmt_bytes.len() >= 8, "statement too short");
    let pinned_domain = read_32(KEY_DOMAIN);
    let current_root = read_32(KEY_TL_ROOT);

    let (bridge_magic, stmt_version, stmt_epoch, prev_root, next_root, exit_root, exit_count): (
        &[u8; 8],
        u8,
        u64,
        [u8; 32],
        [u8; 32],
        [u8; 32],
        u64,
    ) = if &stmt_bytes[0..8] == b"TLSTMT01" {
        require(!require_v2, "whir anchor requires TLSTMT02");
        require(stmt_bytes.len() == 392, "TLSTMT01 must be 392 bytes");
        require(&stmt_bytes[8..40] == &pinned_domain[..], "statement domain mismatch");
        let mut pr = [0u8; 32];
        let mut nr = [0u8; 32];
        let mut er = [0u8; 32];
        pr.copy_from_slice(&stmt_bytes[104..136]);
        nr.copy_from_slice(&stmt_bytes[136..168]);
        er.copy_from_slice(&stmt_bytes[296..328]);
        let epoch = u64::from_le_bytes(stmt_bytes[328..336].try_into().unwrap());
        let first_h = u64::from_le_bytes(stmt_bytes[336..344].try_into().unwrap());
        let last_h = u64::from_le_bytes(stmt_bytes[344..352].try_into().unwrap());
        let exit_cnt = u64::from_le_bytes(stmt_bytes[360..368].try_into().unwrap());
        let deposited = u64::from_le_bytes(stmt_bytes[368..376].try_into().unwrap());
        let minted = u64::from_le_bytes(stmt_bytes[376..384].try_into().unwrap());
        let burned = u64::from_le_bytes(stmt_bytes[384..392].try_into().unwrap());
        require(epoch > 0 && first_h <= last_h, "invalid TLSTMT01 interval");
        require(deposited >= minted && minted >= burned, "invalid TLSTMT01 supply");
        (b"TLBRDG01", 1u8, epoch, pr, nr, er, exit_cnt)
    } else if &stmt_bytes[0..8] == b"TLSTMT02" {
        require(stmt_bytes.len() == 576, "TLSTMT02 must be 576 bytes");
        require(&stmt_bytes[8..40] == &pinned_domain[..], "statement domain mismatch");
        let zero32 = [0u8; 32];
        let program = &stmt_bytes[40..72];
        let prev_program = &stmt_bytes[72..104];
        let _key = &stmt_bytes[104..136];
        require(program != &zero32[..], "TLSTMT02 program must be non-zero");
        require(prev_program != program, "TLSTMT02 prev_program must differ from program");

        let mut pr = [0u8; 32];
        let mut nr = [0u8; 32];
        let mut er = [0u8; 32];
        pr.copy_from_slice(&stmt_bytes[136..168]);
        nr.copy_from_slice(&stmt_bytes[168..200]);
        er.copy_from_slice(&stmt_bytes[456..488]);

        let epoch = u64::from_le_bytes(stmt_bytes[488..496].try_into().unwrap());
        let verifier_epoch = u64::from_le_bytes(stmt_bytes[496..504].try_into().unwrap());
        let first_h = u64::from_le_bytes(stmt_bytes[512..520].try_into().unwrap());
        let last_h = u64::from_le_bytes(stmt_bytes[520..528].try_into().unwrap());
        let exit_cnt = u64::from_le_bytes(stmt_bytes[536..544].try_into().unwrap());
        let deposited = u64::from_le_bytes(stmt_bytes[544..552].try_into().unwrap());
        let minted = u64::from_le_bytes(stmt_bytes[552..560].try_into().unwrap());
        let burned = u64::from_le_bytes(stmt_bytes[560..568].try_into().unwrap());
        let paid = u64::from_le_bytes(stmt_bytes[568..576].try_into().unwrap());

        require(epoch >= 1, "TLSTMT02 epoch must be >= 1");
        require(verifier_epoch >= 1, "TLSTMT02 verifier_epoch must be >= 1");
        let is_zero_prev = prev_program == &zero32[..];
        require(
            (verifier_epoch == 1) == is_zero_prev,
            "TLSTMT02 prev_program continuity mismatch",
        );
        require(first_h <= last_h, "invalid TLSTMT02 interval");
        require(
            deposited >= minted && minted >= burned && burned >= paid,
            "invalid TLSTMT02 supply",
        );
        (b"TLBRDG02", 2u8, epoch, pr, nr, er, exit_cnt)
    } else {
        panic_str("unsupported statement magic");
    };

    require(prev_root == current_root, "TL root CAS mismatch");
    require(next_root != prev_root, "TL root unchanged");
    require(exit_count <= MAX_EXIT_COUNT, "exit count exceeds bound");

    // 4. Verify 40-byte OP_RETURN packet (TLBRDG01/02 || sha256(statement)) inside tx outputs
    let stmt_hash = sha256(stmt_bytes);
    let mut packet = [0u8; 40];
    packet[0..8].copy_from_slice(bridge_magic);
    packet[8..40].copy_from_slice(&stmt_hash);
    require(
        tx_contains_op_return_packet(tx_bytes, &packet),
        "btc tx missing matching OP_RETURN anchor",
    );

    ValidatedAnchor {
        block_hash,
        conf,
        stmt_version,
        stmt_epoch,
        stmt_hash,
        prev_root,
        next_root,
        exit_root,
        exit_count,
    }
}

struct BorshReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BorshReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_fixed<const N: usize>(&mut self) -> Option<[u8; N]> {
        let end = self.pos.checked_add(N)?;
        if end > self.buf.len() {
            return None;
        }
        let mut out = [0u8; N];
        out.copy_from_slice(&self.buf[self.pos..end]);
        self.pos = end;
        Some(out)
    }

    fn read_u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.read_fixed::<4>()?))
    }

    fn read_u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.read_fixed::<8>()?))
    }

    fn read_bytes(&mut self, max_len: usize) -> Option<&'a [u8]> {
        let len = self.read_u32()? as usize;
        if len > max_len {
            return None;
        }
        let end = self.pos.checked_add(len)?;
        if end > self.buf.len() {
            return None;
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Some(slice)
    }

    fn read_vec_32(&mut self, max_items: usize) -> Option<Vec<[u8; 32]>> {
        let count = self.read_u32()? as usize;
        if count > max_items {
            return None;
        }
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(self.read_fixed::<32>()?);
        }
        Some(out)
    }

    fn is_eof(&self) -> bool {
        self.pos == self.buf.len()
    }
}

struct PendingWhirAnchor {
    block_hash: [u8; 32],
    prev_root: [u8; 32],
    next_root: [u8; 32],
    exit_root: [u8; 32],
    stmt_hash: [u8; 32],
    exit_count: u64,
    stmt_epoch: u64,
}

fn encode_pending_whir(p: &PendingWhirAnchor) -> [u8; 176] {
    let mut b = [0u8; 176];
    b[0..32].copy_from_slice(&p.block_hash);
    b[32..64].copy_from_slice(&p.prev_root);
    b[64..96].copy_from_slice(&p.next_root);
    b[96..128].copy_from_slice(&p.exit_root);
    b[128..160].copy_from_slice(&p.stmt_hash);
    b[160..168].copy_from_slice(&p.exit_count.to_le_bytes());
    b[168..176].copy_from_slice(&p.stmt_epoch.to_le_bytes());
    b
}

fn decode_pending_whir(b: &[u8]) -> Option<PendingWhirAnchor> {
    if b.len() != 176 {
        return None;
    }
    let mut block_hash = [0u8; 32];
    let mut prev_root = [0u8; 32];
    let mut next_root = [0u8; 32];
    let mut exit_root = [0u8; 32];
    let mut stmt_hash = [0u8; 32];
    block_hash.copy_from_slice(&b[0..32]);
    prev_root.copy_from_slice(&b[32..64]);
    next_root.copy_from_slice(&b[64..96]);
    exit_root.copy_from_slice(&b[96..128]);
    stmt_hash.copy_from_slice(&b[128..160]);
    Some(PendingWhirAnchor {
        block_hash,
        prev_root,
        next_root,
        exit_root,
        stmt_hash,
        exit_count: u64::from_le_bytes(b[160..168].try_into().unwrap()),
        stmt_epoch: u64::from_le_bytes(b[168..176].try_into().unwrap()),
    })
}

fn borsh_encode_verify_proof_args(
    vk_hash: &[u8; 32],
    public_inputs_json: &str,
    proof_bytes: &[u8],
) -> Vec<u8> {
    let pi = public_inputs_json.as_bytes();
    let mut out = Vec::with_capacity(32 + 4 + pi.len() + 4 + proof_bytes.len() + 1);
    out.extend_from_slice(vk_hash);
    out.extend_from_slice(&(pi.len() as u32).to_le_bytes());
    out.extend_from_slice(pi);
    out.extend_from_slice(&(proof_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(proof_bytes);
    out.push(0u8); // override_compact_lf: Option<Vec<u8>> = None
    out
}

// ---------- Export 7: anchor_tl_statement ----------

#[no_mangle]
pub extern "C" fn anchor_tl_statement() {
    assert_init();
    require(!storage_read_bool(KEY_QUARANTINED), "vault quarantined");
    require(
        !storage_has(KEY_WHIR_VERIFIER),
        "whir verifier required: use anchor_whir_tl_statement",
    );

    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let block_hash = hex_decode_32(
        args.get_str("block_hash_hex").unwrap_or_else(|| panic_str("missing block_hash_hex")),
    )
    .unwrap_or_else(|| panic_str("invalid block_hash_hex"));

    let tx_bytes = hex_decode_lower(
        args.get_str("tx_hex").unwrap_or_else(|| panic_str("missing tx_hex")),
    )
    .unwrap_or_else(|| panic_str("invalid tx_hex"));
    let tx_index = args.get_u64("tx_index").unwrap_or_else(|| panic_str("missing tx_index"));
    let branch_strs =
        args.get_str_arr("merkle_branch_hex").unwrap_or_else(|| panic_str("missing merkle_branch_hex"));
    require(branch_strs.len() <= 32, "merkle branch too deep");
    let mut merkle_branch = Vec::with_capacity(branch_strs.len());
    for sib_hex in &branch_strs {
        merkle_branch
            .push(hex_decode_32(sib_hex).unwrap_or_else(|| panic_str("invalid merkle sibling")));
    }

    let stmt_bytes = hex_decode_lower(
        args.get_str("statement_hex").unwrap_or_else(|| panic_str("missing statement_hex")),
    )
    .unwrap_or_else(|| panic_str("invalid statement_hex"));

    let v = validate_btc_and_statement(
        block_hash,
        &tx_bytes,
        tx_index,
        &merkle_branch,
        &stmt_bytes,
        false,
    );

    // Commit CAS state update and bind anchor to block_hash
    storage_write(KEY_TL_ROOT, &v.next_root);
    put_anchor(
        &v.exit_root,
        &AnchorRec {
            block_hash: v.block_hash,
            exit_count: v.exit_count,
            statement_hash: v.stmt_hash,
            stmt_version: v.stmt_version,
        },
    );

    let mut s = String::from("{\"statement_hash\":");
    s.push_str(&json_escape(&hex_encode(&v.stmt_hash)));
    s.push_str(",\"next_root\":");
    s.push_str(&json_escape(&hex_encode(&v.next_root)));
    s.push_str(",\"exit_root\":");
    s.push_str(&json_escape(&hex_encode(&v.exit_root)));
    s.push_str(",\"block_hash\":");
    s.push_str(&json_escape(&hex_encode(&v.block_hash)));
    s.push_str(",\"confirmations\":");
    s.push_str(&u64_to_string(v.conf));
    s.push_str(",\"stmt_version\":");
    s.push_str(&u64_to_string(v.stmt_version as u64));
    s.push('}');
    value_return_str(&s);
}

// ---------- Export 14: anchor_whir_tl_statement (W10 Native Keccak-WHIR Gate) ----------
//
// Borsh binary input layout:
//   block_hash:      [u8; 32]
//   tx_bytes:        Vec<u8>
//   tx_index:        u64
//   merkle_branch:   Vec<[u8; 32]>
//   statement_bytes: Vec<u8>  (576-byte TLSTMT02)
//   claimed_eval_24: [u8; 24] (LE Field64_3 element validated by verifier policy predicate)
//   proof_bytes:     Vec<u8>  (TLW1 Slot 0x01 Keccak-WHIR proof bytes)

#[no_mangle]
pub extern "C" fn anchor_whir_tl_statement() {
    assert_init();
    require(!storage_read_bool(KEY_QUARANTINED), "vault quarantined");
    let whir_verifier = storage_read_string(KEY_WHIR_VERIFIER)
        .unwrap_or_else(|| panic_str("whir verifier not configured"));
    let whir_vk_hash = read_32(KEY_WHIR_VK_HASH);
    require(!storage_has(KEY_PENDING_ANCHOR), "whir anchor already in flight");

    let input = read_input();
    let mut r = BorshReader::new(&input);
    let block_hash = r.read_fixed::<32>().unwrap_or_else(|| panic_str("borsh: block_hash"));
    let tx_bytes = r
        .read_bytes(MAX_BTC_TX_BYTES)
        .unwrap_or_else(|| panic_str("borsh: tx_bytes"));
    let tx_index = r.read_u64().unwrap_or_else(|| panic_str("borsh: tx_index"));
    let merkle_branch = r
        .read_vec_32(32)
        .unwrap_or_else(|| panic_str("borsh: merkle_branch"));
    let stmt_bytes = r
        .read_bytes(1024)
        .unwrap_or_else(|| panic_str("borsh: statement_bytes"));
    let claimed_eval_24 = r
        .read_fixed::<24>()
        .unwrap_or_else(|| panic_str("borsh: claimed_eval_24"));
    let proof_bytes = r
        .read_bytes(MAX_WHIR_PROOF_BYTES)
        .unwrap_or_else(|| panic_str("borsh: proof_bytes"));
    require(r.is_eof(), "borsh: trailing input bytes");
    require(!proof_bytes.is_empty(), "empty whir proof");

    let v = validate_btc_and_statement(
        block_hash,
        tx_bytes,
        tx_index,
        &merkle_branch,
        stmt_bytes,
        true,
    );

    // Construct canonical Slot 0x01 PublicInputsJson ON-CHAIN so callers cannot spoof
    // domain, epoch/nonce, vk_hash, or payout_commitment (= sha256(TLSTMT02_576B)).
    let pinned_domain = read_32(KEY_DOMAIN);
    let mut pi_json = String::from("{\"version\":1,\"slot_id\":1,\"chain_id\":\"");
    pi_json.push_str(WHIR_CHAIN_ID);
    pi_json.push_str("\",\"vault_id\":");
    pi_json.push_str(&json_escape(&hex_encode(&pinned_domain)));
    pi_json.push_str(",\"nonce\":");
    pi_json.push_str(&u64_to_string(v.stmt_epoch));
    pi_json.push_str(",\"vk_hash\":");
    pi_json.push_str(&json_escape(&hex_encode(&whir_vk_hash)));
    pi_json.push_str(",\"payouts\":null,\"payout_commitment\":");
    pi_json.push_str(&json_escape(&hex_encode(&v.stmt_hash)));
    pi_json.push_str(",\"claimed_eval\":");
    pi_json.push_str(&json_escape(&hex_encode(&claimed_eval_24)));
    pi_json.push('}');

    let verify_args = borsh_encode_verify_proof_args(&whir_vk_hash, &pi_json, proof_bytes);

    let verifier_gas = prepaid_gas()
        .saturating_sub(used_gas())
        .saturating_sub(WHIR_CALLBACK_GAS)
        .saturating_sub(WHIR_LOCAL_RESERVE);
    require(
        verifier_gas >= WHIR_MIN_VERIFIER_GAS,
        "insufficient prepaid gas for cross-contract WHIR verification",
    );

    let pending = PendingWhirAnchor {
        block_hash: v.block_hash,
        prev_root: v.prev_root,
        next_root: v.next_root,
        exit_root: v.exit_root,
        stmt_hash: v.stmt_hash,
        exit_count: v.exit_count,
        stmt_epoch: v.stmt_epoch,
    };
    storage_write(KEY_PENDING_ANCHOR, &encode_pending_whir(&pending));

    let current = current_account_id();
    let p_ver = promise_batch_create(&whir_verifier);
    promise_batch_action_call(p_ver, "verify_proof", &verify_args, 0u128, verifier_gas);
    let p_cb = promise_batch_then(p_ver, &current);
    promise_batch_action_call(
        p_cb,
        "on_whir_anchor_verified",
        b"{}",
        0u128,
        WHIR_CALLBACK_GAS,
    );
    promise_return(p_cb);
}

// ---------- Export 15: on_whir_anchor_verified (Private Callback) ----------

fn emit_whir_reject(domain_hex: &str, stmt_hash_hex: &str, reason: &str) {
    let mut log = String::from("ZTB_WHIR_ANCHOR_REJECTED_V1:");
    log.push_str(domain_hex);
    log.push(':');
    log.push_str(stmt_hash_hex);
    log.push(':');
    log.push_str(reason);
    log_str(&log);

    let mut s = String::from("{\"anchored\":false,\"reason\":");
    s.push_str(&json_escape(reason));
    s.push_str(",\"statement_hash\":");
    s.push_str(&json_escape(stmt_hash_hex));
    s.push('}');
    value_return_str(&s);
}

#[no_mangle]
pub extern "C" fn on_whir_anchor_verified() {
    assert_init();
    require(
        predecessor_account_id() == current_account_id(),
        "on_whir_anchor_verified is a private callback",
    );
    require(promise_results_count() == 1, "expected exactly 1 promise result");

    let raw_pending =
        storage_read(KEY_PENDING_ANCHOR).unwrap_or_else(|| panic_str("no pending whir anchor"));
    let pending = decode_pending_whir(&raw_pending)
        .unwrap_or_else(|| panic_str("corrupt pending whir anchor"));
    // Always release in-flight lock so rejected verifications never wedge the vault.
    storage_remove(KEY_PENDING_ANCHOR);

    let domain_hex = hex_encode(&read_32(KEY_DOMAIN));
    let stmt_hash_hex = hex_encode(&pending.stmt_hash);
    let expected_vk_hex = hex_encode(&read_32(KEY_WHIR_VK_HASH));

    let raw_res = match promise_result(0) {
        PromiseRes::Successful(b) => b,
        PromiseRes::Failed | PromiseRes::NotReady => {
            emit_whir_reject(&domain_hex, &stmt_hash_hex, "whir_verifier_rejected");
            return;
        }
    };

    // near_sdk `-> String` serializes its return value as a JSON string literal containing JSON.
    let inner_json_str = match parse_json(&raw_res) {
        Some(v) => match v.as_str() {
            Some(s) => String::from(s),
            None => {
                emit_whir_reject(&domain_hex, &stmt_hash_hex, "malformed_verifier_string");
                return;
            }
        },
        None => {
            emit_whir_reject(&domain_hex, &stmt_hash_hex, "malformed_verifier_outer_json");
            return;
        }
    };
    let receipt = match parse_json(inner_json_str.as_bytes()) {
        Some(r) => r,
        None => {
            emit_whir_reject(&domain_hex, &stmt_hash_hex, "malformed_verifier_receipt_json");
            return;
        }
    };

    let got_vk = receipt.get_str("vk_hash_hex").unwrap_or("");
    let got_pc = receipt.get_str("payout_commitment_hex").unwrap_or("");
    let got_nonce = receipt.get_u64("nonce");
    let got_ph_hex = receipt.get_str("proof_hash_hex").unwrap_or("");
    let got_mode = receipt.get_str("mode").unwrap_or("Unknown");

    if got_vk != expected_vk_hex
        || got_pc != stmt_hash_hex
        || got_nonce != Some(pending.stmt_epoch)
    {
        emit_whir_reject(&domain_hex, &stmt_hash_hex, "verifier_receipt_binding_mismatch");
        return;
    }

    let proof_hash = match hex_decode_32(got_ph_hex) {
        Some(h) => h,
        None => {
            emit_whir_reject(&domain_hex, &stmt_hash_hex, "invalid_verifier_proof_hash");
            return;
        }
    };
    let wp_key = key_prefixed(b"wp:", &proof_hash);
    if storage_has(&wp_key) {
        emit_whir_reject(&domain_hex, &stmt_hash_hex, "whir_proof_replayed");
        return;
    }

    if storage_read_bool(KEY_QUARANTINED) {
        emit_whir_reject(&domain_hex, &stmt_hash_hex, "vault_quarantined_before_callback");
        return;
    }
    if read_32(KEY_TL_ROOT) != pending.prev_root {
        emit_whir_reject(&domain_hex, &stmt_hash_hex, "tl_root_cas_changed_before_callback");
        return;
    }
    let min_conf = storage_read_u64(KEY_MIN_CONF);
    let conf = match canonical_confirmations(&pending.block_hash) {
        Some(c) if c >= min_conf => c,
        _ => {
            emit_whir_reject(&domain_hex, &stmt_hash_hex, "btc_finality_lost_before_callback");
            return;
        }
    };

    // Commit consumed WHIR proof nullifier, CAS state transition, and verified exit anchor
    storage_write(&wp_key, &[1]);
    storage_write(KEY_TL_ROOT, &pending.next_root);
    put_anchor(
        &pending.exit_root,
        &AnchorRec {
            block_hash: pending.block_hash,
            exit_count: pending.exit_count,
            statement_hash: pending.stmt_hash,
            stmt_version: 2,
        },
    );

    let exit_root_hex = hex_encode(&pending.exit_root);
    let mut log = String::from("ZTB_WHIR_ANCHOR_VERIFIED_V1:");
    log.push_str(&domain_hex);
    log.push(':');
    log.push_str(&stmt_hash_hex);
    log.push(':');
    log.push_str(got_ph_hex);
    log.push(':');
    log.push_str(&exit_root_hex);
    log_str(&log);

    let mut s = String::from("{\"anchored\":true,\"statement_hash\":");
    s.push_str(&json_escape(&stmt_hash_hex));
    s.push_str(",\"proof_hash\":");
    s.push_str(&json_escape(got_ph_hex));
    s.push_str(",\"vk_hash\":");
    s.push_str(&json_escape(got_vk));
    s.push_str(",\"mode\":");
    s.push_str(&json_escape(got_mode));
    s.push_str(",\"next_root\":");
    s.push_str(&json_escape(&hex_encode(&pending.next_root)));
    s.push_str(",\"exit_root\":");
    s.push_str(&json_escape(&exit_root_hex));
    s.push_str(",\"block_hash\":");
    s.push_str(&json_escape(&hex_encode(&pending.block_hash)));
    s.push_str(",\"confirmations\":");
    s.push_str(&u64_to_string(conf));
    s.push_str(",\"stmt_version\":2}");
    value_return_str(&s);
}

// ---------- Export 8: register_verified_exit ----------

#[no_mangle]
pub extern "C" fn register_verified_exit() {
    assert_init();
    require(!storage_read_bool(KEY_PAUSED), "vault paused");
    require(!storage_read_bool(KEY_QUARANTINED), "vault quarantined");

    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let exit_root = hex_decode_32(
        args.get_str("exit_root_hex").unwrap_or_else(|| panic_str("missing exit_root_hex")),
    )
    .unwrap_or_else(|| panic_str("invalid exit_root_hex"));
    let exit_id_hex =
        args.get_str("exit_id_hex").unwrap_or_else(|| panic_str("missing exit_id_hex"));
    let exit_id = hex_decode_32(exit_id_hex).unwrap_or_else(|| panic_str("invalid exit_id_hex"));
    let dest = args.get_str("dest").unwrap_or_else(|| panic_str("missing dest"));
    require(is_valid_account_id(dest), "invalid dest account");
    let amount = args.get_u64("amount").unwrap_or_else(|| panic_str("invalid amount"));
    require(amount > 0, "exit amount must be positive");
    let leaf_index = args.get_u64("leaf_index").unwrap_or_else(|| panic_str("missing leaf_index"));
    let proof_strs =
        args.get_str_arr("proof_hex").unwrap_or_else(|| panic_str("missing proof_hex"));
    require(proof_strs.len() <= 32, "exit proof too deep");

    // Verify anchor exists AND its Bitcoin block is still canonical with >= btc_min_conf
    let anc = get_anchor(&exit_root).unwrap_or_else(|| panic_str("unknown exit_root anchor"));
    let min_conf = storage_read_u64(KEY_MIN_CONF);
    let conf = canonical_confirmations(&anc.block_hash)
        .unwrap_or_else(|| panic_str("anchor block orphaned by btc reorg"));
    require(conf >= min_conf, "anchor confirmations below minimum");

    // Reject duplicate exit_id
    require(get_exit_rec(&exit_id).is_none(), "duplicate exit_id");

    // Verify exit leaf Merkle membership
    require(anc.exit_count > 0 && leaf_index < anc.exit_count, "exit leaf_index out of bounds");
    let domain = read_32(KEY_DOMAIN);
    if anc.stmt_version == 1 {
        let mut cur = exit_leaf_hash(&domain, &exit_id, dest, amount);
        let mut w = anc.exit_count;
        let mut idx = leaf_index;
        let mut used = 0usize;
        while w > 1 {
            let sib = idx ^ 1;
            if sib < w {
                require(used < proof_strs.len(), "missing exit merkle sibling");
                let sib_hash = hex_decode_32(&proof_strs[used])
                    .unwrap_or_else(|| panic_str("invalid proof hex"));
                used += 1;
                cur = if (idx & 1) == 1 {
                    exit_node_hash(&sib_hash, &cur)
                } else {
                    exit_node_hash(&cur, &sib_hash)
                };
            }
            idx >>= 1;
            w = (w + 1) / 2;
        }
        require(used == proof_strs.len(), "extra exit merkle sibling");
        require(cur == exit_root, "invalid exit merkle proof");
    } else if anc.stmt_version == 2 {
        require(proof_strs.len() == 16, "TLSTMT02 requires depth-16 exit merkle proof");
        let mut cur = exit_leaf_hash(&domain, &exit_id, dest, amount);
        let mut idx = leaf_index;
        for sib_hex in &proof_strs {
            let sib = hex_decode_32(sib_hex).unwrap_or_else(|| panic_str("invalid proof hex"));
            cur = if (idx & 1) == 1 {
                exit_node_hash(&sib, &cur)
            } else {
                exit_node_hash(&cur, &sib)
            };
            idx >>= 1;
        }
        let computed_root =
            tagged_hash("TLBRIDGE/EXIT-ROOT/V1", &[&anc.exit_count.to_le_bytes(), &cur]);
        require(computed_root == exit_root, "invalid depth-16 exit merkle proof");
    } else {
        panic_str("unsupported anchor stmt_version");
    }

    put_exit(
        &exit_id,
        &ExitRec {
            dest: String::from(dest),
            amount,
            status: EXIT_PENDING,
            attempt: 0,
            anchor_block: anc.block_hash,
        },
    );

    let mut s = String::from("{\"exit_id_hex\":");
    s.push_str(&json_escape(exit_id_hex));
    s.push_str(",\"status\":\"Pending\",\"dest\":");
    s.push_str(&json_escape(dest));
    s.push_str(",\"amount\":");
    s.push_str(&json_u128_str(amount as u128));
    s.push('}');
    value_return_str(&s);
}

// ---------- Export 9: begin_payout ----------

#[no_mangle]
pub extern "C" fn begin_payout() {
    assert_init();
    require(!storage_read_bool(KEY_PAUSED), "vault paused");
    require(!storage_read_bool(KEY_QUARANTINED), "vault quarantined");

    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let exit_id_hex =
        args.get_str("exit_id_hex").unwrap_or_else(|| panic_str("missing exit_id_hex"));
    let exit_id = hex_decode_32(exit_id_hex).unwrap_or_else(|| panic_str("invalid exit_id_hex"));

    let mut exit = get_exit_rec(&exit_id).unwrap_or_else(|| panic_str("unknown exit_id"));
    require(exit.status == EXIT_PENDING, "exit not pending");

    // Re-check canonical anchor before releasing funds
    let min_conf = storage_read_u64(KEY_MIN_CONF);
    let conf = canonical_confirmations(&exit.anchor_block)
        .unwrap_or_else(|| panic_str("exit anchor block orphaned by btc reorg"));
    require(conf >= min_conf, "exit anchor confirmations below minimum");

    let reserved = storage_read_u64(KEY_RESERVED);
    let new_reserved =
        reserved.checked_add(exit.amount).unwrap_or_else(|| panic_str("reserved overflow"));
    let next_attempt = exit.attempt.checked_add(1).unwrap_or_else(|| panic_str("attempt overflow"));

    // Compute callback gas from remaining prepaid gas (normal calls get MAX_CALLBACK_GAS;
    // low prepaid gas callers can naturally trigger callback OOG after ft_transfer for W8 tests)
    let rem = prepaid_gas()
        .saturating_sub(used_gas())
        .saturating_sub(TRANSFER_GAS)
        .saturating_sub(LOCAL_GAS_RESERVE);
    require(rem >= 100_000_000_000, "insufficient prepaid gas for payout");
    let callback_gas = rem.min(MAX_CALLBACK_GAS);

    exit.status = EXIT_INFLIGHT;
    exit.attempt = next_attempt;
    put_exit(&exit_id, &exit);
    storage_write_u64(KEY_RESERVED, new_reserved);

    let token = storage_read_string(KEY_TOKEN).unwrap_or_else(|| panic_str("no token pin"));
    let current = current_account_id();

    let mut ft_args = String::from("{\"receiver_id\":");
    ft_args.push_str(&json_escape(&exit.dest));
    ft_args.push_str(",\"amount\":");
    ft_args.push_str(&json_u128_str(exit.amount as u128));
    ft_args.push('}');

    let mut cb_args = String::from("{\"exit_id_hex\":");
    cb_args.push_str(&json_escape(exit_id_hex));
    cb_args.push_str(",\"attempt\":");
    cb_args.push_str(&u64_to_string(next_attempt));
    cb_args.push('}');

    let p_ft = promise_batch_create(&token);
    promise_batch_action_call(p_ft, "ft_transfer", ft_args.as_bytes(), 1u128, TRANSFER_GAS);
    let p_cb = promise_batch_then(p_ft, &current);
    promise_batch_action_call(
        p_cb,
        "on_payout_complete",
        cb_args.as_bytes(),
        0u128,
        callback_gas,
    );
    promise_return(p_cb);
}

// ---------- Export 10: on_payout_complete ----------

#[no_mangle]
pub extern "C" fn on_payout_complete() {
    assert_init();
    require(
        predecessor_account_id() == current_account_id(),
        "on_payout_complete is a private callback",
    );
    require(promise_results_count() == 1, "expected exactly 1 promise result");

    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let exit_id_hex =
        args.get_str("exit_id_hex").unwrap_or_else(|| panic_str("missing exit_id_hex"));
    let exit_id = hex_decode_32(exit_id_hex).unwrap_or_else(|| panic_str("invalid exit_id_hex"));
    let attempt = args.get_u64("attempt").unwrap_or_else(|| panic_str("missing attempt"));

    let mut exit = get_exit_rec(&exit_id).unwrap_or_else(|| panic_str("unknown exit_id"));
    require(exit.status == EXIT_INFLIGHT, "exit not in-flight");
    require(exit.attempt == attempt, "stale payout attempt");

    let reserved = storage_read_u64(KEY_RESERVED);
    require(reserved >= exit.amount, "reserved underflow");
    storage_write_u64(KEY_RESERVED, reserved - exit.amount);

    let domain_hex = hex_encode(&read_32(KEY_DOMAIN));

    match promise_result(0) {
        PromiseRes::Successful(_) => {
            exit.status = EXIT_PAID;
            put_exit(&exit_id, &exit);
            let paid = storage_read_u64(KEY_PAID_TOTAL);
            storage_write_u64(
                KEY_PAID_TOTAL,
                paid.checked_add(exit.amount).unwrap_or_else(|| panic_str("paid overflow")),
            );
            let mut log = String::from("ZTB_EXIT_PAID_V1:");
            log.push_str(&domain_hex);
            log.push(':');
            log.push_str(exit_id_hex);
            log.push(':');
            log.push_str(&u64_to_string(attempt));
            log.push(':');
            log.push_str(&exit.dest);
            log.push(':');
            log.push_str(&u64_to_string(exit.amount));
            log_str(&log);
            value_return_str("\"Paid\"");
        }
        PromiseRes::Failed | PromiseRes::NotReady => {
            exit.status = EXIT_PENDING;
            put_exit(&exit_id, &exit);
            let mut log = String::from("ZTB_EXIT_FAILED_V1:");
            log.push_str(&domain_hex);
            log.push(':');
            log.push_str(exit_id_hex);
            log.push(':');
            log.push_str(&u64_to_string(attempt));
            log_str(&log);
            value_return_str("\"Pending\"");
        }
    }
}

// ---------- Export 11: recover_payout_from_receipt (W8 NEARPAY-OUT) ----------

#[no_mangle]
pub extern "C" fn recover_payout_from_receipt() {
    assert_init();
    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let exit_id_hex =
        args.get_str("exit_id_hex").unwrap_or_else(|| panic_str("missing exit_id_hex"));
    let exit_id = hex_decode_32(exit_id_hex).unwrap_or_else(|| panic_str("invalid exit_id_hex"));
    let attempt = args.get_u64("attempt").unwrap_or_else(|| panic_str("missing attempt"));
    let receipt_hex = args
        .get_str("outgoing_receipt_id_hex")
        .unwrap_or_else(|| panic_str("missing outgoing_receipt_id_hex"));
    let receipt_id =
        hex_decode_32(receipt_hex).unwrap_or_else(|| panic_str("invalid outgoing_receipt_id_hex"));
    let dest = args.get_str("dest").unwrap_or_else(|| panic_str("missing dest"));
    let amount = args.get_u64("amount").unwrap_or_else(|| panic_str("missing amount"));
    let terminal_success =
        args.get_bool("terminal_success").unwrap_or_else(|| panic_str("missing terminal_success"));
    let digest_hex = args
        .get_str("recovery_digest_hex")
        .unwrap_or_else(|| panic_str("missing recovery_digest_hex"));
    let provided_digest =
        hex_decode_32(digest_hex).unwrap_or_else(|| panic_str("invalid recovery_digest_hex"));

    require(terminal_success, "recovery requires terminal_success=true");

    let mut exit = get_exit_rec(&exit_id).unwrap_or_else(|| panic_str("unknown exit_id"));
    require(exit.status == EXIT_INFLIGHT, "exit not in-flight");
    require(exit.attempt == attempt, "recovery attempt mismatch");
    require(exit.dest == dest, "recovery dest mismatch");
    require(exit.amount == amount, "recovery amount mismatch");

    let domain = read_32(KEY_DOMAIN);
    let named_dest = named_hash("TLBRIDGE/NEAR-DEST/V1", dest);
    let expected_digest = tagged_hash(
        "TLBRIDGE/NEARPAY-OUT/V1",
        &[
            &domain,
            &exit_id,
            &attempt.to_le_bytes(),
            &receipt_id,
            &named_dest,
            &amount.to_le_bytes(),
            &[1u8],
        ],
    );
    require(provided_digest == expected_digest, "invalid recovery digest");

    let rec_nul = tagged_hash("TLBRIDGE/RECOVERY-NULLIFIER/V1", &[&domain, &receipt_id]);
    let nul_key = key_prefixed(b"rn:", &rec_nul);
    require(!storage_has(&nul_key), "recovery receipt already consumed");
    storage_write(&nul_key, &[1]);

    let reserved = storage_read_u64(KEY_RESERVED);
    require(reserved >= exit.amount, "reserved underflow");
    storage_write_u64(KEY_RESERVED, reserved - exit.amount);

    let paid = storage_read_u64(KEY_PAID_TOTAL);
    storage_write_u64(
        KEY_PAID_TOTAL,
        paid.checked_add(exit.amount).unwrap_or_else(|| panic_str("paid overflow")),
    );

    exit.status = EXIT_PAID;
    put_exit(&exit_id, &exit);

    let mut log = String::from("ZTB_EXIT_RECOVERED_V1:");
    log.push_str(&hex_encode(&domain));
    log.push(':');
    log.push_str(exit_id_hex);
    log.push(':');
    log.push_str(&u64_to_string(attempt));
    log.push(':');
    log.push_str(receipt_hex);
    log.push(':');
    log.push_str(dest);
    log.push(':');
    log.push_str(&u64_to_string(amount));
    log_str(&log);

    let mut s = String::from("{\"status\":\"Paid\",\"recovery_nullifier_hex\":");
    s.push_str(&json_escape(&hex_encode(&rec_nul)));
    s.push('}');
    value_return_str(&s);
}

// ---------- Export 12: pause (guardian pause-only) ----------

#[no_mangle]
pub extern "C" fn pause() {
    assert_init();
    let guardian = storage_read_string(KEY_GUARDIAN).unwrap_or_else(|| panic_str("no guardian"));
    require(predecessor_account_id() == guardian, "only guardian may pause");
    storage_write_bool(KEY_PAUSED, true);
    let mut log = String::from("ZTB_VAULT_PAUSED_V1:");
    log.push_str(&hex_encode(&read_32(KEY_DOMAIN)));
    log.push(':');
    log.push_str(&guardian);
    log_str(&log);
    value_return_str("{\"paused\":true}");
}

// ---------- Export 13: reconcile_reserve ----------

#[no_mangle]
pub extern "C" fn reconcile_reserve() {
    assert_init();
    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let observed = args
        .get_u128("observed_balance")
        .unwrap_or_else(|| panic_str("missing observed_balance"));
    let liabilities = args
        .get_u128("reported_liabilities")
        .unwrap_or_else(|| panic_str("missing reported_liabilities"));
    let reserved = storage_read_u64(KEY_RESERVED) as u128;

    let required = liabilities.checked_add(reserved);
    let shortfall: u128 = match required {
        Some(req_amt) if observed >= req_amt => 0,
        Some(req_amt) => req_amt - observed,
        None => u128::MAX,
    };

    if shortfall > 0 {
        storage_write_bool(KEY_QUARANTINED, true);
        let mut log = String::from("ZTB_VAULT_QUARANTINED_V1:");
        log.push_str(&hex_encode(&read_32(KEY_DOMAIN)));
        log.push(':');
        log.push_str(&u128_to_string(observed));
        log.push(':');
        log.push_str(&u128_to_string(required.unwrap_or(u128::MAX)));
        log.push(':');
        log.push_str(&u128_to_string(shortfall));
        log_str(&log);
    }

    let quarantined = storage_read_bool(KEY_QUARANTINED);
    let mut s = String::from("{\"quarantined\":");
    s.push_str(if quarantined { "true" } else { "false" });
    s.push_str(",\"shortfall\":");
    s.push_str(&json_u128_str(shortfall));
    s.push('}');
    value_return_str(&s);
}
