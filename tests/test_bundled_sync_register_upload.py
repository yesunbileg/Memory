import json
import os
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due
from test_upload_registration import SOURCE_ID, synthetic_sdk

from ai_memory import rust_sync_finish_cleanup as ownership
from ai_memory import rust_sync_register_upload as writer
from ai_memory.archive_lock import current_archive_lock_fd
from ai_memory.notebook import NotebookLMError
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


class Crash(BaseException):
    """Model process death at the registration boundary."""


@pytest.fixture
def real_writer(monkeypatch):
    binary = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not binary:
        pytest.skip("requires a built sync clock")
    monkeypatch.setattr(
        ownership, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: Path(binary))
    )
    return Path(binary), writer._run_local_rust


@pytest.mark.parametrize(
    "fault",
    [
        "none",
        "lost_ack",
        "before_commit",
        "after_commit_crash",
        "body_ack_lost",
        "reserved",
        "tampered_snapshot",
        "named",
    ],
)
async def test_native_registration_with_real_pinned_sdk_mock_transport(
    tmp_path,
    monkeypatch,
    real_writer,
    fault,
):
    binary, actual = real_writer
    events = []
    calls = []
    path = tmp_path / "archive"
    sdk_adapter, _ = synthetic_sdk(monkeypatch, events)
    store = None

    class TrackedGateway(Remote):
        async def upload_tracked(self, file, name, callback):
            monkeypatch.setattr("test_upload_registration.TITLE", name)
            assigned = await sdk_adapter.upload_tracked(file, name, callback)
            self.sources[assigned] = {"title": name, "text": file.read_text(), "ready": False}
            if fault == "body_ack_lost":
                raise TimeoutError("synthetic body ack lost")
            return assigned

        async def wait_ready(self, source_id):
            if source_id not in self.sources:
                raise NotebookLMError("synthetic absence", "remote_missing")
            await super().wait_ready(source_id)

    remote = TrackedGateway()

    def child(argv, **kwargs):
        assert argv[:2] == [str(binary), "--register-sync-upload"]
        fd = int(argv[2])
        assert kwargs["pass_fds"] == (fd,)
        assert kwargs["inherited_stdin"] == current_archive_lock_fd(path)
        request = json.loads(os.pread(fd, 48 * 1024, 0))
        calls.append(request)
        assert request["source"] == SOURCE_ID
        assert request["prior_sources"] == "[]"
        assert events == ["register"], "body streaming must not begin before the native commit"
        if fault == "named":
            assert request["submitted_name"] == "Чатын багц 001.md"
        else:
            assert request["submitted_name"] == request["title"]
        if fault == "before_commit":
            raise _BridgeError("synthetic death before writer transaction")
        if fault == "tampered_snapshot":
            with store.connection:
                store.connection.execute("UPDATE outbound_revisions SET snapshot=X'00'")
        response = actual(argv, **kwargs)
        if fault in {"reserved", "tampered_snapshot"}:
            assert json.loads(response)["status"] == "conflict"
            return response
        assert json.loads(response)["status"] == "committed"
        assert (
            store.connection.execute(
                "SELECT new_source_id FROM sync_jobs WHERE id=?", (request["job_id"],)
            ).fetchone()[0]
            == SOURCE_ID
        )
        if fault == "after_commit_crash":
            raise Crash
        if fault == "lost_ack":
            raise _BridgeError("synthetic dropped writer response after commit")
        return response

    monkeypatch.setattr(writer, "_run_local_rust", child)
    try:
        with Store(path) as store:
            store.ingest(conversation())
            if fault == "reserved":
                with store.connection:
                    store.connection.execute(
                        "INSERT INTO checkpoints VALUES(?, 'discovered')",
                        (f"docs-link-ownership:{SOURCE_ID}",),
                    )
            if fault == "named":
                store.set_setting("notebook_source_names", True)
            engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "sync")
            if fault == "after_commit_crash":
                with pytest.raises(Crash):
                    await engine.run_once()
            else:
                result = await engine.run_once()
                assert result["completed"] == int(fault in {"none", "lost_ack", "named"}), (
                    events,
                    calls,
                    result,
                )
            stage, registered = store.connection.execute(
                "SELECT stage,new_source_id FROM sync_jobs"
            ).fetchone()
            if fault in {"before_commit", "reserved", "tampered_snapshot"}:
                assert (stage, registered) == ("uncertain", None)
                assert not store.connection.execute("SELECT 1 FROM registered_sources").fetchone()
                assert events == ["register"]
            if fault == "after_commit_crash":
                assert (stage, registered) == ("uploading", SOURCE_ID)
                assert events == ["register"]
            if fault in {"none", "lost_ack", "body_ack_lost", "named"}:
                assert events.count("register") == events.count("start") == 1
                assert sum(isinstance(e, bytes) for e in events) == 1

        with Store(path, existing=True) as store:
            make_retries_due(store)
            await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "sync").run_once()
            if fault in {"none", "lost_ack", "body_ack_lost", "named"}:
                assert store.connection.execute(
                    "SELECT stage,new_source_id FROM sync_jobs"
                ).fetchone()[:] == ("done", SOURCE_ID)
        assert len(calls) == 1
        assert events.count("register") == 1
        assert sum(isinstance(e, bytes) for e in events) == int(
            fault in {"none", "lost_ack", "body_ack_lost", "named"}
        )
    finally:
        await sdk_adapter.close()


async def test_tracked_registration_native_matches_portable_durable_journal_bytes(
    tmp_path,
    monkeypatch,
    real_writer,
):
    _, actual = real_writer
    native = ownership.rust_live_sync_clock
    traces = []
    receipts = []
    frozen = 1_756_303_408.193_887

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(frozen, tz=tz)

    class Tracked(Remote):
        async def upload_tracked(self, file, title, callback):
            source = f"source-{len(self.operations) + 1}"
            callback(source)
            return await self.upload(file, title)

    def count(argv, **kwargs):
        result = actual(argv, **kwargs)
        receipts.append(json.loads(result)["status"])
        return result

    monkeypatch.setattr(writer, "_run_local_rust", count)
    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: frozen)
    for lane, clock in [
        ("portable", SimpleNamespace(_binary=lambda: tmp_path / "no-native-binary")),
        ("native", native),
    ]:
        monkeypatch.setattr(ownership, "rust_live_sync_clock", clock)
        root = tmp_path / lane
        root.mkdir(mode=0o700)
        with Store(root / "archive") as store:
            store.set_setting("receipt_key", "bb" * 32)
            store.set_setting("archive_instance_id", "cc" * 16)
            remote = Tracked()
            engine = SyncEngine(store, SegmentBuilder(store), remote, root / "output")
            store.ingest(conversation())
            status = await engine.run_once()
            assert status["completed"] == 1
            trace = "\n".join(store.connection.iterdump()).encode()
            traces.append((status, remote.operations, trace))
    assert traces[0] == traces[1]
    assert receipts == ["committed"]
