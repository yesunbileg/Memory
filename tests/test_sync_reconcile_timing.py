import asyncio
import json

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due
from test_web_docs_sync import Docs, Notebook

from ai_memory.archive_lock import archive_lock
from ai_memory.privacy import snapshot_sha256
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs


async def test_manual_reconcile_timing_is_opt_in_and_content_free(tmp_path, monkeypatch, capsys):
    marker = "synthetic-fixture-unique-token"

    class BatchDocs(Docs):
        async def inspect_many(self, entries):
            return [snapshot_sha256(self.documents[doc]) == known for doc, known in entries]

        async def inspect_editor(self, doc, known):
            return await self.call("inspect", id=doc, known=known)

    monkeypatch.delenv("AI_MEMORY_SYNC_TRACE", raising=False)
    monkeypatch.setattr(
        "ai_memory.web_docs_publication.split_document", lambda text: [text, marker]
    )
    docs = BatchDocs()
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", marker)
        store.ingest(conversation())
        enable_web_docs(store, 3)
        engine = SyncEngine(
            store, SegmentBuilder(store), Notebook(), tmp_path / "sync", docs_client=docs
        )
        assert (await engine.run_once())["completed"] == 1
        assert not capsys.readouterr().err
        monkeypatch.setenv("AI_MEMORY_SYNC_TRACE", "1")
        docs.documents["document-1"] += marker
        assert (await engine.run_once())["completed"] == 1
        stderr = capsys.readouterr().err
        event, dispatch = map(json.loads, stderr.splitlines())
        assert dispatch["event"] == "memory_sync_dispatch"
        assert set(dispatch["spans"]) == {"notebook_inventory"}
        assert marker not in stderr and "document-1" not in stderr
        assert event["event"] == "memory_sync_reconcile"
        assert event["local_and_enqueue_ms"] >= 0
        assert set(event["provider"]) == {"notebook_inventory", "docs_batch_export", "docs_editor"}
        for phase in event["provider"].values():
            assert phase["calls"] == 1 and phase["ms"] >= 0


@pytest.mark.parametrize("body_outcome", ["read", "cancel"])
async def test_manual_trace_distinguishes_initial_inventory_from_uncertain_dispatch(
    tmp_path, monkeypatch, capsys, body_outcome
):
    tick = 0
    body_marker = "private-fake-body-read-marker"

    class TimedRemote(Remote):
        trace_test = False
        list_calls = 0

        async def list_sources(self):
            nonlocal tick
            if self.trace_test:
                self.list_calls += 1
                tick += {1: 3, 2: 42}.get(self.list_calls, 0) * 1_000_000
            return await super().list_sources()

        async def get_source_text(self, source_id):
            nonlocal tick
            tick += 19_000_000
            if body_outcome == "cancel":
                raise asyncio.CancelledError(body_marker)
            return await super().get_source_text(source_id)

    monkeypatch.delenv("AI_MEMORY_SYNC_TRACE", raising=False)
    monkeypatch.setattr("ai_memory.sync_timing.monotonic_ns", lambda: tick)
    remote = TimedRemote()
    with Store(tmp_path / "archive.sqlite") as store:
        chat = conversation()
        store.set_setting("notebook_id", "private-fake-notebook")
        store.ingest(chat)
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "sync")
        assert (await engine.run_once())["completed"] == 1
        chat["messages"][0]["text"] = "private-fake-revision-body"
        store.ingest(chat)
        remote.lose_response = True
        assert (await engine.run_once())["completed"] == 0
        assert not capsys.readouterr().err
        make_retries_due(store)
        monkeypatch.setenv("AI_MEMORY_SYNC_TRACE", "1")
        remote.trace_test = True
        if body_outcome == "cancel":
            with pytest.raises(asyncio.CancelledError, match=body_marker):
                await engine.run_once()
            assert store.connection.execute(
                "SELECT stage FROM sync_jobs ORDER BY id DESC LIMIT 1"
            ).fetchone()[0] == "uncertain"
        else:
            assert (await engine.run_once())["completed"] == 1
        stderr = capsys.readouterr().err
        initial, dispatch = map(json.loads, stderr.splitlines())
        assert "private-fake-" not in stderr
        assert "source-" not in stderr
        assert "SEG-" not in stderr
        assert initial == {
            "event": "memory_sync_reconcile",
            "total_ms": 3,
            "local_and_enqueue_ms": 0,
            "provider": {"notebook_inventory": {"calls": 1, "ms": 3}},
        }
        assert set(dispatch) == {"event", "total_ms", "uninstrumented_ms", "spans"}
        assert dispatch["event"] == "memory_sync_dispatch"
        assert dispatch["total_ms"] == 61
        assert dispatch["uninstrumented_ms"] == 0
        assert dispatch["spans"]["uncertain_inventory"] == {"calls": 1, "ms": 42}
        assert dispatch["spans"]["uncertain_source_proof"] == {"calls": 1, "ms": 19}
        assert [kind for kind, _ in remote.operations].count("upload") == 2
        with archive_lock(store.path):
            if body_outcome == "cancel":
                with pytest.raises(asyncio.CancelledError, match=body_marker):
                    await engine._run_once_locked(automatic=True)
            else:
                await engine._run_once_locked(automatic=True)
        assert not capsys.readouterr().err
