//! Automated Post-Trade Bilateral 2-of-2 P2WSH Channel Auto-Cycler (`C_i -> C_{i+1}`)
//! and Uncooperative Peer Unilateral PQSB-Legacy Exit Fallback (`V_2 -> V_3`).
//!
//! Lifecycle guarantees:
//! 1. Automatically negotiates fresh ephemeral 2-of-2 P2WSH keypairs `(A_{i+1}, B_{i+1})`
//!    after trade settlement or channel TTL expiry, co-signs and broadcasts TRUC
//!    `nVersion = 3` + tail BIP-433 P2A (`0x51024e73`) `C_i -> C_{i+1}` rollovers
//!    (supporting optional private-miner relay mode to hide pubkeys from public mempool),
//!    and immediately retires & zeroizes `C_i` ephemeral private keys.
//! 2. Enforces strict OTS no-pre-solve discipline: refuses to solve a `Withdraw` witness
//!    on `V_2` while `C_i` is still actively rolling.
//! 3. On uncooperative peer fallback: immediately freezes `C_i` fills, pulls fresh
//!    `V_3 != V_2` from the encrypted HD PQSB vault queue, invokes the unmodified
//!    upstream Espresso PQSB-Legacy solver ONCE on `V_2 -> V_3` (`nVersion = 2`,
//!    keyed P2WPKH change or extra fee input `vin[1]`, anti-double-spend OTS lock),
//!    broadcasts strictly via direct-to-miner relay, and tracks 7-block finality.
//!
//! Zero external crates, `#![forbid(unsafe_code)]`.

use std::collections::BTreeMap;

use crate::admission::{AdmissionNetwork, ParentOutpoint};
use crate::aes_gcm::{hkdf_sha256, zeroize_bytes};
use crate::ledger::ChannelSide;
use crate::pqsb_channel_rollover::{ChannelRolloverPayload, RolloverDelta, DISPUTE_WINDOW_BLOCKS};
use crate::pqsb_relay::{
    DirectMinerRelay, MinerSubmissionReceipt, RelayError, SafeDirectMinerSubmitter,
};
use crate::pqsb_vault::{ParticipantId, PqsbVaultId};
use crate::pqsb_wallet::{
    build_2of2_p2wsh_scripts, build_and_sign_truc_rollover_tx, build_pqsb_withdraw_skeleton,
    DerivedPqsbVault, ExtraFeeInput, PqsbBlackBoxDriver, PqsbHdVaultQueue, PqsbWithdrawBuildSpec,
    SolvedPqsbWitness, WalletError, WalletRawTx, DEFAULT_P2A_ANCHOR_SATS,
};
use crate::secp256k1::scalar_mul_g_compressed;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CyclerError {
    Wallet(WalletError),
    Relay(RelayError),
    ChannelNotActive(ChannelLifecycleStatus),
    PreSolveForbiddenWhileRolling,
    ExitAlreadyTriggered,
    BalanceUnderflow { property_id: u32 },
    PeerRefusedCoSign(String),
    ArithmeticOverflow,
}

impl core::fmt::Display for CyclerError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for CyclerError {}

impl From<WalletError> for CyclerError {
    fn from(e: WalletError) -> Self {
        Self::Wallet(e)
    }
}
impl From<RelayError> for CyclerError {
    fn from(e: RelayError) -> Self {
        Self::Relay(e)
    }
}

/// Ephemeral 2-of-2 P2WSH signing keypair that zeroizes its private scalar on drop.
pub struct EphemeralChannelKey {
    privkey: [u8; 32],
    pubkey: [u8; 33],
    epoch: u64,
}

impl EphemeralChannelKey {
    pub fn derive(seed: &[u8; 32], party_label: &str, epoch: u64) -> Result<Self, WalletError> {
        let info = format!("TL-P2WSH-EPHEMERAL-V1|{party_label}|epoch={epoch}");
        let raw = hkdf_sha256(b"TL-CHANNEL-KEY-SALT", seed, info.as_bytes(), 32)?;
        let privkey: [u8; 32] = raw.try_into().expect("32-byte privkey");
        let pubkey = scalar_mul_g_compressed(&privkey)?;
        Ok(Self {
            privkey,
            pubkey,
            epoch,
        })
    }

    pub const fn pubkey(&self) -> &[u8; 33] {
        &self.pubkey
    }

    pub const fn privkey(&self) -> &[u8; 32] {
        &self.privkey
    }

    pub const fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl Drop for EphemeralChannelKey {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.privkey);
    }
}

impl core::fmt::Debug for EphemeralChannelKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EphemeralChannelKey")
            .field("epoch", &self.epoch)
            .field("privkey", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelLifecycleStatus {
    Active,
    FrozenForExit,
    Retired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RolloverTrigger {
    TradeSettlement { fills: u32 },
    TtlExpiry { age_blocks: u64 },
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoCyclerPolicy {
    /// Roll over automatically after this many settled off-chain fills.
    pub max_fills_before_rollover: u32,
    /// Roll over automatically once channel age reaches this many blocks.
    pub ttl_blocks: u64,
    /// When `true`, route compact TRUC v3 `C_i -> C_{i+1}` rollovers via private-miner
    /// relay (preventing mempool pubkey exposure); when `false`, use standard public relay.
    pub private_relay_rollovers: bool,
    /// Tail BIP-433 P2A anchor satoshis on TRUC v3 rollovers (default 240 sats).
    pub p2a_sats: u64,
    /// On-chain miner fee (sats) for compact TRUC v3 rollovers.
    pub rollover_fee_sats: u64,
}

impl Default for AutoCyclerPolicy {
    fn default() -> Self {
        Self {
            max_fills_before_rollover: 1,
            ttl_blocks: 6,
            private_relay_rollovers: true,
            p2a_sats: DEFAULT_P2A_ANCHOR_SATS,
            rollover_fee_sats: 1_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolloverExecutionOutcome {
    pub rollover_seq: u64,
    pub trigger: RolloverTrigger,
    pub from_channel_address: String,
    pub to_channel_address: String,
    pub rollover_tx: WalletRawTx,
    pub p2a_vout: Option<u32>,
    pub used_private_relay: bool,
    pub receipt: MinerSubmissionReceipt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnilateralExitOutcome {
    pub authority_v2: PqsbVaultId,
    pub destination_v3: PqsbVaultId,
    pub withdraw_tx: WalletRawTx,
    pub change_vout: Option<u32>,
    pub witness_stats: SolvedPqsbWitness,
    pub receipt: MinerSubmissionReceipt,
    pub unlock_height_after_confirm: u64,
}

/// Manages one active bilateral 2-of-2 P2WSH channel `C_i` backed by PQSB-Legacy
/// L1 custody `withdraw_authority` (`V_2`), handling automatic `C_i -> C_{i+1}`
/// key rotation and uncooperative peer unilateral PQSB exit (`V_2 -> V_3`).
pub struct BilateralChannelAutoCycler {
    network: AdmissionNetwork,
    policy: AutoCyclerPolicy,
    party_a_seed: [u8; 32],
    party_b_seed: [u8; 32],
    key_a: Option<EphemeralChannelKey>,
    key_b: Option<EphemeralChannelKey>,
    active_witness_script: Vec<u8>,
    active_p2wsh_script: Vec<u8>,
    active_funding_outpoint: ParentOutpoint,
    active_funding_sats: u64,
    last_funding_tx_bytes: Option<Vec<u8>>,
    rollover_seq: u64,
    created_at_height: u64,
    fills_since_rollover: u32,
    withdraw_authority_a: PqsbVaultId,
    withdraw_authority_b: Option<PqsbVaultId>,
    balances_a: BTreeMap<u32, u128>,
    balances_b: BTreeMap<u32, u128>,
    pending_deltas_a: BTreeMap<u32, i128>,
    pending_fees: BTreeMap<u32, u128>,
    retired_epochs: Vec<u64>,
    status: ChannelLifecycleStatus,
    exit_triggered: bool,
}

impl Drop for BilateralChannelAutoCycler {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.party_a_seed);
        zeroize_bytes(&mut self.party_b_seed);
    }
}

impl BilateralChannelAutoCycler {
    #[allow(clippy::too_many_arguments)]
    pub fn open_initial_channel(
        network: AdmissionNetwork,
        policy: AutoCyclerPolicy,
        party_a_seed: [u8; 32],
        party_b_seed: [u8; 32],
        key_a_1: EphemeralChannelKey,
        key_b_1: EphemeralChannelKey,
        funding_outpoint: ParentOutpoint,
        funding_sats: u64,
        raw_commit_tx: Option<Vec<u8>>,
        created_at_height: u64,
        withdraw_authority_a: PqsbVaultId,
        withdraw_authority_b: Option<PqsbVaultId>,
        initial_balances_a: BTreeMap<u32, u128>,
        initial_balances_b: BTreeMap<u32, u128>,
    ) -> Self {
        let (ws, spk) = build_2of2_p2wsh_scripts(key_a_1.pubkey(), key_b_1.pubkey());
        Self {
            network,
            policy,
            party_a_seed,
            party_b_seed,
            key_a: Some(key_a_1),
            key_b: Some(key_b_1),
            active_witness_script: ws,
            active_p2wsh_script: spk,
            active_funding_outpoint: funding_outpoint,
            active_funding_sats: funding_sats,
            last_funding_tx_bytes: raw_commit_tx,
            rollover_seq: 0,
            created_at_height,
            fills_since_rollover: 0,
            withdraw_authority_a,
            withdraw_authority_b,
            balances_a: initial_balances_a,
            balances_b: initial_balances_b,
            pending_deltas_a: BTreeMap::new(),
            pending_fees: BTreeMap::new(),
            retired_epochs: Vec::new(),
            status: ChannelLifecycleStatus::Active,
            exit_triggered: false,
        }
    }

    pub const fn status(&self) -> ChannelLifecycleStatus {
        self.status
    }

    pub const fn rollover_seq(&self) -> u64 {
        self.rollover_seq
    }

    pub fn active_p2wsh_script(&self) -> &[u8] {
        &self.active_p2wsh_script
    }

    pub fn active_channel_address(&self) -> String {
        let h: [u8; 32] = self.active_p2wsh_script[2..34]
            .try_into()
            .expect("32-byte p2wsh");
        ParticipantId::P2wsh(h).to_account_string(self.network)
    }

    pub fn active_funding_outpoint(&self) -> ParentOutpoint {
        self.active_funding_outpoint
    }

    pub fn active_funding_sats(&self) -> u64 {
        self.active_funding_sats
    }

    pub fn last_funding_tx_bytes(&self) -> Option<&[u8]> {
        self.last_funding_tx_bytes.as_deref()
    }

    pub fn retired_epochs(&self) -> &[u64] {
        &self.retired_epochs
    }

    pub fn withdraw_authority_a(&self) -> &PqsbVaultId {
        &self.withdraw_authority_a
    }

    pub fn withdraw_authority_b(&self) -> Option<&PqsbVaultId> {
        self.withdraw_authority_b.as_ref()
    }

    pub fn balance_a(&self, property_id: u32) -> u128 {
        self.balances_a.get(&property_id).copied().unwrap_or(0)
    }

    pub fn balance_b(&self, property_id: u32) -> u128 {
        self.balances_b.get(&property_id).copied().unwrap_or(0)
    }

    /// Records a settled off-chain trade fill (`delta_a_atoms` shifts from B to A,
    /// minus optional `fee_atoms` deducted from the recipient side). Refuses if the
    /// channel is frozen for cold exit or retired!
    pub fn record_settled_trade(
        &mut self,
        property_id: u32,
        delta_a_atoms: i128,
        fee_atoms: u128,
    ) -> Result<(), CyclerError> {
        if self.status != ChannelLifecycleStatus::Active {
            return Err(CyclerError::ChannelNotActive(self.status));
        }
        let a_cur = i128::try_from(self.balance_a(property_id))
            .map_err(|_| CyclerError::ArithmeticOverflow)?;
        let b_cur = i128::try_from(self.balance_b(property_id))
            .map_err(|_| CyclerError::ArithmeticOverflow)?;
        let prev_da = self
            .pending_deltas_a
            .get(&property_id)
            .copied()
            .unwrap_or(0);
        let prev_fee = self.pending_fees.get(&property_id).copied().unwrap_or(0);
        let next_da = prev_da
            .checked_add(delta_a_atoms)
            .ok_or(CyclerError::ArithmeticOverflow)?;
        let next_fee = prev_fee
            .checked_add(fee_atoms)
            .ok_or(CyclerError::ArithmeticOverflow)?;
        let next_fee_i = i128::try_from(next_fee).map_err(|_| CyclerError::ArithmeticOverflow)?;
        let next_db = next_da
            .checked_neg()
            .and_then(|v| v.checked_sub(next_fee_i))
            .ok_or(CyclerError::ArithmeticOverflow)?;
        if a_cur + next_da < 0 || b_cur + next_db < 0 {
            return Err(CyclerError::BalanceUnderflow { property_id });
        }
        self.pending_deltas_a.insert(property_id, next_da);
        if next_fee > 0 {
            self.pending_fees.insert(property_id, next_fee);
        }
        self.fills_since_rollover = self.fills_since_rollover.saturating_add(1);
        Ok(())
    }

    /// Checks whether an automatic `C_i -> C_{i+1}` rollover is due (post-trade or TTL expiry).
    pub fn needs_rollover(&self, current_height: u64) -> Option<RolloverTrigger> {
        if self.status != ChannelLifecycleStatus::Active {
            return None;
        }
        if self.fills_since_rollover >= self.policy.max_fills_before_rollover
            && self.policy.max_fills_before_rollover > 0
        {
            return Some(RolloverTrigger::TradeSettlement {
                fills: self.fills_since_rollover,
            });
        }
        let age = current_height.saturating_sub(self.created_at_height);
        if self.policy.ttl_blocks > 0 && age >= self.policy.ttl_blocks {
            return Some(RolloverTrigger::TtlExpiry { age_blocks: age });
        }
        None
    }

    /// Negotiates fresh 2-of-2 P2WSH keys `(A_{i+1}, B_{i+1})`, bilaterally co-signs
    /// a TRUC `nVersion = 3` + tail P2A (`0x51024e73`) `C_i -> C_{i+1}` rollover tx,
    /// broadcasts via the chosen relay (`private_relay_rollovers` toggle), and retires
    /// & zeroizes the `C_i` ephemeral keys.
    pub fn execute_bilateral_rollover<RP: DirectMinerRelay, RU: DirectMinerRelay>(
        &mut self,
        current_height: u64,
        trigger: RolloverTrigger,
        private_relay: &SafeDirectMinerSubmitter<RP>,
        public_relay: Option<&RU>,
    ) -> Result<RolloverExecutionOutcome, CyclerError> {
        if self.status != ChannelLifecycleStatus::Active {
            return Err(CyclerError::ChannelNotActive(self.status));
        }
        let next_seq = self
            .rollover_seq
            .checked_add(1)
            .ok_or(CyclerError::ArithmeticOverflow)?;
        let next_epoch = next_seq + 1;

        let new_key_a = EphemeralChannelKey::derive(&self.party_a_seed, "party_a", next_epoch)?;
        let new_key_b = EphemeralChannelKey::derive(&self.party_b_seed, "party_b", next_epoch)?;
        let (next_ws, next_spk) = build_2of2_p2wsh_scripts(new_key_a.pubkey(), new_key_b.pubkey());

        let mut deltas = Vec::new();
        for (&prop_id, &da) in &self.pending_deltas_a {
            let fee = self.pending_fees.get(&prop_id).copied().unwrap_or(0);
            if da == 0 && fee == 0 {
                continue;
            }
            let fee_i = i128::try_from(fee).map_err(|_| CyclerError::ArithmeticOverflow)?;
            let db = da
                .checked_neg()
                .and_then(|v| v.checked_sub(fee_i))
                .ok_or(CyclerError::ArithmeticOverflow)?;
            deltas.push(RolloverDelta {
                property_id: prop_id,
                delta_a_atoms: da,
                delta_b_atoms: db,
                fee_sink_atoms: fee,
            });
        }

        let payload = ChannelRolloverPayload {
            rollover_seq: next_seq,
            deltas: deltas.clone(),
            pq_attestation_hook: None,
        };

        let cur_a = self
            .key_a
            .as_ref()
            .ok_or(CyclerError::ChannelNotActive(self.status))?;
        let cur_b = self
            .key_b
            .as_ref()
            .ok_or(CyclerError::ChannelNotActive(self.status))?;
        let old_epoch = cur_a.epoch();
        let from_channel_address = self.active_channel_address();

        let (rollover_tx, p2a_vout) = build_and_sign_truc_rollover_tx(
            self.active_funding_outpoint,
            self.active_funding_sats,
            self.last_funding_tx_bytes.as_deref(),
            &self.active_witness_script,
            cur_a.privkey(),
            cur_b.privkey(),
            &next_spk,
            &payload,
            self.policy.p2a_sats,
            self.policy.rollover_fee_sats,
        )?;

        let raw_tx = rollover_tx.serialize(true);
        let (used_private_relay, receipt) = if self.policy.private_relay_rollovers {
            (
                true,
                private_relay.submit_truc_rollover_package(&raw_tx, None)?,
            )
        } else if let Some(pub_r) = public_relay {
            (false, pub_r.submit_package(std::slice::from_ref(&raw_tx))?)
        } else {
            (
                true,
                private_relay.submit_truc_rollover_package(&raw_tx, None)?,
            )
        };

        // Apply settled deltas to local column balances
        for d in &deltas {
            let a_next = (self.balance_a(d.property_id) as i128 + d.delta_a_atoms) as u128;
            let b_next = (self.balance_b(d.property_id) as i128 + d.delta_b_atoms) as u128;
            if a_next == 0 {
                self.balances_a.remove(&d.property_id);
            } else {
                self.balances_a.insert(d.property_id, a_next);
            }
            if b_next == 0 {
                self.balances_b.remove(&d.property_id);
            } else {
                self.balances_b.insert(d.property_id, b_next);
            }
        }
        self.pending_deltas_a.clear();
        self.pending_fees.clear();

        // Retire and zeroize old C_i ephemeral keys immediately upon drop!
        self.key_a = Some(new_key_a);
        self.key_b = Some(new_key_b);
        self.retired_epochs.push(old_epoch);

        let next_sats = rollover_tx.outputs[0].value_sats;
        self.active_witness_script = next_ws;
        self.active_p2wsh_script = next_spk;
        self.active_funding_outpoint = ParentOutpoint {
            txid_raw: rollover_tx.txid_raw(),
            vout: 0,
        };
        self.active_funding_sats = next_sats;
        self.last_funding_tx_bytes = Some(raw_tx);
        self.rollover_seq = next_seq;
        self.created_at_height = current_height;
        self.fills_since_rollover = 0;

        let to_channel_address = self.active_channel_address();
        Ok(RolloverExecutionOutcome {
            rollover_seq: next_seq,
            trigger,
            from_channel_address,
            to_channel_address,
            rollover_tx,
            p2a_vout,
            used_private_relay,
            receipt,
        })
    }

    /// Freezes off-chain fills on `C_i` ahead of cooperative or uncooperative exit.
    /// Must be called before solving `V_2 -> V_3` (prevents pre-solving while rolling!).
    pub fn freeze_for_exit(&mut self) {
        if self.status == ChannelLifecycleStatus::Active {
            self.status = ChannelLifecycleStatus::FrozenForExit;
        }
    }

    /// Uncooperative peer fallback (and cooperative post-freeze exit):
    /// 1. Requires the channel to be frozen (or freezes `C_i` fills immediately when
    ///    `freeze_now == true`, refusing any pre-solve while actively rolling!).
    /// 2. Pulls fresh `V_3 != V_2` from the encrypted HD PQSB vault queue.
    /// 3. Invokes unmodified upstream Espresso PQSB-Legacy solver ONCE on `V_2 -> V_3`
    ///    (`nVersion = 2`, keyed P2WPKH change or optional `vin[1]` extra fee input,
    ///    guarded by atomic `OtsSpendLock` refusing any second witness generation for `V_2`).
    /// 4. Broadcasts strictly via direct-to-miner relay (`SafeDirectMinerSubmitter`).
    /// 5. Returns `unlock_height_after_confirm = broadcast_height + 7`.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_pqsb_withdraw_exit<D: PqsbBlackBoxDriver, R: DirectMinerRelay>(
        &mut self,
        queue: &mut PqsbHdVaultQueue<D>,
        direct_relay: &mut SafeDirectMinerSubmitter<R>,
        authority_v2: &DerivedPqsbVault,
        v2_outpoint: ParentOutpoint,
        v2_sats: u64,
        extra_fee_input: Option<ExtraFeeInput>,
        v3_sats: u64,
        change_p2wpkh_script: Option<Vec<u8>>,
        fee_sats: u64,
        column: ChannelSide,
        withdraw_all: bool,
        property_id: u32,
        amount_atoms: u128,
        passphrase: &[u8],
        broadcast_height: u64,
        freeze_now: bool,
    ) -> Result<UnilateralExitOutcome, CyclerError> {
        if self.exit_triggered {
            return Err(CyclerError::ExitAlreadyTriggered);
        }
        if freeze_now {
            self.freeze_for_exit();
        }
        if self.status != ChannelLifecycleStatus::FrozenForExit {
            return Err(CyclerError::PreSolveForbiddenWhileRolling);
        }

        // Pre-derive and select a fresh unconsumed destination vault V_3 != V_2.
        let dest_v3 = queue.next_fresh_vault(passphrase, &[authority_v2.vault_id.digest()])?;

        let spec = PqsbWithdrawBuildSpec {
            v2_outpoint,
            v2_sats,
            extra_fee_input: extra_fee_input.clone(),
            v3_script_pubkey: dest_v3.script_pubkey.clone(),
            v3_sats,
            change_p2wpkh_script,
            fee_sats,
            withdraw_all,
            property_id,
            amount_atoms,
            column,
        };
        let (unsigned_tx, change_vout) =
            build_pqsb_withdraw_skeleton(&spec, &authority_v2.script_pubkey)?;

        let purpose = format!(
            "unilateral_exit_col_{}",
            if column == ChannelSide::A { "A" } else { "B" }
        );
        let (signed_tx, witness_stats) = queue.sign_single_use_pqsb_tx(
            authority_v2,
            unsigned_tx,
            extra_fee_input.as_ref(),
            passphrase,
            &purpose,
        )?;

        let raw_tx = signed_tx.serialize(true);
        let receipt =
            direct_relay.submit_pqsb_spend_package(&authority_v2.script_pubkey, &raw_tx, None)?;
        queue.ots_lock_mut().mark_submitted(
            authority_v2.vault_id.digest(),
            signed_tx.txid_display(),
            crate::hash256::sha256(&raw_tx),
        )?;

        self.exit_triggered = true;
        Ok(UnilateralExitOutcome {
            authority_v2: authority_v2.vault_id.clone(),
            destination_v3: dest_v3.vault_id,
            withdraw_tx: signed_tx,
            change_vout,
            witness_stats,
            receipt,
            unlock_height_after_confirm: broadcast_height + DISPUTE_WINDOW_BLOCKS,
        })
    }
}
