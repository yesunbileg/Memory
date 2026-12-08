import json
import sqlite3

import pytest
from test_sync import conversation
from test_web_docs_sync import Docs, Notebook

from ai_memory import rust_docs_index_checkpoint as index
from ai_memory import rust_live_sync_clock
from ai_memory import rust_sync_checkpoint_wait as protocol
from ai_memory.notebook import NotebookLMError
from ai_memory.publication import allowed_sources
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs


@pytest.mark.parametrize("mode", ["exact", "remote_not_ready", "external_aba", "lost_ack"])
async def test_installed_index_receipt_checkpoint_is_fenced(tmp_path, monkeypatch, mode):
    if not rust_live_sync_clock._binary().is_file():
        pytest.skip("requires installed paired wheel")
    docs = Docs()
    archive = tmp_path / "archive.sqlite"
    launched = []
    trace = []
    original_runner = index.run_generation_writer
    original_recv = protocol._recv

    def run(*args):
        assert args[3] == "--finish-docs-index"
        launched.append(args[3])
        if mode == "external_aba":
            other = sqlite3.connect(archive)
            try:
                (old,) = other.execute("SELECT indexed_hash FROM google_docs_parts").fetchone()
                with other:
                    other.execute("UPDATE google_docs_parts SET indexed_hash='interposed'")
                with other:
                    other.execute("UPDATE google_docs_parts SET indexed_hash=?", (old,))
            finally:
                other.close()

        def recv(fd, marker, timeout):
            accepted = original_recv(fd, marker, timeout)
            if accepted:
                trace.append(marker)
            return accepted and not (mode == "lost_ack" and marker == b"K")

        with monkeypatch.context() as scoped:
            scoped.setattr(protocol, "_recv", recv)
            return original_runner(*args)

    monkeypatch.setattr(index, "run_generation_writer", run)

    class ProofNotebook(Notebook):
        calls = 0

        async def refresh_document(self, source_id, receipt, **kwargs):
            self.calls += 1
            document = self.sources[source_id]["drive_document_id"]
            assert (
                docs.documents[document].splitlines()[0] == f"Memory publication receipt {receipt}"
            )
            if self.calls == 2 and mode == "remote_not_ready":
                raise NotebookLMError("fixture", "not_ready")
            await super().refresh_document(source_id, receipt, **kwargs)

    notebook = ProofNotebook()
    tmp_path.chmod(0o700)
    with Store(archive) as store:
        store.set_setting("notebook_id", "fixture")
        store.ingest(conversation())
        enable_web_docs(store, 8)
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "out", docs_client=docs
        )
        assert (await engine.run_once())["completed"] == 1
        (document,) = docs.documents
        docs.documents[document] += "remote-only editor change"
        result = await engine.run_once()
        assert notebook.calls == len(docs.writes) == 2
        assert launched == ([] if mode == "remote_not_ready" else ["--finish-docs-index"])
        assert (
            trace
            == {
                "exact": [b"P", b"K", b"A"],
                "remote_not_ready": [],
                "external_aba": [b"P"],
                "lost_ack": [b"P", b"K"],
            }[mode]
        )
        indexed, written = store.connection.execute(
            "SELECT indexed_hash,written_hash FROM google_docs_parts"
        ).fetchone()
        (raw,) = store.connection.execute(
            "SELECT value FROM checkpoints WHERE key=?", (f"docs-receipt:{document}",)
        ).fetchone()
        committed = mode in {"exact", "lost_ack"}
        assert (indexed == written) is committed
        assert json.loads(raw)["pending"] is not committed
        assert result["completed"] == int(mode == "exact")
        assert bool(allowed_sources(store)) is (mode == "exact")
