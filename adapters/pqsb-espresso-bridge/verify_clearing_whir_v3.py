"""Offline verification of ALL 5 V3 Clearing WHIR proofs + 24 adversarial R1CS negative controls."""

from __future__ import annotations

import hashlib
import json
import os
import subprocess
import tempfile
from pathlib import Path
from typing import Dict, List

from general_proof_record import V3_PROOF_ORDER, V3_PROOF_SPECS

FIXTURES = Path(__file__).resolve().parents[2] / "fixtures"


def sha(data: bytes) -> bytes:
    return hashlib.sha256(data).digest()


def verify_offline_v3(directory: Path) -> Dict[str, object]:
    gen_bin = os.environ["TL_GENERAL_PROOF_BIN"]
    verifier = os.environ["SHZ_WHIR_VERIFIER_BIN"]
    report = json.loads((FIXTURES / "testnet_clearing_v3_report.json").read_bytes())
    bundle = json.loads((FIXTURES / "testnet_clearing_v3_bundle.json").read_bytes())

    assert report["mode"] == "testnet_clearing_v3" and report["status"] == "PASS"
    assert report["settlement"]["mempool_accepted"] is True
    assert not any(report["qualification"].values())

    pubs = {k: bytes.fromhex(bundle["public_hex"][k]) for k in V3_PROOF_ORDER}
    wits = {k: bytes.fromhex(bundle["witness_hex"][k]) for k in V3_PROOF_ORDER}

    # 1. Cross-proof public-input cryptographic linkage across ALL 5 V3 circuits!
    assert pubs["oracle_top"][128:160] == pubs["oracle_bot"][0:32]
    assert pubs["oracle_top"][32:64] == pubs["clearing_settlement"][364:396]
    assert pubs["oracle_top"][64:96] == pubs["clearing_settlement"][404:436]
    assert pubs["oracle_top"][96:128] == pubs["clearing_settlement"][436:468]
    assert pubs["chain_freshness"][176:208] == pubs["clearing_inclusion"][0:32]
    assert pubs["chain_freshness"][208:240] == pubs["clearing_inclusion"][32:64]
    assert pubs["chain_freshness"][40:80] == pubs["clearing_settlement"][188:228]
    assert pubs["chain_freshness"][80:120] == pubs["clearing_settlement"][260:300]
    assert pubs["chain_freshness"][164:172] == pubs["clearing_settlement"][396:404]
    # 209-byte standard-relay unsigned_tx starts at offset 468 -> locktime at 468+205..468+209 = 673..677!
    assert pubs["chain_freshness"][172:176] == pubs["clearing_settlement"][673:677]
    assert pubs["clearing_inclusion"][64:220] == pubs["clearing_settlement"][0:156]
    assert pubs["clearing_inclusion"][220:252] == pubs["clearing_settlement"][332:364]

    # 2. Regenerate all 5 witness-independent VKs from all-zero inputs, check pins, check R1CS,
    #    bind, and verify EVERY `.shzw01` envelope under unmodified stock CPU `shz-whir-verifier`!
    verified_circuits = {}
    for k in V3_PROOF_ORDER:
        spec = V3_PROOF_SPECS[k]
        pub_p = directory / f"{k}.pub"
        wit_p = directory / f"{k}.wit"
        vk_p = directory / f"{k}.vk"
        proof_p = FIXTURES / f"testnet_clearing_v3_{k}.shzw01"
        pub_p.write_bytes(pubs[k])
        wit_p.write_bytes(wits[k])
        assert sha(pubs[k]).hex() == report["v3_proofs"][k]["record_sha256"]
        assert sha(proof_p.read_bytes()).hex() == report["v3_proofs"][k]["envelope_sha256"]

        setup = json.loads(subprocess.check_output([gen_bin, spec["cli"], "setup", str(vk_p)], timeout=900))
        assert setup["vk_sha256"] == sha(vk_p.read_bytes()).hex() == spec["vk_pin"]
        chk = subprocess.run(
            [gen_bin, spec["cli"], "check", str(pub_p), str(wit_p)],
            capture_output=True,
            check=True,
            timeout=180,
        )
        assert json.loads(chk.stdout)["constraints"] == setup["shape"]["constraints"]
        bound = subprocess.check_output(
            [gen_bin, spec["cli"], "bind", str(pub_p), str(proof_p)], timeout=30
        ).decode().strip()
        assert bound == sha(proof_p.read_bytes()).hex()

        verdict = json.loads(
            subprocess.check_output(
                [verifier, "verify", str(proof_p), "--vk", str(vk_p), "--expected-vk-sha256", spec["vk_pin"]],
                timeout=900,
            )
        )
        assert verdict["status"] == "accepted" and verdict["relation_id"] == spec["relation_id"]
        assert verdict["envelope_sha256"] == bound and verdict["vk_sha256"] == spec["vk_pin"]
        assert verdict["statement_sha256"] == sha(pubs[k]).hex()
        assert verdict["public_inputs_count"] == spec["public_bytes"]
        assert verdict["profile_id"] == "r1_f6_4_p16" and verdict["soundness_gate"]["gate_passed"]
        assert verdict["pure_cpu_verifier_zero_cuda"] is True
        assert not verdict["receipt"]["honesty"]["custody_authorized"]
        verified_circuits[k] = {
            "relation_id": spec["relation_id"],
            "constraints": setup["shape"]["constraints"],
            "vk_sha256": spec["vk_pin"],
            "record_sha256": sha(pubs[k]).hex(),
            "envelope_sha256": bound,
            "verify_ms": verdict["verify_ms"],
        }

    # 3. 24 adversarial unsatisfied R1CS negative controls across ALL 5 V3 circuits!
    refused: List[str] = []

    def expect_unsatisfied(circuit_key: str, label: str, bad_pub: bytes, bad_wit: bytes):
        spec = V3_PROOF_SPECS[circuit_key]
        p_path = directory / "neg.pub"
        w_path = directory / "neg.wit"
        p_path.write_bytes(bad_pub)
        w_path.write_bytes(bad_wit)
        res = subprocess.run([gen_bin, spec["cli"], "check", str(p_path), str(w_path)], capture_output=True, timeout=180)
        assert res.returncode == 1 and b"R1CS unsatisfied" in res.stderr, (label, res.returncode, res.stderr)
        refused.append(label)

    # Oracle TOP & BOT negatives (6)
    for label, target, off in (
        ("oracle_top_tampered_statement", "pub", 96),
        ("oracle_top_tampered_handoff", "pub", 128),
        ("oracle_top_forged_sig0_r", "wit", 98),
        ("oracle_top_forged_sig1_s", "wit", 194),
    ):
        bp, bw = bytearray(pubs["oracle_top"]), bytearray(wits["oracle_top"])
        (bp if target == "pub" else bw)[off] ^= 1
        expect_unsatisfied("oracle_top", label, bytes(bp), bytes(bw))
    for label, target, off in (
        ("oracle_bot_tampered_handoff", "pub", 0),
        ("oracle_bot_tampered_lhs_x", "wit", 0),
    ):
        bp, bw = bytearray(pubs["oracle_bot"]), bytearray(wits["oracle_bot"])
        (bp if target == "pub" else bw)[off] ^= 1
        expect_unsatisfied("oracle_bot", label, bytes(bp), bytes(bw))

    # Chain Freshness negatives (5)
    for label, target, off in (
        ("chain_freshness_bad_pow_nonce", "wit", 76),
        ("chain_freshness_bad_parent_link", "wit", 80 + 4),
        ("chain_freshness_delta_7_stale", "wit", 1281),
        ("chain_freshness_expired_tip", "pub", 164),
        ("chain_freshness_bad_locktime", "pub", 172),
    ):
        bp, bw = bytearray(pubs["chain_freshness"]), bytearray(wits["chain_freshness"])
        if label == "chain_freshness_delta_7_stale":
            bw[off] = 7
        elif label == "chain_freshness_expired_tip":
            bp[164:172] = (int.from_bytes(bp[120:128], "little") - 1).to_bytes(8, "little")
        elif label == "chain_freshness_bad_locktime":
            bp[172:176] = bp[160:164]
        else:
            (bp if target == "pub" else bw)[off] ^= 1
        expect_unsatisfied("chain_freshness", label, bytes(bp), bytes(bw))

    # Clearing Inclusion negatives (5)
    for label, target, off in (
        ("clearing_inclusion_tampered_dep_merkle", "pub", 0),
        ("clearing_inclusion_tampered_ckpt_merkle", "pub", 32),
        ("clearing_inclusion_wrong_dep_amount", "pub", 64 + 36),
        ("clearing_inclusion_tampered_batch_digest", "pub", 220),
        ("clearing_inclusion_censored_tlk2_slot1", "wit", 253 + 130 + 1 + 4 * 189),
    ):
        bp, bw = bytearray(pubs["clearing_inclusion"]), bytearray(wits["clearing_inclusion"])
        if label == "clearing_inclusion_censored_tlk2_slot1":
            bw[off] = 0
        else:
            (bp if target == "pub" else bw)[off] ^= 1
        expect_unsatisfied("clearing_inclusion", label, bytes(bp), bytes(bw))

    # Clearing Settlement negatives (8)
    for label, target, off in (
        ("clearing_settlement_tampered_multi_receipt", "pub", 156),
        ("clearing_settlement_tampered_pre_root", "pub", 228),
        ("clearing_settlement_tampered_post_root", "pub", 300),
        ("clearing_settlement_tampered_batch_bridge", "pub", 332),
        ("clearing_settlement_overpaid_winner_sweep", "pub", 468 + 88),
        ("clearing_settlement_redirected_winner_payout", "pub", 468 + 99),
        ("clearing_settlement_nonstandard_1sat_marker", "pub", 468 + 119),
        ("clearing_settlement_unbacked_residual", "pub", 468 + 162),
    ):
        bp, bw = bytearray(pubs["clearing_settlement"]), bytearray(wits["clearing_settlement"])
        (bp if target == "pub" else bw)[off] ^= 1
        expect_unsatisfied("clearing_settlement", label, bytes(bp), bytes(bw))

    return {
        "status": "PASS",
        "mode": "testnet_clearing_v3",
        "cross_proof_public_linkage_verified": True,
        "verified_circuits": verified_circuits,
        "unsatisfied_negative_controls": refused,
        "negative_control_count": len(refused),
        "production_qualified": False,
    }


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("offline verifier requires assertions enabled")
    with tempfile.TemporaryDirectory(prefix="tl-v3-offline-") as tmp:
        print(json.dumps(verify_offline_v3(Path(tmp)), indent=2))
