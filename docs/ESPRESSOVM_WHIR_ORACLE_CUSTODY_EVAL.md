# EspressoVM custody on isolated regtest and private Signet

The only supported custody entry point is `EspressoWhirCustodyController.authorize_and_sign_settlement`. Each process requires the TradeLayer Rust validator, authenticated State Oracle evidence, the existing CPU WHIR verifier and the EspressoVM disclosure journal. All qualification flags remain false. No deployment or real funds.

## Live results

Both runs used Bitcoin Core 31.1, standard relay policy, zero peers, disabled P2P networking, disposable identities and test-limit PQSB. The [regtest receipt](../fixtures/espresso_whir_oracle_custody_report.json) records standard relay. The [private Signet receipt](../fixtures/private_signet_whir_redemption.json) records a withdrawal mined directly after a policy rejection. All qualification flags remain false.

| Observation | Regtest | Private Signet |
| --- | --- | --- |
| Funding | 990,000 sat PQSB and 10,000 sat guardian input | Same amounts on a separate chain |
| Withdrawal | 300,000 and 200,000 sat payouts, 240 sat anchor and 497,260 sat residual | 990,000 sat payout, 1 sat receipt marker and 7,499 sat residual |
| Fee and size | 2,500 sat and 1,364 vB | 2,500 sat and 1,364 vB |
| Settlement | Core accepted in the mempool, mined at height 119 | Core returned `scriptpubkey`, then `generateblock` mined the same bytes at height 119 |
| WHIR | 848-byte record and 1,026,762-byte envelope | 848-byte release and 828-byte redemption records with 1,021,130-byte and 1,401,686-byte envelopes |
| Pre-signing refusals | 37 of 37 with no signing calls and no changes in five journals | 43 of 43 with the same checks |

On both chains, every signer rejected the height 118 checkpoint at height 125. The harness invalidated the seven disposable blocks to exercise the original proof again at height 118. A missing verifier, wrong VK pin, different prior root or changed policy registration at one signer stopped release by the other two. All three verifiers returned code 3 for a corrupted proof and for an independently authenticated different statement paired with the original proof. Replay after signing left every journal unchanged.

Regtest also exercised Core's script verification with an altered locktime and a missing guardian signature. Signet stopped those variants at the output policy check. The Signet signature checks are separately reproduced from the public evidence.

## Private Signet deposit and redemption

This fixture creates a new local [BIP 325](https://github.com/bitcoin/bips/blob/master/bip-0325.mediawiki) Signet with challenge `51`. Each signer checks the challenge, genesis, active block hashes, zero peers and disabled networking through its own RPC connection. Public Signet, mainnet and testnet are outside this signing profile.

1. The miner funded the PQSB output at `5e343c8db3485b7973ca8026c1f57623281b89af712616b978b9fffe7a599b44:0`. A separate guardian output funds the fee, marker and residual.
2. At height 117, after seven confirmations, an isolated Rust `PqsbChannelBook` issued 990,000 atoms of test property 164 to the recipient's P2WPKH script identifier. One atom represents one deposited satoshi. The receipt commits to the private chain domain, outpoint, amount, vault script, property and destination.
3. At height 118 the Rust book redeemed the full receipt. Available atoms and outstanding supply both went to zero. The test book handles one deposit per run. The book refuses repeat issuance and redemption. The post-state commits to the original receipt and a redemption event tied to the issuance root. The canonical root uses the existing testnet encoding with Signet genesis and a Signet-specific receipt commitment.
4. Three worker processes replayed issuance and redemption separately. Each checked the two State Oracle signatures and required the existing CPU WHIR verifier to accept both the Espresso release proof and the TradeLayer redemption proof. Both proofs bind the same checkpoint and statement digests.
5. The second payout is a one-satoshi unspendable `OP_RETURN OP_NOP PUSH32 <receipt ID>` marker. Its non-push opcode deliberately makes this test transaction non-standard. The marker was fixed before proving. Core rejected it from the mempool, then mined the signed bytes in block `00000357471cfc95336e0b60278d8712d67153be255ed2f6b62b0aa713903fc1`. The withdrawal ID is `e93cf133928e0e374e38d9109dcfd0794e7704f04e5b4cb9ecba60c9ee252932`.
6. A [wallet-disabled restart](../fixtures/private_signet_chain_verification.json) ran `verifychain 4 0` on the saved chain. It matched the funding outputs and spent inputs, active checkpoint blocks, transaction hash, witness transaction ID, payout, marker and residual to the live receipt.

The [independent receipt tests](../adapters/pqsb-espresso-bridge/test_custody_receipts.py) reconstruct both TradeLayer roots, the wire transactions, public inputs and BIP143 digests without importing the signing adapter or transaction library. The [adapter tests](../adapters/pqsb-espresso-bridge/test_espresso_whir_custody.py) also reconstruct the Rust digests, WHIR release record and reservation fingerprints.

## What WHIR proves on Signet

The [redemption circuit](../adapters/pqsb-espresso-bridge/whir/tl-redeem.rs) encodes the one-receipt case of [the Rust book and settlement](../src/whir_state_oracle_settlement.rs). Its 1,391,429 constraints use the existing SHZ SHA-256, bit and integer gadgets. The relation ID is `tl/private-signet-redemption/v1` and the profile is `r1_f6_4_p16`. The [828-byte public record](../adapters/pqsb-espresso-bridge/redemption_record.py) contains no private inputs. The verification key is determined by the fixed shape. Its SHA-256 pin is `ad104507dad9964c124429a01dd11a43109dca52aa9a5abea0b5a1a84b11e23e`.

| Byte range, end excluded | Public input | Constraint |
| --- | --- | --- |
| 0â€“156 | Ordered PQSB and guardian coins | Each has a 36-byte wire outpoint, 8-byte amount and 34-byte P2WSH script. Recompute the Signet funding root. |
| 156â€“210 | Recipient script and receipt ID | Derive the ID from the private chain, deposited coin, property 164 and holder. |
| 210â€“362 | Issued book | Reconstruct the singleton balance for the lowercase script ID, receipt set and canonical TL state root. Available atoms and supply equal the deposit. |
| 362â€“514 | Redeemed book | Advance one height to a distinct block. Require previous balance and supply each to equal their zero post-values plus the payout. Remove the balance row. Sort the distinct issuance and redemption hashes and recompute the receipt and TL roots. |
| 514â€“618 | Quorum root, expiry, checkpoint and statement digests | Rebuild the epoch-1 unhalted checkpoint and the V1 and V2 commitments, including the exact transaction hash and checkpoint block. |
| 618â€“828 | All unsigned transaction bytes | Enforce version, outpoints, empty scriptSigs, sequences, payout to the holder, receipt marker, residual, fixed 2,500 sat fee and locktime range. The V2 digest fixes the selected locktime. |

Each 152-byte book contains height, block hash, available atoms, supply, balances root, receipt-set root and state root. Record integers are little-endian. The circuit converts them to the canonical Rust hash encodings, including big-endian 128-bit TL amounts. Supply in this singleton book follows from conservation and the only balance. Other channels, pending withdrawals and fee sinks are empty. The proof covers this specific state machine, with no claim about general TradeLayer blocks, partial redemptions or multiple holders.

Each signer rebuilds the public record from its local book, prevouts, Rust verdict and proposed bytes. The adapter compares every serialized public field element in the envelope against that record. The stock CPU verifier then authenticates the pinned VK and verifies the same envelope, whose hash must match both checks. Neither check alone authorizes signing. Reservations commit to both record hashes and the unsigned bytes. The live test also pairs a freshly proved, independently attested release with a redemption for a different statement. All three workers must reject that pair before reservation.

The [public proof](../fixtures/private_signet_redemption.shzw01) and [offline checks](../fixtures/private_signet_redemption_verification.json) can be verified without a node or wallet. The [verification script](../adapters/pqsb-espresso-bridge/verify_redemption_whir.py) regenerates the VK from an all-zero input shape, checks the full public vector and invokes the stock verifier. It also checks unsatisfied constraints directly, including invalid burns and redirected payouts with recomputed downstream digests. A different locktime with its own correct digest satisfies the relation but cannot reuse the proof. Verification keys, wallet data and signing keys stay out of Git.

## What each signer checks

1. The test provisions separate local directories, policies, keys, Rust processes and EspressoVM SQLite databases for two Bitcoin guardians and the PQSB signer. Each checks its own node view through loopback RPC. Requests contain just an unsigned transaction, a statement, oracle votes and the required proofs. Unknown fields, including caller-selected tip heights and verifier settings, are refused.
2. The signer requires the pinned genesis for its test chain, networking off, the checkpoint block on the active chain, confirmed unspent prevouts and exact amounts and scripts. Height comes from Core. The local configuration pins the epoch, previous and next roots, oracle roster, halt status, guardians, vault scripts, fee policy, profile and verifier. The six-block freshness window and expiry are rechecked immediately before reservation.
3. Rust recomputes conservation, payout order and the funding commitment. It reconstructs a version 2 transaction with two empty scriptSigs, fixed sequences, exact locktime, ordered payouts and a fresh P2WSH residual. The proposed serialization must match byte for byte. The second input enforces a seven-block CSV delay and 2-of-2 CHECKMULTISIG. Both signatures use BIP143 SIGHASH_ALL. The upstream PQSB test solver selects a possible locktime during fixture preparation. The signer can only solve the frozen transaction.
4. Two distinct members of the configured three-key Ed25519 roster must sign the test chain genesis, checkpoint digest and V2 statement digest under the release domain. The checkpoint's attestation root commits to the ordered roster and threshold. Signatures are detached to avoid circular commitments. A roster hash alone grants no authority.
5. Every signer independently reconstructs the 848-byte ESPQGCSTMTv1 record. Its first message contains the V2 digest and the checkpoint digest. The V2 digest commits to the V1 economic digest, checkpoint block and SHA-256 of the exact unsigned bytes. The funding root in V1 commits to both ordered wire outpoints, amounts and P2WSH scripts. The verifier must accept this exact record and proof under the pre-existing VK pin, relation, profile and soundness policy. The controller checks the receipt hashes, approval flags, exit status and CPU verifier identity. Each verifier caches only its authenticated VK and checks every submitted proof.
6. The harness requires distinct roles and policy digests and matching transaction, record, BIP143 and reservation digests before requesting signatures. Each signer locks its own journal, compares its script and policy against the original EspressoVM registration and verifies the reservation before release. The PQSB signer verifies both guardian signatures, reserves its OTS slot and checks the resulting witness against the frozen transaction. Core checks the fully signed transaction. The harness compares mined bytes and every output, checks both OTS and relay indexes, then verifies each journal has one registration, one reservation and one confirmation for the signed hash.

## Boundaries

* This is a local, single-host test with ephemeral keys, one shared isolated node, test-limit PQSB and separately configured processes. The harness provisions the local trust anchors before proving. It does not establish host isolation, HSM custody, rollback protection or distributed atomic commit. A crash after reservation leaves the domain consumed. Refusal tests cover failures before reservation.
* The oracle signatures, chain inclusion, confirmations, live freshness and Bitcoin witnesses are checked outside WHIR. Core enforces each input's script. It has no cross-input covenant forcing a compromised PQSB key holder to include the guardian input. The signing path enforces that policy off chain. Regtest exercises the original standard release without a receipt redemption.
* The old bare rollover harness and historical relay parsers remain compatibility fixtures. DLC, CET, adaptor signatures, synthetic verifier verdicts and direct SegWit signing are outside the custody path. The structural V1 API cannot authorize a release.

## Reproduce

Use a disposable Linux environment with Rust 1.90.0 for TradeLayer, Python 3.10+ with `cryptography`, Bitcoin Core 31.1 and the following independent checkouts. Build the external binaries outside this zero-dependency Cargo workspace.

| Variable | Upstream revision |
| --- | --- |
| `ESPRESSOVM` | [EspressoVM cc8a7bf](https://github.com/patrickdugan/EspressoVM/tree/cc8a7bfd3d47d5f202cc798b3652c8e2fbd4bafb) |
| `PQSB` | [PQSB 3580b12](https://github.com/EspressoSystems/PQSB/tree/3580b122962cca4089b92ae11cbd0ab1791682c5) |
| `SHZ` | [SatsHedgeZero c6e99c5](https://github.com/patrickdugan/SatsHedgeZero/tree/c6e99c5a7e58848400b8e930a44ae4b9fc8ebf92) |

Set the three checkout variables and `BITCOIND_BIN` to absolute paths. The harness creates and removes its own regtest datadir. Private Signet retains its chain for the separate restart check and deletes the disposable wallet. It never connects to an existing wallet. A live run replaces the public receipt with fresh random test identities and chain data. On a slow host, `TL_REGTEST_STARTUP_TIMEOUT` sets the Core startup deadline in seconds. These runs used 1,200 seconds. Use a private temporary directory with room for per-signer copies of the 146 MiB transition VK. The CPU proof used about 6.2 GiB of memory. It tested local journal consistency during the run only.

```sh
# Use a scratch copy of the pinned SHZ revision, leaving the upstream checkout intact.
scratch=$(mktemp -d)
git -C "$SHZ" archive c6e99c5a7e58848400b8e930a44ae4b9fc8ebf92 Cargo.toml crates bins | tar -x -C "$scratch"
cp adapters/pqsb-espresso-bridge/whir/tl-redeem.rs "$scratch/crates/shz-whir/src/bin/"
(cd "$scratch/crates/shz-whir" && cargo +stable build --locked --release --bins --target-dir "$scratch/target")
export SHZ_WHIR_PROVER_BIN="$scratch/target/release/shz-whir-prover"
export SHZ_WHIR_VERIFIER_BIN="$scratch/target/release/shz-whir-verifier"
export TL_REDEEM_BIN="$scratch/target/release/tl-redeem"
export RAYON_NUM_THREADS=3
# Offline verification of the published proof needs just these builds and Python.
python3 adapters/pqsb-espresso-bridge/verify_redemption_whir.py
export PQSB_IMPLEMENTATION_APP="$PQSB/pqai-btc-everything/implementation-app"
export PYTHONPATH="$ESPRESSOVM/src:$PQSB_IMPLEMENTATION_APP"
cargo build --locked --bin tradelayer-pqsb-rollover
cargo test --locked --test whir_state_oracle_settlement
python3 adapters/pqsb-rollover-regtest/regtest_espresso_whir_oracle_custody.py
# Use an existing writable directory for the private Signet chain.
signet_parent=$(mktemp -d)
python3 adapters/pqsb-rollover-regtest/regtest_espresso_whir_oracle_custody.py --private-signet-dir "$signet_parent"
python3 adapters/pqsb-rollover-regtest/verify_private_signet.py "$(dirname "$BITCOIND_BIN")" \
  "$signet_parent"/tl-whir-signet-* fixtures/private_signet_whir_redemption.json \
  > "$signet_parent"/verified.json && cp "$signet_parent"/verified.json fixtures/private_signet_chain_verification.json
python3 adapters/pqsb-espresso-bridge/verify_redemption_whir.py > "$signet_parent"/proof.json && \
  cp "$signet_parent"/proof.json fixtures/private_signet_redemption_verification.json
python3 -m unittest discover -s adapters/pqsb-espresso-bridge -v
```
