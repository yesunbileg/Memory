"""Regression on the exact local Markdown bytes approved at the send boundary."""

import hashlib

import pytest
from test_store import conversation
from test_sync import Remote

from ai_memory import cold_archive
from ai_memory.cli import sync_archive
from ai_memory.privacy import MASKING_POLICY
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "edit",
    [None, "missing", "missing-hybrid", "different", "wrong-policy", "new-title", "uncertain"],
)
async def test_markdown_dispatch_rechecks_immutable_approval_after_inventory(
    tmp_path, monkeypatch, edit
):
    path = tmp_path / "archive.sqlite"

    class RacingInventory(Remote):
        checked = False

        async def list_sources(self):
            if not self.checked:
                self.checked = True
                with Store(path, existing=True) as writer, writer.connection as db:
                    snapshot = db.execute(
                        """SELECT o.masking_policy,o.sha256,o.snapshot,j.title
                           FROM outbound_revisions o JOIN sync_jobs j USING(segment_id,revision)"""
                    ).fetchone()
                    assert snapshot["masking_policy"] == MASKING_POLICY
                    assert hashlib.sha256(snapshot["snapshot"]).hexdigest() == snapshot["sha256"]
                    assert snapshot["title"].endswith(f"-{snapshot['sha256'][:16]}.md")
                    if edit in {"missing", "missing-hybrid"}:
                        db.execute("DELETE FROM outbound_revisions")
                    elif edit == "different":
                        blob = b"Other synthetic bytes that were not approved"
                        db.execute(
                            "UPDATE outbound_revisions SET snapshot=?,sha256=?",
                            (blob, hashlib.sha256(blob).hexdigest()),
                        )
                    elif edit == "wrong-policy":
                        db.execute("UPDATE outbound_revisions SET masking_policy=1")
                    elif edit == "new-title":
                        db.execute("UPDATE sync_jobs SET title='another-synthetic-title.md'")
                    elif edit == "uncertain":
                        db.execute("UPDATE sync_jobs SET stage='uncertain',prior_source_ids='[]'")
            return await super().list_sources()

    with Store(path) as store:
        store.ingest(conversation())
        remote = RacingInventory()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        if edit == "missing-hybrid":

            async def no_second_drain(_result):
                assert _result["blocked"][0]["reason"] == "outbound_snapshot_conflict"
                pytest.fail("A conflicting approval must not enter the same run's archive flow")

            store.set_setting(cold_archive.ENABLED, True)
            store.set_setting("notebook_id", "synthetic-notebook")
            enable_web_docs(store, 1)
            engine.docs_client = object()
            monkeypatch.setattr(cold_archive, "stage_unassigned", lambda _builder: None)
            monkeypatch.setattr(cold_archive, "markdown_segment", lambda *_args: True)
            monkeypatch.setattr(engine, "_archive_inactive", no_second_drain)
        result = await engine.run_once()
        assert remote.checked
        upload_calls = [operation for operation in remote.operations if operation[0] == "upload"]
        job = store.connection.execute("SELECT * FROM sync_jobs").fetchone()
        if edit is None:
            assert len(upload_calls) == 1
            assert job["stage"] == "done"
            assert (
                store.connection.execute("SELECT count(*) FROM source_receipts").fetchone()[0] == 1
            )
        else:
            assert not upload_calls
            assert not remote.sources
            assert job["stage"] == ("uncertain" if edit == "uncertain" else "pending")
            assert job["prior_source_ids"] == ("[]" if edit == "uncertain" else None)
            assert (
                store.connection.execute("SELECT count(*) FROM source_receipts").fetchone()[0] == 0
            )
            assert not store.connection.execute(
                "SELECT 1 FROM checkpoints WHERE key GLOB 'markdown-upload-name:*'"
            ).fetchone()
            if edit in {"missing", "missing-hybrid", "different", "wrong-policy"}:
                expected = {
                    "segment_id": job["segment_id"],
                    "reason": "outbound_snapshot_conflict",
                }
                assert result["blocked"] == [expected]
                assert result["deferred"] == 1
                if edit in {"different", "wrong-policy"}:
                    read_saved = "SELECT * FROM outbound_revisions ORDER BY segment_id,revision"
                    saved = store.connection.execute(read_saved).fetchall()
                    repeated = await engine.run_once()
                    assert repeated["blocked"] == [expected]
                    assert repeated["completed"] == 0
                    assert store.connection.execute(read_saved).fetchall() == saved
                    assert store.connection.execute("SELECT * FROM sync_jobs").fetchone() == job
                    assert not any(op[0] == "upload" for op in remote.operations)
            else:
                assert result["blocked"] == []
                assert result["deferred"] == 1


async def test_sync_reports_snapshot_conflict_after_worker_exits(tmp_path, monkeypatch):
    path = tmp_path / "archive.sqlite"

    class OfflineNotebook(Remote):
        async def close(self):
            pass

    remote = OfflineNotebook()
    monkeypatch.setattr("ai_memory.notebook.NotebookLMAdapter", lambda *_args: remote)
    with Store(path) as store:
        store.ingest(conversation())
        store.set_setting("notebook_id", "synthetic-notebook")
        with store.connection as db:
            SegmentBuilder(store).build()
            job_segment = db.execute("SELECT id,revision FROM segments").fetchone()
            store.save_outbound(*job_segment, "Different synthetic snapshot")

        first = await sync_archive(store)
        assert first["blocked"] == [
            {"reason": "outbound_snapshot_conflict", "segment_id": job_segment["id"]}
        ]
        assert store.status()["sync_preflight_errors"] == [{"reason": "outbound_snapshot_conflict"}]
        assert [op for op in remote.operations if op[0] == "upload"] == []
