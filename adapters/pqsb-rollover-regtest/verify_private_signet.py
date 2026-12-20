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
            for key in ("issued", "redeemed"):
                state = proof["redemption"][key]
                assert cli("getblockhash", str(state["blockHeight"])) == state["blockHash"]
            spend = proof["settlement"]
            assert cli("getblockhash", str(spend["height"])) == spend["block"]
            tx = json.loads(cli("getrawtransaction", spend["txid"], "true", spend["block"]))
            assert tx["confirmations"] > 0 and tx["hash"] == spend["wtxid"]
            signed = bytes.fromhex(tx["hex"])
            assert hashlib.sha256(signed).hexdigest() == spend["signed_sha256"]
            # This fixed-shape vector has 210 non-witness bytes, including
            # the four-byte locktime following both input witness stacks.
            assert signed[4:6] == b"\x00\x01" and all(not v["scriptSig"]["hex"] for v in tx["vin"])
            unsigned = signed[:4] + signed[6:208] + signed[-4:]
            assert unsigned.hex() == proof["unsigned_tx"]
            unsigned_hash = hashlib.sha256(unsigned).hexdigest()
            public_hash = proof["redemption_proof"]["record_sha256"]
            assert set(proof["signers"]) == {"guardian0", "guardian1", "pqsb"}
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
            receipt_id = proof["redemption"]["redeemed"]["receiptId"]
            payout, marker, residual = tx["vout"]
            assert payout["scriptPubKey"]["hex"] == proof["redemption"]["destination"]
            assert marker["scriptPubKey"]["hex"] == "6a6120" + receipt_id
            assert residual["scriptPubKey"]["hex"] == "0020" + proof["statement"]["residual_vault_id"][7:]
            values = [round(o["value"] * 100_000_000) for o in tx["vout"]]
            assert values == [proof["prevouts"][0]["sats"], 1, proof["statement"]["residual_sats"]]
            assert sum(values) + proof["statement"]["fee_sats"] == sum(p["sats"] for p in proof["prevouts"])
            assert tx["vin"][1]["txinwitness"][1:3] == proof["guardian_signatures"]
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
