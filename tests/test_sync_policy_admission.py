"""A registered parent must not fence due descendants on stale policy grounds."""

import sqlite3
from pathlib import Path

import pytest

SCHEDULE_SQL = Path(__file__).parents[1] / "src/ai_memory/sync_schedule.sql"


@pytest.mark.parametrize(("snapshot_policy", "expected_deadline"), [(4, 1.0), (3, 1000.0)])
def test_raw_policy_determines_automatic_descendant_eligibility(
    snapshot_policy, expected_deadline
):
    with sqlite3.connect(":memory:") as db:
        db.executescript("""
            CREATE TABLE conversations(id, platform, external_id);
            CREATE TABLE messages(id, conversation_id);
            CREATE TABLE segment_parents(parent_id, segment_id);
            CREATE TABLE checkpoints(key);
            CREATE TABLE outbound_revisions(segment_id, revision, masking_policy);
            CREATE TABLE segment_messages(segment_id, message_id);
            CREATE TABLE segments(id, state, content_hash, revision);
            CREATE TABLE source_map(segment_id, source_id, revision);
            CREATE TABLE source_receipts(source_id, masking_policy);
            CREATE TABLE sync_jobs(
                segment_id, stage, failure_phase, new_source_id, revision, error, next_attempt
            );
            INSERT INTO segments VALUES ('parent','active','parent-hash',1),
                                       ('child','active','child-hash',1);
            INSERT INTO segment_parents VALUES ('parent','child');
            INSERT INTO sync_jobs VALUES ('parent','registered',NULL,'source',1,NULL,1000.0),
                                         ('child','pending',NULL,NULL,1,NULL,1.0);
        """)
        db.execute("INSERT INTO outbound_revisions VALUES ('parent', 1, ?)", (snapshot_policy,))
        schedule = SCHEDULE_SQL.read_text(encoding="utf-8")
        assert db.execute(schedule, (4, "{}", "[]")).fetchone() == (
            0, expected_deadline, 0
        )
