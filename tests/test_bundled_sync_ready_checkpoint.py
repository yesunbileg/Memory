"""Positive pinned SDK readiness first becomes an independent durable Rust checkpoint."""

import json
import os
import time
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import make_retries_due
from test_upload_registration import SOURCE_ID, synthetic_sdk

from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory import rust_sync_link_ready as writer
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.parametrize(
    "fault",
    [
        "normal",
        "before_checkpoint",
        "after_checkpoint",
        "omitted_after_checkpoint",
        "lost_ack",
        "stale",
    ],
)
async def test_actual_sdk_ready_checkpoint_and_link_dont_repeat_provider_upload(
    tmp_path, monkeypatch, fault
):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    binary = Path(configured)
    monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    actual = writer._run_local_rust
    scope = tmp_path / "archive.sqlite"
    http = []
    sources = []
    polls = []
    packets = []
    hide = False

    async def indexed(_request, _bytes):
        from test_upload_registration import TITLE

        sources.append([[SOURCE_ID], TITLE, [None, None, None, None, 0], [None, 2]])

    def observe():
        visible = [] if hide else sources
        polls.append(tuple(row[0][0] for row in visible))
        return visible

    sdk, _ = synthetic_sdk(monkeypatch, http, after_finalize=indexed, notebook_sources=observe)
    previous = sdk.upload_tracked

    async def track(path, title, callback):
        monkeypatch.setattr("test_upload_registration.TITLE", title)
        return await previous(path, title, callback)

    monkeypatch.setattr(sdk, "upload_tracked", track)

    def child(argv, **kwargs):
        assert argv[:2] == [str(binary), "--link-sync-ready"]
        fd = int(argv[2])
        packet = json.loads(os.pread(fd, 48 * 1024, 0))
        packets.append(packet)
        assert packet["source"] == SOURCE_ID
        assert (SOURCE_ID,) in polls  # independently observed by the actual SDK
        if len(packets) == 1:
            assert packet["status"] == "processing"
            assert packet["failure_phase"] == "readiness"
            assert (
                store.connection.execute(
                    "SELECT stage FROM sync_jobs WHERE new_source_id=?", (SOURCE_ID,)
                ).fetchone()[0]
                == "processing"
            )
            if fault == "before_checkpoint":
                raise _BridgeError("simulated interruption before native checkpoint")
            if fault in {"after_checkpoint", "omitted_after_checkpoint"}:
                # A real SQLite CHECK rejects linkage AFTER the first Rust
                # commit. Neither the receipt nor the source map may remain.
                with store.connection:
                    store.connection.execute(
                        """ALTER TABLE source_map ADD COLUMN witness TEXT
                           CHECK(source_id!='aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee')"""
                    )
            if fault == "stale":
                with store.connection:
                    store.connection.execute("UPDATE segments SET revision=revision+1")
        result = actual(argv, **kwargs)
        if len(packets) == 1 and fault == "lost_ack":
            assert json.loads(result)["status"] == "committed"
            raise _BridgeError("simulated lost linkage acknowledgment")
        return result

    monkeypatch.setattr(writer, "_run_local_rust", child)
    try:
        with Store(scope) as store:
            store.set_setting("notebook_id", sdk.notebook_id)
            store.ingest(conversation())
            engine = SyncEngine(store, SegmentBuilder(store), sdk, tmp_path / "md")
            first = await engine.run_once()
            if fault in {
                "before_checkpoint",
                "after_checkpoint",
                "omitted_after_checkpoint",
                "stale",
            }:
                assert first["deferred"] == 1
                pending = store.connection.execute(
                    "SELECT stage,new_source_id,failure_phase FROM sync_jobs"
                ).fetchone()
                assert tuple(pending) == (
                    ("ready", SOURCE_ID, None)
                    if fault in {"after_checkpoint", "omitted_after_checkpoint"}
                    else ("processing", SOURCE_ID, "readiness")
                )
                assert not store.connection.execute("SELECT * FROM source_map").fetchall()
                assert not store.connection.execute("SELECT * FROM source_receipts").fetchall()
                if fault in {"after_checkpoint", "omitted_after_checkpoint"}:
                    with store.connection:
                        store.connection.execute("ALTER TABLE source_map DROP COLUMN witness")
                if fault == "stale":
                    with store.connection:
                        store.connection.execute("UPDATE segments SET revision=revision-1")
            else:
                assert first["completed"] == 1
        with Store(scope, existing=True) as store:
            make_retries_due(store)
            engine = SyncEngine(store, SegmentBuilder(store), sdk, tmp_path / "md")
            if fault == "omitted_after_checkpoint":
                hide = True
                held = await engine.run_once()
                assert held["blocked"][0]["reason"] == "remote_missing"
                assert tuple(
                    store.connection.execute("SELECT stage,new_source_id FROM sync_jobs").fetchone()
                ) == ("ready", SOURCE_ID)
                assert http.count("register") == 1
                hide = False
                make_retries_due(store)
            assert not (await engine.run_once())["blocked"]
            assert tuple(
                store.connection.execute("SELECT stage,new_source_id FROM sync_jobs").fetchone()
            ) == ("done", SOURCE_ID)
        if fault in {"after_checkpoint", "omitted_after_checkpoint"}:
            assert [packet["status"] for packet in packets] == ["processing", "ready"]
        assert http.count("register") == http.count("start") == 1
        assert sum(isinstance(command, bytes) for command in http) == 1
    finally:
        await sdk.close()


async def test_native_and_legacy_ready_checkpoint_match_full_journal_and_sdk_wire(
    tmp_path, monkeypatch
):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    binary = Path(configured)
    monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    monkeypatch.setattr(time, "time", lambda: 1_800_000_000.0)

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(1_800_000_000.0, tz=tz)

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)
    installed = writer.link_ready_source

    async def evaluate(native):
        path = tmp_path / ("native" if native else "previous")
        path.mkdir(mode=0o700)
        events = []
        polls = []
        readings = []

        async def indexed(_request, _body):
            from test_upload_registration import TITLE

            readings.append([[SOURCE_ID], TITLE, [None, None, None, None, 0], [None, 2]])

        def observe():
            polls.append(tuple(row[0][0] for row in readings))
            return readings

        with monkeypatch.context() as lane:
            adapter, _ = synthetic_sdk(
                lane, events, after_finalize=indexed, notebook_sources=observe
            )
            original = adapter.upload_tracked

            async def track(file, title, callback):
                lane.setattr("test_upload_registration.TITLE", title)
                return await original(file, title, callback)

            lane.setattr(adapter, "upload_tracked", track)
            if not native:

                def legacy(store, job, *, checkpoint=False):
                    if checkpoint:
                        with store.connection:
                            store.connection.execute(
                                """UPDATE sync_jobs SET stage='ready',error=NULL,
                                   failure_phase=NULL WHERE id=?""",
                                (job["id"],),
                            )
                    return installed(store, job)

                lane.setattr("ai_memory.sync.link_ready_source", legacy)
            try:
                with Store(path / "archive.sqlite") as store:
                    store.set_setting("notebook_id", adapter.notebook_id)
                    store.set_setting("receipt_key", "ab" * 32)
                    store.ingest(conversation())
                    result = await SyncEngine(
                        store, SegmentBuilder(store), adapter, path / "md"
                    ).run_once()
                    assert result["completed"] == 1
                    return result, tuple(store.connection.iterdump()), events, polls
            finally:
                await adapter.close()

    assert await evaluate(False) == await evaluate(True)
