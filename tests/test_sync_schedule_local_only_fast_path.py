"""The shared Python/Rust clock must not sweep local-only message history."""

import pytest

from ai_memory.privacy import MASKING_POLICY
from ai_memory.store import Store
from ai_memory.sync_schedule import queue_clock


def test_local_only_idle_work_is_bounded_in_sqlite_steps(tmp_path):
    with Store(tmp_path / "clock.sqlite") as store:
        db = store.connection
        with db:
            db.executescript(
                """
                INSERT INTO conversations(id,external_id,platform,account,models)
                VALUES('local','dot:fixture','chatgpt','synthetic','[]');
                WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000)
                INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
                  SELECT 'm'||i,'local','n'||i,i,'user','text','fixture','digest' FROM n;
                """
            )
        callbacks = 0

        def count():
            nonlocal callbacks
            callbacks += 1
            return 0

        db.set_progress_handler(count, 100)
        try:
            assert tuple(queue_clock(store)) == (0, None, 0)
        finally:
            db.set_progress_handler(None, 0)
        assert callbacks < 40


@pytest.mark.parametrize(
    ("platform", "external_id", "state", "immediate"),
    [
        ("chatgpt", "dot:fixture", "retired", 0),
        ("chatgpt", "Dot:fixture", "retired", 1),
        ("codex", "dot:fixture", "retired", 1),
        ("chatgpt", "publishable", "retired", 1),
        ("chatgpt", "publishable", "sealed", 0),
    ],
)
def test_clock_preserves_local_only_prefix_and_active_assignment(
    tmp_path, platform, external_id, state, immediate
):
    with Store(tmp_path / "clock.sqlite") as store:
        db = store.connection
        with db:
            db.execute(
                """INSERT INTO conversations(id,external_id,platform,account,models)
                   VALUES('chat',?,?,'synthetic','[]')""",
                (external_id, platform),
            )
            db.execute(
                """INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
                   VALUES('m','chat','n',1,'user','text','fixture','digest')"""
            )
            db.execute(
                """INSERT INTO segments(id,state,revision,created_at,content_hash)
                   VALUES('seg',?,1,'2026-01-01','digest')""",
                (state,),
            )
            db.execute("INSERT INTO segment_messages VALUES('seg','m',1)")
            db.execute("INSERT INTO source_map VALUES('seg','source',1)")
            db.execute(
                """INSERT INTO source_receipts
                   (source_id,segment_id,revision,masking_policy,sha256,verified_at)
                   VALUES('source','seg',1,?,'digest',1)""",
                (MASKING_POLICY,),
            )
        assert tuple(queue_clock(store)) == (immediate, None, 0)
