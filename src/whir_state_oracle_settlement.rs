//! Canonical `TradeLayer-Rust` state-root commitments, incorporated State Oracle
//! checkpoints, and ZK WHIR settlement statements for Pure EspressoVM Custody.
//!
//! Zero third-party dependencies, `#![forbid(unsafe_code)]`, deterministic SHA-256
//! domain-separated commitments shared between `TradeLayer-Rust`, `ZkVerifyV1`,
//! and the external pure-CPU Spartan-WHIR prover/verifier (`shz-whir`).
//!
//! Explicit qualification boundary:
//! - Validating a statement or computing a state root in this module proves exact
//!   canonical commitment structure, State Oracle freshness/continuity/non-halt
//!   checks, exact `u128` satoshi conservation, and timelocked unwind standardness.
//! - Cryptographic WHIR proof verification is performed by the separate pure-CPU
//!   `shz-whir-verifier` process; L1 Bitcoin enforces the SegWit PQSB OTS lock.
//! - All qualification flags (`fullReferenceParity`, `transitionProofComplete`,
//!   `ConsensusReady`, `custody_authorized`, `bitvm3_onchain_verified`) remain `false`.

use std::collections::BTreeSet;

use crate::admission::AdmissionNetwork;
use crate::hash256::sha256;
use crate::ledger::{AccountId, ChannelSide, PropertyId};
use crate::pqsb_channel_rollover::{PqsbChannelBook, RolloverError};
use crate::pqsb_vault::{PqsbScriptError, PqsbSegwitVaultId, PqsbVaultId, PqsbVaultProfile};

/// Bitcoin supply cap in satoshis (`21,000,000 * 10^8`).
pub const MAX_MONEY_SATS: u128 = 2_100_000_000_000_000;
/// Maximum allowed payout outputs in a single WHIR settlement statement.
pub const MAX_SETTLEMENT_PAYOUTS: usize = 256;

/// Explicit research/qualification boundary flags (all strictly `false`).
pub const QUALIFICATION_FULL_REFERENCE_PARITY: bool = false;
pub const QUALIFICATION_TRANSITION_PROOF_COMPLETE: bool = false;
pub const QUALIFICATION_CONSENSUS_READY: bool = false;
pub const QUALIFICATION_CUSTODY_AUTHORIZED: bool = false;
pub const QUALIFICATION_BITVM3_ONCHAIN_VERIFIED: bool = false;

const STATE_ROOT_DOMAIN: &[u8] = b"TL-STATE-ROOT-V1|";
const BALANCES_ROOT_DOMAIN: &[u8] = b"TL-BALANCES-ROOT-V1|";
const CHANNELS_ROOT_DOMAIN: &[u8] = b"TL-CHANNELS-ROOT-V1|";
const PENDING_WITHDRAWALS_ROOT_DOMAIN: &[u8] = b"TL-PENDING-WITHDRAWALS-ROOT-V1|";
const DEPOSIT_RECEIPTS_ROOT_DOMAIN: &[u8] = b"TL-DEPOSIT-RECEIPTS-ROOT-V1|";
const FEE_SINKS_ROOT_DOMAIN: &[u8] = b"TL-FEE-SINKS-ROOT-V1|";
const ORACLE_CHECKPOINT_DOMAIN: &[u8] = b"TL-STATE-ORACLE-CHECKPOINT-V1|";
const PAYOUT_VECTOR_V2_DOMAIN: &[u8] = b"TL-PAYOUT-VECTOR-V2|";
const WHIR_SETTLEMENT_DOMAIN: &[u8] = b"TL-WHIR-ORACLE-SETTLEMENT-V1|";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhirSettlementError {
    BookConservation(RolloverError),
    DuplicateDepositReceipt([u8; 32]),
    OracleFraudHalted {
        oracle_epoch: u64,
    },
    InvalidOracleEpoch,
    InvalidOracleQuorumId,
    InvalidFreshnessWindow,
    ZeroCommitment(&'static str),
    StateRootContinuityMismatch {
        expected: [u8; 32],
        got: [u8; 32],
    },
    StateRootNextMismatch {
        expected: [u8; 32],
        got: [u8; 32],
    },
    CheckpointInFuture {
        checkpoint_height: u64,
        current_height: u64,
    },
    StaleOracleCheckpoint {
        checkpoint_height: u64,
        current_height: u64,
        freshness_max_blocks: u64,
    },
    StatementExpired {
        expiry_height: u64,
        current_height: u64,
    },
    InvalidWhirProgramId,
    InvalidCustodyPolicy,
    FundingMismatch,
    TransactionMismatch,
    InvalidReceipt,
    UnprovedSoundnessRegime,
    TimelockedLegRequiresStandardProfile {
        profile: PqsbVaultProfile,
    },
    InvalidResidualVaultId {
        profile: PqsbVaultProfile,
        vault_id: String,
    },
    EmptyPayoutVector,
    TooManyPayouts {
        count: usize,
        max: usize,
    },
    InvalidPayoutOutput {
        index: usize,
        reason: &'static str,
    },
    PayoutVectorHashMismatch {
        expected: [u8; 32],
        got: [u8; 32],
    },
    AmountOutOfBounds(&'static str),
    ConservationMismatch {
        funding_total_sats: u128,
        payouts_sum_sats: u128,
        residual_sats: u128,
        fee_sats: u128,
    },
    ArithmeticOverflow,
}

impl core::fmt::Display for WhirSettlementError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for WhirSettlementError {}

impl From<RolloverError> for WhirSettlementError {
    fn from(value: RolloverError) -> Self {
        Self::BookConservation(value)
    }
}

impl From<PqsbScriptError> for WhirSettlementError {
    fn from(value: PqsbScriptError) -> Self {
        match value {
            PqsbScriptError::TimelockedLegRequiresStandardProfile { profile } => {
                Self::TimelockedLegRequiresStandardProfile { profile }
            }
            other => Self::BookConservation(RolloverError::Script(other)),
        }
    }
}

fn push_len_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn push_opt_str(out: &mut Vec<u8>, value: Option<&str>) {
    match value {
        Some(s) => {
            out.push(1);
            push_len_bytes(out, s.as_bytes());
        }
        None => out.push(0),
    }
}

fn network_tag(network: AdmissionNetwork) -> &'static str {
    match network {
        AdmissionNetwork::Mainnet => "mainnet",
        AdmissionNetwork::Testnet => "testnet",
        AdmissionNetwork::Regtest => "regtest",
    }
}

/// Deterministic canonical `TradeLayer-Rust` state-root commitment bound to live
/// `PqsbChannelBook` state and deposit receipts (`TL-STATE-ROOT-V1|...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonicalTradeLayerStateRootV1 {
    pub network: AdmissionNetwork,
    pub genesis_hash: [u8; 32],
    pub block_height: u64,
    pub block_hash: [u8; 32],
    pub balances_root: [u8; 32],
    pub channels_root: [u8; 32],
    pub pending_withdrawals_root: [u8; 32],
    pub deposit_receipts_root: [u8; 32],
    pub fee_sinks_root: [u8; 32],
}

impl CanonicalTradeLayerStateRootV1 {
    /// Computes all five sub-roots deterministically from a live conservation-verified
    /// [`PqsbChannelBook`] plus caller-provided L1 deposit receipt digests.
    pub fn compute_from_pqsb_book(
        book: &PqsbChannelBook,
        network: AdmissionNetwork,
        genesis_hash: [u8; 32],
        block_height: u64,
        block_hash: [u8; 32],
        deposit_receipt_hashes: &[[u8; 32]],
    ) -> Result<Self, WhirSettlementError> {
        book.verify_conservation()?;

        // 1. Canonical balances_root (sorted BTreeMap<(AccountId, PropertyId), u128>)
        let mut bal_buf = BALANCES_ROOT_DOMAIN.to_vec();
        bal_buf.extend_from_slice(&(book.available_balances().len() as u32).to_be_bytes());
        for ((acct, prop), &atoms) in book.available_balances() {
            push_len_bytes(&mut bal_buf, acct.as_str().as_bytes());
            bal_buf.extend_from_slice(&prop.get().to_be_bytes());
            bal_buf.extend_from_slice(&atoms.to_be_bytes());
        }
        let balances_root = sha256(&bal_buf);

        // 2. Canonical channels_root (sorted BTreeMap<AccountId, PqsbChannelRecord>)
        let mut ch_buf = CHANNELS_ROOT_DOMAIN.to_vec();
        ch_buf.extend_from_slice(&(book.channels().len() as u32).to_be_bytes());
        for (chan_id, rec) in book.channels() {
            push_len_bytes(&mut ch_buf, chan_id.as_str().as_bytes());
            push_len_bytes(&mut ch_buf, rec.custody_mode.as_str().as_bytes());
            push_opt_str(&mut ch_buf, rec.participant_a.as_ref().map(|a| a.as_str()));
            push_opt_str(&mut ch_buf, rec.participant_b.as_ref().map(|a| a.as_str()));
            push_opt_str(
                &mut ch_buf,
                rec.withdraw_authority_a.as_ref().map(|a| a.as_str()),
            );
            push_opt_str(
                &mut ch_buf,
                rec.withdraw_authority_b.as_ref().map(|a| a.as_str()),
            );
            ch_buf.extend_from_slice(&(rec.balances_a.len() as u32).to_be_bytes());
            for (&prop, &atoms) in &rec.balances_a {
                ch_buf.extend_from_slice(&prop.get().to_be_bytes());
                ch_buf.extend_from_slice(&atoms.to_be_bytes());
            }
            ch_buf.extend_from_slice(&(rec.balances_b.len() as u32).to_be_bytes());
            for (&prop, &atoms) in &rec.balances_b {
                ch_buf.extend_from_slice(&prop.get().to_be_bytes());
                ch_buf.extend_from_slice(&atoms.to_be_bytes());
            }
            ch_buf.extend_from_slice(&(rec.active_funding_outpoints.len() as u32).to_be_bytes());
            for op in &rec.active_funding_outpoints {
                ch_buf.extend_from_slice(&op.txid_raw);
                ch_buf.extend_from_slice(&op.vout.to_be_bytes());
            }
            ch_buf.extend_from_slice(&rec.rollover_seq.to_be_bytes());
            ch_buf.push(u8::from(rec.retired));
            ch_buf.push(u8::from(rec.pending_cold_exit));
            ch_buf.extend_from_slice(&rec.last_updated_height.to_be_bytes());
        }
        let channels_root = sha256(&ch_buf);

        // 3. Canonical pending_withdrawals_root (sorted by txid_display)
        let mut pw_buf = PENDING_WITHDRAWALS_ROOT_DOMAIN.to_vec();
        pw_buf.extend_from_slice(&(book.pending_withdrawals().len() as u32).to_be_bytes());
        for (txid, w) in book.pending_withdrawals() {
            pw_buf.extend_from_slice(txid);
            push_len_bytes(&mut pw_buf, w.channel.as_str().as_bytes());
            pw_buf.push(match w.side {
                ChannelSide::A => 0,
                ChannelSide::B => 1,
            });
            push_len_bytes(&mut pw_buf, w.authority.as_str().as_bytes());
            push_len_bytes(&mut pw_buf, w.credit_target.as_str().as_bytes());
            pw_buf.extend_from_slice(&w.initiated_height.to_be_bytes());
            pw_buf.extend_from_slice(&w.unlock_height.to_be_bytes());
            pw_buf.extend_from_slice(&(w.amounts.len() as u32).to_be_bytes());
            for (&prop, &atoms) in &w.amounts {
                pw_buf.extend_from_slice(&prop.get().to_be_bytes());
                pw_buf.extend_from_slice(&atoms.to_be_bytes());
            }
        }
        let pending_withdrawals_root = sha256(&pw_buf);

        // 4. Canonical deposit_receipts_root (sorted unique 32-byte receipt hashes)
        let mut seen = BTreeSet::new();
        for &h in deposit_receipt_hashes {
            if !seen.insert(h) {
                return Err(WhirSettlementError::DuplicateDepositReceipt(h));
            }
        }
        let mut dep_buf = DEPOSIT_RECEIPTS_ROOT_DOMAIN.to_vec();
        dep_buf.extend_from_slice(&(seen.len() as u32).to_be_bytes());
        for h in &seen {
            dep_buf.extend_from_slice(h);
        }
        let deposit_receipts_root = sha256(&dep_buf);

        // 5. Canonical fee_sinks_root (sorted BTreeMap<PropertyId, u128>)
        let mut fee_buf = FEE_SINKS_ROOT_DOMAIN.to_vec();
        fee_buf.extend_from_slice(&(book.fee_sinks().len() as u32).to_be_bytes());
        for (&prop, &atoms) in book.fee_sinks() {
            fee_buf.extend_from_slice(&prop.get().to_be_bytes());
            fee_buf.extend_from_slice(&atoms.to_be_bytes());
        }
        let fee_sinks_root = sha256(&fee_buf);

        Ok(Self {
            network,
            genesis_hash,
            block_height,
            block_hash,
            balances_root,
            channels_root,
            pending_withdrawals_root,
            deposit_receipts_root,
            fee_sinks_root,
        })
    }

    /// Computes the canonical 32-byte `TL-STATE-ROOT-V1|...` commitment.
    pub fn state_root(&self) -> [u8; 32] {
        let mut preimage = Vec::with_capacity(256);
        preimage.extend_from_slice(STATE_ROOT_DOMAIN);
        push_len_bytes(&mut preimage, network_tag(self.network).as_bytes());
        preimage.extend_from_slice(&self.genesis_hash);
        preimage.extend_from_slice(&self.block_height.to_be_bytes());
        preimage.extend_from_slice(&self.block_hash);
        preimage.extend_from_slice(&self.balances_root);
        preimage.extend_from_slice(&self.channels_root);
        preimage.extend_from_slice(&self.pending_withdrawals_root);
        preimage.extend_from_slice(&self.deposit_receipts_root);
        preimage.extend_from_slice(&self.fee_sinks_root);
        sha256(&preimage)
    }
}

/// Trust/governance mode of the incorporated TradeLayer State Oracle checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StateOracleMode {
    SingleAttestorTransitional,
    MultiAttestorQuorum,
    FraudProofGuarded,
}

impl StateOracleMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SingleAttestorTransitional => "single-attestor-transitional",
            Self::MultiAttestorQuorum => "multi-attestor-quorum",
            Self::FraudProofGuarded => "fraud-proof-guarded",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "single-attestor-transitional" | "SingleAttestorTransitional" => {
                Some(Self::SingleAttestorTransitional)
            }
            "multi-attestor-quorum" | "MultiAttestorQuorum" => Some(Self::MultiAttestorQuorum),
            "fraud-proof-guarded" | "FraudProofGuarded" => Some(Self::FraudProofGuarded),
            _ => None,
        }
    }
}

/// Incorporated TradeLayer State Oracle checkpoint bound inside a ZK WHIR settlement statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateOracleCheckpointV1 {
    pub oracle_epoch: u64,
    pub state_root_prev: [u8; 32],
    pub state_root_next: [u8; 32],
    pub oracle_mode: StateOracleMode,
    pub oracle_quorum_id: String,
    pub attestation_root: [u8; 32],
    pub checkpoint_height: u64,
    pub freshness_max_blocks: u64,
    pub fraud_halted: bool,
}

impl StateOracleCheckpointV1 {
    /// Deterministic domain-separated SHA-256 digest of the checkpoint fields.
    pub fn checkpoint_digest(&self) -> [u8; 32] {
        let mut preimage = Vec::with_capacity(256);
        preimage.extend_from_slice(ORACLE_CHECKPOINT_DOMAIN);
        preimage.extend_from_slice(&self.oracle_epoch.to_be_bytes());
        preimage.extend_from_slice(&self.state_root_prev);
        preimage.extend_from_slice(&self.state_root_next);
        push_len_bytes(&mut preimage, self.oracle_mode.as_str().as_bytes());
        push_len_bytes(&mut preimage, self.oracle_quorum_id.as_bytes());
        preimage.extend_from_slice(&self.attestation_root);
        preimage.extend_from_slice(&self.checkpoint_height.to_be_bytes());
        preimage.extend_from_slice(&self.freshness_max_blocks.to_be_bytes());
        preimage.push(u8::from(self.fraud_halted));
        sha256(&preimage)
    }

    /// Deterministic fail-closed freshness, continuity, and non-halted validator.
    pub fn validate(
        &self,
        current_height: u64,
        expected_prev_state_root: Option<[u8; 32]>,
    ) -> Result<(), WhirSettlementError> {
        if self.fraud_halted {
            return Err(WhirSettlementError::OracleFraudHalted {
                oracle_epoch: self.oracle_epoch,
            });
        }
        if self.oracle_epoch == 0 {
            return Err(WhirSettlementError::InvalidOracleEpoch);
        }
        if self.oracle_quorum_id.is_empty()
            || self.oracle_quorum_id.len() > 128
            || !self.oracle_quorum_id.is_ascii()
        {
            return Err(WhirSettlementError::InvalidOracleQuorumId);
        }
        if self.freshness_max_blocks == 0 {
            return Err(WhirSettlementError::InvalidFreshnessWindow);
        }
        if self.state_root_next == [0u8; 32] {
            return Err(WhirSettlementError::ZeroCommitment("state_root_next"));
        }
        if self.attestation_root == [0u8; 32] {
            return Err(WhirSettlementError::ZeroCommitment("attestation_root"));
        }
        if let Some(expected_prev) = expected_prev_state_root {
            if self.state_root_prev != expected_prev {
                return Err(WhirSettlementError::StateRootContinuityMismatch {
                    expected: expected_prev,
                    got: self.state_root_prev,
                });
            }
        }
        if self.checkpoint_height > current_height {
            return Err(WhirSettlementError::CheckpointInFuture {
                checkpoint_height: self.checkpoint_height,
                current_height,
            });
        }
        if current_height - self.checkpoint_height > self.freshness_max_blocks {
            return Err(WhirSettlementError::StaleOracleCheckpoint {
                checkpoint_height: self.checkpoint_height,
                current_height,
                freshness_max_blocks: self.freshness_max_blocks,
            });
        }
        Ok(())
    }
}

/// Proved WHIR proximity-gap soundness regime (mirrors `shz-whir`'s pinned 4-layer soundness gate).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WhirSoundnessRegime {
    /// Proved mutual correlated agreement up to the Johnson bound (Bordage et al. CCC 2026 + BCSS25).
    JohnsonBound,
    /// Proved mutual correlated agreement in the unique-decoding regime (ACFY24, ePrint 2024/1586).
    UniqueDecoding,
    /// Unproved conjectured regime — unconditionally rejected fail-closed.
    CapacityBound,
}

impl WhirSoundnessRegime {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::JohnsonBound => "JohnsonBound",
            Self::UniqueDecoding => "UniqueDecoding",
            Self::CapacityBound => "CapacityBound",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "JohnsonBound" | "johnson_bound" | "johnson-bound" => Some(Self::JohnsonBound),
            "UniqueDecoding" | "unique_decoding" | "unique-decoding" => Some(Self::UniqueDecoding),
            "CapacityBound" | "capacity_bound" | "capacity-bound" => Some(Self::CapacityBound),
            _ => None,
        }
    }

    pub const fn is_theorem_backed(self) -> bool {
        matches!(self, Self::JohnsonBound | Self::UniqueDecoding)
    }
}

/// One ordered Bitcoin L1 settlement payout output committed into `ordered_payout_vector_hash_v2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettlementPayoutOutputV1 {
    pub amount_sats: u64,
    pub script_pubkey: Vec<u8>,
}

/// Canonical domain-separated SHA-256 hash over the ordered payout vector (`TL-PAYOUT-VECTOR-V2|...`).
pub fn compute_ordered_payout_vector_hash_v2(payouts: &[SettlementPayoutOutputV1]) -> [u8; 32] {
    let mut preimage = PAYOUT_VECTOR_V2_DOMAIN.to_vec();
    preimage.extend_from_slice(&(payouts.len() as u32).to_be_bytes());
    for out in payouts {
        preimage.extend_from_slice(&out.amount_sats.to_le_bytes());
        push_len_bytes(&mut preimage, &out.script_pubkey);
    }
    sha256(&preimage)
}

/// Complete Pure EspressoVM Custody + ZK WHIR + Incorporated State Oracle settlement statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhirOracleSettlementStatementV1 {
    pub state_oracle_checkpoint: StateOracleCheckpointV1,
    pub funding_set_root: [u8; 32],
    pub funding_total_sats: u128,
    pub payouts: Vec<SettlementPayoutOutputV1>,
    pub ordered_payout_vector_hash_v2: [u8; 32],
    pub residual_vault_id: String,
    pub residual_profile: PqsbVaultProfile,
    pub residual_sats: u128,
    pub fee_sats: u128,
    pub expiry_height: u64,
    pub timelocked_unwind: bool,
    pub whir_program_id: String,
    pub soundness_regime: WhirSoundnessRegime,
}

impl WhirOracleSettlementStatementV1 {
    /// Computes the canonical 32-byte `TL-WHIR-ORACLE-SETTLEMENT-V1|...` statement digest
    /// bound into the external Spartan-WHIR proof (`ESPQGCSTMTv1`).
    pub fn statement_digest(&self) -> [u8; 32] {
        let mut preimage = Vec::with_capacity(320);
        preimage.extend_from_slice(WHIR_SETTLEMENT_DOMAIN);
        preimage.extend_from_slice(&self.state_oracle_checkpoint.checkpoint_digest());
        preimage.extend_from_slice(&self.funding_set_root);
        preimage.extend_from_slice(&self.funding_total_sats.to_be_bytes());
        preimage.extend_from_slice(&self.ordered_payout_vector_hash_v2);
        push_len_bytes(&mut preimage, self.residual_vault_id.as_bytes());
        push_len_bytes(&mut preimage, self.residual_profile.as_str().as_bytes());
        preimage.extend_from_slice(&self.residual_sats.to_be_bytes());
        preimage.extend_from_slice(&self.fee_sats.to_be_bytes());
        preimage.extend_from_slice(&self.expiry_height.to_be_bytes());
        preimage.push(u8::from(self.timelocked_unwind));
        push_len_bytes(&mut preimage, self.whir_program_id.as_bytes());
        push_len_bytes(&mut preimage, self.soundness_regime.as_str().as_bytes());
        sha256(&preimage)
    }

    /// Validates all consensus, State Oracle, conservation, and timelocked unwind standardness
    /// invariants, returning the canonical 32-byte [`Self::statement_digest`] on success.
    pub fn validate(
        &self,
        current_height: u64,
        expected_prev_state_root: Option<[u8; 32]>,
        expected_next_state_root: Option<[u8; 32]>,
    ) -> Result<[u8; 32], WhirSettlementError> {
        self.state_oracle_checkpoint
            .validate(current_height, expected_prev_state_root)?;

        if let Some(expected_next) = expected_next_state_root {
            if self.state_oracle_checkpoint.state_root_next != expected_next {
                return Err(WhirSettlementError::StateRootNextMismatch {
                    expected: expected_next,
                    got: self.state_oracle_checkpoint.state_root_next,
                });
            }
        }

        if !self.soundness_regime.is_theorem_backed() {
            return Err(WhirSettlementError::UnprovedSoundnessRegime);
        }
        if self.whir_program_id.is_empty()
            || self.whir_program_id.len() > 128
            || !self.whir_program_id.is_ascii()
        {
            return Err(WhirSettlementError::InvalidWhirProgramId);
        }
        if self.funding_set_root == [0u8; 32] {
            return Err(WhirSettlementError::ZeroCommitment("funding_set_root"));
        }
        if self.expiry_height < current_height {
            return Err(WhirSettlementError::StatementExpired {
                expiry_height: self.expiry_height,
                current_height,
            });
        }

        // Timelocked settlement standardness guardrail:
        // Bare Legacy PQSB (`LegacyBareV1`) is strictly refused on timelocked unwind legs.
        self.residual_profile
            .enforce_timelocked_unwind(self.timelocked_unwind)?;

        if self.residual_sats > 0 {
            let valid_vid = match self.residual_profile {
                PqsbVaultProfile::SegWitP2wshTagsV1 => {
                    PqsbSegwitVaultId::is_valid_str(&self.residual_vault_id)
                }
                PqsbVaultProfile::LegacyBareV1 => {
                    PqsbVaultId::is_valid_str(&self.residual_vault_id)
                }
            };
            if !valid_vid {
                return Err(WhirSettlementError::InvalidResidualVaultId {
                    profile: self.residual_profile,
                    vault_id: self.residual_vault_id.clone(),
                });
            }
        }

        if self.payouts.is_empty() {
            return Err(WhirSettlementError::EmptyPayoutVector);
        }
        if self.payouts.len() > MAX_SETTLEMENT_PAYOUTS {
            return Err(WhirSettlementError::TooManyPayouts {
                count: self.payouts.len(),
                max: MAX_SETTLEMENT_PAYOUTS,
            });
        }

        let mut payouts_sum: u128 = 0;
        for (idx, out) in self.payouts.iter().enumerate() {
            if out.amount_sats == 0 {
                return Err(WhirSettlementError::InvalidPayoutOutput {
                    index: idx,
                    reason: "payout amount_sats must be positive",
                });
            }
            if out.script_pubkey.is_empty() {
                return Err(WhirSettlementError::InvalidPayoutOutput {
                    index: idx,
                    reason: "payout script_pubkey must be non-empty",
                });
            }
            payouts_sum = payouts_sum
                .checked_add(u128::from(out.amount_sats))
                .ok_or(WhirSettlementError::ArithmeticOverflow)?;
        }

        let computed_payout_hash = compute_ordered_payout_vector_hash_v2(&self.payouts);
        if computed_payout_hash != self.ordered_payout_vector_hash_v2 {
            return Err(WhirSettlementError::PayoutVectorHashMismatch {
                expected: computed_payout_hash,
                got: self.ordered_payout_vector_hash_v2,
            });
        }

        if self.funding_total_sats == 0 || self.funding_total_sats > MAX_MONEY_SATS {
            return Err(WhirSettlementError::AmountOutOfBounds("funding_total_sats"));
        }
        if self.residual_sats > MAX_MONEY_SATS {
            return Err(WhirSettlementError::AmountOutOfBounds("residual_sats"));
        }
        if self.fee_sats > MAX_MONEY_SATS {
            return Err(WhirSettlementError::AmountOutOfBounds("fee_sats"));
        }

        // Exact u128 conservation: funding_total_sats == sum(payouts) + residual_sats + fee_sats
        let accounted = payouts_sum
            .checked_add(self.residual_sats)
            .and_then(|s| s.checked_add(self.fee_sats))
            .ok_or(WhirSettlementError::ArithmeticOverflow)?;
        if self.funding_total_sats != accounted {
            return Err(WhirSettlementError::ConservationMismatch {
                funding_total_sats: self.funding_total_sats,
                payouts_sum_sats: payouts_sum,
                residual_sats: self.residual_sats,
                fee_sats: self.fee_sats,
            });
        }

        Ok(self.statement_digest())
    }
}

/// Ordered prevout evidence from a signer's isolated node. Transaction IDs
/// use display byte order here and wire byte order in both commitments below.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustodyInput {
    pub txid: [u8; 32],
    pub vout: u32,
    pub sats: u64,
    pub script_pubkey: [u8; 34],
}

impl CustodyInput {
    fn push_outpoint(&self, dst: &mut Vec<u8>) {
        dst.extend(self.txid.iter().rev());
        dst.extend_from_slice(&self.vout.to_le_bytes());
    }
}

/// The single two-input test transaction template. V1 by itself is a structural digest only.
/// Signers additionally authenticate the checkpoint, active chain and WHIR
/// proof. This method never issues a signing capability.
pub struct RegtestSpendV2 {
    pub inputs: [CustodyInput; 2],
    pub residual: PqsbSegwitVaultId,
    pub checkpoint_block: [u8; 32],
    pub lock_time: u32,
}

impl RegtestSpendV2 {
    pub fn funding_root(&self) -> [u8; 32] {
        self.funding_commitment(b"TL-FUNDING-SET-V2|regtest|")
    }

    pub fn private_signet_funding_root(&self) -> [u8; 32] {
        self.funding_commitment(b"TL-FUNDING-SET-V2|signet-51|")
    }

    fn funding_commitment(&self, domain: &[u8]) -> [u8; 32] {
        let mut data = domain.to_vec();
        for input in &self.inputs {
            input.push_outpoint(&mut data);
            data.extend_from_slice(&input.sats.to_le_bytes());
            data.extend_from_slice(&input.script_pubkey);
        }
        sha256(&data)
    }

    pub fn unsigned_transaction(&self, stmt: &WhirOracleSettlementStatementV1) -> Vec<u8> {
        use crate::pqsb_vault::push_varint;
        let mut raw = 2_u32.to_le_bytes().to_vec();
        raw.push(2);
        // Input zero uses the upstream test solver's first sequence. The
        // second input enforces a seven-block relative height lock.
        for (input, sequence) in self.inputs.iter().zip([0x8000_0001_u32, 7]) {
            input.push_outpoint(&mut raw);
            raw.push(0); // empty scriptSig
            raw.extend_from_slice(&sequence.to_le_bytes());
        }
        push_varint(&mut raw, stmt.payouts.len() + 1);
        for payout in &stmt.payouts {
            raw.extend_from_slice(&payout.amount_sats.to_le_bytes());
            push_varint(&mut raw, payout.script_pubkey.len());
            raw.extend_from_slice(&payout.script_pubkey);
        }
        raw.extend_from_slice(&(stmt.residual_sats as u64).to_le_bytes());
        raw.push(34);
        raw.extend_from_slice(&self.residual.p2wsh_script_pubkey());
        raw.extend_from_slice(&self.lock_time.to_le_bytes());
        raw
    }

    pub fn bind(
        &self,
        stmt: &WhirOracleSettlementStatementV1,
        height: u64,
        prev: [u8; 32],
        next: [u8; 32],
        proposed: &[u8],
    ) -> Result<[u8; 32], WhirSettlementError> {
        self.bind_test_spend(stmt, height, (prev, next), proposed, None)
    }

    fn bind_test_spend(
        &self,
        stmt: &WhirOracleSettlementStatementV1,
        height: u64,
        (prev, next): ([u8; 32], [u8; 32]),
        proposed: &[u8],
        receipt: Option<&PrivateSignetReceipt>,
    ) -> Result<[u8; 32], WhirSettlementError> {
        use WhirSettlementError::*;
        let economic_digest = stmt.validate(height, Some(prev), Some(next))?;
        let cp = &stmt.state_oracle_checkpoint;
        if cp.oracle_mode != StateOracleMode::MultiAttestorQuorum
            || cp.oracle_quorum_id != "tl-oracle-quorum-2of3-v1"
            || cp.freshness_max_blocks != 6
            || prev == [0; 32]
            || prev == next
            || self.checkpoint_block == [0; 32]
            || stmt.whir_program_id != "shz/espresso-release-pqgc05/v1"
            || stmt.soundness_regime != WhirSoundnessRegime::JohnsonBound
            || !stmt.timelocked_unwind
            || stmt.residual_profile != PqsbVaultProfile::SegWitP2wshTagsV1
            || stmt.residual_vault_id != self.residual.as_str()
            || stmt.residual_sats == 0
            || stmt.fee_sats > 2500
            || !(500_000_000..1_036_870_912).contains(&self.lock_time)
        {
            return Err(InvalidCustodyPolicy);
        }
        let (funding, mut buf) = if let Some(receipt) = receipt {
            receipt.check_redemption(self, stmt)?;
            (
                self.private_signet_funding_root(),
                b"TL-WHIR-ORACLE-SETTLEMENT-V2|signet-51|r1_f6_4_p16|ALL|".to_vec(),
            )
        } else {
            (
                self.funding_root(),
                b"TL-WHIR-ORACLE-SETTLEMENT-V2|regtest|r1_f6_4_p16|ALL|".to_vec(),
            )
        };
        let [a, b] = &self.inputs;
        if (a.txid, a.vout) == (b.txid, b.vout)
            || a.script_pubkey == b.script_pubkey
            || self.inputs.iter().any(|i| {
                i.sats == 0
                    || i.script_pubkey[..2] != [0, 32]
                    || i.script_pubkey == self.residual.p2wsh_script_pubkey()
                    || stmt.payouts.iter().any(|o| {
                        o.script_pubkey == i.script_pubkey
                            || o.script_pubkey == self.residual.p2wsh_script_pubkey()
                    })
            })
            || u128::from(a.sats) + u128::from(b.sats) != stmt.funding_total_sats
            || funding != stmt.funding_set_root
        {
            return Err(FundingMismatch);
        }
        if proposed != self.unsigned_transaction(stmt) {
            return Err(TransactionMismatch);
        }
        buf.extend_from_slice(&economic_digest);
        buf.extend_from_slice(&self.checkpoint_block);
        buf.extend_from_slice(&sha256(proposed));
        Ok(sha256(&buf))
    }
}

/// One deposit, one receipt, one full redemption on a private challenge-51
/// Signet. Each validator runs its own copy. Active-chain evidence comes from
/// each signer's isolated Core node, never from the withdrawal request.
pub const SIGNET_GENESIS: [u8; 32] = [
    0x00, 0x00, 0x00, 0x08, 0x81, 0x98, 0x73, 0xe9, 0x25, 0x42, 0x2c, 0x1f, 0xf0, 0xf9, 0x9f, 0x7c,
    0xc9, 0xbb, 0xb2, 0x32, 0xaf, 0x63, 0xa0, 0x77, 0xa4, 0x80, 0xa3, 0x63, 0x3b, 0xee, 0x1e, 0xf6,
];

#[derive(Clone, Debug)]
pub struct PrivateSignetReceipt {
    deposit: CustodyInput,
    holder: AccountId,
    property: PropertyId,
    destination: [u8; 22],
    id: [u8; 32],
    book: PqsbChannelBook,
    issued: CanonicalTradeLayerStateRootV1,
    redeemed: Option<CanonicalTradeLayerStateRootV1>,
}

impl PrivateSignetReceipt {
    pub fn issue(
        deposit: CustodyInput,
        destination: [u8; 22],
        height: u64,
        block: [u8; 32],
    ) -> Result<Self, WhirSettlementError> {
        use WhirSettlementError::InvalidReceipt;
        if deposit.script_pubkey[..2] != [0, 32]
            || deposit.sats == 0
            || u128::from(deposit.sats) > MAX_MONEY_SATS
            || destination[..2] != [0, 20]
            || height == 0
            || block == [0; 32]
        {
            return Err(InvalidReceipt);
        }
        let property = PropertyId::try_from(164_u32).map_err(|_| InvalidReceipt)?;
        let holder = AccountId::try_from(crate::pqsb_vault::hex_lower(&destination).as_str())
            .map_err(|_| InvalidReceipt)?;
        let mut preimage = b"TL-RECEIPT-V1|signet-51|".to_vec();
        preimage.extend_from_slice(&SIGNET_GENESIS);
        deposit.push_outpoint(&mut preimage);
        preimage.extend_from_slice(&deposit.sats.to_le_bytes());
        preimage.extend_from_slice(&deposit.script_pubkey);
        preimage.extend_from_slice(&property.get().to_be_bytes());
        preimage.extend_from_slice(&destination);
        let id = sha256(&preimage);
        let mut book = PqsbChannelBook::new();
        book.credit_available(holder.clone(), property, u128::from(deposit.sats))?;
        let issued = CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
            &book,
            AdmissionNetwork::Testnet,
            SIGNET_GENESIS,
            height,
            block,
            &[id],
        )?;
        Ok(Self {
            deposit,
            holder,
            property,
            destination,
            id,
            book,
            issued,
            redeemed: None,
        })
    }

    pub fn redeem(
        &mut self,
        id: [u8; 32],
        height: u64,
        block: [u8; 32],
    ) -> Result<(), WhirSettlementError> {
        if self.redeemed.is_some()
            || self.id != id
            || self.issued.block_height.checked_add(1) != Some(height)
            || block == [0; 32]
            || block == self.issued.block_hash
        {
            return Err(WhirSettlementError::InvalidReceipt);
        }
        let mut book = self.book.clone();
        book.redeem_full_receipt(&self.holder, self.property, self.deposit.sats.into())?;
        let mut event = b"TL-REDEEM-V1|signet-51|".to_vec();
        event.extend_from_slice(&id);
        event.extend_from_slice(&self.issued.state_root());
        let redeemed = CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
            &book,
            AdmissionNetwork::Testnet,
            SIGNET_GENESIS,
            height,
            block,
            &[id, sha256(&event)],
        )?;
        self.redeemed = Some(redeemed);
        self.book = book;
        Ok(())
    }

    pub fn id(&self) -> [u8; 32] {
        self.id
    }
    pub fn state(&self) -> &CanonicalTradeLayerStateRootV1 {
        self.redeemed.as_ref().unwrap_or(&self.issued)
    }
    pub fn available(&self) -> u128 {
        self.book.available_atoms(&self.holder, self.property)
    }
    pub fn supply(&self) -> u128 {
        self.book
            .total_supply()
            .get(&self.property)
            .copied()
            .unwrap_or(0)
    }

    fn check_redemption(
        &self,
        spend: &RegtestSpendV2,
        stmt: &WhirOracleSettlementStatementV1,
    ) -> Result<(), WhirSettlementError> {
        use WhirSettlementError::InvalidReceipt;
        let next = self.redeemed.as_ref().ok_or(InvalidReceipt)?;
        let cp = &stmt.state_oracle_checkpoint;
        // One satoshi funds an explicitly non-standard OP_RETURN OP_NOP
        // marker. The guardian input covers the marker, fee and residual.
        let mut marker = vec![0x6a, 0x61, 0x20];
        marker.extend_from_slice(&self.id);
        if spend.inputs[0] != self.deposit
            || self.supply() != 0
            || self.available() != 0
            || cp.state_root_prev != self.issued.state_root()
            || cp.state_root_next != next.state_root()
            || cp.checkpoint_height != next.block_height
            || spend.checkpoint_block != next.block_hash
            || stmt.payouts.len() != 2
            || stmt.payouts[0].script_pubkey != self.destination
            || stmt.payouts[0].amount_sats != self.deposit.sats
            || stmt.payouts[1].amount_sats != 1
            || stmt.payouts[1].script_pubkey != marker
        {
            return Err(InvalidReceipt);
        }
        Ok(())
    }

    pub fn bind_withdrawal(
        &self,
        spend: &RegtestSpendV2,
        stmt: &WhirOracleSettlementStatementV1,
        height: u64,
        roots: ([u8; 32], [u8; 32]),
        proposed: &[u8],
    ) -> Result<[u8; 32], WhirSettlementError> {
        spend.bind_test_spend(stmt, height, roots, proposed, Some(self))
    }
}

/// Fixed-capacity limits matching the witness-independent V2 WHIR R1CS shapes.
pub const MAX_GENERAL_BLOCK_TXS: usize = 4;
pub const MAX_GENERAL_HOLDERS: usize = 4;
pub const MAX_GENERAL_RECEIPTS: usize = 4;
pub const SIGNET_GENERAL_PROPERTY_ID: u32 = 164;
pub const SIGNET_POW_LIMIT_BITS: u32 = 0x1e03_77ae;
pub const BLOCK_TX_BATCH_V2_DOMAIN: &[u8] = b"TL-BLOCK-TX-BATCH-V2|";
pub const REDEEM_V2_DOMAIN: &[u8] = b"TL-REDEEM-V2|signet-51|";

/// General TradeLayer operation parsed from one transaction in a Bitcoin block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GeneralSignetTxOp {
    /// Non-TradeLayer Bitcoin transaction (coinbase or ordinary BTC spend; no `"tl"` OP_RETURN).
    NonTl,
    /// Multi-holder transfer (`tlS2`) moving `amount_sats` from `sender` to `recipient`.
    Send {
        sender: [u8; 22],
        recipient: [u8; 22],
        amount_sats: u64,
    },
    /// Partial or full redemption (`tlR2`) burning `amount_sats` from `holder` against `receipt_id`.
    Redeem {
        holder: [u8; 22],
        receipt_id: [u8; 32],
        amount_sats: u64,
    },
    /// Protocol fee sink allocation (`tlF2`) moving `amount_sats` from `sender` to `fee_sinks[164]`.
    FeeSink { sender: [u8; 22], amount_sats: u64 },
    /// Additional receipt issuance (`tlI2`) inside a general block.
    Issue {
        receipt_id: [u8; 32],
        recipient: [u8; 22],
        amount_sats: u64,
    },
}

/// One transaction in block order for general TradeLayer block execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneralBlockTx {
    pub txid_display: [u8; 32],
    pub op: GeneralSignetTxOp,
}

/// Canonical 118-byte slot summary shared between `tl/block-inclusion/v2` and `tl/general-block-redemption/v2`.
pub fn encode_general_tx_slot(tx: Option<&GeneralBlockTx>) -> [u8; 118] {
    let mut out = [0u8; 118];
    let Some(tx) = tx else {
        return out;
    };
    out[0] = 1;
    out[2..34].copy_from_slice(&tx.txid_display);
    match &tx.op {
        GeneralSignetTxOp::NonTl => {
            out[1] = 0;
        }
        GeneralSignetTxOp::Send {
            sender,
            recipient,
            amount_sats,
        } => {
            out[1] = 1;
            out[34..56].copy_from_slice(sender);
            out[56..78].copy_from_slice(recipient);
            out[110..118].copy_from_slice(&amount_sats.to_le_bytes());
        }
        GeneralSignetTxOp::Redeem {
            holder,
            receipt_id,
            amount_sats,
        } => {
            out[1] = 2;
            out[34..56].copy_from_slice(holder);
            out[56..78].copy_from_slice(holder);
            out[78..110].copy_from_slice(receipt_id);
            out[110..118].copy_from_slice(&amount_sats.to_le_bytes());
        }
        GeneralSignetTxOp::FeeSink {
            sender,
            amount_sats,
        } => {
            out[1] = 3;
            out[34..56].copy_from_slice(sender);
            out[110..118].copy_from_slice(&amount_sats.to_le_bytes());
        }
        GeneralSignetTxOp::Issue {
            receipt_id,
            recipient,
            amount_sats,
        } => {
            out[1] = 4;
            out[56..78].copy_from_slice(recipient);
            out[78..110].copy_from_slice(receipt_id);
            out[110..118].copy_from_slice(&amount_sats.to_le_bytes());
        }
    }
    out
}

/// Canonical SHA-256 bridge commitment binding the ordered block transactions across proofs.
pub fn compute_block_tx_batch_digest(
    txs: &[GeneralBlockTx],
) -> Result<[u8; 32], WhirSettlementError> {
    if txs.is_empty()
        || txs.len() > MAX_GENERAL_BLOCK_TXS
        || !matches!(txs[0].op, GeneralSignetTxOp::NonTl)
    {
        return Err(WhirSettlementError::InvalidReceipt);
    }
    let mut buf =
        Vec::with_capacity(BLOCK_TX_BATCH_V2_DOMAIN.len() + 4 + MAX_GENERAL_BLOCK_TXS * 118);
    buf.extend_from_slice(BLOCK_TX_BATCH_V2_DOMAIN);
    buf.extend_from_slice(&(txs.len() as u32).to_le_bytes());
    for i in 0..MAX_GENERAL_BLOCK_TXS {
        buf.extend_from_slice(&encode_general_tx_slot(txs.get(i)));
    }
    Ok(sha256(&buf))
}

/// Deterministic V2 redemption event hash binding the receipt, txid, pre-root, and burned amount.
pub fn compute_redemption_event_v2(
    receipt_id: [u8; 32],
    txid_display: [u8; 32],
    prev_state_root: [u8; 32],
    amount_sats: u64,
) -> [u8; 32] {
    let mut preimage = Vec::with_capacity(REDEEM_V2_DOMAIN.len() + 32 + 32 + 32 + 8);
    preimage.extend_from_slice(REDEEM_V2_DOMAIN);
    preimage.extend_from_slice(&receipt_id);
    preimage.extend_from_slice(&txid_display);
    preimage.extend_from_slice(&prev_state_root);
    preimage.extend_from_slice(&amount_sats.to_le_bytes());
    sha256(&preimage)
}

/// Outcome of applying one general multi-tx TradeLayer block to [`PrivateSignetGeneralBook`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedGeneralBlock {
    pub pre_state: CanonicalTradeLayerStateRootV1,
    pub post_state: CanonicalTradeLayerStateRootV1,
    pub block_tx_batch_digest: [u8; 32],
    pub redemption_event: Option<[u8; 32]>,
    pub withdrawal_holder: Option<[u8; 22]>,
    pub withdrawal_amount_sats: u64,
    pub withdrawal_receipt_id: Option<[u8; 32]>,
}

/// Multi-holder, partial/full-redemption general TradeLayer state book for private challenge-51 Signet.
#[derive(Clone, Debug)]
pub struct PrivateSignetGeneralBook {
    deposit: CustodyInput,
    property: PropertyId,
    deposit_receipt_id: [u8; 32],
    book: PqsbChannelBook,
    receipts: BTreeSet<[u8; 32]>,
    current: CanonicalTradeLayerStateRootV1,
    last_block: Option<AppliedGeneralBlock>,
}

impl PrivateSignetGeneralBook {
    fn account_from_p2wpkh(spk: &[u8; 22]) -> Result<AccountId, WhirSettlementError> {
        if spk[..2] != [0, 20] {
            return Err(WhirSettlementError::InvalidReceipt);
        }
        AccountId::try_from(crate::pqsb_vault::hex_lower(spk).as_str())
            .map_err(|_| WhirSettlementError::InvalidReceipt)
    }

    /// Initializes the multi-holder book by issuing property-164 tokens for a confirmed PQSB deposit.
    pub fn issue_deposit(
        deposit: CustodyInput,
        initial_holder: [u8; 22],
        height: u64,
        block: [u8; 32],
    ) -> Result<Self, WhirSettlementError> {
        use WhirSettlementError::InvalidReceipt;
        if deposit.script_pubkey[..2] != [0, 32]
            || deposit.sats == 0
            || u128::from(deposit.sats) > MAX_MONEY_SATS
            || height == 0
            || block == [0; 32]
        {
            return Err(InvalidReceipt);
        }
        let property =
            PropertyId::try_from(SIGNET_GENERAL_PROPERTY_ID).map_err(|_| InvalidReceipt)?;
        let holder_acct = Self::account_from_p2wpkh(&initial_holder)?;
        let mut preimage = b"TL-RECEIPT-V1|signet-51|".to_vec();
        preimage.extend_from_slice(&SIGNET_GENESIS);
        deposit.push_outpoint(&mut preimage);
        preimage.extend_from_slice(&deposit.sats.to_le_bytes());
        preimage.extend_from_slice(&deposit.script_pubkey);
        preimage.extend_from_slice(&property.get().to_be_bytes());
        preimage.extend_from_slice(&initial_holder);
        let deposit_receipt_id = sha256(&preimage);
        let mut book = PqsbChannelBook::new();
        book.credit_available(holder_acct, property, u128::from(deposit.sats))?;
        let mut receipts = BTreeSet::new();
        receipts.insert(deposit_receipt_id);
        let current = CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
            &book,
            AdmissionNetwork::Testnet,
            SIGNET_GENESIS,
            height,
            block,
            &[deposit_receipt_id],
        )?;
        Ok(Self {
            deposit,
            property,
            deposit_receipt_id,
            book,
            receipts,
            current,
            last_block: None,
        })
    }

    /// Applies an ordered block of `1..=4` Bitcoin/TradeLayer transactions atomically.
    pub fn apply_general_block(
        &mut self,
        height: u64,
        block_hash: [u8; 32],
        txs: &[GeneralBlockTx],
    ) -> Result<AppliedGeneralBlock, WhirSettlementError> {
        use WhirSettlementError::InvalidReceipt;
        if self.current.block_height.checked_add(1) != Some(height)
            || block_hash == [0; 32]
            || block_hash == self.current.block_hash
            || txs.is_empty()
            || txs.len() > MAX_GENERAL_BLOCK_TXS
            || !matches!(txs[0].op, GeneralSignetTxOp::NonTl)
        {
            return Err(InvalidReceipt);
        }
        let mut seen_txids = BTreeSet::new();
        for tx in txs {
            if tx.txid_display == [0; 32] || !seen_txids.insert(tx.txid_display) {
                return Err(InvalidReceipt);
            }
        }
        let batch_digest = compute_block_tx_batch_digest(txs)?;
        let pre_state = self.current;
        let prev_root = pre_state.state_root();
        let mut staged_book = self.book.clone();
        let mut staged_receipts = self.receipts.clone();
        let mut redemption_event = None;
        let mut withdrawal_holder = None;
        let mut withdrawal_amount_sats = 0u64;
        let mut withdrawal_receipt_id = None;

        for tx in txs {
            match &tx.op {
                GeneralSignetTxOp::NonTl => {}
                GeneralSignetTxOp::Send {
                    sender,
                    recipient,
                    amount_sats,
                } => {
                    let from = Self::account_from_p2wpkh(sender)?;
                    let to = Self::account_from_p2wpkh(recipient)?;
                    staged_book.transfer_available(
                        &from,
                        &to,
                        self.property,
                        u128::from(*amount_sats),
                    )?;
                }
                GeneralSignetTxOp::Redeem {
                    holder,
                    receipt_id,
                    amount_sats,
                } => {
                    if redemption_event.is_some()
                        || !staged_receipts.contains(receipt_id)
                        || *amount_sats == 0
                    {
                        return Err(InvalidReceipt);
                    }
                    let holder_acct = Self::account_from_p2wpkh(holder)?;
                    staged_book.redeem_receipt_atoms(
                        &holder_acct,
                        self.property,
                        u128::from(*amount_sats),
                    )?;
                    let event = compute_redemption_event_v2(
                        *receipt_id,
                        tx.txid_display,
                        prev_root,
                        *amount_sats,
                    );
                    if !staged_receipts.insert(event) {
                        return Err(WhirSettlementError::DuplicateDepositReceipt(event));
                    }
                    redemption_event = Some(event);
                    withdrawal_holder = Some(*holder);
                    withdrawal_amount_sats = *amount_sats;
                    withdrawal_receipt_id = Some(*receipt_id);
                }
                GeneralSignetTxOp::FeeSink {
                    sender,
                    amount_sats,
                } => {
                    let from = Self::account_from_p2wpkh(sender)?;
                    staged_book.allocate_fee_sink(
                        &from,
                        self.property,
                        u128::from(*amount_sats),
                    )?;
                }
                GeneralSignetTxOp::Issue {
                    receipt_id,
                    recipient,
                    amount_sats,
                } => {
                    if *receipt_id == [0; 32] || !staged_receipts.insert(*receipt_id) {
                        return Err(InvalidReceipt);
                    }
                    let to = Self::account_from_p2wpkh(recipient)?;
                    staged_book.credit_available(to, self.property, u128::from(*amount_sats))?;
                }
            }
        }
        if staged_book.available_balances().len() > MAX_GENERAL_HOLDERS
            || staged_receipts.len() > MAX_GENERAL_RECEIPTS
        {
            return Err(InvalidReceipt);
        }
        let receipt_vec: Vec<[u8; 32]> = staged_receipts.iter().copied().collect();
        let post_state = CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
            &staged_book,
            AdmissionNetwork::Testnet,
            SIGNET_GENESIS,
            height,
            block_hash,
            &receipt_vec,
        )?;
        let applied = AppliedGeneralBlock {
            pre_state,
            post_state,
            block_tx_batch_digest: batch_digest,
            redemption_event,
            withdrawal_holder,
            withdrawal_amount_sats,
            withdrawal_receipt_id,
        };
        self.book = staged_book;
        self.receipts = staged_receipts;
        self.current = post_state;
        self.last_block = Some(applied.clone());
        Ok(applied)
    }

    pub fn deposit_receipt_id(&self) -> [u8; 32] {
        self.deposit_receipt_id
    }

    pub fn state(&self) -> &CanonicalTradeLayerStateRootV1 {
        &self.current
    }

    pub fn book(&self) -> &PqsbChannelBook {
        &self.book
    }

    pub fn receipts(&self) -> &BTreeSet<[u8; 32]> {
        &self.receipts
    }

    pub fn supply(&self) -> u128 {
        self.book
            .total_supply()
            .get(&self.property)
            .copied()
            .unwrap_or(0)
    }

    pub fn fee_sink(&self) -> u128 {
        self.book.fee_sink_atoms(self.property)
    }

    pub fn available_for_p2wpkh(&self, spk: &[u8; 22]) -> u128 {
        Self::account_from_p2wpkh(spk)
            .map(|acct| self.book.available_atoms(&acct, self.property))
            .unwrap_or(0)
    }

    pub fn last_block(&self) -> Option<&AppliedGeneralBlock> {
        self.last_block.as_ref()
    }

    /// Validates a partial or full L1 PQSB withdrawal against the latest general block's
    /// multi-holder redemption, enforcing exact 1:1 satoshi backing of all remaining supply
    /// in the fresh P2WSH PQSB residual vault.
    pub fn bind_general_withdrawal(
        &self,
        spend: &RegtestSpendV2,
        stmt: &WhirOracleSettlementStatementV1,
        live_tip_height: u64,
        roots: ([u8; 32], [u8; 32]),
        proposed: &[u8],
    ) -> Result<[u8; 32], WhirSettlementError> {
        use WhirSettlementError::*;
        let applied = self.last_block.as_ref().ok_or(InvalidReceipt)?;
        let event = applied.redemption_event.ok_or(InvalidReceipt)?;
        let holder = applied.withdrawal_holder.ok_or(InvalidReceipt)?;
        let paid = applied.withdrawal_amount_sats;
        if paid == 0 || paid > self.deposit.sats {
            return Err(InvalidReceipt);
        }
        let unredeemed_backing = u128::from(self.deposit.sats - paid);
        let cp = &stmt.state_oracle_checkpoint;
        let mut marker = vec![0x6a, 0x61, 0x20];
        marker.extend_from_slice(&event);
        if spend.inputs[0] != self.deposit
            || self.supply() != unredeemed_backing
            || cp.state_root_prev != applied.pre_state.state_root()
            || cp.state_root_next != applied.post_state.state_root()
            || cp.checkpoint_height != applied.post_state.block_height
            || spend.checkpoint_block != applied.post_state.block_hash
            || stmt.payouts.len() != 2
            || stmt.payouts[0].script_pubkey != holder
            || stmt.payouts[0].amount_sats != paid
            || stmt.payouts[1].amount_sats != 1
            || stmt.payouts[1].script_pubkey != marker
            || stmt.fee_sats != 2500
            || stmt.residual_sats < unredeemed_backing
        {
            return Err(InvalidReceipt);
        }
        let economic_digest = stmt.validate(live_tip_height, Some(roots.0), Some(roots.1))?;
        if cp.oracle_mode != StateOracleMode::MultiAttestorQuorum
            || cp.oracle_quorum_id != "tl-oracle-quorum-2of3-v1"
            || cp.freshness_max_blocks != 6
            || roots.0 == [0; 32]
            || roots.0 == roots.1
            || spend.checkpoint_block == [0; 32]
            || stmt.whir_program_id != "shz/espresso-release-pqgc05/v1"
            || stmt.soundness_regime != WhirSoundnessRegime::JohnsonBound
            || !stmt.timelocked_unwind
            || stmt.residual_profile != PqsbVaultProfile::SegWitP2wshTagsV1
            || stmt.residual_vault_id != spend.residual.as_str()
            || stmt.residual_sats == 0
            || !(500_000_000..1_036_870_912).contains(&spend.lock_time)
        {
            return Err(InvalidCustodyPolicy);
        }
        let funding = spend.private_signet_funding_root();
        let [a, b] = &spend.inputs;
        if (a.txid, a.vout) == (b.txid, b.vout)
            || a.script_pubkey == b.script_pubkey
            || spend.inputs.iter().any(|i| {
                i.sats == 0
                    || i.script_pubkey[..2] != [0, 32]
                    || i.script_pubkey == spend.residual.p2wsh_script_pubkey()
                    || stmt.payouts.iter().any(|o| {
                        o.script_pubkey == i.script_pubkey
                            || o.script_pubkey == spend.residual.p2wsh_script_pubkey()
                    })
            })
            || u128::from(a.sats) + u128::from(b.sats) != stmt.funding_total_sats
            || funding != stmt.funding_set_root
        {
            return Err(FundingMismatch);
        }
        if proposed != spend.unsigned_transaction(stmt) {
            return Err(TransactionMismatch);
        }
        let mut buf = b"TL-WHIR-ORACLE-SETTLEMENT-V2|signet-51|r1_f6_4_p16|ALL|".to_vec();
        buf.extend_from_slice(&economic_digest);
        buf.extend_from_slice(&spend.checkpoint_block);
        buf.extend_from_slice(&sha256(proposed));
        Ok(sha256(&buf))
    }
}
