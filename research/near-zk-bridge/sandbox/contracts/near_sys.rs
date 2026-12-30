// Minimal zero-dependency NEAR WASM host bindings, bump allocator, and strict parsers.
// Compiled directly with `rustc --edition 2021 --crate-type cdylib --target wasm32-unknown-unknown`
// (no Cargo.toml, no external crates, matching TradeLayer-Rust's zero-crate supply-chain policy).
#![allow(dead_code)]

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::fmt::Write as _;

// ---------- Bump Allocator (single-threaded ephemeral WASM execution) ----------

struct BumpAlloc;

static mut HEAP_POS: usize = 0;
static mut HEAP_END: usize = 0;

#[global_allocator]
static ALLOC: BumpAlloc = BumpAlloc;

unsafe impl GlobalAlloc for BumpAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align().max(8);
        let size = layout.size();
        if size == 0 {
            return align as *mut u8;
        }
        let mut pos = (HEAP_POS + align - 1) & !(align - 1);
        let new_pos = match pos.checked_add(size) {
            Some(p) => p,
            None => return core::ptr::null_mut(),
        };
        if new_pos > HEAP_END {
            let needed = new_pos - HEAP_END;
            let pages = (needed + 65535) / 65536;
            let prev = core::arch::wasm32::memory_grow(0, pages);
            if prev == usize::MAX {
                return core::ptr::null_mut();
            }
            let base = prev * 65536;
            if HEAP_END == 0 || base != HEAP_END {
                pos = (base + align - 1) & !(align - 1);
            }
            HEAP_END = base + pages * 65536;
            let final_pos = match pos.checked_add(size) {
                Some(p) => p,
                None => return core::ptr::null_mut(),
            };
            if final_pos > HEAP_END {
                let extra = ((final_pos - HEAP_END) + 65535) / 65536;
                let prev2 = core::arch::wasm32::memory_grow(0, extra);
                if prev2 == usize::MAX {
                    return core::ptr::null_mut();
                }
                HEAP_END = (prev2 + extra) * 65536;
            }
            HEAP_POS = final_pos;
            return pos as *mut u8;
        }
        HEAP_POS = new_pos;
        pos as *mut u8
    }

    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {}
}

struct StackBuf {
    buf: [u8; 256],
    len: usize,
}

impl core::fmt::Write for StackBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let avail = self.buf.len().saturating_sub(self.len);
        let n = bytes.len().min(avail);
        self.buf[self.len..self.len + n].copy_from_slice(&bytes[..n]);
        self.len += n;
        Ok(())
    }
}

#[panic_handler]
fn on_panic(info: &core::panic::PanicInfo) -> ! {
    let mut sb = StackBuf {
        buf: [0u8; 256],
        len: 0,
    };
    let _ = write!(sb, "{}", info);
    unsafe {
        env::panic_utf8(sb.len as u64, sb.buf.as_ptr() as u64);
    }
}

// ---------- NEAR VM Host Imports ----------

pub mod env {
    #[link(wasm_import_module = "env")]
    extern "C" {
        pub fn read_register(register_id: u64, ptr: u64);
        pub fn register_len(register_id: u64) -> u64;
        pub fn current_account_id(register_id: u64);
        pub fn signer_account_id(register_id: u64);
        pub fn predecessor_account_id(register_id: u64);
        pub fn input(register_id: u64);
        pub fn block_index() -> u64;
        pub fn block_timestamp() -> u64;
        pub fn attached_deposit(balance_ptr: u64);
        pub fn prepaid_gas() -> u64;
        pub fn used_gas() -> u64;
        pub fn sha256(value_len: u64, value_ptr: u64, register_id: u64);
        pub fn value_return(value_len: u64, value_ptr: u64);
        pub fn panic_utf8(len: u64, ptr: u64) -> !;
        pub fn log_utf8(len: u64, ptr: u64);
        pub fn storage_write(
            key_len: u64,
            key_ptr: u64,
            value_len: u64,
            value_ptr: u64,
            register_id: u64,
        ) -> u64;
        pub fn storage_read(key_len: u64, key_ptr: u64, register_id: u64) -> u64;
        pub fn storage_remove(key_len: u64, key_ptr: u64, register_id: u64) -> u64;
        pub fn storage_has_key(key_len: u64, key_ptr: u64) -> u64;
        pub fn promise_batch_create(account_id_len: u64, account_id_ptr: u64) -> u64;
        pub fn promise_batch_then(
            promise_index: u64,
            account_id_len: u64,
            account_id_ptr: u64,
        ) -> u64;
        pub fn promise_batch_action_function_call(
            promise_index: u64,
            method_name_len: u64,
            method_name_ptr: u64,
            arguments_len: u64,
            arguments_ptr: u64,
            amount_ptr: u64,
            gas: u64,
        );
        pub fn promise_results_count() -> u64;
        pub fn promise_result(result_idx: u64, register_id: u64) -> u64;
        pub fn promise_return(promise_id: u64);
    }
}

const REG_TMP: u64 = 0;
const REG_EVICT: u64 = 1;

pub fn panic_str(msg: &str) -> ! {
    let b = msg.as_bytes();
    unsafe { env::panic_utf8(b.len() as u64, b.as_ptr() as u64) }
}

pub fn require(cond: bool, msg: &str) {
    if !cond {
        panic_str(msg);
    }
}

pub fn log_str(msg: &str) {
    let b = msg.as_bytes();
    unsafe { env::log_utf8(b.len() as u64, b.as_ptr() as u64) }
}

pub fn value_return_bytes(data: &[u8]) {
    unsafe { env::value_return(data.len() as u64, data.as_ptr() as u64) }
}

pub fn value_return_str(s: &str) {
    value_return_bytes(s.as_bytes());
}

fn read_reg(reg: u64) -> Vec<u8> {
    let len = unsafe { env::register_len(reg) };
    if len == u64::MAX || len == 0 {
        return Vec::new();
    }
    let mut out = vec![0u8; len as usize];
    unsafe { env::read_register(reg, out.as_mut_ptr() as u64) };
    out
}

pub fn read_input() -> Vec<u8> {
    unsafe { env::input(REG_TMP) };
    read_reg(REG_TMP)
}

pub fn current_account_id() -> String {
    unsafe { env::current_account_id(REG_TMP) };
    String::from_utf8(read_reg(REG_TMP)).unwrap_or_else(|_| panic_str("bad current_account_id"))
}

pub fn predecessor_account_id() -> String {
    unsafe { env::predecessor_account_id(REG_TMP) };
    String::from_utf8(read_reg(REG_TMP)).unwrap_or_else(|_| panic_str("bad predecessor_account_id"))
}

#[allow(dead_code)]
pub fn signer_account_id() -> String {
    unsafe { env::signer_account_id(REG_TMP) };
    String::from_utf8(read_reg(REG_TMP)).unwrap_or_else(|_| panic_str("bad signer_account_id"))
}

pub fn attached_deposit() -> u128 {
    let mut buf = [0u8; 16];
    unsafe { env::attached_deposit(buf.as_mut_ptr() as u64) };
    u128::from_le_bytes(buf)
}

#[allow(dead_code)]
pub fn block_height() -> u64 {
    unsafe { env::block_index() }
}

#[allow(dead_code)]
pub fn block_timestamp() -> u64 {
    unsafe { env::block_timestamp() }
}

pub fn prepaid_gas() -> u64 {
    unsafe { env::prepaid_gas() }
}

pub fn used_gas() -> u64 {
    unsafe { env::used_gas() }
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    unsafe { env::sha256(data.len() as u64, data.as_ptr() as u64, REG_TMP) };
    let v = read_reg(REG_TMP);
    require(v.len() == 32, "sha256 len");
    let mut out = [0u8; 32];
    out.copy_from_slice(&v);
    out
}

pub fn dsha256(data: &[u8]) -> [u8; 32] {
    let h1 = sha256(data);
    sha256(&h1)
}

// ---------- Storage helpers ----------

pub fn storage_has(key: &[u8]) -> bool {
    unsafe { env::storage_has_key(key.len() as u64, key.as_ptr() as u64) != 0 }
}

pub fn storage_read(key: &[u8]) -> Option<Vec<u8>> {
    let ok = unsafe { env::storage_read(key.len() as u64, key.as_ptr() as u64, REG_TMP) };
    if ok == 0 {
        None
    } else {
        Some(read_reg(REG_TMP))
    }
}

pub fn storage_write(key: &[u8], val: &[u8]) {
    unsafe {
        env::storage_write(
            key.len() as u64,
            key.as_ptr() as u64,
            val.len() as u64,
            val.as_ptr() as u64,
            REG_EVICT,
        );
    }
}

pub fn storage_remove(key: &[u8]) -> bool {
    unsafe { env::storage_remove(key.len() as u64, key.as_ptr() as u64, REG_EVICT) != 0 }
}

pub fn storage_read_u64(key: &[u8]) -> u64 {
    match storage_read(key) {
        Some(v) if v.len() == 8 => u64::from_le_bytes(v.try_into().unwrap()),
        _ => 0,
    }
}

pub fn storage_write_u64(key: &[u8], val: u64) {
    storage_write(key, &val.to_le_bytes());
}

#[allow(dead_code)]
pub fn storage_read_u128(key: &[u8]) -> u128 {
    match storage_read(key) {
        Some(v) if v.len() == 16 => u128::from_le_bytes(v.try_into().unwrap()),
        _ => 0,
    }
}

#[allow(dead_code)]
pub fn storage_write_u128(key: &[u8], val: u128) {
    storage_write(key, &val.to_le_bytes());
}

#[allow(dead_code)]
pub fn storage_read_bool(key: &[u8]) -> bool {
    matches!(storage_read(key), Some(v) if !v.is_empty() && v[0] != 0)
}

#[allow(dead_code)]
pub fn storage_write_bool(key: &[u8], val: bool) {
    storage_write(key, &[if val { 1 } else { 0 }]);
}

pub fn storage_read_string(key: &[u8]) -> Option<String> {
    storage_read(key).map(|v| String::from_utf8(v).unwrap_or_else(|_| panic_str("bad utf8")))
}

pub fn storage_write_string(key: &[u8], s: &str) {
    storage_write(key, s.as_bytes());
}

// ---------- Promise helpers ----------

pub fn promise_batch_create(account_id: &str) -> u64 {
    let b = account_id.as_bytes();
    unsafe { env::promise_batch_create(b.len() as u64, b.as_ptr() as u64) }
}

pub fn promise_batch_then(promise_idx: u64, account_id: &str) -> u64 {
    let b = account_id.as_bytes();
    unsafe { env::promise_batch_then(promise_idx, b.len() as u64, b.as_ptr() as u64) }
}

pub fn promise_batch_action_call(
    promise_idx: u64,
    method: &str,
    args: &[u8],
    deposit: u128,
    gas: u64,
) {
    let m = method.as_bytes();
    let dep = deposit.to_le_bytes();
    unsafe {
        env::promise_batch_action_function_call(
            promise_idx,
            m.len() as u64,
            m.as_ptr() as u64,
            args.len() as u64,
            args.as_ptr() as u64,
            dep.as_ptr() as u64,
            gas,
        );
    }
}

pub fn promise_return(promise_idx: u64) {
    unsafe { env::promise_return(promise_idx) }
}

pub fn promise_results_count() -> u64 {
    unsafe { env::promise_results_count() }
}

pub enum PromiseRes {
    NotReady,
    Successful(Vec<u8>),
    Failed,
}

pub fn promise_result(idx: u64) -> PromiseRes {
    match unsafe { env::promise_result(idx, REG_TMP) } {
        0 => PromiseRes::NotReady,
        1 => PromiseRes::Successful(read_reg(REG_TMP)),
        _ => PromiseRes::Failed,
    }
}

// ---------- Validation, Hex, Decimal, Account ID ----------

pub fn is_valid_account_id(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 2 || b.len() > 64 {
        return false;
    }
    let mut prev_sep = true;
    for &c in b {
        let is_alnum = c.is_ascii_lowercase() || c.is_ascii_digit();
        let is_sep = c == b'.' || c == b'_' || c == b'-';
        if !is_alnum && !is_sep {
            return false;
        }
        if is_sep && prev_sep {
            return false;
        }
        prev_sep = is_sep;
    }
    !prev_sep
}

pub fn parse_u128_strict(s: &str) -> Option<u128> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 39 {
        return None;
    }
    if b.len() > 1 && b[0] == b'0' {
        return None;
    }
    let mut acc: u128 = 0;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add((c - b'0') as u128)?;
    }
    Some(acc)
}

pub fn parse_u64_strict(s: &str) -> Option<u64> {
    let v = parse_u128_strict(s)?;
    u64::try_from(v).ok()
}

pub fn u128_to_string(mut v: u128) -> String {
    if v == 0 {
        return String::from("0");
    }
    let mut buf = [0u8; 40];
    let mut i = buf.len();
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    String::from_utf8(buf[i..].to_vec()).unwrap()
}

pub fn u64_to_string(v: u64) -> String {
    u128_to_string(v as u128)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0f) as usize]);
    }
    String::from_utf8(out).unwrap()
}

fn hex_nibble_lower(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

pub fn hex_decode_lower(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if b.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() / 2);
    let mut i = 0;
    while i < b.len() {
        let hi = hex_nibble_lower(b[i])?;
        let lo = hex_nibble_lower(b[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

pub fn hex_decode_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let v = hex_decode_lower(s)?;
    let mut out = [0u8; 32];
    out.copy_from_slice(&v);
    Some(out)
}

// ---------- Minimal Strict JSON Parser & Writer ----------

#[derive(Clone, Debug)]
pub enum JsonVal {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(Vec<(String, JsonVal)>),
}

impl JsonVal {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_obj(&self) -> Option<&[(String, JsonVal)]> {
        match self {
            JsonVal::Obj(v) => Some(v),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&JsonVal> {
        let obj = self.as_obj()?;
        for (k, v) in obj {
            if k == key {
                return Some(v);
            }
        }
        None
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            JsonVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        match self.get(key)? {
            JsonVal::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn get_u64(&self, key: &str) -> Option<u64> {
        match self.get(key)? {
            JsonVal::Num(s) | JsonVal::Str(s) => parse_u64_strict(s),
            _ => None,
        }
    }

    pub fn get_u128(&self, key: &str) -> Option<u128> {
        match self.get(key)? {
            JsonVal::Num(s) | JsonVal::Str(s) => parse_u128_strict(s),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub fn get_str_arr(&self, key: &str) -> Option<Vec<String>> {
        match self.get(key)? {
            JsonVal::Arr(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        JsonVal::Str(s) => out.push(s.clone()),
                        _ => return None,
                    }
                }
                Some(out)
            }
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.b.len() {
            match self.b[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.b.get(self.pos).copied()
    }

    fn parse_val(&mut self, depth: usize) -> Option<JsonVal> {
        if depth > 16 {
            return None;
        }
        match self.peek()? {
            b'{' => self.parse_obj(depth + 1),
            b'[' => self.parse_arr(depth + 1),
            b'"' => self.parse_str().map(JsonVal::Str),
            b't' => {
                if self.b.get(self.pos..self.pos + 4) == Some(b"true") {
                    self.pos += 4;
                    Some(JsonVal::Bool(true))
                } else {
                    None
                }
            }
            b'f' => {
                if self.b.get(self.pos..self.pos + 5) == Some(b"false") {
                    self.pos += 5;
                    Some(JsonVal::Bool(false))
                } else {
                    None
                }
            }
            b'n' => {
                if self.b.get(self.pos..self.pos + 4) == Some(b"null") {
                    self.pos += 4;
                    Some(JsonVal::Null)
                } else {
                    None
                }
            }
            b'-' | b'0'..=b'9' => self.parse_num().map(JsonVal::Num),
            _ => None,
        }
    }

    fn parse_str(&mut self) -> Option<String> {
        self.skip_ws();
        if self.b.get(self.pos) != Some(&b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = Vec::new();
        while self.pos < self.b.len() {
            let c = self.b[self.pos];
            self.pos += 1;
            if c == b'"' {
                return String::from_utf8(out).ok();
            }
            if c == b'\\' {
                if self.pos >= self.b.len() {
                    return None;
                }
                let esc = self.b[self.pos];
                self.pos += 1;
                match esc {
                    b'"' => out.push(b'"'),
                    b'\\' => out.push(b'\\'),
                    b'/' => out.push(b'/'),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    _ => return None,
                }
            } else if c < 0x20 {
                return None;
            } else {
                out.push(c);
            }
        }
        None
    }

    fn parse_num(&mut self) -> Option<String> {
        self.skip_ws();
        let start = self.pos;
        if self.b.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        let digit_start = self.pos;
        while self.pos < self.b.len() && self.b[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos == digit_start {
            return None;
        }
        if self.b.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            let frac_start = self.pos;
            while self.pos < self.b.len() && self.b[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return None;
            }
        }
        if matches!(self.b.get(self.pos), Some(&b'e' | &b'E')) {
            self.pos += 1;
            if matches!(self.b.get(self.pos), Some(&b'+' | &b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while self.pos < self.b.len() && self.b[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return None;
            }
        }
        String::from_utf8(self.b[start..self.pos].to_vec()).ok()
    }

    fn parse_arr(&mut self, depth: usize) -> Option<JsonVal> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(JsonVal::Arr(items));
        }
        loop {
            items.push(self.parse_val(depth)?);
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Some(JsonVal::Arr(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_obj(&mut self, depth: usize) -> Option<JsonVal> {
        self.pos += 1; // '{'
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(JsonVal::Obj(entries));
        }
        loop {
            let k = self.parse_str()?;
            if self.peek() != Some(b':') {
                return None;
            }
            self.pos += 1;
            let v = self.parse_val(depth)?;
            entries.push((k, v));
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(JsonVal::Obj(entries));
                }
                _ => return None,
            }
        }
    }
}

pub fn parse_json(bytes: &[u8]) -> Option<JsonVal> {
    let mut p = JsonParser { b: bytes, pos: 0 };
    let v = p.parse_val(0)?;
    p.skip_ws();
    if p.pos != p.b.len() {
        return None;
    }
    Some(v)
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn json_u128_str(v: u128) -> String {
    let mut s = String::with_capacity(42);
    s.push('"');
    s.push_str(&u128_to_string(v));
    s.push('"');
    s
}
