"""Configured prior-inventory failures use a real native retry journal."""

import json
import os
import sqlite3
from types import SimpleNamespace

import pytest
from test_native_sync_job_installed import admit_archive
from test_store import conversation
from test_sync import Remote

from ai_memory import rust_sync_checkpoint_wait as runner
from ai_memory.notebook import NotebookLMError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired native runtime",
)


@pytest.mark.asyncio
@pytest.mark.parametrize("fault", ["timeout", "auth_required", "before_vote", "after_commit", "lost_ack"])
async def test_configured_initial_inventory_failure_journal(tmp_path, monkeypatch, fault):
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    outputs = []
    votes = []
    attempts = []
    receipts = []
    base_time = 1_756_303_408.125
    real_subprocess = runner.subprocess
    real_recv = runner._recv
    kind = "auth_required" if fault == "auth_required" else "timeout"

    def bounce_binding():
        with sqlite3.connect(path) as conn:
            conn.execute("INSERT INTO settings VALUES('notebook_identity', ?)", (json.dumps("other"),))
            conn.commit()
            conn.execute("DELETE FROM settings WHERE key='notebook_identity'")

    def start(args, **kwargs):
        journal = args[1] == "--record-sync-failure-bound"
        if journal:
            assert attempts == [kind]
            receipt = json.loads(os.pread(int(args[2]), 48000, 0))
            assert receipt["version"] == 7
            assert receipt["expected_action"] == ("retry_stop" if kind == "auth_required" else "retry_continue")
            assert receipt["witness"]["source"] is None
            receipts.append(receipt)
            if fault == "before_vote":
                bounce_binding()
        process = real_subprocess.Popen(args, **kwargs)
        if journal:
            outputs.append(process.stdout)
        return process

    def witness(fd, exact, timeout):
        observed = real_recv(fd, exact, timeout)
        if not any(not output.closed and output.fileno() == fd for output in outputs):
            return observed
        votes.append((exact, observed))
        if exact == b"K" and observed:
            with sqlite3.connect(path) as db:
                assert db.execute("SELECT attempts,error,next_attempt FROM sync_jobs").fetchone() == (
                    1, kind, base_time + 30,
                )
            if fault == "after_commit":
                bounce_binding()
            if fault == "lost_ack":
                return False
        return observed

    class InventoryError(Remote):
        async def list_sources(self):
            attempts.append(kind)
            raise NotebookLMError("synthetic suppressed provider details", kind)

    remote = InventoryError()
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: base_time)
    monkeypatch.setattr(runner, "_recv", witness)
    monkeypatch.setattr(runner, "subprocess", SimpleNamespace(
        Popen=start, PIPE=real_subprocess.PIPE, DEVNULL=real_subprocess.DEVNULL,
    ))
    with Store(path) as store:
        admit_archive(store)
        store.ingest(conversation(external_id="synthetic-preupload-retry"))
        engine = SyncEngine(store, SegmentBuilder(store), remote, store.workspace / "sync")
        result = await engine.run_once()
        db = store.connection
        assert len(receipts) == 1
        assert votes[0] == (b"P", True)
        assert attempts == [kind] and not remote.operations
        assert result["completed"] == 0
        assert db.execute("SELECT COUNT(*) FROM registered_sources").fetchone()[0] == 0
        assert db.execute("SELECT COUNT(*) FROM source_map").fetchone()[0] == 0
        assert db.execute("SELECT COUNT(*) FROM source_receipts").fetchone()[0] == 0
        row = tuple(db.execute(
            "SELECT stage,new_source_id,prior_source_ids,attempts,error,next_attempt FROM sync_jobs"
        ).fetchone())
        assert row[:3] == ("pending", None, None)
        assert row[3:] == ((0, None, 0.0) if fault == "before_vote" else (1, kind, base_time + 30))
        if fault in {"timeout", "auth_required"}:
            assert votes == [(b"P", True), (b"K", True), (b"A", True)]
            assert result["blocked"] == [{
                "segment_id": "SEG-001", "reason": kind, "attempts": 1, "next_attempt": base_time + 30,
            }]
            await engine.run_once()
            assert attempts == [kind]
        else:
            assert result["blocked"] == [{"segment_id": "SEG-001", "reason": "native_failure_receipt_hold"}]


@pytest.mark.asyncio
@pytest.mark.parametrize("old_ids,phase", [('["partial-id"]', None), ("[]", "upload")])
async def test_preupload_retry_rejects_historical_partial_attempt(tmp_path, monkeypatch, old_ids, phase):
    from ai_memory.archive_lock import archive_lock
    from ai_memory.rust_sync_direct_reconciliation import capture_inventory_binding
    from ai_memory.rust_sync_failure_receipt import record_sync_failure

    tmp_path.chmod(0o700)
    with Store(tmp_path / "archive.sqlite") as store:
        admit_archive(store)
        store.ingest(conversation(external_id="preupload-historical-sibling"))

        class InventoryError(Remote):
            async def list_sources(self):
                raise NotebookLMError("synthetic ordinary timeout", "timeout")

        remote = InventoryError()
        engine = SyncEngine(store, SegmentBuilder(store), remote, store.workspace / "sync")
        result = await engine.run_once()
        assert result["blocked"][0]["attempts"] == 1
        db = store.connection
        current = dict(db.execute("SELECT * FROM sync_jobs").fetchone())
        binding = capture_inventory_binding(db)
        # Previous preupload journal increments may be retried normally.
        assert engine._eligible_preupload_journal(current, binding)
        # This retained row represents an earlier post-send/partial-source
        # attempt, even after its stage stopped identifying it as dispatched.
        with db:
            db.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,old_source_ids,failure_phase)
                   VALUES(?,?,'historical-not-current','superseded',?,?)""",
                (current["segment_id"], current["revision"] + 1, old_ids, phase),
            )
        before = list(db.execute("SELECT * FROM sync_jobs ORDER BY id"))
        binding = capture_inventory_binding(db)
        assert not engine._eligible_preupload_journal(current, binding)
        digest = db.execute("SELECT sha256 FROM outbound_revisions").fetchone()[0]

        def capture():
            return capture_inventory_binding(db)

        def verify(*, baseline=binding):
            assert capture() == baseline

        votes = []
        recv = runner._recv

        def witness(fd, exact, timeout):
            received = recv(fd, exact, timeout)
            votes.append((exact, received))
            return received

        monkeypatch.setattr(runner, "_recv", witness)
        # Bypass Python admission to prove the locked Rust writer independently
        # refuses the same never-dispatched claim without changing either row.
        with archive_lock(store.path):
            assert record_sync_failure(
                store, current, kind="timeout", exception_class="ordinary",
                expected_action="retry_continue", failed_at=current["next_attempt"],
                enabled=True, binding=binding, bound_version=7, snapshot_sha=digest,
                generation=(verify, capture),
            ) is False
        assert votes == [(b"P", True), (b"K", False)]
        assert list(db.execute("SELECT * FROM sync_jobs ORDER BY id")) == before
        assert not remote.operations
