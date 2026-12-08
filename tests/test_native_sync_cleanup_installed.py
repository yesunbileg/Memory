"""Installed local cleanup must not reuse observations after binding changes."""

import json
import os
import sqlite3
from pathlib import Path

import pytest
from test_native_sync_job_installed import NOW, admit_archive
from test_native_sync_readiness_installed import job_state, journal
from test_store import conversation
from test_sync import Remote

from ai_memory import rust_sync_finish_cleanup as native
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed native runtime",
)


@pytest.mark.asyncio
@pytest.mark.parametrize("fault", ["none", "rebind", "inventory-rebind", "lost-commit-ack"])
async def test_installed_empty_cleanup_uses_bound_rust_transaction(tmp_path, monkeypatch, fault):
    tmp_path.chmod(0o700)
    archive = tmp_path / "archive.sqlite"
    assert "site-packages" in Path(native.__file__).parts
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: NOW)
    events = []
    real_run = native._run_local_rust

    def run(args, **kwargs):
        if args[1] != "--finish-sync-cleanup":
            return real_run(args, **kwargs)
        packet = json.loads(os.pread(int(args[2]), 48 * 1024, 0))
        assert packet["version"] == 4
        assert packet["binding"] == [
            json.dumps("synthetic-notebook"), json.dumps("ab" * 16), None, None, None
        ]
        assert packet["maps"] == []
        assert json.loads(packet["old_sources"]) == []
        with sqlite3.connect(archive) as db:
            before = journal(db)
            if fault == "rebind":
                db.execute(
                    "INSERT OR REPLACE INTO settings(key,value) VALUES('storage_path',?)",
                    (json.dumps("new-storage"),),
                )
                db.commit()
        reply = json.loads(real_run(args, **kwargs))
        events.append((before, reply))
        if fault == "lost-commit-ack":
            raise native._BridgeError("synthetic lost cleanup receipt")
        return json.dumps(reply).encode()

    monkeypatch.setattr(native, "_run_local_rust", run)

    class CleanupRemote(Remote):
        async def list_sources(self):
            if fault == "inventory-rebind":
                with sqlite3.connect(archive) as db:
                    if job_state(db)[:1] == [("cleanup", "source-1", None)]:
                        assert not events
                        events.append((journal(db), None))
                        db.execute(
                            "INSERT OR REPLACE INTO settings(key,value) VALUES('storage_path',?)",
                            (json.dumps("inventory-rebind"),),
                        )
            return await super().list_sources()

    provider = CleanupRemote()
    with Store(archive) as store:
        admit_archive(store)
        for i in range(2 if fault.endswith("rebind") else 1):
            sample = conversation(external_id=f"cleanup-{i}")
            sample["messages"][0]["text"] = f"distinct synthetic cleanup text {i}"
            store.ingest(sample)
        first = await SyncEngine(
            store, SegmentBuilder(store, target_words=1), provider, tmp_path / "md"
        ).run_once()
        assert len(events) == 1
        before, reply = events[0]
        if fault.endswith("rebind"):
            assert first["completed"] == 0
            assert first["blocked"]
            if fault == "rebind":
                assert reply == {"version": 1, "status": "conflict"}
            else:
                assert reply is None
            assert journal(store.connection) == before
            assert job_state(store.connection) == [
                ("cleanup", "source-1", None), ("pending", None, None)
            ]
        else:
            assert first["completed"] == 1
            assert reply == {"version": 1, "status": "committed"}
            assert job_state(store.connection) == [("done", "source-1", None)]
    assert [action for action, _ in provider.operations] == ["upload", "ready"]
