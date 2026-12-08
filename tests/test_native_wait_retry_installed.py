"""The paired native retry writer never turns a readiness wait into a new send."""

import json
import os
import sqlite3
from pathlib import Path

import pytest
from test_native_sync_job_installed import NOW, admit_archive
from test_native_sync_readiness_installed import job_state, registrations, source_map
from test_store import conversation
from test_sync import Remote

from ai_memory import rust_sync_failure_receipt as native
from ai_memory.notebook import NotebookLMError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed native runtime",
)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "fault", ["timeout", "wait-rebind", "child-rebind", "removed-registration", "lost-ack", "old-helper"]
)
async def test_installed_retry_waits_on_same_registered_source(tmp_path, monkeypatch, fault):
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    assert "site-packages" in Path(native.__file__).parts
    clock = [NOW]
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: clock[0])
    statuses = []
    real_run = native._run_local_rust

    def rebind():
        with sqlite3.connect(path) as db:
            db.execute("INSERT INTO settings VALUES('storage_path',?)", (json.dumps("rebound"),))

    def observed_run(argv, **kwargs):
        if fault == "old-helper" and argv[1] == "--failure-journal-capability-v4":
            raise native._BridgeError("synthetic older helper")
        if argv[1] != "--record-sync-failure":
            return real_run(argv, **kwargs)
        assert argv[0].startswith("/proc/self/fd/")
        packet = json.loads(os.pread(int(argv[2]), 48 * 1024, 0))
        assert packet["version"] == 4
        assert packet["witness"]["source"] == "source-1"
        assert packet["witness"]["stage"] == "processing"
        assert packet["witness"]["failure_phase"] == "readiness"
        if fault == "child-rebind":
            rebind()
        if fault == "removed-registration":
            with sqlite3.connect(path) as db:
                db.execute("DELETE FROM registered_sources WHERE source_id='source-1'")
        reply = real_run(argv, **kwargs)
        statuses.append(json.loads(reply)["status"])
        if fault == "lost-ack":
            raise native._BridgeError("synthetic lost readiness retry receipt")
        return reply

    monkeypatch.setattr(native, "_run_local_rust", observed_run)

    class WaitFault(Remote):
        failed = False

        async def wait_ready(self, source_id):
            if not self.failed:
                self.failed = True
                self.operations.append(("ready", source_id))
                if fault == "wait-rebind":
                    rebind()
                raise NotebookLMError("synthetic readiness timeout", "timeout")
            await super().wait_ready(source_id)

    provider = WaitFault()
    count = 1 if fault in ("timeout", "old-helper") else 2
    with Store(path) as store:
        admit_archive(store)
        for i in range(count):
            sample = conversation(external_id=f"wait-retry-{i}")
            sample["messages"][0]["text"] = f"distinct synthetic wait text {i}"
            store.ingest(sample)
        engine = SyncEngine(store, SegmentBuilder(store, target_words=1), provider, tmp_path / "md")
        result = await engine.run_once()
        assert result["completed"] == 0
        assert result["blocked"][0]["reason"] == {
            "timeout": "timeout", "old-helper": "timeout", "wait-rebind": "outbound_snapshot_conflict",
            "child-rebind": "native_failure_receipt_hold",
            "removed-registration": "native_failure_receipt_hold",
            "lost-ack": "native_failure_receipt_hold",
        }[fault]
        assert statuses == {
            "timeout": ["committed"], "old-helper": [], "wait-rebind": [],
            "child-rebind": ["conflict"], "removed-registration": ["conflict"],
            "lost-ack": ["committed"],
        }[fault]
        assert job_state(store.connection) == [("processing", "source-1", "readiness")] + (
            [("pending", None, None)] if count == 2 else []
        )
        assert source_map(store.connection) == []
        assert registrations(store.connection) == (
            [] if fault == "removed-registration" else [("source-1",)]
        )
        row = store.connection.execute(
            "SELECT attempts,next_attempt,error FROM sync_jobs ORDER BY id LIMIT 1"
        ).fetchone()
        assert tuple(row) == (
            (1, NOW + 30, "timeout") if fault in ("timeout", "old-helper", "lost-ack") else
            (0, 0, None)
        )
    assert [action for action, _ in provider.operations] == ["upload", "ready"]
    if count == 1:
        with Store(path, existing=True) as store:
            engine = SyncEngine(
                store, SegmentBuilder(store, target_words=1), provider, tmp_path / "md"
            )
            assert (await engine.run_once())["completed"] == 0
            clock[0] += 31
            assert (await engine.run_once())["completed"] == 1
            assert source_map(store.connection) == [("source-1",)]
        assert [action for action, _ in provider.operations] == ["upload", "ready", "ready"]
