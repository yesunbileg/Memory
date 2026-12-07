"""Drive-aware reconciliation parity in the ordinary engine, without Google."""
# ruff: noqa: F811

import pytest
from test_bundled_inventory_warm import seed
from test_inventory_inprocess import ffi  # noqa: F401, F811 -- actual packaged library fixture
from test_sync import Remote

from ai_memory import publication
from ai_memory import rust_sync_inventory_inprocess as native
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs


def prepare(store):
    store.set_setting("receipt_key", "bb" * 32)
    store.set_setting("archive_instance_id", "cc" * 16)
    store.set_setting("notebook_id", "synthetic")
    enable_web_docs(store, 1)
    inventory = seed(store, 2)
    db = store.connection
    db.executescript("""
        INSERT INTO google_docs_publications VALUES('SEG-001',1,0,2);
        INSERT INTO google_docs_parts(segment_id,part,document_id,source_id) VALUES
          ('SEG-001',0,'expected-primary','private-source-0'),
          ('SEG-001',1,'expected-tail','private-tail');
        INSERT INTO source_receipts(source_id,segment_id,revision,masking_policy,sha256,verified_at,remote_state)
          SELECT 'private-tail',segment_id,revision,masking_policy,sha256,verified_at,remote_state
          FROM source_receipts WHERE source_id='private-source-0';
    """)
    return inventory


# Include the real-package fixture from its shared offline suite.
@pytest.mark.parametrize("fault", ["wrong_drive", "undisclosed", "matching", "bad_native"])
async def test_docs_engine_routes_verified_resident_facts_without_spawn(
    tmp_path,
    monkeypatch,
    ffi,
    fault,  # noqa: F811
):
    monkeypatch.setattr(publication.time, "time", lambda: 1_756_303_408.193_887)

    class Counted(Remote):
        called = 0

        async def list_sources(self):
            self.called += 1
            return await super().list_sources()

    def set_inventory(remote, inventory):
        inventory[0]["drive_document_id"] = "expected-primary"
        tail = {"id": "private-tail", "ready": True, "title": "tail"}
        if fault != "undisclosed":
            tail["drive_document_id"] = "other-doc" if fault == "wrong_drive" else "expected-tail"
        remote.sources = {
            row["id"]: {key: value for key, value in row.items() if key != "id"}
            for row in [*inventory, tail]
        }

    with Store(tmp_path / "oracle") as oracle:
        oracle_remote = Counted()
        set_inventory(oracle_remote, prepare(oracle))
        # The portable oracle still uses the exact same durable workflow.
        monkeypatch.setattr(native, "_library_path", lambda: tmp_path / "missing.so")
        await SyncEngine(
            oracle, SegmentBuilder(oracle), oracle_remote, tmp_path / "o"
        )._reconcile_mapped_sources()
        expected = tuple(oracle.connection.iterdump())
        assert oracle_remote.called == 1

    monkeypatch.setattr(native, "_library_path", lambda: ffi)
    assert native.prepare_inventory_planner()
    monkeypatch.setattr(
        publication,
        "classify_inventory",
        lambda *_a, **_k: pytest.fail("Docs reconcile launched its compatibility classifier"),
    )
    with Store(tmp_path / "native") as store:
        remote = Counted()
        set_inventory(remote, prepare(store))
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "p")
        if fault == "bad_native":
            from ai_memory.notebook import NotebookLMError

            monkeypatch.setattr(native, "resident_observation_entry", lambda: lambda *_: 2**64 - 1)
            before = tuple(store.connection.iterdump())
            with pytest.raises(NotebookLMError, match="no verified result"):
                await engine._reconcile_mapped_sources()
            assert tuple(store.connection.iterdump()) == before
        else:
            assert await engine._reconcile_mapped_sources() == []
            assert tuple(store.connection.iterdump()) == expected
        assert remote.called == 1
        assert not remote.operations


def test_group_receipt_requires_exact_drive_identity_and_rejects_uncovered_rows(ffi):  # noqa: F811
    from ai_memory.notebook import NotebookLMError

    assert native.prepare_inventory_planner()
    facts = [(True, 0), (True, 1), (False, 0), (None, 0), (True, 2), (True, 0)]
    groups = [[0, 1], [2, 3], [4], [5]]
    assert native.classify_resident_observations(facts, groups) == (
        [2, 2, 1, 0, 0, 2],
        [False, False, False, True],
    )
    for bad_groups in ([[0, 1], [2], [3], [4]], [[0, 0, 1, 2, 3, 4, 5]], [[0, 1, 2, 3, 4, 9]]):
        with pytest.raises(NotebookLMError, match="no verified result"):
            native.classify_resident_observations(facts, bad_groups)
