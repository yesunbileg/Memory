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
    assert [req["phase"] for req, _ in native_policy] == [
        "predispatch",
        "failure",
        "predispatch",
        "predispatch",
    ]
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
    assert [req["phase"] for req, _ in native_policy] == [
        "predispatch",
        "failure",
        "predispatch",
        "predispatch",
        "failure",
    ]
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


def test_native_processing_failure_exhaustive_and_unsafe_receipt(native_policy, monkeypatch):
    from itertools import product

    names = ("has_source", "owned", "mapped", "processing", "finalize_uncertain")
    for flags in product((False, True), repeat=5):
        facts = dict(zip(names, flags, strict=True))
        assert policy.native_processing_failure(**facts) == policy.portable_processing_failure(
            **facts
        )
    assert len(native_policy) == 32
    assert all(request["phase"] == "processing_failure" for request, _ in native_policy)
    monkeypatch.setattr(
        policy, "_run_local_rust", lambda *_args, **_kwargs: b'{"version":1,"action":"cleanup"}'
    )
    assert (
        policy.native_processing_failure(
            has_source=True, owned=True, mapped=False, processing=True, finalize_uncertain=True
        )
        is None
    )


@pytest.fixture
def engine_writer(monkeypatch, native_policy):
    from ai_memory import rust_sync_failure_receipt as bridge
    from ai_memory import rust_sync_finish_cleanup as owner

    binary = Path(os.environ["AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN"])
    monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    actual = bridge._run_local_rust
    calls = []

    def observe(argv, **kwargs):
        assert argv[1] == "--record-sync-failure"
        packet = json.loads(os.pread(int(argv[2]), 48 * 1024, 0))
        raw = actual(argv, **kwargs)
        calls.append((packet, json.loads(raw)))
        return raw

    monkeypatch.setattr(bridge, "_run_local_rust", observe)
    return calls, observe


@pytest.mark.parametrize("fault", ["none", "lost_ack", "before_commit", "unqualified", "conflict"])
async def test_opt_in_engine_failure_handoff_holds_without_replay(
    tmp_path, native_policy, engine_writer, monkeypatch, fault
):
    from ai_memory import rust_sync_failure_receipt as bridge
    from ai_memory.rust_catalog import _BridgeError

    calls, observe = engine_writer
    provider = Remote()
    provider.lose_response = True
    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation())
        engine = SyncEngine(
            store, SegmentBuilder(store), provider, tmp_path / "md", native_failure_writer=True
        )

        def child(argv, **kwargs):
            if fault == "before_commit":
                raise _BridgeError("synthetic interruption")
            if fault == "conflict":
                with store.connection as db:
                    db.execute("UPDATE sync_jobs SET attempts=attempts+1")
            raw = observe(argv, **kwargs)
            if fault == "lost_ack":
                raise _BridgeError("synthetic lost acknowledgement")
            return raw

        monkeypatch.setattr(bridge, "_run_local_rust", child)
        if fault == "unqualified":
            monkeypatch.setattr(bridge, "borrow_archive_writer", lambda _store: None)
        first = await engine.run_once()
        row = store.connection.execute(
            "SELECT stage,attempts,next_attempt,error FROM sync_jobs"
        ).fetchone()
        assert row["stage"] == "uncertain"
        if fault == "none":
            assert tuple(row) == ("uncertain", 1, NOW + 30, "TimeoutError")
            assert first["blocked"][0]["reason"] == "TimeoutError"
            assert calls[0][0]["exception_class"] == "ordinary"
            assert calls[0][1]["status"] == "committed"
            assert (await engine.run_once())["deferred"] == 1
            make_retries_due(store)
            assert (await engine.run_once())["completed"] == 1
            assert [action for action, _ in provider.operations] == ["upload", "ready"]
        else:
            assert first["blocked"][-1]["reason"] == "native_failure_receipt_hold"
            assert row["attempts"] == (1 if fault in ("lost_ack", "conflict") else 0)
            assert row["next_attempt"] == (NOW + 30 if fault == "lost_ack" else 0)
            if fault == "conflict":
                assert calls[0][1] == {"version": 2, "status": "conflict"}
            make_retries_due(store)
            count = len(calls)
            assert (await engine.run_once())["blocked"][-1][
                "reason"
            ] == "native_failure_receipt_hold"
            assert len(calls) == count
            assert [action for action, _ in provider.operations] == ["upload"]


@pytest.mark.parametrize("exception", ["quota", "ordinary_quota_code", "review", "cancel"])
async def test_opt_in_engine_classification_and_control_exits(
    tmp_path, native_policy, engine_writer, monkeypatch, exception
):
    import asyncio

    from ai_memory.notebook import NotebookLMError

    calls, _ = engine_writer
    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation())
        engine = SyncEngine(
            store, SegmentBuilder(store), Remote(), tmp_path / "md", native_failure_writer=True
        )

        async def fail(_job):
            if exception == "cancel":
                raise asyncio.CancelledError
            if exception == "review":
                raise DocsReconciliationRequired("other_revision")
            if exception == "quota":
                exc = SourceQuota()
                exc.code = "network_error"
                raise exc
            raise NotebookLMError("synthetic diagnostic", code="SourceQuota")

        monkeypatch.setattr(engine, "_process", fail)
        if exception == "cancel":
            with pytest.raises(asyncio.CancelledError):
                await engine.run_once()
        else:
            await engine.run_once()
        attempts = store.connection.execute("SELECT attempts FROM sync_jobs").fetchone()[0]
        if exception in ("review", "cancel"):
            assert attempts == 0
            assert not calls
        else:
            assert attempts == 1
            packet, reply = calls[0]
            assert packet["exception_class"] == (
                "source_quota" if exception == "quota" else "ordinary"
            )
            assert reply["action"] == ("retry_stop" if exception == "quota" else "retry_continue")


@pytest.mark.parametrize("ambiguous", [False, True])
async def test_ordinary_processing_failure_uses_native_cleanup_decision(
    tmp_path, native_policy, ambiguous
):
    from ai_memory.notebook import NotebookLMError

    class FailedRemote(Remote):
        async def upload_tracked(self, path, title, on_registered):
            source_id = await super().upload(path, title)
            on_registered(source_id)
            if ambiguous:
                raise TimeoutError("synthetic lost finalize")
            return source_id

        async def wait_ready(self, source_id):
            raise NotebookLMError("synthetic terminal failure", code="processing_failed")

    provider = FailedRemote()
    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md")
        result = await engine.run_once()
        if ambiguous:
            make_retries_due(store)
            result = await engine.run_once()
        decisions = [
            reply["action"]
            for request, reply in native_policy
            if request["phase"] == "processing_failure"
        ]
        assert decisions == ["hold_uncertain" if ambiguous else "cleanup"]
        row = store.connection.execute(
            "SELECT stage,new_source_id,failure_phase,error FROM sync_jobs"
        ).fetchone()
        if ambiguous:
            assert tuple(row) == ("processing", "source-1", "finalize_uncertain", "UploadUncertain")
            assert result["blocked"][0]["reason"] == "UploadUncertain"
            assert [action for action, _ in provider.operations] == ["upload"]
        else:
            assert tuple(row) == ("pending", None, None, "processing_failed")
            assert [action for action, _ in provider.operations] == ["upload", "delete"]


def test_native_drain_continuation_parity_and_refusal(native_policy, monkeypatch):
    from itertools import product

    for outcome, changed, conflict in product(
        ("complete", "blocked", "merge", "hold", "retry_stop"), (False, True), (False, True)
    ):
        facts = dict(changed=changed, outbound_conflict=conflict)
        assert policy.native_drain_continuation(
            outcome, **facts
        ) == policy.portable_drain_continuation(outcome, **facts)
    assert len(native_policy) == 20
    assert all(request["phase"] == "drain_continuation" for request, _ in native_policy)
    monkeypatch.setattr(
        policy,
        "_run_local_rust",
        lambda *_args, **_kwargs: b'{"version":1,"action":"rebuild_changed"}',
    )
    assert (
        policy.native_drain_continuation("retry_stop", changed=True, outbound_conflict=False)
        is None
    )


@pytest.mark.parametrize(
    "exit_kind", ["quota", "auth", "manual", "cancel", "lost_ack", "stale_witness"]
)
async def test_stale_snapshot_revisit_respects_batch_stop(
    tmp_path, native_policy, engine_writer, monkeypatch, exit_kind
):
    import asyncio

    from ai_memory import rust_sync_failure_receipt as bridge
    from ai_memory.notebook import NotebookLMError
    from ai_memory.rust_catalog import _BridgeError
    from ai_memory.sync import SnapshotError

    receipts, observe = engine_writer
    provider = Remote()
    ambiguous = exit_kind in ("lost_ack", "stale_witness")
    provider.lose_response = ambiguous
    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation(external_id="fixture-a"))
        store.ingest(conversation(external_id="fixture-b"))
        engine = SyncEngine(
            store,
            SegmentBuilder(store, target_words=1),
            provider,
            tmp_path / "md",
            native_failure_writer=ambiguous,
        )
        original_process = engine._process
        original_changed = engine._pending_snapshot_changed
        attempted = []
        stale = set()

        def changed(job_id):
            if job_id in stale:
                stale.remove(job_id)
                return True
            return original_changed(job_id)

        async def process(job):
            attempted.append(job["id"])
            if len(attempted) == 1:
                stale.add(job["id"])
                raise SnapshotError("synthetic changed snapshot")
            if len(attempted) == 2:
                if exit_kind == "quota":
                    raise SourceQuota()
                if exit_kind == "auth":
                    raise NotebookLMError("synthetic auth", code="auth_required")
                if exit_kind == "manual":
                    raise DocsReconciliationRequired("other_revision")
                if exit_kind == "cancel":
                    raise asyncio.CancelledError
            return await original_process(job)

        def child(argv, **kwargs):
            if exit_kind == "stale_witness":
                with store.connection as db:
                    db.execute(
                        "UPDATE sync_jobs SET attempts=attempts+1 WHERE id=?", (attempted[-1],)
                    )
            raw = observe(argv, **kwargs)
            if exit_kind == "lost_ack":
                raise _BridgeError("synthetic lost acknowledgement")
            return raw

        monkeypatch.setattr(engine, "_process", process)
        monkeypatch.setattr(engine, "_pending_snapshot_changed", changed)
        monkeypatch.setattr(bridge, "_run_local_rust", child)
        if exit_kind == "cancel":
            with pytest.raises(asyncio.CancelledError):
                await engine.run_once()
            assert len(attempted) == 2
            assert not provider.operations
            assert not any(req["phase"] == "drain_continuation" for req, _ in native_policy)
            assert (
                store.connection.execute("SELECT SUM(attempts) FROM sync_jobs").fetchone()[0] == 0
            )
            return

        result = await engine.run_once()
        decisions = [
            reply["action"] for req, reply in native_policy if req["phase"] == "drain_continuation"
        ]
        if exit_kind == "manual":
            assert decisions == ["rebuild_changed"]
            assert attempted == [attempted[0], attempted[1], attempted[0]]
            assert result["completed"] == 1
            assert (
                store.connection.execute(
                    "SELECT attempts FROM sync_jobs WHERE id=?", (attempted[1],)
                ).fetchone()[0]
                == 0
            )
            assert [op for op, _ in provider.operations] == ["upload", "ready"]
        else:
            assert len(attempted) == 2
            assert (
                store.connection.execute(
                    "SELECT attempts FROM sync_jobs WHERE id=?", (attempted[0],)
                ).fetchone()[0]
                == 0
            )
            assert decisions == ["finish" if ambiguous else "defer_changed"]
            if ambiguous:
                assert result["blocked"][-1]["reason"] == "native_failure_receipt_hold"
                assert len(receipts) == 1
                expected = "conflict" if exit_kind == "stale_witness" else "committed"
                assert receipts[0][1]["status"] == expected
                make_retries_due(store)
                assert (await engine.run_once())["blocked"][-1][
                    "reason"
                ] == "native_failure_receipt_hold"
                assert len(attempted) == 2
                assert len(receipts) == 1
                assert [op for op, _ in provider.operations] == ["upload"]
            else:
                assert result["deferred"] >= 1
                assert not provider.operations
                assert not receipts


def _predispatch_facts(**updates):
    return dict.fromkeys(policy._PREDISPATCH_FLAGS, False) | updates


@pytest.mark.parametrize(
    ("job", "facts", "expected"),
    [
        ({"stage": "pending"}, {"local_only": True}, "report_local_only"),
        (
            {"stage": "pending"},
            {"local_only": True, "lineage_held": True, "report_cutover": True},
            "report_local_only",
        ),
        ({"stage": "blocked"}, {"lineage_held": True, "report_cutover": True}, "report_cutover"),
        ({"stage": "blocked"}, {"lineage_held": True}, "defer"),
        ({"stage": "pending"}, {"snapshot_changed": True}, "run"),
        ({"stage": "pending"}, {"snapshot_changed": True, "registered": True}, "defer"),
        ({"stage": "uncertain"}, {"snapshot_changed": True}, "defer"),
        ({"stage": "uncertain"}, {"uncertain_doc": True}, "defer"),
        ({"stage": "uncertain"}, {"uncertain_doc": True, "recoverable_doc": True}, "run"),
        (
            {"stage": "uncertain"},
            {"uncertain_doc": True, "recoverable_doc": True, "automatic": True},
            "defer",
        ),
        ({"stage": "registered", "next_attempt": NOW}, {"lineage_held": True}, "run"),
        ({"stage": "registered"}, {"review_required": True}, "run"),
        (
            {"stage": "registered"},
            {"review_required": True, "automatic": True, "automatic_review": True},
            "defer",
        ),
    ],
)
def test_bundled_predispatch_complete_local_gate(native_policy, job, facts, expected):
    selected = {"next_attempt": NOW + 30, "segment_id": "private-selection"} | job
    assert policy.native_predispatch(selected, NOW, **_predispatch_facts(**facts)) == expected
    request, response = native_policy[-1]
    assert request["phase"] == "predispatch"
    assert "private-selection" not in repr(request)
    assert response == {"version": 1, "action": expected}


@pytest.mark.parametrize(
    "facts",
    [
        {"local_only": True},
        {"lineage_held": True},
        {"automatic": True, "automatic_review": True},
        {"registered": True, "snapshot_changed": True},
    ],
)
def test_predispatch_run_receipt_cannot_bypass_a_local_fence(monkeypatch, facts):
    monkeypatch.setattr(policy, "_receipt", lambda *_, **__: {"version": 1, "action": "run"})
    selected = {"stage": "pending", "next_attempt": NOW + 30}
    assert policy.native_predispatch(selected, NOW, **_predispatch_facts(**facts)) is None
