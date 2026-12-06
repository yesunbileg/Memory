import json

from test_store import conversation
from test_web_docs_sync import Docs, Notebook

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
        event = json.loads(stderr)
        assert marker not in stderr and "document-1" not in stderr
        assert event["event"] == "memory_sync_reconcile"
        assert event["local_and_enqueue_ms"] >= 0
        assert set(event["provider"]) == {"notebook_inventory", "docs_batch_export", "docs_editor"}
        for phase in event["provider"].values():
            assert phase["calls"] == 1 and phase["ms"] >= 0
