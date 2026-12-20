"""Build the scalar FlashProve verifier for the stored Windows regtest demo only."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

REV = "c0b901329435f3060a9b98720529ef1d5575ae69"
SOURCES = "e53536e0349fe977feb68fba141edd2a6151630332629f05fcb509689ed36efb"


def build(fp, dest):
    if os.name != "nt":
        raise SystemExit("Use upstream proved/out/fv on Linux")
    def git(*args):
        return subprocess.check_output(["git", "-C", fp, *args], text=True).strip()
    if git("rev-parse", "HEAD") != REV or git("status", "--porcelain", "--", "proved/src",
            "proved/bin", "third_party", "proved/flags", "proved/FV/Sources.lean"):
        raise SystemExit("Expected clean pinned FlashProve sources")
    proved = fp / "proved"
    if SOURCES not in (proved / "FV/Sources.lean").read_text(encoding="utf8"):
        raise SystemExit("Wrong FV source revision")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        shutil.copytree(proved / "src", root / "src")
        for path in (fp / "third_party").glob("*/proved_*.rs"):
            shutil.copyfile(path, root / "src" / path.name.removeprefix("proved_"))
        main = (proved / "bin/main.rs").read_text(encoding="utf8")
        old = "std::os::unix::fs::FileExt::read_exact_at(&std::fs::File::open(path)?, to, from)"
        if main.count(old) != 1:
            raise SystemExit("Unexpected host file reader")
        (root / "main.rs").write_text(main.replace(old, """use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(path)?;
        file.seek(SeekFrom::Start(from))?;
        file.read_exact(to)"""), encoding="utf8")
        flags = (proved / "flags").read_text().split() + ["-Copt-level=3"]
        subprocess.run(["rustc", "src/lib.rs", "--crate-name", "fv", "--crate-type", "rlib",
                        *flags, "-o", "libfv.rlib"], cwd=root, check=True)
        # The CLI uses the unstable cfg_overflow_checks assertion. Keep it enabled.
        env = dict(os.environ, FV_SOURCES=SOURCES, FV_BUILD="fv Windows scalar regtest build",
                   RUSTC_BOOTSTRAP="fv_host")
        subprocess.run(["rustc", "main.rs", "--crate-name", "fv_host", "--extern", "fv=libfv.rlib",
                        *flags, "-o", str(dest.resolve())], cwd=root, env=env, check=True)


if __name__ == "__main__":
    build(Path(sys.argv[1]).resolve(), Path(sys.argv[2]))
