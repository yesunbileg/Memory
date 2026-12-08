"""The ordinary archive fence owns unexpected provider outcomes across lineage."""

import time
from datetime import datetime

import pytest
from test_inventory_inprocess import ffi  # noqa: F401 - pytest fixture discovery
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import rust_sync_holds as holds
from ai_memory import rust_sync_inventory_inprocess as scalar
from ai_memory.archive_lock import archive_lock
from ai_memory.notebook import NotebookLMError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

NOW = 1_800_000_000.0


@pytest.mark.usefixtures("ffi")
@pytest.mark.parametrize("automatic", [False, True])
async def test_ordinary_uncertain_ancestor_fences_two_generations_after_restart(
    tmp_path, monkeypatch, automatic
):
    assert scalar.prepare_inventory_planner()
    monkeypatch.setattr(time, "time", lambda: NOW)

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(NOW, tz=tz)

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)
    actual = holds.hold_graph_entry
    monkeypatch.delenv("AI_MEMORY_RUST_SYNC_RETRY_BIN", raising=False)
    monkeypatch.setattr(
        holds,
        "_run_local_rust",
        lambda *_args, **_kwargs: pytest.fail("no hold subprocess required"),
    )

    class RetainedProvider(Remote):
        invisible = True
        source = None

        def __init__(self):
            super().__init__()
            self.observations = []

        async def list_sources(self):
            response = [
                item
                for item in await super().list_sources()
                if not self.invisible or item["id"] != self.source
            ]
            self.observations.append(("inventory", tuple(item["id"] for item in response)))
            return response

        async def upload_tracked(self, file, title, callback):
            ident = await self.upload(file, title)
            callback(ident)
            if self.source is None:
                self.source = ident
                raise NotebookLMError("Synthetic lost HTTP finalize ACK", "network_error")
            return ident

        async def wait_ready(self, ident):
            self.observations.append(("ready", ident))
            if self.invisible and ident == self.source:
                raise NotebookLMError("synthetic transient omission", "remote_missing")
            return await super().wait_ready(ident)

    async def run_case(native):
        folder = tmp_path / ("scalar" if native else "portable")
        folder.mkdir(mode=0o700)
        path = folder / "archive.sqlite"
        remote = RetainedProvider()
        called = []

        def load():
            if not native:
                return None
            entry = actual()
            assert entry is not None

            def invoke(*args):
                answer = entry(*args)
                called.append((args, answer))
                return answer

            return invoke

        async def cycle(store):
            engine = SyncEngine(store, SegmentBuilder(store, target_words=3), remote, folder / "md")
            if automatic:
                with archive_lock(path):
                    return await engine._run_once_locked(automatic=True)
            return await engine.run_once()

        with monkeypatch.context() as lane:
            lane.setattr(holds, "hold_graph_entry", load)
            observed = []
            with Store(path) as store:
                store.set_setting("receipt_key", "67" * 32)
                store.ingest(conversation(external_id="initial-parent"))
                assert (await cycle(store))["completed"] == 0
                stage = store.connection.execute(
                    "SELECT stage,new_source_id,failure_phase FROM sync_jobs"
                ).fetchone()
                assert tuple(stage) == ("processing", remote.source, "finalize_uncertain")
                store.ingest(conversation(external_id="ordinary-successor"))
                SegmentBuilder(store, target_words=3).build()
                with store.connection:
                    store.connection.execute(
                        "UPDATE segments SET state='retired' WHERE id='SEG-001'"
                    )
                    store.connection.execute(
                        """INSERT INTO segments(id,state,revision,created_at)
                           VALUES('SEG-003','retired',1,'synthetic-middle')"""
                    )
                    # Mirror a compacted lineage: the active successor
                    # owns every merged message; the retired snapshot stays.
                    store.connection.execute(
                        """INSERT INTO segment_messages(segment_id,message_id,position)
                           SELECT 'SEG-002',message_id,position+100 FROM segment_messages
                           WHERE segment_id='SEG-001'"""
                    )
                    store.connection.execute(
                        "UPDATE segments SET content_hash='' WHERE id='SEG-002'"
                    )
                    store.connection.executemany(
                        "INSERT INTO segment_parents VALUES(?,?)",
                        [("SEG-002", "SEG-003"), ("SEG-003", "SEG-001")],
                    )
            for _ in range(2):
                with Store(path, existing=True) as store:
                    make_retries_due(store)
                    result = await cycle(store)
                    assert result["completed"] == 0
                    assert result["deferred"] >= 1
                    assert len(remote.operations) == 1
                    assert tuple(
                        store.connection.execute(
                            "SELECT stage,new_source_id FROM sync_jobs WHERE segment_id='SEG-002'"
                        ).fetchone()
                    ) == ("pending", None)
                    assert tuple(
                        store.connection.execute(
                            "SELECT stage,new_source_id FROM sync_jobs WHERE segment_id='SEG-001'"
                        ).fetchone()
                    ) == ("processing", remote.source)
                    observed.append((result, tuple(store.connection.iterdump())))

            remote.invisible = False
            with Store(path, existing=True) as store:
                make_retries_due(store)
                result = await cycle(store)
                assert result["completed"] == 1
                observed.append((result, tuple(store.connection.iterdump())))
            assert [op for op, _ in remote.operations] == [
                "upload",
                "ready",
                "upload",
                "ready",
                "delete",
            ]
            if native:
                assert called
                assert all(len(args) == 13 and args[0] == 3 and args[2] == 2 for args, _ in called)
                assert {answer for _, answer in called} == {0b111}
            return observed, remote.operations, remote.observations, remote.sources

    assert await run_case(False) == await run_case(True)


@pytest.mark.usefixtures("ffi")
def test_missing_descendant_or_out_of_bounds_scalar_never_unholds(monkeypatch):
    assert scalar.prepare_inventory_planner()
    nodes = {"parent", "child", "grandchild"}
    edges = {("parent", "child"), ("child", "grandchild")}
    monkeypatch.setattr(holds, "hold_graph_entry", lambda: lambda _, roots, *__: roots)
    assert holds.upload_holds({"parent"}, edges, native=False, use_inprocess=True) == nodes
    too_many = {(str(index), str(index + 1)) for index in range(51)}
    assert len(holds.upload_holds({"0"}, too_many, native=False, use_inprocess=True)) == 52
