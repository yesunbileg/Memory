"""Synthetic provider omission after an acknowledged upload is not permission to resend."""

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory.notebook import NotebookLMError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.parametrize("tracked", [False, True])
async def test_acknowledged_upload_survives_temporary_inventory_and_readiness_omission(
    tmp_path, tracked
):
    class TemporarilyOmitted(Remote):
        omitted = True

        async def list_sources(self):
            return [] if self.omitted else await super().list_sources()

        async def wait_ready(self, source_id):
            if self.omitted:
                raise NotebookLMError("Synthetic source temporarily unavailable.", "remote_missing")
            await super().wait_ready(source_id)

    class TrackedOmission(TemporarilyOmitted):
        async def upload_tracked(self, path, title, on_registration):
            source_id = f"source-{len(self.operations) + 1}"
            on_registration(source_id)
            assert await self.upload(path, title) == source_id
            return source_id

    remote = TrackedOmission() if tracked else TemporarilyOmitted()
    archive = tmp_path / "archive.sqlite"
    output = tmp_path / "sync"
    with Store(archive) as store:
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), remote, output)
        first = await engine.run_once()
        assert [item["reason"] for item in first["blocked"]] == ["remote_missing"]
        original = next(iter(remote.sources))

    for _ in range(2):
        with Store(archive, existing=True) as store:
            make_retries_due(store)
            result = await SyncEngine(store, SegmentBuilder(store), remote, output).run_once()
            assert result["completed"] == 0
            assert [item["reason"] for item in result["blocked"]] == ["remote_missing"]
            assert list(remote.sources) == [original]
            assert tuple(
                store.connection.execute("SELECT stage, new_source_id FROM sync_jobs").fetchone()
            ) == ("processing", original)

    remote.omitted = False
    with Store(archive, existing=True) as store:
        make_retries_due(store)
        assert (await SyncEngine(store, SegmentBuilder(store), remote, output).run_once())[
            "completed"
        ] == 1
        assert (
            store.connection.execute("SELECT source_id FROM source_map").fetchone()[0] == original
        )
    assert [operation for operation, _ in remote.operations] == ["upload", "ready"]
