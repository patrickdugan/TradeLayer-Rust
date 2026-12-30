//! Comprehensive tests for Mythos Work Order W4, W5, W6, W7 and native zero-crate Rust
//! `NEARHEAD01`, `NEARPAY01`, `TLSTATE01`, and `TLEXIT01`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use tradelayer_core::chain::{BlockHeader, BlockId, Tip};
use tradelayer_core::client::RpcValue;
use tradelayer_core::consensus_source::{
    SourceBlockMode, SourceConsensusConfig, SourceConsensusPolicy, SourceDisposition,
    SourceTransaction, UnverifiedSourceBlock,
};
use tradelayer_core::economic::{EconomicConfig, EconomicState, SettlementPolicy};
use tradelayer_core::economic_chain::{EconomicChain, EconomicChainConfig};
use tradelayer_core::joint::JointProtocolState;
use tradelayer_core::ledger::{AccountId, Ledger, Operation, PropertyId, PropertyKind, TxId};
use tradelayer_core::network_profile::TradeLayerMainnet;
use tradelayer_core::registry::{Registry, RegistryAction, RegistryTx};
use tradelayer_core::tally::FeeRoute;
use tradelayer_core::validity_source::SourceValue;
use tradelayer_core::zk_bridge_domain::{
    derive_candidate_id, derive_deposit_id, derive_domain_id, named_account_hash, tagged_sha256,
    BridgeDomainError, BridgeDomainPolicy, BridgeDomainState, HaircutDecision, MigrationCert,
};
use tradelayer_core::zk_bridge_near::{
    compute_block_tx_merkle_root, compute_deposit_leaf, compute_deposit_root, compute_exit_leaf,
    compute_exit_root, compute_next_bp_hash, deposit_list_acc_empty, derive_exit_id,
    digest_to_be_u128_limbs, ed25519_public_key_from_seed, ed25519_sign, ed25519_verify,
    encode_approval_endorsement_msg, fold_near_merkle_path, near_combine_hash, script_hash_account,
    verify_nearpay01_deposit, verify_tlexit01_proof, MerkleDirection, MerkleStep, NearApproval,
    NearBlockHeaderInnerLite, NearBridgeError, NearDataReceipt, NearExecutionOutcome,
    NearLightClient, NearLightClientBlock, NearOutcomeBlockHeader, NearOutcomeProof,
    NearOutcomeStatus, NearPay01DepositProof, NearPublicKey, NearReceiveAction, NearResolveAction,
    NearTransferAction, NearValidatorStake, NovaV2PublicInputs, TlBridgeBlock, TlBridgeStateEngine,
    TlBridgeTx, TlStatementV2, NOVA_V2_Z0_PIN_INDICES, TLBRDG02_LEN, TLSTMT02_LEN,
};
use tradelayer_core::zk_nova::RegisteredNovaKey;
use tradelayer_core::zk_verify::{
    assert_recorded_verdict_allowed, assert_recorded_verdict_policy, binding_element,
    program_id_of, public_inputs_hash, zk_row_payload, MockZkVerifier, RecordedZkVerifier,
    ZkActivatePayload, ZkBindingContext, ZkBlockBudget, ZkEffect, ZkFeePolicy, ZkNodeFrame,
    ZkNovaAdapter, ZkOutcome, ZkProgramExt, ZkRegisterPayload, ZkReject, ZkRejectReason, ZkSystem,
    ZkVerifier, ZkVerifyPayload, MOCK_PROOF_MAGIC, ZK_REASON_VERIFIED,
};

// ============================================================================
// Shared test helpers
// ============================================================================

fn hex_decode(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex"))
        .collect()
}

fn hex_32(s: &str) -> [u8; 32] {
    hex_decode(s).try_into().expect("32 bytes")
}

fn hex_64(s: &str) -> [u8; 64] {
    hex_decode(s).try_into().expect("64 bytes")
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn h(n: u8) -> [u8; 32] {
    [n; 32]
}

fn seed_for(label: &str) -> [u8; 32] {
    tagged_sha256("TEST/ED25519-SEED/V1", &[label.as_bytes()])
}

fn validator_stake(label: &str, stake: u128, v2: bool) -> (NearValidatorStake, [u8; 32]) {
    let seed = seed_for(label);
    let pk = ed25519_public_key_from_seed(&seed);
    let account_id = format!("{label}.near");
    let vs = if v2 {
        NearValidatorStake::V2 {
            account_id,
            public_key: NearPublicKey::Ed25519(pk),
            stake,
        }
    } else {
        NearValidatorStake::V1 {
            account_id,
            public_key: NearPublicKey::Ed25519(pk),
            stake,
        }
    };
    (vs, seed)
}

#[allow(clippy::too_many_arguments)]
fn make_signed_lc_block(
    height: u64,
    prev_block_hash: [u8; 32],
    epoch_id: [u8; 32],
    next_epoch_id: [u8; 32],
    outcome_root: [u8; 32],
    block_merkle_root: [u8; 32],
    next_bp_hash: [u8; 32],
    next_bps: Option<Vec<NearValidatorStake>>,
    current_epoch_bps_reveal: Option<Vec<NearValidatorStake>>,
    signer_pairs: &[(usize, [u8; 32])],
    salt: u8,
) -> NearLightClientBlock {
    let inner_lite = NearBlockHeaderInnerLite {
        height,
        epoch_id,
        next_epoch_id,
        prev_state_root: tagged_sha256("TEST/STATE/V1", &[&height.to_le_bytes(), &[salt]]),
        outcome_root,
        timestamp: 1_700_000_000_000_000_000 + height * 1_000_000_000,
        next_bp_hash,
        block_merkle_root,
    };
    let inner_rest_hash = tagged_sha256("TEST/REST/V1", &[&height.to_le_bytes(), &[salt]]);
    let next_block_inner_hash =
        tagged_sha256("TEST/NEXT-INNER/V1", &[&height.to_le_bytes(), &[salt]]);
    let approval_target_height = height + 2;
    let mut block = NearLightClientBlock {
        prev_block_hash,
        next_block_inner_hash,
        inner_lite,
        inner_rest_hash,
        next_bps,
        current_epoch_bps_reveal,
        approval_target_height,
        approvals: Vec::new(),
    };
    let bh = block.compute_block_hash();
    let nbh = block.compute_next_block_hash(&bh);
    let msg = encode_approval_endorsement_msg(&nbh, approval_target_height);
    for &(idx, seed) in signer_pairs {
        block.approvals.push(NearApproval {
            producer_index: idx,
            signature: ed25519_sign(&seed, &msg),
        });
    }
    block
}

fn nep141_log(from: &str, to: &str, amount: u64, memo: Option<&str>) -> String {
    match memo {
        None => format!(
            "EVENT_JSON:{{\"standard\":\"nep141\",\"version\":\"1.0.0\",\"event\":\"ft_transfer\",\"data\":[{{\"old_owner_id\":\"{from}\",\"new_owner_id\":\"{to}\",\"amount\":\"{amount}\"}}]}}"
        ),
        Some(m) => format!(
            "EVENT_JSON:{{\"standard\":\"nep141\",\"version\":\"1.0.0\",\"event\":\"ft_transfer\",\"data\":[{{\"old_owner_id\":\"{from}\",\"new_owner_id\":\"{to}\",\"amount\":\"{amount}\",\"memo\":\"{m}\"}}]}}"
        ),
    }
}

/// Builds a 4-leaf NEAR outcome shard tree `[noise, transfer, receiver, resolver]` and returns
/// the block's `outcome_root` plus the 3 individual `NearOutcomeProof` structures (unbound to
/// `header` until the block header is created and finalized in `NearLightClient`).
struct DepositBundleParts {
    outcome_root: [u8; 32],
    transfer_outcome: NearExecutionOutcome,
    transfer_path: Vec<MerkleStep>,
    receiver_outcome: NearExecutionOutcome,
    receiver_path: Vec<MerkleStep>,
    resolver_outcome: NearExecutionOutcome,
    resolver_path: Vec<MerkleStep>,
    shard_path: Vec<MerkleStep>,
    transfer_action: NearTransferAction,
    receive_action: NearReceiveAction,
    resolve_action: NearResolveAction,
    data_receipt: NearDataReceipt,
}

#[allow(clippy::too_many_arguments)]
fn build_deposit_outcomes(
    domain_id: &[u8; 32],
    token: &str,
    vault: &str,
    sender: &str,
    recipient_script_hash: [u8; 32],
    sequence: u64,
    requested: u64,
    unused: u64,
) -> DepositBundleParts {
    let used = requested - unused;
    let tid = tagged_sha256("TEST/TID", &[&sequence.to_le_bytes()]);
    let vid = tagged_sha256("TEST/VID", &[&sequence.to_le_bytes()]);
    let rid = tagged_sha256("TEST/RID", &[&sequence.to_le_bytes()]);
    let drid = tagged_sha256("TEST/DRID", &[&sequence.to_le_bytes()]);
    let data_id = tagged_sha256("TEST/DATAID", &[&sequence.to_le_bytes()]);
    let noise_id = tagged_sha256("TEST/NOISE", &[&sequence.to_le_bytes()]);

    let v_val = format!("\"{unused}\"").into_bytes();
    let r_val = format!("\"{used}\"").into_bytes();

    let noise = NearExecutionOutcome {
        id: noise_id,
        executor: "other.testnet".to_owned(),
        children: vec![],
        gas_burnt: 1_000,
        tokens_burnt: 1_000,
        status: NearOutcomeStatus::SuccessValue(b"\"0\"".to_vec()),
        logs: vec![],
    };
    let transfer_outcome = NearExecutionOutcome {
        id: tid,
        executor: token.to_owned(),
        children: vec![vid, rid],
        gas_burnt: 10_000,
        tokens_burnt: 10_000,
        status: NearOutcomeStatus::SuccessReceiptId(rid),
        logs: vec![nep141_log(sender, vault, requested, None)],
    };
    let receiver_outcome = NearExecutionOutcome {
        id: vid,
        executor: vault.to_owned(),
        children: vec![],
        gas_burnt: 20_000,
        tokens_burnt: 20_000,
        status: NearOutcomeStatus::SuccessValue(v_val.clone()),
        logs: vec![format!(
            "ZTB_DEPOSIT_V1:{}:{}:{}:{}:{}:{}",
            hex_lower(domain_id),
            sequence,
            sender,
            hex_lower(&recipient_script_hash),
            requested,
            unused
        )],
    };
    let resolver_outcome = NearExecutionOutcome {
        id: rid,
        executor: token.to_owned(),
        children: vec![],
        gas_burnt: 15_000,
        tokens_burnt: 15_000,
        status: NearOutcomeStatus::SuccessValue(r_val),
        logs: if unused == 0 {
            vec![]
        } else {
            vec![nep141_log(vault, sender, unused, Some("refund"))]
        },
    };

    // 4-leaf balanced tree: [l0=noise, l1=transfer, l2=receiver, l3=resolver]
    let l0 = noise.outcome_hash().expect("l0");
    let l1 = transfer_outcome.outcome_hash().expect("l1");
    let l2 = receiver_outcome.outcome_hash().expect("l2");
    let l3 = resolver_outcome.outcome_hash().expect("l3");
    let n01 = near_combine_hash(&l0, &l1);
    let n23 = near_combine_hash(&l2, &l3);
    let shard_root = near_combine_hash(&n01, &n23);

    let transfer_path = vec![
        MerkleStep {
            direction: MerkleDirection::Left,
            sibling: l0,
        },
        MerkleStep {
            direction: MerkleDirection::Right,
            sibling: n23,
        },
    ];
    let receiver_path = vec![
        MerkleStep {
            direction: MerkleDirection::Right,
            sibling: l3,
        },
        MerkleStep {
            direction: MerkleDirection::Left,
            sibling: n01,
        },
    ];
    let resolver_path = vec![
        MerkleStep {
            direction: MerkleDirection::Left,
            sibling: l2,
        },
        MerkleStep {
            direction: MerkleDirection::Left,
            sibling: n01,
        },
    ];

    // Single-shard sibling hash to test non-empty shard_path too.
    let other_shard_hash = tagged_sha256("TEST/OTHER-SHARD", &[&sequence.to_le_bytes()]);
    let shard_path = vec![MerkleStep {
        direction: MerkleDirection::Right,
        sibling: other_shard_hash,
    }];
    let shard_hashed = tradelayer_core::zk_bridge_near::sha512(&[]); // unused, keep sha256 below
    let _ = shard_hashed;
    let outcome_root = fold_near_merkle_path(
        {
            // Match prove_near_outcome: sha256(&shard_root)
            // Compute via single-item tagged helper? No, raw sha256(&shard_root) via NearOutcomeProof check:
            // Let's use the exact formula from prove_near_outcome via a 1-step verify helper!
            // Actually we can compute raw sha256 using near_combine_hash? No, near_combine_hash is 64 bytes.
            // Wait: we can expose or compute sha256 via `NearBlockHeaderInnerLite`? Even simpler:
            // in tests we can fold with a tiny local SHA-256 or use `shard_root`!
            raw_sha256(&shard_root)
        },
        &shard_path,
    )
    .expect("outcome_root");

    DepositBundleParts {
        outcome_root,
        transfer_outcome,
        transfer_path,
        receiver_outcome,
        receiver_path,
        resolver_outcome,
        resolver_path,
        shard_path,
        transfer_action: NearTransferAction {
            id: tid,
            method: "ft_transfer_call".to_owned(),
            predecessor: sender.to_owned(),
            receiver: token.to_owned(),
            sender: sender.to_owned(),
            vault: vault.to_owned(),
            amount: requested,
            recipient_script_hash,
        },
        receive_action: NearReceiveAction {
            id: vid,
            method: "ft_on_transfer".to_owned(),
            predecessor: token.to_owned(),
            receiver: vault.to_owned(),
            sender: sender.to_owned(),
            amount: requested,
            recipient_script_hash,
            sequence,
            output_data_id: data_id,
            output_data_receiver: token.to_owned(),
        },
        resolve_action: NearResolveAction {
            id: rid,
            method: "ft_resolve_transfer".to_owned(),
            predecessor: token.to_owned(),
            receiver: token.to_owned(),
            sender: sender.to_owned(),
            vault: vault.to_owned(),
            amount: requested,
            recipient_script_hash,
            input_data_id: data_id,
        },
        data_receipt: NearDataReceipt {
            id: drid,
            predecessor: vault.to_owned(),
            receiver: token.to_owned(),
            data_id,
            data: v_val,
        },
    }
}

/// Stand-alone SHA-256 helper for building test Merkle proofs independently of crate internals.
fn raw_sha256(input: &[u8]) -> [u8; 32] {
    const H0: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut state = H0;
    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64) * 8;
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for blk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, c) in blk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes(c.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, val) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(val);
        }
    }
    let mut out = [0u8; 32];
    for (c, w) in out.chunks_exact_mut(4).zip(state) {
        c.copy_from_slice(&w.to_be_bytes());
    }
    out
}

fn finish_deposit_proof(
    parts: DepositBundleParts,
    outcome_block: &NearLightClientBlock,
    authenticated_head_hash: [u8; 32],
    block_path: Vec<MerkleStep>,
) -> NearPay01DepositProof {
    let header = NearOutcomeBlockHeader {
        prev_block_hash: outcome_block.prev_block_hash,
        inner_lite: outcome_block.inner_lite,
        inner_rest_hash: outcome_block.inner_rest_hash,
    };
    let block_hash = header.compute_block_hash();
    NearPay01DepositProof {
        authenticated_head_hash,
        transfer: NearOutcomeProof {
            outcome: parts.transfer_outcome,
            outcome_path: parts.transfer_path,
            shard_path: parts.shard_path.clone(),
            header,
            block_hash,
            block_path: block_path.clone(),
        },
        receiver: NearOutcomeProof {
            outcome: parts.receiver_outcome,
            outcome_path: parts.receiver_path,
            shard_path: parts.shard_path.clone(),
            header,
            block_hash,
            block_path: block_path.clone(),
        },
        resolver: NearOutcomeProof {
            outcome: parts.resolver_outcome,
            outcome_path: parts.resolver_path,
            shard_path: parts.shard_path,
            header,
            block_hash,
            block_path,
        },
        transfer_action: parts.transfer_action,
        receive_action: parts.receive_action,
        resolve_action: parts.resolve_action,
        data_receipt: parts.data_receipt,
    }
}

fn sample_policy(window_cap: u64, window_blocks: u64) -> BridgeDomainPolicy {
    let signers = BTreeSet::from([h(0xa1), h(0xa2), h(0xa3)]);
    BridgeDomainPolicy::with_explicit_policy_digest(
        h(1),
        h(2),
        h(3),
        h(4),
        "usdc.testnet",
        "bridge.testnet",
        77,
        h(5),
        h(0x61),
        h(0x62),
        h(0x63),
        10,
        2,
        signers,
        window_cap,
        window_blocks,
    )
    .expect("valid policy")
}

// ============================================================================
// 1. RFC 8032 Ed25519 Known-Answer Vectors & Adversarial Rejection
// ============================================================================

#[test]
fn rfc8032_ed25519_vectors_and_tampering_rejections() {
    let vectors: &[(&str, &str, &str, &str)] = &[
        // RFC 8032 Section 7.1 TEST 1 (empty message)
        (
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
             5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        ),
        // RFC 8032 Section 7.1 TEST 2 (1-byte message 0x72)
        (
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
             085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        ),
        // RFC 8032 Section 7.1 TEST 3 (2-byte message 0xaf82)
        (
            "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
            "af82",
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac\
             18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        ),
    ];

    for (seed_hex, pk_hex, msg_hex, sig_hex) in vectors {
        let seed = hex_32(seed_hex);
        let expected_pk = hex_32(pk_hex);
        let msg = hex_decode(msg_hex);
        let expected_sig = hex_64(sig_hex);

        assert_eq!(ed25519_public_key_from_seed(&seed), expected_pk);
        let signed = ed25519_sign(&seed, &msg);
        assert_eq!(signed, expected_sig);
        assert!(ed25519_verify(&expected_pk, &msg, &expected_sig));

        // Flip message bit -> rejected.
        let mut bad_msg = msg.clone();
        bad_msg.push(0x01);
        assert!(!ed25519_verify(&expected_pk, &bad_msg, &expected_sig));

        // Flip signature R byte -> rejected.
        let mut bad_r = expected_sig;
        bad_r[0] ^= 1;
        assert!(!ed25519_verify(&expected_pk, &msg, &bad_r));

        // Flip signature S byte -> rejected.
        let mut bad_s = expected_sig;
        bad_s[32] ^= 1;
        assert!(!ed25519_verify(&expected_pk, &msg, &bad_s));

        // Non-canonical S >= L (set top bit of S) -> rejected.
        let mut non_canon_s = expected_sig;
        non_canon_s[63] |= 0x80;
        assert!(!ed25519_verify(&expected_pk, &msg, &non_canon_s));

        // Non-canonical public key y >= 2^255 - 19 -> rejected.
        let mut non_canon_pk = [0xffu8; 32];
        non_canon_pk[0] = 0xed;
        non_canon_pk[31] = 0x7f;
        assert!(!ed25519_verify(&non_canon_pk, &msg, &expected_sig));
    }
}

// ============================================================================
// 2. NEARHEAD01: Multi-epoch Ed25519 hand-off & adversarial light-client arms
// ============================================================================

#[test]
fn nearhead01_multi_epoch_handoff_and_adversarial_arms() {
    let (v0, s0) = validator_stake("val0", 25, true);
    let (v1, s1) = validator_stake("val1", 25, true);
    let (v2, s2) = validator_stake("val2", 25, true);
    let (v3, s3) = validator_stake("val3", 25, true);
    let (v4, s4) = validator_stake("val4", 25, true);
    let (v5, s5) = validator_stake("val5", 25, true);

    let epoch0_bps = vec![v0, v1, v2.clone(), v3.clone()];
    let epoch1_bps = vec![v2, v3, v4.clone(), v5.clone()];
    let epoch2_bps = vec![
        validator_stake("val4", 40, false).0,
        validator_stake("val5", 40, false).0,
        validator_stake("val6", 20, false).0,
    ];
    let s6 = seed_for("val6");

    let e0 = tagged_sha256("NEAR/EPOCH", &[b"0"]);
    let e1 = tagged_sha256("NEAR/EPOCH", &[b"1"]);
    let e2 = tagged_sha256("NEAR/EPOCH", &[b"2"]);
    let e3 = tagged_sha256("NEAR/EPOCH", &[b"3"]);

    let bp1_hash = compute_next_bp_hash(&epoch1_bps);
    let bp2_hash = compute_next_bp_hash(&epoch2_bps);
    let bp3_hash = tagged_sha256("NEAR/BP3", &[]);

    let genesis_hash = h(0x10);
    let mut lc = NearLightClient::new(
        genesis_hash,
        e0,
        e1,
        10,
        h(0x11),
        h(0x12),
        epoch0_bps.clone(),
        bp1_hash,
    )
    .expect("init lc");

    // A2: forged admin/relayer/RPC keys outside producer set -> rejected.
    let admin_seed = seed_for("compromised-admin");
    let relayer_seed = seed_for("compromised-relayer");
    let rpc_seed = seed_for("compromised-rpc");
    let a2_block = make_signed_lc_block(
        11,
        genesis_hash,
        e0,
        e1,
        h(0x20),
        h(0x21),
        bp1_hash,
        None,
        None,
        &[(0, admin_seed), (1, relayer_seed), (2, rpc_seed)],
        1,
    );
    assert_eq!(
        lc.verify_and_apply_header(&a2_block),
        Err(NearBridgeError::InvalidApprovalSignature)
    );

    // A3: sub-2/3 stake (2 of 4 = 50% stake) -> rejected.
    let a3_block = make_signed_lc_block(
        11,
        genesis_hash,
        e0,
        e1,
        h(0x20),
        h(0x21),
        bp1_hash,
        None,
        None,
        &[(0, s0), (1, s1)],
        2,
    );
    assert_eq!(
        lc.verify_and_apply_header(&a3_block),
        Err(NearBridgeError::InsufficientFinalityStake {
            signed: 50,
            total: 100
        })
    );

    // A3b: duplicated producer approvals cannot inflate stake -> rejected.
    let a3b_block = make_signed_lc_block(
        11,
        genesis_hash,
        e0,
        e1,
        h(0x20),
        h(0x21),
        bp1_hash,
        None,
        None,
        &[(0, s0), (0, s0), (1, s1)],
        2,
    );
    assert_eq!(
        lc.verify_and_apply_header(&a3b_block),
        Err(NearBridgeError::DuplicateApproval)
    );

    // Honest epoch-0 block revealing epoch-1 producer set (75% stake > 2/3).
    let b11 = make_signed_lc_block(
        11,
        genesis_hash,
        e0,
        e1,
        h(0x22),
        h(0x23),
        bp1_hash,
        Some(epoch1_bps.clone()),
        None,
        &[(0, s0), (1, s1), (2, s2)],
        3,
    );
    let h11 = lc.verify_and_apply_header(&b11).expect("accept b11");
    assert_eq!(h11.height, 11);
    assert_eq!(lc.head_height(), 11);

    // R3: retired epoch-0 producers (s0, s1) cannot sign an epoch-1 block!
    let r3_block = make_signed_lc_block(
        12,
        h11.block_hash,
        e1,
        e2,
        h(0x24),
        h(0x25),
        bp2_hash,
        Some(epoch2_bps.clone()),
        None,
        &[(0, s0), (1, s1), (2, s2)],
        4,
    );
    assert_eq!(
        lc.verify_and_apply_header(&r3_block),
        Err(NearBridgeError::InvalidApprovalSignature)
    );

    // Honest epoch 0 -> epoch 1 hand-off signed by epoch-1 producers (v2, v3, v4 = 75%).
    let b12 = make_signed_lc_block(
        12,
        h11.block_hash,
        e1,
        e2,
        h(0x26),
        h(0x27),
        bp2_hash,
        Some(epoch2_bps.clone()),
        None,
        &[(0, s2), (1, s3), (2, s4)],
        5,
    );
    let h12 = lc
        .verify_and_apply_header(&b12)
        .expect("epoch 0 -> 1 handoff");
    assert_eq!(lc.epoch_id(), e1);
    assert_eq!(lc.current_bp_hash(), bp1_hash);

    // Honest epoch 1 -> epoch 2 hand-off (using ValidatorStakeV1 encoding in epoch2_bps).
    let b13 = make_signed_lc_block(
        13,
        h12.block_hash,
        e2,
        e3,
        h(0x28),
        h(0x29),
        bp3_hash,
        None,
        None,
        &[(0, s4), (1, s5), (2, s6)],
        6,
    );
    let h13 = lc
        .verify_and_apply_header(&b13)
        .expect("epoch 1 -> 2 handoff");
    assert_eq!(lc.epoch_id(), e2);
    assert_eq!(lc.current_bp_hash(), bp2_hash);
    assert_eq!(h13.height, 13);

    // K1: conflicting >2/3 signed header at already-finalized height 13 -> equivocation freeze!
    let b13_conflict = make_signed_lc_block(
        13,
        h12.block_hash,
        e2,
        e3,
        h(0x99), // different outcome_root -> different block_hash at height 13!
        h(0x29),
        bp3_hash,
        None,
        None,
        &[(0, s4), (1, s5), (2, s6)],
        99,
    );
    assert!(matches!(
        lc.verify_and_apply_header(&b13_conflict),
        Err(NearBridgeError::EquivocationDetected { height: 13, .. })
    ));
    assert!(lc.is_frozen());
    assert_eq!(lc.equivocation_evidence().len(), 1);

    // K2: frozen client refuses every subsequent honest header!
    let b14 = make_signed_lc_block(
        14,
        h13.block_hash,
        e2,
        e3,
        h(0x30),
        h(0x31),
        bp3_hash,
        None,
        None,
        &[(0, s4), (1, s5)],
        7,
    );
    assert_eq!(
        lc.verify_and_apply_header(&b14),
        Err(NearBridgeError::LightClientFrozen)
    );
}

// ============================================================================
// 3. NEARPAY01: Authenticated NEP-141 deposit verification & adversarial arms
// ============================================================================

#[test]
fn nearpay01_full_retain_partial_refund_and_adversarial_rejections() {
    let policy = sample_policy(50_000_000, 10);
    let domain_id = policy.domain_id().unwrap();
    let (v0, s0) = validator_stake("np0", 34, true);
    let (v1, s1) = validator_stake("np1", 33, true);
    let (v2, s2) = validator_stake("np2", 33, true);
    let bps = vec![v0, v1, v2];
    let bp_hash = compute_next_bp_hash(&bps);
    let e0 = h(0x41);
    let e1 = h(0x42);

    let mut lc = NearLightClient::new(h(0x40), e0, e1, 1, h(0), h(0), bps, bp_hash).unwrap();
    let alice_script = tagged_sha256("SCRIPT", &[b"alice"]);

    // 1. Full retain (10_000_000 requested, 0 unused -> 10_000_000 retained) via ancestor block path.
    let parts1 = build_deposit_outcomes(
        &domain_id,
        "usdc.testnet",
        "bridge.testnet",
        "alice.testnet",
        alice_script,
        1,
        10_000_000,
        0,
    );
    let outcome_blk = make_signed_lc_block(
        2,
        h(0x40),
        e0,
        e1,
        parts1.outcome_root,
        h(0x43),
        bp_hash,
        None,
        None,
        &[(0, s0), (1, s1), (2, s2)],
        1,
    );
    let ob_hash = outcome_blk.compute_block_hash();
    let other_blk_sibling = tagged_sha256("TEST/BLK-SIB", &[b"1"]);
    let head_block_merkle_root = near_combine_hash(&ob_hash, &other_blk_sibling);
    let head_blk = make_signed_lc_block(
        3,
        ob_hash,
        e0,
        e1,
        h(0x44),
        head_block_merkle_root,
        bp_hash,
        None,
        None,
        &[(0, s0), (1, s1), (2, s2)],
        2,
    );
    let head3 = lc
        .verify_and_apply_header(&head_blk)
        .expect("finalize head 3");

    let proof1 = finish_deposit_proof(
        parts1,
        &outcome_blk,
        head3.block_hash,
        vec![MerkleStep {
            direction: MerkleDirection::Right,
            sibling: other_blk_sibling,
        }],
    );
    let verified1 =
        verify_nearpay01_deposit(&lc, &domain_id, "usdc.testnet", "bridge.testnet", &proof1)
            .expect("full retain deposit verified");
    assert_eq!(verified1.retained_amount, 10_000_000);
    assert_eq!(verified1.unused_amount, 0);
    assert_eq!(
        verified1.deposit_id,
        derive_deposit_id(&domain_id, &proof1.resolver.outcome.id, 0)
    );
    assert_eq!(verified1.candidate_id, derive_candidate_id(&domain_id, 1));

    // Unauthenticated head rejected (C1 closed).
    let mut unauth = proof1.clone();
    unauth.authenticated_head_hash = h(0xee);
    assert_eq!(
        verify_nearpay01_deposit(&lc, &domain_id, "usdc.testnet", "bridge.testnet", &unauth),
        Err(NearBridgeError::UnauthenticatedHead)
    );

    // Wrong token account rejected.
    assert!(matches!(
        verify_nearpay01_deposit(&lc, &domain_id, "fake.testnet", "bridge.testnet", &proof1),
        Err(NearBridgeError::InvalidDepositGraph(_))
    ));

    // Wrong vault account rejected.
    assert!(matches!(
        verify_nearpay01_deposit(&lc, &domain_id, "usdc.testnet", "evil.testnet", &proof1),
        Err(NearBridgeError::InvalidDepositGraph(_))
    ));

    // Tampered candidate log breaks outcome Merkle root.
    let mut tampered_log = proof1.clone();
    tampered_log.receiver.outcome.logs[0].push('X');
    assert_eq!(
        verify_nearpay01_deposit(
            &lc,
            &domain_id,
            "usdc.testnet",
            "bridge.testnet",
            &tampered_log
        ),
        Err(NearBridgeError::OutcomeRootMismatch)
    );

    // Tampered DataReceipt rejected.
    let mut tampered_data = proof1.clone();
    tampered_data.data_receipt.data = b"\"1\"".to_vec();
    assert!(matches!(
        verify_nearpay01_deposit(
            &lc,
            &domain_id,
            "usdc.testnet",
            "bridge.testnet",
            &tampered_data
        ),
        Err(NearBridgeError::InvalidDepositGraph(_))
    ));

    // 2. Partial refund credits ONLY retained atoms (10M requested, 2M unused -> 8M retained).
    let parts2 = build_deposit_outcomes(
        &domain_id,
        "usdc.testnet",
        "bridge.testnet",
        "bob.testnet",
        tagged_sha256("SCRIPT", &[b"bob"]),
        2,
        10_000_000,
        2_000_000,
    );
    let blk4 = make_signed_lc_block(
        4,
        head3.block_hash,
        e0,
        e1,
        parts2.outcome_root,
        h(0x45),
        bp_hash,
        None,
        None,
        &[(0, s0), (1, s1), (2, s2)],
        3,
    );
    let head4 = lc.verify_and_apply_header(&blk4).expect("finalize head 4");
    let proof2 = finish_deposit_proof(parts2, &blk4, head4.block_hash, vec![]);
    let verified2 =
        verify_nearpay01_deposit(&lc, &domain_id, "usdc.testnet", "bridge.testnet", &proof2)
            .expect("partial refund verified");
    assert_eq!(verified2.requested_amount, 10_000_000);
    assert_eq!(verified2.unused_amount, 2_000_000);
    assert_eq!(verified2.retained_amount, 8_000_000);

    // 3. Full refund (5M requested, 5M unused -> 0 retained) MUST BE REJECTED!
    let parts3 = build_deposit_outcomes(
        &domain_id,
        "usdc.testnet",
        "bridge.testnet",
        "erin.testnet",
        tagged_sha256("SCRIPT", &[b"erin"]),
        3,
        5_000_000,
        5_000_000,
    );
    let blk5 = make_signed_lc_block(
        5,
        head4.block_hash,
        e0,
        e1,
        parts3.outcome_root,
        h(0x46),
        bp_hash,
        None,
        None,
        &[(0, s0), (1, s1), (2, s2)],
        4,
    );
    let head5 = lc.verify_and_apply_header(&blk5).expect("finalize head 5");
    let proof3 = finish_deposit_proof(parts3, &blk5, head5.block_hash, vec![]);
    assert_eq!(
        verify_nearpay01_deposit(&lc, &domain_id, "usdc.testnet", "bridge.testnet", &proof3),
        Err(NearBridgeError::NothingRetained)
    );
}

// ============================================================================
// 4. W4 BridgeDomainState: Constrained upgrade, A4/A5/R5/R6, pause, quarantine, cap
// ============================================================================

#[test]
fn w4_bridge_domain_state_upgrades_containment_and_reconciliation() {
    let policy = sample_policy(1_000_000, 5);
    assert_eq!(
        hex_lower(&policy.domain_id().unwrap()),
        "76dcd42c7d41733b0f6f0fbbef7ec8489d634e0e12fab06ef5aeb701567fa99a"
    );
    let lc_head = h(0x70);
    let mut dom = BridgeDomainState::new(policy, lc_head, 100).unwrap();
    let p0 = h(5);
    let p1 = h(19);
    let unpinned_admin_prog = h(0xfe);

    let dep1 = derive_deposit_id(dom.domain_id(), &h(0x81), 0);
    let cand1 = derive_candidate_id(dom.domain_id(), 1);
    let dep2 = derive_deposit_id(dom.domain_id(), &h(0x82), 0);
    let cand2 = derive_candidate_id(dom.domain_id(), 2);

    // Benign deposit admitted.
    dom.admit_deposit(100, p0, dep1, cand1, 600_000)
        .expect("admit dep1");
    assert!(dom.is_consumed(&dep1) && dom.is_consumed(&cand1));

    // A4: admin-registered unpinned program refused.
    assert_eq!(
        dom.admit_deposit(100, unpinned_admin_prog, dep2, cand2, 100_000),
        Err(BridgeDomainError::UnpinnedProgram)
    );

    // Window cap (Lean Theorem 3): 600k + 500k > 1M cap refused within window [100, 105).
    assert_eq!(
        dom.admit_deposit(102, p0, dep2, cand2, 500_000),
        Err(BridgeDomainError::WindowCapExceeded)
    );
    // Window resets at height 105 (100 + window_blocks=5).
    dom.admit_deposit(105, p0, dep2, cand2, 500_000)
        .expect("window reset allows deposit");

    // Dual-control quorum enforcement on upgrade proposal.
    let valid_cert = MigrationCert {
        prev_program: p0,
        next_program: p1,
        nullifier_root: dom.nullifier_root(),
        consumed_count: dom.consumed_events().len() as u64,
        lc_head_hash: lc_head,
        statement_version: 3,
        circuit_build_digest: h(0xc1),
    };
    assert_eq!(
        dom.propose_upgrade(106, &[h(0xa1)], valid_cert.clone()),
        Err(BridgeDomainError::InsufficientQuorum {
            required: 2,
            provided: 1
        })
    );
    assert_eq!(
        dom.propose_upgrade(106, &[h(0xa1), h(0xa1)], valid_cert.clone()),
        Err(BridgeDomainError::DuplicateApprover)
    );
    assert_eq!(
        dom.propose_upgrade(106, &[h(0xa1), h(0xff)], valid_cert.clone()),
        Err(BridgeDomainError::UnauthorizedApprover)
    );

    // A5: reset nullifiers rejected.
    let mut a5_cert = valid_cert.clone();
    a5_cert.consumed_count = 0;
    a5_cert.nullifier_root = h(0xee);
    assert_eq!(
        dom.propose_upgrade(106, &[h(0xa1), h(0xa2)], a5_cert),
        Err(BridgeDomainError::NullifierContinuityMismatch)
    );

    // A5b: swapped checkpoint rejected.
    let mut a5b_cert = valid_cert.clone();
    a5b_cert.lc_head_hash = h(0xdd);
    assert_eq!(
        dom.propose_upgrade(106, &[h(0xa1), h(0xa2)], a5b_cert),
        Err(BridgeDomainError::CheckpointContinuityMismatch)
    );

    // A5c: propose valid cert, attempt early activation -> rejected.
    dom.propose_upgrade(106, &[h(0xa1), h(0xa2)], valid_cert.clone())
        .expect("propose valid upgrade");
    assert_eq!(
        dom.activate_upgrade(115),
        Err(BridgeDomainError::UpgradeDelayNotElapsed {
            ready_at: 116,
            current: 115
        })
    );

    // Activate at height 116 -> retires p0, activates p1, preserves consumed_events identically!
    let consumed_before = dom.consumed_events().clone();
    let root_before = dom.nullifier_root();
    dom.activate_upgrade(116).expect("activate upgrade");
    assert_eq!(dom.active_program(), Some(p1));
    assert!(dom.retired_programs().contains(&p0));
    assert_eq!(dom.verifier_epoch(), 2);
    assert_eq!(dom.statement_version(), 3);
    assert_eq!(dom.consumed_events(), &consumed_before);
    assert_eq!(dom.nullifier_root(), root_before);

    // R5: replay under upgraded verifier p1 rejected (global nullifiers persist across upgrades!).
    assert_eq!(
        dom.admit_deposit(116, p1, dep1, cand1, 100),
        Err(BridgeDomainError::EventAlreadyConsumed)
    );

    // R6: submission under retired program p0 rejected.
    let dep3 = derive_deposit_id(dom.domain_id(), &h(0x83), 0);
    let cand3 = derive_candidate_id(dom.domain_id(), 3);
    assert_eq!(
        dom.admit_deposit(116, p0, dep3, cand3, 100),
        Err(BridgeDomainError::RetiredProgram)
    );

    // Emergency pause modifies ONLY paused flag and blocks deposits.
    let snapshot_before_pause = dom.clone();
    dom.pause();
    assert!(dom.is_paused());
    assert_eq!(dom.active_program(), snapshot_before_pause.active_program());
    assert_eq!(
        dom.consumed_events(),
        snapshot_before_pause.consumed_events()
    );
    assert_eq!(dom.lc_head_hash(), snapshot_before_pause.lc_head_hash());
    assert_eq!(
        dom.admit_deposit(116, p1, dep3, cand3, 100),
        Err(BridgeDomainError::Paused)
    );

    // Reconciliation: insolvent reserve quarantines and computes proposed haircut ppm (never auto-executes).
    let rec_bad = dom
        .reconcile_and_unpause(1_000_000, 1_900_000, None)
        .expect("reconcile shortfall");
    assert!(rec_bad.quarantined);
    assert!(rec_bad.paused);
    assert_eq!(rec_bad.shortfall, 900_000);
    assert_eq!(rec_bad.haircut_proposal_ppm, Some(526_315));
    assert_eq!(dom.haircut_proposal_ppm(), Some(526_315));

    // Wrong haircut decision rejected.
    assert_eq!(
        dom.reconcile_and_unpause(
            1_000_000,
            1_900_000,
            Some(HaircutDecision {
                approved_ppm: 500_000,
                record_hash: h(0xee)
            })
        ),
        Err(BridgeDomainError::InvalidHaircutDecision)
    );

    // Matching recorded haircut decision clears quarantine & pause.
    let rec_haircut = dom
        .reconcile_and_unpause(
            1_000_000,
            1_900_000,
            Some(HaircutDecision {
                approved_ppm: 526_315,
                record_hash: h(0xef),
            }),
        )
        .expect("recorded haircut unpauses");
    assert!(!rec_haircut.quarantined && !rec_haircut.paused);

    // Solvent reconciliation keeps clean state.
    dom.pause();
    let rec_ok = dom
        .reconcile_and_unpause(2_000_000, 1_900_000, None)
        .expect("solvent unpause");
    assert!(!rec_ok.quarantined && !rec_ok.paused && rec_ok.shortfall == 0);

    // Immediate fail-safe revocation retires p1 and leaves no active program.
    assert_eq!(dom.revoke_program(), Ok(p1));
    assert_eq!(dom.active_program(), None);
    assert_eq!(
        dom.admit_deposit(117, p1, dep3, cand3, 100),
        Err(BridgeDomainError::RetiredProgram)
    );
}

// ============================================================================
// 5. W5 Recorded-Verdict Boundary (Audit Finding H2)
// ============================================================================

#[test]
fn w5_recorded_verdict_boundary_allows_receipts_and_refuses_value_moving_effects() {
    let key_path = format!(
        "{}/fixtures/zk_nova/cubic_3steps.vk_nogens.hex",
        env!("CARGO_MANIFEST_DIR")
    );
    let key_hex = std::fs::read_to_string(key_path).expect("cubic key fixture");
    let key_bytes = RegisteredNovaKey::from_vk_nogens(&hex_decode(key_hex.trim()))
        .expect("decode key")
        .encode();
    let pid = program_id_of(
        ZkSystem::Nova,
        &key_bytes,
        2,
        ZkEffect::StatementReceipt,
        1,
        100,
    );

    assert!(!ZkEffect::StatementReceipt.is_value_moving());
    let recorded = RecordedZkVerifier::from_reason(ZK_REASON_VERIFIED);
    assert!(recorded.is_recorded());
    assert!(!MockZkVerifier::new().is_recorded());
    assert!(!ZkNovaAdapter.is_recorded());

    // 1. Local StatementReceipt replay is allowed via RecordedZkVerifier.
    assert_eq!(
        assert_recorded_verdict_allowed(ZkEffect::StatementReceipt, &recorded),
        Ok(())
    );
    let inputs = [[1u8; 32], [2u8; 32]];
    let ok_receipt = recorded
        .verify_for_effect(
            ZkEffect::StatementReceipt,
            ZkSystem::Nova,
            &key_bytes,
            3,
            &inputs,
            b"garbage-proof-bytes",
        )
        .expect("StatementReceipt replay permitted");
    assert_eq!(ok_receipt.public_inputs_hash, public_inputs_hash(&inputs));

    // 2. Value-moving custody effects MUST refuse RecordedZkVerifier fail-closed!
    assert_eq!(
        assert_recorded_verdict_policy(true, &recorded),
        Err(ZkRejectReason::RecordedVerdictDisallowed)
    );
    assert_eq!(
        recorded.verify_with_value_policy(
            true,
            ZkSystem::Nova,
            &key_bytes,
            3,
            &inputs,
            b"garbage-proof-bytes"
        ),
        Err(ZkRejectReason::RecordedVerdictDisallowed)
    );
    assert_eq!(
        TlBridgeStateEngine::enforce_live_custody_verifier(&recorded),
        Err(NearBridgeError::RecordedVerdictDisallowed(
            ZkRejectReason::RecordedVerdictDisallowed
        ))
    );
    assert_eq!(
        TlBridgeStateEngine::enforce_live_custody_verifier(&ZkNovaAdapter),
        Ok(())
    );

    // 3. Live ZkNovaAdapter rejects garbage proof bytes even if a foreign receipt claims "zk:verified".
    let forged_live = ZkNovaAdapter.verify(
        ZkSystem::Nova,
        &key_bytes,
        3,
        &inputs,
        b"forged-garbage-proof",
    );
    assert!(matches!(
        forged_live,
        Err(ZkReject::MalformedProof | ZkReject::InvalidProof)
    ));

    // 4. End-to-end check on Registry + EconomicChain (StatementReceipt replay continues working).
    let net = TradeLayerMainnet::Bitcoin;
    let anchor = EconomicConfig::genesis_anchor(net);
    let admin = AccountId::try_from("admin").unwrap();
    let alice = AccountId::try_from("alice").unwrap();
    let prop = PropertyId::try_from(7).unwrap();
    let mut ledger = Ledger::new();
    ledger
        .apply(
            TxId::from_bytes(h(200)),
            Operation::CreateProperty {
                id: prop,
                issuer: admin.clone(),
                kind: PropertyKind::Fixed,
                initial_atoms: 1_000,
            },
        )
        .unwrap();
    ledger
        .apply(
            TxId::from_bytes(h(201)),
            Operation::Transfer {
                id: prop,
                from: admin.clone(),
                to: alice.clone(),
                amount_atoms: 500,
            },
        )
        .unwrap();
    let permitted = BTreeSet::from([prop]);
    let pristine = JointProtocolState::from_bootstrap_unverified(
        net,
        admin.clone(),
        ledger.clone(),
        permitted.clone(),
    )
    .unwrap();
    let fee = ZkFeePolicy {
        property: prop,
        amount_atoms: 5,
        sink: AccountId::try_from("treasury").unwrap(),
    };
    let economics = EconomicConfig {
        native_entitlements: None,
        insurance: None,
        network: net,
        anchor,
        contract: 1.try_into().unwrap(),
        collateral: prop,
        inverse: false,
        notional: "1".parse().unwrap(),
        initial_margin_per_contract: "1".parse().unwrap(),
        fee_route: FeeRoute::Native(1),
        policy: SettlementPolicy::ConservingV1,
        funding: None,
        marking: None,
        liquidation: None,
        amm: None,
        contract_binding: None,
        source_consensus: Some(SourceConsensusConfig {
            bootstrap_commitment: EconomicState::source_bootstrap_commitment(&pristine).unwrap(),
            policy: SourceConsensusPolicy::ConservingSequentialV1,
            catalog_bootstrap_commitment: None,
            zk_verify: Some(fee),
        }),
    };
    let chain_cfg = EconomicChainConfig {
        economics,
        admin: admin.clone(),
        permitted_spot_properties: permitted,
        rollback_limit: 4,
    };
    let mut chain = EconomicChain::new_unverified(chain_cfg.clone(), ledger).unwrap();
    let mk_row = |pos: u32, id: u8, sender: &str, frame: ZkNodeFrame| SourceTransaction {
        position: pos,
        txid: TxId::from_bytes(h(id)),
        payload: zk_row_payload(&frame.encode()),
        marker: SourceValue::String("tl".into()),
        sender: SourceValue::String(sender.into()),
        reference: SourceValue::Undefined,
        sender_amount: SourceValue::number(0.0),
        reference_amount: SourceValue::number(0.0),
    };
    let mock = MockZkVerifier::new();
    let b1 = UnverifiedSourceBlock {
        network: net,
        header: BlockHeader {
            height: 1,
            id: BlockId(h(1)),
            parent: anchor.id,
        },
        mode: SourceBlockMode::Realtime,
        transactions: vec![mk_row(
            0,
            10,
            "admin",
            ZkNodeFrame::Activate(ZkActivatePayload { code_hash: h(7) }),
        )],
    };
    chain.apply_source_zk_unverified_block(&b1, &mock).unwrap();
    let b2 = UnverifiedSourceBlock {
        network: net,
        header: BlockHeader {
            height: 2,
            id: BlockId(h(2)),
            parent: BlockId(h(1)),
        },
        mode: SourceBlockMode::Realtime,
        transactions: vec![mk_row(
            0,
            11,
            "admin",
            ZkNodeFrame::Register(ZkRegisterPayload {
                system: ZkSystem::Nova.code(),
                program_id: pid,
                key_bytes: key_bytes.clone(),
                public_input_layout: 2,
                effect: ZkEffect::StatementReceipt.code(),
                verifier_version: 1,
                max_verify_ms: 100,
                ext: ZkProgramExt::default(),
            }),
        )],
    };
    chain.apply_source_zk_unverified_block(&b2, &mock).unwrap();
    let ctx = ZkBindingContext {
        genesis: net.genesis().0,
        anchor: anchor.id.0,
    };
    let mut proof = 3u32.to_be_bytes().to_vec();
    proof.extend_from_slice(MOCK_PROOF_MAGIC);
    let b3 = UnverifiedSourceBlock {
        network: net,
        header: BlockHeader {
            height: 3,
            id: BlockId(h(3)),
            parent: BlockId(h(2)),
        },
        mode: SourceBlockMode::Realtime,
        transactions: vec![mk_row(
            0,
            12,
            "alice",
            ZkNodeFrame::Verify(ZkVerifyPayload {
                system: ZkSystem::Nova.code(),
                program_id: pid,
                public_inputs: vec![binding_element(&ctx, &alice, 50, &pid), h(9)],
                proof,
                expiry: 50,
            }),
        )],
    };
    let rep = chain.apply_source_zk_unverified_block(&b3, &mock).unwrap();
    assert_eq!(rep.receipts[0].disposition, SourceDisposition::Applied);
    assert_eq!(rep.receipts[0].reason, ZK_REASON_VERIFIED);

    // Checkpoint round-trip uses RecordedZkVerifier for StatementReceipt replay and succeeds.
    let ckpt = chain.checkpoint_bytes().unwrap();
    let expected_tip = Tip {
        height: 3,
        id: BlockId(h(3)),
    };
    let restored = EconomicChain::from_checkpoint_bytes(&ckpt, chain_cfg, expected_tip).unwrap();
    assert_eq!(restored.state().joint().registry().zk_receipts().len(), 1);

    // Direct Registry check: live ZkNovaAdapter rejects garbage proof bytes on same registered program.
    let mut reg = Registry::new_zk_verify_v1(
        admin.clone(),
        ZkFeePolicy {
            property: prop,
            amount_atoms: 5,
            sink: AccountId::try_from("treasury").unwrap(),
        },
    );
    reg.apply(RegistryTx {
        txid: TxId::from_bytes(h(1)),
        actor: admin.clone(),
        height: 1,
        action: RegistryAction::Activate {
            types: vec![36],
            code_hash: h(7),
        },
    })
    .unwrap();
    reg.apply(RegistryTx {
        txid: TxId::from_bytes(h(2)),
        actor: admin,
        height: 2,
        action: RegistryAction::RegisterZkProgram {
            system: ZkSystem::Nova,
            program_id: pid,
            key_bytes,
            public_input_layout: 2,
            effect: ZkEffect::StatementReceipt,
            verifier_version: 1,
            max_verify_ms: 100,
            ext: ZkProgramExt::default(),
        },
    })
    .unwrap();
    let mut garbage_proof = 3u32.to_be_bytes().to_vec();
    garbage_proof.extend_from_slice(b"forged-not-a-nova-proof");
    let bad_payload = ZkVerifyPayload {
        system: ZkSystem::Nova.code(),
        program_id: pid,
        public_inputs: vec![binding_element(&ctx, &alice, 50, &pid), h(9)],
        proof: garbage_proof,
        expiry: 50,
    };
    let mut budget = ZkBlockBudget::default();
    let outcome = reg
        .record_zk_verify(
            TxId::from_bytes(h(3)),
            &alice,
            3,
            &bad_payload,
            &ctx,
            &mut budget,
            &ZkNovaAdapter,
        )
        .unwrap();
    assert!(matches!(
        outcome,
        ZkOutcome::Rejected(ZkRejectReason::Verifier(_))
    ));
}

// ============================================================================
// 6. W6: Statement ABI v2 (`TLSTMT02` / `TLBRDG02` / Nova V2) 3-way golden match
// ============================================================================

#[test]
fn w6_tlstmt02_and_nova_v2_match_js_and_python_golden_vectors_byte_for_byte() {
    let domain = derive_domain_id(
        &h(1),
        &h(2),
        &h(3),
        &h(4),
        "usdc.testnet",
        "bridge.testnet",
        77,
    )
    .unwrap();
    assert_eq!(
        hex_lower(&domain),
        "76dcd42c7d41733b0f6f0fbbef7ec8489d634e0e12fab06ef5aeb701567fa99a"
    );

    // Cross-check V1 deposit_root against frozen `ztb02_vector.json`.
    let dep_leaf0 = compute_deposit_leaf(
        &domain,
        0,
        &derive_deposit_id(&domain, &h(20), 0),
        "alice.testnet",
        &h(42),
        8_000_000,
    )
    .unwrap();
    let dep_leaf1 = compute_deposit_leaf(
        &domain,
        1,
        &derive_deposit_id(&domain, &h(21), 0),
        "alice.testnet",
        &h(42),
        2_000_000,
    )
    .unwrap();
    assert_eq!(
        hex_lower(&compute_deposit_root(&[dep_leaf0, dep_leaf1]).unwrap()),
        "948897c64dbc116f71e31d8eff0740db3eeb1368e11fee6cdc70de60662578ec"
    );

    // Golden statement 1 (verifier_epoch == 1, prev_program == 0^32)
    let s1 = TlStatementV2 {
        domain,
        program: h(5),
        prev_program: h(0),
        key: h(6),
        previous_root: h(7),
        next_root: h(8),
        parent_block: h(9),
        tip_block: h(10),
        near_final_block: h(11),
        lc_epoch_id: h(12),
        lc_bp_hash: h(13),
        nullifier_root_in: h(14),
        nullifier_root_out: h(15),
        deposit_root: h(16),
        exit_root: h(17),
        epoch: 1,
        verifier_epoch: 1,
        lc_height: 123_456,
        first_height: 100,
        last_height: 107,
        deposit_count: 2,
        exit_count: 1,
        deposited: 10_000_000,
        minted: 10_000_000,
        burned: 2_000_000,
        paid: 1_500_000,
    };
    let wire1 = s1.encode().unwrap();
    assert_eq!(wire1.len(), TLSTMT02_LEN);
    assert_eq!(TlStatementV2::decode(&wire1).unwrap(), s1);
    let digest1 = s1.digest().unwrap();
    let packet1 = s1.bitcoin_packet().unwrap();
    assert_eq!(packet1.len(), TLBRDG02_LEN);
    let limbs1 = digest_to_be_u128_limbs(&digest1);
    assert_eq!(
        hex_lower(&digest1),
        "5ddbd06800d69699e55adf8d7d9a0e311b9ae815936fa635e1ff6267ff218497"
    );
    assert_eq!(
        hex_lower(&packet1),
        "544c4252444730325ddbd06800d69699e55adf8d7d9a0e311b9ae815936fa635e1ff6267ff218497"
    );
    assert_eq!(
        limbs1[0].to_string(),
        "124759543601202185780890098008120233521"
    );
    assert_eq!(
        limbs1[1].to_string(),
        "36693476830855824126799316474033964183"
    );

    // Golden statement 2 (verifier_epoch == 2, prev_program == h(5), program == h(19))
    let s2 = TlStatementV2 {
        domain,
        program: h(19),
        prev_program: h(5),
        key: h(6),
        previous_root: h(8),
        next_root: h(20),
        parent_block: h(10),
        tip_block: h(21),
        near_final_block: h(22),
        lc_epoch_id: h(23),
        lc_bp_hash: h(24),
        nullifier_root_in: h(15),
        nullifier_root_out: h(25),
        deposit_root: h(26),
        exit_root: h(27),
        epoch: 2,
        verifier_epoch: 2,
        lc_height: 124_000,
        first_height: 108,
        last_height: 115,
        deposit_count: 3,
        exit_count: 2,
        deposited: 15_000_000,
        minted: 15_000_000,
        burned: 4_000_000,
        paid: 3_000_000,
    };
    let wire2 = s2.encode().unwrap();
    assert_eq!(TlStatementV2::decode(&wire2).unwrap(), s2);
    assert_eq!(
        hex_lower(&s2.digest().unwrap()),
        "5af8ccc7c97c6e105404f86ff55b61956e0e195e262b6470a742a817377453e2"
    );
    assert_eq!(
        hex_lower(&s2.bitcoin_packet().unwrap()),
        "544c4252444730325af8ccc7c97c6e105404f86ff55b61956e0e195e262b6470a742a817377453e2"
    );

    // Malformed / invariant rejections
    assert!(TlStatementV2::decode(&wire1[..575]).is_err());
    let mut trailing = wire1.to_vec();
    trailing.push(0);
    assert!(TlStatementV2::decode(&trailing).is_err());
    let mut bad_magic = wire1;
    bad_magic[7] = b'1';
    assert_eq!(
        TlStatementV2::decode(&bad_magic),
        Err(NearBridgeError::InvalidStatementMagic)
    );
    let mut bad = s1.clone();
    bad.epoch = 0;
    assert!(bad.encode().is_err());
    let mut bad = s1.clone();
    bad.prev_program = h(5);
    assert!(bad.encode().is_err());
    let mut bad = s2.clone();
    bad.prev_program = h(0);
    assert!(bad.encode().is_err());
    let mut bad = s1.clone();
    bad.first_height = 108;
    assert!(bad.encode().is_err());
    let mut bad = s1.clone();
    bad.minted = 10_000_001;
    assert!(bad.encode().is_err());
    let mut bad = s1.clone();
    bad.paid = 2_000_001;
    assert!(bad.encode().is_err());
    let mut bad = s1.clone();
    bad.previous_root = bad.next_root;
    assert!(bad.encode().is_err());

    // Golden Nova V2 34-element public input vector & ZkProgramExt::check(34) compatibility
    assert_eq!(
        hex_lower(&deposit_list_acc_empty()),
        "fc733da4ebeadeada7748ce8755fe930863833297ade79eb9158ed546b23cb67"
    );
    let nova = NovaV2PublicInputs {
        binding: h(0x11),
        domain,
        checkpoint_head_hash: h(0x21),
        checkpoint_epoch_id: h(0x23),
        checkpoint_bp_hash: h(0x25),
        checkpoint_height: 120_000,
        final_head_hash: h(0x22),
        final_epoch_id: h(0x24),
        final_bp_hash: h(0x26),
        final_height: 123_456,
        nullifier_root_in: h(14),
        nullifier_root_out: h(15),
        deposit_count: 2,
        retained_sum: 10_000_000,
        deposit_list_acc_out: h(0x27),
        statement_version: 2,
    };
    let encoded_inputs = nova.encode().unwrap();
    assert_eq!(NovaV2PublicInputs::decode(&encoded_inputs).unwrap(), nova);
    assert_eq!(
        hex_lower(&public_inputs_hash(&encoded_inputs)),
        "92a1335f6213592a6b6129d9ea3706493f2439961f5be32cfa87868f3f864976"
    );
    let z0_pins = nova.z0_pins().unwrap();
    assert_eq!(z0_pins.len(), NOVA_V2_Z0_PIN_INDICES.len());
    let ext = ZkProgramExt {
        z0_pins,
        statement_key: vec![27, 28, 31, 32],
    };
    assert_eq!(ext.check(34), Ok(()));
    assert!(ext.pins_hold(&encoded_inputs));

    // Golden exit_root_1 cross-check against JS & Python
    let exit_id = derive_exit_id(&domain, TxId::from_bytes(h(0x33)));
    let e_leaf = compute_exit_leaf(&domain, &exit_id, "alice.testnet", 2_000_000).unwrap();
    assert_eq!(
        hex_lower(&compute_exit_root(&[e_leaf]).unwrap()),
        "d6e43793913071647d128f85324b706a69ac6c0810ae1a84316e9cc25be9931f"
    );
    // Sanity check named_account_hash used in exit leaf
    assert!(named_account_hash("TLBRIDGE/NEAR-DEST/V1", "alice.testnet").is_ok());
}

// ============================================================================
// 7. W7: TLSTATE01 + TLEXIT01 complete-replay engine, adversarial arms & reorg
// ============================================================================

#[test]
fn w7_tlstate01_tlexit01_complete_replay_adversarial_and_reorg_recovery() {
    let policy = sample_policy(100_000_000, 100);
    let domain_id = policy.domain_id().unwrap();
    let program_id = policy.initial_program;

    let (v0, s0) = validator_stake("tl0", 34, true);
    let (v1, s1) = validator_stake("tl1", 33, true);
    let (v2, s2) = validator_stake("tl2", 33, true);
    let bps = vec![v0, v1, v2];
    let bp_hash = compute_next_bp_hash(&bps);
    let e0 = h(0x51);
    let e1 = h(0x52);

    let lc = NearLightClient::new(h(0x50), e0, e1, 1, h(0), h(0), bps, bp_hash).unwrap();
    let dom = BridgeDomainState::new(policy, h(0x50), 100).unwrap();
    let mut engine = TlBridgeStateEngine::new(dom, lc, h(6), h(0xa0), 100).unwrap();

    let alice = tagged_sha256("HOLDER", &[b"alice"]);
    let bob = tagged_sha256("HOLDER", &[b"bob"]);
    let carol = tagged_sha256("HOLDER", &[b"carol"]);
    let dave = tagged_sha256("HOLDER", &[b"dave"]);

    // Advance NEAR light client with 2 genuine deposit blocks (1 full retain, 1 partial refund).
    let d1_parts = build_deposit_outcomes(
        &domain_id,
        "usdc.testnet",
        "bridge.testnet",
        "alice.testnet",
        alice,
        1,
        10_000_000,
        0,
    );
    let near_b2 = make_signed_lc_block(
        2,
        h(0x50),
        e0,
        e1,
        d1_parts.outcome_root,
        h(0x53),
        bp_hash,
        None,
        None,
        &[(0, s0), (1, s1), (2, s2)],
        1,
    );
    let near_h2 = engine.advance_near_header(&near_b2).expect("near block 2");
    let proof1 = finish_deposit_proof(d1_parts, &near_b2, near_h2.block_hash, vec![]);

    let d2_parts = build_deposit_outcomes(
        &domain_id,
        "usdc.testnet",
        "bridge.testnet",
        "bob.testnet",
        bob,
        2,
        10_000_000,
        2_000_000,
    );
    let near_b3 = make_signed_lc_block(
        3,
        near_h2.block_hash,
        e0,
        e1,
        d2_parts.outcome_root,
        h(0x54),
        bp_hash,
        None,
        None,
        &[(0, s0), (1, s1), (2, s2)],
        2,
    );
    let near_h3 = engine.advance_near_header(&near_b3).expect("near block 3");
    let proof2 = finish_deposit_proof(d2_parts, &near_b3, near_h3.block_hash, vec![]);

    // Snapshot before TL blocks for independent complete-replay verification!
    let initial_snapshot = engine.clone();

    // Block 101: two authenticated NEAR deposits -> Alice +10M, Bob +8M.
    let txs_101 = vec![
        TlBridgeTx::Deposit {
            txid: TxId::from_bytes(h(0xb1)),
            program_id,
            proof: Box::new(proof1),
        },
        TlBridgeTx::Deposit {
            txid: TxId::from_bytes(h(0xb2)),
            program_id,
            proof: Box::new(proof2),
        },
    ];
    let blk_101 = TlBridgeBlock {
        height: 101,
        parent_block_hash: h(0xa0),
        block_hash: h(0xa1),
        tx_merkle_root: compute_block_tx_merkle_root(&domain_id, &txs_101),
        transactions: txs_101,
    };

    // Block 102: Alice transfers 3M to Carol, then Carol burns 2M to exit to `carol.testnet`.
    let burn_txid = TxId::from_bytes(h(0xb4));
    let exit1_id = derive_exit_id(&domain_id, burn_txid);
    let txs_102 = vec![
        TlBridgeTx::Transfer {
            txid: TxId::from_bytes(h(0xb3)),
            from: alice,
            to: carol,
            amount: 3_000_000,
        },
        TlBridgeTx::ExitBurn {
            txid: burn_txid,
            holder: carol,
            near_dest: "carol.testnet".to_owned(),
            amount: 2_000_000,
        },
    ];
    let blk_102 = TlBridgeBlock {
        height: 102,
        parent_block_hash: h(0xa1),
        block_hash: h(0xa2),
        tx_merkle_root: compute_block_tx_merkle_root(&domain_id, &txs_102),
        transactions: txs_102.clone(),
    };

    // Apply block 101 first (so we also checkpoint height 101 for reorg testing below!).
    let out_101 = engine
        .finalize_block_transition(std::slice::from_ref(&blk_101))
        .expect("block 101");
    assert_eq!(out_101.statement.deposited, 18_000_000);
    assert_eq!(out_101.statement.minted, 18_000_000);
    assert_eq!(out_101.statement.burned, 0);
    assert_eq!(engine.balance_of(&alice), 10_000_000);
    assert_eq!(engine.balance_of(&bob), 8_000_000);

    // Apply block 102 -> emits TLEXIT01 proof for Carol's 2M burn!
    let out_102 = engine
        .finalize_block_transition(std::slice::from_ref(&blk_102))
        .expect("block 102");
    assert_eq!(out_102.statement.deposited, 18_000_000);
    assert_eq!(out_102.statement.minted, 18_000_000);
    assert_eq!(out_102.statement.burned, 2_000_000);
    assert_eq!(out_102.statement.paid, 0);
    assert_eq!(out_102.statement.exit_count, 1);
    assert_eq!(out_102.exit_proofs.len(), 1);
    assert_eq!(engine.balance_of(&alice), 7_000_000);
    assert_eq!(engine.balance_of(&bob), 8_000_000);
    assert_eq!(engine.balance_of(&carol), 1_000_000);
    engine.ledger().verify_conservation().unwrap();

    // Verify TLEXIT01 inclusion proof and reject destination/amount substitutions!
    let exit_proof = &out_102.exit_proofs[0];
    verify_tlexit01_proof(&domain_id, exit_proof, &out_102.statement)
        .expect("valid TLEXIT01 proof");
    let mut bad_dest = exit_proof.clone();
    bad_dest.near_dest = "mallory.testnet".to_owned();
    assert!(verify_tlexit01_proof(&domain_id, &bad_dest, &out_102.statement).is_err());
    let mut bad_amt = exit_proof.clone();
    bad_amt.amount = 2_000_001;
    assert!(verify_tlexit01_proof(&domain_id, &bad_amt, &out_102.statement).is_err());

    // Block 103: record confirmed NEAR payout R = 2_000_000.
    let txs_103 = vec![TlBridgeTx::RecordPayout {
        txid: TxId::from_bytes(h(0xb5)),
        exit_id: exit1_id,
        amount: 2_000_000,
    }];
    let blk_103 = TlBridgeBlock {
        height: 103,
        parent_block_hash: h(0xa2),
        block_hash: h(0xa3),
        tx_merkle_root: compute_block_tx_merkle_root(&domain_id, &txs_103),
        transactions: txs_103,
    };
    let out_103 = engine
        .finalize_block_transition(std::slice::from_ref(&blk_103))
        .expect("block 103");
    assert_eq!(out_103.statement.paid, 2_000_000);
    assert_eq!(
        TlStatementV2::decode(&out_103.statement_wire).unwrap(),
        out_103.statement
    );

    // Complete multi-block replay from `initial_snapshot` over [blk_101, blk_102, blk_103]!
    let mut fresh_all = initial_snapshot.clone();
    let multi_out = fresh_all
        .finalize_block_transition(&[blk_101.clone(), blk_102.clone(), blk_103.clone()])
        .expect("multi-block range");
    let verified_replay = TlBridgeStateEngine::verify_complete_replay(
        &initial_snapshot,
        &[blk_101.clone(), blk_102.clone(), blk_103.clone()],
        &multi_out.statement,
    )
    .expect("independent complete replay succeeds");
    assert_eq!(
        verified_replay.current_root(),
        multi_out.statement.next_root
    );

    // Adversarial TLSTATE01 arm 1: omitted burn with genuine tx_merkle_root -> REJECTED!
    let mut omitted_burn = blk_102.clone();
    omitted_burn.transactions.pop(); // drop ExitBurn while keeping block's tx_merkle_root
    assert_eq!(
        TlBridgeStateEngine::verify_complete_replay(
            &initial_snapshot,
            &[blk_101.clone(), omitted_burn, blk_103.clone()],
            &multi_out.statement,
        ),
        Err(NearBridgeError::BlockTxMerkleMismatch)
    );

    // Adversarial TLSTATE01 arm 2: omitted burn even with recomputed tx_merkle_root -> statement mismatch!
    let mut omitted_burn_rehashed = blk_102.clone();
    omitted_burn_rehashed.transactions.pop();
    omitted_burn_rehashed.tx_merkle_root =
        compute_block_tx_merkle_root(&domain_id, &omitted_burn_rehashed.transactions);
    assert!(TlBridgeStateEngine::verify_complete_replay(
        &initial_snapshot,
        &[blk_101.clone(), omitted_burn_rehashed],
        &multi_out.statement,
    )
    .is_err());

    // Adversarial TLSTATE01 arm 3: reordered transactions (ExitBurn before Transfer) -> REJECTED!
    let mut reordered = blk_102.clone();
    reordered.transactions.reverse();
    assert_eq!(
        TlBridgeStateEngine::verify_complete_replay(
            &initial_snapshot,
            &[blk_101.clone(), reordered.clone(), blk_103.clone()],
            &multi_out.statement,
        ),
        Err(NearBridgeError::BlockTxMerkleMismatch)
    );
    // Even if reordered block has a recomputed tx_merkle_root, Carol has 0 balance before transfer -> Ledger rejects!
    reordered.tx_merkle_root = compute_block_tx_merkle_root(&domain_id, &reordered.transactions);
    assert!(matches!(
        TlBridgeStateEngine::verify_complete_replay(
            &initial_snapshot,
            &[blk_101.clone(), reordered],
            &multi_out.statement,
        ),
        Err(NearBridgeError::Ledger(_))
    ));

    // Rollback / Bitcoin reorg recovery: roll back engine from height 103 to height 101!
    engine.rollback_to_height(101).expect("rollback to 101");
    assert_eq!(engine.tip_height(), 101);
    assert_eq!(engine.burned(), 0);
    assert_eq!(engine.paid(), 0);
    assert_eq!(engine.exits().len(), 0);
    assert_eq!(engine.balance_of(&alice), 10_000_000);
    assert_eq!(engine.balance_of(&carol), 0);

    // Apply winning fork block 102' (Bob transfers 4M to Dave, Dave burns 1M to `dave.testnet`).
    let fork_txs = vec![
        TlBridgeTx::Transfer {
            txid: TxId::from_bytes(h(0xc1)),
            from: bob,
            to: dave,
            amount: 4_000_000,
        },
        TlBridgeTx::ExitBurn {
            txid: TxId::from_bytes(h(0xc2)),
            holder: dave,
            near_dest: "dave.testnet".to_owned(),
            amount: 1_000_000,
        },
    ];
    let fork_102 = TlBridgeBlock {
        height: 102,
        parent_block_hash: h(0xa1),
        block_hash: h(0xd2),
        tx_merkle_root: compute_block_tx_merkle_root(&domain_id, &fork_txs),
        transactions: fork_txs,
    };
    let fork_out = engine
        .finalize_block_transition(std::slice::from_ref(&fork_102))
        .expect("winning fork 102'");
    assert_eq!(fork_out.statement.burned, 1_000_000);
    assert_eq!(engine.balance_of(&bob), 4_000_000);
    assert_eq!(engine.balance_of(&dave), 3_000_000);
    verify_tlexit01_proof(&domain_id, &fork_out.exit_proofs[0], &fork_out.statement)
        .expect("winning fork exit proof verified");

    // Verify rolled-back engine matches a pristine engine running the winning branch byte-for-byte!
    let mut pristine_winning = initial_snapshot;
    pristine_winning
        .finalize_block_transition(std::slice::from_ref(&blk_101))
        .unwrap();
    let pristine_fork_out = pristine_winning
        .finalize_block_transition(std::slice::from_ref(&fork_102))
        .unwrap();
    assert_eq!(fork_out.statement_wire, pristine_fork_out.statement_wire);
    assert_eq!(fork_out.bitcoin_packet, pristine_fork_out.bitcoin_packet);
    assert_eq!(engine.current_root(), pristine_winning.current_root());
}

// ============================================================================
// Zero-crate Base58 / Base64 / NEAR RPC JSON Fixture Decoders (Tests 8 & 9)
// ============================================================================

fn base58_decode(s: &str) -> Vec<u8> {
    const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    assert!(!s.is_empty(), "empty base58 string");
    let mut table = [0xffu8; 128];
    for (idx, &ch) in ALPHABET.iter().enumerate() {
        table[usize::from(ch)] = idx as u8;
    }
    let mut acc: Vec<u8> = Vec::new();
    for &b in s.as_bytes() {
        assert!(
            b < 128 && table[usize::from(b)] != 0xff,
            "invalid base58 byte: {b}"
        );
        let mut carry = u32::from(table[usize::from(b)]);
        for slot in &mut acc {
            carry += u32::from(*slot) * 58;
            *slot = (carry & 0xff) as u8;
            carry >>= 8;
        }
        while carry > 0 {
            acc.push((carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    let leading_zeros = s.bytes().take_while(|&b| b == b'1').count();
    let mut out = vec![0u8; leading_zeros + acc.len()];
    for (i, &b) in acc.iter().rev().enumerate() {
        out[leading_zeros + i] = b;
    }
    out
}

fn b58_32(s: &str) -> [u8; 32] {
    base58_decode(s)
        .try_into()
        .unwrap_or_else(|v: Vec<u8>| panic!("expected 32-byte base58, got {} bytes", v.len()))
}

fn b58_64(s: &str) -> [u8; 64] {
    base58_decode(s)
        .try_into()
        .unwrap_or_else(|v: Vec<u8>| panic!("expected 64-byte base58, got {} bytes", v.len()))
}

fn base64_decode(s: &str) -> Vec<u8> {
    if s.is_empty() {
        return Vec::new();
    }
    let bytes = s.as_bytes();
    assert_eq!(bytes.len() % 4, 0, "base64 length must be a multiple of 4");
    let decode_char = |b: u8| -> u8 {
        match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("invalid base64 byte: {b}"),
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        assert!(pad <= 2 && (pad == 0 || is_last), "invalid base64 padding");
        let a = u32::from(decode_char(chunk[0]));
        let b = u32::from(decode_char(chunk[1]));
        out.push(((a << 2) | (b >> 4)) as u8);
        if pad < 2 {
            let c = u32::from(decode_char(chunk[2]));
            out.push((((b & 0x0f) << 4) | (c >> 2)) as u8);
            if pad == 0 {
                let d = u32::from(decode_char(chunk[3]));
                out.push((((c & 0x03) << 6) | d) as u8);
            }
        }
    }
    out
}

fn json_is_null(v: &RpcValue) -> bool {
    v.as_json().trim() == "null"
}

fn json_opt(v: &RpcValue, key: &str) -> Option<RpcValue> {
    v.field(key)
        .unwrap_or_else(|e| panic!("failed to access json field `{key}`: {e}"))
        .filter(|inner| !json_is_null(inner))
}

fn json_req(v: &RpcValue, key: &str) -> RpcValue {
    json_opt(v, key).unwrap_or_else(|| panic!("missing required json field `{key}`"))
}

fn json_str(v: &RpcValue, key: &str) -> String {
    json_req(v, key)
        .as_string()
        .unwrap_or_else(|e| panic!("field `{key}` is not a JSON string: {e}"))
}

fn json_u64_val(v: &RpcValue) -> u64 {
    let raw = v.as_json().trim();
    if raw.starts_with('"') {
        v.as_string()
            .expect("quoted decimal u64")
            .parse::<u64>()
            .expect("valid decimal u64")
    } else {
        v.as_u64().expect("valid numeric u64")
    }
}

fn json_u64(v: &RpcValue, key: &str) -> u64 {
    json_u64_val(&json_req(v, key))
}

fn json_u128(v: &RpcValue, key: &str) -> u128 {
    let val = json_req(v, key);
    let raw = val.as_json().trim();
    if raw.starts_with('"') {
        val.as_string()
            .expect("quoted decimal u128")
            .parse::<u128>()
            .expect("valid decimal u128")
    } else {
        raw.parse::<u128>().expect("valid numeric u128")
    }
}

fn json_arr(v: &RpcValue, key: &str) -> Vec<RpcValue> {
    json_req(v, key)
        .as_array()
        .unwrap_or_else(|e| panic!("field `{key}` is not a JSON array: {e}"))
}

fn parse_near_public_key(s: &str) -> NearPublicKey {
    if let Some(rest) = s.strip_prefix("ed25519:") {
        NearPublicKey::Ed25519(b58_32(rest))
    } else if let Some(rest) = s.strip_prefix("secp256k1:") {
        NearPublicKey::Secp256k1(b58_64(rest))
    } else {
        panic!("unsupported NEAR public key prefix: {s}");
    }
}

/// Decodes a NEAR JSON-RPC `ValidatorStakeView` using protocol 88/89 versioned BP hash encoding
/// (`NearValidatorStake::V2`, which writes the `0u8` enum discriminant before the fields).
fn parse_near_validator_v2(v: &RpcValue) -> NearValidatorStake {
    NearValidatorStake::V2 {
        account_id: json_str(v, "account_id"),
        public_key: parse_near_public_key(&json_str(v, "public_key")),
        stake: json_u128(v, "stake"),
    }
}

fn parse_near_inner_lite(v: &RpcValue) -> NearBlockHeaderInnerLite {
    let timestamp = json_opt(v, "timestamp_nanosec")
        .map(|ts| json_u64_val(&ts))
        .unwrap_or_else(|| json_u64(v, "timestamp"));
    NearBlockHeaderInnerLite {
        height: json_u64(v, "height"),
        epoch_id: b58_32(&json_str(v, "epoch_id")),
        next_epoch_id: b58_32(&json_str(v, "next_epoch_id")),
        prev_state_root: b58_32(&json_str(v, "prev_state_root")),
        outcome_root: b58_32(&json_str(v, "outcome_root")),
        timestamp,
        next_bp_hash: b58_32(&json_str(v, "next_bp_hash")),
        block_merkle_root: b58_32(&json_str(v, "block_merkle_root")),
    }
}

fn parse_near_lc_block(
    raw: &RpcValue,
    current_epoch_bps_reveal: Option<Vec<NearValidatorStake>>,
) -> NearLightClientBlock {
    let inner_lite = parse_near_inner_lite(&json_req(raw, "inner_lite"));
    let next_bps = json_opt(raw, "next_bps").map(|arr_val| {
        arr_val
            .as_array()
            .expect("next_bps array")
            .iter()
            .map(parse_near_validator_v2)
            .collect()
    });
    let mut approvals = Vec::new();
    for (idx, item) in json_arr(raw, "approvals_after_next").iter().enumerate() {
        if json_is_null(item) {
            continue;
        }
        let sig_str = item.as_string().expect("approval signature string");
        let sig_b58 = sig_str
            .strip_prefix("ed25519:")
            .unwrap_or_else(|| panic!("expected ed25519 approval signature, got {sig_str}"));
        approvals.push(NearApproval {
            producer_index: idx,
            signature: b58_64(sig_b58),
        });
    }
    NearLightClientBlock {
        prev_block_hash: b58_32(&json_str(raw, "prev_block_hash")),
        next_block_inner_hash: b58_32(&json_str(raw, "next_block_inner_hash")),
        inner_lite,
        inner_rest_hash: b58_32(&json_str(raw, "inner_rest_hash")),
        next_bps,
        current_epoch_bps_reveal,
        approval_target_height: inner_lite.height + 2,
        approvals,
    }
}

fn parse_near_merkle_steps(items: &[RpcValue]) -> Vec<MerkleStep> {
    items
        .iter()
        .map(|step| {
            let direction = match json_str(step, "direction").as_str() {
                "Left" => MerkleDirection::Left,
                "Right" => MerkleDirection::Right,
                other => panic!("unknown NEAR Merkle direction: {other}"),
            };
            MerkleStep {
                direction,
                sibling: b58_32(&json_str(step, "hash")),
            }
        })
        .collect()
}

fn parse_near_outcome_proof(rpc_proof: &RpcValue) -> NearOutcomeProof {
    let op = json_req(rpc_proof, "outcome_proof");
    let o = json_req(&op, "outcome");
    let status_obj = json_req(&o, "status");
    let status = if let Some(sv) = json_opt(&status_obj, "SuccessValue") {
        NearOutcomeStatus::SuccessValue(base64_decode(
            &sv.as_string().expect("SuccessValue string"),
        ))
    } else if let Some(sr) = json_opt(&status_obj, "SuccessReceiptId") {
        NearOutcomeStatus::SuccessReceiptId(b58_32(
            &sr.as_string().expect("SuccessReceiptId string"),
        ))
    } else {
        panic!("unexpected NEAR outcome status: {}", status_obj.as_json());
    };
    let children = json_arr(&o, "receipt_ids")
        .iter()
        .map(|v| b58_32(&v.as_string().expect("receipt_id string")))
        .collect();
    let logs = json_arr(&o, "logs")
        .iter()
        .map(|v| v.as_string().expect("log string"))
        .collect();
    let outcome = NearExecutionOutcome {
        id: b58_32(&json_str(&op, "id")),
        executor: json_str(&o, "executor_id"),
        children,
        gas_burnt: json_u64(&o, "gas_burnt"),
        tokens_burnt: json_u128(&o, "tokens_burnt"),
        status,
        logs,
    };
    let bhl = json_req(rpc_proof, "block_header_lite");
    let header = NearOutcomeBlockHeader {
        prev_block_hash: b58_32(&json_str(&bhl, "prev_block_hash")),
        inner_lite: parse_near_inner_lite(&json_req(&bhl, "inner_lite")),
        inner_rest_hash: b58_32(&json_str(&bhl, "inner_rest_hash")),
    };
    NearOutcomeProof {
        outcome,
        outcome_path: parse_near_merkle_steps(&json_arr(&op, "proof")),
        shard_path: parse_near_merkle_steps(&json_arr(rpc_proof, "outcome_root_proof")),
        header,
        block_hash: b58_32(&json_str(&op, "block_hash")),
        block_path: parse_near_merkle_steps(&json_arr(rpc_proof, "block_proof")),
    }
}

fn parse_deposit_msg_script_hash(msg: &str, expected_domain_hex: &str) -> [u8; 32] {
    let parts: Vec<&str> = msg.split(':').collect();
    assert!(
        parts.len() >= 4 && parts[0] == "ZTB_DEPOSIT_MSG_V1",
        "unexpected deposit msg format: {msg}"
    );
    assert_eq!(parts[1], expected_domain_hex, "deposit msg domain mismatch");
    hex_32(parts[2])
}

fn parse_candidate_log_sequence(log: &str, expected_domain_hex: &str) -> u64 {
    let parts: Vec<&str> = log.split(':').collect();
    assert_eq!(parts.len(), 7, "unexpected ZTB_DEPOSIT_V1 log: {log}");
    assert_eq!(parts[0], "ZTB_DEPOSIT_V1");
    assert_eq!(parts[1], expected_domain_hex);
    parts[2].parse::<u64>().expect("candidate sequence u64")
}

// ============================================================================
// 8. Live NEAR Testnet Protocol-89 Headers (`NEARHEAD01` Cross-Artifact Proof)
// ============================================================================

#[test]
fn live_near_testnet_protocol89_headers_verified_in_rust_nearhead01() {
    let vector_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("research/near-zk-bridge/nearhead01/vectors/testnet_epochs.json");
    let raw_text = fs::read_to_string(&vector_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", vector_path.display()));
    let root = RpcValue::parse(&raw_text).expect("valid testnet_epochs.json");
    assert_eq!(json_str(&root, "chain_id"), "testnet");
    assert_eq!(json_u64(&root, "protocol_version"), 89);

    let entries = json_arr(&root, "light_client_blocks");
    assert_eq!(
        entries.len(),
        8,
        "expected 8 real NEAR testnet LightClientBlockViews"
    );

    let mut blocks: Vec<NearLightClientBlock> = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        let expected_hash = b58_32(&json_str(entry, "rpc_block_hash"));
        let raw_lcb = json_req(entry, "raw");
        let lcb = parse_near_lc_block(&raw_lcb, None);
        assert_eq!(
            lcb.compute_block_hash(),
            expected_hash,
            "block[{idx}] computed block hash must match live NEAR RPC hash"
        );
        let next_bps = lcb
            .next_bps
            .as_ref()
            .expect("every testnet vector block carries next_bps");
        assert_eq!(
            compute_next_bp_hash(next_bps),
            lcb.inner_lite.next_bp_hash,
            "block[{idx}] versioned V2 next_bp_hash must match inner_lite.next_bp_hash"
        );
        blocks.push(lcb);
    }

    // Initialize NearLightClient at checkpoint block [0]. Block [1] enters block [0].next_epoch_id
    // and is signed by block [0].next_bps (passed as `current_epoch_bps_reveal` on block [1]).
    let b0 = &blocks[0];
    let b0_hash = b0.compute_block_hash();
    let b0_next_bps = b0.next_bps.clone().expect("block [0] next_bps");
    let mut lc = NearLightClient::new(
        b0_hash,
        b0.inner_lite.epoch_id,
        b0.inner_lite.next_epoch_id,
        b0.inner_lite.height,
        b0.inner_lite.outcome_root,
        b0.inner_lite.block_merkle_root,
        b0_next_bps.clone(),
        b0.inner_lite.next_bp_hash,
    )
    .expect("initialize checkpoint NearLightClient at block [0]");

    let mut epoch_handoffs = 0usize;
    let mut intra_epoch_advances = 0usize;
    let mut verified_signatures = 0usize;
    let mut lc_before_b2: Option<NearLightClient> = None;

    for (idx, orig_block) in blocks.iter().enumerate().skip(1) {
        if idx == 2 {
            lc_before_b2 = Some(lc.clone());
        }
        let mut block = orig_block.clone();
        if idx == 1 {
            block.current_epoch_bps_reveal = Some(b0_next_bps.clone());
        }
        let prev_epoch = lc.epoch_id();
        let auth = lc
            .verify_and_apply_header(&block)
            .unwrap_or_else(|e| panic!("real testnet block[{idx}] failed: {e:?}"));
        assert_eq!(auth.block_hash, block.compute_block_hash());
        assert_eq!(auth.height, block.inner_lite.height);
        if auth.epoch_id != prev_epoch {
            epoch_handoffs += 1;
        } else {
            intra_epoch_advances += 1;
        }
        verified_signatures += block.approvals.len();
    }

    assert_eq!(epoch_handoffs, 3, "expected 3 real cross-epoch hand-offs");
    assert_eq!(
        intra_epoch_advances, 4,
        "expected 4 real intra-epoch advances"
    );
    assert_eq!(
        verified_signatures, 122,
        "expected 122 real NEAR testnet Ed25519 signatures verified in pure zero-crate Rust"
    );
    assert_eq!(lc.head_height(), blocks[7].inner_lite.height);
    assert_eq!(lc.head_hash(), blocks[7].compute_block_hash());

    // Real-data adversarial mutations against real testnet block [2] (66.68% signed stake,
    // right on the >2/3 BFT finality boundary!).
    let lc_b2_base = lc_before_b2.expect("captured state before block [2]");

    // 1. Dropping 1 real approval from block [2] -> InsufficientFinalityStake.
    let mut dropped_approval = blocks[2].clone();
    assert!(dropped_approval.approvals.pop().is_some());
    assert!(matches!(
        lc_b2_base
            .clone()
            .verify_and_apply_header(&dropped_approval),
        Err(NearBridgeError::InsufficientFinalityStake { .. })
    ));

    // 2. Flipping 1 bit in a real Ed25519 signature -> InvalidApprovalSignature.
    let mut bad_sig = blocks[2].clone();
    bad_sig.approvals[0].signature[0] ^= 0x01;
    assert_eq!(
        lc_b2_base.clone().verify_and_apply_header(&bad_sig),
        Err(NearBridgeError::InvalidApprovalSignature)
    );

    // 3. Mutating next_bp_hash by 1 byte -> NextBpHashMismatch.
    let mut bad_bp_hash = blocks[2].clone();
    bad_bp_hash.inner_lite.next_bp_hash[0] ^= 0x01;
    assert_eq!(
        lc_b2_base.clone().verify_and_apply_header(&bad_bp_hash),
        Err(NearBridgeError::NextBpHashMismatch)
    );

    println!(
        "[TEST 8] Verified 8 real NEAR testnet protocol-89 blocks \
         ({epoch_handoffs} epoch hand-offs, {intra_epoch_advances} intra-epoch advances, \
         {verified_signatures} real Ed25519 signatures) + 3 real-data adversarial rejections"
    );
}

// ============================================================================
// 9. Live `neard 2.14.0` Sandbox Deposit -> TradeLayer Mint/Burn -> `TLEXIT01`
// ============================================================================

#[test]
fn live_neard_sandbox_deposit_to_tradelayer_mint_burn_and_tlexit01() {
    let input_path = match std::env::var("ZTB_LIVE_ROUNDTRIP_INPUT") {
        Ok(val) if !val.trim().is_empty() => PathBuf::from(val),
        _ => Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("research/near-zk-bridge/sandbox/artifacts/live_deposit_bundle.json"),
    };
    let raw_text = fs::read_to_string(&input_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", input_path.display()));
    let bundle = RpcValue::parse(&raw_text).expect("valid live_deposit_bundle.json");

    let runtime = json_req(&bundle, "runtime");
    let pins = json_req(&bundle, "pins");
    let deposit = json_req(&bundle, "deposit");
    let lc_head_meta = json_req(&bundle, "light_client_head");
    let raw_rpc = json_req(&bundle, "raw_rpc");

    // 1. Parse domain pins (supporting both full round-trip pins and baseline sandbox bundle).
    let expected_domain_id = hex_32(&json_str(&pins, "domain_hex"));
    let token_account = json_str(&pins, "token_account");
    let vault_account = json_str(&pins, "vault_account");
    let usdc_wasm_sha256 = json_opt(&pins, "usdc_wasm_sha256")
        .map(|v| hex_32(&v.as_string().expect("usdc_wasm_sha256")))
        .unwrap_or_else(|| h(0x63));
    let vault_wasm_sha256 = json_opt(&pins, "vault_wasm_sha256")
        .map(|v| hex_32(&v.as_string().expect("vault_wasm_sha256")))
        .unwrap_or_else(|| h(0x62));

    let near_genesis = json_opt(&pins, "near_genesis_hex")
        .map(|v| hex_32(&v.as_string().expect("near_genesis_hex")))
        .or_else(|| {
            json_opt(&runtime, "genesis_block_hash_hex")
                .map(|v| hex_32(&v.as_string().expect("genesis_block_hash_hex")))
        })
        .unwrap_or_else(|| b58_32(&json_str(&runtime, "genesis_block_hash_b58")));
    let btc_genesis = json_opt(&pins, "btc_genesis_hex")
        .map(|v| hex_32(&v.as_string().expect("btc_genesis_hex")))
        .unwrap_or_else(|| tagged_sha256("ZTB/SANDBOX/BTC-GENESIS/V1", &[b"regtest-genesis"]));
    let activation = json_opt(&pins, "activation_hex")
        .map(|v| hex_32(&v.as_string().expect("activation_hex")))
        .unwrap_or_else(|| tagged_sha256("ZTB/SANDBOX/ACTIVATION/V1", &[b"pilot-sandbox"]));
    let policy_digest = json_opt(&pins, "policy_hex")
        .map(|v| hex_32(&v.as_string().expect("policy_hex")))
        .unwrap_or_else(|| {
            tagged_sha256(
                "ZTB/SANDBOX/POLICY/V1",
                &[&usdc_wasm_sha256, &vault_wasm_sha256],
            )
        });
    let property_u32 = json_opt(&pins, "property")
        .map(|v| u32::try_from(json_u64_val(&v)).expect("property u32"))
        .unwrap_or(77);
    let activation_block_hash = json_opt(&pins, "activation_block_hash_hex")
        .map(|v| hex_32(&v.as_string().expect("activation_block_hash_hex")))
        .unwrap_or_else(|| h(0xa0));
    let activation_height = json_opt(&pins, "activation_height")
        .map(|v| json_u64_val(&v))
        .unwrap_or(100);

    let policy = BridgeDomainPolicy::with_explicit_policy_digest(
        near_genesis,
        btc_genesis,
        activation,
        policy_digest,
        token_account.clone(),
        vault_account.clone(),
        property_u32,
        h(5),
        h(0x61),
        vault_wasm_sha256,
        usdc_wasm_sha256,
        10,
        2,
        BTreeSet::from([h(0xa1), h(0xa2), h(0xa3)]),
        15_000_000,
        100,
    )
    .expect("valid live sandbox BridgeDomainPolicy");
    let domain_id = policy.domain_id().expect("derive domain_id");
    assert_eq!(
        domain_id, expected_domain_id,
        "Rust TLBRIDGE/DOMAIN/V1 digest must match live neard sandbox domain_hex"
    );

    // 2. Authenticate the live `neard 2.14.0` sandbox light client.
    let expected_head_hash = b58_32(&json_str(&lc_head_meta, "block_hash_b58"));
    let expected_head_height = json_u64(&lc_head_meta, "block_height");
    let expected_head_merkle_root = b58_32(&json_str(&lc_head_meta, "block_merkle_root_b58"));

    let (lc, lc_updates_verified, lc_sigs_verified) = if let Some(chain) =
        json_opt(&raw_rpc, "light_client_chain")
    {
        let chain_genesis_hash = b58_32(&json_str(&chain, "genesis_block_hash_b58"));
        let genesis_validators: Vec<NearValidatorStake> = json_arr(&chain, "genesis_validators")
            .iter()
            .map(parse_near_validator_v2)
            .collect();
        let raw_updates = json_arr(&chain, "updates");
        assert!(
            !raw_updates.is_empty(),
            "light_client_chain.updates must be non-empty"
        );
        let mut updates: Vec<NearLightClientBlock> = raw_updates
            .iter()
            .map(|item| {
                let view = json_opt(item, "raw")
                    .or_else(|| json_opt(item, "result"))
                    .unwrap_or_else(|| item.clone());
                parse_near_lc_block(&view, None)
            })
            .collect();

        let genesis_height = json_opt(&chain, "genesis_height")
            .map(|v| json_u64_val(&v))
            .unwrap_or(0);
        let genesis_epoch_id = json_opt(&chain, "genesis_epoch_id_b58")
            .map(|v| b58_32(&v.as_string().expect("genesis_epoch_id_b58")))
            .unwrap_or([0u8; 32]);
        let genesis_next_epoch_id = json_opt(&chain, "genesis_next_epoch_id_b58")
            .map(|v| b58_32(&v.as_string().expect("genesis_next_epoch_id_b58")))
            .unwrap_or(chain_genesis_hash);
        let genesis_outcome_root = json_opt(&chain, "genesis_outcome_root_b58")
            .map(|v| b58_32(&v.as_string().expect("genesis_outcome_root_b58")))
            .unwrap_or([0u8; 32]);
        let genesis_block_merkle_root = json_opt(&chain, "genesis_block_merkle_root_b58")
            .map(|v| b58_32(&v.as_string().expect("genesis_block_merkle_root_b58")))
            .unwrap_or([0u8; 32]);
        let genesis_next_bp_hash = json_opt(&chain, "genesis_next_bp_hash_b58")
            .map(|v| b58_32(&v.as_string().expect("genesis_next_bp_hash_b58")))
            .unwrap_or_else(|| {
                if updates[0].inner_lite.epoch_id == genesis_epoch_id {
                    updates[0].inner_lite.next_bp_hash
                } else {
                    compute_next_bp_hash(&genesis_validators)
                }
            });
        if updates[0].inner_lite.epoch_id == genesis_next_epoch_id {
            updates[0].current_epoch_bps_reveal = Some(genesis_validators.clone());
        }

        let mut chain_lc = NearLightClient::new(
            chain_genesis_hash,
            genesis_epoch_id,
            genesis_next_epoch_id,
            genesis_height,
            genesis_outcome_root,
            genesis_block_merkle_root,
            genesis_validators,
            genesis_next_bp_hash,
        )
        .expect("init genesis NearLightClient from light_client_chain");

        let mut sigs = 0usize;
        for (idx, upd) in updates.iter().enumerate() {
            if let Some(ref nbps) = upd.next_bps {
                assert_eq!(
                    compute_next_bp_hash(nbps),
                    upd.inner_lite.next_bp_hash,
                    "light_client_chain update[{idx}] next_bp_hash mismatch"
                );
            }
            chain_lc
                .verify_and_apply_header(upd)
                .unwrap_or_else(|e| panic!("light_client_chain update[{idx}] failed: {e:?}"));
            sigs += upd.approvals.len();
        }
        let head = chain_lc
            .finalized_header(&expected_head_hash)
            .expect("light_client_chain must authenticate exact light_client_head");
        assert_eq!(head.height, expected_head_height);
        assert_eq!(head.block_merkle_root, expected_head_merkle_root);
        (chain_lc, updates.len(), sigs)
    } else {
        // Fallback for bundle without `light_client_chain`:
        // Verify real neard 2.14.0 Ed25519 signature on `next_light_client_block.result`,
        // then construct head NearLightClient at `light_client_head`.
        let nlc_wrap = json_req(&raw_rpc, "next_light_client_block");
        let nlc_raw = json_req(&nlc_wrap, "result");
        let nlc = parse_near_lc_block(&nlc_raw, None);
        let nlc_bps = nlc
            .next_bps
            .clone()
            .expect("next_light_client_block.result.next_bps");
        assert_eq!(
            compute_next_bp_hash(&nlc_bps),
            nlc.inner_lite.next_bp_hash,
            "neard 2.14.0 next_bp_hash must match versioned V2 ValidatorStake Borsh hash"
        );
        let mut genesis_lc = NearLightClient::new(
            near_genesis,
            nlc.inner_lite.epoch_id,
            nlc.inner_lite.next_epoch_id,
            0,
            [0u8; 32],
            [0u8; 32],
            nlc_bps.clone(),
            nlc.inner_lite.next_bp_hash,
        )
        .expect("init sandbox genesis NearLightClient");
        let auth_nlc = genesis_lc
            .verify_and_apply_header(&nlc)
            .expect("real neard 2.14.0 next_light_client_block Ed25519 signature verified");
        assert_eq!(auth_nlc.height, nlc.inner_lite.height);
        assert!(!nlc.approvals.is_empty());

        let head_blk = json_req(&raw_rpc, "light_client_head_block");
        let head_hdr = json_req(&head_blk, "header");
        let head_hash = b58_32(&json_str(&head_hdr, "hash"));
        assert_eq!(head_hash, expected_head_hash);
        let head_height = json_u64(&head_hdr, "height");
        assert_eq!(head_height, expected_head_height);
        let head_merkle_root = b58_32(&json_str(&head_hdr, "block_merkle_root"));
        assert_eq!(head_merkle_root, expected_head_merkle_root);
        let head_lc = NearLightClient::new(
            head_hash,
            b58_32(&json_str(&head_hdr, "epoch_id")),
            b58_32(&json_str(&head_hdr, "next_epoch_id")),
            head_height,
            b58_32(&json_str(&head_hdr, "outcome_root")),
            head_merkle_root,
            nlc_bps,
            b58_32(&json_str(&head_hdr, "next_bp_hash")),
        )
        .expect("init sandbox head NearLightClient");
        (head_lc, 1usize, nlc.approvals.len())
    };

    // 3. Parse ALL 3 real `neard 2.14.0` EXPERIMENTAL_light_client_proof entries + action receipts.
    let elcp = json_req(&raw_rpc, "experimental_light_client_proofs");
    let transfer_proof = parse_near_outcome_proof(&json_req(&elcp, "transfer"));
    let receiver_proof = parse_near_outcome_proof(&json_req(&elcp, "receiver"));
    let resolver_proof = parse_near_outcome_proof(&json_req(&elcp, "resolver"));

    let tx_status = json_req(&raw_rpc, "experimental_tx_status");
    let receipts = json_arr(&tx_status, "receipts");
    let find_receipt = |target_id: [u8; 32]| -> RpcValue {
        receipts
            .iter()
            .find(|r| b58_32(&json_str(r, "receipt_id")) == target_id)
            .cloned()
            .unwrap_or_else(|| panic!("missing receipt {}", hex_lower(&target_id)))
    };
    let extract_fn_call = |rcpt: &RpcValue| -> (String, RpcValue, RpcValue) {
        let receipt_obj = json_req(rcpt, "receipt");
        let action_obj = json_req(&receipt_obj, "Action");
        let actions = json_arr(&action_obj, "actions");
        assert_eq!(actions.len(), 1, "expected single FunctionCall action");
        let fc = json_req(&actions[0], "FunctionCall");
        let method = json_str(&fc, "method_name");
        let args_bytes = base64_decode(&json_str(&fc, "args"));
        let args_str = String::from_utf8(args_bytes).expect("utf8 FunctionCall args");
        let args_json = RpcValue::parse(&args_str).expect("valid JSON FunctionCall args");
        (method, args_json, action_obj)
    };

    let domain_hex_lower = hex_lower(&domain_id);

    let transfer_rcpt = find_receipt(transfer_proof.outcome.id);
    let (t_method, t_args, _t_action) = extract_fn_call(&transfer_rcpt);
    let t_sender = json_str(&transfer_rcpt, "predecessor_id");
    let t_script_hash = parse_deposit_msg_script_hash(&json_str(&t_args, "msg"), &domain_hex_lower);
    let transfer_action = NearTransferAction {
        id: transfer_proof.outcome.id,
        method: t_method,
        predecessor: t_sender.clone(),
        receiver: json_str(&transfer_rcpt, "receiver_id"),
        sender: t_sender,
        vault: json_str(&t_args, "receiver_id"),
        amount: json_u64(&t_args, "amount"),
        recipient_script_hash: t_script_hash,
    };

    let receiver_rcpt = find_receipt(receiver_proof.outcome.id);
    let (v_method, v_args, v_action) = extract_fn_call(&receiver_rcpt);
    let v_script_hash = parse_deposit_msg_script_hash(&json_str(&v_args, "msg"), &domain_hex_lower);
    let v_out_receivers = json_arr(&v_action, "output_data_receivers");
    assert!(
        !v_out_receivers.is_empty(),
        "ft_on_transfer must have output_data_receivers[0]"
    );
    let output_data_id = b58_32(&json_str(&v_out_receivers[0], "data_id"));
    let output_data_receiver = json_str(&v_out_receivers[0], "receiver_id");
    assert_eq!(
        receiver_proof.outcome.logs.len(),
        1,
        "vault ft_on_transfer must emit exactly 1 canonical candidate log"
    );
    let sequence = parse_candidate_log_sequence(&receiver_proof.outcome.logs[0], &domain_hex_lower);
    assert_eq!(sequence, json_u64(&deposit, "candidate_seq"));
    let receive_action = NearReceiveAction {
        id: receiver_proof.outcome.id,
        method: v_method,
        predecessor: json_str(&receiver_rcpt, "predecessor_id"),
        receiver: json_str(&receiver_rcpt, "receiver_id"),
        sender: json_str(&v_args, "sender_id"),
        amount: json_u64(&v_args, "amount"),
        recipient_script_hash: v_script_hash,
        sequence,
        output_data_id,
        output_data_receiver,
    };

    let resolver_rcpt = find_receipt(resolver_proof.outcome.id);
    let (r_method, r_args, r_action) = extract_fn_call(&resolver_rcpt);
    let r_input_data_ids = json_arr(&r_action, "input_data_ids");
    assert!(
        !r_input_data_ids.is_empty(),
        "ft_resolve_transfer must have input_data_ids[0]"
    );
    let input_data_id = b58_32(&r_input_data_ids[0].as_string().expect("input_data_id"));
    let resolve_action = NearResolveAction {
        id: resolver_proof.outcome.id,
        method: r_method,
        predecessor: json_str(&resolver_rcpt, "predecessor_id"),
        receiver: json_str(&resolver_rcpt, "receiver_id"),
        sender: json_str(&r_args, "sender_id"),
        vault: json_str(&r_args, "receiver_id"),
        amount: json_u64(&r_args, "amount"),
        recipient_script_hash: t_script_hash,
        input_data_id,
    };

    assert_ne!(output_data_id, transfer_proof.outcome.id);
    assert_ne!(output_data_id, receiver_proof.outcome.id);
    assert_ne!(output_data_id, resolver_proof.outcome.id);
    let receiver_success_value = match &receiver_proof.outcome.status {
        NearOutcomeStatus::SuccessValue(v) => v.clone(),
        other => panic!("expected SuccessValue on receiver outcome, got {other:?}"),
    };
    let data_receipt = NearDataReceipt {
        id: output_data_id,
        predecessor: vault_account.clone(),
        receiver: token_account.clone(),
        data_id: output_data_id,
        data: receiver_success_value,
    };

    let deposit_proof = NearPay01DepositProof {
        authenticated_head_hash: expected_head_hash,
        transfer: transfer_proof,
        receiver: receiver_proof,
        resolver: resolver_proof,
        transfer_action,
        receive_action,
        resolve_action,
        data_receipt,
    };

    // 4. Verify live `neard 2.14.0` deposit proof via native zero-crate `verify_nearpay01_deposit`.
    let verified = verify_nearpay01_deposit(
        &lc,
        &domain_id,
        &token_account,
        &vault_account,
        &deposit_proof,
    )
    .expect("live neard 2.14.0 NEARPAY01 deposit proof must verify");
    assert_eq!(verified.retained_amount, 5_000_000);
    assert_eq!(verified.sender, "alice.test.near");
    assert_eq!(verified.sequence, 1);
    assert_eq!(
        verified.recipient_script_hash,
        hex_32(&json_str(&deposit, "recipient_script_hash"))
    );

    // 5. Execute REAL 2-block `TLSTATE01` complete-replay sequence on `TlBridgeStateEngine`.
    let program_id = policy.initial_program;
    let prop = PropertyId::try_from(property_u32).expect("valid property id");
    let key_digest = h(6);
    let dom = BridgeDomainState::new(policy, lc.head_hash(), activation_height)
        .expect("init BridgeDomainState");
    let mut engine = TlBridgeStateEngine::new(
        dom,
        lc,
        key_digest,
        activation_block_hash,
        activation_height,
    )
    .expect("init TlBridgeStateEngine");
    let init_root = engine.current_root();
    let initial_snapshot = engine.clone();

    let alice = verified.recipient_script_hash;
    let bob = tagged_sha256("HOLDER", &[b"bob"]);
    let alice_account = script_hash_account(&alice);

    let blk101_height = activation_height + 1;
    let blk102_height = activation_height + 2;
    let blk101_hash = tagged_sha256(
        "ZTB/LIVE-ROUNDTRIP/BLK/V1",
        &[&domain_id, &blk101_height.to_le_bytes()],
    );
    let blk102_hash = tagged_sha256(
        "ZTB/LIVE-ROUNDTRIP/BLK/V1",
        &[&domain_id, &blk102_height.to_le_bytes()],
    );

    let dep_txid = TxId::from_bytes(tagged_sha256(
        "ZTB/LIVE-ROUNDTRIP/TX/V1",
        &[&domain_id, b"deposit-1"],
    ));
    let xfer_txid = TxId::from_bytes(tagged_sha256(
        "ZTB/LIVE-ROUNDTRIP/TX/V1",
        &[&domain_id, b"transfer-1"],
    ));
    let burn_txid = TxId::from_bytes(tagged_sha256(
        "ZTB/LIVE-ROUNDTRIP/TX/V1",
        &[&domain_id, b"exit-burn-1"],
    ));

    // Block 101: live Deposit mint of 5_000_000 TL-USDC to Alice.
    let txs_101 = vec![TlBridgeTx::Deposit {
        txid: dep_txid,
        program_id,
        proof: Box::new(deposit_proof.clone()),
    }];
    let blk_101 = TlBridgeBlock {
        height: blk101_height,
        parent_block_hash: activation_block_hash,
        block_hash: blk101_hash,
        tx_merkle_root: compute_block_tx_merkle_root(&domain_id, &txs_101),
        transactions: txs_101,
    };

    // Check intermediate Block 101 mint state on a probe clone before full 2-block range commit.
    {
        let mut after_101 = engine.clone();
        let out_101 = after_101
            .finalize_block_transition(std::slice::from_ref(&blk_101))
            .expect("block 101 live deposit mint");
        assert_eq!(
            after_101.ledger().available_atoms(prop, &alice_account),
            5_000_000
        );
        assert_eq!(after_101.deposited(), 5_000_000);
        assert_eq!(after_101.minted(), 5_000_000);
        assert_eq!(out_101.statement.deposited, 5_000_000);
        assert_eq!(out_101.statement.minted, 5_000_000);
    }

    // Block 102: Alice transfers 2_000_000 to Bob + Bob burns 2_000_000 to `bob.test.near`.
    let txs_102 = vec![
        TlBridgeTx::Transfer {
            txid: xfer_txid,
            from: alice,
            to: bob,
            amount: 2_000_000,
        },
        TlBridgeTx::ExitBurn {
            txid: burn_txid,
            holder: bob,
            near_dest: "bob.test.near".to_owned(),
            amount: 2_000_000,
        },
    ];
    let blk_102 = TlBridgeBlock {
        height: blk102_height,
        parent_block_hash: blk101_hash,
        block_hash: blk102_hash,
        tx_merkle_root: compute_block_tx_merkle_root(&domain_id, &txs_102),
        transactions: txs_102,
    };

    let out = engine
        .finalize_block_transition(&[blk_101.clone(), blk_102.clone()])
        .expect("finalize 2-block live range");
    assert_eq!(out.statement_wire.len(), TLSTMT02_LEN);
    assert_eq!(out.bitcoin_packet.len(), TLBRDG02_LEN);
    assert_eq!(out.statement.previous_root, init_root);
    assert_eq!(out.statement.deposited, 5_000_000);
    assert_eq!(out.statement.minted, 5_000_000);
    assert_eq!(out.statement.burned, 2_000_000);
    assert_eq!(out.statement.paid, 0);
    assert_eq!(out.statement.deposit_count, 1);
    assert_eq!(out.statement.exit_count, 1);
    assert_eq!(out.exit_proofs.len(), 1);
    assert_eq!(engine.balance_of(&alice), 3_000_000);
    assert_eq!(engine.balance_of(&bob), 0);
    let total_supply = engine
        .ledger()
        .property(prop)
        .expect("bridge property exists")
        .total_supply_atoms;
    assert_eq!(total_supply, 3_000_000);
    engine
        .ledger()
        .verify_conservation()
        .expect("ledger conservation");

    // 6. Independently verify complete replay and 16-sibling TLEXIT01 proof.
    let replayed = TlBridgeStateEngine::verify_complete_replay(
        &initial_snapshot,
        &[blk_101.clone(), blk_102.clone()],
        &out.statement,
    )
    .expect("independent complete replay verified");
    assert_eq!(replayed.current_root(), out.statement.next_root);

    let exit_proof = &out.exit_proofs[0];
    assert_eq!(exit_proof.near_dest, "bob.test.near");
    assert_eq!(exit_proof.amount, 2_000_000);
    assert_eq!(exit_proof.exit_index, 0);
    assert_eq!(exit_proof.siblings.len(), 16);
    assert_eq!(exit_proof.exit_id, derive_exit_id(&domain_id, burn_txid));
    verify_tlexit01_proof(&domain_id, exit_proof, &out.statement)
        .expect("16-sibling TLEXIT01 proof verified against TLSTMT02");

    // 7. Adversarial omitted-burn tampering on Block 102 -> REJECTED!
    let mut omitted_burn = blk_102.clone();
    omitted_burn.transactions.pop();
    assert_eq!(
        TlBridgeStateEngine::verify_complete_replay(
            &initial_snapshot,
            &[blk_101.clone(), omitted_burn.clone()],
            &out.statement,
        ),
        Err(NearBridgeError::BlockTxMerkleMismatch)
    );
    omitted_burn.tx_merkle_root =
        compute_block_tx_merkle_root(&domain_id, &omitted_burn.transactions);
    assert_eq!(
        TlBridgeStateEngine::verify_complete_replay(
            &initial_snapshot,
            &[blk_101, omitted_burn],
            &out.statement,
        ),
        Err(NearBridgeError::ReplayStatementMismatch)
    );

    // 8. W4 constrained verifier upgrade (`propose_upgrade` + `activate_upgrade`), then replay
    //    the exact same live `neard 2.14.0` deposit proof under the new program -> EventAlreadyConsumed!
    let next_program = h(0x19);
    let cert = MigrationCert {
        prev_program: program_id,
        next_program,
        nullifier_root: engine.domain().nullifier_root(),
        consumed_count: engine.domain().consumed_events().len() as u64,
        lc_head_hash: engine.domain().lc_head_hash(),
        statement_version: engine.domain().statement_version() + 1,
        circuit_build_digest: h(0x88),
    };
    engine
        .domain_mut()
        .propose_upgrade(blk102_height, &[h(0xa1), h(0xa2)], cert)
        .expect("propose W4 constrained verifier upgrade");
    assert!(matches!(
        engine.activate_domain_upgrade(blk102_height + 9),
        Err(NearBridgeError::Domain(
            BridgeDomainError::UpgradeDelayNotElapsed { .. }
        ))
    ));
    engine
        .activate_domain_upgrade(blk102_height + 10)
        .expect("activate W4 constrained verifier upgrade");
    assert_eq!(engine.domain().active_program(), Some(next_program));
    assert_eq!(engine.domain().verifier_epoch(), 2);

    assert_eq!(
        engine.apply_authenticated_deposit(
            blk102_height + 11,
            next_program,
            TxId::from_bytes(h(0xe9)),
            &deposit_proof,
        ),
        Err(NearBridgeError::Domain(
            BridgeDomainError::EventAlreadyConsumed
        ))
    );
    assert_eq!(
        engine.apply_authenticated_deposit(
            blk102_height + 11,
            program_id,
            TxId::from_bytes(h(0xea)),
            &deposit_proof,
        ),
        Err(NearBridgeError::Domain(BridgeDomainError::RetiredProgram))
    );

    // 9. Build (and validate) canonical round-trip output JSON; write if ZTB_LIVE_ROUNDTRIP_OUTPUT set.
    let siblings_json: Vec<String> = exit_proof
        .siblings
        .iter()
        .map(|s| format!("      \"{}\"", hex_lower(s)))
        .collect();
    let output_json = format!(
        "{{\n  \"domain_hex\": \"{}\",\n  \"init_root_hex\": \"{}\",\n  \"statement_wire_hex\": \"{}\",\n  \"statement_digest_hex\": \"{}\",\n  \"bitcoin_packet_hex\": \"{}\",\n  \"previous_root_hex\": \"{}\",\n  \"next_root_hex\": \"{}\",\n  \"exit_root_hex\": \"{}\",\n  \"exit_count\": {},\n  \"deposited\": \"{}\",\n  \"minted\": \"{}\",\n  \"burned\": \"{}\",\n  \"paid\": \"{}\",\n  \"tl_balances\": {{ \"alice\": \"{}\", \"bob\": \"{}\", \"total_supply\": \"{}\" }},\n  \"deposit_id_hex\": \"{}\",\n  \"candidate_id_hex\": \"{}\",\n  \"exit_proof\": {{\n    \"exit_id_hex\": \"{}\",\n    \"near_dest\": \"{}\",\n    \"amount\": \"{}\",\n    \"leaf_index\": {},\n    \"exit_root_hex\": \"{}\",\n    \"siblings_hex\": [\n{}\n    ]\n  }}\n}}\n",
        hex_lower(&domain_id),
        hex_lower(&init_root),
        hex_lower(&out.statement_wire),
        hex_lower(&out.statement_digest),
        hex_lower(&out.bitcoin_packet),
        hex_lower(&out.statement.previous_root),
        hex_lower(&out.statement.next_root),
        hex_lower(&out.statement.exit_root),
        out.statement.exit_count,
        out.statement.deposited,
        out.statement.minted,
        out.statement.burned,
        out.statement.paid,
        engine.balance_of(&alice),
        engine.balance_of(&bob),
        total_supply,
        hex_lower(&verified.deposit_id),
        hex_lower(&verified.candidate_id),
        hex_lower(&exit_proof.exit_id),
        exit_proof.near_dest,
        exit_proof.amount,
        exit_proof.exit_index,
        hex_lower(&exit_proof.exit_root),
        siblings_json.join(",\n"),
    );
    RpcValue::parse(&output_json).expect("generated round-trip output JSON must be valid");
    if let Ok(out_path) = std::env::var("ZTB_LIVE_ROUNDTRIP_OUTPUT") {
        if !out_path.trim().is_empty() {
            if let Some(parent) = Path::new(&out_path).parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent).expect("create round-trip output parent dir");
                }
            }
            fs::write(&out_path, &output_json)
                .unwrap_or_else(|e| panic!("failed to write {out_path}: {e}"));
        }
    }

    println!(
        "[TEST 9] Verified live neard 2.14.0 deposit ({} atoms from {}, seq={}, \
         {lc_updates_verified} LC update(s), {lc_sigs_verified} real Ed25519 sig(s)) -> \
         TLSTATE01 2-block mint/transfer/burn -> 576B TLSTMT02 ({}) + 40B TLBRDG02 + \
         16-sibling TLEXIT01 for {} + W4 upgrade replay rejection",
        verified.retained_amount,
        verified.sender,
        verified.sequence,
        hex_lower(&out.statement_digest),
        exit_proof.near_dest,
    );
}
