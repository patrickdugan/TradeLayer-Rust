"""Unit tests for hardened Espresso `--encrypt` (`vault: 2`), PR #16 `vault: 1` compat,
external atomic OTS spend ledger, HD PQSB vault queue, and direct-to-miner relay."""

from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

BRIDGE_DIR = Path(__file__).resolve().parent
if str(BRIDGE_DIR) not in sys.path:
    sys.path.insert(0, str(BRIDGE_DIR))

from hardened_vault import (  # noqa: E402
    Locked,
    N_MIN_V2,
    OtsSpendLedger,
    OtsViolationError,
    PlaintextRefused,
    VaultError,
    aead_open,
    aead_seal,
    header_aad_v1,
    read_sealed_vault_file,
    sanitized_subprocess_env,
    seal_v2,
    unseal_envelope,
    write_sealed_vault_file,
)
from pqsb_bridge import (  # noqa: E402
    DirectMinerRelay,
    DirectMinerRelayError,
    HdPqsbVaultQueue,
    HdSegWitPqsbVaultQueue,
    PROFILE_LEGACY_BARE_V1,
    PROFILE_SEGWIT_P2WSH_TAGS_V1,
    encode_channel_rollover_payload,
    encode_positional_commit_payload,
    encode_positional_withdrawal_payload,
    enforce_unwind_profile,
)


PQSB_APP_ENV = os.environ.get("PQSB_IMPLEMENTATION_APP", "")
PQSB_APP_DIR = Path(PQSB_APP_ENV) if PQSB_APP_ENV else None


class HardenedVaultTests(unittest.TestCase):
    def test_rfc8439_section_2_8_2_vector(self) -> None:
        key = bytes.fromhex(
            "808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f"
        )
        nonce = bytes.fromhex("070000004041424344454647")
        aad = bytes.fromhex("50515253c0c1c2c3c4c5c6c7")
        pt = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it."
        expected_ct = bytes.fromhex(
            "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d6"
            "3dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b36"
            "92ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc"
            "3ff4def08e4b7a9de576d26586cec64b6116"
        )
        expected_tag = bytes.fromhex("1ae10b594f09e26a7e902ecbd0600691")
        ct, tag = aead_seal(key, nonce, aad, pt)
        self.assertEqual(ct, expected_ct)
        self.assertEqual(tag, expected_tag)
        opened = bytes(aead_open(key, nonce, aad, ct, tag))
        self.assertEqual(opened, pt)

    def test_v2_roundtrip_aad_binding_and_plaintext_refusal(self) -> None:
        passphrase = "correct-horse-battery-staple-pqsb"
        vid = "pqsb1_" + "aa" * 32
        payload = {"lock": "legacy-four", "network": "regtest", "vault_id": vid, "secret": 12345}

        env = seal_v2(payload, passphrase, vault_id=vid, network="regtest", derivation_index=3, n=N_MIN_V2)
        self.assertEqual(env["vault"], 2)
        self.assertEqual(env["binding"]["vault_id"], vid)

        opened = unseal_envelope(env, passphrase, expected_vault_id=vid, expected_network="regtest")
        self.assertEqual(opened, payload)

        # Wrong passphrase -> Locked
        with self.assertRaises(Locked):
            unseal_envelope(env, "wrong-passphrase-value-here")

        # Tampering with AAD binding (network swap) -> Locked / VaultError
        tampered = json.loads(json.dumps(env))
        tampered["binding"]["network"] = "main"
        with self.assertRaises(Locked):
            unseal_envelope(tampered, passphrase)

        # Expected vault_id mismatch -> VaultError before decrypt
        with self.assertRaises(VaultError):
            unseal_envelope(env, passphrase, expected_vault_id="pqsb1_" + "bb" * 32)

        # Plaintext refused by default
        with self.assertRaises(PlaintextRefused):
            unseal_envelope(payload, passphrase)

        # Short passphrase refused on write
        with self.assertRaises(VaultError):
            seal_v2(payload, "short", vault_id=vid, network="regtest", n=N_MIN_V2)

        # Sub-floor scrypt N refused on v2 write
        with self.assertRaises(VaultError):
            seal_v2(payload, passphrase, vault_id=vid, network="regtest", n=1 << 14)

    def test_pr16_v1_backward_compat(self) -> None:
        import hashlib

        passphrase = "pr16-compat-passphrase"
        salt = bytes.fromhex("00112233445566778899aabbccddeeff")
        nonce = bytes.fromhex("0102030405060708090a0b0c")
        kdf = {"name": "scrypt", "n": 1 << 14, "r": 8, "p": 1, "salt": salt.hex()}
        aead = {"name": "chacha20poly1305", "nonce": nonce.hex()}
        key = hashlib.scrypt(passphrase.encode(), salt=salt, n=1 << 14, r=8, p=1, dklen=32, maxmem=64 << 20)
        doc = {"lock": "legacy-four", "network": "regtest", "k": 1}
        ct, tag = aead_seal(key, nonce, header_aad_v1(kdf, aead), json.dumps(doc).encode())
        v1_env = {"vault": 1, "kdf": kdf, "aead": aead, "ct": ct.hex(), "tag": tag.hex()}
        self.assertEqual(unseal_envelope(v1_env, passphrase, expected_network="regtest"), doc)

    def test_ots_ledger_survives_backup_restore_and_blocks_rbf(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ledger = OtsSpendLedger(Path(td) / "ots.json")
            vid = "pqsb1_" + "11" * 32
            outpoint = "aa" * 32 + ":0"
            ledger.reserve_before_solve(vault_id=vid, outpoint=outpoint, purpose="commit", destination_digest="00" * 32)
            # Second reservation on same vault_id (even with different outpoint / restored backup) fails
            with self.assertRaises(OtsViolationError):
                ledger.reserve_before_solve(
                    vault_id=vid, outpoint="bb" * 32 + ":0", purpose="withdraw", destination_digest="11" * 32
                )
            ledger.mark_signed(vault_id=vid, outpoint=outpoint, txid="cc" * 32, raw_tx_sha256="dd" * 32)
            # Relay accepts exact signed txid
            ledger.record_relay_submission(
                vault_id=vid, outpoint=outpoint, txid="cc" * 32, relay_channel="slipstream", raw_tx_sha256="dd" * 32
            )
            # Relay rejects conflicting RBF txid for same vault
            with self.assertRaises(OtsViolationError):
                ledger.record_relay_submission(
                    vault_id=vid, outpoint=outpoint, txid="ee" * 32, relay_channel="slipstream", raw_tx_sha256="ff" * 32
                )

    def test_subprocess_env_strips_passphrase(self) -> None:
        env = sanitized_subprocess_env({"PATH": "/bin", "QSB2_PASSPHRASE": "secret", "TL_PQSB_PASSPHRASE": "s2"})
        self.assertNotIn("QSB2_PASSPHRASE", env)
        self.assertNotIn("TL_PQSB_PASSPHRASE", env)
        self.assertEqual(env["PATH"], "/bin")

    def test_wire_encoders_minimal_positional(self) -> None:
        self.assertEqual(encode_positional_commit_payload(1, 500_000_000).decode(), "tl41,89oqgw,,0,,0")
        self.assertEqual(
            encode_positional_withdrawal_payload(withdraw_all=True, property_id=1, amount_atoms=0, column="A").decode(),
            "tll1,1,0,0",
        )
        self.assertEqual(
            encode_channel_rollover_payload(rollover_seq=1, deltas=[(1, -100, 100, 0)]).decode(),
            "tl~11,1,1:-2s",
        )
        self.assertEqual(
            encode_channel_rollover_payload(
                rollover_seq=2, deltas=[(1, -100, 95, 5)], pq_attestation_hook="mldsa44:" + "ab" * 32
            ).decode(),
            "tl~11,2,1:-2s:2n:5,mldsa44:" + "ab" * 32,
        )

    @unittest.skipUnless(PQSB_APP_DIR is not None and PQSB_APP_DIR.is_dir(), "set PQSB_IMPLEMENTATION_APP to run upstream Espresso PQSB tests")
    def test_hd_pqsb_queue_deterministic_and_relay_guards(self) -> None:
        passphrase = "unit-test-pqsb-passphrase-1234"
        seed = bytes.fromhex("42" * 32)
        with tempfile.TemporaryDirectory() as td:
            d1 = Path(td) / "q1"
            d2 = Path(td) / "q2"
            q1 = HdPqsbVaultQueue(
                vault_dir=d1, network="regtest", level=124, D=(58, 58, 58, 58), pqsb_app_dir=PQSB_APP_DIR, scrypt_n=N_MIN_V2
            )
            q2 = HdPqsbVaultQueue(
                vault_dir=d2, network="regtest", level=124, D=(58, 58, 58, 58), pqsb_app_dir=PQSB_APP_DIR, scrypt_n=N_MIN_V2
            )
            q1.initialize_seed(passphrase, seed_bytes=seed)
            q2.initialize_seed(passphrase, seed_bytes=seed)

            v0_a = q1.derive_vault(0, passphrase)
            v0_b = q2.derive_vault(0, passphrase)
            self.assertEqual(v0_a.vault_id, v0_b.vault_id)
            self.assertEqual(v0_a.script_pubkey, v0_b.script_pubkey)
            self.assertEqual(len(v0_a.script_pubkey), 9987)
            self.assertEqual(v0_a.op_count, 199)

            # Confirm file on disk is sealed vault: 2 (no plaintext secrets)
            raw_on_disk = json.loads(v0_a.vault_file.read_text(encoding="utf-8"))
            self.assertEqual(raw_on_disk["vault"], 2)
            self.assertNotIn("key", raw_on_disk)
            self.assertNotIn("scalars", raw_on_disk)

            # Pre-derive queue ensures V_1 is ready ahead of spend
            ready = q1.ensure_pre_derived_reserve(passphrase, min_ready=2)
            self.assertEqual(len(ready), 2)
            self.assertNotEqual(ready[0].vault_id, ready[1].vault_id)

            # DirectMinerRelay refuses public mempool for bare PQSB-Legacy tx
            relay = DirectMinerRelay(relay_ledger_path=Path(td) / "relay.json", transport="dry_run", private_relay_rollovers=True)
            with self.assertRaises(DirectMinerRelayError):
                relay.submit_pqsb_tx(
                    vault_id=v0_a.vault_id,
                    outpoint="aa" * 32 + ":0",
                    txid="bb" * 32,
                    raw_hex="020000000001",
                    allow_public_mempool=True,
                )

            # Private rollover toggle routes C_i -> C_{i+1} over private relay
            rec_priv = relay.submit_channel_rollover(txid="11" * 32, raw_hex="02000000")
            self.assertTrue(rec_priv["private_relay"])
            self.assertEqual(rec_priv["route"], "direct:dry_run")
            rec_pub = relay.submit_channel_rollover(txid="22" * 32, raw_hex="02000000", force_private=False)
            self.assertFalse(rec_pub["private_relay"])
            self.assertEqual(rec_pub["route"], "public_mempool")

            # Backup restore OTS refusal: even if v0_a.vault_file is copied back after reserve,
            # OtsSpendLedger refuses a second solve!
            backup = Path(td) / "v0_backup.vault.json"
            shutil.copy2(v0_a.vault_file, backup)
            q1.ots_ledger.reserve_before_solve(
                vault_id=v0_a.vault_id, outpoint="aa" * 32 + ":0", purpose="commit", destination_digest="00" * 32
            )
            shutil.copy2(backup, v0_a.vault_file)
            with self.assertRaises(OtsViolationError):
                q1.sign_single_use_spend(
                    vault_record=v0_a,
                    funding_txid="aa" * 32,
                    funding_vout=0,
                    outputs=[(1000, b"\x00\x20" + b"\x11" * 32)],
                    passphrase=passphrase,
                    purpose="second_spend_from_backup",
                )

    def test_timelocked_unwind_profile_guardrail(self) -> None:
        # Standard SegWit PQSB allowed on timelocked unwinds; bare Legacy refused fail-closed.
        enforce_unwind_profile(PROFILE_SEGWIT_P2WSH_TAGS_V1, timelocked_unwind=True)
        enforce_unwind_profile(PROFILE_LEGACY_BARE_V1, timelocked_unwind=False)
        with self.assertRaises(DirectMinerRelayError) as ctx:
            enforce_unwind_profile(PROFILE_LEGACY_BARE_V1, timelocked_unwind=True)
        self.assertIn("TimelockedLegRequiresStandardProfile", str(ctx.exception))

    @unittest.skipUnless(PQSB_APP_DIR is not None and PQSB_APP_DIR.is_dir(), "set PQSB_IMPLEMENTATION_APP to run upstream Espresso PQSB tests")
    def test_hd_segwit_p2wsh_tags_queue_public_mempool_and_ots_guard(self) -> None:
        passphrase = "unit-test-segwit-pqsb-passphrase-5678"
        seed = bytes.fromhex("77" * 32)
        with tempfile.TemporaryDirectory() as td:
            q1 = HdSegWitPqsbVaultQueue(
                vault_dir=Path(td) / "s1",
                network="regtest",
                level=80,
                test_limits=True,
                pqsb_app_dir=PQSB_APP_DIR,
                scrypt_n=N_MIN_V2,
            )
            q2 = HdSegWitPqsbVaultQueue(
                vault_dir=Path(td) / "s2",
                network="regtest",
                level=80,
                test_limits=True,
                pqsb_app_dir=PQSB_APP_DIR,
                scrypt_n=N_MIN_V2,
            )
            q1.initialize_seed(passphrase, seed_bytes=seed)
            q2.initialize_seed(passphrase, seed_bytes=seed)

            w0_a = q1.derive_vault(0, passphrase)
            w0_b = q2.derive_vault(0, passphrase)
            self.assertEqual(w0_a.vault_id, w0_b.vault_id)
            self.assertTrue(w0_a.vault_id.startswith("pqsbw1_"))
            self.assertEqual(w0_a.witness_script, w0_b.witness_script)
            self.assertEqual(len(w0_a.witness_script), 2686)
            self.assertEqual(w0_a.op_count, 201)
            self.assertEqual(len(w0_a.script_pubkey), 34)
            self.assertTrue(w0_a.bech32_address.startswith("bcrt1q"))

            # Sealed vault: 2 on disk (zero plaintext secrets)
            raw_disk = json.loads(w0_a.vault_file.read_text(encoding="utf-8"))
            self.assertEqual(raw_disk["vault"], 2)
            self.assertNotIn("key", raw_disk)
            self.assertNotIn("scalars", raw_disk)

            # Sign a real SegWit PQSB spend (test_limits=True solves quickly in Python)
            w1 = q1.derive_vault(1, passphrase)
            spend = q1.sign_single_use_spend(
                vault_record=w0_a,
                funding_txid="11" * 32,
                funding_vout=0,
                funding_sats=500_000,
                outputs=[(497_000, w1.script_pubkey)],
                passphrase=passphrase,
                purpose="segwit_unit_test_spend",
            )
            self.assertTrue(spend["relay_rules_ok"])
            self.assertEqual(spend["profile"], PROFILE_SEGWIT_P2WSH_TAGS_V1)
            self.assertEqual(spend["witness_script_len"], 2686)
            self.assertEqual(spend["op_count"], 201)

            # Second spend / RBF on same SegWit PQSB vault refused by OtsSpendLedger
            with self.assertRaises(OtsViolationError):
                q1.sign_single_use_spend(
                    vault_record=w0_a,
                    funding_txid="11" * 32,
                    funding_vout=0,
                    funding_sats=500_000,
                    outputs=[(496_000, w1.script_pubkey)],
                    passphrase=passphrase,
                    purpose="segwit_second_spend_rbf",
                )

            # Relay permits standard public mempool for pqsbw1_ and rejects pqsb1_ in submit_segwit_pqsb_tx
            broadcasts = []
            relay = DirectMinerRelay(
                relay_ledger_path=Path(td) / "relay.json",
                transport="dry_run",
                public_broadcast_fn=lambda hx: (broadcasts.append(hx), spend["txid"])[1],
            )
            rec = relay.submit_segwit_pqsb_tx(
                vault_id=w0_a.vault_id,
                outpoint=spend["outpoint"],
                txid=spend["txid"],
                raw_hex=spend["raw_hex"],
                use_public_mempool=True,
            )
            self.assertTrue(rec["public_mempool"])
            self.assertEqual(rec["route"], "public_mempool")
            self.assertEqual(len(broadcasts), 1)
            with self.assertRaises(DirectMinerRelayError):
                relay.submit_segwit_pqsb_tx(
                    vault_id="pqsb1_" + "aa" * 32,
                    outpoint="22" * 32 + ":0",
                    txid="33" * 32,
                    raw_hex="02000000",
                    use_public_mempool=True,
                )


if __name__ == "__main__":
    unittest.main()
