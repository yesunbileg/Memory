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


@pytest.mark.parametrize(
    "mode",
    [
        "ordinary",
        "batch_error",
        "malformed",
        "no_editor",
        "editor_agrees",
        "editor_error",
        "editor_bad_reply",
        "editor_bad_digest",
        "ordinary_bad_reply",
    ],
)
async def test_managed_mirror_batch_retains_authoritative_repair(tmp_path, monkeypatch, mode):
    class BatchDocs(Docs):
        def __init__(self):
            super().__init__()
            self.batches = []
            self.inspections = []
            self.editor_inspections = []

        async def inspect_many(self, entries):
            self.batches.append(entries)
            if mode in {"batch_error", "ordinary_bad_reply"}:
                raise DocsWebError("docs_web_unavailable")
            if mode == "malformed":
                return [True, 0]
            return [snapshot_sha256(self.documents[doc]) == known for doc, known in entries]

        async def inspect_editor(self, doc, known):
            self.editor_inspections.append(doc)
            if mode == "editor_error":
                raise DocsWebError("docs_web_unavailable")
            if mode == "editor_agrees":
                return {"status": "ready", "hash": known}
            if mode == "editor_bad_reply":
                return None
            if mode == "editor_bad_digest":
                return {"status": "changed", "hash": "not a digest"}
            return await super().call("inspect", id=doc, known=known)

        async def call(self, action, *, id, known=None):
            if action == "inspect":
                self.inspections.append(id)
                if mode == "ordinary_bad_reply" and self.documents[id].endswith("unexpected edit"):
                    return []
            return await super().call(action, id=id, known=known)

    monkeypatch.setattr("ai_memory.web_docs_publication.split_document", lambda t: [t, "part two"])
    docs = BatchDocs()
    if mode == "no_editor":
        docs.inspect_editor = None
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
        blocks = await engine._reconcile_mapped_sources()
        blocked_reasons = {
            "editor_error": "docs_web_unavailable",
            "editor_bad_reply": "docs_web_uncertain",
            "editor_bad_digest": "docs_web_uncertain",
            "ordinary_bad_reply": "docs_web_uncertain",
        }
        assert [block["reason"] for block in blocks] == (
            [blocked_reasons[mode]] if mode in blocked_reasons else []
        )
        assert len(docs.batches) == 1
        assert [doc for doc, _ in docs.batches[0]] == [clean, changed]
        if mode in {"batch_error", "malformed", "ordinary_bad_reply"}:
            assert docs.inspections == [clean, changed]
            assert not docs.editor_inspections
        elif mode == "no_editor":
            assert docs.inspections == [changed]
            assert not docs.editor_inspections
        else:
            assert not docs.inspections
            assert docs.editor_inspections == [changed]
        # An editor-confirmed drift queues repair; reconciliation itself sends zero writes.
        assert len(docs.writes) == 2
        repair = mode != "editor_agrees" and mode not in blocked_reasons
        assert tuple(
            store.connection.execute("SELECT updating FROM google_docs_publications").fetchone()
        ) == (int(repair),)
        if not repair:
            return
        assert (await engine.run_once())["completed"] == 1
        # Repair advances the multipart publication receipt on both parts.
        assert len(docs.writes) == 4
        assert "unexpected edit" not in docs.documents[changed]
