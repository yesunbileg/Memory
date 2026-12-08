import pytest
from test_sync import Remote, add_legacy_source, conversation

from ai_memory.notebook import NotebookLMError
from ai_memory.publication import cleanup_legacy_sources, observe_inventory
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.parametrize("operation", ["observe", "cleanup"])
async def test_other_inventory_readers_do_not_adopt_duplicate_source_ids(tmp_path, operation):
    class ContradictoryRemote(Remote):
        duplicate = False

        async def list_sources(self):
            rows = await super().list_sources()
            if not self.duplicate:
                return rows
            current = next(source for source in rows if source["id"] != "legacy-raw")
            return [*rows, {**current, "ready": True}]

    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation())
        builder = SegmentBuilder(store)
        builder.build()
        remote = ContradictoryRemote()
        title, _ = add_legacy_source(store, builder, remote)
        with store.connection:
            store.connection.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id)
                   VALUES('SEG-001',1,?,'done','legacy-raw')""",
                (title,),
            )
        engine = SyncEngine(store, builder, remote, tmp_path / "uploads")
        assert (await engine.run_once())["completed"] == 1
        (current,) = store.connection.execute("SELECT source_id FROM source_map").fetchone()
        assert set(remote.sources) == {"legacy-raw", current}
        remote.sources[current]["ready"] = False
        remote.duplicate = True
        before = remote.operations.copy()
        old_receipts = store.connection.execute("SELECT * FROM source_receipts").fetchall()

        with pytest.raises(NotebookLMError, match="invalid or repeated source IDs"):
            if operation == "observe":
                observe_inventory(store, await remote.list_sources())
            else:
                await cleanup_legacy_sources(store, remote, ["legacy-raw"])
        assert "legacy-raw" in remote.sources
        assert remote.operations == before
        assert store.connection.execute("SELECT * FROM source_receipts").fetchall() == old_receipts

        remote.duplicate = False
        remote.sources[current]["ready"] = True
        assert (await cleanup_legacy_sources(store, remote, ["legacy-raw"]))["deleted"] == [
            "legacy-raw"
        ]
