# EspressoVM custody on isolated regtest

The only supported custody entry point is `EspressoWhirCustodyController.authorize_and_sign_settlement`. Each process requires the TradeLayer Rust validator, authenticated State Oracle evidence, the existing CPU WHIR verifier and the EspressoVM disclosure journal. All qualification flags remain false. No deployment or real funds.

The [live receipt](../fixtures/espresso_whir_oracle_custody_report.json) records the exact unsigned transaction, funding evidence, oracle votes, guardian signatures, verifier receipts, rejection reasons, journal digests and mined result. The [offline tests](../adapters/pqsb-espresso-bridge/test_espresso_whir_custody.py) check both sets of signatures against that evidence. Reproducing the proof verification requires a live rerun. Proofs, verification keys and private material stay out of Git.

## Observed run

Bitcoin Core 31.1 ran with zero peers, networking disabled and standard relay policy. The three processes verified the same 848-byte record and 1,023,274-byte proof envelope. The verifier's `serve` mode keeps only the authenticated verification key warm in each process. Each request gets a fresh proof check. A broken pipe, malformed reply or timeout closes the session.

| Check | Result |
| --- | --- |
| 36 pre-signing refusals | Zero signing calls. The hashes of all three EspressoVM databases, the OTS journal and the relay journal matched before and after each case. |
| Stale evidence | All refused the height 118 checkpoint at height 125. The harness invalidated the seven disposable blocks to exercise the same evidence again at height 118. |
| Independent policy changes | A missing verifier, different VK pin or different prior root at guardian 1 aborted release by the other two processes. |
| Mismatched WHIR evidence | All three verifiers returned code 3 for corrupted proof bytes and for a newly attested statement paired with the original proof. |
| Exact release | The 1,364 vB settlement was mined at height 119. Core rejected a changed locktime and a missing guardian signature. Repeating the request produced no new signatures or journal writes. |
| Conservation | The 990,000 and 10,000 sat inputs funded 300,000 and 200,000 sat payouts, a 240 sat anchor, a 497,260 sat residual and a 2,500 sat fee. |

The public tests reconstruct both Rust digests, the WHIR record and the reservation fingerprint. They verify the detached oracle signatures and the two Bitcoin signatures and check the recorded refusals. A new run will have different transaction IDs and proof bytes.

## What each signer checks

1. The test provisions separate local directories, policies, keys, Rust processes and EspressoVM SQLite databases for two Bitcoin guardians and the PQSB signer. Each checks its own node view through loopback RPC. Requests contain just an unsigned transaction, a statement, oracle votes and a proof. Unknown fields, including caller-selected tip heights and verifier settings, are refused.
2. The signer requires the isolated regtest genesis, networking off, the checkpoint block on the active chain, confirmed unspent prevouts and exact amounts and scripts. Height comes from Core. The local configuration pins the epoch, previous and next roots, oracle roster, halt status, guardians, vault scripts, fee policy, profile and verifier. The six-block freshness window and expiry are rechecked immediately before reservation.
3. Rust recomputes conservation, payout order and the funding commitment. It reconstructs a version 2 transaction with two empty scriptSigs, fixed sequences, exact locktime, ordered payouts and a fresh P2WSH residual. The proposed serialization must match byte for byte. The second input enforces a seven-block CSV delay and 2-of-2 CHECKMULTISIG. Both signatures use BIP143 SIGHASH_ALL. The upstream PQSB test solver selects a possible locktime during fixture preparation. The signer can only solve the frozen transaction.
4. Two distinct members of the configured three-key Ed25519 roster must sign the regtest genesis, checkpoint digest and V2 statement digest under the release domain. The checkpoint's attestation root commits to the ordered roster and threshold. Signatures are detached to avoid circular commitments. A roster hash alone grants no authority.
5. Every signer independently reconstructs the 848-byte ESPQGCSTMTv1 record. Its first message contains the V2 digest and the checkpoint digest. The V2 digest commits to the V1 economic digest, checkpoint block and SHA-256 of the exact unsigned bytes. The funding root in V1 commits to both ordered wire outpoints, amounts and P2WSH scripts. The verifier must accept this exact record and proof under the pre-existing VK pin, relation, profile and soundness policy. The controller checks the receipt hashes, approval flags, exit status and CPU verifier identity.
6. The harness waits for matching fingerprints from all three processes before requesting signatures. Each signer locks and reserves its EspressoVM domain before releasing anything. The PQSB signer verifies both guardian signatures, reserves its OTS slot and checks the resulting witness against the frozen transaction. Core checks the fully signed transaction. The harness compares mined bytes and every output, then records exact-byte confirmation.

## Boundaries

* This is a local, single-host test with ephemeral keys, one shared isolated node, test-limit PQSB and separately configured processes. The harness provisions the local trust anchors before proving. It does not establish host isolation, HSM custody, rollback protection or distributed atomic commit. A crash after reservation leaves the domain consumed. Refusal tests cover failures before reservation.
* The oracle still attests economic validity. WHIR proves the existing Espresso release relation. Bitcoin enforces each input's script. It has no cross-input covenant forcing a compromised PQSB key holder to include the guardian input. The signing path enforces that policy off chain.
* The old bare rollover harness and historical relay parsers remain compatibility fixtures. DLC, CET, adaptor signatures, synthetic verifier verdicts and direct SegWit signing are outside the custody path. The structural V1 API cannot authorize a release.

## Reproduce

Use a disposable Linux environment with Rust 1.90.0 for TradeLayer, Python 3.10+ with `cryptography`, Bitcoin Core 31.1 and the following independent checkouts. Build the external binaries outside this zero-dependency Cargo workspace.

| Variable | Upstream revision |
| --- | --- |
| `ESPRESSOVM` | [EspressoVM cc8a7bf](https://github.com/patrickdugan/EspressoVM/tree/cc8a7bfd3d47d5f202cc798b3652c8e2fbd4bafb) |
| `PQSB` | [PQSB 3580b12](https://github.com/EspressoSystems/PQSB/tree/3580b122962cca4089b92ae11cbd0ab1791682c5) |
| `SHZ` | [SatsHedgeZero c6e99c5](https://github.com/patrickdugan/SatsHedgeZero/tree/c6e99c5a7e58848400b8e930a44ae4b9fc8ebf92) |

Set the three checkout variables and `BITCOIND_BIN` to absolute paths. The harness creates and removes its own regtest datadir. It never connects to an existing wallet. A live run replaces the public receipt with fresh random test identities and chain data. On a slow host, `TL_REGTEST_STARTUP_TIMEOUT` sets the Core startup deadline in seconds. This run used 1,200 seconds and a private RAM-backed temporary directory. It tested local journal consistency during the run only.

```sh
(cd "$SHZ/crates/shz-whir" && cargo +stable build --locked --release --bins)
export SHZ_WHIR_PROVER_BIN="$SHZ/crates/shz-whir/target/release/shz-whir-prover"
export SHZ_WHIR_VERIFIER_BIN="$SHZ/crates/shz-whir/target/release/shz-whir-verifier"
export PQSB_IMPLEMENTATION_APP="$PQSB/pqai-btc-everything/implementation-app"
export PYTHONPATH="$ESPRESSOVM/src:$PQSB_IMPLEMENTATION_APP"
cargo build --locked --bin tradelayer-pqsb-rollover
cargo test --locked --test whir_state_oracle_settlement
python3 adapters/pqsb-rollover-regtest/regtest_espresso_whir_oracle_custody.py
python3 -m unittest discover -s adapters/pqsb-espresso-bridge -v
```
