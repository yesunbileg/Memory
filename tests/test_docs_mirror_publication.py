import pytest
from test_sync import conversation
from test_web_docs_sync import Docs, Notebook

from ai_memory.notebook import NotebookLMError
from ai_memory.publication import allowed_sources
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs


async def test_sync_repairs_managed_doc_for_unchanged_archive_and_reindexes(tmp_path):
    docs = Docs()
    manual_text = "Accidental editor content outside SQLite 🧭"

    class IndexedNotebook(Notebook):
        indexed_receipts = []
        not_yet_indexed = False

        async def refresh_document(self, source_id, receipt, **kwargs):
            self.indexed_receipts.append(receipt)
            if self.not_yet_indexed:
                assert receipt != self.indexed_receipts[0]
                assert self.sources[source_id]["ready"] is True
                raise NotebookLMError("Synthetic stale index", "not_ready")
            await super().refresh_document(source_id, receipt, **kwargs)

    archive = tmp_path / "archive.sqlite"
    notebook = IndexedNotebook()
    with Store(archive) as store:
        store.set_setting("notebook_id", "test-notebook")
        store.ingest(conversation())
        enable_web_docs(store, 3)
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "sync", docs_client=docs
        )
        assert (await engine.run_once())["completed"] == 1
        (doc,) = docs.documents
        (source_id,) = allowed_sources(store)
        initial = allowed_sources(store)[source_id]
        original_message = tuple(
            store.connection.execute("SELECT text,content_hash FROM messages").fetchone()
        )
        docs.documents[doc] += "\n" + manual_text
        notebook.not_yet_indexed = True

        result = await engine.run_once()
        assert result["completed"] == 0 and result["docs_web_write_payload_bytes"] > 0
        assert result["blocked"][0]["reason"] == "not_ready"
        revised_snapshot = store.connection.execute(
            "SELECT snapshot FROM outbound_revisions ORDER BY revision DESC LIMIT 1"
        ).fetchone()[0]
        assert docs.documents[doc].split("\n", 1)[1] == bytes(revised_snapshot).decode()
        assert (
            tuple(store.connection.execute("SELECT text,content_hash FROM messages").fetchone())
            == original_message
        )
        assert not allowed_sources(store)
        assert set(docs.documents) == {doc} and set(notebook.sources) == {source_id}
        assert manual_text not in str(
            store.connection.execute("SELECT value FROM checkpoints").fetchall()
        )
        with store.connection:
            store.connection.execute("UPDATE sync_jobs SET next_attempt=0")

    with Store(archive, existing=True) as store:
        notebook.not_yet_indexed = False
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "sync", docs_client=docs
        )
        result = await engine.run_once()
        assert result["completed"] == 1 and result["docs_web_write_payload_bytes"] == 0
        assert notebook.indexed_receipts[-1] == notebook.indexed_receipts[-2]
        assert notebook.indexed_receipts[-1] != notebook.indexed_receipts[0]
        repaired = allowed_sources(store)[source_id]
        assert repaired["source_revision"] > initial["source_revision"]
        clean = await engine.run_once()
        assert clean["completed"] == 0 and clean["docs_web_write_payload_bytes"] == 0
        assert len(docs.writes) == 2


async def test_docs_sync_publishes_raw_policy_snapshot(tmp_path):
    from ai_memory.outbound_policy import OUTBOUND_POLICY

    raw = 'database_password:\n  default: "synthetic-example-only"'
    docs, notebook = Docs(), Notebook()
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", "synthetic-notebook")
        enable_web_docs(store, 3)
        chat = conversation()
        chat["messages"][0]["text"] = raw
        store.ingest(chat)
        report = await SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "sync", docs_client=docs
        ).run_once()
        assert report["completed"] == 1
        (document,) = docs.documents.values()
        (policy, snapshot) = store.connection.execute(
            "SELECT masking_policy,snapshot FROM outbound_revisions"
        ).fetchone()
        assert policy == OUTBOUND_POLICY
        assert document.split("\n", 1)[1] == snapshot.decode("utf-8")
        assert raw in document
        assert len(docs.writes) == 1


@pytest.mark.parametrize("window", ["inventory", "after-index"])
async def test_docs_publish_stops_if_approval_changes(tmp_path, window):
    from ai_memory.outbound_policy import OUTBOUND_POLICY

    archive = tmp_path / "archive.sqlite"

    class ChangingApproval(Notebook):
        expected = None

        def replace_approval(self):
            with Store(archive, existing=True) as writer, writer.connection:
                row = writer.connection.execute(
                    "SELECT snapshot FROM outbound_revisions"
                ).fetchone()
                if not row or self.expected:
                    return
                if window == "inventory":
                    self.expected = (row[0], OUTBOUND_POLICY + 1)
                else:
                    # Keep the digest field unchanged: the actual immutable
                    # bytes are part of approval, not just its claimed hash.
                    self.expected = (row[0] + b"\nchanged fixture", OUTBOUND_POLICY)
                writer.connection.execute(
                    "UPDATE outbound_revisions SET snapshot=?,masking_policy=?",
                    self.expected,
                )

        async def list_sources(self):
            if window == "inventory":
                self.replace_approval()
            return await super().list_sources()

        async def refresh_document(self, *args, **kwargs):
            await super().refresh_document(*args, **kwargs)
            if window == "after-index":
                self.replace_approval()

    docs, notebook = Docs(), ChangingApproval()
    output = tmp_path / "sync"
    for existing in (False, True):
        with Store(archive, existing=existing) as store:
            if not existing:
                store.set_setting("notebook_id", "synthetic-notebook")
                enable_web_docs(store, 3)
                store.ingest(conversation())
            result = await SyncEngine(
                store, SegmentBuilder(store), notebook, output, docs_client=docs
            ).run_once()
            assert notebook.expected
            assert result["completed"] == 0
            assert [row["reason"] for row in result["blocked"]] == ["outbound_snapshot_conflict"]
            if window == "inventory":
                assert not docs.documents and not docs.writes and not notebook.sources
            else:
                assert len(docs.documents) == len(docs.writes) == len(notebook.sources) == 1
            assert not store.connection.execute("SELECT 1 FROM source_map").fetchone()
            assert not store.connection.execute("SELECT 1 FROM source_receipts").fetchone()
            assert (
                tuple(
                    store.connection.execute(
                        "SELECT snapshot,masking_policy FROM outbound_revisions"
                    ).fetchone()
                )
                == notebook.expected
            )


@pytest.mark.parametrize(
    ("during_cleanup_recheck", "change", "reason"),
    [
        (False, "identity", "remote_missing"),
        (True, "identity", "remote_missing"),
        (True, "readiness", "not_ready"),
        (False, "sparse", "docs_web_link_uncertain"),
        (True, "sparse", "docs_web_link_uncertain"),
    ],
)
async def test_docs_cleanup_retains_predecessor_without_verified_replacement(
    tmp_path, monkeypatch, during_cleanup_recheck, change, reason
):
    monkeypatch.setattr("ai_memory.web_docs_journal.DOCS_LIMIT", 1170)

    class DriftingNotebook(Notebook):
        drift_on_refresh = False

        async def refresh_document(self, source_id, receipt, **kwargs):
            await super().refresh_document(source_id, receipt, **kwargs)
            if self.drift_on_refresh:
                self.drift_on_refresh = False
                if change == "readiness":
                    self.sources[source_id]["ready"] = False
                elif change == "sparse":
                    self.sources[source_id].pop("drive_document_id")
                else:
                    self.sources[source_id]["drive_document_id"] = "unrelated-document"

    path = tmp_path / "archive.sqlite"
    output = tmp_path / "sync"
    docs, notebook = Docs(), DriftingNotebook()
    chat = conversation()
    chat["messages"][0]["text"] = "Archived message with enough body text.\n" * 34
    with Store(path) as store:
        store.set_setting("notebook_id", "synthetic-notebook")
        store.ingest(chat)
        enable_web_docs(store, 3)
        engine = SyncEngine(store, SegmentBuilder(store), notebook, output, docs_client=docs)
        assert (await engine.run_once())["completed"] == 1
        primary, secondary = sorted(allowed_sources(store))
        primary_document = notebook.sources[primary]["drive_document_id"]

        chat["messages"][0]["text"] = "Shortened message."
        store.ingest(chat)
        if during_cleanup_recheck:
            notebook.fail_delete = True
            assert (await engine.run_once())["blocked"]
            notebook.fail_delete = False
            notebook.sources[primary]["ready"] = False
            with store.connection:
                store.connection.execute("UPDATE sync_jobs SET next_attempt=0")
        deletes_before = notebook.operations.count(("delete", secondary))
        notebook.drift_on_refresh = True
        blocked = await engine.run_once()
        if change == "readiness":
            assert notebook.sources[primary]["ready"] is False
        elif change == "sparse":
            assert "drive_document_id" not in notebook.sources[primary]
        else:
            assert notebook.sources[primary]["drive_document_id"] == "unrelated-document"
        assert notebook.operations.count(("delete", secondary)) == deletes_before
        assert blocked["completed"] == 0
        assert [item["reason"] for item in blocked["blocked"]] == [reason]
        assert set(notebook.sources) == {primary, secondary}
        if change != "sparse":
            assert not allowed_sources(store)
        with store.connection:
            store.connection.execute("UPDATE sync_jobs SET next_attempt=0")

    notebook.sources[primary]["drive_document_id"] = primary_document
    notebook.sources[primary]["ready"] = True
    with Store(path, existing=True) as store:
        engine = SyncEngine(store, SegmentBuilder(store), notebook, output, docs_client=docs)
        recovered = await engine.run_once()
        assert recovered["completed"] == 1 and recovered["docs_web_write_payload_bytes"] == 0
        assert notebook.operations.count(("delete", secondary)) == deletes_before + 1
        assert set(notebook.sources) == set(allowed_sources(store)) == {primary}
