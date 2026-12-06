import json
import os
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import rust_sync_queue_order
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.fixture
def queue_child(monkeypatch):
    # These fixtures deliberately test only the legacy subprocess path.
    monkeypatch.setattr("ai_memory.sync.inventory_planner_loaded", lambda: False)
    monkeypatch.setattr("ai_memory.sync.inventory_planner_available", lambda: False)
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires the built live sync clock")
    monkeypatch.setattr(
        rust_sync_queue_order,
        "rust_live_sync_clock",
        SimpleNamespace(_binary=lambda: Path(configured)),
    )
    calls = []
    actual = rust_sync_queue_order._run_local_rust

    def observe(argv, **kwargs):
        response = actual(argv, **kwargs)
        calls.append((argv[1:], json.loads(kwargs["request"]), json.loads(response)))
        return response

    monkeypatch.setattr(rust_sync_queue_order, "_run_local_rust", observe)
    return calls


def seed_queue(store):
    with store.connection:
        connection = store.connection
        connection.executemany(
            """INSERT INTO segments(id,state,revision,created_at,content_hash)
               VALUES(?,'sealed',2,'2026-12-05','fixture')""",
            [(f"private-{i}",) for i in range(6)],
        )
        connection.execute("INSERT INTO segment_parents VALUES ('private-1','private-2')")
        connection.executemany(
            """INSERT INTO sync_jobs(id,segment_id,revision,title,stage)
                    VALUES(?,?,?,'not-transmitted.md',?)""",
            [
                (10, "private-0", 2, "pending"),
                (20, "private-1", 2, "blocked"),
                (30, "private-2", 2, "cleanup"),
                (40, "private-3", 2, "registered"),
                (50, "private-4", 2, "pending"),
                (60, "private-4", 1, "missing"),
                (70, "private-5", 1, "done"),
                (80, "private-5", 2, "superseded"),
            ],
        )


def test_installed_queue_orders_recovery_child_and_unrelated_jobs(tmp_path, queue_child):
    with Store(tmp_path / "archive") as store:
        seed_queue(store)
        assert rust_sync_queue_order.plan_queue(store.connection, None) == [30, 40, 20, 10]
        assert rust_sync_queue_order.plan_queue(store.connection, {"private-1", "private-4"}) == [
            20
        ]
        assert rust_sync_queue_order.plan_queue(store.connection, set()) == []
    assert [record[2] for record in queue_child] == [
        {"version": 1, "order": [2, 3, 1, 0]},
        {"version": 1, "order": [1]},
        {"version": 1, "order": []},
    ]
    assert "private-" not in repr(queue_child)
    assert "not-transmitted" not in repr(queue_child)


async def test_manual_sync_uses_actual_rust_queue_for_lost_upload_recovery(tmp_path, queue_child):
    with Store(tmp_path / "archive") as store:
        store.ingest(conversation())
        remote = Remote()
        remote.lose_response = True
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 0
        make_retries_due(store)
        assert (await engine.run_once())["completed"] == 1
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"
    assert [record[0] for record in queue_child] == [["--queue-order"]] * 2
    assert [record[1]["jobs"][0][1] for record in queue_child] == [0, 3]
    assert [action for action, _ in remote.operations] == ["upload", "ready"]


async def test_later_recovery_drains_before_earlier_pending_upload(tmp_path, queue_child):
    class FaultyProvider(Remote):
        async def upload(self, path, title):
            if not self.operations:
                self.fail_upload = True
                try:
                    return await super().upload(path, title)
                finally:
                    self.fail_upload = False
            return await super().upload(path, title)

    with Store(tmp_path / "archive") as store:
        store.ingest(conversation(external_id="one"))
        store.ingest(conversation(external_id="two"))
        remote = FaultyProvider()
        remote.lose_response = True
        engine = SyncEngine(store, SegmentBuilder(store, target_words=1), remote, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 0
        make_retries_due(store)
        assert (await engine.run_once())["completed"] == 2
        assert [
            r[0] for r in store.connection.execute("SELECT stage FROM sync_jobs ORDER BY id")
        ] == ["done", "done"]
    assert [record[2]["order"] for record in queue_child] == [[0, 1], [1, 0]]
    assert remote.operations[2] == ("ready", "source-2")
    assert [action for action, _ in remote.operations] == [
        "upload",
        "upload",
        "ready",
        "upload",
        "ready",
    ]


@pytest.mark.parametrize(
    "reply",
    [
        b'{"version":1,"order":[2,3,1,4]}',
        b'{"version":1,"order":[2,3,1,1]}',
        b'{"version":1,"order":[true,3,1,0]}',
        b'{"version":1,"order":[2,3,1]}',
    ],
)
def test_malformed_receipt_selects_exact_portable_query(tmp_path, monkeypatch, reply):
    binary = tmp_path / "regular-file"
    binary.touch()
    monkeypatch.setattr(
        rust_sync_queue_order, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary)
    )
    monkeypatch.setattr(rust_sync_queue_order, "_run_local_rust", lambda *_a, **_kw: reply)
    with Store(tmp_path / "archive") as store:
        seed_queue(store)
        assert rust_sync_queue_order.plan_queue(store.connection, None) is None
