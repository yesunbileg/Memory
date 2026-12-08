import json
import os
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import make_retries_due
from test_web_docs_sync import Docs, Notebook

from ai_memory import rust_docs_finish_create as writer
from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory.archive_lock import current_archive_lock_fd
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs
from ai_memory.web_docs_transport import DocsWebError


class Crash(BaseException):
    """Simulate restart after a native candidate or title WAL commit."""


@pytest.fixture
def create_clock(monkeypatch):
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
        "candidate_ack",
        "candidate_precommit",
        "candidate_crash",
        "title_provider_ack",
        "title_worker_ack",
        "title_crash",
        "title_binding_race",
    ],
)
async def test_candidate_and_verified_title_commits_never_duplicate_create_or_rename(
    fault,
    tmp_path,
    monkeypatch,
    create_clock,
):
    binary, actual = create_clock
    path = tmp_path / "archive"
    plans, creates, finds, title_reads, renames = [], [], [], [], []
    notebook = Notebook()

    class FakeDrive(Docs):
        async def create(self, title):
            identity = await super().create(title)
            creates.append((identity, title))
            self.titles[identity] = title
            return identity

        async def call(self, action, **kwargs):
            if action == "find":
                finds.append(kwargs["title"])
                return {
                    "ids": [did for did, title in self.titles.items() if title == kwargs["title"]]
                }
            return await super().call(action, **kwargs)

        async def confirm_title(self, doc, title):
            row = store.connection.execute(
                "SELECT document_id,creating FROM google_docs_parts"
            ).fetchone()
            assert tuple(row) == (doc, 1), "candidate must be durable before the editor can rename"
            title_reads.append((doc, self.titles[doc]))
            if self.titles[doc] != title:
                await super().confirm_title(doc, title)
                renames.append((doc, title))
                if fault == "title_provider_ack":
                    raise DocsWebError("docs_web_title_unconfirmed")

    docs = FakeDrive()

    def child(argv, **kwargs):
        assert argv[:2] == [str(binary), "--finish-docs-create"]
        fd = int(argv[2])
        assert kwargs["pass_fds"] == (fd,)
        assert kwargs["inherited_stdin"] == current_archive_lock_fd(path)
        packet = json.loads(os.pread(fd, 48 * 1024, 0))
        phase = packet["phase"]
        plans.append(phase)
        assert len(creates) == 1 and packet["document_id"] == creates[0][0]
        if phase == "candidate":
            assert packet["verified_title"] is None and not title_reads
            if fault == "candidate_precommit" and plans.count(phase) == 1:
                raise _BridgeError("candidate worker failure before commit")
        else:
            assert packet["verified_title"] == docs.titles[packet["document_id"]]
            if fault == "title_binding_race" and plans.count(phase) == 1:
                with store.connection:
                    store.connection.execute("UPDATE segments SET revision=revision+1")
        result = actual(argv, **kwargs)
        if phase == "confirmed_title" and fault == "title_binding_race" and plans.count(phase) == 1:
            assert json.loads(result)["status"] == "conflict"
            return result
        assert json.loads(result)["status"] == "committed"
        assert store.connection.execute(
            "SELECT document_id,creating FROM google_docs_parts"
        ).fetchone()[:] == (
            packet["document_id"],
            int(phase == "candidate"),
        )
        alias = "title" if phase == "confirmed_title" else phase
        if fault == f"{alias}_worker_ack" or fault == f"{alias}_ack":
            raise _BridgeError("native ACK lost after durable state")
        if fault == f"{alias}_crash":
            raise Crash
        return result

    monkeypatch.setattr(writer, "_run_local_rust", child)
    with Store(path) as store:
        store.set_setting("notebook_id", "fixture")
        enable_web_docs(store, 8)
        store.ingest(conversation())
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "out", docs_client=docs
        )
        if fault in {"candidate_crash", "title_crash"}:
            with pytest.raises(Crash):
                await engine.run_once()
        else:
            result = await engine.run_once()
            if fault in {"none", "candidate_ack", "title_worker_ack"}:
                assert result["completed"] == 1
            else:
                assert result["blocked"][0]["reason"] == (
                    "docs_web_create_uncertain"
                    if fault == "candidate_precommit"
                    else "docs_web_title_unconfirmed"
                )
        if fault == "title_binding_race":
            with store.connection:
                store.connection.execute("UPDATE segments SET revision=revision-1")

    with Store(path, existing=True) as store:
        make_retries_due(store)
        await SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "out", docs_client=docs
        ).run_once()
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"
        assert store.connection.execute(
            "SELECT document_id,creating FROM google_docs_parts"
        ).fetchone()[:] == (
            creates[0][0],
            0,
        )
    assert len(creates) == len(renames) == len(docs.writes) == len(notebook.sources) == 1
    assert len(finds) == int(fault == "candidate_precommit")
    assert len(title_reads) == (2 if fault in {"title_provider_ack", "title_binding_race"} else 1)
    assert plans.count("candidate") == (2 if fault == "candidate_precommit" else 1)
    assert plans.count("confirmed_title") == (2 if fault == "title_binding_race" else 1)


async def test_lost_browser_worker_before_candidate_keeps_unnamed_doc_held(
    tmp_path,
    monkeypatch,
    create_clock,
):
    actual = create_clock[1]
    create_effects = []
    finds = []
    invocations = []

    class LostWorker(Docs):
        async def create(self, title):
            doc = await super().create(title)
            create_effects.append(doc)
            # Mirrors the current driver's unresolved gap: the returned ID
            # never reaches the caller and the synthetic title was only a
            # worker cache key, not a persisted Drive name.
            self.titles[doc] = "Untitled document"
            raise DocsWebError("docs_web_create_uncertain")

        async def call(self, action, **kwargs):
            if action == "find":
                finds.append(kwargs["title"])
                return {
                    "ids": [doc for doc, title in self.titles.items() if title == kwargs["title"]]
                }
            return await super().call(action, **kwargs)

    docs = LostWorker()

    def observe(argv, **kwargs):
        invocations.append(argv)
        return actual(argv, **kwargs)

    monkeypatch.setattr(writer, "_run_local_rust", observe)
    path = tmp_path / "archive"
    notebook = Notebook()
    with Store(path) as store:
        store.set_setting("notebook_id", "fixture")
        enable_web_docs(store, 8)
        store.ingest(conversation())
        assert (
            await SyncEngine(
                store, SegmentBuilder(store), notebook, tmp_path / "out", docs_client=docs
            ).run_once()
        )["blocked"][0]["reason"] == "docs_web_create_uncertain"

    with Store(path, existing=True) as store:
        make_retries_due(store)
        assert (
            await SyncEngine(
                store, SegmentBuilder(store), notebook, tmp_path / "out", docs_client=docs
            ).run_once()
        )["blocked"][0]["reason"] == "docs_web_create_uncertain"
        assert store.connection.execute(
            "SELECT document_id,creating FROM google_docs_parts"
        ).fetchone()[:] == (
            None,
            1,
        )
    assert len(create_effects) == len(finds) == 1
    assert not invocations and not notebook.sources


async def test_created_document_receipt_and_title_match_portable_sql_state(
    tmp_path, monkeypatch, create_clock
):
    _, actual = create_clock
    installed = owner.rust_live_sync_clock
    results, statuses = [], []
    frozen = 1_756_303_408.193_887

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(frozen, tz=tz)

    def trace(argv, **kwargs):
        output = actual(argv, **kwargs)
        statuses.append(json.loads(output)["status"])
        return output

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: frozen)
    monkeypatch.setattr("ai_memory.web_docs_journal.uuid4", lambda: SimpleNamespace(hex="ab" * 16))
    monkeypatch.setattr(writer, "_run_local_rust", trace)
    for label, clock in (
        ("reference", SimpleNamespace(_binary=lambda: tmp_path / "missing")),
        ("native", installed),
    ):
        monkeypatch.setattr(owner, "rust_live_sync_clock", clock)
        directory = tmp_path / label
        directory.mkdir(mode=0o700)
        with Store(directory / "archive") as store:
            store.set_setting("archive_instance_id", "bb" * 16)
            store.set_setting("receipt_key", "aa" * 32)
            store.set_setting("notebook_id", "fixture")
            store.ingest(conversation())
            enable_web_docs(store, 8)
            docs, nb = Docs(), Notebook()
            result = await SyncEngine(
                store, SegmentBuilder(store), nb, directory / "out", docs_client=docs
            ).run_once()
            results.append(
                (
                    result,
                    docs.writes,
                    docs.titles,
                    nb.operations,
                    tuple(store.connection.iterdump()),
                )
            )
    assert results[0] == results[1]
    assert statuses == ["committed", "committed"]


async def test_recovered_candidate_named_for_a_different_archive_is_not_adopted(
    tmp_path,
    monkeypatch,
    create_clock,
):
    _, actual = create_clock
    path = tmp_path / "archive"
    invalid = "Docs 001.1 · wrong-folder"
    invocations = []
    provider_creates = []
    title_calls = []
    docs_name_key = "docs-create-name:SEG-001:0"

    class WrongName(Docs):
        async def create(self, title):
            doc = await super().create(title)
            provider_creates.append(doc)
            self.titles[doc] = invalid
            raise DocsWebError("docs_web_create_uncertain")

        async def call(self, action, **kwargs):
            if action == "find":
                assert kwargs["title"] == invalid
                return {"ids": [provider_creates[0]]}
            return await super().call(action, **kwargs)

        async def confirm_title(self, doc, title):
            title_calls.append((doc, title))
            return await super().confirm_title(doc, title)

    def verify(argv, **kwargs):
        result = actual(argv, **kwargs)
        invocations.append(json.loads(result)["status"])
        return result

    monkeypatch.setattr(writer, "_run_local_rust", verify)
    docs, notebook = WrongName(), Notebook()
    with Store(path) as store:
        store.set_setting("notebook_id", "fixture")
        store.set_setting("archive_instance_id", "bb" * 16)
        store.ingest(conversation())
        enable_web_docs(store, 8)
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "out", docs_client=docs
        )
        assert (await engine.run_once())["blocked"][0]["reason"] == "docs_web_create_uncertain"
        # Inject stale/corrupt hidden title state into this disposable archive.
        # The independent identity lookup matches that title, not this archive.
        with store.connection:
            store.connection.execute(
                "UPDATE checkpoints SET value=? WHERE key=?",
                (json.dumps(invalid, ensure_ascii=False), docs_name_key),
            )
    with Store(path, existing=True) as store:
        make_retries_due(store)
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "out", docs_client=docs
        )
        assert (await engine.run_once())["blocked"][0]["reason"] == "docs_web_create_uncertain"
        assert store.connection.execute(
            "SELECT document_id,creating FROM google_docs_parts"
        ).fetchone()[:] == (
            None,
            1,
        )
    assert invocations == ["conflict"]
    assert len(provider_creates) == 1 and not title_calls and not notebook.sources
