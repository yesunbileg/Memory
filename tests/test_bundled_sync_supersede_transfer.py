"""Rust rotates a stale local cleanup obligation without contacting a provider."""

import json
import os
import sqlite3
from contextlib import closing
from pathlib import Path
from types import SimpleNamespace

import pytest

from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory import rust_sync_supersede_unsent as bridge
from ai_memory.archive_lock import archive_lock
from ai_memory.rust_catalog import _BridgeError
from ai_memory.store import Store


@pytest.mark.parametrize(
    "mode", ["child", "same", "done", "missing", "lost_ack", "drift", "split_proof"]
)
def test_stale_predecessors_transfer_under_one_archive_lease(tmp_path, monkeypatch, mode):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    binary = Path(configured)
    path = tmp_path / "archive.sqlite"
    monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    actual = bridge._run_local_rust
    calls = []

    def observe(argv, **kwargs):
        packet = json.loads(os.pread(int(argv[2]), 48 * 1024, 0))
        assert json.loads(packet["old_source_ids"]) == ["shared", "carry"]
        calls.append(packet)
        if mode == "drift":
            with store.connection:
                store.connection.execute("UPDATE sync_jobs SET attempts=1 WHERE id=1")
        if mode == "split_proof":
            # Observe mutually exclusive snapshots around a missing ACK:
            # only the source is superseded first; only the target has IDs later.
            with store.connection:
                store.connection.execute("UPDATE sync_jobs SET stage='superseded' WHERE id=1")

            def race(statement):
                if "WITH RECURSIVE descendants(id)" not in statement:
                    return
                with closing(sqlite3.connect(path)) as concurrent, concurrent:
                    concurrent.execute("UPDATE sync_jobs SET stage='pending' WHERE id=1")
                    concurrent.execute(
                        "UPDATE sync_jobs SET old_source_ids=? WHERE id=2",
                        ('["kept", "shared", "carry"]',),
                    )

            store.connection.set_trace_callback(race)
            raise _BridgeError("synthetic acknowledgement lost before actual writer")
        reply = actual(argv, **kwargs)
        if mode == "lost_ack":
            assert json.loads(reply) == {"version": 1, "status": "committed"}
            raise _BridgeError("synthetic acknowledgement lost")
        return reply

    monkeypatch.setattr(bridge, "_run_local_rust", observe)
    with Store(path) as store:
        db = store.connection
        target = "old" if mode == "same" else "child"
        with db:
            db.executemany(
                "INSERT INTO segments(id,state,revision,created_at) VALUES(?,?,?,?)",
                [
                    (
                        "old",
                        "sealed" if mode == "same" else "retired",
                        2 if mode == "same" else 1,
                        "t",
                    ),
                    ("child", "open", 2, "t"),
                ],
            )
            db.execute("INSERT INTO segment_parents VALUES('child','old')")
            db.execute("""INSERT INTO sync_jobs
                (id,segment_id,revision,title,stage,old_source_ids)
                VALUES(1,'old',1,'old-title','pending','["shared", "carry"]')""")
            if mode != "missing":
                db.execute(
                    """INSERT INTO sync_jobs
                    (id,segment_id,revision,title,stage,new_source_id,old_source_ids)
                    VALUES(2,?,2,'new-title',?,?,'["kept", "shared"]')""",
                    (
                        target,
                        "done" if mode == "done" else "pending",
                        "ready-new" if mode == "done" else None,
                    ),
                )
            if mode == "done":
                db.execute("INSERT INTO source_map VALUES('child','ready-new',2)")
                db.execute(
                    "INSERT INTO source_receipts VALUES('ready-new','child',2,3,'sha',1,'ready')"
                )
        with archive_lock(path):
            job = db.execute("SELECT * FROM sync_jobs WHERE id=1").fetchone()
            current = db.execute("SELECT * FROM segments WHERE id='old'").fetchone()
            assert bridge.supersede_unsent(store, job, current) is (
                mode not in {"missing", "drift", "split_proof"}
            )
        assert len(calls) == 1
    with Store(path, existing=True) as store:
        result = [
            tuple(r)
            for r in store.connection.execute(
                "SELECT stage,old_source_ids,attempts FROM sync_jobs ORDER BY id"
            )
        ]
        if mode in {"missing", "drift"}:
            assert result == [("pending", '["shared", "carry"]', int(mode == "drift"))] + (
                [("pending", '["kept", "shared"]', 0)] if mode == "drift" else []
            )
        elif mode == "split_proof":
            assert result == [
                ("pending", '["shared", "carry"]', 0),
                ("pending", '["kept", "shared", "carry"]', 0),
            ]
        else:
            assert result == [
                ("superseded", '["shared", "carry"]', 0),
                ("cleanup" if mode == "done" else "pending", '["kept", "shared", "carry"]', 0),
            ]
