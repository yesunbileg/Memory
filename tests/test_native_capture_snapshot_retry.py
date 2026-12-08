"""Discard a stale inventory on capture without weakening immutable approval."""

import json
import os

import pytest
from test_native_sync_job_installed import admit_archive
from test_store import conversation
from test_sync import Remote

from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired native runtime",
)


@pytest.mark.asyncio
@pytest.mark.parametrize("fault", [None, "approval", "account", "attempt", "missing"])
async def test_capture_discards_inventory_without_widening_publication(tmp_path, fault):
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    chat = conversation()
    chat["messages"][0]["text"] = "old synthetic capture"
    snapshots = []

    class CaptureRemote(Remote):
        checks = 0

        async def list_sources(self):
            self.checks += 1
            if self.checks == 1:
                with Store(path, existing=True) as writer:
                    db = writer.connection
                    snapshots.append(tuple(db.execute(
                        "SELECT * FROM outbound_revisions"
                    ).fetchone()))
                    chat["messages"][0]["text"] = "new synthetic capture"
                    writer.ingest(chat)
                    with db:
                        if fault == "approval":
                            db.execute("UPDATE outbound_revisions SET masking_policy=1")
                        elif fault == "account":
                            db.execute(
                                "INSERT OR REPLACE INTO settings VALUES('notebook_identity',?)",
                                (json.dumps("different synthetic account"),),
                            )
                        elif fault == "attempt":
                            job_id = db.execute("SELECT id FROM sync_jobs").fetchone()[0]
                            db.execute("INSERT INTO checkpoints VALUES(?,?)",
                                       (f"markdown-attempt-binding:{job_id}", "{}"))
                        elif fault == "missing":
                            db.execute("UPDATE sync_jobs SET stage='missing'")
            return await super().list_sources()

        async def upload(self, path, title):
            assert self.checks >= 2  # never reuse inventory from before capture
            assert b"new synthetic capture" in path.read_bytes()
            assert b"old synthetic capture" not in path.read_bytes()
            return await super().upload(path, title)

    provider = CaptureRemote()
    with Store(path) as store:
        admit_archive(store)
        store.ingest(chat)
        result = await SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md").run_once()
        db = store.connection
        old = tuple(db.execute(
            "SELECT * FROM outbound_revisions WHERE segment_id=? AND revision=?",
            snapshots[0][:2],
        ).fetchone())
        if fault is None:
            assert result["blocked"] == []
            assert result["completed"] == 1
            assert [action for action, _ in provider.operations] == ["upload", "ready"]
            assert old == snapshots[0]
            assert db.execute("SELECT count(*) FROM outbound_revisions").fetchone()[0] == 2
        else:
            assert result["blocked"] == [
                {"segment_id": snapshots[0][0], "reason": "outbound_snapshot_conflict"}
            ]
            assert not provider.operations and not provider.sources
            assert result["completed"] == 0
            assert old == (snapshots[0][:2] + (1,) + snapshots[0][3:]
                           if fault == "approval" else snapshots[0])
            assert db.execute("SELECT count(*) FROM outbound_revisions").fetchone()[0] == 1
            assert db.execute("SELECT count(*) FROM source_map").fetchone()[0] == 0
            assert db.execute("SELECT count(*) FROM source_receipts").fetchone()[0] == 0
