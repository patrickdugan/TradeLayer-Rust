//! Stage 22: one registry and ONE spendable ledger per independent TradeLayer.
//!
//! The sole Ledger lives inside SpotExchange. Ordinary issue/send/mint/burn
//! operations and order reserves/fills/cancels all mutate that same ledger.
//! Registry activations and global input replay markers are co-snapshotted.
//! Typed inputs, actors and heights are still UNVERIFIED caller claims.
//!
//! This conservative vertical slice handles registry actions, token types
//! 1/2/11/12 and spot types 5/6. Type 3 and settlement types 23/31
//! explicitly deny. Other legacy channel/derivative operations are not
//! promoted to this experimental combined executor.

use crate::chain::ChainId;
use crate::execution::ProtocolState;
use crate::ledger::{AccountId, Ledger, Operation, PropertyId, PropertyKind, TxId};
use crate::network_profile::TradeLayerMainnet;
use crate::registry::{Registry, RegistryAction, RegistryError, RegistryTx};
use crate::spot::{
    CancelSelector, SpotError, SpotExchange, SpotIntent, UnverifiedSpotCancellation,
    UnverifiedSpotPlacement,
};
use crate::zk_verify::{
    ZkBindingContext, ZkBlockBudget, ZkFeePolicy, ZkOutcome, ZkVerifier, ZkVerifyPayload,
};
use std::collections::BTreeSet;

pub const MAX_JOINT_BLOCK_INPUTS: usize = 10_000;
pub const MAX_JOINT_REPLAY_MARKERS: usize = 1_048_576;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JointOperation {
    Registry(RegistryAction),
    Issue {
        id: PropertyId,
        kind: PropertyKind,
        initial_atoms: u128,
    },
    Send {
        id: PropertyId,
        recipient: AccountId,
        amount_atoms: u128,
    },
    Grant {
        id: PropertyId,
        recipient: AccountId,
        amount_atoms: u128,
    },
    Redeem {
        id: PropertyId,
        amount_atoms: u128,
    },
    SpotPlace(SpotIntent),
    SpotCancel {
        offered: PropertyId,
        desired: PropertyId,
        is_contract: bool,
        selector: CancelSelector,
    },
    /// Must obtain authenticated LTC payment evidence and fee/column rules.
    UtxoTradeType3,
    /// Rejected until an independent economic clearing verifier exists.
    EconomicSettlement {
        ty: u8,
    },
    /// No silent fallback from unsupported channel/derivatives opcodes.
    Unsupported {
        ty: u8,
    },
}

impl JointOperation {
    pub fn tx_type(&self) -> u8 {
        match self {
            Self::Registry(action) => action.tx_type(),
            Self::Issue { .. } => 1,
            Self::Send { .. } => 2,
            Self::Grant { .. } => 11,
            Self::Redeem { .. } => 12,
            Self::SpotPlace(_) => 5,
            Self::SpotCancel { .. } => 6,
            Self::UtxoTradeType3 => 3,
            Self::EconomicSettlement { ty } | Self::Unsupported { ty } => *ty,
        }
    }
}

/// The chain adapter must eventually derive these fields from raw L1 bytes.
/// This struct is intentionally named UNVERIFIED.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnverifiedJointTx {
    pub txid: TxId,
    pub actor: AccountId,
    pub operation: JointOperation,
}

/// A type-36 `ZK Verify` transaction (`ZkVerifyV1`). `actor` is the authenticated sender.
/// It is a separate item type, not a `JointOperation`, so no existing exhaustive match over
/// operations changes; blocks carrying it use `JointChainState::apply_unverified_zk_block`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnverifiedJointZkTx {
    pub txid: TxId,
    pub actor: AccountId,
    pub payload: ZkVerifyPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JointBlockItem {
    Tx(UnverifiedJointTx),
    Zk(UnverifiedJointZkTx),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JointError {
    WrongChain,
    WrongNetwork,
    WrongAdministrator,
    InvalidHeight,
    FinalizedHeight,
    NoActivation(u8),
    ActivatedInSameBlock(u8),
    Replay(TxId),
    ReplayConflict,
    ReplayLimit,
    UnsupportedOperation(u8),
    UnsupportedLegacyLiabilities,
    SettlementAuthorizationRequired,
    UtxoAuthenticationRequired,
    InconsistentComponents,
    Registry(RegistryError),
    Spot(SpotError),
    /// Type 36 fee: the sender's available balance of the fee property is below the fee.
    ZkFee(SpotError),
}
impl core::fmt::Display for JointError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for JointError {}
impl From<RegistryError> for JointError {
    fn from(err: RegistryError) -> Self {
        Self::Registry(err)
    }
}
impl From<SpotError> for JointError {
    fn from(err: SpotError) -> Self {
        Self::Spot(err)
    }
}

/// Unlike a ProtocolState next to a SpotExchange, this object owns one
/// SpotExchange as the sole ledger authority. Registry state never carries a
/// second balance ledger. Every input txid is in exactly one component bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JointProtocolState {
    network: TradeLayerMainnet,
    registry: Registry,
    spot: SpotExchange,
    global_input_ids: BTreeSet<TxId>,
    ledger_input_ids: BTreeSet<TxId>,
    economic_input_ids: BTreeSet<TxId>,
    system_epoch_ids: BTreeSet<TxId>,
    economic_pending_height: Option<u64>,
    economic_pending_input: Option<TxId>,
    finalized_height: Option<u64>,
}

impl JointProtocolState {
    /// Explicit, unverified initial balances. The bootstrap ledger may have
    /// earlier issuance history, which remains externally unproven. The
    /// permitted spot properties must already exist in that same ledger.
    pub fn from_bootstrap_unverified(
        network: TradeLayerMainnet,
        admin: AccountId,
        bootstrap_ledger: Ledger,
        permitted: BTreeSet<PropertyId>,
    ) -> Result<Self, JointError> {
        if !bootstrap_ledger.has_no_channel_or_settlement_liabilities_unverified() {
            return Err(JointError::UnsupportedLegacyLiabilities);
        }
        let spot = SpotExchange::from_ledger_unverified(bootstrap_ledger, permitted)?;
        let state = Self {
            network,
            registry: Registry::new(admin),
            spot,
            global_input_ids: BTreeSet::new(),
            ledger_input_ids: BTreeSet::new(),
            economic_input_ids: BTreeSet::new(),
            system_epoch_ids: BTreeSet::new(),
            economic_pending_height: None,
            economic_pending_input: None,
            finalized_height: None,
        };
        state.verify_components_unverified()?;
        Ok(state)
    }

    /// Explicit migration from an *existing* Stage 20 spot snapshot and an
    /// independently supplied registry history. No old rollback frames are
    /// inherited; the new chain anchor becomes the migration tip.
    ///
    /// Identical replay txids between component histories are rejected.
    pub fn migrate_spot_components_unverified(
        network: TradeLayerMainnet,
        registry: Registry,
        spot: SpotExchange,
        tip_height: u64,
    ) -> Result<Self, JointError> {
        if spot.native_policy().is_some() {
            return Err(JointError::UnsupportedLegacyLiabilities);
        }
        if tip_height == 0
            || spot.processed_through() != Some(tip_height)
            || registry.last_height().is_some_and(|h| h > tip_height)
        {
            return Err(JointError::InconsistentComponents);
        }
        if !spot
            .ledger()
            .has_no_channel_or_settlement_liabilities_unverified()
        {
            return Err(JointError::UnsupportedLegacyLiabilities);
        }
        let mut global_input_ids = spot.spot_input_ids_unverified().clone();
        for id in registry.input_txids_unverified() {
            if !global_input_ids.insert(*id) {
                return Err(JointError::ReplayConflict);
            }
        }
        let state = Self {
            network,
            registry,
            spot,
            global_input_ids,
            ledger_input_ids: BTreeSet::new(),
            economic_input_ids: BTreeSet::new(),
            system_epoch_ids: BTreeSet::new(),
            economic_pending_height: None,
            economic_pending_input: None,
            finalized_height: Some(tip_height),
        };
        state.verify_components_unverified()?;
        Ok(state)
    }

    /// A read-only import from a previously validated TLUC protocol snapshot.
    /// Its original global transaction markers become ordinary/registry
    /// input buckets in TLJP, and the registry and ledger are moved into one
    /// SpotExchange. Existing pending channels or settlement journals reject
    /// this migration because this joint executor cannot advance them.
    pub fn migrate_unified_components_unverified(
        network: TradeLayerMainnet,
        old: &ProtocolState,
        tip_height: u64,
        permitted: BTreeSet<PropertyId>,
    ) -> Result<Self, JointError> {
        if tip_height == 0 || old.finalized_height() != Some(tip_height) {
            return Err(JointError::InconsistentComponents);
        }
        if !old
            .ledger()
            .has_no_channel_or_settlement_liabilities_unverified()
        {
            return Err(JointError::UnsupportedLegacyLiabilities);
        }
        let mut spot = SpotExchange::from_ledger_unverified(old.ledger().clone(), permitted)?;
        spot.process_through_unverified(tip_height)?;
        let result = Self {
            network,
            registry: old.registry().clone(),
            spot,
            global_input_ids: old.input_txids_unverified().clone(),
            ledger_input_ids: old.ledger().input_txids_unverified().clone(),
            economic_input_ids: BTreeSet::new(),
            system_epoch_ids: BTreeSet::new(),
            economic_pending_height: None,
            economic_pending_input: None,
            finalized_height: Some(tip_height),
        };
        result.verify_components_unverified()?;
        Ok(result)
    }

    pub const fn network(&self) -> TradeLayerMainnet {
        self.network
    }
    pub fn chain_id(&self) -> ChainId {
        self.network.chain_id()
    }
    pub fn registry(&self) -> &Registry {
        &self.registry
    }
    pub fn ledger(&self) -> &Ledger {
        self.spot.ledger()
    }
    pub fn spot(&self) -> &SpotExchange {
        &self.spot
    }
    pub fn processed_count(&self) -> usize {
        self.global_input_ids.len()
    }
    pub fn finalized_height(&self) -> Option<u64> {
        self.finalized_height
    }

    fn check_activated(&self, ty: u8, height: u64) -> Result<(), JointError> {
        let record = self
            .registry
            .activation(ty)
            .ok_or(JointError::NoActivation(ty))?;
        if height <= record.height {
            return Err(JointError::ActivatedInSameBlock(ty));
        }
        Ok(())
    }

    /// Called only on a staged JointChainState. All input ids share one replay
    /// namespace even when the component stores additional internal transfer
    /// fingerprints for escrow bookkeeping.
    pub(crate) fn apply_one_unverified(
        &mut self,
        height: u64,
        transaction: UnverifiedJointTx,
    ) -> Result<(), JointError> {
        self.reject_economic_activity_unverified()?;
        self.apply_inner_unverified(height, transaction)
    }

    fn check_new_input_unverified(&self, height: u64, txid: TxId) -> Result<(), JointError> {
        if height == 0 {
            return Err(JointError::InvalidHeight);
        }
        if self.finalized_height.is_some_and(|last| height <= last) {
            return Err(JointError::FinalizedHeight);
        }
        if self.global_input_ids.contains(&txid)
            || self.system_epoch_ids.contains(&txid)
            || self.spot.ledger().is_processed(txid)
            || self.registry.is_processed(txid)
            || self.spot.spot_input_ids_unverified().contains(&txid)
        {
            return Err(JointError::Replay(txid));
        }
        if self
            .global_input_ids
            .len()
            .saturating_add(self.system_epoch_ids.len())
            >= MAX_JOINT_REPLAY_MARKERS
        {
            return Err(JointError::ReplayLimit);
        }
        Ok(())
    }

    fn apply_inner_unverified(
        &mut self,
        height: u64,
        transaction: UnverifiedJointTx,
    ) -> Result<(), JointError> {
        let txid = transaction.txid;
        self.check_new_input_unverified(height, txid)?;
        let actor = transaction.actor;
        match transaction.operation {
            JointOperation::Registry(action) => {
                self.registry.apply(RegistryTx {
                    txid,
                    actor,
                    height,
                    action,
                })?;
            }
            JointOperation::Issue {
                id,
                kind,
                initial_atoms,
            } => {
                self.check_activated(1, height)?;
                self.spot.apply_joint_ledger_operation_unverified(
                    txid,
                    Operation::CreateProperty {
                        id,
                        issuer: actor,
                        kind,
                        initial_atoms,
                    },
                )?;
                self.ledger_input_ids.insert(txid);
            }
            JointOperation::Send {
                id,
                recipient,
                amount_atoms,
            } => {
                self.check_activated(2, height)?;
                if self
                    .ledger()
                    .native_policy()
                    .is_some_and(|p| p.is_coupon(id))
                {
                    self.spot.send_native_coupon_unverified(
                        txid,
                        crate::native_entitlement::NativeEventContext {
                            network: self.network,
                            height,
                        },
                        id,
                        actor,
                        recipient,
                        amount_atoms,
                    )?;
                } else {
                    self.spot.apply_joint_ledger_operation_unverified(
                        txid,
                        Operation::Transfer {
                            id,
                            from: actor,
                            to: recipient,
                            amount_atoms,
                        },
                    )?;
                }
                self.ledger_input_ids.insert(txid);
            }
            JointOperation::Grant {
                id,
                recipient,
                amount_atoms,
            } => {
                self.check_activated(11, height)?;
                self.spot.apply_joint_ledger_operation_unverified(
                    txid,
                    Operation::Mint {
                        id,
                        issuer: actor,
                        to: recipient,
                        amount_atoms,
                    },
                )?;
                self.ledger_input_ids.insert(txid);
            }
            JointOperation::Redeem { id, amount_atoms } => {
                self.check_activated(12, height)?;
                self.spot.apply_joint_ledger_operation_unverified(
                    txid,
                    Operation::Burn {
                        id,
                        issuer: actor,
                        amount_atoms,
                    },
                )?;
                self.ledger_input_ids.insert(txid);
            }
            JointOperation::SpotPlace(intent) => {
                self.check_activated(5, height)?;
                self.spot
                    .enqueue_type5_unverified(UnverifiedSpotPlacement {
                        txid,
                        actor,
                        height,
                        intent,
                    })?;
            }
            JointOperation::SpotCancel {
                offered,
                desired,
                is_contract,
                selector,
            } => {
                self.check_activated(6, height)?;
                self.spot
                    .cancel_type6_unverified(UnverifiedSpotCancellation {
                        txid,
                        actor,
                        height,
                        offered,
                        desired,
                        is_contract,
                        selector,
                    })?;
            }
            JointOperation::UtxoTradeType3 => return Err(JointError::UtxoAuthenticationRequired),
            JointOperation::EconomicSettlement { .. } => {
                return Err(JointError::SettlementAuthorizationRequired);
            }
            JointOperation::Unsupported { ty } => return Err(JointError::UnsupportedOperation(ty)),
        }
        self.global_input_ids.insert(txid);
        Ok(())
    }

    pub fn enable_zk_verify_v1(&mut self, fee: ZkFeePolicy) -> Result<(), JointError> {
        if self.finalized_height.is_some() || !self.global_input_ids.is_empty() {
            return Err(JointError::Registry(RegistryError::ZkVerifyDisabled));
        }
        self.registry.enable_zk_verify_v1(fee)?;
        Ok(())
    }

    /// Applies one type-36 transaction: activation gate, fee debit (kept on every later
    /// rejection), then registry verification. A rejected proof is an `Ok(Rejected)` outcome;
    /// `Err` means the transaction itself is invalid (not activated, replayed, fee unpaid) and the
    /// caller discards the whole staged block.
    pub(crate) fn apply_zk_unverified(
        &mut self,
        height: u64,
        tx: UnverifiedJointZkTx,
        ctx: &ZkBindingContext,
        budget: &mut ZkBlockBudget,
        verifier: &dyn ZkVerifier,
    ) -> Result<ZkOutcome, JointError> {
        self.reject_economic_activity_unverified()?;
        self.apply_zk_inner_unverified(height, tx, ctx, budget, verifier)
    }

    /// The same rules on the economic owner's staged block: the owner may already hold economic
    /// inputs, so the typed path's activity fence does not apply. `Err` leaves `self` in an
    /// unspecified state; the caller applies this to a clone and discards it on `Err`.
    pub(crate) fn apply_zk_for_economic_unverified(
        &mut self,
        height: u64,
        tx: UnverifiedJointZkTx,
        ctx: &ZkBindingContext,
        budget: &mut ZkBlockBudget,
        verifier: &dyn ZkVerifier,
    ) -> Result<ZkOutcome, JointError> {
        self.check_economic_pending_height(height)?;
        let outcome = self.apply_zk_inner_unverified(height, tx, ctx, budget, verifier)?;
        self.economic_pending_height = Some(height);
        Ok(outcome)
    }

    fn apply_zk_inner_unverified(
        &mut self,
        height: u64,
        tx: UnverifiedJointZkTx,
        ctx: &ZkBindingContext,
        budget: &mut ZkBlockBudget,
        verifier: &dyn ZkVerifier,
    ) -> Result<ZkOutcome, JointError> {
        self.check_new_input_unverified(height, tx.txid)?;
        self.registry.zk_gate(height)?;
        let fee = self
            .registry
            .zk_policy()
            .cloned()
            .ok_or(JointError::Registry(RegistryError::ZkVerifyDisabled))?;
        if fee.amount_atoms > 0 && tx.actor != fee.sink {
            let mut preimage = b"TradeLayer/ZkFee/v1/".to_vec();
            preimage.extend_from_slice(&tx.txid.as_bytes());
            let fee_txid = TxId::from_bytes(crate::hash256::sha256(&preimage));
            if self.global_input_ids.contains(&fee_txid) {
                return Err(JointError::Replay(fee_txid));
            }
            self.spot
                .apply_joint_ledger_operation_unverified(
                    fee_txid,
                    Operation::Transfer {
                        id: fee.property,
                        from: tx.actor.clone(),
                        to: fee.sink.clone(),
                        amount_atoms: fee.amount_atoms,
                    },
                )
                .map_err(JointError::ZkFee)?;
            self.ledger_input_ids.insert(fee_txid);
            self.global_input_ids.insert(fee_txid);
        }
        let outcome = self.registry.record_zk_verify(
            tx.txid,
            &tx.actor,
            height,
            &tx.payload,
            ctx,
            budget,
            verifier,
        )?;
        self.global_input_ids.insert(tx.txid);
        Ok(outcome)
    }

    /// Applies one `ZK_VAULT_CREATE` (type 39, Slot 0x01) transaction on the economic owner's
    /// staged block. Atomically locks `payload.amount` of `payload.property_id` from `actor` into
    /// `~zkv:<vault_id_hex>` and records the vault in `Registry`.
    pub(crate) fn apply_zk_slot01_vault_create_for_economic_unverified(
        &mut self,
        height: u64,
        txid: TxId,
        vout: u32,
        actor: AccountId,
        payload: &crate::zk_slot01::ZkVaultCreatePayload,
    ) -> Result<[u8; 32], JointError> {
        use crate::zk_slot01::{compute_vault_id, vault_escrow_account, ZkSlot01Vault, SLOT01_ID};
        self.check_economic_pending_height(height)?;
        self.check_new_input_unverified(height, txid)?;
        if self.registry.zk_policy().is_none() {
            return Err(JointError::Registry(RegistryError::ZkVerifyDisabled));
        }
        if payload.slot_id != SLOT01_ID {
            return Err(JointError::Registry(RegistryError::InvalidZkVaultSlot(
                payload.slot_id,
            )));
        }
        if payload.amount == 0 {
            return Err(JointError::Registry(RegistryError::InvalidField(
                "zk slot01 amount",
            )));
        }
        if actor.as_str().starts_with('~') {
            return Err(JointError::Spot(SpotError::ReservedAccount));
        }
        let property_id = PropertyId::try_from(payload.property_id)
            .map_err(|_| JointError::Registry(RegistryError::InvalidField("zk slot01 property")))?;
        let vault_id = compute_vault_id(txid, vout, &actor, property_id);
        let vault_account = vault_escrow_account(&vault_id).map_err(SpotError::Ledger)?;

        let mut preimage = b"TradeLayer/ZkVaultLock/v1/".to_vec();
        preimage.extend_from_slice(&txid.as_bytes());
        let lock_txid = TxId::from_bytes(crate::hash256::sha256(&preimage));
        if lock_txid == txid || self.global_input_ids.contains(&lock_txid) {
            return Err(JointError::Replay(lock_txid));
        }
        if self
            .global_input_ids
            .len()
            .saturating_add(self.system_epoch_ids.len())
            .saturating_add(2)
            > MAX_JOINT_REPLAY_MARKERS
        {
            return Err(JointError::ReplayLimit);
        }

        let mut staged = self.clone();
        staged.spot.apply_zk_vault_transfer_unverified(
            lock_txid,
            property_id,
            actor.clone(),
            vault_account,
            u128::from(payload.amount),
        )?;
        staged.registry.record_zk_slot01_vault_create(
            txid,
            height,
            ZkSlot01Vault {
                seq_id: 0,
                vault_id,
                creator: actor,
                property_id,
                balance: payload.amount,
                nonce: 0,
                slot_id: payload.slot_id,
                vk_hash: payload.vk_hash,
                created_height: height,
                last_settle_height: None,
            },
        )?;
        staged.ledger_input_ids.insert(lock_txid);
        staged.global_input_ids.insert(lock_txid);
        staged.global_input_ids.insert(txid);
        staged.economic_pending_height = Some(height);
        *self = staged;
        Ok(vault_id)
    }

    /// Applies one `ZK_SETTLE` (type 40, Slot 0x01) transaction on the economic owner's staged
    /// block. Validates vault existence, slot 0x01, monotonic `nonce == vault.nonce + 1`, sidecar
    /// proof hash, canonical payout commitment, and `verifier.verify_slot01`. Any failure leaves
    /// `self` completely untouched (deterministic no-op).
    pub(crate) fn apply_zk_slot01_settle_for_economic_unverified(
        &mut self,
        height: u64,
        txid: TxId,
        payload: &crate::zk_slot01::ZkSettlePayload,
        verifier: &dyn ZkVerifier,
    ) -> Result<
        Result<Vec<crate::zk_slot01::Slot01Payout>, crate::zk_slot01::Slot01Reject>,
        JointError,
    > {
        use crate::zk_slot01::{
            canonical_sort_payouts, checked_payout_total, compute_payout_commitment,
            encode_settled_reason, vault_escrow_account, Slot01Reject, Slot01VerifyRequest,
            SLOT01_ID,
        };
        self.check_economic_pending_height(height)?;
        self.check_new_input_unverified(height, txid)?;
        if self.registry.zk_policy().is_none() {
            return Err(JointError::Registry(RegistryError::ZkVerifyDisabled));
        }
        let vault = self
            .registry
            .resolve_zk_slot01_vault(&payload.vault_id)
            .ok_or(JointError::Registry(RegistryError::UnknownZkVault))?
            .clone();
        if vault.slot_id != SLOT01_ID {
            return Err(JointError::Registry(RegistryError::InvalidZkVaultSlot(
                vault.slot_id,
            )));
        }
        let expected_nonce = vault
            .nonce
            .checked_add(1)
            .ok_or(JointError::Registry(RegistryError::IdExhausted))?;
        if payload.nonce != expected_nonce {
            return Err(JointError::Registry(RegistryError::InvalidZkVaultNonce {
                expected: expected_nonce,
                got: payload.nonce,
            }));
        }
        if vault.balance == 0 {
            return Err(JointError::Registry(
                RegistryError::InsufficientZkVaultBalance,
            ));
        }

        let request = Slot01VerifyRequest {
            vault_id: vault.vault_id,
            property_id: vault.property_id,
            vault_balance: vault.balance,
            nonce: payload.nonce,
            vk_hash: vault.vk_hash,
            proof_hash: payload.proof_hash,
            payout_commitment: payload.payout_commitment,
        };
        let mut payouts = match verifier.verify_slot01(&request) {
            Ok(payouts) => payouts,
            Err(reject) => return Ok(Err(reject)),
        };

        // Defense-in-depth consensus re-check of verifier-returned payouts.
        canonical_sort_payouts(&mut payouts);
        let total = match checked_payout_total(&payouts, vault.property_id, vault.balance) {
            Ok(total) => total,
            Err(reject) => return Ok(Err(reject)),
        };
        match compute_payout_commitment(&payouts) {
            Ok(computed) if computed == payload.payout_commitment => {}
            Ok(_) => return Ok(Err(Slot01Reject::PayoutCommitmentMismatch)),
            Err(reject) => return Ok(Err(reject)),
        }
        if let Err(reject) = encode_settled_reason(&payouts) {
            return Ok(Err(reject));
        }

        if self
            .global_input_ids
            .len()
            .saturating_add(self.system_epoch_ids.len())
            .saturating_add(payouts.len())
            .saturating_add(1)
            > MAX_JOINT_REPLAY_MARKERS
        {
            return Err(JointError::ReplayLimit);
        }

        let vault_account = vault_escrow_account(&vault.vault_id).map_err(SpotError::Ledger)?;
        let mut staged = self.clone();
        for (idx, payout) in payouts.iter().enumerate() {
            let leg_idx = u32::try_from(idx).map_err(|_| JointError::ReplayLimit)?;
            let mut preimage = b"TradeLayer/ZkSettleLeg/v1/".to_vec();
            preimage.extend_from_slice(&txid.as_bytes());
            preimage.extend_from_slice(&leg_idx.to_be_bytes());
            let leg_txid = TxId::from_bytes(crate::hash256::sha256(&preimage));
            if leg_txid == txid || staged.global_input_ids.contains(&leg_txid) {
                return Err(JointError::Replay(leg_txid));
            }
            staged.spot.apply_zk_vault_transfer_unverified(
                leg_txid,
                vault.property_id,
                vault_account.clone(),
                payout.address.clone(),
                u128::from(payout.amount),
            )?;
            staged.ledger_input_ids.insert(leg_txid);
            staged.global_input_ids.insert(leg_txid);
        }
        staged.registry.record_zk_slot01_vault_settle(
            txid,
            height,
            vault.vault_id,
            payload.nonce,
            total,
        )?;
        staged.global_input_ids.insert(txid);
        staged.economic_pending_height = Some(height);
        *self = staged;
        Ok(Ok(payouts))
    }

    /// Applies one `SERVE_ESCROW_CREATE` (type 41, Slot 0x02) transaction on the economic owner's
    /// staged block. Locks `payload.amount` of `payload.property_id` from `actor` into synthetic
    /// escrow `~zke:<escrow_id_hex>`, assigns collision-free `escrow_seq_id`, and binds `policy_hash`.
    pub(crate) fn apply_zk_slot02_escrow_create_for_economic_unverified(
        &mut self,
        height: u64,
        txid: TxId,
        vout: u32,
        actor: AccountId,
        payload: &crate::zk_slot02::ServeEscrowCreatePayload,
    ) -> Result<[u8; 32], JointError> {
        use crate::zk_slot02::{
            derive_escrow_id, escrow_account, is_metered_serve_slot, ZkSlot02Escrow,
        };
        self.check_economic_pending_height(height)?;
        self.check_new_input_unverified(height, txid)?;
        if self.registry.zk_policy().is_none() {
            return Err(JointError::Registry(RegistryError::ZkVerifyDisabled));
        }
        if !is_metered_serve_slot(payload.slot_id) {
            return Err(JointError::Registry(RegistryError::InvalidZkEscrowSlot(
                payload.slot_id,
            )));
        }
        if payload.amount == 0 {
            return Err(JointError::Registry(RegistryError::InvalidField(
                "zk slot02 amount",
            )));
        }
        if actor.as_str().starts_with('~') {
            return Err(JointError::Spot(SpotError::ReservedAccount));
        }
        let escrow_id = derive_escrow_id(txid, vout, &actor, payload.property_id);
        let escrow_acc = escrow_account(&escrow_id).map_err(SpotError::Ledger)?;

        let mut preimage = b"TradeLayer/ZkSlot02EscrowLock/v1/".to_vec();
        preimage.extend_from_slice(&txid.as_bytes());
        let lock_txid = TxId::from_bytes(crate::hash256::sha256(&preimage));
        if lock_txid == txid || self.global_input_ids.contains(&lock_txid) {
            return Err(JointError::Replay(lock_txid));
        }
        if self
            .global_input_ids
            .len()
            .saturating_add(self.system_epoch_ids.len())
            .saturating_add(2)
            > MAX_JOINT_REPLAY_MARKERS
        {
            return Err(JointError::ReplayLimit);
        }

        let mut staged = self.clone();
        staged.spot.apply_zk_slot02_escrow_transfer_unverified(
            lock_txid,
            payload.property_id,
            actor.clone(),
            escrow_acc,
            u128::from(payload.amount),
        )?;
        staged.registry.record_zk_slot02_escrow_create(
            txid,
            height,
            ZkSlot02Escrow {
                seq_id: 0,
                escrow_id,
                creator: actor,
                property_id: payload.property_id,
                balance: payload.amount,
                nonce: 0,
                slot_id: payload.slot_id,
                policy_hash: payload.policy_hash,
                total_tokens_served: 0,
                spent_request_hashes: BTreeSet::new(),
                created_height: height,
                last_settle_height: None,
            },
        )?;
        staged.ledger_input_ids.insert(lock_txid);
        staged.global_input_ids.insert(lock_txid);
        staged.global_input_ids.insert(txid);
        staged.economic_pending_height = Some(height);
        *self = staged;
        Ok(escrow_id)
    }

    /// Applies one `SERVE_SETTLE` (type 42, Slot 0x02) transaction on the economic owner's staged
    /// block. Validates escrow existence, slot 0x02, monotonic `nonce == escrow.nonce + 1`,
    /// sidecar policy + bundle digests, Merkle prompt authorization, anti-double-billing, and
    /// `verifier.verify_slot02`. Any failure leaves `self` completely untouched (deterministic no-op).
    pub(crate) fn apply_zk_slot02_settle_for_economic_unverified(
        &mut self,
        height: u64,
        txid: TxId,
        payload: &crate::zk_slot02::ServeSettlePayload,
        verifier: &dyn ZkVerifier,
    ) -> Result<
        Result<crate::zk_slot02::Slot02Settlement, crate::zk_slot02::Slot02Reject>,
        JointError,
    > {
        use crate::zk_slot02::{
            encode_slot02_settled_reason, escrow_account, is_metered_serve_slot, Slot02Reject,
            Slot02VerifyRequest, SLOT02_ID, SLOT03_ID,
        };
        self.check_economic_pending_height(height)?;
        self.check_new_input_unverified(height, txid)?;
        if self.registry.zk_policy().is_none() {
            return Err(JointError::Registry(RegistryError::ZkVerifyDisabled));
        }
        let escrow = self
            .registry
            .resolve_zk_slot02_escrow(&payload.escrow_id)
            .ok_or(JointError::Registry(RegistryError::UnknownZkEscrow))?
            .clone();
        if !is_metered_serve_slot(escrow.slot_id) {
            return Err(JointError::Registry(RegistryError::InvalidZkEscrowSlot(
                escrow.slot_id,
            )));
        }
        let expected_nonce = escrow
            .nonce
            .checked_add(1)
            .ok_or(JointError::Registry(RegistryError::IdExhausted))?;
        if payload.nonce != expected_nonce {
            return Err(JointError::Registry(RegistryError::InvalidZkEscrowNonce {
                expected: expected_nonce,
                got: payload.nonce,
            }));
        }
        if escrow.balance == 0 {
            return Err(JointError::Registry(
                RegistryError::InsufficientZkEscrowBalance,
            ));
        }

        let request = Slot02VerifyRequest {
            escrow_seq_id: escrow.seq_id,
            escrow_id: escrow.escrow_id,
            property_id: escrow.property_id,
            escrow_balance: escrow.balance,
            nonce: payload.nonce,
            policy_hash: escrow.policy_hash,
            bundle_hash: payload.bundle_hash,
            spent_request_hashes: escrow.spent_request_hashes.clone(),
        };
        let verify_result = match escrow.slot_id {
            SLOT02_ID => verifier.verify_slot02(&request),
            SLOT03_ID => verifier.verify_slot03(&request),
            other => {
                return Err(JointError::Registry(RegistryError::InvalidZkEscrowSlot(
                    other,
                )))
            }
        };
        let settlement = match verify_result {
            Ok(s) => s,
            Err(reject) => return Ok(Err(reject)),
        };

        // Defense-in-depth consensus re-checks of verifier-returned payouts & request digests.
        if settlement.verified_reply_tokens == 0
            || settlement.total_payout == 0
            || settlement.payouts.is_empty()
            || settlement.request_digests.is_empty()
        {
            return Ok(Err(Slot02Reject::ZeroVerifiedTokens));
        }
        if settlement.total_payout > escrow.balance {
            return Ok(Err(Slot02Reject::InsufficientEscrowBalance));
        }
        let mut payout_sum = 0u64;
        for leg in &settlement.payouts {
            if leg.amount == 0 || leg.address.as_str().starts_with('~') {
                return Ok(Err(Slot02Reject::InvalidPayoutAddress));
            }
            let Some(next) = payout_sum.checked_add(leg.amount) else {
                return Ok(Err(Slot02Reject::PayoutOverflow));
            };
            payout_sum = next;
        }
        if payout_sum != settlement.total_payout {
            return Ok(Err(Slot02Reject::PayoutOverflow));
        }
        let mut seen_req = BTreeSet::new();
        for &d in &settlement.request_digests {
            if escrow.spent_request_hashes.contains(&d) {
                return Ok(Err(Slot02Reject::RequestAlreadySpent));
            }
            if !seen_req.insert(d) {
                return Ok(Err(Slot02Reject::DuplicateRequestInBatch));
            }
        }
        if let Err(reject) = encode_slot02_settled_reason(&settlement) {
            return Ok(Err(reject));
        }

        if self
            .global_input_ids
            .len()
            .saturating_add(self.system_epoch_ids.len())
            .saturating_add(settlement.payouts.len())
            .saturating_add(1)
            > MAX_JOINT_REPLAY_MARKERS
        {
            return Err(JointError::ReplayLimit);
        }

        let escrow_acc = escrow_account(&escrow.escrow_id).map_err(SpotError::Ledger)?;
        let mut staged = self.clone();
        for (idx, leg) in settlement.payouts.iter().enumerate() {
            let leg_idx = u32::try_from(idx).map_err(|_| JointError::ReplayLimit)?;
            let mut preimage = b"TradeLayer/ZkSlot02SettleLeg/v1/".to_vec();
            preimage.extend_from_slice(&txid.as_bytes());
            preimage.extend_from_slice(&leg_idx.to_be_bytes());
            let leg_txid = TxId::from_bytes(crate::hash256::sha256(&preimage));
            if leg_txid == txid || staged.global_input_ids.contains(&leg_txid) {
                return Err(JointError::Replay(leg_txid));
            }
            staged.spot.apply_zk_slot02_escrow_transfer_unverified(
                leg_txid,
                escrow.property_id,
                escrow_acc.clone(),
                leg.address.clone(),
                u128::from(leg.amount),
            )?;
            staged.ledger_input_ids.insert(leg_txid);
            staged.global_input_ids.insert(leg_txid);
        }
        staged.registry.record_zk_slot02_escrow_settle(
            txid,
            height,
            escrow.escrow_id,
            payload.nonce,
            &settlement,
        )?;
        staged.global_input_ids.insert(txid);
        staged.economic_pending_height = Some(height);
        *self = staged;
        Ok(Ok(settlement))
    }

    /// Applies one `BTC_PAY_CREATE` (type 43, Slot 0x04) transaction on the economic owner's
    /// staged block. Seller locks BOTH `sale_amount` (`sale_property_id`) AND `bond_amount`
    /// (`bond_property_id`) into synthetic custody `~zkb:<order_id_hex>`.
    pub(crate) fn apply_zk_slot04_create_for_economic_unverified(
        &mut self,
        height: u64,
        txid: TxId,
        vout: u32,
        actor: AccountId,
        payload: &crate::zk_slot04::BtcPayCreatePayload,
    ) -> Result<[u8; 32], JointError> {
        use crate::zk_slot04::{
            btc_order_account, derive_btc_order_id, BtcOrderStatus, ZkSlot04BtcOrder, SLOT04_ID,
        };
        self.check_economic_pending_height(height)?;
        self.check_new_input_unverified(height, txid)?;
        if self.registry.zk_policy().is_none() {
            return Err(JointError::Registry(RegistryError::ZkVerifyDisabled));
        }
        if payload.slot_id != SLOT04_ID {
            return Err(JointError::Registry(RegistryError::InvalidZkBtcOrderSlot(
                payload.slot_id,
            )));
        }
        if payload.sale_amount == 0 || payload.bond_amount == 0 || payload.expiry_height <= height {
            return Err(JointError::Registry(RegistryError::InvalidField(
                "zk slot04 create",
            )));
        }
        if actor.as_str().starts_with('~') {
            return Err(JointError::Spot(SpotError::ReservedAccount));
        }
        let order_id = derive_btc_order_id(
            txid,
            vout,
            &actor,
            payload.sale_property_id,
            payload.bond_property_id,
        );
        let order_acc = btc_order_account(&order_id).map_err(SpotError::Ledger)?;

        let mut pre_sale = b"TradeLayer/ZkSlot04LockSale/v1/".to_vec();
        pre_sale.extend_from_slice(&txid.as_bytes());
        let lock_sale_txid = TxId::from_bytes(crate::hash256::sha256(&pre_sale));

        let mut pre_bond = b"TradeLayer/ZkSlot04LockBond/v1/".to_vec();
        pre_bond.extend_from_slice(&txid.as_bytes());
        let lock_bond_txid = TxId::from_bytes(crate::hash256::sha256(&pre_bond));

        if lock_sale_txid == txid
            || lock_bond_txid == txid
            || lock_sale_txid == lock_bond_txid
            || self.global_input_ids.contains(&lock_sale_txid)
            || self.global_input_ids.contains(&lock_bond_txid)
        {
            return Err(JointError::Replay(lock_sale_txid));
        }
        if self
            .global_input_ids
            .len()
            .saturating_add(self.system_epoch_ids.len())
            .saturating_add(3)
            > MAX_JOINT_REPLAY_MARKERS
        {
            return Err(JointError::ReplayLimit);
        }

        let mut staged = self.clone();
        staged.spot.apply_zk_slot04_order_transfer_unverified(
            lock_sale_txid,
            payload.sale_property_id,
            actor.clone(),
            order_acc.clone(),
            u128::from(payload.sale_amount),
        )?;
        staged.spot.apply_zk_slot04_order_transfer_unverified(
            lock_bond_txid,
            payload.bond_property_id,
            actor.clone(),
            order_acc,
            u128::from(payload.bond_amount),
        )?;
        staged.registry.record_zk_slot04_order_create(
            txid,
            height,
            ZkSlot04BtcOrder {
                seq_id: 0,
                order_id,
                seller: actor,
                sale_property_id: payload.sale_property_id,
                sale_amount: payload.sale_amount,
                bond_property_id: payload.bond_property_id,
                bond_amount: payload.bond_amount,
                expiry_height: payload.expiry_height,
                slot_id: payload.slot_id,
                policy_hash: payload.policy_hash,
                status: BtcOrderStatus::Open,
                buyer: None,
                accepted_height: None,
                created_height: height,
                settled_height: None,
                payment_nullifier: None,
                bond_slashed_atoms: 0,
            },
        )?;
        staged.ledger_input_ids.insert(lock_sale_txid);
        staged.ledger_input_ids.insert(lock_bond_txid);
        staged.global_input_ids.insert(lock_sale_txid);
        staged.global_input_ids.insert(lock_bond_txid);
        staged.global_input_ids.insert(txid);
        staged.economic_pending_height = Some(height);
        *self = staged;
        Ok(order_id)
    }

    /// Applies one `BTC_PAY_ACCEPT` (type 44, Slot 0x04): Buyer locks an `Open` order (`Open ->
    /// Locked`), preventing Seller cancel before `expiry_height` while Buyer sends pure L1 BTC.
    pub(crate) fn apply_zk_slot04_accept_for_economic_unverified(
        &mut self,
        height: u64,
        txid: TxId,
        actor: AccountId,
        payload: &crate::zk_slot04::BtcPayAcceptPayload,
    ) -> Result<[u8; 32], JointError> {
        self.check_economic_pending_height(height)?;
        self.check_new_input_unverified(height, txid)?;
        if self.registry.zk_policy().is_none() {
            return Err(JointError::Registry(RegistryError::ZkVerifyDisabled));
        }
        let order = self
            .registry
            .resolve_zk_slot04_order(&payload.order_id)
            .ok_or(JointError::Registry(RegistryError::UnknownZkBtcOrder))?
            .clone();
        if self
            .global_input_ids
            .len()
            .saturating_add(self.system_epoch_ids.len())
            .saturating_add(1)
            > MAX_JOINT_REPLAY_MARKERS
        {
            return Err(JointError::ReplayLimit);
        }
        let mut staged = self.clone();
        staged
            .registry
            .record_zk_slot04_order_accept(txid, height, order.order_id, actor)?;
        staged.global_input_ids.insert(txid);
        staged.economic_pending_height = Some(height);
        *self = staged;
        Ok(order.order_id)
    }

    /// Applies one `BTC_PAY_COOP_RELEASE` (type 45, Slot 0x04): Seller happy-path release after
    /// observing Buyer's pure L1 BTC payment. Transfers `sale_amount -> buyer` and refunds **100%
    /// of `bond_amount` -> seller** with zero ZK proof overhead.
    pub(crate) fn apply_zk_slot04_coop_release_for_economic_unverified(
        &mut self,
        height: u64,
        txid: TxId,
        actor: AccountId,
        payload: &crate::zk_slot04::BtcPayCoopReleasePayload,
    ) -> Result<[u8; 32], JointError> {
        use crate::zk_slot04::{btc_order_account, BtcOrderStatus};
        self.check_economic_pending_height(height)?;
        self.check_new_input_unverified(height, txid)?;
        if self.registry.zk_policy().is_none() {
            return Err(JointError::Registry(RegistryError::ZkVerifyDisabled));
        }
        let order = self
            .registry
            .resolve_zk_slot04_order(&payload.order_id)
            .ok_or(JointError::Registry(RegistryError::UnknownZkBtcOrder))?
            .clone();
        if actor != order.seller {
            return Err(JointError::Registry(RegistryError::Unauthorized));
        }
        if order.status != BtcOrderStatus::Locked {
            return Err(JointError::Registry(RegistryError::InvalidZkBtcOrderState));
        }
        let buyer = order
            .buyer
            .clone()
            .ok_or(JointError::Registry(RegistryError::InvalidZkBtcOrderState))?;
        let order_acc = btc_order_account(&order.order_id).map_err(SpotError::Ledger)?;

        let mut pre_sale = b"TradeLayer/ZkSlot04CoopSale/v1/".to_vec();
        pre_sale.extend_from_slice(&txid.as_bytes());
        let sale_txid = TxId::from_bytes(crate::hash256::sha256(&pre_sale));

        let mut pre_bond = b"TradeLayer/ZkSlot04CoopBond/v1/".to_vec();
        pre_bond.extend_from_slice(&txid.as_bytes());
        let bond_txid = TxId::from_bytes(crate::hash256::sha256(&pre_bond));

        if sale_txid == txid
            || bond_txid == txid
            || sale_txid == bond_txid
            || self.global_input_ids.contains(&sale_txid)
            || self.global_input_ids.contains(&bond_txid)
        {
            return Err(JointError::Replay(sale_txid));
        }
        if self
            .global_input_ids
            .len()
            .saturating_add(self.system_epoch_ids.len())
            .saturating_add(3)
            > MAX_JOINT_REPLAY_MARKERS
        {
            return Err(JointError::ReplayLimit);
        }

        let mut staged = self.clone();
        staged.spot.apply_zk_slot04_order_transfer_unverified(
            sale_txid,
            order.sale_property_id,
            order_acc.clone(),
            buyer,
            u128::from(order.sale_amount),
        )?;
        staged.spot.apply_zk_slot04_order_transfer_unverified(
            bond_txid,
            order.bond_property_id,
            order_acc,
            order.seller.clone(),
            u128::from(order.bond_amount),
        )?;
        staged
            .registry
            .record_zk_slot04_coop_release(txid, height, order.order_id, &actor)?;
        staged.ledger_input_ids.insert(sale_txid);
        staged.ledger_input_ids.insert(bond_txid);
        staged.global_input_ids.insert(sale_txid);
        staged.global_input_ids.insert(bond_txid);
        staged.global_input_ids.insert(txid);
        staged.economic_pending_height = Some(height);
        *self = staged;
        Ok(order.order_id)
    }

    /// Applies one `BTC_PAY_ZK_CLEAR` (type 46, Slot 0x04): permissionless unilateral pure-BTC ZK
    /// proof clear (Buyer or any unprivileged Relayer). Any verifier rejection returns `Ok(Err(_))`
    /// leaving `self` completely untouched (deterministic zero-mutation no-op).
    pub(crate) fn apply_zk_slot04_zk_clear_for_economic_unverified(
        &mut self,
        height: u64,
        txid: TxId,
        payload: &crate::zk_slot04::BtcPayZkClearPayload,
        verifier: &dyn ZkVerifier,
    ) -> Result<
        Result<crate::zk_slot04::Slot04ClearSettlement, crate::zk_slot04::Slot04Reject>,
        JointError,
    > {
        use crate::zk_slot04::{
            btc_order_account, encode_slot04_cleared_reason, Slot04Reject, Slot04VerifyRequest,
            SLOT04_ID,
        };
        self.check_economic_pending_height(height)?;
        self.check_new_input_unverified(height, txid)?;
        if self.registry.zk_policy().is_none() {
            return Err(JointError::Registry(RegistryError::ZkVerifyDisabled));
        }
        let order = self
            .registry
            .resolve_zk_slot04_order(&payload.order_id)
            .ok_or(JointError::Registry(RegistryError::UnknownZkBtcOrder))?
            .clone();
        if order.slot_id != SLOT04_ID {
            return Err(JointError::Registry(RegistryError::InvalidZkBtcOrderSlot(
                order.slot_id,
            )));
        }
        if !order.status.is_funded() {
            return Err(JointError::Registry(RegistryError::InvalidZkBtcOrderState));
        }
        if height > order.expiry_height {
            return Ok(Err(Slot04Reject::OrderExpired));
        }
        if self
            .registry
            .zk_slot04_nullifier_consumed(&payload.payment_nullifier)
        {
            return Ok(Err(Slot04Reject::NullifierAlreadyConsumed));
        }

        let request = Slot04VerifyRequest {
            order_seq_id: order.seq_id,
            order_id: order.order_id,
            seller: order.seller.clone(),
            locked_buyer: order.buyer.clone(),
            sale_property_id: order.sale_property_id,
            sale_amount: order.sale_amount,
            bond_property_id: order.bond_property_id,
            bond_amount: order.bond_amount,
            created_height: order.created_height,
            accepted_height: order.accepted_height,
            expiry_height: order.expiry_height,
            current_height: height,
            policy_hash: order.policy_hash,
            payment_nullifier: payload.payment_nullifier,
            bundle_hash: payload.bundle_hash,
            consumed_nullifiers: self.registry.zk_slot04_consumed_nullifiers().clone(),
        };
        let settlement = match verifier.verify_slot04(&request) {
            Ok(s) => s,
            Err(reject) => return Ok(Err(reject)),
        };

        // Defense-in-depth consensus re-checks of verifier-returned settlement.
        if settlement.sale_amount != order.sale_amount
            || settlement
                .bond_to_buyer
                .checked_add(settlement.bond_to_seller)
                != Some(order.bond_amount)
        {
            return Ok(Err(Slot04Reject::VerifierOutputMismatch));
        }
        if settlement.payment_nullifier != payload.payment_nullifier {
            return Ok(Err(Slot04Reject::NullifierMismatch));
        }
        if settlement.buyer.as_str().starts_with('~') || settlement.buyer == order.seller {
            return Ok(Err(Slot04Reject::InvalidBuyerAddress));
        }
        if let Some(locked) = &order.buyer {
            if &settlement.buyer != locked {
                return Ok(Err(Slot04Reject::InvalidBuyerAddress));
            }
        }
        if settlement.block_height < order.created_height || settlement.block_height > height {
            return Ok(Err(Slot04Reject::PaymentBeforeOrderCreation));
        }
        if let Err(reject) = encode_slot04_cleared_reason(&settlement) {
            return Ok(Err(reject));
        }

        let leg_count = 1usize
            + usize::from(settlement.bond_to_buyer > 0)
            + usize::from(settlement.bond_to_seller > 0);
        if self
            .global_input_ids
            .len()
            .saturating_add(self.system_epoch_ids.len())
            .saturating_add(leg_count)
            .saturating_add(1)
            > MAX_JOINT_REPLAY_MARKERS
        {
            return Err(JointError::ReplayLimit);
        }

        let order_acc = btc_order_account(&order.order_id).map_err(SpotError::Ledger)?;
        let mut staged = self.clone();

        let mut pre_sale = b"TradeLayer/ZkSlot04ZkSale/v1/".to_vec();
        pre_sale.extend_from_slice(&txid.as_bytes());
        let sale_txid = TxId::from_bytes(crate::hash256::sha256(&pre_sale));
        if sale_txid == txid || staged.global_input_ids.contains(&sale_txid) {
            return Err(JointError::Replay(sale_txid));
        }
        staged.spot.apply_zk_slot04_order_transfer_unverified(
            sale_txid,
            order.sale_property_id,
            order_acc.clone(),
            settlement.buyer.clone(),
            u128::from(settlement.sale_amount),
        )?;
        staged.ledger_input_ids.insert(sale_txid);
        staged.global_input_ids.insert(sale_txid);

        if settlement.bond_to_buyer > 0 {
            let mut pre_bb = b"TradeLayer/ZkSlot04ZkBondBuyer/v1/".to_vec();
            pre_bb.extend_from_slice(&txid.as_bytes());
            let bb_txid = TxId::from_bytes(crate::hash256::sha256(&pre_bb));
            if bb_txid == txid || staged.global_input_ids.contains(&bb_txid) {
                return Err(JointError::Replay(bb_txid));
            }
            staged.spot.apply_zk_slot04_order_transfer_unverified(
                bb_txid,
                order.bond_property_id,
                order_acc.clone(),
                settlement.buyer.clone(),
                u128::from(settlement.bond_to_buyer),
            )?;
            staged.ledger_input_ids.insert(bb_txid);
            staged.global_input_ids.insert(bb_txid);
        }

        if settlement.bond_to_seller > 0 {
            let mut pre_bs = b"TradeLayer/ZkSlot04ZkBondSeller/v1/".to_vec();
            pre_bs.extend_from_slice(&txid.as_bytes());
            let bs_txid = TxId::from_bytes(crate::hash256::sha256(&pre_bs));
            if bs_txid == txid || staged.global_input_ids.contains(&bs_txid) {
                return Err(JointError::Replay(bs_txid));
            }
            staged.spot.apply_zk_slot04_order_transfer_unverified(
                bs_txid,
                order.bond_property_id,
                order_acc,
                order.seller.clone(),
                u128::from(settlement.bond_to_seller),
            )?;
            staged.ledger_input_ids.insert(bs_txid);
            staged.global_input_ids.insert(bs_txid);
        }

        staged
            .registry
            .record_zk_slot04_zk_clear(txid, height, order.order_id, &settlement)?;
        staged.global_input_ids.insert(txid);
        staged.economic_pending_height = Some(height);
        *self = staged;
        Ok(Ok(settlement))
    }

    /// Applies one `BTC_PAY_CANCEL_OR_EXPIRE` (type 47, Slot 0x04): Seller reclaims `sale_amount +
    /// bond_amount` ONLY if `Open` (`Canceled`) OR if `Locked && height > expiry_height`
    /// (`Expired`). Rejects any Seller attempt to cancel a `Locked` order before expiry!
    pub(crate) fn apply_zk_slot04_cancel_or_expire_for_economic_unverified(
        &mut self,
        height: u64,
        txid: TxId,
        actor: AccountId,
        payload: &crate::zk_slot04::BtcPayCancelOrExpirePayload,
    ) -> Result<([u8; 32], bool), JointError> {
        use crate::zk_slot04::{btc_order_account, BtcOrderStatus};
        self.check_economic_pending_height(height)?;
        self.check_new_input_unverified(height, txid)?;
        if self.registry.zk_policy().is_none() {
            return Err(JointError::Registry(RegistryError::ZkVerifyDisabled));
        }
        let order = self
            .registry
            .resolve_zk_slot04_order(&payload.order_id)
            .ok_or(JointError::Registry(RegistryError::UnknownZkBtcOrder))?
            .clone();
        if actor != order.seller {
            return Err(JointError::Registry(RegistryError::Unauthorized));
        }
        match order.status {
            BtcOrderStatus::Open => {}
            BtcOrderStatus::Locked => {
                if height <= order.expiry_height {
                    return Err(JointError::Registry(RegistryError::ZkBtcOrderNotExpired));
                }
            }
            _ => return Err(JointError::Registry(RegistryError::InvalidZkBtcOrderState)),
        }
        let order_acc = btc_order_account(&order.order_id).map_err(SpotError::Ledger)?;

        let mut pre_sale = b"TradeLayer/ZkSlot04RefundSale/v1/".to_vec();
        pre_sale.extend_from_slice(&txid.as_bytes());
        let sale_txid = TxId::from_bytes(crate::hash256::sha256(&pre_sale));

        let mut pre_bond = b"TradeLayer/ZkSlot04RefundBond/v1/".to_vec();
        pre_bond.extend_from_slice(&txid.as_bytes());
        let bond_txid = TxId::from_bytes(crate::hash256::sha256(&pre_bond));

        if sale_txid == txid
            || bond_txid == txid
            || sale_txid == bond_txid
            || self.global_input_ids.contains(&sale_txid)
            || self.global_input_ids.contains(&bond_txid)
        {
            return Err(JointError::Replay(sale_txid));
        }
        if self
            .global_input_ids
            .len()
            .saturating_add(self.system_epoch_ids.len())
            .saturating_add(3)
            > MAX_JOINT_REPLAY_MARKERS
        {
            return Err(JointError::ReplayLimit);
        }

        let mut staged = self.clone();
        staged.spot.apply_zk_slot04_order_transfer_unverified(
            sale_txid,
            order.sale_property_id,
            order_acc.clone(),
            order.seller.clone(),
            u128::from(order.sale_amount),
        )?;
        staged.spot.apply_zk_slot04_order_transfer_unverified(
            bond_txid,
            order.bond_property_id,
            order_acc,
            order.seller.clone(),
            u128::from(order.bond_amount),
        )?;
        let is_expired = staged.registry.record_zk_slot04_cancel_or_expire(
            txid,
            height,
            order.order_id,
            &actor,
        )?;
        staged.ledger_input_ids.insert(sale_txid);
        staged.ledger_input_ids.insert(bond_txid);
        staged.global_input_ids.insert(sale_txid);
        staged.global_input_ids.insert(bond_txid);
        staged.global_input_ids.insert(txid);
        staged.economic_pending_height = Some(height);
        *self = staged;
        Ok((order.order_id, is_expired))
    }

    /// Applies `RSI_CHALLENGE_CREATE` (`0x30`, Type 48, Slot 0x05): locks `bounty_amount` into `~zkr:<id>`.
    pub(crate) fn apply_zk_slot05_create_for_economic_unverified(
        &mut self,
        height: u64,
        txid: TxId,
        vout: u32,
        actor: AccountId,
        payload: &crate::zk_slot05::RsiChallengeCreatePayload,
    ) -> Result<[u8; 32], JointError> {
        use crate::zk_slot05::{
            derive_rsi_challenge_id, rsi_challenge_account, RsiChallengeStatus,
            ZkSlot05RsiChallenge, MAX_RSI_BENCHMARK_DIM, MIN_RSI_BENCHMARK_DIM, SLOT05_ID,
        };
        if height == 0 || self.finalized_height.is_some_and(|prior| height <= prior) {
            return Err(JointError::InvalidHeight);
        }
        if self.economic_pending_height.is_some_and(|p| p != height) {
            return Err(JointError::InvalidHeight);
        }
        if self.global_input_ids.contains(&txid) || self.ledger().is_processed(txid) {
            return Err(JointError::ReplayConflict);
        }
        if payload.slot_id != SLOT05_ID {
            return Err(JointError::Registry(
                RegistryError::InvalidZkRsiChallengeSlot(payload.slot_id),
            ));
        }
        if payload.bounty_amount == 0
            || payload.max_claims == 0
            || payload.expiry_height <= height
            || payload.benchmark_dim < MIN_RSI_BENCHMARK_DIM
            || payload.benchmark_dim > MAX_RSI_BENCHMARK_DIM
            || actor.as_str().starts_with('~')
        {
            return Err(JointError::Registry(RegistryError::InvalidField(
                "zk slot05 create",
            )));
        }
        let challenge_id = derive_rsi_challenge_id(
            txid,
            vout,
            &actor,
            payload.bounty_property_id,
            payload.bond_property_id,
        );
        let custody = rsi_challenge_account(&challenge_id)
            .map_err(|e| JointError::Spot(SpotError::Ledger(e)))?;

        let mut pre = b"TradeLayer/ZkSlot05LockBounty/v1/".to_vec();
        pre.extend_from_slice(&txid.as_bytes());
        let leg_txid = TxId::from_bytes(crate::hash256::sha256(&pre));
        if leg_txid == txid
            || self.global_input_ids.contains(&leg_txid)
            || self.ledger().is_processed(leg_txid)
        {
            return Err(JointError::ReplayConflict);
        }

        let mut staged = self.clone();
        staged.spot.apply_zk_slot05_challenge_transfer_unverified(
            leg_txid,
            payload.bounty_property_id,
            actor.clone(),
            custody,
            u128::from(payload.bounty_amount),
        )?;
        staged.registry.record_zk_slot05_challenge_create(
            txid,
            height,
            ZkSlot05RsiChallenge {
                seq_id: 0,
                challenge_id,
                sponsor: actor,
                bounty_property_id: payload.bounty_property_id,
                bounty_total: payload.bounty_amount,
                bounty_remaining: payload.bounty_amount,
                bond_property_id: payload.bond_property_id,
                worker_bond_amount: payload.worker_bond_amount,
                expiry_height: payload.expiry_height,
                max_claims: payload.max_claims,
                completed_jobs: 0,
                benchmark_dim: payload.benchmark_dim,
                slot_id: payload.slot_id,
                policy_hash: payload.policy_hash,
                status: RsiChallengeStatus::Open,
                created_height: height,
                closed_height: None,
                best_peak_score: 0,
                total_payout_atoms: 0,
                total_bonds_slashed: 0,
            },
        )?;
        staged.ledger_input_ids.insert(leg_txid);
        staged.global_input_ids.insert(leg_txid);
        staged.global_input_ids.insert(txid);
        staged.economic_pending_height = Some(height);
        *self = staged;
        Ok(challenge_id)
    }

    /// Applies `RSI_JOB_CLAIM` (`0x31`, Type 49, Slot 0x05): locks optional worker bond into `~zkr:<id>`.
    pub(crate) fn apply_zk_slot05_claim_for_economic_unverified(
        &mut self,
        height: u64,
        txid: TxId,
        actor: AccountId,
        payload: &crate::zk_slot05::RsiJobClaimPayload,
    ) -> Result<[u8; 32], JointError> {
        use crate::zk_slot05::rsi_challenge_account;
        if height == 0 || self.finalized_height.is_some_and(|prior| height <= prior) {
            return Err(JointError::InvalidHeight);
        }
        if self.economic_pending_height.is_some_and(|p| p != height) {
            return Err(JointError::InvalidHeight);
        }
        if self.global_input_ids.contains(&txid) || self.ledger().is_processed(txid) {
            return Err(JointError::ReplayConflict);
        }
        let ch = self
            .registry
            .resolve_zk_slot05_challenge(&payload.challenge_id)
            .ok_or(JointError::Registry(RegistryError::UnknownZkRsiChallenge))?
            .clone();
        let custody = rsi_challenge_account(&ch.challenge_id)
            .map_err(|e| JointError::Spot(SpotError::Ledger(e)))?;

        let mut staged = self.clone();
        if ch.worker_bond_amount > 0 {
            let mut pre = b"TradeLayer/ZkSlot05ClaimBond/v1/".to_vec();
            pre.extend_from_slice(&txid.as_bytes());
            let bond_txid = TxId::from_bytes(crate::hash256::sha256(&pre));
            if bond_txid == txid
                || staged.global_input_ids.contains(&bond_txid)
                || staged.ledger().is_processed(bond_txid)
            {
                return Err(JointError::ReplayConflict);
            }
            staged.spot.apply_zk_slot05_challenge_transfer_unverified(
                bond_txid,
                ch.bond_property_id,
                actor.clone(),
                custody,
                u128::from(ch.worker_bond_amount),
            )?;
            staged.ledger_input_ids.insert(bond_txid);
            staged.global_input_ids.insert(bond_txid);
        }
        staged.registry.record_zk_slot05_job_claim(
            txid,
            height,
            ch.challenge_id,
            actor,
            payload.job_commitment,
        )?;
        staged.global_input_ids.insert(txid);
        staged.economic_pending_height = Some(height);
        *self = staged;
        Ok(ch.challenge_id)
    }

    /// Applies `RSI_JOB_SETTLE` (`0x32`, Type 50, Slot 0x05): verifies `TLRC` ZK proof and pays tokens.
    pub(crate) fn apply_zk_slot05_settle_for_economic_unverified<V: ZkVerifier + ?Sized>(
        &mut self,
        height: u64,
        txid: TxId,
        payload: &crate::zk_slot05::RsiJobSettlePayload,
        verifier: &V,
    ) -> Result<
        Result<crate::zk_slot05::Slot05JobSettlement, crate::zk_slot05::Slot05Reject>,
        JointError,
    > {
        use crate::zk_slot05::{
            rsi_challenge_account, RsiChallengeStatus, Slot05Reject, Slot05VerifyRequest, SLOT05_ID,
        };
        if height == 0 || self.finalized_height.is_some_and(|prior| height <= prior) {
            return Err(JointError::InvalidHeight);
        }
        if self.economic_pending_height.is_some_and(|p| p != height) {
            return Err(JointError::InvalidHeight);
        }
        if self.global_input_ids.contains(&txid) || self.ledger().is_processed(txid) {
            return Err(JointError::ReplayConflict);
        }
        let ch = self
            .registry
            .resolve_zk_slot05_challenge(&payload.challenge_id)
            .ok_or(JointError::Registry(RegistryError::UnknownZkRsiChallenge))?
            .clone();
        if ch.slot_id != SLOT05_ID {
            return Err(JointError::Registry(
                RegistryError::InvalidZkRsiChallengeSlot(ch.slot_id),
            ));
        }
        if ch.status != RsiChallengeStatus::Open {
            return Err(JointError::Registry(
                RegistryError::InvalidZkRsiChallengeState,
            ));
        }
        if height > ch.expiry_height {
            return Ok(Err(Slot05Reject::ChallengeExpired));
        }
        if self
            .registry
            .zk_slot05_nullifier_consumed(&payload.job_nullifier)
        {
            return Ok(Err(Slot05Reject::NullifierAlreadyConsumed));
        }

        let req = Slot05VerifyRequest {
            challenge_seq_id: ch.seq_id,
            challenge_id: ch.challenge_id,
            sponsor: ch.sponsor.clone(),
            bounty_property_id: ch.bounty_property_id,
            bounty_remaining: ch.bounty_remaining,
            bond_property_id: ch.bond_property_id,
            worker_bond_amount: ch.worker_bond_amount,
            benchmark_dim: ch.benchmark_dim,
            expiry_height: ch.expiry_height,
            current_height: height,
            policy_hash: ch.policy_hash,
            job_nullifier: payload.job_nullifier,
            bundle_hash: payload.bundle_hash,
            consumed_nullifiers: self.registry.zk_slot05_consumed_nullifiers().clone(),
        };
        let settlement = match verifier.verify_slot05_rsi_challenge(&req) {
            Ok(s) => s,
            Err(reject) => return Ok(Err(reject)),
        };

        let custody = rsi_challenge_account(&ch.challenge_id)
            .map_err(|e| JointError::Spot(SpotError::Ledger(e)))?;

        let mut staged = self.clone();
        let released_bond = staged.registry.record_zk_slot05_job_settle(
            txid,
            height,
            ch.challenge_id,
            &settlement,
        )?;

        let mut pre_pay = b"TradeLayer/ZkSlot05Payout/v1/".to_vec();
        pre_pay.extend_from_slice(&txid.as_bytes());
        let pay_txid = TxId::from_bytes(crate::hash256::sha256(&pre_pay));
        if pay_txid == txid
            || staged.global_input_ids.contains(&pay_txid)
            || staged.ledger().is_processed(pay_txid)
        {
            return Err(JointError::ReplayConflict);
        }
        staged.spot.apply_zk_slot05_challenge_transfer_unverified(
            pay_txid,
            ch.bounty_property_id,
            custody.clone(),
            settlement.worker.clone(),
            u128::from(settlement.payout_atoms),
        )?;
        staged.ledger_input_ids.insert(pay_txid);
        staged.global_input_ids.insert(pay_txid);

        if released_bond > 0 {
            let mut pre_bond = b"TradeLayer/ZkSlot05BondReturn/v1/".to_vec();
            pre_bond.extend_from_slice(&txid.as_bytes());
            let bond_txid = TxId::from_bytes(crate::hash256::sha256(&pre_bond));
            if bond_txid == txid
                || bond_txid == pay_txid
                || staged.global_input_ids.contains(&bond_txid)
                || staged.ledger().is_processed(bond_txid)
            {
                return Err(JointError::ReplayConflict);
            }
            staged.spot.apply_zk_slot05_challenge_transfer_unverified(
                bond_txid,
                ch.bond_property_id,
                custody,
                settlement.worker.clone(),
                u128::from(released_bond),
            )?;
            staged.ledger_input_ids.insert(bond_txid);
            staged.global_input_ids.insert(bond_txid);
        }

        staged.global_input_ids.insert(txid);
        staged.economic_pending_height = Some(height);
        *self = staged;
        Ok(Ok(settlement))
    }

    /// Applies `RSI_CHALLENGE_CLOSE` (`0x33`, Type 51, Slot 0x05): sweeps expired worker bonds & refunds bounty.
    pub(crate) fn apply_zk_slot05_close_for_economic_unverified(
        &mut self,
        height: u64,
        txid: TxId,
        actor: AccountId,
        payload: &crate::zk_slot05::RsiChallengeClosePayload,
    ) -> Result<[u8; 32], JointError> {
        use crate::zk_slot05::rsi_challenge_account;
        if height == 0 || self.finalized_height.is_some_and(|prior| height <= prior) {
            return Err(JointError::InvalidHeight);
        }
        if self.economic_pending_height.is_some_and(|p| p != height) {
            return Err(JointError::InvalidHeight);
        }
        if self.global_input_ids.contains(&txid) || self.ledger().is_processed(txid) {
            return Err(JointError::ReplayConflict);
        }
        let ch = self
            .registry
            .resolve_zk_slot05_challenge(&payload.challenge_id)
            .ok_or(JointError::Registry(RegistryError::UnknownZkRsiChallenge))?
            .clone();
        let custody = rsi_challenge_account(&ch.challenge_id)
            .map_err(|e| JointError::Spot(SpotError::Ledger(e)))?;

        let mut staged = self.clone();
        let (bounty_refund, slashed_bonds) = staged.registry.record_zk_slot05_challenge_close(
            txid,
            height,
            ch.challenge_id,
            &actor,
        )?;
        if bounty_refund > 0 {
            let mut pre = b"TradeLayer/ZkSlot05CloseRefund/v1/".to_vec();
            pre.extend_from_slice(&txid.as_bytes());
            let ref_txid = TxId::from_bytes(crate::hash256::sha256(&pre));
            if ref_txid == txid
                || staged.global_input_ids.contains(&ref_txid)
                || staged.ledger().is_processed(ref_txid)
            {
                return Err(JointError::ReplayConflict);
            }
            staged.spot.apply_zk_slot05_challenge_transfer_unverified(
                ref_txid,
                ch.bounty_property_id,
                custody.clone(),
                ch.sponsor.clone(),
                u128::from(bounty_refund),
            )?;
            staged.ledger_input_ids.insert(ref_txid);
            staged.global_input_ids.insert(ref_txid);
        }
        if slashed_bonds > 0 {
            let mut pre = b"TradeLayer/ZkSlot05CloseSlash/v1/".to_vec();
            pre.extend_from_slice(&txid.as_bytes());
            let sl_txid = TxId::from_bytes(crate::hash256::sha256(&pre));
            if sl_txid == txid
                || staged.global_input_ids.contains(&sl_txid)
                || staged.ledger().is_processed(sl_txid)
            {
                return Err(JointError::ReplayConflict);
            }
            staged.spot.apply_zk_slot05_challenge_transfer_unverified(
                sl_txid,
                ch.bond_property_id,
                custody,
                ch.sponsor.clone(),
                u128::from(slashed_bonds),
            )?;
            staged.ledger_input_ids.insert(sl_txid);
            staged.global_input_ids.insert(sl_txid);
        }
        staged.global_input_ids.insert(txid);
        staged.economic_pending_height = Some(height);
        *self = staged;
        Ok(ch.challenge_id)
    }

    /// End-of-block queue matching spends the exact same ledger balances
    /// touched by preceding ordinary token operations in the block.
    pub(crate) fn finalize_block_unverified(&mut self, height: u64) -> Result<(), JointError> {
        self.reject_economic_activity_unverified()?;
        self.finalize_block_mode_unverified(height, false)
    }

    fn finalize_block_mode_unverified(
        &mut self,
        height: u64,
        economic: bool,
    ) -> Result<(), JointError> {
        if height == 0 || self.finalized_height.is_some_and(|prior| height <= prior) {
            return Err(JointError::InvalidHeight);
        }
        self.spot.process_through_unverified(height)?;
        self.finalized_height = Some(height);
        self.verify_components_mode_unverified(economic)
    }

    pub fn verify_components_unverified(&self) -> Result<(), JointError> {
        self.reject_economic_activity_unverified()?;
        self.verify_components_mode_unverified(false)
    }

    fn reject_economic_activity_unverified(&self) -> Result<(), JointError> {
        if !self.economic_input_ids.is_empty()
            || !self.system_epoch_ids.is_empty()
            || self.economic_pending_height.is_some()
            || self.economic_pending_input.is_some()
        {
            return Err(JointError::UnsupportedLegacyLiabilities);
        }
        // Preserve the established legacy clearing migration/error boundary.
        // Its history predates this owner and has no economic replay category.
        if self.spot.has_clearing_activity_unverified() {
            return Err(JointError::Spot(SpotError::ReservedAccount));
        }
        Ok(())
    }

    fn verify_components_mode_unverified(&self, economic: bool) -> Result<(), JointError> {
        if let Some(policy) = self.native_policy() {
            // The bootstrap tip is the owner's anchor. A genesis-height anchor
            // must be the network genesis; the owner above this state checks
            // the policy against its own anchor.
            if policy.network != self.network
                || self
                    .network
                    .check_genesis_if_applicable(policy.bootstrap)
                    .is_err()
            {
                return Err(JointError::WrongNetwork);
            }
            for event in self
                .ledger()
                .native_state()
                .expect("policy present")
                .events()
            {
                let (id, height) = match event {
                    crate::ledger::NativeEvent::CoupledSend { txid, context, .. } => {
                        (*txid, context.height)
                    }
                    crate::ledger::NativeEvent::Target {
                        request, context, ..
                    } => (request.txid, context.height),
                    crate::ledger::NativeEvent::OrdinaryTargetTransfer { .. } => continue,
                };
                if !self.ledger_input_ids.contains(&id)
                    || self.finalized_height.is_none_or(|h| height > h)
                {
                    return Err(JointError::ReplayConflict);
                }
            }
        }
        self.spot
            .ledger()
            .verify_conservation()
            .map_err(SpotError::Ledger)?;
        self.spot.verify_reserves()?;
        {
            if !self.registry.zk_slot01_index_consistent() {
                return Err(JointError::InconsistentComponents);
            }
            // Reconcile every ~zkv:<vault_id_hex> ledger escrow 1:1 against Registry Slot 0x01 vaults.
            let mut expected_zkv = std::collections::BTreeMap::new();
            for vault in self.registry.zk_slot01_vaults().values() {
                if vault.balance > 0 {
                    let escrow = crate::zk_slot01::vault_escrow_account(&vault.vault_id)
                        .map_err(|_| JointError::InconsistentComponents)?;
                    if expected_zkv
                        .insert((vault.property_id, escrow), u128::from(vault.balance))
                        .is_some()
                    {
                        return Err(JointError::InconsistentComponents);
                    }
                }
            }
            for (property, account, atoms) in self
                .ledger()
                .balances_with_account_prefix(crate::zk_slot01::ZK_VAULT_ACCOUNT_PREFIX)
            {
                if expected_zkv.remove(&(property, account)) != Some(atoms) {
                    return Err(JointError::InconsistentComponents);
                }
            }
            if !expected_zkv.is_empty() {
                return Err(JointError::InconsistentComponents);
            }
        }
        {
            if !self.registry.zk_slot02_index_consistent() {
                return Err(JointError::InconsistentComponents);
            }
            // Reconcile every ~zke:<escrow_id_hex> ledger escrow 1:1 against Registry Slot 0x02 escrows.
            let mut expected_zke = std::collections::BTreeMap::new();
            for escrow in self.registry.zk_slot02_escrows().values() {
                if escrow.balance > 0 {
                    let acc = crate::zk_slot02::escrow_account(&escrow.escrow_id)
                        .map_err(|_| JointError::InconsistentComponents)?;
                    if expected_zke
                        .insert((escrow.property_id, acc), u128::from(escrow.balance))
                        .is_some()
                    {
                        return Err(JointError::InconsistentComponents);
                    }
                }
            }
            for (property, account, atoms) in self
                .ledger()
                .balances_with_account_prefix(crate::zk_slot02::ZK_ESCROW_ACCOUNT_PREFIX)
            {
                if expected_zke.remove(&(property, account)) != Some(atoms) {
                    return Err(JointError::InconsistentComponents);
                }
            }
            if !expected_zke.is_empty() {
                return Err(JointError::InconsistentComponents);
            }
        }
        {
            if !self.registry.zk_slot04_index_consistent() {
                return Err(JointError::InconsistentComponents);
            }
            // Reconcile every ~zkb:<order_id_hex> ledger escrow 1:1 against Registry Slot 0x04
            // funded bonded BTC orders (sale_amount + bond_amount).
            let mut expected_zkb = std::collections::BTreeMap::new();
            for order in self.registry.zk_slot04_orders().values() {
                if order.status.is_funded() {
                    let acc = crate::zk_slot04::btc_order_account(&order.order_id)
                        .map_err(|_| JointError::InconsistentComponents)?;
                    if order.sale_property_id == order.bond_property_id {
                        let total = u128::from(order.sale_amount) + u128::from(order.bond_amount);
                        if expected_zkb
                            .insert((order.sale_property_id, acc), total)
                            .is_some()
                        {
                            return Err(JointError::InconsistentComponents);
                        }
                    } else if expected_zkb
                        .insert(
                            (order.sale_property_id, acc.clone()),
                            u128::from(order.sale_amount),
                        )
                        .is_some()
                        || expected_zkb
                            .insert((order.bond_property_id, acc), u128::from(order.bond_amount))
                            .is_some()
                    {
                        return Err(JointError::InconsistentComponents);
                    }
                }
            }
            for (property, account, atoms) in self
                .ledger()
                .balances_with_account_prefix(crate::zk_slot04::ZK_BTC_ORDER_ACCOUNT_PREFIX)
            {
                if expected_zkb.remove(&(property, account)) != Some(atoms) {
                    return Err(JointError::InconsistentComponents);
                }
            }
            if !expected_zkb.is_empty() {
                return Err(JointError::InconsistentComponents);
            }
        }
        {
            if !self.registry.zk_slot05_index_consistent() {
                return Err(JointError::InconsistentComponents);
            }
            // Reconcile every ~zkr:<challenge_id_hex> ledger custody 1:1 against Registry Slot 0x05
            // remaining bounties + active staked worker bonds.
            let mut expected_zkr: std::collections::BTreeMap<(PropertyId, AccountId), u128> =
                std::collections::BTreeMap::new();
            for ch in self.registry.zk_slot05_challenges().values() {
                if ch.bounty_remaining > 0 {
                    let acc = crate::zk_slot05::rsi_challenge_account(&ch.challenge_id)
                        .map_err(|_| JointError::InconsistentComponents)?;
                    *expected_zkr
                        .entry((ch.bounty_property_id, acc))
                        .or_insert(0) += u128::from(ch.bounty_remaining);
                }
            }
            for cl in self.registry.zk_slot05_claims().values() {
                if cl.bond_amount > 0 {
                    let ch = self
                        .registry
                        .zk_slot05_challenge(&cl.challenge_id)
                        .ok_or(JointError::InconsistentComponents)?;
                    let acc = crate::zk_slot05::rsi_challenge_account(&ch.challenge_id)
                        .map_err(|_| JointError::InconsistentComponents)?;
                    *expected_zkr
                        .entry((ch.bond_property_id, acc))
                        .or_insert(0) += u128::from(cl.bond_amount);
                }
            }
            for (property, account, atoms) in self
                .ledger()
                .balances_with_account_prefix(crate::zk_slot05::ZK_RSI_CHALLENGE_ACCOUNT_PREFIX)
            {
                if expected_zkr.remove(&(property, account)) != Some(atoms) {
                    return Err(JointError::InconsistentComponents);
                }
            }
            if !expected_zkr.is_empty() {
                return Err(JointError::InconsistentComponents);
            }
        }
        if economic {
            self.verify_economic_custody_fence_unverified()?;
        } else {
            self.spot.reject_foreign_reserves_for_joint_unverified()?;
            // Restore must enforce the same capability boundary as constructors:
            // ordinary Joint cannot advance channel escrow or withdrawal journals.
            if !self
                .ledger()
                .has_no_channel_or_settlement_liabilities_unverified()
            {
                return Err(JointError::UnsupportedLegacyLiabilities);
            }
        }
        if self.spot.processed_through() != self.finalized_height {
            return Err(JointError::InconsistentComponents);
        }
        if self
            .registry
            .last_height()
            .is_some_and(|h| self.finalized_height.is_none_or(|f| h > f))
        {
            return Err(JointError::InconsistentComponents);
        }
        let mut union = self.ledger_input_ids.clone();
        if self
            .ledger_input_ids
            .iter()
            .any(|id| !self.ledger().is_processed(*id))
        {
            return Err(JointError::ReplayConflict);
        }
        for id in self.registry.input_txids_unverified() {
            if self.ledger().is_processed(*id) || !union.insert(*id) {
                return Err(JointError::ReplayConflict);
            }
        }
        for id in self.spot.spot_input_ids_unverified() {
            if self.ledger().is_processed(*id) || !union.insert(*id) {
                return Err(JointError::ReplayConflict);
            }
        }
        for id in &self.economic_input_ids {
            if self.ledger().is_processed(*id) || !union.insert(*id) {
                return Err(JointError::ReplayConflict);
            }
        }
        if union != self.global_input_ids
            || union.len().saturating_add(self.system_epoch_ids.len()) > MAX_JOINT_REPLAY_MARKERS
        {
            return Err(JointError::ReplayConflict);
        }
        for id in &self.system_epoch_ids {
            if union.contains(id) || self.ledger().is_processed(*id) {
                return Err(JointError::ReplayConflict);
            }
        }
        Ok(())
    }
}

// Full canonical registry + sole-ledger spot snapshot lives in this module
// to preserve the private global input-ID audit invariants.
include!("joint_snapshot_impl.rs");

// Private custody/replay bridge for the sole-ledger economic owner. TLJP and
// TLJC continue to reject these states; the outer owner audits exact metadata.
include!("joint_native_impl.rs");
include!("joint_economic_impl.rs");
