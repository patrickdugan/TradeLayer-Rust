"""Client measurement of a token-ID stream. No payments or authentication here."""
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
import json
import socket
import struct

# A token frame carries a zero-based position and a token ID.
# A final frame carries the next position and a reserved zero.
FRAME = struct.Struct(">cII")


def fingerprint(obj):
    return sha256(json.dumps(obj, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def receive(reader, limit, vocab_size):
    ids = []
    retries = 0
    while True:
        frame = reader.read(FRAME.size)
        if len(frame) != FRAME.size:
            raise ValueError("stream ended without complete final frame")
        tag, pos, token = FRAME.unpack(frame)
        if tag == b"E":
            if token or pos != len(ids) or not ids or reader.read(1):
                raise ValueError("invalid final frame")
            return ids, retries
        if tag != b"T" or pos > len(ids) or token >= vocab_size:
            raise ValueError("invalid frame, missing position or invalid token ID")
        if pos < len(ids):
            if ids[pos] != token:
                raise ValueError("conflicting token at repeated position")
            retries += 1
            if retries > limit:
                raise ValueError("retry limit exceeded")
        elif pos >= limit:
            raise ValueError("reply exceeds buyer limit")
        else:
            ids.append(token)


def deliver(tokens, order, *, retry_first=False):
    """One local connection per order. Count only what the receiving endpoint reads."""
    def read_client():
        with client.makefile("rb") as stream:
            return receive(stream, order["limit"], order["vocab_size"])

    server, client = socket.socketpair()
    with server, client, ThreadPoolExecutor(max_workers=1) as pool:
        client.settimeout(60)
        server.settimeout(60)
        result = pool.submit(read_client)
        sent = 0
        try:
            for token in tokens:
                frame = FRAME.pack(b"T", sent, token)
                server.sendall(frame)
                if retry_first and sent == 0:
                    server.sendall(frame)
                sent += 1
            server.sendall(FRAME.pack(b"E", sent, 0))
        finally:
            server.shutdown(socket.SHUT_WR)
        ids, retries = result.result()
    transcript = {"order": order, "reply": ids}
    return dict(received_ids=ids, received_count=len(ids), retransmissions=retries,
                transcript_sha256=fingerprint(transcript))


def reconcile(order, delivery, reply, verified_m):
    """Local relay condition, distinct from the Slot 0x02 consensus checks."""
    count = len(delivery["received_ids"])
    if (count != delivery["received_count"] or not 0 < count <= order["limit"]
            or count != verified_m or delivery["received_ids"] != reply
            or delivery["transcript_sha256"] != fingerprint({"order": order, "reply": reply})):
        raise ValueError("buyer transcript and verified reply disagree")
    return count * order["rate_per_token"]
