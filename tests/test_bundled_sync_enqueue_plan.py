"""Check ordinary enqueue selection with a real native local policy."""

import os
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory import rust_sync_enqueue_plan as native
from ai_memory import rust_sync_inventory_inprocess as resident
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.fixture
def pinned_inventory(monkeypatch):
    path = Path(os.environ.get("AI_MEMORY_TEST_INVENTORY_LIBRARY") or resident._library_path())
    if not path.is_file():
        pytest.skip("requires the pinned inventory library")
    monkeypatch.setattr(resident, "_library_path", lambda: path)
    monkeypatch.setattr(resident, "_PACKAGE", None)
    monkeypatch.setattr(resident, "_REJECTED", False)


def test_default_native_enqueue_uses_in_transaction_holds(
    tmp_path, monkeypatch, pinned_inventory
):
    class NoRemote:
        def __getattr__(self, key):
            pytest.fail("local queue selection unexpectedly reached the provider")

    store = Store(tmp_path / "archive.db")
    engine = SyncEngine(store, SegmentBuilder(store), NoRemote(), tmp_path / "out")
    db = store.connection
    db.executemany(
        """INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES
           (?,'sealed',2,'time','nonempty')""",
        ((f"SEG-{i:03}",) for i in range(1, 12)),
    )
    db.execute("UPDATE segments SET state='retired' WHERE id='SEG-004'")
    db.execute("UPDATE segments SET content_hash='' WHERE id='SEG-005'")
    db.execute("INSERT INTO source_map VALUES('SEG-006','same-revision',2)")
    db.executemany(
        """INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id) VALUES
           (?,?,'pending-title',?,?)""",
        [
            ("SEG-001", 1, "uncertain", None),
            ("SEG-007", 1, "missing", None),
            ("SEG-008", 1, "uncertain", "known-registration"),
            ("SEG-009", 2, "pending", None),
        ],
    )
    db.executemany(
        "INSERT INTO segment_parents(segment_id,parent_id) VALUES(?,?)",
        [("SEG-002", "SEG-001"), ("SEG-003", "SEG-008")],
    )
    db.commit()
    subject = store.ingest(conversation(platform="chatgpt", external_id="dot:local-fixture"))
    db.execute(
        """INSERT INTO segment_messages
           SELECT 'SEG-011',m.id,1 FROM messages m WHERE m.conversation_id=?""",
        (subject,),
    )
    db.commit()
    store.set_setting(
        "cold_archive_plan",
        {
            "parents": ["SEG-002", "SEG-010"],
            "children": ["SEG-009"],
        },
    )

    def selection(segment_ids=None):
        return [
            (s["id"], j["id"] if j is not None else None)
            for s, j in engine._enqueue_entries(segment_ids)
        ]

    calls = []
    lookup = native._native_symbol

    def trace():
        call = lookup()
        assert call is not None

        def count(*args):
            calls.append(args[0])
            return call(*args)

        return count

    monkeypatch.setattr(native, "_native_symbol", trace)
    db.execute("BEGIN IMMEDIATE")
    try:
        assert selection() == [("SEG-003", None), ("SEG-008", None)]
        assert calls == [0, 1]
        # A malformed permit from an ABI mismatch must not unhold the root,
        # its descendant, or the Dot segment; fallback is provider-free.
        monkeypatch.setattr(native, "_native_symbol", lambda: lambda *args: (1 << 11) - 1)
        assert selection() == [("SEG-003", None), ("SEG-008", None)]
        # The normal rootless case still calls Rust, but never reads
        # unrelated ancestry. It sees uncommitted changes in the writer.
        monkeypatch.setattr(native, "_native_symbol", trace)
        db.execute(
            "UPDATE sync_jobs SET new_source_id='registered-inside-tx' WHERE segment_id='SEG-001'"
        )
        queries = []
        db.set_trace_callback(queries.append)
        calls.clear()
        assert selection({"SEG-001", "SEG-002", "SEG-009"}) == [
            ("SEG-001", None),
            ("SEG-009", 4),
        ]
        assert calls == [0, 1]
        assert not any("SELECT parent_id,segment_id FROM segment_parents" in sql for sql in queries)
        assert selection({"SEG-006"}) == []
    finally:
        db.rollback()
        store.close()


@pytest.mark.parametrize("late_hold", [False, True])
def test_enqueue_rereads_late_job_after_pending_migration_releases_transaction(
    tmp_path, monkeypatch, pinned_inventory, late_hold
):
    import sqlite3
    from contextlib import closing

    path = tmp_path / "archive.sqlite"
    with Store(path) as store:
        db = store.connection
        with db:
            db.executemany(
                "INSERT INTO segments(id,state,revision,created_at,content_hash) "
                "VALUES (?,'sealed',1,'time','synthetic')",
                [("SEG-001",), ("SEG-002",)],
            )
            db.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title) VALUES('SEG-001',1,'old.md')"
            )
        engine = SyncEngine(store, SegmentBuilder(store), object(), tmp_path / "out")
        monkeypatch.setattr(
            engine,
            "_prepare_snapshot",
            lambda segment, _revision: ("synthetic original", segment + " safe", segment + ".md"),
        )
        actual_migrate = engine._migrate_pending_snapshot

        def migrate_then_other_owner(job):
            actual_migrate(job)
            assert not db.in_transaction
            with closing(sqlite3.connect(path)) as second, second:
                if late_hold:
                    # A newly missing earlier revision must remove the later
                    # revision from the restarted eligibility snapshot.
                    second.execute("UPDATE segments SET revision=2 WHERE id='SEG-002'")
                    second.execute(
                        "INSERT INTO sync_jobs(segment_id,revision,title,stage) "
                        "VALUES('SEG-002',1,'historical.md','missing')"
                    )
                else:
                    second.execute(
                        "INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id) "
                        "VALUES('SEG-002',1,'already.md','registered','synthetic-registered')"
                    )

        monkeypatch.setattr(engine, "_migrate_pending_snapshot", migrate_then_other_owner)
        engine._enqueue(segment_ids={"SEG-001", "SEG-002"})
        rows = db.execute(
            "SELECT segment_id,title,stage,new_source_id FROM sync_jobs ORDER BY segment_id"
        )
        assert list(map(tuple, rows)) == [
            ("SEG-001", "SEG-001.md", "pending", None),
            (
                ("SEG-002", "historical.md", "missing", None)
                if late_hold
                else ("SEG-002", "already.md", "registered", "synthetic-registered")
            ),
        ]
        assert [p.name for p in (tmp_path / "out").iterdir()] == ["SEG-001.md"]


def test_enqueue_late_owner_during_prepare_after_migration(tmp_path, monkeypatch, pinned_inventory):
    import sqlite3
    from contextlib import closing

    path = tmp_path / "archive.sqlite"
    with Store(path) as store:
        db = store.connection
        with db:
            db.executemany(
                "INSERT INTO segments(id,state,revision,created_at,content_hash) "
                "VALUES (?,'sealed',1,'time','synthetic')",
                [("SEG-001",), ("SEG-002",)],
            )
            db.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title) VALUES('SEG-001',1,'old.md')"
            )
        engine = SyncEngine(store, SegmentBuilder(store), object(), tmp_path / "out")
        contender_attempts = []

        def prepare(segment, _revision):
            if segment == "SEG-001":
                return ("synthetic original", segment + " safe", segment + ".md")
            with (
                closing(sqlite3.connect(path, timeout=0.01)) as second,
                pytest.raises(sqlite3.OperationalError, match="database is locked"),
            ):
                second.execute(
                    "INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id) "
                    "VALUES('SEG-002',1,'already.md','registered','synthetic-registered')"
                )
            contender_attempts.append(segment)
            return ("synthetic original", segment + " safe", segment + ".md")

        monkeypatch.setattr(engine, "_prepare_snapshot", prepare)
        engine._enqueue(segment_ids={"SEG-001", "SEG-002"})
        assert contender_attempts == ["SEG-002"]

    # Fresh Store, same revision set: queue/immutable outbound and files
    # remain identical after replay, and no provider is available.
    with Store(path) as reopened:
        engine = SyncEngine(reopened, SegmentBuilder(reopened), object(), tmp_path / "out")
        monkeypatch.setattr(
            engine,
            "_prepare_snapshot",
            lambda segment, _revision: ("synthetic original", segment + " safe", segment + ".md"),
        )
        engine._enqueue(segment_ids={"SEG-001", "SEG-002"})
        db = reopened.connection
        rows = db.execute(
            "SELECT segment_id,title,stage,new_source_id FROM sync_jobs ORDER BY segment_id"
        )
        assert list(map(tuple, rows)) == [
            ("SEG-001", "SEG-001.md", "pending", None),
            ("SEG-002", "SEG-002.md", "pending", None),
        ]
        assert sorted((p.name, p.read_text()) for p in (tmp_path / "out").iterdir()) == [
            ("SEG-001.md", "SEG-001 safe"),
            ("SEG-002.md", "SEG-002 safe"),
        ]
        assert db.execute("SELECT count(*) FROM outbound_revisions").fetchone()[0] == 2
