"""Rehearse offline installation and run the installed catalog on fresh synthetic data."""

import argparse
import json
import os
import subprocess
import tempfile
from pathlib import Path

from ai_memory.archive_files import backup_archive
from ai_memory.rust_runtime_install import install_runtime_bundle
from ai_memory.store import Store


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bundle", type=Path, required=True)
    parser.add_argument("--sha256", required=True)
    parser.add_argument("--commit", required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="memory-ci-rust-") as temporary:
        root = Path(temporary).resolve()
        runtime = root / "runtime"
        installed = install_runtime_bundle(
            args.bundle, runtime, expected_sha256=args.sha256, expected_commit=args.commit
        )
        snapshot = root / "backup.sqlite"
        with Store(root / "synthetic.sqlite") as store:
            backup_archive(store, snapshot)
        before = snapshot.read_bytes()
        checked = subprocess.run(
            [str(runtime / "bin" / "memory-rust-catalog"), "--snapshot", str(snapshot)],
            check=True,
            capture_output=True,
            env={"PATH": os.defpath, "LC_ALL": "C"},
            timeout=5,
        )
        if (
            checked.stderr
            or json.loads(checked.stdout)
            != {
                "schema_version": 3,
                "conversations": 0,
                "messages": 0,
                "active_segments": 0,
                "mapped_sources": 0,
                "pending_jobs": 0,
            }
            or before != snapshot.read_bytes()
            or list(root.glob("backup.sqlite-*"))
        ):
            raise SystemExit("Installed runtime did not preserve the synthetic backup")
        print(
            f"Verified offline install of {len(installed.binaries)} binaries, commit {installed.commit}"
        )


if __name__ == "__main__":
    main()
