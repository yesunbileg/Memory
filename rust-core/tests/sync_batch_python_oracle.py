"""Observe the real Python sync engine on synthetic archives + an in-memory remote.

From the repository root: PYTHONPATH=src:tests python rust-core/tests/sync_batch_python_oracle.py
No adapter initialization, provider, or account data is involved.
"""

import asyncio
import json
import logging
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from test_store import conversation
from test_sync import Remote

from ai_memory.privacy import MASKING_POLICY, snapshot_sha256
from ai_memory.publication import observe_inventory
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

NOW = 1000.0
CASES = (
    "reconcile_matching_registration",
    "reconcile_without_exact_match",
    "poll_known_registration",
    "record_after_ready_checkpoint_failure",
    "resume_cleanup_with_ready_replacement",
    "preserve_missing_hold",
)


async def observe(folder, name):
    fake = Remote()
    with Store(folder / "db.sqlite") as store:
        db = store.connection
        chat = conversation()
        store.ingest(chat)
        engine = SyncEngine(store, SegmentBuilder(store), fake, folder / "rendered")
        if name.startswith("reconcile_"):
            fake.lose_response = True
        elif name == "poll_known_registration":
            fake.fail_ready = True
        elif name == "record_after_ready_checkpoint_failure":
            db.execute("""CREATE TRIGGER fixture_interrupted_map BEFORE INSERT ON source_map
                          BEGIN SELECT RAISE(ABORT, 'simulated stop'); END""")
        await engine.run_once()
        if name == "reconcile_without_exact_match":
            for source in fake.sources.values():
                source["text"] = "Synthetic unrelated text does not prove ownership."
        if name == "record_after_ready_checkpoint_failure":
            db.execute("DROP TRIGGER fixture_interrupted_map")
        if name == "resume_cleanup_with_ready_replacement":
            chat["messages"][0]["text"] = "Synthetic replacement revision."
            store.ingest(chat)
            fake.fail_delete = True
            await engine.run_once()
        if name == "preserve_missing_hold":
            fake.sources.clear()
            observe_inventory(store, [])
        fake.fail_ready = False
        fake.fail_delete = False
        with db:
            db.execute("UPDATE sync_jobs SET next_attempt=0 WHERE stage NOT IN ('done','superseded')")
        active = db.execute("SELECT * FROM sync_jobs WHERE stage NOT IN ('done','superseded')").fetchall()
        job, = active
        source_id = job["new_source_id"]
        registered = source_id and db.execute(
            "SELECT 1 FROM registered_sources WHERE source_id=?",
            [source_id],
        ).fetchone()
        mapped_attested = source_id and db.execute(
            """SELECT 1 FROM source_map m JOIN source_receipts r
                 ON m.source_id=r.source_id AND m.segment_id=r.segment_id AND m.revision=r.revision
               WHERE m.source_id=? AND m.segment_id=? AND m.revision=?""",
            [source_id, job["segment_id"], job["revision"]],
        ).fetchone()
        observed = fake.sources.get(source_id)
        outbound = db.execute(
            "SELECT masking_policy,snapshot,sha256 FROM outbound_revisions WHERE segment_id=? AND revision=?",
            [job["segment_id"], job["revision"]],
        ).fetchone()
        snapshot_verified = outbound is not None and (
            outbound["masking_policy"] == MASKING_POLICY
            and snapshot_sha256(bytes(outbound["snapshot"])) == outbound["sha256"]
        )
        pinned_segment = db.execute(
            "SELECT state,revision FROM segments WHERE id=?", [job["segment_id"]],
        ).fetchone()
        facts = {
            "name": name,
            "stage": job["stage"],
            "registration": "verified" if registered or mapped_attested else "unverified" if source_id else "none",
            "checkpoint": "mapped" if mapped_attested else "unmapped",
            "remote": ("unchecked" if not source_id else "absent" if observed is None
                       else "ready" if observed["ready"] else "processing"),
            "prior_inventory": job["prior_source_ids"] is not None,
            "snapshot_verified": snapshot_verified,
            "revision_current": pinned_segment["state"] != "retired" and pinned_segment["revision"] == job["revision"],
        }
        before = len(fake.operations)
        await engine.run_once()
        operations = [operator for operator, _ in fake.operations[before:]]
        stage = db.execute("SELECT stage FROM sync_jobs WHERE id=?", [job["id"]]).fetchone()[0]
        assert "upload" not in operations, (name, operations)
        return facts | {"python_stage_after": stage, "python_operations": operations}


async def generate(root):
    return [await observe(root / name, name) for name in CASES]


if __name__ == "__main__":
    logging.disable(logging.CRITICAL)
    with TemporaryDirectory(prefix="memory-batch-real-python-") as directory:
        with patch("ai_memory.sync.time.time", return_value=NOW):
            print(json.dumps(asyncio.run(generate(Path(directory))), indent=2))
