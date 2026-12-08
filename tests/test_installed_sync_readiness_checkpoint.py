"""Ordinary configured readiness startup uses the Rust WAL checkpoint owner."""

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
async def test_native_readiness_checkpoint_owns_registered_transition(tmp_path, monkeypatch, fault):
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    votes = []
    checkpoint_outputs = set()
    recv = checkpoint._recv

    def bounce_binding():
        with sqlite3.connect(path) as conn:
            conn.execute("INSERT INTO settings VALUES('notebook_identity', ?)",
                         (json.dumps("temporary identity"),))
            conn.commit()
            conn.execute("DELETE FROM settings WHERE key='notebook_identity'")

    real_subprocess = checkpoint.subprocess

    def start(args, **kwargs):
        assert args[1] in {"--checkpoint-sync-wait", "--link-sync-ready-bound"}
        is_checkpoint = args[1] == "--checkpoint-sync-wait"
        if is_checkpoint and fault == "before_vote":
            # Both connections see the same final settings, but Python's
            # original generation predates two actual external commits.
            bounce_binding()
        process = real_subprocess.Popen(args, **kwargs)
        if is_checkpoint:
            checkpoint_outputs.add(process.stdout)
        return process

    monkeypatch.setattr(checkpoint, "subprocess", SimpleNamespace(
        Popen=start, PIPE=real_subprocess.PIPE, DEVNULL=real_subprocess.DEVNULL,
    ))

    def witness(fd, exact, timeout):
        observed = recv(fd, exact, timeout)
        if not any(not output.closed and output.fileno() == fd for output in checkpoint_outputs):
            return observed
        votes.append((exact, observed))
        if not observed:
            return False
        if exact == b"K":
            with sqlite3.connect(path) as reader:
                assert reader.execute(
                    "SELECT stage,failure_phase FROM sync_jobs"
                ).fetchone() == ("processing", "readiness")
            if fault == "after_commit":
                bounce_binding()
            elif fault == "lost_ack":
                return False
        return observed

    monkeypatch.setattr(checkpoint, "_recv", witness)
    remote = Remote()
    with Store(path) as store:
        admit_archive(store)
        store.ingest(conversation(external_id="synthetic-readiness-checkpoint"))
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        result = await engine.run_once()
        db = store.connection
        operations = [kind for kind, _ in remote.operations]
        assert operations.count("upload") == 1
        assert votes[0] == (b"P", True)
        if fault == "none":
            assert votes == [(b"P", True), (b"K", True), (b"A", True)]
            assert operations == ["upload", "ready"]
            assert result["completed"] == 1
        else:
            assert operations == ["upload"]
            assert result["completed"] == 0
            assert result["blocked"] == [
                {"segment_id": "SEG-001", "reason": "outbound_snapshot_conflict"}
            ]
            expected = ("registered", None) if fault == "before_vote" else ("processing", "readiness")
            assert tuple(db.execute("SELECT stage,failure_phase FROM sync_jobs").fetchone()) == expected
            assert db.execute("SELECT COUNT(*) FROM source_map").fetchone()[0] == 0
            assert db.execute("SELECT COUNT(*) FROM source_receipts").fetchone()[0] == 0
            assert db.execute("SELECT COUNT(*) FROM registered_sources").fetchone()[0] == 1
