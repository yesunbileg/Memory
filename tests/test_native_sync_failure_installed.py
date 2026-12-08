"""Installed normal sync uses the Rust journal only for bound cleanup reads."""

import json
import os
import sqlite3
from pathlib import Path

import pytest
from test_native_sync_job_installed import NOW, admit_archive
from test_native_sync_readiness_installed import job_state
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
@pytest.mark.parametrize("fault", ["timeout", "auth", "rebind", "inventory-rebind", "lost-ack", "old-helper"])
async def test_installed_cleanup_read_failure_is_journaled_once(tmp_path, monkeypatch, fault):
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    assert "site-packages" in Path(native.__file__).parts
    clock = [NOW]
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: clock[0])
    status = []
    real_run = native._run_local_rust

    def observed_run(argv, **kwargs):
        if fault == "old-helper" and argv[1] == "--failure-journal-capability-v3":
            raise native._BridgeError("older helper without bound journal capability")
        if argv[1] != "--record-sync-failure":
            return real_run(argv, **kwargs)
        assert argv[0].startswith("/proc/self/fd/")
        packet = json.loads(os.pread(int(argv[2]), 48 * 1024, 0))
        assert packet["version"] == 3
        assert packet["binding"][:2] == [json.dumps("synthetic-notebook"), json.dumps("ab" * 16)]
        assert packet["witness"]["stage"] == "cleanup"
        assert packet["witness"]["source"] == "source-1"
        assert packet["witness"]["attempts"] == 0
        assert packet["witness"]["kind"] == ("auth_required" if fault == "auth" else "TimeoutError")
        if fault == "rebind":
            with sqlite3.connect(path) as db:
                db.execute(
                    "INSERT INTO settings(key,value) VALUES('storage_path',?)",
                    (json.dumps("different-synthetic-storage"),),
                )
        receipt = real_run(argv, **kwargs)
        status.append(json.loads(receipt)["status"])
        if fault == "lost-ack":
            raise native._BridgeError("synthetic lost retry receipt")
        return receipt

    monkeypatch.setattr(native, "_run_local_rust", observed_run)

    class ReadFault(Remote):
        failures = 0

        async def list_sources(self):
            if self.failures == 0:
                with sqlite3.connect(path) as db:
                    if job_state(db)[:1] == [("cleanup", "source-1", None)]:
                        self.failures += 1
                        if fault == "inventory-rebind":
                            db.execute(
                                "INSERT INTO settings(key,value) VALUES('storage_path',?)",
                                (json.dumps("inventory-storage"),),
                            )
                            db.commit()
                        if fault == "auth":
                            raise NotebookLMError("synthetic auth", "auth_required")
                        raise TimeoutError("synthetic inventory timeout")
            return await super().list_sources()

    provider = ReadFault()
    count = 1 if fault in ("timeout", "old-helper") else 2
    with Store(path) as store:
        admit_archive(store)
        for i in range(count):
            sample = conversation(external_id=f"cleanup-retry-{i}")
            sample["messages"][0]["text"] = f"distinct synthetic retry text {i}"
            store.ingest(sample)
        engine = SyncEngine(store, SegmentBuilder(store, target_words=1), provider, tmp_path / "md")
        first = await engine.run_once()
        assert first["completed"] == 0
        assert status == (
            [] if fault in ("inventory-rebind", "old-helper") else
            ["conflict" if fault == "rebind" else "committed"]
        )
        assert first["blocked"][0]["reason"] == {
            "auth": "auth_required", "timeout": "TimeoutError",
            "rebind": "native_failure_receipt_hold", "lost-ack": "native_failure_receipt_hold",
            "inventory-rebind": "outbound_snapshot_conflict", "old-helper": "TimeoutError",
        }[fault]
        assert "SnapshotError" not in {entry["reason"] for entry in first["blocked"]}
        assert [action for action, _ in provider.operations] == ["upload", "ready"]
        row = store.connection.execute(
            "SELECT attempts,next_attempt,error,new_source_id,stage FROM sync_jobs ORDER BY id"
        ).fetchone()
        assert tuple(row) == (
            (0, 0, None, "source-1", "cleanup") if fault.endswith("rebind") else
            (1, NOW + 30, "auth_required" if fault == "auth" else "TimeoutError", "source-1", "cleanup")
        )
        if fault in ("rebind", "lost-ack"):
            assert first["status"]["sync_status"] == "pending"
            assert (await engine.run_once())["blocked"] == first["blocked"]
        if count == 2:
            assert job_state(store.connection)[1] == ("pending", None, None)
    if fault in ("timeout", "old-helper"):
        with Store(path, existing=True) as store:
            engine = SyncEngine(
                store, SegmentBuilder(store, target_words=1), provider, tmp_path / "md"
            )
            assert (await engine.run_once())["completed"] == 0
            clock[0] += 31
            assert (await engine.run_once())["completed"] == 1
            assert job_state(store.connection) == [("done", "source-1", None)]
        assert status == (["committed"] if fault == "timeout" else [])
        assert [action for action, _ in provider.operations] == ["upload", "ready"]
