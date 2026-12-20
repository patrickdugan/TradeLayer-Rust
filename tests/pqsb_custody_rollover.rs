//! Unit & negative consensus test suite for TradeLayer-Rust bare PQSB-Legacy
//! custody rotation (`Commit`, `Withdraw`), raw-script `ParticipantId`
//! classification, BIP-433 P2A (`0x51024e73`) filtering, TRUC v2/v3 boundaries,
//! encrypted vault storage, OTS anti-double-spend locks, direct-to-miner relay,
//! and automated bilateral 2-of-2 P2WSH channel rollovers (`C_1 -> C_2 -> C_3`).

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;

use tradelayer_core::admission::{AdmissionNetwork, ParentOutpoint, ParentOutput};
use tradelayer_core::ledger::{AccountId, ChannelSide, PropertyId};
use tradelayer_core::pqsb_channel_cycler::{
    AutoCyclerPolicy, BilateralChannelAutoCycler, ChannelLifecycleStatus, CyclerError,
    EphemeralChannelKey, RolloverTrigger,
};
use tradelayer_core::pqsb_channel_rollover::{
    encode_channel_rollover, encode_positional_commit, encode_positional_withdrawal,
    encode_ref_commit, AppliedPqsbTx, ChannelRolloverPayload, CustodyMode, OffChainChannelTrade,
    PqsbChannelBook, RolloverDelta, RolloverError, DISPUTE_WINDOW_BLOCKS, PQSB_CUSTODY_TX_VERSION,
    ROLLOVER_TRUC_TX_VERSION,
};
use tradelayer_core::pqsb_relay::{
    DirectMinerRelay, MinerSubmissionReceipt, RelayError, SafeDirectMinerSubmitter,
    SubmissionJournalEntry,
};
use tradelayer_core::pqsb_vault::{
    classify_raw_script, classify_raw_script_for_network, extract_positional_io,
    inspect_bare_pqsb_legacy_script_for_network, legacy_sighash_all_digest, OutputScriptKind,
    ParticipantId, PqsbScriptError, PqsbVaultId, RawScriptClass, P2A_SCRIPT_PUBKEY,
    SEQ_BIP68_DISABLE,
};
use tradelayer_core::pqsb_wallet::{
    audit_espresso_vault_bytes, build_2of2_p2wsh_scripts, build_and_sign_p2wpkh_cpfp_child,
    build_and_sign_truc_p2a_cpfp_child, build_and_sign_truc_rollover_tx, build_op_return_script,
    build_p2wpkh_script_pubkey, build_pqsb_commit_skeleton, build_pqsb_withdraw_skeleton,
    derive_compressed_pubkey, seal_vault_v2, sign_digest_rfc6979_der_all, sign_p2wpkh_input_bip143,
    unseal_vault_v2, DerivedPqsbVault, EspressoVaultAudit, ExtraFeeInput, OtsSpendLock,
    PqsbBlackBoxDriver, PqsbCommitBuildSpec, PqsbHdVaultQueue, PqsbWithdrawBuildSpec,
    SolvedPqsbWitness, VaultBinding, WalletError, WalletRawTx, WalletTxIn, WalletTxOut,
    DEFAULT_P2A_ANCHOR_SATS, DEFAULT_PQSB_ANCHOR_SATS,
};

// ---------------------------------------------------------------------------
// Synthetic Espresso `legacy_four` Structural Fixtures (Zero External Deps)
// ---------------------------------------------------------------------------

const TEST_PQSB_ITEMS: usize = 59;

/// Constructs a structurally exact bare Espresso `legacy_four` scriptPubKey
/// (199-style 4x OP_CODESEPARATOR, 4x OP_SHA1, 4x OP_MIN, 3x OP_CHECKMULTISIGVERIFY,
/// 4x OP_SIZE <d_len> OP_EQUALVERIFY, trailing OP_CHECKSIG, <=10,000 B, <=201 ops)
/// bound to `cosig_privkey` and unique `salt_tag` so unit tests run purely offline.
fn make_canonical_bare_pqsb_script(cosig_privkey: &[u8; 32], d_len: u8, salt_tag: u8) -> Vec<u8> {
    let pubkey = derive_compressed_pubkey(cosig_privkey).unwrap();
    let mut s = Vec::with_capacity(420);
    // Prefix: OP_DEPTH <items> OP_EQUALVERIFY <33B compressed pubkey> OP_CHECKSIGVERIFY
    s.push(0x74); // OP_DEPTH
    s.push(1);
    s.push(TEST_PQSB_ITEMS as u8);
    s.push(0x88); // OP_EQUALVERIFY
    s.push(33);
    s.extend_from_slice(&pubkey);
    s.push(0xad); // OP_CHECKSIGVERIFY

    // Repetition 0: OP_SIZE <d_len> OP_EQUALVERIFY + OP_CODESEPARATOR + OP_MIN + OP_SHA1
    s.push(0x82); // OP_SIZE
    s.push(1);
    s.push(d_len);
    s.push(0x88); // OP_EQUALVERIFY
    s.push(0xab); // OP_CODESEPARATOR (#1)
    s.push(0xa3); // OP_MIN (#1)
    s.push(0xa7); // OP_SHA1 (#1)
    s.push(0x88); // OP_EQUALVERIFY

    // Unique commitment padding so each vault has a distinct scriptPubKey & >= 200 bytes
    for k in 0..6u8 {
        s.push(20);
        let mut com = [salt_tag; 20];
        com[0] = salt_tag;
        com[19] = k;
        s.extend_from_slice(&com);
    }

    // Repetitions 1, 2, 3: OP_MIN + OP_SHA1 + OP_SIZE <d_len> OP_EQUALVERIFY + OP_CHECKMULTISIGVERIFY
    for _ in 0..3 {
        s.push(0xa3); // OP_MIN
        s.push(0xa7); // OP_SHA1
        s.push(0x88); // OP_EQUALVERIFY
        s.push(0x82); // OP_SIZE
        s.push(1);
        s.push(d_len);
        s.push(0x88); // OP_EQUALVERIFY
        s.push(0xaf); // OP_CHECKMULTISIGVERIFY
    }
    // Trailing 3 OP_CODESEPARATORs + OP_CHECKSIG
    s.extend_from_slice(&[0xab; 3]); // OP_CODESEPARATOR (#2, #3, #4)
    s.push(0xac); // trailing OP_CHECKSIG
    s
}

/// Builds a push-only `scriptSig` with `TEST_PQSB_ITEMS` stack items and a valid
/// Legacy `SIGHASH_ALL` ECDSA co-signature on top for `vin = 0`.
fn sign_bare_pqsb_cosig_scriptsig(
    tx: &WalletRawTx,
    prev_script_pubkey: &[u8],
    cosig_privkey: &[u8; 32],
) -> Vec<u8> {
    let raw_unsigned = tx.serialize(false);
    let digest = legacy_sighash_all_digest(&raw_unsigned, 0, prev_script_pubkey).unwrap();
    let cosig = sign_digest_rfc6979_der_all(cosig_privkey, &digest).unwrap();
    let mut ss = Vec::with_capacity(TEST_PQSB_ITEMS * 2 + cosig.len() + 2);
    ss.resize(TEST_PQSB_ITEMS - 1, 0x51); // OP_1 (small integer push)
    ss.push(cosig.len() as u8);
    ss.extend_from_slice(&cosig);
    ss
}

fn privkey_from_byte(b: u8) -> [u8; 32] {
    let mut k = [0u8; 32];
    k[31] = b;
    k[0] = 0x11;
    k
}

// ---------------------------------------------------------------------------
// Mock Black-Box Driver & Mock Relays for Offline Wallet / Cycler Unit Tests
// ---------------------------------------------------------------------------

struct MockEspressoDriver {
    d_len: u8,
}

impl PqsbBlackBoxDriver for MockEspressoDriver {
    fn derive_lock(
        &self,
        _network: AdmissionNetwork,
        _level: u16,
        d_override: Option<[u8; 4]>,
        seed_bytes: &[u8; 32],
        index: u32,
    ) -> Result<(Vec<u8>, Vec<u8>), WalletError> {
        let d = d_override.map_or(self.d_len, |arr| arr[0]);
        let mut privkey = *seed_bytes;
        privkey[0] &= 0x3f;
        if privkey == [0u8; 32] {
            privkey[31] = 1;
        }
        let spk = make_canonical_bare_pqsb_script(&privkey, d, (index as u8).wrapping_add(1));
        let mut secret_blob = Vec::with_capacity(32 + spk.len());
        secret_blob.extend_from_slice(&privkey);
        secret_blob.extend_from_slice(&spk);
        Ok((spk, secret_blob))
    }

    fn solve_spend(
        &self,
        lock_secret_json: &[u8],
        unsigned_tx: &WalletRawTx,
    ) -> Result<SolvedPqsbWitness, WalletError> {
        let privkey: [u8; 32] = lock_secret_json[..32].try_into().unwrap();
        let spk = &lock_secret_json[32..];
        let mut tx = unsigned_tx.clone();
        let seq = SEQ_BIP68_DISABLE | 42;
        tx.inputs[0].sequence = seq;
        let script_sig = sign_bare_pqsb_cosig_scriptsig(&tx, spk, &privkey);
        Ok(SolvedPqsbWitness {
            sequence: seq,
            locktime: tx.locktime,
            script_sig,
            model_verdict: "mock-ok".into(),
            nonce_tries: 17,
            subset_tries: [5, 7, 9],
        })
    }
}

struct MockRelay {
    public: bool,
    packages: RefCell<Vec<Vec<Vec<u8>>>>,
}

impl MockRelay {
    fn private() -> Self {
        Self {
            public: false,
            packages: RefCell::new(Vec::new()),
        }
    }
    fn public_mempool() -> Self {
        Self {
            public: true,
            packages: RefCell::new(Vec::new()),
        }
    }
}

impl DirectMinerRelay for MockRelay {
    fn backend_name(&self) -> &str {
        if self.public {
            "mock-public-mempool"
        } else {
            "mock-direct-miner"
        }
    }
    fn exposes_to_public_mempool(&self) -> bool {
        self.public
    }
    fn submit_package(&self, raw_txs: &[Vec<u8>]) -> Result<MinerSubmissionReceipt, RelayError> {
        self.packages.borrow_mut().push(raw_txs.to_vec());
        Ok(MinerSubmissionReceipt {
            backend: self.backend_name().to_owned(),
            parent_txid_hex: "00".repeat(32),
            cpfp_child_txid_hex: raw_txs.get(1).map(|_| "11".repeat(32)),
            accepted: true,
            miner_reference: "mock-accepted".into(),
            attempt_number: 1,
        })
    }
}

// ---------------------------------------------------------------------------
// Test 1: BIP-433 P2A Filtering (Tail OR Head) & OP_RETURN Filtering
// ---------------------------------------------------------------------------

#[test]
fn p2a_filtering_at_tail_and_head_and_op_return_skipping() {
    assert_eq!(
        classify_raw_script(&P2A_SCRIPT_PUBKEY),
        RawScriptClass::PayToAnchor
    );
    let op_ret = build_op_return_script(b"tl41,3e8,,0,,0").unwrap();
    assert!(matches!(
        classify_raw_script(&op_ret),
        RawScriptClass::OpReturn(Some(_))
    ));

    let v1_priv = privkey_from_byte(1);
    let v2_priv = privkey_from_byte(2);
    let v1_spk = make_canonical_bare_pqsb_script(&v1_priv, 56, 10);
    let v2_spk = make_canonical_bare_pqsb_script(&v2_priv, 56, 20);
    let pk_a = derive_compressed_pubkey(&privkey_from_byte(3)).unwrap();
    let pk_b = derive_compressed_pubkey(&privkey_from_byte(4)).unwrap();
    let (_, c1_spk) = build_2of2_p2wsh_scripts(&pk_a, &pk_b);
    let change_spk = build_p2wpkh_script_pubkey(&pk_a);

    let parent_v1 = ParentOutput {
        amount_satoshis: 500_000,
        script_pubkey: v1_spk.clone(),
    };

    // Case A: P2A at TAIL (vout[4])
    let tx_tail = WalletRawTx {
        version: 2,
        inputs: vec![WalletTxIn {
            prev_txid_raw: [0xaa; 32],
            prev_vout: 0,
            script_sig: vec![],
            sequence: SEQ_BIP68_DISABLE,
            witness: vec![],
        }],
        outputs: vec![
            WalletTxOut {
                value_sats: 50_000,
                script_pubkey: c1_spk.clone(),
            },
            WalletTxOut {
                value_sats: DEFAULT_PQSB_ANCHOR_SATS,
                script_pubkey: v2_spk.clone(),
            },
            WalletTxOut {
                value_sats: 400_000,
                script_pubkey: change_spk.clone(),
            },
            WalletTxOut {
                value_sats: 0,
                script_pubkey: op_ret.clone(),
            },
            WalletTxOut {
                value_sats: DEFAULT_P2A_ANCHOR_SATS,
                script_pubkey: P2A_SCRIPT_PUBKEY.to_vec(),
            },
        ],
        locktime: 500_000_000,
    };
    let io_tail = extract_positional_io(
        AdmissionNetwork::Regtest,
        &tx_tail.serialize(false),
        &parent_v1,
    )
    .unwrap();
    assert_eq!(io_tail.p2a_vouts, vec![4]);
    assert_eq!(io_tail.op_returns.len(), 1);
    assert_eq!(io_tail.spendable_outputs.len(), 3);
    assert_eq!(io_tail.spendable_outputs[0].raw_vout, 0);
    assert!(io_tail.spendable_outputs[0].participant.is_p2wsh());
    assert_eq!(io_tail.spendable_outputs[1].raw_vout, 1);
    assert!(io_tail.spendable_outputs[1].participant.is_pqsb_vault());
    assert_eq!(io_tail.spendable_outputs[2].raw_vout, 2);
    assert_eq!(io_tail.spendable_outputs[2].kind, OutputScriptKind::P2wpkh);

    // Case B: P2A at HEAD (raw vout[0]) AND OP_RETURN at raw vout[1] ->
    // filtered vout[0] MUST still be C_1 (raw vout[2]) and filtered vout[1] MUST be V_2 (raw vout[3])!
    let tx_head = WalletRawTx {
        version: 2,
        inputs: tx_tail.inputs.clone(),
        outputs: vec![
            WalletTxOut {
                value_sats: DEFAULT_P2A_ANCHOR_SATS,
                script_pubkey: P2A_SCRIPT_PUBKEY.to_vec(),
            },
            WalletTxOut {
                value_sats: 0,
                script_pubkey: op_ret,
            },
            WalletTxOut {
                value_sats: 50_000,
                script_pubkey: c1_spk,
            },
            WalletTxOut {
                value_sats: DEFAULT_PQSB_ANCHOR_SATS,
                script_pubkey: v2_spk,
            },
            WalletTxOut {
                value_sats: 400_000,
                script_pubkey: change_spk,
            },
        ],
        locktime: 500_000_000,
    };
    let io_head = extract_positional_io(
        AdmissionNetwork::Regtest,
        &tx_head.serialize(false),
        &parent_v1,
    )
    .unwrap();
    assert_eq!(io_head.p2a_vouts, vec![0]);
    assert_eq!(io_head.spendable_outputs.len(), 3);
    assert_eq!(io_head.spendable_outputs[0].raw_vout, 2);
    assert_eq!(io_head.spendable_outputs[0].ref_index, 0);
    assert!(io_head.spendable_outputs[0].participant.is_p2wsh());
    assert_eq!(io_head.spendable_outputs[1].raw_vout, 3);
    assert_eq!(io_head.spendable_outputs[1].ref_index, 1);
    assert!(io_head.spendable_outputs[1].participant.is_pqsb_vault());
    assert_eq!(
        io_head.spendable_outputs[0].participant,
        io_tail.spendable_outputs[0].participant
    );
    assert_eq!(
        io_head.spendable_outputs[1].participant,
        io_tail.spendable_outputs[1].participant
    );
}

// ---------------------------------------------------------------------------
// Test 2: Bare PQSB-Legacy Full SHA-256 Vault ID & Forbidden Wrappers / Opcodes
// ---------------------------------------------------------------------------

#[test]
fn bare_pqsb_legacy_sha256_vault_id_and_wrapper_rejections() {
    let priv1 = privkey_from_byte(7);
    let script_124 = make_canonical_bare_pqsb_script(&priv1, 56, 77);
    let info = inspect_bare_pqsb_legacy_script_for_network(AdmissionNetwork::Mainnet, &script_124)
        .unwrap();
    assert_eq!(info.d_lengths, [56, 56, 56, 56]);

    let vid =
        PqsbVaultId::from_bare_script_for_network(AdmissionNetwork::Mainnet, &script_124).unwrap();
    assert_eq!(vid.as_str().len(), 70); // "pqsb1_" + full 64 hex chars (zero truncation!)
    assert!(PqsbVaultId::is_valid_str(vid.as_str()));
    assert_eq!(
        classify_raw_script_for_network(AdmissionNetwork::Mainnet, &script_124),
        RawScriptClass::Participant(ParticipantId::PqsbVault(vid.digest()))
    );

    // P2SH wrapper -> FORBIDDEN
    let p2sh = [vec![0xa9, 20], vec![0x33; 20], vec![0x87]].concat();
    assert!(matches!(
        inspect_bare_pqsb_legacy_script_for_network(AdmissionNetwork::Mainnet, &p2sh),
        Err(PqsbScriptError::WrappedScriptForbidden(_))
    ));
    // P2TR wrapper -> FORBIDDEN
    let p2tr = [vec![0x51, 32], vec![0x44; 32]].concat();
    assert!(matches!(
        inspect_bare_pqsb_legacy_script_for_network(AdmissionNetwork::Mainnet, &p2tr),
        Err(PqsbScriptError::WrappedScriptForbidden(_))
    ));
    // P2WSH wrapper -> FORBIDDEN for bare PQSB-Legacy custody
    let p2wsh = [vec![0x00, 32], vec![0x55; 32]].concat();
    assert!(matches!(
        inspect_bare_pqsb_legacy_script_for_network(AdmissionNetwork::Mainnet, &p2wsh),
        Err(PqsbScriptError::WrappedScriptForbidden(_))
    ));
    // Inline-guardian OP_IF (0x63) / OP_CLTV (0xb1) -> FORBIDDEN
    let mut with_op_if = script_124.clone();
    with_op_if.insert(with_op_if.len() - 1, 0x63);
    assert!(matches!(
        inspect_bare_pqsb_legacy_script_for_network(AdmissionNetwork::Mainnet, &with_op_if),
        Err(PqsbScriptError::ForbiddenOpcode { op: 0x63 })
    ));
    // Oversized > 10,000 bytes -> REJECTED
    let mut huge = script_124.clone();
    huge.resize(10_001, 0x00);
    assert!(matches!(
        inspect_bare_pqsb_legacy_script_for_network(AdmissionNetwork::Mainnet, &huge),
        Err(PqsbScriptError::ScriptSizeOutOfBounds { len: 10_001 })
    ));
    // Reduced security D=58 -> REJECTED on Mainnet, ALLOWED on Regtest
    let script_d58 = make_canonical_bare_pqsb_script(&priv1, 58, 78);
    assert!(matches!(
        inspect_bare_pqsb_legacy_script_for_network(AdmissionNetwork::Mainnet, &script_d58),
        Err(PqsbScriptError::SecurityLevelTooLow {
            max_d: 58,
            allowed_max_d: 56
        })
    ));
    assert!(
        inspect_bare_pqsb_legacy_script_for_network(AdmissionNetwork::Regtest, &script_d58).is_ok()
    );
}

// ---------------------------------------------------------------------------
// Test 3: Rejection of P2A and OP_RETURN as vin[0] Sender
// ---------------------------------------------------------------------------

#[test]
fn rejects_p2a_and_op_return_as_vin0_sender() {
    let dummy_tx = WalletRawTx {
        version: 2,
        inputs: vec![WalletTxIn {
            prev_txid_raw: [0x22; 32],
            prev_vout: 0,
            script_sig: vec![],
            sequence: SEQ_BIP68_DISABLE,
            witness: vec![],
        }],
        outputs: vec![WalletTxOut {
            value_sats: 0,
            script_pubkey: build_op_return_script(b"tl41,10,,0,,0").unwrap(),
        }],
        locktime: 0,
    };
    let raw = dummy_tx.serialize(false);

    let p2a_parent = ParentOutput {
        amount_satoshis: DEFAULT_P2A_ANCHOR_SATS,
        script_pubkey: P2A_SCRIPT_PUBKEY.to_vec(),
    };
    assert_eq!(
        extract_positional_io(AdmissionNetwork::Regtest, &raw, &p2a_parent),
        Err(PqsbScriptError::PayToAnchorSenderForbidden)
    );

    let op_ret_parent = ParentOutput {
        amount_satoshis: 0,
        script_pubkey: build_op_return_script(b"hello").unwrap(),
    };
    assert_eq!(
        extract_positional_io(AdmissionNetwork::Regtest, &raw, &op_ret_parent),
        Err(PqsbScriptError::OpReturnSenderForbidden)
    );
}

// ---------------------------------------------------------------------------
// Test 4: Legacy ECDSA Change at vout[1] vs PQSB V_2 Rotation & Missing V_2 Rejection
// ---------------------------------------------------------------------------

#[test]
fn legacy_ecdsa_vout1_compat_vs_strict_pqsb_v2_rotation_enforcement() {
    let prop = PropertyId::try_from(1).unwrap();
    let mut book = PqsbChannelBook::new();

    let alice_priv = privkey_from_byte(11);
    let alice_pk = derive_compressed_pubkey(&alice_priv).unwrap();
    let alice_spk = build_p2wpkh_script_pubkey(&alice_pk);
    let alice_addr = match classify_raw_script(&alice_spk) {
        RawScriptClass::Participant(p) => p.to_account_string(AdmissionNetwork::Regtest),
        _ => panic!("expected p2wpkh"),
    };
    let alice_acc = AccountId::try_from(alice_addr.as_str()).unwrap();
    book.credit_available(alice_acc.clone(), prop, 10_000)
        .unwrap();

    let pk_a = derive_compressed_pubkey(&privkey_from_byte(12)).unwrap();
    let pk_b = derive_compressed_pubkey(&privkey_from_byte(13)).unwrap();
    let (_, c1_spk) = build_2of2_p2wsh_scripts(&pk_a, &pk_b);

    // 4A. Standard ECDSA vin[0] with ordinary P2WPKH change at vout[1] -> ACCEPTED,
    // preserving backward compatibility (withdraw_authority == alice).
    let mut ecdsa_commit = WalletRawTx {
        version: 2,
        inputs: vec![WalletTxIn {
            prev_txid_raw: [0x31; 32],
            prev_vout: 0,
            script_sig: vec![],
            sequence: 0xffff_fffd,
            witness: vec![],
        }],
        outputs: vec![
            WalletTxOut {
                value_sats: 50_000,
                script_pubkey: c1_spk.clone(),
            },
            WalletTxOut {
                value_sats: 40_000,
                script_pubkey: alice_spk.clone(), // ordinary ECDSA change at vout[1]
            },
            WalletTxOut {
                value_sats: 0,
                script_pubkey: build_op_return_script(
                    encode_positional_commit(1, 5_000, false).as_bytes(),
                )
                .unwrap(),
            },
        ],
        locktime: 0,
    };
    sign_p2wpkh_input_bip143(&mut ecdsa_commit, 0, &alice_priv, 100_000).unwrap();
    let parent_alice = ParentOutput {
        amount_satoshis: 100_000,
        script_pubkey: alice_spk.clone(),
    };
    let applied = book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            101,
            &ecdsa_commit.serialize(true),
            &parent_alice,
            None,
        )
        .unwrap();
    match applied {
        AppliedPqsbTx::Commit {
            withdraw_authority, ..
        } => assert_eq!(withdraw_authority, alice_acc),
        other => panic!("expected Commit, got {other:?}"),
    }

    // 4B. Bare PQSB-Legacy V_1 Commit MISSING V_2 (ordinary P2WPKH at vout[1]) -> STRICTLY REJECTED!
    let v1_priv = privkey_from_byte(21);
    let v2_priv = privkey_from_byte(22);
    let v1_spk = make_canonical_bare_pqsb_script(&v1_priv, 56, 21);
    let v2_spk = make_canonical_bare_pqsb_script(&v2_priv, 56, 22);
    let v1_id = PqsbVaultId::from_bare_script(&v1_spk).unwrap();
    let v2_id = PqsbVaultId::from_bare_script(&v2_spk).unwrap();
    let v1_acc = AccountId::try_from(v1_id.as_str()).unwrap();
    book.credit_available(v1_acc, prop, 20_000).unwrap();

    let (_, c2_spk) = build_2of2_p2wsh_scripts(
        &derive_compressed_pubkey(&privkey_from_byte(23)).unwrap(),
        &derive_compressed_pubkey(&privkey_from_byte(24)).unwrap(),
    );
    let parent_v1 = ParentOutput {
        amount_satoshis: 200_000,
        script_pubkey: v1_spk.clone(),
    };

    let mut bad_missing_v2 = WalletRawTx {
        version: PQSB_CUSTODY_TX_VERSION,
        inputs: vec![WalletTxIn {
            prev_txid_raw: [0x41; 32],
            prev_vout: 0,
            script_sig: vec![],
            sequence: SEQ_BIP68_DISABLE | 1,
            witness: vec![],
        }],
        outputs: vec![
            WalletTxOut {
                value_sats: 50_000,
                script_pubkey: c2_spk.clone(),
            },
            WalletTxOut {
                value_sats: 130_000,
                script_pubkey: alice_spk.clone(), // NOT PQSB V_2!
            },
            WalletTxOut {
                value_sats: 0,
                script_pubkey: build_op_return_script(
                    encode_positional_commit(1, 10_000, false).as_bytes(),
                )
                .unwrap(),
            },
        ],
        locktime: 500_000_000,
    };
    bad_missing_v2.inputs[0].script_sig =
        sign_bare_pqsb_cosig_scriptsig(&bad_missing_v2, &v1_spk, &v1_priv);
    assert_eq!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            102,
            &bad_missing_v2.serialize(false),
            &parent_v1,
            None,
        ),
        Err(RolloverError::MissingPqsbWithdrawAuthorityRotation)
    );

    // 4C. Bare PQSB-Legacy V_1 Commit reusing V_1 at vout[1] -> REJECTED (OtsVaultReuseInOutputs)!
    let mut bad_reuse_v1 = bad_missing_v2.clone();
    bad_reuse_v1.outputs[1].script_pubkey = v1_spk.clone();
    bad_reuse_v1.inputs[0].script_sig =
        sign_bare_pqsb_cosig_scriptsig(&bad_reuse_v1, &v1_spk, &v1_priv);
    assert!(matches!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            102,
            &bad_reuse_v1.serialize(false),
            &parent_v1,
            None,
        ),
        Err(RolloverError::OtsVaultReuseInOutputs(_))
    ));

    // 4D. Explicit ref:<p2a_vout> targeting P2A -> REJECTED!
    let mut bad_ref_p2a = bad_missing_v2.clone();
    bad_ref_p2a.outputs = vec![
        WalletTxOut {
            value_sats: DEFAULT_P2A_ANCHOR_SATS,
            script_pubkey: P2A_SCRIPT_PUBKEY.to_vec(),
        },
        WalletTxOut {
            value_sats: 50_000,
            script_pubkey: c2_spk.clone(),
        },
        WalletTxOut {
            value_sats: DEFAULT_PQSB_ANCHOR_SATS,
            script_pubkey: v2_spk.clone(),
        },
        WalletTxOut {
            value_sats: 0,
            script_pubkey: build_op_return_script(encode_ref_commit(1, 10_000, 0).as_bytes())
                .unwrap(),
        },
    ];
    bad_ref_p2a.inputs[0].script_sig =
        sign_bare_pqsb_cosig_scriptsig(&bad_ref_p2a, &v1_spk, &v1_priv);
    assert_eq!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            102,
            &bad_ref_p2a.serialize(false),
            &parent_v1,
            None,
        ),
        Err(RolloverError::ExplicitRefTargetsIgnoredOutput { raw_vout: 0 })
    );

    // 4E. Valid PQSB V_1 Commit with distinct V_2 at vout[1] -> ACCEPTED, binds V_2!
    let mut good_pqsb_commit = bad_missing_v2;
    good_pqsb_commit.outputs[1].value_sats = DEFAULT_PQSB_ANCHOR_SATS;
    good_pqsb_commit.outputs[1].script_pubkey = v2_spk;
    good_pqsb_commit.outputs.insert(
        2,
        WalletTxOut {
            value_sats: 100_000,
            script_pubkey: alice_spk, // excess BTC change at vout[2]
        },
    );
    good_pqsb_commit.inputs[0].script_sig =
        sign_bare_pqsb_cosig_scriptsig(&good_pqsb_commit, &v1_spk, &v1_priv);
    let ok = book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            102,
            &good_pqsb_commit.serialize(false),
            &parent_v1,
            None,
        )
        .unwrap();
    match ok {
        AppliedPqsbTx::Commit {
            withdraw_authority, ..
        } => {
            assert_eq!(withdraw_authority.as_str(), v2_id.as_str());
        }
        other => panic!("expected Commit, got {other:?}"),
    }
    assert!(book.is_pqsb_vault_spent(v1_id.as_str()));
    assert!(!book.is_pqsb_vault_spent(v2_id.as_str()));
}

// ---------------------------------------------------------------------------
// Test 5: Multi-Input Fee Funding Pins vin[0] & BIP-69 Disabled Anchor Layout
// ---------------------------------------------------------------------------

#[test]
fn multi_input_fee_funding_pins_vin0_and_preserves_positional_vout2_change() {
    let v1_priv = privkey_from_byte(31);
    let v2_priv = privkey_from_byte(32);
    let fee_priv = privkey_from_byte(33);
    let chg_priv = privkey_from_byte(34);
    let v1_spk = make_canonical_bare_pqsb_script(&v1_priv, 56, 31);
    let v2_spk = make_canonical_bare_pqsb_script(&v2_priv, 56, 32);
    let chg_spk = build_p2wpkh_script_pubkey(&derive_compressed_pubkey(&chg_priv).unwrap());
    let (_, c1_spk) = build_2of2_p2wsh_scripts(
        &derive_compressed_pubkey(&privkey_from_byte(35)).unwrap(),
        &derive_compressed_pubkey(&privkey_from_byte(36)).unwrap(),
    );

    // Deliberately choose outpoint txids that would SWAP if BIP-69 sorting ran!
    let v1_outpoint = ParentOutpoint {
        txid_raw: [0xff; 32],
        vout: 5,
    };
    let fee_in = ExtraFeeInput {
        outpoint: ParentOutpoint {
            txid_raw: [0x01; 32],
            vout: 0,
        },
        amount_sats: 100_000,
        privkey32: fee_priv,
    };
    let spec = PqsbCommitBuildSpec {
        v1_outpoint,
        v1_sats: 500_000,
        extra_fee_input: Some(fee_in.clone()),
        channel_c1_p2wsh_script: c1_spk.clone(),
        channel_c1_sats: 50_000,
        v2_script_pubkey: v2_spk.clone(),
        v2_anchor_sats: DEFAULT_PQSB_ANCHOR_SATS,
        change_p2wpkh_script: chg_spk.clone(),
        fee_sats: 15_000,
        property_id: 1,
        amount_atoms: 75_000,
        pay_enabled: false,
    };
    let (mut tx, change_vout) = build_pqsb_commit_skeleton(&spec, &v1_spk).unwrap();
    assert_eq!(tx.version, PQSB_CUSTODY_TX_VERSION);
    assert_eq!(tx.inputs.len(), 2);
    assert_eq!(tx.inputs[0].prev_txid_raw, [0xff; 32]); // vin[0] pinned to V_1 (NO BIP-69!)
    assert_eq!(tx.inputs[1].prev_txid_raw, [0x01; 32]); // vin[1] extra fee input
    assert_eq!(tx.outputs[0].script_pubkey, c1_spk); // vout[0] = C_1
    assert_eq!(tx.outputs[1].script_pubkey, v2_spk); // vout[1] = V_2
    assert_eq!(tx.outputs[1].value_sats, DEFAULT_PQSB_ANCHOR_SATS); // minimal 31,000-sat anchor!
    assert_eq!(change_vout, Some(2));
    assert_eq!(tx.outputs[2].script_pubkey, chg_spk); // vout[2] = excess BTC change!
    assert_eq!(tx.outputs[2].value_sats, 504_000);
    // ZERO P2A outputs on bare PQSB Commit!
    assert!(tx
        .outputs
        .iter()
        .all(|o| o.script_pubkey != P2A_SCRIPT_PUBKEY));

    // Sign vin[0] (Legacy PQSB co-sig) AND vin[1] (SegWit BIP-143 P2WPKH fee input)
    tx.inputs[0].script_sig = sign_bare_pqsb_cosig_scriptsig(&tx, &v1_spk, &v1_priv);
    sign_p2wpkh_input_bip143(&mut tx, 1, &fee_in.privkey32, fee_in.amount_sats).unwrap();

    // Feed mixed Legacy vin[0] + SegWit vin[1] raw tx into PqsbChannelBook!
    let prop = PropertyId::try_from(1).unwrap();
    let v1_id = PqsbVaultId::from_bare_script(&v1_spk).unwrap();
    let v2_id = PqsbVaultId::from_bare_script(&v2_spk).unwrap();
    let mut book = PqsbChannelBook::new();
    book.credit_available(AccountId::try_from(v1_id.as_str()).unwrap(), prop, 100_000)
        .unwrap();
    let parent_v1 = ParentOutput {
        amount_satoshis: 500_000,
        script_pubkey: v1_spk,
    };
    let res = book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            105,
            &tx.serialize(true),
            &parent_v1,
            None,
        )
        .unwrap();
    match res {
        AppliedPqsbTx::Commit {
            withdraw_authority,
            amount_atoms,
            ..
        } => {
            assert_eq!(withdraw_authority.as_str(), v2_id.as_str());
            assert_eq!(amount_atoms, 75_000);
        }
        other => panic!("expected Commit, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Test 6 & 7: Full Lifecycle (Commit -> TRUC v3 Rollovers C1->C2->C3 -> Withdraw
//             after 7 Blocks + Negative Consensus + Snapshot Round-Trip)
// ---------------------------------------------------------------------------

#[test]
fn full_custody_lifecycle_truc_boundaries_negative_consensus_and_snapshots() {
    let prop = PropertyId::try_from(1).unwrap();
    let mut book = PqsbChannelBook::new();

    let v1_priv = privkey_from_byte(41);
    let v2_priv = privkey_from_byte(42);
    let v3_priv = privkey_from_byte(43);
    let decoy_priv = privkey_from_byte(44);
    let v1_spk = make_canonical_bare_pqsb_script(&v1_priv, 56, 41);
    let v2_spk = make_canonical_bare_pqsb_script(&v2_priv, 56, 42);
    let v3_spk = make_canonical_bare_pqsb_script(&v3_priv, 56, 43);
    let decoy_spk = make_canonical_bare_pqsb_script(&decoy_priv, 56, 44);
    let v1_id = PqsbVaultId::from_bare_script(&v1_spk).unwrap();
    let v2_id = PqsbVaultId::from_bare_script(&v2_spk).unwrap();
    let v3_id = PqsbVaultId::from_bare_script(&v3_spk).unwrap();
    let v1_acc = AccountId::try_from(v1_id.as_str()).unwrap();
    let v2_acc = AccountId::try_from(v2_id.as_str()).unwrap();
    let v3_acc = AccountId::try_from(v3_id.as_str()).unwrap();

    // Party B commits via standard ECDSA (testing mixed custody channel columns!)
    let bob_priv = privkey_from_byte(45);
    let bob_pk = derive_compressed_pubkey(&bob_priv).unwrap();
    let bob_spk = build_p2wpkh_script_pubkey(&bob_pk);
    let bob_addr = match classify_raw_script(&bob_spk) {
        RawScriptClass::Participant(p) => p.to_account_string(AdmissionNetwork::Regtest),
        _ => panic!("bob p2wpkh"),
    };
    let bob_acc = AccountId::try_from(bob_addr.as_str()).unwrap();

    book.credit_available(v1_acc.clone(), prop, 100_000)
        .unwrap();
    book.credit_available(bob_acc.clone(), prop, 100_000)
        .unwrap();

    // Ephemeral 2-of-2 P2WSH keys for C_1, C_2, C_3
    let ka1 = EphemeralChannelKey::derive(&[0xa1; 32], "a", 1).unwrap();
    let kb1 = EphemeralChannelKey::derive(&[0xb1; 32], "b", 1).unwrap();
    let ka2 = EphemeralChannelKey::derive(&[0xa1; 32], "a", 2).unwrap();
    let kb2 = EphemeralChannelKey::derive(&[0xb1; 32], "b", 2).unwrap();
    let ka3 = EphemeralChannelKey::derive(&[0xa1; 32], "a", 3).unwrap();
    let kb3 = EphemeralChannelKey::derive(&[0xb1; 32], "b", 3).unwrap();
    let (ws1, c1_spk) = build_2of2_p2wsh_scripts(ka1.pubkey(), kb1.pubkey());
    let (ws2, c2_spk) = build_2of2_p2wsh_scripts(ka2.pubkey(), kb2.pubkey());
    let (_, c3_spk) = build_2of2_p2wsh_scripts(ka3.pubkey(), kb3.pubkey());

    let parent_v1 = ParentOutput {
        amount_satoshis: 200_000,
        script_pubkey: v1_spk.clone(),
    };

    // NEGATIVE: Bare PQSB Commit with TRUC nVersion=3 -> REJECTED!
    let mut bad_v3_commit = WalletRawTx {
        version: ROLLOVER_TRUC_TX_VERSION,
        inputs: vec![WalletTxIn {
            prev_txid_raw: [0x51; 32],
            prev_vout: 0,
            script_sig: vec![],
            sequence: SEQ_BIP68_DISABLE,
            witness: vec![],
        }],
        outputs: vec![
            WalletTxOut {
                value_sats: 100_000,
                script_pubkey: c1_spk.clone(),
            },
            WalletTxOut {
                value_sats: DEFAULT_PQSB_ANCHOR_SATS,
                script_pubkey: v2_spk.clone(),
            },
            WalletTxOut {
                value_sats: 0,
                script_pubkey: build_op_return_script(
                    encode_positional_commit(1, 100_000, false).as_bytes(),
                )
                .unwrap(),
            },
        ],
        locktime: 500_000_000,
    };
    bad_v3_commit.inputs[0].script_sig =
        sign_bare_pqsb_cosig_scriptsig(&bad_v3_commit, &v1_spk, &v1_priv);
    assert_eq!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            100,
            &bad_v3_commit.serialize(false),
            &parent_v1,
            None,
        ),
        Err(RolloverError::PqsbRequiresVersion2 { got: 3 })
    );

    // NEGATIVE: Bare PQSB Commit without BIP-68 disable bit 31 -> REJECTED!
    let mut bad_seq_commit = bad_v3_commit.clone();
    bad_seq_commit.version = PQSB_CUSTODY_TX_VERSION;
    bad_seq_commit.inputs[0].sequence = 5;
    bad_seq_commit.inputs[0].script_sig =
        sign_bare_pqsb_cosig_scriptsig(&bad_seq_commit, &v1_spk, &v1_priv);
    assert_eq!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            100,
            &bad_seq_commit.serialize(false),
            &parent_v1,
            None,
        ),
        Err(RolloverError::PqsbSequenceRelativeLockRisk { sequence: 5 })
    );

    // Valid V_1 Commit -> C_1 (binding V_2 at vout[1])
    let mut commit_tx = bad_v3_commit;
    commit_tx.version = PQSB_CUSTODY_TX_VERSION;
    commit_tx.inputs[0].sequence = SEQ_BIP68_DISABLE | 7;
    commit_tx.inputs[0].script_sig = sign_bare_pqsb_cosig_scriptsig(&commit_tx, &v1_spk, &v1_priv);
    let raw_commit_v1 = commit_tx.serialize(false);
    let c1_funding_op = ParentOutpoint {
        txid_raw: commit_tx.txid_raw(),
        vout: 0,
    };
    let (c1_acc, pqsb_side) = match book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            100,
            &raw_commit_v1,
            &parent_v1,
            None,
        )
        .unwrap()
    {
        AppliedPqsbTx::Commit {
            channel,
            side,
            withdraw_authority,
            ..
        } => {
            assert_eq!(withdraw_authority, v2_acc);
            (channel, side)
        }
        other => panic!("expected Commit, got {other:?}"),
    };

    // Bob commits 100,000 atoms to the other column of C_1
    let mut bob_commit = WalletRawTx {
        version: 2,
        inputs: vec![WalletTxIn {
            prev_txid_raw: [0x52; 32],
            prev_vout: 0,
            script_sig: vec![],
            sequence: 0xffff_fffd,
            witness: vec![],
        }],
        outputs: vec![
            WalletTxOut {
                value_sats: 10_000,
                script_pubkey: c1_spk.clone(),
            },
            WalletTxOut {
                value_sats: 0,
                script_pubkey: build_op_return_script(
                    encode_positional_commit(1, 100_000, false).as_bytes(),
                )
                .unwrap(),
            },
        ],
        locktime: 0,
    };
    sign_p2wpkh_input_bip143(&mut bob_commit, 0, &bob_priv, 20_000).unwrap();
    let parent_bob = ParentOutput {
        amount_satoshis: 20_000,
        script_pubkey: bob_spk,
    };
    book.apply_raw_bitcoin_tx(
        AdmissionNetwork::Regtest,
        100,
        &bob_commit.serialize(true),
        &parent_bob,
        None,
    )
    .unwrap();

    // NEGATIVE: Channel Rollover using nVersion = 2 (must be TRUC v3!) -> REJECTED!
    let delta1 = ChannelRolloverPayload {
        rollover_seq: 1,
        deltas: vec![RolloverDelta {
            property_id: 1,
            delta_a_atoms: 15_000,
            delta_b_atoms: -15_000,
            fee_sink_atoms: 0,
        }],
        pq_attestation_hook: None,
    };
    let (mut bad_v2_roll, _) = build_and_sign_truc_rollover_tx(
        c1_funding_op,
        100_000,
        Some(&raw_commit_v1),
        &ws1,
        ka1.privkey(),
        kb1.privkey(),
        &c2_spk,
        &delta1,
        DEFAULT_P2A_ANCHOR_SATS,
        1_000,
    )
    .unwrap();
    bad_v2_roll.version = 2;
    tradelayer_core::pqsb_wallet::sign_p2wsh_2of2_input_bip143(
        &mut bad_v2_roll,
        0,
        ka1.privkey(),
        kb1.privkey(),
        &ws1,
        100_000,
    )
    .unwrap();
    let parent_c1 = ParentOutput {
        amount_satoshis: 100_000,
        script_pubkey: c1_spk.clone(),
    };
    assert_eq!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            101,
            &bad_v2_roll.serialize(true),
            &parent_c1,
            Some(&raw_commit_v1),
        ),
        Err(RolloverError::RolloverRequiresTrucV3 { got: 2 })
    );

    // Valid TRUC v3 Rollover #1: C_1 -> C_2 (with DECOY bare PQSB output at vout[1]
    // to prove secp256k1 channel keys CANNOT hijack withdraw_authority!)
    let mut roll1_tx = WalletRawTx {
        version: ROLLOVER_TRUC_TX_VERSION,
        inputs: vec![WalletTxIn {
            prev_txid_raw: c1_funding_op.txid_raw,
            prev_vout: c1_funding_op.vout,
            script_sig: vec![],
            sequence: 0xffff_fffd,
            witness: vec![],
        }],
        outputs: vec![
            WalletTxOut {
                value_sats: 67_000,
                script_pubkey: c2_spk.clone(),
            },
            WalletTxOut {
                value_sats: DEFAULT_PQSB_ANCHOR_SATS,
                script_pubkey: decoy_spk, // DECOY PQSB at vout[1] MUST be ignored!
            },
            WalletTxOut {
                value_sats: 0,
                script_pubkey: build_op_return_script(
                    encode_channel_rollover(&delta1).unwrap().as_bytes(),
                )
                .unwrap(),
            },
            WalletTxOut {
                value_sats: DEFAULT_P2A_ANCHOR_SATS,
                script_pubkey: P2A_SCRIPT_PUBKEY.to_vec(),
            },
        ],
        locktime: 0,
    };
    tradelayer_core::pqsb_wallet::sign_p2wsh_2of2_input_bip143(
        &mut roll1_tx,
        0,
        ka1.privkey(),
        kb1.privkey(),
        &ws1,
        100_000,
    )
    .unwrap();
    let raw_roll1 = roll1_tx.serialize(true);
    let c2_acc = match book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            101,
            &raw_roll1,
            &parent_c1,
            Some(&raw_commit_v1),
        )
        .unwrap()
    {
        AppliedPqsbTx::ChannelRollover {
            from_channel,
            to_channel,
            rollover_seq,
            ..
        } => {
            assert_eq!(from_channel, c1_acc);
            assert_eq!(rollover_seq, 1);
            to_channel
        }
        other => panic!("expected ChannelRollover, got {other:?}"),
    };
    assert!(book.channel(&c1_acc).unwrap().retired);
    assert_eq!(
        book.channel(&c2_acc).unwrap().withdraw_authority(pqsb_side),
        Some(&v2_acc)
    );

    // Stale C_1 off-chain trade MUST be rejected!
    assert!(matches!(
        book.validate_channel_trade(&OffChainChannelTrade {
            channel: c1_acc.clone(),
            property_id: prop,
            delta_a_atoms: 100,
            trade_nonce: 1,
        }),
        Err(RolloverError::ChannelRetired(_))
    ));

    // Valid TRUC v3 Rollover #2: C_2 -> C_3 (with fee sink = 500 atoms)
    let delta2 = ChannelRolloverPayload {
        rollover_seq: 2,
        deltas: vec![RolloverDelta {
            property_id: 1,
            delta_a_atoms: 5_000,
            delta_b_atoms: -5_500,
            fee_sink_atoms: 500,
        }],
        pq_attestation_hook: None,
    };
    let c2_funding_op = ParentOutpoint {
        txid_raw: roll1_tx.txid_raw(),
        vout: 0,
    };
    let (roll2_tx, p2a_vout2) = build_and_sign_truc_rollover_tx(
        c2_funding_op,
        67_000,
        Some(&raw_roll1),
        &ws2,
        ka2.privkey(),
        kb2.privkey(),
        &c3_spk,
        &delta2,
        DEFAULT_P2A_ANCHOR_SATS,
        1_000,
    )
    .unwrap();
    assert_eq!(p2a_vout2, Some(2));
    let raw_roll2 = roll2_tx.serialize(true);
    let parent_c2 = ParentOutput {
        amount_satoshis: 67_000,
        script_pubkey: c2_spk,
    };
    let c3_acc = match book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            102,
            &raw_roll2,
            &parent_c2,
            Some(&raw_roll1),
        )
        .unwrap()
    {
        AppliedPqsbTx::ChannelRollover {
            to_channel,
            rollover_seq,
            ..
        } => {
            assert_eq!(rollover_seq, 2);
            to_channel
        }
        other => panic!("expected rollover 2, got {other:?}"),
    };
    assert!(book.channel(&c2_acc).unwrap().retired);
    assert_eq!(book.fee_sink_atoms(prop), 500);
    assert_eq!(
        book.channel(&c3_acc).unwrap().custody_mode,
        CustodyMode::PqsbLegacy
    );
    assert_eq!(
        book.channel(&c3_acc).unwrap().withdraw_authority(pqsb_side),
        Some(&v2_acc)
    );

    // Snapshot & state_hash round-trip test BEFORE Withdraw (and reorg rollback verification)
    let snap_before_wd = book.snapshot_bytes();
    let hash_before_wd = book.state_hash();
    let restored = PqsbChannelBook::from_snapshot_bytes(&snap_before_wd).unwrap();
    assert_eq!(restored, book);
    assert_eq!(restored.state_hash(), hash_before_wd);
    let mut bad_snap = snap_before_wd.clone();
    bad_snap[10] ^= 0x01;
    assert!(matches!(
        PqsbChannelBook::from_snapshot_bytes(&bad_snap),
        Err(RolloverError::SnapshotCorrupt("checksum mismatch"))
    ));

    // NEGATIVE: Ephemeral secp256k1 P2WSH channel C_3 key attempting Withdraw -> REJECTED!
    let c3_funding_op = ParentOutpoint {
        txid_raw: roll2_tx.txid_raw(),
        vout: 0,
    };
    let mut bad_c3_wd = WalletRawTx {
        version: 2,
        inputs: vec![WalletTxIn {
            prev_txid_raw: c3_funding_op.txid_raw,
            prev_vout: c3_funding_op.vout,
            script_sig: vec![],
            sequence: 0xffff_fffd,
            witness: vec![],
        }],
        outputs: vec![
            WalletTxOut {
                value_sats: 30_000,
                script_pubkey: v3_spk.clone(),
            },
            WalletTxOut {
                value_sats: 0,
                script_pubkey: build_op_return_script(
                    encode_positional_withdrawal(true, 1, 0, pqsb_side).as_bytes(),
                )
                .unwrap(),
            },
        ],
        locktime: 0,
    };
    let (ws3, _) = build_2of2_p2wsh_scripts(ka3.pubkey(), kb3.pubkey());
    tradelayer_core::pqsb_wallet::sign_p2wsh_2of2_input_bip143(
        &mut bad_c3_wd,
        0,
        ka3.privkey(),
        kb3.privkey(),
        &ws3,
        roll2_tx.outputs[0].value_sats,
    )
    .unwrap();
    let parent_c3 = ParentOutput {
        amount_satoshis: roll2_tx.outputs[0].value_sats,
        script_pubkey: c3_spk,
    };
    assert!(matches!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            103,
            &bad_c3_wd.serialize(true),
            &parent_c3,
            Some(&raw_roll2),
        ),
        Err(RolloverError::EphemeralKeyCannotWithdraw(_))
    ));

    // NEGATIVE: Withdraw from V_2 targeting V_3 == V_2 -> REJECTED!
    let parent_v2 = ParentOutput {
        amount_satoshis: DEFAULT_PQSB_ANCHOR_SATS,
        script_pubkey: v2_spk.clone(),
    };
    let mut bad_same_v2 = WalletRawTx {
        version: PQSB_CUSTODY_TX_VERSION,
        inputs: vec![WalletTxIn {
            prev_txid_raw: commit_tx.txid_raw(),
            prev_vout: 1,
            script_sig: vec![],
            sequence: SEQ_BIP68_DISABLE | 2,
            witness: vec![],
        }],
        outputs: vec![
            WalletTxOut {
                value_sats: 20_000,
                script_pubkey: v2_spk.clone(), // REUSE V_2 == V_3!
            },
            WalletTxOut {
                value_sats: 0,
                script_pubkey: build_op_return_script(
                    encode_positional_withdrawal(true, 1, 0, pqsb_side).as_bytes(),
                )
                .unwrap(),
            },
        ],
        locktime: 500_000_000,
    };
    bad_same_v2.inputs[0].script_sig =
        sign_bare_pqsb_cosig_scriptsig(&bad_same_v2, &v2_spk, &v2_priv);
    assert!(matches!(
        book.apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            103,
            &bad_same_v2.serialize(false),
            &parent_v2,
            None,
        ),
        Err(RolloverError::OtsVaultReuseInOutputs(_))
    ));

    // Valid Withdraw from V_2 -> V_3 at height 103
    let expected_exit_atoms = book
        .channel(&c3_acc)
        .unwrap()
        .balance_atoms(pqsb_side, prop);
    let mut good_wd = bad_same_v2;
    good_wd.outputs[0].script_pubkey = v3_spk;
    good_wd.inputs[0].script_sig = sign_bare_pqsb_cosig_scriptsig(&good_wd, &v2_spk, &v2_priv);
    let wd_res = book
        .apply_raw_bitcoin_tx(
            AdmissionNetwork::Regtest,
            103,
            &good_wd.serialize(false),
            &parent_v2,
            None,
        )
        .unwrap();
    match wd_res {
        AppliedPqsbTx::WithdrawQueued {
            authority,
            credit_target,
            unlock_height,
            ..
        } => {
            assert_eq!(authority, v2_acc);
            assert_eq!(credit_target, v3_acc);
            assert_eq!(unlock_height, 103 + DISPUTE_WINDOW_BLOCKS);
        }
        other => panic!("expected WithdrawQueued, got {other:?}"),
    }
    assert!(book.channel(&c3_acc).unwrap().pending_cold_exit);
    assert!(book.is_pqsb_vault_spent(v2_id.as_str()));

    // Before 7 blocks (height 109): V_3 MUST NOT be credited yet!
    assert!(book.settle_due_withdrawals(109).unwrap().is_empty());
    assert_eq!(book.available_atoms(&v3_acc, prop), 0);

    // At height 110 (103 + 7): V_3 receives exact post-rollover balance!
    let settled = book.settle_due_withdrawals(110).unwrap();
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].credit_target, v3_acc);
    assert_eq!(book.available_atoms(&v3_acc, prop), expected_exit_atoms);
    book.verify_conservation().unwrap();
}

// ---------------------------------------------------------------------------
// Test 8: Encrypted Vault V2, Espresso --encrypt Audit, OTS Lock, Relay Guard,
//         and Bilateral Channel Auto-Cycler + Uncooperative Peer Fallback
// ---------------------------------------------------------------------------

#[test]
fn encrypted_vault_ots_lock_relay_guard_and_auto_cycler_uncooperative_fallback() {
    // 8A. Espresso --encrypt audit
    assert!(matches!(
        audit_espresso_vault_bytes(b"{\"lock\":\"legacy-four\",\"scalars\":[]}"),
        EspressoVaultAudit::PlaintextUnencrypted { .. }
    ));
    assert!(matches!(
        audit_espresso_vault_bytes(
            b"{\"vault\":1,\"kdf\":{\"name\":\"scrypt\"},\"aead\":{\"name\":\"chacha20poly1305\"}}"
        ),
        EspressoVaultAudit::EspressoPr16V1 { .. }
    ));

    // 8B. Hardened AES-256-GCM vault seal/unseal + AAD binding tamper rejection
    let binding = VaultBinding {
        network: AdmissionNetwork::Regtest,
        vault_id: "pqsb1_deadbeef".into(),
        derivation_index: 3,
        kind: "pqsb-legacy-vault".into(),
    };
    let pass = b"strong-passphrase-1234";
    let sealed = seal_vault_v2(
        b"secret-pqsb-scalars",
        pass,
        &binding,
        [0x11; 16],
        [0x22; 12],
        50,
    )
    .unwrap();
    assert_eq!(
        audit_espresso_vault_bytes(&sealed),
        EspressoVaultAudit::HardenedV2
    );

    let (unsealed_b, plain) = unseal_vault_v2(
        &sealed,
        pass,
        Some(AdmissionNetwork::Regtest),
        Some("pqsb1_deadbeef"),
        10,
    )
    .unwrap();
    assert_eq!(unsealed_b, binding);
    assert_eq!(plain.as_slice(), b"secret-pqsb-scalars");

    // Plaintext file refused!
    assert!(matches!(
        unseal_vault_v2(b"{\"plaintext\":true}", pass, None, None, 10),
        Err(WalletError::PlaintextVaultRefused)
    ));
    // Wrong network binding refused!
    assert!(matches!(
        unseal_vault_v2(&sealed, pass, Some(AdmissionNetwork::Mainnet), None, 10),
        Err(WalletError::VaultBindingMismatch("network mismatch"))
    ));
    // Wrong passphrase fails AEAD tag!
    assert!(unseal_vault_v2(&sealed, b"wrong-passphrase-9999", None, None, 10).is_err());

    // 8C. HD PQSB Vault Queue + External Atomic OTS Lock + Auto-Cycler + Uncooperative Exit
    let tmp_dir = std::env::temp_dir().join(format!(
        "tl-pqsb-unit-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut queue = PqsbHdVaultQueue::new(
        tmp_dir.clone(),
        AdmissionNetwork::Regtest,
        124,
        None,
        50,
        MockEspressoDriver { d_len: 56 },
    )
    .unwrap();
    queue.initialize_seed([0x77; 32], pass).unwrap();
    let reserve = queue.ensure_pre_derived_reserve(pass, 4).unwrap();
    assert_eq!(reserve.len(), 4);
    let v1_alloc = queue.next_fresh_vault(pass, &[]).unwrap();
    let v2: DerivedPqsbVault = queue.next_fresh_vault(pass, &[]).unwrap();
    assert_ne!(
        v1_alloc.vault_id, v2.vault_id,
        "next_fresh_vault must never hand out the same OTS vault twice before spending"
    );
    assert!(queue.is_vault_allocated(&v1_alloc.vault_id.digest()));
    assert!(queue.is_vault_allocated(&v2.vault_id.digest()));

    // Refuse public-mempool relay in SafeDirectMinerSubmitter
    assert!(matches!(
        SafeDirectMinerSubmitter::new(AdmissionNetwork::Regtest, MockRelay::public_mempool()),
        Err(RelayError::PublicMempoolForbidden)
    ));
    let mut direct_relay =
        SafeDirectMinerSubmitter::new(AdmissionNetwork::Regtest, MockRelay::private()).unwrap();
    let pub_relay = MockRelay::public_mempool();

    // Open initial channel C_1 in BilateralChannelAutoCycler
    let ka1 = EphemeralChannelKey::derive(&[0xaa; 32], "party_a", 1).unwrap();
    let kb1 = EphemeralChannelKey::derive(&[0xbb; 32], "party_b", 1).unwrap();
    let mut bal_a = BTreeMap::new();
    let mut bal_b = BTreeMap::new();
    bal_a.insert(1, 50_000);
    bal_b.insert(1, 50_000);

    let mut cycler = BilateralChannelAutoCycler::open_initial_channel(
        AdmissionNetwork::Regtest,
        AutoCyclerPolicy {
            max_fills_before_rollover: 1,
            ttl_blocks: 5,
            private_relay_rollovers: true,
            p2a_sats: DEFAULT_P2A_ANCHOR_SATS,
            rollover_fee_sats: 1_000,
        },
        [0xaa; 32],
        [0xbb; 32],
        ka1,
        kb1,
        ParentOutpoint {
            txid_raw: [0x88; 32],
            vout: 0,
        },
        100_000,
        None,
        200,
        v2.vault_id.clone(),
        None,
        bal_a,
        bal_b,
    );

    // Pre-solving Withdraw while Active MUST be refused!
    let chg_spk =
        build_p2wpkh_script_pubkey(&derive_compressed_pubkey(&privkey_from_byte(90)).unwrap());
    let pre_solve_attempt = cycler.execute_pqsb_withdraw_exit(
        &mut queue,
        &mut direct_relay,
        &v2,
        ParentOutpoint {
            txid_raw: [0x99; 32],
            vout: 1,
        },
        DEFAULT_PQSB_ANCHOR_SATS,
        None,
        20_000,
        Some(chg_spk.clone()),
        5_000,
        ChannelSide::A,
        true,
        1,
        0,
        pass,
        201,
        false, // freeze_now = false while Active!
    );
    assert!(matches!(
        pre_solve_attempt,
        Err(CyclerError::PreSolveForbiddenWhileRolling)
    ));

    // Trade fill triggers post-trade bilateral TRUC v3 + tail P2A rollover C_1 -> C_2
    cycler.record_settled_trade(1, 10_000, 0).unwrap();
    let trig1 = cycler.needs_rollover(201).unwrap();
    assert_eq!(trig1, RolloverTrigger::TradeSettlement { fills: 1 });
    let r1 = cycler
        .execute_bilateral_rollover(201, trig1, &direct_relay, Some(&pub_relay))
        .unwrap();
    assert_eq!(r1.rollover_seq, 1);
    assert!(r1.used_private_relay);
    assert_eq!(r1.rollover_tx.version, ROLLOVER_TRUC_TX_VERSION);
    assert_eq!(r1.p2a_vout, Some(2));
    assert_eq!(cycler.retired_epochs(), &[1]);
    assert_eq!(cycler.balance_a(1), 60_000);
    assert_eq!(cycler.balance_b(1), 40_000);

    // Test TRUC v3 P2A CPFP child builds cleanly on rollover #1
    let p2a_child = build_and_sign_truc_p2a_cpfp_child(
        ParentOutpoint {
            txid_raw: r1.rollover_tx.txid_raw(),
            vout: 2,
        },
        DEFAULT_P2A_ANCHOR_SATS,
        &ExtraFeeInput {
            outpoint: ParentOutpoint {
                txid_raw: [0x71; 32],
                vout: 0,
            },
            amount_sats: 20_000,
            privkey32: privkey_from_byte(91),
        },
        chg_spk.clone(),
        2_000,
    )
    .unwrap();
    direct_relay
        .submit_truc_rollover_package(
            &r1.rollover_tx.serialize(true),
            Some(&p2a_child.serialize(true)),
        )
        .unwrap();

    // TTL expiry triggers C_2 -> C_3 rollover automatically at height 206 (201 + 5)
    let trig2 = cycler.needs_rollover(206).unwrap();
    assert_eq!(trig2, RolloverTrigger::TtlExpiry { age_blocks: 5 });
    let r2 = cycler
        .execute_bilateral_rollover(206, trig2, &direct_relay, Some(&pub_relay))
        .unwrap();
    assert_eq!(r2.rollover_seq, 2);
    assert_eq!(cycler.retired_epochs(), &[1, 2]);

    // Uncooperative peer fallback: freeze C_3 fills, invoke PQSB-Legacy ONCE on V_2 -> V_3!
    let v2_op = ParentOutpoint {
        txid_raw: [0x99; 32],
        vout: 1,
    };
    let exit = cycler
        .execute_pqsb_withdraw_exit(
            &mut queue,
            &mut direct_relay,
            &v2,
            v2_op,
            60_000,
            None,
            DEFAULT_PQSB_ANCHOR_SATS,
            Some(chg_spk.clone()),
            10_000,
            ChannelSide::A,
            true,
            1,
            0,
            pass,
            207,
            true,
        )
        .unwrap();
    assert_eq!(cycler.status(), ChannelLifecycleStatus::FrozenForExit);
    assert_eq!(exit.withdraw_tx.version, PQSB_CUSTODY_TX_VERSION);
    assert_ne!(exit.destination_v3, exit.authority_v2);
    assert_eq!(
        exit.unlock_height_after_confirm,
        207 + DISPUTE_WINDOW_BLOCKS
    );
    assert_eq!(exit.change_vout, Some(1));
    assert!(matches!(
        cycler.record_settled_trade(1, 100, 0),
        Err(CyclerError::ChannelNotActive(
            ChannelLifecycleStatus::FrozenForExit
        ))
    ));

    // Verify idempotent retry with nVersion=2 P2WPKH CPFP child succeeds,
    // while mutated RBF parent spend is HARD-REFUSED and QUARANTINED!
    let chg_priv = privkey_from_byte(90);
    let cpfp_child = build_and_sign_p2wpkh_cpfp_child(
        ParentOutpoint {
            txid_raw: exit.withdraw_tx.txid_raw(),
            vout: 1,
        },
        exit.withdraw_tx.outputs[1].value_sats,
        &chg_priv,
        chg_spk.clone(),
        3_000,
    )
    .unwrap();
    let retry_rcpt = direct_relay
        .submit_pqsb_spend_package(
            &v2.script_pubkey,
            &exit.withdraw_tx.serialize(true),
            Some(&cpfp_child.serialize(true)),
        )
        .unwrap();
    assert_eq!(retry_rcpt.attempt_number, 2);

    // OTS anti-double-spend lock refuses ANY second witness generation on V_2
    // even after reopening the external lock from disk!
    let reopened_lock = OtsSpendLock::open(tmp_dir.join("ots_spend_lock.ledger")).unwrap();
    assert!(reopened_lock.is_vault_consumed(&v2.vault_id.digest()));
    let second_solve = queue.sign_single_use_pqsb_tx(
        &v2,
        build_pqsb_withdraw_skeleton(
            &PqsbWithdrawBuildSpec {
                v2_outpoint: v2_op,
                v2_sats: 60_000,
                extra_fee_input: None,
                v3_script_pubkey: reserve[2].script_pubkey.clone(),
                v3_sats: 31_000,
                change_p2wpkh_script: Some(chg_spk),
                fee_sats: 12_000,
                withdraw_all: true,
                property_id: 1,
                amount_atoms: 0,
                column: ChannelSide::A,
            },
            &v2.script_pubkey,
        )
        .unwrap()
        .0,
        None,
        pass,
        "illegal_second_solve",
    );
    assert!(matches!(second_solve, Err(WalletError::OtsViolation(_))));

    // Mutated RBF parent submitted directly to relay is QUARANTINED!
    let mut mutated_parent = exit.withdraw_tx.clone();
    mutated_parent.locktime += 1;
    let raw_mut = {
        let mut s = fs_read_privkey_from_vault(&v2.vault_file, pass, v2.vault_id.as_str());
        mutated_parent.inputs[0].script_sig =
            sign_bare_pqsb_cosig_scriptsig(&mutated_parent, &v2.script_pubkey, &s);
        s.fill(0);
        mutated_parent.serialize(false)
    };
    assert!(matches!(
        direct_relay.submit_pqsb_spend_package(&v2.script_pubkey, &raw_mut, None),
        Err(RelayError::OtsMutatedSpendRefused { .. })
    ));
    assert!(matches!(
        direct_relay.journal_entry(v2.vault_id.digest(), v2_op),
        Some(SubmissionJournalEntry::Quarantined { .. })
    ));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

fn fs_read_privkey_from_vault(path: &PathBuf, pass: &[u8], vid: &str) -> [u8; 32] {
    let raw = std::fs::read(path).unwrap();
    let (_, plain) =
        unseal_vault_v2(&raw, pass, Some(AdmissionNetwork::Regtest), Some(vid), 10).unwrap();
    plain.as_slice()[..32].try_into().unwrap()
}
