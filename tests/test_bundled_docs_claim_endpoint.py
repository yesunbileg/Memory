import json
import os
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import make_retries_due
from test_web_docs_sync import Docs, Notebook

from ai_memory import rust_docs_claim_endpoint as writer
from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory.archive_lock import current_archive_lock_fd
from ai_memory.notebook import NotebookLMError
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs
from ai_memory.web_docs_transport import DocsWebError


class Crash(BaseException):
    """Simulate caller death between native journal commit and any provider effect."""


@pytest.fixture
def endpoint_clock(monkeypatch):
    value = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not value:
        pytest.skip("requires the built sync clock")
    binary = Path(value)
    monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    return binary, writer._run_local_rust


@pytest.mark.parametrize(
    "fault",
    [
        "none",
        "create_worker_ack",
        "link_worker_ack",
        "create_crash",
        "link_crash",
        "create_remote_ack",
        "link_remote_ack",
        "create_definite",
        "link_definite",
        "create_drift",
    ],
)
async def test_docs_create_and_link_local_fences_preserve_exactly_once_provider_effects(
    fault,
    tmp_path,
    monkeypatch,
    endpoint_clock,
):
    binary, actual = endpoint_clock
    path = tmp_path / "archive"
    output = tmp_path / "out"
    creates, links, finds, plans = [], [], [], []
    attempted = set()

    class GuardedDocs(Docs):
        async def create(self, title):
            row = store.connection.execute(
                "SELECT creating,document_id FROM google_docs_parts"
            ).fetchone()
            assert tuple(row) == (1, None)
            if fault == "create_definite" and "create" not in attempted:
                attempted.add("create")
                raise DocsWebError("docs_web_unavailable", definitely_not_sent=True)
            identity = await super().create(title)
            creates.append((title, identity))
            if fault == "create_remote_ack":
                raise DocsWebError("docs_web_create_uncertain")
            return identity

        async def call(self, action, **kwargs):
            if action == "find":
                finds.append(kwargs["title"])
                return {"ids": [doc for title, doc in creates if title == kwargs["title"]]}
            return await super().call(action, **kwargs)

    class GuardedNotebook(Notebook):
        invisible = False

        async def add_document(self, document_id, title):
            assert store.connection.execute(
                "SELECT linking,source_id FROM google_docs_parts WHERE document_id=?",
                (document_id,),
            ).fetchone()[:] == (1, None)
            if fault == "link_definite" and "link" not in attempted:
                attempted.add("link")
                error = NotebookLMError("synthetic failure", "network_error")
                error.definitely_not_sent = True
                raise error
            identity = await super().add_document(document_id, title)
            links.append((document_id, identity))
            if fault == "link_remote_ack":
                self.invisible = True
                raise NotebookLMError("synthetic lost registration result", "network_error")
            return identity

        async def list_sources(self):
            if self.invisible:
                return []
            return await super().list_sources()

    docs, notebook = GuardedDocs(), GuardedNotebook()

    def invoke(argv, **kwargs):
        assert argv[:2] == [str(binary), "--claim-docs-endpoint"]
        fd = int(argv[2])
        assert kwargs["pass_fds"] == (fd,)
        assert kwargs["inherited_stdin"] == current_archive_lock_fd(path)
        packet = json.loads(os.pread(fd, 48 * 1024, 0))
        action = packet["action"]
        plans.append(action)
        assert "fixture-notebook" not in repr(packet)
        if fault == "create_drift" and plans.count("create") == 1 and action == "create":
            with store.connection:
                store.connection.execute("UPDATE segments SET revision=revision+1")
            response = actual(argv, **kwargs)
            assert json.loads(response)["status"] == "conflict"
            return response
        response = actual(argv, **kwargs)
        assert json.loads(response)["status"] == "committed"
        if fault == f"{action}_worker_ack":
            raise _BridgeError("synthetic lost reply after committed local fence")
        if fault == f"{action}_crash":
            raise Crash
        return response

    monkeypatch.setattr(writer, "_run_local_rust", invoke)
    with Store(path) as store:
        store.set_setting("notebook_id", "fixture-notebook")
        store.ingest(conversation())
        enable_web_docs(store, 8)
        engine = SyncEngine(store, SegmentBuilder(store), notebook, output, docs_client=docs)
        if fault in {"create_crash", "link_crash"}:
            with pytest.raises(Crash):
                await engine.run_once()
        else:
            initial = await engine.run_once()
            if fault in {"none", "create_worker_ack", "link_worker_ack"}:
                assert initial["completed"] == 1
            else:
                assert initial["completed"] == 0 and initial["blocked"]
        if fault == "create_drift":
            assert not creates and not links
            with store.connection:
                store.connection.execute("UPDATE segments SET revision=revision-1")

    with Store(path, existing=True) as store:
        make_retries_due(store)
        notebook.invisible = False
        engine = SyncEngine(store, SegmentBuilder(store), notebook, output, docs_client=docs)
        if fault in {"create_crash", "link_crash"}:
            held = await engine.run_once()
            if fault == "create_crash":
                assert held["blocked"][0]["reason"] == "docs_web_create_uncertain"
                assert not creates and not links
                raw = store.connection.execute(
                    "SELECT value FROM checkpoints WHERE key LIKE 'docs-create-name:%'"
                ).fetchone()[0]
                docs.documents["independent-doc"] = ""
                creates.append((json.loads(raw), "independent-doc"))
            else:
                assert held["blocked"][0]["reason"] == "docs_web_link_uncertain"
                assert len(creates) == 1 and not links
                (doc,) = docs.documents
                notebook.sources["independent-link"] = {
                    "title": "Docs 001.1",
                    "ready": False,
                    "drive_document_id": doc,
                }
                links.append((doc, "independent-link"))
            make_retries_due(store)
        await engine.run_once()
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"
        assert tuple(
            store.connection.execute("SELECT creating,linking FROM google_docs_parts").fetchone()
        ) == (0, 0)
    assert len(creates) == len(links) == len(docs.writes) == 1
    assert plans.count("create") == (2 if fault in {"create_definite", "create_drift"} else 1)
    assert plans.count("link") == (2 if fault == "link_definite" else 1)
    assert bool(finds) is (fault in {"create_crash", "create_remote_ack"})


async def test_native_endpoint_claims_match_portable_durable_bytes_and_effect_order(
    tmp_path,
    monkeypatch,
    endpoint_clock,
):

    _, actual = endpoint_clock
    installed = owner.rust_live_sync_clock
    plans = []
    snapshots = []
    frozen = 1_756_303_408.193_887

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(frozen, tz=tz)

    def trace(argv, **kwargs):
        fd = int(argv[2])
        request = json.loads(os.pread(fd, 48 * 1024, 0))
        output = actual(argv, **kwargs)
        plans.append((request["action"], json.loads(output)["status"]))
        return output

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: frozen)
    monkeypatch.setattr("ai_memory.web_docs_journal.uuid4", lambda: SimpleNamespace(hex="ab" * 16))
    monkeypatch.setattr(writer, "_run_local_rust", trace)
    for lane, helper in [
        ("portable", SimpleNamespace(_binary=lambda: tmp_path / "missing")),
        ("native", installed),
    ]:
        monkeypatch.setattr(owner, "rust_live_sync_clock", helper)
        root = tmp_path / lane
        root.mkdir(mode=0o700)
        with Store(root / "archive") as store:
            store.set_setting("archive_instance_id", "bb" * 16)
            store.set_setting("receipt_key", "aa" * 32)
            store.set_setting("notebook_id", "fixture")
            store.ingest(conversation())
            enable_web_docs(store, 8)
            docs, notebook = Docs(), Notebook()
            result = await SyncEngine(
                store, SegmentBuilder(store), notebook, root / "output", docs_client=docs
            ).run_once()
            snapshots.append(
                (result, docs.writes, notebook.operations, tuple(store.connection.iterdump()))
            )
    assert snapshots[0] == snapshots[1]
    assert plans == [("create", "committed"), ("link", "committed")]


async def test_native_link_claim_refuses_body_when_written_digest_is_corrupted(
    tmp_path,
    monkeypatch,
    endpoint_clock,
):
    from ai_memory import web_docs_publication

    binary, actual = endpoint_clock
    original = web_docs_publication.claim_docs_endpoint
    receipts = []
    altered = False

    def inject(store, approval, part, action, **kwargs):
        nonlocal altered
        if action == "link" and not altered:
            altered = True
            # Changed after the existing editor proof, but before the native
            # packet is prepared. Raw journal bytes and current DB hash are
            # both presented accurately; only the native content check sees
            # that they no longer agree.
            with store.connection:
                store.connection.execute("UPDATE google_docs_parts SET written_hash=?", ("0" * 64,))
        return original(store, approval, part, action, **kwargs)

    def record(argv, **kwargs):
        assert argv[:2] == [str(binary), "--claim-docs-endpoint"]
        request = json.loads(os.pread(int(argv[2]), 48 * 1024, 0))
        response = actual(argv, **kwargs)
        receipts.append((request["action"], json.loads(response)["status"]))
        return response

    monkeypatch.setattr(web_docs_publication, "claim_docs_endpoint", inject)
    monkeypatch.setattr(writer, "_run_local_rust", record)
    docs, notebook = Docs(), Notebook()
    path = tmp_path / "archive"
    with Store(path) as store:
        store.set_setting("notebook_id", "fixture")
        store.ingest(conversation())
        enable_web_docs(store, 8)
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "out", docs_client=docs
        )
        first = await engine.run_once()
        assert first["blocked"][0]["reason"] == "docs_web_link_uncertain"
        assert not notebook.sources
        assert store.connection.execute(
            "SELECT source_id,linking FROM google_docs_parts"
        ).fetchone()[:] == (
            None,
            0,
        )
        make_retries_due(store)
        assert (await engine.run_once())["completed"] == 1
    assert receipts == [("create", "committed"), ("link", "conflict"), ("link", "committed")]
    assert len(docs.writes) == len(notebook.sources) == 1
