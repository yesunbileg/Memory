"""Read-only exact ordinary CLI status before and during cold cleanup."""

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store


@pytest.mark.skipif(
    os.getenv("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1", reason="requires the installed CLI"
)
@pytest.mark.parametrize("promoted", [False, True], ids=["staging", "cleanup"])
def test_installed_status_preserves_cold_child_coverage_boundary(tmp_path, promoted):
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    with Store(path) as store:
        store.set_setting("notebook_id", "synthetic-status")
        store.set_setting("archive_instance_id", "ab" * 16)
        db = store.connection
        parents = []
        for index in range(2):
            datum = conversation(external_id=f"synthetic-cold-status-{index}")
            datum["messages"][0]["text"] = f"A synthetic chat about node number {index}."
            store.ingest(datum)
            SegmentBuilder(store).build()
            segment, revision = db.execute(
                "SELECT id,revision FROM segments WHERE state='open'"
            ).fetchone()
            parents.append(segment)
            body = SegmentBuilder(store).render_outbound(segment)
            with db:
                db.execute("UPDATE segments SET state='sealed' WHERE id=?", (segment,))
                store.save_outbound(segment, revision, body)
                source = f"synthetic-status-source-{index}"
                store.attest_source(source, segment, revision)
                db.execute("INSERT INTO source_map VALUES(?,?,?)", (segment, source, revision))
                db.execute("UPDATE source_receipts SET verified_at=? WHERE source_id=?", (123.125, source))
        child = "SEG-003"
        with db:
            db.execute(
                "INSERT INTO segments(id,state,revision,created_at,content_hash) "
                "VALUES(?,'sealed',1,'2025-01-01T00:00:00Z','retained')",
                (child,),
            )
            for pos, row in enumerate(db.execute("SELECT id FROM messages ORDER BY rowid").fetchall()):
                db.execute("INSERT INTO segment_messages VALUES(?,?,?)", (child, row[0], pos))
            store.save_outbound(child, 1, SegmentBuilder(store).render_outbound(child))
            store.attest_source("replacement", child, 1)
            db.execute("INSERT INTO source_map VALUES(?,?,1)", (child, "replacement"))
            db.execute("UPDATE source_receipts SET verified_at=123.125 WHERE source_id='replacement'")
            plan = {"parents": parents, "children": [child]}
            if promoted:
                job = db.execute(
                    "INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id) "
                    "VALUES(?,1,'synthetic-retained-title','cleanup','replacement')",
                    (child,),
                )
                plan["cleanup"] = job.lastrowid
            store.set_setting("cold_archive_plan", plan)
        oracle = store.status()
        assert oracle["last_verified_remote"]["eligible_sources"] == (3 if promoted else 2)
        assert len(oracle["last_verified_remote"]["managed_sources"]) == 3
        assert oracle["ready_conversations"] == 2
        expected = (json.dumps(oracle, ensure_ascii=False, indent=2) + "\n").encode()
        before = tuple(db.iterdump())
    bindir = tmp_path / "bin"
    bindir.mkdir(mode=0o700)
    native = bindir / "ai-memory"
    candidate = os.getenv("AI_MEMORY_COLD_STATUS_TEST_BIN")
    shutil.copy2(Path(candidate) if candidate else Path(sys.executable).with_name("ai-memory"), native)
    shim = bindir / "ai-memory-python"
    shim.write_text("#!/bin/sh\nexit 79\n")
    shim.chmod(0o700)
    actual = subprocess.run(
        [native, "--db", path, "status"],
        env={"HOME": str(tmp_path), "PATH": os.defpath, "LC_ALL": "C.UTF-8"},
        capture_output=True,
        timeout=10,
    )
    assert (actual.returncode, actual.stdout, actual.stderr) == (0, expected, b"")
    with Store(path, existing=True) as store:
        assert tuple(store.connection.iterdump()) == before
