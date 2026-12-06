"""Two-row Markdown ownership, including a crash and a late transactional reject."""

import json
import os
import signal
import sqlite3
import subprocess
import time
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import Remote

from ai_memory import rust_sync_append_fresh as bridge
from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory.archive_lock import current_archive_lock_fd
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.parametrize("fault", ["normal", "bad_second_row", "precommit", "lost_ack"])
async def test_fresh_markdown_batch_native_atomicity_and_exact_restart(
    tmp_path, monkeypatch, fault
):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    binary = Path(configured)
    monkeypatch.setattr(time, "time", lambda: 1_800_000_000.0)
    real_fill = bridge._fill_and_seal
    real_popen = subprocess.Popen
    real_wait = real_popen.wait

    async def run_case(directory, native):
        directory.mkdir(mode=0o700)
        archive = directory / "archive.sqlite"
        output = directory / "md"
        remote = Remote()
        child = None
        packets = []

        def spawn(argv, *args, **kwargs):
            nonlocal child
            process = real_popen(argv, *args, **kwargs)
            if len(argv) > 1 and argv[:2] == [str(binary), "--append-fresh-outbound"]:
                child = process
                assert kwargs["stdin"] == current_archive_lock_fd(archive)
            return process

        def wait(self, *args, **kwargs):
            result = real_wait(self, *args, **kwargs)
            if native and fault == "lost_ack" and self is child and kwargs.get("timeout") == 0.75:
                assert result == 0
                raise subprocess.TimeoutExpired("suppressed append acknowledgement", 0.75)
            return result

        def fill(fd, data):
            packet = json.loads(data)
            packets.append(packet)
            assert len(packet["items"]) == 2
            assert b"SyntheticForeignToken" not in data
            # A genuine concurrent SQLite connection cannot alter the input
            # after READY while the native child holds BEGIN IMMEDIATE.
            with (
                sqlite3.connect(archive, timeout=0) as peer,
                pytest.raises(sqlite3.OperationalError, match="locked"),
            ):
                peer.execute("UPDATE messages SET text='interleaved'")
            if len(packets) == 1 and fault == "bad_second_row":
                packet["items"][1]["title"] = "invalid.md"
                real_fill(fd, json.dumps(packet).encode())
            elif len(packets) == 1 and fault == "precommit":
                os.kill(child.pid, signal.SIGKILL)
                real_wait(child)
                real_fill(fd, data)
            else:
                real_fill(fd, data)

        monkeypatch.setattr(
            owner,
            "rust_live_sync_clock",
            SimpleNamespace(_binary=lambda: binary if native else directory / "missing"),
        )
        monkeypatch.setattr(SyncEngine, "_fresh_outbound_writer", staticmethod(bridge.append_fresh))
        monkeypatch.setattr(bridge, "_fill_and_seal", fill)
        monkeypatch.setattr(real_popen, "wait", wait)
        monkeypatch.setattr(bridge.subprocess, "Popen", spawn)
        with Store(archive) as store:
            store.set_setting("receipt_key", "67" * 32)
            store.ingest(
                conversation(
                    external_id="first",
                    messages=[
                        {
                            **conversation()["messages"][0],
                            "text": "Authorization: Bearer SyntheticForeignToken987654321",
                        }
                    ],
                )
            )
            store.ingest(
                conversation(
                    external_id="second",
                    messages=[{**conversation()["messages"][0], "text": "second plain text"}],
                )
            )
            engine = SyncEngine(store, SegmentBuilder(store, target_words=3), remote, output)
            result = await engine.run_once()
            if native and fault in {"bad_second_row", "precommit"}:
                assert result["blocked"] == [{"reason": "SnapshotError"}]
                assert not remote.operations
                assert store.connection.execute("SELECT count(*) FROM sync_jobs").fetchone()[0] == 0
                assert (
                    store.connection.execute("SELECT count(*) FROM outbound_revisions").fetchone()[
                        0
                    ]
                    == 0
                )
                assert len(list(output.glob("*.md"))) == 2
            else:
                assert result["completed"] == 2
        with Store(archive, existing=True) as store:
            result = await SyncEngine(
                store, SegmentBuilder(store, target_words=3), remote, output
            ).run_once()
            assert not result["blocked"]
            assert [op for op, _ in remote.operations].count("upload") == 2
            assert [op for op, _ in remote.operations].count("delete") == 0
            assert len(packets) == (
                2 if native and fault in {"bad_second_row", "precommit"} else int(native)
            )
            return (
                remote.operations,
                remote.sources,
                [tuple(r) for r in store.connection.execute("SELECT * FROM sync_jobs ORDER BY id")],
                [tuple(r) for r in store.connection.execute("SELECT * FROM outbound_revisions")],
                result["status"],
            )

    assert await run_case(tmp_path / "native", True) == await run_case(tmp_path / "portable", False)


async def test_healthy_manual_sync_keeps_fresh_append_in_process(tmp_path, monkeypatch):
    # No opt-in environment toggle. Even a configured bundled writer for
    # unrelated transitions must not change the normal new-revision path.
    assert SyncEngine._fresh_outbound_writer is None
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    binary = Path(configured) if configured else tmp_path / "not-installed"
    monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    real_popen = subprocess.Popen

    def no_append(argv, *args, **kwargs):
        assert "--append-fresh-outbound" not in argv
        return real_popen(argv, *args, **kwargs)

    monkeypatch.setattr(bridge.subprocess, "Popen", no_append)
    remote = Remote()
    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 1
        assert (await engine.run_once())["completed"] == 0
        assert [op for op, _ in remote.operations] == ["upload", "ready"]
        assert store.status()["sync_status"] == "up_to_date"


@pytest.mark.parametrize("ready", [True, False])
async def test_cycle_prewarm_has_no_sqlite_write_lock_during_independent_inventory(
    tmp_path, monkeypatch, ready
):
    import asyncio

    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    binary = Path(configured)
    archive = tmp_path / "archive.sqlite"
    workers = []
    fast_start_checks = []
    packets = []
    inventory_while_idle = 0
    checked_worker = False

    class ObservedRemote(Remote):
        async def list_sources(self):
            nonlocal inventory_while_idle, checked_worker
            if workers and not checked_worker:
                checked_worker = True
                await asyncio.sleep(0.025)
                peer = sqlite3.connect(archive, timeout=0)
                try:
                    peer.execute("BEGIN IMMEDIATE")
                    peer.rollback()
                finally:
                    peer.close()
                inventory_while_idle += 1
            return await super().list_sources()

    actual_recv = bridge._recv
    real_fill = bridge._fill_and_seal

    def prewarm(store, **kwargs):
        worker = bridge.prepare_append_writer(store, **kwargs)
        if worker is not None:
            workers.append(worker)
        return worker

    def recv(fd, exact, timeout):
        if exact == b"I":
            assert timeout == 0
            fast_start_checks.append(1)
            if not ready:
                return False
        return actual_recv(fd, exact, timeout)

    def fill(fd, data):
        packets.append(json.loads(data))
        return real_fill(fd, data)

    monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    monkeypatch.setattr(bridge, "_recv", recv)
    monkeypatch.setattr(bridge, "_fill_and_seal", fill)
    remote = ObservedRemote()
    capture = conversation()
    monkeypatch.setattr(SyncEngine, "_fresh_outbound_prewarmer", staticmethod(prewarm))
    with Store(archive) as store:
        store.ingest(capture)
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 1
        assert not workers  # Empty archive: no preceding independent inventory to overlap.
        before = len(remote.operations)
        capture["messages"][0]["text"] += " fresh revision"
        store.ingest(capture)
        assert (await engine.run_once())["completed"] == 1
        assert (await engine.run_once())["completed"] == 0
        assert [item[0] for item in remote.operations[before:]] == ["upload", "ready", "delete"]
        assert store.status()["sync_status"] == "up_to_date"

    assert len(workers) == 1 and workers[0].process is None
    assert len(fast_start_checks) == inventory_while_idle == 1
    assert len(packets) == int(ready)
