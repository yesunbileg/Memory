"""A ready checkpoint missing from inventory stays observation-only."""

import json
import os
import sqlite3

import pytest
from test_native_sync_job_installed import NOW, admit_archive
from test_native_sync_readiness_installed import (
    job_state,
    registrations,
    source_map,
    witness_readiness,
)
from test_store import conversation
from test_sync import Remote

from ai_memory import rust_sync_failure_receipt as native
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed native runtime",
)


@pytest.mark.asyncio
@pytest.mark.parametrize("fault", ["ordinary", "inventory-rebind", "child-rebind", "lost-ack"])
async def test_installed_missing_ready_retries_without_resending(tmp_path, monkeypatch, fault):
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    traces = witness_readiness(monkeypatch)
    clock = [NOW]
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: clock[0])
    statuses = []
    real_run = native._run_local_rust

    def rebind():
        with sqlite3.connect(path) as db:
            db.execute("INSERT INTO settings VALUES('storage_path',?)", (json.dumps("rebound"),))

    def observed_run(argv, **kwargs):
        if argv[1] != "--record-sync-failure":
            return real_run(argv, **kwargs)
        assert argv[0].startswith("/proc/self/fd/")
        packet = json.loads(os.pread(int(argv[2]), 48 * 1024, 0))
        witness = packet["witness"]
        assert packet["version"] == 5
        assert (witness["stage"], witness["failure_phase"], witness["kind"], witness["source"]) == (
            "ready", None, "remote_missing", "source-1",
        )
        if fault == "child-rebind":
            rebind()
        reply = real_run(argv, **kwargs)
        statuses.append(json.loads(reply)["status"])
        if fault == "lost-ack":
            raise native._BridgeError("synthetic lost observation retry receipt")
        return reply

    monkeypatch.setattr(native, "_run_local_rust", observed_run)

    class InventoryFault(Remote):
        missing = False

        async def list_sources(self):
            if fault == "inventory-rebind" and self.missing and traces[-1:] == [
                (True, True, True, 0, 1, False)
            ]:
                rebind()
            return await super().list_sources()

    remote = InventoryFault()
    remote.fail_ready = True

    def engine(store):
        return SyncEngine(store, SegmentBuilder(store, target_words=1), remote, tmp_path / "md")

    with Store(path) as store:
        admit_archive(store)
        store.ingest(conversation())
        assert (await engine(store).run_once())["completed"] == 0
        with store.connection:
            store.connection.execute(
                """UPDATE sync_jobs SET stage='ready',failure_phase=NULL,
                   error=NULL,attempts=0,next_attempt=0"""
            )
        if fault != "ordinary":
            sample = conversation(external_id="later-job")
            sample["messages"][0]["text"] = "unrelated synthetic later conversation"
            store.ingest(sample)
        remote.fail_ready = False
        previous = remote.sources.pop("source-1")
        previous["ready"] = True
        remote.missing = True
        traces.clear()
        running = engine(store)
        result = await running.run_once()
        assert result["completed"] == 0
        assert result["blocked"][0]["reason"] == {
            "ordinary": "remote_missing", "inventory-rebind": "outbound_snapshot_conflict",
            "child-rebind": "native_failure_receipt_hold", "lost-ack": "native_failure_receipt_hold",
        }[fault]
        assert statuses == {
            "ordinary": ["committed"], "inventory-rebind": [],
            "child-rebind": ["conflict"], "lost-ack": ["committed"],
        }[fault]
        assert job_state(store.connection) == [("ready", "source-1", None)] + (
            [("pending", None, None)] if fault != "ordinary" else []
        )
        assert source_map(store.connection) == []
        assert registrations(store.connection) == [("source-1",)]
        assert tuple(store.connection.execute(
            "SELECT attempts,next_attempt,error FROM sync_jobs ORDER BY id LIMIT 1"
        ).fetchone()) == (
            (1, NOW + 30, "remote_missing") if fault in ("ordinary", "lost-ack") else
            (0, 0, None)
        )
    assert [action for action, _ in remote.operations] == ["upload", "ready"]
    if fault == "ordinary":
        remote.missing = False
        remote.sources["source-1"] = previous
        with Store(path, existing=True) as store:
            running = engine(store)
            assert (await running.run_once())["completed"] == 0
            clock[0] += 31
            assert (await running.run_once())["completed"] == 1
            assert source_map(store.connection) == [("source-1",)]
        assert statuses == ["committed"]
        assert [action for action, _ in remote.operations] == ["upload", "ready"]
