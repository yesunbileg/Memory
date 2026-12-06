"""Test the actual RPC script request and bounded read-only worker response wait."""

import asyncio
import json
from pathlib import Path

import pytest

from ai_memory import web_docs_transport
from ai_memory.web_docs_transport import DocsWebError, WebDocsTransport

_ENTRIES = [(f"synthetic-readonly-doc-{i}", str(i) * 64) for i in range(4)]


class _ScriptWorker(WebDocsTransport):
    """Emulate a worker that receives one generated script per RPC."""

    def __init__(self, *, hung=False):
        self.hung = hung
        self.requests = []
        self.script_path = None
        self.cancelled = False

    async def _run_script(self, file):
        self.script_path = Path(file)
        request, driver = self.script_path.read_text(encoding="utf-8").split("\n", 1)
        assert request.startswith("const input = ") and request.endswith(";")
        assert "async function inspectMany" in driver
        self.requests.append(json.loads(request[len("const input = ") : -1]))
        if self.hung:
            try:
                # The worker accepted the request, but the browser/bridge
                # never returned a result (not an HTTP export mismatch).
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                self.cancelled = True
                raise
        return 'AI_MEMORY_DOCS_RESULT={"status":"inspected","matches":[true,false,true,false]}\n', 0


def _request():
    return {
        "action": "inspect_many",
        "entries": [{"id": document, "known": digest} for document, digest in _ENTRIES],
    }


async def test_batch_bridge_success_uses_one_ordered_read_only_request():
    worker = _ScriptWorker()
    assert await worker.inspect_many(_ENTRIES) == [True, False, True, False]
    assert worker.requests == [_request()]
    assert not worker.script_path.exists()


async def test_hung_batch_bridge_times_out_as_unknown_not_false_proof(monkeypatch):
    monkeypatch.setattr(web_docs_transport, "_INSPECT_BATCH_TIMEOUT", 0.02, raising=False)
    worker = _ScriptWorker(hung=True)
    # The outer cap prevents a broken implementation from hanging this test;
    # fallback requires DocsWebError from the earlier per-operation deadline.
    async with asyncio.timeout(0.25):
        with pytest.raises(DocsWebError) as error:
            await worker.inspect_many(_ENTRIES)
    assert error.value.code == "docs_web_uncertain"
    assert error.value.diagnostic == "worker_reply_timeout"
    assert worker.cancelled and worker.requests == [_request()]
    assert not worker.script_path.exists()


async def test_hung_batch_restarts_worker_and_falls_back_to_normal_inspect(tmp_path, monkeypatch):
    from test_store import conversation
    from test_web_docs_sync import Docs, Notebook

    from ai_memory.privacy import snapshot_sha256
    from ai_memory.segments import SegmentBuilder
    from ai_memory.store import Store
    from ai_memory.sync import SyncEngine
    from ai_memory.web_docs_background import BackgroundDocsTransport
    from ai_memory.web_docs_publication import enable_web_docs

    class SeedDocs(Docs):
        async def create(self, title):
            document = f"synthetic-readonly-doc-{len(self.documents)}"
            self.documents[document] = ""
            return document

    class FakeProcess:
        def __init__(self, hung):
            self.hung = hung
            self.stdin = self
            self.stdout = self
            self.returncode = None
            self.request = None
            self.cancelled = False
            self.closed = False

        def write(self, data):
            file = Path(data.decode().strip())
            prefix = file.read_text(encoding="utf-8").split("\n", 1)[0]
            self.request = json.loads(prefix.removeprefix("const input = ").removesuffix(";"))
            requests.append(self.request)

        async def drain(self):
            pass

        async def readline(self):
            if self.hung:
                assert self.request["action"] == "inspect_many"
                try:
                    await asyncio.Event().wait()
                except asyncio.CancelledError:
                    self.cancelled = True
                    raise
            # An unknown batch must fall back to normal inspection, rather
            # than the faster editor-only route for a confirmed negative export.
            assert self.request["action"] == "inspect"
            actual = snapshot_sha256(docs.documents[self.request["id"]])
            assert self.request["known"] == actual
            result = {"status": "ready", "hash": actual}
            return f"AI_MEMORY_DOCS_RESULT={json.dumps(result)}\n".encode()

        def close(self):
            self.closed = True

        async def wait(self):
            assert self.closed
            self.returncode = 0

    class FakeBackground(BackgroundDocsTransport):
        async def _start_worker(self):
            process = FakeProcess(hung=not workers)
            workers.append(process)
            self._process = process

    requests, workers = [], []
    monkeypatch.setattr(web_docs_transport, "_INSPECT_BATCH_TIMEOUT", 0.02)
    monkeypatch.setattr("ai_memory.web_docs_publication.split_document", lambda text: [text, "two"])
    docs, notebook = SeedDocs(), Notebook()
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", "synthetic")
        store.ingest(conversation())
        enable_web_docs(store, 3)
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "sync", docs_client=docs
        )
        assert (await engine.run_once())["completed"] == 1
        initial_revision = store.connection.execute("SELECT revision FROM segments").fetchone()[0]
        initial_writes = list(docs.writes)
        expected_reads = [
            {"id": doc, "known": snapshot_sha256(text)} for doc, text in docs.documents.items()
        ]
        bridge = FakeBackground(tmp_path / "unused-synthetic-storage")
        try:
            engine.docs_client = bridge
            async with asyncio.timeout(0.25):
                assert await engine._reconcile_mapped_sources() == []
            assert len(workers) == 2
            assert workers[0].cancelled and workers[0].closed and workers[0].returncode == 0
            assert not workers[1].cancelled and bridge._process is workers[1]
            assert requests == [
                {"action": "inspect_many", "entries": expected_reads},
                *({"action": "inspect", **entry} for entry in expected_reads),
            ]
            assert (
                store.connection.execute("SELECT revision FROM segments").fetchone()[0]
                == initial_revision
            )
            assert docs.writes == initial_writes
        finally:
            await bridge.release()
