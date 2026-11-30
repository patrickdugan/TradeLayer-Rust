"""CRR-07: POSIX checkpoint crash experiment, synthetic state only.

Run directly with Python 3.10+. No wallet, signing, RPC or production integration.
The directory is private and trusted. The independent expected head is supplied
by the test harness; this file does not establish that trust anchor.
"""
import os
import struct
import subprocess
import sys
import tempfile
import unittest
from contextlib import contextmanager
from pathlib import Path

if os.name == "posix":
    import fcntl

# Fixed-width format: magic, synthetic test-domain code, generation, digest.
FORMAT = struct.Struct(">8sBQ32s")
MAGIC = b"CRR07v01"


def head(generation, marker, network=1):
    if network not in (1, 2):
        raise ValueError("test domains only")
    return FORMAT.pack(MAGIC, network, generation, bytes([marker]) * 32)


def validate(raw):
    magic, network, generation, digest = FORMAT.unpack(raw)
    if magic != MAGIC or network not in (1, 2):
        raise ValueError("invalid head")
    return network, generation, digest


def sync_dir(root):
    fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


@contextmanager
def owner(root):
    # Cooperating writers use the same persistent lock inode; never unlink it.
    with (root / "owner.lock").open("a+b") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def initialize(root, expected):
    validate(expected)
    with owner(root):
        if (root / "head").exists() or (root / "pending").exists():
            raise ValueError("existing checkpoint state")
        with (root / "head").open("xb") as stream:
            stream.write(expected)
            stream.flush()
            os.fsync(stream.fileno())
        sync_dir(root)


def reconcile_locked(root, expected):
    validate(expected)
    with (root / "head").open("rb") as stream:
        observed = stream.read(FORMAT.size + 1)
    if observed != expected:
        raise ValueError("independent head mismatch")
    # Only after an exact trust-anchor match, discard abandoned staging data.
    (root / "pending").unlink(missing_ok=True)
    sync_dir(root)
    return observed


def recover(root, expected):
    with owner(root):
        return reconcile_locked(root, expected)


def advance(root, expected, candidate, crash=None):
    old_network, old_generation, _ = validate(expected)
    network, generation, _ = validate(candidate)
    if network != old_network or generation != old_generation + 1:
        raise ValueError("invalid transition")
    with owner(root):
        reconcile_locked(root, expected)
        pending = root / "pending"
        with pending.open("xb") as stream:
            stream.write(candidate)
            stream.flush()
            os.fsync(stream.fileno())
        if crash == "file_synced":
            os._exit(77)
        os.replace(pending, root / "head")
        if crash == "renamed":
            os._exit(77)
        sync_dir(root)
        if crash == "dir_synced":
            os._exit(77)
        # On any exception or missing return, the caller must reconcile using
        # an independent expected head before making another transition.
        return candidate


@unittest.skipUnless(os.name == "posix", "POSIX file and lock semantics required")
class CheckpointTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.old = head(7, 0x21)
        self.new = head(8, 0x22)
        initialize(self.root, self.old)

    def crash(self, stage):
        result = subprocess.run(
            [sys.executable, str(Path(__file__).resolve()), "--crash", stage, str(self.root)],
            capture_output=True, timeout=10, check=False,
        )
        self.assertEqual(result.returncode, 77, result.stderr.decode())

    def test_file_synced_crash_retains_old_head(self):
        self.crash("file_synced")
        self.assertTrue((self.root / "pending").exists())
        with self.assertRaises(ValueError):
            recover(self.root, self.new)
        self.assertTrue((self.root / "pending").exists())
        self.assertEqual(recover(self.root, self.old), self.old)
        self.assertFalse((self.root / "pending").exists())
        self.assertEqual(advance(self.root, self.old, self.new), self.new)

    def test_renamed_crash_requires_new_anchor(self):
        self.crash("renamed")
        with self.assertRaises(ValueError):
            recover(self.root, self.old)
        self.assertEqual(recover(self.root, self.new), self.new)

    def test_synced_crash_requires_new_anchor(self):
        self.crash("dir_synced")
        with self.assertRaises(ValueError):
            recover(self.root, self.old)
        self.assertEqual(recover(self.root, self.new), self.new)

    def test_completed_transition_rejects_stale_writer(self):
        self.assertEqual(advance(self.root, self.old, self.new), self.new)
        with self.assertRaises(ValueError):
            advance(self.root, self.old, self.new)
        self.assertEqual(recover(self.root, self.new), self.new)

    def test_lock_blocks_second_owner(self):
        with owner(self.root):
            with self.assertRaises(BlockingIOError):
                recover(self.root, self.old)
        self.assertEqual(recover(self.root, self.old), self.old)

    def test_mutated_or_trailing_head_rejected(self):
        path = self.root / "head"
        for raw in (self.old[:-1], self.old + b"x", head(7, 0x23), head(7, 0x21, 2)):
            path.write_bytes(raw)
            with self.assertRaises(ValueError):
                recover(self.root, self.old)
        path.write_bytes(self.old)
        self.assertEqual(recover(self.root, self.old), self.old)

    def test_wrong_generation_or_network_rejected(self):
        for candidate in (head(7, 0x22), head(9, 0x22), head(8, 0x22, 2)):
            with self.assertRaises(ValueError):
                advance(self.root, self.old, candidate)
            self.assertEqual(recover(self.root, self.old), self.old)


if __name__ == "__main__":
    if len(sys.argv) == 4 and sys.argv[1] == "--crash":
        advance(Path(sys.argv[3]), head(7, 0x21), head(8, 0x22), crash=sys.argv[2])
        raise SystemExit("fault injection did not terminate the process")
    unittest.main()
