"""Independent verification of the V3 Testnet4 verifier profile, multi-depositor clearing session,
winner PnL sweep, standard-relay mempool withdrawal, and 6-proof WHIR fixtures.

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
    TESTNET4_GENESIS_HEADER_HEX,
    TESTNET4_GENESIS_HEX,
    V3_PROOF_ORDER,
    V3_PROOF_SPECS,
    build_block_inclusion_public,
    build_chain_freshness_public,
    build_clearing_settlement_public,
    build_oracle_public128,
    build_testnet4_verifier_config,
    compute_block_tx_batch_digest,
    make_tl_clearing_spk,
    make_tl_redeem_spk,
    parse_general_block_txs,
    parse_nonwitness_tx,
    strip_segwit,
    verify_testnet4_header_pow_compatible,
)

FIXTURES = Path(__file__).resolve().parents[2] / "fixtures"
V3_REPORT = FIXTURES / "testnet_clearing_v3_report.json"
V3_BUNDLE = FIXTURES / "testnet_clearing_v3_bundle.json"
V3_CHAIN_VER = FIXTURES / "testnet_clearing_v3_chain_verification.json"
V3_PROOF_VER = FIXTURES / "testnet_clearing_v3_verification.json"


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


class ClearingWhirV3Tests(unittest.TestCase):
    def test_tlk2_clearing_parser_and_short_holder_authentication(self):
        alice = b"\x00\x14" + b"\x11" * 20
        bob = b"\x00\x14" + b"\x22" * 20
        carol = b"\x00\x14" + b"\x33" * 20
        rid = b"\xcc" * 32

        parent_alice = _make_nonwit_tx([(b"\x77" * 32, 0, b"", 0xFFFF_FFFE)], [(20_000, alice)])
        parent_bob = _make_nonwit_tx([(b"\x88" * 32, 0, b"", 0xFFFF_FFFE)], [(25_000, bob), (24_000, bob)])
        pa_w = parse_nonwitness_tx(parent_alice)["txid_wire"]
        pb_w = parse_nonwitness_tx(parent_bob)["txid_wire"]
        parents = {pa_w[::-1].hex(): parent_alice, pb_w[::-1].hex(): parent_bob}

        cb = _make_nonwit_tx(
            [(bytes(32), 0xFFFF_FFFF, b"\x03\x76\x00\x00\x01", 0xFFFF_FFFF)],
            [(5_000_000_000, bob), (0, b"\x6a\x24\xaa\x21\xa9\xed" + b"\x33" * 32)],
        )
        tx_k1 = _make_nonwit_tx([(pb_w, 0, b"", 0xFFFF_FFFE)], [(0, make_tl_clearing_spk(alice, bob, 1, 10, 12, 1)), (24_000, bob)])
        tx_k2 = _make_nonwit_tx([(pb_w, 1, b"", 0xFFFF_FFFE)], [(0, make_tl_clearing_spk(carol, bob, 1, 12, 13, 1)), (23_000, bob)])
        tx_red = _make_nonwit_tx([(pa_w, 0, b"", 0xFFFF_FFFE)], [(19_000, alice), (0, make_tl_redeem_spk(rid, 595_000))])

        rust_txs, meta = parse_general_block_txs([cb, tx_k1, tx_k2, tx_red], parents, allow_clearing=True)
        self.assertEqual([t["op"] for t in rust_txs], ["non_tl", "clearing_settle", "clearing_settle", "redeem"])
        self.assertEqual([m["op_code"] for m in meta], [5, 5, 2])
        self.assertEqual(rust_txs[1]["long_holder"], alice.hex())
        self.assertEqual(rust_txs[1]["short_holder"], bob.hex())
        self.assertEqual((rust_txs[1]["open_price"], rust_txs[1]["close_price"], rust_txs[1]["qty_contracts"]), (10, 12, 1))
        self.assertEqual(len(compute_block_tx_batch_digest(rust_txs)), 32)

        # V2 parser (allow_clearing=False) MUST still reject `tlK2`!
        with self.assertRaisesRegex(ValueError, "unknown TradeLayer V2 opcode"):
            parse_general_block_txs([cb, tx_k1], parents, allow_clearing=False)

        # Spoofed `vin[0]` parent (Alice's UTXO instead of short_holder Bob) MUST fail!
        spoof_k1 = _make_nonwit_tx([(pa_w, 0, b"", 0xFFFF_FFFE)], [(0, make_tl_clearing_spk(alice, bob, 1, 10, 12, 1))])
        with self.assertRaisesRegex(ValueError, "authenticate short_holder"):
            parse_general_block_txs([cb, spoof_k1], parents, allow_clearing=True)

    def test_testnet4_verifier_config_and_real_genesis_pow_compatibility(self):
        cfg = build_testnet4_verifier_config(
            verifier_bin_sha256="11" * 32,
            general_proof_bin_sha256="22" * 32,
            allow_public_broadcast=False,
        )
        self.assertEqual(cfg["target_network"], "testnet4")
        self.assertEqual(cfg["testnet4_genesis_hash"], TESTNET4_GENESIS_HEX)
        self.assertEqual(cfg["testnet4_pow_limit_bits"], "1d00ffff")
        self.assertFalse(cfg["allow_public_broadcast"])
        self.assertFalse(cfg["production_qualified"])
        self.assertEqual(cfg["segwit_standard_relay"]["op_return_marker_sats"], 0)
        self.assertEqual(cfg["segwit_standard_relay"]["unsigned_withdrawal_bytes"], 209)
        self.assertEqual(set(cfg["verifier"]["pinned_vks"]), {"espresso", *V3_PROOF_ORDER})

        with self.assertRaisesRegex(ValueError, "public broadcast is forbidden"):
            build_testnet4_verifier_config(
                verifier_bin_sha256="11" * 32,
                general_proof_bin_sha256="22" * 32,
                allow_public_broadcast=True,
            )

        # Real Bitcoin Core Testnet4 genesis header passes canonical compact PoW <= Testnet4 limit <= Signet circuit limit!
        pow_chk = verify_testnet4_header_pow_compatible(bytes.fromhex(TESTNET4_GENESIS_HEADER_HEX))
        self.assertEqual(pow_chk["block_hash"], TESTNET4_GENESIS_HEX)
        self.assertEqual(pow_chk["nbits_hex"], "1d00ffff")
        self.assertTrue(pow_chk["pow_valid"])
        self.assertTrue(pow_chk["target_within_testnet4_limit"])
        self.assertTrue(pow_chk["target_within_signet_circuit_limit"])

    def test_v3_live_clearing_fixtures_mempool_relay_and_cross_proof_linkage(self):
        if not V3_REPORT.is_file() or not V3_BUNDLE.is_file():
            self.skipTest("live testnet clearing V3 fixtures not yet generated")
        r = json.loads(V3_REPORT.read_bytes())
        b = json.loads(V3_BUNDLE.read_bytes())

        self.assertEqual(r["status"], "PASS")
        self.assertEqual(r["mode"], "testnet_clearing_v3")
        self.assertEqual(r["network"], "signet")
        self.assertEqual(r["signet_challenge"], "51")
        self.assertEqual(r["genesis_hash"], SIGNET_GENESIS_HEX)
        self.assertFalse(r["networkactive"])
        self.assertEqual(r["connections"], 0)
        self.assertEqual(r["acceptnonstdtxn"], 0)
        self.assertTrue(all(v is False for v in r["qualification"].values()))
        self.assertFalse(r["testnet4_verifier_config"]["allow_public_broadcast"])
        self.assertEqual(r["testnet4_genesis_header_pow_check"]["block_hash"], TESTNET4_GENESIS_HEX)
        self.assertTrue(r["testnet4_genesis_header_pow_check"]["pow_valid"])
        self.assertEqual(r["worker_processes"], 3)
        self.assertEqual(set(r["signers"]), {"guardian0", "guardian1", "pqsb"})
        self.assertGreaterEqual(len(r["negative_controls"]), 40)
        for name, control in r["negative_controls"].items():
            self.assertEqual(control["signatures"], 0, name)
            self.assertEqual(control["journals_before_sha256"], control["journals_after_sha256"], name)

        # Verify real EconomicState clearing engine + multi-depositor PnL sweep parity!
        gen = r["general"]
        clr = r["clearing"]
        sess = clr["session"]
        self.assertEqual(len(gen["depositors"]), 3)
        self.assertEqual(gen["issued"]["supplyAtoms"], "990000")
        self.assertEqual(sess["openPositionsAfterClose"], 0)
        self.assertEqual(sess["lockedMarginAfterClose"], 0)
        self.assertEqual(sess["unfundedLossAtoms"], 0)
        self.assertTrue(sess["conservationVerified"])
        self.assertEqual(sess["protocolFeeAtoms"], 20_000)
        self.assertEqual(clr["winner_initial_deposit_sats"], 400_000)
        self.assertEqual(clr["winner_realized_net_pnl_sats"], 195_000)
        self.assertEqual(clr["winner_swept_sats"], 595_000)
        self.assertEqual(gen["applied"]["supplyAtoms"], "395000")
        self.assertEqual(gen["applied"]["feeSinkAtoms"], "20000")
        self.assertEqual(sum(int(x["atoms"]) for x in gen["applied"]["balances"]) + 20_000, 395_000)

        # Verify 209-byte standard-relay mempool acceptance & mining (NO generateblock bypass!)
        self.assertTrue(r["settlement"]["mempool_accepted"])
        self.assertEqual(r["settlement"]["mining_method"], "mempool_generatetoaddress")
        self.assertEqual(r["settlement"]["outputs_verified_sats"], [595_000, 0, 402_500])
        self.assertGreaterEqual(r["settlement"]["residual_vault_backing_sats"], 395_000)
        self.assertEqual(r["freshness_delta"], 2)

        raw = bytes.fromhex(r["unsigned_tx"])
        self.assertEqual(len(raw), 209)
        tx = bitcoin.parse_tx(raw)
        self.assertEqual(tx.serialize(False), raw)
        self.assertEqual(strip_segwit(raw), raw)
        self.assertEqual(tx.txid(), r["settlement"]["txid"])
        self.assertLess(tx.locktime, r["live_tip_timestamp"])

        # Independently verify native Ed25519 quorum signatures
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

        # Independently verify all 5 V3 proof envelopes, pins, cross-proof linkage & public reconstruction!
        pubs = {k: bytes.fromhex(b["public_hex"][k]) for k in V3_PROOF_ORDER}
        for k in V3_PROOF_ORDER:
            spec = V3_PROOF_SPECS[k]
            meta = r["v3_proofs"][k]
            env_path = FIXTURES / f"testnet_clearing_v3_{k}.shzw01"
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
                self.assertEqual(signer["v3_record_sha256"][k], meta["record_sha256"])
                self.assertEqual(signer["v3_receipts"][k]["envelope_sha256"], meta["envelope_sha256"])
                self.assertEqual(signer["v3_receipts"][k]["vk_sha256"], spec["vk_pin"])
                self.assertEqual(signer["v3_receipts"][k]["relation_id"], spec["relation_id"])
                self.assertFalse(signer["v3_receipts"][k]["honesty"]["custody_authorized"])

        self.assertEqual(pubs["oracle_top"][128:160], pubs["oracle_bot"][0:32])
        self.assertEqual(pubs["oracle_top"][32:64], pubs["clearing_settlement"][364:396])
        self.assertEqual(pubs["oracle_top"][64:96], pubs["clearing_settlement"][404:436])
        self.assertEqual(pubs["oracle_top"][96:128], pubs["clearing_settlement"][436:468])
        self.assertEqual(pubs["chain_freshness"][176:240], pubs["clearing_inclusion"][0:64])
        self.assertEqual(pubs["chain_freshness"][40:80], pubs["clearing_settlement"][188:228])
        self.assertEqual(pubs["chain_freshness"][80:120], pubs["clearing_settlement"][260:300])
        self.assertEqual(pubs["chain_freshness"][164:172], pubs["clearing_settlement"][396:404])
        self.assertEqual(pubs["chain_freshness"][172:176], pubs["clearing_settlement"][673:677])
        self.assertEqual(pubs["clearing_inclusion"][64:220], pubs["clearing_settlement"][0:156])
        self.assertEqual(pubs["clearing_inclusion"][220:252], pubs["clearing_settlement"][332:364])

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
            build_clearing_settlement_public(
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
            pubs["clearing_settlement"],
        )
        self.assertEqual(
            build_block_inclusion_public(
                deposit_merkle_root_wire=pubs["chain_freshness"][176:208],
                checkpoint_merkle_root_wire=pubs["chain_freshness"][208:240],
                prevouts=r["prevouts"],
                block_tx_batch_digest=compute_block_tx_batch_digest(gen["block_txs"]),
            ),
            pubs["clearing_inclusion"],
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

    def test_v3_wallet_disabled_and_offline_verification_receipts(self):
        if not V3_REPORT.is_file() or not V3_CHAIN_VER.is_file() or not V3_PROOF_VER.is_file():
            self.skipTest("live testnet clearing V3 verification receipts not yet generated")
        r = json.loads(V3_REPORT.read_bytes())
        cv = json.loads(V3_CHAIN_VER.read_bytes())
        pv = json.loads(V3_PROOF_VER.read_bytes())

        self.assertEqual(cv["status"], "PASS")
        self.assertEqual(cv["mode"], "testnet_clearing_v3")
        self.assertTrue(cv["mempool_standard_relay"])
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
        self.assertEqual(cv["paid_sats"], 595_000)
        self.assertEqual(cv["marker_sats"], 0)
        self.assertEqual(cv["fee_sink_atoms"], 20_000)
        self.assertEqual(cv["remaining_supply_atoms"], 395_000)
        self.assertEqual(cv["residual_vault_sats"], 402_500)
        self.assertEqual(cv["unsigned_sha256"], _sha256(bytes.fromhex(r["unsigned_tx"])).hex())

        self.assertEqual(pv["status"], "PASS")
        self.assertEqual(pv["mode"], "testnet_clearing_v3")
        self.assertTrue(pv["cross_proof_public_linkage_verified"])
        self.assertFalse(pv["production_qualified"])
        self.assertEqual(pv["negative_control_count"], 24)
        for k in V3_PROOF_ORDER:
            vc = pv["verified_circuits"][k]
            self.assertEqual(vc["relation_id"], V3_PROOF_SPECS[k]["relation_id"])
            self.assertEqual(vc["vk_sha256"], V3_PROOF_SPECS[k]["vk_pin"])
            self.assertEqual(vc["record_sha256"], r["v3_proofs"][k]["record_sha256"])
            self.assertEqual(vc["envelope_sha256"], r["v3_proofs"][k]["envelope_sha256"])


if __name__ == "__main__":
    unittest.main()
