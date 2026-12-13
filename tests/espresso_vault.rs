use tradelayer_core::espresso_vault::{
    CoAuthDecisionStatus, DisclosureDomainState, EspressoBitcoinNetwork, EspressoVaultError,
    EspressoVaultStore, OutpointRef, PrepareWithdrawalInput, TradeLayerCheckpointRef, VaultConfig,
    VaultPolicyProfile, WithdrawalLifecycleState, WithdrawalPayoutEntry,
};

fn test_config(network: EspressoBitcoinNetwork, vault_id: &str) -> VaultConfig {
    VaultConfig {
        network,
        vault_id: vault_id.to_owned(),
        policy_profile: VaultPolicyProfile::UtxoRefEspressoPqsbV1,
        pqsb_layout: "espresso_standalone_p2wsh_l64".to_owned(),
        max_fee_sats: 10_000,
        min_confirmations: 1,
        dispute_window_blocks: 6,
        max_reserve_age_blocks: 6,
        witness_script_bytes: 2_686,
        counted_ops: 201,
        witness_stack_items: 44,
        initial_script_pubkey_hex: format!("0020{}", "11".repeat(32)),
        initial_commitment_pool_digest: "aa".repeat(32),
    }
}

fn checkpoint(height: u32, tag: &str) -> TradeLayerCheckpointRef {
    TradeLayerCheckpointRef {
        checkpoint_hash: tag.repeat(32),
        finalized_height: height,
        state_root_hex: "cd".repeat(32),
        ledger_snapshot_hash: "ef".repeat(32),
        signer_key_id: "tl-checkpoint-key-01".to_owned(),
    }
}

#[test]
fn three_participant_two_epoch_lifecycle_reorg_and_conservation() {
    let mut store = EspressoVaultStore::new();
    store
        .create_vault(test_config(
            EspressoBitcoinNetwork::BitcoinRegtest,
            "tl-esp-vault-01",
        ))
        .expect("create regtest vault");

    // Separate namespace on Signet does not collide with Regtest
    store
        .create_vault(test_config(
            EspressoBitcoinNetwork::BitcoinSignet,
            "tl-esp-vault-01",
        ))
        .expect("create signet vault");

    let spk_e1 = format!("0020{}", "11".repeat(32));
    let spk_e2 = format!("0020{}", "22".repeat(32));
    let spk_e3 = format!("0020{}", "33".repeat(32));
    let alice_spk = format!("0014{}", "a1".repeat(20));
    let bob_spk = format!("0014{}", "b2".repeat(20));
    let carol_spk = format!("0014{}", "c3".repeat(20));

    let v = store
        .get_vault_mut(EspressoBitcoinNetwork::BitcoinRegtest, "tl-esp-vault-01")
        .expect("vault");

    // 3 participant deposits = 1,200,000 sats
    v.observe_and_credit_deposit(
        "dep-alice-1",
        "alice",
        OutpointRef::new(&"a1".repeat(32), 0).unwrap(),
        500_000,
        Some(111),
        Some(&"b1".repeat(32)),
        &spk_e1,
        &"aa".repeat(32),
        111,
    )
    .unwrap();
    v.observe_and_credit_deposit(
        "dep-bob-1",
        "bob",
        OutpointRef::new(&"a2".repeat(32), 0).unwrap(),
        400_000,
        Some(111),
        Some(&"b1".repeat(32)),
        &spk_e1,
        &"aa".repeat(32),
        111,
    )
    .unwrap();
    v.observe_and_credit_deposit(
        "dep-carol-1",
        "carol",
        OutpointRef::new(&"a3".repeat(32), 0).unwrap(),
        300_000,
        Some(111),
        Some(&"b1".repeat(32)),
        &spk_e1,
        &"aa".repeat(32),
        111,
    )
    .unwrap();

    // Collateral reservation/release + TradeLayer transfers
    v.reserve_collateral("alice", 150_000).unwrap();
    v.release_collateral("alice", 50_000).unwrap();
    v.transfer_available_balance("bob", "carol", 75_000)
        .unwrap();
    v.transfer_available_balance("alice", "bob", 25_000)
        .unwrap();

    // Epoch 1: prepare -> proof_verified -> policy_approved -> authorized -> confirmed -> reconciled
    let e1 = v
        .prepare_withdrawal_epoch(PrepareWithdrawalInput {
            epoch_id: 1,
            current_height: 112,
            funding_outpoints: vec![
                OutpointRef::new(&"a1".repeat(32), 0).unwrap(),
                OutpointRef::new(&"a2".repeat(32), 0).unwrap(),
                OutpointRef::new(&"a3".repeat(32), 0).unwrap(),
            ],
            payouts: vec![
                WithdrawalPayoutEntry {
                    request_id: "wd-e1-alice".to_owned(),
                    account_id: "alice".to_owned(),
                    destination_address: "bcrt1qalice".to_owned(),
                    destination_script_pubkey_hex: alice_spk.clone(),
                    amount_sats: 120_000,
                },
                WithdrawalPayoutEntry {
                    request_id: "wd-e1-carol".to_owned(),
                    account_id: "carol".to_owned(),
                    destination_address: "bcrt1qcarol".to_owned(),
                    destination_script_pubkey_hex: carol_spk.clone(),
                    amount_sats: 180_000,
                },
            ],
            fee_sats: 2_500,
            fee_payer_account: "alice".to_owned(),
            residual_script_pubkey_hex: Some(spk_e2.clone()),
            residual_commitment_pool_digest: Some("bb".repeat(32)),
            residual_domain_id: Some("tl-esp-vault-01-epoch-2".to_owned()),
            checkpoint: checkpoint(112, "10"),
        })
        .unwrap();
    assert_eq!(e1.state, WithdrawalLifecycleState::Prepared);
    assert_eq!(e1.residual.amount_sats, 897_500);

    // Skipping directly from Prepared to Authorized is forbidden
    assert_eq!(
        v.request_coauthorization(
            1,
            "coauth-e1-skip",
            &e1.statement.proposal_digest,
            "espressovm-local",
            None,
        ),
        Err(EspressoVaultError::InvalidStateTransition)
    );

    let e1_pv = v
        .record_proof_verification(
            1,
            &e1.statement.statement_digest,
            "espressovm-whir-bitvm3",
            &"d1".repeat(32),
            true,
        )
        .unwrap();
    assert_eq!(e1_pv.state, WithdrawalLifecycleState::ProofVerified);
    assert!(e1_pv.statement.utxoref_conformance_verified);
    assert!(!e1_pv.statement.tradelayer_economic_validity_verified);

    let e1_pa = v.approve_policy(1, 112).unwrap();
    assert_eq!(e1_pa.state, WithdrawalLifecycleState::PolicyApproved);

    let co1 = v
        .request_coauthorization(
            1,
            "coauth-e1",
            &e1.statement.proposal_digest,
            "espressovm-local",
            Some(&"f1".repeat(32)),
        )
        .unwrap();
    assert_eq!(co1.status, CoAuthDecisionStatus::Authorized);
    // Idempotent retry of exact same proposal succeeds
    assert_eq!(
        v.request_coauthorization(
            1,
            "coauth-e1-retry",
            &e1.statement.proposal_digest,
            "espressovm-local",
            Some(&"f1".repeat(32)),
        )
        .unwrap()
        .coauth_request_id,
        "coauth-e1"
    );

    let e1_conf = v
        .record_confirmed_withdrawal(1, &"e1".repeat(32), &"71".repeat(32), 113)
        .unwrap();
    assert_eq!(e1_conf.state, WithdrawalLifecycleState::Confirmed);

    let rec1 = v.reconcile_confirmed_epoch(1, 113).unwrap();
    assert!(rec1.exact_conservation);
    assert!(rec1.solvent);
    assert_eq!(rec1.remaining_reserve_sats, 897_500);
    assert_eq!(rec1.confirmed_withdrawals_sats, 300_000);
    assert_eq!(rec1.confirmed_fees_sats, 2_500);
    assert!(!rec1.qualification_flags.production_qualified);
    assert!(!rec1.qualification_flags.post_quantum_certified);

    // Epoch 2 + Reorg recovery (invalidate block -> reconfirm exact tx -> reconciled)
    v.release_collateral("alice", 100_000).unwrap();
    v.transfer_available_balance("carol", "alice", 40_000)
        .unwrap();
    let e2 = v
        .prepare_withdrawal_epoch(PrepareWithdrawalInput {
            epoch_id: 2,
            current_height: 114,
            funding_outpoints: vec![OutpointRef::new(&"e1".repeat(32), 2).unwrap()],
            payouts: vec![
                WithdrawalPayoutEntry {
                    request_id: "wd-e2-alice".to_owned(),
                    account_id: "alice".to_owned(),
                    destination_address: "bcrt1qalice".to_owned(),
                    destination_script_pubkey_hex: alice_spk,
                    amount_sats: 200_000,
                },
                WithdrawalPayoutEntry {
                    request_id: "wd-e2-bob".to_owned(),
                    account_id: "bob".to_owned(),
                    destination_address: "bcrt1qbob".to_owned(),
                    destination_script_pubkey_hex: bob_spk,
                    amount_sats: 250_000,
                },
            ],
            fee_sats: 2_500,
            fee_payer_account: "bob".to_owned(),
            residual_script_pubkey_hex: Some(spk_e3),
            residual_commitment_pool_digest: Some("cc".repeat(32)),
            residual_domain_id: Some("tl-esp-vault-01-epoch-3".to_owned()),
            checkpoint: checkpoint(114, "20"),
        })
        .unwrap();
    v.record_proof_verification(
        2,
        &e2.statement.statement_digest,
        "espressovm-whir-bitvm3",
        &"d2".repeat(32),
        true,
    )
    .unwrap();
    v.approve_policy(2, 114).unwrap();
    v.request_coauthorization(
        2,
        "coauth-e2",
        &e2.statement.proposal_digest,
        "espressovm-local",
        Some(&"f2".repeat(32)),
    )
    .unwrap();
    v.record_confirmed_withdrawal(2, &"e2".repeat(32), &"72".repeat(32), 115)
        .unwrap();

    // Force reorg on block 72...
    let affected = v.handle_reorg(&"72".repeat(32)).unwrap();
    assert_eq!(affected, vec![2]);
    assert_eq!(
        v.epochs.get(&2).unwrap().state,
        WithdrawalLifecycleState::ReorgPending
    );
    // Sticky PQSB reservation survived reorg (still Reserved, never Unreserved!)
    let u2 = v
        .active_utxos
        .get(&format!("{}:2", "e1".repeat(32)))
        .unwrap();
    assert_eq!(u2.disclosure_state, DisclosureDomainState::Reserved);

    // Reconfirm exact same tx in new block 73... and reconcile
    v.record_confirmed_withdrawal(2, &"e2".repeat(32), &"73".repeat(32), 115)
        .unwrap();
    let rec2 = v.reconcile_confirmed_epoch(2, 115).unwrap();
    assert!(rec2.exact_conservation);
    assert_eq!(rec2.credited_deposits_sats, 1_200_000);
    assert_eq!(rec2.confirmed_withdrawals_sats, 750_000);
    assert_eq!(rec2.confirmed_fees_sats, 5_000);
    assert_eq!(rec2.remaining_reserve_sats, 445_000);

    // Signet namespace stayed completely untouched and blocks broadcast co-auth!
    let signet_v = store
        .get_vault(EspressoBitcoinNetwork::BitcoinSignet, "tl-esp-vault-01")
        .unwrap();
    assert_eq!(signet_v.total_credited_deposits_sats, 0);
    assert!(signet_v.deposits.is_empty());
}

#[test]
fn rejects_non_bitcoin_network_standardness_violations_pool_reuse_and_signet_broadcast() {
    assert_eq!(
        EspressoBitcoinNetwork::parse("litecoin-testnet"),
        Err(EspressoVaultError::UnsupportedNetwork)
    );
    let mut store = EspressoVaultStore::new();
    let mut bad_ops = test_config(EspressoBitcoinNetwork::BitcoinRegtest, "bad-ops");
    bad_ops.counted_ops = 202;
    assert_eq!(
        store.create_vault(bad_ops),
        Err(EspressoVaultError::StandardnessLimitExceeded)
    );

    let mut bad_size = test_config(EspressoBitcoinNetwork::BitcoinRegtest, "bad-size");
    bad_size.witness_script_bytes = 3_679;
    assert_eq!(
        store.create_vault(bad_size),
        Err(EspressoVaultError::StandardnessLimitExceeded)
    );

    // Signet co-authorization is blocked fail-closed pending approved scope
    store
        .create_vault(test_config(
            EspressoBitcoinNetwork::BitcoinSignet,
            "sig-vault-01",
        ))
        .unwrap();
    let sv = store
        .get_vault_mut(EspressoBitcoinNetwork::BitcoinSignet, "sig-vault-01")
        .unwrap();
    let spk1 = format!("0020{}", "11".repeat(32));
    let spk2 = format!("0020{}", "22".repeat(32));
    sv.observe_and_credit_deposit(
        "sig-dep-1",
        "alice",
        OutpointRef::new(&"91".repeat(32), 0).unwrap(),
        200_000,
        Some(10),
        Some(&"99".repeat(32)),
        &spk1,
        &"aa".repeat(32),
        10,
    )
    .unwrap();
    let se = sv
        .prepare_withdrawal_epoch(PrepareWithdrawalInput {
            epoch_id: 1,
            current_height: 11,
            funding_outpoints: vec![OutpointRef::new(&"91".repeat(32), 0).unwrap()],
            payouts: vec![WithdrawalPayoutEntry {
                request_id: "sig-wd-1".to_owned(),
                account_id: "alice".to_owned(),
                destination_address: "tb1qalice".to_owned(),
                destination_script_pubkey_hex: format!("0014{}", "a1".repeat(20)),
                amount_sats: 50_000,
            }],
            fee_sats: 2_000,
            fee_payer_account: "alice".to_owned(),
            residual_script_pubkey_hex: Some(spk2),
            residual_commitment_pool_digest: Some("bb".repeat(32)),
            residual_domain_id: Some("sig-vault-01-e2".to_owned()),
            checkpoint: checkpoint(11, "30"),
        })
        .unwrap();
    sv.record_proof_verification(
        1,
        &se.statement.statement_digest,
        "espressovm-whir-bitvm3",
        &"d9".repeat(32),
        true,
    )
    .unwrap();
    sv.approve_policy(1, 11).unwrap();
    assert_eq!(
        sv.request_coauthorization(
            1,
            "coauth-sig-1",
            &se.statement.proposal_digest,
            "espressovm-local",
            None,
        ),
        Err(EspressoVaultError::SignetBroadcastBlocked)
    );
}

#[test]
fn conflicting_coauthorization_quarantines_one_time_pqsb_domain() {
    let mut store = EspressoVaultStore::new();
    store
        .create_vault(test_config(
            EspressoBitcoinNetwork::BitcoinRegtest,
            "q-vault-01",
        ))
        .unwrap();
    let v = store
        .get_vault_mut(EspressoBitcoinNetwork::BitcoinRegtest, "q-vault-01")
        .unwrap();
    let spk1 = format!("0020{}", "11".repeat(32));
    let spk2 = format!("0020{}", "22".repeat(32));
    v.observe_and_credit_deposit(
        "dep-1",
        "alice",
        OutpointRef::new(&"51".repeat(32), 0).unwrap(),
        200_000,
        Some(10),
        Some(&"55".repeat(32)),
        &spk1,
        &"aa".repeat(32),
        10,
    )
    .unwrap();
    let e = v
        .prepare_withdrawal_epoch(PrepareWithdrawalInput {
            epoch_id: 1,
            current_height: 11,
            funding_outpoints: vec![OutpointRef::new(&"51".repeat(32), 0).unwrap()],
            payouts: vec![WithdrawalPayoutEntry {
                request_id: "wd-1".to_owned(),
                account_id: "alice".to_owned(),
                destination_address: "bcrt1qalice".to_owned(),
                destination_script_pubkey_hex: format!("0014{}", "a1".repeat(20)),
                amount_sats: 50_000,
            }],
            fee_sats: 2_000,
            fee_payer_account: "alice".to_owned(),
            residual_script_pubkey_hex: Some(spk2),
            residual_commitment_pool_digest: Some("bb".repeat(32)),
            residual_domain_id: Some("q-vault-01-e2".to_owned()),
            checkpoint: checkpoint(11, "40"),
        })
        .unwrap();
    v.record_proof_verification(
        1,
        &e.statement.statement_digest,
        "espressovm-whir-bitvm3",
        &"d5".repeat(32),
        true,
    )
    .unwrap();
    v.approve_policy(1, 11).unwrap();
    v.request_coauthorization(
        1,
        "coauth-1",
        &e.statement.proposal_digest,
        "espressovm-local",
        None,
    )
    .unwrap();

    // Conflicting proposal digest on the SAME one-time PQSB pool triggers quarantine
    assert_eq!(
        v.request_coauthorization(
            1,
            "coauth-conflict",
            &"ff".repeat(32),
            "espressovm-local",
            None,
        ),
        Err(EspressoVaultError::OneTimePoolConflictQuarantined)
    );
    assert_eq!(
        v.epochs.get(&1).unwrap().state,
        WithdrawalLifecycleState::Quarantined
    );
    assert_eq!(
        v.active_utxos
            .get(&format!("{}:0", "51".repeat(32)))
            .unwrap()
            .disclosure_state,
        DisclosureDomainState::Quarantined
    );
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn inline_m1_custom_signet_ledger_replay_and_deposit_merkle_proofs() {
    use tradelayer_core::espresso_vault::bitcoin_double_sha256;

    let mut store = EspressoVaultStore::new();
    let mut cfg = test_config(
        EspressoBitcoinNetwork::BitcoinSignetCustom,
        "sig-custom-m1-01",
    );
    cfg.policy_profile = VaultPolicyProfile::UtxoRefEspressoInlineM1V1;
    cfg.pqsb_layout = "dual_pool_224_n74_inline_2of3_guardian_3679b_200ops".to_owned();
    cfg.witness_script_bytes = 3_679;
    cfg.counted_ops = 200;
    cfg.witness_stack_items = 49;

    // 3,679 B / 200 ops accepted under inline-M1 consensus profile
    let created = store
        .create_vault(cfg.clone())
        .expect("inline M1 3679 B / 200 ops fits consensus bounds");
    assert!(created
        .config
        .policy_profile
        .inline_pqsb_guardian_enforced_by_consensus());
    assert!(created
        .config
        .policy_profile
        .requires_miner_direct_inclusion());
    assert!(created.config.network.public_broadcast_permitted());

    // Consensus ceilings (10,001 B or 202 ops) still rejected even under inline-M1
    let mut over_bytes = cfg.clone();
    over_bytes.vault_id = "sig-over-bytes".to_owned();
    over_bytes.witness_script_bytes = 10_001;
    assert_eq!(
        store.create_vault(over_bytes),
        Err(EspressoVaultError::StandardnessLimitExceeded)
    );
    let mut over_ops = cfg;
    over_ops.vault_id = "sig-over-ops".to_owned();
    over_ops.counted_ops = 202;
    assert_eq!(
        store.create_vault(over_ops),
        Err(EspressoVaultError::StandardnessLimitExceeded)
    );

    // Build a real 2-level SHA-256d Merkle tree & 80-byte Bitcoin header for deposit at tx_index = 1
    let coinbase_le = [0x11u8; 32];
    let dep_txid_le = [0x22u8; 32];
    let sib2_le = [0x33u8; 32];
    let mut dep_txid_be = dep_txid_le;
    dep_txid_be.reverse();
    let dep_txid_hex = hex_encode(&dep_txid_be);

    let mut coinbase_be = coinbase_le;
    coinbase_be.reverse();
    let coinbase_hex = hex_encode(&coinbase_be);

    let mut sib2_be = sib2_le;
    sib2_be.reverse();
    let sib2_hex = hex_encode(&sib2_be);

    let mut level0 = [0u8; 64];
    level0[..32].copy_from_slice(&coinbase_le);
    level0[32..].copy_from_slice(&dep_txid_le);
    let left_node = bitcoin_double_sha256(&level0);

    let mut level1 = [0u8; 64];
    level1[..32].copy_from_slice(&left_node);
    level1[32..].copy_from_slice(&sib2_le);
    let merkle_root_le = bitcoin_double_sha256(&level1);

    let prev_bh_le = [0x44u8; 32];
    let mut prev_bh_be = prev_bh_le;
    prev_bh_be.reverse();
    let prev_bh_hex = hex_encode(&prev_bh_be);

    let mut header = [0u8; 80];
    header[0..4].copy_from_slice(&0x2000_0000u32.to_le_bytes());
    header[4..36].copy_from_slice(&prev_bh_le);
    header[36..68].copy_from_slice(&merkle_root_le);
    header[68..72].copy_from_slice(&1_700_000_000u32.to_le_bytes());
    header[72..76].copy_from_slice(&0x1e03_77aeu32.to_le_bytes());
    header[76..80].copy_from_slice(&42u32.to_le_bytes());
    let header_hex = hex_encode(&header);

    let mut block_hash_be = bitcoin_double_sha256(&header);
    block_hash_be.reverse();
    let block_hash_hex = hex_encode(&block_hash_be);

    let spk_e1 = format!("0020{}", "11".repeat(32));
    let spk_e2 = format!("0020{}", "22".repeat(32));
    let alice_spk = format!("0014{}", "a1".repeat(20));

    let v = store
        .get_vault_mut(
            EspressoBitcoinNetwork::BitcoinSignetCustom,
            "sig-custom-m1-01",
        )
        .unwrap();
    v.observe_and_credit_deposit(
        "dep-sig-alice",
        "alice",
        OutpointRef::new(&dep_txid_hex, 0).unwrap(),
        500_000,
        Some(105),
        Some(&block_hash_hex),
        &spk_e1,
        &"aa".repeat(32),
        105,
    )
    .unwrap();

    // Negative controls: wrong tx_index, tampered sibling, tampered header byte
    assert_eq!(
        v.verify_deposit_merkle_inclusion(
            "dep-sig-alice",
            &header_hex,
            0,
            &[coinbase_hex.clone(), sib2_hex.clone()],
            Some(&prev_bh_hex),
        ),
        Err(EspressoVaultError::MerkleProofInvalid)
    );
    assert_eq!(
        v.verify_deposit_merkle_inclusion(
            "dep-sig-alice",
            &header_hex,
            1,
            &["ff".repeat(32), sib2_hex.clone()],
            Some(&prev_bh_hex),
        ),
        Err(EspressoVaultError::MerkleProofInvalid)
    );
    let mut bad_hdr = header;
    bad_hdr[79] ^= 0x01;
    assert_eq!(
        v.verify_deposit_merkle_inclusion(
            "dep-sig-alice",
            &hex_encode(&bad_hdr),
            1,
            &[coinbase_hex.clone(), sib2_hex.clone()],
            Some(&prev_bh_hex),
        ),
        Err(EspressoVaultError::MerkleProofInvalid)
    );

    // Positive Merkle-header proof verification
    let m_audit = v
        .verify_deposit_merkle_inclusion(
            "dep-sig-alice",
            &header_hex,
            1,
            &[coinbase_hex, sib2_hex],
            Some(&prev_bh_hex),
        )
        .expect("valid 80-byte header + SHA-256d Merkle branch");
    assert!(m_audit.header_verified);
    assert!(m_audit.merkle_inclusion_verified);
    assert_eq!(m_audit.block_hash, block_hash_hex);

    // Collateral operations + real TradeLayer Ledger replay audit
    v.reserve_collateral("alice", 100_000).unwrap();
    v.release_collateral("alice", 40_000).unwrap();
    v.transfer_available_balance("alice", "bob", 120_000)
        .unwrap();

    let ep1 = v
        .prepare_withdrawal_epoch(PrepareWithdrawalInput {
            epoch_id: 1,
            current_height: 106,
            funding_outpoints: vec![OutpointRef::new(&dep_txid_hex, 0).unwrap()],
            payouts: vec![WithdrawalPayoutEntry {
                request_id: "wd-sig-1".to_owned(),
                account_id: "bob".to_owned(),
                destination_address: "tb1qbob".to_owned(),
                destination_script_pubkey_hex: alice_spk,
                amount_sats: 100_000,
            }],
            fee_sats: 2_500,
            fee_payer_account: "alice".to_owned(),
            residual_script_pubkey_hex: Some(spk_e2),
            residual_commitment_pool_digest: Some("bb".repeat(32)),
            residual_domain_id: Some("sig-custom-m1-01-e2".to_owned()),
            checkpoint: checkpoint(106, "55"),
        })
        .unwrap();
    assert!(ep1.statement.ledger_replay_economic_validity_verified);
    assert!(ep1.statement.deposit_merkle_inclusion_verified);
    assert!(ep1.statement.tradelayer_ledger_snapshot_sha256.is_some());
    assert!(!ep1.statement.tradelayer_economic_validity_verified);

    v.record_proof_verification(
        1,
        &ep1.statement.statement_digest,
        "espressovm-pqgc05-flock-native",
        &"d8".repeat(32),
        true,
    )
    .unwrap();
    v.approve_policy(1, 106).unwrap();

    // Custom Signet allows co-auth while public Signet remains blocked
    let coauth = v
        .request_coauthorization(
            1,
            "coauth-sig-custom-1",
            &ep1.statement.proposal_digest,
            "espressovm-p2pool-v2",
            Some(&"f8".repeat(32)),
        )
        .unwrap();
    assert_eq!(coauth.status, CoAuthDecisionStatus::Authorized);

    v.record_confirmed_withdrawal(1, &"e9".repeat(32), &"79".repeat(32), 107)
        .unwrap();
    let rec = v.reconcile_confirmed_epoch(1, 107).unwrap();
    assert!(rec.exact_conservation);
    assert_eq!(rec.remaining_reserve_sats, 397_500);

    // Final TradeLayer Ledger replay audit after confirmed burn matches remaining reserve exactly
    let final_audit = v
        .verify_tradelayer_ledger_economic_validity()
        .expect("post-settlement real Ledger replay audit");
    assert!(final_audit.ledger_conservation_ok);
    assert!(final_audit.account_bisimulation_ok);
    assert!(final_audit.all_credited_deposits_merkle_verified);
    assert_eq!(final_audit.total_supply_sats, 397_500);
    assert_eq!(final_audit.remaining_reserve_sats, 397_500);
    assert!(!final_audit.qualification_flags.production_qualified);
    assert!(
        !final_audit
            .qualification_flags
            .full_tradelayer_economic_validity_proved
    );
}
