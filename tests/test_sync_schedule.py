import pytest

from ai_memory.rust_sync_advisory import _project
from ai_memory.store import Store


@pytest.mark.parametrize("descendant", [False, True])
@pytest.mark.parametrize("already_queued", [False, True])
def test_held_pending_work_does_not_wake_autosync_or_hide_unrelated_due(
    tmp_path, descendant, already_queued
):
    with Store(tmp_path / "db") as store:
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("tui_auto_sync", True)
        db = store.connection
        current = "SEG-002" if descendant else "SEG-001"
        with db:
            db.execute(
                """INSERT INTO segments(id,state,revision,created_at,content_hash)
                   VALUES('SEG-001',?,?,'2026-12-05','fixture')""",
                ("retired" if descendant else "sealed", 1 if descendant else 2),
            )
            if descendant:
                db.execute(
                    """INSERT INTO segments(id,state,revision,created_at,content_hash)
                       VALUES('SEG-002','sealed',2,'2026-12-05','fixture')"""
                )
                db.execute("INSERT INTO segment_parents VALUES('SEG-002','SEG-001')")
            db.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt)
                   VALUES('SEG-001',1,'old.md','uncertain',1800)"""
            )
            if already_queued:
                db.execute(
                    """INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt)
                       VALUES(?,2,'new.md','pending',0)""",
                    (current,),
                )
        assert store.auto_sync_due() == 1800
        facts = _project(db, "manual", 1000)
        assert (facts["auto_due"], facts["manual_due"]) == (1800, 1800)
        assert facts["recovery"] == "in_flight"

        with db:
            db.execute(
                """INSERT INTO segments(id,state,revision,created_at,content_hash)
                   VALUES('SEG-003','sealed',1,'2026-12-05','fixture')"""
            )
            db.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt)
                   VALUES('SEG-003',1,'unrelated.md','pending',1001)"""
            )
        assert store.auto_sync_due() == 1001
        facts = _project(db, "manual", 1000)
        assert (facts["auto_due"], facts["manual_due"]) == (1001, 1001)


def test_historical_cutover_only_has_no_retry_timer(tmp_path):
    with Store(tmp_path / "db") as store:
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("tui_auto_sync", True)
        db = store.connection
        with db:
            db.execute(
                """INSERT INTO segments(id,state,revision,created_at,content_hash)
                   VALUES('SEG-001','sealed',2,'2026-12-05','fixture')"""
            )
            db.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,failure_phase)
                   VALUES('SEG-001',1,'old.md','superseded','google_docs_cutover')"""
            )
            db.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt)
                   VALUES('SEG-001',2,'new.md','pending',0)"""
            )
        assert store.auto_sync_due() is None
        facts = _project(db, "manual", 1000)
        assert (facts["auto_due"], facts["manual_due"], facts["recovery"]) == (
            None,
            "unknown",
            "in_flight",
        )


async def test_automatic_worker_does_not_open_provider_before_live_retry(tmp_path, monkeypatch):
    from ai_memory.cli import sync_archive

    monkeypatch.setattr("ai_memory.cli.time.time", lambda: 1000.0)

    def unexpected_adapter(*_args, **_kwargs):
        pytest.fail("An automatic no-op must not instantiate the NotebookLM client")

    monkeypatch.setattr("ai_memory.notebook.NotebookLMAdapter", unexpected_adapter)
    with Store(tmp_path / "db") as store:
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("tui_auto_sync", True)
        with store.connection:
            store.connection.executescript("""
                INSERT INTO segments(id,state,revision,created_at,content_hash)
                VALUES('SEG-001','sealed',2,'2026-12-05','fixture');
                INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt)
                VALUES('SEG-001',1,'old.md','uncertain',1800),
                      ('SEG-001',2,'new.md','pending',0);
            """)
        assert await sync_archive(store, automatic=True) == {"automatic": "idle"}
        assert store.get_setting("automatic_sync_started_at") is None


def test_docs_reconciliation_hold_does_not_hide_independent_automatic_work(tmp_path):
    with Store(tmp_path / "db") as store:
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("tui_auto_sync", True)
        db = store.connection
        with db:
            db.execute(
                """INSERT INTO segments(id,state,revision,created_at,content_hash)
                   VALUES('SEG-001','sealed',1,'2026-12-05','fixture')"""
            )
            db.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt,error)
                   VALUES('SEG-001',1,'held.md','pending',0,'docs_web_reconciliation_required')"""
            )
        assert store.auto_sync_due() is None
        with db:
            db.execute(
                """INSERT INTO segments(id,state,revision,created_at,content_hash)
                   VALUES('SEG-002','sealed',1,'2026-12-05','fixture')"""
            )
            db.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt)
                   VALUES('SEG-002',1,'normal.md','pending',1777)"""
            )
        assert store.auto_sync_due() == 1777
