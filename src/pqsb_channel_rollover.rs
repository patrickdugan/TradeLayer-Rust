//! TradeLayer-Rust PQSB-Legacy custody rotation (`withdrawAuthority`),
//! minimal positional `OP_RETURN` wire codecs, and bilateral `Channel Rollover`
//! (Type 37: `tl~11,...`) state machine.
//!
//! Hard consensus & cryptographic invariants enforced on every transition:
//! 1. Implicit positional UTXO parsing (`vin[0]`, `vout[0]`, `vout[1]` skipping
//!    `OP_RETURN` and P2A `0x51024e73`) with zero vault/channel addresses in `OP_RETURN`.
//! 2. Strict one-time signature (OTS) discipline: a spent PQSB-Legacy vault ID
//!    cannot authorize a second spend, and `V_2 != V_1` on Commit / `V_3 != V_2` on Withdraw.
//! 3. Custody/execution separation: ephemeral secp256k1 2-of-2 P2WSH channel keys
//!    (`C_i`) may book off-chain trades and co-sign bilateral `C_i -> C_{i+1}` rollovers,
//!    but can never mutate `withdrawAuthority` or release funds to `Available`.
//! 4. Exact integer-atom balance conservation across columns and global supply.

use std::collections::{BTreeMap, BTreeSet};

use crate::admission::{AdmissionNetwork, ParentOutpoint, ParentOutput};
use crate::bitcoin_p2tr_verify::{verify_bitcoin_native_p2tr_input, BitcoinP2trError};
use crate::bitcoin_p2wsh_verify::{
    verify_bitcoin_native_two_of_two_input, BitcoinTwoOfTwoError, BITCOIN_TWO_OF_TWO_FLAGS,
};
use crate::bitcoin_standard_input::{
    check_bitcoin_input_against_claimed_parent_output, BitcoinInputError,
    BITCOIN_STANDARD_INPUT_FLAGS,
};
use crate::ledger::{AccountId, ChannelSide, PropertyId};
use crate::pqsb_vault::{
    extract_positional_io, hex_lower, validate_pqsb_unwind_destination,
    verify_bare_pqsb_legacy_cosig, OutputScriptKind, PositionalOutput, PositionalTxIo,
    PqAttestationHook, PqsbScriptError, PqsbVaultId, PqsbVaultProfile,
};

/// Extended transaction type ID for Bilateral Channel Rollover (Type 36 is ZkVerifyV1).
pub const CHANNEL_ROLLOVER_TX_TYPE: u8 = 37;
/// ASCII carrier prefix for Channel Rollover: `"tl~11,"` (`37` in base36 is `"11"`).
pub const CHANNEL_ROLLOVER_PREFIX: &str = "tl~11,";
/// Mandatory dispute period for cold withdrawals before funds credit `V_3` `Available`.
pub const DISPUTE_WINDOW_BLOCKS: u64 = 7;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RolloverError {
    Script(PqsbScriptError),
    P2wshVerify(BitcoinTwoOfTwoError),
    P2trVerify(BitcoinP2trError),
    StandardInputVerify(BitcoinInputError),
    InvalidCarrier(&'static str),
    MalformedPayload(String),
    InvalidAccount(String),
    InvalidPropertyId(u32),
    InsufficientBalance {
        account: String,
        property_id: u32,
        available: u128,
        requested: u128,
    },
    ZeroAmount,
    MissingPositionalOutput(&'static str),
    ExplicitRefTargetsIgnoredOutput {
        raw_vout: u32,
    },
    ChannelNotFound(String),
    ChannelAlreadyExists(String),
    ChannelRetired(String),
    ChannelHasPendingColdExit(String),
    InvalidFundingOutpoint {
        channel: String,
    },
    DestinationNotP2wsh {
        got: OutputScriptKind,
    },
    DestinationEqualsSource(String),
    NonMonotonicRolloverSeq {
        expected: u64,
        got: u64,
    },
    DuplicateDeltaProperty(u32),
    ColumnUnderflow {
        property_id: u32,
    },
    ConservationViolation {
        property_id: u32,
        before: u128,
        after_plus_fee: u128,
    },
    UnauthorizedWithdrawal(String),
    EphemeralKeyCannotWithdraw(String),
    ColumnMismatch,
    OtsVaultAlreadySpent(String),
    OtsVaultReuseInOutputs(String),
    TimelockedLegRequiresStandardProfile {
        profile: PqsbVaultProfile,
    },
    PqAttestationRequired,
    GlobalConservationMismatch {
        property_id: u32,
        expected: u128,
        actual: u128,
    },
    ArithmeticOverflow,
}

impl core::fmt::Display for RolloverError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for RolloverError {}

impl From<PqsbScriptError> for RolloverError {
    fn from(value: PqsbScriptError) -> Self {
        Self::Script(value)
    }
}
impl From<BitcoinTwoOfTwoError> for RolloverError {
    fn from(value: BitcoinTwoOfTwoError) -> Self {
        Self::P2wshVerify(value)
    }
}
impl From<BitcoinP2trError> for RolloverError {
    fn from(value: BitcoinP2trError) -> Self {
        Self::P2trVerify(value)
    }
}
impl From<BitcoinInputError> for RolloverError {
    fn from(value: BitcoinInputError) -> Self {
        Self::StandardInputVerify(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustodyMode {
    EcdsaLegacy,
    PqsbLegacy,
    PqsbSegWitTags,
}

impl CustodyMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EcdsaLegacy => "ecdsa",
            Self::PqsbLegacy => "pqsb-legacy",
            Self::PqsbSegWitTags => "pqsb-segwit-tags",
        }
    }

    pub const fn pqsb_profile(self) -> Option<PqsbVaultProfile> {
        match self {
            Self::EcdsaLegacy => None,
            Self::PqsbLegacy => Some(PqsbVaultProfile::LegacyBareV1),
            Self::PqsbSegWitTags => Some(PqsbVaultProfile::SegWitP2wshTagsV1),
        }
    }
}

/// Fail-closed guardrail rejecting bare Legacy PQSB on any timelocked settlement, or challenge-window leg (prevents non-standard miner lag asymmetry).
pub fn validate_unwind_destination_profile(
    profile: PqsbVaultProfile,
    timelocked_unwind: bool,
) -> Result<(), RolloverError> {
    validate_pqsb_unwind_destination(profile, timelocked_unwind).map_err(|err| match err {
        PqsbScriptError::TimelockedLegRequiresStandardProfile { profile } => {
            RolloverError::TimelockedLegRequiresStandardProfile { profile }
        }
        other => RolloverError::Script(other),
    })
}

/// Decoded minimal positional `Commit` (Type 4) payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitPayload {
    pub property_id: u32,
    pub amount_atoms: u128,
    pub explicit_channel: Option<String>,
    pub explicit_ref_vout: Option<u32>,
    pub pay_enabled: bool,
}

/// Decoded minimal positional `Withdraw` (Type 21) payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithdrawPayload {
    pub withdraw_all: bool,
    pub property_id: u32,
    pub amount_atoms: u128,
    pub column: ChannelSide,
    pub explicit_channel: Option<String>,
    pub explicit_ref_vout: Option<u32>,
}

/// One property's netted balance shift in a bilateral `Channel Rollover` (Type 37).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RolloverDelta {
    pub property_id: u32,
    pub delta_a_atoms: i128,
    pub delta_b_atoms: i128,
    pub fee_sink_atoms: u128,
}

/// Decoded minimal bilateral `Channel Rollover` (Type 37) payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelRolloverPayload {
    pub rollover_seq: u64,
    pub deltas: Vec<RolloverDelta>,
    pub pq_attestation_hook: Option<PqAttestationHook>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PqsbProtocolPayload {
    Commit(CommitPayload),
    Withdraw(WithdrawPayload),
    ChannelRollover(ChannelRolloverPayload),
}

// ---------------------------------------------------------------------------
// Minimal ASCII Base-36 Wire Codecs
// ---------------------------------------------------------------------------

fn encode_u128_base36(mut value: u128) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_owned();
    }
    let mut buf = Vec::new();
    while value > 0 {
        buf.push(DIGITS[(value % 36) as usize] as char);
        value /= 36;
    }
    buf.into_iter().rev().collect()
}

fn encode_i128_base36(value: i128) -> String {
    if value < 0 {
        format!("-{}", encode_u128_base36(value.unsigned_abs()))
    } else {
        encode_u128_base36(value as u128)
    }
}

fn decode_u128_base36(raw: &str) -> Result<u128, RolloverError> {
    if raw.is_empty() {
        return Ok(0);
    }
    let mut acc = 0u128;
    for b in raw.bytes() {
        let d = match b {
            b'0'..=b'9' => u128::from(b - b'0'),
            b'a'..=b'z' => u128::from(b - b'a' + 10),
            b'A'..=b'Z' => u128::from(b - b'A' + 10),
            _ => {
                return Err(RolloverError::MalformedPayload(format!(
                    "bad base36: {raw}"
                )))
            }
        };
        acc = acc
            .checked_mul(36)
            .and_then(|v| v.checked_add(d))
            .ok_or(RolloverError::ArithmeticOverflow)?;
    }
    Ok(acc)
}

fn decode_i128_base36(raw: &str) -> Result<i128, RolloverError> {
    if raw.is_empty() {
        return Ok(0);
    }
    if let Some(rest) = raw.strip_prefix('-') {
        let mag = decode_u128_base36(rest)?;
        let signed = i128::try_from(mag).map_err(|_| RolloverError::ArithmeticOverflow)?;
        signed
            .checked_neg()
            .ok_or(RolloverError::ArithmeticOverflow)
    } else {
        let mag = decode_u128_base36(raw)?;
        i128::try_from(mag).map_err(|_| RolloverError::ArithmeticOverflow)
    }
}

/// Encodes a minimal positional `Commit` OP_RETURN payload (zero addresses).
pub fn encode_positional_commit(property_id: u32, amount_atoms: u128, pay_enabled: bool) -> String {
    format!(
        "tl4{},{},,{},,0",
        encode_u128_base36(u128::from(property_id)),
        encode_u128_base36(amount_atoms),
        if pay_enabled { "1" } else { "0" }
    )
}

/// Encodes a `Commit` OP_RETURN payload with an explicit `ref:<vout>` (used to test P2A collision refusal).
pub fn encode_ref_commit(property_id: u32, amount_atoms: u128, ref_vout: u32) -> String {
    format!(
        "tl4{},{},ref:{},0,,0",
        encode_u128_base36(u128::from(property_id)),
        encode_u128_base36(amount_atoms),
        ref_vout
    )
}

/// Encodes a minimal positional `Withdraw` OP_RETURN payload (zero vault/channel addresses).
pub fn encode_positional_withdrawal(
    withdraw_all: bool,
    property_id: u32,
    amount_atoms: u128,
    column: ChannelSide,
) -> String {
    format!(
        "tll{},{},{},{}",
        if withdraw_all { "1" } else { "0" },
        encode_u128_base36(u128::from(property_id)),
        encode_u128_base36(amount_atoms),
        match column {
            ChannelSide::A => "0",
            ChannelSide::B => "1",
        }
    )
}

/// Encodes a minimal bilateral `Channel Rollover` (Type 37) OP_RETURN payload:
/// `"tl~11,<seq36>,<deltas>[,<pqHook>]"`
pub fn encode_channel_rollover(payload: &ChannelRolloverPayload) -> Result<String, RolloverError> {
    if payload.rollover_seq == 0 {
        return Err(RolloverError::NonMonotonicRolloverSeq {
            expected: 1,
            got: 0,
        });
    }
    let mut encoded_deltas = Vec::with_capacity(payload.deltas.len());
    for d in &payload.deltas {
        let p = encode_u128_base36(u128::from(d.property_id));
        let da = encode_i128_base36(d.delta_a_atoms);
        let db = encode_i128_base36(d.delta_b_atoms);
        if d.fee_sink_atoms == 0 && d.delta_b_atoms == d.delta_a_atoms.saturating_neg() {
            encoded_deltas.push(format!("{p}:{da}"));
        } else if d.fee_sink_atoms == 0 {
            encoded_deltas.push(format!("{p}:{da}:{db}"));
        } else {
            let fee = encode_u128_base36(d.fee_sink_atoms);
            encoded_deltas.push(format!("{p}:{da}:{db}:{fee}"));
        }
    }
    let seq = encode_u128_base36(u128::from(payload.rollover_seq));
    let deltas_str = encoded_deltas.join(";");
    Ok(match &payload.pq_attestation_hook {
        Some(hook) => format!(
            "{CHANNEL_ROLLOVER_PREFIX}{seq},{deltas_str},{}",
            hook.encode()
        ),
        None => format!("{CHANNEL_ROLLOVER_PREFIX}{seq},{deltas_str}"),
    })
}

pub fn parse_tradelayer_carrier(data: &[u8]) -> Result<PqsbProtocolPayload, RolloverError> {
    let text = core::str::from_utf8(data)
        .map_err(|_| RolloverError::InvalidCarrier("non-UTF8 OP_RETURN payload"))?;
    if !text.is_ascii() {
        return Err(RolloverError::InvalidCarrier("non-ASCII OP_RETURN payload"));
    }
    if let Some(body) = text.strip_prefix(CHANNEL_ROLLOVER_PREFIX) {
        return Ok(PqsbProtocolPayload::ChannelRollover(
            decode_channel_rollover_body(body)?,
        ));
    }
    let rest = text
        .strip_prefix("tl")
        .ok_or(RolloverError::InvalidCarrier("missing tl marker"))?;
    let mut chars = rest.chars();
    let type_char = chars
        .next()
        .ok_or(RolloverError::InvalidCarrier("missing tx type char"))?;
    let body = chars.as_str();
    match type_char {
        '4' => Ok(PqsbProtocolPayload::Commit(decode_commit_body(body)?)),
        'l' | 'L' => Ok(PqsbProtocolPayload::Withdraw(decode_withdraw_body(body)?)),
        _ => Err(RolloverError::InvalidCarrier(
            "unsupported tx type for PQSB channel rollover engine",
        )),
    }
}

fn decode_commit_body(body: &str) -> Result<CommitPayload, RolloverError> {
    let parts: Vec<&str> = body.split(',').collect();
    if parts.len() < 2 {
        return Err(RolloverError::MalformedPayload(
            "commit requires property,amount".into(),
        ));
    }
    let property_id = u32::try_from(decode_u128_base36(parts[0])?)
        .map_err(|_| RolloverError::MalformedPayload("property_id overflow".into()))?;
    let amount_atoms = decode_u128_base36(parts[1])?;
    let chan_field = parts.get(2).copied().unwrap_or("");
    let (explicit_channel, explicit_ref_vout) =
        if let Some(ref_str) = chan_field.strip_prefix("ref:") {
            let vout = ref_str
                .parse::<u32>()
                .map_err(|_| RolloverError::MalformedPayload(format!("invalid ref:{ref_str}")))?;
            (None, Some(vout))
        } else if !chan_field.is_empty() {
            (Some(chan_field.to_owned()), None)
        } else {
            (None, None)
        };
    let pay_enabled = parts.get(3).copied() == Some("1");
    Ok(CommitPayload {
        property_id,
        amount_atoms,
        explicit_channel,
        explicit_ref_vout,
        pay_enabled,
    })
}

fn decode_withdraw_body(body: &str) -> Result<WithdrawPayload, RolloverError> {
    let parts: Vec<&str> = body.split(',').collect();
    if parts.len() < 4 {
        return Err(RolloverError::MalformedPayload(
            "withdraw requires withdrawAll,propertyId,amount,column".into(),
        ));
    }
    let withdraw_all = parts[0] == "1";
    let property_id = u32::try_from(decode_u128_base36(parts[1])?)
        .map_err(|_| RolloverError::MalformedPayload("property_id overflow".into()))?;
    let amount_atoms = decode_u128_base36(parts[2])?;
    let column = match parts[3] {
        "0" => ChannelSide::A,
        "1" => ChannelSide::B,
        other => {
            return Err(RolloverError::MalformedPayload(format!(
                "invalid withdraw column bit: {other}"
            )))
        }
    };
    let chan_field = parts.get(4).copied().unwrap_or("");
    let (explicit_channel, explicit_ref_vout) =
        if let Some(ref_str) = chan_field.strip_prefix("ref:") {
            let vout = ref_str
                .parse::<u32>()
                .map_err(|_| RolloverError::MalformedPayload(format!("invalid ref:{ref_str}")))?;
            (None, Some(vout))
        } else if !chan_field.is_empty() {
            (Some(chan_field.to_owned()), None)
        } else {
            (None, None)
        };
    Ok(WithdrawPayload {
        withdraw_all,
        property_id,
        amount_atoms,
        column,
        explicit_channel,
        explicit_ref_vout,
    })
}

fn decode_channel_rollover_body(body: &str) -> Result<ChannelRolloverPayload, RolloverError> {
    let parts: Vec<&str> = body.split(',').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return Err(RolloverError::MalformedPayload(
            "rollover requires <seq36>,<deltas>[,<pqHook>]".into(),
        ));
    }
    let rollover_seq = u64::try_from(decode_u128_base36(parts[0])?)
        .map_err(|_| RolloverError::MalformedPayload("rollover_seq overflow".into()))?;
    let mut deltas = Vec::new();
    if !parts[1].is_empty() {
        for entry in parts[1].split(';') {
            let segs: Vec<&str> = entry.split(':').collect();
            if !(2..=4).contains(&segs.len()) {
                return Err(RolloverError::MalformedPayload(format!(
                    "malformed delta entry: {entry}"
                )));
            }
            let property_id = u32::try_from(decode_u128_base36(segs[0])?)
                .map_err(|_| RolloverError::MalformedPayload("property_id overflow".into()))?;
            let delta_a_atoms = decode_i128_base36(segs[1])?;
            let delta_b_atoms = if segs.len() >= 3 {
                decode_i128_base36(segs[2])?
            } else {
                delta_a_atoms
                    .checked_neg()
                    .ok_or(RolloverError::ArithmeticOverflow)?
            };
            let fee_sink_atoms = if segs.len() == 4 {
                let raw = decode_i128_base36(segs[3])?;
                if raw < 0 {
                    return Err(RolloverError::MalformedPayload(
                        "negative fee_sink_atoms".into(),
                    ));
                }
                raw as u128
            } else {
                0
            };
            deltas.push(RolloverDelta {
                property_id,
                delta_a_atoms,
                delta_b_atoms,
                fee_sink_atoms,
            });
        }
    }
    let pq_attestation_hook = if let Some(raw_hook) = parts.get(2) {
        PqAttestationHook::parse(raw_hook)?
    } else {
        None
    };
    Ok(ChannelRolloverPayload {
        rollover_seq,
        deltas,
        pq_attestation_hook,
    })
}

// ---------------------------------------------------------------------------
// Consensus State: PqsbChannelBook
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PqsbChannelRecord {
    pub channel: AccountId,
    pub custody_mode: CustodyMode,
    pub participant_a: Option<AccountId>,
    pub participant_b: Option<AccountId>,
    /// Rotating L1 custody authority per column (`V_2` on PQSB Commit; fallback to `participant` on ECDSA).
    pub withdraw_authority_a: Option<AccountId>,
    pub withdraw_authority_b: Option<AccountId>,
    pub balances_a: BTreeMap<PropertyId, u128>,
    pub balances_b: BTreeMap<PropertyId, u128>,
    pub active_funding_outpoints: BTreeSet<ParentOutpoint>,
    pub rollover_seq: u64,
    pub retired: bool,
    pub retired_at_height: Option<u64>,
    pub retired_by_txid: Option<[u8; 32]>,
    pub rolled_from: Option<AccountId>,
    pub rolled_to: Option<AccountId>,
    pub pq_attestation_hook: Option<PqAttestationHook>,
    pub pending_cold_exit: bool,
    pub last_updated_height: u64,
}

impl PqsbChannelRecord {
    pub fn participant(&self, side: ChannelSide) -> Option<&AccountId> {
        match side {
            ChannelSide::A => self.participant_a.as_ref(),
            ChannelSide::B => self.participant_b.as_ref(),
        }
    }

    pub fn withdraw_authority(&self, side: ChannelSide) -> Option<&AccountId> {
        match side {
            ChannelSide::A => self
                .withdraw_authority_a
                .as_ref()
                .or(self.participant_a.as_ref()),
            ChannelSide::B => self
                .withdraw_authority_b
                .as_ref()
                .or(self.participant_b.as_ref()),
        }
    }

    pub fn balances(&self, side: ChannelSide) -> &BTreeMap<PropertyId, u128> {
        match side {
            ChannelSide::A => &self.balances_a,
            ChannelSide::B => &self.balances_b,
        }
    }

    pub fn balances_mut(&mut self, side: ChannelSide) -> &mut BTreeMap<PropertyId, u128> {
        match side {
            ChannelSide::A => &mut self.balances_a,
            ChannelSide::B => &mut self.balances_b,
        }
    }

    pub fn balance_atoms(&self, side: ChannelSide, prop: PropertyId) -> u128 {
        self.balances(side).get(&prop).copied().unwrap_or(0)
    }

    fn set_balance(&mut self, side: ChannelSide, prop: PropertyId, atoms: u128) {
        if atoms == 0 {
            self.balances_mut(side).remove(&prop);
        } else {
            self.balances_mut(side).insert(prop, atoms);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPqsbWithdrawal {
    pub txid_display: [u8; 32],
    pub channel: AccountId,
    pub side: ChannelSide,
    pub authority: AccountId,
    pub credit_target: AccountId,
    pub amounts: BTreeMap<PropertyId, u128>,
    pub initiated_height: u64,
    pub unlock_height: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledWithdrawal {
    pub txid_display: [u8; 32],
    pub channel: AccountId,
    pub credit_target: AccountId,
    pub amounts: BTreeMap<PropertyId, u128>,
    pub settled_height: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffChainChannelTrade {
    pub channel: AccountId,
    pub property_id: PropertyId,
    pub delta_a_atoms: i128,
    pub trade_nonce: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppliedPqsbTx {
    Commit {
        txid_display: [u8; 32],
        sender: AccountId,
        channel: AccountId,
        side: ChannelSide,
        withdraw_authority: AccountId,
        property_id: PropertyId,
        amount_atoms: u128,
    },
    ChannelRollover {
        txid_display: [u8; 32],
        from_channel: AccountId,
        to_channel: AccountId,
        rollover_seq: u64,
        withdraw_authority_a: Option<AccountId>,
        withdraw_authority_b: Option<AccountId>,
        pq_attestation_hook: Option<PqAttestationHook>,
    },
    WithdrawQueued {
        txid_display: [u8; 32],
        channel: AccountId,
        side: ChannelSide,
        authority: AccountId,
        credit_target: AccountId,
        unlock_height: u64,
        amounts: BTreeMap<PropertyId, u128>,
    },
}

/// Deterministic, atomic, conservation-verified consensus book for PQSB-Legacy
/// custody transitions (`Commit`, `Withdraw`) and bilateral secp256k1 2-of-2
/// P2WSH `Channel Rollover` (`C_1 -> C_2 -> ... -> C_n`).
#[derive(Debug, Clone, Default)]
pub struct PqsbChannelBook {
    pub require_pq_attestation: bool,
    available: BTreeMap<(AccountId, PropertyId), u128>,
    channels: BTreeMap<AccountId, PqsbChannelRecord>,
    pending_withdrawals: BTreeMap<[u8; 32], PendingPqsbWithdrawal>,
    fee_sinks: BTreeMap<PropertyId, u128>,
    total_supply: BTreeMap<PropertyId, u128>,
    spent_pqsb_vaults: BTreeSet<String>,
    processed_txids: BTreeSet<[u8; 32]>,
}

impl PqsbChannelBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn credit_available(
        &mut self,
        account: AccountId,
        property_id: PropertyId,
        atoms: u128,
    ) -> Result<(), RolloverError> {
        if atoms == 0 {
            return Err(RolloverError::ZeroAmount);
        }
        let next_avail = self
            .available_atoms(&account, property_id)
            .checked_add(atoms)
            .ok_or(RolloverError::ArithmeticOverflow)?;
        let next_supply = self
            .total_supply
            .get(&property_id)
            .copied()
            .unwrap_or(0)
            .checked_add(atoms)
            .ok_or(RolloverError::ArithmeticOverflow)?;
        self.available.insert((account, property_id), next_avail);
        self.total_supply.insert(property_id, next_supply);
        self.verify_conservation()
    }

    /// Full redemption of a single-deposit test receipt. Only the receipt
    /// state machine can call this, on its own isolated accounting book.
    pub(crate) fn redeem_full_receipt(
        &mut self,
        holder: &AccountId,
        property: PropertyId,
        atoms: u128,
    ) -> Result<(), RolloverError> {
        if atoms == 0
            || self.available_atoms(holder, property) != atoms
            || self.total_supply.get(&property) != Some(&atoms)
        {
            return Err(RolloverError::UnauthorizedWithdrawal(
                holder.as_str().to_owned(),
            ));
        }
        let mut staged = self.clone();
        staged.available.remove(&(holder.clone(), property));
        staged.total_supply.remove(&property);
        staged.verify_conservation()?;
        *self = staged;
        Ok(())
    }

    /// Multi-holder available balance transfer (`from -> to`) preserving total supply.
    pub(crate) fn transfer_available(
        &mut self,
        from: &AccountId,
        to: &AccountId,
        property: PropertyId,
        atoms: u128,
    ) -> Result<(), RolloverError> {
        if atoms == 0 {
            return Err(RolloverError::ZeroAmount);
        }
        if from == to {
            return Err(RolloverError::DestinationEqualsSource(
                from.as_str().to_owned(),
            ));
        }
        let sender_bal = self.available_atoms(from, property);
        if sender_bal < atoms {
            return Err(RolloverError::InsufficientBalance {
                account: from.as_str().to_owned(),
                property_id: property.get(),
                available: sender_bal,
                requested: atoms,
            });
        }
        let recv_next = self
            .available_atoms(to, property)
            .checked_add(atoms)
            .ok_or(RolloverError::ArithmeticOverflow)?;
        let mut staged = self.clone();
        let sender_next = sender_bal - atoms;
        if sender_next == 0 {
            staged.available.remove(&(from.clone(), property));
        } else {
            staged
                .available
                .insert((from.clone(), property), sender_next);
        }
        staged.available.insert((to.clone(), property), recv_next);
        staged.verify_conservation()?;
        *self = staged;
        Ok(())
    }

    /// Partial or full redemption of available receipt atoms in a multi-holder book.
    /// Removes the holder's row only when their remaining balance reaches zero and
    /// removes the property's supply row only when global supply reaches zero.
    pub(crate) fn redeem_receipt_atoms(
        &mut self,
        holder: &AccountId,
        property: PropertyId,
        atoms: u128,
    ) -> Result<(), RolloverError> {
        if atoms == 0 {
            return Err(RolloverError::ZeroAmount);
        }
        let holder_bal = self.available_atoms(holder, property);
        if holder_bal < atoms {
            return Err(RolloverError::InsufficientBalance {
                account: holder.as_str().to_owned(),
                property_id: property.get(),
                available: holder_bal,
                requested: atoms,
            });
        }
        let supply = self.total_supply.get(&property).copied().unwrap_or(0);
        if supply < atoms {
            return Err(RolloverError::GlobalConservationMismatch {
                property_id: property.get(),
                expected: supply,
                actual: atoms,
            });
        }
        let mut staged = self.clone();
        let holder_next = holder_bal - atoms;
        if holder_next == 0 {
            staged.available.remove(&(holder.clone(), property));
        } else {
            staged
                .available
                .insert((holder.clone(), property), holder_next);
        }
        let supply_next = supply - atoms;
        if supply_next == 0 {
            staged.total_supply.remove(&property);
        } else {
            staged.total_supply.insert(property, supply_next);
        }
        staged.verify_conservation()?;
        *self = staged;
        Ok(())
    }

    /// Moves available atoms from `from` into the property's fee sink, preserving supply.
    pub(crate) fn allocate_fee_sink(
        &mut self,
        from: &AccountId,
        property: PropertyId,
        atoms: u128,
    ) -> Result<(), RolloverError> {
        if atoms == 0 {
            return Err(RolloverError::ZeroAmount);
        }
        let sender_bal = self.available_atoms(from, property);
        if sender_bal < atoms {
            return Err(RolloverError::InsufficientBalance {
                account: from.as_str().to_owned(),
                property_id: property.get(),
                available: sender_bal,
                requested: atoms,
            });
        }
        let sink_next = self
            .fee_sink_atoms(property)
            .checked_add(atoms)
            .ok_or(RolloverError::ArithmeticOverflow)?;
        let mut staged = self.clone();
        let sender_next = sender_bal - atoms;
        if sender_next == 0 {
            staged.available.remove(&(from.clone(), property));
        } else {
            staged
                .available
                .insert((from.clone(), property), sender_next);
        }
        staged.fee_sinks.insert(property, sink_next);
        staged.verify_conservation()?;
        *self = staged;
        Ok(())
    }

    pub fn available_atoms(&self, account: &AccountId, property_id: PropertyId) -> u128 {
        self.available
            .get(&(account.clone(), property_id))
            .copied()
            .unwrap_or(0)
    }

    pub fn channel(&self, channel: &AccountId) -> Option<&PqsbChannelRecord> {
        self.channels.get(channel)
    }

    pub fn fee_sink_atoms(&self, property_id: PropertyId) -> u128 {
        self.fee_sinks.get(&property_id).copied().unwrap_or(0)
    }

    pub fn is_pqsb_vault_spent(&self, vault_id: &str) -> bool {
        self.spent_pqsb_vaults.contains(vault_id)
    }

    /// Fail-closed guardrail enforcing that any timelocked settlement,
    /// or challenge-window destination uses a mempool-standard PQSB profile (`SegWitP2wshTagsV1`).
    pub fn validate_unwind_destination(
        &self,
        profile: PqsbVaultProfile,
        timelocked_unwind: bool,
    ) -> Result<(), RolloverError> {
        validate_unwind_destination_profile(profile, timelocked_unwind)
    }

    pub fn available_balances(&self) -> &BTreeMap<(AccountId, PropertyId), u128> {
        &self.available
    }

    pub fn channels(&self) -> &BTreeMap<AccountId, PqsbChannelRecord> {
        &self.channels
    }

    pub fn pending_withdrawals(&self) -> &BTreeMap<[u8; 32], PendingPqsbWithdrawal> {
        &self.pending_withdrawals
    }

    pub fn fee_sinks(&self) -> &BTreeMap<PropertyId, u128> {
        &self.fee_sinks
    }

    pub fn total_supply(&self) -> &BTreeMap<PropertyId, u128> {
        &self.total_supply
    }

    pub fn spent_pqsb_vaults(&self) -> &BTreeSet<String> {
        &self.spent_pqsb_vaults
    }

    pub fn find_active_channel_by_withdraw_authority(
        &self,
        authority: &AccountId,
    ) -> Option<(&AccountId, &PqsbChannelRecord, ChannelSide)> {
        for (id, rec) in &self.channels {
            if rec.retired {
                continue;
            }
            if rec.withdraw_authority(ChannelSide::A) == Some(authority) {
                return Some((id, rec, ChannelSide::A));
            }
            if rec.withdraw_authority(ChannelSide::B) == Some(authority) {
                return Some((id, rec, ChannelSide::B));
            }
        }
        None
    }

    /// Deterministic TradeLayer column rule matching `assignColumnBasedOnLastCharacter`.
    pub fn assign_column_by_last_char(address: &str) -> ChannelSide {
        let Some(last) = address.chars().last() else {
            return ChannelSide::A;
        };
        let upper = last.to_ascii_uppercase();
        if matches!(
            upper,
            'A' | 'C'
                | 'E'
                | 'G'
                | 'I'
                | 'K'
                | 'M'
                | 'O'
                | 'Q'
                | 'S'
                | 'U'
                | 'W'
                | 'Y'
                | '1'
                | '3'
                | '5'
                | '7'
                | '9'
        ) {
            ChannelSide::A
        } else {
            ChannelSide::B
        }
    }

    pub fn predict_column(
        &self,
        channel_id: &AccountId,
        new_commit_addr: &AccountId,
    ) -> ChannelSide {
        if let Some(rec) = self.channels.get(channel_id) {
            if rec.participant_a.as_ref() == Some(new_commit_addr)
                || rec.withdraw_authority_a.as_ref() == Some(new_commit_addr)
            {
                return ChannelSide::A;
            }
            if rec.participant_b.as_ref() == Some(new_commit_addr)
                || rec.withdraw_authority_b.as_ref() == Some(new_commit_addr)
            {
                return ChannelSide::B;
            }
            let pref = Self::assign_column_by_last_char(new_commit_addr.as_str());
            if rec.participant(pref).is_none() {
                return pref;
            }
            return match pref {
                ChannelSide::A => ChannelSide::B,
                ChannelSide::B => ChannelSide::A,
            };
        }
        Self::assign_column_by_last_char(new_commit_addr.as_str())
    }

    /// Rejects stale off-chain trades referencing any retired channel `C_i`.
    pub fn validate_channel_trade(
        &self,
        trade: &OffChainChannelTrade,
    ) -> Result<(), RolloverError> {
        let rec = self
            .channels
            .get(&trade.channel)
            .ok_or_else(|| RolloverError::ChannelNotFound(trade.channel.as_str().to_owned()))?;
        if rec.retired {
            return Err(RolloverError::ChannelRetired(
                trade.channel.as_str().to_owned(),
            ));
        }
        if rec.pending_cold_exit {
            return Err(RolloverError::ChannelHasPendingColdExit(
                trade.channel.as_str().to_owned(),
            ));
        }
        let a = i128::try_from(rec.balance_atoms(ChannelSide::A, trade.property_id))
            .map_err(|_| RolloverError::ArithmeticOverflow)?;
        let b = i128::try_from(rec.balance_atoms(ChannelSide::B, trade.property_id))
            .map_err(|_| RolloverError::ArithmeticOverflow)?;
        if a + trade.delta_a_atoms < 0 || b - trade.delta_a_atoms < 0 {
            return Err(RolloverError::ColumnUnderflow {
                property_id: trade.property_id.get(),
            });
        }
        Ok(())
    }

    /// Applies one raw Bitcoin transaction against its `vin[0]` parent output
    /// (and, for 2-of-2 P2WSH rollovers, the parent funding transaction bytes
    /// for full BIP-143 ECDSA verification). Uses clone-validate-commit atomicity.
    pub fn apply_raw_bitcoin_tx(
        &mut self,
        network: AdmissionNetwork,
        block_height: u64,
        raw_tx: &[u8],
        parent_vin0: &ParentOutput,
        raw_parent_tx_for_p2wsh: Option<&[u8]>,
    ) -> Result<AppliedPqsbTx, RolloverError> {
        let io = extract_positional_io(network, raw_tx, parent_vin0)?;
        if self.processed_txids.contains(&io.txid_display) {
            return Err(RolloverError::MalformedPayload(format!(
                "duplicate txid {}",
                hex_lower(&io.txid_display)
            )));
        }
        if io.op_returns.len() != 1 {
            return Err(RolloverError::InvalidCarrier(
                "transaction must carry exactly one TradeLayer OP_RETURN",
            ));
        }
        let payload = parse_tradelayer_carrier(&io.op_returns[0].1)?;

        // Cryptographically authenticate vin[0] against its prevout scriptPubKey.
        match io.sender_kind {
            OutputScriptKind::PqsbLegacyBare => {
                if self.spent_pqsb_vaults.contains(&io.sender_identifier) {
                    return Err(RolloverError::OtsVaultAlreadySpent(
                        io.sender_identifier.clone(),
                    ));
                }
                let _ = verify_bare_pqsb_legacy_cosig(raw_tx, 0, &parent_vin0.script_pubkey)?;
            }
            OutputScriptKind::P2wsh => {
                let funding_bytes = raw_parent_tx_for_p2wsh
                    .ok_or(RolloverError::InvalidCarrier(
                    "2-of-2 P2WSH rollover requires raw parent funding tx for ECDSA verification",
                ))?;
                let _ = verify_bitcoin_native_two_of_two_input(
                    BITCOIN_TWO_OF_TWO_FLAGS,
                    funding_bytes,
                    io.vin0_outpoint.vout,
                    raw_tx,
                    0,
                )?;
            }
            OutputScriptKind::P2tr => {
                let _ = verify_bitcoin_native_p2tr_input(
                    raw_tx,
                    0,
                    core::slice::from_ref(parent_vin0),
                )?;
            }
            OutputScriptKind::P2pkh | OutputScriptKind::P2wpkh => {
                let _ = check_bitcoin_input_against_claimed_parent_output(
                    BITCOIN_STANDARD_INPUT_FLAGS,
                    raw_tx,
                    0,
                    parent_vin0.amount_satoshis,
                    &parent_vin0.script_pubkey,
                )?;
            }
            OutputScriptKind::P2sh => {
                return Err(RolloverError::Script(
                    PqsbScriptError::UnsupportedSenderScript,
                ));
            }
        }

        let mut staged = self.clone();
        let outcome = match payload {
            PqsbProtocolPayload::Commit(p) => staged.apply_commit(&io, p, block_height)?,
            PqsbProtocolPayload::ChannelRollover(p) => {
                staged.apply_rollover(&io, p, block_height)?
            }
            PqsbProtocolPayload::Withdraw(p) => staged.apply_withdraw(&io, p, block_height)?,
        };
        staged.processed_txids.insert(io.txid_display);
        if io.sender_kind == OutputScriptKind::PqsbLegacyBare {
            staged.spent_pqsb_vaults.insert(io.sender_identifier);
        }
        staged.verify_conservation()?;
        *self = staged;
        Ok(outcome)
    }

    fn apply_commit(
        &mut self,
        io: &PositionalTxIo,
        p: CommitPayload,
        block_height: u64,
    ) -> Result<AppliedPqsbTx, RolloverError> {
        let prop = PropertyId::try_from(p.property_id)
            .map_err(|_| RolloverError::InvalidPropertyId(p.property_id))?;
        if p.amount_atoms == 0 {
            return Err(RolloverError::ZeroAmount);
        }
        let sender = AccountId::try_from(io.sender_identifier.as_str())
            .map_err(|_| RolloverError::InvalidAccount(io.sender_identifier.clone()))?;

        // Resolve target channel output (C_1) skipping OP_RETURN and P2A.
        let channel_out: &PositionalOutput = if let Some(ref_vout) = p.explicit_ref_vout {
            if io.p2a_vouts.contains(&ref_vout) || io.op_returns.iter().any(|(v, _)| *v == ref_vout)
            {
                return Err(RolloverError::ExplicitRefTargetsIgnoredOutput { raw_vout: ref_vout });
            }
            io.spendable_outputs
                .iter()
                .find(|o| o.raw_vout == ref_vout)
                .ok_or(RolloverError::MissingPositionalOutput(
                    "ref:N channel output",
                ))?
        } else if let Some(ref explicit) = p.explicit_channel {
            io.spendable_outputs
                .iter()
                .find(|o| o.identifier == *explicit)
                .or_else(|| io.spendable_outputs.first())
                .ok_or(RolloverError::MissingPositionalOutput(
                    "vout[0] channel output",
                ))?
        } else {
            io.spendable_outputs
                .first()
                .ok_or(RolloverError::MissingPositionalOutput(
                    "vout[0] channel output",
                ))?
        };
        let channel_str = p
            .explicit_channel
            .as_deref()
            .unwrap_or(channel_out.identifier.as_str());
        let channel_id = AccountId::try_from(channel_str)
            .map_err(|_| RolloverError::InvalidAccount(channel_str.to_owned()))?;

        if let Some(existing) = self.channels.get(&channel_id) {
            if existing.retired {
                return Err(RolloverError::ChannelRetired(
                    channel_id.as_str().to_owned(),
                ));
            }
            if existing.pending_cold_exit {
                return Err(RolloverError::ChannelHasPendingColdExit(
                    channel_id.as_str().to_owned(),
                ));
            }
        }

        // Implicit custody authority rotation: if spendable_outputs[1] (vout[1], skipping OP_RETURN/P2A)
        // is a bare PQSB-Legacy script, bind V_2 as column.withdrawAuthority; else fallback to sender.
        let withdraw_authority = match io.spendable_outputs.get(1) {
            Some(out1) if out1.kind == OutputScriptKind::PqsbLegacyBare => {
                if out1.identifier == io.sender_identifier {
                    return Err(RolloverError::OtsVaultReuseInOutputs(
                        out1.identifier.clone(),
                    ));
                }
                if self.spent_pqsb_vaults.contains(&out1.identifier) {
                    return Err(RolloverError::OtsVaultAlreadySpent(out1.identifier.clone()));
                }
                AccountId::try_from(out1.identifier.as_str())
                    .map_err(|_| RolloverError::InvalidAccount(out1.identifier.clone()))?
            }
            _ => sender.clone(),
        };

        // Debit Available balance
        let avail = self.available_atoms(&sender, prop);
        if avail < p.amount_atoms {
            return Err(RolloverError::InsufficientBalance {
                account: sender.as_str().to_owned(),
                property_id: prop.get(),
                available: avail,
                requested: p.amount_atoms,
            });
        }
        let after_avail = avail - p.amount_atoms;
        if after_avail == 0 {
            self.available.remove(&(sender.clone(), prop));
        } else {
            self.available.insert((sender.clone(), prop), after_avail);
        }

        let side = self.predict_column(&channel_id, &sender);
        let is_pqsb = io.sender_kind == OutputScriptKind::PqsbLegacyBare
            || PqsbVaultId::is_valid_str(withdraw_authority.as_str());
        let funding_op = ParentOutpoint {
            txid_raw: io.txid_raw,
            vout: channel_out.raw_vout,
        };

        let rec = self
            .channels
            .entry(channel_id.clone())
            .or_insert_with(|| PqsbChannelRecord {
                channel: channel_id.clone(),
                custody_mode: if is_pqsb {
                    CustodyMode::PqsbLegacy
                } else {
                    CustodyMode::EcdsaLegacy
                },
                participant_a: None,
                participant_b: None,
                withdraw_authority_a: None,
                withdraw_authority_b: None,
                balances_a: BTreeMap::new(),
                balances_b: BTreeMap::new(),
                active_funding_outpoints: BTreeSet::new(),
                rollover_seq: 0,
                retired: false,
                retired_at_height: None,
                retired_by_txid: None,
                rolled_from: None,
                rolled_to: None,
                pq_attestation_hook: None,
                pending_cold_exit: false,
                last_updated_height: block_height,
            });

        if is_pqsb {
            rec.custody_mode = CustodyMode::PqsbLegacy;
        }
        match side {
            ChannelSide::A => {
                rec.participant_a = Some(sender.clone());
                rec.withdraw_authority_a = Some(withdraw_authority.clone());
            }
            ChannelSide::B => {
                rec.participant_b = Some(sender.clone());
                rec.withdraw_authority_b = Some(withdraw_authority.clone());
            }
        }
        let next_col = rec
            .balance_atoms(side, prop)
            .checked_add(p.amount_atoms)
            .ok_or(RolloverError::ArithmeticOverflow)?;
        rec.set_balance(side, prop, next_col);
        rec.active_funding_outpoints.insert(funding_op);
        rec.last_updated_height = block_height;

        Ok(AppliedPqsbTx::Commit {
            txid_display: io.txid_display,
            sender,
            channel: channel_id,
            side,
            withdraw_authority,
            property_id: prop,
            amount_atoms: p.amount_atoms,
        })
    }

    fn apply_rollover(
        &mut self,
        io: &PositionalTxIo,
        p: ChannelRolloverPayload,
        block_height: u64,
    ) -> Result<AppliedPqsbTx, RolloverError> {
        if io.sender_kind != OutputScriptKind::P2wsh && io.sender_kind != OutputScriptKind::P2tr {
            return Err(RolloverError::InvalidCarrier(
                "Channel Rollover vin[0] must spend a 2-of-2 P2WSH or P2TR channel",
            ));
        }
        if self.require_pq_attestation && p.pq_attestation_hook.is_none() {
            return Err(RolloverError::PqAttestationRequired);
        }

        let from_id = AccountId::try_from(io.sender_identifier.as_str())
            .map_err(|_| RolloverError::InvalidAccount(io.sender_identifier.clone()))?;
        let from_rec = self
            .channels
            .get(&from_id)
            .ok_or_else(|| RolloverError::ChannelNotFound(from_id.as_str().to_owned()))?
            .clone();

        if from_rec.retired {
            return Err(RolloverError::ChannelRetired(from_id.as_str().to_owned()));
        }
        if from_rec.pending_cold_exit {
            return Err(RolloverError::ChannelHasPendingColdExit(
                from_id.as_str().to_owned(),
            ));
        }
        if !from_rec.active_funding_outpoints.is_empty()
            && !from_rec
                .active_funding_outpoints
                .contains(&io.vin0_outpoint)
        {
            return Err(RolloverError::InvalidFundingOutpoint {
                channel: from_id.as_str().to_owned(),
            });
        }

        let expected_seq = from_rec
            .rollover_seq
            .checked_add(1)
            .ok_or(RolloverError::ArithmeticOverflow)?;
        if p.rollover_seq != expected_seq {
            return Err(RolloverError::NonMonotonicRolloverSeq {
                expected: expected_seq,
                got: p.rollover_seq,
            });
        }

        // Positional vout[0] (first non-OP_RETURN, non-P2A output) implicitly becomes C_{i+1}.
        let dest_out =
            io.spendable_outputs
                .first()
                .ok_or(RolloverError::MissingPositionalOutput(
                    "vout[0] destination P2WSH channel C_{i+1}",
                ))?;
        if dest_out.kind != io.sender_kind {
            return Err(RolloverError::DestinationNotP2wsh { got: dest_out.kind });
        }
        let to_id = AccountId::try_from(dest_out.identifier.as_str())
            .map_err(|_| RolloverError::InvalidAccount(dest_out.identifier.clone()))?;
        if to_id == from_id {
            return Err(RolloverError::DestinationEqualsSource(
                to_id.as_str().to_owned(),
            ));
        }
        if self.channels.contains_key(&to_id) {
            return Err(RolloverError::ChannelAlreadyExists(
                to_id.as_str().to_owned(),
            ));
        }

        // Exact integer conservation across all properties:
        //   A_new + B_new == A_old + B_old - fee_sink
        let mut delta_map: BTreeMap<PropertyId, RolloverDelta> = BTreeMap::new();
        for d in &p.deltas {
            let prop = PropertyId::try_from(d.property_id)
                .map_err(|_| RolloverError::InvalidPropertyId(d.property_id))?;
            if delta_map.insert(prop, *d).is_some() {
                return Err(RolloverError::DuplicateDeltaProperty(d.property_id));
            }
        }

        let mut all_props: BTreeSet<PropertyId> = BTreeSet::new();
        all_props.extend(from_rec.balances_a.keys().copied());
        all_props.extend(from_rec.balances_b.keys().copied());
        all_props.extend(delta_map.keys().copied());

        let mut new_a = BTreeMap::new();
        let mut new_b = BTreeMap::new();
        for prop in all_props {
            let a_old = from_rec.balance_atoms(ChannelSide::A, prop);
            let b_old = from_rec.balance_atoms(ChannelSide::B, prop);
            let d = delta_map.get(&prop).copied().unwrap_or(RolloverDelta {
                property_id: prop.get(),
                delta_a_atoms: 0,
                delta_b_atoms: 0,
                fee_sink_atoms: 0,
            });
            let a_signed = i128::try_from(a_old)
                .map_err(|_| RolloverError::ArithmeticOverflow)?
                .checked_add(d.delta_a_atoms)
                .ok_or(RolloverError::ArithmeticOverflow)?;
            let b_signed = i128::try_from(b_old)
                .map_err(|_| RolloverError::ArithmeticOverflow)?
                .checked_add(d.delta_b_atoms)
                .ok_or(RolloverError::ArithmeticOverflow)?;
            if a_signed < 0 || b_signed < 0 {
                return Err(RolloverError::ColumnUnderflow {
                    property_id: prop.get(),
                });
            }
            let a_new = a_signed as u128;
            let b_new = b_signed as u128;
            let before = a_old
                .checked_add(b_old)
                .ok_or(RolloverError::ArithmeticOverflow)?;
            let after_plus_fee = a_new
                .checked_add(b_new)
                .and_then(|s| s.checked_add(d.fee_sink_atoms))
                .ok_or(RolloverError::ArithmeticOverflow)?;
            if before != after_plus_fee {
                return Err(RolloverError::ConservationViolation {
                    property_id: prop.get(),
                    before,
                    after_plus_fee,
                });
            }
            if a_new > 0 {
                new_a.insert(prop, a_new);
            }
            if b_new > 0 {
                new_b.insert(prop, b_new);
            }
            if d.fee_sink_atoms > 0 {
                let next_fee = self
                    .fee_sinks
                    .get(&prop)
                    .copied()
                    .unwrap_or(0)
                    .checked_add(d.fee_sink_atoms)
                    .ok_or(RolloverError::ArithmeticOverflow)?;
                self.fee_sinks.insert(prop, next_fee);
            }
        }

        // Hard Invariant 3: Carry withdrawAuthority unchanged from C_i to C_{i+1}.
        // Any decoy bare PQSB output at vout[1] on a rollover is strictly ignored.
        let carried_auth_a = from_rec.withdraw_authority(ChannelSide::A).cloned();
        let carried_auth_b = from_rec.withdraw_authority(ChannelSide::B).cloned();

        let mut dest_outpoints = BTreeSet::new();
        dest_outpoints.insert(ParentOutpoint {
            txid_raw: io.txid_raw,
            vout: dest_out.raw_vout,
        });

        let next_rec = PqsbChannelRecord {
            channel: to_id.clone(),
            custody_mode: from_rec.custody_mode,
            participant_a: from_rec.participant_a.clone(),
            participant_b: from_rec.participant_b.clone(),
            withdraw_authority_a: carried_auth_a.clone(),
            withdraw_authority_b: carried_auth_b.clone(),
            balances_a: new_a,
            balances_b: new_b,
            active_funding_outpoints: dest_outpoints,
            rollover_seq: expected_seq,
            retired: false,
            retired_at_height: None,
            retired_by_txid: None,
            rolled_from: Some(from_id.clone()),
            rolled_to: None,
            pq_attestation_hook: p.pq_attestation_hook.clone(),
            pending_cold_exit: false,
            last_updated_height: block_height,
        };

        // Immediately retire C_i so stale off-chain C_i trades can never replay.
        let old_mut = self
            .channels
            .get_mut(&from_id)
            .expect("verified source channel");
        old_mut.retired = true;
        old_mut.retired_at_height = Some(block_height);
        old_mut.retired_by_txid = Some(io.txid_display);
        old_mut.rolled_to = Some(to_id.clone());
        old_mut.balances_a.clear();
        old_mut.balances_b.clear();
        old_mut.active_funding_outpoints.clear();
        old_mut.last_updated_height = block_height;

        self.channels.insert(to_id.clone(), next_rec);

        Ok(AppliedPqsbTx::ChannelRollover {
            txid_display: io.txid_display,
            from_channel: from_id,
            to_channel: to_id,
            rollover_seq: expected_seq,
            withdraw_authority_a: carried_auth_a,
            withdraw_authority_b: carried_auth_b,
            pq_attestation_hook: p.pq_attestation_hook,
        })
    }

    fn apply_withdraw(
        &mut self,
        io: &PositionalTxIo,
        p: WithdrawPayload,
        block_height: u64,
    ) -> Result<AppliedPqsbTx, RolloverError> {
        let sender = AccountId::try_from(io.sender_identifier.as_str())
            .map_err(|_| RolloverError::InvalidAccount(io.sender_identifier.clone()))?;

        // Hard Invariant 3: Ephemeral secp256k1 channel keys (P2WSH or P2TR) can NEVER release to Available.
        if io.sender_kind == OutputScriptKind::P2wsh
            || io.sender_kind == OutputScriptKind::P2tr
            || self.channels.contains_key(&sender)
        {
            return Err(RolloverError::EphemeralKeyCannotWithdraw(
                sender.as_str().to_owned(),
            ));
        }

        // Resolve target channel: explicit ref/address or implicit lookup via vin[0] == column.withdrawAuthority.
        let channel_id = if let Some(ref_vout) = p.explicit_ref_vout {
            if io.p2a_vouts.contains(&ref_vout) || io.op_returns.iter().any(|(v, _)| *v == ref_vout)
            {
                return Err(RolloverError::ExplicitRefTargetsIgnoredOutput { raw_vout: ref_vout });
            }
            let out = io
                .spendable_outputs
                .iter()
                .find(|o| o.raw_vout == ref_vout)
                .ok_or(RolloverError::MissingPositionalOutput(
                    "ref:N channel output",
                ))?;
            AccountId::try_from(out.identifier.as_str())
                .map_err(|_| RolloverError::InvalidAccount(out.identifier.clone()))?
        } else if let Some(ref explicit) = p.explicit_channel {
            AccountId::try_from(explicit.as_str())
                .map_err(|_| RolloverError::InvalidAccount(explicit.clone()))?
        } else {
            let (id, _, _) = self
                .find_active_channel_by_withdraw_authority(&sender)
                .ok_or_else(|| {
                    RolloverError::UnauthorizedWithdrawal(format!(
                        "{} is not an active withdrawAuthority",
                        sender.as_str()
                    ))
                })?;
            id.clone()
        };

        let rec = self
            .channels
            .get(&channel_id)
            .ok_or_else(|| RolloverError::ChannelNotFound(channel_id.as_str().to_owned()))?
            .clone();
        if rec.retired {
            return Err(RolloverError::ChannelRetired(
                channel_id.as_str().to_owned(),
            ));
        }

        // Validate vin[0] strictly against column.withdrawAuthority (V_2), NOT commitAddress (V_1).
        let auth_a = rec.withdraw_authority(ChannelSide::A);
        let auth_b = rec.withdraw_authority(ChannelSide::B);
        let side = if auth_a == Some(&sender) {
            ChannelSide::A
        } else if auth_b == Some(&sender) {
            ChannelSide::B
        } else {
            return Err(RolloverError::UnauthorizedWithdrawal(format!(
                "{} does not match channel withdrawAuthority",
                sender.as_str()
            )));
        };
        if side != p.column {
            return Err(RolloverError::ColumnMismatch);
        }

        // Implicit destination credit target: for PQSB custody, credit unlocked balance after
        // 7-block dispute window to vout[0] (fresh PQSB-Legacy vault V_3).
        let is_pqsb = io.sender_kind == OutputScriptKind::PqsbLegacyBare
            || rec.custody_mode == CustodyMode::PqsbLegacy;
        let credit_target = if is_pqsb {
            let out0 =
                io.spendable_outputs
                    .first()
                    .ok_or(RolloverError::MissingPositionalOutput(
                        "vout[0] destination vault V_3",
                    ))?;
            if out0.identifier == io.sender_identifier {
                return Err(RolloverError::OtsVaultReuseInOutputs(
                    out0.identifier.clone(),
                ));
            }
            if self.spent_pqsb_vaults.contains(&out0.identifier) {
                return Err(RolloverError::OtsVaultAlreadySpent(out0.identifier.clone()));
            }
            AccountId::try_from(out0.identifier.as_str())
                .map_err(|_| RolloverError::InvalidAccount(out0.identifier.clone()))?
        } else {
            sender.clone()
        };

        let mut withdraw_amounts = BTreeMap::new();
        if p.withdraw_all {
            let col_map = rec.balances(side);
            if col_map.is_empty() {
                return Err(RolloverError::ZeroAmount);
            }
            for (&prop, &atoms) in col_map {
                if atoms > 0 {
                    withdraw_amounts.insert(prop, atoms);
                }
            }
        } else {
            let prop = PropertyId::try_from(p.property_id)
                .map_err(|_| RolloverError::InvalidPropertyId(p.property_id))?;
            if p.amount_atoms == 0 {
                return Err(RolloverError::ZeroAmount);
            }
            let avail = rec.balance_atoms(side, prop);
            if avail < p.amount_atoms {
                return Err(RolloverError::InsufficientBalance {
                    account: sender.as_str().to_owned(),
                    property_id: prop.get(),
                    available: avail,
                    requested: p.amount_atoms,
                });
            }
            withdraw_amounts.insert(prop, p.amount_atoms);
        }

        let rec_mut = self
            .channels
            .get_mut(&channel_id)
            .expect("verified active channel");
        for (&prop, &amt) in &withdraw_amounts {
            let cur = rec_mut.balance_atoms(side, prop);
            rec_mut.set_balance(side, prop, cur - amt);
        }
        rec_mut.pending_cold_exit = true;
        rec_mut.last_updated_height = block_height;

        let unlock_height = block_height
            .checked_add(DISPUTE_WINDOW_BLOCKS)
            .ok_or(RolloverError::ArithmeticOverflow)?;
        let pending = PendingPqsbWithdrawal {
            txid_display: io.txid_display,
            channel: channel_id.clone(),
            side,
            authority: sender.clone(),
            credit_target: credit_target.clone(),
            amounts: withdraw_amounts.clone(),
            initiated_height: block_height,
            unlock_height,
        };
        self.pending_withdrawals.insert(io.txid_display, pending);

        Ok(AppliedPqsbTx::WithdrawQueued {
            txid_display: io.txid_display,
            channel: channel_id,
            side,
            authority: sender,
            credit_target,
            unlock_height,
            amounts: withdraw_amounts,
        })
    }

    /// Settles all pending withdrawals whose 7-block dispute window has elapsed
    /// (`block_height >= initiated_height + 7`), crediting each `credit_target` (`V_3`).
    pub fn settle_due_withdrawals(
        &mut self,
        block_height: u64,
    ) -> Result<Vec<SettledWithdrawal>, RolloverError> {
        let mut staged = self.clone();
        let due_ids: Vec<[u8; 32]> = staged
            .pending_withdrawals
            .iter()
            .filter(|(_, w)| w.unlock_height <= block_height)
            .map(|(id, _)| *id)
            .collect();
        let mut settled = Vec::with_capacity(due_ids.len());
        for txid in due_ids {
            let w = staged
                .pending_withdrawals
                .remove(&txid)
                .expect("due withdrawal");
            for (&prop, &amt) in &w.amounts {
                let prior = staged.available_atoms(&w.credit_target, prop);
                let after = prior
                    .checked_add(amt)
                    .ok_or(RolloverError::ArithmeticOverflow)?;
                staged
                    .available
                    .insert((w.credit_target.clone(), prop), after);
            }
            if let Some(ch) = staged.channels.get_mut(&w.channel) {
                let still_pending = staged
                    .pending_withdrawals
                    .values()
                    .any(|p| p.channel == w.channel);
                ch.pending_cold_exit = still_pending;
            }
            settled.push(SettledWithdrawal {
                txid_display: w.txid_display,
                channel: w.channel,
                credit_target: w.credit_target,
                amounts: w.amounts,
                settled_height: block_height,
            });
        }
        staged.verify_conservation()?;
        *self = staged;
        Ok(settled)
    }

    /// Global conservation audit across all properties:
    /// `sum(available) + sum(channel_A + channel_B) + sum(pending_withdrawals) + fee_sinks == total_supply`,
    /// and every retired channel must hold zero atoms.
    pub fn verify_conservation(&self) -> Result<(), RolloverError> {
        let mut observed: BTreeMap<PropertyId, u128> = BTreeMap::new();
        let mut add = |prop: PropertyId, amt: u128| -> Result<(), RolloverError> {
            let cur = observed.get(&prop).copied().unwrap_or(0);
            let next = cur
                .checked_add(amt)
                .ok_or(RolloverError::ArithmeticOverflow)?;
            observed.insert(prop, next);
            Ok(())
        };
        for (&(_, prop), &amt) in &self.available {
            add(prop, amt)?;
        }
        for rec in self.channels.values() {
            if rec.retired && (!rec.balances_a.is_empty() || !rec.balances_b.is_empty()) {
                return Err(RolloverError::ChannelRetired(
                    rec.channel.as_str().to_owned(),
                ));
            }
            for (&prop, &amt) in &rec.balances_a {
                add(prop, amt)?;
            }
            for (&prop, &amt) in &rec.balances_b {
                add(prop, amt)?;
            }
        }
        for w in self.pending_withdrawals.values() {
            for (&prop, &amt) in &w.amounts {
                add(prop, amt)?;
            }
        }
        for (&prop, &amt) in &self.fee_sinks {
            add(prop, amt)?;
        }

        let mut all_props: BTreeSet<PropertyId> = BTreeSet::new();
        all_props.extend(self.total_supply.keys().copied());
        all_props.extend(observed.keys().copied());
        for prop in all_props {
            let expected = self.total_supply.get(&prop).copied().unwrap_or(0);
            let actual = observed.get(&prop).copied().unwrap_or(0);
            if expected != actual {
                return Err(RolloverError::GlobalConservationMismatch {
                    property_id: prop.get(),
                    expected,
                    actual,
                });
            }
        }
        Ok(())
    }

    /// Builds the `/tl_getChannelColumn` RPC JSON payload exposing `withdrawAuthority`.
    pub fn channel_column_view_json(
        &self,
        channel_addr: &str,
        commit_addr: Option<&str>,
    ) -> String {
        let opt_str = |o: Option<&AccountId>| -> String {
            match o {
                Some(a) => format!("\"{}\"", a.as_str()),
                None => "null".to_owned(),
            }
        };
        let channel_id = AccountId::try_from(channel_addr).ok();
        let rec = channel_id.as_ref().and_then(|id| self.channels.get(id));
        let col = match (
            channel_id.as_ref(),
            commit_addr.and_then(|s| AccountId::try_from(s).ok()),
        ) {
            (Some(cid), Some(addr)) => Some(self.predict_column(cid, &addr)),
            _ => None,
        };
        let auth_a = rec.and_then(|r| r.withdraw_authority(ChannelSide::A));
        let auth_b = rec.and_then(|r| r.withdraw_authority(ChannelSide::B));
        let part_a = rec.and_then(|r| r.participant(ChannelSide::A));
        let part_b = rec.and_then(|r| r.participant(ChannelSide::B));
        let col_auth = match col {
            Some(ChannelSide::A) => auth_a,
            Some(ChannelSide::B) => auth_b,
            None => None,
        };
        let col_str = match col {
            Some(ChannelSide::A) => "\"A\"",
            Some(ChannelSide::B) => "\"B\"",
            None => "null",
        };
        let hook_str = match rec.and_then(|r| r.pq_attestation_hook.as_ref()) {
            Some(h) => format!("\"{}\"", h.encode()),
            None => "null".to_owned(),
        };
        format!(
            "{{\"channel\":\"{}\",\"column\":{},\"withdrawAuthority\":{},\"withdrawAuthorities\":{{\"A\":{},\"B\":{}}},\"participants\":{{\"A\":{},\"B\":{}}},\"custodyMode\":\"{}\",\"rolloverSeq\":{},\"retired\":{},\"rolledFrom\":{},\"rolledTo\":{},\"pendingColdExit\":{},\"pqAttestationHook\":{}}}",
            channel_addr,
            col_str,
            opt_str(col_auth),
            opt_str(auth_a),
            opt_str(auth_b),
            opt_str(part_a),
            opt_str(part_b),
            rec.map_or("ecdsa", |r| r.custody_mode.as_str()),
            rec.map_or(0, |r| r.rollover_seq),
            rec.is_some_and(|r| r.retired),
            opt_str(rec.and_then(|r| r.rolled_from.as_ref())),
            opt_str(rec.and_then(|r| r.rolled_to.as_ref())),
            rec.is_some_and(|r| r.pending_cold_exit),
            hook_str,
        )
    }
}
