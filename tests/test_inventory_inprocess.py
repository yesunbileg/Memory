import asyncio
import os
import shutil

import pytest
from test_bundled_inventory_warm import seed
from test_sync import Remote

from ai_memory import publication
from ai_memory import rust_sync_inventory_inprocess as native
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs


@pytest.fixture
def ffi(tmp_path, monkeypatch):
    configured = os.environ.get("MEMORY_RUST_INVENTORY_FFI_TEST_LIB")
    if not configured:
        pytest.skip("requires the actual built inventory library")
    lib = tmp_path / "memory-rust-inventory.so"
    shutil.copyfile(configured, lib)
    lib.chmod(0o644)
    monkeypatch.setattr(native, "_library_path", lambda: lib)
    monkeypatch.setattr(native, "_PACKAGE", None)
    monkeypatch.setattr(native, "_REJECTED", False)
    return lib


def test_grouped_ffi_matches_complete_missing_unready_restore_transitions(
    tmp_path, monkeypatch, ffi
):
    snapshots = []
    monkeypatch.setattr(publication.time, "time", lambda: 1_756_303_408.193_887)
    for mode in ("reference", "ffi"):
        with Store(tmp_path / f"archive-{mode}") as store:
            store.set_setting("receipt_key", "bb" * 32)
            store.set_setting("archive_instance_id", "cc" * 16)
            rows = seed(store, 6, foreign=True)
            db = store.connection
            with db:
                db.execute("UPDATE sync_jobs SET stage='cleanup' WHERE segment_id='SEG-002'")
                db.execute("DELETE FROM sync_jobs WHERE segment_id='SEG-003'")
            # Three different omitted original stages; leave source 4 present
            # but unready and ensure the unmapped foreign receipt never moves.
            view = [dict(rows[3], ready=False), *rows[4:]]
            kwargs = {"use_inprocess": mode == "ffi", "ready_batch_min": 51}
            assert publication.observe_inventory(store, view, **kwargs) == {"SEG-004"}
            cp = db.execute(
                "SELECT key,value FROM checkpoints WHERE key LIKE 'remote-absence:%' ORDER BY key"
            ).fetchall()
            assert [tuple(row) for row in cp] == [
                ("remote-absence:SEG-001:1", '"done"'),
                ("remote-absence:SEG-002:1", '"cleanup"'),
                ("remote-absence:SEG-003:1", "null"),
            ]
            missing_snapshot = tuple(db.iterdump())
            assert not publication.observe_inventory(store, rows, **kwargs)
            assert [
                tuple(row)
                for row in db.execute("SELECT segment_id,stage FROM sync_jobs ORDER BY segment_id")
            ] == [
                ("SEG-001", "done"),
                ("SEG-002", "cleanup"),
                ("SEG-004", "done"),
                ("SEG-005", "done"),
                ("SEG-006", "done"),
            ]
            assert (
                db.execute(
                    "SELECT verified_at FROM source_receipts WHERE source_id='private-source-6'"
                ).fetchone()[0]
                == 1
            )
            snapshots.append((missing_snapshot, tuple(db.iterdump())))
    assert snapshots[0] == snapshots[1]
    assert native._PACKAGE is not None


async def test_real_first_sync_reconciliation_uses_no_subprocess_and_fetches_provider_once(
    tmp_path,
    monkeypatch,
    ffi,
):
    class CountedProvider(Remote):
        calls = 0

        async def list_sources(self):
            self.calls += 1
            await asyncio.sleep(0.03)
            return await super().list_sources()

    with Store(tmp_path / "archive") as store:
        sources = seed(store, 16)
        remote = CountedProvider()
        remote.sources = {r["id"]: {"title": r["title"], "ready": r["ready"]} for r in sources}
        monkeypatch.setattr(
            publication,
            "classify_inventory",
            lambda *a, **k: pytest.fail("the test took the older subprocess route"),
        )
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "output")
        trace = []
        store.connection.set_trace_callback(trace.append)
        assert await engine._reconcile_mapped_sources() == []
        assert remote.calls == 1 and not remote.operations
        assert sum("UPDATE source_receipts" in sql for sql in trace) == 1
        assert native._PACKAGE is not None
        # A second inventory must still be read afresh. Losing an identity
        # sets its durable omission; the prior ready bitmap is not reused.
        remote.sources.pop("private-source-2")
        assert await engine._reconcile_mapped_sources() == []
        assert remote.calls == 2 and not remote.operations
        assert (
            store.connection.execute(
                "SELECT stage FROM sync_jobs WHERE segment_id='SEG-003'"
            ).fetchone()[0]
            == "missing"
        )


def test_loader_refuses_symlinks_mismatched_uid_and_package_replacement(tmp_path, monkeypatch, ffi):
    actual = ffi
    symlink = tmp_path / "link-to-inventory.so"
    symlink.symlink_to(actual)
    monkeypatch.setattr(native, "_library_path", lambda: symlink)
    assert native._planner() is None
    assert native._PACKAGE is None
    monkeypatch.setattr(native, "_library_path", lambda: actual)
    with monkeypatch.context() as m:
        uid = os.geteuid()
        m.setattr(os, "geteuid", lambda: uid + 1)
        assert native._planner() is None
        assert native._PACKAGE is None
    call = native._planner()
    assert call is not None
    replacement = tmp_path / "new-lib.so"
    shutil.copyfile(actual, replacement)
    replacement.replace(actual)
    assert native._planner() is None


def test_bad_scalar_receipt_falls_back_before_mutating_journal(tmp_path, monkeypatch, ffi):
    monkeypatch.setattr(publication, "ready_gate_entry", lambda: None)
    monkeypatch.setattr(publication, "_plain_inventory_planner", lambda: lambda *_: 2**64 - 1)
    original = publication.classify_inventory
    observed = []

    def trace(*args, **kwargs):
        observed.append((args, kwargs))
        return original(*args, **kwargs)

    monkeypatch.setattr(publication, "classify_inventory", trace)
    with Store(tmp_path / "archive") as store:
        (source,) = seed(store, 1)
        assert not publication.observe_inventory(store, [source], use_inprocess=True)
        assert len(observed) == 1
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"


def test_custom_triggers_never_load_inprocess_native_code(tmp_path, monkeypatch, ffi):
    monkeypatch.setattr(
        publication,
        "_plain_inventory_planner",
        lambda: pytest.fail("cannot preserve custom row order"),
    )
    with Store(tmp_path / "archive") as store:
        sources = seed(store, 2)
        db = store.connection
        db.executescript("""
        CREATE TEMP TABLE received(id TEXT);
        CREATE TEMP TRIGGER ordered AFTER UPDATE ON source_receipts BEGIN
            INSERT INTO received VALUES(new.source_id);
        END;
        """)
        assert not publication.observe_inventory(store, sources, use_inprocess=True)
        assert [row[0] for row in db.execute("SELECT id FROM received")] == [
            "private-source-0",
            "private-source-1",
        ]


@pytest.mark.parametrize("unsupported", ["docs", "capacity"])
def test_unsupported_inventory_modes_preserve_existing_native_worker(
    unsupported,
    tmp_path,
    monkeypatch,
    ffi,
):
    monkeypatch.setattr(
        publication, "_plain_inventory_planner", lambda: pytest.fail("unsupported ABI")
    )
    with Store(tmp_path / "archive") as store:
        count = 2 if unsupported == "docs" else 51
        sources = seed(store, count)
        if unsupported == "docs":
            store.set_setting("notebook_id", "fixture-notebook")
            enable_web_docs(store, 8)
        assert not publication.observe_inventory(store, sources, use_inprocess=True)
        assert native._PACKAGE is None


def test_grouped_source_identity_keeps_unusual_legacy_ids_exact(tmp_path, ffi):
    with Store(tmp_path / "archive") as store:
        sources = seed(store, 1)
        db = store.connection
        original = sources[0]["id"]
        unusual = original + "\u0000sentinel"
        with db:
            db.execute("UPDATE source_map SET source_id=? WHERE source_id=?", (unusual, original))
            db.execute(
                "UPDATE source_receipts SET source_id=? WHERE source_id=?", (unusual, original)
            )
            db.execute(
                "UPDATE sync_jobs SET new_source_id=? WHERE new_source_id=?", (unusual, original)
            )
        assert publication.observe_inventory(
            store, [dict(sources[0], id=unusual, ready=False)]
        ) == {"SEG-001"}
        assert db.execute("SELECT source_id,remote_state FROM source_receipts").fetchone()[:] == (
            unusual,
            "unready",
        )
        assert (
            publication.observe_inventory(store, [dict(sources[0], id=unusual)], use_inprocess=True)
            == set()
        )
        assert db.execute("SELECT source_id,remote_state FROM source_receipts").fetchone()[:] == (
            unusual,
            "ready",
        )


async def test_instant_automatic_inventory_does_not_wait_for_cold_loader(
    tmp_path,
    monkeypatch,
    ffi,
):
    monkeypatch.setattr(
        publication,
        "_plain_inventory_planner",
        lambda: pytest.fail("automatic worker used fresh ABI"),
    )
    with Store(tmp_path / "archive") as store:
        values = seed(store, 16)
        remote = Remote()
        remote.sources = {s["id"]: {"title": s["title"], "ready": s["ready"]} for s in values}
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "output")
        engine._automatic = True
        assert await engine._reconcile_mapped_sources() == []
        assert native._PACKAGE is None and not remote.operations


async def test_instant_provider_never_waits_for_unstarted_native_loader(
    tmp_path,
    monkeypatch,
    ffi,
):
    monkeypatch.setattr(
        publication,
        "_plain_inventory_planner",
        lambda: pytest.fail("blocked on speculative loader"),
    )
    with Store(tmp_path / "archive") as store:
        values = seed(store, 2)
        remote = Remote()
        remote.sources = {s["id"]: {"title": s["title"], "ready": s["ready"]} for s in values}
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "output")
        assert await engine._reconcile_mapped_sources() == []
        assert native._PACKAGE is None and not remote.operations
