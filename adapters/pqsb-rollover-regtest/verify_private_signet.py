"""Reopen an isolated test chain without wallets and verify the mined receipt with Core."""

import argparse
import hashlib
import json
from pathlib import Path
import socket
import subprocess
import tempfile
import time


def verify(bin_dir, datadir, receipt):
    proof = json.loads(receipt.read_bytes())
    chain = datadir.resolve(strict=True)
    if (not __debug__ or not chain.name.startswith("tl-whir-signet-")
            or not (chain / "signet" / "blocks").is_dir() or proof["network"] != "signet"
            or proof["signet_challenge"] != "51" or any(proof["qualification"].values())):
        raise ValueError("private challenge-51 test directory and receipt required")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    with tempfile.TemporaryDirectory() as tmp:
        config = Path(tmp) / "bitcoin.conf"
        config.touch()
        options = [f"-datadir={chain}", f"-conf={config}", "-signet", f"-rpcport={port}",
                   f"-rpccookiefile={tmp}/cookie"]
        proc = subprocess.Popen([bin_dir / "bitcoind", *options, "-signetchallenge=51", "-disablewallet",
                                 "-nosettings", "-networkactive=0", "-listen=0", "-dnsseed=0",
                                 "-fixedseeds=0", "-connect=0", "-txindex=1", "-printtoconsole=0"])

        def cli(*args):
            return subprocess.check_output([bin_dir / "bitcoin-cli", *options, "-rpcwait",
                                            "-rpcwaittimeout=120", *args], text=True, timeout=240).strip()

        try:
            deadline = time.monotonic() + 120
            while not (Path(tmp) / "cookie").exists():
                if proc.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError("private node did not start")
                time.sleep(0.2)
            info = json.loads(cli("getblockchaininfo"))
            net = json.loads(cli("getnetworkinfo"))
            assert info["chain"] == "signet" and info["signet_challenge"] == "51"
            assert not net["networkactive"] and net["connections"] == 0
            assert cli("getblockhash", "0") == proof["genesis_hash"]
            assert cli("verifychain", "4", "0") == "true"
            general_v2 = proof.get("mode") == "signet_general_v2"
            clearing_v3 = proof.get("mode") == "testnet_clearing_v3"
            if general_v2 or clearing_v3:
                gen = proof["general"]
                assert cli("getblockhash", str(gen["deposit_height"])) == gen["deposit_block"]
                assert cli("getblockhash", str(gen["issued"]["blockHeight"])) == gen["issued"]["blockHash"]
                assert cli("getblockhash", str(gen["applied"]["blockHeight"])) == gen["applied"]["blockHash"]
                assert cli("getblockhash", str(proof["live_tip_height"])) == proof["live_tip_hash"]
                ckpt_blk = json.loads(cli("getblock", gen["applied"]["blockHash"], "2"))
                assert [t["txid"] for t in ckpt_blk["tx"]] == [t["txid"] for t in gen["block_txs"]]
            else:
                for key in ("issued", "redeemed"):
                    state = proof["redemption"][key]
                    assert cli("getblockhash", str(state["blockHeight"])) == state["blockHash"]
            spend = proof["settlement"]
            assert cli("getblockhash", str(spend["height"])) == spend["block"]
            tx = json.loads(cli("getrawtransaction", spend["txid"], "true", spend["block"]))
            assert tx["confirmations"] > 0 and tx["hash"] == spend["wtxid"]
            signed = bytes.fromhex(tx["hex"])
            assert hashlib.sha256(signed).hexdigest() == spend["signed_sha256"]
            # V1/V2 fixed-shape vectors have 210 non-witness bytes (35B OP_RETURN OP_NOP marker);
            # V3 standard-relay vectors have 209 non-witness bytes (34B 0-sat push-only OP_RETURN PUSH32).
            assert signed[4:6] == b"\x00\x01" and all(not v["scriptSig"]["hex"] for v in tx["vin"])
            body_end = 207 if clearing_v3 else 208
            unsigned = signed[:4] + signed[6:body_end] + signed[-4:]
            assert len(unsigned) == (209 if clearing_v3 else 210)
            assert unsigned.hex() == proof["unsigned_tx"]
            unsigned_hash = hashlib.sha256(unsigned).hexdigest()
            assert set(proof["signers"]) == {"guardian0", "guardian1", "pqsb"}
            if clearing_v3:
                for signer in proof["signers"].values():
                    assert signer["unsigned_sha256"] == unsigned_hash
                    for k, meta in proof["v3_proofs"].items():
                        assert signer["v3_receipts"][k]["statement_sha256"] == meta["record_sha256"]
                        assert signer["v3_receipts"][k]["vk_sha256"] == meta["vk_sha256"]
            elif general_v2:
                for signer in proof["signers"].values():
                    assert signer["unsigned_sha256"] == unsigned_hash
                    for k, meta in proof["v2_proofs"].items():
                        assert signer["v2_receipts"][k]["statement_sha256"] == meta["record_sha256"]
                        assert signer["v2_receipts"][k]["vk_sha256"] == meta["vk_sha256"]
            else:
                public_hash = proof["redemption_proof"]["record_sha256"]
                for signer in proof["signers"].values():
                    assert signer["unsigned_sha256"] == unsigned_hash
                    assert signer["redemption_receipt"]["statement_sha256"] == public_hash
            assert tx["version"] == 2 and [v["sequence"] for v in tx["vin"]] == [0x80000001, 7]
            for vin, prevout in zip(tx["vin"], proof["prevouts"], strict=True):
                assert (vin["txid"], vin["vout"]) == (prevout["txid"], prevout["vout"])
                parent = json.loads(cli("getrawtransaction", vin["txid"], "true", proof["deposit_block"]))
                assert parent["confirmations"] >= 7
                coin = parent["vout"][vin["vout"]]
                assert coin["scriptPubKey"]["hex"] == prevout["script"]
                assert round(coin["value"] * 100_000_000) == prevout["sats"]
                assert cli("gettxout", vin["txid"], str(vin["vout"])) in ("", "null")
            payout, marker, residual = tx["vout"]
            values = [round(o["value"] * 100_000_000) for o in tx["vout"]]
            assert sum(values) + proof["statement"]["fee_sats"] == sum(p["sats"] for p in proof["prevouts"])
            assert tx["vin"][1]["txinwitness"][1:3] == proof["guardian_signatures"]
            assert residual["scriptPubKey"]["hex"] == "0020" + proof["statement"]["residual_vault_id"][7:]
            if clearing_v3:
                last_blk = proof["general"]["applied"]["lastBlock"]
                expected_paid = int(last_blk["withdrawalAmountSats"])
                event_id = last_blk["redemptionEvent"]
                assert payout["scriptPubKey"]["hex"] == last_blk["withdrawalHolder"]
                assert marker["scriptPubKey"]["hex"] == "6a20" + event_id
                assert values == [expected_paid, 0, proof["statement"]["residual_sats"]]
                rem_supply = int(proof["general"]["applied"]["supplyAtoms"])
                fee_sink_atoms = int(proof["general"]["applied"]["feeSinkAtoms"])
                assert values[2] >= rem_supply and expected_paid + rem_supply == proof["prevouts"][0]["sats"]
                assert spend.get("mempool_accepted") is True
                assert spend.get("mining_method") == "mempool_generatetoaddress"
                return dict(status="PASS", mode="testnet_clearing_v3", chain="signet", signet_challenge="51",
                            peers=0, networkactive=False, wallet_enabled=False, verifychain_level=4,
                            mempool_standard_relay=True, tip=info["blocks"],
                            deposit_receipt_id=proof["general"]["applied"]["depositReceiptId"],
                            redemption_event_v2=event_id, paid_sats=values[0], marker_sats=0,
                            fee_sink_atoms=fee_sink_atoms, remaining_supply_atoms=rem_supply,
                            residual_vault_sats=values[2], unsigned_sha256=unsigned_hash,
                            v3_proofs_checked=sorted(proof["v3_proofs"]), txid=tx["txid"],
                            block=spend["block"], signed_sha256=spend["signed_sha256"],
                            production_qualified=False)
            if general_v2:
                last_blk = proof["general"]["applied"]["lastBlock"]
                expected_paid = int(last_blk["withdrawalAmountSats"])
                event_id = last_blk["redemptionEvent"]
                assert payout["scriptPubKey"]["hex"] == last_blk["withdrawalHolder"]
                assert marker["scriptPubKey"]["hex"] == "6a6120" + event_id
                assert values == [expected_paid, 1, proof["statement"]["residual_sats"]]
                rem_supply = int(proof["general"]["applied"]["supplyAtoms"])
                assert values[2] >= rem_supply and expected_paid + rem_supply == proof["prevouts"][0]["sats"]
                return dict(status="PASS", mode="signet_general_v2", chain="signet", signet_challenge="51",
                            peers=0, networkactive=False, wallet_enabled=False, verifychain_level=4,
                            tip=info["blocks"], deposit_receipt_id=proof["general"]["applied"]["depositReceiptId"],
                            redemption_event_v2=event_id, paid_sats=values[0], remaining_supply_atoms=rem_supply,
                            residual_vault_sats=values[2], unsigned_sha256=unsigned_hash,
                            v2_proofs_checked=sorted(proof["v2_proofs"]), txid=tx["txid"],
                            block=spend["block"], signed_sha256=spend["signed_sha256"],
                            production_qualified=False)
            receipt_id = proof["redemption"]["redeemed"]["receiptId"]
            assert payout["scriptPubKey"]["hex"] == proof["redemption"]["destination"]
            assert marker["scriptPubKey"]["hex"] == "6a6120" + receipt_id
            assert values == [proof["prevouts"][0]["sats"], 1, proof["statement"]["residual_sats"]]
            return dict(status="PASS", chain="signet", signet_challenge="51", peers=0,
                        networkactive=False, wallet_enabled=False, verifychain_level=4,
                        tip=info["blocks"], receipt_id=receipt_id, paid_sats=values[0],
                        unsigned_sha256=unsigned_hash, redemption_record_sha256=public_hash,
                        txid=tx["txid"], block=spend["block"], signed_sha256=spend["signed_sha256"],
                        production_qualified=False)
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=120)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bin_dir", type=Path)
    parser.add_argument("datadir", type=Path)
    parser.add_argument("receipt", type=Path)
    args = parser.parse_args()
    print(json.dumps(verify(args.bin_dir, args.datadir, args.receipt), indent=2))
