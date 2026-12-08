"""Offline installed qualification for the ordinary publication, not full Rust."""
import os
import sqlite3

import pytest
from test_store import conversation
from test_upload_registration import SOURCE_ID, synthetic_sdk

from ai_memory import rust_sync_claim_markdown as claim
from ai_memory import sync
from ai_memory.privacy import MASKING_POLICY, snapshot_sha256
from ai_memory.rust_sync_cycle import CycleAction
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store


@pytest.mark.asyncio
async def test_installed_positive_sync_commits_exact_registration_before_sdk_body(tmp_path, monkeypatch):
    if os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1":
        pytest.skip("requires the paired native installation")
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    sdk_events, cycle_actions, process_frames, effects = [], [], [], []
    remote = {}
    actual_open, actual_receive = sync.open_native_cycle, claim._receive

    class TraceCycle:
        def __init__(self, native):
            self.native = native

        def step(self, *args, **kwargs):
            action = self.native.step(*args, **kwargs)
            cycle_actions.append(action)
            return action

    def open_cycle():
        native = actual_open()
        assert native is not None, "ordinary packaged cycle unavailable"
        return TraceCycle(native)

    def receive(*args, **kwargs):
        value = actual_receive(*args, **kwargs)
        process_frames.append(value)
        return value

    async def prove_before_start():
        with sqlite3.connect(path) as observer:
            row = observer.execute("""
              SELECT j.id,j.stage,j.new_source_id,j.title,j.segment_id,j.revision,
                     o.masking_policy,o.sha256,o.snapshot
              FROM sync_jobs j JOIN registered_sources r ON r.source_id=j.new_source_id
              JOIN outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
            """).fetchone()
        assert row is not None and row[1:3] == ("uploading", SOURCE_ID)
        assert row[6] == MASKING_POLICY and row[7] == snapshot_sha256(row[8])
        remote["row"] = row
        effects.append("durable-before-start")

    async def body_consumed(_request, raw):
        assert raw == remote["row"][8]
        remote["body"] = raw
        effects.append("body-consumed")

    adapter, _sdk = synthetic_sdk(
        monkeypatch, sdk_events, pause_start=prove_before_start, after_finalize=body_consumed
    )
    actual_upload_tracked = adapter.upload_tracked

    async def upload_tracked(file, title, registration):
        monkeypatch.setattr("test_upload_registration.TITLE", title)
        returned = await actual_upload_tracked(file, title, registration)
        assert returned == SOURCE_ID
        effects.append("matching-final-id")
        return returned

    async def list_sources():
        if "body" not in remote:
            return []
        return [{"id": SOURCE_ID, "title": remote["row"][3], "ready": True}]

    async def wait_ready(source):
        assert source == SOURCE_ID and effects[-1] == "matching-final-id"
        effects.append("ready")

    async def get_source_text(source):
        assert source == SOURCE_ID
        return remote["body"].decode()

    # Keep the exact NotebookLMAdapter type through every sync gate. Mock
    # non-upload boundary observations only; registration/start/body/final ID
    # travel through the real pinned SDK and its MockTransport.
    monkeypatch.setattr(adapter, "upload_tracked", upload_tracked)
    monkeypatch.setattr(adapter, "list_sources", list_sources)
    monkeypatch.setattr(adapter, "wait_ready", wait_ready)
    monkeypatch.setattr(adapter, "get_source_text", get_source_text)
    monkeypatch.setattr(sync, "open_native_cycle", open_cycle)
    monkeypatch.setattr(claim, "_receive", receive)
    try:
        with Store(path) as store:
            store.set_setting("notebook_id", adapter.notebook_id)
            store.set_setting("archive_instance_id", "ab" * 16)
            store.ingest(conversation(external_id="installed-positive-publication"))
            engine = sync.SyncEngine(store, SegmentBuilder(store), adapter, store.workspace / "sync")
            result = await engine.run_once()
            assert result["completed"] == 1, result
            assert effects == ["durable-before-start", "body-consumed", "matching-final-id", "ready"]
            assert cycle_actions == [
                CycleAction.PREPARE_BUILD, CycleAction.RECONCILE_ENQUEUE,
                CycleAction.DRAIN_INITIAL, CycleAction.FINISH,
            ]
            assert process_frames[0] == b"B"
            assert b'"status":"committed"' in b"".join(frame for frame in process_frames if frame)
            assert process_frames[-1] == b"F"
            _, _, _, _, segment, revision, policy, sha, raw = remote["row"]
            assert sdk_events == ["register", "start", raw]
            assert tuple(store.connection.execute(
                "SELECT segment_id, source_id, revision FROM source_map"
            ).fetchone()) == (segment, SOURCE_ID, revision)
            assert tuple(store.connection.execute(
                "SELECT segment_id,revision,masking_policy,sha256 FROM source_receipts"
            ).fetchone()) == (segment, revision, policy, sha)
            assert tuple(store.connection.execute(
                "SELECT stage,new_source_id FROM sync_jobs"
            ).fetchone()) == ("done", SOURCE_ID)
            assert engine._transfer_progress["upload_bytes_acknowledged"] == len(raw)

        with Store(path, existing=True) as store:
            engine = sync.SyncEngine(store, SegmentBuilder(store), adapter, store.workspace / "sync")
            assert (await engine.run_once())["completed"] == 0
        assert sdk_events == ["register", "start", raw]
    finally:
        await adapter.close()
