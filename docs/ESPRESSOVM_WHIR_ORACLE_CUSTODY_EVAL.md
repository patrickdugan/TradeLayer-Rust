# EspressoVM custody on isolated regtest and private Signet

The only supported custody entry point is `EspressoWhirCustodyController.authorize_and_sign_settlement`. Each process requires the TradeLayer Rust validator, authenticated State Oracle evidence, the existing CPU WHIR verifier and the EspressoVM disclosure journal. **This is off-chain proof-gated custody (not Bitcoin L1 script-enforced proof verification / BitVM3)** and **all live evidence is strictly isolated local regtest or private challenge-51 Signet (not public Bitcoin Testnet4)**. See the independent review, Lean-vs-Rust invariant audit, and disposable regtest defensive receipts in [PROOF_BOUND_CUSTODY_QUALIFICATION_AUDIT.md](PROOF_BOUND_CUSTODY_QUALIFICATION_AUDIT.md). All qualification flags remain `false`. No deployment or real funds.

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

## V2 general TradeLayer blocks, 2-of-3 Ed25519 oracles, chain inclusion and live freshness

The [V2 prover binary](../adapters/pqsb-espresso-bridge/whir/tl-general-proof/main.rs) extends WHIR proving beyond the v1 singleton redemption into five witness-independent KoalaBear R1CS circuits (`<= 2^21` constraints each) paired with the unmodified EspressoVM release proof (`6` WHIR proofs total). Zero modifications were made to upstream `SatsHedgeZero` (`c6e99c5`) or `shz-whir-verifier`. Every envelope verifies under the stock pure-CPU verifier (`r1_f6_4_p16`, `JohnsonBound`, `--strict-interactive` >= 96 bits, 16/16 parser controls):

| Circuit | Relation ID | Constraints | Witness-independent VK SHA-256 pin | Offline CPU verify |
| --- | --- | ---: | --- | ---: |
| `espresso` | `shz/espresso-release-pqgc05/v1` | — | `ee146cd80b0ec03b78ecbcbb0c86dfcfcb524f65507dbc104b7f5a4e5d9eb39a` | — |
| `oracle-ed25519-top` | `tl/oracle-ed25519-top/v2` | 1,831,809 | `7386109450732486866a09fc0eb2da434db5e68dcb8f7282c387c168978294e6` | 29.7–148.8 ms |
| `oracle-ed25519-bot` | `tl/oracle-ed25519-bot/v2` | 1,488,209 | `08da03051d1982edde7df1bdd61f894594fa12a7473325ad047014df1980b1b5` | 31.5–54.3 ms |
| `chain-freshness` | `tl/chain-freshness/v2` | 1,545,477 | `7f0b94a72ade96e44afabe251752ac0df12cef496686c1ff5590923388e7fbd2` | 31.7–50.9 ms |
| `block-inclusion` | `tl/block-inclusion/v2` | 2,030,542 | `4cc01dd95fb817c22606083958e1afbe84685bf730df96c0ff4106cde069712b` | 41.8 ms |
| `block-state` | `tl/general-block-redemption/v2` | 2,087,395 | `384c24ccf783de48681d4368c3e4d7779955a816c8e3ff3d4f9cb287e220287d` | 62.7 ms |

The live [V2 Signet report](../fixtures/private_signet_general_v2_report.json) exercises a 4-transaction mined checkpoint block (`[coinbase, non-TL BTC spend, tlS2 300,000 Alice->Bob, tlR2 400,000 partial redeem]`) with 2 freshness blocks (`delta = 2`), `590,000` remaining atoms across 2 holders backed by a `597,499`-sat residual PQSB vault, 47/47 pre-signing refusal controls across 3 independent signer processes, a [wallet-disabled `verifychain 4 0` receipt](../fixtures/private_signet_general_v2_chain_verification.json) (`txid` `ce32c30e952c8dc5651ae039dd14b8c009af188ef8a83ef7ac89e9f6bfd45835`), and [offline 5-VK + 22/22 negative R1CS verification](../fixtures/private_signet_general_v2_verification.json).

## V3 private Signet clearing, offline Testnet4 header compatibility, winner PnL sweep and standard mempool relay

> **Scope clarification:** Despite the `testnet_clearing_v3` mode/fixture identifier, the live V3 clearing run executes exclusively on an **isolated local private challenge-51 Signet** (`network = "signet"`, `signet_challenge = "51"`, `connections = 0`, `allow_public_broadcast = false`). Public Bitcoin Testnet4 is **not** exercised and remains unqualified (`public_testnet4_qualified = false`); the only Testnet4 check is an offline single-header PoW bound check on Testnet4 genesis (`00000000da84f2ba...`, `0x1d00ffff <= 0x1e0377ae`).

The V3 extension keeps all v1 and v2 circuits, VK pins and fixtures unchanged, adds an offline Testnet4 verifier configuration profile (`allow_public_broadcast = false`, `genesis = 00000000da84f2bafbbc53dee25a72ae507ff4914b867c565be350b0da8bf043`, `pow_limit = 0x1d00ffff <= 0x1e0377ae` checked against Bitcoin Core 31.1's BIP94 Testnet4 genesis header), and replaces the v1/v2 non-standard 1-sat `OP_RETURN OP_NOP` marker with a **209-byte mempool-standard SegWit withdrawal** carrying a `0`-sat push-only `OP_RETURN PUSH32 <redemption_event_v2>` (`6a20...`, 34 bytes, `TX_NULL_DATA`).

Two new V3 circuits join the three unchanged V2 oracle and freshness circuits (plus EspressoVM release) for a complete 6-proof CPU WHIR suite:

| Circuit | Relation ID | Constraints | Peak RSS | Witness-independent VK SHA-256 pin | Offline CPU verify |
| --- | --- | ---: | ---: | --- | ---: |
| `clearing-inclusion` | `tl/clearing-inclusion/v3` | 2,032,420 | 6.41 GiB | `701bfdba724c54f1184c73acf235e49f91eba823ed8e3a6ad378bcd246d95e46` | 29.5 ms |
| `clearing-settlement` | `tl/clearing-settlement/v3` | 2,047,057 | 6.42 GiB | `cc48cbe938cafd7474d7c6140db9a012e0262b0058b85cdc03ffe9bfaef841f4` | 30.8 ms |

The live [V3 clearing audit](../fixtures/testnet_clearing_v3_report.json) runs end-to-end on an isolated Bitcoin Core 31.1 chain (`-acceptnonstdtxn=0`, `-networkactive=0 -connect=0`, zero peers, zero public-chain broadcasts):

1. **Multi-depositor deposit & receipt issuance:** Funds a `990,000`-sat PQSB SegWit P2WSH vault plus a `10,000`-sat 2-of-2 CSV=7 Guardian P2WSH output (`1,000,000` sats total), mined at height 111. At height 117 (`7` confirmations), Rust issues `990,000` Property-164 TL-BTC receipt atoms across three depositors (`Alice = 400,000`, `Bob = 400,000`, `Carol = 190,000`) under `TL-MULTI-RECEIPT-V3|signet-51|` (`deposit_receipt_id` `d2c25e49c875b35d224bcae32531773ad681b01f3c505cf4b1ca7fac73b85c12`).
2. **Real `tradelayer_core::economic::EconomicState` clearing session:** Opens and closes two perpetual futures trades (`notional = 10`, `leverage = 20`, `ConservingV1`, `ConservingMarkBasisV1`, `tally::calculate_match_fees`, `TLEC` snapshot `1f45a60ed055b44b...`):
   * Trade 1: `Alice` LONG `1` vs `Bob` SHORT `1`, open `10` -> close `12` (`+200,000` PnL, `5,000` clearing fee/side).
   * Trade 2: `Carol` LONG `1` vs `Bob` SHORT `1`, open `12` -> close `13` (`+100,000` PnL, `5,000` clearing fee/side).
   * Post-clearing token balances (`openPositionsAfterClose = 0`, `lockedMarginAfterClose = 0`, `unfundedLossAtoms = 0`, `conservationVerified = true`): **`Alice = 595,000` (`+195,000` net)**, **`Carol = 285,000` (`+95,000` net)**, **`Bob = 90,000` (`-310,000` net)**, protocol **`fee_sinks[164] = 20,000`** (`sum = 990,000`).
3. **Mined clearing checkpoint block & live freshness:** Broadcasts three mempool-standard transactions (`tlK2 #1`, `tlK2 #2`, and Winner `Alice`'s `tlR2` redemption sweeping `595,000` TL-BTC — exceeding her `400,000` initial deposit by `+195,000` realized clearing PnL) mined at height 118 in causal fee-rate order (`[coinbase, tlK2 #1, tlK2 #2, tlR2]`), leaving `395,000` remaining supply (`Carol 285k + Bob 90k + fee_sinks 20k`), followed by 2 freshness blocks (live tip height 120, `delta = 2 <= 6`).
4. **6-proof CPU WHIR authorization & 48/48 refusal controls:** All 3 independent signer processes (`guardian0`, `guardian1`, `pqsb`) independently replay multi-depositor issuance, the real `EconomicState` clearing session, and the mined L1 checkpoint block, verify all 6 WHIR proofs under pinned VKs via stock pure-CPU `shz-whir-verifier`, refuse all **48/48** adversarial controls with 0 signatures and 0 journal drift, and refuse replay after release.
5. **Standard mempool relay & mining (no `generateblock` bypass):** Bitcoin Core's `testmempoolaccept` returned **`allowed: true`** (`vsize = 1,363 vB`, fee `2,500` sats) for the signed 209-byte PQSB+Guardian SegWit withdrawal (`595,000` sats to Winner `Alice`, `0`-sat push-only `OP_RETURN PUSH32`, `402,500` sats to residual PQSB P2WSH vault `>= 395,000` remaining supply). The withdrawal entered Bitcoin Core's live mempool via `sendrawtransaction` and was mined normally via `generatetoaddress` at height 121 (`txid` `df195b35cd97b387978b282b76eb1a9faac1f49df58fc1bee52eae6d13e26e26`, block `0000001bc71d09afa925434b43c8d5edc83932256322f2b94be5db2ab74d8a60`), with all 3 Espresso SQLite journals confirming `register -> reserve -> confirm`.
6. **Independent verification receipts:** Both the [wallet-disabled `verifychain 4 0` receipt](../fixtures/testnet_clearing_v3_chain_verification.json) and the [offline 5-VK + 24/24 negative R1CS receipt](../fixtures/testnet_clearing_v3_verification.json) pass without wallets, keys or private state, alongside 30/30 Python bridge unit tests (`0` skipped).

## What each signer checks

1. The test provisions separate local directories, policies, keys, Rust processes and EspressoVM SQLite databases for two Bitcoin guardians and the PQSB signer. Each checks its own node view through loopback RPC. Requests contain just an unsigned transaction, a statement, oracle votes and the required proofs. Unknown fields, including caller-selected tip heights and verifier settings, are refused.
2. The signer requires the pinned genesis for its test chain, networking off, the checkpoint block on the active chain, confirmed unspent prevouts and exact amounts and scripts. Height comes from Core. The local configuration pins the epoch, previous and next roots, oracle roster, halt status, guardians, vault scripts, fee policy, profile and verifier. The six-block freshness window and expiry are rechecked immediately before reservation.
3. Rust recomputes conservation, payout order and the funding commitment. It reconstructs a version 2 transaction with two empty scriptSigs, fixed sequences, exact locktime, ordered payouts and a fresh P2WSH residual. The proposed serialization must match byte for byte. The second input enforces a seven-block CSV delay and 2-of-2 CHECKMULTISIG. Both signatures use BIP143 SIGHASH_ALL. The upstream PQSB test solver selects a possible locktime during fixture preparation. The signer can only solve the frozen transaction.
4. Two distinct members of the configured three-key Ed25519 roster must sign the test chain genesis, checkpoint digest and V2 statement digest under the release domain. The checkpoint's attestation root commits to the ordered roster and threshold. Signatures are detached to avoid circular commitments. A roster hash alone grants no authority.
5. Every signer independently reconstructs the 848-byte ESPQGCSTMTv1 record. Its first message contains the V2 digest and the checkpoint digest. The V2 digest commits to the V1 economic digest, checkpoint block and SHA-256 of the exact unsigned bytes. The funding root in V1 commits to both ordered wire outpoints, amounts and P2WSH scripts. The verifier must accept this exact record and proof under the pre-existing VK pin, relation, profile and soundness policy. The controller checks the receipt hashes, approval flags, exit status and CPU verifier identity. Each verifier caches only its authenticated VK and checks every submitted proof.
6. The harness requires distinct roles and policy digests and matching transaction, record, BIP143 and reservation digests before requesting signatures. Each signer locks its own journal, compares its script and policy against the original EspressoVM registration and verifies the reservation before release. The PQSB signer verifies both guardian signatures, reserves its OTS slot and checks the resulting witness against the frozen transaction. Core checks the fully signed transaction. The harness compares mined bytes and every output, checks both OTS and relay indexes, then verifies each journal has one registration, one reservation and one confirmation for the signed hash.

## Boundaries

* This is a local, single-host test with ephemeral keys, one shared isolated node, test-limit PQSB and separately configured processes. The harness provisions the local trust anchors before proving. It does not establish host isolation, HSM custody, rollback protection or distributed atomic commit. A crash after reservation leaves the domain consumed. Refusal tests cover failures before reservation.
* In v1, the oracle signatures, chain inclusion, confirmations, live freshness and Bitcoin witnesses are checked outside WHIR. In v2 and v3, the 2-of-3 Ed25519 quorum signatures, 80-byte PoW header chain, live freshness (`delta <= 6`), deposit Merkle branch, complete 4-tx block parsing, multi-holder state transitions, clearing PnL/fee arithmetic (`tlK2`), and exact 209/210-byte withdrawal templates are proved inside WHIR R1CS; Bitcoin input witness script execution and cross-input covenant policy remain enforced off chain by Core and the signing quorum, and the v2/v3 circuits are bounded to 4-tx blocks, 4 active holders, and test-limit PQSB.
* **Proof-gated custody vs. Bitcoin-enforced verification:** Bitcoin L1 Script verifies only input 0 PQSB `p2wsh_tags` hashlocks, input 1 2-of-2 guardian ECDSA (`SIGHASH_ALL`, BIP-62 Low-S, BIP-66 DER) with 7-block CSV, and BIP-113 `nLockTime < mediantime`. Bitcoin L1 does **not** verify WHIR proofs, State Oracle signatures, TradeLayer state roots, or cross-input covenants (`bitcoin_enforced_proof_verification = false`, `bitvm3_onchain_verified = false`).
* **Private Signet vs. public Testnet4:** All qualification flags (`production_qualified`, `public_testnet4_qualified`, `custody_authorized`, `bitvm3_onchain_verified`, `bitcoin_enforced_proof_verification`, `mainnet_funded_verdict_binding`, `full_economic_transition_proved`) remain `false`. The Testnet4 verifier profile keeps `allow_public_broadcast = false`; live runs execute strictly on isolated local regtest or private challenge-51 Signet chains with zero peers and no public-chain transactions or real funds. See [PROOF_BOUND_CUSTODY_QUALIFICATION_AUDIT.md](PROOF_BOUND_CUSTODY_QUALIFICATION_AUDIT.md) for the full Lean-vs-Rust invariant audit, unproved assumptions, and disposable regtest defensive receipts.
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

# Reproduce V2 general-block & V3 multi-depositor clearing standard-relay audits:
cp -r adapters/pqsb-espresso-bridge/whir/tl-general-proof "$scratch/crates/shz-whir/src/bin/"
(cd "$scratch/crates/shz-whir" && cargo +stable build --offline --release --bin tl-general-proof --target-dir "$scratch/target")
export TL_GENERAL_PROOF_BIN="$scratch/target/release/tl-general-proof"
"$TL_GENERAL_PROOF_BIN" self-test
python3 adapters/pqsb-espresso-bridge/verify_general_whir_v2.py
python3 adapters/pqsb-espresso-bridge/verify_clearing_whir_v3.py
v3_dir=$(mktemp -d)
python3 adapters/pqsb-rollover-regtest/testnet_clearing_v3.py --signet-dir "$v3_dir"
python3 adapters/pqsb-rollover-regtest/verify_private_signet.py "$(dirname "$BITCOIND_BIN")" \
  "$v3_dir"/tl-whir-signet-* fixtures/testnet_clearing_v3_report.json
```
