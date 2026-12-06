import contextvars
import json
import os
import time
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import Remote

from ai_memory import rust_sync_finish_cleanup as writer
from ai_memory.archive_lock import archive_lock, current_archive_lock_fd
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.fixture
def actual_writer(monkeypatch):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    binary = Path(configured)
    monkeypatch.setattr(writer, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    return binary, writer._run_local_rust


@pytest.mark.parametrize(
    "fault",
    [
        "none",
        "lost_ack",
        "before_commit",
        "stale_generation",
        "journal_drift",
        "deadline",
        "wrong_flock",
        "unsealed",
    ],
)
async def test_native_writer_fences_cleanup_and_never_replays_provider_delete(
    tmp_path,
    monkeypatch,
    actual_writer,
    fault,
):
    binary, actual = actual_writer
    calls = []
    old_archive = tmp_path / "archive.sqlite"
    remote = Remote()
    data = conversation()
    with Store(old_archive) as store:
        store.ingest(data)
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 1
        original_source = next(iter(remote.sources))
        data["messages"][0]["text"] += " revised"
        store.ingest(data)

        def checked_child(argv, **kwargs):
            assert argv[:2] == [str(binary), "--finish-sync-cleanup"]
            assert len(argv) == 3 and argv[2].isdigit()
            fd = int(argv[2])
            token = kwargs["inherited_stdin"]
            assert token == current_archive_lock_fd(old_archive)
            assert os.fstat(token).st_ino == Path(f"{old_archive}.sync.lock").stat().st_ino
            assert kwargs["pass_fds"] == (fd,)
            packet = json.loads(os.pread(fd, 48 * 1024, 0))
            current = store.connection.execute(
                "SELECT stage FROM sync_jobs WHERE id=?", (packet["job_id"],)
            )
            assert current.fetchone()[0] == "cleanup"
            calls.append(packet)
            if len(calls) == 1 and fault == "before_commit":
                raise _BridgeError("fake pre-commit child death")
            if len(calls) == 1 and fault == "wrong_flock":
                contender = os.open(f"{old_archive}.sync.lock", os.O_RDWR | os.O_NOFOLLOW)
                try:
                    return actual(argv, **(kwargs | {"inherited_stdin": contender}))
                finally:
                    os.close(contender)
            if len(calls) == 1 and fault == "unsealed":
                unsealed = os.memfd_create("memory-finish-cleanup", os.MFD_ALLOW_SEALING)
                try:
                    os.write(unsealed, os.pread(fd, 48 * 1024, 0))
                    return actual(
                        [*argv[:2], str(unsealed)], **(kwargs | {"pass_fds": (unsealed,)})
                    )
                finally:
                    os.close(unsealed)
            if len(calls) == 1 and fault == "deadline":
                script = tmp_path / "sleeping-writer"
                script.write_text("#!/bin/sh\nsleep 10\n")
                script.chmod(0o700)
                start = time.monotonic()
                try:
                    actual([str(script), *argv[1:]], **(kwargs | {"timeout": 0.05}))
                finally:
                    assert time.monotonic() - start < 2
            if len(calls) == 1 and fault == "journal_drift":
                with store.connection:
                    store.connection.execute(
                        "UPDATE sync_jobs SET attempts=attempts+1 WHERE id=?", (packet["job_id"],)
                    )
                assert json.loads(actual(argv, **kwargs)) == {"version": 1, "status": "conflict"}
                return b'{"status":"conflict","version":1}'
            if len(calls) == 1 and fault == "stale_generation":
                # Simulate a newer journal observation between preflight and BEGIN IMMEDIATE.
                with store.connection:
                    store.connection.execute(
                        "UPDATE sync_jobs SET old_source_ids=? WHERE id=?",
                        (json.dumps([original_source, "no-longer-mapped"]), packet["job_id"]),
                    )
                assert json.loads(actual(argv, **kwargs)) == {"version": 1, "status": "conflict"}
                return b'{"status":"conflict","version":1}'
            response = actual(argv, **kwargs)
            assert json.loads(response) == {"version": 1, "status": "committed"}
            if len(calls) == 1 and fault == "lost_ack":
                raise _BridgeError("fake post-commit interruption")
            return response

        before = len(remote.operations)
        monkeypatch.setattr(writer, "_run_local_rust", checked_child)
        result = await engine.run_once()
        if fault in {
            "before_commit",
            "stale_generation",
            "journal_drift",
            "deadline",
            "wrong_flock",
            "unsealed",
        }:
            assert (result["completed"], result["deferred"]) == (0, 1)
            assert (
                store.connection.execute(
                    "SELECT stage FROM sync_jobs ORDER BY id DESC LIMIT 1"
                ).fetchone()[0]
                == "cleanup"
            )
            assert (await engine.run_once())["completed"] == 1
            assert len(calls) == 2
        else:
            assert result["completed"] == 1
            assert len(calls) == 1
        assert store.connection.execute(
            "SELECT stage,error,failure_phase,next_attempt FROM sync_jobs ORDER BY id DESC LIMIT 1"
        ).fetchone()[:] == ("done", None, None, 0)
        assert [name for name, _ in remote.operations[before:]] == ["upload", "ready", "delete"]
        assert remote.operations[-1] == ("delete", original_source)


async def test_native_writer_matches_portable_job_rows(tmp_path, monkeypatch, actual_writer):
    binary, actual = actual_writer
    selected = writer.rust_live_sync_clock
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: 1_756_303_408.193_887)
    traces = []
    counters = []

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(1_756_303_408.193_887, tz=tz)

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)

    def observe(argv, **kwargs):
        reply = actual(argv, **kwargs)
        assert json.loads(reply)["status"] == "committed"
        counters.append(argv[1])
        return reply

    monkeypatch.setattr(writer, "_run_local_rust", observe)
    for name, options in (
        ("portable", SimpleNamespace(_binary=lambda: tmp_path / "not-installed")),
        ("native", selected),
    ):
        monkeypatch.setattr(writer, "rust_live_sync_clock", options)
        directory = tmp_path / name
        directory.mkdir(mode=0o700)
        with Store(directory / "state.sqlite") as store:
            chat = conversation()
            store.set_setting("receipt_key", "bb" * 32)
            store.ingest(chat)
            remote = Remote()
            engine = SyncEngine(store, SegmentBuilder(store), remote, directory / "out")
            first = await engine.run_once()
            chat["messages"][0]["text"] += " repaired"
            store.ingest(chat)
            second = await engine.run_once()
            tables = tuple(
                tuple(
                    tuple(r) for r in store.connection.execute(f"SELECT * FROM {table} ORDER BY 1")
                )
                for table in (
                    "sync_jobs",
                    "source_map",
                    "source_receipts",
                    "checkpoints",
                    "segments",
                )
            )
            traces.append((first, second, remote.operations, tables))
    assert traces[0] == traces[1]
    assert counters == ["--finish-sync-cleanup", "--finish-sync-cleanup"]


def test_copied_context_cannot_borrow_closed_archive_fence(tmp_path):
    path = tmp_path / "archive"
    with archive_lock(path):
        snapshot = contextvars.copy_context()
        assert snapshot.run(current_archive_lock_fd, path) is not None
    assert current_archive_lock_fd(path) is None
    assert snapshot.run(current_archive_lock_fd, path) is None
