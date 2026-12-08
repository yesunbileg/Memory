"""Configured ready-link keeps provider proof fenced across both native commits."""

import json
import os
import sqlite3
from types import SimpleNamespace

import pytest
from test_native_sync_job_installed import admit_archive
from test_store import conversation
from test_sync import Remote

from ai_memory import rust_sync_checkpoint_wait as checkpoint
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired native runtime",
)


@pytest.mark.asyncio
@pytest.mark.parametrize("fault", ["none", "before_vote", "after_commit", "lost_ack"])
async def test_native_ready_link_keeps_remote_witness_and_generation(tmp_path, monkeypatch, fault):
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    votes = []
    link_outputs = []
    recv = checkpoint._recv
    real_subprocess = checkpoint.subprocess
    remote = Remote()

    def bounce_binding():
        with sqlite3.connect(path) as conn:
            conn.execute("INSERT INTO settings VALUES('notebook_identity', ?)",
                         (json.dumps("temporary identity"),))
            conn.commit()
            conn.execute("DELETE FROM settings WHERE key='notebook_identity'")

    def start(args, **kwargs):
        is_link = args[1] == "--link-sync-ready-bound"
        if is_link:
            assert [kind for kind, _ in remote.operations] == ["upload", "ready"]
            if fault == "before_vote":
                bounce_binding()
        process = real_subprocess.Popen(args, **kwargs)
        if is_link:
            link_outputs.append(process.stdout)
        return process

    def witness(fd, exact, timeout):
        observed = recv(fd, exact, timeout)
        if not any(not output.closed and output.fileno() == fd for output in link_outputs):
            return observed
        votes.append((exact, observed))
        if exact == b"K" and observed:
            with sqlite3.connect(path) as reader:
                assert reader.execute(
                    "SELECT stage,failure_phase FROM sync_jobs"
                ).fetchone() == ("cleanup", None)
                assert reader.execute("SELECT COUNT(*) FROM source_map").fetchone()[0] == 1
                assert reader.execute("SELECT COUNT(*) FROM source_receipts").fetchone()[0] == 1
            if fault == "after_commit":
                bounce_binding()
            if fault == "lost_ack":
                return False
        return observed

    monkeypatch.setattr(checkpoint, "subprocess", SimpleNamespace(
        Popen=start, PIPE=real_subprocess.PIPE, DEVNULL=real_subprocess.DEVNULL,
    ))
    monkeypatch.setattr(checkpoint, "_recv", witness)
    with Store(path) as store:
        admit_archive(store)
        store.ingest(conversation(external_id="synthetic-ready-link"))
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        result = await engine.run_once()
        db = store.connection
        assert [kind for kind, _ in remote.operations] == ["upload", "ready"]
        assert votes[0] == (b"P", True)
        if fault == "none":
            assert votes == [(b"P", True), (b"K", True), (b"A", True)]
            assert result["completed"] == 1
            assert db.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"
        else:
            assert result["completed"] == 0
            assert result["blocked"] == [
                {"segment_id": "SEG-001", "reason": "outbound_snapshot_conflict"}
            ]
            expected = "processing" if fault == "before_vote" else "cleanup"
            assert db.execute("SELECT stage FROM sync_jobs").fetchone()[0] == expected
            count = int(fault != "before_vote")
            assert db.execute("SELECT COUNT(*) FROM source_map").fetchone()[0] == count
            assert db.execute("SELECT COUNT(*) FROM source_receipts").fetchone()[0] == count
