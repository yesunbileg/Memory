"""Flag-free native manual sync for synthetic unconfigured private archives."""
import fcntl
import json
import os
import sqlite3
import subprocess
import sys
from contextlib import closing
from pathlib import Path

import pytest

pytestmark = pytest.mark.skipif(
    os.getenv("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires a paired installed Linux wheel",
)


def test_installed_manual_sync_missing_configuration_without_python(tmp_path):
    bindir = Path(sys.executable).absolute().parent
    native, portable = bindir / "ai-memory", bindir / "ai-memory-python"
    assert native.read_bytes()[:4] == b"\x7fELF"
    tmp_path.chmod(0o700)
    archive = tmp_path / "private.sqlite"
    sentinel = tmp_path / "sentinel"
    sentinel.mkdir()
    marker = sentinel / "opened"
    (sentinel / "sitecustomize.py").write_text(
        "import os\nfrom pathlib import Path\n"
        "Path(os.environ['TEST_SENTINEL']).write_text('entered')\nos._exit(79)\n"
    )
    env = {"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "LC_ALL": "C.UTF-8"}
    poison = {**env, "PYTHONPATH": str(sentinel), "TEST_SENTINEL": str(marker)}

    def invoke(program, database, verb="sync", *, poisoned=False):
        return subprocess.run(
            [program, "--db", str(database), verb], env=poison if poisoned else env,
            cwd=tmp_path, input=b"", capture_output=True, timeout=10,
        )

    def equivalent(result, oracle, code):
        assert result.returncode == oracle.returncode == 1
        assert result.stderr == oracle.stderr == b""
        assert result.stdout == oracle.stdout
        assert json.loads(result.stdout)["error"]["code"] == code
        assert not marker.exists()

    missing = tmp_path / "not-created.sqlite"
    equivalent(
        invoke(native, missing, poisoned=True), invoke(portable, missing), "archive_not_found"
    )
    assert not missing.exists()
    assert not Path(f"{missing}.sync.lock").exists()
    assert invoke(native, archive, "init", poisoned=True).returncode == 0
    assert not marker.exists()
    lease = Path(f"{archive}.sync.lock")
    assert not lease.exists()

    before = archive.read_bytes()
    result = invoke(native, archive, poisoned=True)
    assert lease.is_file() and lease.stat().st_mode & 0o777 == 0o600
    assert archive.read_bytes() == before
    equivalent(result, invoke(portable, archive), "invalid_configuration")

    for raw in ("null", '""'):
        with closing(sqlite3.connect(archive)) as db, db:
            db.execute(
                "INSERT OR REPLACE INTO settings(key,value) VALUES ('notebook_id',?)", (raw,)
            )
        before = archive.read_bytes()
        equivalent(
            invoke(native, archive, poisoned=True), invoke(portable, archive), "invalid_configuration"
        )
        assert archive.read_bytes() == before

    def stays_compatible(target=archive):
        before = target.read_bytes() if target.exists() else None
        result = invoke(native, target, poisoned=True)
        assert (result.returncode, result.stdout, result.stderr) == (79, b"", b"")
        assert marker.read_text() == "entered"
        marker.unlink()
        assert (target.read_bytes() if target.exists() else None) == before

    with lease.open("r+b") as busy:
        fcntl.flock(busy, fcntl.LOCK_EX | fcntl.LOCK_NB)
        stays_compatible()
    with closing(sqlite3.connect(archive)) as db, db:
        db.execute("UPDATE settings SET value=? WHERE key='notebook_id'", ('"synthetic-binding"',))
    stays_compatible()
    with closing(sqlite3.connect(archive)) as db, db:
        db.execute("UPDATE settings SET value='null' WHERE key='notebook_id'")
        db.execute("CREATE INDEX test_noncanonical ON conversations(title)")
    stays_compatible()

    unrelated = tmp_path / "foreign.sqlite"
    with closing(sqlite3.connect(unrelated)) as db, db:
        db.execute("PRAGMA journal_mode=WAL")
        db.execute("CREATE TABLE foreign_data(value TEXT)")
    unrelated.chmod(0o600)
    stays_compatible(unrelated)
    assert not Path(f"{unrelated}.sync.lock").exists()

    fresh_bound = tmp_path / "fresh-bound.sqlite"
    assert invoke(native, fresh_bound, "init", poisoned=True).returncode == 0
    with closing(sqlite3.connect(fresh_bound)) as db, db:
        db.execute("INSERT INTO settings VALUES ('notebook_id',?)", ('"synthetic-binding"',))
    stays_compatible(fresh_bound)
    assert not Path(f"{fresh_bound}.sync.lock").exists()

    default_env = {**poison, "AI_MEMORY_DB": str(archive)}
    with closing(sqlite3.connect(archive)) as db, db:
        db.execute("DROP INDEX test_noncanonical")
    default_call = subprocess.run(
        [native, "sync"], env=default_env, cwd=tmp_path, input=b"",
        capture_output=True, timeout=10,
    )
    equivalent(default_call, invoke(portable, archive), "invalid_configuration")
