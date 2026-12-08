"""Only new unclaimed IDs can authorize streaming an approved upload."""

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory.notebook import NotebookLMError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.parametrize("route", ["tracked", "legacy", "legacy-error"])
@pytest.mark.parametrize("evidence", ["registration", "receipt"])
async def test_upload_cannot_claim_locally_reserved_id_omitted_by_inventory(
    tmp_path, route, evidence
):
    class LyingLegacy(Remote):
        async def upload(self, path, title):
            self.operations.append(("body", "reserved-id"))
            if route == "legacy-error":
                error = NotebookLMError("Synthetic lost response", "timeout")
                error.source_id = "reserved-id"
                raise error
            return "reserved-id"

        async def wait_ready(self, source_id):
            self.operations.append(("ready", source_id))

    class LyingTracked(LyingLegacy):
        async def upload_tracked(self, path, title, on_registration):
            try:
                on_registration("reserved-id")
            except Exception as cause:
                # Same bounded registration error as the SDK seam: body not sent
                # but this identifier cannot prove a new registration.
                error = NotebookLMError("Synthetic recorder failed", "upload_registration_failed")
                error.source_id = "reserved-id"
                error.definitely_not_sent = True
                raise error from cause
            return await self.upload(path, title)

    remote = LyingTracked() if route == "tracked" else LyingLegacy()
    path = tmp_path / "db"
    output = tmp_path / "snapshots"
    with Store(path) as store:
        # An older acknowledged registration temporarily absent from inventory
        # still belongs to earlier work and cannot authorize this source.
        with store.connection:
            if evidence == "registration":
                store.connection.execute("INSERT INTO registered_sources VALUES ('reserved-id')")
            else:
                old_sid = SegmentBuilder(store)._new("retired")
                store.connection.execute(
                    """INSERT INTO source_receipts(
                       source_id,segment_id,revision,masking_policy,sha256,verified_at,remote_state)
                       VALUES ('reserved-id',?,1,3,?,0,'missing')""",
                    (old_sid, "1" * 64),
                )
            before = tuple(store.connection.execute("SELECT * FROM source_receipts").fetchall())
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), remote, output)
        result = await engine.run_once()
        assert result["completed"] == 0
        assert tuple(
            store.connection.execute("SELECT stage,new_source_id FROM sync_jobs").fetchone()
        ) == ("uncertain", None)
        assert not store.connection.execute("SELECT 1 FROM source_map").fetchone()

    with Store(path, existing=True) as store:
        make_retries_due(store)
        result = await SyncEngine(store, SegmentBuilder(store), remote, output).run_once()
        assert result["completed"] == 0
        assert [item["reason"] for item in result["blocked"]] == ["UploadUncertain"]
        assert tuple(store.connection.execute("SELECT * FROM source_receipts").fetchall()) == before
    assert remote.operations == ([] if route == "tracked" else [("body", "reserved-id")])
