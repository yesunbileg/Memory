"""Differential CLI status checks using only authored, disposable archives."""

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

from ai_memory.archive_files import backup_archive
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store

ROOT = Path(__file__).resolve().parents[1]
SCOPE_UNPORTED = (
    b'{"error": {"code": "native_status_scope_unported", '
    b'"message": "This archive configuration is not yet supported by native status."}}\n'
)


@pytest.fixture
def native():
    binary = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not binary:
        pytest.skip("Set AI_MEMORY_RUST_NATIVE_TEST_BIN to the compiled CLI")
    return Path(binary)


def oracle(path):
    # Bypass the installed frontend so this stays a real Python oracle after
    # native dispatch is enabled.
    return subprocess.run(
        [
            sys.executable,
            "-c",
            "from ai_memory.cli import main; raise SystemExit(main())",
            "--db",
            str(path),
            "status",
        ],
        env={**os.environ, "PYTHONPATH": str(ROOT / "src")},
        cwd=path.parent,
        capture_output=True,
        timeout=15,
        check=False,
    )


def candidate(native, path, mode="--snapshot"):
    return subprocess.run(
        [str(native), mode, str(path), "status"],
        env={"PATH": os.defpath},
        cwd=path.parent,
        capture_output=True,
        timeout=15,
        check=False,
    )


def result(process):
    return process.returncode, process.stdout, process.stderr


def authored(store, state):
    packet = {
        "platform": "chatgpt",
        "account": "SYNTHETIC_PRIVATE_ACCOUNT",
        "external_id": "dot:" + "a" * 64 + "~" + "b" * 32,
        "messages": [
            {
                "native_id": "fixture",
                "sequence": 1,
                "role": "user",
                "text": "SYNTHETIC_PRIVATE_TEXT 🐎",
            },
        ],
    }
    if state in {"dot", "mixed"}:
        store.ingest(packet)
    if state in {"local", "mixed", "retry"}:
        store.ingest({**packet, "external_id": "ordinary"})
    if state == "retry":
        SegmentBuilder(store).build()
        segment, revision = store.connection.execute("SELECT id,revision FROM segments").fetchone()
        sha = store.save_outbound(segment, revision, "# Synthetic retry snapshot\n")
        store.connection.execute(
            """INSERT INTO sync_jobs(segment_id,revision,title,stage,error,attempts,next_attempt)
            VALUES(?,?,?,'blocked','SYNTHETIC_PRIVATE_ERROR',2,1e-7)""",
            (segment, revision, f"{segment}-r{revision}-{sha[:16]}.md"),
        )
        store.connection.execute("INSERT INTO checkpoints VALUES('capture-conflict:test','{}')")
        store.connection.commit()
    if state == "diagnostics":
        store.set_setting(
            "sync_preflight_errors",
            [
                "SYNTHETIC_PRIVATE_SCALAR",
                {"reason": "timeout", "path": "SYNTHETIC_PRIVATE_PATH"},
                {"reason": "SYNTHETIC_PRIVATE_ERROR"},
                {},
            ],
        )


@pytest.mark.parametrize("state", ["empty", "dot", "local", "mixed", "retry", "diagnostics"])
@pytest.mark.parametrize("notebook_bound", [False, True])
def test_detached_status_matches_ordinary_python_bytes(native, tmp_path, state, notebook_bound):
    snapshot = tmp_path / "snapshot.sqlite"
    reference = tmp_path / "reference.sqlite"
    with Store(tmp_path / "owner.sqlite") as owner:
        authored(owner, state)
        if notebook_bound:
            owner.set_setting("notebook_id", "SYNTHETIC_PRIVATE_NOTEBOOK")
            owner.set_setting("storage_path", str(tmp_path / "SYNTHETIC_PRIVATE_TOKEN_FILE"))
            owner.set_setting("notebook_identity", {"account": "SYNTHETIC_PRIVATE_ACCOUNT"})
        backup_archive(owner, snapshot)
    shutil.copyfile(snapshot, reference)
    before = snapshot.read_bytes(), snapshot.stat().st_mode
    python = oracle(reference)
    assert python.returncode == 0, python.stdout + python.stderr
    actual = candidate(native, snapshot)
    assert result(actual) == result(python)
    assert json.loads(actual.stdout)["notebook_configured"] is notebook_bound
    assert b"SYNTHETIC_PRIVATE" not in actual.stdout
    assert (snapshot.read_bytes(), snapshot.stat().st_mode) == before
    assert not list(tmp_path.glob("snapshot.sqlite-*"))


def test_missing_status_preserves_stdout_stderr_and_exit(native, tmp_path):
    absent = tmp_path / "absent.sqlite"
    python = oracle(absent)
    assert python.returncode == 1
    assert result(candidate(native, absent)) == result(python)
    assert result(candidate(native, absent, "--db")) == result(python)
    assert not absent.exists()


@pytest.mark.parametrize(
    ("setting", "value", "scope_unported"),
    [
        ("docs_web_session", "background", True),
        ("docs_web_session", 7, True),
        ("notebook_id", {"SYNTHETIC_PRIVATE_VALUE": True}, False),
        ("notebook_id", "invalid notebook!", False),
        ("docs_web_session", "SYNTHETIC_PRIVATE_VALUE", False),
        ("import_failures", "SYNTHETIC_PRIVATE_VALUE", False),
    ],
)
def test_detached_status_refuses_unproved_fields_without_exposing_content(
    native, tmp_path, setting, value, scope_unported
):
    snapshot = tmp_path / "snapshot.sqlite"
    with Store(tmp_path / "owner.sqlite") as owner:
        owner.set_setting(setting, value)
        backup_archive(owner, snapshot)
    before = snapshot.read_bytes()
    actual = candidate(native, snapshot)
    assert actual.returncode == 1
    if scope_unported:
        assert actual.stdout == SCOPE_UNPORTED
    else:
        assert json.loads(actual.stdout)["error"]["code"] == "native_status_unavailable"
    assert actual.stderr == b""
    assert b"SYNTHETIC_PRIVATE" not in actual.stdout
    assert snapshot.read_bytes() == before


@pytest.mark.skipif(
    sys.platform != "linux" or os.geteuid() == 0, reason="Protected WAL needs a private Linux owner"
)
@pytest.mark.parametrize("scope", ["local", "bound", "malformed", "mapped"])
def test_protected_wal_status_uses_committed_snapshot_only(native, tmp_path, scope):
    protected = tmp_path / "protected"
    protected.mkdir(mode=0o700)
    archive = protected / "owner.sqlite"
    reference = tmp_path / "reference.sqlite"
    with Store(archive) as owner:
        owner.connection.execute("PRAGMA wal_autocheckpoint=0")
        authored(owner, "mixed")
        if scope == "bound":
            owner.set_setting("notebook_id", "SYNTHETIC_PRIVATE_NOTEBOOK")
        elif scope == "malformed":
            owner.set_setting("notebook_id", {"SYNTHETIC_PRIVATE_VALUE": True})
        elif scope == "mapped":
            SegmentBuilder(owner).build()
            owner.connection.execute(
                "INSERT INTO source_map SELECT id,'SYNTHETIC_PRIVATE_SOURCE',revision FROM segments"
            )
            owner.connection.commit()
        backup_archive(owner, reference)
        python = oracle(reference)
        assert python.returncode == 0
        owner.connection.execute("BEGIN IMMEDIATE")
        if scope == "local":
            owner.connection.execute("DELETE FROM messages")
        elif scope == "bound":
            owner.connection.execute("DELETE FROM settings WHERE key='notebook_id'")
        owner.connection.execute(
            "INSERT INTO checkpoints VALUES('capture-conflict:uncommitted','{}')"
        )
        paths = [archive, Path(f"{archive}-wal"), Path(f"{archive}-shm")]
        before = [path.read_bytes() for path in paths[:2]]
        for path in paths:
            path.chmod(0o400)
        protected.chmod(0o500)
        try:
            actual = candidate(native, archive, "--db")
            if scope in {"local", "bound"}:
                assert result(actual) == result(python)
            elif scope == "malformed":
                assert actual.returncode == 1
                assert json.loads(actual.stdout)["error"]["code"] == "native_status_unavailable"
                assert actual.stderr == b""
            else:
                assert result(actual) == (1, SCOPE_UNPORTED, b"")
            assert b"SYNTHETIC_PRIVATE" not in actual.stdout
            assert [path.read_bytes() for path in paths[:2]] == before
            assert all(path.stat().st_mode & 0o777 == 0o400 for path in paths)
            detached = candidate(native, archive)
            assert detached.returncode == 1
            assert json.loads(detached.stdout)["error"]["code"] == "native_status_unavailable"
        finally:
            protected.chmod(0o700)
            for path in paths:
                path.chmod(0o600)
            owner.connection.rollback()


def test_status_capability_does_not_open_archive(native, tmp_path):
    probe = subprocess.run(
        [str(native), "--supports-status"],
        cwd=tmp_path,
        env={"PATH": os.defpath},
        capture_output=True,
        timeout=15,
        check=False,
    )
    assert result(probe) == (0, b"memory-rust-status-v1\n", b"")
    assert not list(tmp_path.iterdir())
