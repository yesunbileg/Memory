"""Regression on the exact local Markdown bytes approved at the send boundary."""

import hashlib

import pytest
from test_store import conversation
from test_sync import Remote

from ai_memory.privacy import MASKING_POLICY
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "edit", [None, "missing", "different", "wrong-policy", "new-title", "uncertain"]
)
async def test_markdown_dispatch_rechecks_immutable_approval_after_inventory(tmp_path, edit):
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
                    if edit == "missing":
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
        await engine.run_once()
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
