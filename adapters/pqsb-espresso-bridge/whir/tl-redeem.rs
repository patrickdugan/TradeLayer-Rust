//! Private challenge-51 Signet, one property-164 receipt, full redemption.
//! Build as a bin in a scratch copy of the pinned shz-whir crate.
//! All 828 bytes are public. No witness-dependent constants or circuit shapes.
use p3_field::PrimeCharacteristicRing;
use shz_whir::{
    WhirProfile,
    r1cs::{Bit, Builder, Byte, bind_equal_bits, le_bits},
    shard::{ProverBackend, load_or_setup_active_keys_opts, peak_rss_bytes},
    spark_config_for_profile,
};
use shz_whir_receipt::{Shzw01Envelope, WhirSecurityProfileId, sha256_bytes, sha256_hex};
use spartan_whir::{R1csShape, R1csWitness, engine::F, validate_satisfaction};
use std::{env, fs};

const LEN: usize = 828;
const REL: &str = "tl/private-signet-redemption/v1";
const PROFILE: &str = "r1_f6_4_p16";
const GENESIS: &str = "00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6";

fn c(raw: &[u8]) -> Vec<Byte> {
    Builder::constant_bytes(raw)
}
fn be(n: u32) -> Vec<Byte> {
    c(&n.to_be_bytes())
}
fn le(n: u64) -> Vec<Byte> {
    c(&n.to_le_bytes())
}
fn reverse(x: &[Byte]) -> Vec<Byte> {
    x.iter().rev().copied().collect()
}
fn u128_be(x: &[Byte]) -> Vec<Byte> {
    [le(0), reverse(x)].concat()
}
fn field(x: &[u8]) -> Vec<Byte> {
    [be(x.len() as u32), c(x)].concat()
}
fn eq(b: &mut Builder, x: &[Byte], y: &[Byte]) {
    bind_equal_bits(b, &le_bits(x), &le_bits(y));
}
fn gt(b: &mut Builder, x: &[Byte], y: &[Byte]) {
    b.assert_gt_wide(&le_bits(x), &le_bits(y));
}
fn sum(b: &mut Builder, x: &[Byte], y: &[Byte]) -> Vec<Byte> {
    b.add_no_overflow(&le_bits(x), &le_bits(y))
        .chunks_exact(8)
        .map(|chunk| chunk.try_into().unwrap())
        .collect()
}

fn select(b: &mut Builder, sel: Bit, x: &[Byte], y: &[Byte]) -> Vec<Byte> {
    assert_eq!(x.len(), y.len());
    x.iter()
        .zip(y)
        .map(|(a, d)| std::array::from_fn(|i| b.bit_choose(sel, a[i], d[i])))
        .collect()
}

// TL account and residual vault IDs are lowercase ASCII inside SHA-256.
fn lowercase(b: &mut Builder, data: &[Byte]) -> Vec<Byte> {
    let mut result = Vec::new();
    for v in data {
        for nibble in [&v[4..], &v[..4]] {
            let mut table = c(b"0123456789abcdef");
            for flag in nibble {
                table = table
                    .chunks_exact(2)
                    .map(|p| std::array::from_fn(|i| b.bit_choose(*flag, p[1][i], p[0][i])))
                    .collect();
            }
            result.push(table[0]);
        }
    }
    result
}

fn different(b: &mut Builder, x: &[Byte], y: &[Byte]) {
    assert_eq!(x.len(), y.len());
    let [zero, one] = [c(&[0])[0][0], c(&[1])[0][0]];
    let mut different = zero;
    for (a, d) in x.iter().flatten().zip(y.iter().flatten()) {
        let nd = b.bit_not(*d);
        let unequal = b.bit_choose(*a, nd, *d);
        different = b.bit_choose(unequal, one, different);
    }
    b.equal(different, one);
}

// The BTreeSet must have two unique entries in lexicographic byte order.
// The selector is a witness. Strict ordering constrains which permutation it can use.
fn receipt_pair(b: &mut Builder, id: &[Byte], event: &[Byte]) -> Vec<Byte> {
    use shz_whir::r1cs::byte_values;
    let order = b.input_bytes(&[u8::from(byte_values(id) > byte_values(event))]);
    shz_whir::r1cs::constrain_bound(b, &order[0], 1);
    let swap = order[0][0];
    let first = select(b, swap, event, id);
    let last = select(b, swap, id, event);
    gt(b, &reverse(&last), &reverse(&first));
    [first, last].concat()
}

fn empty(domain: &[u8]) -> Vec<Byte> {
    c(&sha256_bytes(&[domain, &[0; 4]].concat()))
}

struct State<'a> {
    height: &'a [Byte],
    block: &'a [Byte],
    available: &'a [Byte],
    supply: &'a [Byte],
    balances: &'a [Byte],
    receipts: &'a [Byte],
    root: &'a [Byte],
}

impl<'a> State<'a> {
    fn read(w: &'a [Byte]) -> Self {
        Self {
            height: &w[..8],
            block: &w[8..40],
            available: &w[40..48],
            supply: &w[48..56],
            balances: &w[56..88],
            receipts: &w[88..120],
            root: &w[120..152],
        }
    }

    fn constrain(&self, b: &mut Builder, genesis: &[Byte], balances: &[Byte], receipts: &[Byte]) {
        eq(b, self.balances, balances);
        eq(b, self.receipts, receipts);
        different(b, self.block, &c(&[0; 32]));
        let hash = b.sha256(
            &[
                c(b"TL-STATE-ROOT-V1|"),
                field(b"testnet"),
                genesis.to_vec(),
                reverse(self.height),
                self.block.to_vec(),
                self.balances.to_vec(),
                empty(b"TL-CHANNELS-ROOT-V1|"),
                empty(b"TL-PENDING-WITHDRAWALS-ROOT-V1|"),
                self.receipts.to_vec(),
                empty(b"TL-FEE-SINKS-ROOT-V1|"),
            ]
            .concat(),
        );
        eq(b, self.root, &hash);
    }
}

fn redemption(record: &[u8]) -> (R1csShape<F>, R1csWitness<F>, Vec<F>) {
    assert_eq!(record.len(), LEN);
    let mut b = Builder::default();
    let w = b.input_bytes(record);
    b.bind_public_bytes(&w, record);
    let deposit = &w[..78];
    let guard = &w[78..156];
    let holder = &w[156..178];
    let id = &w[178..210];
    let issued = State::read(&w[210..362]);
    let spent = State::read(&w[362..514]);
    let quorum = &w[514..546];
    let expiry = &w[546..554];
    let checkpoint = &w[554..586];
    let statement = &w[586..618];
    let tx = &w[618..];
    let genesis = c(&hex::decode(GENESIS).unwrap());

    // PrivateSignetReceipt::issue, a singleton PqsbChannelBook.
    let amount = &deposit[36..44];
    gt(&mut b, amount, &le(0));
    b.constant_equal(&deposit[44..46], &[0, 32]);
    b.constant_equal(&guard[44..46], &[0, 32]);
    b.constant_equal(&holder[..2], &[0, 20]);
    let expected_id = b.sha256(
        &[
            c(b"TL-RECEIPT-V1|signet-51|"),
            genesis.clone(),
            deposit.to_vec(),
            be(164),
            holder.to_vec(),
        ]
        .concat(),
    );
    eq(&mut b, id, &expected_id);
    gt(&mut b, issued.height, &le(0));
    eq(&mut b, issued.available, amount);
    eq(&mut b, issued.supply, issued.available);
    let account = lowercase(&mut b, holder);
    let balances = b.sha256(
        &[
            c(b"TL-BALANCES-ROOT-V1|"),
            be(1),
            be(44),
            account,
            be(164),
            u128_be(issued.available),
        ]
        .concat(),
    );
    let receipts = b.sha256(&[c(b"TL-DEPOSIT-RECEIPTS-ROOT-V1|"), be(1), id.to_vec()].concat());
    issued.constrain(&mut b, &genesis, &balances, &receipts);

    // redeem_full_receipt removes the only balance. Derive the burn from vout 0.
    let paid = &tx[88..96];
    for (before, after) in [
        (issued.available, spent.available),
        (issued.supply, spent.supply),
    ] {
        b.constant_equal(after, &[0; 8]);
        let total = sum(&mut b, after, paid);
        eq(&mut b, before, &total);
    }
    let next_height = sum(&mut b, issued.height, &le(1));
    eq(&mut b, spent.height, &next_height);
    different(&mut b, issued.block, spent.block);
    let event = b.sha256(
        &[
            c(b"TL-REDEEM-V1|signet-51|"),
            id.to_vec(),
            issued.root.to_vec(),
        ]
        .concat(),
    );
    let pair = receipt_pair(&mut b, id, &event);
    let consumed = b.sha256(&[c(b"TL-DEPOSIT-RECEIPTS-ROOT-V1|"), be(2), pair].concat());
    spent.constrain(&mut b, &genesis, &empty(b"TL-BALANCES-ROOT-V1|"), &consumed);
    different(&mut b, issued.root, spent.root);

    // RegtestSpendV2::unsigned_transaction with the mandatory Signet receipt marker.
    let residual = &tx[163..171];
    let vault = &tx[172..206];
    let lock = &tx[206..];
    let fee = le(2500);
    different(&mut b, &deposit[..36], &guard[..36]);
    different(&mut b, &deposit[44..], &guard[44..]);
    different(&mut b, &deposit[44..], vault);
    different(&mut b, &guard[44..], vault);
    gt(&mut b, residual, &le(0));
    let change = sum(&mut b, residual, &le(1));
    let guard_amount = sum(&mut b, &change, &fee);
    eq(&mut b, &guard[36..44], &guard_amount);
    let funded = sum(&mut b, amount, &guard_amount);
    gt(&mut b, &le(2_100_000_000_000_001), &funded);
    gt(&mut b, lock, &c(&499_999_999u32.to_le_bytes()));
    gt(&mut b, &c(&1_036_870_912u32.to_le_bytes()), lock);
    b.constant_equal(&vault[..2], &[0, 32]);
    let marker = [c(&[0x6a, 0x61, 32]), id.to_vec()].concat();
    let expected_tx = [
        c(&[2, 0, 0, 0, 2]),
        deposit[..36].to_vec(),
        c(&[0, 1, 0, 0, 128]),
        guard[..36].to_vec(),
        c(&[0, 7, 0, 0, 0, 3]),
        amount.to_vec(),
        c(&[22]),
        holder.to_vec(),
        le(1),
        c(&[35]),
        marker.clone(),
        residual.to_vec(),
        c(&[34]),
        vault.to_vec(),
        lock.to_vec(),
    ]
    .concat();
    eq(&mut b, tx, &expected_tx);

    // Reconstruct both digests authenticated by the State Oracle and bound in Espresso.
    gt(&mut b, expiry, spent.height);
    let cp = b.sha256(
        &[
            c(b"TL-STATE-ORACLE-CHECKPOINT-V1|"),
            c(&1u64.to_be_bytes()),
            issued.root.to_vec(),
            spent.root.to_vec(),
            field(b"multi-attestor-quorum"),
            field(b"tl-oracle-quorum-2of3-v1"),
            quorum.to_vec(),
            reverse(spent.height),
            c(&6u64.to_be_bytes()),
            c(&[0]),
        ]
        .concat(),
    );
    eq(&mut b, checkpoint, &cp);
    let funding = b.sha256(
        &[
            c(b"TL-FUNDING-SET-V2|signet-51|"),
            deposit.to_vec(),
            guard.to_vec(),
        ]
        .concat(),
    );
    let payouts = b.sha256(
        &[
            c(b"TL-PAYOUT-VECTOR-V2|"),
            be(2),
            paid.to_vec(),
            be(22),
            holder.to_vec(),
            le(1),
            be(35),
            marker,
        ]
        .concat(),
    );
    let vault_id = lowercase(&mut b, &vault[2..]);
    let economics = b.sha256(
        &[
            c(b"TL-WHIR-ORACLE-SETTLEMENT-V1|"),
            cp,
            funding,
            u128_be(&funded),
            payouts,
            be(71),
            c(b"pqsbw1_"),
            vault_id,
            field(b"segwit-p2wsh-tags-v1"),
            u128_be(residual),
            u128_be(&fee),
            reverse(expiry),
            c(&[1]),
            field(b"shz/espresso-release-pqgc05/v1"),
            field(b"JohnsonBound"),
        ]
        .concat(),
    );
    let raw_hash = b.sha256(tx);
    let bound = b.sha256(
        &[
            c(b"TL-WHIR-ORACLE-SETTLEMENT-V2|signet-51|r1_f6_4_p16|ALL|"),
            economics,
            spent.block.to_vec(),
            raw_hash,
        ]
        .concat(),
    );
    eq(&mut b, statement, &bound);
    b.finish()
}

// "bind" compares *every field element* to independently reconstructed inputs.
// The unmodified shz-whir-verifier must also accept this exact envelope and pinned VK.
fn bind(data: &[u8], envelope: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
    let proof = Shzw01Envelope::decode(envelope)?;
    let public: Vec<F> = data.iter().map(|v| F::from_u8(*v)).collect();
    if proof.relation_id != REL
        || proof.profile_id != PROFILE
        || proof.statement_sha256 != sha256_bytes(data)
        || proof.public_inputs_bytes != bincode::serialize(&public)?
    {
        return Err("redemption public inputs mismatch".into());
    }
    println!("{}", sha256_hex(envelope));
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (data, vk_path, output) = match args.as_slice() {
        ["setup", vk] => (vec![0; LEN], Some(vk), None),
        ["prove", input, vk, proof] => (fs::read(input)?, Some(vk), Some(proof)),
        ["check", input] => (fs::read(input)?, None, None),
        ["bind", input, proof] => {
            let data = fs::read(input)?;
            if data.len() != LEN {
                return Err("wrong input size".into());
            }
            return bind(&data, &fs::read(proof)?);
        }
        _ => {
            return Err(
                "tl-redeem setup VK | check RECORD | prove RECORD VK PROOF | bind RECORD PROOF"
                    .into(),
            );
        }
    };
    if data.len() != LEN {
        return Err("wrong input size".into());
    }
    let (shape, witness, public) = redemption(&data);
    if args[0] != "setup" {
        validate_satisfaction(&shape, &witness, &public)
            .map_err(|e| format!("redemption R1CS unsatisfied {e:?}"))?;
    }
    let Some(vk_path) = vk_path else {
        return Ok(());
    };
    let constraints = shape.num_cons;
    let cfg = spark_config_for_profile(&shape, WhirProfile::GcTuned)?;
    let (pk, vk, _, _, _, _) = load_or_setup_active_keys_opts(
        &shape,
        &cfg,
        "tl_redeem_v1",
        None,
        ProverBackend::Cpu,
        true,
    )?;
    drop(shape);
    if let Some(path) = output {
        let (proof, _) = pk.prove(witness, public.clone())?;
        drop(pk);
        vk.verify(&public, &proof)
            .map_err(|e| format!("self verification failed {e:?}"))?;
        let envelope = Shzw01Envelope::new(
            sha256_bytes(&bincode::serialize(&vk)?),
            sha256_bytes(&data),
            REL,
            WhirSecurityProfileId::parse(PROFILE).unwrap(),
            bincode::serialize(&public)?,
            bincode::serialize(&proof)?,
        )?
        .encode()?;
        fs::write(path, envelope)?;
    }
    let encoded = bincode::serialize(&vk)?;
    fs::write(vk_path, &encoded)?;
    println!(
        "{}",
        serde_json::json!({"constraints":constraints,"vk_sha256":sha256_hex(&encoded),
        "record_bytes":LEN,"peak_rss_bytes":peak_rss_bytes()})
    );
    Ok(())
}
