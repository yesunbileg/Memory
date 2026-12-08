"""Real native v2 executable bridge against a private synthetic WAL archive."""

import json
import os
from pathlib import Path

import pytest

from ai_memory import rust_sync_failure_receipt as bridge
from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory.archive_lock import archive_lock
from ai_memory.rust_catalog import _BridgeError
from ai_memory.store import Store


@pytest.fixture
def binary(monkeypatch):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    path = Path(configured)
    assert path.is_file()
    monkeypatch.setattr(owner.rust_live_sync_clock, "_binary", lambda: path)
    return bridge._run_local_rust


def job(store):
    return store.connection.execute("SELECT * FROM sync_jobs WHERE id=1").fetchone()


def seed(store):
    with store.connection as db:
        db.execute(
            "INSERT INTO segments(id,state,revision,created_at,content_hash) "
            "VALUES('S','sealed',2,'synthetic','hash')"
        )
        db.execute(
            "INSERT INTO sync_jobs(id,segment_id,revision,title,stage,attempts,"
            "new_source_id,old_source_ids,prior_source_ids,failure_phase) "
            "VALUES(1,'S',2,'fixture','processing',2,'fake-source','[]','[]','finalize_uncertain')"
        )


def record(store, original, **overrides):
    options = dict(
        kind="SourceQuota",
        exception_class="ordinary",
        expected_action="retry_continue",
        failed_at=10.25,
        enabled=True,
    )
    return bridge.record_sync_failure(store, original, **(options | overrides))


class FakeProvider:
    def __init__(self):
        self.calls = 0

    def send(self):
        self.calls += 1
        raise TimeoutError("synthetic failure")


@pytest.mark.parametrize(
    "fault",
    [
        "none",
        "lost_ack",
        "before_commit",
        "conflict",
        "bad_receipt",
        "false_receipt",
    ],
)
def test_real_failure_receipt_and_no_replay(tmp_path, monkeypatch, binary, fault):
    with Store(tmp_path / "archive.sqlite") as store:
        seed(store)
        original = job(store)
        provider = FakeProvider()
        with pytest.raises(TimeoutError):
            provider.send()
        calls = []

        def child(argv, **kwargs):
            calls.append(json.loads(os.pread(int(argv[2]), 48 * 1024, 0)))
            if fault == "before_commit":
                raise _BridgeError("synthetic interruption")
            if fault == "conflict":
                with store.connection as db:
                    db.execute("UPDATE sync_jobs SET stage='ready' WHERE id=1")
            if fault == "false_receipt":
                return json.dumps(
                    dict(
                        version=2,
                        status="committed",
                        action="retry_continue",
                        attempts=3,
                        next_bits=bridge._bits(130.25),
                    )
                ).encode()
            response = binary(argv, **kwargs)
            if fault == "conflict":
                assert json.loads(response) == {"version": 2, "status": "conflict"}
            if fault == "lost_ack":
                raise _BridgeError("synthetic lost acknowledgement")
            if fault == "bad_receipt":
                result = json.loads(response)
                result["next_bits"] ^= 1
                return json.dumps(result).encode()
            return response

        monkeypatch.setattr(bridge, "_run_local_rust", child)
        assert record(store, original, enabled=False) is None
        assert record(store, original) is None
        assert not calls
        with archive_lock(store.path):
            result = record(store, original)
            committed = fault in ("none", "lost_ack", "bad_receipt")
            assert result == (("retry_continue", 3, 130.25) if fault == "none" else False)
            assert len(calls) == 1
            assert calls[0]["version"] == 2
            assert calls[0]["witness"]["version"] == 1
            assert calls[0]["original_attempts"] == 2
            actual = job(store)
            assert actual["attempts"] == (3 if committed else 2)
            assert actual["next_attempt"] == (130.25 if committed else 0)
            assert actual["new_source_id"] == "fake-source"
            assert actual["failure_phase"] == "finalize_uncertain"
            if committed:
                assert record(store, original) is False
                assert len(calls) == 1
            assert provider.calls == 1


def test_actual_quota_type_and_preflight_refusal(tmp_path, monkeypatch, binary):
    with Store(tmp_path / "archive.sqlite") as store:
        seed(store)
        original = job(store)
        calls = []

        def child(argv, **kwargs):
            calls.append(argv)
            return binary(argv, **kwargs)

        monkeypatch.setattr(bridge, "_run_local_rust", child)
        with archive_lock(store.path):
            assert record(store, original, exception_class="cancelled") is None
            assert record(store, original, kind="docs_web_auth_required") is None
            assert record(store, original, expected_action="retry_stop") is False
            assert not calls
            with store.connection as db:
                db.execute(
                    "UPDATE sync_jobs SET stage='pending',new_source_id=NULL,failure_phase=NULL WHERE id=1"
                )
            assert record(
                store,
                original,
                kind="operation_failed",
                exception_class="source_quota",
                expected_action="retry_stop",
            ) == ("retry_stop", 3, 130.25)
            assert len(calls) == 1
            assert job(store)["stage"] == "pending"
            assert job(store)["new_source_id"] is None
