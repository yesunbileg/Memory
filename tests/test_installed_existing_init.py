"""Existing option-free init uses the paired wheel's native read-only path."""

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

from ai_memory.store import Store


@pytest.mark.skipif(
    os.getenv("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the native paired wheel",
)
@pytest.mark.parametrize("bound", [False, True])
def test_existing_init_is_native_without_mutating_archive(tmp_path, bound):
    tmp_path.chmod(0o700)
    archive = tmp_path / "archive.sqlite"
    with Store(archive) as store:
        store.archive_instance_id()
        if bound:
            store.set_setting("notebook_id", "synthetic-notebook")
        store.ingest({
            "platform": "codex", "external_id": "fixture", "title": "Synthetic",
            "messages": [{"sequence": 1, "native_id": "one", "role": "user", "text": "Fixture"}],
        })

    installed = Path(sys.executable).absolute().parent
    command = tmp_path / "ai-memory"
    shutil.copy2(installed / "ai-memory", command)
    shim = tmp_path / "ai-memory-python"
    shim.write_text("#!/bin/sh\nprintf 'fixture: compatibility\n' >&2\nexit 72\n")
    shim.chmod(0o700)
    env = {"HOME": str(tmp_path), "PATH": os.defpath, "LC_ALL": "C.UTF-8",
           "AI_MEMORY_DB": str(archive)}

    def run(executable, *args):
        return subprocess.run([executable, *args], env=env, cwd=tmp_path,
                              capture_output=True, timeout=10, check=False)

    with Store(archive, existing=True) as store:
        store.connection.execute("BEGIN")
        store.connection.execute("SELECT count(*) FROM conversations").fetchone()
        expected = run(installed / "ai-memory-python", "init")
        assert expected.returncode == 0 and not expected.stderr
        assert json.loads(expected.stdout)["messages"] == 1
        wal = Path(f"{archive}-wal")
        original = archive.read_bytes(), wal.read_bytes()
        for args in (("init",), ("--db", str(archive), "init"), (f"--db={archive}", "init")):
            observed = run(command, *args)
            assert (observed.returncode, observed.stdout, observed.stderr) == (0, expected.stdout, b"")
        assert (archive.read_bytes(), wal.read_bytes()) == original
        store.connection.rollback()
    # An explicit mutation never enters the read-only shortcut.
    result = run(command, "init", "--notebook-id", "replacement")
    assert result.returncode == 72 and b"fixture: compatibility" in result.stderr
    with Store(archive, existing=True) as store:
        assert store.get_setting("notebook_id") == ("synthetic-notebook" if bound else None)
