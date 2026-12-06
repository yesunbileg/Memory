"""Real pinned SDK/fake HTTP through one Rust upload claim+registration child."""

import os
import signal
import subprocess
import time
from contextlib import nullcontext
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due
from test_upload_registration import SOURCE_ID, synthetic_sdk

from ai_memory import rust_sync_claim_markdown as claim
from ai_memory import rust_sync_finish_cleanup as writer
from ai_memory import rust_sync_register_upload as register
from ai_memory.archive_lock import current_archive_lock_fd
from ai_memory.notebook import NotebookLMError
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


class SimulatedProcessDeath(BaseException):
    pass


@pytest.mark.parametrize(
    "fault",
    [
        "normal",
        "before_claim",
        "lost_claim_ack",
        "claim_crash",
        "lost_callback_ack",
        "before_callback",
        "binding_drift",
        "hold_drift",
        "generation_drift",
        "body_ack",
        "timeout_commit_ack_loss",
        "before_body_commit",
        "after_body_commit",
        "body_commit_ack_loss",
        "body_generation_drift",
        "omitted_after_body",
    ],
)
async def test_bundled_pending_claim_and_sdk_registration_never_duplicate(
    tmp_path, monkeypatch, fault
):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    binary = Path(configured)
    archive = tmp_path / "archive.sqlite"
    monkeypatch.setattr(writer, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    events = []
    adapter, _ = synthetic_sdk(monkeypatch, events)
    native = adapter.upload_tracked
    remote = Remote()
    actual_spawn = subprocess.Popen
    actual_read = claim._receive
    children = []
    worker = None
    temporarily_absent = False

    async def tracked(file, title, callback):
        nonlocal temporarily_absent
        monkeypatch.setattr("test_upload_registration.TITLE", title)

        def selected_callback(ident):
            if fault == "before_callback":
                os.kill(worker.pid, signal.SIGKILL)
                worker.wait()
            if fault == "generation_drift":
                with store.connection:
                    store.connection.execute("UPDATE segments SET revision=revision+1")
            callback(ident)

        result = await native(file, title, selected_callback)
        remote.sources[result] = {"title": title, "text": file.read_text(), "ready": False}
        if fault == "body_ack":
            raise TimeoutError("synthetic body acknowledgement lost")
        if fault == "timeout_commit_ack_loss":
            raise NotebookLMError("synthetic typed SDK timeout", "timeout")
        if fault in {"before_body_commit", "omitted_after_body"}:
            os.kill(worker.pid, signal.SIGKILL)
            worker.wait()
        if fault == "body_generation_drift":
            with store.connection:
                store.connection.execute("UPDATE segments SET revision=revision+1")
        if fault == "omitted_after_body":
            temporarily_absent = True
        return result

    def spawn(argv, *args, **kwargs):
        nonlocal worker
        is_claim = argv[:2] == [str(binary), "--claim-markdown-upload"]
        if is_claim:
            assert kwargs["stdin"] == current_archive_lock_fd(archive)
            assert not events, "No provider mutation before the durable local claim."
            children.append(argv)
            if fault == "before_claim" and len(children) == 1:
                argv = ["/bin/false"]
            if fault == "binding_drift" and len(children) == 1:
                with store.connection:
                    store.connection.execute(
                        "UPDATE settings SET value=json_quote('other') WHERE key='notebook_id'"
                    )
            if fault == "hold_drift" and len(children) == 1:
                with store.connection:
                    store.connection.execute(
                        """INSERT INTO sync_jobs(segment_id,revision,title,stage)
                           VALUES('SEG-001',99,'retained.md','uploading')"""
                    )
        process = actual_spawn(argv, *args, **kwargs)
        if is_claim:
            worker = process
        return process

    def receive(proc, limit, deadline):
        result = actual_read(proc, limit, deadline)
        if result in (b"F", b"T"):
            state = store.connection.execute(
                "SELECT stage,new_source_id,error,failure_phase FROM sync_jobs"
            ).fetchone()
            assert tuple(state) == (
                ("registered", SOURCE_ID, None, None)
                if result == b"F"
                else ("processing", SOURCE_ID, "timeout", "finalize_uncertain")
            )
        if result == b"T" and fault == "timeout_commit_ack_loss":
            raise _BridgeError("synthetic lost timeout settlement acknowledgment")
        if (
            result in (b"A", b"B")
            and fault == "claim_crash"
            or result == b"F"
            and fault == "after_body_commit"
        ):
            raise SimulatedProcessDeath
        if (
            (result in (b"A", b"B") and fault == "lost_claim_ack")
            or (b"committed" in result and fault == "lost_callback_ack")
            or (result == b"F" and fault == "body_commit_ack_loss")
        ):
            raise _BridgeError("synthetic acknowledgement loss")
        if result in (b"A", b"B"):
            assert not events
        if b"committed" in result:
            assert events == ["register"], "SDK body must wait for the persisted source ID."
        return result

    async def inventory():
        return [] if temporarily_absent else await remote.list_sources()

    async def readiness(ident):
        if temporarily_absent:
            raise NotebookLMError("Synthetic inventory omission", "remote_missing")
        return await remote.wait_ready(ident)

    def no_separate_registration(*_args, **_kwargs):
        pytest.fail("native claim and callback should use one process")

    monkeypatch.setattr(claim.subprocess, "Popen", spawn)
    monkeypatch.setattr(claim, "_receive", receive)
    monkeypatch.setattr(register, "_run_local_rust", no_separate_registration)
    monkeypatch.setattr(adapter, "upload_tracked", tracked)
    monkeypatch.setattr(adapter, "list_sources", inventory)
    monkeypatch.setattr(adapter, "wait_ready", readiness)
    monkeypatch.setattr(adapter, "get_source_text", remote.get_source_text)
    monkeypatch.setattr(adapter, "delete", remote.delete)
    try:
        with Store(archive) as store:
            store.set_setting("notebook_id", adapter.notebook_id)
            store.ingest(conversation())
            engine = SyncEngine(store, SegmentBuilder(store), adapter, tmp_path / "md")
            if fault in {"claim_crash", "after_body_commit"}:
                with pytest.raises(SimulatedProcessDeath):
                    await engine.run_once()
            else:
                result = await engine.run_once()
                if fault in {
                    "before_claim",
                    "binding_drift",
                    "hold_drift",
                    "before_body_commit",
                    "body_generation_drift",
                    "omitted_after_body",
                }:
                    assert result["deferred"] == 1
            existing = store.connection.execute(
                "SELECT stage,new_source_id FROM sync_jobs"
            ).fetchone()
            if fault == "claim_crash":
                assert tuple(existing) == ("uploading", None)
                assert not events
            if fault in {"before_body_commit", "body_generation_drift", "omitted_after_body"}:
                assert tuple(existing) == ("uploading", SOURCE_ID)
            if fault == "after_body_commit":
                assert tuple(existing) == ("registered", SOURCE_ID)
            if fault in {"before_claim", "binding_drift", "hold_drift"}:
                assert tuple(existing) == ("pending", None)
                assert not events
            with store.connection:
                if fault in {"generation_drift", "body_generation_drift"}:
                    store.connection.execute("UPDATE segments SET revision=revision-1")
                if fault == "hold_drift":
                    assert (
                        store.connection.execute(
                            "SELECT stage FROM sync_jobs WHERE revision=99"
                        ).fetchone()[0]
                        == "uploading"
                    )
                    # Test only: remove the synthetic racing row before retry.
                    store.connection.execute("DELETE FROM sync_jobs WHERE revision=99")
                if fault == "binding_drift":
                    store.connection.execute(
                        "UPDATE settings SET value=json_quote(?) WHERE key='notebook_id'",
                        (adapter.notebook_id,),
                    )

        with Store(archive, existing=True) as store:
            make_retries_due(store)
            engine = SyncEngine(store, SegmentBuilder(store), adapter, tmp_path / "md")
            if fault == "omitted_after_body":
                await engine.run_once()
                persisted = store.connection.execute(
                    "SELECT stage,new_source_id,failure_phase FROM sync_jobs"
                ).fetchone()
                assert tuple(persisted) == ("processing", SOURCE_ID, "finalize_uncertain")
                assert len(children) == events.count("register") == 1
                temporarily_absent = False
                make_retries_due(store)
            await engine.run_once()
            expected = {
                "claim_crash": ("uploading", None),
                "before_callback": ("uncertain", None),
                "generation_drift": ("uncertain", None),
            }.get(fault, ("done", SOURCE_ID))
            actual = store.connection.execute(
                "SELECT stage,new_source_id FROM sync_jobs"
            ).fetchone()
            assert tuple(actual) == expected
        assert len(children) == (
            2 if fault in {"before_claim", "binding_drift", "hold_drift"} else 1
        )
        assert events.count("register") == int(fault != "claim_crash")
        assert sum(isinstance(event, bytes) for event in events) == int(
            fault not in {"claim_crash", "before_callback", "generation_drift"}
        )
    finally:
        await adapter.close()


@pytest.mark.parametrize("body_failure", [None, "timeout", "network_error"])
async def test_same_process_claim_matches_existing_sdk_journal_and_wire(
    tmp_path, monkeypatch, body_failure
):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    binary = Path(configured)
    monkeypatch.setattr(writer, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    monkeypatch.setattr(time, "time", lambda: 1_800_000_000.0)
    receipts = []
    for native in (True, False):
        root = tmp_path / ("native" if native else "existing")
        root.mkdir(mode=0o700)
        events = []
        with monkeypatch.context() as lane:
            if not native:
                # Existing local path: Python claim + one standalone Rust registration.
                lane.setattr("ai_memory.sync.claim_markdown", lambda *_: nullcontext(None))
            adapter, _ = synthetic_sdk(lane, events)
            tracked = adapter.upload_tracked
            remote = Remote()

            async def upload(file, title, callback, tracked=tracked, remote=remote):
                lane.setattr("test_upload_registration.TITLE", title)
                ident = await tracked(file, title, callback)
                remote.sources[ident] = {"title": title, "text": file.read_text(), "ready": False}
                if body_failure:
                    raise NotebookLMError("synthetic typed SDK failure", body_failure)
                return ident

            lane.setattr(adapter, "upload_tracked", upload)
            lane.setattr(adapter, "list_sources", remote.list_sources)
            lane.setattr(adapter, "wait_ready", remote.wait_ready)
            try:
                with Store(root / "archive.sqlite") as store:
                    store.set_setting("receipt_key", "67" * 32)
                    store.set_setting("notebook_id", adapter.notebook_id)
                    store.ingest(conversation())
                    engine = SyncEngine(store, SegmentBuilder(store), adapter, root / "md")
                    result = await engine.run_once()
                    assert result["completed"] == int(not body_failure)
                    tables = (
                        "sync_jobs",
                        "registered_sources",
                        "source_map",
                        "source_receipts",
                        "outbound_revisions",
                    )

                    def journal(tables=tables):
                        return [
                            list(map(tuple, store.connection.execute(f"SELECT * FROM {table}")))
                            for table in tables
                        ]

                    first = journal()
                    if body_failure:
                        state = store.connection.execute(
                            "SELECT stage,error,failure_phase,new_source_id FROM sync_jobs"
                        ).fetchone()
                        assert tuple(state) == (
                            "processing",
                            body_failure,
                            "finalize_uncertain",
                            SOURCE_ID,
                        )
                        make_retries_due(store)
                        restarted = SyncEngine(store, SegmentBuilder(store), adapter, root / "md")
                        assert (await restarted.run_once())["completed"] == 1
                    assert events.count("register") == 1
                    receipts.append((events, remote.sources, result, first, journal()))
            finally:
                await adapter.close()
    assert receipts[0] == receipts[1]


async def test_native_fence_retains_actual_pinned_sdk_lost_http_response(tmp_path, monkeypatch):
    import httpx

    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    binary = Path(configured)
    monkeypatch.setattr(writer, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    events = []
    remote = Remote()

    async def lose_finalize(request, body):
        from test_upload_registration import TITLE

        assert SOURCE_ID not in remote.sources, "SDK must not repeat body on an unknown response"
        remote.sources[SOURCE_ID] = {"title": TITLE, "text": body.decode(), "ready": False}
        raise httpx.ReadTimeout("synthetic lost HTTP finalize response", request=request)

    a, _ = synthetic_sdk(monkeypatch, events, after_finalize=lose_finalize)
    tracked = a.upload_tracked
    errors = []
    votes = []
    actual_read = claim._receive

    def receive(*args):
        vote = actual_read(*args)
        votes.append(vote)
        return vote

    async def observe(path, title, callback):
        monkeypatch.setattr("test_upload_registration.TITLE", title)
        try:
            return await tracked(path, title, callback)
        except NotebookLMError as exc:
            errors.append(exc.code)
            raise

    monkeypatch.setattr(claim, "_receive", receive)
    monkeypatch.setattr(a, "upload_tracked", observe)
    monkeypatch.setattr(a, "list_sources", remote.list_sources)
    monkeypatch.setattr(a, "wait_ready", remote.wait_ready)
    monkeypatch.setattr(a, "get_source_text", remote.get_source_text)
    try:
        with Store(tmp_path / "archive.sqlite") as store:
            store.set_setting("notebook_id", a.notebook_id)
            store.ingest(conversation())
            engine = SyncEngine(store, SegmentBuilder(store), a, tmp_path / "md")
            await engine.run_once()
            assert errors == ["network_error"]
            assert votes[-1] == b"N"
            actual = store.connection.execute(
                "SELECT stage,new_source_id,error,failure_phase FROM sync_jobs"
            ).fetchone()
            assert tuple(actual) == ("processing", SOURCE_ID, "network_error", "finalize_uncertain")
            make_retries_due(store)
            assert (await engine.run_once())["completed"] == 1
        assert events.count("register") == events.count("start") == 1
        assert sum(isinstance(e, bytes) for e in events) == 1
    finally:
        await a.close()
