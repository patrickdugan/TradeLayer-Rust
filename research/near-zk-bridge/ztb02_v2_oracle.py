"""Independent Python stdlib oracle for Statement ABI v2 (`TLSTMT02` / `TLBRDG02`)
and 34-element Nova V2 public input vector (`NOVA_STATEMENT_V2.md` §2).

Preserves `ztb02_oracle.py` and `ztb02_vector.json` (`TLSTMT01`) untouched.
"""
import hashlib
import json
import struct
import sys


def H(*parts: bytes) -> bytes:
    return hashlib.sha256(b"".join(parts)).digest()


def tagged(tag: str, *parts: bytes) -> bytes:
    return H(tag.encode("ascii"), b"\x00", *parts)


def named(tag: str, account: str) -> bytes:
    a = account.encode("ascii")
    return tagged(tag, struct.pack("<B", len(a)), a)


def h(n: int) -> bytes:
    return bytes([n]) * 32


def digest_to_be_limbs(d: bytes) -> list[int]:
    assert len(d) == 32
    return [int.from_bytes(d[0:16], "big"), int.from_bytes(d[16:32], "big")]


def u128_scalar(n: int) -> bytes:
    return n.to_bytes(16, "little") + b"\x00" * 16


def u64_scalar(n: int) -> bytes:
    return struct.pack("<Q", n) + b"\x00" * 24


def digest_to_scalars(d: bytes) -> list[bytes]:
    hi, lo = digest_to_be_limbs(d)
    return [u128_scalar(hi), u128_scalar(lo)]


def encode_tlstmt02(
    *,
    domain: bytes,
    program: bytes,
    prev_program: bytes,
    key: bytes,
    previous_root: bytes,
    next_root: bytes,
    parent_block: bytes,
    tip_block: bytes,
    near_final_block: bytes,
    lc_epoch_id: bytes,
    lc_bp_hash: bytes,
    nullifier_root_in: bytes,
    nullifier_root_out: bytes,
    deposit_root: bytes,
    exit_root: bytes,
    epoch: int,
    verifier_epoch: int,
    lc_height: int,
    first_height: int,
    last_height: int,
    deposit_count: int,
    exit_count: int,
    deposited: int,
    minted: int,
    burned: int,
    paid: int,
) -> bytes:
    digests = [
        domain,
        program,
        prev_program,
        key,
        previous_root,
        next_root,
        parent_block,
        tip_block,
        near_final_block,
        lc_epoch_id,
        lc_bp_hash,
        nullifier_root_in,
        nullifier_root_out,
        deposit_root,
        exit_root,
    ]
    assert all(len(x) == 32 for x in digests)
    assert epoch >= 1 and verifier_epoch >= 1
    assert program != b"\x00" * 32
    assert (verifier_epoch == 1) == (prev_program == b"\x00" * 32)
    assert prev_program != program
    assert previous_root != next_root
    assert first_height <= last_height
    assert deposited >= minted >= burned >= paid >= 0
    wire = (
        b"TLSTMT02"
        + b"".join(digests)
        + struct.pack(
            "<11Q",
            epoch,
            verifier_epoch,
            lc_height,
            first_height,
            last_height,
            deposit_count,
            exit_count,
            deposited,
            minted,
            burned,
            paid,
        )
    )
    assert len(wire) == 576
    return wire


def compute_golden() -> dict:
    domain = tagged(
        "TLBRIDGE/DOMAIN/V1",
        h(1),
        h(2),
        h(3),
        h(4),
        named("TLBRIDGE/TOKEN/V1", "usdc.testnet"),
        named("TLBRIDGE/VAULT/V1", "bridge.testnet"),
        struct.pack("<I", 77),
    )
    assert domain.hex() == "76dcd42c7d41733b0f6f0fbbef7ec8489d634e0e12fab06ef5aeb701567fa99a"

    # Golden vector 1: verifier_epoch == 1 (prev_program == 0^32)
    wire_v1 = encode_tlstmt02(
        domain=domain,
        program=h(5),
        prev_program=h(0),
        key=h(6),
        previous_root=h(7),
        next_root=h(8),
        parent_block=h(9),
        tip_block=h(10),
        near_final_block=h(11),
        lc_epoch_id=h(12),
        lc_bp_hash=h(13),
        nullifier_root_in=h(14),
        nullifier_root_out=h(15),
        deposit_root=h(16),
        exit_root=h(17),
        epoch=1,
        verifier_epoch=1,
        lc_height=123456,
        first_height=100,
        last_height=107,
        deposit_count=2,
        exit_count=1,
        deposited=10_000_000,
        minted=10_000_000,
        burned=2_000_000,
        paid=1_500_000,
    )
    digest_v1 = H(wire_v1)
    packet_v1 = b"TLBRDG02" + digest_v1
    assert len(packet_v1) == 40
    limbs_v1 = [str(x) for x in digest_to_be_limbs(digest_v1)]

    # Golden vector 2: verifier_epoch == 2 (prev_program == h(5), program == h(19))
    wire_v2 = encode_tlstmt02(
        domain=domain,
        program=h(19),
        prev_program=h(5),
        key=h(6),
        previous_root=h(8),
        next_root=h(20),
        parent_block=h(10),
        tip_block=h(21),
        near_final_block=h(22),
        lc_epoch_id=h(23),
        lc_bp_hash=h(24),
        nullifier_root_in=h(15),
        nullifier_root_out=h(25),
        deposit_root=h(26),
        exit_root=h(27),
        epoch=2,
        verifier_epoch=2,
        lc_height=124000,
        first_height=108,
        last_height=115,
        deposit_count=3,
        exit_count=2,
        deposited=15_000_000,
        minted=15_000_000,
        burned=4_000_000,
        paid=3_000_000,
    )
    digest_v2 = H(wire_v2)
    packet_v2 = b"TLBRDG02" + digest_v2

    # Golden vector 3: Nova V2 34-element public inputs (arity 17, z0 || zn)
    binding = bytes([0x11] * 32)
    list_empty = tagged("TLBRIDGE/DEPOSIT-LIST-EMPTY/V1")
    inputs = (
        [binding]
        + digest_to_scalars(domain)
        + digest_to_scalars(h(0x21))
        + digest_to_scalars(h(0x23))
        + digest_to_scalars(h(0x25))
        + [u64_scalar(120000)]
        + digest_to_scalars(h(14))
        + [u64_scalar(0), u64_scalar(0)]
        + digest_to_scalars(list_empty)
        + [u64_scalar(2)]
        + [binding]
        + digest_to_scalars(domain)
        + digest_to_scalars(h(0x22))
        + digest_to_scalars(h(0x24))
        + digest_to_scalars(h(0x26))
        + [u64_scalar(123456)]
        + digest_to_scalars(h(15))
        + [u64_scalar(2), u64_scalar(10_000_000)]
        + digest_to_scalars(h(0x27))
        + [u64_scalar(2)]
    )
    assert len(inputs) == 34
    nova_inputs_hash = H(
        b"TradeLayer/ZkPublicInputs/v1/",
        struct.pack(">I", len(inputs)),
        *inputs,
    )
    z0_pin_indices = [1, 2, 3, 4, 5, 6, 7, 8, 9, 16]
    z0_pins = [{"index": i, "value": inputs[i].hex()} for i in z0_pin_indices]

    # Golden vector 4: depth-16 exit root with 1 exit
    exit_id = tagged("TLBRIDGE/EXIT-ID/V1", domain, h(0x33))
    e_leaf = tagged(
        "TLBRIDGE/EXIT-LEAF/V1",
        domain,
        exit_id,
        named("TLBRIDGE/NEAR-DEST/V1", "alice.testnet"),
        struct.pack("<Q", 2_000_000),
    )
    e_empty = tagged("TLBRIDGE/EXIT-EMPTY/V1")
    e_cur = e_leaf
    for _ in range(16):
        e_cur = tagged("TLBRIDGE/EXIT-NODE/V1", e_cur, e_empty)
        e_empty = tagged("TLBRIDGE/EXIT-NODE/V1", e_empty, e_empty)
    exit_root = tagged("TLBRIDGE/EXIT-ROOT/V1", struct.pack("<Q", 1), e_cur)

    return {
        "domain": domain.hex(),
        "tlstmt02_len": len(wire_v1),
        "tlstmt02_v1_digest": digest_v1.hex(),
        "tlbrdg02_v1_packet": packet_v1.hex(),
        "tlstmt02_v1_limbs": limbs_v1,
        "tlstmt02_v2_digest": digest_v2.hex(),
        "tlbrdg02_v2_packet": packet_v2.hex(),
        "deposit_list_acc_empty": list_empty.hex(),
        "nova_v2_public_inputs_hash": nova_inputs_hash.hex(),
        "nova_v2_z0_pins_count": len(z0_pins),
        "exit_root_1": exit_root.hex(),
    }


EXPECTED_GOLDEN = {
    "domain": "76dcd42c7d41733b0f6f0fbbef7ec8489d634e0e12fab06ef5aeb701567fa99a",
    "tlstmt02_len": 576,
    "tlstmt02_v1_digest": "5ddbd06800d69699e55adf8d7d9a0e311b9ae815936fa635e1ff6267ff218497",
    "tlbrdg02_v1_packet": "544c4252444730325ddbd06800d69699e55adf8d7d9a0e311b9ae815936fa635e1ff6267ff218497",
    "tlstmt02_v1_limbs": [
        "124759543601202185780890098008120233521",
        "36693476830855824126799316474033964183",
    ],
    "tlstmt02_v2_digest": "5af8ccc7c97c6e105404f86ff55b61956e0e195e262b6470a742a817377453e2",
    "tlbrdg02_v2_packet": "544c4252444730325af8ccc7c97c6e105404f86ff55b61956e0e195e262b6470a742a817377453e2",
    "deposit_list_acc_empty": "fc733da4ebeadeada7748ce8755fe930863833297ade79eb9158ed546b23cb67",
    "nova_v2_public_inputs_hash": "92a1335f6213592a6b6129d9ea3706493f2439961f5be32cfa87868f3f864976",
    "nova_v2_z0_pins_count": 10,
    "exit_root_1": "d6e43793913071647d128f85324b706a69ac6c0810ae1a84316e9cc25be9931f",
}


def main() -> int:
    golden = compute_golden()
    assert golden == EXPECTED_GOLDEN, f"mismatch:\n{golden}\n!=\n{EXPECTED_GOLDEN}"
    print(json.dumps(golden, indent=2))
    print("independent Python TLSTMT02/NovaV2 oracle: PASS")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
