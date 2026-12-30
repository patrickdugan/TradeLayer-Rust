// Included in economic.rs. `ZkVerifyV1` on the source path: the policy gate, the registry
// binding and the application of one ZK row on a staged block. A ZK row is a source row whose
// payload starts with `zk_verify::ZK_ROW_PREFIX` (see `docs/ZK_VERIFIER.md`).

impl EconomicState {
    /// Opts the pristine owner's registry into `ZkVerifyV1` when the source config asks for it.
    /// The retained bootstrap stays the pristine bytes the deployment pins.
    fn enable_zk_policy_from_config(&mut self) -> Result<()> {
        if let Some(fee) = self
            .config
            .source_consensus
            .as_ref()
            .and_then(|s| s.zk_verify.clone())
        {
            self.joint
                .enable_zk_verify_v1(fee)
                .map_err(|_| EconomicError::InvalidConfig)?;
        }
        Ok(())
    }

    /// Under a source config the registry carries the policy exactly when the config does, with
    /// the same fee. The source-free owner embedded in a source checkpoint is exempt: it has no
    /// source config and its registry holds whatever the full state's did.
    fn verify_zk_policy(&self) -> Result<()> {
        let Some(source) = self.config.source_consensus.as_ref() else {
            return Ok(());
        };
        if self.joint.registry().zk_policy() == source.zk_verify.as_ref() {
            Ok(())
        } else {
            Err(EconomicError::Invariant)
        }
    }

    /// Applies a block whose rows may include ZK rows, running `verifier` on each proof. The
    /// owner records the verdicts in the block's receipts; a rebuild takes them from there.
    pub fn apply_source_block_zk_unverified(
        &mut self,
        header: SourceHeader,
        mode: SourceBlockMode,
        transactions: &[SourceTransaction],
        verifier: &dyn crate::zk_verify::ZkVerifier,
    ) -> core::result::Result<SourceBlockReport, consensus_source::ConsensusSourceError> {
        let (next, report) = consensus_source::execute_block_unverified(
            self,
            header,
            mode,
            transactions,
            consensus_source::ZkExec::Live(verifier),
        )?;
        *self = next;
        Ok(report)
    }
}

impl EconomicBlockStage {
    /// Applies one ZK row to the staged block and returns its receipt disposition and reason.
    ///
    /// Order, as on the joint path: activation gate, fee debit (kept on every later rejection),
    /// then budget, binding and the verifier. A row that cannot be decoded, or whose transaction
    /// is invalid (not activated, fee unpayable, replayed), changes nothing and is recorded;
    /// `Applied` means a receipt, a registered program or the activation was written.
    pub(crate) fn apply_zk_row_unverified(
        &mut self,
        tx: &SourceTransaction,
        ctx: &crate::zk_verify::ZkBindingContext,
        budget: &mut crate::zk_verify::ZkBlockBudget,
        verifier: &dyn crate::zk_verify::ZkVerifier,
    ) -> (SourceDisposition, String) {
        use crate::joint::{JointOperation, UnverifiedJointZkTx};
        use crate::zk_verify::{
            parse_zk_row_payload, zk_reason_rejected, ZkNodeFrame, ZkOutcome, ZK_REASON_VERIFIED,
        };
        let invalid = |why: &str| (SourceDisposition::Invalid, format!("zk:invalid:{why}"));
        let Some(raw) = parse_zk_row_payload(&tx.payload) else {
            return invalid("payload");
        };
        let Ok(frame) = ZkNodeFrame::decode(&raw) else {
            return invalid("frame");
        };
        let SourceValue::String(address) = &tx.sender else {
            return invalid("sender");
        };
        let Ok(actor) = AccountId::try_from(address.as_str()) else {
            return invalid("sender");
        };
        if normal_owner(&actor).is_err() {
            return invalid("sender");
        }
        let height = self.height;
        let mut joint = self.state.joint.clone();
        let mut trial = budget.clone();
        let applied = match frame {
            ZkNodeFrame::Verify(payload) => joint
                .apply_zk_for_economic_unverified(
                    height,
                    UnverifiedJointZkTx {
                        txid: tx.txid,
                        actor,
                        payload,
                    },
                    ctx,
                    &mut trial,
                    verifier,
                )
                .map(|outcome| match outcome {
                    ZkOutcome::Verified(_) => {
                        (SourceDisposition::Applied, ZK_REASON_VERIFIED.into(), true)
                    }
                    ZkOutcome::Rejected(reason) => (
                        SourceDisposition::EconomicRejected,
                        zk_reason_rejected(&reason),
                        true,
                    ),
                }),
            ZkNodeFrame::Register(payload) => {
                let Some(action) = payload.into_action() else {
                    return invalid("register");
                };
                joint
                    .apply_one_for_economic_unverified(
                        height,
                        UnverifiedJointTx {
                            txid: tx.txid,
                            actor,
                            operation: JointOperation::Registry(action),
                        },
                    )
                    .map(|()| (SourceDisposition::Applied, "zk:registered".to_owned(), true))
            }
            ZkNodeFrame::Activate(payload) => joint
                .apply_one_for_economic_unverified(
                    height,
                    UnverifiedJointTx {
                        txid: tx.txid,
                        actor,
                        operation: JointOperation::Registry(payload.into_action()),
                    },
                )
                .map(|()| (SourceDisposition::Applied, "zk:activated".to_owned(), true)),
            ZkNodeFrame::VaultCreate(payload) => {
                let vout = extract_zk_carrier_vout(&tx.reference);
                joint
                    .apply_zk_slot01_vault_create_for_economic_unverified(
                        height, tx.txid, vout, actor, &payload,
                    )
                    .map(|vault_id| {
                        (
                            SourceDisposition::Applied,
                            crate::zk_slot01::slot01_reason_vault_created(&vault_id),
                            true,
                        )
                    })
            }
            ZkNodeFrame::Settle(payload) => joint
                .apply_zk_slot01_settle_for_economic_unverified(height, tx.txid, &payload, verifier)
                .map(|outcome| match outcome {
                    Ok(payouts) => {
                        let reason = crate::zk_slot01::encode_settled_reason(&payouts)
                            .expect("validated before commit");
                        (SourceDisposition::Applied, reason, true)
                    }
                    Err(reject) => (
                        SourceDisposition::EconomicRejected,
                        crate::zk_slot01::slot01_reason_rejected(reject),
                        false,
                    ),
                }),
            ZkNodeFrame::ServeEscrowCreate(payload) => {
                let vout = extract_zk_carrier_vout(&tx.reference);
                joint
                    .apply_zk_slot02_escrow_create_for_economic_unverified(
                        height, tx.txid, vout, actor, &payload,
                    )
                    .map(|escrow_id| {
                        (
                            SourceDisposition::Applied,
                            crate::zk_slot02::slot02_reason_escrow_created(&escrow_id),
                            true,
                        )
                    })
            }
            ZkNodeFrame::ServeSettle(payload) => joint
                .apply_zk_slot02_settle_for_economic_unverified(height, tx.txid, &payload, verifier)
                .map(|outcome| match outcome {
                    Ok(settlement) => {
                        let reason = crate::zk_slot02::encode_slot02_settled_reason(&settlement)
                            .expect("validated before commit");
                        (SourceDisposition::Applied, reason, true)
                    }
                    Err(reject) => (
                        SourceDisposition::EconomicRejected,
                        crate::zk_slot02::slot02_reason_rejected(reject),
                        false,
                    ),
                }),
            ZkNodeFrame::BtcPayCreate(payload) => {
                let vout = extract_zk_carrier_vout(&tx.reference);
                joint
                    .apply_zk_slot04_create_for_economic_unverified(
                        height, tx.txid, vout, actor, &payload,
                    )
                    .map(|order_id| {
                        (
                            SourceDisposition::Applied,
                            crate::zk_slot04::slot04_reason_created(&order_id),
                            true,
                        )
                    })
            }
            ZkNodeFrame::BtcPayAccept(payload) => joint
                .apply_zk_slot04_accept_for_economic_unverified(height, tx.txid, actor, &payload)
                .map(|order_id| {
                    (
                        SourceDisposition::Applied,
                        crate::zk_slot04::slot04_reason_accepted(&order_id),
                        true,
                    )
                }),
            ZkNodeFrame::BtcPayCoopRelease(payload) => joint
                .apply_zk_slot04_coop_release_for_economic_unverified(
                    height, tx.txid, actor, &payload,
                )
                .map(|order_id| {
                    (
                        SourceDisposition::Applied,
                        crate::zk_slot04::slot04_reason_coop_released(&order_id),
                        true,
                    )
                }),
            ZkNodeFrame::BtcPayZkClear(payload) => joint
                .apply_zk_slot04_zk_clear_for_economic_unverified(
                    height, tx.txid, &payload, verifier,
                )
                .map(|outcome| match outcome {
                    Ok(settlement) => {
                        let reason = crate::zk_slot04::encode_slot04_cleared_reason(&settlement)
                            .expect("validated before commit");
                        (SourceDisposition::Applied, reason, true)
                    }
                    Err(reject) => (
                        SourceDisposition::EconomicRejected,
                        crate::zk_slot04::slot04_reason_rejected(reject),
                        false,
                    ),
                }),
            ZkNodeFrame::BtcPayCancelOrExpire(payload) => joint
                .apply_zk_slot04_cancel_or_expire_for_economic_unverified(
                    height, tx.txid, actor, &payload,
                )
                .map(|(order_id, is_expired)| {
                    let reason = if is_expired {
                        crate::zk_slot04::slot04_reason_expired(&order_id)
                    } else {
                        crate::zk_slot04::slot04_reason_canceled(&order_id)
                    };
                    (SourceDisposition::Applied, reason, true)
                }),
            ZkNodeFrame::RsiChallengeCreate(payload) => {
                let vout = extract_zk_carrier_vout(&tx.reference);
                joint
                    .apply_zk_slot05_create_for_economic_unverified(
                        height, tx.txid, vout, actor, &payload,
                    )
                    .map(|challenge_id| {
                        (
                            SourceDisposition::Applied,
                            crate::zk_slot05::slot05_reason_created(&challenge_id),
                            true,
                        )
                    })
            }
            ZkNodeFrame::RsiJobClaim(payload) => joint
                .apply_zk_slot05_claim_for_economic_unverified(height, tx.txid, actor, &payload)
                .map(|challenge_id| {
                    (
                        SourceDisposition::Applied,
                        crate::zk_slot05::slot05_reason_claimed(&challenge_id),
                        true,
                    )
                }),
            ZkNodeFrame::RsiJobSettle(payload) => joint
                .apply_zk_slot05_settle_for_economic_unverified(height, tx.txid, &payload, verifier)
                .map(|outcome| match outcome {
                    Ok(settlement) => {
                        let reason = crate::zk_slot05::encode_slot05_settled_reason(&settlement)
                            .expect("validated before commit");
                        (SourceDisposition::Applied, reason, true)
                    }
                    Err(reject) => (
                        SourceDisposition::EconomicRejected,
                        crate::zk_slot05::slot05_reason_rejected(reject),
                        false,
                    ),
                }),
            ZkNodeFrame::RsiChallengeClose(payload) => joint
                .apply_zk_slot05_close_for_economic_unverified(height, tx.txid, actor, &payload)
                .map(|challenge_id| {
                    (
                        SourceDisposition::Applied,
                        crate::zk_slot05::slot05_reason_closed(&challenge_id),
                        true,
                    )
                }),
        };
        match applied {
            Ok((disposition, reason, commit)) => {
                if commit {
                    self.state.joint = joint;
                    *budget = trial;
                }
                (disposition, reason)
            }
            Err(error) => (
                SourceDisposition::EconomicRejected,
                format!("zk:invalid:{error:?}"),
            ),
        }
    }
}

fn extract_zk_carrier_vout(reference: &SourceValue) -> u32 {
    if let SourceValue::Object(entries) = reference {
        for (key, value) in entries {
            if key == "vout" {
                if let SourceValue::Number(bits) = value {
                    let v = f64::from_bits(*bits);
                    if v.is_finite() && v >= 0.0 && v <= f64::from(u32::MAX) && v.fract() == 0.0 {
                        return v as u32;
                    }
                }
            }
        }
    }
    0
}
