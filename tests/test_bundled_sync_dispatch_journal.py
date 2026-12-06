import json
import os
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import rust_sync_dispatch_journal as policy
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SourceQuota, SyncEngine
from ai_memory.web_docs_transport import DocsReconciliationRequired

NOW = 1_756_303_408.193_887


@pytest.fixture
def native_policy(monkeypatch):
    # These fixtures deliberately test only the legacy subprocess path.
    monkeypatch.setattr("ai_memory.sync.inventory_planner_loaded", lambda: False)
    monkeypatch.setattr("ai_memory.sync.inventory_planner_available", lambda: False)
    path = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not path:
        pytest.skip("requires the built live sync clock")
    monkeypatch.setattr(policy, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: Path(path)))
    monkeypatch.delenv("AI_MEMORY_RUST_SYNC_RETRY_BIN", raising=False)
    calls = []
    original = policy._run_local_rust

    def observe(argv, **kwargs):
        assert argv[1:] == ["--dispatch-journal"]
        result = original(argv, **kwargs)
        calls.append((json.loads(kwargs["request"]), json.loads(result)))
        return result

    monkeypatch.setattr(policy, "_run_local_rust", observe)
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: NOW)
    return calls


def test_native_dispatch_dirty_bypass_and_review_hold(native_policy):
    fields = {"stage": "pending", "new_source_id": None, "next_attempt": NOW + 30}
    checks = [
        (fields, False, False, False, False),
        (fields, True, False, False, True),
        (dict(fields, new_source_id="private-provider-id"), True, False, False, False),
        (dict(fields, stage="uncertain"), True, False, False, False),
        (dict(fields, stage="uncertain"), False, True, False, True),
        (fields, False, True, True, False),
        (dict(fields, next_attempt=NOW), False, False, False, True),
    ]
    for job, changed, review, hold, expected in checks:
        assert (
            policy.native_dispatch(job, NOW, changed=changed, review=review, hold=hold) is expected
        )
    assert [reply["action"] for _, reply in native_policy] == [
        "defer",
        "run",
        "defer",
        "defer",
        "run",
        "defer",
        "run",
    ]
    assert "private-provider-id" not in repr(native_policy)


async def test_native_retry_persists_lost_upload_but_never_replays_it(tmp_path, native_policy):
    path = tmp_path / "archive.sqlite"
    provider = Remote()
    provider.lose_response = True
    with Store(path) as store:
        store.ingest(conversation(title="sensitive-source-title"))
        engine = SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md")
        failed = await engine.run_once()
        saved = store.connection.execute(
            "SELECT stage,attempts,next_attempt FROM sync_jobs"
        ).fetchone()
        assert tuple(saved) == ("uncertain", 1, NOW + 30)
        assert failed["blocked"][0]["next_attempt"] == NOW + 30

    with Store(path) as store:
        engine = SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md")
        assert (await engine.run_once())["deferred"] == 1
        make_retries_due(store)
        result = await engine.run_once()
        assert result["completed"] == 1
        assert result["status"]["sync_status"] == "up_to_date"

    assert [action for action, _ in provider.operations] == ["upload", "ready"]
    assert [reply["action"] for _, reply in native_policy] == [
        "run",
        "retry_continue",
        "defer",
        "run",
    ]
    assert "sensitive-source-title" not in repr(native_policy)


async def test_manual_review_journal_does_not_consume_retry_or_run_automatically(
    tmp_path,
    native_policy,
    monkeypatch,
):
    observations = []

    async def observe(job):
        observations.append(job["stage"])
        raise DocsReconciliationRequired("other_revision")

    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation())
        provider = Remote()
        engine = SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md")
        monkeypatch.setattr(engine, "_process", observe)
        result = await engine.run_once()
        assert result["blocked"][0]["observation"] == "other_revision"
        with store.connection:
            store.connection.execute("UPDATE sync_jobs SET next_attempt=?", (NOW + 120,))
        # Test the already acquired lock path for scheduled sync.
        from ai_memory.archive_lock import archive_lock

        with archive_lock(store.path):
            assert (await engine._run_once_locked(automatic=True))["deferred"] == 1
        assert observations == ["pending"]
        assert (await engine.run_once())["blocked"][0]["observation"] == "other_revision"
        row = store.connection.execute(
            "SELECT stage,attempts,next_attempt,error,failure_phase FROM sync_jobs"
        ).fetchone()
        assert tuple(row) == (
            "pending",
            0,
            NOW + 120,
            "docs_web_reconciliation_required",
            "other_revision",
        )
        assert not provider.operations
    assert [reply["action"] for _, reply in native_policy] == [
        "run",
        "review",
        "defer",
        "run",
        "review",
    ]


async def test_native_quota_retry_stops_remaining_batch(tmp_path, native_policy, monkeypatch):
    attempted = []

    async def quota(job):
        attempted.append(job["id"])
        raise SourceQuota()

    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation(external_id="fixture-a"))
        store.ingest(conversation(external_id="fixture-b"))
        engine = SyncEngine(store, SegmentBuilder(store, target_words=1), Remote(), tmp_path / "md")
        monkeypatch.setattr(engine, "_process", quota)
        result = await engine.run_once()
        assert len(attempted) == 1
        assert result["blocked"][0]["reason"] == "SourceQuota"
        assert [
            tuple(r)
            for r in store.connection.execute(
                "SELECT attempts,next_attempt FROM sync_jobs ORDER BY id"
            )
        ] == [(1, NOW + 30), (0, 0)]
    assert [reply["action"] for _, reply in native_policy] == ["run", "retry_stop"]


def test_malformed_dispatch_or_failure_receipt_cannot_bypass_hold(tmp_path, monkeypatch):
    binary = tmp_path / "regular-file"
    binary.touch()
    monkeypatch.setattr(policy, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    monkeypatch.setattr(
        policy, "_run_local_rust", lambda *_args, **_kwa: b'{"version":1,"action":"run"}'
    )
    job = {"stage": "uncertain", "new_source_id": "id", "next_attempt": NOW + 30}
    assert policy.native_dispatch(job, NOW, changed=False, review=True, hold=True) is None
    assert policy.native_failure(policy.MANUAL_REVIEW, NOW, 0) is None


def test_bundled_journal_cannot_shorten_existing_backoff(tmp_path, monkeypatch):
    binary = tmp_path / "regular-file"
    binary.touch()
    monkeypatch.setattr(policy, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    monkeypatch.setattr(
        policy,
        "_run_local_rust",
        lambda *_args, **_kwa: json.dumps(
            {
                "version": 1,
                "action": "retry_continue",
                "attempts": 4,
                "next_bits": policy._bits(NOW + 30),
            }
        ).encode("ascii"),
    )
    assert policy.native_failure(policy.RETRYABLE, NOW, 3) is None
