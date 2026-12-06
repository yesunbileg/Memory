"""One exact indexed Codex Stop, with real SQLite read-only donor boundaries."""

import argparse
import json
import os
import shutil
import sqlite3
import subprocess
import tempfile
from contextlib import closing
from pathlib import Path

from check_isolated_bound_append import snapshot
from check_private_codex_first_rollout import ORIGINAL

DB = Path("data/conversations.sqlite")
ID = ORIGINAL[0]["payload"]["id"]
OPEN = "Selected closed-index title Монгол 🦀"
WAL = "Committed WAL-only title"
MODEL = "Indexed model Монгол"
OTHER = "DO NOT MATERIALIZE UNRELATED SESSION"


def main(native, portable):
    from ai_memory.store import Store

    with tempfile.TemporaryDirectory(prefix="memory-indexed-hook-wheel-") as directory:
        root = Path(directory)
        trap = root / "trap"
        trap.mkdir()
        hit = root / "python-child"
        (trap / "sitecustomize.py").write_text(
            "import os, pathlib\n" + f"pathlib.Path({str(hit)!r}).touch()\n" + "os._exit(77)\n"
        )
        env = {k: v for k, v in os.environ.items() if k not in {"PYTHONPATH", "AI_MEMORY_DB"}}
        native_only = {**env, "PYTHONPATH": str(trap), "PATH": str(root / "no-node")}

        def run(command, cwd, source, no_python=False):
            data = {
                "hook_event_name": "Stop",
                "session_id": ID,
                "transcript_path": str(source),
                "last_assistant_message": OTHER,
            }
            child = subprocess.run(
                [command, "hook", "codex"],
                cwd=cwd,
                env=native_only if no_python else env,
                input=json.dumps(data).encode(),
                capture_output=True,
                timeout=20,
            )
            return child.returncode, child.stdout, child.stderr

        def archives(label):
            a, b = root / (label + "-rust"), root / (label + "-python")
            for folder in (a, b):
                (folder / "data").mkdir(mode=0o700, parents=True)
            with Store(a / DB) as owner:
                owner.archive_instance_id()
                owner.set_setting("notebook_id", "synthetic-local-only")
                owner.set_setting("tui_auto_sync", False)
            shutil.copyfile(a / DB, b / DB)
            (b / DB).chmod(0o600)
            return a, b

        def rollout(home, layout):
            day = home / layout
            day.mkdir(mode=0o700, parents=True)
            for part in (day, *day.parents):
                if part == root:
                    break
                part.chmod(0o700)
            source = day / "rollout-2026-01-01-synthetic.jsonl"
            source.write_text(
                "".join(json.dumps(row, ensure_ascii=False) + "\n" for row in ORIGINAL)
            )
            source.chmod(0o600)
            # If a sibling directory/session were scanned, the non-file trap
            # and unrelated hidden data must not influence this selected row.
            (day / "rollout-unrelated.jsonl").write_text(OTHER)
            return source

        def index(path, title, *, indexed=True):
            key = "PRIMARY KEY" if indexed else ""
            with closing(sqlite3.connect(path)) as connection, connection:
                connection.execute(f"CREATE TABLE threads(id TEXT {key},title TEXT,model TEXT)")
                connection.execute("INSERT INTO threads VALUES(?,?,?)", (ID, title, MODEL))
                connection.execute(
                    "INSERT INTO threads VALUES ('unrelated',CAST(x'FFFF' AS TEXT),?)", (OTHER,)
                )
            path.chmod(0o600)

        def expect(location, title):
            with Store(location / DB, existing=True) as store:
                cid, actual_title = store.connection.execute(
                    "SELECT id,title FROM conversations"
                ).fetchone()
                assert actual_title == title and MODEL in store.get_conversation(cid)["models"]
            assert OTHER not in repr(snapshot(location / DB))

        for label, layout in (
            ("dailies", "sessions/2026/01/01"),
            ("archives", "archived_sessions"),
        ):
            home = root / (label + " source # %")
            source = rollout(home, layout)
            index(home / "state_5.sqlite", "Lower priority index")
            index(home / "state_12.sqlite", OPEN)
            a, b = archives(label)
            for _ in range(2):
                assert run(native, a, source, no_python=True) == (0, b"", b"") and not hit.exists()
                assert run(portable, b, source) == (0, b"", b"")
                expect(a, OPEN)
                assert snapshot(a / DB) == snapshot(b / DB)
            assert list(home.glob("state_*.sqlite-*")) == []

        home = root / "without-point-index"
        source = rollout(home, "sessions/2026/01/01")
        index(home / "state_12.sqlite", OPEN, indexed=False)
        a, b = archives("table-scan")
        before = snapshot(a / DB)
        assert run(native, a, source, no_python=True) == (77, b"", b"") and hit.exists()
        assert snapshot(a / DB) == before
        hit.unlink()
        assert run(native, a, source) == (0, b"", b"") == run(portable, b, source)
        assert snapshot(a / DB) == snapshot(b / DB)

        # This is why live Codex index files cannot be treated as immutable:
        # Python must see the committed title from WAL, not the stale header image.
        home = root / "active-index"
        source = rollout(home, "sessions/2026/01/01")
        path = home / "state_12.sqlite"
        index(path, OPEN)
        a, b = archives("wal")
        with closing(sqlite3.connect(path)) as state:
            assert state.execute("PRAGMA journal_mode=WAL").fetchone() == ("wal",)
            state.execute("PRAGMA wal_autocheckpoint=0")
            state.execute("UPDATE threads SET title=? WHERE id=?", (WAL, ID))
            state.commit()
            assert Path(str(path) + "-wal").stat().st_size > 0
            before = snapshot(a / DB)
            assert run(native, a, source, no_python=True) == (77, b"", b"") and hit.exists()
            assert snapshot(a / DB) == before
            hit.unlink()
            assert run(native, a, source) == (0, b"", b"") == run(portable, b, source)
            expect(a, WAL)
            assert snapshot(a / DB) == snapshot(b / DB)
        print("WHEEL_INDEXED_CODEX_LIFECYCLE_PASS", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("native", type=Path)
    parser.add_argument("portable", type=Path)
    args = parser.parse_args()
    main(args.native.resolve(strict=True), args.portable.resolve(strict=True))
