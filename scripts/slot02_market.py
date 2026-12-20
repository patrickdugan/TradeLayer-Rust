"""Run two provider wallets and two independent Slot 0x02 ledgers on a disposable regtest."""
import argparse
import base64
import contextlib
import hashlib
import http.client
import json
from pathlib import Path
import re
import shutil
import socket
import struct
import subprocess
import tempfile
import time
import webbrowser

from slot02_meter import deliver, reconcile

OFFER = struct.Struct(">4s32sIQI")
MAGIC = b"TSQ1"
MODEL = "47f8ddcd5d4fec83fe0179cac82f5b2f11efdd228891264f368da990545f861a"
VK = "e1cc316e2f3bf59ed2d7d1f617f8a2ff2c6f917156bbe2f7b6e7832031e8bf9e"
PLAN = "61598a72a6b229eff0b5fc5332385fcee0fac8e9a4962eebda24eeb8cdd0501a"
GUARD = "3d3489d9c9d811a946958b486e235e842deb5dae80543efbe34fc07633135634"
BUDGET = 100
SUPPLY = 1_000_000


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def canonical(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":")).encode()


def scan(block, prevout, height):
    """Replay confirmed announcements. Pay the native SegWit input owner."""
    offers = []
    for tx in block["tx"][1:]:
        if len(tx["vin"]) != 1 or len(tx["vout"]) != 2:
            continue
        script = bytes.fromhex(tx["vout"][0]["scriptPubKey"]["hex"])
        if len(script) != OFFER.size + 2 or script[:2] != bytes([106, OFFER.size]):
            continue
        magic, model, prop, rate, expiry = OFFER.unpack(script[2:])
        if (magic != MAGIC or model.hex() != MODEL or prop != 1
                or rate == 0 or expiry < height or block["height"] > height):
            continue
        vin = tx["vin"][0]
        source = prevout(vin["txid"], vin["vout"])
        if source["type"] != "witness_v0_keyhash" or source["hex"] != tx["vout"][1]["scriptPubKey"]["hex"]:
            continue
        offers.append(dict(provider=source["address"], rate=rate, expiry=expiry,
                           txid=tx["txid"], height=block["height"], payload=script[2:].hex()))
    return sorted(offers, key=lambda q: (q["rate"], q["txid"]))


def choose(offers, limit, cap):
    return min((o for o in offers if o["rate"] <= cap and o["rate"] * limit <= BUDGET),
               key=lambda q: (q["rate"], q["txid"]), default=None)


class Core:
    def __init__(self, port, cookie):
        self.port = port
        self.auth = "Basic " + base64.b64encode(cookie.read_bytes().strip()).decode()

    def rpc(self, method, *params, wallet=""):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=30)
        try:
            conn.request("POST", "/wallet/" + wallet if wallet else "/",
                         canonical(dict(jsonrpc="2.0", id=1, method=method, params=params)),
                         {"Authorization": self.auth, "Content-Type": "application/json"})
            response = json.load(conn.getresponse())
            require(not response.get("error"), f"{method}: {response.get('error')}")
            return response["result"]
        finally:
            conn.close()

    def publish(self, wallet, addr, payload):
        require(len(payload) <= 80, "payload exceeds demo limit")
        coins = self.rpc("listunspent", 1, 9999999, [addr], wallet=wallet)
        coin = max(coins, key=lambda c: c["amount"])
        raw = self.rpc("createrawtransaction", [dict(txid=coin["txid"], vout=coin["vout"])],
                       [{"data": payload.hex()}, {addr: round(coin["amount"] - .0001, 8)}])
        signed = self.rpc("signrawtransactionwithwallet", raw, wallet=wallet)
        require(signed["complete"], "incomplete wallet signature")
        return self.rpc("sendrawtransaction", signed["hex"])


@contextlib.contextmanager
def regtest(binary, work):
    data = work / "bitcoin"
    data.mkdir()
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    with (work / "core.log").open("wb") as log:
        proc = subprocess.Popen([binary, "-regtest", "-nosettings", f"-datadir={data}",
                                 "-server", "-listen=0", "-connect=0", "-rpcbind=127.0.0.1",
                                 f"-rpcport={port}", "-fallbackfee=0.0002", "-txindex=1"],
                                stdout=log, stderr=subprocess.STDOUT)
        core = None
        try:
            for _ in range(200):
                if proc.poll() is not None:
                    raise RuntimeError((work / "core.log").read_text(errors="replace")[-1200:])
                try:
                    core = Core(port, data / "regtest/.cookie")
                    chain = core.rpc("getblockchaininfo")["chain"]
                    break
                except (OSError, RuntimeError, ValueError):
                    time.sleep(.1)
            else:
                raise RuntimeError("regtest did not start")
            require(chain == "regtest", "wrong chain")
            yield core
        finally:
            if proc.poll() is None:
                if core:
                    with contextlib.suppress(Exception):
                        core.rpc("stop")
                try:
                    proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()


def setup(core, rates):
    rpc = core.rpc
    addresses = {}
    for role in ("buyer", "north", "south", "relay"):
        rpc("createwallet", role)
        addresses[role] = rpc("getnewaddress", "", "bech32", wallet=role)
    buyer = addresses["buyer"]
    rpc("generatetoaddress", 105, buyer)
    rpc("sendmany", "", {a: 1 for a in addresses.values() if a != buyer}, wallet="buyer")
    rpc("generatetoaddress", 1, buyer)
    issue = core.publish("buyer", buyer, b"tl1lfls,TLUSD,,0,,0,0,")
    rpc("generatetoaddress", 1, buyer)
    expiry = rpc("getblockcount") + 12
    for role, rate in zip(("north", "south"), rates):
        core.publish(role, addresses[role], OFFER.pack(MAGIC, bytes.fromhex(MODEL), 1, rate, expiry))
    block_id, = rpc("generatetoaddress", 1, buyer)
    block = rpc("getblock", block_id, 2)

    def prevout(txid, index):
        return rpc("getrawtransaction", txid, True)["vout"][index]["scriptPubKey"]

    offers = scan(block, prevout, rpc("getblockcount"))
    require({o["provider"] for o in offers} == {addresses["north"], addresses["south"]},
            "missing confirmed provider")
    print("Confirmed quotes", [(o["provider"], o["rate"]) for o in offers], flush=True)
    return addresses, dict(issue=issue, quote_block=block_id, offers=offers)


def verify_delivery(binary, pin, directory, program, bundle, order, delivery):
    """Check the stored toy proof against buyer-observed tokens before local relay."""
    require(digest(binary.read_bytes()) == pin, "changed verifier")
    request = dict(number=0, ending="cut at length", prompt=order["prompt"], seed=order["seed"],
                   temperature=order["temperature"], limit=order["limit"], reply=delivery["received_ids"])
    own = directory / "observed.jsonl"
    own.write_bytes(canonical(request) + b"\n")
    given = directory / "sidecar" / bundle
    keep = given / "keep"
    invocation = [binary, "verify", directory / "plans" / program, f"plan={PLAN}",
                  f"spec={directory / 'vk' / VK / 'spec'}", "toy=yes", f"id={MODEL}", f"gid={GUARD}",
                  f"weights={keep / 'weights.proof'}", f"names={keep / 'weights.names'}",
                  f"gweights={keep / 'safeguard.proof'}", f"gnames={keep / 'safeguard.names'}",
                  f"batch={given / 'proof'}", f"receipts={given / 'receipts'}", f"requests={own}"]
    call = subprocess.run(invocation, capture_output=True, timeout=30, env={})
    lines = call.stdout.decode("utf8").splitlines()
    slots = [line for line in lines if line.startswith("slot ")]
    require(call.returncode == 4 and len(slots) == 1 and "on a toy" in lines[-1],
            f"buyer verification failed ({call.returncode}): {lines[-1:]}")
    matched = re.fullmatch(r"slot 0: YES, m (\d+), G \d+, K \d+, E \d+, passed, bits \d+", slots[0])
    require(matched, "unexpected single-slot result")
    return dict(verified_m=int(matched[1]), slot=slots[0], exit_code=call.returncode, summary=lines[-1])


def run(args, work, core):
    fp = args.flashprove
    fixture = fp / "examples/stored"
    request, = map(json.loads, (fixture / "requests").read_text().splitlines())
    require(request["limit"] == 4 and request["prompt"] == [5, 7, 9], "unexpected example")
    pin = digest(args.fv.read_bytes())
    if args.fv_sha256:
        require(pin == args.fv_sha256, "verifier digest mismatch")

    def tl(*argv):
        return json.loads(subprocess.check_output([args.tl, *map(str, argv)], timeout=120))

    program = json.loads((fixture / "kit/facts").read_text())["program"]
    require(len(bytes.fromhex(program)) == 32 and len(program) == 64, "invalid program")
    kit = fixture / "kit"
    lowered = fp / "proved/out" / program
    pins = tl("vk-digest", "--vk-dir", kit, "--plan-file", lowered / "plan")
    require(pins["vk"] == VK and pins["plan"] == PLAN, "different kit or plan")
    tree = tl("build-prompt-tree", "--prompts", ",".join(map(str, request["prompt"])))
    addresses, report = setup(core, args.rates)
    if args.interactive:
        args.cap = int(input("Buyer maximum atoms per reply token? "))
    quote = choose(report["offers"], request["limit"], args.cap)
    if quote is None:
        raise SystemExit("No affordable quote. Stopped before creating escrow.")
    print(f"Selected {quote['provider']} at {quote['rate']} atoms per token", flush=True)
    provider = quote["provider"]
    policy = dict(slot_id=2, allow_toy_regtest=True, provider_address=provider,
                  rate_per_token=quote["rate"], max_tokens_per_claim=request["limit"],
                  authorized_prompt_root=tree["authorized_prompt_root"],
                  flashprove_commitments=dict(model=MODEL, safeguards=GUARD, vk=VK, plan=PLAN))
    policy_hash = digest(canonical(policy))
    peers = [work / "buyer", work / "observer"]
    for peer in peers:
        shutil.copytree(kit, peer / "vk" / VK)
        shutil.copytree(lowered, peer / "plans" / program)
        shutil.copyfile(fp / "proved/programs.sums", peer / "plans/programs.sums")
        (peer / "sidecar").mkdir()
        (peer / "sidecar" / f"{policy_hash}.policy.json").write_bytes(canonical(policy))
        (peer / "state").mkdir()

    def sync(name, expected, reason=None):
        records = []
        for peer in peers:
            state = tl("sync", "--rpc-url", f"http://127.0.0.1:{core.port}/",
                       "--cookie-file", work / "bitcoin/regtest/.cookie",
                       "--state-dir", peer / "state", "--sidecar-dir", peer / "sidecar",
                       "--trusted-vk-root", peer / "vk", "--trusted-plans-dir", peer / "plans",
                       "--fv-bin", args.fv, "--expected-fv-sha256", pin, "--allow-toy-regtest")
            block = state.pop("applied_blocks")[-1]
            receipt, = block["receipts"]
            tx_key = "create_tx" if name == "locked" else name + "_tx"
            require(receipt["txid"] == report[tx_key] and state["tip_hash"] == block["hash"],
                    "receipt does not match the mined transaction and tip")
            require(receipt["disposition"] == expected and (not reason or receipt["reason"] == reason),
                    f"{name}: {receipt}")
            records.append((state, receipt, block["apply_ms"]))
        state, receipt, _ = records[0]
        require(records[1][:2] == (state, receipt), "ledgers disagree")
        escrow, = state["escrows"].values()
        balances = {k: state["balances"].get(a, {}).get("1", 0) for k, a in addresses.items()}
        require(escrow["policy_hash"] == policy_hash and escrow["creator"] == addresses["buyer"]
                and escrow["seq_id"] == 1 and escrow["property_id"] == 1
                and balances["buyer"] == SUPPLY - BUDGET
                and sum(balances.values()) + escrow["balance"] == SUPPLY, "accounting mismatch")
        report[name] = dict(height=state["tip_height"], block=state["tip_hash"], receipt=receipt,
                            main_hash=state["main_hash"], balances=balances, escrow=escrow,
                            apply_ms=[r[2] for r in records])
        print(name, receipt["disposition"], receipt["reason"], balances, flush=True)
        return escrow

    def mine(role, frame):
        txid = core.publish(role, addresses[role], frame)
        block_id, = core.rpc("generatetoaddress", 1, addresses["buyer"])
        require(txid in core.rpc("getblock", block_id)["tx"], "transaction not mined")
        return txid

    create = bytes.fromhex(tl("encode-escrow-create", "--property-id", 1, "--amount", BUDGET,
                              "--slot-id", 2, "--policy-hash", policy_hash)["frame_hex"])
    require(len(create) == 48 and core.rpc("getblockcount") + 1 <= quote["expiry"], "expired quote")
    report["create_tx"] = mine("buyer", create)
    locked = sync("locked", "applied")
    require(locked["balance"] == BUDGET and locked["nonce"] == 0, "unexpected initial state")
    if args.interactive:
        input("100 atoms locked. Press Enter to check the altered and valid replies. ")

    def bundle(reply):
        entry = dict(request, number=0, ending="cut at length", reply=reply, limit=len(reply),
                     merkle_proof=tree["entries"][0]["merkle_proof"])
        given = fixture / "given"
        files = {rel: digest((given / rel).read_bytes()) for rel in (
            "proof", "receipts", "keep/weights.proof", "keep/weights.names",
            "keep/safeguard.proof", "keep/safeguard.names")}
        manifest = canonical(dict(files=files, requests=[entry]))
        key = digest(manifest)
        for peer in peers:
            directory = peer / "sidecar" / key
            shutil.copytree(given, directory)
            (directory / "manifest.json").write_bytes(manifest)
        return key

    def settle(name, nonce, key, reason=None):
        frame = bytes.fromhex(tl("encode-settle", "--escrow-seq-id", 1, "--nonce", nonce,
                                 "--bundle-hash", key)["frame_hex"])
        require(len(frame) == 47, "unexpected settlement length")
        report[name + "_tx"] = mine("relay", frame)
        return sync(name, "economic_rejected" if reason else "applied", reason)

    bad = bundle([request["reply"][0] + 1, *request["reply"][1:]])
    settle("altered", 1, bad, "zk:slot02:rejected:verifier_rejected")
    settle("short", 1, bundle(request["reply"][:-1]), "zk:slot02:rejected:verifier_rejected")
    settle("long", 1, bundle([*request["reply"], 0]), "zk:slot02:rejected:verifier_rejected")
    good = bundle(request["reply"])
    order = dict(escrow_id=locked["escrow_id"], policy_hash=policy_hash, request_index=0,
                 prompt=request["prompt"], seed=request["seed"], temperature=request["temperature"],
                 limit=request["limit"], rate_per_token=quote["rate"], vocab_size=1248)
    delivery = deliver(request["reply"], order, retry_first=True)
    verdict = verify_delivery(args.fv, pin, peers[0], program, good, order, delivery)
    # This condition gates this relay only. It is not a network-wide proof of delivery.
    proposed = reconcile(order, delivery, request["reply"], verdict["verified_m"])
    print("Buyer observed", delivery["received_count"], "IDs,", delivery["retransmissions"],
          "retry excluded.", verdict["slot"], flush=True)
    paid = settle("paid", 1, good)
    count = paid["total_tokens_served"] - locked["total_tokens_served"]
    charge = count * quote["rate"]
    require(proposed == charge and count == verdict["verified_m"], "delivery and ledger disagree")
    report["meter"] = dict(order=order, delivery=delivery, verifier=verdict,
                           ledger_token_delta=count, escrow_debit=locked["balance"] - paid["balance"])
    winner = next(k for k, v in addresses.items() if v == provider)
    require(count == len(request["reply"]) == 4 and paid["nonce"] == paid["spent_request_count"] == 1
            and paid["balance"] == BUDGET - charge and report["paid"]["balances"][winner] == charge
            and all(v == 0 for k, v in report["paid"]["balances"].items() if k not in (winner, "buyer")),
            "wrong metering or payout")
    if args.interactive:
        input(f"{winner} earned {count} x {quote['rate']} = {charge} atoms. Press Enter to try billing twice. ")
    settle("replay", 2, good, "zk:slot02:rejected:request_already_spent")
    for before, after in [("locked", "altered"), ("locked", "short"), ("locked", "long"), ("paid", "replay")]:
        require(all(report[before][k] == report[after][k] for k in ("main_hash", "balances", "escrow")),
                f"{after} changed state")
    require(report["paid"]["main_hash"] != report["locked"]["main_hash"], "unchanged hash")
    report.update(chain="regtest", example="FlashProve examples/stored (toy)",
                  addresses=addresses, winner=winner, policy=policy, policy_hash=policy_hash,
                  bundle_hash=good, request=request, cap=args.cap, charge=charge,
                  core=core.rpc("getnetworkinfo")["subversion"], fv_sha256=pin,
                  tl_sha256=digest(args.tl.read_bytes()), peers=[p.name for p in peers])
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--flashprove", type=Path, required=True)
    parser.add_argument("--tl", type=Path, required=True)
    parser.add_argument("--fv", type=Path)
    parser.add_argument("--fv-sha256")
    parser.add_argument("--bitcoin", default="bitcoind")
    parser.add_argument("--rates", type=int, nargs=2, default=[13, 10])
    parser.add_argument("--cap", type=int, default=15)
    parser.add_argument("--interactive", action="store_true", help="enter the price cap and step through settlement")
    parser.add_argument("--open", action="store_true", help="open the receipt in the default browser")
    parser.add_argument("--out", type=Path, default=Path("target/market"))
    args = parser.parse_args()
    args.tl = args.tl.resolve()
    args.fv = (args.fv or args.flashprove / "proved/out/fv").resolve()
    if not all(0 < v < 2**64 for v in [*args.rates, args.cap]):
        parser.error("rates and cap must be positive uint64 values")
    with tempfile.TemporaryDirectory(prefix="tl-market-") as tmp:
        work = Path(tmp)
        with regtest(args.bitcoin, work) as core:
            result = run(args, work, core)
    args.out.mkdir(parents=True, exist_ok=True)
    (args.out / "receipt.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf8", newline="\n")
    template = Path(__file__).with_suffix(".html").read_text(encoding="utf8")
    html = template.replace("__RECEIPT__", json.dumps(result).replace("<", r"\u003c"))
    page = args.out / "index.html"
    page.write_text(html, encoding="utf8", newline="\n")
    print(f"Paid {result['winner']} {result['charge']} TLUSD atoms. Receipt in {page}")
    if args.open:
        webbrowser.open(page.resolve().as_uri())


if __name__ == "__main__":
    main()
