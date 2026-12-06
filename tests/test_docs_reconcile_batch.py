import shutil
import subprocess
from pathlib import Path

import pytest
from test_store import conversation
from test_web_docs_sync import Docs, Notebook

from ai_memory.privacy import snapshot_sha256
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs
from ai_memory.web_docs_transport import DocsWebError


@pytest.mark.skipif(shutil.which("node") is None, reason="Node.js is unavailable")
def test_bounded_browser_read_batch():
    fixture = Path(__file__).parent / "fixtures" / "web_docs_reconcile_batch.mjs"
    result = subprocess.run(
        ["node", "--test", str(fixture)], capture_output=True, text=True, timeout=30, check=False
    )
    assert result.returncode == 0, result.stdout + result.stderr


@pytest.mark.parametrize("batch_error", [False, True])
async def test_managed_mirror_batch_retains_authoritative_repair(
    tmp_path, monkeypatch, batch_error
):
    class BatchDocs(Docs):
        def __init__(self):
            super().__init__()
            self.batches = []
            self.inspections = []

        async def inspect_many(self, entries):
            self.batches.append(entries)
            if batch_error:
                raise DocsWebError("docs_web_unavailable")
            return [snapshot_sha256(self.documents[doc]) == known for doc, known in entries]

        async def call(self, action, *, id, known=None):
            if action == "inspect":
                self.inspections.append(id)
            return await super().call(action, id=id, known=known)

    monkeypatch.setattr("ai_memory.web_docs_publication.split_document", lambda t: [t, "part two"])
    docs = BatchDocs()
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", "test-notebook")
        store.ingest(conversation())
        enable_web_docs(store, 3)
        notebook = Notebook()
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "sync", docs_client=docs
        )
        assert (await engine.run_once())["completed"] == 1
        assert len(docs.documents) == len(docs.writes) == 2
        original = dict(docs.documents)
        clean, changed = original
        docs.documents[changed] += "\nunexpected edit"
        assert await engine._reconcile_mapped_sources() == []
        assert len(docs.batches) == 1
        assert [doc for doc, _ in docs.batches[0]] == [clean, changed]
        assert docs.inspections == ([clean, changed] if batch_error else [changed])
        # The changed proof queues repair; reconciliation itself sends zero writes.
        assert len(docs.writes) == 2
        assert tuple(
            store.connection.execute("SELECT updating FROM google_docs_publications").fetchone()
        ) == (1,)
        assert (await engine.run_once())["completed"] == 1
        # Repair advances the multipart publication receipt on both parts.
        assert len(docs.writes) == 4
        assert "unexpected edit" not in docs.documents[changed]
