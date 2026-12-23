"""Independent verification of the V2 general-block, chain-inclusion, freshness, and Ed25519 fixtures.

Does not import the custody signer (`espresso_whir_custody.py`).
"""

from __future__ import annotations

import hashlib
import json
import unittest
from pathlib import Path

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey
from qsb2 import tx as bitcoin

from general_proof_record import (
    SIGNET_GENESIS_HEX,
    V2_PROOF_ORDER,
    V2_PROOF_SPECS,
    build_block_inclusion_public,
    build_block_state_public,
    build_chain_freshness_public,
    build_oracle_public128,
    compute_block_tx_batch_digest,
    compute_deposit_merkle_siblings,
    compute_merkle_root_wire,
    make_tl_fee_sink_spk,
    make_tl_issue_spk,
    make_tl_redeem_spk,
    make_tl_send_spk,
    parse_general_block_txs,
    parse_nonwitness_tx,
    strip_segwit,
)

FIXTURES = Path(__file__).resolve().parents[2] / "fixtures"
V2_REPORT = FIXTURES / "private_signet_general_v2_report.json"
V2_BUNDLE = FIXTURES / "private_signet_general_v2_bundle.json"
V2_CHAIN_VER = FIXTURES / "private_signet_general_v2_chain_verification.json"
V2_PROOF_VER = FIXTURES / "private_signet_general_v2_verification.json"


def _sha256(data: bytes) -> bytes:
    return hashlib.sha256(data).digest()


def _make_nonwit_tx(inputs, outputs, locktime=0) -> bytes:
    raw = bytearray((2).to_bytes(4, "little"))
    raw.append(len(inputs))
    for prev_txid_w, prev_vout, script_sig, seq in inputs:
        raw.extend(prev_txid_w)
        raw.extend(prev_vout.to_bytes(4, "little"))
        raw.append(len(script_sig))
        raw.extend(script_sig)
        raw.extend(seq.to_bytes(4, "little"))
    raw.append(len(outputs))
    for sats, spk in outputs:
        raw.extend(sats.to_bytes(8, "little"))
        raw.append(len(spk))
        raw.extend(spk)
    raw.extend(locktime.to_bytes(4, "little"))
    return bytes(raw)


class GeneralWhirV2WireAndParserTests(unittest.TestCase):
    def test_carrier_parsers_and_anti_censorship(self):
        alice = b"\x00\x14" + b"\x11" * 20
        bob = b"\x00\x14" + b"\x22" * 20
        rid = b"\xcc" * 32

        parent_alice = _make_nonwit_tx([(b"\x77" * 32, 0, b"", 0xFFFF_FFFE)], [(20_000, alice)])
        p_txid_w = parse_nonwitness_tx(parent_alice)["txid_wire"]
        p_txid_d = p_txid_w[::-1].hex()

        cb = _make_nonwit_tx(
            [(bytes(32), 0xFFFF_FFFF, b"\x03\x76\x00\x00\x01", 0xFFFF_FFFF)],
            [(5_000_000_000, bob), (0, b"\x6a\x24\xaa\x21\xa9\xed" + b"\x33" * 32)],
        )
        tx_send = _make_nonwit_tx([(p_txid_w, 0, b"", 0xFFFF_FFFE)], [(0, make_tl_send_spk(bob, 300_000)), (17_000, alice)])
        tx_fee = _make_nonwit_tx([(p_txid_w, 0, b"", 0xFFFF_FFFE)], [(0, make_tl_fee_sink_spk(5_000)), (17_000, alice)])
        tx_redeem = _make_nonwit_tx(
            [(p_txid_w, 0, b"", 0xFFFF_FFFE)], [(17_000, alice), (0, make_tl_redeem_spk(rid, 400_000))]
        )

        rust_txs, meta = parse_general_block_txs([cb, tx_send, tx_fee, tx_redeem], {p_txid_d: parent_alice})
        self.assertEqual([t["op"] for t in rust_txs], ["non_tl", "send", "fee_sink", "redeem"])
        self.assertEqual(rust_txs[1]["sender"], alice.hex())
        self.assertEqual(rust_txs[1]["recipient"], bob.hex())
        self.assertEqual(rust_txs[2]["amount_sats"], 5_000)
        self.assertEqual(rust_txs[3]["holder"], alice.hex())
        self.assertEqual(rust_txs[3]["amount_sats"], 400_000)
        self.assertEqual([m["op_code"] for m in meta], [1, 3, 2])
        self.assertEqual(len(compute_block_tx_batch_digest(rust_txs)), 32)

        # Issue carrier parse check
        tx_issue = _make_nonwit_tx([(p_txid_w, 0, b"", 0xFFFF_FFFE)], [(0, make_tl_issue_spk(rid, bob, 100_000))])
        itxs, imeta = parse_general_block_txs([cb, tx_issue], {})
        self.assertEqual(itxs[1]["op"], "issue")
        self.assertEqual(imeta[0]["op_code"], 4)

        # Coinbase TL OP_RETURN smuggling must fail
        bad_cb = _make_nonwit_tx(
            [(bytes(32), 0xFFFF_FFFF, b"\x03\x76\x00\x00\x01", 0xFFFF_FFFF)],
            [(5_000_000_000, bob), (0, make_tl_send_spk(bob, 100))],
        )
        with self.assertRaisesRegex(ValueError, "forbidden TradeLayer"):
            parse_general_block_txs([bad_cb], {})

        # Missing parent tx for Send must fail
        with self.assertRaisesRegex(ValueError, "missing parent"):
            parse_general_block_txs([cb, tx_send], {})

    def test_merkle_tree_and_deposit_siblings(self):
        txids = [_sha256(bytes([i])) for i in range(3)]
        root = compute_merkle_root_wire(txids)
        sibs = compute_deposit_merkle_siblings(txids, 1)
        self.assertEqual(len(sibs), 128)
        l0 = hashlib.sha256(hashlib.sha256(txids[0] + txids[1]).digest()).digest()
        l1 = hashlib.sha256(hashlib.sha256(txids[2] + txids[2]).digest()).digest()
        self.assertEqual(root, hashlib.sha256(hashlib.sha256(l0 + l1).digest()).digest())
        self.assertEqual(sibs[0:32], txids[0])
        self.assertEqual(sibs[32:64], l1)

    def test_v2_live_signet_fixtures_and_cross_proof_linkage(self):
        if not V2_REPORT.is_file() or not V2_BUNDLE.is_file():
            self.skipTest("live signet V2 fixtures not yet generated")
        r = json.loads(V2_REPORT.read_bytes())
        b = json.loads(V2_BUNDLE.read_bytes())

        self.assertEqual(r["status"], "PASS")
        self.assertEqual(r["mode"], "signet_general_v2")
        self.assertEqual(r["network"], "signet")
        self.assertEqual(r["signet_challenge"], "51")
        self.assertEqual(r["genesis_hash"], SIGNET_GENESIS_HEX)
        self.assertFalse(r["networkactive"])
        self.assertEqual(r["connections"], 0)
        self.assertTrue(all(v is False for v in r["qualification"].values()))
        self.assertEqual(r["worker_processes"], 3)
        self.assertEqual(set(r["signers"]), {"guardian0", "guardian1", "pqsb"})
        self.assertGreaterEqual(len(r["negative_controls"]), 40)
        for name, control in r["negative_controls"].items():
            self.assertEqual(control["signatures"], 0, name)
            self.assertEqual(control["journals_before_sha256"], control["journals_after_sha256"], name)

        # Verify partial withdrawal math & remaining multi-holder backing
        gen = r["general"]
        self.assertEqual(gen["issued"]["supplyAtoms"], "990000")
        self.assertEqual(gen["applied"]["supplyAtoms"], "590000")
        self.assertEqual(len(gen["applied"]["balances"]), 2)
        self.assertEqual(sum(int(x["atoms"]) for x in gen["applied"]["balances"]), 590_000)
        self.assertEqual(r["settlement"]["outputs_verified_sats"], [400_000, 1, 597_499])
        self.assertGreaterEqual(r["settlement"]["residual_vault_backing_sats"], 590_000)
        self.assertEqual(r["freshness_delta"], 2)

        # Verify raw 210B unsigned tx & BIP143 agreement across all 3 signers
        raw = bytes.fromhex(r["unsigned_tx"])
        self.assertEqual(len(raw), 210)
        tx = bitcoin.parse_tx(raw)
        self.assertEqual(tx.serialize(False), raw)
        self.assertEqual(strip_segwit(raw), raw)
        self.assertEqual(tx.txid(), r["settlement"]["txid"])
        self.assertLess(tx.locktime, r["live_tip_timestamp"])

        # Independently verify native Ed25519 quorum signatures against attested release message
        msg = (
            b"TL-ORACLE-RELEASE-V2|"
            + bytes.fromhex(SIGNET_GENESIS_HEX)
            + bytes.fromhex(r["checkpoint_digest"])
            + bytes.fromhex(r["statement_digest"])
        )
        seen_idx = set()
        for vote in r["attestations"]:
            idx = vote["index"]
            self.assertNotIn(idx, seen_idx)
            seen_idx.add(idx)
            Ed25519PublicKey.from_public_bytes(bytes.fromhex(r["oracle_keys"][idx])).verify(
                bytes.fromhex(vote["signature"]), msg
            )
        self.assertGreaterEqual(len(seen_idx), 2)

        # Independently check all 5 V2 proof envelopes, VK pins, public record hashes & cross-proof links!
        pubs = {k: bytes.fromhex(b["public_hex"][k]) for k in V2_PROOF_ORDER}
        for k in V2_PROOF_ORDER:
            spec = V2_PROOF_SPECS[k]
            meta = r["v2_proofs"][k]
            env_path = FIXTURES / f"private_signet_general_v2_{k}.shzw01"
            self.assertTrue(env_path.is_file(), env_path)
            env_bytes = env_path.read_bytes()
            self.assertEqual(meta["relation_id"], spec["relation_id"])
            self.assertEqual(meta["vk_sha256"], spec["vk_pin"])
            self.assertEqual(len(pubs[k]), spec["public_bytes"])
            self.assertEqual(_sha256(pubs[k]).hex(), meta["record_sha256"])
            self.assertEqual(_sha256(env_bytes).hex(), meta["envelope_sha256"])
            self.assertTrue(meta["strict_interactive_passed"])
            self.assertEqual(meta["parser_controls_rejected"], 16)
            for signer in r["signers"].values():
                self.assertEqual(signer["v2_record_sha256"][k], meta["record_sha256"])
                self.assertEqual(signer["v2_receipts"][k]["envelope_sha256"], meta["envelope_sha256"])
                self.assertEqual(signer["v2_receipts"][k]["vk_sha256"], spec["vk_pin"])
                self.assertEqual(signer["v2_receipts"][k]["relation_id"], spec["relation_id"])
                self.assertFalse(signer["v2_receipts"][k]["honesty"]["custody_authorized"])

        # Cross-proof cryptographic linkage checks
        self.assertEqual(pubs["oracle_top"][128:160], pubs["oracle_bot"][0:32])
        self.assertEqual(pubs["oracle_top"][32:64], pubs["block_state"][364:396])
        self.assertEqual(pubs["oracle_top"][64:96], pubs["block_state"][404:436])
        self.assertEqual(pubs["oracle_top"][96:128], pubs["block_state"][436:468])
        self.assertEqual(pubs["chain_freshness"][176:240], pubs["block_inclusion"][0:64])
        self.assertEqual(pubs["chain_freshness"][40:80], pubs["block_state"][188:228])
        self.assertEqual(pubs["chain_freshness"][80:120], pubs["block_state"][260:300])
        self.assertEqual(pubs["chain_freshness"][164:172], pubs["block_state"][396:404])
        self.assertEqual(pubs["chain_freshness"][172:176], pubs["block_state"][674:678])
        self.assertEqual(pubs["block_inclusion"][64:220], pubs["block_state"][0:156])
        self.assertEqual(pubs["block_inclusion"][220:252], pubs["block_state"][332:364])

        # Reconstruct public records from report fields & assert exact byte equality!
        self.assertEqual(
            build_oracle_public128(
                genesis_hex=SIGNET_GENESIS_HEX,
                attestation_root_hex=r["statement"]["attestation_root"],
                checkpoint_digest_hex=r["checkpoint_digest"],
                statement_digest_hex=r["statement_digest"],
            )
            + bytes.fromhex(r["oracle_handoff_digest"]),
            pubs["oracle_top"],
        )
        self.assertEqual(
            build_block_state_public(
                prevouts=r["prevouts"],
                deposit_receipt_id_hex=gen["issued"]["depositReceiptId"],
                prev_height=gen["issued"]["blockHeight"],
                prev_block_hash=gen["issued"]["blockHash"],
                pre_state_root_hex=gen["issued"]["stateRoot"],
                checkpoint_height=gen["applied"]["blockHeight"],
                checkpoint_block_hash=gen["applied"]["blockHash"],
                post_state_root_hex=gen["applied"]["stateRoot"],
                block_tx_batch_digest_hex=gen["applied"]["lastBlock"]["blockTxBatchDigest"],
                attestation_root_hex=r["statement"]["attestation_root"],
                expiry_height=r["statement"]["expiry_height"],
                checkpoint_digest_hex=r["checkpoint_digest"],
                statement_digest_hex=r["statement_digest"],
                unsigned_tx=raw,
            ),
            pubs["block_state"],
        )
        self.assertEqual(
            build_block_inclusion_public(
                deposit_merkle_root_wire=pubs["chain_freshness"][176:208],
                checkpoint_merkle_root_wire=pubs["chain_freshness"][208:240],
                prevouts=r["prevouts"],
                block_tx_batch_digest=compute_block_tx_batch_digest(gen["block_txs"]),
            ),
            pubs["block_inclusion"],
        )
        self.assertEqual(
            build_chain_freshness_public(
                deposit_height=r["deposit_height"],
                deposit_block_hash=r["deposit_block"],
                prev_height=gen["issued"]["blockHeight"],
                prev_block_hash=gen["issued"]["blockHash"],
                checkpoint_height=r["checkpoint_height"],
                checkpoint_block_hash=r["checkpoint_block"],
                live_tip_height=r["live_tip_height"],
                live_tip_hash=r["live_tip_hash"],
                live_tip_timestamp=r["live_tip_timestamp"],
                expiry_height=r["statement"]["expiry_height"],
                tx_locktime=tx.locktime,
                deposit_merkle_root_wire=pubs["chain_freshness"][176:208],
                checkpoint_merkle_root_wire=pubs["chain_freshness"][208:240],
            ),
            pubs["chain_freshness"],
        )

    def test_v2_wallet_disabled_and_offline_verification_receipts(self):
        if not V2_REPORT.is_file() or not V2_CHAIN_VER.is_file() or not V2_PROOF_VER.is_file():
            self.skipTest("live signet V2 verification receipts not yet generated")
        r = json.loads(V2_REPORT.read_bytes())
        cv = json.loads(V2_CHAIN_VER.read_bytes())
        pv = json.loads(V2_PROOF_VER.read_bytes())

        self.assertEqual(cv["status"], "PASS")
        self.assertEqual(cv["mode"], "signet_general_v2")
        self.assertEqual(cv["chain"], "signet")
        self.assertEqual(cv["signet_challenge"], "51")
        self.assertEqual(cv["peers"], 0)
        self.assertFalse(cv["networkactive"])
        self.assertFalse(cv["wallet_enabled"])
        self.assertEqual(cv["verifychain_level"], 4)
        self.assertFalse(cv["production_qualified"])
        self.assertEqual(cv["txid"], r["settlement"]["txid"])
        self.assertEqual(cv["block"], r["settlement"]["block"])
        self.assertEqual(cv["signed_sha256"], r["settlement"]["signed_sha256"])
        self.assertEqual(cv["paid_sats"], 400_000)
        self.assertEqual(cv["remaining_supply_atoms"], 590_000)
        self.assertEqual(cv["residual_vault_sats"], 597_499)
        self.assertEqual(cv["unsigned_sha256"], _sha256(bytes.fromhex(r["unsigned_tx"])).hex())

        self.assertEqual(pv["status"], "PASS")
        self.assertTrue(pv["cross_proof_public_linkage_verified"])
        self.assertFalse(pv["production_qualified"])
        self.assertEqual(pv["negative_control_count"], 22)
        for k in V2_PROOF_ORDER:
            vc = pv["verified_circuits"][k]
            self.assertEqual(vc["relation_id"], V2_PROOF_SPECS[k]["relation_id"])
            self.assertEqual(vc["vk_sha256"], V2_PROOF_SPECS[k]["vk_pin"])
            self.assertEqual(vc["record_sha256"], r["v2_proofs"][k]["record_sha256"])
            self.assertEqual(vc["envelope_sha256"], r["v2_proofs"][k]["envelope_sha256"])


if __name__ == "__main__":
    unittest.main()
