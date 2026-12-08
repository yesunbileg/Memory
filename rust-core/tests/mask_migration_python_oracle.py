"""Regenerate synthetic migration fixtures: PYTHONPATH=src python <this file>."""

import json
import sqlite3
import tempfile
from contextlib import closing
from datetime import UTC, datetime
from pathlib import Path
from unittest.mock import patch

from ai_memory.mask_policy_migration import plan_v4
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

HERE = Path(__file__).parent / "fixtures"
CASES = {
    "proven_pending": "",
    "proven_blocked": "UPDATE sync_jobs SET stage='blocked'",
    "uncertain": "UPDATE sync_jobs SET stage='uncertain'",
    "uploading": "UPDATE sync_jobs SET stage='uploading'",
    "registered": "UPDATE sync_jobs SET stage='registered'",
    "missing": "UPDATE sync_jobs SET stage='missing'",
    "unknown": "UPDATE sync_jobs SET stage='unknown'",
    "known_empty_remote_inventory": "UPDATE sync_jobs SET prior_source_ids='[]'",
    "old_receipt": """INSERT INTO source_receipts
        SELECT 'synthetic-r1',id,0,3,content_hash,5,'ready' FROM segments""",
    "dangling_registration": "INSERT INTO registered_sources VALUES('synthetic-r1')",
    "superseded_history": "UPDATE sync_jobs SET stage='superseded'",
    "unproved_hash": "UPDATE outbound_revisions SET sha256=printf('%064d',1)",
    "new_epoch": "UPDATE outbound_revisions SET masking_policy=4",
    "stale_revision": "UPDATE segments SET revision=revision+1",
    "docs_present": "CREATE TABLE google_docs_publications(dummy)",
    "restored_history": "INSERT INTO settings VALUES('restored_from','null')",
    "restored_before_docs": """INSERT INTO settings VALUES('restored_from','{}');
        CREATE TABLE google_docs_publications(dummy)""",
    "foreign_schema": "PRAGMA user_version=4",
    "provenance_key_missing": "DELETE FROM settings WHERE key='receipt_key'",
    "superseded_merge_parent": """
        INSERT INTO segments(id,state,revision,created_at)
            VALUES('SEG-999','retired',1,'2026-01-01T00:00:00Z');
        INSERT INTO segment_parents SELECT segment_id,'SEG-999' FROM sync_jobs;
        INSERT INTO sync_jobs(segment_id,revision,title,stage,prior_source_ids)
            VALUES('SEG-999',1,'synthetic-parent.md','superseded','[]')
    """,
    "valid_shape_wrong_receipt_key": (
        "UPDATE settings SET value=json_quote(printf('%064d',1)) WHERE key='receipt_key'"
    ),
    "blob_limit": """
        UPDATE outbound_revisions SET snapshot=zeroblob(8388609)
    """,
    "row_limit": """
        WITH RECURSIVE ticks(at) AS (
           VALUES(2) UNION ALL SELECT at+1 FROM ticks WHERE at<1025
        )
        INSERT INTO sync_jobs(segment_id,revision,title)
            SELECT segment_id,at,'synthetic.md' FROM sync_jobs,ticks
    """,
}


class FixedDateTime(datetime):
    @classmethod
    def now(cls, tz=None):
        return datetime(2026, 1, 1, tzinfo=UTC).astimezone(tz)


with (
    tempfile.TemporaryDirectory() as directory,
    Store(Path(directory) / "archive.sqlite") as owner,
):
    # Public synthetic fixture key, never a copied archive receipt key.
    owner.set_setting("receipt_key", "ab" * 32)
    owner.ingest(
        {
            "platform": "codex",
            "account": "synthetic",
            "external_id": "fixture",
            "title": "Synthetic fixture",
            "messages": [
                {
                    "native_id": "m1",
                    "sequence": 1,
                    "role": "user",
                    "kind": "text",
                    "text": "Зөвхөн fixture",
                }
            ],
        }
    )
    builder = SegmentBuilder(owner)
    with patch("ai_memory.segments.datetime", FixedDateTime):
        builder.build()
    SyncEngine(owner, builder, None, Path(directory) / "out")._enqueue()
    # Capture only the minimal schema and synthetic evidence used by the planner,
    # not the full archive or host-dependent default settings.
    wanted = {
        "segments",
        "segment_parents",
        "sync_jobs",
        "outbound_revisions",
        "source_receipts",
        "source_map",
        "legacy_job_snapshots",
        "registered_sources",
        "settings",
        "checkpoints",
    }
    statements = []
    for line in owner.connection.iterdump():
        if any(
            line.startswith(
                (f'INSERT INTO "{table}"', f"CREATE TABLE {table} ", f"CREATE TABLE {table}(")
            )
            for table in wanted
        ):
            if not line.startswith('INSERT INTO "settings"') or "receipt_key" in line:
                statements.append(line)
    data = (
        "\n".join(
            [
                "PRAGMA foreign_keys=OFF;",
                *statements,
                "PRAGMA foreign_keys=ON;",
                "PRAGMA user_version=3;",
            ]
        )
        + "\n"
    )
result = []
for name, mutate in CASES.items():
    with closing(sqlite3.connect(":memory:")) as db:
        db.executescript(data)
        db.executescript(mutate)
        db.execute("PRAGMA query_only=ON")
        db.execute("BEGIN")
        plan = plan_v4(db)
        result.append([name, mutate, plan.candidates, list(plan.holds)])
assert result[0][2:] == [1, []], result[0]
(HERE / "mask_migration_seed.sql").write_text(data, encoding="utf-8")
(HERE / "mask_migration_python_oracle.json").write_text(
    json.dumps(result, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
)
