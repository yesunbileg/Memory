"""Malformed inventory must not authorize deletion of an earlier publication."""

from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


async def test_duplicate_replacement_inventory_keeps_predecessor_until_valid_observation(tmp_path):
    class DuplicateReplacementRemote(Remote):
        conflicting_id = None

        async def list_sources(self):
            sources = await super().list_sources()
            if self.conflicting_id is None:
                return sources
            # The actual replacement is unready. A contradictory repeat makes
            # last-row dict projection incorrectly appear to prove readiness.
            stale_ready = next(row for row in sources if row["id"] == self.conflicting_id)
            return [*sources, {**stale_ready, "ready": True}]

    with Store(tmp_path / "db") as store:
        original = conversation()
        store.ingest(original)
        remote = DuplicateReplacementRemote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 1
        predecessor = next(iter(remote.sources))
        original["messages"][0]["text"] = "New revision awaiting indexing"
        store.ingest(original)
        remote.fail_delete = True
        await engine.run_once()
        job_id, replacement, stage = store.connection.execute(
            "SELECT id,new_source_id,stage FROM sync_jobs ORDER BY id DESC LIMIT 1"
        ).fetchone()
        assert stage == "cleanup"
        assert predecessor != replacement and predecessor in remote.sources

        remote.fail_delete = False
        remote.sources[replacement]["ready"] = False
        remote.conflicting_id = replacement
        make_retries_due(store)
        before = len(remote.operations)
        result = await engine.run_once()
        assert predecessor in remote.sources
        assert remote.operations[before:] == []
        assert result["status"]["sync_status"] == "pending"
        assert result["blocked"] == [{"reason": "notebooklm_error"}]
        assert store.connection.execute(
            "SELECT stage,new_source_id FROM sync_jobs WHERE id=?", (job_id,)
        ).fetchone()[:] == ("cleanup", replacement)

        # Fail closed for this observation, not permanently: a valid listing
        # must allow readiness and cleanup without another upload.
        remote.conflicting_id = None
        make_retries_due(store)
        recovered = await engine.run_once()
        assert recovered["status"]["sync_status"] == "up_to_date"
        assert remote.operations[before:] == [("ready", replacement), ("delete", predecessor)]
