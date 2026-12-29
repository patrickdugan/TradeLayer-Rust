// `ZkVerifyV1` registry state: programs, receipts, consumed statement keys, the type-36 state
// transition and the v2/v3 snapshot section. A child module of `registry` so it reads the private fields.
use super::*;
use crate::codec::Cursor;
use crate::ledger::PropertyId;
use crate::zk_verify::{
    binding_element, check_nova_key, program_id_of_ext, public_inputs_hash, split_proof_envelope,
    ZkBindingContext, ZkBlockBudget, ZkBudgetError, ZkOutcome, ZkProgramExt, ZkRejectReason,
    ZkVerifier, ZkVerifyPayload, MAX_ZK_BLOCK_VERIFY_MS, MAX_ZK_KEY_BYTES, MAX_ZK_PROGRAMS,
    MAX_ZK_PUBLIC_INPUTS, MAX_ZK_RECEIPTS, MAX_ZK_TX_PROOF_BYTES,
};

impl Registry {
    /// Opts this registry into `ZkVerifyV1`. Allowed only on a registry that has processed no
    /// transaction, so the policy is part of the chain's configuration from its first block.
    pub fn enable_zk_verify_v1(&mut self, fee: ZkFeePolicy) -> Result<(), RegistryError> {
        if self.zk_fee.is_some() || !self.processed.is_empty() || self.last_height.is_some() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        self.zk_fee = Some(fee);
        Ok(())
    }

    pub fn new_zk_verify_v1(protocol_admin: AccountId, fee: ZkFeePolicy) -> Self {
        let mut registry = Self::new(protocol_admin);
        registry.zk_fee = Some(fee);
        registry
    }

    pub fn zk_policy(&self) -> Option<&ZkFeePolicy> {
        self.zk_fee.as_ref()
    }

    pub fn zk_program(&self, program_id: &[u8; 32]) -> Option<&ZkProgram> {
        self.zk_programs.get(program_id)
    }

    pub fn zk_program_count(&self) -> usize {
        self.zk_programs.len()
    }

    pub fn zk_receipts(&self) -> &[StatementReceipt] {
        &self.zk_receipts
    }

    pub fn zk_receipts_for_program<'a>(
        &'a self,
        program_id: &'a [u8; 32],
    ) -> impl Iterator<Item = &'a StatementReceipt> {
        self.zk_receipts
            .iter()
            .filter(move |r| &r.program_id == program_id)
    }

    /// True when a verified proof already consumed this statement nullifier.
    pub fn zk_statement_consumed(&self, nullifier: &[u8; 32]) -> bool {
        self.zk_statements.contains(nullifier)
    }

    pub fn zk_statement_count(&self) -> usize {
        self.zk_statements.len()
    }

    /// True when some program carries z0 pins or a statement key (snapshot v3).
    pub(super) fn zk_extended(&self) -> bool {
        self.zk_programs.values().any(|p| !p.ext.is_empty())
    }

    pub fn zk_receipts_for_sender<'a>(
        &'a self,
        sender: &'a AccountId,
    ) -> impl Iterator<Item = &'a StatementReceipt> {
        self.zk_receipts.iter().filter(move |r| &r.sender == sender)
    }

    pub(super) fn register_zk_program(&mut self, program: ZkProgram) -> Result<(), RegistryError> {
        if program.system != ZkSystem::Nova {
            return Err(RegistryError::ZkSystemReserved);
        }
        if program.key_bytes.is_empty() || program.key_bytes.len() > MAX_ZK_KEY_BYTES {
            return Err(RegistryError::InvalidField("zk key bytes"));
        }
        // Index 0 is the binding element, so every layout has at least one element.
        if program.public_input_layout == 0
            || program.public_input_layout as usize > MAX_ZK_PUBLIC_INPUTS
        {
            return Err(RegistryError::InvalidField("zk public input layout"));
        }
        if check_nova_key(&program.key_bytes, program.public_input_layout).is_err() {
            return Err(RegistryError::InvalidField("zk nova key"));
        }
        program
            .ext
            .check(program.public_input_layout)
            .map_err(RegistryError::InvalidField)?;
        if program.verifier_version == 0 {
            return Err(RegistryError::InvalidField("zk verifier version"));
        }
        if program.max_verify_ms == 0 || u64::from(program.max_verify_ms) > MAX_ZK_BLOCK_VERIFY_MS {
            return Err(RegistryError::InvalidField("zk max verify ms"));
        }
        let expected = program_id_of_ext(
            program.system,
            &program.key_bytes,
            program.public_input_layout,
            program.effect,
            program.verifier_version,
            program.max_verify_ms,
            &program.ext,
        );
        if expected != program.program_id {
            return Err(RegistryError::ZkProgramIdMismatch);
        }
        if self.zk_programs.contains_key(&program.program_id) {
            return Err(RegistryError::DuplicateZkProgram);
        }
        if self.zk_programs.len() >= MAX_ZK_PROGRAMS {
            return Err(RegistryError::ZkRegistryFull);
        }
        self.zk_programs.insert(program.program_id, program);
        Ok(())
    }

    /// Hard preconditions of a type-36 transaction. Failing here is an invalid transaction (no
    /// fee, no replay marker), like any other type before activation.
    pub fn zk_gate(&self, height: u64) -> Result<(), RegistryError> {
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        self.check_active(ZK_TX_TYPE, height)
    }

    /// Records one type-36 transaction whose fee the caller has already debited. Rejections are
    /// outcomes, not errors: the transaction is consumed (replay marker recorded), no receipt is
    /// written, and the caller keeps the fee. `Err` leaves the registry untouched.
    #[allow(clippy::too_many_arguments)]
    pub fn record_zk_verify(
        &mut self,
        txid: TxId,
        actor: &AccountId,
        height: u64,
        payload: &ZkVerifyPayload,
        ctx: &ZkBindingContext,
        budget: &mut ZkBlockBudget,
        verifier: &dyn ZkVerifier,
    ) -> Result<ZkOutcome, RegistryError> {
        self.zk_gate(height)?;
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        self.processed.insert(txid);
        self.last_height = Some(height);
        let outcome = self.zk_outcome(txid, actor, height, payload, ctx, budget, verifier);
        if let ZkOutcome::Verified(receipt) = &outcome {
            if let Some(nullifier) = self.zk_programs.get(&payload.program_id).and_then(|p| {
                p.ext
                    .statement_nullifier(&payload.program_id, &payload.public_inputs)
            }) {
                self.zk_statements.insert(nullifier);
            }
            self.zk_receipts.push(receipt.clone());
        }
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    fn zk_outcome(
        &self,
        txid: TxId,
        actor: &AccountId,
        height: u64,
        payload: &ZkVerifyPayload,
        ctx: &ZkBindingContext,
        budget: &mut ZkBlockBudget,
        verifier: &dyn ZkVerifier,
    ) -> ZkOutcome {
        use ZkRejectReason as R;
        let reject = ZkOutcome::Rejected;
        if height > payload.expiry {
            return reject(R::Expired);
        }
        let Some(program) = self.zk_programs.get(&payload.program_id) else {
            return reject(R::UnknownProgram);
        };
        if payload.system != program.system.code() {
            return reject(R::SystemMismatch);
        }
        if payload.proof.len() > MAX_ZK_TX_PROOF_BYTES {
            return reject(R::OversizeProof);
        }
        if payload.public_inputs.len() != program.public_input_layout as usize {
            return reject(R::PublicInputCount);
        }
        if self.zk_receipts.len() >= MAX_ZK_RECEIPTS {
            return reject(R::ReceiptsExhausted);
        }
        let binding = binding_element(ctx, actor, payload.expiry, &payload.program_id);
        if payload.public_inputs.first() != Some(&binding) {
            return reject(R::BindingMismatch);
        }
        if !program.ext.pins_hold(&payload.public_inputs) {
            return reject(R::InitialStatePin);
        }
        if program
            .ext
            .statement_nullifier(&program.program_id, &payload.public_inputs)
            .is_some_and(|n| self.zk_statements.contains(&n))
        {
            return reject(R::StatementConsumed);
        }
        let Some((num_steps, proof)) = split_proof_envelope(&payload.proof) else {
            return reject(R::ProofEnvelope);
        };
        if let Err(error) = budget.charge(payload.proof.len(), program.max_verify_ms) {
            return reject(match error {
                ZkBudgetError::Count => R::BudgetCount,
                ZkBudgetError::ProofBytes => R::BudgetProofBytes,
                ZkBudgetError::VerifyMs => R::BudgetVerifyMs,
            });
        }
        let hash = public_inputs_hash(&payload.public_inputs);
        match verifier.verify(
            program.system,
            &program.key_bytes,
            num_steps,
            &payload.public_inputs,
            proof,
        ) {
            Err(error) => reject(R::Verifier(error)),
            Ok(statement) if statement.public_inputs_hash != hash => reject(R::StatementMismatch),
            Ok(_) => match program.effect {
                ZkEffect::StatementReceipt => ZkOutcome::Verified(StatementReceipt {
                    program_id: program.program_id,
                    public_inputs_hash: hash,
                    sender: actor.clone(),
                    height,
                    txid,
                }),
            },
        }
    }

    /// Snapshot v2 tail: fee policy, type-36 activation, programs, receipts. `extended` (v3) adds
    /// each program's extension after its fields and the consumed statement keys after the
    /// receipts.
    pub(super) fn put_zk_section(
        &self,
        out: &mut Vec<u8>,
        extended: bool,
    ) -> Result<(), RegistrySnapshotError> {
        let fee = self
            .zk_fee
            .as_ref()
            .ok_or_else(|| err("zk policy absent"))?;
        out.extend_from_slice(&fee.property.get().to_be_bytes());
        out.extend_from_slice(&fee.amount_atoms.to_be_bytes());
        put_account(out, &fee.sink)?;
        match &self.zk_activation {
            None => out.push(0),
            Some(a) => {
                out.push(1);
                out.extend_from_slice(&a.height.to_be_bytes());
                out.extend_from_slice(&a.code_hash);
            }
        }
        put_u32(out, self.zk_programs.len())?;
        for p in self.zk_programs.values() {
            out.push(p.system.code());
            out.extend_from_slice(&p.program_id);
            put_u32(out, p.key_bytes.len())?;
            out.extend_from_slice(&p.key_bytes);
            out.extend_from_slice(&p.public_input_layout.to_be_bytes());
            out.push(p.effect.code());
            out.extend_from_slice(&p.verifier_version.to_be_bytes());
            out.extend_from_slice(&p.max_verify_ms.to_be_bytes());
            if extended {
                p.ext.encode_into(out);
            }
        }
        put_u32(out, self.zk_receipts.len())?;
        for r in &self.zk_receipts {
            out.extend_from_slice(&r.program_id);
            out.extend_from_slice(&r.public_inputs_hash);
            put_account(out, &r.sender)?;
            out.extend_from_slice(&r.height.to_be_bytes());
            out.extend_from_slice(&r.txid.as_bytes());
        }
        if extended {
            put_u32(out, self.zk_statements.len())?;
            for nullifier in &self.zk_statements {
                out.extend_from_slice(nullifier);
            }
        }
        Ok(())
    }

    pub(super) fn read_zk_section(
        &mut self,
        r: &mut Cursor<'_>,
        extended: bool,
    ) -> Result<(), RegistrySnapshotError> {
        let property = PropertyId::try_from(r.u32().map_err(|_| err("zk fee property"))?)
            .map_err(|_| err("zk fee property"))?;
        let amount_atoms = r.u128().map_err(|_| err("zk fee amount"))?;
        let sink = read_account(r)?;
        self.zk_fee = Some(ZkFeePolicy {
            property,
            amount_atoms,
            sink,
        });
        if read_flag(r)? {
            let height = r.u64().map_err(|_| err("zk activation height"))?;
            let code_hash = r.fixed::<32>().map_err(|_| err("zk activation hash"))?;
            if height == 0 {
                return Err(err("invalid zk activation"));
            }
            self.zk_activation = Some(Activation { height, code_hash });
        }
        let programs = read_count(r)?;
        if programs > MAX_ZK_PROGRAMS {
            return Err(err("zk program count exceeds limit"));
        }
        for _ in 0..programs {
            let system = ZkSystem::from_code(r.u8().map_err(|_| err("zk system"))?)
                .ok_or_else(|| err("zk system"))?;
            let program_id = r.fixed::<32>().map_err(|_| err("zk program id"))?;
            let key_len = r.u32().map_err(|_| err("zk key length"))? as usize;
            if key_len > MAX_ZK_KEY_BYTES {
                return Err(err("zk key too long"));
            }
            let key_bytes = r.take(key_len).map_err(|_| err("zk key"))?.to_vec();
            let public_input_layout = r.u32().map_err(|_| err("zk layout"))?;
            let effect = ZkEffect::from_code(r.u8().map_err(|_| err("zk effect"))?)
                .ok_or_else(|| err("zk effect"))?;
            let verifier_version = r.u32().map_err(|_| err("zk verifier version"))?;
            let max_verify_ms = r.u32().map_err(|_| err("zk max verify ms"))?;
            let ext = if extended {
                read_zk_ext(r)?
            } else {
                ZkProgramExt::default()
            };
            let program = ZkProgram {
                system,
                program_id,
                key_bytes,
                public_input_layout,
                effect,
                verifier_version,
                max_verify_ms,
                ext,
            };
            self.register_zk_program(program)
                .map_err(|_| err("invalid zk program"))?;
        }
        let receipts = read_count(r)?;
        if receipts > MAX_ZK_RECEIPTS {
            return Err(err("zk receipt count exceeds limit"));
        }
        for _ in 0..receipts {
            let program_id = r.fixed::<32>().map_err(|_| err("receipt program"))?;
            let public_inputs_hash = r.fixed::<32>().map_err(|_| err("receipt hash"))?;
            let sender = read_account(r)?;
            let height = r.u64().map_err(|_| err("receipt height"))?;
            let txid = TxId::from_bytes(r.fixed::<32>().map_err(|_| err("receipt txid"))?);
            if height == 0 || !self.zk_programs.contains_key(&program_id) {
                return Err(err("invalid zk receipt"));
            }
            self.zk_receipts.push(StatementReceipt {
                program_id,
                public_inputs_hash,
                sender,
                height,
                txid,
            });
        }
        if extended {
            let statements = read_count(r)?;
            if statements > self.zk_receipts.len() {
                return Err(err("zk statement count exceeds receipts"));
            }
            for _ in 0..statements {
                let nullifier = r.fixed::<32>().map_err(|_| err("zk statement"))?;
                // Strictly ascending: the canonical BTreeSet order, no duplicates.
                if self
                    .zk_statements
                    .last()
                    .is_some_and(|prior| prior >= &nullifier)
                {
                    return Err(err("noncanonical zk statements"));
                }
                self.zk_statements.insert(nullifier);
            }
        }
        Ok(())
    }

    /// Cross-checks run after the whole snapshot is read.
    pub(super) fn zk_history_consistent(&self, latest: u64) -> bool {
        self.zk_activation.is_none_or(|a| a.height <= latest)
            && self
                .zk_receipts
                .iter()
                .all(|r| r.height <= latest && self.processed.contains(&r.txid))
            && self
                .zk_receipts
                .windows(2)
                .all(|w| w[0].height <= w[1].height)
            && self.zk_slot01_vaults.values().all(|v| {
                v.created_height <= latest
                    && v.last_settle_height
                        .is_none_or(|h| h >= v.created_height && h <= latest)
            })
            && self.zk_slot02_escrows.values().all(|e| {
                e.created_height <= latest
                    && e.last_settle_height
                        .is_none_or(|h| h >= e.created_height && h <= latest)
            })
            && self.zk_slot04_orders.values().all(|o| {
                o.created_height <= latest
                    && o.accepted_height
                        .is_none_or(|h| h >= o.created_height && h <= latest)
                    && o.settled_height.is_none_or(|h| {
                        h >= o.accepted_height.unwrap_or(o.created_height) && h <= latest
                    })
            })
            && self.zk_slot05_challenges.values().all(|c| {
                c.created_height <= latest
                    && c.closed_height
                        .is_none_or(|h| h >= c.created_height && h <= latest)
            })
            && self.zk_slot05_claims.values().all(|cl| cl.claimed_height <= latest)
    }

    // -----------------------------------------------------------------------
    // Native Slot 0x01 Keccak-WHIR Vaults (Types 39/40)
    // -----------------------------------------------------------------------

    pub fn zk_slot01_vault(&self, vault_id: &[u8; 32]) -> Option<&crate::zk_slot01::ZkSlot01Vault> {
        self.zk_slot01_vaults.get(vault_id)
    }

    pub fn zk_slot01_vault_by_seq_id(
        &self,
        seq_id: u32,
    ) -> Option<&crate::zk_slot01::ZkSlot01Vault> {
        if seq_id == 0 {
            return None;
        }
        let id = self.zk_slot01_vault_seq_index.get(&seq_id)?;
        self.zk_slot01_vaults.get(id)
    }

    pub fn next_zk_slot01_vault_seq_id(&self) -> u32 {
        self.next_vault_seq_id
    }

    pub fn zk_slot01_vaults(&self) -> &BTreeMap<[u8; 32], crate::zk_slot01::ZkSlot01Vault> {
        &self.zk_slot01_vaults
    }

    pub fn zk_slot01_vault_count(&self) -> usize {
        self.zk_slot01_vaults.len()
    }

    pub fn has_zk_slot01_vaults(&self) -> bool {
        !self.zk_slot01_vaults.is_empty()
    }

    /// True when `zk_slot01_vaults`, `zk_slot01_vault_seq_index`, and `next_vault_seq_id` are in
    /// exact 1:1 correspondence.
    pub(crate) fn zk_slot01_index_consistent(&self) -> bool {
        if self.next_vault_seq_id == 0
            || self.zk_slot01_vault_seq_index.len() != self.zk_slot01_vaults.len()
        {
            return false;
        }
        let max_seq = self
            .zk_slot01_vault_seq_index
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0);
        if self.next_vault_seq_id <= max_seq {
            return false;
        }
        self.zk_slot01_vaults.iter().all(|(vid, v)| {
            v.seq_id != 0
                && v.seq_id < self.next_vault_seq_id
                && v.vault_id == *vid
                && self.zk_slot01_vault_seq_index.get(&v.seq_id) == Some(vid)
        })
    }

    /// Resolves either a collision-free sequential `vault_seq_id: u32` or a full 32-byte
    /// `vault_id` against the vault registry.
    pub fn resolve_zk_slot01_vault(
        &self,
        reference: &crate::zk_slot01::VaultIdRef,
    ) -> Option<&crate::zk_slot01::ZkSlot01Vault> {
        use crate::zk_slot01::VaultIdRef;
        match reference {
            VaultIdRef::SeqId(seq_id) => self.zk_slot01_vault_by_seq_id(*seq_id),
            VaultIdRef::Full(id) => self.zk_slot01_vaults.get(id),
        }
    }

    /// Records a newly locked Slot 0x01 vault (`ZK_VAULT_CREATE`, type 39), assigning the next
    /// monotonic `seq_id` (`1..=u32::MAX`) and indexing it 1:1 with `vault_id`.
    /// Caller must have already transferred `vault.balance` from `vault.creator` into
    /// `~zkv:<vault_id_hex>` on a staged clone.
    pub(crate) fn record_zk_slot01_vault_create(
        &mut self,
        txid: TxId,
        height: u64,
        mut vault: crate::zk_slot01::ZkSlot01Vault,
    ) -> Result<u32, RegistryError> {
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        if vault.slot_id != crate::zk_slot01::SLOT01_ID {
            return Err(RegistryError::InvalidZkVaultSlot(vault.slot_id));
        }
        if vault.creator.as_str().starts_with('~')
            || vault.balance == 0
            || vault.nonce != 0
            || vault.created_height != height
            || vault.last_settle_height.is_some()
        {
            return Err(RegistryError::InvalidField("zk slot01 vault"));
        }
        if self.zk_slot01_vaults.contains_key(&vault.vault_id) {
            return Err(RegistryError::DuplicateZkVault);
        }
        if self.zk_slot01_vaults.len() >= crate::zk_slot01::MAX_SLOT01_VAULTS {
            return Err(RegistryError::ZkRegistryFull);
        }
        let seq_id = self.next_vault_seq_id;
        if seq_id == 0 {
            return Err(RegistryError::IdExhausted);
        }
        let next_seq = seq_id.checked_add(1).ok_or(RegistryError::IdExhausted)?;
        if self.zk_slot01_vault_seq_index.contains_key(&seq_id) {
            return Err(RegistryError::DuplicateZkVault);
        }
        vault.seq_id = seq_id;
        let vault_id = vault.vault_id;
        self.processed.insert(txid);
        self.last_height = Some(height);
        self.next_vault_seq_id = next_seq;
        self.zk_slot01_vault_seq_index.insert(seq_id, vault_id);
        self.zk_slot01_vaults.insert(vault_id, vault);
        Ok(seq_id)
    }

    /// Records a verified Slot 0x01 settlement (`ZK_SETTLE`, type 40): deducts `total_payout`
    /// from `vault.balance` and increments `vault.nonce` to `nonce`.
    pub(crate) fn record_zk_slot01_vault_settle(
        &mut self,
        txid: TxId,
        height: u64,
        vault_id: [u8; 32],
        nonce: u64,
        total_payout: u64,
    ) -> Result<(), RegistryError> {
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        if total_payout == 0 {
            return Err(RegistryError::InvalidField("zk slot01 total payout"));
        }
        let vault = self
            .zk_slot01_vaults
            .get_mut(&vault_id)
            .ok_or(RegistryError::UnknownZkVault)?;
        if vault.slot_id != crate::zk_slot01::SLOT01_ID {
            return Err(RegistryError::InvalidZkVaultSlot(vault.slot_id));
        }
        let expected_nonce = vault
            .nonce
            .checked_add(1)
            .ok_or(RegistryError::IdExhausted)?;
        if nonce != expected_nonce {
            return Err(RegistryError::InvalidZkVaultNonce {
                expected: expected_nonce,
                got: nonce,
            });
        }
        let remaining = vault
            .balance
            .checked_sub(total_payout)
            .ok_or(RegistryError::InsufficientZkVaultBalance)?;
        if height < vault.created_height {
            return Err(RegistryError::HeightRegression);
        }
        vault.balance = remaining;
        vault.nonce = nonce;
        vault.last_settle_height = Some(height);
        self.processed.insert(txid);
        self.last_height = Some(height);
        Ok(())
    }

    pub(super) fn put_slot01_vaults(&self, out: &mut Vec<u8>) -> Result<(), RegistrySnapshotError> {
        out.extend_from_slice(&self.next_vault_seq_id.to_be_bytes());
        put_u32(out, self.zk_slot01_vaults.len())?;
        for v in self.zk_slot01_vaults.values() {
            out.extend_from_slice(&v.seq_id.to_be_bytes());
            out.extend_from_slice(&v.vault_id);
            put_account(out, &v.creator)?;
            out.extend_from_slice(&v.property_id.get().to_be_bytes());
            out.extend_from_slice(&v.balance.to_be_bytes());
            out.extend_from_slice(&v.nonce.to_be_bytes());
            out.push(v.slot_id);
            out.extend_from_slice(&v.vk_hash);
            out.extend_from_slice(&v.created_height.to_be_bytes());
            put_optional_height(out, v.last_settle_height);
        }
        Ok(())
    }

    pub(super) fn read_slot01_vaults(
        &mut self,
        r: &mut Cursor<'_>,
    ) -> Result<(), RegistrySnapshotError> {
        let next_vault_seq_id = r.u32().map_err(|_| err("zk slot01 next seq id"))?;
        if next_vault_seq_id == 0 {
            return Err(err("zero next vault seq id"));
        }
        let count = read_count(r)?;
        if count > crate::zk_slot01::MAX_SLOT01_VAULTS || (count == 0 && next_vault_seq_id == 1) {
            return Err(err("zk slot01 vault count"));
        }
        let mut last_id: Option<[u8; 32]> = None;
        for _ in 0..count {
            let seq_id = r.u32().map_err(|_| err("zk slot01 seq id"))?;
            if seq_id == 0 || seq_id >= next_vault_seq_id {
                return Err(err("invalid zk slot01 seq id"));
            }
            let vault_id = r.fixed::<32>().map_err(|_| err("zk slot01 vault id"))?;
            if last_id.is_some_and(|prior| prior >= vault_id) {
                return Err(err("noncanonical zk slot01 vaults"));
            }
            let creator = read_account(r)?;
            if creator.as_str().starts_with('~') {
                return Err(err("reserved zk slot01 vault creator"));
            }
            let property_id = PropertyId::try_from(r.u32().map_err(|_| err("zk slot01 property"))?)
                .map_err(|_| err("zk slot01 property"))?;
            let balance = r.u64().map_err(|_| err("zk slot01 balance"))?;
            let nonce = r.u64().map_err(|_| err("zk slot01 nonce"))?;
            let slot_id = r.u8().map_err(|_| err("zk slot01 slot id"))?;
            if slot_id != crate::zk_slot01::SLOT01_ID {
                return Err(err("invalid zk slot01 slot id"));
            }
            let vk_hash = r.fixed::<32>().map_err(|_| err("zk slot01 vk hash"))?;
            let created_height = r.u64().map_err(|_| err("zk slot01 created height"))?;
            let last_settle_height = read_optional_height(r)?;
            if created_height == 0
                || (nonce > 0) != last_settle_height.is_some()
                || last_settle_height.is_some_and(|h| h < created_height)
            {
                return Err(err("invalid zk slot01 vault history"));
            }
            if self
                .zk_slot01_vault_seq_index
                .insert(seq_id, vault_id)
                .is_some()
            {
                return Err(err("duplicate zk slot01 seq id"));
            }
            self.zk_slot01_vaults.insert(
                vault_id,
                crate::zk_slot01::ZkSlot01Vault {
                    seq_id,
                    vault_id,
                    creator,
                    property_id,
                    balance,
                    nonce,
                    slot_id,
                    vk_hash,
                    created_height,
                    last_settle_height,
                },
            );
            last_id = Some(vault_id);
        }
        let max_seq = self
            .zk_slot01_vault_seq_index
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0);
        if next_vault_seq_id <= max_seq
            || self.zk_slot01_vault_seq_index.len() != self.zk_slot01_vaults.len()
        {
            return Err(err("noncanonical next vault seq id"));
        }
        self.next_vault_seq_id = next_vault_seq_id;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Native Slot 0x02 FlashProve Metered Serving Escrows (Types 41/42)
    // -----------------------------------------------------------------------

    pub fn zk_slot02_escrow(
        &self,
        escrow_id: &[u8; 32],
    ) -> Option<&crate::zk_slot02::ZkSlot02Escrow> {
        self.zk_slot02_escrows.get(escrow_id)
    }

    pub fn zk_slot02_escrow_by_seq_id(
        &self,
        seq_id: u32,
    ) -> Option<&crate::zk_slot02::ZkSlot02Escrow> {
        if seq_id == 0 {
            return None;
        }
        let id = self.zk_slot02_escrow_seq_index.get(&seq_id)?;
        self.zk_slot02_escrows.get(id)
    }

    pub fn next_zk_slot02_escrow_seq_id(&self) -> u32 {
        self.next_escrow_seq_id
    }

    pub fn zk_slot02_escrows(&self) -> &BTreeMap<[u8; 32], crate::zk_slot02::ZkSlot02Escrow> {
        &self.zk_slot02_escrows
    }

    pub fn zk_slot02_escrow_count(&self) -> usize {
        self.zk_slot02_escrows.len()
    }

    pub fn resolve_zk_slot02_escrow(
        &self,
        reference: &crate::zk_slot02::EscrowIdRef,
    ) -> Option<&crate::zk_slot02::ZkSlot02Escrow> {
        use crate::zk_slot02::EscrowIdRef;
        match reference {
            EscrowIdRef::SeqId(seq_id) => self.zk_slot02_escrow_by_seq_id(*seq_id),
            EscrowIdRef::Full(id) => self.zk_slot02_escrows.get(id),
        }
    }

    pub(crate) fn zk_slot02_index_consistent(&self) -> bool {
        if self.next_escrow_seq_id == 0
            || self.zk_slot02_escrow_seq_index.len() != self.zk_slot02_escrows.len()
        {
            return false;
        }
        let max_seq = self
            .zk_slot02_escrow_seq_index
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0);
        if self.next_escrow_seq_id <= max_seq {
            return false;
        }
        self.zk_slot02_escrows.iter().all(|(eid, e)| {
            e.seq_id != 0
                && e.seq_id < self.next_escrow_seq_id
                && e.escrow_id == *eid
                && self.zk_slot02_escrow_seq_index.get(&e.seq_id) == Some(eid)
        })
    }

    pub(crate) fn record_zk_slot02_escrow_create(
        &mut self,
        txid: TxId,
        height: u64,
        mut escrow: crate::zk_slot02::ZkSlot02Escrow,
    ) -> Result<u32, RegistryError> {
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        if !crate::zk_slot02::is_metered_serve_slot(escrow.slot_id) {
            return Err(RegistryError::InvalidZkEscrowSlot(escrow.slot_id));
        }
        if escrow.creator.as_str().starts_with('~')
            || escrow.balance == 0
            || escrow.nonce != 0
            || escrow.total_tokens_served != 0
            || !escrow.spent_request_hashes.is_empty()
            || escrow.created_height != height
            || escrow.last_settle_height.is_some()
        {
            return Err(RegistryError::InvalidField("zk slot02 escrow"));
        }
        if self.zk_slot02_escrows.contains_key(&escrow.escrow_id) {
            return Err(RegistryError::DuplicateZkEscrow);
        }
        if self.zk_slot02_escrows.len() >= crate::zk_slot02::MAX_SLOT02_ESCROWS {
            return Err(RegistryError::ZkRegistryFull);
        }
        let seq_id = self.next_escrow_seq_id;
        if seq_id == 0 {
            return Err(RegistryError::IdExhausted);
        }
        let next_seq = seq_id.checked_add(1).ok_or(RegistryError::IdExhausted)?;
        if self.zk_slot02_escrow_seq_index.contains_key(&seq_id) {
            return Err(RegistryError::DuplicateZkEscrow);
        }
        escrow.seq_id = seq_id;
        let escrow_id = escrow.escrow_id;
        self.processed.insert(txid);
        self.last_height = Some(height);
        self.next_escrow_seq_id = next_seq;
        self.zk_slot02_escrow_seq_index.insert(seq_id, escrow_id);
        self.zk_slot02_escrows.insert(escrow_id, escrow);
        Ok(seq_id)
    }

    pub(crate) fn record_zk_slot02_escrow_settle(
        &mut self,
        txid: TxId,
        height: u64,
        escrow_id: [u8; 32],
        nonce: u64,
        settlement: &crate::zk_slot02::Slot02Settlement,
    ) -> Result<(), RegistryError> {
        let verified_reply_tokens = settlement.verified_reply_tokens;
        let total_payout = settlement.total_payout;
        let request_digests = &settlement.request_digests;
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        if verified_reply_tokens == 0 || total_payout == 0 || request_digests.is_empty() {
            return Err(RegistryError::InvalidField("zk slot02 settle"));
        }
        let escrow = self
            .zk_slot02_escrows
            .get_mut(&escrow_id)
            .ok_or(RegistryError::UnknownZkEscrow)?;
        if !crate::zk_slot02::is_metered_serve_slot(escrow.slot_id) {
            return Err(RegistryError::InvalidZkEscrowSlot(escrow.slot_id));
        }
        let expected_nonce = escrow
            .nonce
            .checked_add(1)
            .ok_or(RegistryError::IdExhausted)?;
        if nonce != expected_nonce {
            return Err(RegistryError::InvalidZkEscrowNonce {
                expected: expected_nonce,
                got: nonce,
            });
        }
        let remaining = escrow
            .balance
            .checked_sub(total_payout)
            .ok_or(RegistryError::InsufficientZkEscrowBalance)?;
        let next_tokens = escrow
            .total_tokens_served
            .checked_add(verified_reply_tokens)
            .ok_or(RegistryError::IdExhausted)?;
        if height < escrow.created_height {
            return Err(RegistryError::HeightRegression);
        }
        if escrow
            .spent_request_hashes
            .len()
            .saturating_add(request_digests.len())
            > crate::zk_slot02::MAX_SLOT02_SPENT_REQUESTS_PER_ESCROW
        {
            return Err(RegistryError::ZkRegistryFull);
        }
        let mut seen_new = BTreeSet::new();
        for &d in request_digests {
            if escrow.spent_request_hashes.contains(&d) || !seen_new.insert(d) {
                return Err(RegistryError::SpentRequestReplay);
            }
        }
        escrow.balance = remaining;
        escrow.nonce = nonce;
        escrow.total_tokens_served = next_tokens;
        escrow.spent_request_hashes.extend(seen_new);
        escrow.last_settle_height = Some(height);
        self.processed.insert(txid);
        self.last_height = Some(height);
        Ok(())
    }

    pub(super) fn put_slot02_escrows(
        &self,
        out: &mut Vec<u8>,
    ) -> Result<(), RegistrySnapshotError> {
        out.extend_from_slice(&self.next_escrow_seq_id.to_be_bytes());
        put_u32(out, self.zk_slot02_escrows.len())?;
        for e in self.zk_slot02_escrows.values() {
            out.extend_from_slice(&e.seq_id.to_be_bytes());
            out.extend_from_slice(&e.escrow_id);
            put_account(out, &e.creator)?;
            out.extend_from_slice(&e.property_id.get().to_be_bytes());
            out.extend_from_slice(&e.balance.to_be_bytes());
            out.extend_from_slice(&e.nonce.to_be_bytes());
            out.push(e.slot_id);
            out.extend_from_slice(&e.policy_hash);
            out.extend_from_slice(&e.total_tokens_served.to_be_bytes());
            put_u32(out, e.spent_request_hashes.len())?;
            for d in &e.spent_request_hashes {
                out.extend_from_slice(d);
            }
            out.extend_from_slice(&e.created_height.to_be_bytes());
            put_optional_height(out, e.last_settle_height);
        }
        Ok(())
    }

    pub(super) fn read_slot02_escrows(
        &mut self,
        r: &mut Cursor<'_>,
    ) -> Result<(), RegistrySnapshotError> {
        let next_escrow_seq_id = r.u32().map_err(|_| err("zk slot02 next seq id"))?;
        if next_escrow_seq_id == 0 {
            return Err(err("zero next escrow seq id"));
        }
        let count = read_count(r)?;
        if count > crate::zk_slot02::MAX_SLOT02_ESCROWS || (count == 0 && next_escrow_seq_id == 1) {
            return Err(err("zk slot02 escrow count"));
        }
        let mut last_id: Option<[u8; 32]> = None;
        for _ in 0..count {
            let seq_id = r.u32().map_err(|_| err("zk slot02 seq id"))?;
            if seq_id == 0 || seq_id >= next_escrow_seq_id {
                return Err(err("invalid zk slot02 seq id"));
            }
            let escrow_id = r.fixed::<32>().map_err(|_| err("zk slot02 escrow id"))?;
            if last_id.is_some_and(|prior| prior >= escrow_id) {
                return Err(err("noncanonical zk slot02 escrows"));
            }
            let creator = read_account(r)?;
            if creator.as_str().starts_with('~') {
                return Err(err("reserved zk slot02 escrow creator"));
            }
            let property_id = PropertyId::try_from(r.u32().map_err(|_| err("zk slot02 property"))?)
                .map_err(|_| err("zk slot02 property"))?;
            let balance = r.u64().map_err(|_| err("zk slot02 balance"))?;
            let nonce = r.u64().map_err(|_| err("zk slot02 nonce"))?;
            let slot_id = r.u8().map_err(|_| err("zk slot02 slot id"))?;
            if !crate::zk_slot02::is_metered_serve_slot(slot_id) {
                return Err(err("invalid zk slot02 slot id"));
            }
            let policy_hash = r.fixed::<32>().map_err(|_| err("zk slot02 policy hash"))?;
            let total_tokens_served = r.u64().map_err(|_| err("zk slot02 total tokens"))?;
            let spent_count = read_count(r)?;
            if spent_count > crate::zk_slot02::MAX_SLOT02_SPENT_REQUESTS_PER_ESCROW {
                return Err(err("zk slot02 spent count"));
            }
            let mut spent_request_hashes = BTreeSet::new();
            for _ in 0..spent_count {
                let d = r.fixed::<32>().map_err(|_| err("zk slot02 spent digest"))?;
                if spent_request_hashes.last().is_some_and(|prior| prior >= &d) {
                    return Err(err("noncanonical zk slot02 spent digests"));
                }
                spent_request_hashes.insert(d);
            }
            let created_height = r.u64().map_err(|_| err("zk slot02 created height"))?;
            let last_settle_height = read_optional_height(r)?;
            if created_height == 0
                || (nonce > 0) != last_settle_height.is_some()
                || (nonce == 0 && (total_tokens_served > 0 || !spent_request_hashes.is_empty()))
                || last_settle_height.is_some_and(|h| h < created_height)
            {
                return Err(err("invalid zk slot02 escrow history"));
            }
            if self
                .zk_slot02_escrow_seq_index
                .insert(seq_id, escrow_id)
                .is_some()
            {
                return Err(err("duplicate zk slot02 seq id"));
            }
            self.zk_slot02_escrows.insert(
                escrow_id,
                crate::zk_slot02::ZkSlot02Escrow {
                    seq_id,
                    escrow_id,
                    creator,
                    property_id,
                    balance,
                    nonce,
                    slot_id,
                    policy_hash,
                    total_tokens_served,
                    spent_request_hashes,
                    created_height,
                    last_settle_height,
                },
            );
            last_id = Some(escrow_id);
        }
        let max_seq = self
            .zk_slot02_escrow_seq_index
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0);
        if next_escrow_seq_id <= max_seq
            || self.zk_slot02_escrow_seq_index.len() != self.zk_slot02_escrows.len()
        {
            return Err(err("noncanonical next escrow seq id"));
        }
        self.next_escrow_seq_id = next_escrow_seq_id;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Native Slot 0x04 Bonded Pure-BTC Payment Orders (Types 43-47: 0x2b..=0x2f)
    // -----------------------------------------------------------------------

    pub fn zk_slot04_order(
        &self,
        order_id: &[u8; 32],
    ) -> Option<&crate::zk_slot04::ZkSlot04BtcOrder> {
        self.zk_slot04_orders.get(order_id)
    }

    pub fn zk_slot04_order_by_seq_id(
        &self,
        seq_id: u32,
    ) -> Option<&crate::zk_slot04::ZkSlot04BtcOrder> {
        if seq_id == 0 {
            return None;
        }
        let id = self.zk_slot04_order_seq_index.get(&seq_id)?;
        self.zk_slot04_orders.get(id)
    }

    pub fn next_zk_slot04_order_seq_id(&self) -> u32 {
        self.next_btc_order_seq_id
    }

    pub fn zk_slot04_orders(&self) -> &BTreeMap<[u8; 32], crate::zk_slot04::ZkSlot04BtcOrder> {
        &self.zk_slot04_orders
    }

    pub fn zk_slot04_order_count(&self) -> usize {
        self.zk_slot04_orders.len()
    }

    pub fn zk_slot04_consumed_nullifiers(&self) -> &BTreeSet<[u8; 32]> {
        &self.zk_slot04_consumed_nullifiers
    }

    pub fn zk_slot04_nullifier_consumed(&self, nullifier: &[u8; 32]) -> bool {
        self.zk_slot04_consumed_nullifiers.contains(nullifier)
    }

    pub fn resolve_zk_slot04_order(
        &self,
        reference: &crate::zk_slot04::OrderIdRef,
    ) -> Option<&crate::zk_slot04::ZkSlot04BtcOrder> {
        use crate::zk_slot04::OrderIdRef;
        match reference {
            OrderIdRef::SeqId(seq_id) => self.zk_slot04_order_by_seq_id(*seq_id),
            OrderIdRef::Full(id) => self.zk_slot04_orders.get(id),
        }
    }

    pub(crate) fn zk_slot04_index_consistent(&self) -> bool {
        use crate::zk_slot04::BtcOrderStatus;
        if self.next_btc_order_seq_id == 0
            || self.zk_slot04_order_seq_index.len() != self.zk_slot04_orders.len()
        {
            return false;
        }
        let max_seq = self
            .zk_slot04_order_seq_index
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0);
        if self.next_btc_order_seq_id <= max_seq {
            return false;
        }
        let mut zk_settled_count = 0usize;
        for (oid, o) in &self.zk_slot04_orders {
            if o.seq_id == 0
                || o.seq_id >= self.next_btc_order_seq_id
                || o.order_id != *oid
                || self.zk_slot04_order_seq_index.get(&o.seq_id) != Some(oid)
            {
                return false;
            }
            if o.status == BtcOrderStatus::SettledZkProof {
                let Some(n) = o.payment_nullifier else {
                    return false;
                };
                if !self.zk_slot04_consumed_nullifiers.contains(&n) {
                    return false;
                }
                zk_settled_count += 1;
            } else if o.payment_nullifier.is_some() {
                return false;
            }
        }
        zk_settled_count == self.zk_slot04_consumed_nullifiers.len()
    }

    pub(crate) fn record_zk_slot04_order_create(
        &mut self,
        txid: TxId,
        height: u64,
        mut order: crate::zk_slot04::ZkSlot04BtcOrder,
    ) -> Result<u32, RegistryError> {
        use crate::zk_slot04::{BtcOrderStatus, MAX_SLOT04_ORDERS, SLOT04_ID};
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        if order.slot_id != SLOT04_ID {
            return Err(RegistryError::InvalidZkBtcOrderSlot(order.slot_id));
        }
        if order.seller.as_str().starts_with('~')
            || order.sale_amount == 0
            || order.bond_amount == 0
            || order.expiry_height <= height
            || order.status != BtcOrderStatus::Open
            || order.buyer.is_some()
            || order.accepted_height.is_some()
            || order.created_height != height
            || order.settled_height.is_some()
            || order.payment_nullifier.is_some()
            || order.bond_slashed_atoms != 0
        {
            return Err(RegistryError::InvalidField("zk slot04 order"));
        }
        if self.zk_slot04_orders.contains_key(&order.order_id) {
            return Err(RegistryError::DuplicateZkBtcOrder);
        }
        if self.zk_slot04_orders.len() >= MAX_SLOT04_ORDERS {
            return Err(RegistryError::ZkRegistryFull);
        }
        let seq_id = self.next_btc_order_seq_id;
        if seq_id == 0 {
            return Err(RegistryError::IdExhausted);
        }
        let next_seq = seq_id.checked_add(1).ok_or(RegistryError::IdExhausted)?;
        if self.zk_slot04_order_seq_index.contains_key(&seq_id) {
            return Err(RegistryError::DuplicateZkBtcOrder);
        }
        order.seq_id = seq_id;
        let order_id = order.order_id;
        self.processed.insert(txid);
        self.last_height = Some(height);
        self.next_btc_order_seq_id = next_seq;
        self.zk_slot04_order_seq_index.insert(seq_id, order_id);
        self.zk_slot04_orders.insert(order_id, order);
        Ok(seq_id)
    }

    pub(crate) fn record_zk_slot04_order_accept(
        &mut self,
        txid: TxId,
        height: u64,
        order_id: [u8; 32],
        buyer: AccountId,
    ) -> Result<(), RegistryError> {
        use crate::zk_slot04::{BtcOrderStatus, SLOT04_ID};
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        if buyer.as_str().starts_with('~') {
            return Err(RegistryError::InvalidField("zk slot04 buyer"));
        }
        let order = self
            .zk_slot04_orders
            .get_mut(&order_id)
            .ok_or(RegistryError::UnknownZkBtcOrder)?;
        if order.slot_id != SLOT04_ID {
            return Err(RegistryError::InvalidZkBtcOrderSlot(order.slot_id));
        }
        if order.status != BtcOrderStatus::Open {
            return Err(RegistryError::InvalidZkBtcOrderState);
        }
        if height < order.created_height {
            return Err(RegistryError::HeightRegression);
        }
        if height > order.expiry_height {
            return Err(RegistryError::ZkBtcOrderExpired);
        }
        if buyer == order.seller {
            return Err(RegistryError::Unauthorized);
        }
        order.status = BtcOrderStatus::Locked;
        order.buyer = Some(buyer);
        order.accepted_height = Some(height);
        self.processed.insert(txid);
        self.last_height = Some(height);
        Ok(())
    }

    pub(crate) fn record_zk_slot04_coop_release(
        &mut self,
        txid: TxId,
        height: u64,
        order_id: [u8; 32],
        actor: &AccountId,
    ) -> Result<(), RegistryError> {
        use crate::zk_slot04::{BtcOrderStatus, SLOT04_ID};
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        let order = self
            .zk_slot04_orders
            .get_mut(&order_id)
            .ok_or(RegistryError::UnknownZkBtcOrder)?;
        if order.slot_id != SLOT04_ID {
            return Err(RegistryError::InvalidZkBtcOrderSlot(order.slot_id));
        }
        if actor != &order.seller {
            return Err(RegistryError::Unauthorized);
        }
        if order.status != BtcOrderStatus::Locked || order.buyer.is_none() {
            return Err(RegistryError::InvalidZkBtcOrderState);
        }
        let anchor = order.accepted_height.unwrap_or(order.created_height);
        if height < anchor {
            return Err(RegistryError::HeightRegression);
        }
        order.status = BtcOrderStatus::SettledCooperative;
        order.settled_height = Some(height);
        order.bond_slashed_atoms = 0;
        self.processed.insert(txid);
        self.last_height = Some(height);
        Ok(())
    }

    pub(crate) fn record_zk_slot04_zk_clear(
        &mut self,
        txid: TxId,
        height: u64,
        order_id: [u8; 32],
        settlement: &crate::zk_slot04::Slot04ClearSettlement,
    ) -> Result<(), RegistryError> {
        use crate::zk_slot04::{BtcOrderStatus, MAX_SLOT04_NULLIFIERS, SLOT04_ID};
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        if self
            .zk_slot04_consumed_nullifiers
            .contains(&settlement.payment_nullifier)
        {
            return Err(RegistryError::ZkBtcNullifierConsumed);
        }
        if self.zk_slot04_consumed_nullifiers.len() >= MAX_SLOT04_NULLIFIERS {
            return Err(RegistryError::ZkRegistryFull);
        }
        let order = self
            .zk_slot04_orders
            .get_mut(&order_id)
            .ok_or(RegistryError::UnknownZkBtcOrder)?;
        if order.slot_id != SLOT04_ID {
            return Err(RegistryError::InvalidZkBtcOrderSlot(order.slot_id));
        }
        if !order.status.is_funded() {
            return Err(RegistryError::InvalidZkBtcOrderState);
        }
        if height > order.expiry_height {
            return Err(RegistryError::ZkBtcOrderExpired);
        }
        let anchor = order.accepted_height.unwrap_or(order.created_height);
        if height < anchor {
            return Err(RegistryError::HeightRegression);
        }
        if settlement.buyer.as_str().starts_with('~') || settlement.buyer == order.seller {
            return Err(RegistryError::InvalidField("zk slot04 buyer"));
        }
        if let Some(locked_buyer) = &order.buyer {
            if locked_buyer != &settlement.buyer {
                return Err(RegistryError::Unauthorized);
            }
        }
        if settlement.sale_amount != order.sale_amount
            || settlement
                .bond_to_buyer
                .checked_add(settlement.bond_to_seller)
                != Some(order.bond_amount)
        {
            return Err(RegistryError::InvalidField("zk slot04 split"));
        }
        order.status = BtcOrderStatus::SettledZkProof;
        order.buyer = Some(settlement.buyer.clone());
        order.settled_height = Some(height);
        order.payment_nullifier = Some(settlement.payment_nullifier);
        order.bond_slashed_atoms = settlement.bond_to_buyer;
        self.zk_slot04_consumed_nullifiers
            .insert(settlement.payment_nullifier);
        self.processed.insert(txid);
        self.last_height = Some(height);
        Ok(())
    }

    pub(crate) fn record_zk_slot04_cancel_or_expire(
        &mut self,
        txid: TxId,
        height: u64,
        order_id: [u8; 32],
        actor: &AccountId,
    ) -> Result<bool, RegistryError> {
        use crate::zk_slot04::{BtcOrderStatus, SLOT04_ID};
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        let order = self
            .zk_slot04_orders
            .get_mut(&order_id)
            .ok_or(RegistryError::UnknownZkBtcOrder)?;
        if order.slot_id != SLOT04_ID {
            return Err(RegistryError::InvalidZkBtcOrderSlot(order.slot_id));
        }
        if actor != &order.seller {
            return Err(RegistryError::Unauthorized);
        }
        let is_expired = match order.status {
            BtcOrderStatus::Open => {
                if height < order.created_height {
                    return Err(RegistryError::HeightRegression);
                }
                order.status = BtcOrderStatus::Canceled;
                false
            }
            BtcOrderStatus::Locked => {
                if height <= order.expiry_height {
                    return Err(RegistryError::ZkBtcOrderNotExpired);
                }
                order.status = BtcOrderStatus::Expired;
                true
            }
            _ => return Err(RegistryError::InvalidZkBtcOrderState),
        };
        order.settled_height = Some(height);
        self.processed.insert(txid);
        self.last_height = Some(height);
        Ok(is_expired)
    }

    pub(super) fn put_slot04_orders(&self, out: &mut Vec<u8>) -> Result<(), RegistrySnapshotError> {
        out.extend_from_slice(&self.next_btc_order_seq_id.to_be_bytes());
        put_u32(out, self.zk_slot04_orders.len())?;
        for o in self.zk_slot04_orders.values() {
            out.extend_from_slice(&o.seq_id.to_be_bytes());
            out.extend_from_slice(&o.order_id);
            put_account(out, &o.seller)?;
            out.extend_from_slice(&o.sale_property_id.get().to_be_bytes());
            out.extend_from_slice(&o.sale_amount.to_be_bytes());
            out.extend_from_slice(&o.bond_property_id.get().to_be_bytes());
            out.extend_from_slice(&o.bond_amount.to_be_bytes());
            out.extend_from_slice(&o.expiry_height.to_be_bytes());
            out.push(o.slot_id);
            out.extend_from_slice(&o.policy_hash);
            out.push(o.status.code());
            match &o.buyer {
                None => out.push(0),
                Some(b) => {
                    out.push(1);
                    put_account(out, b)?;
                }
            }
            put_optional_height(out, o.accepted_height);
            out.extend_from_slice(&o.created_height.to_be_bytes());
            put_optional_height(out, o.settled_height);
            match o.payment_nullifier {
                None => out.push(0),
                Some(n) => {
                    out.push(1);
                    out.extend_from_slice(&n);
                }
            }
            out.extend_from_slice(&o.bond_slashed_atoms.to_be_bytes());
        }
        put_u32(out, self.zk_slot04_consumed_nullifiers.len())?;
        for n in &self.zk_slot04_consumed_nullifiers {
            out.extend_from_slice(n);
        }
        Ok(())
    }

    pub(super) fn read_slot04_orders(
        &mut self,
        r: &mut Cursor<'_>,
    ) -> Result<(), RegistrySnapshotError> {
        use crate::zk_slot04::{
            BtcOrderStatus, ZkSlot04BtcOrder, MAX_SLOT04_NULLIFIERS, MAX_SLOT04_ORDERS, SLOT04_ID,
        };
        let next_btc_order_seq_id = r.u32().map_err(|_| err("zk slot04 next seq id"))?;
        if next_btc_order_seq_id == 0 {
            return Err(err("zero next btc order seq id"));
        }
        let count = read_count(r)?;
        if count > MAX_SLOT04_ORDERS {
            return Err(err("zk slot04 order count"));
        }
        let mut last_id: Option<[u8; 32]> = None;
        for _ in 0..count {
            let seq_id = r.u32().map_err(|_| err("zk slot04 seq id"))?;
            if seq_id == 0 || seq_id >= next_btc_order_seq_id {
                return Err(err("invalid zk slot04 seq id"));
            }
            let order_id = r.fixed::<32>().map_err(|_| err("zk slot04 order id"))?;
            if last_id.is_some_and(|prior| prior >= order_id) {
                return Err(err("noncanonical zk slot04 orders"));
            }
            let seller = read_account(r)?;
            if seller.as_str().starts_with('~') {
                return Err(err("reserved zk slot04 seller"));
            }
            let sale_property_id =
                PropertyId::try_from(r.u32().map_err(|_| err("zk slot04 sale prop"))?)
                    .map_err(|_| err("zk slot04 sale prop"))?;
            let sale_amount = r.u64().map_err(|_| err("zk slot04 sale amount"))?;
            let bond_property_id =
                PropertyId::try_from(r.u32().map_err(|_| err("zk slot04 bond prop"))?)
                    .map_err(|_| err("zk slot04 bond prop"))?;
            let bond_amount = r.u64().map_err(|_| err("zk slot04 bond amount"))?;
            let expiry_height = r.u64().map_err(|_| err("zk slot04 expiry height"))?;
            let slot_id = r.u8().map_err(|_| err("zk slot04 slot id"))?;
            if slot_id != SLOT04_ID || sale_amount == 0 || bond_amount == 0 {
                return Err(err("invalid zk slot04 order params"));
            }
            let policy_hash = r.fixed::<32>().map_err(|_| err("zk slot04 policy hash"))?;
            let status = BtcOrderStatus::from_code(r.u8().map_err(|_| err("zk slot04 status"))?)
                .ok_or_else(|| err("invalid zk slot04 status"))?;
            let buyer = if read_flag(r)? {
                let b = read_account(r)?;
                if b.as_str().starts_with('~') || b == seller {
                    return Err(err("invalid zk slot04 buyer"));
                }
                Some(b)
            } else {
                None
            };
            let accepted_height = read_optional_height(r)?;
            let created_height = r.u64().map_err(|_| err("zk slot04 created height"))?;
            let settled_height = read_optional_height(r)?;
            let payment_nullifier = if read_flag(r)? {
                Some(r.fixed::<32>().map_err(|_| err("zk slot04 nullifier"))?)
            } else {
                None
            };
            let bond_slashed_atoms = r.u64().map_err(|_| err("zk slot04 bond slashed"))?;

            if created_height == 0
                || expiry_height <= created_height
                || bond_slashed_atoms > bond_amount
            {
                return Err(err("invalid zk slot04 order bounds"));
            }
            let valid_state = match status {
                BtcOrderStatus::Open => {
                    buyer.is_none()
                        && accepted_height.is_none()
                        && settled_height.is_none()
                        && payment_nullifier.is_none()
                        && bond_slashed_atoms == 0
                }
                BtcOrderStatus::Locked => {
                    buyer.is_some()
                        && accepted_height
                            .is_some_and(|h| h >= created_height && h <= expiry_height)
                        && settled_height.is_none()
                        && payment_nullifier.is_none()
                        && bond_slashed_atoms == 0
                }
                BtcOrderStatus::SettledCooperative => {
                    buyer.is_some()
                        && accepted_height.is_some_and(|h| h >= created_height)
                        && settled_height
                            .is_some_and(|s| s >= accepted_height.unwrap_or(created_height))
                        && payment_nullifier.is_none()
                        && bond_slashed_atoms == 0
                }
                BtcOrderStatus::SettledZkProof => {
                    buyer.is_some()
                        && accepted_height.is_none_or(|h| h >= created_height && h <= expiry_height)
                        && settled_height.is_some_and(|s| {
                            s >= accepted_height.unwrap_or(created_height) && s <= expiry_height
                        })
                        && payment_nullifier.is_some()
                }
                BtcOrderStatus::Canceled => {
                    buyer.is_none()
                        && accepted_height.is_none()
                        && settled_height.is_some_and(|s| s >= created_height)
                        && payment_nullifier.is_none()
                        && bond_slashed_atoms == 0
                }
                BtcOrderStatus::Expired => {
                    buyer.is_some()
                        && accepted_height.is_some_and(|h| h >= created_height)
                        && settled_height.is_some_and(|s| s > expiry_height)
                        && payment_nullifier.is_none()
                        && bond_slashed_atoms == 0
                }
            };
            if !valid_state {
                return Err(err("invalid zk slot04 order history"));
            }
            if self
                .zk_slot04_order_seq_index
                .insert(seq_id, order_id)
                .is_some()
            {
                return Err(err("duplicate zk slot04 seq id"));
            }
            self.zk_slot04_orders.insert(
                order_id,
                ZkSlot04BtcOrder {
                    seq_id,
                    order_id,
                    seller,
                    sale_property_id,
                    sale_amount,
                    bond_property_id,
                    bond_amount,
                    expiry_height,
                    slot_id,
                    policy_hash,
                    status,
                    buyer,
                    accepted_height,
                    created_height,
                    settled_height,
                    payment_nullifier,
                    bond_slashed_atoms,
                },
            );
            last_id = Some(order_id);
        }
        let null_count = read_count(r)?;
        if null_count > MAX_SLOT04_NULLIFIERS {
            return Err(err("zk slot04 nullifier count"));
        }
        for _ in 0..null_count {
            let n = r.fixed::<32>().map_err(|_| err("zk slot04 nullifier"))?;
            if self
                .zk_slot04_consumed_nullifiers
                .last()
                .is_some_and(|prior| prior >= &n)
            {
                return Err(err("noncanonical zk slot04 nullifiers"));
            }
            self.zk_slot04_consumed_nullifiers.insert(n);
        }
        if count == 0 && next_btc_order_seq_id == 1 && null_count == 0 {
            return Err(err("empty zk slot04 section"));
        }
        self.next_btc_order_seq_id = next_btc_order_seq_id;
        if !self.zk_slot04_index_consistent() {
            return Err(err("inconsistent zk slot04 index"));
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Native Slot 0x05 CompactRSI Research Challenges (Types 48-51: 0x30..=0x33)
    // -----------------------------------------------------------------------

    pub fn zk_slot05_challenge(
        &self,
        challenge_id: &[u8; 32],
    ) -> Option<&crate::zk_slot05::ZkSlot05RsiChallenge> {
        self.zk_slot05_challenges.get(challenge_id)
    }

    pub fn zk_slot05_challenge_by_seq_id(
        &self,
        seq_id: u32,
    ) -> Option<&crate::zk_slot05::ZkSlot05RsiChallenge> {
        if seq_id == 0 {
            return None;
        }
        let id = self.zk_slot05_challenge_seq_index.get(&seq_id)?;
        self.zk_slot05_challenges.get(id)
    }

    pub fn next_rsi_challenge_seq_id(&self) -> u32 {
        self.next_rsi_challenge_seq_id
    }

    pub fn zk_slot05_challenges(
        &self,
    ) -> &BTreeMap<[u8; 32], crate::zk_slot05::ZkSlot05RsiChallenge> {
        &self.zk_slot05_challenges
    }

    pub fn zk_slot05_claims(
        &self,
    ) -> &BTreeMap<([u8; 32], AccountId), crate::zk_slot05::ZkSlot05WorkerClaim> {
        &self.zk_slot05_claims
    }

    pub fn zk_slot05_claim(
        &self,
        challenge_id: &[u8; 32],
        worker: &AccountId,
    ) -> Option<&crate::zk_slot05::ZkSlot05WorkerClaim> {
        self.zk_slot05_claims
            .get(&(*challenge_id, worker.clone()))
    }

    pub fn zk_slot05_consumed_nullifiers(&self) -> &BTreeSet<[u8; 32]> {
        &self.zk_slot05_consumed_nullifiers
    }

    pub fn zk_slot05_nullifier_consumed(&self, nullifier: &[u8; 32]) -> bool {
        self.zk_slot05_consumed_nullifiers.contains(nullifier)
    }

    pub fn resolve_zk_slot05_challenge(
        &self,
        reference: &crate::zk_slot05::ChallengeIdRef,
    ) -> Option<&crate::zk_slot05::ZkSlot05RsiChallenge> {
        use crate::zk_slot05::ChallengeIdRef;
        match reference {
            ChallengeIdRef::SeqId(seq_id) => self.zk_slot05_challenge_by_seq_id(*seq_id),
            ChallengeIdRef::Full(id) => self.zk_slot05_challenges.get(id),
        }
    }

    pub(crate) fn zk_slot05_index_consistent(&self) -> bool {
        if self.next_rsi_challenge_seq_id == 0
            || self.zk_slot05_challenge_seq_index.len() != self.zk_slot05_challenges.len()
        {
            return false;
        }
        let max_seq = self
            .zk_slot05_challenge_seq_index
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0);
        if self.next_rsi_challenge_seq_id <= max_seq {
            return false;
        }
        let mut total_completed: usize = 0;
        for (cid, ch) in &self.zk_slot05_challenges {
            if ch.seq_id == 0
                || ch.seq_id >= self.next_rsi_challenge_seq_id
                || ch.challenge_id != *cid
                || self.zk_slot05_challenge_seq_index.get(&ch.seq_id) != Some(cid)
                || ch.bounty_remaining > ch.bounty_total
                || ch.completed_jobs > ch.max_claims
            {
                return false;
            }
            total_completed = total_completed.saturating_add(usize::from(ch.completed_jobs));
        }
        for ((cid, worker), cl) in &self.zk_slot05_claims {
            let Some(ch) = self.zk_slot05_challenges.get(cid) else {
                return false;
            };
            if cl.challenge_id != *cid
                || &cl.worker != worker
                || cl.bond_amount != ch.worker_bond_amount
                || worker == &ch.sponsor
                || worker.as_str().starts_with('~')
            {
                return false;
            }
        }
        total_completed == self.zk_slot05_consumed_nullifiers.len()
    }

    pub(crate) fn record_zk_slot05_challenge_create(
        &mut self,
        txid: TxId,
        height: u64,
        mut challenge: crate::zk_slot05::ZkSlot05RsiChallenge,
    ) -> Result<u32, RegistryError> {
        use crate::zk_slot05::{
            RsiChallengeStatus, MAX_RSI_BENCHMARK_DIM, MAX_SLOT05_CHALLENGES,
            MIN_RSI_BENCHMARK_DIM, SLOT05_ID,
        };
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        if challenge.slot_id != SLOT05_ID {
            return Err(RegistryError::InvalidZkRsiChallengeSlot(challenge.slot_id));
        }
        if challenge.sponsor.as_str().starts_with('~')
            || challenge.bounty_total == 0
            || challenge.bounty_remaining != challenge.bounty_total
            || challenge.expiry_height <= height
            || challenge.max_claims == 0
            || challenge.completed_jobs != 0
            || challenge.benchmark_dim < MIN_RSI_BENCHMARK_DIM
            || challenge.benchmark_dim > MAX_RSI_BENCHMARK_DIM
            || challenge.status != RsiChallengeStatus::Open
            || challenge.created_height != height
            || challenge.closed_height.is_some()
        {
            return Err(RegistryError::InvalidField("zk slot05 challenge"));
        }
        if self.zk_slot05_challenges.contains_key(&challenge.challenge_id) {
            return Err(RegistryError::DuplicateZkRsiChallenge);
        }
        if self.zk_slot05_challenges.len() >= MAX_SLOT05_CHALLENGES {
            return Err(RegistryError::ZkRegistryFull);
        }
        let seq_id = self.next_rsi_challenge_seq_id;
        if seq_id == 0 {
            return Err(RegistryError::IdExhausted);
        }
        let next_seq = seq_id.checked_add(1).ok_or(RegistryError::IdExhausted)?;
        if self.zk_slot05_challenge_seq_index.contains_key(&seq_id) {
            return Err(RegistryError::DuplicateZkRsiChallenge);
        }
        challenge.seq_id = seq_id;
        let cid = challenge.challenge_id;
        self.processed.insert(txid);
        self.last_height = Some(height);
        self.next_rsi_challenge_seq_id = next_seq;
        self.zk_slot05_challenge_seq_index.insert(seq_id, cid);
        self.zk_slot05_challenges.insert(cid, challenge);
        Ok(seq_id)
    }

    pub(crate) fn record_zk_slot05_job_claim(
        &mut self,
        txid: TxId,
        height: u64,
        challenge_id: [u8; 32],
        worker: AccountId,
        job_commitment: [u8; 32],
    ) -> Result<(), RegistryError> {
        use crate::zk_slot05::{
            RsiChallengeStatus, ZkSlot05WorkerClaim, DEFAULT_RSI_CLAIM_WINDOW_BLOCKS,
            MAX_SLOT05_CLAIMS, SLOT05_ID,
        };
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        if worker.as_str().starts_with('~') {
            return Err(RegistryError::InvalidField("zk slot05 worker"));
        }
        let ch = self
            .zk_slot05_challenges
            .get(&challenge_id)
            .ok_or(RegistryError::UnknownZkRsiChallenge)?;
        if ch.slot_id != SLOT05_ID {
            return Err(RegistryError::InvalidZkRsiChallengeSlot(ch.slot_id));
        }
        if ch.status != RsiChallengeStatus::Open {
            return Err(RegistryError::InvalidZkRsiChallengeState);
        }
        if height < ch.created_height {
            return Err(RegistryError::HeightRegression);
        }
        if height > ch.expiry_height {
            return Err(RegistryError::ZkRsiChallengeExpired);
        }
        if worker == ch.sponsor {
            return Err(RegistryError::Unauthorized);
        }
        if self.zk_slot05_claims.len() >= MAX_SLOT05_CLAIMS {
            return Err(RegistryError::ZkRegistryFull);
        }
        let key = (challenge_id, worker.clone());
        if self.zk_slot05_claims.contains_key(&key) {
            return Err(RegistryError::DuplicateZkRsiClaim);
        }
        let claim_expiry_height = height
            .saturating_add(DEFAULT_RSI_CLAIM_WINDOW_BLOCKS)
            .min(ch.expiry_height);
        let claim = ZkSlot05WorkerClaim {
            challenge_id,
            worker,
            job_commitment,
            bond_amount: ch.worker_bond_amount,
            claimed_height: height,
            claim_expiry_height,
        };
        self.zk_slot05_claims.insert(key, claim);
        self.processed.insert(txid);
        self.last_height = Some(height);
        Ok(())
    }

    pub(crate) fn record_zk_slot05_job_settle(
        &mut self,
        txid: TxId,
        height: u64,
        challenge_id: [u8; 32],
        settlement: &crate::zk_slot05::Slot05JobSettlement,
    ) -> Result<u64, RegistryError> {
        use crate::zk_slot05::{RsiChallengeStatus, MAX_SLOT05_NULLIFIERS, SLOT05_ID};
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        if self
            .zk_slot05_consumed_nullifiers
            .contains(&settlement.job_nullifier)
        {
            return Err(RegistryError::ZkRsiNullifierConsumed);
        }
        if self.zk_slot05_consumed_nullifiers.len() >= MAX_SLOT05_NULLIFIERS {
            return Err(RegistryError::ZkRegistryFull);
        }
        let ch = self
            .zk_slot05_challenges
            .get_mut(&challenge_id)
            .ok_or(RegistryError::UnknownZkRsiChallenge)?;
        if ch.slot_id != SLOT05_ID {
            return Err(RegistryError::InvalidZkRsiChallengeSlot(ch.slot_id));
        }
        if ch.status != RsiChallengeStatus::Open {
            return Err(RegistryError::InvalidZkRsiChallengeState);
        }
        if height < ch.created_height {
            return Err(RegistryError::HeightRegression);
        }
        if height > ch.expiry_height {
            return Err(RegistryError::ZkRsiChallengeExpired);
        }
        if ch.completed_jobs >= ch.max_claims
            || settlement.payout_atoms == 0
            || settlement.payout_atoms > ch.bounty_remaining
        {
            return Err(RegistryError::InvalidZkRsiChallengeState);
        }
        ch.bounty_remaining = ch
            .bounty_remaining
            .checked_sub(settlement.payout_atoms)
            .ok_or(RegistryError::InvalidZkRsiChallengeState)?;
        ch.completed_jobs = ch
            .completed_jobs
            .checked_add(1)
            .ok_or(RegistryError::IdExhausted)?;
        ch.total_payout_atoms = ch
            .total_payout_atoms
            .saturating_add(settlement.payout_atoms);
        if settlement.claimed_peak_score > ch.best_peak_score {
            ch.best_peak_score = settlement.claimed_peak_score;
        }
        if ch.completed_jobs >= ch.max_claims || ch.bounty_remaining == 0 {
            ch.status = RsiChallengeStatus::Completed;
            ch.closed_height = Some(height);
        }
        let released_bond = self
            .zk_slot05_claims
            .remove(&(challenge_id, settlement.worker.clone()))
            .map_or(0, |cl| cl.bond_amount);
        self.zk_slot05_consumed_nullifiers
            .insert(settlement.job_nullifier);
        self.processed.insert(txid);
        self.last_height = Some(height);
        Ok(released_bond)
    }

    pub(crate) fn record_zk_slot05_challenge_close(
        &mut self,
        txid: TxId,
        height: u64,
        challenge_id: [u8; 32],
        actor: &AccountId,
    ) -> Result<(u64, u64), RegistryError> {
        use crate::zk_slot05::{RsiChallengeStatus, SLOT05_ID};
        if self.zk_fee.is_none() {
            return Err(RegistryError::ZkVerifyDisabled);
        }
        if height == 0 {
            return Err(RegistryError::InvalidHeight);
        }
        if self.last_height.is_some_and(|prior| height < prior) {
            return Err(RegistryError::HeightRegression);
        }
        if self.processed.contains(&txid) {
            return Err(RegistryError::Replay(txid));
        }
        let (sponsor, status, expiry_height, created_height, slot_id, completed_jobs) = {
            let ch = self
                .zk_slot05_challenges
                .get(&challenge_id)
                .ok_or(RegistryError::UnknownZkRsiChallenge)?;
            (
                ch.sponsor.clone(),
                ch.status,
                ch.expiry_height,
                ch.created_height,
                ch.slot_id,
                ch.completed_jobs,
            )
        };
        if slot_id != SLOT05_ID {
            return Err(RegistryError::InvalidZkRsiChallengeSlot(slot_id));
        }
        if height < created_height {
            return Err(RegistryError::HeightRegression);
        }
        if status == RsiChallengeStatus::Closed {
            return Err(RegistryError::InvalidZkRsiChallengeState);
        }
        let is_expired = height > expiry_height;
        if !is_expired && actor != &sponsor {
            return Err(RegistryError::Unauthorized);
        }
        // Sweep any expired claims; reject if active unexpired claims still exist!
        let mut expired_keys = Vec::new();
        let mut has_active_claim = false;
        let mut slashed_bonds: u64 = 0;
        for (k, cl) in &self.zk_slot05_claims {
            if k.0 == challenge_id {
                if height > cl.claim_expiry_height {
                    expired_keys.push(k.clone());
                    slashed_bonds = slashed_bonds
                        .checked_add(cl.bond_amount)
                        .ok_or(RegistryError::IdExhausted)?;
                } else {
                    has_active_claim = true;
                }
            }
        }
        if has_active_claim {
            return Err(RegistryError::ZkRsiChallengeActiveClaims);
        }
        if !is_expired && status == RsiChallengeStatus::Open && completed_jobs > 0 {
            return Err(RegistryError::InvalidZkRsiChallengeState);
        }
        for k in expired_keys {
            self.zk_slot05_claims.remove(&k);
        }
        let ch = self
            .zk_slot05_challenges
            .get_mut(&challenge_id)
            .ok_or(RegistryError::UnknownZkRsiChallenge)?;
        let bounty_refund = ch.bounty_remaining;
        ch.bounty_remaining = 0;
        ch.total_bonds_slashed = ch.total_bonds_slashed.saturating_add(slashed_bonds);
        ch.status = RsiChallengeStatus::Closed;
        ch.closed_height = Some(height);
        self.processed.insert(txid);
        self.last_height = Some(height);
        Ok((bounty_refund, slashed_bonds))
    }

    pub(super) fn put_slot05_challenges(
        &self,
        out: &mut Vec<u8>,
    ) -> Result<(), RegistrySnapshotError> {
        out.extend_from_slice(&self.next_rsi_challenge_seq_id.to_be_bytes());
        put_u32(out, self.zk_slot05_challenges.len())?;
        for c in self.zk_slot05_challenges.values() {
            out.extend_from_slice(&c.seq_id.to_be_bytes());
            out.extend_from_slice(&c.challenge_id);
            put_account(out, &c.sponsor)?;
            out.extend_from_slice(&c.bounty_property_id.get().to_be_bytes());
            out.extend_from_slice(&c.bounty_total.to_be_bytes());
            out.extend_from_slice(&c.bounty_remaining.to_be_bytes());
            out.extend_from_slice(&c.bond_property_id.get().to_be_bytes());
            out.extend_from_slice(&c.worker_bond_amount.to_be_bytes());
            out.extend_from_slice(&c.expiry_height.to_be_bytes());
            out.extend_from_slice(&c.max_claims.to_be_bytes());
            out.extend_from_slice(&c.completed_jobs.to_be_bytes());
            out.push(c.benchmark_dim);
            out.push(c.slot_id);
            out.extend_from_slice(&c.policy_hash);
            out.push(c.status.code());
            out.extend_from_slice(&c.created_height.to_be_bytes());
            put_optional_height(out, c.closed_height);
            out.extend_from_slice(&c.best_peak_score.to_be_bytes());
            out.extend_from_slice(&c.total_payout_atoms.to_be_bytes());
            out.extend_from_slice(&c.total_bonds_slashed.to_be_bytes());
        }
        put_u32(out, self.zk_slot05_claims.len())?;
        for cl in self.zk_slot05_claims.values() {
            out.extend_from_slice(&cl.challenge_id);
            put_account(out, &cl.worker)?;
            out.extend_from_slice(&cl.job_commitment);
            out.extend_from_slice(&cl.bond_amount.to_be_bytes());
            out.extend_from_slice(&cl.claimed_height.to_be_bytes());
            out.extend_from_slice(&cl.claim_expiry_height.to_be_bytes());
        }
        put_u32(out, self.zk_slot05_consumed_nullifiers.len())?;
        for n in &self.zk_slot05_consumed_nullifiers {
            out.extend_from_slice(n);
        }
        Ok(())
    }

    pub(super) fn read_slot05_challenges(
        &mut self,
        r: &mut Cursor<'_>,
    ) -> Result<(), RegistrySnapshotError> {
        use crate::zk_slot05::{
            RsiChallengeStatus, ZkSlot05RsiChallenge, ZkSlot05WorkerClaim, MAX_RSI_BENCHMARK_DIM,
            MAX_SLOT05_CHALLENGES, MAX_SLOT05_CLAIMS, MAX_SLOT05_NULLIFIERS, MIN_RSI_BENCHMARK_DIM,
            SLOT05_ID,
        };
        let next_seq = r.u32().map_err(|_| err("zk slot05 next seq id"))?;
        if next_seq == 0 {
            return Err(err("zero next rsi challenge seq id"));
        }
        let count = read_count(r)?;
        if count > MAX_SLOT05_CHALLENGES {
            return Err(err("zk slot05 challenge count"));
        }
        let mut last_id: Option<[u8; 32]> = None;
        for _ in 0..count {
            let seq_id = r.u32().map_err(|_| err("zk slot05 seq id"))?;
            if seq_id == 0 || seq_id >= next_seq {
                return Err(err("invalid zk slot05 seq id"));
            }
            let challenge_id = r.fixed::<32>().map_err(|_| err("zk slot05 challenge id"))?;
            if last_id.is_some_and(|prior| prior >= challenge_id) {
                return Err(err("noncanonical zk slot05 challenges"));
            }
            let sponsor = read_account(r)?;
            if sponsor.as_str().starts_with('~') {
                return Err(err("reserved zk slot05 sponsor"));
            }
            let bounty_property_id =
                PropertyId::try_from(r.u32().map_err(|_| err("zk slot05 bounty prop"))?)
                    .map_err(|_| err("zk slot05 bounty prop"))?;
            let bounty_total = r.u64().map_err(|_| err("zk slot05 bounty total"))?;
            let bounty_remaining = r.u64().map_err(|_| err("zk slot05 bounty rem"))?;
            let bond_property_id =
                PropertyId::try_from(r.u32().map_err(|_| err("zk slot05 bond prop"))?)
                    .map_err(|_| err("zk slot05 bond prop"))?;
            let worker_bond_amount = r.u64().map_err(|_| err("zk slot05 bond amt"))?;
            let expiry_height = r.u64().map_err(|_| err("zk slot05 expiry"))?;
            let max_claims = u16::from_be_bytes(
                r.fixed::<2>().map_err(|_| err("zk slot05 max claims"))?,
            );
            let completed_jobs = u16::from_be_bytes(
                r.fixed::<2>().map_err(|_| err("zk slot05 completed jobs"))?,
            );
            let benchmark_dim = r.u8().map_err(|_| err("zk slot05 dim"))?;
            let slot_id = r.u8().map_err(|_| err("zk slot05 slot id"))?;
            let policy_hash = r.fixed::<32>().map_err(|_| err("zk slot05 policy hash"))?;
            let status = RsiChallengeStatus::from_code(r.u8().map_err(|_| err("zk slot05 status"))?)
                .ok_or_else(|| err("invalid zk slot05 status"))?;
            let created_height = r.u64().map_err(|_| err("zk slot05 created height"))?;
            let closed_height = read_optional_height(r)?;
            let best_peak_score = r.u64().map_err(|_| err("zk slot05 best peak"))?;
            let total_payout_atoms = r.u64().map_err(|_| err("zk slot05 total payout"))?;
            let total_bonds_slashed = r.u64().map_err(|_| err("zk slot05 bonds slashed"))?;

            if slot_id != SLOT05_ID
                || bounty_total == 0
                || bounty_remaining > bounty_total
                || max_claims == 0
                || completed_jobs > max_claims
                || !(MIN_RSI_BENCHMARK_DIM..=MAX_RSI_BENCHMARK_DIM).contains(&benchmark_dim)
                || created_height == 0
                || expiry_height <= created_height
            {
                return Err(err("invalid zk slot05 challenge bounds"));
            }
            if self
                .zk_slot05_challenge_seq_index
                .insert(seq_id, challenge_id)
                .is_some()
            {
                return Err(err("duplicate zk slot05 seq id"));
            }
            self.zk_slot05_challenges.insert(
                challenge_id,
                ZkSlot05RsiChallenge {
                    seq_id,
                    challenge_id,
                    sponsor,
                    bounty_property_id,
                    bounty_total,
                    bounty_remaining,
                    bond_property_id,
                    worker_bond_amount,
                    expiry_height,
                    max_claims,
                    completed_jobs,
                    benchmark_dim,
                    slot_id,
                    policy_hash,
                    status,
                    created_height,
                    closed_height,
                    best_peak_score,
                    total_payout_atoms,
                    total_bonds_slashed,
                },
            );
            last_id = Some(challenge_id);
        }
        let claim_count = read_count(r)?;
        if claim_count > MAX_SLOT05_CLAIMS {
            return Err(err("zk slot05 claim count"));
        }
        for _ in 0..claim_count {
            let challenge_id = r.fixed::<32>().map_err(|_| err("zk slot05 claim cid"))?;
            let worker = read_account(r)?;
            let job_commitment = r.fixed::<32>().map_err(|_| err("zk slot05 claim commit"))?;
            let bond_amount = r.u64().map_err(|_| err("zk slot05 claim bond"))?;
            let claimed_height = r.u64().map_err(|_| err("zk slot05 claim height"))?;
            let claim_expiry_height = r.u64().map_err(|_| err("zk slot05 claim expiry"))?;
            if self
                .zk_slot05_claims
                .insert(
                    (challenge_id, worker.clone()),
                    ZkSlot05WorkerClaim {
                        challenge_id,
                        worker,
                        job_commitment,
                        bond_amount,
                        claimed_height,
                        claim_expiry_height,
                    },
                )
                .is_some()
            {
                return Err(err("duplicate zk slot05 claim"));
            }
        }
        let null_count = read_count(r)?;
        if null_count > MAX_SLOT05_NULLIFIERS {
            return Err(err("zk slot05 nullifier count"));
        }
        for _ in 0..null_count {
            let n = r.fixed::<32>().map_err(|_| err("zk slot05 nullifier"))?;
            if self
                .zk_slot05_consumed_nullifiers
                .last()
                .is_some_and(|prior| prior >= &n)
            {
                return Err(err("noncanonical zk slot05 nullifiers"));
            }
            self.zk_slot05_consumed_nullifiers.insert(n);
        }
        if count == 0 && claim_count == 0 && next_seq == 1 && null_count == 0 {
            return Err(err("empty zk slot05 section"));
        }
        self.next_rsi_challenge_seq_id = next_seq;
        if !self.zk_slot05_index_consistent() {
            return Err(err("inconsistent zk slot05 index"));
        }
        Ok(())
    }
}

/// One program extension as stored in snapshot v3: [`ZkProgramExt::encode_into`].
fn read_zk_ext(r: &mut Cursor<'_>) -> Result<ZkProgramExt, RegistrySnapshotError> {
    let mut ext = ZkProgramExt::default();
    let pins = usize::from(u16::from_be_bytes(
        r.fixed::<2>().map_err(|_| err("zk pin count"))?,
    ));
    if pins > MAX_ZK_PUBLIC_INPUTS {
        return Err(err("zk pin count exceeds limit"));
    }
    for _ in 0..pins {
        let index = r.u32().map_err(|_| err("zk pin index"))?;
        let value = r.fixed::<32>().map_err(|_| err("zk pin value"))?;
        ext.z0_pins
            .push(crate::zk_verify::ZkInputPin { index, value });
    }
    let keys = usize::from(u16::from_be_bytes(
        r.fixed::<2>().map_err(|_| err("zk statement key count"))?,
    ));
    if keys > MAX_ZK_PUBLIC_INPUTS {
        return Err(err("zk statement key count exceeds limit"));
    }
    for _ in 0..keys {
        ext.statement_key
            .push(r.u32().map_err(|_| err("zk statement key index"))?);
    }
    Ok(ext)
}
