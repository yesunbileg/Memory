"""Rehearse offline installation, Rust selection and rollback via the installed CLI."""

import argparse
import hashlib
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

from ai_memory.archive_files import backup_archive
from ai_memory.store import Store


def _call(command, *, root, environment):
    result = subprocess.run(
        [str(arg) for arg in command],
        cwd=root,
        capture_output=True,
        env=environment,
        timeout=15,
        check=False,
    )
    if result.returncode or result.stderr:
        raise SystemExit("Runtime rehearsal process failed")
    return json.loads(result.stdout)


def _digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bundle", type=Path, required=True)
    parser.add_argument("--sha256", required=True)
    parser.add_argument("--commit", required=True)
    args = parser.parse_args()
    cli = Path(sys.executable).parent / "ai-memory"
    with tempfile.TemporaryDirectory(prefix="memory-ci-rust-") as temporary:
        root = Path(temporary).resolve()
        home = root / "home"
        home.mkdir(mode=0o700)
        env = {"PATH": os.defpath, "LC_ALL": "C.UTF-8", "HOME": str(home)}
        runtime = root / "runtime"
        database, snapshot = root / "synthetic.sqlite", root / "backup.sqlite"
        unused_db = root / "must-not-create.sqlite"
        with Store(database) as store:
            conversation_id = store.ingest(
                {
                    "platform": "chatgpt",
                    "external_id": "runtime-fixture",
                    "account": "local",
                    "messages": [
                        {
                            "native_id": "1",
                            "sequence": 1,
                            "role": "user",
                            "text": "Synthetic Ө 😀\r\n\0",
                        },
                        {
                            "native_id": "2",
                            "sequence": 2,
                            "role": "assistant",
                            "text": "Synthetic result",
                        },
                    ],
                }
            )
            expected = store.get_conversation(conversation_id)
            backup_archive(store, snapshot)
        normal = [cli, "--db", database, "show", conversation_id]
        if _call(normal, root=root, environment=env) != expected:
            raise SystemExit("Original CLI did not match the synthetic archive")
        before = _digest(database), _digest(snapshot)
        installed = _call(
            [
                cli,
                "--db",
                unused_db,
                "rust-runtime-install",
                "--bundle",
                args.bundle.absolute(),
                "--destination",
                runtime,
                "--sha256",
                args.sha256,
                "--commit",
                args.commit,
            ],
            root=root,
            environment=env,
        )
        catalog = runtime / "bin" / "memory-rust-catalog"
        receipt = runtime / "manifest.json"
        installed_bytes = _digest(catalog), _digest(receipt)
        counts = _call([catalog, "--snapshot", snapshot], root=root, environment=env)
        rust_page = _call(
            [
                cli,
                "--db",
                unused_db,
                "show",
                conversation_id,
                "--snapshot",
                snapshot,
                "--rust-bin",
                catalog,
                "--include-body",
            ],
            root=root,
            environment=env,
        )
        fields = ("id", "sequence", "role", "kind", "text")
        if (
            installed.get("commit") != args.commit
            or installed.get("archive_sha256") != args.sha256
            or counts
            != {
                "schema_version": 3,
                "conversations": 1,
                "messages": 2,
                "active_segments": 0,
                "mapped_sources": 0,
                "pending_jobs": 0,
            }
            or rust_page.get("includes_body") is not True
            or rust_page.get("next_after_sequence") is not None
            or rust_page.get("items")
            != [{key: row[key] for key in fields} for row in expected["messages"]]
            or _call(normal, root=root, environment=env) != expected
            or before != (_digest(database), _digest(snapshot))
            or installed_bytes != (_digest(catalog), _digest(receipt))
            or list(root.glob("backup.sqlite-*"))
            or unused_db.exists()
            or list(home.iterdir())
        ):
            raise SystemExit("Installed runtime or rollback did not preserve the synthetic archive")
        print(
            f"Verified offline install of {installed['installed_binaries']} binaries, "
            f"commit {installed['commit']}; CLI Rust selection and rollback preserved both archives"
        )


if __name__ == "__main__":
    main()
