import json

import pytest
from test_store import conversation
from test_sync import Remote

from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.parametrize("change", ["replacement_missing", "predecessor_reappeared"])
async def test_multiple_predecessors_stop_when_fresh_inventory_invalidates_plan(tmp_path, change):
    class DisappearingReplacement(Remote):
        async def delete(self, source_id):
            await super().delete(source_id)
            if source_id == original:
                if change == "replacement_missing":
                    self.sources.pop(replacement["id"])
                else:
                    self.sources[second] = second_payload

        async def upload(self, path, title):
            source = await super().upload(path, title)
            replacement["id"] = source
            return source

    remote = DisappearingReplacement()
    replacement = {}
    with Store(tmp_path / "archive.sqlite") as store:
        data = conversation()
        store.ingest(data)
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 1
        original = replacement["id"]
        second = "other-owned-predecessor"
        second_payload = dict(remote.sources[original])
        if change == "replacement_missing":
            remote.sources[second] = second_payload
        data["messages"][0]["text"] += " revised"
        store.ingest(data)
        engine.builder.build()
        engine._enqueue()
        with store.connection:
            store.connection.execute("INSERT INTO registered_sources VALUES(?)", (second,))
            store.connection.execute(
                "UPDATE sync_jobs SET old_source_ids=? WHERE stage='pending'",
                (json.dumps([original, second]),),
            )
        await engine.run_once()
        assert ("delete", original) in remote.operations
        assert ("delete", second) not in remote.operations
        assert second in remote.sources
        assert (
            store.connection.execute("SELECT stage FROM sync_jobs WHERE revision=2").fetchone()[0]
            != "done"
        )
