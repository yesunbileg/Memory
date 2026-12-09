import os
import subprocess
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory import rust_segment_assign
from ai_memory.segments import SegmentBuilder, SourceBudgetError
from ai_memory.store import Store


def _run(tmp_path, label, count):
    with Store(tmp_path / (label + ".sqlite")) as store:
        item = conversation()
        base = item["messages"][0]
        item["messages"] = [
            {**base, "native_id": f"line-{i}", "sequence": i + 1, "text": f"message {i}"}
            for i in range(count)
        ]
        store.ingest(item)
        builder = SegmentBuilder(store, target_words=4, max_words=10, max_active=3)
        assert builder.build()
        with pytest.raises(SourceBudgetError):
            builder.build()
        states = [
            tuple(row)
            for row in store.connection.execute(
                "SELECT id,state,word_count FROM segments ORDER BY id"
            )
        ]
        memberships = [
            tuple(row)
            for row in store.connection.execute(
                "SELECT segment_id,message_id,position FROM segment_messages ORDER BY segment_id,position"
            )
        ]
        return states, memberships


def test_native_segment_planner_matches_live_portable_budget(tmp_path, monkeypatch):
    native = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not native:
        pytest.skip("requires compiled CLI")
    monkeypatch.setattr(rust_segment_assign, "bundled_helper", lambda _: None)
    expected = _run(tmp_path, "portable", 32)
    monkeypatch.setattr(rust_segment_assign, "bundled_helper", lambda _: Path(native))
    run = subprocess.run
    receipts = []

    def counted(args, **kwargs):
        result = run(args, **kwargs)
        if args[-1] == "--plan-segment-membership":
            assert result.returncode == 0
            assert b'"budget_exhausted":true' in result.stdout
            assert b"message " not in kwargs["input"]
            receipts.append(result.stdout)
        return result

    monkeypatch.setattr(subprocess, "run", counted)
    assert _run(tmp_path, "native", 32) == expected
    assert len(receipts) == 2
    assert len(expected[1]) == 6
    assert expected[0][-1][1] == "sealed"


def _capture_many(store, count, *, start=0):
    item = conversation()
    base = item["messages"][0]
    # Replay a complete conversation to preserve canonical sequence and echo.
    item["messages"] = [
        {
            **base,
            "native_id": f"line-{i}",
            "sequence": i + 1,
            "text": f"ordinary source statement {i}",
        }
        for i in range(count + start)
    ]
    store.ingest(item)


def test_native_planner_batches_real_new_and_existing_open_sqlite_membership(tmp_path, monkeypatch):
    import json
    from datetime import datetime

    configured = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not configured:
        pytest.skip("requires compiled CLI")

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(1_800_000_000.0, tz=tz)

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)
    snapshots = []
    statements = []
    for native in (False, True):
        monkeypatch.setattr(
            rust_segment_assign,
            "bundled_helper",
            (lambda _: Path(configured)) if native else (lambda _: None),
        )
        with Store(tmp_path / f"membership-{native}.sqlite") as store:
            store.set_setting("receipt_key", "bb" * 32)
            store.set_setting("archive_instance_id", "1a" * 16)
            builder = SegmentBuilder(store, target_words=2_200, max_words=2_500)
            _capture_many(store, 11)
            builder.build()
            db = store.connection
            assert db.execute("SELECT COUNT(*) FROM segment_messages").fetchone()[0] == 11
            _capture_many(store, 1_700, start=11)
            trace = []
            db.set_trace_callback(trace.append)
            assert builder.build()
            db.set_trace_callback(None)
            assert db.execute("SELECT COUNT(*) FROM segment_messages").fetchone()[0] == 1711
            snapshots.append(tuple(db.iterdump()))
            statements.append(sum(sql.startswith("INSERT INTO segment_messages ") for sql in trace))
            counts = [
                tuple(row)
                for row in db.execute(
                    """SELECT segment_id,COUNT(*),MIN(position),MAX(position)
                       FROM segment_messages GROUP BY segment_id ORDER BY segment_id"""
                )
            ]
            assert counts == [
                ("SEG-001", 550, 0, 549),
                ("SEG-002", 550, 0, 549),
                ("SEG-003", 550, 0, 549),
                ("SEG-004", 61, 0, 60),
            ]
    assert snapshots[1] == snapshots[0]
    assert statements == [1700, 7]
    # Confirm v1 compatibility alongside compact v2 without identifying data.
    request = dict(
        version=1,
        target_words=8,
        max_words=12,
        max_active=49,
        active=0,
        open_words=None,
        pending_words=[4] * 32,
    )
    old = subprocess.run(
        [configured, "--plan-segment-membership"],
        input=json.dumps(request).encode(),
        capture_output=True,
        check=True,
    )
    request["version"] = 2
    compact = subprocess.run(
        [configured, "--plan-segment-membership"],
        input=json.dumps(request).encode(),
        capture_output=True,
        check=True,
    )
    a, b = json.loads(old.stdout), json.loads(compact.stdout)
    assert b["assigned"] == len(a["open"])
    assert b["starts"] == [i for i, on in enumerate(a["open"]) if on]
    assert b["seal_after_last"] == a["seal_after_last"]
    assert b["budget_exhausted"] == a["budget_exhausted"]


def test_native_bulk_write_constraint_failure_never_falls_through_to_portable(
    tmp_path,
    monkeypatch,
):
    import sqlite3

    configured = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not configured:
        pytest.skip("requires compiled CLI")
    monkeypatch.setattr(rust_segment_assign, "bundled_helper", lambda _: Path(configured))
    with Store(tmp_path / "archive.sqlite") as store:
        _capture_many(store, 24)
        db = store.connection
        with db:
            # A non-trigger constraint makes the second row of the first
            # native membership statement fail, after opening its segment.
            db.execute("CREATE UNIQUE INDEX reject_second_member ON segment_messages((position*0))")
        snapshot = tuple(db.iterdump())
        trace = []
        db.set_trace_callback(trace.append)
        with pytest.raises(sqlite3.IntegrityError):
            SegmentBuilder(store, target_words=1_000, max_words=1_001).build()
        db.set_trace_callback(None)
        assert tuple(db.iterdump()) == snapshot
        inserts = [sql for sql in trace if sql.startswith("INSERT INTO segment_messages ")]
        assert len(inserts) == 1
        assert "),(" in inserts[0]


@pytest.mark.parametrize("kind", ["cut_order", "late_cut", "early_cut", "wrong_seal"])
def test_group_receipt_rejects_unsafe_cuts_without_writing(monkeypatch, tmp_path, kind):
    import json
    from types import SimpleNamespace

    monkeypatch.setattr(rust_segment_assign, "bundled_helper", lambda _: Path("/synthetic-helper"))
    plan = dict(
        version=2, assigned=16, starts=[0, 4, 8, 12], seal_after_last=False, budget_exhausted=False
    )
    if kind == "cut_order":
        plan["starts"] = [0, 8, 4, 12]
    elif kind == "late_cut":
        plan["starts"] = [0, 5, 8, 12]
    elif kind == "early_cut":
        plan["starts"] = [0, 3, 8, 12]
    else:
        plan["seal_after_last"] = True
    monkeypatch.setattr(
        rust_segment_assign.subprocess,
        "run",
        lambda *_a, **_kw: SimpleNamespace(
            returncode=0, stderr=b"", stdout=json.dumps(plan).encode()
        ),
    )
    with Store(tmp_path / "archive.sqlite") as store:
        db = store.connection
        snapshot = tuple(db.iterdump())
        with db:
            db.execute("BEGIN IMMEDIATE")
            assert rust_segment_assign.native_plan(db, [1] * 16, 4, 8, 10, None) is None
        assert tuple(db.iterdump()) == snapshot


async def test_normal_sync_uses_grouped_membership_without_changing_provider_phases(
    tmp_path, monkeypatch
):
    import time
    from datetime import datetime

    from test_sync import Remote

    from ai_memory.sync import SyncEngine

    configured = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not configured:
        pytest.skip("requires compiled assignment planner")
    monkeypatch.setattr(time, "time", lambda: 1_800_000_000.0)

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(1_800_000_000.0, tz=tz)

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)

    class ObservedRemote(Remote):
        def __init__(self):
            super().__init__()
            self.reads = []

        async def list_sources(self):
            result = await super().list_sources()
            self.reads.append(result)
            return result

    async def evaluate(native):
        folder = tmp_path / ("native" if native else "legacy")
        folder.mkdir(mode=0o700)
        remote = ObservedRemote()
        with monkeypatch.context() as lane:
            lane.setattr(
                rust_segment_assign,
                "bundled_helper",
                (lambda _: Path(configured)) if native else (lambda _: None),
            )
            with Store(folder / "archive.sqlite") as store:
                store.set_setting("receipt_key", "67" * 32)
                # Both synthetic parity lanes represent the same logical archive.
                store.set_setting("archive_instance_id", "ab" * 16)
                _capture_many(store, 550)
                builder = SegmentBuilder(store, target_words=1_200)
                engine = SyncEngine(store, builder, remote, folder / "md")
                traced = []
                store.connection.set_trace_callback(traced.append)
                result = await engine.run_once()
                store.connection.set_trace_callback(None)
                assert result["completed"] == 2 and not result["blocked"]
                if native:
                    assert (
                        sum(row.startswith("INSERT INTO segment_messages ") for row in traced) == 2
                    )
                no_op = await engine.run_once()
                assert no_op["completed"] == 0
                return (
                    tuple(store.connection.iterdump()),
                    remote.reads,
                    remote.operations,
                    result,
                    no_op,
                )

    assert await evaluate(False) == await evaluate(True)
