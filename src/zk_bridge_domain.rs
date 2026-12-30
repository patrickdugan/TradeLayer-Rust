//! W4: Domain-pinned bridge admission and constrained verifier upgrade state machine
//! (Mythos Audit Findings C3 & H6; Handoff P0/P3).
//!
//! This module is pure, deterministic, `wasm32`-compatible, zero-crate, and `#![forbid(unsafe_code)]`.
//! It enforces:
//! - Immutable `BridgeDomainPolicy` with `TLBRIDGE/DOMAIN/V1` derivation byte-identical to
//!   `research/near-zk-bridge/codec.mjs`.
//! - Global domain-scoped event nullifiers (`consumed_events`) that NEVER hash `program_id` and
//!   persist unchanged across verifier, relayer, and producer-set upgrades.
//! - Dual-control quorum upgrade proposals (`k`-of-`n`, `k >= 2`, `n >= 3`) with timelock delay
//!   and strict compare-and-swap (CAS) continuity over `prev_program`, `nullifier_root`,
//!   `consumed_count`, `lc_head_hash`, `statement_version`, and `circuit_build_digest`.
//! - Immediate fail-safe program revocation (`revoke_program`).
//! - Pause-only emergency power (`pause`) that modifies ONLY `paused`.
//! - Independent reserve reconciliation (`reconcile_and_unpause`) with quarantine and
//!   propose-only haircut accounting (`haircut_proposal_ppm`, never auto-executed).
//! - Rolling window exposure cap (Lean Theorem 3) on deposit admission.

#![allow(unexpected_cfgs)]

use core::fmt;
use std::collections::BTreeSet;

use crate::hash256::sha256;

/// Tagged SHA-256 matching `codec.mjs` (`H(tag, ...xs)`) and `ztb02_oracle.py` (`tagged(tag, *parts)`):
/// `SHA-256(ASCII(tag) || 0x00 || parts...)`.
pub fn tagged_sha256(tag: &str, parts: &[&[u8]]) -> [u8; 32] {
    let total_len = tag.len() + 1 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut buf = Vec::with_capacity(total_len);
    buf.extend_from_slice(tag.as_bytes());
    buf.push(0u8);
    for part in parts {
        buf.extend_from_slice(part);
    }
    sha256(&buf)
}

/// Canonical NEAR account identifier predicate matching `codec.mjs` and `nearpay01/reference.mjs`:
/// length `2..=64`, ASCII lowercase alphanumeric segments separated by single `.`, `_`, or `-`.
pub fn is_valid_near_account(account: &str) -> bool {
    let bytes = account.as_bytes();
    if bytes.len() < 2 || bytes.len() > 64 {
        return false;
    }
    let is_alnum = |b: u8| matches!(b, b'a'..=b'z' | b'0'..=b'9');
    let is_sep = |b: u8| matches!(b, b'.' | b'_' | b'-');
    if !is_alnum(bytes[0]) || !is_alnum(bytes[bytes.len() - 1]) {
        return false;
    }
    let mut prev_sep = false;
    for &b in bytes {
        if is_alnum(b) {
            prev_sep = false;
        } else if is_sep(b) {
            if prev_sep {
                return false;
            }
            prev_sep = true;
        } else {
            return false;
        }
    }
    true
}

/// Named account digest matching `codec.mjs`:
/// `H(tag, u8(account.len()), ASCII(account))`.
pub fn named_account_hash(tag: &str, account: &str) -> Result<[u8; 32], BridgeDomainError> {
    if !is_valid_near_account(account) {
        return Err(BridgeDomainError::InvalidNearAccount);
    }
    let len = [account.len() as u8];
    Ok(tagged_sha256(tag, &[&len, account.as_bytes()]))
}

/// Canonical domain identifier matching `codec.mjs` line 14 byte-for-byte:
/// `H("TLBRIDGE/DOMAIN/V1", nearGenesis, bitcoinGenesis, activation, policy,
///    named("TLBRIDGE/TOKEN/V1", token), named("TLBRIDGE/VAULT/V1", vault), u32le(property))`.
pub fn derive_domain_id(
    near_genesis: &[u8; 32],
    bitcoin_genesis: &[u8; 32],
    activation: &[u8; 32],
    policy_digest: &[u8; 32],
    token: &str,
    vault: &str,
    property: u32,
) -> Result<[u8; 32], BridgeDomainError> {
    if property == 0 {
        return Err(BridgeDomainError::InvalidPolicy(
            "property must be non-zero",
        ));
    }
    let token_hash = named_account_hash("TLBRIDGE/TOKEN/V1", token)?;
    let vault_hash = named_account_hash("TLBRIDGE/VAULT/V1", vault)?;
    let prop_le = property.to_le_bytes();
    Ok(tagged_sha256(
        "TLBRIDGE/DOMAIN/V1",
        &[
            near_genesis,
            bitcoin_genesis,
            activation,
            policy_digest,
            &token_hash,
            &vault_hash,
            &prop_le,
        ],
    ))
}

/// Global domain-scoped deposit nullifier (NEVER hashes `program_id`):
/// `H("TLBRIDGE/DEPOSIT-ID/V1", domain_id, resolver_receipt_id, u32le(event_index))`.
pub fn derive_deposit_id(
    domain_id: &[u8; 32],
    resolver_receipt_id: &[u8; 32],
    event_index: u32,
) -> [u8; 32] {
    let idx_le = event_index.to_le_bytes();
    tagged_sha256(
        "TLBRIDGE/DEPOSIT-ID/V1",
        &[domain_id, resolver_receipt_id, &idx_le],
    )
}

/// Global domain-scoped vault candidate nullifier (NEVER hashes `program_id`):
/// `H("TLBRIDGE/CANDIDATE-ID/V1", domain_id, u64le(sequence))`.
pub fn derive_candidate_id(domain_id: &[u8; 32], sequence: u64) -> [u8; 32] {
    let seq_le = sequence.to_le_bytes();
    tagged_sha256("TLBRIDGE/CANDIDATE-ID/V1", &[domain_id, &seq_le])
}

/// Errors returned by `BridgeDomainPolicy` and `BridgeDomainState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeDomainError {
    InvalidNearAccount,
    InvalidPolicy(&'static str),
    ZeroCheckpointHash,
    Paused,
    Quarantined,
    UnpinnedProgram,
    RetiredProgram,
    NoActiveProgram,
    ZeroAmount,
    InvalidNullifierPair,
    EventAlreadyConsumed,
    HeightRegression,
    WindowCapExceeded,
    ArithmeticOverflow,
    UnauthorizedApprover,
    DuplicateApprover,
    InsufficientQuorum { required: usize, provided: usize },
    ProgramMismatch,
    InvalidUpgradeProgram,
    NullifierContinuityMismatch,
    CheckpointContinuityMismatch,
    StatementVersionNotBumped,
    MissingCircuitBuildDigest,
    NoPendingUpgrade,
    UpgradeDelayNotElapsed { ready_at: u64, current: u64 },
    InvalidHaircutDecision,
}

impl fmt::Display for BridgeDomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for BridgeDomainError {}

/// Immutable bridge domain policy. Changing any pinned field creates a distinct domain with
/// its own reserve and nullifier namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeDomainPolicy {
    pub near_genesis: [u8; 32],
    pub bitcoin_genesis: [u8; 32],
    pub activation: [u8; 32],
    pub policy_digest: [u8; 32],
    pub token: String,
    pub vault: String,
    pub property: u32,
    pub initial_program: [u8; 32],
    pub z0_pins_digest: [u8; 32],
    pub vault_code_hash: [u8; 32],
    pub token_code_hash: [u8; 32],
    pub upgrade_delay: u64,
    pub quorum_k: usize,
    pub quorum_signers: BTreeSet<[u8; 32]>,
    pub window_cap: u64,
    pub window_blocks: u64,
}

impl BridgeDomainPolicy {
    /// Deterministic commitment over all immutable governance, code, and containment pins.
    #[allow(clippy::too_many_arguments)]
    pub fn compute_policy_digest(
        initial_program: &[u8; 32],
        z0_pins_digest: &[u8; 32],
        vault_code_hash: &[u8; 32],
        token_code_hash: &[u8; 32],
        upgrade_delay: u64,
        quorum_k: usize,
        quorum_signers: &BTreeSet<[u8; 32]>,
        window_cap: u64,
        window_blocks: u64,
    ) -> [u8; 32] {
        let mut buf = Vec::with_capacity(32 * 4 + 8 * 3 + 8 + quorum_signers.len() * 32);
        buf.extend_from_slice(initial_program);
        buf.extend_from_slice(z0_pins_digest);
        buf.extend_from_slice(vault_code_hash);
        buf.extend_from_slice(token_code_hash);
        buf.extend_from_slice(&upgrade_delay.to_le_bytes());
        buf.extend_from_slice(&(quorum_k as u32).to_le_bytes());
        buf.extend_from_slice(&(quorum_signers.len() as u32).to_le_bytes());
        for signer in quorum_signers {
            buf.extend_from_slice(signer);
        }
        buf.extend_from_slice(&window_cap.to_le_bytes());
        buf.extend_from_slice(&window_blocks.to_le_bytes());
        tagged_sha256("TLBRIDGE/POLICY/V1", &[&buf])
    }

    /// Constructs a validated policy whose `policy_digest` commits to all governance, code,
    /// z0-pin, and containment parameters.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        near_genesis: [u8; 32],
        bitcoin_genesis: [u8; 32],
        activation: [u8; 32],
        token: impl Into<String>,
        vault: impl Into<String>,
        property: u32,
        initial_program: [u8; 32],
        z0_pins_digest: [u8; 32],
        vault_code_hash: [u8; 32],
        token_code_hash: [u8; 32],
        upgrade_delay: u64,
        quorum_k: usize,
        quorum_signers: BTreeSet<[u8; 32]>,
        window_cap: u64,
        window_blocks: u64,
    ) -> Result<Self, BridgeDomainError> {
        let policy_digest = Self::compute_policy_digest(
            &initial_program,
            &z0_pins_digest,
            &vault_code_hash,
            &token_code_hash,
            upgrade_delay,
            quorum_k,
            &quorum_signers,
            window_cap,
            window_blocks,
        );
        Self::with_explicit_policy_digest(
            near_genesis,
            bitcoin_genesis,
            activation,
            policy_digest,
            token,
            vault,
            property,
            initial_program,
            z0_pins_digest,
            vault_code_hash,
            token_code_hash,
            upgrade_delay,
            quorum_k,
            quorum_signers,
            window_cap,
            window_blocks,
        )
    }

    /// Constructs a validated policy with an explicit `policy_digest` (useful for matching
    /// frozen cross-language domain vectors).
    #[allow(clippy::too_many_arguments)]
    pub fn with_explicit_policy_digest(
        near_genesis: [u8; 32],
        bitcoin_genesis: [u8; 32],
        activation: [u8; 32],
        policy_digest: [u8; 32],
        token: impl Into<String>,
        vault: impl Into<String>,
        property: u32,
        initial_program: [u8; 32],
        z0_pins_digest: [u8; 32],
        vault_code_hash: [u8; 32],
        token_code_hash: [u8; 32],
        upgrade_delay: u64,
        quorum_k: usize,
        quorum_signers: BTreeSet<[u8; 32]>,
        window_cap: u64,
        window_blocks: u64,
    ) -> Result<Self, BridgeDomainError> {
        let policy = Self {
            near_genesis,
            bitcoin_genesis,
            activation,
            policy_digest,
            token: token.into(),
            vault: vault.into(),
            property,
            initial_program,
            z0_pins_digest,
            vault_code_hash,
            token_code_hash,
            upgrade_delay,
            quorum_k,
            quorum_signers,
            window_cap,
            window_blocks,
        };
        policy.validate()?;
        Ok(policy)
    }

    /// Validates all immutable domain invariants (dual-control quorum, non-zero code/program
    /// pins, positive timelock and containment parameters, valid NEAR account names).
    pub fn validate(&self) -> Result<(), BridgeDomainError> {
        if !is_valid_near_account(&self.token) || !is_valid_near_account(&self.vault) {
            return Err(BridgeDomainError::InvalidNearAccount);
        }
        if self.property == 0 {
            return Err(BridgeDomainError::InvalidPolicy(
                "property must be non-zero",
            ));
        }
        if self.initial_program == [0; 32] {
            return Err(BridgeDomainError::InvalidPolicy(
                "initial_program must be non-zero",
            ));
        }
        if self.z0_pins_digest == [0; 32] {
            return Err(BridgeDomainError::InvalidPolicy(
                "z0_pins_digest must be non-zero",
            ));
        }
        if self.vault_code_hash == [0; 32] || self.token_code_hash == [0; 32] {
            return Err(BridgeDomainError::InvalidPolicy(
                "vault and token code hashes must be non-zero",
            ));
        }
        if self.upgrade_delay == 0 {
            return Err(BridgeDomainError::InvalidPolicy(
                "upgrade_delay must be positive",
            ));
        }
        if self.quorum_signers.len() < 3
            || self.quorum_k < 2
            || self.quorum_k > self.quorum_signers.len()
        {
            return Err(BridgeDomainError::InvalidPolicy(
                "dual-control quorum requires n >= 3 and 2 <= k <= n",
            ));
        }
        if self.quorum_signers.contains(&[0; 32]) {
            return Err(BridgeDomainError::InvalidPolicy(
                "zero signer id disallowed",
            ));
        }
        if self.window_cap == 0 || self.window_blocks == 0 {
            return Err(BridgeDomainError::InvalidPolicy(
                "window_cap and window_blocks must be positive",
            ));
        }
        Ok(())
    }

    /// Derives the canonical 32-byte `TLBRIDGE/DOMAIN/V1` digest.
    pub fn domain_id(&self) -> Result<[u8; 32], BridgeDomainError> {
        self.validate()?;
        derive_domain_id(
            &self.near_genesis,
            &self.bitcoin_genesis,
            &self.activation,
            &self.policy_digest,
            &self.token,
            &self.vault,
            self.property,
        )
    }
}

/// Upgrade continuity certificate committed at proposal time and re-checked via CAS at activation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationCert {
    pub prev_program: [u8; 32],
    pub next_program: [u8; 32],
    pub nullifier_root: [u8; 32],
    pub consumed_count: u64,
    pub lc_head_hash: [u8; 32],
    pub statement_version: u32,
    pub circuit_build_digest: [u8; 32],
}

/// Queued verifier upgrade awaiting timelock expiry and activation CAS check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUpgrade {
    pub cert: MigrationCert,
    pub proposed_at: u64,
    pub approvers: BTreeSet<[u8; 32]>,
}

/// Explicit governance haircut decision recorded on-chain (never auto-executed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HaircutDecision {
    pub approved_ppm: u64,
    pub record_hash: [u8; 32],
}

/// Outcome of an independent reserve reconciliation check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconciliationReport {
    pub observed_reserve: u64,
    pub liabilities_uoq: u64,
    pub shortfall: u64,
    pub quarantined: bool,
    pub paused: bool,
    pub haircut_proposal_ppm: Option<u64>,
}

/// Constrained domain admission and verifier-upgrade state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeDomainState {
    policy: BridgeDomainPolicy,
    domain_id: [u8; 32],
    active_program: Option<[u8; 32]>,
    retired_programs: BTreeSet<[u8; 32]>,
    verifier_epoch: u64,
    statement_version: u32,
    lc_head_hash: [u8; 32],
    consumed_events: BTreeSet<[u8; 32]>,
    pending_upgrade: Option<PendingUpgrade>,
    paused: bool,
    quarantined: bool,
    window_admitted: u64,
    window_start_height: u64,
    haircut_proposal_ppm: Option<u64>,
    applied_haircut_decision: Option<HaircutDecision>,
}

/// Pure scalar CAS + timelock guard shared between `BridgeDomainState::activate_upgrade`
/// and the bounded `#[cfg(kani)]` verification harnesses.
#[allow(clippy::too_many_arguments)]
fn check_activation_cas(
    height: u64,
    proposed_at: u64,
    upgrade_delay: u64,
    active_program: Option<[u8; 32]>,
    next_is_retired: bool,
    current_nullifier_root: [u8; 32],
    current_consumed_count: u64,
    current_lc_head_hash: [u8; 32],
    current_statement_version: u32,
    cert_prev_program: [u8; 32],
    cert_next_program: [u8; 32],
    cert_nullifier_root: [u8; 32],
    cert_consumed_count: u64,
    cert_lc_head_hash: [u8; 32],
    cert_statement_version: u32,
    cert_circuit_build_digest: [u8; 32],
) -> Result<(), BridgeDomainError> {
    let ready_at = proposed_at
        .checked_add(upgrade_delay)
        .ok_or(BridgeDomainError::ArithmeticOverflow)?;
    if height < ready_at {
        return Err(BridgeDomainError::UpgradeDelayNotElapsed {
            ready_at,
            current: height,
        });
    }
    if active_program != Some(cert_prev_program) {
        return Err(BridgeDomainError::ProgramMismatch);
    }
    if cert_next_program == [0; 32] || cert_next_program == cert_prev_program {
        return Err(BridgeDomainError::InvalidUpgradeProgram);
    }
    if next_is_retired {
        return Err(BridgeDomainError::RetiredProgram);
    }
    if cert_nullifier_root != current_nullifier_root
        || cert_consumed_count != current_consumed_count
    {
        return Err(BridgeDomainError::NullifierContinuityMismatch);
    }
    if cert_lc_head_hash != current_lc_head_hash {
        return Err(BridgeDomainError::CheckpointContinuityMismatch);
    }
    if cert_statement_version <= current_statement_version {
        return Err(BridgeDomainError::StatementVersionNotBumped);
    }
    if cert_circuit_build_digest == [0; 32] {
        return Err(BridgeDomainError::MissingCircuitBuildDigest);
    }
    Ok(())
}

impl BridgeDomainState {
    /// Initializes a new domain pinned to `policy.initial_program`, `initial_lc_head_hash`,
    /// `verifier_epoch = 1`, and `statement_version = 2` (Nova V2 statement ABI).
    pub fn new(
        policy: BridgeDomainPolicy,
        initial_lc_head_hash: [u8; 32],
        start_height: u64,
    ) -> Result<Self, BridgeDomainError> {
        let domain_id = policy.domain_id()?;
        if initial_lc_head_hash == [0; 32] {
            return Err(BridgeDomainError::ZeroCheckpointHash);
        }
        let active_program = Some(policy.initial_program);
        Ok(Self {
            policy,
            domain_id,
            active_program,
            retired_programs: BTreeSet::new(),
            verifier_epoch: 1,
            statement_version: 2,
            lc_head_hash: initial_lc_head_hash,
            consumed_events: BTreeSet::new(),
            pending_upgrade: None,
            paused: false,
            quarantined: false,
            window_admitted: 0,
            window_start_height: start_height,
            haircut_proposal_ppm: None,
            applied_haircut_decision: None,
        })
    }

    pub fn policy(&self) -> &BridgeDomainPolicy {
        &self.policy
    }

    pub fn domain_id(&self) -> &[u8; 32] {
        &self.domain_id
    }

    pub fn active_program(&self) -> Option<[u8; 32]> {
        self.active_program
    }

    pub fn retired_programs(&self) -> &BTreeSet<[u8; 32]> {
        &self.retired_programs
    }

    pub fn verifier_epoch(&self) -> u64 {
        self.verifier_epoch
    }

    pub fn statement_version(&self) -> u32 {
        self.statement_version
    }

    pub fn lc_head_hash(&self) -> [u8; 32] {
        self.lc_head_hash
    }

    pub fn consumed_events(&self) -> &BTreeSet<[u8; 32]> {
        &self.consumed_events
    }

    pub fn is_consumed(&self, nullifier: &[u8; 32]) -> bool {
        self.consumed_events.contains(nullifier)
    }

    pub fn pending_upgrade(&self) -> Option<&PendingUpgrade> {
        self.pending_upgrade.as_ref()
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn is_quarantined(&self) -> bool {
        self.quarantined
    }

    pub fn window_admitted(&self) -> u64 {
        self.window_admitted
    }

    pub fn window_start_height(&self) -> u64 {
        self.window_start_height
    }

    pub fn haircut_proposal_ppm(&self) -> Option<u64> {
        self.haircut_proposal_ppm
    }

    pub fn applied_haircut_decision(&self) -> Option<HaircutDecision> {
        self.applied_haircut_decision
    }

    /// Updates the domain's committed light-client head hash. Callers MUST invoke this only
    /// after an authenticated `NearLightClient` header verification succeeds.
    pub fn advance_lc_head(&mut self, new_head_hash: [u8; 32]) -> Result<(), BridgeDomainError> {
        if new_head_hash == [0; 32] {
            return Err(BridgeDomainError::ZeroCheckpointHash);
        }
        self.lc_head_hash = new_head_hash;
        Ok(())
    }

    /// Deterministic tagged SHA-256 commitment over the canonically sorted global
    /// `consumed_events` set and its cardinality.
    pub fn nullifier_root(&self) -> [u8; 32] {
        let mut acc = tagged_sha256("TLBRIDGE/NULLIFIER-EMPTY/V1", &[]);
        for event_id in &self.consumed_events {
            acc = tagged_sha256("TLBRIDGE/NULLIFIER-STEP/V1", &[&acc, event_id]);
        }
        let count_le = (self.consumed_events.len() as u64).to_le_bytes();
        tagged_sha256("TLBRIDGE/NULLIFIER-ROOT/V1", &[&count_le, &acc])
    }

    /// Proposes a constrained verifier upgrade backed by a dual-control quorum and
    /// exact continuity commitments. Does not change `active_program` until timelock activation.
    pub fn propose_upgrade(
        &mut self,
        height: u64,
        approvers: &[[u8; 32]],
        cert: MigrationCert,
    ) -> Result<(), BridgeDomainError> {
        let mut distinct = BTreeSet::new();
        for signer in approvers {
            if !self.policy.quorum_signers.contains(signer) {
                return Err(BridgeDomainError::UnauthorizedApprover);
            }
            if !distinct.insert(*signer) {
                return Err(BridgeDomainError::DuplicateApprover);
            }
        }
        if distinct.len() < self.policy.quorum_k {
            return Err(BridgeDomainError::InsufficientQuorum {
                required: self.policy.quorum_k,
                provided: distinct.len(),
            });
        }

        let active = self
            .active_program
            .ok_or(BridgeDomainError::NoActiveProgram)?;
        if cert.prev_program != active {
            return Err(BridgeDomainError::ProgramMismatch);
        }
        if cert.next_program == [0; 32] || cert.next_program == cert.prev_program {
            return Err(BridgeDomainError::InvalidUpgradeProgram);
        }
        if self.retired_programs.contains(&cert.next_program) {
            return Err(BridgeDomainError::RetiredProgram);
        }
        if cert.nullifier_root != self.nullifier_root()
            || cert.consumed_count != self.consumed_events.len() as u64
        {
            return Err(BridgeDomainError::NullifierContinuityMismatch);
        }
        if cert.lc_head_hash != self.lc_head_hash {
            return Err(BridgeDomainError::CheckpointContinuityMismatch);
        }
        if cert.statement_version <= self.statement_version {
            return Err(BridgeDomainError::StatementVersionNotBumped);
        }
        if cert.circuit_build_digest == [0; 32] {
            return Err(BridgeDomainError::MissingCircuitBuildDigest);
        }

        self.pending_upgrade = Some(PendingUpgrade {
            cert,
            proposed_at: height,
            approvers: distinct,
        });
        Ok(())
    }

    /// Activates the pending upgrade after `upgrade_delay`, re-checking every CAS commitment
    /// against live state. Retires the old program, advances `verifier_epoch` and
    /// `statement_version`, and preserves `consumed_events` unchanged.
    pub fn activate_upgrade(&mut self, height: u64) -> Result<(), BridgeDomainError> {
        let pending = self
            .pending_upgrade
            .as_ref()
            .ok_or(BridgeDomainError::NoPendingUpgrade)?;
        check_activation_cas(
            height,
            pending.proposed_at,
            self.policy.upgrade_delay,
            self.active_program,
            self.retired_programs.contains(&pending.cert.next_program),
            self.nullifier_root(),
            self.consumed_events.len() as u64,
            self.lc_head_hash,
            self.statement_version,
            pending.cert.prev_program,
            pending.cert.next_program,
            pending.cert.nullifier_root,
            pending.cert.consumed_count,
            pending.cert.lc_head_hash,
            pending.cert.statement_version,
            pending.cert.circuit_build_digest,
        )?;
        let next_epoch = self
            .verifier_epoch
            .checked_add(1)
            .ok_or(BridgeDomainError::ArithmeticOverflow)?;
        let pending = self.pending_upgrade.take().expect("checked pending");
        self.retired_programs.insert(pending.cert.prev_program);
        self.active_program = Some(pending.cert.next_program);
        self.verifier_epoch = next_epoch;
        self.statement_version = pending.cert.statement_version;
        Ok(())
    }

    /// Immediate fail-safe deprecation: retires the active program and leaves no active program.
    pub fn revoke_program(&mut self) -> Result<[u8; 32], BridgeDomainError> {
        let active = self
            .active_program
            .take()
            .ok_or(BridgeDomainError::NoActiveProgram)?;
        self.retired_programs.insert(active);
        self.pending_upgrade = None;
        Ok(active)
    }

    /// Emergency pause-only action. Modifies ONLY `self.paused` and never alters pins,
    /// active/retired programs, nullifiers, light-client head, or containment counters.
    pub fn pause(&mut self) {
        self.paused = true;
    }

    /// Reconciles independently observed reserve holdings against total liabilities `U + O + Q`.
    /// - When `observed_reserve < liabilities_uoq`: computes proposed `haircut_proposal_ppm`
    ///   (`floor(observed_reserve * 1_000_000 / liabilities_uoq)`). Without a matching explicit
    ///   `HaircutDecision`, enters quarantine and never auto-executes a haircut or unpauses.
    ///   With a matching non-zero recorded `HaircutDecision`, records the decision and clears
    ///   `paused` and `quarantined`.
    /// - When `observed_reserve >= liabilities_uoq`: clears `paused`, `quarantined`, and any
    ///   stale haircut proposal.
    pub fn reconcile_and_unpause(
        &mut self,
        observed_reserve: u64,
        liabilities_uoq: u64,
        haircut_decision: Option<HaircutDecision>,
    ) -> Result<ReconciliationReport, BridgeDomainError> {
        if observed_reserve >= liabilities_uoq {
            self.paused = false;
            self.quarantined = false;
            self.haircut_proposal_ppm = None;
            return Ok(ReconciliationReport {
                observed_reserve,
                liabilities_uoq,
                shortfall: 0,
                quarantined: false,
                paused: false,
                haircut_proposal_ppm: None,
            });
        }

        let shortfall = liabilities_uoq - observed_reserve;
        let proposed_ppm =
            ((u128::from(observed_reserve) * 1_000_000u128) / u128::from(liabilities_uoq)) as u64;
        self.haircut_proposal_ppm = Some(proposed_ppm);

        match haircut_decision {
            None => {
                self.quarantined = true;
                Ok(ReconciliationReport {
                    observed_reserve,
                    liabilities_uoq,
                    shortfall,
                    quarantined: true,
                    paused: self.paused,
                    haircut_proposal_ppm: Some(proposed_ppm),
                })
            }
            Some(decision) => {
                if decision.record_hash == [0; 32]
                    || decision.approved_ppm > 1_000_000
                    || decision.approved_ppm != proposed_ppm
                {
                    return Err(BridgeDomainError::InvalidHaircutDecision);
                }
                self.applied_haircut_decision = Some(decision);
                self.paused = false;
                self.quarantined = false;
                Ok(ReconciliationReport {
                    observed_reserve,
                    liabilities_uoq,
                    shortfall,
                    quarantined: false,
                    paused: false,
                    haircut_proposal_ppm: Some(proposed_ppm),
                })
            }
        }
    }

    /// Admits one deposit after source authentication, enforcing:
    /// 1. Domain is neither paused nor quarantined.
    /// 2. `program_id` is the exact domain-pinned `active_program` (refusing unpinned A4
    ///    programs and retired R6 programs).
    /// 3. Neither `deposit_id` nor `candidate_id` has been consumed under any prior relayer,
    ///    producer set, or verifier epoch (R1/R2/R5).
    /// 4. Rolling window cap (`window_admitted + amount <= window_cap`, Lean Theorem 3).
    /// 5. Atomic insertion of BOTH `deposit_id` and `candidate_id`.
    pub fn admit_deposit(
        &mut self,
        height: u64,
        program_id: [u8; 32],
        deposit_id: [u8; 32],
        candidate_id: [u8; 32],
        amount: u64,
    ) -> Result<(), BridgeDomainError> {
        if self.paused {
            return Err(BridgeDomainError::Paused);
        }
        if self.quarantined {
            return Err(BridgeDomainError::Quarantined);
        }
        if self.retired_programs.contains(&program_id) {
            return Err(BridgeDomainError::RetiredProgram);
        }
        if self.active_program != Some(program_id) {
            return Err(BridgeDomainError::UnpinnedProgram);
        }
        if amount == 0 {
            return Err(BridgeDomainError::ZeroAmount);
        }
        if deposit_id == candidate_id {
            return Err(BridgeDomainError::InvalidNullifierPair);
        }
        if self.consumed_events.contains(&deposit_id)
            || self.consumed_events.contains(&candidate_id)
        {
            return Err(BridgeDomainError::EventAlreadyConsumed);
        }
        if height < self.window_start_height {
            return Err(BridgeDomainError::HeightRegression);
        }
        let elapsed = height - self.window_start_height;
        let (next_window_start, base_admitted) = if elapsed >= self.policy.window_blocks {
            (height, 0u64)
        } else {
            (self.window_start_height, self.window_admitted)
        };
        let next_admitted = base_admitted
            .checked_add(amount)
            .ok_or(BridgeDomainError::WindowCapExceeded)?;
        if next_admitted > self.policy.window_cap {
            return Err(BridgeDomainError::WindowCapExceeded);
        }

        // All checks passed: commit atomically.
        self.window_start_height = next_window_start;
        self.window_admitted = next_admitted;
        self.consumed_events.insert(deposit_id);
        self.consumed_events.insert(candidate_id);
        Ok(())
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// Bounded state model mirroring `BridgeDomainState` scalar and finite-set transitions
    /// without unbounded `BTreeSet` allocation/traversal, following `src/atomic_batch.rs` and
    /// `src/journal_move.rs`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct BoundedDomainState {
        active_program: Option<[u8; 32]>,
        retired_mask: u8,
        verifier_epoch: u64,
        statement_version: u32,
        lc_head_hash: [u8; 32],
        consumed_mask: u64,
        consumed_root: [u8; 32],
        paused: bool,
        quarantined: bool,
        window_admitted: u64,
        window_start_height: u64,
        haircut_proposal_ppm: Option<u64>,
        proposed_at: u64,
        upgrade_delay: u64,
        has_pending: bool,
    }

    impl BoundedDomainState {
        fn pause(&mut self) {
            self.paused = true;
        }

        fn activate(
            &mut self,
            height: u64,
            cert_prev: [u8; 32],
            cert_next: [u8; 32],
            cert_next_is_retired: bool,
            cert_nullifier_root: [u8; 32],
            cert_consumed_count: u64,
            cert_lc_head_hash: [u8; 32],
            cert_statement_version: u32,
            cert_circuit_build_digest: [u8; 32],
        ) -> Result<(), BridgeDomainError> {
            if !self.has_pending {
                return Err(BridgeDomainError::NoPendingUpgrade);
            }
            let consumed_count = u64::from(self.consumed_mask.count_ones());
            check_activation_cas(
                height,
                self.proposed_at,
                self.upgrade_delay,
                self.active_program,
                cert_next_is_retired,
                self.consumed_root,
                consumed_count,
                self.lc_head_hash,
                self.statement_version,
                cert_prev,
                cert_next,
                cert_nullifier_root,
                cert_consumed_count,
                cert_lc_head_hash,
                cert_statement_version,
                cert_circuit_build_digest,
            )?;
            let next_epoch = self
                .verifier_epoch
                .checked_add(1)
                .ok_or(BridgeDomainError::ArithmeticOverflow)?;
            self.retired_mask |= 1;
            self.active_program = Some(cert_next);
            self.verifier_epoch = next_epoch;
            self.statement_version = cert_statement_version;
            self.has_pending = false;
            Ok(())
        }
    }

    /// Proves that `activate_upgrade` always rejects early activation (`height < proposed_at +
    /// upgrade_delay`), never mutates state on failure, and always preserves `consumed_mask`
    /// and `consumed_root` unchanged on success.
    #[kani::proof]
    fn activate_upgrade_preserves_consumed_and_rejects_early() {
        let p0 = [kani::any::<u8>(); 32];
        let p1 = [kani::any::<u8>(); 32];
        let nul_root = [kani::any::<u8>(); 32];
        let head = [kani::any::<u8>(); 32];
        let build = [kani::any::<u8>(); 32];
        let proposed_at: u64 = kani::any();
        let upgrade_delay: u64 = kani::any();
        kani::assume(upgrade_delay > 0);
        let height: u64 = kani::any();

        let original = BoundedDomainState {
            active_program: Some(p0),
            retired_mask: kani::any(),
            verifier_epoch: kani::any(),
            statement_version: kani::any(),
            lc_head_hash: head,
            consumed_mask: kani::any(),
            consumed_root: nul_root,
            paused: kani::any(),
            quarantined: kani::any(),
            window_admitted: kani::any(),
            window_start_height: kani::any(),
            haircut_proposal_ppm: kani::any(),
            proposed_at,
            upgrade_delay,
            has_pending: true,
        };
        let mut state = original;
        let cert_ver: u32 = kani::any();
        let cert_count: u64 = kani::any();
        let cert_next_retired: bool = kani::any();
        let res = state.activate(
            height,
            p0,
            p1,
            cert_next_retired,
            nul_root,
            cert_count,
            head,
            cert_ver,
            build,
        );
        if let Some(ready_at) = proposed_at.checked_add(upgrade_delay) {
            if height < ready_at {
                assert!(matches!(
                    res,
                    Err(BridgeDomainError::UpgradeDelayNotElapsed { .. })
                ));
                assert_eq!(state, original);
            }
        }
        // In all outcomes (Ok or Err), consumed_events set and commitment are preserved identically.
        assert_eq!(state.consumed_mask, original.consumed_mask);
        assert_eq!(state.consumed_root, original.consumed_root);
        if res.is_ok() {
            assert_eq!(state.active_program, Some(p1));
            assert_eq!(state.verifier_epoch, original.verifier_epoch + 1);
            assert_eq!(state.statement_version, cert_ver);
            assert!(!state.has_pending);
        } else {
            assert_eq!(state, original);
        }
    }

    /// Proves that `pause()` sets `paused = true` and leaves every other field bit-identical.
    #[kani::proof]
    fn pause_modifies_only_paused() {
        let original = BoundedDomainState {
            active_program: Some([kani::any::<u8>(); 32]),
            retired_mask: kani::any(),
            verifier_epoch: kani::any(),
            statement_version: kani::any(),
            lc_head_hash: [kani::any::<u8>(); 32],
            consumed_mask: kani::any(),
            consumed_root: [kani::any::<u8>(); 32],
            paused: kani::any(),
            quarantined: kani::any(),
            window_admitted: kani::any(),
            window_start_height: kani::any(),
            haircut_proposal_ppm: kani::any(),
            proposed_at: kani::any(),
            upgrade_delay: kani::any(),
            has_pending: kani::any(),
        };
        let mut state = original;
        state.pause();
        assert!(state.paused);
        assert_eq!(state.active_program, original.active_program);
        assert_eq!(state.retired_mask, original.retired_mask);
        assert_eq!(state.verifier_epoch, original.verifier_epoch);
        assert_eq!(state.statement_version, original.statement_version);
        assert_eq!(state.lc_head_hash, original.lc_head_hash);
        assert_eq!(state.consumed_mask, original.consumed_mask);
        assert_eq!(state.consumed_root, original.consumed_root);
        assert_eq!(state.quarantined, original.quarantined);
        assert_eq!(state.window_admitted, original.window_admitted);
        assert_eq!(state.window_start_height, original.window_start_height);
        assert_eq!(state.haircut_proposal_ppm, original.haircut_proposal_ppm);
        assert_eq!(state.proposed_at, original.proposed_at);
        assert_eq!(state.upgrade_delay, original.upgrade_delay);
        assert_eq!(state.has_pending, original.has_pending);
    }
}
