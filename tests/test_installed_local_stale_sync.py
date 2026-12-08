"""Ordinary installed sync completes real local retired work without Python."""

import fcntl
import hashlib
import json
import os
import sqlite3
import subprocess
import sys
from contextlib import closing
from pathlib import Path

import pytest

from ai_memory.store import Store

pytestmark = pytest.mark.skipif(
    os.getenv("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires a paired installed Linux wheel",
)

SNAPSHOT = b"Synthetic previously approved Markdown.\n"
SHA = hashlib.sha256(SNAPSHOT).hexdigest()
TITLE = f"SEG-001-r1-{SHA[:16]}.md"


def seed(root, *, stage="pending"):
    root.mkdir(mode=0o700)
    db = root / "archive.sqlite"
    with Store(db) as store:
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("archive_instance_id", "ab" * 16)
        store.set_setting("receipt_key", "cd" * 32)
        store.set_setting("sync_preflight_errors", [{"reason": "timeout"}])
        workspace = store.workspace
        with store.connection:
            store.connection.execute(
                """INSERT INTO segments(id,state,revision,created_at,content_hash)
                   VALUES('SEG-001','retired',2,'2026-01-01T00:00:00Z','retired')"""
            )
            store.connection.execute(
                """INSERT INTO outbound_revisions(segment_id,revision,masking_policy,sha256,snapshot)
                   VALUES('SEG-001',1,3,?,?)""", (SHA, SNAPSHOT),
            )
            store.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES('SEG-001',1,?,?)",
                (TITLE, stage),
            )
    workspace.mkdir(mode=0o700, exist_ok=True)
    queue = workspace / "sync"
    queue.mkdir(mode=0o700, exist_ok=True)
    work = queue / TITLE
    work.write_bytes(SNAPSHOT)
    work.chmod(0o600)
    return db, work


@pytest.fixture
def invoke(tmp_path):
    tmp_path.chmod(0o700)
    bindir = Path(sys.executable).absolute().parent
    native, oracle = bindir / "ai-memory", bindir / "ai-memory-python"
    assert native.read_bytes()[:4] == b"\x7fELF"
    marker = tmp_path / "called-python"
    poison = tmp_path / "sentinel"
    poison.mkdir(mode=0o700)
    (poison / "sitecustomize.py").write_text(
        "import os\nfrom pathlib import Path\n"
        "Path(os.environ['TEST_SENTINEL']).write_text('entered')\nos._exit(79)\n"
    )
    env = {"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "LC_ALL": "C.UTF-8"}

    def run(db, *, portable=False):
        process = subprocess.run(
            [oracle if portable else native, "--db", str(db), "sync"],
            env=env if portable else {
                **env, "PYTHONPATH": str(poison), "TEST_SENTINEL": str(marker),
            },
            cwd=tmp_path, input=b"", capture_output=True, timeout=10,
        )
        return process, marker

    return run


def verify(db, *, stage, errors):
    with closing(sqlite3.connect(db)) as conn:
        assert conn.execute(
            """SELECT stage,attempts,failure_phase,new_source_id,prior_source_ids,old_source_ids
               FROM sync_jobs"""
        ).fetchall() == [(stage, 0, None, None, None, "[]")]
        assert conn.execute("SELECT sha256,snapshot FROM outbound_revisions").fetchall() == [(SHA, SNAPSHOT)]
        assert conn.execute("SELECT COUNT(*) FROM source_map").fetchone()[0] == 0
        assert conn.execute("SELECT COUNT(*) FROM source_receipts").fetchone()[0] == 0
        assert json.loads(conn.execute(
            "SELECT value FROM settings WHERE key='sync_preflight_errors'"
        ).fetchone()[0]) == errors


@pytest.mark.parametrize("initial", ["pending", "blocked", "superseded"])
def test_installed_stale_sync_writes_and_reopens_with_exact_python_parity(tmp_path, invoke, initial):
    db, work = seed(tmp_path / "native", stage=initial)
    old_db, old_work = seed(tmp_path / "oracle", stage=initial)
    observed, marker = invoke(db)
    expected, _ = invoke(old_db, portable=True)
    assert not marker.exists()
    assert observed.returncode == expected.returncode == 0, (observed.stdout, expected.stdout)
    assert observed.stdout == expected.stdout
    assert observed.stderr == expected.stderr == b""
    report = json.loads(observed.stdout)
    assert (report["completed"], report["deferred"], report["blocked"]) == (0, 0, [])
    assert report["status"]["sync_status"] == "no_sources"
    assert not work.exists() and not old_work.exists()
    verify(db, stage="superseded", errors=[])
    verify(old_db, stage="superseded", errors=[])
    with closing(sqlite3.connect(db)) as actual, closing(sqlite3.connect(old_db)) as oracle:
        assert list(actual.iterdump()) == list(oracle.iterdump())


@pytest.mark.parametrize("fault", ["symlink", "hardlink", "altered", "workdir-symlink", "busy"])
def test_installed_stale_sync_does_not_fall_back_or_remove_unowned_file(tmp_path, invoke, fault):
    db, work = seed(tmp_path / "native")
    other = tmp_path / "retained-copy"
    other.write_bytes(SNAPSHOT)
    other.chmod(0o600)
    lease = Path(f"{db}.sync.lock")
    if fault == "symlink":
        work.unlink()
        work.symlink_to(other)
    elif fault == "hardlink":
        work.unlink()
        work.hardlink_to(other)
    elif fault == "altered":
        work.write_bytes(b"different local bytes")
    elif fault == "workdir-symlink":
        sink = tmp_path / "other-sync"
        work.parent.rename(sink)
        work.parent.symlink_to(sink, target_is_directory=True)
    if fault == "busy":
        lease.touch(mode=0o600, exist_ok=True)
        with lease.open("r+b") as locked:
            fcntl.flock(locked, fcntl.LOCK_EX | fcntl.LOCK_NB)
            observed, marker = invoke(db)
    else:
        observed, marker = invoke(db)
    assert not marker.exists()
    assert observed.returncode == 1, observed.stdout
    assert json.loads(observed.stdout)["error"]["code"] == "operation_failed"
    assert other.read_bytes() == SNAPSHOT
    assert work.exists()
    verify(db, stage="pending", errors=[{"reason": "timeout"}])


def test_retired_job_with_dispatch_evidence_stays_outside_native_scope(tmp_path, invoke):
    db, work = seed(tmp_path / "native")
    with closing(sqlite3.connect(db)) as conn, conn:
        conn.execute("UPDATE sync_jobs SET prior_source_ids='[]'")
    observed, marker = invoke(db)
    assert observed.returncode == 79
    assert marker.read_text() == "entered"
    assert work.read_bytes() == SNAPSHOT
    with closing(sqlite3.connect(db)) as conn:
        assert conn.execute("SELECT stage,prior_source_ids FROM sync_jobs").fetchall() == [
            ("pending", "[]")
        ]


def add_retired(db, queue, *, segment, stage, file=True):
    title = f"{segment}-r1-{SHA[:16]}.md"
    with closing(sqlite3.connect(db)) as conn, conn:
        conn.execute(
            """INSERT INTO segments(id,state,revision,created_at,content_hash)
               VALUES(?,'retired',2,'2026-01-01T00:00:00Z','retired')""",
            (segment,),
        )
        conn.execute(
            """INSERT INTO outbound_revisions(segment_id,revision,masking_policy,sha256,snapshot)
               VALUES(?,1,3,?,?)""",
            (segment, SHA, SNAPSHOT),
        )
        conn.execute(
            "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,1,?,?)",
            (segment, title, stage),
        )
    work = queue / title
    if file:
        work.write_bytes(SNAPSHOT)
        work.chmod(0o600)
    return work


def test_installed_stale_batch_owns_whole_queue_without_python(tmp_path, invoke):
    db, first = seed(tmp_path / "native")
    oracle, old_first = seed(tmp_path / "oracle")

    def extend(archive, initial):
        queue = initial.parent
        return [
            initial,
            add_retired(archive, queue, segment="SEG-002", stage="blocked", file=False),
            add_retired(archive, queue, segment="SEG-003", stage="superseded"),
        ]

    actual_files = extend(db, first)
    expected_files = extend(oracle, old_first)
    expected, _ = invoke(oracle, portable=True)
    observed, marker = invoke(db)
    assert not marker.exists()
    assert observed.returncode == expected.returncode == 0, (observed.stdout, expected.stdout)
    assert observed.stdout == expected.stdout
    assert observed.stderr == expected.stderr == b""
    assert all(not item.exists() for item in actual_files + expected_files)
    with closing(sqlite3.connect(db)) as actual, closing(sqlite3.connect(oracle)) as legacy:
        assert actual.execute("SELECT stage FROM sync_jobs ORDER BY id").fetchall() == [
            ("superseded",), ("superseded",), ("superseded",),
        ]
        assert list(actual.iterdump()) == list(legacy.iterdump())


def test_installed_stale_batch_checks_all_files_before_commit(tmp_path, invoke):
    db, first = seed(tmp_path / "native")
    second = add_retired(db, first.parent, segment="SEG-002", stage="blocked")
    second.write_bytes(b"unexpected local file; keep the whole uncommitted batch")
    observed, marker = invoke(db)
    assert not marker.exists()
    assert observed.returncode == 1
    assert json.loads(observed.stdout)["error"]["code"] == "operation_failed"
    assert first.read_bytes() == SNAPSHOT
    assert second.read_bytes().startswith(b"unexpected local")
    with closing(sqlite3.connect(db)) as conn:
        assert conn.execute("SELECT stage FROM sync_jobs ORDER BY id").fetchall() == [
            ("pending",), ("blocked",),
        ]
        assert json.loads(conn.execute(
            "SELECT value FROM settings WHERE key='sync_preflight_errors'"
        ).fetchone()[0]) == [{"reason": "timeout"}]


@pytest.mark.parametrize("unsupported", ["possibly_sent", "too_many_jobs"])
def test_installed_stale_batch_does_not_partly_admit(tmp_path, invoke, unsupported):
    db, first = seed(tmp_path / "native")
    if unsupported == "possibly_sent":
        add_retired(db, first.parent, segment="SEG-002", stage="pending", file=False)
        with closing(sqlite3.connect(db)) as conn, conn:
            conn.execute("UPDATE sync_jobs SET prior_source_ids='[]' WHERE segment_id='SEG-002'")
    else:
        for index in range(2, 34):
            add_retired(db, first.parent, segment=f"SEG-{index:03d}", stage="pending", file=False)
    observed, marker = invoke(db)
    assert observed.returncode == 79
    assert marker.read_text() == "entered"
    assert first.read_bytes() == SNAPSHOT
    with closing(sqlite3.connect(db)) as conn:
        assert conn.execute(
            "SELECT count(*) FROM sync_jobs WHERE stage!='pending'"
        ).fetchone() == (0,)
