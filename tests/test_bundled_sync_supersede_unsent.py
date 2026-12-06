"""Ordinary /sync stale unsent scope with real bundled SQLite subprocess."""

import json
import os
import time
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import Remote

from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory import rust_sync_supersede_unsent as bridge
from ai_memory.archive_lock import current_archive_lock_fd
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


class SimulatedProcessExit(BaseException):
    pass


@pytest.mark.parametrize(
    "fault", ["normal", "lost_ack", "process_exit", "before_commit", "wrong_flock", "drift"]
)
async def test_stale_unsent_manual_sync_has_exact_restart_and_no_stale_upload(
    tmp_path, monkeypatch, fault
):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    binary = Path(configured)
    monkeypatch.setattr(time, "time", lambda: 1_800_000_000.0)
    actual = bridge._run_local_rust

    async def run_case(directory, native):
        directory.mkdir(mode=0o700)
        archive = directory / "archive.sqlite"
        output = directory / "md"
        remote = Remote()
        capture = conversation()
        capture["messages"][0]["text"] = "stale unique narrative"
        calls = []

        def run_child(argv, **kwargs):
            assert argv[:2] == [str(binary), "--supersede-unsent"]
            fd = int(argv[2])
            lock = kwargs["inherited_stdin"]
            assert lock == current_archive_lock_fd(archive)
            assert os.fstat(lock).st_ino == archive.with_suffix(".sqlite.sync.lock").stat().st_ino
            packet = json.loads(os.pread(fd, 48 * 1024, 0))
            calls.append(packet)
            if len(calls) == 1 and fault == "before_commit":
                raise _BridgeError("injected child interruption before commit")
            if len(calls) == 1 and fault == "wrong_flock":
                other = os.open(f"{archive}.sync.lock", os.O_RDWR | os.O_NOFOLLOW)
                try:
                    return actual(argv, **(kwargs | {"inherited_stdin": other}))
                finally:
                    os.close(other)
            if len(calls) == 1 and fault == "drift":
                with store.connection:
                    store.connection.execute(
                        "UPDATE sync_jobs SET attempts=attempts+1 WHERE id=?", (packet["id"],)
                    )
                assert json.loads(actual(argv, **kwargs))["status"] == "conflict"
                return b'{"version":1,"status":"conflict"}'
            reply = actual(argv, **kwargs)
            assert json.loads(reply)["status"] == "committed"
            if len(calls) == 1 and fault == "lost_ack":
                raise _BridgeError("injected acknowledgement loss after commit")
            if len(calls) == 1 and fault == "process_exit":
                raise SimulatedProcessExit
            return reply

        monkeypatch.setattr(
            owner,
            "rust_live_sync_clock",
            SimpleNamespace(_binary=lambda: binary if native else directory / "not-installed"),
        )
        monkeypatch.setattr(bridge, "_run_local_rust", run_child)
        with Store(archive) as store:
            store.set_setting("receipt_key", "67" * 32)
            builder = SegmentBuilder(store)
            store.ingest(capture)
            builder.build()
            engine = SyncEngine(store, builder, remote, output)
            engine._enqueue()
            old = store.connection.execute("SELECT id,title FROM sync_jobs").fetchone()
            old_snapshot = output / old["title"]
            assert old_snapshot.exists()
            capture["messages"][0]["text"] = "current unique narrative"
            store.ingest(capture)
            if native and fault == "process_exit":
                with pytest.raises(SimulatedProcessExit):
                    await engine.run_once()
                assert not remote.operations
            else:
                first = await engine.run_once()
            stage = store.connection.execute(
                "SELECT stage FROM sync_jobs WHERE id=?", (old["id"],)
            ).fetchone()[0]
            if native and fault in {"before_commit", "wrong_flock", "drift"}:
                assert (stage, old_snapshot.exists()) == ("pending", True)
                assert first["deferred"] >= 1
            else:
                assert (stage, old_snapshot.exists()) == (
                    "superseded",
                    native and fault == "process_exit",
                )

        # Fresh connection/engine exercises normal restart from persisted stage.
        with Store(archive, existing=True) as store:
            engine = SyncEngine(store, SegmentBuilder(store), remote, output)
            final = await engine.run_once()
            assert not final["blocked"]
            assert not old_snapshot.exists()
            assert all(entry != ("upload", old["title"]) for entry in remote.operations)
            assert [op for op, _ in remote.operations].count("upload") == 1
            assert len(remote.sources) == 1
            assert "current unique narrative" in next(iter(remote.sources.values()))["text"]
            assert len(calls) == (
                2 if native and fault in {"before_commit", "wrong_flock", "drift"} else int(native)
            )
            return (
                remote.operations,
                [tuple(r) for r in store.connection.execute("SELECT * FROM sync_jobs ORDER BY id")],
                [tuple(r) for r in store.connection.execute("SELECT * FROM outbound_revisions")],
                [tuple(r) for r in store.connection.execute("SELECT * FROM source_map")],
                final["status"],
            )

    portable = await run_case(tmp_path / "portable", False)
    native = await run_case(tmp_path / "native", True)
    if fault == "drift":
        # An independently changed retry generation remains intact on the
        # subsequent successful retry. All other durable data is still exact.
        expected = list(portable[1][0])
        assert expected[7] == 0
        expected[7] = 1
        portable[1][0] = tuple(expected)
    assert native == portable
