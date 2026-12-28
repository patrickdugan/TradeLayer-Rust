//! Native TradeLayer Slot 0x04 (`tl-btc-pay-v1`): Bonded Pure-BTC Payment Clearing
//! with Spartan-over-WHIR (Keccak + Johnson 128-bit) Zero-Knowledge Proofs of Bitcoin Payment.
//!
//! Zero external crates, `#![forbid(unsafe_code)]`, Rust 1.90.0 offline compliant.
//! Preserves Slot 0x01 (`TLW1`), Slot 0x02 (FlashProve), and Slot 0x03 (`TLWI`) completely intact.
//!
//! ## Protocol Flow & Seller Bond Discipline
//! 1. `BTC_PAY_CREATE` (`0x2b`, Type 43, **68 B** `<= 80 B` OP_RETURN):
//!    Seller locks BOTH `sale_amount` of `sale_property_id` AND `bond_amount` of `bond_property_id`
//!    into synthetic custody `~zkb:<order_id>`, pinning `expiry_height` and `policy_hash`.
//! 2. `BTC_PAY_ACCEPT` (`0x2c`, Type 44, **7 B compact** / **35 B full**):
//!    Buyer locks an `Open` order (`Open -> Locked`), preventing Seller from canceling before
//!    `expiry_height` while Buyer sends a pure L1 Bitcoin payment (zero OP_RETURN required on the
//!    BTC payment tx itself!).
//! 3. `BTC_PAY_COOP_RELEASE` (`0x2d`, Type 45, **7 B compact** / **35 B full**):
//!    Happy path: Seller sees the pure BTC payment confirm and releases `sale_amount` -> Buyer,
//!    reclaiming **100% of `bond_amount`** -> Seller with zero ZK proof cost.
//! 4. `BTC_PAY_ZK_CLEAR` (`0x2e`, Type 46, **71 B compact** / **99 B full**):
//!    Trustless unilateral clear (broadcastable by Buyer or ANY unprivileged Relayer):
//!    Verifies a `TLBP` Spartan-over-WHIR proof proving:
//!      - `SHA256d(header_80B) == canonical_bitcoin_block_hash(block_height)` (`>= min_confirmations`)
//!      - `MerkleInclusion(btc_txid, header.merkle_root)`
//!      - `SHA256d(non_witness_segwit_tx) == btc_txid` + structural output parsing (`scriptSig_len == 0`)
//!      - `output[vout].value_sats >= required_sats` & `output[vout].scriptPubKey == seller_script_pubkey`
//!      - `payment_nullifier == SHA256("TL_BTC_PAY_NULL_V1\0" || btc_txid || vout_le4)` (globally unique!)
//!
//!    Atomically records `payment_nullifier` in `Registry::zk_slot04_consumed_nullifiers`, credits
//!    `sale_amount` -> Buyer, and enforces the Seller Bond slash (`bond_slash_bps`) if Seller
//!    failed to cooperatively release within `coop_grace_blocks` (compensating Buyer for griefing
//!    and ZK proving cost; otherwise returns unslashed bond to Seller).
//! 5. `BTC_PAY_CANCEL_OR_EXPIRE` (`0x2f`, Type 47, **7 B compact** / **35 B full**):
//!    Seller reclaims `sale_amount + bond_amount` ONLY if `Open` (uncancelable once `Locked`)
//!    OR if `Locked` and `height > expiry_height` (buyer failed to pay before deadline).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::economic::EconomicState;
use crate::hash256::sha256;
use crate::ledger::{AccountId, PropertyId, TxId};
use crate::zk_nova::keccak::keccak256;
use crate::zk_slot01::{decode_hex_fixed, encode_hex};
use crate::zk_slot02::{
    decode_hex, parse_json, read_bounded_regular_file, validate_safe_rel_path, JsonValue,
    TempFileGuard,
};
use crate::zk_verify::{
    VerifiedStatement, ZkNovaAdapter, ZkReject, ZkSystem, ZkVerifier, ZkWireError,
    MAX_ZK_FRAME_BYTES,
};

/// Native Slot 0x04 identifier (distinct from Slot 0x01, 0x02, and 0x03).
pub const SLOT04_ID: u8 = 4;
pub const SLOT04_POLICY_VERSION: &str = "tl-btc-pay-v1";
pub const SLOT04_BUNDLE_SCHEMA: &str = "tl-btc-pay-bundle-v1";
pub const SLOT04_PROOF_MAGIC: [u8; 4] = *b"TLBP";

/// Synthetic custody account prefix for Slot 0x04 bonded BTC orders (`~zkb:<64-hex>`).
pub const ZK_BTC_ORDER_ACCOUNT_PREFIX: &str = "~zkb:";

/// Transaction type IDs & frame selector bytes (`0x2b..=0x2f`).
pub const BTC_PAY_CREATE_TX_TYPE: u8 = 43;
pub const BTC_PAY_CREATE_FRAME_BYTE: u8 = 0x2b;

pub const BTC_PAY_ACCEPT_TX_TYPE: u8 = 44;
pub const BTC_PAY_ACCEPT_FRAME_BYTE: u8 = 0x2c;

pub const BTC_PAY_COOP_RELEASE_TX_TYPE: u8 = 45;
pub const BTC_PAY_COOP_RELEASE_FRAME_BYTE: u8 = 0x2d;

pub const BTC_PAY_ZK_CLEAR_TX_TYPE: u8 = 46;
pub const BTC_PAY_ZK_CLEAR_FRAME_BYTE: u8 = 0x2e;

pub const BTC_PAY_CANCEL_OR_EXPIRE_TX_TYPE: u8 = 47;
pub const BTC_PAY_CANCEL_OR_EXPIRE_FRAME_BYTE: u8 = 0x2f;

/// Exact frame lengths (all compact frames <= 80 B Bitcoin Core standard OP_RETURN limit!).
pub const BTC_PAY_CREATE_FRAME_LEN: usize = 68;
pub const BTC_PAY_ORDER_REF_COMPACT_FRAME_LEN: usize = 7;
pub const BTC_PAY_ORDER_REF_FULL_FRAME_LEN: usize = 35;
pub const BTC_PAY_ZK_CLEAR_COMPACT_FRAME_LEN: usize = 71;
pub const BTC_PAY_ZK_CLEAR_FULL_FRAME_LEN: usize = 99;

pub const MAX_SLOT04_ORDERS: usize = 10_000;
pub const MAX_SLOT04_NULLIFIERS: usize = 100_000;
pub const MAX_SLOT04_POLICY_BYTES: usize = 32 * 1024;
pub const MAX_SLOT04_MANIFEST_BYTES: usize = 32 * 1024;
pub const MAX_SLOT04_PROOF_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_SLOT04_STDOUT_BYTES: usize = 16 * 1024;
pub const MAX_SLOT04_SCRIPT_BYTES: usize = 35;
pub const DEFAULT_SLOT04_VERIFY_TIMEOUT_MS: u64 = 15_000;
const MAX_SOURCE_REASON_BYTES: usize = 512;

pub const SLOT04_SIDECAR_DIR_ENV: &str = "TL_SLOT04_SIDECAR_DIR";
pub const SLOT04_VERIFIER_BIN_ENV: &str = "TL_BTC_PAY_BIN";
pub const SLOT04_VERIFIER_SHA256_ENV: &str = "TL_BTC_PAY_SHA256";

pub const ZK_SLOT04_CREATED_PREFIX: &str = "zk:slot04:created:";
pub const ZK_SLOT04_ACCEPTED_PREFIX: &str = "zk:slot04:accepted:";
pub const ZK_SLOT04_COOP_RELEASED_PREFIX: &str = "zk:slot04:coop_released:";
pub const ZK_SLOT04_CANCELED_PREFIX: &str = "zk:slot04:canceled:";
pub const ZK_SLOT04_EXPIRED_PREFIX: &str = "zk:slot04:expired:";
pub const ZK_SLOT04_CLEARED_PREFIX: &str = "zk:slot04:cleared:";
pub const ZK_SLOT04_REJECTED_PREFIX: &str = "zk:slot04:rejected:";

const ORDER_ID_DOMAIN: &[u8] = b"TL_BTC_PAY_ORDER_V1\0";
const NULLIFIER_DOMAIN: &[u8; 19] = b"TL_BTC_PAY_NULL_V1\0";

/// Public SHA-256 helper for CLI/tests.
pub fn slot04_sha256(data: &[u8]) -> [u8; 32] {
    sha256(data)
}

/// Computes `payment_nullifier = SHA256(b"TL_BTC_PAY_NULL_V1\0" || btc_txid_internal || vout_le4)`.
pub fn compute_btc_payment_nullifier(btc_txid_internal: &[u8; 32], vout: u32) -> [u8; 32] {
    let mut preimage = [0u8; 55];
    preimage[0..19].copy_from_slice(NULLIFIER_DOMAIN);
    preimage[19..51].copy_from_slice(btc_txid_internal);
    preimage[51..55].copy_from_slice(&vout.to_le_bytes());
    sha256(&preimage)
}

/// Deterministic 32-byte bonded BTC order ID:
/// `keccak256("TL_BTC_PAY_ORDER_V1\0" || txid || vout_be4 || seller_len_be4 || seller || sale_prop_be4 || bond_prop_be4)`.
pub fn derive_btc_order_id(
    txid: TxId,
    vout: u32,
    seller: &AccountId,
    sale_property_id: PropertyId,
    bond_property_id: PropertyId,
) -> [u8; 32] {
    let mut buf =
        Vec::with_capacity(ORDER_ID_DOMAIN.len() + 32 + 4 + 4 + seller.as_str().len() + 8);
    buf.extend_from_slice(ORDER_ID_DOMAIN);
    buf.extend_from_slice(&txid.as_bytes());
    buf.extend_from_slice(&vout.to_be_bytes());
    buf.extend_from_slice(&(seller.as_str().len() as u32).to_be_bytes());
    buf.extend_from_slice(seller.as_str().as_bytes());
    buf.extend_from_slice(&sale_property_id.get().to_be_bytes());
    buf.extend_from_slice(&bond_property_id.get().to_be_bytes());
    keccak256(&buf)
}

/// Synthetic custody account for a Slot 0x04 bonded BTC order (`~zkb:<64-hex>`).
pub fn btc_order_account(order_id: &[u8; 32]) -> Result<AccountId, crate::ledger::LedgerError> {
    let mut s = String::with_capacity(ZK_BTC_ORDER_ACCOUNT_PREFIX.len() + 64);
    s.push_str(ZK_BTC_ORDER_ACCOUNT_PREFIX);
    s.push_str(&encode_hex(order_id));
    AccountId::try_from(s.as_str())
}

// ---------------------------------------------------------------------------
// Wire Frames (Compact <= 71 B, Full <= 99 B)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderIdRef {
    /// Collision-free sequential `order_seq_id` (`1..=u32::MAX`).
    SeqId(u32),
    /// Full 32-byte deterministic `order_id`.
    Full([u8; 32]),
}

/// `BTC_PAY_CREATE` (`0x2b`, Type 43, **68 bytes**):
/// `"tl" || 0x2b || sale_prop_id(4 BE) || sale_amount(8 BE) || bond_prop_id(4 BE)
///  || bond_amount(8 BE) || expiry_height(8 BE) || slot_id(1 == 0x04) || policy_hash(32)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BtcPayCreatePayload {
    pub sale_property_id: PropertyId,
    pub sale_amount: u64,
    pub bond_property_id: PropertyId,
    pub bond_amount: u64,
    pub expiry_height: u64,
    pub slot_id: u8,
    pub policy_hash: [u8; 32],
}

impl BtcPayCreatePayload {
    pub fn encode_frame(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(BTC_PAY_CREATE_FRAME_LEN);
        out.extend_from_slice(&[b't', b'l', BTC_PAY_CREATE_FRAME_BYTE]);
        out.extend_from_slice(&self.sale_property_id.get().to_be_bytes());
        out.extend_from_slice(&self.sale_amount.to_be_bytes());
        out.extend_from_slice(&self.bond_property_id.get().to_be_bytes());
        out.extend_from_slice(&self.bond_amount.to_be_bytes());
        out.extend_from_slice(&self.expiry_height.to_be_bytes());
        out.push(self.slot_id);
        out.extend_from_slice(&self.policy_hash);
        out
    }

    pub fn decode_frame(raw: &[u8]) -> Result<Self, ZkWireError> {
        if raw.len() > MAX_ZK_FRAME_BYTES {
            return Err(ZkWireError::TooLong);
        }
        if raw.len() < 3 || &raw[..2] != b"tl" || raw[2] != BTC_PAY_CREATE_FRAME_BYTE {
            return Err(ZkWireError::NotZkFrame);
        }
        if raw.len() < BTC_PAY_CREATE_FRAME_LEN {
            return Err(ZkWireError::Truncated);
        }
        if raw.len() > BTC_PAY_CREATE_FRAME_LEN {
            return Err(ZkWireError::TrailingBytes);
        }
        let sale_prop_raw = u32::from_be_bytes(raw[3..7].try_into().expect("4B"));
        let sale_property_id =
            PropertyId::try_from(sale_prop_raw).map_err(|_| ZkWireError::NotZkFrame)?;
        let sale_amount = u64::from_be_bytes(raw[7..15].try_into().expect("8B"));
        let bond_prop_raw = u32::from_be_bytes(raw[15..19].try_into().expect("4B"));
        let bond_property_id =
            PropertyId::try_from(bond_prop_raw).map_err(|_| ZkWireError::NotZkFrame)?;
        let bond_amount = u64::from_be_bytes(raw[19..27].try_into().expect("8B"));
        let expiry_height = u64::from_be_bytes(raw[27..35].try_into().expect("8B"));
        let slot_id = raw[35];
        let mut policy_hash = [0u8; 32];
        policy_hash.copy_from_slice(&raw[36..68]);
        Ok(Self {
            sale_property_id,
            sale_amount,
            bond_property_id,
            bond_amount,
            expiry_height,
            slot_id,
            policy_hash,
        })
    }
}

fn encode_order_ref_frame(frame_byte: u8, order_id: OrderIdRef) -> Vec<u8> {
    let mut out = Vec::with_capacity(BTC_PAY_ORDER_REF_FULL_FRAME_LEN);
    out.extend_from_slice(&[b't', b'l', frame_byte]);
    match order_id {
        OrderIdRef::SeqId(seq) => out.extend_from_slice(&seq.to_be_bytes()),
        OrderIdRef::Full(id) => out.extend_from_slice(&id),
    }
    out
}

fn decode_order_ref_frame(raw: &[u8], expected_byte: u8) -> Result<OrderIdRef, ZkWireError> {
    if raw.len() > MAX_ZK_FRAME_BYTES {
        return Err(ZkWireError::TooLong);
    }
    if raw.len() < 3 || &raw[..2] != b"tl" || raw[2] != expected_byte {
        return Err(ZkWireError::NotZkFrame);
    }
    match raw.len() {
        BTC_PAY_ORDER_REF_COMPACT_FRAME_LEN => {
            let seq = u32::from_be_bytes(raw[3..7].try_into().expect("4B"));
            if seq == 0 {
                return Err(ZkWireError::InvalidVaultSeqId);
            }
            Ok(OrderIdRef::SeqId(seq))
        }
        BTC_PAY_ORDER_REF_FULL_FRAME_LEN => {
            let mut id = [0u8; 32];
            id.copy_from_slice(&raw[3..35]);
            Ok(OrderIdRef::Full(id))
        }
        n if n < BTC_PAY_ORDER_REF_COMPACT_FRAME_LEN => Err(ZkWireError::Truncated),
        _ => Err(ZkWireError::TrailingBytes),
    }
}

/// `BTC_PAY_ACCEPT` (`0x2c`, Type 44, **7 B compact** / **35 B full**).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BtcPayAcceptPayload {
    pub order_id: OrderIdRef,
}

impl BtcPayAcceptPayload {
    pub fn encode_frame(&self) -> Vec<u8> {
        encode_order_ref_frame(BTC_PAY_ACCEPT_FRAME_BYTE, self.order_id)
    }

    pub fn decode_frame(raw: &[u8]) -> Result<Self, ZkWireError> {
        Ok(Self {
            order_id: decode_order_ref_frame(raw, BTC_PAY_ACCEPT_FRAME_BYTE)?,
        })
    }
}

/// `BTC_PAY_COOP_RELEASE` (`0x2d`, Type 45, **7 B compact** / **35 B full**).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BtcPayCoopReleasePayload {
    pub order_id: OrderIdRef,
}

impl BtcPayCoopReleasePayload {
    pub fn encode_frame(&self) -> Vec<u8> {
        encode_order_ref_frame(BTC_PAY_COOP_RELEASE_FRAME_BYTE, self.order_id)
    }

    pub fn decode_frame(raw: &[u8]) -> Result<Self, ZkWireError> {
        Ok(Self {
            order_id: decode_order_ref_frame(raw, BTC_PAY_COOP_RELEASE_FRAME_BYTE)?,
        })
    }
}

/// `BTC_PAY_CANCEL_OR_EXPIRE` (`0x2f`, Type 47, **7 B compact** / **35 B full**).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BtcPayCancelOrExpirePayload {
    pub order_id: OrderIdRef,
}

impl BtcPayCancelOrExpirePayload {
    pub fn encode_frame(&self) -> Vec<u8> {
        encode_order_ref_frame(BTC_PAY_CANCEL_OR_EXPIRE_FRAME_BYTE, self.order_id)
    }

    pub fn decode_frame(raw: &[u8]) -> Result<Self, ZkWireError> {
        Ok(Self {
            order_id: decode_order_ref_frame(raw, BTC_PAY_CANCEL_OR_EXPIRE_FRAME_BYTE)?,
        })
    }
}

/// `BTC_PAY_ZK_CLEAR` (`0x2e`, Type 46, **71 B compact** / **99 B full**):
/// - Compact: `"tl" || 0x2e || order_seq_id(4 BE) || payment_nullifier(32) || bundle_hash(32)`
/// - Full:    `"tl" || 0x2e || order_id(32) || payment_nullifier(32) || bundle_hash(32)`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BtcPayZkClearPayload {
    pub order_id: OrderIdRef,
    pub payment_nullifier: [u8; 32],
    pub bundle_hash: [u8; 32],
}

impl BtcPayZkClearPayload {
    pub fn encode_frame(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(BTC_PAY_ZK_CLEAR_FULL_FRAME_LEN);
        out.extend_from_slice(&[b't', b'l', BTC_PAY_ZK_CLEAR_FRAME_BYTE]);
        match self.order_id {
            OrderIdRef::SeqId(seq) => out.extend_from_slice(&seq.to_be_bytes()),
            OrderIdRef::Full(id) => out.extend_from_slice(&id),
        }
        out.extend_from_slice(&self.payment_nullifier);
        out.extend_from_slice(&self.bundle_hash);
        out
    }

    pub fn decode_frame(raw: &[u8]) -> Result<Self, ZkWireError> {
        if raw.len() > MAX_ZK_FRAME_BYTES {
            return Err(ZkWireError::TooLong);
        }
        if raw.len() < 3 || &raw[..2] != b"tl" || raw[2] != BTC_PAY_ZK_CLEAR_FRAME_BYTE {
            return Err(ZkWireError::NotZkFrame);
        }
        let (order_id, rest) = match raw.len() {
            BTC_PAY_ZK_CLEAR_COMPACT_FRAME_LEN => {
                let seq = u32::from_be_bytes(raw[3..7].try_into().expect("4B"));
                if seq == 0 {
                    return Err(ZkWireError::InvalidVaultSeqId);
                }
                (OrderIdRef::SeqId(seq), &raw[7..71])
            }
            BTC_PAY_ZK_CLEAR_FULL_FRAME_LEN => {
                let mut id = [0u8; 32];
                id.copy_from_slice(&raw[3..35]);
                (OrderIdRef::Full(id), &raw[35..99])
            }
            n if n < BTC_PAY_ZK_CLEAR_COMPACT_FRAME_LEN => return Err(ZkWireError::Truncated),
            _ => return Err(ZkWireError::TrailingBytes),
        };
        let mut payment_nullifier = [0u8; 32];
        payment_nullifier.copy_from_slice(&rest[0..32]);
        let mut bundle_hash = [0u8; 32];
        bundle_hash.copy_from_slice(&rest[32..64]);
        Ok(Self {
            order_id,
            payment_nullifier,
            bundle_hash,
        })
    }
}

// ---------------------------------------------------------------------------
// Consensus State & Snapshot Model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum BtcOrderStatus {
    Open = 0,
    Locked = 1,
    SettledCooperative = 2,
    SettledZkProof = 3,
    Canceled = 4,
    Expired = 5,
}

impl BtcOrderStatus {
    pub const fn code(self) -> u8 {
        self as u8
    }

    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Open),
            1 => Some(Self::Locked),
            2 => Some(Self::SettledCooperative),
            3 => Some(Self::SettledZkProof),
            4 => Some(Self::Canceled),
            5 => Some(Self::Expired),
            _ => None,
        }
    }

    pub const fn is_funded(self) -> bool {
        matches!(self, Self::Open | Self::Locked)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZkSlot04BtcOrder {
    pub seq_id: u32,
    pub order_id: [u8; 32],
    pub seller: AccountId,
    pub sale_property_id: PropertyId,
    pub sale_amount: u64,
    pub bond_property_id: PropertyId,
    pub bond_amount: u64,
    pub expiry_height: u64,
    pub slot_id: u8,
    pub policy_hash: [u8; 32],
    pub status: BtcOrderStatus,
    pub buyer: Option<AccountId>,
    pub accepted_height: Option<u64>,
    pub created_height: u64,
    pub settled_height: Option<u64>,
    pub payment_nullifier: Option<[u8; 32]>,
    pub bond_slashed_atoms: u64,
}

// ---------------------------------------------------------------------------
// Policy, Manifest, Verifier Boundary & Receipt Encoding
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot04Policy {
    pub policy_version: String,
    pub slot_id: u8,
    pub network_id: [u8; 4],
    pub seller_script_pubkey: Vec<u8>,
    pub seller_script_sha256: [u8; 32],
    pub required_sats: u64,
    pub min_confirmations: u32,
    pub max_tx_sha_blocks: u8,
    pub max_merkle_depth: u8,
    pub whir_mode: String,
    pub whir_pow_bits: u32,
    pub whir_starting_rate: u32,
    pub coop_grace_blocks: u64,
    pub bond_slash_bps: u16,
    pub buyer_address: Option<AccountId>,
}

impl Slot04Policy {
    pub fn to_canonical_json(&self) -> String {
        let net = core::str::from_utf8(&self.network_id).unwrap_or("REGT");
        let mut s = String::with_capacity(512);
        s.push_str("{\"policy_version\":\"");
        s.push_str(&self.policy_version);
        s.push_str("\",\"slot_id\":");
        s.push_str(&self.slot_id.to_string());
        s.push_str(",\"network_id\":\"");
        s.push_str(net);
        s.push_str("\",\"seller_script_pubkey\":\"");
        s.push_str(&encode_hex(&self.seller_script_pubkey));
        s.push_str("\",\"seller_script_sha256\":\"");
        s.push_str(&encode_hex(&self.seller_script_sha256));
        s.push_str("\",\"required_sats\":");
        s.push_str(&self.required_sats.to_string());
        s.push_str(",\"min_confirmations\":");
        s.push_str(&self.min_confirmations.to_string());
        s.push_str(",\"max_tx_sha_blocks\":");
        s.push_str(&self.max_tx_sha_blocks.to_string());
        s.push_str(",\"max_merkle_depth\":");
        s.push_str(&self.max_merkle_depth.to_string());
        s.push_str(",\"whir_mode\":\"");
        s.push_str(&self.whir_mode);
        s.push_str("\",\"whir_pow_bits\":");
        s.push_str(&self.whir_pow_bits.to_string());
        s.push_str(",\"whir_starting_rate\":");
        s.push_str(&self.whir_starting_rate.to_string());
        s.push_str(",\"coop_grace_blocks\":");
        s.push_str(&self.coop_grace_blocks.to_string());
        s.push_str(",\"bond_slash_bps\":");
        s.push_str(&self.bond_slash_bps.to_string());
        if let Some(buyer) = &self.buyer_address {
            s.push_str(",\"buyer_address\":\"");
            s.push_str(buyer.as_str());
            s.push('"');
        }
        s.push('}');
        s
    }

    pub fn parse_json(raw: &[u8]) -> Result<Self, Slot04Reject> {
        let text = core::str::from_utf8(raw).map_err(|_| Slot04Reject::MalformedPolicy)?;
        let root = parse_json(text).map_err(|_| Slot04Reject::MalformedPolicy)?;
        let obj = root.as_object().ok_or(Slot04Reject::MalformedPolicy)?;

        let get_str = |k: &str| -> Result<&str, Slot04Reject> {
            obj.get(k)
                .and_then(JsonValue::as_str)
                .ok_or(Slot04Reject::MalformedPolicy)
        };
        let get_u64 = |k: &str| -> Result<u64, Slot04Reject> {
            obj.get(k)
                .and_then(JsonValue::as_u64)
                .ok_or(Slot04Reject::MalformedPolicy)
        };

        let policy_version = get_str("policy_version")?.to_owned();
        if policy_version != SLOT04_POLICY_VERSION {
            return Err(Slot04Reject::UnsupportedPolicyVersion);
        }
        let slot_id =
            u8::try_from(get_u64("slot_id")?).map_err(|_| Slot04Reject::MalformedPolicy)?;
        if slot_id != SLOT04_ID {
            return Err(Slot04Reject::UnsupportedPolicyVersion);
        }
        let net_s = get_str("network_id")?;
        if net_s.len() != 4 || !net_s.is_ascii() {
            return Err(Slot04Reject::MalformedPolicy);
        }
        let mut network_id = [0u8; 4];
        network_id.copy_from_slice(net_s.as_bytes());

        let seller_script_pubkey =
            decode_hex(get_str("seller_script_pubkey")?).ok_or(Slot04Reject::MalformedPolicy)?;
        if seller_script_pubkey.is_empty() || seller_script_pubkey.len() > MAX_SLOT04_SCRIPT_BYTES {
            return Err(Slot04Reject::MalformedPolicy);
        }
        let seller_script_sha256 = decode_hex_fixed::<32>(get_str("seller_script_sha256")?)
            .ok_or(Slot04Reject::MalformedPolicy)?;
        if sha256(&seller_script_pubkey) != seller_script_sha256 {
            return Err(Slot04Reject::MalformedPolicy);
        }

        let required_sats = get_u64("required_sats")?;
        if required_sats == 0 {
            return Err(Slot04Reject::MalformedPolicy);
        }
        let min_confirmations = u32::try_from(get_u64("min_confirmations")?)
            .map_err(|_| Slot04Reject::MalformedPolicy)?;
        if min_confirmations == 0 {
            return Err(Slot04Reject::MalformedPolicy);
        }
        let max_tx_sha_blocks = u8::try_from(get_u64("max_tx_sha_blocks")?)
            .map_err(|_| Slot04Reject::MalformedPolicy)?;
        if !(2..=4).contains(&max_tx_sha_blocks) {
            return Err(Slot04Reject::MalformedPolicy);
        }
        let max_merkle_depth = u8::try_from(get_u64("max_merkle_depth")?)
            .map_err(|_| Slot04Reject::MalformedPolicy)?;
        if max_merkle_depth > 16 {
            return Err(Slot04Reject::MalformedPolicy);
        }
        let whir_mode = get_str("whir_mode")?.to_owned();
        if !matches!(whir_mode.as_str(), "Standard" | "ZeroKnowledge") {
            return Err(Slot04Reject::MalformedPolicy);
        }
        let whir_pow_bits =
            u32::try_from(get_u64("whir_pow_bits")?).map_err(|_| Slot04Reject::MalformedPolicy)?;
        let whir_starting_rate = u32::try_from(get_u64("whir_starting_rate")?)
            .map_err(|_| Slot04Reject::MalformedPolicy)?;
        if whir_starting_rate == 0 || whir_starting_rate > 8 {
            return Err(Slot04Reject::MalformedPolicy);
        }
        let coop_grace_blocks = get_u64("coop_grace_blocks")?;
        let bond_slash_bps =
            u16::try_from(get_u64("bond_slash_bps")?).map_err(|_| Slot04Reject::MalformedPolicy)?;
        if bond_slash_bps > 10_000 {
            return Err(Slot04Reject::MalformedPolicy);
        }
        let buyer_address = match obj.get("buyer_address") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(s)) => {
                let acc =
                    AccountId::try_from(s.as_str()).map_err(|_| Slot04Reject::MalformedPolicy)?;
                if acc.as_str().starts_with('~') {
                    return Err(Slot04Reject::MalformedPolicy);
                }
                Some(acc)
            }
            _ => return Err(Slot04Reject::MalformedPolicy),
        };

        Ok(Self {
            policy_version,
            slot_id,
            network_id,
            seller_script_pubkey,
            seller_script_sha256,
            required_sats,
            min_confirmations,
            max_tx_sha_blocks,
            max_merkle_depth,
            whir_mode,
            whir_pow_bits,
            whir_starting_rate,
            coop_grace_blocks,
            bond_slash_bps,
            buyer_address,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot04BundleManifest {
    pub schema: String,
    pub policy_hash: [u8; 32],
    pub network_id: [u8; 4],
    pub order_id: [u8; 32],
    pub buyer_address: AccountId,
    pub block_height: u64,
    pub block_hash: [u8; 32],
    pub payment_nullifier: [u8; 32],
    pub tx_sha_blocks: u8,
    pub merkle_depth: u8,
    pub proof_file: String,
    pub proof_sha256: [u8; 32],
}

impl Slot04BundleManifest {
    pub fn to_canonical_json(&self) -> String {
        let net = core::str::from_utf8(&self.network_id).unwrap_or("REGT");
        format!(
            "{{\"schema\":\"{}\",\"policy_hash\":\"{}\",\"network_id\":\"{}\",\"order_id\":\"{}\",\"buyer_address\":\"{}\",\"block_height\":{},\"block_hash\":\"{}\",\"payment_nullifier\":\"{}\",\"tx_sha_blocks\":{},\"merkle_depth\":{},\"proof_file\":\"{}\",\"proof_sha256\":\"{}\"}}",
            self.schema,
            encode_hex(&self.policy_hash),
            net,
            encode_hex(&self.order_id),
            self.buyer_address.as_str(),
            self.block_height,
            encode_hex(&self.block_hash),
            encode_hex(&self.payment_nullifier),
            self.tx_sha_blocks,
            self.merkle_depth,
            self.proof_file,
            encode_hex(&self.proof_sha256),
        )
    }

    pub fn parse_json(raw: &[u8]) -> Result<Self, Slot04Reject> {
        let text = core::str::from_utf8(raw).map_err(|_| Slot04Reject::MalformedManifest)?;
        let root = parse_json(text).map_err(|_| Slot04Reject::MalformedManifest)?;
        let obj = root.as_object().ok_or(Slot04Reject::MalformedManifest)?;

        let get_str = |k: &str| -> Result<&str, Slot04Reject> {
            obj.get(k)
                .and_then(JsonValue::as_str)
                .ok_or(Slot04Reject::MalformedManifest)
        };
        let get_u64 = |k: &str| -> Result<u64, Slot04Reject> {
            obj.get(k)
                .and_then(JsonValue::as_u64)
                .ok_or(Slot04Reject::MalformedManifest)
        };
        let get_hex32 = |k: &str| -> Result<[u8; 32], Slot04Reject> {
            decode_hex_fixed::<32>(get_str(k)?).ok_or(Slot04Reject::MalformedManifest)
        };

        let schema = get_str("schema")?.to_owned();
        if schema != SLOT04_BUNDLE_SCHEMA {
            return Err(Slot04Reject::MalformedManifest);
        }
        let policy_hash = get_hex32("policy_hash")?;
        let net_s = get_str("network_id")?;
        if net_s.len() != 4 || !net_s.is_ascii() {
            return Err(Slot04Reject::MalformedManifest);
        }
        let mut network_id = [0u8; 4];
        network_id.copy_from_slice(net_s.as_bytes());

        let order_id = get_hex32("order_id")?;
        let buyer_address = AccountId::try_from(get_str("buyer_address")?)
            .map_err(|_| Slot04Reject::MalformedManifest)?;
        if buyer_address.as_str().starts_with('~') {
            return Err(Slot04Reject::InvalidBuyerAddress);
        }
        let block_height = get_u64("block_height")?;
        let block_hash = get_hex32("block_hash")?;
        let payment_nullifier = get_hex32("payment_nullifier")?;
        let tx_sha_blocks =
            u8::try_from(get_u64("tx_sha_blocks")?).map_err(|_| Slot04Reject::MalformedManifest)?;
        let merkle_depth =
            u8::try_from(get_u64("merkle_depth")?).map_err(|_| Slot04Reject::MalformedManifest)?;
        let proof_file = get_str("proof_file")?.to_owned();
        validate_safe_rel_path(&proof_file).map_err(|_| Slot04Reject::MalformedManifest)?;
        let proof_sha256 = get_hex32("proof_sha256")?;

        Ok(Self {
            schema,
            policy_hash,
            network_id,
            order_id,
            buyer_address,
            block_height,
            block_hash,
            payment_nullifier,
            tx_sha_blocks,
            merkle_depth,
            proof_file,
            proof_sha256,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot04VerifyRequest {
    pub order_seq_id: u32,
    pub order_id: [u8; 32],
    pub seller: AccountId,
    pub locked_buyer: Option<AccountId>,
    pub sale_property_id: PropertyId,
    pub sale_amount: u64,
    pub bond_property_id: PropertyId,
    pub bond_amount: u64,
    pub created_height: u64,
    pub accepted_height: Option<u64>,
    pub expiry_height: u64,
    pub current_height: u64,
    pub policy_hash: [u8; 32],
    pub payment_nullifier: [u8; 32],
    pub bundle_hash: [u8; 32],
    pub consumed_nullifiers: BTreeSet<[u8; 32]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot04ClearSettlement {
    pub buyer: AccountId,
    pub sale_amount: u64,
    pub bond_to_buyer: u64,
    pub bond_to_seller: u64,
    pub payment_nullifier: [u8; 32],
    pub block_height: u64,
    pub block_hash: [u8; 32],
    pub verify_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot04Reject {
    VerifierUnavailable,
    MissingPolicy,
    PolicyHashMismatch,
    MalformedPolicy,
    UnsupportedPolicyVersion,
    WrongNetwork,
    MissingBundle,
    BundleHashMismatch,
    MalformedManifest,
    BundleFileDigestMismatch,
    InvalidBuyerAddress,
    NullifierMismatch,
    NullifierAlreadyConsumed,
    PaymentBeforeOrderCreation,
    InsufficientConfirmations,
    UnanchoredBlockHash,
    OrderExpired,
    VerifierBinaryMismatch,
    VerifierSpawnFailed,
    VerifierTimeout,
    VerifierRejected,
    VerifierOutputMismatch,
    ReceiptTooLarge,
}

impl Slot04Reject {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::VerifierUnavailable => "verifier_unavailable",
            Self::MissingPolicy => "missing_policy",
            Self::PolicyHashMismatch => "policy_hash_mismatch",
            Self::MalformedPolicy => "malformed_policy",
            Self::UnsupportedPolicyVersion => "unsupported_policy_version",
            Self::WrongNetwork => "wrong_network",
            Self::MissingBundle => "missing_bundle",
            Self::BundleHashMismatch => "bundle_hash_mismatch",
            Self::MalformedManifest => "malformed_manifest",
            Self::BundleFileDigestMismatch => "bundle_file_digest_mismatch",
            Self::InvalidBuyerAddress => "invalid_buyer_address",
            Self::NullifierMismatch => "nullifier_mismatch",
            Self::NullifierAlreadyConsumed => "nullifier_already_consumed",
            Self::PaymentBeforeOrderCreation => "payment_before_order_creation",
            Self::InsufficientConfirmations => "insufficient_confirmations",
            Self::UnanchoredBlockHash => "unanchored_block_hash",
            Self::OrderExpired => "order_expired",
            Self::VerifierBinaryMismatch => "verifier_binary_mismatch",
            Self::VerifierSpawnFailed => "verifier_spawn_failed",
            Self::VerifierTimeout => "verifier_timeout",
            Self::VerifierRejected => "verifier_rejected",
            Self::VerifierOutputMismatch => "verifier_output_mismatch",
            Self::ReceiptTooLarge => "receipt_too_large",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        const ALL: [Slot04Reject; 23] = [
            Slot04Reject::VerifierUnavailable,
            Slot04Reject::MissingPolicy,
            Slot04Reject::PolicyHashMismatch,
            Slot04Reject::MalformedPolicy,
            Slot04Reject::UnsupportedPolicyVersion,
            Slot04Reject::WrongNetwork,
            Slot04Reject::MissingBundle,
            Slot04Reject::BundleHashMismatch,
            Slot04Reject::MalformedManifest,
            Slot04Reject::BundleFileDigestMismatch,
            Slot04Reject::InvalidBuyerAddress,
            Slot04Reject::NullifierMismatch,
            Slot04Reject::NullifierAlreadyConsumed,
            Slot04Reject::PaymentBeforeOrderCreation,
            Slot04Reject::InsufficientConfirmations,
            Slot04Reject::UnanchoredBlockHash,
            Slot04Reject::OrderExpired,
            Slot04Reject::VerifierBinaryMismatch,
            Slot04Reject::VerifierSpawnFailed,
            Slot04Reject::VerifierTimeout,
            Slot04Reject::VerifierRejected,
            Slot04Reject::VerifierOutputMismatch,
            Slot04Reject::ReceiptTooLarge,
        ];
        ALL.into_iter().find(|r| r.tag() == tag)
    }
}

pub fn slot04_reason_created(order_id: &[u8; 32]) -> String {
    format!("{ZK_SLOT04_CREATED_PREFIX}{}", encode_hex(order_id))
}

pub fn slot04_reason_accepted(order_id: &[u8; 32]) -> String {
    format!("{ZK_SLOT04_ACCEPTED_PREFIX}{}", encode_hex(order_id))
}

pub fn slot04_reason_coop_released(order_id: &[u8; 32]) -> String {
    format!("{ZK_SLOT04_COOP_RELEASED_PREFIX}{}", encode_hex(order_id))
}

pub fn slot04_reason_canceled(order_id: &[u8; 32]) -> String {
    format!("{ZK_SLOT04_CANCELED_PREFIX}{}", encode_hex(order_id))
}

pub fn slot04_reason_expired(order_id: &[u8; 32]) -> String {
    format!("{ZK_SLOT04_EXPIRED_PREFIX}{}", encode_hex(order_id))
}

pub fn slot04_reason_rejected(reject: Slot04Reject) -> String {
    format!("{ZK_SLOT04_REJECTED_PREFIX}{}", reject.tag())
}

/// Encodes a verified Slot 0x04 ZK clear settlement into a compact deterministic receipt reason
/// for zero-cost `RecordedZkVerifier` replay and rollback.
pub fn encode_slot04_cleared_reason(s: &Slot04ClearSettlement) -> Result<String, Slot04Reject> {
    let buyer = s.buyer.as_str();
    let out = format!(
        "{ZK_SLOT04_CLEARED_PREFIX}{}:{buyer};{};{};{};{};{};{}",
        buyer.len(),
        s.sale_amount,
        s.bond_to_buyer,
        s.bond_to_seller,
        s.block_height,
        encode_hex(&s.block_hash),
        encode_hex(&s.payment_nullifier),
    );
    if out.len() > MAX_SOURCE_REASON_BYTES {
        return Err(Slot04Reject::ReceiptTooLarge);
    }
    Ok(out)
}

pub fn decode_slot04_cleared_reason(reason: &str) -> Option<Slot04ClearSettlement> {
    let body = reason.strip_prefix(ZK_SLOT04_CLEARED_PREFIX)?;
    let (len_str, rest) = body.split_once(':')?;
    let buyer_len: usize = len_str.parse().ok()?;
    let buyer_str = rest.get(..buyer_len)?;
    let buyer = AccountId::try_from(buyer_str).ok()?;
    if buyer.as_str().starts_with('~') {
        return None;
    }
    let after = rest.get(buyer_len..)?.strip_prefix(';')?;
    let parts: Vec<&str> = after.split(';').collect();
    if parts.len() != 6 {
        return None;
    }
    let sale_amount = parts[0].parse::<u64>().ok()?;
    let bond_to_buyer = parts[1].parse::<u64>().ok()?;
    let bond_to_seller = parts[2].parse::<u64>().ok()?;
    let block_height = parts[3].parse::<u64>().ok()?;
    let block_hash = decode_hex_fixed::<32>(parts[4])?;
    let payment_nullifier = decode_hex_fixed::<32>(parts[5])?;
    Some(Slot04ClearSettlement {
        buyer,
        sale_amount,
        bond_to_buyer,
        bond_to_seller,
        payment_nullifier,
        block_height,
        block_hash,
        verify_ms: 0,
    })
}

/// Computes exact Seller Bond split `(bond_to_buyer, bond_to_seller)` via checked arithmetic.
pub fn compute_bond_split(
    bond_amount: u64,
    policy: &Slot04Policy,
    grace_anchor_height: u64,
    current_height: u64,
) -> (u64, u64) {
    let seller_defaulted = policy.bond_slash_bps > 0
        && current_height >= grace_anchor_height.saturating_add(policy.coop_grace_blocks);
    if !seller_defaulted {
        return (0, bond_amount);
    }
    let slashed_u128 = (u128::from(bond_amount) * u128::from(policy.bond_slash_bps)) / 10_000u128;
    let bond_to_buyer = u64::try_from(slashed_u128)
        .unwrap_or(bond_amount)
        .min(bond_amount);
    let bond_to_seller = bond_amount.saturating_sub(bond_to_buyer);
    (bond_to_buyer, bond_to_seller)
}

// ---------------------------------------------------------------------------
// Isolated Subprocess Verifier (`tl-btc-pay verify`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BtcPayVerifierConfig {
    pub verifier_bin: PathBuf,
    pub expected_verifier_sha256: Option<[u8; 32]>,
    pub sidecar_dir: PathBuf,
    pub expected_network_id: [u8; 4],
    pub timeout_ms: u64,
}

/// Isolated subprocess verifier for Slot 0x04 (`tl-btc-pay verify`).
/// Checks canonical Bitcoin block hash anchors, minimum confirmations, order creation height,
/// global nullifier replay, sidecar SHA-256 integrity, `TLBP` framing, and binary SHA-256 pin
/// before spawning `tl-btc-pay verify` with `Command::env_clear()`.
#[derive(Debug, Clone)]
pub struct SubprocessBtcPayVerifier {
    config: BtcPayVerifierConfig,
    /// Canonical observed Bitcoin blocks (`height -> block_hash_display_order`), updated by the
    /// syncing node and pruned cleanly on rollback. Prevents forged private headers.
    canonical_blocks: Arc<Mutex<BTreeMap<u64, [u8; 32]>>>,
    inner_nova: ZkNovaAdapter,
}

impl SubprocessBtcPayVerifier {
    pub fn new(
        config: BtcPayVerifierConfig,
        canonical_blocks: Arc<Mutex<BTreeMap<u64, [u8; 32]>>>,
    ) -> Self {
        Self {
            config,
            canonical_blocks,
            inner_nova: ZkNovaAdapter,
        }
    }

    pub fn record_canonical_block(&self, height: u64, block_hash_display: [u8; 32]) {
        if let Ok(mut map) = self.canonical_blocks.lock() {
            map.insert(height, block_hash_display);
        }
    }

    pub fn rollback_canonical_blocks_above(&self, max_height: u64) {
        if let Ok(mut map) = self.canonical_blocks.lock() {
            map.retain(|&h, _| h <= max_height);
        }
    }

    fn build_trusted_statement_json(
        policy: &Slot04Policy,
        manifest: &Slot04BundleManifest,
        req: &Slot04VerifyRequest,
        buyer: &AccountId,
        expected_net: [u8; 4],
    ) -> String {
        let net_str = core::str::from_utf8(&expected_net).unwrap_or("REGT");
        format!(
            "{{\"network_id\":\"{net_str}\",\"order_id\":\"{}\",\"buyer_address\":\"{}\",\"seller_script_sha256\":\"{}\",\"required_sats\":{},\"block_height\":{},\"block_hash\":\"{}\",\"payment_nullifier\":\"{}\",\"tx_sha_blocks\":{},\"merkle_depth\":{}}}",
            encode_hex(&req.order_id),
            buyer.as_str(),
            encode_hex(&policy.seller_script_sha256),
            policy.required_sats,
            manifest.block_height,
            encode_hex(&manifest.block_hash),
            encode_hex(&req.payment_nullifier),
            manifest.tx_sha_blocks,
            manifest.merkle_depth,
        )
    }

    fn verify_impl(
        &self,
        req: &Slot04VerifyRequest,
    ) -> Result<Slot04ClearSettlement, Slot04Reject> {
        if req.current_height > req.expiry_height {
            return Err(Slot04Reject::OrderExpired);
        }
        if req.consumed_nullifiers.contains(&req.payment_nullifier) {
            return Err(Slot04Reject::NullifierAlreadyConsumed);
        }

        let policy_hex = encode_hex(&req.policy_hash);
        let bundle_hex = encode_hex(&req.bundle_hash);

        // 1. Load & SHA-256 verify `<SIDECAR_DIR>/<policy_hash>.policy.json`.
        let policy_path = self
            .config
            .sidecar_dir
            .join(format!("{policy_hex}.policy.json"));
        let policy_bytes = read_bounded_regular_file(&policy_path, MAX_SLOT04_POLICY_BYTES)
            .map_err(|_| Slot04Reject::MissingPolicy)?;
        if sha256(&policy_bytes) != req.policy_hash {
            return Err(Slot04Reject::PolicyHashMismatch);
        }
        let policy = Slot04Policy::parse_json(&policy_bytes)?;
        if policy.network_id != self.config.expected_network_id {
            return Err(Slot04Reject::WrongNetwork);
        }

        // 2. Load & SHA-256 verify `<SIDECAR_DIR>/<bundle_hash>/manifest.json`.
        let bundle_dir = self.config.sidecar_dir.join(&bundle_hex);
        let manifest_path = bundle_dir.join("manifest.json");
        let manifest_bytes = read_bounded_regular_file(&manifest_path, MAX_SLOT04_MANIFEST_BYTES)
            .map_err(|_| Slot04Reject::MissingBundle)?;
        if sha256(&manifest_bytes) != req.bundle_hash {
            return Err(Slot04Reject::BundleHashMismatch);
        }
        let manifest = Slot04BundleManifest::parse_json(&manifest_bytes)?;

        // 3. Enforce strict manifest <-> order <-> policy <-> network <-> buyer bindings.
        if manifest.network_id != self.config.expected_network_id {
            return Err(Slot04Reject::WrongNetwork);
        }
        if manifest.policy_hash != req.policy_hash || manifest.order_id != req.order_id {
            return Err(Slot04Reject::MalformedManifest);
        }
        if manifest.payment_nullifier != req.payment_nullifier {
            return Err(Slot04Reject::NullifierMismatch);
        }
        let buyer = match (&req.locked_buyer, &policy.buyer_address) {
            (Some(locked), _) => {
                if &manifest.buyer_address != locked {
                    return Err(Slot04Reject::InvalidBuyerAddress);
                }
                locked.clone()
            }
            (None, Some(fixed)) => {
                if &manifest.buyer_address != fixed {
                    return Err(Slot04Reject::InvalidBuyerAddress);
                }
                fixed.clone()
            }
            (None, None) => return Err(Slot04Reject::InvalidBuyerAddress),
        };
        if buyer == req.seller || buyer.as_str().starts_with('~') {
            return Err(Slot04Reject::InvalidBuyerAddress);
        }

        // 4. Enforce payment confirmation depth, post-creation height, and canonical Bitcoin anchor.
        if manifest.block_height < req.created_height {
            return Err(Slot04Reject::PaymentBeforeOrderCreation);
        }
        if req.current_height < manifest.block_height {
            return Err(Slot04Reject::InsufficientConfirmations);
        }
        let confirmations = req.current_height - manifest.block_height + 1;
        if confirmations < u64::from(policy.min_confirmations) {
            return Err(Slot04Reject::InsufficientConfirmations);
        }
        let anchored_hash = self
            .canonical_blocks
            .lock()
            .ok()
            .and_then(|m| m.get(&manifest.block_height).copied());
        if anchored_hash != Some(manifest.block_hash) {
            return Err(Slot04Reject::UnanchoredBlockHash);
        }

        // 5. Verify proof blob digest & `TLBP` magic (rejects Slot 0x01 `TLW1` & Slot 0x03 `TLWI`).
        let proof_path = bundle_dir.join(&manifest.proof_file);
        let proof_bytes = read_bounded_regular_file(&proof_path, MAX_SLOT04_PROOF_BYTES)
            .map_err(|_| Slot04Reject::MissingBundle)?;
        if sha256(&proof_bytes) != manifest.proof_sha256 {
            return Err(Slot04Reject::BundleFileDigestMismatch);
        }
        if proof_bytes.len() < 17 || proof_bytes[..4] != SLOT04_PROOF_MAGIC {
            return Err(Slot04Reject::VerifierRejected);
        }

        // 6. Optional verifier binary SHA-256 pin check.
        if let Some(expected_bin_sha) = self.config.expected_verifier_sha256 {
            let bin_bytes = read_bounded_regular_file(&self.config.verifier_bin, 64 * 1024 * 1024)
                .map_err(|_| Slot04Reject::VerifierSpawnFailed)?;
            if sha256(&bin_bytes) != expected_bin_sha {
                return Err(Slot04Reject::VerifierBinaryMismatch);
            }
        }

        // 7. Construct trusted statement JSON & spawn isolated `tl-btc-pay verify`.
        let stmt_json = Self::build_trusted_statement_json(
            &policy,
            &manifest,
            req,
            &buyer,
            self.config.expected_network_id,
        );
        let tmp_stmt = TempFileGuard::create(
            &format!("s04_{}", &bundle_hex[..12]),
            stmt_json.as_bytes(),
            &self.config.sidecar_dir,
        )
        .map_err(|_| Slot04Reject::VerifierSpawnFailed)?;

        let started = Instant::now();
        let mut child = Command::new(&self.config.verifier_bin)
            .env_clear()
            .arg("verify")
            .arg("--policy")
            .arg(&policy_path)
            .arg("--statement")
            .arg(tmp_stmt.path())
            .arg("--proof")
            .arg(&proof_path)
            .arg("--expected-proof-sha256")
            .arg(encode_hex(&manifest.proof_sha256))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| Slot04Reject::VerifierSpawnFailed)?;

        let timeout = Duration::from_millis(self.config.timeout_ms.max(200));
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if started.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(Slot04Reject::VerifierTimeout);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Slot04Reject::VerifierSpawnFailed);
                }
            }
        };
        let verify_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let mut stdout_buf = Vec::new();
        if let Some(out) = child.stdout.take() {
            let _ = out
                .take((MAX_SLOT04_STDOUT_BYTES + 1) as u64)
                .read_to_end(&mut stdout_buf);
        }
        if stdout_buf.len() > MAX_SLOT04_STDOUT_BYTES {
            return Err(Slot04Reject::VerifierOutputMismatch);
        }
        if !status.success() {
            return Err(Slot04Reject::VerifierRejected);
        }

        // 8. Strictly parse JSON verdict & cross-check every bound field.
        let stdout_str =
            core::str::from_utf8(&stdout_buf).map_err(|_| Slot04Reject::VerifierOutputMismatch)?;
        let parsed =
            parse_json(stdout_str.trim()).map_err(|_| Slot04Reject::VerifierOutputMismatch)?;
        let obj = parsed
            .as_object()
            .ok_or(Slot04Reject::VerifierOutputMismatch)?;
        if !obj
            .get("valid")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
        {
            return Err(Slot04Reject::VerifierRejected);
        }
        let ver_policy = obj
            .get("policy_version")
            .and_then(JsonValue::as_str)
            .ok_or(Slot04Reject::VerifierOutputMismatch)?;
        let ver_slot = obj
            .get("slot_id")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot04Reject::VerifierOutputMismatch)?;
        let ver_net = obj
            .get("network_id")
            .and_then(JsonValue::as_str)
            .ok_or(Slot04Reject::VerifierOutputMismatch)?;
        let ver_oid = obj
            .get("order_id")
            .and_then(JsonValue::as_str)
            .and_then(decode_hex_fixed::<32>)
            .ok_or(Slot04Reject::VerifierOutputMismatch)?;
        let ver_null = obj
            .get("payment_nullifier")
            .and_then(JsonValue::as_str)
            .and_then(decode_hex_fixed::<32>)
            .ok_or(Slot04Reject::VerifierOutputMismatch)?;
        let ver_bh = obj
            .get("block_hash")
            .and_then(JsonValue::as_str)
            .and_then(decode_hex_fixed::<32>)
            .ok_or(Slot04Reject::VerifierOutputMismatch)?;
        let ver_h = obj
            .get("block_height")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot04Reject::VerifierOutputMismatch)?;
        let ver_sats = obj
            .get("required_sats")
            .and_then(JsonValue::as_u64)
            .ok_or(Slot04Reject::VerifierOutputMismatch)?;

        if ver_policy != SLOT04_POLICY_VERSION
            || ver_slot != u64::from(SLOT04_ID)
            || ver_net.as_bytes() != self.config.expected_network_id
            || ver_oid != req.order_id
            || ver_null != req.payment_nullifier
            || ver_bh != manifest.block_hash
            || ver_h != manifest.block_height
            || ver_sats != policy.required_sats
        {
            return Err(Slot04Reject::VerifierOutputMismatch);
        }

        // 9. Compute exact Seller Bond slash / refund deterministically.
        let grace_anchor = req.accepted_height.unwrap_or(req.created_height);
        let (bond_to_buyer, bond_to_seller) =
            compute_bond_split(req.bond_amount, &policy, grace_anchor, req.current_height);

        let settlement = Slot04ClearSettlement {
            buyer,
            sale_amount: req.sale_amount,
            bond_to_buyer,
            bond_to_seller,
            payment_nullifier: req.payment_nullifier,
            block_height: manifest.block_height,
            block_hash: manifest.block_hash,
            verify_ms,
        };
        let _ = encode_slot04_cleared_reason(&settlement)?;
        Ok(settlement)
    }
}

impl ZkVerifier for SubprocessBtcPayVerifier {
    fn verify(
        &self,
        system: ZkSystem,
        key_bytes: &[u8],
        num_steps: u32,
        public_inputs: &[[u8; 32]],
        proof: &[u8],
    ) -> Result<VerifiedStatement, ZkReject> {
        self.inner_nova
            .verify(system, key_bytes, num_steps, public_inputs, proof)
    }

    fn verify_slot04(
        &self,
        request: &Slot04VerifyRequest,
    ) -> Result<Slot04ClearSettlement, Slot04Reject> {
        self.verify_impl(request)
    }
}

/// Deterministic mock Slot 0x04 verifier for unit/integration tests without spawning an external
/// binary (enforces every policy, anchor, confirmation, nullifier, `TLBP` magic, and bond rule).
#[derive(Debug, Clone)]
pub struct MockSlot04Verifier {
    pub expected_network_id: [u8; 4],
    pub canonical_blocks: BTreeMap<u64, [u8; 32]>,
    pub policies: BTreeMap<[u8; 32], Vec<u8>>,
    pub manifests: BTreeMap<[u8; 32], Vec<u8>>,
    pub proofs: BTreeMap<[u8; 32], Vec<u8>>,
    pub accepted_bundles: BTreeSet<[u8; 32]>,
}

impl MockSlot04Verifier {
    pub fn new(expected_network_id: [u8; 4]) -> Self {
        Self {
            expected_network_id,
            canonical_blocks: BTreeMap::new(),
            policies: BTreeMap::new(),
            manifests: BTreeMap::new(),
            proofs: BTreeMap::new(),
            accepted_bundles: BTreeSet::new(),
        }
    }

    pub fn insert_policy(&mut self, policy: &Slot04Policy) -> [u8; 32] {
        let bytes = policy.to_canonical_json().into_bytes();
        let h = sha256(&bytes);
        self.policies.insert(h, bytes);
        h
    }

    pub fn insert_policy_bytes(&mut self, policy_hash: [u8; 32], raw: Vec<u8>) {
        self.policies.insert(policy_hash, raw);
    }

    pub fn insert_canonical_block(&mut self, height: u64, block_hash_display: [u8; 32]) {
        self.canonical_blocks.insert(height, block_hash_display);
    }

    pub fn insert_bundle(
        &mut self,
        bundle_hash: [u8; 32],
        manifest_bytes: Vec<u8>,
        proof_bytes: Vec<u8>,
    ) {
        self.manifests.insert(bundle_hash, manifest_bytes);
        self.proofs.insert(bundle_hash, proof_bytes);
        self.accepted_bundles.insert(bundle_hash);
    }
}

impl ZkVerifier for MockSlot04Verifier {
    fn verify(
        &self,
        _system: ZkSystem,
        _key_bytes: &[u8],
        _num_steps: u32,
        _public_inputs: &[[u8; 32]],
        _proof: &[u8],
    ) -> Result<VerifiedStatement, ZkReject> {
        Err(ZkReject::UnsupportedSystem)
    }

    fn verify_slot04(
        &self,
        req: &Slot04VerifyRequest,
    ) -> Result<Slot04ClearSettlement, Slot04Reject> {
        if req.current_height > req.expiry_height {
            return Err(Slot04Reject::OrderExpired);
        }
        if req.consumed_nullifiers.contains(&req.payment_nullifier) {
            return Err(Slot04Reject::NullifierAlreadyConsumed);
        }
        let policy_bytes = self
            .policies
            .get(&req.policy_hash)
            .ok_or(Slot04Reject::MissingPolicy)?;
        if sha256(policy_bytes) != req.policy_hash {
            return Err(Slot04Reject::PolicyHashMismatch);
        }
        let policy = Slot04Policy::parse_json(policy_bytes)?;
        if policy.network_id != self.expected_network_id {
            return Err(Slot04Reject::WrongNetwork);
        }
        let manifest_bytes = self
            .manifests
            .get(&req.bundle_hash)
            .ok_or(Slot04Reject::MissingBundle)?;
        if sha256(manifest_bytes) != req.bundle_hash {
            return Err(Slot04Reject::BundleHashMismatch);
        }
        let manifest = Slot04BundleManifest::parse_json(manifest_bytes)?;
        if manifest.network_id != self.expected_network_id {
            return Err(Slot04Reject::WrongNetwork);
        }
        if manifest.policy_hash != req.policy_hash || manifest.order_id != req.order_id {
            return Err(Slot04Reject::MalformedManifest);
        }
        if manifest.payment_nullifier != req.payment_nullifier {
            return Err(Slot04Reject::NullifierMismatch);
        }
        let buyer = match (&req.locked_buyer, &policy.buyer_address) {
            (Some(locked), _) => {
                if &manifest.buyer_address != locked {
                    return Err(Slot04Reject::InvalidBuyerAddress);
                }
                locked.clone()
            }
            (None, Some(fixed)) => {
                if &manifest.buyer_address != fixed {
                    return Err(Slot04Reject::InvalidBuyerAddress);
                }
                fixed.clone()
            }
            (None, None) => return Err(Slot04Reject::InvalidBuyerAddress),
        };
        if buyer == req.seller || buyer.as_str().starts_with('~') {
            return Err(Slot04Reject::InvalidBuyerAddress);
        }
        if manifest.block_height < req.created_height {
            return Err(Slot04Reject::PaymentBeforeOrderCreation);
        }
        if req.current_height < manifest.block_height
            || req.current_height - manifest.block_height + 1 < u64::from(policy.min_confirmations)
        {
            return Err(Slot04Reject::InsufficientConfirmations);
        }
        if self.canonical_blocks.get(&manifest.block_height) != Some(&manifest.block_hash) {
            return Err(Slot04Reject::UnanchoredBlockHash);
        }
        let proof_bytes = self
            .proofs
            .get(&req.bundle_hash)
            .ok_or(Slot04Reject::MissingBundle)?;
        if sha256(proof_bytes) != manifest.proof_sha256 {
            return Err(Slot04Reject::BundleFileDigestMismatch);
        }
        if proof_bytes.len() < 17 || proof_bytes[..4] != SLOT04_PROOF_MAGIC {
            return Err(Slot04Reject::VerifierRejected);
        }
        if !self.accepted_bundles.contains(&req.bundle_hash) {
            return Err(Slot04Reject::VerifierRejected);
        }
        let grace_anchor = req.accepted_height.unwrap_or(req.created_height);
        let (bond_to_buyer, bond_to_seller) =
            compute_bond_split(req.bond_amount, &policy, grace_anchor, req.current_height);
        let settlement = Slot04ClearSettlement {
            buyer,
            sale_amount: req.sale_amount,
            bond_to_buyer,
            bond_to_seller,
            payment_nullifier: req.payment_nullifier,
            block_height: manifest.block_height,
            block_hash: manifest.block_hash,
            verify_ms: 1,
        };
        let _ = encode_slot04_cleared_reason(&settlement)?;
        Ok(settlement)
    }
}

/// Deterministic consensus `main_hash` folding Slot 0x01/0x02/0x03 state PLUS all Slot 0x04
/// bonded BTC orders, `next_btc_order_seq_id`, and `zk_slot04_consumed_nullifiers`.
pub fn compute_slot04_main_hash(
    state: &EconomicState,
    property_tickers: &BTreeMap<String, u32>,
) -> [u8; 32] {
    let base_hash = crate::zk_slot02::compute_slot02_main_hash(state, property_tickers);
    let reg = state.joint().registry();
    let mut buf = Vec::with_capacity(512);
    buf.extend_from_slice(b"TradeLayer/Slot04MainHash/v1\0");
    buf.extend_from_slice(&base_hash);
    buf.extend_from_slice(&reg.next_zk_slot04_order_seq_id().to_be_bytes());
    buf.extend_from_slice(&(reg.zk_slot04_orders().len() as u32).to_be_bytes());
    for o in reg.zk_slot04_orders().values() {
        buf.extend_from_slice(&o.seq_id.to_be_bytes());
        buf.extend_from_slice(&o.order_id);
        buf.extend_from_slice(&(o.seller.as_str().len() as u16).to_be_bytes());
        buf.extend_from_slice(o.seller.as_str().as_bytes());
        buf.extend_from_slice(&o.sale_property_id.get().to_be_bytes());
        buf.extend_from_slice(&o.sale_amount.to_be_bytes());
        buf.extend_from_slice(&o.bond_property_id.get().to_be_bytes());
        buf.extend_from_slice(&o.bond_amount.to_be_bytes());
        buf.extend_from_slice(&o.expiry_height.to_be_bytes());
        buf.push(o.slot_id);
        buf.extend_from_slice(&o.policy_hash);
        buf.push(o.status.code());
        match &o.buyer {
            None => buf.push(0),
            Some(b) => {
                buf.push(1);
                buf.extend_from_slice(&(b.as_str().len() as u16).to_be_bytes());
                buf.extend_from_slice(b.as_str().as_bytes());
            }
        }
        buf.extend_from_slice(&o.accepted_height.unwrap_or(0).to_be_bytes());
        buf.extend_from_slice(&o.created_height.to_be_bytes());
        buf.extend_from_slice(&o.settled_height.unwrap_or(0).to_be_bytes());
        buf.extend_from_slice(&o.payment_nullifier.unwrap_or([0u8; 32]));
        buf.extend_from_slice(&o.bond_slashed_atoms.to_be_bytes());
    }
    buf.extend_from_slice(&(reg.zk_slot04_consumed_nullifiers().len() as u32).to_be_bytes());
    for n in reg.zk_slot04_consumed_nullifiers() {
        buf.extend_from_slice(n);
    }
    sha256(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot04_wire_frames_fit_within_80_byte_op_return_and_roundtrip() {
        let create = BtcPayCreatePayload {
            sale_property_id: PropertyId::try_from(1).unwrap(),
            sale_amount: 10_000,
            bond_property_id: PropertyId::try_from(1).unwrap(),
            bond_amount: 2_000,
            expiry_height: 250,
            slot_id: SLOT04_ID,
            policy_hash: [0xaa; 32],
        };
        let enc = create.encode_frame();
        assert_eq!(enc.len(), BTC_PAY_CREATE_FRAME_LEN);
        assert!(enc.len() <= 80);
        assert_eq!(BtcPayCreatePayload::decode_frame(&enc).unwrap(), create);

        let accept = BtcPayAcceptPayload {
            order_id: OrderIdRef::SeqId(1),
        };
        assert_eq!(accept.encode_frame().len(), 7);
        assert_eq!(
            BtcPayAcceptPayload::decode_frame(&accept.encode_frame()).unwrap(),
            accept
        );

        let coop = BtcPayCoopReleasePayload {
            order_id: OrderIdRef::Full([0x11; 32]),
        };
        assert_eq!(coop.encode_frame().len(), 35);
        assert_eq!(
            BtcPayCoopReleasePayload::decode_frame(&coop.encode_frame()).unwrap(),
            coop
        );

        let clear = BtcPayZkClearPayload {
            order_id: OrderIdRef::SeqId(1),
            payment_nullifier: [0x22; 32],
            bundle_hash: [0x33; 32],
        };
        let enc_c = clear.encode_frame();
        assert_eq!(enc_c.len(), BTC_PAY_ZK_CLEAR_COMPACT_FRAME_LEN);
        assert!(enc_c.len() <= 80);
        assert_eq!(BtcPayZkClearPayload::decode_frame(&enc_c).unwrap(), clear);

        let cancel = BtcPayCancelOrExpirePayload {
            order_id: OrderIdRef::SeqId(7),
        };
        assert_eq!(cancel.encode_frame().len(), 7);
        assert_eq!(
            BtcPayCancelOrExpirePayload::decode_frame(&cancel.encode_frame()).unwrap(),
            cancel
        );
    }

    #[test]
    fn slot04_policy_manifest_and_receipt_roundtrip() {
        let mut spk = vec![0x00, 0x14];
        spk.extend_from_slice(&[0x55; 20]);
        let policy = Slot04Policy {
            policy_version: SLOT04_POLICY_VERSION.to_owned(),
            slot_id: SLOT04_ID,
            network_id: *b"REGT",
            seller_script_sha256: sha256(&spk),
            seller_script_pubkey: spk,
            required_sats: 50_000,
            min_confirmations: 1,
            max_tx_sha_blocks: 3,
            max_merkle_depth: 8,
            whir_mode: "Standard".to_owned(),
            whir_pow_bits: 20,
            whir_starting_rate: 4,
            coop_grace_blocks: 2,
            bond_slash_bps: 10_000,
            buyer_address: Some(
                AccountId::try_from("bcrt1qbuyer000000000000000000000000000001").unwrap(),
            ),
        };
        let raw = policy.to_canonical_json().into_bytes();
        assert_eq!(Slot04Policy::parse_json(&raw).unwrap(), policy);

        // Bond split checks: within grace -> 100% back to seller; at/after grace -> slashed to buyer!
        assert_eq!(compute_bond_split(2_000, &policy, 105, 106), (0, 2_000));
        assert_eq!(compute_bond_split(2_000, &policy, 105, 107), (2_000, 0));

        let settlement = Slot04ClearSettlement {
            buyer: AccountId::try_from("bcrt1qbuyer000000000000000000000000000001").unwrap(),
            sale_amount: 10_000,
            bond_to_buyer: 2_000,
            bond_to_seller: 0,
            payment_nullifier: [0x99; 32],
            block_height: 106,
            block_hash: [0xab; 32],
            verify_ms: 42,
        };
        let encoded = encode_slot04_cleared_reason(&settlement).unwrap();
        let decoded = decode_slot04_cleared_reason(&encoded).unwrap();
        assert_eq!(decoded.buyer, settlement.buyer);
        assert_eq!(decoded.sale_amount, 10_000);
        assert_eq!(decoded.bond_to_buyer, 2_000);
        assert_eq!(decoded.bond_to_seller, 0);
        assert_eq!(decoded.payment_nullifier, [0x99; 32]);
        assert_eq!(decoded.block_height, 106);
        assert_eq!(decoded.block_hash, [0xab; 32]);
    }
}
