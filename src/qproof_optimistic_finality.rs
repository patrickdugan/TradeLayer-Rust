//! Optimistic provisional-to-finalized channel settlement engine (`TL-QPROOF-VERIFIER-02`).
//!
//! Enforces strict two-phase finality for Qproof-backed TradeLayer channels:
//! 1. **Provisional (`Pending`)**: A co-signed channel rollover transaction enters a staged
//!    provisional state immediately (fast perceived acknowledgment), leaving `finalized_book`
//!    completely untouched and locking provisional value against withdrawal or release.
//! 2. **Verified Finalization (`Finalized`)**: Only after the follow-on Qproof proof bundle
//!    is dispatched through TradeLayer's `ZkVerifyV1` `Registry` + `ZkVerifier` (enforcing
//!    `ActualCryptographic` assurance, exact `program_id`, exact `verifier_version`, exact
//!    `transition_digest`, exact `OP_RETURN` hook digest, and single-use LMS OTS slots) does
//!    the staged transition commit atomically into `finalized_book`.
//! 3. **Fail-Closed Atomic Recovery (`Rejected` / `Expired`)**: Missing proof past expiry,
//!    tampered proof, OTS slot reuse, wrong verifier version, mock/receipt-only verifier, or
//!    unavailable verifier leaves ZERO final settlement effects and preserves exact pre-provisional
//!    accounting & state roots.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use crate::admission::{AdmissionNetwork, ParentOutpoint, ParentOutput};
use crate::hash256::sha256;
use crate::ledger::{AccountId, PropertyId, TxId};
use crate::pqsb_channel_rollover::{
    parse_tradelayer_carrier, AppliedPqsbTx, PqsbChannelBook, PqsbProtocolPayload, RolloverDelta,
    RolloverError, SettledWithdrawal,
};
use crate::pqsb_vault::{extract_positional_io, hex_lower, PqAttestationHook};
use crate::qproof_channel_auth::{
    compute_provisional_hook_digest, compute_qproof_hook_digest, expected_qproof_onchain_hook,
    QproofChannelArm, QproofChannelAuthVerifier, QproofChannelTransitionStatement,
    LMS_PUBKEY_BYTES,
};
use crate::registry::{Registry, RegistryAction, RegistryError, RegistryTx};
use crate::whir_state_oracle_settlement::{CanonicalTradeLayerStateRootV1, WhirSettlementError};
use crate::zk_qproof_adapter::{
    QproofChannelProofBlobV1, QproofChannelVerifyingKeyV1, QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT,
    QPROOF_CHANNEL_VERIFIER_VERSION,
};
use crate::zk_verify::{
    binding_element, program_id_of_ext, VerifierAssuranceKind, ZkBindingContext, ZkBlockBudget,
    ZkEffect, ZkFeePolicy, ZkOutcome, ZkProgramExt, ZkReject, ZkRejectReason, ZkSystem, ZkVerifier,
    ZkVerifyPayload, ZK_TX_TYPE,
};
use crate::zk_whir_channel::{
    compute_whir_auth_policy_hash, compute_whir_auth_transition_commitment,
    compute_whir_batch_acc_init, compute_whir_batch_auth_commitment, compute_whir_batch_step_acc,
    compute_whir_domain_root, compute_whir_lms_pubkeys_hash, compute_whir_state_commitment,
    WhirChannelBatchProofBlobV1, WhirChannelBatchVerifyingKeyV1, WhirChannelProofBlobV1,
    WhirChannelVerifyingKeyV1, BITCOIN_TESTNET4_GENESIS_HEX,
    WHIR_CHANNEL_BATCH_PUBLIC_INPUT_LAYOUT, WHIR_CHANNEL_PUBLIC_INPUT_LAYOUT,
};

/// Explicit non-production qualification constants (must remain `false`).
pub const OPTIMISTIC_FINALITY_PRODUCTION_QUALIFIED: bool = false;
pub const OPTIMISTIC_FINALITY_PUBLIC_CHAIN_QUALIFIED: bool = false;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProvisionalStatus {
    Pending,
    Finalized,
    Rejected(String),
    Expired,
}

impl ProvisionalStatus {
    pub fn as_tag(&self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Finalized => "Finalized",
            Self::Rejected(_) => "Rejected",
            Self::Expired => "Expired",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptimisticFinalityError {
    ProgramNotRegistered([u8; 32]),
    ProgramSystemMismatch {
        expected: ZkSystem,
        got: ZkSystem,
    },
    VerifierVersionMismatch {
        expected: u32,
        got: u32,
    },
    ChannelHasPendingTransition {
        channel: String,
        pending_txid: [u8; 32],
    },
    ProvisionalValueLocked {
        channel: String,
    },
    DuplicateTransition([u8; 32]),
    TransitionNotFound([u8; 32]),
    TransitionNotPending {
        txid: [u8; 32],
        status: String,
    },
    NonAuthoritativeVerifier(VerifierAssuranceKind),
    VerifierUnavailable,
    ProofExpired {
        txid: [u8; 32],
        expiry_height: u64,
        current_height: u64,
    },
    ProofRejected(String),
    TransitionIdentityMismatch(&'static str),
    OtsSlotAlreadyUsed {
        party: &'static str,
        slot: u32,
    },
    MissingOnchainHook,
    Rollover(RolloverError),
    Registry(RegistryError),
    StateRoot(WhirSettlementError),
    InvalidHook(&'static str),
}

impl core::fmt::Display for OptimisticFinalityError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for OptimisticFinalityError {}

impl From<RolloverError> for OptimisticFinalityError {
    fn from(value: RolloverError) -> Self {
        Self::Rollover(value)
    }
}
impl From<RegistryError> for OptimisticFinalityError {
    fn from(value: RegistryError) -> Self {
        Self::Registry(value)
    }
}
impl From<WhirSettlementError> for OptimisticFinalityError {
    fn from(value: WhirSettlementError) -> Self {
        Self::StateRoot(value)
    }
}

/// Immediate provisional acknowledgment returned once classical co-sign & staging succeed.
/// Finalized balances remain untouched until `finalize_with_proof` succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionalAck {
    pub transition_txid: [u8; 32],
    pub status: ProvisionalStatus,
    pub system: ZkSystem,
    pub from_channel: String,
    pub to_channel: String,
    pub rollover_seq: u64,
    pub program_id: [u8; 32],
    pub verifier_version: u32,
    pub expiry_height: u64,
    pub transition_digest: [u8; 32],
    pub prior_state_commitment: [u8; 32],
    pub resulting_state_commitment: [u8; 32],
    pub observed_hook: String,
    pub finalized_state_root_before: [u8; 32],
    pub provisional_state_root: [u8; 32],
    pub stage_us: u128,
}

/// Immutable audit receipt emitted when a provisional transition achieves cryptographic finality.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalityReceipt {
    pub transition_txid: [u8; 32],
    pub proof_txid: [u8; 32],
    pub status: ProvisionalStatus,
    pub system: ZkSystem,
    pub program_id: [u8; 32],
    pub verifier_version: u32,
    pub assurance_kind: VerifierAssuranceKind,
    pub transition_digest: [u8; 32],
    pub prior_state_commitment: [u8; 32],
    pub resulting_state_commitment: [u8; 32],
    pub auth_transition_commitment: [u8; 32],
    pub hook_digest: [u8; 32],
    pub lms_slot_a: u32,
    pub lms_slot_b: u32,
    pub state_root_before: [u8; 32],
    pub state_root_after: [u8; 32],
    pub finalized_height: u64,
    pub dispatch_us: u128,
    pub verify_us: u128,
    pub commit_us: u128,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransitionAuditEntry {
    pub transition_txid: [u8; 32],
    pub status: ProvisionalStatus,
    pub system: ZkSystem,
    pub from_channel: String,
    pub to_channel: String,
    pub rollover_seq: u64,
    pub program_id: [u8; 32],
    pub verifier_version: u32,
    pub transition_digest: [u8; 32],
    pub prior_state_commitment: [u8; 32],
    pub resulting_state_commitment: [u8; 32],
    pub state_root_before: [u8; 32],
    pub state_root_after: Option<[u8; 32]>,
    pub assurance_kind: Option<VerifierAssuranceKind>,
    pub lms_slot_a: Option<u32>,
    pub lms_slot_b: Option<u32>,
}

#[derive(Debug, Clone)]
struct PendingChannelTransition {
    transition_txid: [u8; 32],
    system: ZkSystem,
    from_channel: String,
    to_channel: String,
    program_id: [u8; 32],
    expected_verifier_version: u32,
    arm: QproofChannelArm,
    expiry_height: u64,
    transition_digest: [u8; 32],
    prior_state_commitment: [u8; 32],
    resulting_state_commitment: [u8; 32],
    tap_manifest_next_commitment: Option<[u8; 32]>,
    observed_hook: PqAttestationHook,
    state_root_before: [u8; 32],
    lms_pubkey_a: [u8; LMS_PUBKEY_BYTES],
    lms_pubkey_b: [u8; LMS_PUBKEY_BYTES],
    staged_block_height: u64,
    raw_tx: Vec<u8>,
    parent_vin0: ParentOutput,
    raw_parent_tx_for_p2wsh: Option<Vec<u8>>,
}

/// Parameters for submitting an optimistic provisional rollover.
#[derive(Debug, Clone)]
pub struct ProvisionalRolloverRequest<'a> {
    pub block_height: u64,
    pub block_hash: [u8; 32],
    pub raw_tx: &'a [u8],
    pub parent_vin0: &'a ParentOutput,
    pub raw_parent_tx_for_p2wsh: Option<&'a [u8]>,
    pub program_id: [u8; 32],
    pub expected_verifier_version: u32,
    pub expiry_height: u64,
    pub property_id: u32,
    pub tap_manifest_next_commitment: Option<[u8; 32]>,
}

/// Parameters for verifying a follow-on Qproof and finalizing a `Pending` transition.
#[derive(Debug, Clone)]
pub struct FinalizeProofRequest<'a> {
    pub transition_txid: [u8; 32],
    pub proof_txid: [u8; 32],
    pub actor: &'a AccountId,
    pub current_height: u64,
    pub block_hash: [u8; 32],
    pub submitted_verifier_version: u32,
    pub submitted_transition_digest: [u8; 32],
    pub expected_hook_digest: [u8; 32],
    pub proof_envelope: &'a [u8],
}

/// Parameters for verifying a batched WHIR proof covering `1..=K` chained pending transitions.
#[derive(Debug, Clone)]
pub struct FinalizeBatchProofRequest<'a> {
    pub batch_program_id: [u8; 32],
    pub transition_txids: &'a [[u8; 32]],
    pub proof_txid: [u8; 32],
    pub actor: &'a AccountId,
    pub current_height: u64,
    pub block_hash: [u8; 32],
    pub submitted_verifier_version: u32,
    pub expected_hook_digests: &'a [[u8; 32]],
    pub proof_envelope: &'a [u8],
}

/// Immutable audit receipt emitted when a batched WHIR transition sequence achieves finality.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchFinalityReceipt {
    pub transition_txids: Vec<[u8; 32]>,
    pub proof_txid: [u8; 32],
    pub status: ProvisionalStatus,
    pub program_id: [u8; 32],
    pub capacity: u32,
    pub active_count: u32,
    pub verifier_version: u32,
    pub assurance_kind: VerifierAssuranceKind,
    pub batch_prior_state_commitment: [u8; 32],
    pub batch_resulting_state_commitment: [u8; 32],
    pub batch_transitions_commitment: [u8; 32],
    pub batch_auth_commitment: [u8; 32],
    pub lms_slots_a: Vec<u32>,
    pub lms_slots_b: Vec<u32>,
    pub state_root_before: [u8; 32],
    pub state_root_after: [u8; 32],
    pub finalized_height: u64,
    pub dispatch_us: u128,
    pub verify_us: u128,
    pub commit_us: u128,
}

#[derive(Debug, Clone)]
struct PendingBatchStep {
    base: PendingChannelTransition,
    next_spk_hash: [u8; 32],
    bal_a_after: u64,
    bal_b_after: u64,
    fee_atoms: u64,
    shadow_authority_id: [u8; 32],
    policy_id: [u8; 32],
}

/// Coordinator coupling `PqsbChannelBook`, `ZkVerifyV1` `Registry`, and single-use LMS OTS
/// tracking under strict optimistic provisional -> cryptographically finalized semantics.
#[derive(Debug, Clone)]
pub struct OptimisticChannelFinalityEngine {
    pub network: AdmissionNetwork,
    pub genesis_hash: [u8; 32],
    pub binding_ctx: ZkBindingContext,
    pub admin: AccountId,
    pub require_actual_verification: bool,
    finalized_book: PqsbChannelBook,
    zk_registry: Registry,
    qproof_slots: QproofChannelAuthVerifier,
    pending: BTreeMap<[u8; 32], PendingChannelTransition>,
    pending_by_channel: BTreeMap<String, [u8; 32]>,
    provisional_destinations: BTreeMap<String, [u8; 32]>,
    pending_batch_steps: Vec<PendingBatchStep>,
    staged_batch_book: Option<PqsbChannelBook>,
    pending_batch_channels: BTreeSet<String>,
    audit_log: BTreeMap<[u8; 32], TransitionAuditEntry>,
    next_admin_nonce: u64,
}

impl OptimisticChannelFinalityEngine {
    /// Creates a new optimistic finality engine with `ZkVerifyV1` enabled and Type 36 activated.
    pub fn new(
        network: AdmissionNetwork,
        genesis_hash: [u8; 32],
        anchor: [u8; 32],
        admin: AccountId,
        fee_sink: AccountId,
    ) -> Result<Self, OptimisticFinalityError> {
        let mut zk_registry = Registry::new_zk_verify_v1(
            admin.clone(),
            ZkFeePolicy {
                property: PropertyId::try_from(1).expect("property 1"),
                amount_atoms: 0,
                sink: fee_sink,
            },
        );
        // Activate type 36 at height 1 so program registration & proof verification work from height >= 2.
        let mut init_tx = [0u8; 32];
        init_tx[0] = 0xa1;
        zk_registry.apply(RegistryTx {
            txid: TxId::from_bytes(init_tx),
            actor: admin.clone(),
            height: 1,
            action: RegistryAction::Activate {
                types: vec![ZK_TX_TYPE],
                code_hash: [0x36; 32],
            },
        })?;

        let mut finalized_book = PqsbChannelBook::new();
        finalized_book.require_pq_attestation = true;

        Ok(Self {
            network,
            genesis_hash,
            binding_ctx: ZkBindingContext {
                genesis: genesis_hash,
                anchor,
            },
            admin,
            require_actual_verification: true,
            finalized_book,
            zk_registry,
            qproof_slots: QproofChannelAuthVerifier::new(),
            pending: BTreeMap::new(),
            pending_by_channel: BTreeMap::new(),
            provisional_destinations: BTreeMap::new(),
            pending_batch_steps: Vec::new(),
            staged_batch_book: None,
            pending_batch_channels: BTreeSet::new(),
            audit_log: BTreeMap::new(),
            next_admin_nonce: 2,
        })
    }

    pub fn finalized_book(&self) -> &PqsbChannelBook {
        &self.finalized_book
    }

    pub fn zk_registry(&self) -> &Registry {
        &self.zk_registry
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len() + self.pending_batch_steps.len()
    }

    pub fn audit_entry(&self, txid: &[u8; 32]) -> Option<&TransitionAuditEntry> {
        self.audit_log.get(txid)
    }

    pub fn status_counts(&self) -> (usize, usize, usize, usize) {
        let mut pend = 0;
        let mut fin = 0;
        let mut rej = 0;
        let mut exp = 0;
        for e in self.audit_log.values() {
            match e.status {
                ProvisionalStatus::Pending => pend += 1,
                ProvisionalStatus::Finalized => fin += 1,
                ProvisionalStatus::Rejected(_) => rej += 1,
                ProvisionalStatus::Expired => exp += 1,
            }
        }
        (pend, fin, rej, exp)
    }

    pub fn finalized_state_root(
        &self,
        block_height: u64,
        block_hash: [u8; 32],
    ) -> Result<[u8; 32], OptimisticFinalityError> {
        let root = CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
            &self.finalized_book,
            self.network,
            self.genesis_hash,
            block_height,
            block_hash,
            &[],
        )?;
        Ok(root.state_root())
    }

    /// Registers a `ZkSystem::QproofChannel` program in `Registry` with `statement_key = [1]`
    /// (single-use `transition_digest` nullifier) and `ZkEffect::ChannelTransitionAuth`.
    pub fn register_qproof_program(
        &mut self,
        height: u64,
        vk: &QproofChannelVerifyingKeyV1,
        verifier_version: u32,
        max_verify_ms: u32,
    ) -> Result<[u8; 32], OptimisticFinalityError> {
        let key_bytes = vk.encode();
        let ext = ZkProgramExt {
            z0_pins: Vec::new(),
            statement_key: vec![1], // lane 1 = transition_digest
        };
        let program_id = program_id_of_ext(
            ZkSystem::QproofChannel,
            &key_bytes,
            QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT,
            ZkEffect::ChannelTransitionAuth,
            verifier_version,
            max_verify_ms,
            &ext,
        );
        let nonce = self.next_admin_nonce;
        self.next_admin_nonce += 1;
        let mut txid_bytes = [0u8; 32];
        txid_bytes[0] = 0xb2;
        txid_bytes[24..32].copy_from_slice(&nonce.to_be_bytes());
        self.zk_registry.apply(RegistryTx {
            txid: TxId::from_bytes(txid_bytes),
            actor: self.admin.clone(),
            height,
            action: RegistryAction::RegisterZkProgram {
                system: ZkSystem::QproofChannel,
                program_id,
                key_bytes,
                public_input_layout: QPROOF_CHANNEL_PUBLIC_INPUT_LAYOUT,
                effect: ZkEffect::ChannelTransitionAuth,
                verifier_version,
                max_verify_ms,
                ext,
            },
        })?;
        Ok(program_id)
    }

    /// Registers a `ZkSystem::WhirChannel` program in `Registry` with `statement_key = [4]`
    /// (single-use `qproof_transition_digest` nullifier), `layout = 6`
    /// (`[bind, chain_genesis, prior_state, resulting_state, qproof_td, auth_commit]`),
    /// and `ZkEffect::ChannelTransitionAuth`.
    pub fn register_whir_program(
        &mut self,
        height: u64,
        vk: &WhirChannelVerifyingKeyV1,
        verifier_version: u32,
        max_verify_ms: u32,
    ) -> Result<[u8; 32], OptimisticFinalityError> {
        let key_bytes = vk.encode();
        let ext = ZkProgramExt {
            z0_pins: Vec::new(),
            statement_key: vec![4], // lane 4 = qproof_transition_digest
        };
        let program_id = program_id_of_ext(
            ZkSystem::WhirChannel,
            &key_bytes,
            WHIR_CHANNEL_PUBLIC_INPUT_LAYOUT,
            ZkEffect::ChannelTransitionAuth,
            verifier_version,
            max_verify_ms,
            &ext,
        );
        let nonce = self.next_admin_nonce;
        self.next_admin_nonce += 1;
        let mut txid_bytes = [0u8; 32];
        txid_bytes[0] = 0xb4;
        txid_bytes[24..32].copy_from_slice(&nonce.to_be_bytes());
        self.zk_registry.apply(RegistryTx {
            txid: TxId::from_bytes(txid_bytes),
            actor: self.admin.clone(),
            height,
            action: RegistryAction::RegisterZkProgram {
                system: ZkSystem::WhirChannel,
                program_id,
                key_bytes,
                public_input_layout: WHIR_CHANNEL_PUBLIC_INPUT_LAYOUT,
                effect: ZkEffect::ChannelTransitionAuth,
                verifier_version,
                max_verify_ms,
                ext,
            },
        })?;
        Ok(program_id)
    }

    /// Registers a `ZkSystem::WhirChannelBatch` program (`capacity in {1, 2, 4, 8, 16}`) in
    /// `Registry` with `statement_key = [4]` (single-use `batch_transitions_commitment` nullifier).
    pub fn register_whir_batch_program(
        &mut self,
        height: u64,
        vk: &WhirChannelBatchVerifyingKeyV1,
        verifier_version: u32,
        max_verify_ms: u32,
    ) -> Result<[u8; 32], OptimisticFinalityError> {
        let key_bytes = vk.encode();
        let ext = ZkProgramExt {
            z0_pins: Vec::new(),
            statement_key: vec![4], // lane 4 = batch_transitions_commitment
        };
        let program_id = program_id_of_ext(
            ZkSystem::WhirChannelBatch,
            &key_bytes,
            WHIR_CHANNEL_BATCH_PUBLIC_INPUT_LAYOUT,
            ZkEffect::ChannelTransitionAuth,
            verifier_version,
            max_verify_ms,
            &ext,
        );
        let nonce = self.next_admin_nonce;
        self.next_admin_nonce += 1;
        let mut txid_bytes = [0u8; 32];
        txid_bytes[0] = 0xb5;
        txid_bytes[24..32].copy_from_slice(&nonce.to_be_bytes());
        self.zk_registry.apply(RegistryTx {
            txid: TxId::from_bytes(txid_bytes),
            actor: self.admin.clone(),
            height,
            action: RegistryAction::RegisterZkProgram {
                system: ZkSystem::WhirChannelBatch,
                program_id,
                key_bytes,
                public_input_layout: WHIR_CHANNEL_BATCH_PUBLIC_INPUT_LAYOUT,
                effect: ZkEffect::ChannelTransitionAuth,
                verifier_version,
                max_verify_ms,
                ext,
            },
        })?;
        Ok(program_id)
    }

    pub fn credit_available(
        &mut self,
        account: AccountId,
        property_id: PropertyId,
        atoms: u128,
    ) -> Result<(), OptimisticFinalityError> {
        self.finalized_book
            .credit_available(account, property_id, atoms)?;
        Ok(())
    }

    /// Applies an initial channel funding `Commit` directly into `finalized_book`.
    pub fn apply_commit_tx(
        &mut self,
        block_height: u64,
        raw_tx: &[u8],
        parent_vin0: &ParentOutput,
    ) -> Result<AppliedPqsbTx, OptimisticFinalityError> {
        let applied = self.finalized_book.apply_raw_bitcoin_tx(
            self.network,
            block_height,
            raw_tx,
            parent_vin0,
            None,
        )?;
        Ok(applied)
    }

    /// Phase 1 (Optimistic Provisional Ack): validates classical L1 spend & channel invariants
    /// on a cloned candidate book and records a `Pending` transition WITHOUT mutating
    /// `finalized_book` or releasing provisional value.
    pub fn submit_provisional_rollover(
        &mut self,
        req: ProvisionalRolloverRequest<'_>,
    ) -> Result<ProvisionalAck, OptimisticFinalityError> {
        let t0 = Instant::now();

        // 1. Validate registered verifier program & pinned version before staging.
        let program = self.zk_registry.zk_program(&req.program_id).ok_or(
            OptimisticFinalityError::ProgramNotRegistered(req.program_id),
        )?;
        let program_system = program.system;
        if program.effect != ZkEffect::ChannelTransitionAuth {
            return Err(OptimisticFinalityError::ProofRejected(
                "ProgramEffectMustBeChannelTransitionAuth".into(),
            ));
        }
        if program.verifier_version != req.expected_verifier_version {
            return Err(OptimisticFinalityError::VerifierVersionMismatch {
                expected: program.verifier_version,
                got: req.expected_verifier_version,
            });
        }
        let (arm, lms_pubkey_a, lms_pubkey_b, policy_id) = match program_system {
            ZkSystem::QproofChannel => {
                let vk = QproofChannelVerifyingKeyV1::decode(&program.key_bytes)
                    .map_err(|_| OptimisticFinalityError::ProofRejected("MalformedKey".into()))?;
                (vk.arm, vk.lms_pubkey_a, vk.lms_pubkey_b, vk.policy_id)
            }
            ZkSystem::WhirChannel => {
                let vk = WhirChannelVerifyingKeyV1::decode(&program.key_bytes)
                    .map_err(|_| OptimisticFinalityError::ProofRejected("MalformedKey".into()))?;
                if vk.chain_genesis_hash != self.genesis_hash {
                    return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                        "registered WHIR key chain_genesis_hash mismatches engine genesis_hash",
                    ));
                }
                (vk.arm, vk.lms_pubkey_a, vk.lms_pubkey_b, vk.policy_id)
            }
            other => {
                return Err(OptimisticFinalityError::ProgramSystemMismatch {
                    expected: ZkSystem::WhirChannel,
                    got: other,
                });
            }
        };

        // 2. Parse positional IO & carrier to inspect source/dest channel and hook.
        let io = extract_positional_io(self.network, req.raw_tx, req.parent_vin0)
            .map_err(RolloverError::from)?;
        if self.pending.contains_key(&io.txid_display)
            || self.audit_log.contains_key(&io.txid_display)
        {
            return Err(OptimisticFinalityError::DuplicateTransition(
                io.txid_display,
            ));
        }
        if let Some(&existing_txid) = self.pending_by_channel.get(&io.sender_identifier) {
            return Err(OptimisticFinalityError::ChannelHasPendingTransition {
                channel: io.sender_identifier,
                pending_txid: existing_txid,
            });
        }
        if io.op_returns.len() != 1 {
            return Err(RolloverError::InvalidCarrier(
                "provisional rollover requires exactly one OP_RETURN",
            )
            .into());
        }
        let payload = match parse_tradelayer_carrier(&io.op_returns[0].1)? {
            PqsbProtocolPayload::ChannelRollover(p) => p,
            _ => {
                return Err(RolloverError::InvalidCarrier(
                    "provisional submission requires Type-37 ChannelRollover",
                )
                .into())
            }
        };
        let observed_hook = payload
            .pq_attestation_hook
            .clone()
            .ok_or(OptimisticFinalityError::MissingOnchainHook)?;
        if observed_hook.scheme != arm.hook_scheme() {
            return Err(OptimisticFinalityError::InvalidHook(
                "OP_RETURN hook scheme mismatches registered channel arm",
            ));
        }

        // Capture pre-transition balances and state root from finalized_book (untouched!).
        let from_id = AccountId::try_from(io.sender_identifier.as_str())
            .map_err(|_| RolloverError::InvalidAccount(io.sender_identifier.clone()))?;
        let prop = PropertyId::try_from(req.property_id)
            .map_err(|_| RolloverError::InvalidPropertyId(req.property_id))?;
        let from_rec = self
            .finalized_book
            .channel(&from_id)
            .ok_or_else(|| RolloverError::ChannelNotFound(io.sender_identifier.clone()))?;
        let bal_a_before = from_rec.balance_atoms(crate::ledger::ChannelSide::A, prop);
        let bal_b_before = from_rec.balance_atoms(crate::ledger::ChannelSide::B, prop);
        let fee_sink_before = self.finalized_book.fee_sink_atoms(prop);
        let seq_before = from_rec.rollover_seq;
        let auth_a = from_rec
            .withdraw_authority(crate::ledger::ChannelSide::A)
            .map(|a| a.as_str().to_owned())
            .unwrap_or_default();
        let auth_b = from_rec
            .withdraw_authority(crate::ledger::ChannelSide::B)
            .map(|a| a.as_str().to_owned())
            .unwrap_or_default();
        let state_root_before = self.finalized_state_root(req.block_height, req.block_hash)?;

        // 3. Validate full Bitcoin L1 spend + positional IO + conservation on a CLONE.
        let mut staged_book = self.finalized_book.clone();
        staged_book.require_pq_attestation = true;
        let applied = staged_book.apply_raw_bitcoin_tx(
            self.network,
            req.block_height,
            req.raw_tx,
            req.parent_vin0,
            req.raw_parent_tx_for_p2wsh,
        )?;
        let (from_channel, to_channel, rollover_seq) = match applied {
            AppliedPqsbTx::ChannelRollover {
                from_channel,
                to_channel,
                rollover_seq,
                ..
            } => (
                from_channel.as_str().to_owned(),
                to_channel.as_str().to_owned(),
                rollover_seq,
            ),
            _ => {
                return Err(
                    RolloverError::InvalidCarrier("expected ChannelRollover outcome").into(),
                )
            }
        };

        let to_id = AccountId::try_from(to_channel.as_str())
            .map_err(|_| RolloverError::InvalidAccount(to_channel.clone()))?;
        let to_rec = staged_book
            .channel(&to_id)
            .expect("staged destination channel exists");
        let bal_a_after = to_rec.balance_atoms(crate::ledger::ChannelSide::A, prop);
        let bal_b_after = to_rec.balance_atoms(crate::ledger::ChannelSide::B, prop);
        let fee_sink_after = staged_book.fee_sink_atoms(prop);
        let delta = payload
            .deltas
            .iter()
            .find(|d| d.property_id == req.property_id)
            .copied()
            .unwrap_or(RolloverDelta {
                property_id: req.property_id,
                delta_a_atoms: 0,
                delta_b_atoms: 0,
                fee_sink_atoms: 0,
            });
        let next_spk = io
            .spendable_outputs
            .first()
            .expect("destination output verified")
            .script_pubkey
            .clone();

        // Compute canonical prior & resulting state commitments bound to chain_genesis_hash.
        let max_whir_atoms: u128 = 1u128 << 51;
        if program_system == ZkSystem::WhirChannel
            && (bal_a_before >= max_whir_atoms
                || bal_b_before >= max_whir_atoms
                || fee_sink_before >= max_whir_atoms
                || bal_a_after >= max_whir_atoms
                || bal_b_after >= max_whir_atoms
                || fee_sink_after >= max_whir_atoms
                || seq_before >= (1u64 << 51)
                || rollover_seq >= (1u64 << 51))
        {
            return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                "WHIR channel circuit requires 51-bit bounded balances and sequence numbers",
            ));
        }
        let auth_policy_hash = compute_whir_auth_policy_hash(&auth_a, &auth_b, &policy_id);
        let lms_pubkeys_hash = compute_whir_lms_pubkeys_hash(&lms_pubkey_a, &lms_pubkey_b);
        let domain_root =
            compute_whir_domain_root(&self.genesis_hash, &auth_policy_hash, &lms_pubkeys_hash);
        let prev_spk_hash = sha256(&req.parent_vin0.script_pubkey);
        let next_spk_hash = sha256(&next_spk);
        let prior_state_commitment = compute_whir_state_commitment(
            &domain_root,
            &prev_spk_hash,
            bal_a_before as u64,
            bal_b_before as u64,
            fee_sink_before as u64,
            seq_before,
        );
        let resulting_state_commitment = compute_whir_state_commitment(
            &domain_root,
            &next_spk_hash,
            bal_a_after as u64,
            bal_b_after as u64,
            fee_sink_after as u64,
            rollover_seq,
        );

        let net_name = match self.network {
            AdmissionNetwork::Mainnet => "mainnet",
            AdmissionNetwork::Testnet => {
                if hex_lower(&self.genesis_hash) == BITCOIN_TESTNET4_GENESIS_HEX {
                    "testnet4"
                } else {
                    "testnet"
                }
            }
            AdmissionNetwork::Regtest => "regtest",
        };
        let stmt = QproofChannelTransitionStatement {
            network: net_name.to_owned(),
            arm,
            prev_outpoint: ParentOutpoint {
                txid_raw: io.vin0_outpoint.txid_raw,
                vout: io.vin0_outpoint.vout,
            },
            prev_channel_spk: req.parent_vin0.script_pubkey.clone(),
            next_channel_spk: next_spk,
            rollover_seq,
            property_id: req.property_id,
            balance_a_before: bal_a_before,
            balance_b_before: bal_b_before,
            delta,
            balance_a_after: bal_a_after,
            balance_b_after: bal_b_after,
            withdraw_authority_a: auth_a,
            withdraw_authority_b: auth_b,
            lms_pubkey_a,
            lms_pubkey_b,
            tap_manifest_next_commitment: req.tap_manifest_next_commitment,
        };
        let transition_digest = stmt.transition_digest();
        let provisional_state_root = CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
            &staged_book,
            self.network,
            self.genesis_hash,
            req.block_height,
            req.block_hash,
            &[],
        )?
        .state_root();

        let txid = io.txid_display;
        self.pending.insert(
            txid,
            PendingChannelTransition {
                transition_txid: txid,
                system: program_system,
                from_channel: from_channel.clone(),
                to_channel: to_channel.clone(),
                program_id: req.program_id,
                expected_verifier_version: req.expected_verifier_version,
                arm,
                expiry_height: req.expiry_height,
                transition_digest,
                prior_state_commitment,
                resulting_state_commitment,
                tap_manifest_next_commitment: req.tap_manifest_next_commitment,
                observed_hook: observed_hook.clone(),
                state_root_before,
                lms_pubkey_a,
                lms_pubkey_b,
                staged_block_height: req.block_height,
                raw_tx: req.raw_tx.to_vec(),
                parent_vin0: req.parent_vin0.clone(),
                raw_parent_tx_for_p2wsh: req.raw_parent_tx_for_p2wsh.map(|b| b.to_vec()),
            },
        );
        self.pending_by_channel.insert(from_channel.clone(), txid);
        self.provisional_destinations
            .insert(to_channel.clone(), txid);
        self.audit_log.insert(
            txid,
            TransitionAuditEntry {
                transition_txid: txid,
                status: ProvisionalStatus::Pending,
                system: program_system,
                from_channel: from_channel.clone(),
                to_channel: to_channel.clone(),
                rollover_seq,
                program_id: req.program_id,
                verifier_version: req.expected_verifier_version,
                transition_digest,
                prior_state_commitment,
                resulting_state_commitment,
                state_root_before,
                state_root_after: None,
                assurance_kind: None,
                lms_slot_a: None,
                lms_slot_b: None,
            },
        );

        Ok(ProvisionalAck {
            transition_txid: txid,
            status: ProvisionalStatus::Pending,
            system: program_system,
            from_channel,
            to_channel,
            rollover_seq,
            program_id: req.program_id,
            verifier_version: req.expected_verifier_version,
            expiry_height: req.expiry_height,
            transition_digest,
            prior_state_commitment,
            resulting_state_commitment,
            observed_hook: observed_hook.encode(),
            finalized_state_root_before: state_root_before,
            provisional_state_root,
            stage_us: t0.elapsed().as_micros(),
        })
    }

    fn release_pending_locks(&mut self, pending: &PendingChannelTransition) {
        self.pending_by_channel.remove(&pending.from_channel);
        self.provisional_destinations.remove(&pending.to_channel);
    }

    fn reject_pending(&mut self, pending: PendingChannelTransition, reason: String) {
        self.release_pending_locks(&pending);
        if let Some(entry) = self.audit_log.get_mut(&pending.transition_txid) {
            entry.status = ProvisionalStatus::Rejected(reason);
        }
    }

    fn expire_one(&mut self, pending: PendingChannelTransition) {
        self.release_pending_locks(&pending);
        if let Some(entry) = self.audit_log.get_mut(&pending.transition_txid) {
            entry.status = ProvisionalStatus::Expired;
        }
    }

    /// Phase 2 (Verified Finalization): dispatches the follow-on Qproof through TradeLayer's
    /// `ZkVerifyV1` `Registry` and `verifier`, enforcing authoritative cryptographic assurance,
    /// exact verifier version, exact transition identity, hook binding, and OTS slot uniqueness.
    ///
    /// Any failure leaves `finalized_book` byte-for-byte unchanged (atomic recovery).
    pub fn finalize_with_proof(
        &mut self,
        req: FinalizeProofRequest<'_>,
        verifier: &dyn ZkVerifier,
    ) -> Result<FinalityReceipt, OptimisticFinalityError> {
        let Some(pending) = self.pending.remove(&req.transition_txid) else {
            if let Some(entry) = self.audit_log.get(&req.transition_txid) {
                return Err(OptimisticFinalityError::TransitionNotPending {
                    txid: req.transition_txid,
                    status: entry.status.as_tag().to_owned(),
                });
            }
            return Err(OptimisticFinalityError::TransitionNotFound(
                req.transition_txid,
            ));
        };

        // 1. Fail-closed expiry gate.
        if req.current_height > pending.expiry_height {
            let exp = pending.expiry_height;
            self.expire_one(pending);
            return Err(OptimisticFinalityError::ProofExpired {
                txid: req.transition_txid,
                expiry_height: exp,
                current_height: req.current_height,
            });
        }

        // 2. Refuse mock or receipt-replay-only verifiers when actual verification is required!
        let assurance = verifier.assurance_kind();
        if self.require_actual_verification && !assurance.is_authoritative() {
            self.reject_pending(
                pending,
                format!("NonAuthoritativeVerifier({})", assurance.as_str()),
            );
            return Err(OptimisticFinalityError::NonAuthoritativeVerifier(assurance));
        }

        // 3. Verify pinned verifier version matches both provisional binding and Registry entry.
        if req.submitted_verifier_version != pending.expected_verifier_version {
            let expected = pending.expected_verifier_version;
            self.reject_pending(
                pending,
                format!(
                    "VerifierVersionMismatch(expected={expected},got={})",
                    req.submitted_verifier_version
                ),
            );
            return Err(OptimisticFinalityError::VerifierVersionMismatch {
                expected,
                got: req.submitted_verifier_version,
            });
        }
        let Some(program) = self.zk_registry.zk_program(&pending.program_id).cloned() else {
            let pid = pending.program_id;
            self.reject_pending(pending, "ProgramNotRegistered".into());
            return Err(OptimisticFinalityError::ProgramNotRegistered(pid));
        };
        if program.verifier_version != req.submitted_verifier_version {
            let expected = program.verifier_version;
            self.reject_pending(pending, "RegistryVerifierVersionMismatch".into());
            return Err(OptimisticFinalityError::VerifierVersionMismatch {
                expected,
                got: req.submitted_verifier_version,
            });
        }

        // 4. Verify exact intended token-state transition identity and OP_RETURN hook binding.
        if req.submitted_transition_digest != pending.transition_digest {
            self.reject_pending(pending, "TransitionDigestMismatch".into());
            return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                "submitted transition_digest does not match provisional transition",
            ));
        }
        let expected_hook = expected_qproof_onchain_hook(pending.arm, &req.expected_hook_digest);
        if expected_hook != pending.observed_hook {
            self.reject_pending(pending, "OnchainHookDigestMismatch".into());
            return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                "proof hook digest does not match provisional OP_RETURN hook",
            ));
        }

        // 5. Dispatch through TradeLayer's ZkVerifyV1 Registry (clone-validate-commit on Registry!).
        struct TimedVerifier<'v> {
            inner: &'v dyn ZkVerifier,
            verify_us: std::cell::Cell<u128>,
        }
        impl ZkVerifier for TimedVerifier<'_> {
            fn assurance_kind(&self) -> VerifierAssuranceKind {
                self.inner.assurance_kind()
            }
            fn supports_version(&self, system: ZkSystem, verifier_version: u32) -> bool {
                self.inner.supports_version(system, verifier_version)
            }
            fn verify(
                &self,
                system: ZkSystem,
                key_bytes: &[u8],
                num_steps: u32,
                public_inputs: &[[u8; 32]],
                proof: &[u8],
            ) -> Result<crate::zk_verify::VerifiedStatement, ZkReject> {
                let tv = Instant::now();
                let res = self
                    .inner
                    .verify(system, key_bytes, num_steps, public_inputs, proof);
                self.verify_us.set(tv.elapsed().as_micros());
                res
            }
            fn verify_versioned(
                &self,
                system: ZkSystem,
                verifier_version: u32,
                key_bytes: &[u8],
                num_steps: u32,
                public_inputs: &[[u8; 32]],
                proof: &[u8],
            ) -> Result<crate::zk_verify::VerifiedStatement, ZkReject> {
                let tv = Instant::now();
                let res = self.inner.verify_versioned(
                    system,
                    verifier_version,
                    key_bytes,
                    num_steps,
                    public_inputs,
                    proof,
                );
                self.verify_us.set(tv.elapsed().as_micros());
                res
            }
        }

        let t_dispatch = Instant::now();
        let bind_el = binding_element(
            &self.binding_ctx,
            req.actor,
            pending.expiry_height,
            &pending.program_id,
        );
        let (public_inputs, predecoded_slots, auth_transition_commitment) = match pending.system {
            ZkSystem::QproofChannel => (
                vec![bind_el, pending.transition_digest, req.expected_hook_digest],
                None,
                [0u8; 32],
            ),
            ZkSystem::WhirChannel => {
                let Some(proof_body) = req.proof_envelope.get(4..) else {
                    self.reject_pending(pending, "MalformedProofEnvelope".into());
                    return Err(OptimisticFinalityError::ProofRejected(
                        "MalformedProofEnvelope".into(),
                    ));
                };
                let whir_blob = match WhirChannelProofBlobV1::decode(pending.arm, proof_body) {
                    Ok(b) => b,
                    Err(e) => {
                        let msg = format!("{e:?}");
                        self.reject_pending(pending, msg.clone());
                        return Err(OptimisticFinalityError::ProofRejected(msg));
                    }
                };
                let (slot_a, slot_b) = match whir_blob.qproof.slots() {
                    Ok(s) => s,
                    Err(e) => {
                        let msg = format!("{e:?}");
                        self.reject_pending(pending, msg.clone());
                        return Err(OptimisticFinalityError::ProofRejected(msg));
                    }
                };
                let computed_sync_hook = compute_qproof_hook_digest(
                    &pending.transition_digest,
                    &whir_blob.qproof.sig_a,
                    &whir_blob.qproof.sig_b,
                    pending.tap_manifest_next_commitment,
                );
                let computed_opt_hook = compute_provisional_hook_digest(
                    &pending.transition_digest,
                    pending.tap_manifest_next_commitment,
                );
                if req.expected_hook_digest != computed_sync_hook
                    && req.expected_hook_digest != computed_opt_hook
                {
                    self.reject_pending(pending, "WhirHookDigestMismatch".into());
                    return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                        "WHIR proof hook digest mismatches provisional/synchronous hook commitment",
                    ));
                }
                let auth_commit = compute_whir_auth_transition_commitment(
                    &pending.prior_state_commitment,
                    &pending.resulting_state_commitment,
                    &pending.transition_digest,
                    slot_a,
                    slot_b,
                );
                (
                    vec![
                        bind_el,
                        self.genesis_hash,
                        pending.prior_state_commitment,
                        pending.resulting_state_commitment,
                        pending.transition_digest,
                        auth_commit,
                    ],
                    Some((slot_a, slot_b)),
                    auth_commit,
                )
            }
            other => {
                self.reject_pending(pending, format!("UnsupportedSystem({other:?})"));
                return Err(OptimisticFinalityError::ProgramSystemMismatch {
                    expected: ZkSystem::WhirChannel,
                    got: other,
                });
            }
        };
        let payload = ZkVerifyPayload {
            system: pending.system.code(),
            program_id: pending.program_id,
            public_inputs,
            proof: req.proof_envelope.to_vec(),
            expiry: pending.expiry_height,
        };
        let mut trial_registry = self.zk_registry.clone();
        let mut budget = ZkBlockBudget::default();
        let timed = TimedVerifier {
            inner: verifier,
            verify_us: std::cell::Cell::new(0),
        };
        let outcome = trial_registry.record_zk_verify(
            TxId::from_bytes(req.proof_txid),
            req.actor,
            req.current_height,
            &payload,
            &self.binding_ctx,
            &mut budget,
            &timed,
        );
        let total_dispatch_verify_us = t_dispatch.elapsed().as_micros();
        let verify_us = timed.verify_us.get();
        let dispatch_us = total_dispatch_verify_us.saturating_sub(verify_us);

        match outcome {
            Ok(ZkOutcome::Verified(_receipt)) => {}
            Ok(ZkOutcome::Rejected(ZkRejectReason::Verifier(ZkReject::VerifierUnavailable))) => {
                // Keep provisional state recoverable (do NOT finalize; re-insert pending) so
                // an unavailable verifier never causes silent finality or silent state corruption.
                self.pending.insert(pending.transition_txid, pending);
                return Err(OptimisticFinalityError::VerifierUnavailable);
            }
            Ok(ZkOutcome::Rejected(reason)) => {
                let msg = format!("{reason:?}");
                self.reject_pending(pending, msg.clone());
                return Err(OptimisticFinalityError::ProofRejected(msg));
            }
            Err(reg_err) => {
                let msg = format!("{reg_err:?}");
                self.reject_pending(pending, msg.clone());
                return Err(OptimisticFinalityError::Registry(reg_err));
            }
        }

        // 6. Enforce single-use LMS OTS slots atomically before committing!
        let (slot_a, slot_b) = if let Some(slots) = predecoded_slots {
            slots
        } else {
            let proof_body = req
                .proof_envelope
                .get(4..)
                .ok_or_else(|| OptimisticFinalityError::ProofRejected("ProofEnvelope".into()))?;
            let blob = QproofChannelProofBlobV1::decode(pending.arm, proof_body)
                .map_err(|e| OptimisticFinalityError::ProofRejected(format!("{e:?}")))?;
            blob.slots()
                .map_err(|e| OptimisticFinalityError::ProofRejected(format!("{e:?}")))?
        };
        let final_auth_commit = if pending.system == ZkSystem::WhirChannel {
            auth_transition_commitment
        } else {
            compute_whir_auth_transition_commitment(
                &pending.prior_state_commitment,
                &pending.resulting_state_commitment,
                &pending.transition_digest,
                slot_a,
                slot_b,
            )
        };

        if self
            .qproof_slots
            .is_slot_spent(&pending.lms_pubkey_a, slot_a)
        {
            self.reject_pending(pending, format!("LmsSlotAlreadyUsed(A,{slot_a})"));
            return Err(OptimisticFinalityError::OtsSlotAlreadyUsed {
                party: "A",
                slot: slot_a,
            });
        }
        if self
            .qproof_slots
            .is_slot_spent(&pending.lms_pubkey_b, slot_b)
        {
            self.reject_pending(pending, format!("LmsSlotAlreadyUsed(B,{slot_b})"));
            return Err(OptimisticFinalityError::OtsSlotAlreadyUsed {
                party: "B",
                slot: slot_b,
            });
        }

        // 7. Atomic Finality Commit: apply the verified transition onto a clone of the CURRENT
        //    `finalized_book` (so concurrent pending channels never clobber one another!),
        //    mark already-verified OTS slots consumed, and commit Registry & book together!
        let t_commit = Instant::now();
        let mut next_book = self.finalized_book.clone();
        next_book.require_pq_attestation = true;
        if let Err(err) = next_book.apply_raw_bitcoin_tx(
            self.network,
            pending.staged_block_height,
            &pending.raw_tx,
            &pending.parent_vin0,
            pending.raw_parent_tx_for_p2wsh.as_deref(),
        ) {
            self.reject_pending(pending, format!("CommitApplyFailed({err})"));
            return Err(OptimisticFinalityError::Rollover(err));
        }

        let state_root_after = CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
            &next_book,
            self.network,
            self.genesis_hash,
            req.current_height,
            req.block_hash,
            &[],
        )?
        .state_root();

        self.qproof_slots
            .mark_verified_slot_spent("A", pending.lms_pubkey_a, slot_a)
            .map_err(|_| OptimisticFinalityError::OtsSlotAlreadyUsed {
                party: "A",
                slot: slot_a,
            })?;
        self.qproof_slots
            .mark_verified_slot_spent("B", pending.lms_pubkey_b, slot_b)
            .map_err(|_| OptimisticFinalityError::OtsSlotAlreadyUsed {
                party: "B",
                slot: slot_b,
            })?;

        self.zk_registry = trial_registry;
        self.finalized_book = next_book;
        self.release_pending_locks(&pending);
        if let Some(entry) = self.audit_log.get_mut(&pending.transition_txid) {
            entry.status = ProvisionalStatus::Finalized;
            entry.state_root_after = Some(state_root_after);
            entry.assurance_kind = Some(assurance);
            entry.lms_slot_a = Some(slot_a);
            entry.lms_slot_b = Some(slot_b);
        }
        let commit_us = t_commit.elapsed().as_micros();

        Ok(FinalityReceipt {
            transition_txid: pending.transition_txid,
            proof_txid: req.proof_txid,
            status: ProvisionalStatus::Finalized,
            system: pending.system,
            program_id: pending.program_id,
            verifier_version: program.verifier_version,
            assurance_kind: assurance,
            transition_digest: pending.transition_digest,
            prior_state_commitment: pending.prior_state_commitment,
            resulting_state_commitment: pending.resulting_state_commitment,
            auth_transition_commitment: final_auth_commit,
            hook_digest: req.expected_hook_digest,
            lms_slot_a: slot_a,
            lms_slot_b: slot_b,
            state_root_before: pending.state_root_before,
            state_root_after,
            finalized_height: req.current_height,
            dispatch_us,
            verify_us,
            commit_us,
        })
    }

    /// Phase 1 (Batched Optimistic Provisional Ack): stages one chained rollover inside an
    /// active unfinalized batch (`1..=K` transitions) against `staged_batch_book`, leaving
    /// `finalized_book` 100% untouched and locking all touched channels against withdrawal.
    pub fn submit_provisional_batch_step(
        &mut self,
        req: ProvisionalRolloverRequest<'_>,
    ) -> Result<ProvisionalAck, OptimisticFinalityError> {
        let t0 = Instant::now();
        let program = self.zk_registry.zk_program(&req.program_id).ok_or(
            OptimisticFinalityError::ProgramNotRegistered(req.program_id),
        )?;
        if program.system != ZkSystem::WhirChannelBatch {
            return Err(OptimisticFinalityError::ProgramSystemMismatch {
                expected: ZkSystem::WhirChannelBatch,
                got: program.system,
            });
        }
        if program.effect != ZkEffect::ChannelTransitionAuth {
            return Err(OptimisticFinalityError::ProofRejected(
                "ProgramEffectMustBeChannelTransitionAuth".into(),
            ));
        }
        if program.verifier_version != req.expected_verifier_version {
            return Err(OptimisticFinalityError::VerifierVersionMismatch {
                expected: program.verifier_version,
                got: req.expected_verifier_version,
            });
        }
        let vk = WhirChannelBatchVerifyingKeyV1::decode(&program.key_bytes)
            .map_err(|_| OptimisticFinalityError::ProofRejected("MalformedKey".into()))?;
        if vk.chain_genesis_hash != self.genesis_hash {
            return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                "registered WHIR batch key chain_genesis_hash mismatches engine genesis_hash",
            ));
        }
        if self.pending_batch_steps.len() >= vk.capacity as usize {
            return Err(OptimisticFinalityError::ProofRejected(
                "BatchCapacityExceeded".into(),
            ));
        }
        if let Some(first) = self.pending_batch_steps.first() {
            if first.base.lms_pubkey_a != vk.lms_pubkey_a
                || first.base.lms_pubkey_b != vk.lms_pubkey_b
                || first.shadow_authority_id != vk.shadow_authority_id
                || first.policy_id != vk.policy_id
            {
                return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                    "batch step key/policy mismatches active pending batch",
                ));
            }
        }

        let io = extract_positional_io(self.network, req.raw_tx, req.parent_vin0)
            .map_err(RolloverError::from)?;
        if self.pending.contains_key(&io.txid_display)
            || self.audit_log.contains_key(&io.txid_display)
        {
            return Err(OptimisticFinalityError::DuplicateTransition(
                io.txid_display,
            ));
        }
        if io.op_returns.len() != 1 {
            return Err(RolloverError::InvalidCarrier(
                "provisional batch rollover requires exactly one OP_RETURN",
            )
            .into());
        }
        let payload = match parse_tradelayer_carrier(&io.op_returns[0].1)? {
            PqsbProtocolPayload::ChannelRollover(p) => p,
            _ => {
                return Err(RolloverError::InvalidCarrier(
                    "provisional batch step requires Type-37 ChannelRollover",
                )
                .into())
            }
        };
        let observed_hook = payload
            .pq_attestation_hook
            .clone()
            .ok_or(OptimisticFinalityError::MissingOnchainHook)?;
        if observed_hook.scheme != vk.arm.hook_scheme() {
            return Err(OptimisticFinalityError::InvalidHook(
                "OP_RETURN hook scheme mismatches registered WHIR batch arm",
            ));
        }

        let base_book = self
            .staged_batch_book
            .as_ref()
            .unwrap_or(&self.finalized_book);
        let from_id = AccountId::try_from(io.sender_identifier.as_str())
            .map_err(|_| RolloverError::InvalidAccount(io.sender_identifier.clone()))?;
        let prop = PropertyId::try_from(req.property_id)
            .map_err(|_| RolloverError::InvalidPropertyId(req.property_id))?;
        let from_rec = base_book
            .channel(&from_id)
            .ok_or_else(|| RolloverError::ChannelNotFound(io.sender_identifier.clone()))?;
        let bal_a_before = from_rec.balance_atoms(crate::ledger::ChannelSide::A, prop);
        let bal_b_before = from_rec.balance_atoms(crate::ledger::ChannelSide::B, prop);
        let fee_sink_before = base_book.fee_sink_atoms(prop);
        let seq_before = from_rec.rollover_seq;
        let auth_a = from_rec
            .withdraw_authority(crate::ledger::ChannelSide::A)
            .map(|a| a.as_str().to_owned())
            .unwrap_or_default();
        let auth_b = from_rec
            .withdraw_authority(crate::ledger::ChannelSide::B)
            .map(|a| a.as_str().to_owned())
            .unwrap_or_default();
        let state_root_before = self.finalized_state_root(req.block_height, req.block_hash)?;

        let mut next_staged = base_book.clone();
        next_staged.require_pq_attestation = true;
        let applied = next_staged.apply_raw_bitcoin_tx(
            self.network,
            req.block_height,
            req.raw_tx,
            req.parent_vin0,
            req.raw_parent_tx_for_p2wsh,
        )?;
        let (from_channel, to_channel, rollover_seq) = match applied {
            AppliedPqsbTx::ChannelRollover {
                from_channel,
                to_channel,
                rollover_seq,
                ..
            } => (
                from_channel.as_str().to_owned(),
                to_channel.as_str().to_owned(),
                rollover_seq,
            ),
            _ => {
                return Err(
                    RolloverError::InvalidCarrier("expected ChannelRollover outcome").into(),
                )
            }
        };

        let to_id = AccountId::try_from(to_channel.as_str())
            .map_err(|_| RolloverError::InvalidAccount(to_channel.clone()))?;
        let to_rec = next_staged
            .channel(&to_id)
            .expect("staged destination channel exists");
        let bal_a_after = to_rec.balance_atoms(crate::ledger::ChannelSide::A, prop);
        let bal_b_after = to_rec.balance_atoms(crate::ledger::ChannelSide::B, prop);
        let fee_sink_after = next_staged.fee_sink_atoms(prop);
        let delta = payload
            .deltas
            .iter()
            .find(|d| d.property_id == req.property_id)
            .copied()
            .unwrap_or(RolloverDelta {
                property_id: req.property_id,
                delta_a_atoms: 0,
                delta_b_atoms: 0,
                fee_sink_atoms: 0,
            });
        let next_spk = io
            .spendable_outputs
            .first()
            .expect("destination output verified")
            .script_pubkey
            .clone();

        let max_whir_atoms: u128 = 1u128 << 51;
        if bal_a_before >= max_whir_atoms
            || bal_b_before >= max_whir_atoms
            || fee_sink_before >= max_whir_atoms
            || bal_a_after >= max_whir_atoms
            || bal_b_after >= max_whir_atoms
            || fee_sink_after >= max_whir_atoms
            || delta.fee_sink_atoms >= max_whir_atoms
            || seq_before >= (1u64 << 51)
            || rollover_seq >= (1u64 << 51)
        {
            return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                "WHIR batch circuit requires 51-bit bounded balances and sequences",
            ));
        }

        let auth_policy_hash = compute_whir_auth_policy_hash(&auth_a, &auth_b, &vk.policy_id);
        let lms_pubkeys_hash = compute_whir_lms_pubkeys_hash(&vk.lms_pubkey_a, &vk.lms_pubkey_b);
        let domain_root =
            compute_whir_domain_root(&self.genesis_hash, &auth_policy_hash, &lms_pubkeys_hash);
        let prev_spk_hash = sha256(&req.parent_vin0.script_pubkey);
        let next_spk_hash = sha256(&next_spk);
        let prior_state_commitment = compute_whir_state_commitment(
            &domain_root,
            &prev_spk_hash,
            bal_a_before as u64,
            bal_b_before as u64,
            fee_sink_before as u64,
            seq_before,
        );
        let resulting_state_commitment = compute_whir_state_commitment(
            &domain_root,
            &next_spk_hash,
            bal_a_after as u64,
            bal_b_after as u64,
            fee_sink_after as u64,
            rollover_seq,
        );

        let net_name = match self.network {
            AdmissionNetwork::Mainnet => "mainnet",
            AdmissionNetwork::Testnet => {
                if hex_lower(&self.genesis_hash) == BITCOIN_TESTNET4_GENESIS_HEX {
                    "testnet4"
                } else {
                    "testnet"
                }
            }
            AdmissionNetwork::Regtest => "regtest",
        };
        let stmt = QproofChannelTransitionStatement {
            network: net_name.to_owned(),
            arm: vk.arm,
            prev_outpoint: ParentOutpoint {
                txid_raw: io.vin0_outpoint.txid_raw,
                vout: io.vin0_outpoint.vout,
            },
            prev_channel_spk: req.parent_vin0.script_pubkey.clone(),
            next_channel_spk: next_spk,
            rollover_seq,
            property_id: req.property_id,
            balance_a_before: bal_a_before,
            balance_b_before: bal_b_before,
            delta,
            balance_a_after: bal_a_after,
            balance_b_after: bal_b_after,
            withdraw_authority_a: auth_a,
            withdraw_authority_b: auth_b,
            lms_pubkey_a: vk.lms_pubkey_a,
            lms_pubkey_b: vk.lms_pubkey_b,
            tap_manifest_next_commitment: req.tap_manifest_next_commitment,
        };
        let transition_digest = stmt.transition_digest();
        let provisional_state_root = CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
            &next_staged,
            self.network,
            self.genesis_hash,
            req.block_height,
            req.block_hash,
            &[],
        )?
        .state_root();

        let txid = io.txid_display;
        self.pending_batch_steps.push(PendingBatchStep {
            base: PendingChannelTransition {
                transition_txid: txid,
                system: ZkSystem::WhirChannelBatch,
                from_channel: from_channel.clone(),
                to_channel: to_channel.clone(),
                program_id: req.program_id,
                expected_verifier_version: req.expected_verifier_version,
                arm: vk.arm,
                expiry_height: req.expiry_height,
                transition_digest,
                prior_state_commitment,
                resulting_state_commitment,
                tap_manifest_next_commitment: req.tap_manifest_next_commitment,
                observed_hook: observed_hook.clone(),
                state_root_before,
                lms_pubkey_a: vk.lms_pubkey_a,
                lms_pubkey_b: vk.lms_pubkey_b,
                staged_block_height: req.block_height,
                raw_tx: req.raw_tx.to_vec(),
                parent_vin0: req.parent_vin0.clone(),
                raw_parent_tx_for_p2wsh: req.raw_parent_tx_for_p2wsh.map(|b| b.to_vec()),
            },
            next_spk_hash,
            bal_a_after: bal_a_after as u64,
            bal_b_after: bal_b_after as u64,
            fee_atoms: delta.fee_sink_atoms as u64,
            shadow_authority_id: vk.shadow_authority_id,
            policy_id: vk.policy_id,
        });
        self.pending_batch_channels.insert(from_channel.clone());
        self.pending_batch_channels.insert(to_channel.clone());
        self.staged_batch_book = Some(next_staged);
        self.audit_log.insert(
            txid,
            TransitionAuditEntry {
                transition_txid: txid,
                status: ProvisionalStatus::Pending,
                system: ZkSystem::WhirChannelBatch,
                from_channel: from_channel.clone(),
                to_channel: to_channel.clone(),
                rollover_seq,
                program_id: req.program_id,
                verifier_version: req.expected_verifier_version,
                transition_digest,
                prior_state_commitment,
                resulting_state_commitment,
                state_root_before,
                state_root_after: None,
                assurance_kind: None,
                lms_slot_a: None,
                lms_slot_b: None,
            },
        );

        Ok(ProvisionalAck {
            transition_txid: txid,
            status: ProvisionalStatus::Pending,
            system: ZkSystem::WhirChannelBatch,
            from_channel,
            to_channel,
            rollover_seq,
            program_id: req.program_id,
            verifier_version: req.expected_verifier_version,
            expiry_height: req.expiry_height,
            transition_digest,
            prior_state_commitment,
            resulting_state_commitment,
            observed_hook: observed_hook.encode(),
            finalized_state_root_before: state_root_before,
            provisional_state_root,
            stage_us: t0.elapsed().as_micros(),
        })
    }

    fn clear_batch_with_status(&mut self, steps: Vec<PendingBatchStep>, status: ProvisionalStatus) {
        self.staged_batch_book = None;
        self.pending_batch_channels.clear();
        for st in steps {
            if let Some(entry) = self.audit_log.get_mut(&st.base.transition_txid) {
                entry.status = status.clone();
            }
        }
    }

    /// Phase 2 (All-or-Nothing Batched Verified Finalization): verifies per-trade LMS + Taproot
    /// authorization, intra/cross-batch single-use LMS OTS slots, and ONE Spartan-WHIR batch proof
    /// through `ZkVerifyV1` `Registry`. Any failure leaves `finalized_book` byte-for-byte unchanged!
    pub fn finalize_batch_with_proof(
        &mut self,
        req: FinalizeBatchProofRequest<'_>,
        verifier: &dyn ZkVerifier,
    ) -> Result<BatchFinalityReceipt, OptimisticFinalityError> {
        if self.pending_batch_steps.is_empty() {
            return Err(OptimisticFinalityError::TransitionNotFound(
                req.transition_txids.first().copied().unwrap_or([0u8; 32]),
            ));
        }
        let steps = std::mem::take(&mut self.pending_batch_steps);
        let m = steps.len();
        if req.transition_txids.len() != m
            || req.expected_hook_digests.len() != m
            || steps
                .iter()
                .zip(req.transition_txids.iter())
                .any(|(s, id)| &s.base.transition_txid != id)
        {
            self.pending_batch_steps = steps;
            return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                "batch transition_txids or hook_digests mismatch staged batch sequence",
            ));
        }

        let min_expiry = steps
            .iter()
            .map(|s| s.base.expiry_height)
            .min()
            .unwrap_or(0);
        if req.current_height > min_expiry {
            let first_id = steps[0].base.transition_txid;
            self.clear_batch_with_status(steps, ProvisionalStatus::Expired);
            return Err(OptimisticFinalityError::ProofExpired {
                txid: first_id,
                expiry_height: min_expiry,
                current_height: req.current_height,
            });
        }

        let assurance = verifier.assurance_kind();
        if self.require_actual_verification && !assurance.is_authoritative() {
            self.clear_batch_with_status(
                steps,
                ProvisionalStatus::Rejected(format!(
                    "NonAuthoritativeVerifier({})",
                    assurance.as_str()
                )),
            );
            return Err(OptimisticFinalityError::NonAuthoritativeVerifier(assurance));
        }

        let Some(program) = self.zk_registry.zk_program(&req.batch_program_id).cloned() else {
            self.clear_batch_with_status(
                steps,
                ProvisionalStatus::Rejected("ProgramNotRegistered".into()),
            );
            return Err(OptimisticFinalityError::ProgramNotRegistered(
                req.batch_program_id,
            ));
        };
        if program.system != ZkSystem::WhirChannelBatch {
            let got = program.system;
            self.clear_batch_with_status(
                steps,
                ProvisionalStatus::Rejected("ProgramSystemMismatch".into()),
            );
            return Err(OptimisticFinalityError::ProgramSystemMismatch {
                expected: ZkSystem::WhirChannelBatch,
                got,
            });
        }
        if program.verifier_version != req.submitted_verifier_version
            || steps
                .iter()
                .any(|s| s.base.expected_verifier_version != req.submitted_verifier_version)
        {
            let expected = program.verifier_version;
            self.clear_batch_with_status(
                steps,
                ProvisionalStatus::Rejected("VerifierVersionMismatch".into()),
            );
            return Err(OptimisticFinalityError::VerifierVersionMismatch {
                expected,
                got: req.submitted_verifier_version,
            });
        }
        let Ok(vk) = WhirChannelBatchVerifyingKeyV1::decode(&program.key_bytes) else {
            self.clear_batch_with_status(steps, ProvisionalStatus::Rejected("MalformedKey".into()));
            return Err(OptimisticFinalityError::ProofRejected(
                "MalformedKey".into(),
            ));
        };
        if (m as u32) > vk.capacity
            || vk.chain_genesis_hash != self.genesis_hash
            || vk.arm != steps[0].base.arm
            || vk.lms_pubkey_a != steps[0].base.lms_pubkey_a
            || vk.lms_pubkey_b != steps[0].base.lms_pubkey_b
            || vk.shadow_authority_id != steps[0].shadow_authority_id
            || vk.policy_id != steps[0].policy_id
        {
            self.clear_batch_with_status(
                steps,
                ProvisionalStatus::Rejected("BatchProgramPolicyMismatch".into()),
            );
            return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                "batch program capacity, chain genesis, or key/policy mismatches staged batch",
            ));
        }

        let Some(proof_body) = req.proof_envelope.get(4..) else {
            self.clear_batch_with_status(
                steps,
                ProvisionalStatus::Rejected("MalformedProofEnvelope".into()),
            );
            return Err(OptimisticFinalityError::ProofRejected(
                "MalformedProofEnvelope".into(),
            ));
        };
        let blob = match WhirChannelBatchProofBlobV1::decode(vk.arm, proof_body) {
            Ok(b) => b,
            Err(e) => {
                let msg = format!("{e:?}");
                self.clear_batch_with_status(steps, ProvisionalStatus::Rejected(msg.clone()));
                return Err(OptimisticFinalityError::ProofRejected(msg));
            }
        };
        if blob.steps.len() != m {
            self.clear_batch_with_status(
                steps,
                ProvisionalStatus::Rejected("BatchStepCountMismatch".into()),
            );
            return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                "batch proof step count mismatches staged batch length",
            ));
        }

        // Verify per-trade hook binding, exact accounting parity, and build authoritative accumulator!
        let batch_prior = steps[0].base.prior_state_commitment;
        let batch_resulting = steps[m - 1].base.resulting_state_commitment;
        let mut acc = compute_whir_batch_acc_init(&batch_prior);
        let mut slots_a = Vec::with_capacity(m);
        let mut slots_b = Vec::with_capacity(m);
        let mut batch_seen_a = BTreeSet::new();
        let mut batch_seen_b = BTreeSet::new();

        for (idx, (st, bst)) in steps.iter().zip(blob.steps.iter()).enumerate() {
            let exp_hook_digest = req.expected_hook_digests[idx];
            if expected_qproof_onchain_hook(st.base.arm, &exp_hook_digest) != st.base.observed_hook
            {
                self.clear_batch_with_status(
                    steps,
                    ProvisionalStatus::Rejected("BatchOnchainHookMismatch".into()),
                );
                return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                    "batch step OP_RETURN hook mismatches expected_hook_digest",
                ));
            }
            if bst.transition_digest != st.base.transition_digest
                || bst.next_spk_hash != st.next_spk_hash
                || bst.bal_a_after != st.bal_a_after
                || bst.bal_b_after != st.bal_b_after
                || bst.fee_atoms != st.fee_atoms
            {
                self.clear_batch_with_status(
                    steps,
                    ProvisionalStatus::Rejected("BatchStepAccountingMismatch".into()),
                );
                return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                    "batch proof step accounting disagrees with staged TradeLayer transition",
                ));
            }
            let computed_sync = compute_qproof_hook_digest(
                &st.base.transition_digest,
                &bst.qproof.sig_a,
                &bst.qproof.sig_b,
                st.base.tap_manifest_next_commitment,
            );
            let computed_opt = compute_provisional_hook_digest(
                &st.base.transition_digest,
                st.base.tap_manifest_next_commitment,
            );
            if exp_hook_digest != computed_sync && exp_hook_digest != computed_opt {
                self.clear_batch_with_status(
                    steps,
                    ProvisionalStatus::Rejected("BatchStepHookCommitmentMismatch".into()),
                );
                return Err(OptimisticFinalityError::TransitionIdentityMismatch(
                    "batch step hook digest disagrees with provisional/sync commitment",
                ));
            }
            let (sa, sb) = match bst.qproof.slots() {
                Ok(s) => s,
                Err(e) => {
                    let msg = format!("{e:?}");
                    self.clear_batch_with_status(steps, ProvisionalStatus::Rejected(msg.clone()));
                    return Err(OptimisticFinalityError::ProofRejected(msg));
                }
            };
            if !batch_seen_a.insert(sa) {
                self.clear_batch_with_status(
                    steps,
                    ProvisionalStatus::Rejected(format!("IntraBatchLmsSlotReuse(A,{sa})")),
                );
                return Err(OptimisticFinalityError::OtsSlotAlreadyUsed {
                    party: "A",
                    slot: sa,
                });
            }
            if !batch_seen_b.insert(sb) {
                self.clear_batch_with_status(
                    steps,
                    ProvisionalStatus::Rejected(format!("IntraBatchLmsSlotReuse(B,{sb})")),
                );
                return Err(OptimisticFinalityError::OtsSlotAlreadyUsed {
                    party: "B",
                    slot: sb,
                });
            }
            if self.qproof_slots.is_slot_spent(&st.base.lms_pubkey_a, sa) {
                self.clear_batch_with_status(
                    steps,
                    ProvisionalStatus::Rejected(format!("LmsSlotAlreadyUsed(A,{sa})")),
                );
                return Err(OptimisticFinalityError::OtsSlotAlreadyUsed {
                    party: "A",
                    slot: sa,
                });
            }
            if self.qproof_slots.is_slot_spent(&st.base.lms_pubkey_b, sb) {
                self.clear_batch_with_status(
                    steps,
                    ProvisionalStatus::Rejected(format!("LmsSlotAlreadyUsed(B,{sb})")),
                );
                return Err(OptimisticFinalityError::OtsSlotAlreadyUsed {
                    party: "B",
                    slot: sb,
                });
            }
            slots_a.push(sa);
            slots_b.push(sb);
            acc = compute_whir_batch_step_acc(
                &acc,
                &st.base.transition_digest,
                &st.next_spk_hash,
                st.bal_a_after,
                st.bal_b_after,
                st.fee_atoms,
                sa,
                sb,
            );
        }

        let batch_auth = compute_whir_batch_auth_commitment(
            &batch_prior,
            &batch_resulting,
            &acc,
            m as u32,
            vk.capacity,
        );

        struct TimedBatchVerifier<'v> {
            inner: &'v dyn ZkVerifier,
            verify_us: std::cell::Cell<u128>,
        }
        impl ZkVerifier for TimedBatchVerifier<'_> {
            fn assurance_kind(&self) -> VerifierAssuranceKind {
                self.inner.assurance_kind()
            }
            fn supports_version(&self, system: ZkSystem, verifier_version: u32) -> bool {
                self.inner.supports_version(system, verifier_version)
            }
            fn verify(
                &self,
                system: ZkSystem,
                key_bytes: &[u8],
                num_steps: u32,
                public_inputs: &[[u8; 32]],
                proof: &[u8],
            ) -> Result<crate::zk_verify::VerifiedStatement, ZkReject> {
                let tv = Instant::now();
                let res = self
                    .inner
                    .verify(system, key_bytes, num_steps, public_inputs, proof);
                self.verify_us.set(tv.elapsed().as_micros());
                res
            }
            fn verify_versioned(
                &self,
                system: ZkSystem,
                verifier_version: u32,
                key_bytes: &[u8],
                num_steps: u32,
                public_inputs: &[[u8; 32]],
                proof: &[u8],
            ) -> Result<crate::zk_verify::VerifiedStatement, ZkReject> {
                let tv = Instant::now();
                let res = self.inner.verify_versioned(
                    system,
                    verifier_version,
                    key_bytes,
                    num_steps,
                    public_inputs,
                    proof,
                );
                self.verify_us.set(tv.elapsed().as_micros());
                res
            }
        }

        let t_dispatch = Instant::now();
        let bind_el = binding_element(
            &self.binding_ctx,
            req.actor,
            min_expiry,
            &req.batch_program_id,
        );
        let payload = ZkVerifyPayload {
            system: ZkSystem::WhirChannelBatch.code(),
            program_id: req.batch_program_id,
            public_inputs: vec![
                bind_el,
                self.genesis_hash,
                batch_prior,
                batch_resulting,
                acc,
                batch_auth,
            ],
            proof: req.proof_envelope.to_vec(),
            expiry: min_expiry,
        };
        let mut trial_registry = self.zk_registry.clone();
        let mut budget = ZkBlockBudget::default();
        let timed = TimedBatchVerifier {
            inner: verifier,
            verify_us: std::cell::Cell::new(0),
        };
        let outcome = trial_registry.record_zk_verify(
            TxId::from_bytes(req.proof_txid),
            req.actor,
            req.current_height,
            &payload,
            &self.binding_ctx,
            &mut budget,
            &timed,
        );
        let total_dv_us = t_dispatch.elapsed().as_micros();
        let verify_us = timed.verify_us.get();
        let dispatch_us = total_dv_us.saturating_sub(verify_us);

        match outcome {
            Ok(ZkOutcome::Verified(_)) => {}
            Ok(ZkOutcome::Rejected(ZkRejectReason::Verifier(ZkReject::VerifierUnavailable))) => {
                // Recoverable: preserve staged batch & pending steps without silent finality!
                self.pending_batch_steps = steps;
                return Err(OptimisticFinalityError::VerifierUnavailable);
            }
            Ok(ZkOutcome::Rejected(reason)) => {
                let msg = format!("{reason:?}");
                self.clear_batch_with_status(steps, ProvisionalStatus::Rejected(msg.clone()));
                return Err(OptimisticFinalityError::ProofRejected(msg));
            }
            Err(reg_err) => {
                let msg = format!("{reg_err:?}");
                self.clear_batch_with_status(steps, ProvisionalStatus::Rejected(msg.clone()));
                return Err(OptimisticFinalityError::Registry(reg_err));
            }
        }

        // All-or-nothing atomic commit across all m verified transitions!
        let t_commit = Instant::now();
        let state_root_before = self.finalized_state_root(req.current_height, req.block_hash)?;
        let mut next_book = self.finalized_book.clone();
        next_book.require_pq_attestation = true;
        for st in &steps {
            if let Err(err) = next_book.apply_raw_bitcoin_tx(
                self.network,
                st.base.staged_block_height,
                &st.base.raw_tx,
                &st.base.parent_vin0,
                st.base.raw_parent_tx_for_p2wsh.as_deref(),
            ) {
                self.clear_batch_with_status(
                    steps,
                    ProvisionalStatus::Rejected(format!("BatchCommitApplyFailed({err})")),
                );
                return Err(OptimisticFinalityError::Rollover(err));
            }
        }
        let state_root_after = CanonicalTradeLayerStateRootV1::compute_from_pqsb_book(
            &next_book,
            self.network,
            self.genesis_hash,
            req.current_height,
            req.block_hash,
            &[],
        )?
        .state_root();

        for (idx, st) in steps.iter().enumerate() {
            self.qproof_slots
                .mark_verified_slot_spent("A", st.base.lms_pubkey_a, slots_a[idx])
                .map_err(|_| OptimisticFinalityError::OtsSlotAlreadyUsed {
                    party: "A",
                    slot: slots_a[idx],
                })?;
            self.qproof_slots
                .mark_verified_slot_spent("B", st.base.lms_pubkey_b, slots_b[idx])
                .map_err(|_| OptimisticFinalityError::OtsSlotAlreadyUsed {
                    party: "B",
                    slot: slots_b[idx],
                })?;
        }
        self.zk_registry = trial_registry;
        self.finalized_book = next_book;
        self.staged_batch_book = None;
        self.pending_batch_channels.clear();

        let mut txids_out = Vec::with_capacity(m);
        for (idx, st) in steps.into_iter().enumerate() {
            txids_out.push(st.base.transition_txid);
            if let Some(entry) = self.audit_log.get_mut(&st.base.transition_txid) {
                entry.status = ProvisionalStatus::Finalized;
                entry.state_root_after = Some(state_root_after);
                entry.assurance_kind = Some(assurance);
                entry.lms_slot_a = Some(slots_a[idx]);
                entry.lms_slot_b = Some(slots_b[idx]);
            }
        }
        let commit_us = t_commit.elapsed().as_micros();

        Ok(BatchFinalityReceipt {
            transition_txids: txids_out,
            proof_txid: req.proof_txid,
            status: ProvisionalStatus::Finalized,
            program_id: req.batch_program_id,
            capacity: vk.capacity,
            active_count: m as u32,
            verifier_version: program.verifier_version,
            assurance_kind: assurance,
            batch_prior_state_commitment: batch_prior,
            batch_resulting_state_commitment: batch_resulting,
            batch_transitions_commitment: acc,
            batch_auth_commitment: batch_auth,
            lms_slots_a: slots_a,
            lms_slots_b: slots_b,
            state_root_before,
            state_root_after,
            finalized_height: req.current_height,
            dispatch_us,
            verify_us,
            commit_us,
        })
    }

    /// Expires all `Pending` transitions whose `expiry_height < current_height`,
    /// performing atomic recovery with zero final settlement effects.
    pub fn expire_pending(&mut self, current_height: u64) -> Vec<[u8; 32]> {
        let mut overdue: Vec<[u8; 32]> = self
            .pending
            .iter()
            .filter(|(_, p)| current_height > p.expiry_height)
            .map(|(id, _)| *id)
            .collect();
        for txid in &overdue {
            if let Some(p) = self.pending.remove(txid) {
                self.expire_one(p);
            }
        }
        if self
            .pending_batch_steps
            .iter()
            .any(|s| current_height > s.base.expiry_height)
        {
            let batch_steps = std::mem::take(&mut self.pending_batch_steps);
            for s in &batch_steps {
                overdue.push(s.base.transition_txid);
            }
            self.clear_batch_with_status(batch_steps, ProvisionalStatus::Expired);
        }
        overdue
    }

    /// Applies a Type-21 `Withdraw` ONLY against finalized channels with NO active provisional lock.
    /// Explicitly refuses releasing provisional value before verified finality!
    pub fn apply_withdrawal_tx(
        &mut self,
        block_height: u64,
        raw_tx: &[u8],
        parent_vin0: &ParentOutput,
    ) -> Result<AppliedPqsbTx, OptimisticFinalityError> {
        let io = extract_positional_io(self.network, raw_tx, parent_vin0)
            .map_err(RolloverError::from)?;
        let sender = AccountId::try_from(io.sender_identifier.as_str())
            .map_err(|_| RolloverError::InvalidAccount(io.sender_identifier.clone()))?;
        // Refuse withdrawing from any channel that currently has an unfinalized provisional transition!
        if let Some((chan_id, _, _)) = self
            .finalized_book
            .find_active_channel_by_withdraw_authority(&sender)
        {
            let chan_str = chan_id.as_str().to_owned();
            if self.pending_by_channel.contains_key(&chan_str)
                || self.pending_batch_channels.contains(&chan_str)
            {
                return Err(OptimisticFinalityError::ProvisionalValueLocked { channel: chan_str });
            }
        }
        // Also refuse explicit channel withdrawal targeting a provisional-only destination channel.
        if let Some((_, data)) = io.op_returns.first() {
            if let Ok(PqsbProtocolPayload::Withdraw(wp)) = parse_tradelayer_carrier(data) {
                if let Some(ref explicit) = wp.explicit_channel {
                    if self.provisional_destinations.contains_key(explicit)
                        || self.pending_by_channel.contains_key(explicit)
                        || self.pending_batch_channels.contains(explicit)
                    {
                        return Err(OptimisticFinalityError::ProvisionalValueLocked {
                            channel: explicit.clone(),
                        });
                    }
                }
            }
        }
        let applied = self.finalized_book.apply_raw_bitcoin_tx(
            self.network,
            block_height,
            raw_tx,
            parent_vin0,
            None,
        )?;
        Ok(applied)
    }

    pub fn settle_due_withdrawals(
        &mut self,
        block_height: u64,
    ) -> Result<Vec<SettledWithdrawal>, OptimisticFinalityError> {
        Ok(self.finalized_book.settle_due_withdrawals(block_height)?)
    }

    /// Returns a compact JSON summary for independent replay verification.
    pub fn snapshot_summary_json(
        &self,
        block_height: u64,
        block_hash: [u8; 32],
    ) -> Result<String, OptimisticFinalityError> {
        let root = self.finalized_state_root(block_height, block_hash)?;
        let (pend, fin, rej, exp) = self.status_counts();
        Ok(format!(
            "{{\"ok\":true,\"finalizedStateRoot\":\"{}\",\"pendingCount\":{pend},\"finalizedCount\":{fin},\"rejectedCount\":{rej},\"expiredCount\":{exp},\"zkProgramCount\":{},\"zkReceiptCount\":{},\"zkStatementCount\":{},\"spentLmsSlotCount\":{},\"requireActualVerification\":{},\"pinnedVerifierVersion\":{},\"qualification\":{{\"productionQualified\":{},\"publicChainQualified\":{}}}}}",
            hex_lower(&root),
            self.zk_registry.zk_program_count(),
            self.zk_registry.zk_receipts().len(),
            self.zk_registry.zk_statement_count(),
            self.qproof_slots.spent_slot_count(),
            self.require_actual_verification,
            QPROOF_CHANNEL_VERIFIER_VERSION,
            OPTIMISTIC_FINALITY_PRODUCTION_QUALIFIED,
            OPTIMISTIC_FINALITY_PUBLIC_CHAIN_QUALIFIED,
        ))
    }
}
