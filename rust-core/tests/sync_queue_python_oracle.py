"""Regenerate the Rust sync-queue fixture with Python's real queue and a fake adapter.

From the repository root:
PYTHONPATH=src python rust-core/tests/sync_queue_python_oracle.py
"""

import asyncio
import json
import logging
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

QUEUE = [
    [8, "A", "pending", False],
    [7, "B", "pending", True],
    [9, "C", "uncertain", False],
    [6, "D", "cleanup", True],
    [4, "E", "processing", False],
    [3, "E", "missing", False],
    [2, "F", "done", False],
    [1, "G", "superseded", False],
    [10, "H", "blocked", False],
]
NOW = 1000.25


def segment(conn, key):
    conn.execute(
        "INSERT OR IGNORE INTO segments(id,state,revision,created_at,content_hash) "
        "VALUES(?,'sealed',1,'2026-01-01','synthetic')",
        (key,),
    )


async def reference(root):
    result = {"queue": QUEUE, "orders": [], "retries": [], "dispatches": []}
    with Store(root / "synthetic.sqlite") as store:
        conn = store.connection
        engine = SyncEngine(store, SegmentBuilder(store), object(), root / "output")
        with conn:
            segment(conn, "parent")
            for job, segment_id, stage, has_parent in QUEUE:
                segment(conn, segment_id)
                conn.execute(
                    "INSERT INTO sync_jobs(id,segment_id,revision,title,stage) VALUES(?,?,?,?,?)",
                    (job, segment_id, int(stage != "missing"), "example", stage),
                )
                if has_parent:
                    conn.execute("INSERT INTO segment_parents VALUES(?,'parent')", (segment_id,))

        async def drained(_result, _changed, jobs):
            return [job["id"] for job in jobs]

        with patch.object(engine, "_drain_batch", new=drained):
            for scope in (None, ["A", "E", "C"], []):
                observed = await engine._drain_queue({}, set(), segment_ids=scope)
                result["orders"].append({"scope": scope, "ids": observed})

        async def timeout(_job):
            raise TimeoutError("synthetic transient refusal")

        with patch.object(engine, "_process", new=timeout):
            for attempts in (0, 1, 2, 6, 7, 8, 500):
                with conn:
                    conn.execute(
                        "UPDATE sync_jobs SET attempts=?,next_attempt=0 WHERE id=8", (attempts,)
                    )
                state = {"completed": 0, "deferred": 0, "blocked": []}
                await engine._drain_queue(state, set(), segment_ids={"A"})
                next_attempt, updated = conn.execute(
                    "SELECT next_attempt,attempts FROM sync_jobs WHERE id=8"
                ).fetchone()
                result["retries"].append([NOW, attempts, next_attempt, updated])

        async def simulated_process(job):
            seen.append(job["stage"])
            return True

        with patch.object(engine, "_process", new=simulated_process):
            for stage, next_attempt, has_registration, changed in (
                ("pending", NOW, False, False),
                ("pending", NOW + 1, False, True),
                ("pending", NOW + 1, True, True),
                ("uncertain", NOW + 1, False, True),
                ("uncertain", NOW, False, False),
                ("processing", NOW, True, False),
                ("done", NOW, False, False),
            ):
                seen = []
                with conn:
                    conn.execute(
                        "UPDATE sync_jobs SET stage=?,next_attempt=?,new_source_id=?,revision=? "
                        "WHERE id=8",
                        (
                            stage,
                            next_attempt,
                            "synthetic-id" if has_registration else None,
                            0 if changed else 1,
                        ),
                    )
                state = {"completed": 0, "deferred": 0, "blocked": []}
                await engine._drain_queue(state, set(), segment_ids={"A"})
                observed = "process" if seen else "defer" if state["deferred"] else "skip"
                result["dispatches"].append(
                    [stage, NOW, next_attempt, has_registration, changed, observed]
                )
    return result


if __name__ == "__main__":
    logging.disable(logging.CRITICAL)
    with TemporaryDirectory(prefix="memory-sync-oracle-") as directory:
        with patch("ai_memory.sync.time.time", return_value=NOW):
            print(json.dumps(asyncio.run(reference(Path(directory))), indent=2))
