"""Quoted current-home snapshots should not start the Python frontend."""

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.archive_files import backup_archive
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1",
    reason="run in the installed Rust-first Linux wheel",
)
def test_installed_masking_migration_plan_quoted_home_uses_native_reader(tmp_path):
    bindir = Path(sys.executable).absolute().parent
    native = tmp_path / "native"
    native.mkdir(mode=0o700)
    for name in ("ai-memory", "memory-rust-mcp-isolated"):
        shutil.copyfile(bindir / name, native / name)
        (native / name).chmod(0o700)
    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    snapshot = home / "closed.sqlite"
    with Store(tmp_path / "donor.sqlite") as store:
        store.ingest(conversation(title="Synthetic home preview"))
        builder = SegmentBuilder(store)
        builder.build()
        SyncEngine(store, builder, None, tmp_path / "sync")._enqueue()
        backup_archive(store, snapshot)
    before = snapshot.read_bytes()
    ignored = tmp_path / "must-not-open" / "unused.sqlite"
    result = subprocess.run(
        [
            native / "ai-memory",
            "--db",
            ignored,
            "masking-migration-plan",
            "--snapshot",
            "~/./closed.sqlite/",
        ],
        cwd=tmp_path,
        env={"HOME": str(home)},
        capture_output=True,
        check=False,
        timeout=8,
    )
    assert result.returncode == 0 and result.stderr == b""
    assert json.loads(result.stdout) == {
        "scope": "local_snapshot_only",
        "applied": False,
        "remote_verified": False,
        "candidate_jobs": 1,
        "blocked": [],
    }
    assert snapshot.read_bytes() == before
    assert list(home.iterdir()) == [snapshot]
    assert not ignored.parent.exists()
