"""Actual detached SQLite -> Python CLI -> Rust sync adviser, no provider."""

import json
import os
import subprocess
import sys
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.archive_files import backup_archive
from ai_memory.store import Store

ROOT = Path(__file__).resolve().parents[1]


@pytest.fixture
def adviser():
    raw = os.environ.get("AI_MEMORY_RUST_SYNC_TEST_BIN")
    if not raw:
        pytest.skip("Set AI_MEMORY_RUST_SYNC_TEST_BIN to exercise the real Rust adviser")
    binary = Path(raw)
    assert binary.is_absolute() and binary.is_file() and os.access(binary, os.X_OK)
    return binary


def run_plan(tmp_path, snapshot, adviser, mode="automatic"):
    return subprocess.run(
        [
            sys.executable,
            "-m",
            "ai_memory",
            "sync-plan",
            "--snapshot",
            str(snapshot),
            "--rust-bin",
            str(adviser),
            "--mode",
            mode,
        ],
        env={
            **os.environ,
            "PYTHONPATH": os.pathsep.join((str(ROOT / "src"), str(ROOT))),
            "AI_MEMORY_DB": str(tmp_path / "DEFAULT_ARCHIVE_MUST_NOT_OPEN.sqlite"),
        },
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=20,
    )


def test_opted_in_pending_snapshot_does_not_claim_provider_access(tmp_path, adviser):
    archive = tmp_path / "SYNTHETIC live.sqlite"
    snapshot = tmp_path / "SYNTHETIC snapshot Монгол.sqlite"
    with Store(archive) as store:
        store.set_setting("notebook_id", "SYNTHETIC_PRIVATE_NOTEBOOK")
        store.set_setting("storage_path", str(tmp_path / "SYNTHETIC_AUTH_MUST_NOT_OPEN.json"))
        store.set_setting("tui_auto_sync", True)
        store.ingest(conversation(title="SYNTHETIC_PRIVATE_TITLE"))
        backup_archive(store, snapshot)
    original = {
        path.name: (path.stat().st_mode, path.read_bytes())
        for path in tmp_path.iterdir()
        if path.is_file()
    }
    for mode in ("automatic", "manual"):
        result = run_plan(tmp_path, snapshot, adviser, mode)
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert not result.stderr and "SYNTHETIC" not in result.stdout
        decision = json.loads(result.stdout)
        assert decision["action"] == "unknown"
        assert decision["local_need"] == "pending"
    assert {
        path.name: (path.stat().st_mode, path.read_bytes())
        for path in tmp_path.iterdir()
        if path.is_file()
    } == original


def test_detached_plan_never_creates_live_or_missing_archive(tmp_path, adviser):
    live = tmp_path / "SYNTHETIC_LIVE.sqlite"
    missing = tmp_path / "SYNTHETIC_MISSING.sqlite"
    with Store(live) as store:
        store.ingest(conversation())
        for selected in (live, missing):
            result = run_plan(tmp_path, selected, adviser)
            assert result.returncode == 1, (result.stdout, result.stderr)
            assert "error" in json.loads(result.stdout)
            assert not result.stderr and str(selected) not in result.stdout
    assert not missing.exists()
    assert not (tmp_path / "DEFAULT_ARCHIVE_MUST_NOT_OPEN.sqlite").exists()


def test_same_local_backlog_has_distinct_opt_out_and_manual_binding_status(tmp_path, adviser):
    snapshot = tmp_path / "detached.sqlite"
    with Store(tmp_path / "source.sqlite") as store:
        store.ingest(conversation())
        backup_archive(store, snapshot)

    automatic = run_plan(tmp_path, snapshot, adviser)
    manual = run_plan(tmp_path, snapshot, adviser, "manual")
    assert automatic.returncode == manual.returncode == 0
    auto_advice = json.loads(automatic.stdout)
    manual_advice = json.loads(manual.stdout)
    assert auto_advice["advisory_only"] is manual_advice["advisory_only"] is True
    assert auto_advice["local_need"] == manual_advice["local_need"] == "pending"
    assert (auto_advice["action"], auto_advice["reason"]) == ("no_op", "not_opted_in")
    assert (manual_advice["action"], manual_advice["reason"]) == ("blocked", "missing_binding")


def test_python_command_never_accepts_a_due_or_private_adviser_response(tmp_path):
    archive = tmp_path / "source.sqlite"
    snapshot = tmp_path / "detached.sqlite"
    with Store(archive) as store:
        backup_archive(store, snapshot)
    bad = tmp_path / "synthetic-adviser"
    bad.write_text(
        "#!/bin/sh\ncat >/dev/null\n"
        """printf '%s\\n' '{"version":1,"advisory_only":true,"action":"due","reason":"local_work","local_need":"pending","next_at":null,"eligible_sources":null,"import_failures":null,"private":"NEVER_ECHO"}'\n"""
    )
    bad.chmod(0o700)
    result = run_plan(tmp_path, snapshot, bad)
    assert result.returncode == 1 and not result.stderr
    assert json.loads(result.stdout)["error"]["code"] == "rust_invalid_response"
    assert "NEVER_ECHO" not in result.stdout


async def test_manual_plan_preserves_python_deferral_without_proving_access(tmp_path, adviser):
    import time

    from test_sync import Remote

    from ai_memory.segments import SegmentBuilder
    from ai_memory.sync import SyncEngine

    snapshot = tmp_path / "SYNTHETIC_DEFERRED_BACKUP.sqlite"
    deadline = int(time.time()) + 3600
    remote = Remote()
    remote.fail_upload = True
    with Store(tmp_path / "SYNTHETIC_FIXTURE.sqlite") as store:
        store.set_setting("notebook_id", "SYNTHETIC_GROUP")
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "sync")
        assert (await engine.run_once())["blocked"]
        with store.connection:
            store.connection.execute("UPDATE sync_jobs SET next_attempt=?", (deadline,))
        operations = list(remote.operations)
        repeat = await engine.run_once()
        assert repeat["deferred"] == 1 and repeat["completed"] == 0
        assert remote.operations == operations
        backup_archive(store, snapshot)

    before = snapshot.read_bytes()
    result = run_plan(tmp_path, snapshot, adviser, "manual")
    assert result.returncode == 0 and not result.stderr
    assert "SYNTHETIC" not in result.stdout
    decision = json.loads(result.stdout)
    assert decision["advisory_only"] is True and decision["local_need"] == "pending"
    assert (decision["action"], decision["reason"]) == ("unknown", "notebook_access_unknown")
    assert decision["next_at"] == deadline
    assert snapshot.read_bytes() == before
    assert not list(tmp_path.glob("SYNTHETIC_DEFERRED_BACKUP.sqlite-*"))
