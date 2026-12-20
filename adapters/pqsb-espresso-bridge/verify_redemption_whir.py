"""Reverify the public Signet vector and test the actual R1CS without Core or any keys."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile

from redemption_record import REDEMPTION_PIN, REL_REDEMPTION, from_report

FIXTURES = Path(__file__).resolve().parents[2] / "fixtures"


def sha(data):
    return hashlib.sha256(data).digest()


def field(value):
    return len(value).to_bytes(4, "big") + value


def commitments(record):
    """Refresh the post-root, checkpoint and exact withdrawal digest after a test edit.

    A different, coherent transaction must pass the relation under its own digest
    but cannot match the published envelope. An invalid burn must fail even after
    refreshing the commitments.
    """
    w = bytearray(record)
    tx = w[618:]
    genesis = bytes.fromhex("00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6")

    def empty(domain):
        return sha(domain + bytes(4))

    def be(n, width=8):
        return n.to_bytes(width, "big")

    w[482:514] = sha(b"TL-STATE-ROOT-V1|" + field(b"testnet") + genesis
                     + w[362:370][::-1] + w[370:402] + w[418:450] + empty(b"TL-CHANNELS-ROOT-V1|")
                     + empty(b"TL-PENDING-WITHDRAWALS-ROOT-V1|") + w[450:482] + empty(b"TL-FEE-SINKS-ROOT-V1|"))
    w[554:586] = sha(b"TL-STATE-ORACLE-CHECKPOINT-V1|" + be(1) + w[330:362] + w[482:514]
                     + field(b"multi-attestor-quorum") + field(b"tl-oracle-quorum-2of3-v1")
                     + w[514:546] + w[362:370][::-1] + be(6) + b"\x00")
    payout = sha(b"TL-PAYOUT-VECTOR-V2|" + be(2, 4) + tx[88:96] + field(tx[97:119])
                 + tx[119:127] + field(tx[128:163]))
    total = int.from_bytes(w[36:44], "little") + int.from_bytes(w[114:122], "little")
    economic = sha(b"TL-WHIR-ORACLE-SETTLEMENT-V1|" + w[554:586]
                   + sha(b"TL-FUNDING-SET-V2|signet-51|" + w[:156]) + be(total, 16) + payout
                   + field(b"pqsbw1_" + tx[174:206].hex().encode()) + field(b"segwit-p2wsh-tags-v1")
                   + bytes(8) + tx[163:171][::-1] + be(2500, 16) + w[546:554][::-1]
                   + b"\x01" + field(b"shz/espresso-release-pqgc05/v1") + field(b"JohnsonBound"))
    w[586:618] = sha(b"TL-WHIR-ORACLE-SETTLEMENT-V2|signet-51|r1_f6_4_p16|ALL|"
                     + economic + w[370:402] + sha(tx))
    return w


def verify(directory):
    adapter = os.environ["TL_REDEEM_BIN"]
    verifier = os.environ["SHZ_WHIR_VERIFIER_BIN"]
    record, key = directory / "public", directory / "vk"
    proof = FIXTURES / "private_signet_redemption.shzw01"
    r = json.loads((FIXTURES / "private_signet_whir_redemption.json").read_bytes())
    data = from_report(r)
    record.write_bytes(data)
    assert data == commitments(data)
    assert sha(data).hex() == r["redemption_proof"]["record_sha256"]
    assert sha(proof.read_bytes()).hex() == r["redemption_proof"]["envelope_sha256"]
    # Setup runs on the all-zero shape independently of the prover.
    setup = json.loads(subprocess.check_output([adapter, "setup", key], timeout=900))
    assert setup["vk_sha256"] == sha(key.read_bytes()).hex() == REDEMPTION_PIN
    subprocess.run([adapter, "check", record], check=True, timeout=120)
    bound = subprocess.check_output([adapter, "bind", record, proof], timeout=30).decode().strip()
    assert bound == sha(proof.read_bytes()).hex()
    verdict = json.loads(subprocess.check_output(
        [verifier, "verify", proof, "--vk", key, "--expected-vk-sha256", REDEMPTION_PIN], timeout=900))
    assert verdict["status"] == "accepted" and verdict["relation_id"] == REL_REDEMPTION
    assert verdict["envelope_sha256"] == bound and verdict["vk_sha256"] == REDEMPTION_PIN
    assert verdict["statement_sha256"] == sha(data).hex() and verdict["public_inputs_count"] == 828
    assert verdict["profile_id"] == "r1_f6_4_p16" and verdict["soundness_gate"]["gate_passed"]
    assert verdict["pure_cpu_verifier_zero_cuda"] and not verdict["receipt"]["honesty"]["custody_authorized"]

    refused = []

    def unsatisfied(name, invalid):
        record.write_bytes(invalid)
        result = subprocess.run([adapter, "check", record], capture_output=True, timeout=120)
        assert result.returncode == 1 and b"redemption R1CS unsatisfied" in result.stderr, (name, result)
        refused.append(name)

    for name, offset in (("deposit", 0), ("vault_script", 46), ("guardian_value", 114),
                         ("destination", 158), ("receipt_id", 178), ("issued_balance", 250),
                         ("issued_supply", 258), ("issued_receipts", 298), ("pre_root", 330),
                         ("post_balance", 402), ("post_supply", 410), ("checkpoint", 554),
                         ("statement", 586), ("changed_locktime", 618 + 206)):
        bad = bytearray(data)
        bad[offset] ^= 1
        unsatisfied(name, bad)
    # Recompute all downstream digests, including the tx digest, for these cases.
    for name, offset in (("skipped_height", 362), ("nonempty_balance_root", 418),
                         ("wrong_event", 450), ("outpoint", 618 + 5), ("sequence", 618 + 83),
                         ("short_payout", 618 + 88), ("redirected_payout", 618 + 99),
                         ("wrong_marker", 618 + 131), ("wrong_residual", 618 + 163)):
        bad = bytearray(data)
        if name == "short_payout":
            paid = int.from_bytes(bad[offset:offset + 8], "little")
            bad[offset:offset + 8] = (paid - 1).to_bytes(8, "little")
        else:
            bad[offset] ^= 1
        unsatisfied(name, commitments(bad))
    unspent = bytearray(data)
    unspent[402:482] = data[250:330]  # retain balance, supply and issued-only receipts
    unsatisfied("unburned_receipt", commitments(unspent))
    second = bytearray(data)
    second[-4] ^= 1
    record.write_bytes(commitments(second))
    subprocess.run([adapter, "check", record], check=True, timeout=120)
    mismatch = subprocess.run([adapter, "bind", record, proof], capture_output=True, timeout=30)
    assert mismatch.returncode == 1 and b"redemption public inputs mismatch" in mismatch.stderr
    return dict(status="PASS", constraints=setup["constraints"], record_sha256=sha(data).hex(),
                txid=r["settlement"]["txid"], envelope_sha256=bound, vk_sha256=REDEMPTION_PIN,
                verified_by_stock_cpu=True, other_locktime_proof_reuse_refused=True,
                unsatisfied_relations=refused, production_qualified=False)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("this verification harness requires assertions")
    with tempfile.TemporaryDirectory() as temp:
        print(json.dumps(verify(Path(temp)), indent=2))
