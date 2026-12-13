#![forbid(unsafe_code)]

//! Standalone zero-dependency Rust 1.90 WAL execution engine for the
//! TradeLayer Espresso Vaults authenticated local RPC adapter (`tl-espresso-rpc/v1`).
//!
//! Architecture:
//! - Lives outside the frozen `tradelayer-core` Cargo package (no `Cargo.toml`).
//! - Links directly against `tradelayer_core::espresso_vault` so every RPC call
//!   executes the exact consensus-crate accounting, statement, and one-time PQSB
//!   state machine proven in Lean 4.
//! - Uses a bounded, append-only fsynced tab-separated WAL for deterministic
//!   restart recovery. Zero private keys are accepted, processed, or stored.

extern crate tradelayer_core;

use std::env;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process;

use tradelayer_core::espresso_vault::{
    AccountCollateral, ActiveVaultUtxo, CoAuthRequestRecord, DepositMerkleAudit, DepositRecord,
    EspressoBitcoinNetwork, EspressoVault, EspressoVaultError, EspressoVaultStore,
    LedgerEconomicAudit, OutpointRef, PrepareWithdrawalInput, QualificationFlags,
    ReserveReconciliationReport, ResidualRolloverSpec, SettlementStatementV1,
    TradeLayerCheckpointRef, VaultConfig, VaultPolicyProfile, WithdrawalEpochRecord,
    WithdrawalPayoutEntry, ESPRESSO_VAULTS_INTERFACE_VERSION, TL_ESPRESSO_RPC_VERSION,
    TL_ESPRESSO_STATEMENT_SCHEMA,
};

const MAX_WAL_BYTES: usize = 8 * 1024 * 1024;
const MAX_WAL_LINES: usize = 16_384;
const MAX_STDIN_BYTES: usize = 65_536;

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_opt_str(v: &Option<String>) -> String {
    match v {
        Some(s) => json_escape(s),
        None => "null".to_owned(),
    }
}

fn json_opt_u32(v: Option<u32>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "null".to_owned(),
    }
}

fn json_qualification(q: &QualificationFlags) -> String {
    format!(
        "{{\"production_qualified\":{},\"post_quantum_certified\":{},\"public_signet_broadcast_approved\":{},\"full_tradelayer_economic_validity_proved\":{},\"covenant_cross_input_binding_enforced\":{},\"security_qualification\":\"UNVERIFIED\"}}",
        q.production_qualified,
        q.post_quantum_certified,
        q.public_signet_broadcast_approved,
        q.full_tradelayer_economic_validity_proved,
        q.covenant_cross_input_binding_enforced
    )
}

fn json_outpoint(op: &OutpointRef) -> String {
    format!(
        "{{\"txid\":{},\"vout\":{},\"outpoint\":{}}}",
        json_escape(&op.txid),
        op.vout,
        json_escape(&op.key())
    )
}

fn json_deposit(d: &DepositRecord) -> String {
    format!(
        "{{\"deposit_id\":{},\"account_id\":{},\"txid\":{},\"vout\":{},\"outpoint\":{},\"amount_sats\":{},\"block_height\":{},\"confirmations\":{},\"status\":{},\"script_pubkey_hex\":{},\"commitment_pool_digest\":{},\"observed_at_height\":{},\"credited_at_height\":{},\"block_hash\":{}}}",
        json_escape(&d.deposit_id),
        json_escape(&d.account_id),
        json_escape(&d.outpoint.txid),
        d.outpoint.vout,
        json_escape(&d.outpoint.key()),
        d.amount_sats,
        json_opt_u32(d.block_height),
        d.confirmations,
        json_escape(d.status.as_str()),
        json_escape(&d.script_pubkey_hex),
        json_escape(&d.commitment_pool_digest),
        d.observed_at_height,
        json_opt_u32(d.credited_at_height),
        json_opt_str(&d.block_hash)
    )
}

fn json_utxo(u: &ActiveVaultUtxo) -> String {
    format!(
        "{{\"txid\":{},\"vout\":{},\"outpoint\":{},\"amount_sats\":{},\"script_pubkey_hex\":{},\"commitment_pool_digest\":{},\"observed_at_height\":{},\"origin_epoch_id\":{},\"disclosure_state\":{},\"sticky_proposal_digest\":{}}}",
        json_escape(&u.outpoint.txid),
        u.outpoint.vout,
        json_escape(&u.outpoint.key()),
        u.amount_sats,
        json_escape(&u.script_pubkey_hex),
        json_escape(&u.commitment_pool_digest),
        u.observed_at_height,
        u.origin_epoch_id,
        json_escape(u.disclosure_state.as_str()),
        json_opt_str(&u.sticky_proposal_digest)
    )
}

fn json_account(acct_id: &str, a: &AccountCollateral) -> String {
    format!(
        "{{\"account_id\":{},\"available_collateral_sats\":{},\"reserved_obligations_sats\":{},\"pending_withdrawal_sats\":{},\"confirmed_withdrawal_sats\":{},\"total_live_liability_sats\":{}}}",
        json_escape(acct_id),
        a.available_collateral_sats,
        a.reserved_obligations_sats,
        a.pending_withdrawal_sats,
        a.confirmed_withdrawal_sats,
        a.available_collateral_sats + a.reserved_obligations_sats + a.pending_withdrawal_sats
    )
}

fn json_residual(r: &ResidualRolloverSpec) -> String {
    format!(
        "{{\"amount_sats\":{},\"destination_script_pubkey_hex\":{},\"destination_commitment_pool_digest\":{},\"destination_domain_id\":{}}}",
        r.amount_sats,
        json_opt_str(&r.destination_script_pubkey_hex),
        json_opt_str(&r.destination_commitment_pool_digest),
        json_opt_str(&r.destination_domain_id)
    )
}

fn json_statement(s: &SettlementStatementV1) -> String {
    format!(
        "{{\"schema\":{},\"statement_id\":{},\"network\":{},\"vault_id\":{},\"epoch_id\":{},\"vault_policy_version\":{},\"vault_policy_digest\":{},\"checkpoint\":{{\"checkpoint_hash\":{},\"finalized_height\":{},\"state_root_hex\":{},\"ledger_snapshot_hash\":{},\"signer_key_id\":{}}},\"funding_root\":{},\"funding_total_sats\":{},\"payout_root\":{},\"payout_total_sats\":{},\"outputs_hash\":{},\"residual\":{},\"fee_sats\":{},\"statement_digest\":{},\"proposal_digest\":{},\"claims\":{{\"utxoref_conformance_verified\":{},\"tradelayer_economic_validity_verified\":{},\"ledger_replay_economic_validity_verified\":{},\"deposit_merkle_inclusion_verified\":{},\"tradelayer_ledger_snapshot_sha256\":{},\"scope_note\":\"UTXORef conformance establishes withdrawal-epoch settlement bindings; ledger_replay_economic_validity_verified confirms real tradelayer_core::ledger::Ledger replay bisimulation and conservation; deposit_merkle_inclusion_verified confirms 80-byte Bitcoin/Signet header + SHA-256d Merkle branches; full multi-block succinct chain ZK economic validity remains false.\"}},\"proof_backend_id\":{},\"proof_verdict_digest\":{},\"qualification\":{}}}",
        json_escape(TL_ESPRESSO_STATEMENT_SCHEMA),
        json_escape(&s.statement_id),
        json_escape(s.network.as_str()),
        json_escape(&s.vault_id),
        s.epoch_id,
        json_escape(s.vault_policy_version.as_str()),
        json_escape(&s.vault_policy_digest),
        json_escape(&s.checkpoint.checkpoint_hash),
        s.checkpoint.finalized_height,
        json_escape(&s.checkpoint.state_root_hex),
        json_escape(&s.checkpoint.ledger_snapshot_hash),
        json_escape(&s.checkpoint.signer_key_id),
        json_escape(&s.funding_root),
        s.funding_total_sats,
        json_escape(&s.payout_root),
        s.payout_total_sats,
        json_escape(&s.outputs_hash),
        json_residual(&s.residual),
        s.fee_sats,
        json_escape(&s.statement_digest),
        json_escape(&s.proposal_digest),
        s.utxoref_conformance_verified,
        s.tradelayer_economic_validity_verified,
        s.ledger_replay_economic_validity_verified,
        s.deposit_merkle_inclusion_verified,
        json_opt_str(&s.tradelayer_ledger_snapshot_sha256),
        json_opt_str(&s.proof_backend_id),
        json_opt_str(&s.proof_verdict_digest),
        json_qualification(&QualificationFlags::unverified())
    )
}

fn json_deposit_merkle_audit(a: &DepositMerkleAudit) -> String {
    format!(
        "{{\"deposit_id\":{},\"txid\":{},\"block_hash\":{},\"prev_block_hash\":{},\"merkle_root_hex\":{},\"tx_index\":{},\"branch_len\":{},\"header_verified\":{},\"merkle_inclusion_verified\":{},\"audit_digest\":{},\"qualification\":{}}}",
        json_escape(&a.deposit_id),
        json_escape(&a.txid),
        json_escape(&a.block_hash),
        json_escape(&a.prev_block_hash),
        json_escape(&a.merkle_root_hex),
        a.tx_index,
        a.branch_len,
        a.header_verified,
        a.merkle_inclusion_verified,
        json_escape(&a.audit_digest),
        json_qualification(&QualificationFlags::unverified())
    )
}

fn json_ledger_economic_audit(a: &LedgerEconomicAudit) -> String {
    format!(
        "{{\"network\":{},\"vault_id\":{},\"replayed_events\":{},\"ledger_ops_applied\":{},\"ledger_conservation_ok\":{},\"account_bisimulation_ok\":{},\"total_supply_sats\":{},\"remaining_reserve_sats\":{},\"tradelayer_ledger_snapshot_sha256\":{},\"credited_deposit_count\":{},\"merkle_verified_deposit_count\":{},\"all_credited_deposits_merkle_verified\":{},\"ledger_replay_economic_validity_verified\":{},\"qualification\":{}}}",
        json_escape(a.network.as_str()),
        json_escape(&a.vault_id),
        a.replayed_events,
        a.ledger_ops_applied,
        a.ledger_conservation_ok,
        a.account_bisimulation_ok,
        a.total_supply_sats,
        a.remaining_reserve_sats,
        json_escape(&a.tradelayer_ledger_snapshot_sha256),
        a.credited_deposit_count,
        a.merkle_verified_deposit_count,
        a.all_credited_deposits_merkle_verified,
        a.ledger_replay_economic_validity_verified,
        json_qualification(&a.qualification_flags)
    )
}

fn json_coauth(c: &CoAuthRequestRecord) -> String {
    format!(
        "{{\"coauth_request_id\":{},\"epoch_id\":{},\"proposal_digest\":{},\"external_provider_id\":{},\"status\":{},\"sticky_tx_fingerprint\":{},\"reason\":{},\"key_management\":\"external_to_tradelayer\",\"qualification\":{}}}",
        json_escape(&c.coauth_request_id),
        c.epoch_id,
        json_escape(&c.proposal_digest),
        json_escape(&c.external_provider_id),
        json_escape(c.status.as_str()),
        json_opt_str(&c.sticky_tx_fingerprint),
        json_escape(&c.reason),
        json_qualification(&QualificationFlags::unverified())
    )
}

fn json_epoch(e: &WithdrawalEpochRecord) -> String {
    let funding_json: Vec<String> = e.funding_outpoints.iter().map(json_outpoint).collect();
    let payouts_json: Vec<String> = e
        .payouts
        .iter()
        .map(|p| {
            format!(
                "{{\"request_id\":{},\"account_id\":{},\"destination_address\":{},\"destination_script_pubkey_hex\":{},\"amount_sats\":{}}}",
                json_escape(&p.request_id),
                json_escape(&p.account_id),
                json_escape(&p.destination_address),
                json_escape(&p.destination_script_pubkey_hex),
                p.amount_sats
            )
        })
        .collect();
    let coauth_json = match &e.coauth {
        Some(c) => json_coauth(c),
        None => "null".to_owned(),
    };
    format!(
        "{{\"epoch_id\":{},\"state\":{},\"funding_outpoints\":[{}],\"funding_total_sats\":{},\"payouts\":[{}],\"payout_total_sats\":{},\"fee_sats\":{},\"fee_payer_account\":{},\"residual\":{},\"statement\":{},\"coauth\":{},\"confirmed_txid\":{},\"confirmed_block_hash\":{},\"confirmed_height\":{},\"reorg_count\":{},\"qualification\":{}}}",
        e.epoch_id,
        json_escape(e.state.as_str()),
        funding_json.join(","),
        e.funding_total_sats,
        payouts_json.join(","),
        e.payout_total_sats,
        e.fee_sats,
        json_escape(&e.fee_payer_account),
        json_residual(&e.residual),
        json_statement(&e.statement),
        coauth_json,
        json_opt_str(&e.confirmed_txid),
        json_opt_str(&e.confirmed_block_hash),
        json_opt_u32(e.confirmed_height),
        e.reorg_count,
        json_qualification(&QualificationFlags::unverified())
    )
}

fn json_reconciliation(r: &ReserveReconciliationReport) -> String {
    format!(
        "{{\"network\":{},\"vault_id\":{},\"policy_version\":{},\"current_height\":{},\"observed_at_height\":{},\"stale\":{},\"credited_deposits_sats\":{},\"confirmed_withdrawals_sats\":{},\"confirmed_fees_sats\":{},\"available_collateral_sats\":{},\"reserved_obligations_sats\":{},\"pending_settlements_sats\":{},\"remaining_reserve_sats\":{},\"active_utxo_count\":{},\"solvent\":{},\"exact_conservation\":{},\"reconciliation_hash\":{},\"qualification\":{}}}",
        json_escape(r.network.as_str()),
        json_escape(&r.vault_id),
        json_escape(r.policy_version.as_str()),
        r.current_height,
        r.observed_at_height,
        r.stale,
        r.credited_deposits_sats,
        r.confirmed_withdrawals_sats,
        r.confirmed_fees_sats,
        r.available_collateral_sats,
        r.reserved_obligations_sats,
        r.pending_settlements_sats,
        r.remaining_reserve_sats,
        r.active_utxo_count,
        r.solvent,
        r.exact_conservation,
        json_escape(&r.reconciliation_hash),
        json_qualification(&r.qualification_flags)
    )
}

fn json_vault(v: &EspressoVault) -> String {
    let utxos: Vec<String> = v.active_utxos.values().map(json_utxo).collect();
    let remaining: u64 = v.active_utxos.values().map(|u| u.amount_sats).sum();
    format!(
        "{{\"rpc_version\":{},\"espresso_vaults_interface_version\":{},\"network\":{},\"vault_id\":{},\"policy_profile\":{},\"policy_digest\":{},\"pqsb_layout\":{},\"max_fee_sats\":{},\"min_confirmations\":{},\"dispute_window_blocks\":{},\"max_reserve_age_blocks\":{},\"witness_script_bytes\":{},\"counted_ops\":{},\"witness_stack_items\":{},\"initial_script_pubkey_hex\":{},\"initial_commitment_pool_digest\":{},\"public_broadcast_permitted\":{},\"inline_pqsb_guardian_enforced_by_consensus\":{},\"requires_miner_direct_inclusion\":{},\"active_utxos\":[{}],\"active_utxo_count\":{},\"deposit_count\":{},\"merkle_verified_deposit_count\":{},\"epoch_count\":{},\"total_credited_deposits_sats\":{},\"total_confirmed_withdrawals_sats\":{},\"total_confirmed_fees_sats\":{},\"remaining_reserve_sats\":{},\"last_observed_height\":{},\"restart_count\":{},\"reorg_count\":{},\"qualification\":{}}}",
        json_escape(TL_ESPRESSO_RPC_VERSION),
        json_escape(ESPRESSO_VAULTS_INTERFACE_VERSION),
        json_escape(v.config.network.as_str()),
        json_escape(&v.config.vault_id),
        json_escape(v.config.policy_profile.as_str()),
        json_escape(&v.policy_digest),
        json_escape(&v.config.pqsb_layout),
        v.config.max_fee_sats,
        v.config.min_confirmations,
        v.config.dispute_window_blocks,
        v.config.max_reserve_age_blocks,
        v.config.witness_script_bytes,
        v.config.counted_ops,
        v.config.witness_stack_items,
        json_escape(&v.config.initial_script_pubkey_hex),
        json_escape(&v.config.initial_commitment_pool_digest),
        v.config.network.public_broadcast_permitted(),
        v.config.policy_profile.inline_pqsb_guardian_enforced_by_consensus(),
        v.config.policy_profile.requires_miner_direct_inclusion(),
        utxos.join(","),
        v.active_utxos.len(),
        v.deposits.len(),
        v.verified_deposit_merkle_proofs.len(),
        v.epochs.len(),
        v.total_credited_deposits_sats,
        v.total_confirmed_withdrawals_sats,
        v.total_confirmed_fees_sats,
        remaining,
        v.last_observed_height,
        v.restart_count,
        v.reorg_count,
        json_qualification(&QualificationFlags::unverified())
    )
}

fn error_code(err: &EspressoVaultError) -> &'static str {
    match err {
        EspressoVaultError::UnsupportedNetwork => "UNSUPPORTED_NETWORK",
        EspressoVaultError::UnsupportedPolicyProfile => "UNSUPPORTED_PROFILE",
        EspressoVaultError::InvalidIdentifier => "INVALID_IDENTIFIER",
        EspressoVaultError::InvalidHex => "INVALID_HEX",
        EspressoVaultError::InvalidAmount => "INVALID_AMOUNT",
        EspressoVaultError::DustAmount => "DUST_VIOLATION",
        EspressoVaultError::Capacity => "CAPACITY_EXCEEDED",
        EspressoVaultError::DuplicateVault => "DUPLICATE_VAULT",
        EspressoVaultError::VaultNotFound => "VAULT_NOT_FOUND",
        EspressoVaultError::DuplicateDeposit => "DUPLICATE_DEPOSIT",
        EspressoVaultError::DuplicateOutpoint => "DUPLICATE_OUTPOINT",
        EspressoVaultError::DuplicatePoolReuse => "DUPLICATE_POOL_REUSE",
        EspressoVaultError::DepositNotFound => "DEPOSIT_NOT_FOUND",
        EspressoVaultError::InsufficientAvailableCollateral => "INSUFFICIENT_AVAILABLE_COLLATERAL",
        EspressoVaultError::InsufficientReservedCollateral => "INSUFFICIENT_RESERVED_COLLATERAL",
        EspressoVaultError::DuplicateEpoch => "EPOCH_ALREADY_EXISTS",
        EspressoVaultError::EpochNotFound => "EPOCH_NOT_FOUND",
        EspressoVaultError::DuplicateWithdrawalRequest => "DUPLICATE_WITHDRAWAL_REQUEST",
        EspressoVaultError::UnknownFundingOutpoint => "UNKNOWN_FUNDING_OUTPOINT",
        EspressoVaultError::OutpointNotUnreserved => "OUTPOINT_NOT_UNRESERVED",
        EspressoVaultError::ConservationViolation => "CONSERVATION_VIOLATION",
        EspressoVaultError::FeeExceedsCap => "FEE_EXCEEDS_POLICY_CAP",
        EspressoVaultError::StandardnessLimitExceeded => "STANDARDNESS_LIMIT_EXCEEDED",
        EspressoVaultError::InvalidStateTransition => "INVALID_STATE_TRANSITION",
        EspressoVaultError::InvalidState => "INVALID_STATE",
        EspressoVaultError::ProposalDigestMismatch => "PROPOSAL_DIGEST_MISMATCH",
        EspressoVaultError::OneTimePoolConflictQuarantined => "ONE_TIME_POOL_CONFLICT_QUARANTINED",
        EspressoVaultError::SignetBroadcastBlocked => "SIGNET_BROADCAST_BLOCKED",
        EspressoVaultError::StaleReserveSnapshot => "STALE_RESERVE_SNAPSHOT",
        EspressoVaultError::ReorgRollbackBlockedEncumbered => "REORG_ROLLBACK_BLOCKED_ENCUMBERED",
        EspressoVaultError::MerkleProofInvalid => "MERKLE_PROOF_INVALID",
        EspressoVaultError::LedgerReplayMismatch => "LEDGER_REPLAY_MISMATCH",
    }
}

fn parse_u32(raw: &str) -> Result<u32, String> {
    raw.parse::<u32>()
        .map_err(|_| format!("invalid u32: {}", raw))
}

fn parse_u64(raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|_| format!("invalid u64: {}", raw))
}

fn parse_opt_str(raw: &str) -> Option<String> {
    if raw.is_empty() || raw == "-" {
        None
    } else {
        Some(raw.to_owned())
    }
}

fn parse_opt_u32(raw: &str) -> Result<Option<u32>, String> {
    if raw.is_empty() || raw == "-" {
        Ok(None)
    } else {
        Ok(Some(parse_u32(raw)?))
    }
}

fn parse_funding_csv(raw: &str) -> Result<Vec<OutpointRef>, String> {
    if raw.is_empty() {
        return Err("funding_outpoints must be non-empty".to_owned());
    }
    let mut out = Vec::new();
    for item in raw.split(',') {
        let mut parts = item.split(':');
        let txid = parts
            .next()
            .ok_or_else(|| "missing outpoint txid".to_owned())?;
        let vout_str = parts
            .next()
            .ok_or_else(|| "missing outpoint vout".to_owned())?;
        if parts.next().is_some() {
            return Err("malformed outpoint".to_owned());
        }
        let vout = parse_u32(vout_str)?;
        out.push(OutpointRef::new(txid, vout).map_err(|e| e.to_string())?);
    }
    Ok(out)
}

fn parse_payouts_semicolon(raw: &str) -> Result<Vec<WithdrawalPayoutEntry>, String> {
    if raw.is_empty() {
        return Err("payouts must be non-empty".to_owned());
    }
    let mut out = Vec::new();
    for item in raw.split(';') {
        let cols: Vec<&str> = item.split('|').collect();
        if cols.len() != 5 {
            return Err("malformed payout entry".to_owned());
        }
        out.push(WithdrawalPayoutEntry {
            request_id: cols[0].to_owned(),
            account_id: cols[1].to_owned(),
            destination_address: cols[2].to_owned(),
            destination_script_pubkey_hex: cols[3].to_owned(),
            amount_sats: parse_u64(cols[4])?,
        });
    }
    Ok(out)
}

struct ExecResult {
    ok: bool,
    persist_wal: bool,
    payload_json: String,
    err_code: Option<&'static str>,
    err_msg: Option<String>,
}

impl ExecResult {
    fn success(payload_json: String, persist_wal: bool) -> Self {
        Self {
            ok: true,
            persist_wal,
            payload_json,
            err_code: None,
            err_msg: None,
        }
    }

    fn domain_err(err: EspressoVaultError, persist_wal: bool) -> Self {
        Self {
            ok: false,
            persist_wal,
            payload_json: "null".to_owned(),
            err_code: Some(error_code(&err)),
            err_msg: Some(err.to_string()),
        }
    }

    fn parse_err(msg: String) -> Self {
        Self {
            ok: false,
            persist_wal: false,
            payload_json: "null".to_owned(),
            err_code: Some("INVALID_PARAMS"),
            err_msg: Some(msg),
        }
    }
}

fn execute_op(store: &mut EspressoVaultStore, op: &str, fields: &[&str]) -> ExecResult {
    match op {
        "CREATE_VAULT" => {
            if fields.len() != 13 {
                return ExecResult::parse_err("CREATE_VAULT expects 13 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let profile = match VaultPolicyProfile::parse(fields[2]) {
                Ok(p) => p,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let cfg = VaultConfig {
                network,
                vault_id: fields[1].to_owned(),
                policy_profile: profile,
                pqsb_layout: fields[3].to_owned(),
                max_fee_sats: match parse_u64(fields[4]) {
                    Ok(v) => v,
                    Err(e) => return ExecResult::parse_err(e),
                },
                min_confirmations: match parse_u32(fields[5]) {
                    Ok(v) => v,
                    Err(e) => return ExecResult::parse_err(e),
                },
                dispute_window_blocks: match parse_u32(fields[6]) {
                    Ok(v) => v,
                    Err(e) => return ExecResult::parse_err(e),
                },
                max_reserve_age_blocks: match parse_u32(fields[7]) {
                    Ok(v) => v,
                    Err(e) => return ExecResult::parse_err(e),
                },
                witness_script_bytes: match parse_u32(fields[8]) {
                    Ok(v) => v,
                    Err(e) => return ExecResult::parse_err(e),
                },
                counted_ops: match parse_u32(fields[9]) {
                    Ok(v) => v,
                    Err(e) => return ExecResult::parse_err(e),
                },
                witness_stack_items: match parse_u32(fields[10]) {
                    Ok(v) => v,
                    Err(e) => return ExecResult::parse_err(e),
                },
                initial_script_pubkey_hex: fields[11].to_owned(),
                initial_commitment_pool_digest: fields[12].to_owned(),
            };
            match store.create_vault(cfg) {
                Ok(v) => ExecResult::success(json_vault(v), true),
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        "OBSERVE_DEPOSIT" => {
            if fields.len() != 12 {
                return ExecResult::parse_err("OBSERVE_DEPOSIT expects 12 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let vout = match parse_u32(fields[5]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let outpoint = match OutpointRef::new(fields[4], vout) {
                Ok(o) => o,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let amount_sats = match parse_u64(fields[6]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let block_height = match parse_opt_u32(fields[7]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let block_hash = parse_opt_str(fields[8]);
            let current_height = match parse_u32(fields[11]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let vault = match store.get_vault_mut(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.observe_and_credit_deposit(
                fields[2],
                fields[3],
                outpoint,
                amount_sats,
                block_height,
                block_hash.as_deref(),
                fields[9],
                fields[10],
                current_height,
            ) {
                Ok(rec) => {
                    if let Err(e) = vault.assert_exact_conservation() {
                        return ExecResult::domain_err(e, false);
                    }
                    ExecResult::success(json_deposit(&rec), true)
                }
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        "RESERVE_COLLATERAL" => {
            if fields.len() != 4 {
                return ExecResult::parse_err("RESERVE_COLLATERAL expects 4 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let amount = match parse_u64(fields[3]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let vault = match store.get_vault_mut(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.reserve_collateral(fields[2], amount) {
                Ok(acct) => {
                    if let Err(e) = vault.assert_exact_conservation() {
                        return ExecResult::domain_err(e, false);
                    }
                    ExecResult::success(json_account(fields[2], &acct), true)
                }
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        "RELEASE_COLLATERAL" => {
            if fields.len() != 4 {
                return ExecResult::parse_err("RELEASE_COLLATERAL expects 4 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let amount = match parse_u64(fields[3]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let vault = match store.get_vault_mut(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.release_collateral(fields[2], amount) {
                Ok(acct) => {
                    if let Err(e) = vault.assert_exact_conservation() {
                        return ExecResult::domain_err(e, false);
                    }
                    ExecResult::success(json_account(fields[2], &acct), true)
                }
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        "TRANSFER_BALANCE" => {
            if fields.len() != 5 {
                return ExecResult::parse_err("TRANSFER_BALANCE expects 5 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let amount = match parse_u64(fields[4]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let vault = match store.get_vault_mut(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.transfer_available_balance(fields[2], fields[3], amount) {
                Ok(()) => {
                    if let Err(e) = vault.assert_exact_conservation() {
                        return ExecResult::domain_err(e, false);
                    }
                    let from_acct = vault.accounts.get(fields[2]).cloned().unwrap_or_default();
                    let to_acct = vault.accounts.get(fields[3]).cloned().unwrap_or_default();
                    ExecResult::success(
                        format!(
                            "{{\"from\":{},\"to\":{}}}",
                            json_account(fields[2], &from_acct),
                            json_account(fields[3], &to_acct)
                        ),
                        true,
                    )
                }
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        "PREPARE_WITHDRAWAL" => {
            if fields.len() != 16 {
                return ExecResult::parse_err("PREPARE_WITHDRAWAL expects 16 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let epoch_id = match parse_u64(fields[2]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let current_height = match parse_u32(fields[3]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let fee_sats = match parse_u64(fields[4]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let cp_height = match parse_u32(fields[10]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let funding_outpoints = match parse_funding_csv(fields[14]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let payouts = match parse_payouts_semicolon(fields[15]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let input = PrepareWithdrawalInput {
                epoch_id,
                current_height,
                funding_outpoints,
                payouts,
                fee_sats,
                fee_payer_account: fields[5].to_owned(),
                residual_script_pubkey_hex: parse_opt_str(fields[6]),
                residual_commitment_pool_digest: parse_opt_str(fields[7]),
                residual_domain_id: parse_opt_str(fields[8]),
                checkpoint: TradeLayerCheckpointRef {
                    checkpoint_hash: fields[9].to_owned(),
                    finalized_height: cp_height,
                    state_root_hex: fields[11].to_owned(),
                    ledger_snapshot_hash: fields[12].to_owned(),
                    signer_key_id: fields[13].to_owned(),
                },
            };
            let vault = match store.get_vault_mut(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.prepare_withdrawal_epoch(input) {
                Ok(ep) => {
                    if let Err(e) = vault.assert_exact_conservation() {
                        return ExecResult::domain_err(e, false);
                    }
                    ExecResult::success(json_epoch(&ep), true)
                }
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        "RECORD_PROOF" => {
            if fields.len() != 7 {
                return ExecResult::parse_err("RECORD_PROOF expects 7 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let epoch_id = match parse_u64(fields[2]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let accepted = match fields[6] {
                "1" | "true" => true,
                "0" | "false" => false,
                _ => return ExecResult::parse_err("accepted must be 0 or 1".to_owned()),
            };
            let vault = match store.get_vault_mut(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault
                .record_proof_verification(epoch_id, fields[3], fields[4], fields[5], accepted)
            {
                Ok(ep) => ExecResult::success(json_epoch(&ep), true),
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        "APPROVE_POLICY" => {
            if fields.len() != 4 {
                return ExecResult::parse_err("APPROVE_POLICY expects 4 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let epoch_id = match parse_u64(fields[2]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let current_height = match parse_u32(fields[3]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let vault = match store.get_vault_mut(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.approve_policy(epoch_id, current_height) {
                Ok(ep) => ExecResult::success(json_epoch(&ep), true),
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        "REQUEST_COAUTH" => {
            if fields.len() != 7 {
                return ExecResult::parse_err("REQUEST_COAUTH expects 7 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let epoch_id = match parse_u64(fields[2]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let fp_opt = parse_opt_str(fields[6]);
            let vault = match store.get_vault_mut(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.request_coauthorization(
                epoch_id,
                fields[3],
                fields[4],
                fields[5],
                fp_opt.as_deref(),
            ) {
                Ok(rec) => ExecResult::success(json_coauth(&rec), true),
                Err(e) => {
                    // Persist durable quarantine or Signet blocked record across restarts!
                    let sticky_persist = matches!(
                        e,
                        EspressoVaultError::OneTimePoolConflictQuarantined
                            | EspressoVaultError::SignetBroadcastBlocked
                    );
                    ExecResult::domain_err(e, sticky_persist)
                }
            }
        }
        "RECORD_CONFIRMATION" => {
            if fields.len() != 6 {
                return ExecResult::parse_err("RECORD_CONFIRMATION expects 6 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let epoch_id = match parse_u64(fields[2]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let block_height = match parse_u32(fields[5]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let vault = match store.get_vault_mut(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.record_confirmed_withdrawal(epoch_id, fields[3], fields[4], block_height) {
                Ok(ep) => ExecResult::success(json_epoch(&ep), true),
                Err(e) => {
                    let sticky_persist =
                        matches!(e, EspressoVaultError::OneTimePoolConflictQuarantined);
                    ExecResult::domain_err(e, sticky_persist)
                }
            }
        }
        "RECONCILE_EPOCH" => {
            if fields.len() != 4 {
                return ExecResult::parse_err("RECONCILE_EPOCH expects 4 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let epoch_id = match parse_u64(fields[2]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let current_height = match parse_u32(fields[3]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let vault = match store.get_vault_mut(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.reconcile_confirmed_epoch(epoch_id, current_height) {
                Ok(rep) => ExecResult::success(json_reconciliation(&rep), true),
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        "HANDLE_REORG" => {
            if fields.len() != 3 {
                return ExecResult::parse_err("HANDLE_REORG expects 3 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let vault = match store.get_vault_mut(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.handle_reorg(fields[2]) {
                Ok(affected) => {
                    let ids: Vec<String> = affected.iter().map(|id| id.to_string()).collect();
                    ExecResult::success(
                        format!(
                            "{{\"network\":{},\"vault_id\":{},\"invalidated_block_hash\":{},\"affected_epochs\":[{}],\"reorg_count\":{}}}",
                            json_escape(network.as_str()),
                            json_escape(fields[1]),
                            json_escape(fields[2]),
                            ids.join(","),
                            vault.reorg_count
                        ),
                        true,
                    )
                }
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        "RECORD_RESTART" => {
            if fields.len() != 2 {
                return ExecResult::parse_err("RECORD_RESTART expects 2 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let vault = match store.get_vault_mut(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            if let Err(e) = vault.assert_exact_conservation() {
                return ExecResult::domain_err(e, false);
            }
            vault.restart_count = vault.restart_count.saturating_add(1);
            ExecResult::success(
                format!(
                    "{{\"network\":{},\"vault_id\":{},\"restart_count\":{},\"reorg_count\":{},\"exact_conservation\":true}}",
                    json_escape(network.as_str()),
                    json_escape(fields[1]),
                    vault.restart_count,
                    vault.reorg_count
                ),
                true,
            )
        }
        "GET_VAULT" => {
            if fields.len() != 2 {
                return ExecResult::parse_err("GET_VAULT expects 2 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match store.get_vault(network, fields[1]) {
                Ok(v) => ExecResult::success(json_vault(v), false),
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        "GET_BALANCE" => {
            if fields.len() != 3 {
                return ExecResult::parse_err("GET_BALANCE expects 3 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let vault = match store.get_vault(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            if let Some(acct_id) = parse_opt_str(fields[2]) {
                let acct = vault.accounts.get(&acct_id).cloned().unwrap_or_default();
                ExecResult::success(
                    format!(
                        "{{\"network\":{},\"vault_id\":{},\"account\":{},\"qualification\":{}}}",
                        json_escape(network.as_str()),
                        json_escape(fields[1]),
                        json_account(&acct_id, &acct),
                        json_qualification(&QualificationFlags::unverified())
                    ),
                    false,
                )
            } else {
                let items: Vec<String> = vault
                    .accounts
                    .iter()
                    .map(|(k, a)| json_account(k, a))
                    .collect();
                let remaining: u64 = vault.active_utxos.values().map(|u| u.amount_sats).sum();
                ExecResult::success(
                    format!(
                        "{{\"network\":{},\"vault_id\":{},\"accounts\":[{}],\"remaining_reserve_sats\":{},\"qualification\":{}}}",
                        json_escape(network.as_str()),
                        json_escape(fields[1]),
                        items.join(","),
                        remaining,
                        json_qualification(&QualificationFlags::unverified())
                    ),
                    false,
                )
            }
        }
        "GET_DEPOSITS" => {
            if fields.len() != 2 {
                return ExecResult::parse_err("GET_DEPOSITS expects 2 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let vault = match store.get_vault(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let items: Vec<String> = vault.deposits.values().map(json_deposit).collect();
            ExecResult::success(
                format!(
                    "{{\"network\":{},\"vault_id\":{},\"deposit_count\":{},\"total_credited_deposits_sats\":{},\"deposits\":[{}],\"qualification\":{}}}",
                    json_escape(network.as_str()),
                    json_escape(fields[1]),
                    vault.deposits.len(),
                    vault.total_credited_deposits_sats,
                    items.join(","),
                    json_qualification(&QualificationFlags::unverified())
                ),
                false,
            )
        }
        "GET_SETTLEMENT_PROOF" => {
            if fields.len() != 3 {
                return ExecResult::parse_err("GET_SETTLEMENT_PROOF expects 3 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let epoch_id = match parse_u64(fields[2]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let vault = match store.get_vault(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.epochs.get(&epoch_id) {
                Some(ep) => ExecResult::success(
                    format!(
                        "{{\"epoch_id\":{},\"withdrawal_state\":{},\"statement\":{}}}",
                        ep.epoch_id,
                        json_escape(ep.state.as_str()),
                        json_statement(&ep.statement)
                    ),
                    false,
                ),
                None => ExecResult::domain_err(EspressoVaultError::EpochNotFound, false),
            }
        }
        "GET_COAUTH_STATUS" => {
            if fields.len() != 3 {
                return ExecResult::parse_err("GET_COAUTH_STATUS expects 3 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let vault = match store.get_vault(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let epoch_id = match vault.coauth_index.get(fields[2]) {
                Some(id) => *id,
                None => return ExecResult::domain_err(EspressoVaultError::EpochNotFound, false),
            };
            match vault
                .epochs
                .get(&epoch_id)
                .and_then(|ep| ep.coauth.as_ref())
            {
                Some(rec) => ExecResult::success(json_coauth(rec), false),
                None => ExecResult::domain_err(EspressoVaultError::EpochNotFound, false),
            }
        }
        "GET_WITHDRAWAL_STATUS" => {
            if fields.len() != 3 {
                return ExecResult::parse_err("GET_WITHDRAWAL_STATUS expects 3 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let epoch_id = match parse_u64(fields[2]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let vault = match store.get_vault(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.epochs.get(&epoch_id) {
                Some(ep) => ExecResult::success(json_epoch(ep), false),
                None => ExecResult::domain_err(EspressoVaultError::EpochNotFound, false),
            }
        }
        "GET_RECONCILIATION" => {
            if fields.len() != 3 {
                return ExecResult::parse_err("GET_RECONCILIATION expects 3 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let current_height = match parse_u32(fields[2]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let vault = match store.get_vault(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.reconcile(current_height) {
                Ok(rep) => ExecResult::success(json_reconciliation(&rep), false),
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        "VERIFY_DEPOSIT_MERKLE" => {
            if fields.len() != 7 {
                return ExecResult::parse_err("VERIFY_DEPOSIT_MERKLE expects 7 fields".to_owned());
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let tx_index = match parse_u32(fields[4]) {
                Ok(v) => v,
                Err(e) => return ExecResult::parse_err(e),
            };
            let branch: Vec<String> = match parse_opt_str(fields[5]) {
                None => Vec::new(),
                Some(raw) => raw.split(',').map(|s| s.to_owned()).collect(),
            };
            let expected_prev = parse_opt_str(fields[6]);
            let vault = match store.get_vault_mut(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.verify_deposit_merkle_inclusion(
                fields[2],
                fields[3],
                tx_index,
                &branch,
                expected_prev.as_deref(),
            ) {
                Ok(audit) => ExecResult::success(json_deposit_merkle_audit(&audit), true),
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        "VERIFY_LEDGER_ECONOMICS" => {
            if fields.len() != 2 {
                return ExecResult::parse_err(
                    "VERIFY_LEDGER_ECONOMICS expects 2 fields".to_owned(),
                );
            }
            let network = match EspressoBitcoinNetwork::parse(fields[0]) {
                Ok(n) => n,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            let vault = match store.get_vault(network, fields[1]) {
                Ok(v) => v,
                Err(e) => return ExecResult::domain_err(e, false),
            };
            match vault.verify_tradelayer_ledger_economic_validity() {
                Ok(audit) => ExecResult::success(json_ledger_economic_audit(&audit), false),
                Err(e) => ExecResult::domain_err(e, false),
            }
        }
        _ => ExecResult::parse_err(format!("unknown operation: {}", op)),
    }
}

fn replay_wal(wal_path: &PathBuf) -> Result<EspressoVaultStore, String> {
    let mut store = EspressoVaultStore::new();
    if !wal_path.exists() {
        return Ok(store);
    }
    let meta = wal_path
        .metadata()
        .map_err(|e| format!("failed to stat WAL: {}", e))?;
    if meta.len() as usize > MAX_WAL_BYTES {
        return Err("WAL exceeds maximum allowed byte bound".to_owned());
    }
    let file = File::open(wal_path).map_err(|e| format!("failed to open WAL: {}", e))?;
    let reader = BufReader::new(file);
    for (idx, line_res) in reader.lines().enumerate() {
        if idx >= MAX_WAL_LINES {
            return Err("WAL exceeds maximum allowed line bound".to_owned());
        }
        let line = line_res.map_err(|e| format!("failed to read WAL line {}: {}", idx + 1, e))?;
        if line.trim().is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.is_empty() {
            continue;
        }
        let op = parts[0];
        let res = execute_op(&mut store, op, &parts[1..]);
        if !res.ok && !res.persist_wal {
            return Err(format!(
                "WAL corruption at line {} ({}): {}",
                idx + 1,
                op,
                res.err_msg.unwrap_or_default()
            ));
        }
    }
    Ok(store)
}

fn append_wal_line(wal_path: &PathBuf, line: &str) -> Result<(), String> {
    if let Some(parent) = wal_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create WAL directory: {}", e))?;
        }
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(wal_path)
        .map_err(|e| format!("failed to open WAL for append: {}", e))?;
    file.write_all(line.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .and_then(|_| file.sync_data())
        .map_err(|e| format!("failed to flush WAL line: {}", e))
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut wal_path: Option<PathBuf> = None;
    let mut i = 1usize;
    while i < args.len() {
        if args[i] == "--wal" && i + 1 < args.len() {
            wal_path = Some(PathBuf::from(&args[i + 1]));
            i += 2;
        } else {
            eprintln!("Usage: tradelayer-espresso-engine --wal <path>");
            process::exit(2);
        }
    }
    let wal_path = match wal_path {
        Some(p) => p,
        None => {
            eprintln!("Missing --wal <path>");
            process::exit(2);
        }
    };

    let mut raw_stdin = Vec::new();
    let mut handle = io::stdin().take((MAX_STDIN_BYTES + 1) as u64);
    if let Err(e) = handle.read_to_end(&mut raw_stdin) {
        println!(
            "{{\"ok\":false,\"error_code\":\"IO_ERROR\",\"error\":{}}}",
            json_escape(&e.to_string())
        );
        process::exit(1);
    }
    if raw_stdin.len() > MAX_STDIN_BYTES {
        println!(
            "{{\"ok\":false,\"error_code\":\"REQUEST_TOO_LARGE\",\"error\":\"request exceeds 64 KiB bound\"}}"
        );
        process::exit(1);
    }
    let line = match String::from_utf8(raw_stdin) {
        Ok(s) => s.trim_end_matches(&['\r', '\n'][..]).to_owned(),
        Err(_) => {
            println!(
                "{{\"ok\":false,\"error_code\":\"INVALID_UTF8\",\"error\":\"stdin must be UTF-8\"}}"
            );
            process::exit(1);
        }
    };
    if line.is_empty() || line.contains('\n') || line.contains('\r') {
        println!(
            "{{\"ok\":false,\"error_code\":\"INVALID_PARAMS\",\"error\":\"single-line TSV command expected\"}}"
        );
        process::exit(1);
    }

    let mut store = match replay_wal(&wal_path) {
        Ok(s) => s,
        Err(e) => {
            println!(
                "{{\"ok\":false,\"error_code\":\"WAL_ERROR\",\"error\":{}}}",
                json_escape(&e)
            );
            process::exit(1);
        }
    };

    let parts: Vec<&str> = line.split('\t').collect();
    let op = parts[0];
    let res = execute_op(&mut store, op, &parts[1..]);
    if res.persist_wal {
        if let Err(e) = append_wal_line(&wal_path, &line) {
            println!(
                "{{\"ok\":false,\"error_code\":\"WAL_WRITE_ERROR\",\"error\":{}}}",
                json_escape(&e)
            );
            process::exit(1);
        }
    }

    if res.ok {
        println!("{{\"ok\":true,\"result\":{}}}", res.payload_json);
    } else {
        println!(
            "{{\"ok\":false,\"error_code\":{},\"error\":{}}}",
            json_escape(res.err_code.unwrap_or("UNKNOWN_ERROR")),
            json_escape(&res.err_msg.unwrap_or_default())
        );
    }
}
