"""Offline verification of ALL 5 V2 WHIR proofs + adversarial R1CS negative controls without Core or keys."""

from __future__ import annotations

import hashlib
import json
import os
import subprocess
import tempfile
from pathlib import Path
from typing import Dict, List

from general_proof_record import V2_PROOF_ORDER, V2_PROOF_SPECS

FIXTURES = Path(__file__).resolve().parents[2] / "fixtures"


def sha(data: bytes) -> bytes:
    return hashlib.sha256(data).digest()


def verify_offline_v2(directory: Path) -> Dict[str, object]:
    gen_bin = os.environ["TL_GENERAL_PROOF_BIN"]
    verifier = os.environ["SHZ_WHIR_VERIFIER_BIN"]
    report = json.loads((FIXTURES / "private_signet_general_v2_report.json").read_bytes())
    bundle = json.loads((FIXTURES / "private_signet_general_v2_bundle.json").read_bytes())

    assert report["mode"] == "signet_general_v2" and report["status"] == "PASS"
    assert not any(report["qualification"].values())

    pubs = {k: bytes.fromhex(bundle["public_hex"][k]) for k in V2_PROOF_ORDER}
    wits = {k: bytes.fromhex(bundle["witness_hex"][k]) for k in V2_PROOF_ORDER}

    # 1. Cross-proof public-input cryptographic linkage checks across all 5 circuits!
    #    - oracle_top[128..160] == oracle_bot[0..32] (exact Ed25519 handoff_digest!)
    assert pubs["oracle_top"][128:160] == pubs["oracle_bot"][0:32]
    #    - oracle_top[32..128] == (att_root, checkpoint_digest, statement_digest) in block_state!
    assert pubs["oracle_top"][32:64] == pubs["block_state"][364:396]
    assert pubs["oracle_top"][64:96] == pubs["block_state"][404:436]
    assert pubs["oracle_top"][96:128] == pubs["block_state"][436:468]
    #    - chain_freshness[176..240] (dep_merkle, ckpt_merkle) == block_inclusion[0..64]!
    assert pubs["chain_freshness"][176:208] == pubs["block_inclusion"][0:32]
    assert pubs["chain_freshness"][208:240] == pubs["block_inclusion"][32:64]
    #    - chain_freshness heights/hashes/expiry/locktime == block_state!
    assert pubs["chain_freshness"][40:80] == pubs["block_state"][188:228]  # prev_height + prev_block
    assert pubs["chain_freshness"][80:120] == pubs["block_state"][260:300]  # ckpt_height + ckpt_block
    assert pubs["chain_freshness"][164:172] == pubs["block_state"][396:404]  # expiry_height
    assert pubs["chain_freshness"][172:176] == pubs["block_state"][674:678]  # tx_locktime (unsigned_tx[206..210])
    #    - block_inclusion[64..220] (deposit, guardian) == block_state[0..156]!
    assert pubs["block_inclusion"][64:220] == pubs["block_state"][0:156]
    #    - block_inclusion[220..252] (block_tx_batch_digest) == block_state[332..364]!
    assert pubs["block_inclusion"][220:252] == pubs["block_state"][332:364]

    # 2. Independently regenerate ALL 5 witness-independent VKs from all-zero inputs, check pins,
    #    check R1CS satisfaction, bind, and verify EVERY `.shzw01` envelope under unmodified stock CPU verifier!
    verified_circuits = {}
    for k in V2_PROOF_ORDER:
        spec = V2_PROOF_SPECS[k]
        pub_p = directory / f"{k}.pub"
        wit_p = directory / f"{k}.wit"
        vk_p = directory / f"{k}.vk"
        proof_p = FIXTURES / f"private_signet_general_v2_{k}.shzw01"
        pub_p.write_bytes(pubs[k])
        wit_p.write_bytes(wits[k])
        assert sha(pubs[k]).hex() == report["v2_proofs"][k]["record_sha256"]
        assert sha(proof_p.read_bytes()).hex() == report["v2_proofs"][k]["envelope_sha256"]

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

    # 3. Adversarial unsatisfied R1CS negative controls across ALL 5 circuits!
    refused: List[str] = []

    def expect_unsatisfied(circuit_key: str, label: str, bad_pub: bytes, bad_wit: bytes):
        spec = V2_PROOF_SPECS[circuit_key]
        p_path = directory / "neg.pub"
        w_path = directory / "neg.wit"
        p_path.write_bytes(bad_pub)
        w_path.write_bytes(bad_wit)
        res = subprocess.run([gen_bin, spec["cli"], "check", str(p_path), str(w_path)], capture_output=True, timeout=180)
        assert res.returncode == 1 and b"R1CS unsatisfied" in res.stderr, (label, res.returncode, res.stderr)
        refused.append(label)

    # Oracle TOP & BOT negatives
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

    # Chain Freshness negatives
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

    # Block Inclusion negatives
    for label, target, off in (
        ("block_inclusion_tampered_dep_merkle", "pub", 0),
        ("block_inclusion_tampered_ckpt_merkle", "pub", 32),
        ("block_inclusion_wrong_dep_amount", "pub", 64 + 36),
        ("block_inclusion_tampered_batch_digest", "pub", 220),
    ):
        bp, bw = bytearray(pubs["block_inclusion"]), bytearray(wits["block_inclusion"])
        (bp if target == "pub" else bw)[off] ^= 1
        expect_unsatisfied("block_inclusion", label, bytes(bp), bytes(bw))

    # Block State negatives
    for label, target, off in (
        ("block_state_tampered_pre_root", "pub", 228),
        ("block_state_tampered_post_root", "pub", 300),
        ("block_state_tampered_batch_bridge", "pub", 332),
        ("block_state_overpaid_withdrawal", "pub", 468 + 88),
        ("block_state_redirected_payout", "pub", 468 + 99),
        ("block_state_wrong_event_marker", "pub", 468 + 131),
        ("block_state_unbacked_residual", "pub", 468 + 163),
    ):
        bp, bw = bytearray(pubs["block_state"]), bytearray(wits["block_state"])
        (bp if target == "pub" else bw)[off] ^= 1
        expect_unsatisfied("block_state", label, bytes(bp), bytes(bw))

    return {
        "status": "PASS",
        "cross_proof_public_linkage_verified": True,
        "verified_circuits": verified_circuits,
        "unsatisfied_negative_controls": refused,
        "negative_control_count": len(refused),
        "production_qualified": False,
    }


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("offline verifier requires assertions enabled")
    with tempfile.TemporaryDirectory(prefix="tl-v2-offline-") as tmp:
        print(json.dumps(verify_offline_v2(Path(tmp)), indent=2))
