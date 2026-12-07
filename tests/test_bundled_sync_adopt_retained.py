"""Actual pinned SDK reads prove retained identity; Rust never replays the upload."""

import asyncio
import json
import os
import sqlite3
import subprocess
import time
from contextlib import nullcontext
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from urllib.parse import parse_qs

import httpx
import pytest
from notebooklm import NotebookLMClient
from notebooklm.auth import AuthTokens
from notebooklm.options import ClientConfig, WebBackendConfig
from notebooklm.rpc import RPCMethod
from test_notebook import offline_http
from test_store import conversation
from test_sync import make_retries_due
from test_upload_registration import SOURCE_ID

from ai_memory import rust_sync_adopt_retained as adopter
from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory import rust_sync_link_ready as linker
from ai_memory.notebook import NotebookLMAdapter
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

PRIOR = "source-prior"


class SimulatedParentCrash(BaseException):
    pass


def sdk_inventory(monkeypatch, proof, trace):
    async def handle(request):
        method = request.url.params.get("rpcids")
        if proof.get("delay"):
            await asyncio.sleep(proof["delay"])
        if method == RPCMethod.GET_NOTEBOOK.value:
            if after_inventory := proof.get("audit_lock"):
                after_inventory()
            rows = [[[PRIOR], proof["title"], [None, None, None, None, 0], [None, 2]]]
            if proof.get("visible", True):
                rows.append([[SOURCE_ID], proof["title"], [None, None, None, None, 0], [None, 2]])
            trace.append(("inventory", tuple(row[0][0] for row in rows)))
            data = [["Synthetic notebook", rows, "notebook-1"]]
        elif method == RPCMethod.GET_SOURCE.value:
            body = parse_qs((await request.aread()).decode())
            call = json.loads(body["f.req"][0])[0][0]
            source = json.loads(call[1])[0][0]
            trace.append(("text", source))
            assert source == SOURCE_ID  # same-title prior source must not be read/adopted
            text = proof["text"]
            end = len(text.encode("utf-16-le")) // 2
            element = [0, end, [[[0, end, [text]]]]]
            document = [[element], []]
            data = [[[source], proof["title"], None], None, None, [document]]
        else:
            pytest.fail(f"retained proof must not send or delete: {method}")
        envelope = json.dumps(["wrb.fr", method, json.dumps(data), None, None])
        return httpx.Response(200, content=f")]}}'\n{len(envelope)}\n{envelope}\n".encode())

    offline_http(monkeypatch, handle)
    return NotebookLMAdapter(
        "notebook-1",
        client_factory=lambda _: NotebookLMClient(
            AuthTokens(cookies={"SID": "offline"}, csrf_token="offline", session_id="offline"),
            config=ClientConfig(backend=WebBackendConfig()),
        ),
    )


def retained_job(store, engine):
    store.set_setting("notebook_id", "notebook-1")
    store.set_setting("receipt_key", "89" * 32)
    store.ingest(conversation())
    engine.builder.build()
    engine._enqueue()
    with store.connection:
        store.connection.execute(
            "UPDATE sync_jobs SET stage='uncertain',prior_source_ids=?,failure_phase='upload'",
            (json.dumps([PRIOR]),),
        )
    title, raw = store.connection.execute(
        "SELECT title,snapshot FROM sync_jobs JOIN outbound_revisions USING(segment_id,revision)"
    ).fetchone()
    return {"title": title, "text": raw.decode()}


@pytest.mark.parametrize(
    "fault",
    [
        "success",
        "lost_adopt_ack",
        "before_adopt",
        "after_adopt",
        "lost_link_ack",
        "moved_binding",
        "reserved",
    ],
)
async def test_retained_adoption_two_commits_never_replay_known_or_unknown_bytes(
    tmp_path, monkeypatch, fault
):
    config = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not config:
        pytest.skip("requires built sync clock")
    binary = Path(config)
    monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    archive = tmp_path / "archive.sqlite"
    remote = {}
    trace = []
    started = []
    actual_spawn = subprocess.Popen
    actual_vote = adopter._receive

    def popen(argv, *args, **kwargs):
        if argv[:2] == [str(binary), "--adopt-sync-retained"]:
            started.append(argv)
            assert trace[-1] == ("text", SOURCE_ID)
            packet = json.loads(os.pread(int(argv[2]), 48 * 1024, 0))
            assert packet["source"] == SOURCE_ID
            assert packet["prior_sources"] == json.dumps([PRIOR])
            if len(started) == 1 and fault == "before_adopt":
                argv = ["/bin/false"]
            if len(started) == 1 and fault == "moved_binding":
                with store.connection:
                    store.connection.execute(
                        "UPDATE settings SET value=json_quote('wrong') WHERE key='notebook_id'"
                    )
            if len(started) == 1 and fault == "reserved":
                with store.connection:
                    store.connection.execute(
                        "INSERT INTO registered_sources VALUES(?)", (SOURCE_ID,)
                    )
        return actual_spawn(argv, *args, **kwargs)

    def receive(process, cap, timeout):
        answer = actual_vote(process, cap, timeout)
        if len(started) == 1 and answer == b"A":
            assert tuple(
                store.connection.execute(
                    "SELECT stage,new_source_id,failure_phase FROM sync_jobs"
                ).fetchone()
            ) == ("processing", SOURCE_ID, "finalize_uncertain")
            assert (
                store.connection.execute(
                    "SELECT value FROM checkpoints WHERE key=?", (f"source-adoption:{SOURCE_ID}",)
                ).fetchone()[0]
                == "discovered"
            )
            assert not store.connection.execute("SELECT * FROM registered_sources").fetchall()
            if fault == "lost_adopt_ack":
                raise _BridgeError("synthetic lost adoption acknowledgment")
            if fault == "after_adopt":
                raise SimulatedParentCrash
        if b"committed" in answer and fault == "lost_link_ack":
            raise _BridgeError("synthetic lost linkage acknowledgment")
        return answer

    ready_link_launches = []
    actual_link_launch = linker._run_local_rust

    def observe_link(argv, **kwargs):
        ready_link_launches.append(argv[1])
        return actual_link_launch(argv, **kwargs)

    monkeypatch.setattr(adopter.subprocess, "Popen", popen)
    monkeypatch.setattr(adopter, "_receive", receive)
    monkeypatch.setattr(linker, "_run_local_rust", observe_link)
    locks = []

    def readiness_has_no_native_write_transaction():
        peer = sqlite3.connect(archive, timeout=0)
        try:
            held = peer.execute(
                "SELECT stage FROM sync_jobs WHERE new_source_id=?", (SOURCE_ID,)
            ).fetchone()
            if held == ("processing",):
                # The same child is idle outside SQLite while the actual SDK
                # asks the browser-shaped independent readiness inventory.
                peer.execute("BEGIN IMMEDIATE")
                peer.rollback()
                locks.append(True)
        finally:
            peer.close()

    remote["audit_lock"] = readiness_has_no_native_write_transaction
    adapter = sdk_inventory(monkeypatch, remote, trace)
    try:
        with Store(archive) as store:
            engine = SyncEngine(store, SegmentBuilder(store), adapter, tmp_path / "md")
            remote.update(retained_job(store, engine))
            if fault == "after_adopt":
                with pytest.raises(SimulatedParentCrash):
                    await engine.run_once()
                assert (
                    store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0]
                    == "processing"
                )
            else:
                initial = await engine.run_once()
                if fault in {"before_adopt", "moved_binding", "reserved"}:
                    assert initial["completed"] == 0
                    assert tuple(
                        store.connection.execute(
                            "SELECT stage,new_source_id FROM sync_jobs"
                        ).fetchone()
                    ) == ("uncertain", None)
                    assert not store.connection.execute(
                        "SELECT 1 FROM checkpoints WHERE key LIKE 'source-adoption:%'"
                    ).fetchall()
                    if fault == "moved_binding":
                        with store.connection:
                            store.connection.execute(
                                "UPDATE settings SET value=json_quote('notebook-1') WHERE key='notebook_id'"
                            )
                    if fault == "reserved":
                        with store.connection:
                            store.connection.execute(
                                "DELETE FROM registered_sources WHERE source_id=?", (SOURCE_ID,)
                            )
                else:
                    assert initial["completed"] == 1

        with Store(archive, existing=True) as store:
            make_retries_due(store)
            resumed = SyncEngine(store, SegmentBuilder(store), adapter, tmp_path / "md")
            assert not (await resumed.run_once())["blocked"]
            assert tuple(
                store.connection.execute("SELECT stage,new_source_id FROM sync_jobs").fetchone()
            ) == ("done", SOURCE_ID)
            assert (
                store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
                == SOURCE_ID
            )
            assert resumed._owns(SOURCE_ID) is False
        assert len(started) == (2 if fault in {"before_adopt", "moved_binding", "reserved"} else 1)
        assert trace.count(("text", SOURCE_ID)) == len(started)
        assert locks
        assert ready_link_launches == (["--link-sync-ready"] if fault == "after_adopt" else [])
    finally:
        await adapter.close()


async def test_paired_retained_adoption_matches_entire_old_database_and_pinned_sdk_read_trace(
    tmp_path, monkeypatch
):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    monkeypatch.setattr(
        owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: Path(configured))
    )
    monkeypatch.setattr(time, "time", lambda: 1_800_000_000.0)

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(1_800_000_000.0, tz=tz)

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)

    async def evaluate(native):
        path = tmp_path / ("native" if native else "old")
        path.mkdir(mode=0o700)
        proof = {}
        trace = []
        with monkeypatch.context() as lane:
            if not native:
                lane.setattr("ai_memory.sync.adopt_retained", lambda *_: nullcontext(None))
            sdk = sdk_inventory(lane, proof, trace)
            try:
                with Store(path / "archive.sqlite") as store:
                    engine = SyncEngine(store, SegmentBuilder(store), sdk, path / "md")
                    proof.update(retained_job(store, engine))
                    result = await engine.run_once()
                    assert result["completed"] == 1
                    return trace, tuple(store.connection.iterdump()), result
            finally:
                await sdk.close()

    assert await evaluate(False) == await evaluate(True)


async def test_pinned_sdk_mismatched_fulltext_never_even_opens_adopter(tmp_path, monkeypatch):
    proof, trace = {}, []
    sdk = sdk_inventory(monkeypatch, proof, trace)

    def forbidden(*_):
        pytest.fail("mismatched retained text cannot reach adoption")

    monkeypatch.setattr("ai_memory.sync.adopt_retained", forbidden)
    try:
        with Store(tmp_path / "archive.sqlite") as store:
            engine = SyncEngine(store, SegmentBuilder(store), sdk, tmp_path / "md")
            proof.update(retained_job(store, engine))
            proof["text"] += " different observed bytes"
            result = await engine.run_once()
            assert result["blocked"][0]["reason"] == "UploadUncertain"
            assert not store.connection.execute("SELECT * FROM source_map").fetchall()
            assert tuple(
                store.connection.execute("SELECT stage,new_source_id FROM sync_jobs").fetchone()
            ) == ("uncertain", None)
        assert trace.count(("text", SOURCE_ID)) == 1
    finally:
        await sdk.close()
