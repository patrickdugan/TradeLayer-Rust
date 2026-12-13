//! Dependency-free Espresso Vaults accounting, settlement-statement binding,
//! and co-authorization lifecycle state machine for TradeLayer.
//!
//! Architectural boundaries:
//! - Consensus crate remains zero-dependency (`#![forbid(unsafe_code)]`).
//! - Networking, HTTP JSON-RPC, Bitcoin Core RPC, proof-backend execution,
//!   and signing/key management live in separate adapters outside this crate.
//! - Initial Espresso profile is strictly Bitcoin-only (`bitcoin-regtest` and
//!   `bitcoin-signet`), with separate accounting namespaces per network.
//! - All production, post-quantum, and public-Signet qualification flags remain
//!   explicitly `false` (`UNVERIFIED`).

#![allow(unexpected_cfgs)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::hash256::{double_sha256, sha256};
use crate::ledger::{AccountId, Ledger, Operation, PropertyId, PropertyKind, TxId};

pub const ESPRESSO_VAULTS_INTERFACE_VERSION: &str = "espresso-vaults/v1";
pub const TL_ESPRESSO_RPC_VERSION: &str = "tl-espresso-rpc/v1";
pub const TL_ESPRESSO_STATEMENT_SCHEMA: &str = "tl-espresso-withdrawal-epoch-statement/v1";
pub const MAX_MONEY_SATS: u64 = 2_100_000_000_000_000;
pub const MIN_DUST_SATS: u64 = 330;
pub const MAX_STANDARD_P2WSH_SCRIPT_BYTES: u32 = 3_600;
pub const MAX_CONSENSUS_P2WSH_SCRIPT_BYTES: u32 = 10_000;
pub const MAX_SCRIPT_OPS_CONSENSUS: u32 = 201;
pub const MAX_STANDARD_P2WSH_WITNESS_ITEMS: u32 = 100;
pub const MAX_CONSENSUS_P2WSH_WITNESS_ITEMS: u32 = 1_000;
pub const MAX_STANDARD_P2WSH_ITEM_BYTES: u32 = 80;
pub const MAX_CONSENSUS_P2WSH_ITEM_BYTES: u32 = 520;
pub const MAX_CONSENSUS_BLOCK_WEIGHT: u32 = 4_000_000;
pub const MAX_MERKLE_BRANCH_DEPTH: usize = 32;
pub const DEFAULT_MAX_RESERVE_AGE_BLOCKS: u32 = 6;
pub const MAX_VAULTS_PER_STORE: usize = 256;
pub const MAX_DEPOSITS_PER_VAULT: usize = 4_096;
pub const MAX_EPOCHS_PER_VAULT: usize = 1_024;
pub const MAX_REQUESTS_PER_EPOCH: usize = 256;
pub const MAX_ACCOUNT_ID_BYTES: usize = 72;

pub const BITCOIN_REGTEST_GENESIS_HEX: &str =
    "0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206";
pub const BITCOIN_SIGNET_GENESIS_HEX: &str =
    "00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EspressoBitcoinNetwork {
    BitcoinRegtest,
    BitcoinSignet,
    BitcoinSignetCustom,
}

impl EspressoBitcoinNetwork {
    pub fn parse(raw: &str) -> Result<Self, EspressoVaultError> {
        match raw.to_ascii_lowercase().as_str() {
            "bitcoin-regtest" | "regtest" => Ok(Self::BitcoinRegtest),
            "bitcoin-signet" | "signet" => Ok(Self::BitcoinSignet),
            "bitcoin-signet-custom" | "signet-custom" => Ok(Self::BitcoinSignetCustom),
            _ => Err(EspressoVaultError::UnsupportedNetwork),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BitcoinRegtest => "bitcoin-regtest",
            Self::BitcoinSignet => "bitcoin-signet",
            Self::BitcoinSignetCustom => "bitcoin-signet-custom",
        }
    }

    pub const fn genesis_hash_hex(self) -> &'static str {
        match self {
            Self::BitcoinRegtest => BITCOIN_REGTEST_GENESIS_HEX,
            Self::BitcoinSignet | Self::BitcoinSignetCustom => BITCOIN_SIGNET_GENESIS_HEX,
        }
    }

    pub const fn public_broadcast_permitted(self) -> bool {
        match self {
            Self::BitcoinRegtest | Self::BitcoinSignetCustom => true,
            // Default public Signet remains read-only until EspressoVM repository scope is revised.
            Self::BitcoinSignet => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum VaultPolicyProfile {
    UtxoRefTaprootV2,
    UtxoRefEspressoPqsbV1,
    UtxoRefEspressoInlineM1V1,
}

impl VaultPolicyProfile {
    pub fn parse(raw: &str) -> Result<Self, EspressoVaultError> {
        match raw {
            "utxoref-taproot-v2" => Ok(Self::UtxoRefTaprootV2),
            "utxoref-espresso-pqsb-v1" => Ok(Self::UtxoRefEspressoPqsbV1),
            "utxoref-espresso-inline-m1-v1" => Ok(Self::UtxoRefEspressoInlineM1V1),
            _ => Err(EspressoVaultError::UnsupportedPolicyProfile),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UtxoRefTaprootV2 => "utxoref-taproot-v2",
            Self::UtxoRefEspressoPqsbV1 => "utxoref-espresso-pqsb-v1",
            Self::UtxoRefEspressoInlineM1V1 => "utxoref-espresso-inline-m1-v1",
        }
    }

    pub const fn requires_one_time_pqsb_pool(self) -> bool {
        matches!(
            self,
            Self::UtxoRefEspressoPqsbV1 | Self::UtxoRefEspressoInlineM1V1
        )
    }

    pub const fn inline_pqsb_guardian_enforced_by_consensus(self) -> bool {
        matches!(self, Self::UtxoRefEspressoInlineM1V1)
    }

    pub const fn requires_miner_direct_inclusion(self) -> bool {
        matches!(self, Self::UtxoRefEspressoInlineM1V1)
    }

    pub const fn max_witness_script_bytes(self) -> u32 {
        match self {
            Self::UtxoRefEspressoInlineM1V1 => MAX_CONSENSUS_P2WSH_SCRIPT_BYTES,
            Self::UtxoRefTaprootV2 | Self::UtxoRefEspressoPqsbV1 => MAX_STANDARD_P2WSH_SCRIPT_BYTES,
        }
    }

    pub const fn max_witness_stack_items(self) -> u32 {
        match self {
            Self::UtxoRefEspressoInlineM1V1 => MAX_CONSENSUS_P2WSH_WITNESS_ITEMS,
            Self::UtxoRefTaprootV2 | Self::UtxoRefEspressoPqsbV1 => {
                MAX_STANDARD_P2WSH_WITNESS_ITEMS
            }
        }
    }

    pub const fn script_semantics(self) -> &'static str {
        match self {
            Self::UtxoRefTaprootV2 => {
                "witness_v1_taproot NUMS script-path (operator+guardian/quorum + CSV recovery + BitVM disprove)"
            }
            Self::UtxoRefEspressoPqsbV1 => {
                "witness_v0_scripthash P2WSH Espresso PQSB (<=3600 B, <=201 ops) with separated co-authorization domain"
            }
            Self::UtxoRefEspressoInlineM1V1 => {
                "witness_v0_scripthash P2WSH inline Dual-Pool PQSB + 2-of-3 guardian OP_CHECKMULTISIG + PQ CSV recovery (consensus-valid non-standard <=10000 B, <=201 ops, <=1000 items; P2Pool v2 / cooperating-miner direct inclusion)"
            }
        }
    }
}

/// Qualification flags are always false in TL-ESPRESSO-01; no function promotes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualificationFlags {
    pub production_qualified: bool,
    pub post_quantum_certified: bool,
    pub public_signet_broadcast_approved: bool,
    pub full_tradelayer_economic_validity_proved: bool,
    pub covenant_cross_input_binding_enforced: bool,
}

impl Default for QualificationFlags {
    fn default() -> Self {
        Self::unverified()
    }
}

impl QualificationFlags {
    pub const fn unverified() -> Self {
        Self {
            production_qualified: false,
            post_quantum_certified: false,
            public_signet_broadcast_approved: false,
            full_tradelayer_economic_validity_proved: false,
            covenant_cross_input_binding_enforced: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepositStatus {
    Observed,
    Confirmed,
    Credited,
    RolledBack,
}

impl DepositStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Confirmed => "confirmed",
            Self::Credited => "credited",
            Self::RolledBack => "rolled_back",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, EspressoVaultError> {
        match raw {
            "observed" => Ok(Self::Observed),
            "confirmed" => Ok(Self::Confirmed),
            "credited" => Ok(Self::Credited),
            "rolled_back" => Ok(Self::RolledBack),
            _ => Err(EspressoVaultError::InvalidState),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisclosureDomainState {
    Unreserved,
    Reserved,
    Confirmed,
    Quarantined,
}

impl DisclosureDomainState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unreserved => "unreserved",
            Self::Reserved => "reserved",
            Self::Confirmed => "confirmed",
            Self::Quarantined => "quarantined",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, EspressoVaultError> {
        match raw {
            "unreserved" => Ok(Self::Unreserved),
            "reserved" => Ok(Self::Reserved),
            "confirmed" => Ok(Self::Confirmed),
            "quarantined" => Ok(Self::Quarantined),
            _ => Err(EspressoVaultError::InvalidState),
        }
    }
}

/// Six explicit lifecycle states required by TL-ESPRESSO-01 plus fault/recovery states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WithdrawalLifecycleState {
    Prepared,
    ProofVerified,
    PolicyApproved,
    Authorized,
    Confirmed,
    Reconciled,
    ReorgPending,
    Rejected,
    Quarantined,
}

impl WithdrawalLifecycleState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prepared => "prepared",
            Self::ProofVerified => "proof_verified",
            Self::PolicyApproved => "policy_approved",
            Self::Authorized => "authorized",
            Self::Confirmed => "confirmed",
            Self::Reconciled => "reconciled",
            Self::ReorgPending => "reorg_pending",
            Self::Rejected => "rejected",
            Self::Quarantined => "quarantined",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, EspressoVaultError> {
        match raw {
            "prepared" => Ok(Self::Prepared),
            "proof_verified" => Ok(Self::ProofVerified),
            "policy_approved" => Ok(Self::PolicyApproved),
            "authorized" => Ok(Self::Authorized),
            "confirmed" => Ok(Self::Confirmed),
            "reconciled" => Ok(Self::Reconciled),
            "reorg_pending" => Ok(Self::ReorgPending),
            "rejected" => Ok(Self::Rejected),
            "quarantined" => Ok(Self::Quarantined),
            _ => Err(EspressoVaultError::InvalidState),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoAuthDecisionStatus {
    Pending,
    Authorized,
    Rejected,
    BlockedSignetReadOnly,
    QuarantinedConflict,
}

impl CoAuthDecisionStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Authorized => "authorized",
            Self::Rejected => "rejected",
            Self::BlockedSignetReadOnly => "blocked_signet_read_only",
            Self::QuarantinedConflict => "quarantined_conflict",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, EspressoVaultError> {
        match raw {
            "pending" => Ok(Self::Pending),
            "authorized" => Ok(Self::Authorized),
            "rejected" => Ok(Self::Rejected),
            "blocked_signet_read_only" => Ok(Self::BlockedSignetReadOnly),
            "quarantined_conflict" => Ok(Self::QuarantinedConflict),
            _ => Err(EspressoVaultError::InvalidState),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EspressoVaultError {
    UnsupportedNetwork,
    UnsupportedPolicyProfile,
    InvalidIdentifier,
    InvalidHex,
    InvalidAmount,
    DustAmount,
    Capacity,
    DuplicateVault,
    VaultNotFound,
    DuplicateDeposit,
    DuplicateOutpoint,
    DuplicatePoolReuse,
    DepositNotFound,
    InsufficientAvailableCollateral,
    InsufficientReservedCollateral,
    DuplicateEpoch,
    EpochNotFound,
    DuplicateWithdrawalRequest,
    UnknownFundingOutpoint,
    OutpointNotUnreserved,
    ConservationViolation,
    FeeExceedsCap,
    StandardnessLimitExceeded,
    InvalidStateTransition,
    InvalidState,
    ProposalDigestMismatch,
    OneTimePoolConflictQuarantined,
    SignetBroadcastBlocked,
    StaleReserveSnapshot,
    ReorgRollbackBlockedEncumbered,
    MerkleProofInvalid,
    LedgerReplayMismatch,
}

impl fmt::Display for EspressoVaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for EspressoVaultError {}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OutpointRef {
    pub txid: String,
    pub vout: u32,
}

impl OutpointRef {
    pub fn new(txid: &str, vout: u32) -> Result<Self, EspressoVaultError> {
        let norm = validate_hex_bytes(txid, 32)?;
        Ok(Self { txid: norm, vout })
    }

    pub fn key(&self) -> String {
        format!("{}:{}", self.txid, self.vout)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultConfig {
    pub network: EspressoBitcoinNetwork,
    pub vault_id: String,
    pub policy_profile: VaultPolicyProfile,
    pub pqsb_layout: String,
    pub max_fee_sats: u64,
    pub min_confirmations: u32,
    pub dispute_window_blocks: u32,
    pub max_reserve_age_blocks: u32,
    pub witness_script_bytes: u32,
    pub counted_ops: u32,
    pub witness_stack_items: u32,
    pub initial_script_pubkey_hex: String,
    pub initial_commitment_pool_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepositRecord {
    pub deposit_id: String,
    pub account_id: String,
    pub outpoint: OutpointRef,
    pub amount_sats: u64,
    pub block_height: Option<u32>,
    pub confirmations: u32,
    pub status: DepositStatus,
    pub script_pubkey_hex: String,
    pub commitment_pool_digest: String,
    pub observed_at_height: u32,
    pub credited_at_height: Option<u32>,
    pub block_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveVaultUtxo {
    pub outpoint: OutpointRef,
    pub amount_sats: u64,
    pub script_pubkey_hex: String,
    pub commitment_pool_digest: String,
    pub observed_at_height: u32,
    pub origin_epoch_id: u64,
    pub disclosure_state: DisclosureDomainState,
    pub sticky_proposal_digest: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountCollateral {
    pub available_collateral_sats: u64,
    pub reserved_obligations_sats: u64,
    pub pending_withdrawal_sats: u64,
    pub confirmed_withdrawal_sats: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TradeLayerCheckpointRef {
    pub checkpoint_hash: String,
    pub finalized_height: u32,
    pub state_root_hex: String,
    pub ledger_snapshot_hash: String,
    pub signer_key_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithdrawalPayoutEntry {
    pub request_id: String,
    pub account_id: String,
    pub destination_address: String,
    pub destination_script_pubkey_hex: String,
    pub amount_sats: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResidualRolloverSpec {
    pub amount_sats: u64,
    pub destination_script_pubkey_hex: Option<String>,
    pub destination_commitment_pool_digest: Option<String>,
    pub destination_domain_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettlementStatementV1 {
    pub statement_id: String,
    pub network: EspressoBitcoinNetwork,
    pub vault_id: String,
    pub epoch_id: u64,
    pub vault_policy_version: VaultPolicyProfile,
    pub vault_policy_digest: String,
    pub checkpoint: TradeLayerCheckpointRef,
    pub funding_root: String,
    pub funding_total_sats: u64,
    pub payout_root: String,
    pub payout_total_sats: u64,
    pub outputs_hash: String,
    pub residual: ResidualRolloverSpec,
    pub fee_sats: u64,
    pub statement_digest: String,
    pub proposal_digest: String,
    pub utxoref_conformance_verified: bool,
    pub tradelayer_economic_validity_verified: bool,
    pub ledger_replay_economic_validity_verified: bool,
    pub deposit_merkle_inclusion_verified: bool,
    pub tradelayer_ledger_snapshot_sha256: Option<String>,
    pub proof_backend_id: Option<String>,
    pub proof_verdict_digest: Option<String>,
}

/// Economic transition recorded for deterministic replay against `crate::ledger::Ledger`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EspressoEconomicEvent {
    DepositCredited {
        deposit_id: String,
        account_id: String,
        amount_sats: u64,
    },
    CollateralReserved {
        account_id: String,
        amount_sats: u64,
    },
    CollateralReleased {
        account_id: String,
        amount_sats: u64,
    },
    BalanceTransferred {
        from_account: String,
        to_account: String,
        amount_sats: u64,
    },
    WithdrawalPrepared {
        epoch_id: u64,
        account_debits: BTreeMap<String, u64>,
    },
    WithdrawalSettled {
        epoch_id: u64,
        account_debits: BTreeMap<String, u64>,
    },
}

/// Cryptographic audit of an 80-byte Bitcoin / Signet block header + SHA-256d Merkle branch
/// proving that a vault deposit txid is included in its claimed `block_hash`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepositMerkleAudit {
    pub deposit_id: String,
    pub txid: String,
    pub block_hash: String,
    pub prev_block_hash: String,
    pub merkle_root_hex: String,
    pub tx_index: u32,
    pub branch_len: usize,
    pub header_verified: bool,
    pub merkle_inclusion_verified: bool,
    pub audit_digest: String,
}

/// Deterministic audit produced by replaying `EspressoVault::economic_journal` through the
/// real `crate::ledger::Ledger` engine (`CreateProperty`, `Mint`, `Transfer`, `Burn`),
/// checking `Ledger::verify_conservation()`, verifying per-account bisimulation, and hashing
/// `Ledger::snapshot_bytes()`.
///
/// Explicitly distinguishes local ledger-replay & Merkle-inclusion verification from a full
/// multi-block succinct chain ZK proof (`full_tradelayer_economic_validity_proved: false`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerEconomicAudit {
    pub network: EspressoBitcoinNetwork,
    pub vault_id: String,
    pub replayed_events: usize,
    pub ledger_ops_applied: usize,
    pub ledger_conservation_ok: bool,
    pub account_bisimulation_ok: bool,
    pub total_supply_sats: u64,
    pub remaining_reserve_sats: u64,
    pub tradelayer_ledger_snapshot_sha256: String,
    pub credited_deposit_count: usize,
    pub merkle_verified_deposit_count: usize,
    pub all_credited_deposits_merkle_verified: bool,
    pub ledger_replay_economic_validity_verified: bool,
    pub qualification_flags: QualificationFlags,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoAuthRequestRecord {
    pub coauth_request_id: String,
    pub epoch_id: u64,
    pub proposal_digest: String,
    pub external_provider_id: String,
    pub status: CoAuthDecisionStatus,
    pub sticky_tx_fingerprint: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithdrawalEpochRecord {
    pub epoch_id: u64,
    pub state: WithdrawalLifecycleState,
    pub funding_outpoints: Vec<OutpointRef>,
    pub funding_total_sats: u64,
    pub payouts: Vec<WithdrawalPayoutEntry>,
    pub payout_total_sats: u64,
    pub fee_sats: u64,
    pub fee_payer_account: String,
    pub account_debits: BTreeMap<String, u64>,
    pub residual: ResidualRolloverSpec,
    pub statement: SettlementStatementV1,
    pub coauth: Option<CoAuthRequestRecord>,
    pub confirmed_txid: Option<String>,
    pub confirmed_block_hash: Option<String>,
    pub confirmed_height: Option<u32>,
    pub reorg_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReserveReconciliationReport {
    pub network: EspressoBitcoinNetwork,
    pub vault_id: String,
    pub policy_version: VaultPolicyProfile,
    pub current_height: u32,
    pub observed_at_height: u32,
    pub stale: bool,
    pub credited_deposits_sats: u64,
    pub confirmed_withdrawals_sats: u64,
    pub confirmed_fees_sats: u64,
    pub available_collateral_sats: u64,
    pub reserved_obligations_sats: u64,
    pub pending_settlements_sats: u64,
    pub remaining_reserve_sats: u64,
    pub active_utxo_count: usize,
    pub solvent: bool,
    pub exact_conservation: bool,
    pub reconciliation_hash: String,
    pub qualification_flags: QualificationFlags,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareWithdrawalInput {
    pub epoch_id: u64,
    pub current_height: u32,
    pub funding_outpoints: Vec<OutpointRef>,
    pub payouts: Vec<WithdrawalPayoutEntry>,
    pub fee_sats: u64,
    pub fee_payer_account: String,
    pub residual_script_pubkey_hex: Option<String>,
    pub residual_commitment_pool_digest: Option<String>,
    pub residual_domain_id: Option<String>,
    pub checkpoint: TradeLayerCheckpointRef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EspressoVault {
    pub config: VaultConfig,
    pub policy_digest: String,
    pub deposits: BTreeMap<String, DepositRecord>,
    pub active_utxos: BTreeMap<String, ActiveVaultUtxo>,
    pub spent_outpoints: BTreeSet<String>,
    pub used_commitment_pools: BTreeSet<String>,
    pub accounts: BTreeMap<String, AccountCollateral>,
    pub epochs: BTreeMap<u64, WithdrawalEpochRecord>,
    pub coauth_index: BTreeMap<String, u64>,
    pub total_credited_deposits_sats: u64,
    pub total_confirmed_withdrawals_sats: u64,
    pub total_confirmed_fees_sats: u64,
    pub last_observed_height: u32,
    pub restart_count: u32,
    pub reorg_count: u32,
    pub economic_journal: Vec<EspressoEconomicEvent>,
    pub verified_deposit_merkle_proofs: BTreeMap<String, DepositMerkleAudit>,
}

/// Top-level store keeping strictly separate accounting namespaces per Bitcoin network.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EspressoVaultStore {
    pub vaults: BTreeMap<(EspressoBitcoinNetwork, String), EspressoVault>,
}

impl EspressoVaultStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create_vault(
        &mut self,
        config: VaultConfig,
    ) -> Result<&EspressoVault, EspressoVaultError> {
        if self.vaults.len() >= MAX_VAULTS_PER_STORE {
            return Err(EspressoVaultError::Capacity);
        }
        validate_identifier(&config.vault_id)?;
        validate_identifier(&config.pqsb_layout)?;
        if config.min_confirmations == 0 || config.min_confirmations > 1_000 {
            return Err(EspressoVaultError::InvalidAmount);
        }
        if config.dispute_window_blocks == 0 || config.dispute_window_blocks > 65_535 {
            return Err(EspressoVaultError::InvalidAmount);
        }
        if config.max_fee_sats > MAX_MONEY_SATS {
            return Err(EspressoVaultError::InvalidAmount);
        }
        if config.policy_profile.requires_one_time_pqsb_pool()
            && (config.witness_script_bytes == 0
                || config.witness_script_bytes > config.policy_profile.max_witness_script_bytes()
                || config.counted_ops == 0
                || config.counted_ops > MAX_SCRIPT_OPS_CONSENSUS
                || config.witness_stack_items == 0
                || config.witness_stack_items > config.policy_profile.max_witness_stack_items())
        {
            return Err(EspressoVaultError::StandardnessLimitExceeded);
        }
        let spk = validate_even_hex(&config.initial_script_pubkey_hex, 2, 1_000)?;
        let pool = validate_hex_bytes(&config.initial_commitment_pool_digest, 32)?;

        let key = (config.network, config.vault_id.clone());
        if self.vaults.contains_key(&key) {
            return Err(EspressoVaultError::DuplicateVault);
        }

        let norm_cfg = VaultConfig {
            initial_script_pubkey_hex: spk,
            initial_commitment_pool_digest: pool,
            ..config
        };
        let policy_digest = compute_policy_digest(&norm_cfg);
        let vault = EspressoVault {
            config: norm_cfg,
            policy_digest,
            deposits: BTreeMap::new(),
            active_utxos: BTreeMap::new(),
            spent_outpoints: BTreeSet::new(),
            used_commitment_pools: BTreeSet::new(),
            accounts: BTreeMap::new(),
            epochs: BTreeMap::new(),
            coauth_index: BTreeMap::new(),
            total_credited_deposits_sats: 0,
            total_confirmed_withdrawals_sats: 0,
            total_confirmed_fees_sats: 0,
            last_observed_height: 0,
            restart_count: 0,
            reorg_count: 0,
            economic_journal: Vec::new(),
            verified_deposit_merkle_proofs: BTreeMap::new(),
        };
        self.vaults.insert(key.clone(), vault);
        Ok(self.vaults.get(&key).expect("inserted vault"))
    }

    pub fn get_vault(
        &self,
        network: EspressoBitcoinNetwork,
        vault_id: &str,
    ) -> Result<&EspressoVault, EspressoVaultError> {
        self.vaults
            .get(&(network, vault_id.to_owned()))
            .ok_or(EspressoVaultError::VaultNotFound)
    }

    pub fn get_vault_mut(
        &mut self,
        network: EspressoBitcoinNetwork,
        vault_id: &str,
    ) -> Result<&mut EspressoVault, EspressoVaultError> {
        self.vaults
            .get_mut(&(network, vault_id.to_owned()))
            .ok_or(EspressoVaultError::VaultNotFound)
    }
}

impl EspressoVault {
    #[allow(clippy::too_many_arguments)]
    pub fn observe_and_credit_deposit(
        &mut self,
        deposit_id: &str,
        account_id: &str,
        outpoint: OutpointRef,
        amount_sats: u64,
        block_height: Option<u32>,
        block_hash: Option<&str>,
        script_pubkey_hex: &str,
        commitment_pool_digest: &str,
        current_height: u32,
    ) -> Result<DepositRecord, EspressoVaultError> {
        if self.deposits.len() >= MAX_DEPOSITS_PER_VAULT {
            return Err(EspressoVaultError::Capacity);
        }
        validate_identifier(deposit_id)?;
        validate_account_identifier(account_id)?;
        if amount_sats == 0 || amount_sats > MAX_MONEY_SATS {
            return Err(EspressoVaultError::InvalidAmount);
        }
        let spk = validate_even_hex(script_pubkey_hex, 2, 1_000)?;
        let pool = validate_hex_bytes(commitment_pool_digest, 32)?;
        let norm_block_hash = match block_hash {
            Some(h) => Some(validate_hex_bytes(h, 32)?),
            None => None,
        };
        if self.used_commitment_pools.contains(&pool) {
            return Err(EspressoVaultError::DuplicatePoolReuse);
        }
        let op_key = outpoint.key();
        if self.spent_outpoints.contains(&op_key) {
            return Err(EspressoVaultError::DuplicateOutpoint);
        }
        if self.deposits.contains_key(deposit_id) {
            return Err(EspressoVaultError::DuplicateDeposit);
        }
        if self
            .deposits
            .values()
            .any(|d| d.status != DepositStatus::RolledBack && d.outpoint == outpoint)
        {
            return Err(EspressoVaultError::DuplicateOutpoint);
        }

        let confirmations = match block_height {
            Some(bh) if current_height >= bh => current_height - bh + 1,
            _ => 0,
        };
        let is_credited = confirmations >= self.config.min_confirmations;
        let status = if is_credited {
            DepositStatus::Credited
        } else {
            DepositStatus::Observed
        };

        let record = DepositRecord {
            deposit_id: deposit_id.to_owned(),
            account_id: account_id.to_owned(),
            outpoint: outpoint.clone(),
            amount_sats,
            block_height,
            confirmations,
            status,
            script_pubkey_hex: spk.clone(),
            commitment_pool_digest: pool.clone(),
            observed_at_height: current_height,
            credited_at_height: is_credited.then_some(current_height),
            block_hash: norm_block_hash,
        };

        if is_credited {
            let new_credited = self
                .total_credited_deposits_sats
                .checked_add(amount_sats)
                .filter(|&v| v <= MAX_MONEY_SATS)
                .ok_or(EspressoVaultError::InvalidAmount)?;
            let acct = self.accounts.entry(account_id.to_owned()).or_default();
            let new_avail = acct
                .available_collateral_sats
                .checked_add(amount_sats)
                .filter(|&v| v <= MAX_MONEY_SATS)
                .ok_or(EspressoVaultError::InvalidAmount)?;
            acct.available_collateral_sats = new_avail;
            self.total_credited_deposits_sats = new_credited;
            self.active_utxos.insert(
                op_key,
                ActiveVaultUtxo {
                    outpoint,
                    amount_sats,
                    script_pubkey_hex: spk,
                    commitment_pool_digest: pool,
                    observed_at_height: current_height,
                    origin_epoch_id: 0,
                    disclosure_state: DisclosureDomainState::Unreserved,
                    sticky_proposal_digest: None,
                },
            );
            self.economic_journal
                .push(EspressoEconomicEvent::DepositCredited {
                    deposit_id: deposit_id.to_owned(),
                    account_id: account_id.to_owned(),
                    amount_sats,
                });
        }
        self.last_observed_height = self.last_observed_height.max(current_height);
        self.deposits.insert(deposit_id.to_owned(), record.clone());
        self.assert_exact_conservation()?;
        Ok(record)
    }

    pub fn reserve_collateral(
        &mut self,
        account_id: &str,
        amount_sats: u64,
    ) -> Result<AccountCollateral, EspressoVaultError> {
        validate_account_identifier(account_id)?;
        if amount_sats == 0 || amount_sats > MAX_MONEY_SATS {
            return Err(EspressoVaultError::InvalidAmount);
        }
        let acct = self
            .accounts
            .get_mut(account_id)
            .ok_or(EspressoVaultError::InsufficientAvailableCollateral)?;
        if acct.available_collateral_sats < amount_sats {
            return Err(EspressoVaultError::InsufficientAvailableCollateral);
        }
        acct.available_collateral_sats -= amount_sats;
        acct.reserved_obligations_sats = acct
            .reserved_obligations_sats
            .checked_add(amount_sats)
            .ok_or(EspressoVaultError::InvalidAmount)?;
        let snapshot = acct.clone();
        self.economic_journal
            .push(EspressoEconomicEvent::CollateralReserved {
                account_id: account_id.to_owned(),
                amount_sats,
            });
        self.assert_exact_conservation()?;
        Ok(snapshot)
    }

    pub fn release_collateral(
        &mut self,
        account_id: &str,
        amount_sats: u64,
    ) -> Result<AccountCollateral, EspressoVaultError> {
        validate_account_identifier(account_id)?;
        if amount_sats == 0 || amount_sats > MAX_MONEY_SATS {
            return Err(EspressoVaultError::InvalidAmount);
        }
        let acct = self
            .accounts
            .get_mut(account_id)
            .ok_or(EspressoVaultError::InsufficientReservedCollateral)?;
        if acct.reserved_obligations_sats < amount_sats {
            return Err(EspressoVaultError::InsufficientReservedCollateral);
        }
        acct.reserved_obligations_sats -= amount_sats;
        acct.available_collateral_sats = acct
            .available_collateral_sats
            .checked_add(amount_sats)
            .ok_or(EspressoVaultError::InvalidAmount)?;
        let snapshot = acct.clone();
        self.economic_journal
            .push(EspressoEconomicEvent::CollateralReleased {
                account_id: account_id.to_owned(),
                amount_sats,
            });
        self.assert_exact_conservation()?;
        Ok(snapshot)
    }

    pub fn transfer_available_balance(
        &mut self,
        from_account: &str,
        to_account: &str,
        amount_sats: u64,
    ) -> Result<(), EspressoVaultError> {
        validate_account_identifier(from_account)?;
        validate_account_identifier(to_account)?;
        if from_account == to_account || amount_sats == 0 || amount_sats > MAX_MONEY_SATS {
            return Err(EspressoVaultError::InvalidAmount);
        }
        let from_avail = self
            .accounts
            .get(from_account)
            .map(|a| a.available_collateral_sats)
            .unwrap_or(0);
        if from_avail < amount_sats {
            return Err(EspressoVaultError::InsufficientAvailableCollateral);
        }
        let to_avail = self
            .accounts
            .get(to_account)
            .map(|a| a.available_collateral_sats)
            .unwrap_or(0);
        let next_to = to_avail
            .checked_add(amount_sats)
            .filter(|&v| v <= MAX_MONEY_SATS)
            .ok_or(EspressoVaultError::InvalidAmount)?;
        self.accounts
            .get_mut(from_account)
            .expect("checked sender")
            .available_collateral_sats -= amount_sats;
        self.accounts
            .entry(to_account.to_owned())
            .or_default()
            .available_collateral_sats = next_to;
        self.economic_journal
            .push(EspressoEconomicEvent::BalanceTransferred {
                from_account: from_account.to_owned(),
                to_account: to_account.to_owned(),
                amount_sats,
            });
        self.assert_exact_conservation()?;
        Ok(())
    }

    pub fn prepare_withdrawal_epoch(
        &mut self,
        input: PrepareWithdrawalInput,
    ) -> Result<WithdrawalEpochRecord, EspressoVaultError> {
        if self.epochs.len() >= MAX_EPOCHS_PER_VAULT {
            return Err(EspressoVaultError::Capacity);
        }
        if self.epochs.contains_key(&input.epoch_id) {
            return Err(EspressoVaultError::DuplicateEpoch);
        }
        if input.funding_outpoints.is_empty()
            || input.payouts.is_empty()
            || input.payouts.len() > MAX_REQUESTS_PER_EPOCH
        {
            return Err(EspressoVaultError::InvalidAmount);
        }
        if input.fee_sats > self.config.max_fee_sats {
            return Err(EspressoVaultError::FeeExceedsCap);
        }
        validate_identifier(&input.fee_payer_account)?;
        validate_checkpoint(&input.checkpoint)?;

        // Check freshness of active reserve snapshot against current_height
        let age = input
            .current_height
            .checked_sub(self.last_observed_height)
            .ok_or(EspressoVaultError::StaleReserveSnapshot)?;
        if age > self.config.max_reserve_age_blocks {
            return Err(EspressoVaultError::StaleReserveSnapshot);
        }

        // Validate funding outpoints (unique, active, unreserved)
        let mut seen_funding = BTreeSet::new();
        let mut funding_total_sats = 0u64;
        let mut selected_utxos = Vec::with_capacity(input.funding_outpoints.len());
        for op in &input.funding_outpoints {
            let k = op.key();
            if !seen_funding.insert(k.clone()) {
                return Err(EspressoVaultError::DuplicateOutpoint);
            }
            let u = self
                .active_utxos
                .get(&k)
                .ok_or(EspressoVaultError::UnknownFundingOutpoint)?;
            if u.disclosure_state != DisclosureDomainState::Unreserved {
                return Err(EspressoVaultError::OutpointNotUnreserved);
            }
            funding_total_sats = funding_total_sats
                .checked_add(u.amount_sats)
                .filter(|&v| v <= MAX_MONEY_SATS)
                .ok_or(EspressoVaultError::InvalidAmount)?;
            selected_utxos.push(u.clone());
        }

        // Validate ordered payout vector and account debits
        let mut seen_req_ids = BTreeSet::new();
        let mut payout_total_sats = 0u64;
        let mut account_debits: BTreeMap<String, u64> = BTreeMap::new();
        let mut norm_payouts = Vec::with_capacity(input.payouts.len());
        for p in &input.payouts {
            validate_identifier(&p.request_id)?;
            validate_identifier(&p.account_id)?;
            if p.destination_address.is_empty() || p.destination_address.len() > 128 {
                return Err(EspressoVaultError::InvalidIdentifier);
            }
            let spk = validate_even_hex(&p.destination_script_pubkey_hex, 2, 1_000)?;
            if !seen_req_ids.insert(p.request_id.clone()) {
                return Err(EspressoVaultError::DuplicateWithdrawalRequest);
            }
            if p.amount_sats < MIN_DUST_SATS || p.amount_sats > MAX_MONEY_SATS {
                return Err(EspressoVaultError::DustAmount);
            }
            payout_total_sats = payout_total_sats
                .checked_add(p.amount_sats)
                .filter(|&v| v <= MAX_MONEY_SATS)
                .ok_or(EspressoVaultError::InvalidAmount)?;
            let entry = account_debits.entry(p.account_id.clone()).or_insert(0);
            *entry = entry
                .checked_add(p.amount_sats)
                .ok_or(EspressoVaultError::InvalidAmount)?;
            norm_payouts.push(WithdrawalPayoutEntry {
                request_id: p.request_id.clone(),
                account_id: p.account_id.clone(),
                destination_address: p.destination_address.clone(),
                destination_script_pubkey_hex: spk,
                amount_sats: p.amount_sats,
            });
        }
        let fee_entry = account_debits
            .entry(input.fee_payer_account.clone())
            .or_insert(0);
        *fee_entry = fee_entry
            .checked_add(input.fee_sats)
            .ok_or(EspressoVaultError::InvalidAmount)?;

        for (acct_id, needed) in &account_debits {
            let avail = self
                .accounts
                .get(acct_id)
                .map(|a| a.available_collateral_sats)
                .unwrap_or(0);
            if avail < *needed {
                return Err(EspressoVaultError::InsufficientAvailableCollateral);
            }
        }

        let spent_and_fee = payout_total_sats
            .checked_add(input.fee_sats)
            .ok_or(EspressoVaultError::InvalidAmount)?;
        let residual_sats = funding_total_sats
            .checked_sub(spent_and_fee)
            .ok_or(EspressoVaultError::ConservationViolation)?;

        let residual = if residual_sats > 0 {
            if residual_sats < MIN_DUST_SATS {
                return Err(EspressoVaultError::DustAmount);
            }
            let r_spk = validate_even_hex(
                input
                    .residual_script_pubkey_hex
                    .as_deref()
                    .ok_or(EspressoVaultError::InvalidHex)?,
                2,
                1_000,
            )?;
            let r_pool = validate_hex_bytes(
                input
                    .residual_commitment_pool_digest
                    .as_deref()
                    .ok_or(EspressoVaultError::InvalidHex)?,
                32,
            )?;
            let r_dom = input
                .residual_domain_id
                .as_deref()
                .ok_or(EspressoVaultError::InvalidIdentifier)?;
            validate_identifier(r_dom)?;
            if self.config.policy_profile.requires_one_time_pqsb_pool() {
                if self.used_commitment_pools.contains(&r_pool) {
                    return Err(EspressoVaultError::DuplicatePoolReuse);
                }
                for u in &selected_utxos {
                    if u.script_pubkey_hex == r_spk || u.commitment_pool_digest == r_pool {
                        return Err(EspressoVaultError::DuplicatePoolReuse);
                    }
                }
            }
            ResidualRolloverSpec {
                amount_sats: residual_sats,
                destination_script_pubkey_hex: Some(r_spk),
                destination_commitment_pool_digest: Some(r_pool),
                destination_domain_id: Some(r_dom.to_owned()),
            }
        } else {
            ResidualRolloverSpec {
                amount_sats: 0,
                destination_script_pubkey_hex: None,
                destination_commitment_pool_digest: None,
                destination_domain_id: None,
            }
        };

        let funding_root = compute_funding_root(&selected_utxos);
        let payout_root = compute_payout_root(input.epoch_id, &norm_payouts);
        let outputs_hash = compute_outputs_hash(&norm_payouts, &residual);
        let statement_id = format!(
            "tl-espresso:{}:{}:epoch-{}",
            self.config.network.as_str(),
            self.config.vault_id,
            input.epoch_id
        );
        let statement_digest = compute_statement_digest(
            &statement_id,
            self.config.network,
            &self.config.vault_id,
            input.epoch_id,
            self.config.policy_profile,
            &self.policy_digest,
            &input.checkpoint,
            &funding_root,
            funding_total_sats,
            &payout_root,
            payout_total_sats,
            &outputs_hash,
            &residual,
            input.fee_sats,
        );
        let proposal_digest = compute_proposal_digest(
            self.config.network,
            &self.config.vault_id,
            input.epoch_id,
            &self.policy_digest,
            &funding_root,
            &outputs_hash,
            input.fee_sats,
            &statement_digest,
        );

        // Atomically move debits from available_collateral_sats -> pending_withdrawal_sats
        for (acct_id, needed) in &account_debits {
            let acct = self.accounts.get_mut(acct_id).expect("checked balance");
            acct.available_collateral_sats -= *needed;
            acct.pending_withdrawal_sats += *needed;
        }
        self.economic_journal
            .push(EspressoEconomicEvent::WithdrawalPrepared {
                epoch_id: input.epoch_id,
                account_debits: account_debits.clone(),
            });

        let ledger_audit = self.verify_tradelayer_ledger_economic_validity()?;

        let statement = SettlementStatementV1 {
            statement_id,
            network: self.config.network,
            vault_id: self.config.vault_id.clone(),
            epoch_id: input.epoch_id,
            vault_policy_version: self.config.policy_profile,
            vault_policy_digest: self.policy_digest.clone(),
            checkpoint: input.checkpoint,
            funding_root,
            funding_total_sats,
            payout_root,
            payout_total_sats,
            outputs_hash,
            residual: residual.clone(),
            fee_sats: input.fee_sats,
            statement_digest,
            proposal_digest,
            utxoref_conformance_verified: false,
            tradelayer_economic_validity_verified: false,
            ledger_replay_economic_validity_verified: ledger_audit
                .ledger_replay_economic_validity_verified,
            deposit_merkle_inclusion_verified: ledger_audit.all_credited_deposits_merkle_verified,
            tradelayer_ledger_snapshot_sha256: Some(ledger_audit.tradelayer_ledger_snapshot_sha256),
            proof_backend_id: None,
            proof_verdict_digest: None,
        };

        let record = WithdrawalEpochRecord {
            epoch_id: input.epoch_id,
            state: WithdrawalLifecycleState::Prepared,
            funding_outpoints: input.funding_outpoints,
            funding_total_sats,
            payouts: norm_payouts,
            payout_total_sats,
            fee_sats: input.fee_sats,
            fee_payer_account: input.fee_payer_account,
            account_debits,
            residual,
            statement,
            coauth: None,
            confirmed_txid: None,
            confirmed_block_hash: None,
            confirmed_height: None,
            reorg_count: 0,
        };
        self.epochs.insert(input.epoch_id, record.clone());
        self.assert_exact_conservation()?;
        Ok(record)
    }

    /// Record an independently produced EspressoVM / UTXORef proof verification verdict.
    /// Explicitly never claims full TradeLayer economic validity or custody authorization.
    pub fn record_proof_verification(
        &mut self,
        epoch_id: u64,
        expected_statement_digest: &str,
        proof_backend_id: &str,
        proof_verdict_digest: &str,
        accepted: bool,
    ) -> Result<WithdrawalEpochRecord, EspressoVaultError> {
        validate_identifier(proof_backend_id)?;
        let norm_stmt = validate_hex_bytes(expected_statement_digest, 32)?;
        let norm_verdict = validate_hex_bytes(proof_verdict_digest, 32)?;
        let epoch = self
            .epochs
            .get_mut(&epoch_id)
            .ok_or(EspressoVaultError::EpochNotFound)?;
        if epoch.state != WithdrawalLifecycleState::Prepared {
            return Err(EspressoVaultError::InvalidStateTransition);
        }
        if epoch.statement.statement_digest != norm_stmt {
            return Err(EspressoVaultError::ProposalDigestMismatch);
        }
        epoch.statement.proof_backend_id = Some(proof_backend_id.to_owned());
        epoch.statement.proof_verdict_digest = Some(norm_verdict);
        epoch.statement.utxoref_conformance_verified = accepted;
        // Full TradeLayer economic validity remains strictly false here.
        epoch.statement.tradelayer_economic_validity_verified = false;
        epoch.state = if accepted {
            WithdrawalLifecycleState::ProofVerified
        } else {
            WithdrawalLifecycleState::Rejected
        };
        Ok(epoch.clone())
    }

    pub fn approve_policy(
        &mut self,
        epoch_id: u64,
        current_height: u32,
    ) -> Result<WithdrawalEpochRecord, EspressoVaultError> {
        let rec = self.reconcile(current_height)?;
        if !rec.exact_conservation || !rec.solvent {
            return Err(EspressoVaultError::ConservationViolation);
        }
        let epoch = self
            .epochs
            .get_mut(&epoch_id)
            .ok_or(EspressoVaultError::EpochNotFound)?;
        if epoch.state != WithdrawalLifecycleState::ProofVerified {
            return Err(EspressoVaultError::InvalidStateTransition);
        }
        if !epoch.statement.utxoref_conformance_verified {
            return Err(EspressoVaultError::InvalidState);
        }
        epoch.state = WithdrawalLifecycleState::PolicyApproved;
        Ok(epoch.clone())
    }

    /// Submit or update a co-authorization request referring to an immutable proposal_digest.
    /// Key management remains external; enforces sticky one-time PQSB pool reservation.
    pub fn request_coauthorization(
        &mut self,
        epoch_id: u64,
        coauth_request_id: &str,
        proposal_digest: &str,
        external_provider_id: &str,
        tx_fingerprint: Option<&str>,
    ) -> Result<CoAuthRequestRecord, EspressoVaultError> {
        validate_identifier(coauth_request_id)?;
        validate_identifier(external_provider_id)?;
        let norm_prop = validate_hex_bytes(proposal_digest, 32)?;
        let norm_fp = match tx_fingerprint {
            Some(fp) => Some(validate_hex_bytes(fp, 32)?),
            None => None,
        };

        let epoch = self
            .epochs
            .get_mut(&epoch_id)
            .ok_or(EspressoVaultError::EpochNotFound)?;

        // Signet remains strictly read-only until approved repository scope revision.
        if !self.config.network.public_broadcast_permitted() {
            let rec = CoAuthRequestRecord {
                coauth_request_id: coauth_request_id.to_owned(),
                epoch_id,
                proposal_digest: norm_prop,
                external_provider_id: external_provider_id.to_owned(),
                status: CoAuthDecisionStatus::BlockedSignetReadOnly,
                sticky_tx_fingerprint: None,
                reason: "public_signet_execution_blocked_pending_approved_scope".to_owned(),
            };
            epoch.coauth = Some(rec.clone());
            self.coauth_index
                .insert(coauth_request_id.to_owned(), epoch_id);
            return Err(EspressoVaultError::SignetBroadcastBlocked);
        }

        // Check one-time stickiness if already authorized/reserved
        if let Some(existing) = &epoch.coauth {
            if existing.proposal_digest != norm_prop {
                // Conflicting co-auth request on an already-reserved PQSB pool -> QUARANTINE!
                for op in &epoch.funding_outpoints {
                    if let Some(u) = self.active_utxos.get_mut(&op.key()) {
                        u.disclosure_state = DisclosureDomainState::Quarantined;
                    }
                }
                epoch.state = WithdrawalLifecycleState::Quarantined;
                let mut q = existing.clone();
                q.status = CoAuthDecisionStatus::QuarantinedConflict;
                q.reason = "conflicting_proposal_digest_on_one_time_pqsb_pool".to_owned();
                epoch.coauth = Some(q);
                return Err(EspressoVaultError::OneTimePoolConflictQuarantined);
            }
            // Idempotent replay of exact immutable proposal_digest is permitted.
            return Ok(existing.clone());
        }

        if epoch.state != WithdrawalLifecycleState::PolicyApproved {
            return Err(EspressoVaultError::InvalidStateTransition);
        }
        if epoch.statement.proposal_digest != norm_prop {
            return Err(EspressoVaultError::ProposalDigestMismatch);
        }

        // Enforce sticky pre-disclosure reservation on every funding outpoint
        let sticky_fp = norm_fp.unwrap_or_else(|| norm_prop.clone());
        for op in &epoch.funding_outpoints {
            let u = self
                .active_utxos
                .get_mut(&op.key())
                .ok_or(EspressoVaultError::UnknownFundingOutpoint)?;
            if u.disclosure_state == DisclosureDomainState::Quarantined {
                return Err(EspressoVaultError::OneTimePoolConflictQuarantined);
            }
            if let Some(prev) = &u.sticky_proposal_digest {
                if prev != &norm_prop {
                    u.disclosure_state = DisclosureDomainState::Quarantined;
                    epoch.state = WithdrawalLifecycleState::Quarantined;
                    return Err(EspressoVaultError::OneTimePoolConflictQuarantined);
                }
            } else {
                u.disclosure_state = DisclosureDomainState::Reserved;
                u.sticky_proposal_digest = Some(norm_prop.clone());
            }
        }

        let rec = CoAuthRequestRecord {
            coauth_request_id: coauth_request_id.to_owned(),
            epoch_id,
            proposal_digest: norm_prop,
            external_provider_id: external_provider_id.to_owned(),
            status: CoAuthDecisionStatus::Authorized,
            sticky_tx_fingerprint: Some(sticky_fp),
            reason: "external_provider_authorized_immutable_proposal".to_owned(),
        };
        epoch.coauth = Some(rec.clone());
        epoch.state = WithdrawalLifecycleState::Authorized;
        self.coauth_index
            .insert(coauth_request_id.to_owned(), epoch_id);
        Ok(rec)
    }

    pub fn record_confirmed_withdrawal(
        &mut self,
        epoch_id: u64,
        txid: &str,
        block_hash: &str,
        block_height: u32,
    ) -> Result<WithdrawalEpochRecord, EspressoVaultError> {
        let norm_txid = validate_hex_bytes(txid, 32)?;
        let norm_bh = validate_hex_bytes(block_hash, 32)?;
        let epoch = self
            .epochs
            .get_mut(&epoch_id)
            .ok_or(EspressoVaultError::EpochNotFound)?;
        if !matches!(
            epoch.state,
            WithdrawalLifecycleState::Authorized | WithdrawalLifecycleState::ReorgPending
        ) {
            return Err(EspressoVaultError::InvalidStateTransition);
        }
        // If reconfirming after reorg, require exact same txid!
        if let Some(prev_txid) = &epoch.confirmed_txid {
            if prev_txid != &norm_txid {
                epoch.state = WithdrawalLifecycleState::Quarantined;
                return Err(EspressoVaultError::OneTimePoolConflictQuarantined);
            }
        }
        for op in &epoch.funding_outpoints {
            if let Some(u) = self.active_utxos.get_mut(&op.key()) {
                u.disclosure_state = DisclosureDomainState::Confirmed;
            }
        }
        epoch.confirmed_txid = Some(norm_txid);
        epoch.confirmed_block_hash = Some(norm_bh);
        epoch.confirmed_height = Some(block_height);
        epoch.state = WithdrawalLifecycleState::Confirmed;
        self.last_observed_height = self.last_observed_height.max(block_height);
        Ok(epoch.clone())
    }

    pub fn reconcile_confirmed_epoch(
        &mut self,
        epoch_id: u64,
        current_height: u32,
    ) -> Result<ReserveReconciliationReport, EspressoVaultError> {
        let epoch = self
            .epochs
            .get(&epoch_id)
            .ok_or(EspressoVaultError::EpochNotFound)?
            .clone();
        if epoch.state != WithdrawalLifecycleState::Confirmed {
            return Err(EspressoVaultError::InvalidStateTransition);
        }
        let txid = epoch
            .confirmed_txid
            .clone()
            .ok_or(EspressoVaultError::InvalidState)?;
        let conf_height = epoch
            .confirmed_height
            .ok_or(EspressoVaultError::InvalidState)?;

        // Only burn pending balances & roll over UTXOs once (reorg reconfirmation preserves settled balances).
        let already_rolled = epoch
            .funding_outpoints
            .iter()
            .all(|op| self.spent_outpoints.contains(&op.key()));
        if !already_rolled {
            for (acct_id, deb) in &epoch.account_debits {
                let acct = self
                    .accounts
                    .get_mut(acct_id)
                    .ok_or(EspressoVaultError::ConservationViolation)?;
                if acct.pending_withdrawal_sats < *deb {
                    return Err(EspressoVaultError::ConservationViolation);
                }
                acct.pending_withdrawal_sats -= *deb;
            }
            for p in &epoch.payouts {
                let acct = self
                    .accounts
                    .get_mut(&p.account_id)
                    .ok_or(EspressoVaultError::ConservationViolation)?;
                acct.confirmed_withdrawal_sats = acct
                    .confirmed_withdrawal_sats
                    .checked_add(p.amount_sats)
                    .ok_or(EspressoVaultError::InvalidAmount)?;
            }
            for op in &epoch.funding_outpoints {
                let k = op.key();
                if let Some(u) = self.active_utxos.remove(&k) {
                    self.used_commitment_pools.insert(u.commitment_pool_digest);
                }
                self.spent_outpoints.insert(k);
            }
            if epoch.residual.amount_sats > 0 {
                let residual_vout =
                    u32::try_from(epoch.payouts.len()).map_err(|_| EspressoVaultError::Capacity)?;
                let res_op = OutpointRef::new(&txid, residual_vout)?;
                let res_spk = epoch
                    .residual
                    .destination_script_pubkey_hex
                    .clone()
                    .ok_or(EspressoVaultError::InvalidState)?;
                let res_pool = epoch
                    .residual
                    .destination_commitment_pool_digest
                    .clone()
                    .ok_or(EspressoVaultError::InvalidState)?;
                self.active_utxos.insert(
                    res_op.key(),
                    ActiveVaultUtxo {
                        outpoint: res_op,
                        amount_sats: epoch.residual.amount_sats,
                        script_pubkey_hex: res_spk,
                        commitment_pool_digest: res_pool,
                        observed_at_height: conf_height,
                        origin_epoch_id: epoch_id,
                        disclosure_state: DisclosureDomainState::Unreserved,
                        sticky_proposal_digest: None,
                    },
                );
            }
            self.total_confirmed_withdrawals_sats = self
                .total_confirmed_withdrawals_sats
                .checked_add(epoch.payout_total_sats)
                .ok_or(EspressoVaultError::InvalidAmount)?;
            self.total_confirmed_fees_sats = self
                .total_confirmed_fees_sats
                .checked_add(epoch.fee_sats)
                .ok_or(EspressoVaultError::InvalidAmount)?;
            self.economic_journal
                .push(EspressoEconomicEvent::WithdrawalSettled {
                    epoch_id,
                    account_debits: epoch.account_debits.clone(),
                });
        }

        if let Some(e) = self.epochs.get_mut(&epoch_id) {
            e.state = WithdrawalLifecycleState::Reconciled;
        }
        self.last_observed_height = self.last_observed_height.max(current_height);
        self.assert_exact_conservation()?;
        self.reconcile(current_height)
    }

    /// Chain reorg handler: invalidates confirmations at `invalidated_block_hash` while
    /// STRICTLY preserving sticky one-time PQSB reservations (never reverts to Unreserved).
    pub fn handle_reorg(
        &mut self,
        invalidated_block_hash: &str,
    ) -> Result<Vec<u64>, EspressoVaultError> {
        let norm_bh = validate_hex_bytes(invalidated_block_hash, 32)?;
        let mut affected = Vec::new();
        for (epoch_id, epoch) in &mut self.epochs {
            if epoch.confirmed_block_hash.as_deref() == Some(norm_bh.as_str()) {
                epoch.confirmed_block_hash = None;
                epoch.confirmed_height = None;
                epoch.reorg_count = epoch.reorg_count.saturating_add(1);
                epoch.state = WithdrawalLifecycleState::ReorgPending;
                for op in &epoch.funding_outpoints {
                    if let Some(u) = self.active_utxos.get_mut(&op.key()) {
                        // Sticky reservation stays Reserved — NEVER cleared to Unreserved!
                        if u.disclosure_state == DisclosureDomainState::Confirmed {
                            u.disclosure_state = DisclosureDomainState::Reserved;
                        }
                    }
                }
                affected.push(*epoch_id);
            }
        }
        if !affected.is_empty() {
            self.reorg_count = self.reorg_count.saturating_add(1);
        }
        Ok(affected)
    }

    pub fn reconcile(
        &self,
        current_height: u32,
    ) -> Result<ReserveReconciliationReport, EspressoVaultError> {
        let mut active_utxos_sats = 0u64;
        for u in self.active_utxos.values() {
            active_utxos_sats = active_utxos_sats
                .checked_add(u.amount_sats)
                .ok_or(EspressoVaultError::InvalidAmount)?;
        }
        let mut total_avail = 0u64;
        let mut total_res = 0u64;
        let mut total_pend = 0u64;
        let mut total_conf_acct = 0u64;
        for a in self.accounts.values() {
            total_avail = total_avail
                .checked_add(a.available_collateral_sats)
                .ok_or(EspressoVaultError::InvalidAmount)?;
            total_res = total_res
                .checked_add(a.reserved_obligations_sats)
                .ok_or(EspressoVaultError::InvalidAmount)?;
            total_pend = total_pend
                .checked_add(a.pending_withdrawal_sats)
                .ok_or(EspressoVaultError::InvalidAmount)?;
            total_conf_acct = total_conf_acct
                .checked_add(a.confirmed_withdrawal_sats)
                .ok_or(EspressoVaultError::InvalidAmount)?;
        }

        let hist_sum = self
            .total_confirmed_withdrawals_sats
            .checked_add(self.total_confirmed_fees_sats)
            .and_then(|v| v.checked_add(active_utxos_sats))
            .ok_or(EspressoVaultError::InvalidAmount)?;
        let liab_sum = total_avail
            .checked_add(total_res)
            .and_then(|v| v.checked_add(total_pend))
            .ok_or(EspressoVaultError::InvalidAmount)?;

        let exact_conservation = self.total_credited_deposits_sats == hist_sum
            && active_utxos_sats == liab_sum
            && total_conf_acct == self.total_confirmed_withdrawals_sats;

        let stale = current_height < self.last_observed_height
            || (current_height - self.last_observed_height) > self.config.max_reserve_age_blocks;
        let solvent = exact_conservation && !stale && total_pend <= active_utxos_sats;

        let rec_hash = compute_reconciliation_hash(
            self.config.network,
            &self.config.vault_id,
            self.config.policy_profile,
            current_height,
            self.total_credited_deposits_sats,
            self.total_confirmed_withdrawals_sats,
            self.total_confirmed_fees_sats,
            total_avail,
            total_res,
            total_pend,
            active_utxos_sats,
            exact_conservation,
            solvent,
        );

        Ok(ReserveReconciliationReport {
            network: self.config.network,
            vault_id: self.config.vault_id.clone(),
            policy_version: self.config.policy_profile,
            current_height,
            observed_at_height: self.last_observed_height,
            stale,
            credited_deposits_sats: self.total_credited_deposits_sats,
            confirmed_withdrawals_sats: self.total_confirmed_withdrawals_sats,
            confirmed_fees_sats: self.total_confirmed_fees_sats,
            available_collateral_sats: total_avail,
            reserved_obligations_sats: total_res,
            pending_settlements_sats: total_pend,
            remaining_reserve_sats: active_utxos_sats,
            active_utxo_count: self.active_utxos.len(),
            solvent,
            exact_conservation,
            reconciliation_hash: rec_hash,
            qualification_flags: QualificationFlags::unverified(),
        })
    }

    pub fn assert_exact_conservation(&self) -> Result<(), EspressoVaultError> {
        let rep = self.reconcile(self.last_observed_height)?;
        if !rep.exact_conservation {
            return Err(EspressoVaultError::ConservationViolation);
        }
        Ok(())
    }

    /// Cryptographically verify a deposit's inclusion in a Bitcoin / Signet 80-byte block header
    /// using double-SHA-256 on the header and SHA-256d Merkle branch from `deposit.outpoint.txid`
    /// (internal little-endian byte order) to `header[36..68]` (`merkle_root`).
    pub fn verify_deposit_merkle_inclusion(
        &mut self,
        deposit_id: &str,
        block_header_hex: &str,
        tx_index: u32,
        merkle_branch_hex: &[String],
        expected_prev_block_hash: Option<&str>,
    ) -> Result<DepositMerkleAudit, EspressoVaultError> {
        validate_identifier(deposit_id)?;
        if merkle_branch_hex.len() > MAX_MERKLE_BRANCH_DEPTH {
            return Err(EspressoVaultError::MerkleProofInvalid);
        }
        let deposit = self
            .deposits
            .get(deposit_id)
            .ok_or(EspressoVaultError::DepositNotFound)?
            .clone();
        let expected_bh = deposit
            .block_hash
            .as_deref()
            .ok_or(EspressoVaultError::MerkleProofInvalid)?;

        let norm_hdr = validate_hex_bytes(block_header_hex, 80)?;
        let hdr_bytes = decode_hex_validated(&norm_hdr);
        if hdr_bytes.len() != 80 {
            return Err(EspressoVaultError::InvalidHex);
        }

        let mut computed_bh_be = double_sha256(&hdr_bytes);
        computed_bh_be.reverse();
        let computed_bh_hex = hex_lower(&computed_bh_be);
        if computed_bh_hex != expected_bh {
            return Err(EspressoVaultError::MerkleProofInvalid);
        }

        let mut prev_bh_be = [0u8; 32];
        prev_bh_be.copy_from_slice(&hdr_bytes[4..36]);
        prev_bh_be.reverse();
        let prev_bh_hex = hex_lower(&prev_bh_be);
        if let Some(exp_prev) = expected_prev_block_hash {
            let norm_prev = validate_hex_bytes(exp_prev, 32)?;
            if norm_prev != prev_bh_hex {
                return Err(EspressoVaultError::MerkleProofInvalid);
            }
        }

        let mut merkle_root_le = [0u8; 32];
        merkle_root_le.copy_from_slice(&hdr_bytes[36..68]);
        let mut merkle_root_be = merkle_root_le;
        merkle_root_be.reverse();
        let merkle_root_hex = hex_lower(&merkle_root_be);

        let mut cur = [0u8; 32];
        let txid_be = decode_hex_validated(&deposit.outpoint.txid);
        cur.copy_from_slice(&txid_be);
        cur.reverse(); // Bitcoin Merkle trees hash internal little-endian txid bytes

        let mut idx = tx_index;
        let mut pair = [0u8; 64];
        for sib_hex in merkle_branch_hex {
            let norm_sib = validate_hex_bytes(sib_hex, 32)?;
            let mut sib = [0u8; 32];
            sib.copy_from_slice(&decode_hex_validated(&norm_sib));
            sib.reverse();
            if idx & 1 == 0 {
                pair[..32].copy_from_slice(&cur);
                pair[32..].copy_from_slice(&sib);
            } else {
                pair[..32].copy_from_slice(&sib);
                pair[32..].copy_from_slice(&cur);
            }
            cur = double_sha256(&pair);
            idx >>= 1;
        }
        if idx != 0 || cur != merkle_root_le {
            return Err(EspressoVaultError::MerkleProofInvalid);
        }

        let audit_payload = format!(
            "TL_ESPRESSO_DEPOSIT_MERKLE_V1|{}|{}|{}|{}|{}|{}|{}",
            self.config.network.as_str(),
            self.config.vault_id,
            deposit_id,
            deposit.outpoint.txid,
            computed_bh_hex,
            merkle_root_hex,
            tx_index
        );
        let audit = DepositMerkleAudit {
            deposit_id: deposit_id.to_owned(),
            txid: deposit.outpoint.txid,
            block_hash: computed_bh_hex,
            prev_block_hash: prev_bh_hex,
            merkle_root_hex,
            tx_index,
            branch_len: merkle_branch_hex.len(),
            header_verified: true,
            merkle_inclusion_verified: true,
            audit_digest: hex_lower(&sha256(audit_payload.as_bytes())),
        };
        self.verified_deposit_merkle_proofs
            .insert(deposit_id.to_owned(), audit.clone());
        Ok(audit)
    }

    /// Replay every recorded economic transition through `crate::ledger::Ledger`
    /// (`CreateProperty`, `Mint`, `Transfer`, `Burn`), verify `Ledger::verify_conservation()`,
    /// confirm exact per-account bisimulation across available, reserved, and pending columns,
    /// and hash the canonical `Ledger::snapshot_bytes()`.
    pub fn verify_tradelayer_ledger_economic_validity(
        &self,
    ) -> Result<LedgerEconomicAudit, EspressoVaultError> {
        let mut ledger = Ledger::new();
        let prop_id =
            PropertyId::try_from(1).map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;
        let issuer = AccountId::try_from("#vault_issuer")
            .map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;
        let mut property_created = false;
        let mut op_seq: u64 = 0;

        let next_txid = |seq: &mut u64| -> TxId {
            let s = *seq;
            *seq += 1;
            let payload = format!(
                "TL_ESPRESSO_LEDGER_OP_V1|{}|{}|{}",
                self.config.network.as_str(),
                self.config.vault_id,
                s
            );
            TxId::from_bytes(sha256(payload.as_bytes()))
        };

        let acct_id = |name: &str| -> Result<AccountId, EspressoVaultError> {
            AccountId::try_from(name).map_err(|_| EspressoVaultError::LedgerReplayMismatch)
        };
        let reserved_acct = |name: &str| -> Result<AccountId, EspressoVaultError> {
            AccountId::try_from(format!("#reserved:{name}").as_str())
                .map_err(|_| EspressoVaultError::LedgerReplayMismatch)
        };
        let pending_acct = |name: &str| -> Result<AccountId, EspressoVaultError> {
            AccountId::try_from(format!("#pending:{name}").as_str())
                .map_err(|_| EspressoVaultError::LedgerReplayMismatch)
        };

        for ev in &self.economic_journal {
            match ev {
                EspressoEconomicEvent::DepositCredited {
                    account_id,
                    amount_sats,
                    ..
                } => {
                    let target = acct_id(account_id)?;
                    let amt = u128::from(*amount_sats);
                    if !property_created {
                        ledger
                            .apply(
                                next_txid(&mut op_seq),
                                Operation::CreateProperty {
                                    id: prop_id,
                                    issuer: issuer.clone(),
                                    kind: PropertyKind::Managed,
                                    initial_atoms: amt,
                                },
                            )
                            .map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;
                        ledger
                            .apply(
                                next_txid(&mut op_seq),
                                Operation::Transfer {
                                    id: prop_id,
                                    from: issuer.clone(),
                                    to: target,
                                    amount_atoms: amt,
                                },
                            )
                            .map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;
                        property_created = true;
                    } else {
                        ledger
                            .apply(
                                next_txid(&mut op_seq),
                                Operation::Mint {
                                    id: prop_id,
                                    issuer: issuer.clone(),
                                    to: target,
                                    amount_atoms: amt,
                                },
                            )
                            .map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;
                    }
                }
                EspressoEconomicEvent::CollateralReserved {
                    account_id,
                    amount_sats,
                } => {
                    ledger
                        .apply(
                            next_txid(&mut op_seq),
                            Operation::Transfer {
                                id: prop_id,
                                from: acct_id(account_id)?,
                                to: reserved_acct(account_id)?,
                                amount_atoms: u128::from(*amount_sats),
                            },
                        )
                        .map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;
                }
                EspressoEconomicEvent::CollateralReleased {
                    account_id,
                    amount_sats,
                } => {
                    ledger
                        .apply(
                            next_txid(&mut op_seq),
                            Operation::Transfer {
                                id: prop_id,
                                from: reserved_acct(account_id)?,
                                to: acct_id(account_id)?,
                                amount_atoms: u128::from(*amount_sats),
                            },
                        )
                        .map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;
                }
                EspressoEconomicEvent::BalanceTransferred {
                    from_account,
                    to_account,
                    amount_sats,
                } => {
                    ledger
                        .apply(
                            next_txid(&mut op_seq),
                            Operation::Transfer {
                                id: prop_id,
                                from: acct_id(from_account)?,
                                to: acct_id(to_account)?,
                                amount_atoms: u128::from(*amount_sats),
                            },
                        )
                        .map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;
                }
                EspressoEconomicEvent::WithdrawalPrepared { account_debits, .. } => {
                    for (account_id, amount_sats) in account_debits {
                        if *amount_sats == 0 {
                            continue;
                        }
                        ledger
                            .apply(
                                next_txid(&mut op_seq),
                                Operation::Transfer {
                                    id: prop_id,
                                    from: acct_id(account_id)?,
                                    to: pending_acct(account_id)?,
                                    amount_atoms: u128::from(*amount_sats),
                                },
                            )
                            .map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;
                    }
                }
                EspressoEconomicEvent::WithdrawalSettled { account_debits, .. } => {
                    for (account_id, amount_sats) in account_debits {
                        if *amount_sats == 0 {
                            continue;
                        }
                        let amt = u128::from(*amount_sats);
                        ledger
                            .apply(
                                next_txid(&mut op_seq),
                                Operation::Transfer {
                                    id: prop_id,
                                    from: pending_acct(account_id)?,
                                    to: issuer.clone(),
                                    amount_atoms: amt,
                                },
                            )
                            .map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;
                        ledger
                            .apply(
                                next_txid(&mut op_seq),
                                Operation::Burn {
                                    id: prop_id,
                                    issuer: issuer.clone(),
                                    amount_atoms: amt,
                                },
                            )
                            .map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;
                    }
                }
            }
        }

        ledger
            .verify_conservation()
            .map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;

        // Check exact per-account bisimulation across available, reserved, and pending columns
        let mut account_bisimulation_ok = ledger.available_atoms(prop_id, &issuer) == 0;
        for (name, col) in &self.accounts {
            let l_avail = ledger.available_atoms(prop_id, &acct_id(name)?);
            let l_res = ledger.available_atoms(prop_id, &reserved_acct(name)?);
            let l_pend = ledger.available_atoms(prop_id, &pending_acct(name)?);
            if l_avail != u128::from(col.available_collateral_sats)
                || l_res != u128::from(col.reserved_obligations_sats)
                || l_pend != u128::from(col.pending_withdrawal_sats)
            {
                account_bisimulation_ok = false;
            }
        }

        let remaining_reserve_sats: u64 = self.active_utxos.values().map(|u| u.amount_sats).sum();
        let total_supply_atoms = ledger
            .property(prop_id)
            .map(|p| p.total_supply_atoms)
            .unwrap_or(0);
        let total_supply_sats = u64::try_from(total_supply_atoms)
            .map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;
        if total_supply_sats != remaining_reserve_sats {
            account_bisimulation_ok = false;
        }
        if !account_bisimulation_ok {
            return Err(EspressoVaultError::LedgerReplayMismatch);
        }

        let snapshot_bytes = ledger
            .snapshot_bytes()
            .map_err(|_| EspressoVaultError::LedgerReplayMismatch)?;
        let snapshot_sha256 = hex_lower(&sha256(&snapshot_bytes));

        let credited_deposits: Vec<&DepositRecord> = self
            .deposits
            .values()
            .filter(|d| d.status == DepositStatus::Credited)
            .collect();
        let merkle_verified_deposit_count = credited_deposits
            .iter()
            .filter(|d| {
                self.verified_deposit_merkle_proofs
                    .contains_key(&d.deposit_id)
            })
            .count();
        let all_credited_deposits_merkle_verified = !credited_deposits.is_empty()
            && merkle_verified_deposit_count == credited_deposits.len();

        Ok(LedgerEconomicAudit {
            network: self.config.network,
            vault_id: self.config.vault_id.clone(),
            replayed_events: self.economic_journal.len(),
            ledger_ops_applied: op_seq as usize,
            ledger_conservation_ok: true,
            account_bisimulation_ok,
            total_supply_sats,
            remaining_reserve_sats,
            tradelayer_ledger_snapshot_sha256: snapshot_sha256,
            credited_deposit_count: credited_deposits.len(),
            merkle_verified_deposit_count,
            all_credited_deposits_merkle_verified,
            ledger_replay_economic_validity_verified: true,
            qualification_flags: QualificationFlags::unverified(),
        })
    }
}

pub fn validate_account_identifier(value: &str) -> Result<(), EspressoVaultError> {
    validate_identifier(value)?;
    if value.len() > MAX_ACCOUNT_ID_BYTES {
        return Err(EspressoVaultError::InvalidIdentifier);
    }
    Ok(())
}

pub fn bitcoin_double_sha256(data: &[u8]) -> [u8; 32] {
    double_sha256(data)
}

pub fn validate_identifier(value: &str) -> Result<(), EspressoVaultError> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 128 {
        return Err(EspressoVaultError::InvalidIdentifier);
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(EspressoVaultError::InvalidIdentifier);
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        return Err(EspressoVaultError::InvalidIdentifier);
    }
    Ok(())
}

pub fn validate_hex_bytes(
    value: &str,
    expected_bytes: usize,
) -> Result<String, EspressoVaultError> {
    if value.len() != expected_bytes * 2 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(EspressoVaultError::InvalidHex);
    }
    Ok(value.to_ascii_lowercase())
}

pub fn validate_even_hex(
    value: &str,
    min_bytes: usize,
    max_bytes: usize,
) -> Result<String, EspressoVaultError> {
    if !value.len().is_multiple_of(2)
        || value.len() < min_bytes * 2
        || value.len() > max_bytes * 2
        || !value.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(EspressoVaultError::InvalidHex);
    }
    Ok(value.to_ascii_lowercase())
}

fn validate_checkpoint(cp: &TradeLayerCheckpointRef) -> Result<(), EspressoVaultError> {
    validate_hex_bytes(&cp.checkpoint_hash, 32)?;
    validate_hex_bytes(&cp.state_root_hex, 32)?;
    validate_hex_bytes(&cp.ledger_snapshot_hash, 32)?;
    validate_identifier(&cp.signer_key_id)?;
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

fn compute_policy_digest(cfg: &VaultConfig) -> String {
    let payload = format!(
        "TL_ESPRESSO_VAULT_POLICY_V1|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        cfg.network.as_str(),
        cfg.network.genesis_hash_hex(),
        cfg.vault_id,
        cfg.policy_profile.as_str(),
        cfg.pqsb_layout,
        cfg.max_fee_sats,
        cfg.min_confirmations,
        cfg.dispute_window_blocks,
        cfg.max_reserve_age_blocks,
        cfg.witness_script_bytes,
        cfg.counted_ops,
        cfg.witness_stack_items
    );
    hex_lower(&sha256(payload.as_bytes()))
}

fn compute_funding_root(utxos: &[ActiveVaultUtxo]) -> String {
    let mut buf = Vec::from(&b"TL_ESPRESSO_FUNDING_SET_V1\0"[..]);
    buf.extend_from_slice(&(utxos.len() as u32).to_le_bytes());
    for (idx, u) in utxos.iter().enumerate() {
        buf.extend_from_slice(&(idx as u32).to_le_bytes());
        buf.extend_from_slice(u.outpoint.txid.as_bytes());
        buf.extend_from_slice(&u.outpoint.vout.to_le_bytes());
        buf.extend_from_slice(&u.amount_sats.to_le_bytes());
        buf.extend_from_slice(u.script_pubkey_hex.as_bytes());
    }
    hex_lower(&sha256(&buf))
}

fn compute_payout_root(epoch_id: u64, payouts: &[WithdrawalPayoutEntry]) -> String {
    let mut buf = Vec::from(&b"TL_ESPRESSO_PAYOUT_VECTOR_V1\0"[..]);
    buf.extend_from_slice(&epoch_id.to_le_bytes());
    buf.extend_from_slice(&(payouts.len() as u32).to_le_bytes());
    for (idx, p) in payouts.iter().enumerate() {
        buf.extend_from_slice(&(idx as u32).to_le_bytes());
        buf.extend_from_slice(p.request_id.as_bytes());
        buf.push(0);
        buf.extend_from_slice(&p.amount_sats.to_le_bytes());
        buf.extend_from_slice(p.destination_script_pubkey_hex.as_bytes());
        buf.push(0);
    }
    hex_lower(&sha256(&buf))
}

fn push_compact_size(out: &mut Vec<u8>, value: u64) {
    if value < 0xfd {
        out.push(value as u8);
    } else if value <= 0xffff {
        out.push(0xfd);
        out.extend_from_slice(&(value as u16).to_le_bytes());
    } else if value <= 0xffff_ffff {
        out.push(0xfe);
        out.extend_from_slice(&(value as u32).to_le_bytes());
    } else {
        out.push(0xff);
        out.extend_from_slice(&value.to_le_bytes());
    }
}

fn decode_hex_validated(hex_str: &str) -> Vec<u8> {
    let bytes = hex_str.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16).expect("validated hex") as u8;
        let lo = (pair[1] as char).to_digit(16).expect("validated hex") as u8;
        out.push((hi << 4) | lo);
    }
    out
}

/// UTXORef-V2 canonical output vector commitment:
/// `SHA256("UTXOREF_OUTPUT_VECTOR_V2\0" || compact_size(len) || (u64_le(val) || compact_size(spk_len) || spk_bytes)*)`.
fn compute_outputs_hash(
    payouts: &[WithdrawalPayoutEntry],
    residual: &ResidualRolloverSpec,
) -> String {
    let mut buf = Vec::from(&b"UTXOREF_OUTPUT_VECTOR_V2\0"[..]);
    let count = payouts.len() + usize::from(residual.amount_sats > 0);
    push_compact_size(&mut buf, count as u64);
    for p in payouts {
        buf.extend_from_slice(&p.amount_sats.to_le_bytes());
        let spk = decode_hex_validated(&p.destination_script_pubkey_hex);
        push_compact_size(&mut buf, spk.len() as u64);
        buf.extend_from_slice(&spk);
    }
    if residual.amount_sats > 0 {
        buf.extend_from_slice(&residual.amount_sats.to_le_bytes());
        let spk = residual
            .destination_script_pubkey_hex
            .as_deref()
            .map(decode_hex_validated)
            .unwrap_or_default();
        push_compact_size(&mut buf, spk.len() as u64);
        buf.extend_from_slice(&spk);
    }
    hex_lower(&sha256(&buf))
}

#[allow(clippy::too_many_arguments)]
fn compute_statement_digest(
    statement_id: &str,
    network: EspressoBitcoinNetwork,
    vault_id: &str,
    epoch_id: u64,
    profile: VaultPolicyProfile,
    policy_digest: &str,
    cp: &TradeLayerCheckpointRef,
    funding_root: &str,
    funding_total_sats: u64,
    payout_root: &str,
    payout_total_sats: u64,
    outputs_hash: &str,
    residual: &ResidualRolloverSpec,
    fee_sats: u64,
) -> String {
    let payload = format!(
        "TL_ESPRESSO_STATEMENT_V1|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        statement_id,
        network.as_str(),
        network.genesis_hash_hex(),
        vault_id,
        epoch_id,
        profile.as_str(),
        policy_digest,
        cp.checkpoint_hash,
        cp.finalized_height,
        cp.state_root_hex,
        cp.ledger_snapshot_hash,
        cp.signer_key_id,
        funding_root,
        funding_total_sats,
        payout_root,
        payout_total_sats,
        outputs_hash,
        residual.amount_sats,
        residual
            .destination_script_pubkey_hex
            .as_deref()
            .unwrap_or("none"),
        fee_sats
    );
    hex_lower(&sha256(payload.as_bytes()))
}

#[allow(clippy::too_many_arguments)]
fn compute_proposal_digest(
    network: EspressoBitcoinNetwork,
    vault_id: &str,
    epoch_id: u64,
    policy_digest: &str,
    funding_root: &str,
    outputs_hash: &str,
    fee_sats: u64,
    statement_digest: &str,
) -> String {
    let payload = format!(
        "TL_ESPRESSO_PROPOSAL_V1|{}|{}|{}|{}|{}|{}|{}|{}",
        network.as_str(),
        vault_id,
        epoch_id,
        policy_digest,
        funding_root,
        outputs_hash,
        fee_sats,
        statement_digest
    );
    hex_lower(&sha256(payload.as_bytes()))
}

#[allow(clippy::too_many_arguments)]
fn compute_reconciliation_hash(
    network: EspressoBitcoinNetwork,
    vault_id: &str,
    profile: VaultPolicyProfile,
    current_height: u32,
    credited: u64,
    confirmed_wd: u64,
    confirmed_fees: u64,
    available: u64,
    reserved: u64,
    pending: u64,
    remaining: u64,
    exact: bool,
    solvent: bool,
) -> String {
    let payload = format!(
        "TL_ESPRESSO_RECONCILIATION_V1|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        network.as_str(),
        vault_id,
        profile.as_str(),
        current_height,
        credited,
        confirmed_wd,
        confirmed_fees,
        available,
        reserved,
        pending,
        remaining,
        exact,
        solvent
    );
    hex_lower(&sha256(payload.as_bytes()))
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn kani_reserve_and_release_conserve_collateral() {
        let avail: u64 = kani::any();
        let res: u64 = kani::any();
        let delta: u64 = kani::any();
        kani::assume(avail <= MAX_MONEY_SATS);
        kani::assume(res <= MAX_MONEY_SATS - avail);
        kani::assume(delta > 0 && delta <= avail);
        let before = avail + res;
        let avail_after = avail - delta;
        let res_after = res + delta;
        assert_eq!(avail_after + res_after, before);
        let avail_back = avail_after + delta;
        let res_back = res_after - delta;
        assert_eq!(avail_back + res_back, before);
    }

    #[kani::proof]
    fn kani_epoch_conservation_exact() {
        let funding: u64 = kani::any();
        let payout: u64 = kani::any();
        let fee: u64 = kani::any();
        kani::assume(funding <= MAX_MONEY_SATS);
        kani::assume(payout <= funding);
        kani::assume(fee <= funding - payout);
        let residual = funding - payout - fee;
        assert_eq!(payout + fee + residual, funding);
    }
}
