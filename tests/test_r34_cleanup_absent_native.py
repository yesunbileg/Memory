"""Default Rust cleanup only for a bounded, proven local-only detach."""

import json
import os
import sqlite3

import pytest

from ai_memory import rust_sync_finish_cleanup as native
from ai_memory.archive_lock import archive_lock, current_archive_lock_fd
from ai_memory.privacy import snapshot_sha256
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine, _DispatchDeferred

NEW = "replacement-source"
OLD = "retired-source"
SEGMENT = "SEG-001"
TEXT = "# Synthetic ready snapshot\n"
TITLE = f"{SEGMENT}-r1-{snapshot_sha256(TEXT)[:16]}.md"


@pytest.mark.asyncio
@pytest.mark.parametrize("fault", ["none", "lost_ack", "rebind", "capability_rebind", "before_finish_rebind"])
async def test_default_known_absent_detach_uses_rust_without_remote_mutation(
    tmp_path, monkeypatch, fault
):
    if os.getenv("AI_MEMORY_R30_INSTALLED_WHEEL") != "1":
        pytest.skip("requires installed wheel's verified bundled sync clock")
    monkeypatch.delenv("AI_MEMORY_EXPERIMENT_NATIVE_CLEANUP_DETACH", raising=False)
    archive = tmp_path / "keep.sqlite"
    rebound = fault.endswith("rebind")

    def rebind():
        with sqlite3.connect(archive) as external:
            external.execute(
                "UPDATE settings SET value=? WHERE key='notebook_id'",
                (json.dumps("other-synthetic"),),
            )

    class Inventory:
        async def list_sources(self):
            if fault == "rebind":
                rebind()
            return [{"id": NEW, "title": TITLE, "ready": True}]

        def __getattr__(self, name):
            raise AssertionError(f"unexpected provider operation: {name}")

    with Store(archive) as store:
        store.set_setting("notebook_id", "synthetic")
        store.set_setting("archive_instance_id", "synthetic-archive")
        db = store.connection
        with db:
            db.execute(
                "INSERT INTO segments(id,state,revision,created_at) VALUES"
                "(?,'sealed',1,'2026-12-07'),('retired','retired',1,'2026-12-07')",
                (SEGMENT,),
            )
            store.save_outbound(SEGMENT, 1, TEXT)
            store.attest_source(NEW, SEGMENT, 1)
            db.execute("INSERT INTO source_map VALUES(?,?,1)", (SEGMENT, NEW))
            db.execute("INSERT INTO source_map VALUES('retired',?,1)", (OLD,))
            db.execute("INSERT INTO registered_sources VALUES(?)", (OLD,))
            db.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id,old_source_ids)"
                " VALUES(?,1,?,'cleanup',?,?)",
                (SEGMENT, TITLE, NEW, json.dumps([OLD])),
            )
        calls = []
        original = native._run_local_rust

        def trace(argv, **kwargs):
            calls.append(argv[1])
            assert argv[0].startswith("/proc/self/fd/")
            if argv[1] == "--cleanup-detach-capability-v3":
                assert "inherited_stdin" not in kwargs and len(kwargs["pass_fds"]) == 1
                result = original(argv, **kwargs)
                if fault == "capability_rebind":
                    rebind()
                return result
            assert argv[1] == "--finish-sync-cleanup"
            assert kwargs["inherited_stdin"] == current_archive_lock_fd(archive)
            wire = json.loads(os.pread(int(argv[2]), 48 * 1024, 0))
            assert wire["version"] == 3
            assert wire["archive_instance"] == json.dumps("synthetic-archive")
            assert wire["maps"] == [[OLD, "retired", 1]]
            receipt = original(argv, **kwargs)
            assert json.loads(receipt)["status"] == "committed"
            if fault == "lost_ack":
                raise _BridgeError("synthetic lost local receipt")
            return receipt

        monkeypatch.setattr(native, "_run_local_rust", trace)
        if fault == "before_finish_rebind":
            from ai_memory import sync

            finish = sync.finish_cleanup

            def rebind_before_finish(*args, **kwargs):
                rebind()
                return finish(*args, **kwargs)

            monkeypatch.setattr(sync, "finish_cleanup", rebind_before_finish)
        engine = SyncEngine(store, SegmentBuilder(store), Inventory(), tmp_path / "out")
        job = db.execute("SELECT * FROM sync_jobs").fetchone()
        with archive_lock(archive):
            if rebound:
                with pytest.raises(_DispatchDeferred):
                    await engine._process(job)
            else:
                assert await engine._process(job)
        assert calls == {
            "rebind": [],
            "capability_rebind": ["--cleanup-detach-capability-v3"],
            "before_finish_rebind": ["--cleanup-detach-capability-v3"],
        }.get(fault, ["--cleanup-detach-capability-v3", "--finish-sync-cleanup"])
        assert tuple(db.execute("SELECT stage,error,attempts FROM sync_jobs").fetchone()) == (
            "cleanup" if rebound else "done", None, 0,
        )
        assert bool(db.execute("SELECT 1 FROM source_map WHERE source_id=?", (OLD,)).fetchone()) == rebound
