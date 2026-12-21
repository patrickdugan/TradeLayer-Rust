//! TradeLayer General Block, Chain Inclusion, Live Freshness & 2-of-3 Ed25519 Oracle WHIR Prover.
//!
//! Build as a binary in a scratch copy of pinned `shz-whir` (`crates/shz-whir/src/bin/tl-general-proof/`).
//! Zero modifications to upstream `SatsHedgeZero` (`c6e99c5`) or `shz-whir-verifier`.
//! Every emitted envelope verifies under the stock pure-CPU `shz-whir-verifier` (`r1_f6_4_p16`,
//! 116-bit classical `JohnsonBound`, strict interactive soundness gate >= 96 bits).

mod bitcoin_chain;
mod ed25519;
mod r1cs_ext;
mod sha512;
mod tl_block;

use p3_field::PrimeCharacteristicRing;
use shz_whir::{
    WhirProfile,
    shard::{ProverBackend, load_or_setup_active_keys_opts, peak_rss_bytes},
    spark_config_for_profile,
};
use shz_whir_receipt::{Shzw01Envelope, WhirSecurityProfileId, sha256_bytes, sha256_hex};
use spartan_whir::{R1csShape, R1csWitness, engine::F, validate_satisfaction};
use std::{env, fs};

const PROFILE: &str = "r1_f6_4_p16";

type SynthFn = fn(&[u8], &[u8]) -> (R1csShape<F>, R1csWitness<F>, Vec<F>);

struct CircuitSpec {
    name: &'static str,
    relation_id: &'static str,
    cache_label: &'static str,
    public_len: usize,
    witness_len: usize,
    synth: SynthFn,
}

const CIRCUITS: &[CircuitSpec] = &[
    CircuitSpec {
        name: "oracle-ed25519-top",
        relation_id: ed25519::ORACLE_TOP_RELATION_ID,
        cache_label: "tl_oracle_ed25519_top_v2",
        public_len: ed25519::ORACLE_TOP_PUBLIC_LEN,
        witness_len: ed25519::ORACLE_TOP_WITNESS_LEN,
        synth: ed25519::synth_oracle_ed25519_top_v2,
    },
    CircuitSpec {
        name: "oracle-ed25519-bot",
        relation_id: ed25519::ORACLE_BOT_RELATION_ID,
        cache_label: "tl_oracle_ed25519_bot_v2",
        public_len: ed25519::ORACLE_BOT_PUBLIC_LEN,
        witness_len: ed25519::ORACLE_BOT_WITNESS_LEN,
        synth: ed25519::synth_oracle_ed25519_bot_v2,
    },
    CircuitSpec {
        name: "chain-freshness",
        relation_id: bitcoin_chain::CHAIN_FRESHNESS_RELATION_ID,
        cache_label: "tl_chain_freshness_v2",
        public_len: bitcoin_chain::CHAIN_FRESHNESS_PUBLIC_LEN,
        witness_len: bitcoin_chain::CHAIN_FRESHNESS_WITNESS_LEN,
        synth: bitcoin_chain::synth_chain_freshness_v2,
    },
    CircuitSpec {
        name: "block-inclusion",
        relation_id: bitcoin_chain::BLOCK_INCLUSION_RELATION_ID,
        cache_label: "tl_block_inclusion_v2",
        public_len: bitcoin_chain::BLOCK_INCLUSION_PUBLIC_LEN,
        witness_len: bitcoin_chain::BLOCK_INCLUSION_WITNESS_LEN,
        synth: bitcoin_chain::synth_block_inclusion_v2,
    },
    CircuitSpec {
        name: "block-state",
        relation_id: tl_block::BLOCK_STATE_RELATION_ID,
        cache_label: "tl_block_state_v2",
        public_len: tl_block::BLOCK_STATE_PUBLIC_LEN,
        witness_len: tl_block::BLOCK_STATE_WITNESS_LEN,
        synth: tl_block::synth_general_block_redemption_v2,
    },
    CircuitSpec {
        name: "clearing-inclusion",
        relation_id: bitcoin_chain::CLEARING_INCLUSION_RELATION_ID,
        cache_label: "tl_clearing_inclusion_v3",
        public_len: bitcoin_chain::BLOCK_INCLUSION_PUBLIC_LEN,
        witness_len: bitcoin_chain::BLOCK_INCLUSION_WITNESS_LEN,
        synth: bitcoin_chain::synth_clearing_inclusion_v3,
    },
    CircuitSpec {
        name: "clearing-settlement",
        relation_id: tl_block::CLEARING_SETTLEMENT_RELATION_ID,
        cache_label: "tl_clearing_settlement_v3",
        public_len: tl_block::CLEARING_SETTLEMENT_PUBLIC_LEN,
        witness_len: tl_block::CLEARING_SETTLEMENT_WITNESS_LEN,
        synth: tl_block::synth_clearing_settlement_v3,
    },
];

fn find_circuit(name: &str) -> Result<&'static CircuitSpec, Box<dyn std::error::Error>> {
    CIRCUITS
        .iter()
        .find(|c| c.name == name)
        .ok_or_else(|| format!("unknown circuit '{name}'").into())
}

fn bind_envelope(
    spec: &CircuitSpec,
    public_data: &[u8],
    envelope_bytes: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    if public_data.len() != spec.public_len {
        return Err(format!(
            "{}: expected {} public bytes, got {}",
            spec.name,
            spec.public_len,
            public_data.len()
        )
        .into());
    }
    let proof = Shzw01Envelope::decode(envelope_bytes)?;
    let public: Vec<F> = public_data.iter().map(|v| F::from_u8(*v)).collect();
    if proof.relation_id != spec.relation_id
        || proof.profile_id != PROFILE
        || proof.statement_sha256 != sha256_bytes(public_data)
        || proof.public_inputs_bytes != bincode::serialize(&public)?
    {
        return Err(format!("{}: public inputs or relation mismatch", spec.name).into());
    }
    println!("{}", sha256_hex(envelope_bytes));
    Ok(())
}

fn shape_stats(shape: &R1csShape<F>) -> serde_json::Value {
    let a_nnz = shape.a.entries.len();
    let b_nnz = shape.b.entries.len();
    let c_nnz = shape.c.entries.len();
    let max_nnz = a_nnz.max(b_nnz).max(c_nnz);
    let value_domain_size = max_nnz.next_power_of_two();
    serde_json::json!({
        "constraints": shape.num_cons,
        "num_vars": shape.num_vars,
        "num_io": shape.num_io,
        "a_nnz": a_nnz,
        "b_nnz": b_nnz,
        "c_nnz": c_nnz,
        "max_nnz": max_nnz,
        "value_domain_size": value_domain_size,
        "peak_rss_bytes": peak_rss_bytes(),
    })
}

fn hex_decode(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn run_self_tests() -> Result<(), Box<dyn std::error::Error>> {
    eprintln!("[self-test] 1. SHA-512 NIST vectors (native + R1CS)...");
    {
        let exp_empty = hex_decode(
            "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce\
             47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e",
        );
        assert_eq!(sha512::sha512_native(b"").as_slice(), exp_empty.as_slice());

        let exp_abc = hex_decode(
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
             2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
        );
        assert_eq!(sha512::sha512_native(b"abc").as_slice(), exp_abc.as_slice());

        let msg181: Vec<u8> = (0u8..181)
            .map(|i| i.wrapping_mul(37).wrapping_add(11))
            .collect();
        let exp181 = sha512::sha512_native(&msg181);
        let mut b = r1cs_ext::R1csBuilder::new();
        let w = b.input_bytes(&msg181);
        let out = sha512::sha512_r1cs(&mut b, &w);
        b.eq_bytes(&out, &r1cs_ext::R1csBuilder::constant_bytes(&exp181));
        let (shape, wit, pub_in) = b.finish();
        validate_satisfaction(&shape, &wit, &pub_in)
            .map_err(|e| format!("SHA-512 181B R1CS failed: {e:?}"))?;
        eprintln!(
            "  SHA-512 181B R1CS OK: {} constraints (max_nnz={})",
            shape.num_cons,
            shape
                .a
                .entries
                .len()
                .max(shape.b.entries.len())
                .max(shape.c.entries.len())
        );
    }

    eprintln!("[self-test] 2. Official RFC 8032 Ed25519 test vectors 1, 2, 3...");
    {
        let sk1: [u8; 32] =
            hex_decode("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
                .try_into()
                .unwrap();
        let pk1_exp: [u8; 32] =
            hex_decode("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
                .try_into()
                .unwrap();
        let sig1_exp: [u8; 64] = hex_decode(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
             5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        )
        .try_into()
        .unwrap();
        assert_eq!(ed25519::ed25519_pubkey_from_seed(&sk1), pk1_exp);
        assert_eq!(ed25519::ed25519_sign(&sk1, b""), sig1_exp);
        assert!(ed25519::ed25519_verify_native(&pk1_exp, b"", &sig1_exp));

        let sk2: [u8; 32] =
            hex_decode("4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb")
                .try_into()
                .unwrap();
        let pk2_exp: [u8; 32] =
            hex_decode("3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c")
                .try_into()
                .unwrap();
        let sig2_exp: [u8; 64] = hex_decode(
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
             085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        )
        .try_into()
        .unwrap();
        assert_eq!(ed25519::ed25519_pubkey_from_seed(&sk2), pk2_exp);
        assert_eq!(ed25519::ed25519_sign(&sk2, &[0x72]), sig2_exp);
        assert!(ed25519::ed25519_verify_native(&pk2_exp, &[0x72], &sig2_exp));

        let sk3: [u8; 32] =
            hex_decode("c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7")
                .try_into()
                .unwrap();
        let pk3_exp: [u8; 32] =
            hex_decode("fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025")
                .try_into()
                .unwrap();
        let sig3_exp: [u8; 64] = hex_decode(
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac\
             18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        )
        .try_into()
        .unwrap();
        assert_eq!(ed25519::ed25519_pubkey_from_seed(&sk3), pk3_exp);
        assert_eq!(ed25519::ed25519_sign(&sk3, &[0xaf, 0x82]), sig3_exp);
        assert!(ed25519::ed25519_verify_native(
            &pk3_exp,
            &[0xaf, 0x82],
            &sig3_exp
        ));

        eprintln!(
            "[self-test] 3. Split 2-of-3 Ed25519 Oracle Quorum R1CS (top + bot + 12 negative controls)..."
        );
        let genesis = [0x11u8; 32];
        let checkpoint = [0x22u8; 32];
        let statement = [0x33u8; 32];
        let mut msg = Vec::with_capacity(117);
        msg.extend_from_slice(b"TL-ORACLE-RELEASE-V2|");
        msg.extend_from_slice(&genesis);
        msg.extend_from_slice(&checkpoint);
        msg.extend_from_slice(&statement);

        let att_root = sha256_bytes(
            &[
                b"TL-ORACLE-2OF3-ED25519-V2|".as_slice(),
                &pk1_exp,
                &pk2_exp,
                &pk3_exp,
            ]
            .concat(),
        );
        let mut pub128 = Vec::with_capacity(128);
        pub128.extend_from_slice(&genesis);
        pub128.extend_from_slice(&att_root);
        pub128.extend_from_slice(&checkpoint);
        pub128.extend_from_slice(&statement);

        let sig_a = ed25519::ed25519_sign(&sk1, &msg);
        let sig_b = ed25519::ed25519_sign(&sk2, &msg);
        let sig_c = ed25519::ed25519_sign(&sk3, &msg);

        let make_wit = |p0: &[u8; 32],
                        p1: &[u8; 32],
                        p2: &[u8; 32],
                        i0: u8,
                        i1: u8,
                        s0: &[u8; 64],
                        s1: &[u8; 64]|
         -> Vec<u8> {
            let mut w = Vec::with_capacity(ed25519::ORACLE_TOP_WITNESS_LEN);
            w.extend_from_slice(p0);
            w.extend_from_slice(p1);
            w.extend_from_slice(p2);
            w.push(i0);
            w.push(i1);
            w.extend_from_slice(s0);
            w.extend_from_slice(s1);
            w
        };

        for &(label, i0, i1, s0, s1) in &[
            ("(0,1)", 0u8, 1u8, &sig_a, &sig_b),
            ("(0,2)", 0u8, 2u8, &sig_a, &sig_c),
            ("(1,2)", 1u8, 2u8, &sig_b, &sig_c),
        ] {
            let wit_top = make_wit(&pk1_exp, &pk2_exp, &pk3_exp, i0, i1, s0, s1);
            let (handoff, wit_bot) = ed25519::compute_oracle_handoff(&pub128, &wit_top)?;
            let pub_top = [pub128.as_slice(), &handoff].concat();
            let (s_top, w_top, p_top) = ed25519::synth_oracle_ed25519_top_v2(&pub_top, &wit_top);
            validate_satisfaction(&s_top, &w_top, &p_top)
                .map_err(|e| format!("valid oracle TOP {label} unsatisfied: {e:?}"))?;
            let (s_bot, w_bot, p_bot) = ed25519::synth_oracle_ed25519_bot_v2(&handoff, &wit_bot);
            validate_satisfaction(&s_bot, &w_bot, &p_bot)
                .map_err(|e| format!("valid oracle BOT {label} unsatisfied: {e:?}"))?;
            if label == "(0,1)" {
                eprintln!("  Oracle TOP R1CS stats: {}", shape_stats(&s_top));
                eprintln!("  Oracle BOT R1CS stats: {}", shape_stats(&s_bot));
            }
        }

        // Negative controls: for every adversarial case, AT LEAST ONE of (top, bot) MUST fail R1CS!
        let good_wit = make_wit(&pk1_exp, &pk2_exp, &pk3_exp, 0, 1, &sig_a, &sig_b);
        let (good_handoff, good_wit_bot) = ed25519::compute_oracle_handoff(&pub128, &good_wit)?;

        let check_pair_fails =
            |label: &str, p128: &[u8], w_top: &[u8]| -> Result<(), Box<dyn std::error::Error>> {
                let (h, w_bot) = ed25519::compute_oracle_handoff(p128, w_top)
                    .unwrap_or((good_handoff, good_wit_bot.clone()));
                let p_top = [p128, &h].concat();
                let (st, wt, pt) = ed25519::synth_oracle_ed25519_top_v2(&p_top, w_top);
                let top_ok = validate_satisfaction(&st, &wt, &pt).is_ok();
                let (sb, wb, pb) = ed25519::synth_oracle_ed25519_bot_v2(&h, &w_bot);
                let bot_ok = validate_satisfaction(&sb, &wb, &pb).is_ok();
                if top_ok && bot_ok {
                    return Err(format!("NEGATIVE CONTROL PASSED BOTH HALVES: {label}").into());
                }
                Ok(())
            };

        // N1: bitflip sig0.S
        {
            let mut w = good_wit.clone();
            w[98 + 32] ^= 0x01;
            check_pair_fails("bitflip sig0.S", &pub128, &w)?;
        }
        // N2: bitflip sig1.S
        {
            let mut w = good_wit.clone();
            w[162 + 32] ^= 0x01;
            check_pair_fails("bitflip sig1.S", &pub128, &w)?;
        }
        // N3: bitflip sig0.R
        {
            let mut w = good_wit.clone();
            w[98] ^= 0x01;
            check_pair_fails("bitflip sig0.R", &pub128, &w)?;
        }
        // N4: non-canonical sig1.S == L
        {
            let mut w = good_wit.clone();
            let l_bytes: [u8; 32] = [
                0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9,
                0xde, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x10,
            ];
            w[162 + 32..162 + 64].copy_from_slice(&l_bytes);
            check_pair_fails("non-canonical sig1.S == L", &pub128, &w)?;
        }
        // N5: duplicate signer (0,0)
        {
            let w = make_wit(&pk1_exp, &pk2_exp, &pk3_exp, 0, 0, &sig_a, &sig_a);
            check_pair_fails("duplicate signer (0,0)", &pub128, &w)?;
        }
        // N6: reversed signer pair (1,0)
        {
            let w = make_wit(&pk1_exp, &pk2_exp, &pk3_exp, 1, 0, &sig_b, &sig_a);
            check_pair_fails("reversed pair (1,0)", &pub128, &w)?;
        }
        // N7: tampered public statement
        {
            let mut p = pub128.clone();
            p[127] ^= 0x01;
            check_pair_fails("tampered public statement", &p, &good_wit)?;
        }
        // N8: tampered attestation_root
        {
            let mut p = pub128.clone();
            p[32] ^= 0x80;
            check_pair_fails("tampered attestation_root", &p, &good_wit)?;
        }
        // N9: duplicate pubkey in roster
        {
            let dup_root = sha256_bytes(
                &[
                    b"TL-ORACLE-2OF3-ED25519-V2|".as_slice(),
                    &pk1_exp,
                    &pk1_exp,
                    &pk3_exp,
                ]
                .concat(),
            );
            let mut p = pub128.clone();
            p[32..64].copy_from_slice(&dup_root);
            let w = make_wit(&pk1_exp, &pk1_exp, &pk3_exp, 0, 1, &sig_a, &sig_a);
            check_pair_fails("duplicate pubkey in roster", &p, &w)?;
        }
        // N10: small-order identity pubkey
        {
            let id_pk = [
                1u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0, 0,
            ];
            let id_root = sha256_bytes(
                &[
                    b"TL-ORACLE-2OF3-ED25519-V2|".as_slice(),
                    &id_pk,
                    &pk2_exp,
                    &pk3_exp,
                ]
                .concat(),
            );
            let mut p = pub128.clone();
            p[32..64].copy_from_slice(&id_root);
            let w = make_wit(&id_pk, &pk2_exp, &pk3_exp, 0, 1, &sig_a, &sig_b);
            check_pair_fails("small-order identity pubkey", &p, &w)?;
        }
        // N11: tampered handoff_digest in TOP public input
        {
            let mut bad_h = good_handoff;
            bad_h[0] ^= 0x01;
            let p_top = [pub128.as_slice(), &bad_h].concat();
            let (st, wt, pt) = ed25519::synth_oracle_ed25519_top_v2(&p_top, &good_wit);
            if validate_satisfaction(&st, &wt, &pt).is_ok() {
                return Err("tampered handoff in TOP passed!".into());
            }
        }
        // N12: tampered lhs_aligned.x in BOT witness with recomputed handoff (fails EC equation!)
        {
            let mut bad_wb = good_wit_bot.clone();
            bad_wb[0] ^= 0x01;
            let bad_h = sha256_bytes(&[b"TL-ED25519-HANDOFF-V2|".as_slice(), &bad_wb].concat());
            let (sb, wb, pb) = ed25519::synth_oracle_ed25519_bot_v2(&bad_h, &bad_wb);
            if validate_satisfaction(&sb, &wb, &pb).is_ok() {
                return Err("tampered lhs_aligned.x in BOT passed!".into());
            }
        }
        eprintln!("  All 12 adversarial Ed25519 negative controls REJECTED cleanly!");
    }

    run_chain_and_inclusion_self_tests()?;
    run_block_state_self_tests()?;
    run_clearing_v3_self_tests()?;

    Ok(())
}

fn make_raw_tx_native(
    inputs: &[([u8; 32], u32, &[u8], u32)],
    outputs: &[(u64, &[u8])],
    locktime: u32,
) -> Vec<u8> {
    let mut raw = Vec::new();
    raw.extend_from_slice(&2u32.to_le_bytes());
    raw.push(inputs.len() as u8);
    for &(prev_txid, prev_vout, script_sig, seq) in inputs {
        raw.extend_from_slice(&prev_txid);
        raw.extend_from_slice(&prev_vout.to_le_bytes());
        raw.push(script_sig.len() as u8);
        raw.extend_from_slice(script_sig);
        raw.extend_from_slice(&seq.to_le_bytes());
    }
    raw.push(outputs.len() as u8);
    for &(sats, spk) in outputs {
        raw.extend_from_slice(&sats.to_le_bytes());
        raw.push(spk.len() as u8);
        raw.extend_from_slice(spk);
    }
    raw.extend_from_slice(&locktime.to_le_bytes());
    raw
}

fn rev32(x: [u8; 32]) -> [u8; 32] {
    let mut y = x;
    y.reverse();
    y
}

fn run_chain_and_inclusion_self_tests() -> Result<(), Box<dyn std::error::Error>> {
    eprintln!(
        "[self-test] 4. Chain Freshness R1CS (real Signet PoW headers + 8 negative controls)..."
    );
    {
        let signet_bits = 0x1e03_77aeu32;
        let mut hdrs = [[0u8; 80]; bitcoin_chain::MAX_CHAIN_HEADERS];
        let mut hashes = [[0u8; 32]; bitcoin_chain::MAX_CHAIN_HEADERS];
        let mut prev_h = [0x42u8; 32];
        let base_time = 1_750_000_000u32;
        // Mine 15 real Signet-difficulty headers (indices 0..15) so we can test delta=0, 2, 6!
        for i in 0..15 {
            let mut mr = [0u8; 32];
            mr[0] = (i + 1) as u8;
            mr[31] = 0xaa;
            let (h, hash) = bitcoin_chain::mine_signet_header_native(
                prev_h,
                mr,
                base_time + (i as u32) * 600,
                signet_bits,
            );
            hdrs[i] = h;
            hashes[i] = hash;
            prev_h = hash;
        }

        let build_cf = |conf_cnt: usize,
                        fresh_d: usize,
                        expiry: u64,
                        locktime: u32,
                        h_arr: &[[u8; 80]; 16],
                        hs: &[[u8; 32]; 16]|
         -> (Vec<u8>, Vec<u8>) {
            let dep_h = 110u64;
            let prev_h = dep_h + conf_cnt as u64;
            let ckpt_h = prev_h + 1;
            let tip_h = ckpt_h + fresh_d as u64;
            let tip_idx = conf_cnt + 1 + fresh_d;
            let mut pub_rec = Vec::with_capacity(bitcoin_chain::CHAIN_FRESHNESS_PUBLIC_LEN);
            pub_rec.extend_from_slice(&dep_h.to_le_bytes());
            pub_rec.extend_from_slice(&rev32(hs[0]));
            pub_rec.extend_from_slice(&prev_h.to_le_bytes());
            pub_rec.extend_from_slice(&rev32(hs[conf_cnt]));
            pub_rec.extend_from_slice(&ckpt_h.to_le_bytes());
            pub_rec.extend_from_slice(&rev32(hs[conf_cnt + 1]));
            pub_rec.extend_from_slice(&tip_h.to_le_bytes());
            pub_rec.extend_from_slice(&rev32(hs[tip_idx]));
            pub_rec.extend_from_slice(&h_arr[tip_idx][68..72]);
            pub_rec.extend_from_slice(&expiry.to_le_bytes());
            pub_rec.extend_from_slice(&locktime.to_le_bytes());
            pub_rec.extend_from_slice(&h_arr[0][36..68]);
            pub_rec.extend_from_slice(&h_arr[conf_cnt + 1][36..68]);

            let mut wit = Vec::with_capacity(bitcoin_chain::CHAIN_FRESHNESS_WITNESS_LEN);
            for h in h_arr {
                wit.extend_from_slice(h);
            }
            wit.push(conf_cnt as u8);
            wit.push(fresh_d as u8);
            (pub_rec, wit)
        };

        // Positive cases: conf=7 delta=2, conf=6 delta=0, conf=7 delta=6
        for &(c, d) in &[(7usize, 2usize), (6, 0), (7, 6)] {
            let (pr, wt) = build_cf(c, d, 130, 500_000_000, &hdrs, &hashes);
            let (shape, w, p) = bitcoin_chain::synth_chain_freshness_v2(&pr, &wt);
            validate_satisfaction(&shape, &w, &p).map_err(|e| {
                format!("chain-freshness valid (conf={c}, delta={d}) failed: {e:?}")
            })?;
            if (c, d) == (7, 2) {
                eprintln!("  Chain Freshness R1CS stats: {}", shape_stats(&shape));
            }
        }

        let (good_pr, good_wt) = build_cf(7, 2, 130, 500_000_000, &hdrs, &hashes);
        let mut neg_cf: Vec<(&str, Vec<u8>, Vec<u8>)> = Vec::new();
        // CF-N1: fresh_delta = 7 > 6
        {
            let mut pr = good_pr.clone();
            pr[120..128].copy_from_slice(&125u64.to_le_bytes());
            let mut wt = good_wt.clone();
            wt[1281] = 7;
            neg_cf.push(("fresh_delta=7 > 6", pr, wt));
        }
        // CF-N2: conf_count = 5 < 6
        {
            let mut pr = good_pr.clone();
            pr[40..48].copy_from_slice(&115u64.to_le_bytes());
            let mut wt = good_wt.clone();
            wt[1280] = 5;
            neg_cf.push(("conf_count=5 < 6", pr, wt));
        }
        // CF-N3: expired (live_tip_height 120 > expiry 119)
        {
            let mut pr = good_pr.clone();
            pr[164..172].copy_from_slice(&119u64.to_le_bytes());
            neg_cf.push(("expired tip > expiry", pr, good_wt.clone()));
        }
        // CF-N4: locktime >= tip_time (set locktime = tip_time)
        {
            let mut pr = good_pr.clone();
            let tt = pr[160..164].to_vec();
            pr[172..176].copy_from_slice(&tt);
            neg_cf.push(("locktime == tip_time", pr, good_wt.clone()));
        }
        // CF-N5: broken parent link on header 9
        {
            let mut h2 = hdrs;
            let mut hs2 = hashes;
            let (bad_h, bad_hash) = bitcoin_chain::mine_signet_header_native(
                [0x99; 32],
                h2[9][36..68].try_into().unwrap(),
                base_time + 9 * 600,
                signet_bits,
            );
            h2[9] = bad_h;
            hs2[9] = bad_hash;
            let (pr, wt) = build_cf(7, 2, 130, 500_000_000, &h2, &hs2);
            neg_cf.push(("broken parent link", pr, wt));
        }
        // CF-N6: invalid PoW (flipped nonce on header 8)
        {
            let mut h2 = hdrs;
            let mut hs2 = hashes;
            h2[8][76] ^= 0xff;
            hs2[8] = bitcoin_chain::sha256d_native(&h2[8]);
            let (pr, wt) = build_cf(7, 2, 130, 500_000_000, &h2, &hs2);
            neg_cf.push(("invalid PoW nonce", pr, wt));
        }
        // CF-N7: non-canonical nBits (0x1f000377 has m2=0, m1=0x03 < 0x80)
        {
            let mut h2 = hdrs;
            let mut hs2 = hashes;
            h2[0][72..76].copy_from_slice(&0x1f00_0377u32.to_le_bytes());
            hs2[0] = bitcoin_chain::sha256d_native(&h2[0]);
            let (pr, wt) = build_cf(7, 2, 130, 500_000_000, &h2, &hs2);
            neg_cf.push(("non-canonical nBits", pr, wt));
        }
        // CF-N8: nBits easier than Signet PoW limit (0x1e040000 > 0x1e0377ae)
        {
            let mut h2 = hdrs;
            let mut hs2 = hashes;
            let (easy_h, easy_hash) = bitcoin_chain::mine_signet_header_native(
                [0x42u8; 32],
                h2[0][36..68].try_into().unwrap(),
                base_time,
                0x1e04_0000,
            );
            h2[0] = easy_h;
            hs2[0] = easy_hash;
            let (pr, wt) = build_cf(7, 2, 130, 500_000_000, &h2, &hs2);
            neg_cf.push(("nBits easier than Signet limit", pr, wt));
        }

        for (label, pr, wt) in neg_cf {
            let (shape, w, p) = bitcoin_chain::synth_chain_freshness_v2(&pr, &wt);
            if validate_satisfaction(&shape, &w, &p).is_ok() {
                return Err(format!("CHAIN-FRESHNESS NEGATIVE CONTROL PASSED: {label}").into());
            }
        }
        eprintln!("  All 8 adversarial Chain Freshness negative controls REJECTED cleanly!");
    }

    eprintln!(
        "[self-test] 5. Block Inclusion R1CS (deposit Merkle + full 4-tx block + parser + 8 negative controls)..."
    );
    {
        let mut alice_spk = [0u8; 22];
        alice_spk[0] = 0x00;
        alice_spk[1] = 0x14;
        alice_spk[2..].fill(0x11);
        let mut bob_spk = [0u8; 22];
        bob_spk[0] = 0x00;
        bob_spk[1] = 0x14;
        bob_spk[2..].fill(0x22);
        let mut dep_spk = [0u8; 34];
        dep_spk[0] = 0x00;
        dep_spk[1] = 0x20;
        dep_spk[2..].fill(0xaa);
        let mut guard_spk = [0u8; 34];
        guard_spk[0] = 0x00;
        guard_spk[1] = 0x20;
        guard_spk[2..].fill(0xbb);

        // Deposit tx (1 input, 3 outputs: deposit P2WSH, guard P2WSH, change P2WPKH)
        let dep_raw = make_raw_tx_native(
            &[([0x55u8; 32], 0, &[], 0xffff_fffe)],
            &[
                (990_000, &dep_spk),
                (10_000, &guard_spk),
                (50_000, &alice_spk),
            ],
            0,
        );
        let dep_txid = bitcoin_chain::sha256d_native(&dep_raw);
        let dep_cb_txid = [0x12u8; 32];
        let dep_tx2_txid = [0x34u8; 32];
        // 3-tx deposit block: [dep_cb, dep_tx, dep_tx2], dep_tx at index 1!
        let dep_l0 = bitcoin_chain::sha256d_native(&[dep_cb_txid, dep_txid].concat());
        let dep_l1 = bitcoin_chain::sha256d_native(&[dep_tx2_txid, dep_tx2_txid].concat());
        let dep_merkle_root = bitcoin_chain::sha256d_native(&[dep_l0, dep_l1].concat());
        let mut dep_sibs = [0u8; 128];
        dep_sibs[0..32].copy_from_slice(&dep_cb_txid);
        dep_sibs[32..64].copy_from_slice(&dep_l1);

        // Parent tx funding Alice's UTXO at vout 0 (for authenticating Alice as sender of TL txs)
        let parent_alice = make_raw_tx_native(
            &[([0x77u8; 32], 1, &[], 0xffff_fffe)],
            &[(20_000, &alice_spk), (15_000, &bob_spk)],
            0,
        );
        let parent_alice_txid = bitcoin_chain::sha256d_native(&parent_alice);
        let parent_bob = make_raw_tx_native(
            &[([0x88u8; 32], 0, &[], 0xffff_fffe)],
            &[(25_000, &bob_spk)],
            0,
        );

        // Checkpoint block: 4 transactions!
        // tx0: Coinbase with BIP34 scriptSig + miner payout + SegWit witness commitment OP_RETURN
        let mut wit_commit_spk = vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed];
        wit_commit_spk.extend_from_slice(&[0x33u8; 32]);
        let tx0 = make_raw_tx_native(
            &[(
                [0u8; 32],
                0xffff_ffff,
                &[0x03, 0x76, 0x00, 0x00, 0x01, 0x02],
                0xffff_ffff,
            )],
            &[(5_000_000_000, &bob_spk), (0, &wit_commit_spk)],
            0,
        );
        // tx1: Ordinary non-TL BTC spend
        let tx1 = make_raw_tx_native(
            &[([0x66u8; 32], 0, &[], 0xffff_fffe)],
            &[(10_000, &bob_spk), (5_000, &alice_spk)],
            0,
        );
        // tx2: Real `tlS2` SEND (Alice -> Bob 300,000 sats)
        let mut tls2 = vec![0x6a, 39];
        tls2.extend_from_slice(b"tlS2");
        tls2.extend_from_slice(&164u32.to_be_bytes());
        tls2.extend_from_slice(&bob_spk);
        tls2.extend_from_slice(&300_000u64.to_le_bytes());
        tls2.push(0);
        assert_eq!(tls2.len(), 41);
        let tx2 = make_raw_tx_native(
            &[(parent_alice_txid, 0, &[], 0xffff_fffe)],
            &[(0, &tls2), (18_000, &alice_spk)],
            0,
        );
        // tx3: Real `tlR2` partial REDEEM (Alice burns 400,000 sats against receipt_id)
        let receipt_id = [0xccu8; 32];
        let mut tlr2 = vec![0x6a, 49];
        tlr2.extend_from_slice(b"tlR2");
        tlr2.extend_from_slice(&164u32.to_be_bytes());
        tlr2.extend_from_slice(&receipt_id);
        tlr2.extend_from_slice(&400_000u64.to_le_bytes());
        tlr2.push(0);
        assert_eq!(tlr2.len(), 51);
        let tx3 = make_raw_tx_native(
            &[(parent_alice_txid, 0, &[], 0xffff_fffe)],
            &[(17_000, &alice_spk), (0, &tlr2)],
            0,
        );

        let h0 = bitcoin_chain::sha256d_native(&tx0);
        let h1 = bitcoin_chain::sha256d_native(&tx1);
        let h2 = bitcoin_chain::sha256d_native(&tx2);
        let h3 = bitcoin_chain::sha256d_native(&tx3);
        let ckpt_l0 = bitcoin_chain::sha256d_native(&[h0, h1].concat());
        let ckpt_l1 = bitcoin_chain::sha256d_native(&[h2, h3].concat());
        let ckpt_merkle_root = bitcoin_chain::sha256d_native(&[ckpt_l0, ckpt_l1].concat());

        // Compute canonical `block_tx_batch_digest`
        let encode_slot = |op: u8,
                           txid_w: [u8; 32],
                           snd: [u8; 22],
                           rcp: [u8; 22],
                           rid: [u8; 32],
                           amt: u64|
         -> [u8; 118] {
            let mut s = [0u8; 118];
            s[0] = 1;
            s[1] = op;
            s[2..34].copy_from_slice(&rev32(txid_w));
            s[34..56].copy_from_slice(&snd);
            s[56..78].copy_from_slice(&rcp);
            s[78..110].copy_from_slice(&rid);
            s[110..118].copy_from_slice(&amt.to_le_bytes());
            s
        };
        let mut batch_pre = b"TL-BLOCK-TX-BATCH-V2|".to_vec();
        batch_pre.extend_from_slice(&4u32.to_le_bytes());
        batch_pre.extend_from_slice(&encode_slot(0, h0, [0; 22], [0; 22], [0; 32], 0));
        batch_pre.extend_from_slice(&encode_slot(0, h1, [0; 22], [0; 22], [0; 32], 0));
        batch_pre.extend_from_slice(&encode_slot(1, h2, alice_spk, bob_spk, [0; 32], 300_000));
        batch_pre.extend_from_slice(&encode_slot(
            2, h3, alice_spk, alice_spk, receipt_id, 400_000,
        ));
        let batch_digest = sha256_bytes(&batch_pre);

        let mut pub_bi = Vec::with_capacity(bitcoin_chain::BLOCK_INCLUSION_PUBLIC_LEN);
        pub_bi.extend_from_slice(&dep_merkle_root);
        pub_bi.extend_from_slice(&ckpt_merkle_root);
        // dep_coin
        pub_bi.extend_from_slice(&dep_txid);
        pub_bi.extend_from_slice(&0u32.to_le_bytes());
        pub_bi.extend_from_slice(&990_000u64.to_le_bytes());
        pub_bi.extend_from_slice(&dep_spk);
        // guard_coin
        pub_bi.extend_from_slice(&dep_txid);
        pub_bi.extend_from_slice(&1u32.to_le_bytes());
        pub_bi.extend_from_slice(&10_000u64.to_le_bytes());
        pub_bi.extend_from_slice(&guard_spk);
        pub_bi.extend_from_slice(&batch_digest);
        assert_eq!(pub_bi.len(), bitcoin_chain::BLOCK_INCLUSION_PUBLIC_LEN);

        let dummy_rec = [0u8; bitcoin_chain::BLOCK_TX_WIT_REC_LEN];
        let mut wit_bi = Vec::with_capacity(bitcoin_chain::BLOCK_INCLUSION_WITNESS_LEN);
        wit_bi.extend_from_slice(&bitcoin_chain::pack_dep_tx_witness_record(&dep_raw)?);
        wit_bi.push(1); // dep_tx_index
        wit_bi.push(3); // dep_tx_count
        wit_bi.extend_from_slice(&dep_sibs);
        wit_bi.push(4); // ckpt_tx_count
        wit_bi.extend_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&tx0)?);
        wit_bi.extend_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&tx1)?);
        wit_bi.extend_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&tx2)?);
        wit_bi.extend_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&tx3)?);
        // slot 1 (NonTl)
        wit_bi.push(0);
        wit_bi.push(0);
        wit_bi.extend_from_slice(&dummy_rec);
        // slot 2 (Send, tl_out_idx=0)
        wit_bi.push(1);
        wit_bi.push(0);
        wit_bi.extend_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&parent_alice)?);
        // slot 3 (Redeem, tl_out_idx=1)
        wit_bi.push(2);
        wit_bi.push(1);
        wit_bi.extend_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&parent_alice)?);
        assert_eq!(wit_bi.len(), bitcoin_chain::BLOCK_INCLUSION_WITNESS_LEN);

        let (shape, w, p) = bitcoin_chain::synth_block_inclusion_v2(&pub_bi, &wit_bi);
        validate_satisfaction(&shape, &w, &p)
            .map_err(|e| format!("block-inclusion valid case failed: {e:?}"))?;
        eprintln!("  Block Inclusion R1CS stats: {}", shape_stats(&shape));

        // 8 adversarial negative controls for block-inclusion!
        let dep_len = bitcoin_chain::DEP_TX_WIT_REC_LEN;
        let blk_len = bitcoin_chain::BLOCK_TX_WIT_REC_LEN;
        let slot2_meta_off = dep_len + 130 + 1 + 4 * blk_len + (2 + blk_len);
        let mut neg_bi: Vec<(&str, Vec<u8>, Vec<u8>)> = Vec::new();
        // BI-N1: Censorship attack (mark tx2 with tlS2 as op=0 NonTl + recompute batch_digest!)
        {
            let mut w_bad = wit_bi.clone();
            w_bad[slot2_meta_off] = 0; // claim NonTl!
            let mut bp2 = b"TL-BLOCK-TX-BATCH-V2|".to_vec();
            bp2.extend_from_slice(&4u32.to_le_bytes());
            bp2.extend_from_slice(&encode_slot(0, h0, [0; 22], [0; 22], [0; 32], 0));
            bp2.extend_from_slice(&encode_slot(0, h1, [0; 22], [0; 22], [0; 32], 0));
            bp2.extend_from_slice(&encode_slot(0, h2, [0; 22], [0; 22], [0; 32], 0));
            bp2.extend_from_slice(&encode_slot(
                2, h3, alice_spk, alice_spk, receipt_id, 400_000,
            ));
            let mut p_bad = pub_bi.clone();
            p_bad[220..252].copy_from_slice(&sha256_bytes(&bp2));
            neg_bi.push(("censorship attack (mark tlS2 as NonTl)", p_bad, w_bad));
        }
        // BI-N2: Coinbase TL OP_RETURN smuggling
        {
            let bad_cb = make_raw_tx_native(
                &[(
                    [0u8; 32],
                    0xffff_ffff,
                    &[0x03, 0x76, 0x00, 0x00, 0x01, 0x02],
                    0xffff_ffff,
                )],
                &[(5_000_000_000, &bob_spk), (0, &tls2)],
                0,
            );
            let bad_h0 = bitcoin_chain::sha256d_native(&bad_cb);
            let bl0 = bitcoin_chain::sha256d_native(&[bad_h0, h1].concat());
            let bmr = bitcoin_chain::sha256d_native(&[bl0, ckpt_l1].concat());
            let mut p_bad = pub_bi.clone();
            p_bad[32..64].copy_from_slice(&bmr);
            let mut w_bad = wit_bi.clone();
            w_bad[dep_len + 130 + 1..dep_len + 130 + 1 + blk_len]
                .copy_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&bad_cb)?);
            neg_bi.push(("coinbase TL OP_RETURN smuggling", p_bad, w_bad));
        }
        // BI-N3: Spoofed parent tx (pass Bob's parent tx instead of Alice's!)
        {
            let mut w_bad = wit_bi.clone();
            w_bad[slot2_meta_off + 2..slot2_meta_off + 2 + blk_len]
                .copy_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&parent_bob)?);
            neg_bi.push(("spoofed parent sender tx", pub_bi.clone(), w_bad));
        }
        // BI-N4: Tampered checkpoint Merkle root
        {
            let mut p_bad = pub_bi.clone();
            p_bad[32] ^= 0x01;
            neg_bi.push(("tampered checkpoint Merkle root", p_bad, wit_bi.clone()));
        }
        // BI-N5: CVE-2012-2459 mutated deposit Merkle branch (sib0 == dep_txid at idx=1!)
        {
            let bad_l0 = bitcoin_chain::sha256d_native(&[dep_txid, dep_txid].concat());
            let bad_mr = bitcoin_chain::sha256d_native(&[bad_l0, dep_l1].concat());
            let mut p_bad = pub_bi.clone();
            p_bad[0..32].copy_from_slice(&bad_mr);
            let mut w_bad = wit_bi.clone();
            w_bad[dep_len + 2..dep_len + 2 + 32].copy_from_slice(&dep_txid);
            neg_bi.push(("CVE-2012-2459 mutated deposit Merkle branch", p_bad, w_bad));
        }
        // BI-N6: Wrong deposit output amount (990,001 != 990,000)
        {
            let mut p_bad = pub_bi.clone();
            p_bad[64 + 36..64 + 44].copy_from_slice(&990_001u64.to_le_bytes());
            neg_bi.push(("wrong deposit output amount", p_bad, wit_bi.clone()));
        }
        // BI-N7: Tampered block_tx_batch_digest
        {
            let mut p_bad = pub_bi.clone();
            p_bad[251] ^= 0x01;
            neg_bi.push(("tampered block_tx_batch_digest", p_bad, wit_bi.clone()));
        }
        // BI-N8: Wrong property ID inside tlS2 (165 != 164)
        {
            let mut bad_tls2 = tls2.clone();
            bad_tls2[9] = 165;
            let bad_tx2 = make_raw_tx_native(
                &[(parent_alice_txid, 0, &[], 0xffff_fffe)],
                &[(0, &bad_tls2), (18_000, &alice_spk)],
                0,
            );
            let bad_h2 = bitcoin_chain::sha256d_native(&bad_tx2);
            let bl1 = bitcoin_chain::sha256d_native(&[bad_h2, h3].concat());
            let bmr = bitcoin_chain::sha256d_native(&[ckpt_l0, bl1].concat());
            let mut p_bad = pub_bi.clone();
            p_bad[32..64].copy_from_slice(&bmr);
            let mut w_bad = wit_bi.clone();
            let tx2_off = dep_len + 130 + 1 + 2 * blk_len;
            w_bad[tx2_off..tx2_off + blk_len]
                .copy_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&bad_tx2)?);
            neg_bi.push(("wrong property ID in tlS2", p_bad, w_bad));
        }

        for (label, pr, wt) in neg_bi {
            let (shape, w, p) = bitcoin_chain::synth_block_inclusion_v2(&pr, &wt);
            if validate_satisfaction(&shape, &w, &p).is_ok() {
                return Err(format!("BLOCK-INCLUSION NEGATIVE CONTROL PASSED: {label}").into());
            }
        }
        eprintln!("  All 8 adversarial Block Inclusion negative controls REJECTED cleanly!");
    }

    Ok(())
}

fn native_tl_state_root(
    genesis: &[u8; 32],
    height: u64,
    block_hash: &[u8; 32],
    holders: &[([u8; 22], u64)],
    receipts: &[[u8; 32]],
    fee_sink: u64,
) -> [u8; 32] {
    let mut bal = b"TL-BALANCES-ROOT-V1|".to_vec();
    bal.extend_from_slice(&(holders.len() as u32).to_be_bytes());
    for (spk, amt) in holders {
        let acct = hex_encode(spk);
        bal.extend_from_slice(&(acct.len() as u32).to_be_bytes());
        bal.extend_from_slice(acct.as_bytes());
        bal.extend_from_slice(&164u32.to_be_bytes());
        bal.extend_from_slice(&(u128::from(*amt)).to_be_bytes());
    }
    let bal_root = sha256_bytes(&bal);
    let ch_root = sha256_bytes(&[b"TL-CHANNELS-ROOT-V1|".as_slice(), &[0u8; 4]].concat());
    let pw_root =
        sha256_bytes(&[b"TL-PENDING-WITHDRAWALS-ROOT-V1|".as_slice(), &[0u8; 4]].concat());
    let mut rcpt = b"TL-DEPOSIT-RECEIPTS-ROOT-V1|".to_vec();
    rcpt.extend_from_slice(&(receipts.len() as u32).to_be_bytes());
    for r in receipts {
        rcpt.extend_from_slice(r);
    }
    let rcpt_root = sha256_bytes(&rcpt);
    let mut fs = b"TL-FEE-SINKS-ROOT-V1|".to_vec();
    if fee_sink == 0 {
        fs.extend_from_slice(&0u32.to_be_bytes());
    } else {
        fs.extend_from_slice(&1u32.to_be_bytes());
        fs.extend_from_slice(&164u32.to_be_bytes());
        fs.extend_from_slice(&(u128::from(fee_sink)).to_be_bytes());
    }
    let fs_root = sha256_bytes(&fs);

    let mut st = b"TL-STATE-ROOT-V1|".to_vec();
    st.extend_from_slice(&7u32.to_be_bytes());
    st.extend_from_slice(b"testnet");
    st.extend_from_slice(genesis);
    st.extend_from_slice(&height.to_be_bytes());
    st.extend_from_slice(block_hash);
    st.extend_from_slice(&bal_root);
    st.extend_from_slice(&ch_root);
    st.extend_from_slice(&pw_root);
    st.extend_from_slice(&rcpt_root);
    st.extend_from_slice(&fs_root);
    sha256_bytes(&st)
}

fn run_block_state_self_tests() -> Result<(), Box<dyn std::error::Error>> {
    eprintln!(
        "[self-test] 6. General TL Block & Partial/Full Withdrawal R1CS (positive + 10 negative controls)..."
    );
    let genesis: [u8; 32] = hex_decode(tl_block::SIGNET_GENESIS_HEX).try_into().unwrap();
    let mut alice = [0u8; 22];
    alice[0] = 0x00;
    alice[1] = 0x14;
    alice[2..].fill(0x11);
    let mut bob = [0u8; 22];
    bob[0] = 0x00;
    bob[1] = 0x14;
    bob[2..].fill(0x22);

    let mut dep_spk = [0u8; 34];
    dep_spk[0] = 0x00;
    dep_spk[1] = 0x20;
    dep_spk[2..].fill(0xaa);
    let mut guard_spk = [0u8; 34];
    guard_spk[0] = 0x00;
    guard_spk[1] = 0x20;
    guard_spk[2..].fill(0xbb);
    let mut res_spk = [0u8; 34];
    res_spk[0] = 0x00;
    res_spk[1] = 0x20;
    res_spk[2..].fill(0xcc);

    let dep_txid_wire = [0x51u8; 32];
    let mut dep_coin = Vec::with_capacity(78);
    dep_coin.extend_from_slice(&dep_txid_wire);
    dep_coin.extend_from_slice(&0u32.to_le_bytes());
    dep_coin.extend_from_slice(&990_000u64.to_le_bytes());
    dep_coin.extend_from_slice(&dep_spk);

    let mut guard_coin = Vec::with_capacity(78);
    guard_coin.extend_from_slice(&dep_txid_wire);
    guard_coin.extend_from_slice(&1u32.to_le_bytes());
    guard_coin.extend_from_slice(&10_000u64.to_le_bytes());
    guard_coin.extend_from_slice(&guard_spk);

    let mut rid_pre = b"TL-RECEIPT-V1|signet-51|".to_vec();
    rid_pre.extend_from_slice(&genesis);
    rid_pre.extend_from_slice(&dep_coin);
    rid_pre.extend_from_slice(&164u32.to_be_bytes());
    rid_pre.extend_from_slice(&alice);
    let dep_rid = sha256_bytes(&rid_pre);

    let prev_h = 117u64;
    let prev_blk = [0x61u8; 32];
    let ckpt_h = 118u64;
    let ckpt_blk = [0x62u8; 32];
    let att_root = [0x73u8; 32];
    let expiry = 130u64;
    let locktime = 500_000_000u32;

    let pre_root = native_tl_state_root(
        &genesis,
        prev_h,
        &prev_blk,
        &[(alice, 990_000)],
        &[dep_rid],
        0,
    );

    let encode_slot = |op: u8,
                       txid_d: [u8; 32],
                       snd: [u8; 22],
                       rcp: [u8; 22],
                       rid: [u8; 32],
                       amt: u64|
     -> [u8; 118] {
        let mut s = [0u8; 118];
        s[0] = 1;
        s[1] = op;
        s[2..34].copy_from_slice(&txid_d);
        s[34..56].copy_from_slice(&snd);
        s[56..78].copy_from_slice(&rcp);
        s[78..110].copy_from_slice(&rid);
        s[110..118].copy_from_slice(&amt.to_le_bytes());
        s
    };

    let build_case = |slots: &[[u8; 118]],
                      post_holders: &[([u8; 22], u64)],
                      post_fee: u64,
                      w_holder: [u8; 22],
                      w_amt: u64,
                      w_txid: [u8; 32]|
     -> (Vec<u8>, Vec<u8>) {
        let mut ev_pre = b"TL-REDEEM-V2|signet-51|".to_vec();
        ev_pre.extend_from_slice(&dep_rid);
        ev_pre.extend_from_slice(&w_txid);
        ev_pre.extend_from_slice(&pre_root);
        ev_pre.extend_from_slice(&w_amt.to_le_bytes());
        let event = sha256_bytes(&ev_pre);
        let mut post_rcpts = vec![dep_rid, event];
        post_rcpts.sort();
        let post_root = native_tl_state_root(
            &genesis,
            ckpt_h,
            &ckpt_blk,
            post_holders,
            &post_rcpts,
            post_fee,
        );

        let mut bp = b"TL-BLOCK-TX-BATCH-V2|".to_vec();
        bp.extend_from_slice(&(slots.len() as u32).to_le_bytes());
        for i in 0..4 {
            if let Some(s) = slots.get(i) {
                bp.extend_from_slice(s);
            } else {
                bp.extend_from_slice(&[0u8; 118]);
            }
        }
        let batch_digest = sha256_bytes(&bp);

        let residual_sats = 990_000u64 + 10_000 - w_amt - 1 - 2500;
        let mut marker = vec![0x6a, 0x61, 32];
        marker.extend_from_slice(&event);
        let mut raw_tx = Vec::with_capacity(210);
        raw_tx.extend_from_slice(&[2, 0, 0, 0, 2]);
        raw_tx.extend_from_slice(&dep_coin[..36]);
        raw_tx.extend_from_slice(&[0, 1, 0, 0, 128]);
        raw_tx.extend_from_slice(&guard_coin[..36]);
        raw_tx.extend_from_slice(&[0, 7, 0, 0, 0, 3]);
        raw_tx.extend_from_slice(&w_amt.to_le_bytes());
        raw_tx.push(22);
        raw_tx.extend_from_slice(&w_holder);
        raw_tx.extend_from_slice(&1u64.to_le_bytes());
        raw_tx.push(35);
        raw_tx.extend_from_slice(&marker);
        raw_tx.extend_from_slice(&residual_sats.to_le_bytes());
        raw_tx.push(34);
        raw_tx.extend_from_slice(&res_spk);
        raw_tx.extend_from_slice(&locktime.to_le_bytes());
        assert_eq!(raw_tx.len(), 210);

        let push_field = |dst: &mut Vec<u8>, x: &[u8]| {
            dst.extend_from_slice(&(x.len() as u32).to_be_bytes());
            dst.extend_from_slice(x);
        };
        let mut cp_pre = b"TL-STATE-ORACLE-CHECKPOINT-V1|".to_vec();
        cp_pre.extend_from_slice(&1u64.to_be_bytes());
        cp_pre.extend_from_slice(&pre_root);
        cp_pre.extend_from_slice(&post_root);
        push_field(&mut cp_pre, b"multi-attestor-quorum");
        push_field(&mut cp_pre, b"tl-oracle-quorum-2of3-v1");
        cp_pre.extend_from_slice(&att_root);
        cp_pre.extend_from_slice(&ckpt_h.to_be_bytes());
        cp_pre.extend_from_slice(&6u64.to_be_bytes());
        cp_pre.push(0);
        let cp_digest = sha256_bytes(&cp_pre);

        let funding = sha256_bytes(
            &[
                b"TL-FUNDING-SET-V2|signet-51|".as_slice(),
                &dep_coin,
                &guard_coin,
            ]
            .concat(),
        );
        let mut pay_pre = b"TL-PAYOUT-VECTOR-V2|".to_vec();
        pay_pre.extend_from_slice(&2u32.to_be_bytes());
        pay_pre.extend_from_slice(&w_amt.to_le_bytes());
        pay_pre.extend_from_slice(&22u32.to_be_bytes());
        pay_pre.extend_from_slice(&w_holder);
        pay_pre.extend_from_slice(&1u64.to_le_bytes());
        pay_pre.extend_from_slice(&35u32.to_be_bytes());
        pay_pre.extend_from_slice(&marker);
        let pay_hash = sha256_bytes(&pay_pre);

        let vault_id = format!("pqsbw1_{}", hex_encode(&res_spk[2..]));
        let mut econ_pre = b"TL-WHIR-ORACLE-SETTLEMENT-V1|".to_vec();
        econ_pre.extend_from_slice(&cp_digest);
        econ_pre.extend_from_slice(&funding);
        econ_pre.extend_from_slice(&1_000_000u128.to_be_bytes());
        econ_pre.extend_from_slice(&pay_hash);
        push_field(&mut econ_pre, vault_id.as_bytes());
        push_field(&mut econ_pre, b"segwit-p2wsh-tags-v1");
        econ_pre.extend_from_slice(&u128::from(residual_sats).to_be_bytes());
        econ_pre.extend_from_slice(&2500u128.to_be_bytes());
        econ_pre.extend_from_slice(&expiry.to_be_bytes());
        econ_pre.push(1);
        push_field(&mut econ_pre, b"shz/espresso-release-pqgc05/v1");
        push_field(&mut econ_pre, b"JohnsonBound");
        let econ = sha256_bytes(&econ_pre);

        let mut stmt_pre = b"TL-WHIR-ORACLE-SETTLEMENT-V2|signet-51|r1_f6_4_p16|ALL|".to_vec();
        stmt_pre.extend_from_slice(&econ);
        stmt_pre.extend_from_slice(&ckpt_blk);
        stmt_pre.extend_from_slice(&sha256_bytes(&raw_tx));
        let stmt_digest = sha256_bytes(&stmt_pre);

        let mut pub_bs = Vec::with_capacity(tl_block::BLOCK_STATE_PUBLIC_LEN);
        pub_bs.extend_from_slice(&dep_coin);
        pub_bs.extend_from_slice(&guard_coin);
        pub_bs.extend_from_slice(&dep_rid);
        pub_bs.extend_from_slice(&prev_h.to_le_bytes());
        pub_bs.extend_from_slice(&prev_blk);
        pub_bs.extend_from_slice(&pre_root);
        pub_bs.extend_from_slice(&ckpt_h.to_le_bytes());
        pub_bs.extend_from_slice(&ckpt_blk);
        pub_bs.extend_from_slice(&post_root);
        pub_bs.extend_from_slice(&batch_digest);
        pub_bs.extend_from_slice(&att_root);
        pub_bs.extend_from_slice(&expiry.to_le_bytes());
        pub_bs.extend_from_slice(&cp_digest);
        pub_bs.extend_from_slice(&stmt_digest);
        pub_bs.extend_from_slice(&raw_tx);
        assert_eq!(pub_bs.len(), tl_block::BLOCK_STATE_PUBLIC_LEN);

        let mut wit_bs = Vec::with_capacity(tl_block::BLOCK_STATE_WITNESS_LEN);
        wit_bs.extend_from_slice(&alice);
        wit_bs.push(1); // pre_h_cnt
        wit_bs.extend_from_slice(&alice);
        wit_bs.extend_from_slice(&990_000u64.to_le_bytes());
        wit_bs.extend_from_slice(&[0u8; 3 * 30]);
        wit_bs.push(1); // pre_r_cnt
        wit_bs.extend_from_slice(&dep_rid);
        wit_bs.extend_from_slice(&[0u8; 3 * 32]);
        wit_bs.extend_from_slice(&0u64.to_le_bytes()); // pre_fee_sink
        wit_bs.push(slots.len() as u8);
        for i in 0..4 {
            if let Some(s) = slots.get(i) {
                wit_bs.extend_from_slice(s);
            } else {
                wit_bs.extend_from_slice(&[0u8; 118]);
            }
        }
        wit_bs.push(post_holders.len() as u8);
        for i in 0..4 {
            if let Some(&(spk, bal)) = post_holders.get(i) {
                wit_bs.extend_from_slice(&spk);
                wit_bs.extend_from_slice(&bal.to_le_bytes());
            } else {
                wit_bs.extend_from_slice(&[0u8; 30]);
            }
        }
        wit_bs.push(post_rcpts.len() as u8);
        for i in 0..4 {
            if let Some(r) = post_rcpts.get(i) {
                wit_bs.extend_from_slice(r);
            } else {
                wit_bs.extend_from_slice(&[0u8; 32]);
            }
        }
        wit_bs.extend_from_slice(&post_fee.to_le_bytes());
        assert_eq!(wit_bs.len(), tl_block::BLOCK_STATE_WITNESS_LEN);
        (pub_bs, wit_bs)
    };

    // Positive 1: Multi-holder general block (coinbase + Send 300k + FeeSink 10k + Partial Redeem 400k!)
    // Remaining: Alice=280k, Bob=300k, fee_sink=10k, total supply=590k, residual=597,499 >= 590,000!
    let partial_slots = [
        encode_slot(0, [0x10; 32], [0; 22], [0; 22], [0; 32], 0),
        encode_slot(1, [0x20; 32], alice, bob, [0; 32], 300_000),
        encode_slot(3, [0x30; 32], alice, [0; 22], [0; 32], 10_000),
        encode_slot(2, [0x40; 32], alice, alice, dep_rid, 400_000),
    ];
    let (pub_partial, wit_partial) = build_case(
        &partial_slots,
        &[(alice, 280_000), (bob, 300_000)],
        10_000,
        alice,
        400_000,
        [0x40; 32],
    );
    let (shape, w, p) = tl_block::synth_general_block_redemption_v2(&pub_partial, &wit_partial);
    validate_satisfaction(&shape, &w, &p)
        .map_err(|e| format!("block-state partial withdrawal failed: {e:?}"))?;
    eprintln!(
        "  General TL Block & Partial Withdrawal R1CS stats: {}",
        shape_stats(&shape)
    );

    // Positive 2: Full withdrawal (0 remaining holders, supply=0, residual=7,499)!
    let full_slots = [
        encode_slot(0, [0x11; 32], [0; 22], [0; 22], [0; 32], 0),
        encode_slot(2, [0x41; 32], alice, alice, dep_rid, 990_000),
    ];
    let (pub_full, wit_full) = build_case(&full_slots, &[], 0, alice, 990_000, [0x41; 32]);
    let (sf, wf, pf) = tl_block::synth_general_block_redemption_v2(&pub_full, &wit_full);
    validate_satisfaction(&sf, &wf, &pf)
        .map_err(|e| format!("block-state full withdrawal failed: {e:?}"))?;

    // 10 adversarial negative controls!
    let mut neg_bs: Vec<(&str, Vec<u8>, Vec<u8>)> = Vec::new();
    // BS-N1: Unbacked partial withdrawal (shrink guardian to 1,000 -> residual 588,499 < 590,000!)
    {
        let mut p_bad = pub_partial.clone();
        p_bad[78 + 36..78 + 44].copy_from_slice(&1_000u64.to_le_bytes());
        p_bad[468 + 163..468 + 171].copy_from_slice(&588_499u64.to_le_bytes());
        neg_bs.push((
            "unbacked residual < post_supply",
            p_bad,
            wit_partial.clone(),
        ));
    }
    // BS-N2: Over-withdrawal (Alice tries to redeem 690,000 when she only has 680,000 left!)
    {
        let bad_slots = [
            encode_slot(0, [0x10; 32], [0; 22], [0; 22], [0; 32], 0),
            encode_slot(1, [0x20; 32], alice, bob, [0; 32], 300_000),
            encode_slot(3, [0x30; 32], alice, [0; 22], [0; 32], 10_000),
            encode_slot(2, [0x40; 32], alice, alice, dep_rid, 690_000),
        ];
        let (pb, wb) = build_case(
            &bad_slots,
            &[(bob, 300_000)],
            10_000,
            alice,
            690_000,
            [0x40; 32],
        );
        neg_bs.push(("over-withdrawal exceeding balance", pb, wb));
    }
    // BS-N3: Conservation violation (inflate Bob's post-balance by +1 sat)
    {
        let (pb, wb) = build_case(
            &partial_slots,
            &[(alice, 280_000), (bob, 300_001)],
            10_000,
            alice,
            400_000,
            [0x40; 32],
        );
        neg_bs.push(("conservation violation +1 sat", pb, wb));
    }
    // BS-N4: Unsorted post_holders (Bob before Alice!)
    {
        let (pb, wb) = build_case(
            &partial_slots,
            &[(bob, 300_000), (alice, 280_000)],
            10_000,
            alice,
            400_000,
            [0x40; 32],
        );
        neg_bs.push(("unsorted post_holders", pb, wb));
    }
    // BS-N5: Redirected L1 payout destination (Bob receives Alice's redemption on L1!)
    {
        let (pb, wb) = build_case(
            &partial_slots,
            &[(alice, 280_000), (bob, 300_000)],
            10_000,
            bob,
            400_000,
            [0x40; 32],
        );
        neg_bs.push(("redirected L1 payout destination", pb, wb));
    }
    // BS-N6: Wrong block_tx_batch_digest
    {
        let mut pb = pub_partial.clone();
        pb[332] ^= 0x01;
        neg_bs.push(("wrong block_tx_batch_digest", pb, wit_partial.clone()));
    }
    // BS-N7: Omitted fee_sink in post state
    {
        let (pb, wb) = build_case(
            &partial_slots,
            &[(alice, 280_000), (bob, 300_000)],
            0,
            alice,
            400_000,
            [0x40; 32],
        );
        neg_bs.push(("omitted fee_sink in post state", pb, wb));
    }
    // BS-N8: Unknown receipt_id in Redeem
    {
        let bad_slots = [
            encode_slot(0, [0x10; 32], [0; 22], [0; 22], [0; 32], 0),
            encode_slot(1, [0x20; 32], alice, bob, [0; 32], 300_000),
            encode_slot(3, [0x30; 32], alice, [0; 22], [0; 32], 10_000),
            encode_slot(2, [0x40; 32], alice, alice, [0xee; 32], 400_000),
        ];
        let (pb, wb) = build_case(
            &bad_slots,
            &[(alice, 280_000), (bob, 300_000)],
            10_000,
            alice,
            400_000,
            [0x40; 32],
        );
        neg_bs.push(("unknown receipt_id in Redeem", pb, wb));
    }
    // BS-N9: Duplicate redemption in same block
    {
        let bad_slots = [
            encode_slot(0, [0x10; 32], [0; 22], [0; 22], [0; 32], 0),
            encode_slot(2, [0x20; 32], alice, alice, dep_rid, 200_000),
            encode_slot(2, [0x40; 32], alice, alice, dep_rid, 200_000),
        ];
        let (pb, wb) = build_case(
            &bad_slots,
            &[(alice, 590_000)],
            0,
            alice,
            200_000,
            [0x40; 32],
        );
        neg_bs.push(("duplicate redemption in same block", pb, wb));
    }
    // BS-N10: Tampered 1-sat OP_RETURN marker (wrong event hash!)
    {
        let mut pb = pub_partial.clone();
        pb[468 + 131] ^= 0x01;
        neg_bs.push(("tampered 1-sat OP_RETURN marker", pb, wit_partial.clone()));
    }

    for (label, pr, wt) in neg_bs {
        let (shape, w, p) = tl_block::synth_general_block_redemption_v2(&pr, &wt);
        if validate_satisfaction(&shape, &w, &p).is_ok() {
            return Err(format!("BLOCK-STATE NEGATIVE CONTROL PASSED: {label}").into());
        }
    }
    eprintln!("  All 10 adversarial General TL Block negative controls REJECTED cleanly!");
    Ok(())
}

fn run_clearing_v3_self_tests() -> Result<(), Box<dyn std::error::Error>> {
    eprintln!(
        "[self-test] 7. V3 Multi-Depositor Clearing Inclusion & PnL Sweep R1CS (positive + short-wins + 13 negative controls)..."
    );
    let genesis: [u8; 32] = hex_decode(tl_block::SIGNET_GENESIS_HEX).try_into().unwrap();
    let mut alice = [0u8; 22];
    alice[0] = 0x00;
    alice[1] = 0x14;
    alice[2..].fill(0x11);
    let mut bob = [0u8; 22];
    bob[0] = 0x00;
    bob[1] = 0x14;
    bob[2..].fill(0x22);
    let mut carol = [0u8; 22];
    carol[0] = 0x00;
    carol[1] = 0x14;
    carol[2..].fill(0x33);

    let mut dep_spk = [0u8; 34];
    dep_spk[0] = 0x00;
    dep_spk[1] = 0x20;
    dep_spk[2..].fill(0xaa);
    let mut guard_spk = [0u8; 34];
    guard_spk[0] = 0x00;
    guard_spk[1] = 0x20;
    guard_spk[2..].fill(0xbb);
    let mut res_spk = [0u8; 34];
    res_spk[0] = 0x00;
    res_spk[1] = 0x20;
    res_spk[2..].fill(0xcc);

    // Build deposit tx + parent txs for Bob and Alice
    let dep_raw = make_raw_tx_native(
        &[([0x55u8; 32], 0, &[], 0xffff_fffe)],
        &[(990_000, &dep_spk), (10_000, &guard_spk), (50_000, &alice)],
        0,
    );
    let dep_txid_wire = bitcoin_chain::sha256d_native(&dep_raw);
    let dep_cb_txid = [0x12u8; 32];
    let dep_merkle_root = bitcoin_chain::sha256d_native(&[dep_cb_txid, dep_txid_wire].concat());
    let mut dep_sibs = [0u8; 128];
    dep_sibs[0..32].copy_from_slice(&dep_cb_txid);

    let mut dep_coin = Vec::with_capacity(78);
    dep_coin.extend_from_slice(&dep_txid_wire);
    dep_coin.extend_from_slice(&0u32.to_le_bytes());
    dep_coin.extend_from_slice(&990_000u64.to_le_bytes());
    dep_coin.extend_from_slice(&dep_spk);

    let mut guard_coin = Vec::with_capacity(78);
    guard_coin.extend_from_slice(&dep_txid_wire);
    guard_coin.extend_from_slice(&1u32.to_le_bytes());
    guard_coin.extend_from_slice(&10_000u64.to_le_bytes());
    guard_coin.extend_from_slice(&guard_spk);

    let mut dep_rid_pre = b"TL-MULTI-RECEIPT-V3|signet-51|".to_vec();
    dep_rid_pre.extend_from_slice(&genesis);
    dep_rid_pre.extend_from_slice(&dep_coin);
    dep_rid_pre.extend_from_slice(&164u32.to_be_bytes());
    dep_rid_pre.extend_from_slice(&3u32.to_le_bytes());
    for &(spk, amt) in &[(alice, 400_000u64), (bob, 400_000), (carol, 190_000)] {
        dep_rid_pre.extend_from_slice(&spk);
        dep_rid_pre.extend_from_slice(&amt.to_le_bytes());
    }
    dep_rid_pre.extend_from_slice(&[0u8; 30]);
    assert_eq!(dep_rid_pre.len(), 268);
    let dep_rid = sha256_bytes(&dep_rid_pre);

    let make_tlk2 = |long_h: &[u8; 22],
                     short_h: &[u8; 22],
                     cid: u32,
                     open_p: u32,
                     close_p: u32,
                     qty: u32|
     -> Vec<u8> {
        let mut s = vec![0x6a, 70];
        s.extend_from_slice(b"tlK2");
        s.extend_from_slice(&164u32.to_be_bytes());
        s.extend_from_slice(long_h);
        s.extend_from_slice(short_h);
        s.extend_from_slice(&cid.to_le_bytes());
        s.extend_from_slice(&open_p.to_le_bytes());
        s.extend_from_slice(&close_p.to_le_bytes());
        s.extend_from_slice(&qty.to_le_bytes());
        s.extend_from_slice(&[0u8; 2]);
        assert_eq!(s.len(), 72);
        s
    };

    let parent_alice = make_raw_tx_native(
        &[([0x77u8; 32], 0, &[], 0xffff_fffe)],
        &[(20_000, &alice)],
        0,
    );
    let parent_alice_txid = bitcoin_chain::sha256d_native(&parent_alice);
    let parent_bob = make_raw_tx_native(
        &[([0x88u8; 32], 0, &[], 0xffff_fffe)],
        &[(25_000, &bob), (24_000, &bob)],
        0,
    );
    let parent_bob_txid = bitcoin_chain::sha256d_native(&parent_bob);

    // Part A: `tl/clearing-inclusion/v3` positive + 5 negative controls
    let mut wit_commit_spk = vec![0x6a, 0x24, 0xaa, 0x21, 0xa9, 0xed];
    wit_commit_spk.extend_from_slice(&[0x33u8; 32]);
    let tx0 = make_raw_tx_native(
        &[(
            [0u8; 32],
            0xffff_ffff,
            &[0x03, 0x76, 0x00, 0x00, 0x01, 0x02],
            0xffff_ffff,
        )],
        &[(5_000_000_000, &bob), (0, &wit_commit_spk)],
        0,
    );
    let tlk2_1 = make_tlk2(&alice, &bob, 1, 10, 12, 1);
    let tx1 = make_raw_tx_native(
        &[(parent_bob_txid, 0, &[], 0xffff_fffe)],
        &[(0, &tlk2_1), (24_000, &bob)],
        0,
    );
    let tlk2_2 = make_tlk2(&carol, &bob, 1, 12, 13, 1);
    let tx2 = make_raw_tx_native(
        &[(parent_bob_txid, 1, &[], 0xffff_fffe)],
        &[(0, &tlk2_2), (23_000, &bob)],
        0,
    );
    let mut tlr2 = vec![0x6a, 49];
    tlr2.extend_from_slice(b"tlR2");
    tlr2.extend_from_slice(&164u32.to_be_bytes());
    tlr2.extend_from_slice(&dep_rid);
    tlr2.extend_from_slice(&595_000u64.to_le_bytes());
    tlr2.push(0);
    let tx3 = make_raw_tx_native(
        &[(parent_alice_txid, 0, &[], 0xffff_fffe)],
        &[(19_000, &alice), (0, &tlr2)],
        0,
    );

    let h0 = bitcoin_chain::sha256d_native(&tx0);
    let h1 = bitcoin_chain::sha256d_native(&tx1);
    let h2 = bitcoin_chain::sha256d_native(&tx2);
    let h3 = bitcoin_chain::sha256d_native(&tx3);
    let ckpt_l0 = bitcoin_chain::sha256d_native(&[h0, h1].concat());
    let ckpt_l1 = bitcoin_chain::sha256d_native(&[h2, h3].concat());
    let ckpt_merkle_root = bitcoin_chain::sha256d_native(&[ckpt_l0, ckpt_l1].concat());

    let encode_clear_slot = |txid_w: [u8; 32],
                             long_h: [u8; 22],
                             short_h: [u8; 22],
                             cid: u32,
                             open_p: u32,
                             close_p: u32,
                             qty: u32|
     -> [u8; 118] {
        let mut s = [0u8; 118];
        s[0] = 1;
        s[1] = 5;
        s[2..34].copy_from_slice(&rev32(txid_w));
        s[34..56].copy_from_slice(&long_h);
        s[56..78].copy_from_slice(&short_h);
        s[78..82].copy_from_slice(&cid.to_le_bytes());
        s[82..86].copy_from_slice(&open_p.to_le_bytes());
        s[86..90].copy_from_slice(&close_p.to_le_bytes());
        s[90..94].copy_from_slice(&qty.to_le_bytes());
        s[94..102].copy_from_slice(&100_000u64.to_le_bytes());
        s
    };
    let encode_slot = |op: u8,
                       txid_w: [u8; 32],
                       snd: [u8; 22],
                       rcp: [u8; 22],
                       rid: [u8; 32],
                       amt: u64|
     -> [u8; 118] {
        let mut s = [0u8; 118];
        s[0] = 1;
        s[1] = op;
        s[2..34].copy_from_slice(&rev32(txid_w));
        s[34..56].copy_from_slice(&snd);
        s[56..78].copy_from_slice(&rcp);
        s[78..110].copy_from_slice(&rid);
        s[110..118].copy_from_slice(&amt.to_le_bytes());
        s
    };

    let s0 = encode_slot(0, h0, [0; 22], [0; 22], [0; 32], 0);
    let s1 = encode_clear_slot(h1, alice, bob, 1, 10, 12, 1);
    let s2 = encode_clear_slot(h2, carol, bob, 1, 12, 13, 1);
    let s3 = encode_slot(2, h3, alice, alice, dep_rid, 595_000);
    let mut batch_pre = b"TL-BLOCK-TX-BATCH-V2|".to_vec();
    batch_pre.extend_from_slice(&4u32.to_le_bytes());
    for sl in &[s0, s1, s2, s3] {
        batch_pre.extend_from_slice(sl);
    }
    let batch_digest = sha256_bytes(&batch_pre);

    let mut pub_ci = Vec::with_capacity(bitcoin_chain::BLOCK_INCLUSION_PUBLIC_LEN);
    pub_ci.extend_from_slice(&dep_merkle_root);
    pub_ci.extend_from_slice(&ckpt_merkle_root);
    pub_ci.extend_from_slice(&dep_coin);
    pub_ci.extend_from_slice(&guard_coin);
    pub_ci.extend_from_slice(&batch_digest);
    assert_eq!(pub_ci.len(), bitcoin_chain::BLOCK_INCLUSION_PUBLIC_LEN);

    let mut wit_ci = Vec::with_capacity(bitcoin_chain::BLOCK_INCLUSION_WITNESS_LEN);
    wit_ci.extend_from_slice(&bitcoin_chain::pack_dep_tx_witness_record(&dep_raw)?);
    wit_ci.push(1);
    wit_ci.push(2);
    wit_ci.extend_from_slice(&dep_sibs);
    wit_ci.push(4);
    wit_ci.extend_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&tx0)?);
    wit_ci.extend_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&tx1)?);
    wit_ci.extend_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&tx2)?);
    wit_ci.extend_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&tx3)?);
    wit_ci.push(5);
    wit_ci.push(0);
    wit_ci.extend_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&parent_bob)?);
    wit_ci.push(5);
    wit_ci.push(0);
    wit_ci.extend_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&parent_bob)?);
    wit_ci.push(2);
    wit_ci.push(1);
    wit_ci.extend_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&parent_alice)?);
    assert_eq!(wit_ci.len(), bitcoin_chain::BLOCK_INCLUSION_WITNESS_LEN);

    let (ci_shape, ci_w, ci_p) = bitcoin_chain::synth_clearing_inclusion_v3(&pub_ci, &wit_ci);
    validate_satisfaction(&ci_shape, &ci_w, &ci_p)
        .map_err(|e| format!("clearing-inclusion valid case failed: {e:?}"))?;
    eprintln!(
        "  Clearing Inclusion V3 R1CS stats: {}",
        shape_stats(&ci_shape)
    );

    let dep_len = bitcoin_chain::DEP_TX_WIT_REC_LEN;
    let blk_len = bitcoin_chain::BLOCK_TX_WIT_REC_LEN;
    let slot1_meta_off = dep_len + 130 + 1 + 4 * blk_len;
    let mut neg_ci: Vec<(&str, Vec<u8>, Vec<u8>)> = Vec::new();
    // CI-N1: Tampered tlK2 close price (batch claims 13 while L1 tx1 says 12)
    {
        let bad_s1 = encode_clear_slot(h1, alice, bob, 1, 10, 13, 1);
        let mut bp = b"TL-BLOCK-TX-BATCH-V2|".to_vec();
        bp.extend_from_slice(&4u32.to_le_bytes());
        for sl in &[s0, bad_s1, s2, s3] {
            bp.extend_from_slice(sl);
        }
        let mut pb = pub_ci.clone();
        pb[220..252].copy_from_slice(&sha256_bytes(&bp));
        neg_ci.push(("tampered tlK2 close price", pb, wit_ci.clone()));
    }
    // CI-N2: Spoofed vin[0] parent (Alice's parent tx instead of short_holder Bob!)
    {
        let mut wb = wit_ci.clone();
        wb[slot1_meta_off + 2..slot1_meta_off + 2 + blk_len]
            .copy_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&parent_alice)?);
        neg_ci.push(("spoofed tlK2 short_holder parent", pub_ci.clone(), wb));
    }
    // CI-N3: Censorship attack (mark tlK2 slot1 as NonTl + recompute batch!)
    {
        let mut wb = wit_ci.clone();
        wb[slot1_meta_off] = 0;
        let bad_s1 = encode_slot(0, h1, [0; 22], [0; 22], [0; 32], 0);
        let mut bp = b"TL-BLOCK-TX-BATCH-V2|".to_vec();
        bp.extend_from_slice(&4u32.to_le_bytes());
        for sl in &[s0, bad_s1, s2, s3] {
            bp.extend_from_slice(sl);
        }
        let mut pb = pub_ci.clone();
        pb[220..252].copy_from_slice(&sha256_bytes(&bp));
        neg_ci.push(("censorship attack marking tlK2 as NonTl", pb, wb));
    }
    // CI-N4: Coinbase tlK2 smuggling
    {
        let bad_cb = make_raw_tx_native(
            &[(
                [0u8; 32],
                0xffff_ffff,
                &[0x03, 0x76, 0x00, 0x00, 0x01, 0x02],
                0xffff_ffff,
            )],
            &[(5_000_000_000, &bob), (0, &tlk2_1)],
            0,
        );
        let bh0 = bitcoin_chain::sha256d_native(&bad_cb);
        let bl0 = bitcoin_chain::sha256d_native(&[bh0, h1].concat());
        let bmr = bitcoin_chain::sha256d_native(&[bl0, ckpt_l1].concat());
        let mut pb = pub_ci.clone();
        pb[32..64].copy_from_slice(&bmr);
        let mut wb = wit_ci.clone();
        wb[dep_len + 130 + 1..dep_len + 130 + 1 + blk_len]
            .copy_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&bad_cb)?);
        neg_ci.push(("coinbase tlK2 smuggling", pb, wb));
    }
    // CI-N5: Wrong property ID inside tlK2 (165 != 164)
    {
        let mut bad_k = tlk2_1.clone();
        bad_k[9] = 165;
        let btx1 = make_raw_tx_native(
            &[(parent_bob_txid, 0, &[], 0xffff_fffe)],
            &[(0, &bad_k), (24_000, &bob)],
            0,
        );
        let bh1 = bitcoin_chain::sha256d_native(&btx1);
        let bl0 = bitcoin_chain::sha256d_native(&[h0, bh1].concat());
        let bmr = bitcoin_chain::sha256d_native(&[bl0, ckpt_l1].concat());
        let mut pb = pub_ci.clone();
        pb[32..64].copy_from_slice(&bmr);
        let mut wb = wit_ci.clone();
        let tx1_off = dep_len + 130 + 1 + blk_len;
        wb[tx1_off..tx1_off + blk_len]
            .copy_from_slice(&bitcoin_chain::pack_block_tx_witness_record(&btx1)?);
        neg_ci.push(("wrong property ID in tlK2", pb, wb));
    }
    for (label, pr, wt) in neg_ci {
        let (shape, w, p) = bitcoin_chain::synth_clearing_inclusion_v3(&pr, &wt);
        if validate_satisfaction(&shape, &w, &p).is_ok() {
            return Err(format!("CLEARING-INCLUSION NEGATIVE CONTROL PASSED: {label}").into());
        }
    }

    // Part B: `tl/clearing-settlement/v3` positive + short-wins + 8 negative controls
    let prev_h = 117u64;
    let prev_blk = [0x61u8; 32];
    let ckpt_h = 118u64;
    let ckpt_blk = [0x62u8; 32];
    let att_root = [0x73u8; 32];
    let expiry = 130u64;
    let locktime = 500_000_000u32;
    let pre_holders_init = [(alice, 400_000u64), (bob, 400_000), (carol, 190_000)];
    let pre_root = native_tl_state_root(
        &genesis,
        prev_h,
        &prev_blk,
        &pre_holders_init,
        &[dep_rid],
        0,
    );

    let build_v3_case = |slots: &[[u8; 118]],
                         post_holders: &[([u8; 22], u64)],
                         post_fee: u64,
                         w_holder: [u8; 22],
                         w_amt: u64,
                         w_txid_disp: [u8; 32]|
     -> (Vec<u8>, Vec<u8>) {
        let mut ev_pre = b"TL-REDEEM-V2|signet-51|".to_vec();
        ev_pre.extend_from_slice(&dep_rid);
        ev_pre.extend_from_slice(&w_txid_disp);
        ev_pre.extend_from_slice(&pre_root);
        ev_pre.extend_from_slice(&w_amt.to_le_bytes());
        let event = sha256_bytes(&ev_pre);
        let mut post_rcpts = vec![dep_rid, event];
        post_rcpts.sort();
        let post_root = native_tl_state_root(
            &genesis,
            ckpt_h,
            &ckpt_blk,
            post_holders,
            &post_rcpts,
            post_fee,
        );

        let mut bp = b"TL-BLOCK-TX-BATCH-V2|".to_vec();
        bp.extend_from_slice(&(slots.len() as u32).to_le_bytes());
        for i in 0..4 {
            if let Some(sl) = slots.get(i) {
                bp.extend_from_slice(sl);
            } else {
                bp.extend_from_slice(&[0u8; 118]);
            }
        }
        let b_digest = sha256_bytes(&bp);

        let residual_sats = 1_000_000u64.saturating_sub(w_amt).saturating_sub(2500);
        let mut marker = vec![0x6a, 32];
        marker.extend_from_slice(&event);
        let mut raw_tx = Vec::with_capacity(209);
        raw_tx.extend_from_slice(&[2, 0, 0, 0, 2]);
        raw_tx.extend_from_slice(&dep_coin[..36]);
        raw_tx.extend_from_slice(&[0, 1, 0, 0, 128]);
        raw_tx.extend_from_slice(&guard_coin[..36]);
        raw_tx.extend_from_slice(&[0, 7, 0, 0, 0, 3]);
        raw_tx.extend_from_slice(&w_amt.to_le_bytes());
        raw_tx.push(22);
        raw_tx.extend_from_slice(&w_holder);
        raw_tx.extend_from_slice(&0u64.to_le_bytes());
        raw_tx.push(34);
        raw_tx.extend_from_slice(&marker);
        raw_tx.extend_from_slice(&residual_sats.to_le_bytes());
        raw_tx.push(34);
        raw_tx.extend_from_slice(&res_spk);
        raw_tx.extend_from_slice(&locktime.to_le_bytes());
        assert_eq!(raw_tx.len(), 209);

        let push_field = |dst: &mut Vec<u8>, x: &[u8]| {
            dst.extend_from_slice(&(x.len() as u32).to_be_bytes());
            dst.extend_from_slice(x);
        };
        let mut cp_pre = b"TL-STATE-ORACLE-CHECKPOINT-V1|".to_vec();
        cp_pre.extend_from_slice(&1u64.to_be_bytes());
        cp_pre.extend_from_slice(&pre_root);
        cp_pre.extend_from_slice(&post_root);
        push_field(&mut cp_pre, b"multi-attestor-quorum");
        push_field(&mut cp_pre, b"tl-oracle-quorum-2of3-v1");
        cp_pre.extend_from_slice(&att_root);
        cp_pre.extend_from_slice(&ckpt_h.to_be_bytes());
        cp_pre.extend_from_slice(&6u64.to_be_bytes());
        cp_pre.push(0);
        let cp_digest = sha256_bytes(&cp_pre);

        let funding = sha256_bytes(
            &[
                b"TL-FUNDING-SET-V2|signet-51|".as_slice(),
                &dep_coin,
                &guard_coin,
            ]
            .concat(),
        );
        let mut pay_pre = b"TL-PAYOUT-VECTOR-V2|".to_vec();
        pay_pre.extend_from_slice(&2u32.to_be_bytes());
        pay_pre.extend_from_slice(&w_amt.to_le_bytes());
        pay_pre.extend_from_slice(&22u32.to_be_bytes());
        pay_pre.extend_from_slice(&w_holder);
        pay_pre.extend_from_slice(&0u64.to_le_bytes());
        pay_pre.extend_from_slice(&34u32.to_be_bytes());
        pay_pre.extend_from_slice(&marker);
        let pay_hash = sha256_bytes(&pay_pre);

        let vault_id = format!("pqsbw1_{}", hex_encode(&res_spk[2..]));
        let mut econ_pre = b"TL-WHIR-ORACLE-SETTLEMENT-V1|".to_vec();
        econ_pre.extend_from_slice(&cp_digest);
        econ_pre.extend_from_slice(&funding);
        econ_pre.extend_from_slice(&1_000_000u128.to_be_bytes());
        econ_pre.extend_from_slice(&pay_hash);
        push_field(&mut econ_pre, vault_id.as_bytes());
        push_field(&mut econ_pre, b"segwit-p2wsh-tags-v1");
        econ_pre.extend_from_slice(&u128::from(residual_sats).to_be_bytes());
        econ_pre.extend_from_slice(&2500u128.to_be_bytes());
        econ_pre.extend_from_slice(&expiry.to_be_bytes());
        econ_pre.push(1);
        push_field(&mut econ_pre, b"shz/espresso-release-pqgc05/v1");
        push_field(&mut econ_pre, b"JohnsonBound");
        let econ = sha256_bytes(&econ_pre);

        let mut stmt_pre = b"TL-WHIR-ORACLE-SETTLEMENT-V2|signet-51|r1_f6_4_p16|ALL|".to_vec();
        stmt_pre.extend_from_slice(&econ);
        stmt_pre.extend_from_slice(&ckpt_blk);
        stmt_pre.extend_from_slice(&sha256_bytes(&raw_tx));
        let stmt_digest = sha256_bytes(&stmt_pre);

        let mut pub_cs = Vec::with_capacity(tl_block::CLEARING_SETTLEMENT_PUBLIC_LEN);
        pub_cs.extend_from_slice(&dep_coin);
        pub_cs.extend_from_slice(&guard_coin);
        pub_cs.extend_from_slice(&dep_rid);
        pub_cs.extend_from_slice(&prev_h.to_le_bytes());
        pub_cs.extend_from_slice(&prev_blk);
        pub_cs.extend_from_slice(&pre_root);
        pub_cs.extend_from_slice(&ckpt_h.to_le_bytes());
        pub_cs.extend_from_slice(&ckpt_blk);
        pub_cs.extend_from_slice(&post_root);
        pub_cs.extend_from_slice(&b_digest);
        pub_cs.extend_from_slice(&att_root);
        pub_cs.extend_from_slice(&expiry.to_le_bytes());
        pub_cs.extend_from_slice(&cp_digest);
        pub_cs.extend_from_slice(&stmt_digest);
        pub_cs.extend_from_slice(&raw_tx);
        assert_eq!(pub_cs.len(), tl_block::CLEARING_SETTLEMENT_PUBLIC_LEN);

        let mut wit_cs = Vec::with_capacity(tl_block::CLEARING_SETTLEMENT_WITNESS_LEN);
        wit_cs.extend_from_slice(&[0u8; 22]);
        wit_cs.push(pre_holders_init.len() as u8);
        for i in 0..4 {
            if let Some(&(spk, bal)) = pre_holders_init.get(i) {
                wit_cs.extend_from_slice(&spk);
                wit_cs.extend_from_slice(&bal.to_le_bytes());
            } else {
                wit_cs.extend_from_slice(&[0u8; 30]);
            }
        }
        wit_cs.push(1);
        wit_cs.extend_from_slice(&dep_rid);
        wit_cs.extend_from_slice(&[0u8; 3 * 32]);
        wit_cs.extend_from_slice(&0u64.to_le_bytes());
        wit_cs.push(slots.len() as u8);
        for i in 0..4 {
            if let Some(sl) = slots.get(i) {
                wit_cs.extend_from_slice(sl);
            } else {
                wit_cs.extend_from_slice(&[0u8; 118]);
            }
        }
        wit_cs.push(post_holders.len() as u8);
        for i in 0..4 {
            if let Some(&(spk, bal)) = post_holders.get(i) {
                wit_cs.extend_from_slice(&spk);
                wit_cs.extend_from_slice(&bal.to_le_bytes());
            } else {
                wit_cs.extend_from_slice(&[0u8; 30]);
            }
        }
        wit_cs.push(post_rcpts.len() as u8);
        for i in 0..4 {
            if let Some(r) = post_rcpts.get(i) {
                wit_cs.extend_from_slice(r);
            } else {
                wit_cs.extend_from_slice(&[0u8; 32]);
            }
        }
        wit_cs.extend_from_slice(&post_fee.to_le_bytes());
        assert_eq!(wit_cs.len(), tl_block::CLEARING_SETTLEMENT_WITNESS_LEN);
        (pub_cs, wit_cs)
    };

    // Positive 1 (Longs win): Alice=595k swept, Bob=90k, Carol=285k, fee_sinks=20k, residual=402,500 >= 395,000!
    let (pub_cs, wit_cs) = build_v3_case(
        &[s0, s1, s2, s3],
        &[(bob, 90_000), (carol, 285_000)],
        20_000,
        alice,
        595_000,
        rev32(h3),
    );
    let (cs_shape, cs_w, cs_p) = tl_block::synth_clearing_settlement_v3(&pub_cs, &wit_cs);
    validate_satisfaction(&cs_shape, &cs_w, &cs_p)
        .map_err(|e| format!("clearing-settlement valid long-wins case failed: {e:?}"))?;
    eprintln!(
        "  Clearing Settlement V3 R1CS stats: {}",
        shape_stats(&cs_shape)
    );

    // Positive 2 (Short wins symmetry): open=13, close=11, qty=1 -> Bob wins +195k (595k), Alice -205k (195k), fee=10k!
    let s1_short = encode_clear_slot([0x91; 32], alice, bob, 1, 13, 11, 1);
    let s2_short = encode_slot(2, [0x92; 32], bob, bob, dep_rid, 595_000);
    let (pub_sw, wit_sw) = build_v3_case(
        &[s0, s1_short, s2_short],
        &[(alice, 195_000), (carol, 190_000)],
        10_000,
        bob,
        595_000,
        rev32([0x92; 32]),
    );
    let (sw_shape, sw_w, sw_p) = tl_block::synth_clearing_settlement_v3(&pub_sw, &wit_sw);
    validate_satisfaction(&sw_shape, &sw_w, &sw_p)
        .map_err(|e| format!("clearing-settlement valid short-wins case failed: {e:?}"))?;

    // 8 adversarial negative controls for `tl/clearing-settlement/v3`:
    let mut neg_cs: Vec<(&str, Vec<u8>, Vec<u8>)> = Vec::new();
    // CS-N1: Forged winner PnL (+1 sat inflation in Bob's post balance)
    {
        let (pb, wb) = build_v3_case(
            &[s0, s1, s2, s3],
            &[(bob, 90_001), (carol, 285_000)],
            20_000,
            alice,
            595_000,
            rev32(h3),
        );
        neg_cs.push(("forged PnL +1 sat inflation", pb, wb));
    }
    // CS-N2: Winner over-sweep (Alice tries 595,001 > 595,000!)
    {
        let bad_s3 = encode_slot(2, h3, alice, alice, dep_rid, 595_001);
        let (pb, wb) = build_v3_case(
            &[s0, s1, s2, bad_s3],
            &[(bob, 90_000), (carol, 285_000)],
            20_000,
            alice,
            595_001,
            rev32(h3),
        );
        neg_cs.push(("winner over-sweep exceeding post-clearing balance", pb, wb));
    }
    // CS-N3: Loser overdraft (open=10 -> close=15 -> Bob owes 505k > 400k!)
    {
        let bad_s1 = encode_clear_slot(h1, alice, bob, 1, 10, 15, 1);
        let bad_s3 = encode_slot(2, h3, alice, alice, dep_rid, 595_000);
        let (pb, wb) = build_v3_case(
            &[s0, bad_s1, bad_s3],
            &[(carol, 190_000)],
            10_000,
            alice,
            595_000,
            rev32(h3),
        );
        neg_cs.push(("loser overdraft exceeding Bob balance", pb, wb));
    }
    // CS-N4: Unbacked residual (guardian shrunk to 1,000 -> residual 393,500 < 395,000!)
    {
        let mut pb = pub_cs.clone();
        pb[78 + 36..78 + 44].copy_from_slice(&1_000u64.to_le_bytes());
        pb[468 + 162..468 + 170].copy_from_slice(&393_500u64.to_le_bytes());
        neg_cs.push((
            "unbacked residual < 395,000 post supply",
            pb,
            wit_cs.clone(),
        ));
    }
    // CS-N5: Non-standard 1-sat marker output rejected (vout[1].sats = 1 instead of 0!)
    {
        let mut pb = pub_cs.clone();
        pb[468 + 119..468 + 127].copy_from_slice(&1u64.to_le_bytes());
        neg_cs.push(("non-standard 1-sat OP_RETURN output", pb, wit_cs.clone()));
    }
    // CS-N6: Omitted protocol fee sink (`post_fee = 0` instead of `20,000`)
    {
        let (pb, wb) = build_v3_case(
            &[s0, s1, s2, s3],
            &[(bob, 90_000), (carol, 285_000)],
            0,
            alice,
            595_000,
            rev32(h3),
        );
        neg_cs.push(("omitted clearing protocol fee sink", pb, wb));
    }
    // CS-N7: Tampered multi-depositor receipt ID
    {
        let mut pb = pub_cs.clone();
        pb[156] ^= 0x01;
        neg_cs.push(("tampered multi-depositor receipt_id", pb, wit_cs.clone()));
    }
    // CS-N8: Redirected L1 payout (Carol receives Alice's 595k sweep!)
    {
        let (pb, wb) = build_v3_case(
            &[s0, s1, s2, s3],
            &[(bob, 90_000), (carol, 285_000)],
            20_000,
            carol,
            595_000,
            rev32(h3),
        );
        neg_cs.push(("redirected L1 winner payout destination", pb, wb));
    }

    for (label, pr, wt) in neg_cs {
        let (shape, w, p) = tl_block::synth_clearing_settlement_v3(&pr, &wt);
        if validate_satisfaction(&shape, &w, &p).is_ok() {
            return Err(format!("CLEARING-SETTLEMENT NEGATIVE CONTROL PASSED: {label}").into());
        }
    }
    eprintln!("  All 13 adversarial V3 Clearing negative controls REJECTED cleanly!");
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if args.as_slice() == ["self-test"] {
        run_self_tests()?;
        println!("{{\"self_test\":\"ok\"}}");
        return Ok(());
    }
    if args.as_slice() == ["self-test", "chain"] {
        run_chain_and_inclusion_self_tests()?;
        println!("{{\"self_test\":\"chain_ok\"}}");
        return Ok(());
    }
    if args.as_slice() == ["self-test", "block"] {
        run_block_state_self_tests()?;
        println!("{{\"self_test\":\"block_ok\"}}");
        return Ok(());
    }
    if args.as_slice() == ["self-test", "clearing"] {
        run_clearing_v3_self_tests()?;
        println!("{{\"self_test\":\"clearing_ok\"}}");
        return Ok(());
    }
    if let [
        "oracle-handoff",
        pub128_path,
        wit226_path,
        pub_top_out,
        pub_bot_out,
        wit_bot_out,
    ] = args.as_slice()
    {
        let pub128 = fs::read(pub128_path)?;
        let wit226 = fs::read(wit226_path)?;
        let (handoff, wit_bot) = ed25519::compute_oracle_handoff(&pub128, &wit226)?;
        let mut pub_top = Vec::with_capacity(ed25519::ORACLE_TOP_PUBLIC_LEN);
        pub_top.extend_from_slice(&pub128);
        pub_top.extend_from_slice(&handoff);
        fs::write(pub_top_out, &pub_top)?;
        fs::write(pub_bot_out, handoff)?;
        fs::write(wit_bot_out, &wit_bot)?;
        println!(
            "{}",
            serde_json::json!({
                "handoff_digest": hex_encode(&handoff),
                "pub_top_bytes": pub_top.len(),
                "pub_bot_bytes": handoff.len(),
                "wit_bot_bytes": wit_bot.len(),
            })
        );
        return Ok(());
    }
    if args.len() < 2 {
        return Err(
            "usage: tl-general-proof self-test | oracle-handoff ... | <circuit> setup VK | <circuit> check PUB WIT | <circuit> prove PUB WIT VK PROOF | <circuit> bind PUB PROOF"
                .into(),
        );
    }
    let spec = find_circuit(args[0])?;
    match &args[1..] {
        ["bind", pub_path, proof_path] => {
            bind_envelope(spec, &fs::read(pub_path)?, &fs::read(proof_path)?)
        }
        ["setup", vk_path] => {
            let pub_zero = vec![0u8; spec.public_len];
            let wit_zero = vec![0u8; spec.witness_len];
            let (shape, _, _) = (spec.synth)(&pub_zero, &wit_zero);
            let stats = shape_stats(&shape);
            let cfg = spark_config_for_profile(&shape, WhirProfile::GcTuned)?;
            let (_, vk, _, _, _, _) = load_or_setup_active_keys_opts(
                &shape,
                &cfg,
                spec.cache_label,
                None,
                ProverBackend::Cpu,
                true,
            )?;
            let encoded = bincode::serialize(&vk)?;
            fs::write(vk_path, &encoded)?;
            println!(
                "{}",
                serde_json::json!({
                    "circuit": spec.name,
                    "relation_id": spec.relation_id,
                    "vk_sha256": sha256_hex(&encoded),
                    "vk_bytes": encoded.len(),
                    "public_bytes": spec.public_len,
                    "witness_bytes": spec.witness_len,
                    "shape": stats,
                    "peak_rss_bytes": peak_rss_bytes(),
                })
            );
            Ok(())
        }
        ["check", pub_path, wit_path] => {
            let pub_data = fs::read(pub_path)?;
            let wit_data = fs::read(wit_path)?;
            if pub_data.len() != spec.public_len || wit_data.len() != spec.witness_len {
                return Err(format!(
                    "{}: wrong sizes (pub {} != {} or wit {} != {})",
                    spec.name,
                    pub_data.len(),
                    spec.public_len,
                    wit_data.len(),
                    spec.witness_len
                )
                .into());
            }
            let (shape, witness, public) = (spec.synth)(&pub_data, &wit_data);
            validate_satisfaction(&shape, &witness, &public)
                .map_err(|e| format!("{} R1CS unsatisfied: {e:?}", spec.name))?;
            println!("{}", shape_stats(&shape));
            Ok(())
        }
        ["prove", pub_path, wit_path, vk_path, proof_path] => {
            let pub_data = fs::read(pub_path)?;
            let wit_data = fs::read(wit_path)?;
            if pub_data.len() != spec.public_len || wit_data.len() != spec.witness_len {
                return Err(format!(
                    "{}: wrong sizes (pub {} != {} or wit {} != {})",
                    spec.name,
                    pub_data.len(),
                    spec.public_len,
                    wit_data.len(),
                    spec.witness_len
                )
                .into());
            }
            let (shape, witness, public) = (spec.synth)(&pub_data, &wit_data);
            validate_satisfaction(&shape, &witness, &public)
                .map_err(|e| format!("{} R1CS unsatisfied: {e:?}", spec.name))?;
            let stats = shape_stats(&shape);
            let cfg = spark_config_for_profile(&shape, WhirProfile::GcTuned)?;
            let (pk, vk, _, _, _, _) = load_or_setup_active_keys_opts(
                &shape,
                &cfg,
                spec.cache_label,
                None,
                ProverBackend::Cpu,
                true,
            )?;
            drop(shape);
            let (proof, _) = pk.prove(witness, public.clone())?;
            drop(pk);
            vk.verify(&public, &proof)
                .map_err(|e| format!("{} self verification failed: {e:?}", spec.name))?;
            let vk_encoded = bincode::serialize(&vk)?;
            let envelope = Shzw01Envelope::new(
                sha256_bytes(&vk_encoded),
                sha256_bytes(&pub_data),
                spec.relation_id,
                WhirSecurityProfileId::parse(PROFILE).unwrap(),
                bincode::serialize(&public)?,
                bincode::serialize(&proof)?,
            )?
            .encode()?;
            fs::write(vk_path, &vk_encoded)?;
            fs::write(proof_path, &envelope)?;
            println!(
                "{}",
                serde_json::json!({
                    "circuit": spec.name,
                    "relation_id": spec.relation_id,
                    "vk_sha256": sha256_hex(&vk_encoded),
                    "vk_bytes": vk_encoded.len(),
                    "proof_sha256": sha256_hex(&envelope),
                    "proof_bytes": envelope.len(),
                    "public_bytes": spec.public_len,
                    "witness_bytes": spec.witness_len,
                    "shape": stats,
                    "peak_rss_bytes": peak_rss_bytes(),
                })
            );
            Ok(())
        }
        _ => Err("invalid subcommand".into()),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}
