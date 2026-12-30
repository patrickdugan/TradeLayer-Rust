#![no_std]

extern crate alloc;

#[path = "near_sys.rs"]
mod near_sys;

use alloc::string::String;
use alloc::vec::Vec;
use near_sys::*;

const MIN_STORAGE_BALANCE: u128 = 1_250_000_000_000_000_000_000; // 0.00125 NEAR
const GAS_FOR_FT_ON_TRANSFER: u64 = 45_000_000_000_000; // 45 TGas
const GAS_FOR_RESOLVE_TRANSFER: u64 = 25_000_000_000_000; // 25 TGas

const KEY_INIT: &[u8] = b"init";
const KEY_OWNER: &[u8] = b"owner";
const KEY_NAME: &[u8] = b"name";
const KEY_SYMBOL: &[u8] = b"symbol";
const KEY_DECIMALS: &[u8] = b"decimals";
const KEY_TOTAL_SUPPLY: &[u8] = b"supply";

fn key_reg(account: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(2 + account.len());
    k.extend_from_slice(b"r:");
    k.extend_from_slice(account.as_bytes());
    k
}

fn key_bal(account: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(2 + account.len());
    k.extend_from_slice(b"b:");
    k.extend_from_slice(account.as_bytes());
    k
}

fn assert_init() {
    require(storage_has(KEY_INIT), "token not initialized");
}

fn is_registered(account: &str) -> bool {
    storage_has(&key_reg(account))
}

fn get_balance(account: &str) -> u128 {
    storage_read_u128(&key_bal(account))
}

fn set_balance(account: &str, val: u128) {
    storage_write_u128(&key_bal(account), val);
}

fn emit_ft_transfer_event(old_owner: &str, new_owner: &str, amount: u128, memo: Option<&str>) {
    let mut s = String::from(
        "EVENT_JSON:{\"standard\":\"nep141\",\"version\":\"1.0.0\",\"event\":\"ft_transfer\",\"data\":[{\"old_owner_id\":",
    );
    s.push_str(&json_escape(old_owner));
    s.push_str(",\"new_owner_id\":");
    s.push_str(&json_escape(new_owner));
    s.push_str(",\"amount\":");
    s.push_str(&json_u128_str(amount));
    if let Some(m) = memo {
        s.push_str(",\"memo\":");
        s.push_str(&json_escape(m));
    }
    s.push_str("}]}");
    log_str(&s);
}

fn emit_ft_mint_event(owner: &str, amount: u128) {
    let mut s = String::from(
        "EVENT_JSON:{\"standard\":\"nep141\",\"version\":\"1.0.0\",\"event\":\"ft_mint\",\"data\":[{\"owner_id\":",
    );
    s.push_str(&json_escape(owner));
    s.push_str(",\"amount\":");
    s.push_str(&json_u128_str(amount));
    s.push_str("}]}");
    log_str(&s);
}

fn internal_transfer(sender: &str, receiver: &str, amount: u128, memo: Option<&str>) {
    require(is_valid_account_id(sender), "invalid sender");
    require(is_valid_account_id(receiver), "invalid receiver");
    require(sender != receiver, "sender and receiver must differ");
    require(amount > 0, "transfer amount must be positive");
    require(is_registered(sender), "sender not registered");
    require(is_registered(receiver), "receiver not registered");
    let s_bal = get_balance(sender);
    require(s_bal >= amount, "insufficient balance");
    let r_bal = get_balance(receiver);
    let new_r = r_bal.checked_add(amount).unwrap_or_else(|| panic_str("balance overflow"));
    set_balance(sender, s_bal - amount);
    set_balance(receiver, new_r);
    emit_ft_transfer_event(sender, receiver, amount, memo);
}

#[no_mangle]
pub extern "C" fn new() {
    require(!storage_has(KEY_INIT), "already initialized");
    let input = read_input();
    let args = if input.is_empty() {
        JsonVal::Obj(Vec::new())
    } else {
        parse_json(&input).unwrap_or_else(|| panic_str("invalid json"))
    };
    let owner = match args.get_str("owner_id") {
        Some(s) => String::from(s),
        None => predecessor_account_id(),
    };
    require(is_valid_account_id(&owner), "invalid owner_id");
    let name = args.get_str("name").unwrap_or("Mock USDC");
    let symbol = args.get_str("symbol").unwrap_or("USDC");
    let decimals = args.get_u64("decimals").unwrap_or(6);
    require(decimals <= 24, "decimals out of range");

    storage_write_string(KEY_OWNER, &owner);
    storage_write_string(KEY_NAME, name);
    storage_write_string(KEY_SYMBOL, symbol);
    storage_write_u64(KEY_DECIMALS, decimals);
    storage_write_u128(KEY_TOTAL_SUPPLY, 0);
    storage_write(KEY_INIT, &[1]);
    value_return_str("{\"ok\":true}");
}

#[no_mangle]
pub extern "C" fn ft_metadata() {
    assert_init();
    let name = storage_read_string(KEY_NAME).unwrap_or_else(|| String::from("Mock USDC"));
    let symbol = storage_read_string(KEY_SYMBOL).unwrap_or_else(|| String::from("USDC"));
    let decimals = storage_read_u64(KEY_DECIMALS);
    let mut s = String::from("{\"spec\":\"ft-1.0.0\",\"name\":");
    s.push_str(&json_escape(&name));
    s.push_str(",\"symbol\":");
    s.push_str(&json_escape(&symbol));
    s.push_str(",\"icon\":null,\"reference\":null,\"reference_hash\":null,\"decimals\":");
    s.push_str(&u64_to_string(decimals));
    s.push('}');
    value_return_str(&s);
}

#[no_mangle]
pub extern "C" fn ft_total_supply() {
    assert_init();
    let supply = storage_read_u128(KEY_TOTAL_SUPPLY);
    value_return_str(&json_u128_str(supply));
}

#[no_mangle]
pub extern "C" fn ft_balance_of() {
    assert_init();
    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let account = args.get_str("account_id").unwrap_or_else(|| panic_str("missing account_id"));
    require(is_valid_account_id(account), "invalid account_id");
    let bal = get_balance(account);
    value_return_str(&json_u128_str(bal));
}

#[no_mangle]
pub extern "C" fn storage_deposit() {
    assert_init();
    let input = read_input();
    let args = if input.is_empty() {
        JsonVal::Obj(Vec::new())
    } else {
        parse_json(&input).unwrap_or_else(|| panic_str("invalid json"))
    };
    let account = match args.get_str("account_id") {
        Some(s) => String::from(s),
        None => predecessor_account_id(),
    };
    require(is_valid_account_id(&account), "invalid account_id");
    if !is_registered(&account) {
        require(attached_deposit() >= MIN_STORAGE_BALANCE, "insufficient storage deposit");
        storage_write(&key_reg(&account), &[1]);
        set_balance(&account, 0);
    }
    let mut s = String::from("{\"total\":");
    s.push_str(&json_u128_str(MIN_STORAGE_BALANCE));
    s.push_str(",\"available\":\"0\"}");
    value_return_str(&s);
}

#[no_mangle]
pub extern "C" fn storage_balance_of() {
    assert_init();
    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let account = args.get_str("account_id").unwrap_or_else(|| panic_str("missing account_id"));
    require(is_valid_account_id(account), "invalid account_id");
    if is_registered(account) {
        let mut s = String::from("{\"total\":");
        s.push_str(&json_u128_str(MIN_STORAGE_BALANCE));
        s.push_str(",\"available\":\"0\"}");
        value_return_str(&s);
    } else {
        value_return_str("null");
    }
}

#[no_mangle]
pub extern "C" fn mint_test() {
    assert_init();
    let owner = storage_read_string(KEY_OWNER).unwrap_or_else(|| panic_str("no owner"));
    require(predecessor_account_id() == owner, "only test owner may mint");
    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let account = args.get_str("account_id").unwrap_or_else(|| panic_str("missing account_id"));
    let amount = args.get_u128("amount").unwrap_or_else(|| panic_str("invalid amount"));
    require(is_valid_account_id(account), "invalid account_id");
    require(amount > 0, "mint amount must be positive");
    require(is_registered(account), "account not registered for storage");
    let supply = storage_read_u128(KEY_TOTAL_SUPPLY);
    let new_supply = supply.checked_add(amount).unwrap_or_else(|| panic_str("supply overflow"));
    let bal = get_balance(account);
    let new_bal = bal.checked_add(amount).unwrap_or_else(|| panic_str("balance overflow"));
    storage_write_u128(KEY_TOTAL_SUPPLY, new_supply);
    set_balance(account, new_bal);
    emit_ft_mint_event(account, amount);
    value_return_str(&json_u128_str(new_bal));
}

#[no_mangle]
pub extern "C" fn ft_transfer() {
    assert_init();
    require(attached_deposit() == 1, "requires exactly 1 yoctoNEAR");
    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let receiver = args.get_str("receiver_id").unwrap_or_else(|| panic_str("missing receiver_id"));
    let amount = args.get_u128("amount").unwrap_or_else(|| panic_str("invalid amount"));
    let memo = args.get_str("memo");
    let sender = predecessor_account_id();
    internal_transfer(&sender, receiver, amount, memo);
}

#[no_mangle]
pub extern "C" fn ft_transfer_call() {
    assert_init();
    require(attached_deposit() == 1, "requires exactly 1 yoctoNEAR");
    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let receiver = args.get_str("receiver_id").unwrap_or_else(|| panic_str("missing receiver_id"));
    let amount = args.get_u128("amount").unwrap_or_else(|| panic_str("invalid amount"));
    let memo = args.get_str("memo");
    let msg = args.get_str("msg").unwrap_or_else(|| panic_str("missing msg"));
    let sender = predecessor_account_id();
    internal_transfer(&sender, receiver, amount, memo);

    let mut on_args = String::from("{\"sender_id\":");
    on_args.push_str(&json_escape(&sender));
    on_args.push_str(",\"amount\":");
    on_args.push_str(&json_u128_str(amount));
    on_args.push_str(",\"msg\":");
    on_args.push_str(&json_escape(msg));
    on_args.push('}');

    let mut res_args = String::from("{\"sender_id\":");
    res_args.push_str(&json_escape(&sender));
    res_args.push_str(",\"receiver_id\":");
    res_args.push_str(&json_escape(receiver));
    res_args.push_str(",\"amount\":");
    res_args.push_str(&json_u128_str(amount));
    res_args.push('}');

    let current = current_account_id();
    let p_on = promise_batch_create(receiver);
    promise_batch_action_call(p_on, "ft_on_transfer", on_args.as_bytes(), 0, GAS_FOR_FT_ON_TRANSFER);
    let p_res = promise_batch_then(p_on, &current);
    promise_batch_action_call(
        p_res,
        "ft_resolve_transfer",
        res_args.as_bytes(),
        0,
        GAS_FOR_RESOLVE_TRANSFER,
    );
    promise_return(p_res);
}

#[no_mangle]
pub extern "C" fn ft_resolve_transfer() {
    assert_init();
    require(
        predecessor_account_id() == current_account_id(),
        "ft_resolve_transfer is a private callback",
    );
    require(promise_results_count() == 1, "expected exactly 1 promise result");
    let args = parse_json(&read_input()).unwrap_or_else(|| panic_str("invalid json"));
    let sender = args.get_str("sender_id").unwrap_or_else(|| panic_str("missing sender_id"));
    let receiver = args.get_str("receiver_id").unwrap_or_else(|| panic_str("missing receiver_id"));
    let amount = args.get_u128("amount").unwrap_or_else(|| panic_str("invalid amount"));

    let unused: u128 = match promise_result(0) {
        PromiseRes::Successful(bytes) => match parse_json(&bytes) {
            Some(JsonVal::Str(s)) => match parse_u128_strict(&s) {
                Some(v) => v.min(amount),
                None => 0,
            },
            _ => 0,
        },
        PromiseRes::Failed | PromiseRes::NotReady => amount,
    };

    let mut used = amount - unused;
    if unused > 0 {
        let r_bal = get_balance(receiver);
        let refund = unused.min(r_bal);
        if refund > 0 {
            if is_registered(sender) {
                let s_bal = get_balance(sender);
                let new_s = s_bal.checked_add(refund).unwrap_or_else(|| panic_str("refund overflow"));
                set_balance(receiver, r_bal - refund);
                set_balance(sender, new_s);
                used = amount - refund;
                emit_ft_transfer_event(receiver, sender, refund, Some("refund"));
            }
        }
    }

    value_return_str(&json_u128_str(used));
}
