import json
import os
import shutil
from collections import deque
from pathlib import Path

import pytest
from test_sync import Remote

from ai_memory import publication, rust_live_sync_clock, rust_sync_inventory
from ai_memory.notebook import NotebookLMError
from ai_memory.privacy import MASKING_POLICY
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.fixture
def clock(monkeypatch):
    value = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not value:
        pytest.skip("requires the built sync clock")
    binary = Path(value)
    monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: binary)
    monkeypatch.setattr(rust_sync_inventory, "_READY_CERTIFICATES", deque(maxlen=64))
    return binary


def seed(store, count, *, foreign=False):
    sources = []
    with store.connection:
        for i in range(count + int(foreign)):
            part, source_id = f"SEG-{i + 1:03d}", f"private-source-{i}"
            db = store.connection
            db.execute(
                """INSERT INTO segments(id,state,revision,created_at,content_hash)
                   VALUES(?,'sealed',1,'2026-12-05','fixture')""",
                (part,),
            )
            db.execute(
                "INSERT INTO outbound_revisions VALUES(?,1,?,?,X'00')",
                (part, MASKING_POLICY, "ab" * 32),
            )
            db.execute(
                "INSERT INTO source_receipts VALUES(?,?,1,?,?,1,'ready')",
                (source_id, part, MASKING_POLICY, "ab" * 32),
            )
            if i < count:
                db.execute("INSERT INTO source_map VALUES(?,?,1)", (part, source_id))
                db.execute(
                    "INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id) VALUES(?,1,?,'done',?)",
                    (part, f"{part}.md", source_id),
                )
            sources.append({"id": source_id, "title": f"private-title-{i}", "ready": True})
    return sources


def test_warm_native_batch_matches_full_legacy_db_and_omits_foreign_source(
    tmp_path,
    monkeypatch,
    clock,
):
    snapshot = []
    trace = []
    replies = []
    original = rust_sync_inventory._run_local_rust
    monkeypatch.setattr(publication.time, "time", lambda: 1_756_303_408.193_887)

    def log(argv, **kwargs):
        assert argv == [str(clock), "--inventory-readiness"]
        raw = original(argv, **kwargs)
        replies.append((json.loads(kwargs["request"]), json.loads(raw)))
        return raw

    monkeypatch.setattr(rust_sync_inventory, "_run_local_rust", log)
    for threshold in (51, 1):
        with Store(tmp_path / f"archive-{threshold}") as store:
            store.set_setting("receipt_key", "bb" * 32)
            store.set_setting("archive_instance_id", "cc" * 16)
            sources = seed(store, 32, foreign=True)
            if threshold == 1:
                # First fresh observation obtains a validated Rust certificate.
                assert (
                    publication.observe_inventory(store, sources, ready_batch_min=threshold)
                    == set()
                )
            sql = []
            store.connection.set_trace_callback(sql.append)
            assert publication.observe_inventory(store, sources, ready_batch_min=threshold) == set()
            store.connection.set_trace_callback(None)
            trace.append(sql)
            snapshot.append(tuple(store.connection.iterdump()))
            assert (
                store.connection.execute(
                    "SELECT verified_at FROM source_receipts WHERE source_id='private-source-32'"
                ).fetchone()[0]
                == 1
            )
    assert snapshot[0] == snapshot[1]
    assert [sum("UPDATE source_receipts" in statement for statement in sql) for sql in trace] == [
        32,
        1,
    ]
    assert len(replies) == 2 and replies[0] == replies[1]
    assert "private-source-" not in repr(replies) and "private-title-" not in repr(replies)


def test_omission_checkpoint_and_triggers_both_prevent_batch(tmp_path, monkeypatch, clock):
    with Store(tmp_path / "archive") as store:
        db = store.connection
        sources = seed(store, 2)
        assert not publication.observe_inventory(store, sources, ready_batch_min=1)
        with db:
            db.execute(
                "UPDATE sync_jobs SET stage='missing',error='remote_missing' WHERE segment_id='SEG-001'"
            )
            db.execute("INSERT INTO checkpoints VALUES('remote-absence:SEG-001:1','\"done\"')")
        trace = []
        db.set_trace_callback(trace.append)
        assert not publication.observe_inventory(store, sources, ready_batch_min=1)
        db.set_trace_callback(None)
        assert sum("UPDATE source_receipts" in statement for statement in trace) == 2
        assert (
            db.execute("SELECT stage FROM sync_jobs WHERE segment_id='SEG-001'").fetchone()[0]
            == "done"
        )
        assert not db.execute(
            "SELECT 1 FROM checkpoints WHERE key LIKE 'remote-absence:%'"
        ).fetchone()

        db.executescript("""
        CREATE TEMP TABLE witness(source_id TEXT);
        CREATE TEMP TRIGGER receipt_order AFTER UPDATE ON source_receipts BEGIN
           INSERT INTO witness VALUES(new.source_id);
        END;
        """)
        assert not publication.observe_inventory(store, sources, ready_batch_min=1)
        assert [r[0] for r in db.execute("SELECT source_id FROM witness")] == [
            "private-source-0",
            "private-source-1",
        ]


async def test_engine_warm_path_reuses_single_inventory_and_failures_do_not_touch_rows(
    tmp_path,
    monkeypatch,
    clock,
):
    class CountedProvider(Remote):
        calls = 0
        fail = False

        async def list_sources(self):
            self.calls += 1
            if self.fail:
                raise NotebookLMError("synthetic inventory unavailable", "network_error")
            return await super().list_sources()

    with Store(tmp_path / "archive") as store:
        sources = seed(store, 32)
        remote = CountedProvider()
        remote.sources = {row["id"]: {k: v for k, v in row.items() if k != "id"} for row in sources}
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        assert await engine._reconcile_mapped_sources() == []
        trace = []
        store.connection.set_trace_callback(trace.append)
        assert await engine._reconcile_mapped_sources() == []
        assert remote.calls == 2 and not remote.operations
        assert sum("UPDATE source_receipts" in sql for sql in trace) == 1
        before = tuple(store.connection.iterdump())
        remote.fail = True
        with pytest.raises(NotebookLMError, match="inventory unavailable"):
            await engine._reconcile_mapped_sources()
        assert tuple(store.connection.iterdump()) == before
        assert remote.calls == 3 and not remote.operations

        remote.fail = False
        remote.sources["private-source-0"]["ready"] = False
        assert await engine._reconcile_mapped_sources() == []
        assert remote.calls == 4 and not remote.operations
        assert (
            store.connection.execute(
                "SELECT remote_state FROM source_receipts WHERE source_id='private-source-0'"
            ).fetchone()[0]
            == "unready"
        )
        assert (
            store.connection.execute(
                "SELECT stage FROM sync_jobs WHERE segment_id='SEG-001'"
            ).fetchone()[0]
            == "cleanup"
        )


def test_invalid_native_warm_plan_fails_closed(tmp_path, monkeypatch, clock):
    actual = rust_sync_inventory._run_local_rust

    def falsify(argv, **kwargs):
        actual_result = json.loads(actual(argv, **kwargs))
        actual_result["states"][0] = 0
        return json.dumps(actual_result).encode()

    with Store(tmp_path / "archive") as store:
        sources = seed(store, 2)
        before = tuple(store.connection.iterdump())
        monkeypatch.setattr(rust_sync_inventory, "_run_local_rust", falsify)
        with pytest.raises(NotebookLMError, match="No inventory changes were applied"):
            publication.observe_inventory(store, sources, ready_batch_min=1)
        assert tuple(store.connection.iterdump()) == before and not store.connection.in_transaction


def test_replaced_binary_cannot_reuse_previous_rust_certificate(tmp_path, monkeypatch, clock):
    binary = tmp_path / "scoped-clock"
    shutil.copy2(clock, binary)
    monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: binary)
    calls = []
    original = rust_sync_inventory._run_local_rust

    def trace(argv, **kwargs):
        calls.append(argv)
        return original(argv, **kwargs)

    monkeypatch.setattr(rust_sync_inventory, "_run_local_rust", trace)
    with Store(tmp_path / "archive") as store:
        sources = seed(store, 2)
        assert not publication.observe_inventory(store, sources)
        assert not publication.observe_inventory(store, sources)
        assert len(calls) == 1
        info = binary.stat()
        os.utime(binary, ns=(info.st_atime_ns, info.st_mtime_ns + 1))
        assert not publication.observe_inventory(store, sources)
        assert len(calls) == 2
        assert not publication.observe_inventory(store, sources)
        assert len(calls) == 2
