"""The installed Rust queue selects once, before the normal live gates."""

import json
import os
import sqlite3
from pathlib import Path

import pytest
from test_native_sync_job_installed import NOW, admit_archive
from test_sync import Remote

from ai_memory import rust_sync_archive_queue as native
from ai_memory import sync as sync_module
from ai_memory.archive_lock import archive_lock
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed native runtime",
)


@pytest.mark.asyncio
@pytest.mark.parametrize("fault", ["none", "rebind", "duplicate", "foreign", "reorder", "drop", "missing_admission", "bad_action"])
async def test_installed_archive_queue_holds_and_orders_exact_ids(tmp_path, monkeypatch, fault):
    tmp_path.chmod(0o700)
    archive = tmp_path / "db.sqlite"
    assert "site-packages" in Path(native.__file__).parts
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: NOW)
    selected = []
    dispatched = []
    real_run = native._run_local_rust

    def observed_run(argv, **kwargs):
        if fault == "missing_admission" and argv[1] == "--archive-queue-admission-capability-v1":
            raise native._BridgeError("fixture: no admission capability")
        reply = real_run(argv, **kwargs)
        if fault == "bad_action" and argv[1] == "--admit-archive-queue":
            decoded = json.loads(reply)
            decoded["action"] = "unknown"
            return json.dumps(decoded).encode()
        if argv[1] != "--select-archive-queue":
            return reply
        decoded = json.loads(reply)
        assert argv[0].startswith("/proc/self/fd/")
        assert decoded["status"] == "selected"
        selected.append([job[0] for job in decoded["jobs"]])
        if fault == "rebind":
            with sqlite3.connect(archive) as external:
                external.execute(
                    "INSERT INTO settings VALUES('storage_path',?)",
                    (json.dumps("different-archive-binding"),),
                )
        elif fault == "duplicate":
            decoded["jobs"].append(decoded["jobs"][0])
        elif fault == "foreign":
            decoded["jobs"][0][0] = 99
        elif fault == "reorder":
            decoded["jobs"].append(decoded["jobs"].pop(0))
        elif fault == "drop":
            decoded["jobs"].pop(0)
        return json.dumps(decoded).encode()

    monkeypatch.setattr(native, "_run_local_rust", observed_run)
    monkeypatch.setattr(sync_module, "plan_queue", lambda *_a, **_k: pytest.fail("unexpected replan"))

    with Store(archive) as store:
        admit_archive(store)
        db = store.connection
        with db:
            for i, stage in enumerate(
                ["pending", "pending", "registered", "uncertain", "pending", "pending"], 1
            ):
                segment = f"SEG-{i:03d}"
                db.execute(
                    "INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES(?,'sealed',1,'2026-01-01','synthetic-clean-hash')",
                    (segment,),
                )
                db.execute(
                    """INSERT INTO sync_jobs(id,segment_id,revision,title,stage,new_source_id,next_attempt)
                       VALUES(?,?,1,?,?,?,?)""",
                    (i, segment, f"synthetic-{i}", stage,
                     "known-source" if stage == "registered" else None, NOW + 30 if i == 5 else 0),
                )
            db.execute("INSERT INTO segment_parents VALUES('SEG-002','SEG-001')")
            db.execute(
                """INSERT INTO sync_jobs(id,segment_id,revision,title,stage)
                   VALUES(7,'SEG-006',2,'unavailable','missing')"""
            )
        engine = SyncEngine(store, SegmentBuilder(store), Remote(), tmp_path / "md")

        async def record(job):
            dispatched.append(job["id"])
            return False

        monkeypatch.setattr(engine, "_process", record)
        monkeypatch.setattr(engine, "_pending_snapshot_changed",
                            lambda *_a: pytest.fail("recomputed native snapshot decision"))
        monkeypatch.setattr(engine, "_contains_local_only_dot",
                            lambda *_a: pytest.fail("recomputed native privacy decision"))
        result = {"completed": 0, "deferred": 0, "blocked": []}
        with archive_lock(archive):
            outcome = await engine._drain_queue(result, set())
        assert selected == [[3, 4, 2, 1, 5]]
        assert dispatched == ([3, 4, 2, 1] if fault == "none" else [])
        if fault != "none":
            assert outcome == "hold"
            assert result["blocked"] == [{"reason": "native_queue_hold"}]
        assert not engine.adapter.operations


@pytest.mark.asyncio
@pytest.mark.parametrize("fault", ["missing_after_await", "stale_receipt"])
async def test_installed_queue_refresh_fences_next_job_after_await(tmp_path, monkeypatch, fault):
    import asyncio

    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: NOW)
    traced = []
    dispatched = []
    real_run = native._run_local_rust

    def wire(argv, **kwargs):
        result = real_run(argv, **kwargs)
        if argv[1] != "--admit-archive-queue":
            return result
        packet = json.loads(os.pread(int(argv[2]), 48 * 1024, 0))["job"]
        reply = json.loads(result)
        traced.append((packet["job_id"], reply["status"]))
        if fault == "stale_receipt" and packet["job_id"] == 2:
            with sqlite3.connect(path) as db:
                db.execute("UPDATE sync_jobs SET error='synthetic-change' WHERE id=2")
        return result

    monkeypatch.setattr(native, "_run_local_rust", wire)
    with Store(path) as store:
        admit_archive(store)
        with store.connection:
            for n in (1, 2):
                segment = f"SEG-{n:03d}"
                store.connection.execute(
                    "INSERT INTO segments(id,state,revision,created_at) VALUES(?,'sealed',1,'2026-01-01')",
                    (segment,),
                )
                store.connection.execute(
                    """INSERT INTO sync_jobs(id,segment_id,revision,title,stage,new_source_id)
                       VALUES(?,?,1,?,'registered',?)""", (n, segment, f"synthetic-{n}", f"source-{n}"),
                )
        engine = SyncEngine(store, SegmentBuilder(store), Remote(), tmp_path / "md")

        async def record(job):
            dispatched.append(job["id"])
            await asyncio.sleep(0)
            if fault == "missing_after_await":
                with sqlite3.connect(path) as db:
                    db.execute(
                        """INSERT INTO sync_jobs(id,segment_id,revision,title,stage)
                           VALUES(3,'SEG-002',2,'disappeared','missing')"""
                    )
            return False

        monkeypatch.setattr(engine, "_process", record)
        result = {"completed": 0, "deferred": 0, "blocked": []}
        with archive_lock(path):
            outcome = await engine._drain_queue(result, set())
        assert dispatched == [1]
        assert traced == [(1, "eligible"), (2, "held" if fault == "missing_after_await" else "eligible")]
        if fault == "stale_receipt":
            assert outcome == "hold"
            assert result["blocked"] == [{"reason": "native_queue_hold"}]
        assert not engine.adapter.operations
