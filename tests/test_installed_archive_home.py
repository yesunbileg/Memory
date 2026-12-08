"""Backup and restore a private synthetic archive using quoted current-home paths."""

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.store import Store


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1" or os.geteuid() == 0,
    reason="requires the installed Rust-first Linux wheel under a non-root account",
)
def test_installed_backup_restore_quoted_home(tmp_path):
    bindir = Path(sys.executable).absolute().parent
    native = tmp_path / "native"
    native.mkdir(mode=0o700)
    for name in ("ai-memory", "memory-rust-mcp-isolated"):
        shutil.copyfile(bindir / name, native / name)
        (native / name).chmod(0o700)
    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    db = home / "source.sqlite"
    backup = home / "portable.sqlite"
    restored = home / "restored.sqlite"
    with Store(db) as store:
        key = store.ingest(conversation(title="Synthetic private archive"))
        store.set_setting("notebook_id", "synthetic-notebook")
    original = db.read_bytes()

    def run(*args):
        return subprocess.run(
            [native / "ai-memory", *args],
            cwd=tmp_path,
            env={"HOME": str(home)},
            capture_output=True,
            check=False,
            timeout=10,
        )

    saved = run("--db", "~/source.sqlite", "backup", "~/./portable.sqlite")
    assert saved.returncode == 0, saved.stderr
    assert saved.stderr == b""
    assert json.loads(saved.stdout) == {"backup": str(backup), "schema": 3}
    assert backup.stat().st_mode & 0o777 == 0o600
    assert db.with_suffix(".sqlite.sync.lock").stat().st_mode & 0o777 == 0o600
    assert db.read_bytes() == original
    snapshot = backup.read_bytes()
    blocked = run("--db", "~/source.sqlite", "backup", "~/portable.sqlite")
    assert blocked.returncode == 1
    assert backup.read_bytes() == snapshot

    opened = run("--db=~/restored.sqlite", "restore", "~//portable.sqlite")
    assert opened.returncode == 0, opened.stderr
    assert opened.stderr == b""
    assert json.loads(opened.stdout)["restored"] == str(restored)
    assert restored.stat().st_mode & 0o777 == 0o600
    reused = run("--db=~/restored.sqlite", "restore", "~/portable.sqlite")
    assert reused.returncode == 1
    assert backup.read_bytes() == snapshot

    with Store(restored, existing=True) as detached:
        assert detached.get_conversation(key)["title"] == "Synthetic private archive"
        assert detached.get_setting("notebook_id") is None
        assert detached.connection.execute("SELECT count(*) FROM sync_jobs").fetchone()[0] == 0
    assert not list(home.glob(".memory-rust-*"))
