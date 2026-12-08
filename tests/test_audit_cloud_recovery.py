import os

import pytest
from test_sync import Remote, conversation
from test_web_docs_sync import Docs, Notebook

from ai_memory import auto_publish
from ai_memory.publication import allowed_sources
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SnapshotError, SyncEngine
from ai_memory.web_docs_publication import (
    docs_recovery,
    docs_source_ownership,
    enable_web_docs,
)
from ai_memory.web_docs_transport import DocsWebError


def prepare(tmp_path, store, remote, docs=None):
    store.set_setting("notebook_id", "synthetic")
    store.ingest(conversation())
    if docs is not None:
        enable_web_docs(store, "background")
    builder = SegmentBuilder(store)
    segment = builder.build()[0]["id"]
    return segment, SyncEngine(store, builder, remote, tmp_path / "sync", docs_client=docs)


def retry_now(store):
    with store.connection:
        store.connection.execute("UPDATE sync_jobs SET next_attempt=0")


class FindableDocs(Docs):
    async def call(self, action, **kwargs):
        if action == "find":
            title = kwargs["title"]
            return {"ids": [doc for doc, name in self.titles.items() if name == title]}
        return await super().call(action, **kwargs)


async def test_create_and_link_crash_recovery_has_only_read_only_operator_guidance(tmp_path):
    docs, remote = FindableDocs(), Notebook()
    with Store(tmp_path / "memory.sqlite") as store:
        sid, engine = prepare(tmp_path, store, remote, docs)
        with store.connection:
            store.connection.execute(
                "INSERT INTO google_docs_parts(segment_id,part,creating) VALUES (?,0,1)", (sid,)
            )
        first = await engine.run_once()
        assert first["blocked"][0]["reason"] == "docs_web_create_uncertain"
        before = tuple(store.connection.iterdump())
        pending = docs_recovery(store, sid)["docs_recovery"][0]
        assert pending["state"] == "create_uncertain" and pending["drive_creation_title"]
        assert tuple(store.connection.iterdump()) == before
        assert not docs.documents and not remote.sources
        retry_now(store)
        assert (await engine.run_once())["blocked"][0]["reason"] == "docs_web_create_uncertain"
        assert not docs.documents

        # Synthetic operator resolution: a unique blank document and its exact
        # NotebookLM link exist; neither object is created by this retry.
        docs.documents["operator-doc"] = ""
        docs.titles["operator-doc"] = pending["drive_creation_title"]
        remote.sources["operator-link"] = {
            "title": "Operator's own link",
            "ready": True,
            "drive_document_id": "operator-doc",
        }
        with store.connection:
            store.connection.execute(
                "UPDATE google_docs_parts SET linking=1 WHERE segment_id=?", (sid,)
            )
        retry_now(store)
        result = await engine.run_once()
        assert result["completed"] == 1 and not result["blocked"]
        assert set(allowed_sources(store)) == {"operator-link"}
        assert docs_source_ownership(store, "operator-link") == "discovered"
        assert not store.connection.execute(
            "SELECT 1 FROM registered_sources WHERE source_id='operator-link'"
        ).fetchone()
        with pytest.raises(SnapshotError, match="ownership"):
            await engine._delete_verified("operator-link")
        assert ("delete", "operator-link") not in remote.operations
        assert docs_recovery(store, sid) == {"docs_recovery": []}


async def test_uncertain_link_waits_for_same_document_and_never_sends_again(tmp_path):
    docs, remote = FindableDocs(), Notebook()
    with Store(tmp_path / "memory.sqlite") as store:
        sid, engine = prepare(tmp_path, store, remote, docs)
        docs.documents["existing-doc"] = ""
        with store.connection:
            store.connection.execute(
                "INSERT INTO google_docs_parts(segment_id,part,document_id,linking) "
                "VALUES (?,0,'existing-doc',1)",
                (sid,),
            )
        for _ in range(2):
            retry_now(store)
            assert (await engine.run_once())["blocked"][0]["reason"] == "docs_web_link_uncertain"
        pending = docs_recovery(store)["docs_recovery"][0]
        assert pending["state"] == "link_uncertain" and pending["document_id"] == "existing-doc"
        assert not remote.sources and not allowed_sources(store)


async def test_same_ready_markdown_source_recovers_a_transient_omission_without_upload(tmp_path):
    remote = Remote()
    with Store(tmp_path / "memory.sqlite") as store:
        _, engine = prepare(tmp_path, store, remote)
        assert (await engine.run_once())["completed"] == 1
        (source_id,) = allowed_sources(store)
        original = remote.sources.pop(source_id)
        await engine.run_once()
        assert not allowed_sources(store)
        remote.sources["another-source"] = {"title": "unrelated", "ready": True}
        await engine.run_once()
        assert not allowed_sources(store)
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "missing"
        remote.sources[source_id] = original
        await engine.run_once()
        assert set(allowed_sources(store)) == {source_id}
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"
        assert len([op for op in remote.operations if op[0] == "upload"]) == 1
        assert not [op for op in remote.operations if op[0] == "delete"]


async def test_docs_reappearance_requires_independent_drive_identity(tmp_path):
    docs, remote = FindableDocs(), Notebook()
    with Store(tmp_path / "memory.sqlite") as store:
        _, engine = prepare(tmp_path, store, remote, docs)
        assert (await engine.run_once())["completed"] == 1
        (source_id,) = allowed_sources(store)
        source = remote.sources.pop(source_id)
        await engine.run_once()
        document_id = source.pop("drive_document_id")
        remote.sources[source_id] = source
        await engine.run_once()
        assert not allowed_sources(store)
        source["drive_document_id"] = document_id
        await engine.run_once()
        assert set(allowed_sources(store)) == {source_id}
        assert docs_source_ownership(store, source_id) == "created"


async def test_markdown_found_after_lost_response_cannot_be_deleted_on_replacement(tmp_path):
    remote = Remote()
    remote.lose_response = True
    with Store(tmp_path / "memory.sqlite") as store:
        _, engine = prepare(tmp_path, store, remote)
        assert (await engine.run_once())["blocked"]
        (only_candidate,) = remote.sources
        retry_now(store)
        assert (await engine.run_once())["completed"] == 1
        assert set(allowed_sources(store)) == {only_candidate}
        changed = conversation()
        changed["messages"][0]["text"] += " Synthetic new revision"
        store.ingest(changed)
        assert (await engine.run_once())["completed"] == 1
        assert only_candidate in remote.sources and only_candidate not in allowed_sources(store)
        assert ("delete", only_candidate) not in remote.operations


async def test_doc_auth_error_during_reconciliation_remains_actionable(tmp_path):
    class ExpiredDocs(FindableDocs):
        async def call(self, action, **kwargs):
            assert action == "find"
            raise DocsWebError("docs_web_auth_required", definitely_not_sent=True)

    docs, remote = ExpiredDocs(), Notebook()
    with Store(tmp_path / "memory.sqlite") as store:
        sid, engine = prepare(tmp_path, store, remote, docs)
        with store.connection:
            store.connection.execute(
                "INSERT INTO google_docs_parts(segment_id,part,creating) VALUES (?,0,1)", (sid,)
            )
        assert (await engine.run_once())["blocked"][0]["reason"] == "docs_web_auth_required"
        assert docs_recovery(store)["docs_recovery"][0]["state"] == "create_uncertain"
        assert not docs.documents


async def test_automatic_publisher_stops_on_docs_reauthentication(tmp_path, monkeypatch):
    from ai_memory import cli

    calls = []

    async def sync(_store, *, automatic):
        calls.append(automatic)
        assert len(calls) == 1
        return {"blocked": [{"reason": "docs_web_auth_required"}]}

    monkeypatch.setattr(cli, "sync_archive", sync)
    with Store(tmp_path / "memory.sqlite") as store:
        monkeypatch.setattr(store, "auto_sync_due", lambda: 0)
        with auto_publish._lock(store.path, ".publish-worker.lock") as owner:
            await auto_publish._publish(store, os.dup(owner))
        assert calls == [True]


@pytest.mark.parametrize(
    ("journal", "state"),
    [
        (
            '{"text":"local private fixture","pending":{"id":"private-nonce","text":"private target"}}',
            "write_unconfirmed",
        ),
        ('{"text":"local private fixture","repair":true}', "repair_unconfirmed"),
        ('{"text":"private malformed fixture",', "journal_unreadable"),
        ('{"text":"private target","pending":null}', "journal_unreadable"),
        ('{"text":"private target","pending":{"text":"private target"}}', "journal_unreadable"),
        ('{"text":"private target","repair":false}', "journal_unreadable"),
        (
            '{"text":"private target","repair":true,"pending":{"id":"private nonce","text":"private target"}}',
            "journal_unreadable",
        ),
    ],
)
@pytest.mark.parametrize("linking", [0, 1])
def test_docs_recovery_reports_write_state_without_reading_provider_or_echoing_model(
    tmp_path, journal, state, linking
):
    docs, remote = FindableDocs(), Notebook()
    with Store(tmp_path / "memory.sqlite") as store:
        sid, _ = prepare(tmp_path, store, remote, docs)
        with store.connection:
            store.connection.execute(
                "INSERT INTO google_docs_parts(segment_id,part,document_id,source_id,linking) "
                "VALUES (?,0,'synthetic-doc','synthetic-source',?)",
                (sid, linking),
            )
            store.connection.execute(
                "INSERT INTO checkpoints VALUES('docs-web:synthetic-doc',?)", (journal,)
            )
        before = tuple(store.connection.iterdump())
        (row,) = docs_recovery(store, sid)["docs_recovery"]
        assert row["state"] == state and row["part"] == 1 and row["segment_id"] == sid
        assert "private" not in str(row)
        assert "attach this same Doc" not in row["next_step"]
        assert docs_recovery(store, "unrelated") == {"docs_recovery": []}
        assert tuple(store.connection.iterdump()) == before
        assert not docs.documents and not remote.sources
