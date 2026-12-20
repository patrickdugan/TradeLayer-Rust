"""Independent receipt checks. No signer, transaction library, node or private keys."""

import hashlib
import json
from pathlib import Path
import struct
import unittest

from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import ec, ed25519, utils


FIXTURES = Path(__file__).resolve().parents[2] / "fixtures"
ROLES = {"guardian0", "guardian1", "pqsb"}
H = bytes.fromhex


def sha(data):
    return hashlib.sha256(data).digest()


def double_sha(data):
    return sha(sha(data))


def field(data):
    return struct.pack(">I", len(data)) + data


def point(coin):
    return H(coin["txid"])[::-1] + struct.pack("<I", coin["vout"])


def output(amount, script):
    if len(script) >= 253:
        raise ValueError("unexpected fixture script size")
    return struct.pack("<QB", amount, len(script)) + script


def receipt_root(domain, rows):
    return sha(domain + struct.pack(">I", len(rows)) + b"".join(sorted(rows)))


class PublicReceiptTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.regtest = json.loads((FIXTURES / "espresso_whir_oracle_custody_report.json").read_bytes())
        cls.signet = json.loads((FIXTURES / "private_signet_whir_redemption.json").read_bytes())

    def test_wire_transaction_and_bip143(self):
        for r in (self.regtest, self.signet):
            s = r["statement"]
            raw = H(r["unsigned_tx"])
            lock = raw[-4:]
            self.assertTrue(500_000_000 <= int.from_bytes(lock, "little") < 1_036_870_912)
            first, guard = r["prevouts"]
            seq0, seq1 = struct.pack("<I", 0x80000001), struct.pack("<I", 7)
            inputs = point(first) + b"\0" + seq0 + point(guard) + b"\0" + seq1
            outputs = [(o["amount_sats"], H(o["script_pubkey_hex"])) for o in s["payouts"]]
            self.assertTrue(s["residual_vault_id"].startswith("pqsbw1_"))
            outputs.append((s["residual_sats"], b"\x00\x20" + H(s["residual_vault_id"][7:])))
            encoded = b"".join(output(*o) for o in outputs)
            version = struct.pack("<I", 2)
            self.assertEqual(raw, version + b"\x02" + inputs + bytes([len(outputs)]) + encoded + lock)
            self.assertEqual(double_sha(raw)[::-1].hex(), r["settlement"]["txid"])
            self.assertEqual([n for n, _ in outputs], r["settlement"]["outputs_verified_sats"])
            self.assertEqual(sum(n for n, _ in outputs) + s["fee_sats"], first["sats"] + guard["sats"])
            self.assertTrue(r["settlement"]["mined_exact_bytes"])
            self.assertEqual(len(set(r["guardians"])), 2)
            script = b"\x57\xb2\x75\x52" + b"".join(b"\x21" + H(k) for k in r["guardians"]) + b"\x52\xae"
            self.assertEqual(H(guard["script"]), b"\0\x20" + sha(script))
            message = double_sha(
                version + double_sha(point(first) + point(guard)) + double_sha(seq0 + seq1)
                + point(guard) + bytes([len(script)]) + script + struct.pack("<Q", guard["sats"])
                + seq1 + double_sha(encoded) + lock + struct.pack("<I", 1))
            self.assertEqual(len(r["guardian_signatures"]), 2)
            for key, signature in zip(r["guardians"], r["guardian_signatures"]):
                self.assertEqual(H(signature)[-1], 1)
                pub = ec.EllipticCurvePublicKey.from_encoded_point(ec.SECP256K1(), H(key))
                pub.verify(H(signature)[:-1], message, ec.ECDSA(utils.Prehashed(hashes.SHA256())))
            for signer in r["signers"].values():
                self.assertEqual(signer["bip143_all"], message.hex())
                self.assertEqual(signer["unsigned_sha256"], sha(raw).hex())

    def test_oracle_and_journal_lifecycle(self):
        for r in (self.regtest, self.signet):
            self.assertEqual(r["status"], "PASS")
            self.assertFalse(any(r["qualification"].values()))
            self.assertFalse(r["networkactive"])
            self.assertEqual(r["connections"], 0)
            self.assertEqual(r["worker_processes"], 3)
            self.assertEqual(set(r["signers"]), ROLES)
            self.assertEqual(len({i["policy_sha256"] for i in r["signers"].values()}), 3)
            self.assertEqual(len(set(r["oracle_keys"])), 3)
            self.assertGreaterEqual(len({v["index"] for v in r["attestations"]}), 2)
            msg = (b"TL-ORACLE-RELEASE-V2|" + H(r["genesis_hash"]) + H(r["checkpoint_digest"])
                   + H(r["statement_digest"]))
            for vote in r["attestations"]:
                pub = ed25519.Ed25519PublicKey.from_public_bytes(H(r["oracle_keys"][vote["index"]]))
                pub.verify(H(vote["signature"]), msg)
            initial, signed = r["initial_journals"], r["signed_journals"]
            confirmed = r["settlement"]["confirmed_journals"]
            self.assertEqual(set(initial), {role + "/espresso.sqlite" for role in ROLES}
                             | {"pqsb/ots.json", "relay.json"})
            self.assertEqual(set(initial), set(signed))
            self.assertEqual(set(initial), set(confirmed))
            self.assertTrue(r["replay_refused_unchanged"])
            before = sha(json.dumps(initial, sort_keys=True).encode()).hex()
            self.assertGreaterEqual(len(r["negative_controls"]), 37)
            for case in r["negative_controls"].values():
                self.assertEqual(set(case["refusals"]), ROLES)
                self.assertEqual(case["signatures"], 0)
                self.assertEqual(case["journals_before_sha256"], before)
                self.assertEqual(case["journals_after_sha256"], before)
            self.assertEqual(r["negative_controls"]["independent_policy_revision"]["refusals"],
                             {"guardian0": "aborted", "guardian1": "policy registration mismatch",
                              "pqsb": "aborted"})
            if r is self.signet:
                fingerprint = sha(b"TL-ESPRESSO-REDEEM-V1|" + H(r["whir_record_sha256"])
                                  + H(r["redemption_proof"]["record_sha256"]) + H(r["unsigned_tx"])).hex()
            else:
                fingerprint = sha(b"TL-ESPRESSO-RESERVE-V2|" + H(r["whir_record_sha256"]) + H(r["unsigned_tx"])).hex()
            for role, signer in r["signers"].items():
                self.assertEqual(role, signer["role"])
                self.assertEqual(signer["releases"], 1)
                self.assertEqual(signer["fingerprint"], fingerprint)
                self.assertEqual(signer["receipt"]["statement_sha256"], r["whir_record_sha256"])
                self.assertEqual(r["journal_events"][role], [
                    ["register", None, signer["policy_sha256"]], ["reserve", fingerprint, "sticky"],
                    ["confirm", fingerprint, r["settlement"]["signed_sha256"]]])
            for name in initial:
                self.assertEqual(initial[name] == signed[name], name == "relay.json")
                self.assertEqual(signed[name] == confirmed[name], name == "pqsb/ots.json")

    def test_signet_redemption_public_inputs_and_three_receipts(self):
        r = self.signet
        proof = r["redemption_proof"]
        transition = r["redemption"]
        data = bytearray()
        for coin in r["prevouts"]:
            data += point(coin) + struct.pack("<Q", coin["sats"]) + H(coin["script"])
        data += H(transition["destination"]) + H(transition["issued"]["receiptId"])
        for state in (transition["issued"], transition["redeemed"]):
            data += struct.pack("<Q32sQQ", state["blockHeight"], H(state["blockHash"]),
                                int(state["availableAtoms"]), int(state["supplyAtoms"]))
            data += H(state["balancesRoot"]) + H(state["depositReceiptsRoot"]) + H(state["stateRoot"])
        data += H(r["statement"]["attestation_root"]) + struct.pack("<Q", r["statement"]["expiry_height"])
        data += H(r["checkpoint_digest"]) + H(r["statement_digest"]) + H(r["unsigned_tx"])
        self.assertEqual(len(data), 828)
        self.assertEqual(sha(data).hex(), proof["record_sha256"])
        self.assertEqual(proof["constraints"], 1_391_429)
        self.assertEqual(proof["relation_id"], "tl/private-signet-redemption/v1")
        self.assertEqual(proof["vk_sha256"], "ad104507dad9964c124429a01dd11a43109dca52aa9a5abea0b5a1a84b11e23e")
        self.assertTrue(proof["strict_interactive_passed"])
        self.assertEqual(proof["parser_controls_rejected"], 16)
        envelope = (FIXTURES / "private_signet_redemption.shzw01").read_bytes()
        self.assertEqual(sha(envelope).hex(), proof["envelope_sha256"])
        self.assertEqual(len(envelope), proof["envelope_bytes"])
        for signer in r["signers"].values():
            receipt = signer["redemption_receipt"]
            self.assertEqual(receipt["status"], "accepted")
            self.assertEqual(receipt["profile_id"], "r1_f6_4_p16")
            self.assertEqual(receipt["statement_sha256"], sha(data).hex())
            self.assertTrue(signer["redemption_soundness_gate"]["gate_passed"])
            self.assertNotEqual(signer["receipt"]["vk_sha256"], receipt["vk_sha256"])
            for key in ("relation_id", "vk_sha256", "envelope_sha256", "envelope_bytes"):
                self.assertEqual(receipt[key], proof[key])
            self.assertTrue(receipt["honesty"]["offchain_whir_proof_verified"])
            self.assertFalse(receipt["honesty"]["custody_authorized"])
        for name, reason in (("missing_redemption_proof", "missing or oversized proof"),
                             ("release_in_place_of_redemption", "redemption public inputs mismatch"),
                             ("different_proved_release", "redemption public inputs mismatch"),
                             ("corrupt_redemption_proof", "WHIR exit 3")):
            self.assertEqual(r["negative_controls"][name]["refusals"], dict.fromkeys(ROLES, reason))
        for name, reason in (("independent_redemption_vk_sha256", "untrusted verification key"),
                             ("independent_redemption_bin_sha256", "untrusted redemption binder")):
            self.assertEqual(r["negative_controls"][name]["refusals"],
                             {"guardian0": "aborted", "guardian1": reason, "pqsb": "aborted"})

    def test_signet_issuance_and_full_redemption(self):
        r = self.signet
        self.assertEqual(r["network"], "signet")
        self.assertEqual(r["signet_challenge"], "51")
        self.assertEqual(r["mining_method"], "generateblock")
        self.assertFalse(r["settlement"]["testmempoolaccept"])
        self.assertEqual(r["policy_rejection"], "scriptpubkey")
        self.assertEqual(set(r["redemption_replayed_by"]), ROLES)
        self.assertGreaterEqual(r["deposit_confirmations_at_issue"], 7)
        evidence = r["redemption"]
        self.assertTrue(evidence["duplicate_issue_refused"] and evidence["duplicate_redemption_refused"])
        issued, redeemed = evidence["issued"], evidence["redeemed"]
        deposit = r["prevouts"][0]
        amount, destination = deposit["sats"], H(evidence["destination"])
        genesis = H(r["genesis_hash"])
        property_id = struct.pack(">I", 164)
        receipt = sha(b"TL-RECEIPT-V1|signet-51|" + genesis + point(deposit)
                      + struct.pack("<Q", amount) + H(deposit["script"]) + property_id + destination)
        self.assertEqual(r["statement"]["payouts"], [
            {"amount_sats": amount, "script_pubkey_hex": destination.hex()},
            {"amount_sats": 1, "script_pubkey_hex": "6a6120" + receipt.hex()}])
        self.assertEqual(issued["blockHeight"] + 1, redeemed["blockHeight"])
        self.assertEqual(redeemed["blockHash"], r["checkpoint_block"])
        self.assertEqual(redeemed["blockHeight"], r["statement"]["checkpoint_height"])
        row = field(destination.hex().encode()) + property_id + amount.to_bytes(16, "big")
        event = sha(b"TL-REDEEM-V1|signet-51|" + receipt + H(issued["stateRoot"]))
        for state, balance, rows, receipts, name in (
                (issued, amount, [row], [receipt], "state_root_prev"),
                (redeemed, 0, [], [receipt, event], "state_root_next")):
            self.assertEqual(state["receiptId"], receipt.hex())
            self.assertEqual(state["propertyId"], 164)
            self.assertEqual(state["supplyAtoms"], str(balance))
            self.assertEqual(state["availableAtoms"], str(balance))
            balances = receipt_root(b"TL-BALANCES-ROOT-V1|", rows)
            deposits = receipt_root(b"TL-DEPOSIT-RECEIPTS-ROOT-V1|", receipts)
            self.assertEqual(state["balancesRoot"], balances.hex())
            self.assertEqual(state["depositReceiptsRoot"], deposits.hex())
            root = sha(b"TL-STATE-ROOT-V1|" + field(b"testnet") + genesis
                       + struct.pack(">Q", state["blockHeight"]) + H(state["blockHash"]) + balances
                       + receipt_root(b"TL-CHANNELS-ROOT-V1|", [])
                       + receipt_root(b"TL-PENDING-WITHDRAWALS-ROOT-V1|", [])
                       + deposits + receipt_root(b"TL-FEE-SINKS-ROOT-V1|", []))
            self.assertEqual(state["stateRoot"], root.hex())
            self.assertEqual(r["statement"][name], root.hex())

    def test_wallet_disabled_reopen_matches_live_receipt(self):
        audit = json.loads((FIXTURES / "private_signet_chain_verification.json").read_bytes())
        self.assertEqual(audit["status"], "PASS")
        self.assertEqual(audit["chain"], "signet")
        self.assertEqual(audit["signet_challenge"], "51")
        self.assertEqual(audit["peers"], 0)
        self.assertEqual(audit["verifychain_level"], 4)
        for key in ("networkactive", "wallet_enabled", "production_qualified"):
            self.assertIs(audit[key], False)
        for key in ("block", "txid", "signed_sha256"):
            self.assertEqual(audit[key], self.signet["settlement"][key])
        self.assertEqual(audit["tip"], self.signet["settlement"]["height"])
        self.assertEqual(audit["unsigned_sha256"], sha(H(self.signet["unsigned_tx"])).hex())
        self.assertEqual(audit["redemption_record_sha256"], self.signet["redemption_proof"]["record_sha256"])
        self.assertEqual(audit["paid_sats"], self.signet["prevouts"][0]["sats"])
        self.assertEqual(audit["receipt_id"], self.signet["redemption"]["redeemed"]["receiptId"])
