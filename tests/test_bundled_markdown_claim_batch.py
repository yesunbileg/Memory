"""Two ordinary SDK-approved jobs, with private one-process lease reuse."""

import json
import os
import sqlite3
import subprocess
import time
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due
from test_upload_registration import synthetic_sdk

from ai_memory import rust_sync_claim_markdown as bridge
from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory.archive_lock import current_archive_lock_fd
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

SOURCE_IDS = (
    "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
    "bbbbbbbb-bbbb-cccc-dddd-eeeeeeeeeeee",
)


class ProcessExit(BaseException):
    pass


@pytest.mark.parametrize(
    "fault", ["paired", "single", "lost_first_settle", "crash_second_claim", "second_binding_drift"]
)
async def test_ordinary_batch_reuses_one_scoped_process_only_after_positive_settle(
    tmp_path, monkeypatch, fault
):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    binary = Path(configured)
    path = tmp_path / "archive.sqlite"
    monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    monkeypatch.setattr(time, "time", lambda: 1_800_000_000.0)
    remote = Remote()
    events = []
    identities = iter(SOURCE_IDS)
    a, _ = synthetic_sdk(monkeypatch, events, register_identity=lambda: next(identities))
    real_tracked = a.upload_tracked
    real_spawn = subprocess.Popen
    real_receive = bridge._receive
    real_fill = bridge._fill_packet
    spawned = []
    claimed = []
    settled = []
    observed_fences = []
    wire = []

    if fault == "single":
        cls = bridge.MarkdownWriterPool
        monkeypatch.setattr("ai_memory.sync.MarkdownWriterPool", lambda: cls(pair=False))

    def child(argv, *args, **kwargs):
        proc = real_spawn(argv, *args, **kwargs)
        if argv[:2] == [str(binary), "--claim-markdown-upload"]:
            assert kwargs["stdin"] == current_archive_lock_fd(path)
            spawned.append((proc, argv))
        return proc

    def receive(proc, limit, timeout):
        response = real_receive(proc, limit, timeout)
        if response == b"B":
            args = next(argv for child_proc, argv in spawned if child_proc is proc)
            second_slot = bool(claimed and claimed[-1][0] == proc.pid)
            packet = json.loads(os.pread(int(args[5 if second_slot else 2]), 48 * 1024, 0))
            claimed.append((proc.pid, packet))
            if fault == "crash_second_claim" and len(claimed) == 2:
                raise ProcessExit
        if response == b"F":
            settled.append(proc.pid)
            if fault == "lost_first_settle" and len(settled) == 1:
                raise _BridgeError("injected lost settlement ACK for first slot")
        return response

    def fill(fd, raw):
        request = json.loads(raw)
        if (
            fault == "second_binding_drift"
            and request["job_id"] == 2
            and "notebook_sha256" in request
        ):
            with store.connection:
                store.connection.execute(
                    "UPDATE settings SET value=json_quote('other') WHERE key='notebook_id'"
                )
        return real_fill(fd, raw)

    async def list_sources():
        # Taking an actual SQLite writer lock between provider calls proves
        # that idle ownership reuse doesn't carry a database transaction.
        peer = sqlite3.connect(path, timeout=0)
        try:
            peer.execute("BEGIN IMMEDIATE")
            peer.rollback()
        finally:
            peer.close()
        present = await remote.list_sources()
        observed_fences.append(tuple(item["id"] for item in present))
        return present

    async def track(file, title, callback):
        monkeypatch.setattr("test_upload_registration.TITLE", title)
        result = await real_tracked(file, title, callback)
        body = file.read_bytes()
        wire.append((result, title, body))
        remote.sources[result] = {"title": title, "text": body.decode(), "ready": False}
        return result

    monkeypatch.setattr(bridge.subprocess, "Popen", child)
    monkeypatch.setattr(bridge, "_receive", receive)
    monkeypatch.setattr(bridge, "_fill_packet", fill)
    monkeypatch.setattr(a, "list_sources", list_sources)
    monkeypatch.setattr(a, "upload_tracked", track)
    monkeypatch.setattr(a, "wait_ready", remote.wait_ready)
    monkeypatch.setattr(a, "get_source_text", remote.get_source_text)
    try:
        with Store(path) as store:
            store.set_setting("notebook_id", a.notebook_id)
            store.set_setting("receipt_key", "bb" * 32)
            for i in range(2):
                store.ingest(conversation(external_id=f"source-{i}"))
            e = SyncEngine(store, SegmentBuilder(store, target_words=3), a, tmp_path / "md")
            if fault == "crash_second_claim":
                with pytest.raises(ProcessExit):
                    await e.run_once()
            else:
                result = await e.run_once()
                if fault == "second_binding_drift":
                    assert result["completed"] == result["deferred"] == 1
                    assert len(wire) == 1
                    assert tuple(
                        store.connection.execute(
                            "SELECT stage,new_source_id,prior_source_ids FROM sync_jobs WHERE id=2"
                        ).fetchone()
                    ) == ("pending", None, None)
                    with store.connection:
                        store.connection.execute(
                            "UPDATE settings SET value=json_quote(?) WHERE key='notebook_id'",
                            (a.notebook_id,),
                        )
                else:
                    assert result["completed"] == 2
        with Store(path, existing=True) as store:
            make_retries_due(store)
            await SyncEngine(store, SegmentBuilder(store), a, tmp_path / "md").run_once()
            rows = store.connection.execute(
                "SELECT id,stage,new_source_id,prior_source_ids FROM sync_jobs ORDER BY id"
            ).fetchall()
            assert [tuple(row) for row in rows] == [
                (1, "done", SOURCE_IDS[0], "[]"),
                (
                    2,
                    "uploading" if fault == "crash_second_claim" else "done",
                    None if fault == "crash_second_claim" else SOURCE_IDS[1],
                    json.dumps([SOURCE_IDS[0]]),
                ),
            ]
        pids = [pid for pid, _ in claimed]
        assert len(pids) == 2
        assert (
            len(set(pids))
            == len(spawned)
            == (1 if fault in {"paired", "crash_second_claim"} else 2)
        )
        assert [packet["job_id"] for _, packet in claimed] == [1, 2]
        assert len(observed_fences) >= 2 and (SOURCE_IDS[0],) in observed_fences
        count = 1 if fault == "crash_second_claim" else 2
        assert len(wire) == events.count("register") == events.count("start") == count
        assert [event for event in events if isinstance(event, bytes)] == [row[2] for row in wire]
        assert [proc.poll() is not None for proc, _ in spawned] == [True] * len(spawned)
    finally:
        await a.close()


async def test_paired_and_independent_children_match_whole_sqlite_and_provider_trace(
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
    receipts = []

    def into_adapter(lane):
        remote = Remote()
        events = []
        inventory = []
        ids = iter(f"{i:08d}-bbbb-cccc-dddd-eeeeeeeeeeee" for i in range(4))
        adapter, _ = synthetic_sdk(lane, events, register_identity=lambda: next(ids))
        upload = adapter.upload_tracked

        async def track(file, title, callback):
            lane.setattr("test_upload_registration.TITLE", title)
            ident = await upload(file, title, callback)
            remote.sources[ident] = {"title": title, "text": file.read_text(), "ready": False}
            return ident

        async def observe():
            result = await remote.list_sources()
            inventory.append(result)
            return result

        lane.setattr(adapter, "upload_tracked", track)
        lane.setattr(adapter, "list_sources", observe)
        lane.setattr(adapter, "wait_ready", remote.wait_ready)
        return adapter, remote, events, inventory

    for paired in (False, True):
        folder = tmp_path / ("paired" if paired else "single")
        folder.mkdir(mode=0o700)
        with monkeypatch.context() as lane:
            if not paired:
                lane.setattr(
                    "ai_memory.sync.MarkdownWriterPool",
                    lambda: bridge.MarkdownWriterPool(pair=False),
                )
            adapter, remote, events, inventory = into_adapter(lane)
            try:
                with Store(folder / "archive.sqlite") as store:
                    store.set_setting("notebook_id", adapter.notebook_id)
                    store.set_setting("receipt_key", "bb" * 32)
                    for i in range(4):
                        store.ingest(conversation(external_id=f"source-{i}"))
                    result = await SyncEngine(
                        store, SegmentBuilder(store, target_words=3), adapter, folder / "md"
                    ).run_once()
                    assert result["completed"] == 4
                    tables = (
                        "segments",
                        "segment_messages",
                        "sync_jobs",
                        "registered_sources",
                        "source_map",
                        "source_receipts",
                        "outbound_revisions",
                        "checkpoints",
                    )
                    rows = [
                        list(
                            map(
                                tuple, store.connection.execute(f"SELECT * FROM {table} ORDER BY 1")
                            )
                        )
                        for table in tables
                    ]
                    receipts.append(
                        (events, inventory, remote.operations, remote.sources, rows, result)
                    )
            finally:
                await adapter.close()

    assert receipts[0] == receipts[1]
