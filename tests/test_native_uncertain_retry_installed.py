"""An empty recovery observation journals an uncertain send without replaying it."""

import json
import os
import sqlite3
from types import SimpleNamespace

import pytest
from test_native_sync_job_installed import NOW, admit_archive, witness_native_jobs
from test_native_sync_readiness_installed import job_state, registrations, source_map
from test_store import conversation
from test_sync import Remote

from ai_memory import rust_sync_checkpoint_wait as runner
from ai_memory.rust_sync_job import JobAction
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed native runtime",
)


@pytest.mark.asyncio
@pytest.mark.parametrize("fault", [
    "ordinary", "inventory-rebind", "child-rebind", "snapshot-cas",
    "lost-ack", "aba-before-vote", "aba-after-commit",
])
async def test_installed_uncertain_observation_never_authorizes_resend(tmp_path, monkeypatch, fault):
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    traces = witness_native_jobs(monkeypatch)
    clock = [NOW]
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: clock[0])
    votes = []
    outputs = []
    real_subprocess = runner.subprocess
    receive = runner._recv

    def rebind(*, restore=False):
        with sqlite3.connect(path) as db:
            db.execute("INSERT INTO settings VALUES('storage_path',?)", (json.dumps("rebound"),))
            if restore:
                db.commit()
                db.execute("DELETE FROM settings WHERE key='storage_path'")

    def observed_run(argv, **kwargs):
        scoped = argv[1] == "--record-sync-failure-bound"
        if scoped:
            assert argv[0].startswith("/proc/self/fd/")
            packet = json.loads(os.pread(int(argv[2]), 48 * 1024, 0))
            witness = packet["witness"]
            assert packet["version"] == 8
            assert (witness["stage"], witness["failure_phase"], witness["kind"], witness["source"]) == (
                "uncertain", None, "UploadUncertain", None,
            )
            assert json.loads(witness["prior_sources"]) == []
            if fault == "child-rebind":
                rebind()
            if fault == "aba-before-vote":
                rebind(restore=True)
            if fault == "snapshot-cas":
                with sqlite3.connect(path) as db:
                    db.execute("UPDATE outbound_revisions SET snapshot=?", (b"changed approved bytes",))
        process = real_subprocess.Popen(argv, **kwargs)
        if scoped:
            outputs.append(process.stdout)
        return process

    def observed_vote(fd, exact, timeout):
        observed = receive(fd, exact, timeout)
        if not any(not output.closed and output.fileno() == fd for output in outputs):
            return observed
        votes.append((exact, observed))
        if exact == b"K" and observed:
            with sqlite3.connect(path) as db:
                assert db.execute(
                    "SELECT attempts,error FROM sync_jobs WHERE stage='uncertain'"
                ).fetchone() == (2, "UploadUncertain")
            if fault == "aba-after-commit":
                rebind(restore=True)
            if fault == "lost-ack":
                return False
        return observed

    monkeypatch.setattr(runner, "subprocess", SimpleNamespace(
        Popen=observed_run, PIPE=real_subprocess.PIPE, DEVNULL=real_subprocess.DEVNULL,
    ))
    monkeypatch.setattr(runner, "_recv", observed_vote)

    class InventoryFault(Remote):
        missing = False
        rebound = False

        async def list_sources(self):
            if (
                fault == "inventory-rebind" and self.missing and not self.rebound
                and traces[-1:] == [("uncertain", False, JobAction.VALIDATE_THEN_OBSERVE)]
            ):
                self.rebound = True
                rebind()
            return await super().list_sources()

    remote = InventoryFault()
    remote.lose_response = True

    def engine(store):
        return SyncEngine(store, SegmentBuilder(store, target_words=1), remote, tmp_path / "md")

    def uncertain_row(store):
        return tuple(store.connection.execute(
            """SELECT attempts,next_attempt,error,prior_source_ids,old_source_ids,title
               FROM sync_jobs ORDER BY id LIMIT 1"""
        ).fetchone())

    with Store(path) as store:
        admit_archive(store)
        store.ingest(conversation())
        assert (await engine(store).run_once())["completed"] == 0
        assert job_state(store.connection) == [("uncertain", None, None)]
        assert votes == []
        baseline = uncertain_row(store)
        assert baseline[:2] == (1, NOW + 30)
        if fault != "ordinary":
            sample = conversation(external_id="later-job")
            sample["messages"][0]["text"] = "distinct material for the later job"
            store.ingest(sample)
    previous = remote.sources.pop("source-1")
    remote.missing = True
    clock[0] += 31
    with Store(path, existing=True) as store:
        result = await engine(store).run_once()
        assert result["completed"] == 0
        assert result["blocked"][0]["reason"] == {
            "ordinary": "UploadUncertain", "inventory-rebind": "outbound_snapshot_conflict",
            "child-rebind": "native_failure_receipt_hold", "lost-ack": "native_failure_receipt_hold",
            "snapshot-cas": "native_failure_receipt_hold",
            "aba-before-vote": "native_failure_receipt_hold",
            "aba-after-commit": "native_failure_receipt_hold",
        }[fault]
        prepared = [(b"P", True)]
        committed = [*prepared, (b"K", True)]
        assert votes == {
            "ordinary": [*committed, (b"A", True)], "inventory-rebind": [],
            "child-rebind": prepared, "lost-ack": committed, "snapshot-cas": prepared,
            "aba-before-vote": prepared, "aba-after-commit": [*committed, (b"A", False)],
        }[fault]
        assert job_state(store.connection) == [("uncertain", None, None)] + (
            [("pending", None, None)] if fault != "ordinary" else []
        )
        assert registrations(store.connection) == []
        assert source_map(store.connection) == []
        assert uncertain_row(store) == (
            (2, NOW + 91, "UploadUncertain", *baseline[3:])
            if fault in ("ordinary", "lost-ack", "aba-after-commit") else baseline
        )
    assert [action for action, _ in remote.operations] == ["upload"]
    if fault == "ordinary":
        remote.missing = False
        remote.sources["source-1"] = previous
        with Store(path, existing=True) as store:
            running = engine(store)
            assert (await running.run_once())["completed"] == 0
            clock[0] += 61
            assert (await running.run_once())["completed"] == 1
            assert source_map(store.connection) == [("source-1",)]
        assert votes == [(b"P", True), (b"K", True), (b"A", True)]
        assert [action for action, _ in remote.operations] == ["upload", "ready"]


@pytest.mark.asyncio
async def test_retained_journal_native_cas_rejects_changed_approved_snapshot(tmp_path, monkeypatch):
    from ai_memory.archive_lock import archive_lock
    from ai_memory.rust_sync_direct_reconciliation import capture_inventory_binding
    from ai_memory.rust_sync_failure_receipt import record_sync_failure

    tmp_path.chmod(0o700)
    remote = Remote()
    remote.lose_response = True
    with Store(tmp_path / "archive.sqlite") as store:
        admit_archive(store)
        store.ingest(conversation())
        assert not (await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md").run_once())[
            "completed"
        ]
        db = store.connection
        original = dict(db.execute("SELECT * FROM sync_jobs").fetchone())
        assert original["stage"] == "uncertain" and original["new_source_id"] is None
        digest = db.execute("SELECT sha256 FROM outbound_revisions").fetchone()[0]
        with db:
            db.execute("UPDATE outbound_revisions SET snapshot=?", (b"changed approved bytes",))
        binding = capture_inventory_binding(db)
        votes = []
        receive = runner._recv

        def capture():
            return capture_inventory_binding(db)

        def verify(*, baseline=binding):
            assert capture() == baseline

        def observed_vote(fd, exact, timeout):
            observed = receive(fd, exact, timeout)
            votes.append((exact, observed))
            return observed

        monkeypatch.setattr(runner, "_recv", observed_vote)
        # Give the native writer a fresh generation but the original approved
        # digest; its immutable snapshot CAS must independently refuse.
        with archive_lock(store.path):
            assert record_sync_failure(
                store, original, kind="UploadUncertain", exception_class="ordinary",
                expected_action="retry_continue", failed_at=original["next_attempt"] + 1,
                enabled=True, binding=binding, bound_version=8, snapshot_sha=digest,
                generation=(verify, capture),
            ) is False
        assert votes == [(b"P", True), (b"K", False)]
        assert dict(db.execute("SELECT * FROM sync_jobs").fetchone()) == original
        assert source_map(db) == [] and registrations(db) == []
        assert [action for action, _ in remote.operations] == ["upload"]
