"""Synthetic ordinary-engine restart after native receipt admission refusal."""

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import archive_lock
from ai_memory import rust_sync_failure_receipt as bridge
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


class DelayedInventory(Remote):
    hide = False

    async def list_sources(self):
        return [] if self.hide else await super().list_sources()


@pytest.mark.asyncio
async def test_unavailable_native_failure_receipt_keeps_restart_from_resending(tmp_path, monkeypatch):
    path = tmp_path / "archive.sqlite"
    output = tmp_path / "md"
    calls = []
    provider = DelayedInventory()
    provider.lose_response = True

    def unavailable(store):
        assert archive_lock.current_archive_lock_fd(store.path) is not None
        calls.append(1)
        return None

    monkeypatch.setattr(bridge, "borrow_archive_writer", unavailable)
    monkeypatch.setattr(bridge, "_run_local_rust", lambda *_a, **_kw: pytest.fail("unexpected native handoff"))

    def state(store):
        return tuple(store.connection.execute(
            "SELECT stage,new_source_id,attempts,next_attempt FROM sync_jobs"
        ).fetchone())

    def open_engine(store):
        return SyncEngine(
            store, SegmentBuilder(store), provider, output, native_failure_writer=True
        )

    with Store(path) as store:
        store.ingest(conversation())
        engine = open_engine(store)
        result = await engine.run_once()
        assert result["blocked"][-1]["reason"] == "native_failure_receipt_hold"
        assert state(store) == ("uncertain", None, 0, 0)
        assert (await engine.run_once())["blocked"][-1]["reason"] == "native_failure_receipt_hold"
        assert len(calls) == 1
        assert [op for op, _ in provider.operations] == ["upload"]

    provider.hide = True
    with Store(path, existing=True) as store:
        engine = open_engine(store)
        result = await engine.run_once()
        assert result["completed"] == 0
        assert result["blocked"][-1]["reason"] == "native_failure_receipt_hold"
        assert len(calls) == 2
        assert state(store)[:2] == ("uncertain", None)
        assert not store.connection.execute("SELECT 1 FROM source_map").fetchone()
        assert [op for op, _ in provider.operations] == ["upload"]

    provider.hide = False
    with Store(path, existing=True) as store:
        make_retries_due(store)
        engine = open_engine(store)
        assert (await engine.run_once())["completed"] == 1
        assert (await engine.run_once())["completed"] == 0
        assert state(store)[:2] == ("done", "source-1")
        assert [
            tuple(row) for row in store.connection.execute("SELECT source_id FROM source_map")
        ] == [("source-1",)]
        assert [op for op, _ in provider.operations] == ["upload", "ready"]
