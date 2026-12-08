"""Existing SyncEngine retry transaction, real optional Rust worker, no network."""

import os
import struct
from pathlib import Path

import pytest
from test_store import conversation
from test_sync import Remote

from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.parametrize("previous,delay", [(0, 30), (1, 60), (7, 3600), (35, 3600)])
def test_real_worker_retry_is_exact(monkeypatch, previous, delay):
    from ai_memory.rust_sync_retry import rust_retry

    raw = os.environ.get("AI_MEMORY_RUST_SYNC_TEST_BIN")
    if not raw:
        pytest.skip("Set AI_MEMORY_RUST_SYNC_TEST_BIN to exercise the real Rust worker")
    monkeypatch.setenv("AI_MEMORY_RUST_SYNC_RETRY_BIN", raw)
    now = 1_756_303_408.193_887
    assert rust_retry(now, previous) == (previous + 1, now + delay)


@pytest.mark.parametrize("mode", ["unset", "real", "bad", "timeout"])
async def test_sync_engine_commits_one_retry_without_replaying_upload(tmp_path, monkeypatch, mode):
    from ai_memory import rust_sync_retry

    flag = "AI_MEMORY_RUST_SYNC_RETRY_BIN"
    monkeypatch.delenv(flag, raising=False)
    now = 1_756_303_408.193_887
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: now)
    if mode == "real":
        raw = os.environ.get("AI_MEMORY_RUST_SYNC_TEST_BIN")
        if not raw:
            pytest.skip("Set AI_MEMORY_RUST_SYNC_TEST_BIN to exercise the real Rust worker")
        monkeypatch.setenv(flag, raw)
    elif mode in {"bad", "timeout"}:
        script = tmp_path / "bad-retry-adviser"
        script.write_text("#!/bin/sh\n" + ("sleep 5\n" if mode == "timeout" else "echo '{}'\n"))
        script.chmod(0o700)
        monkeypatch.setenv(flag, str(script))
    calls = []
    responses = []
    original = rust_sync_retry._run_local_rust

    def observe(argv, **kwargs):
        calls.append((argv, kwargs["request"]))
        response = original(argv, **kwargs)
        responses.append(response)
        return response

    monkeypatch.setattr(rust_sync_retry, "_run_local_rust", observe)
    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation(title="PRIVATE TITLE MUST NEVER CROSS"))
        provider = Remote()
        provider.fail_upload = True
        engine = SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md")
        result = await engine.run_once()
        saved = store.connection.execute(
            "SELECT attempts,next_attempt,stage FROM sync_jobs"
        ).fetchone()
        assert tuple(saved) == (1, now + 30, "pending")
        assert len(result["blocked"]) == 1 and result["blocked"][0]["next_attempt"] == now + 30
        assert [name for name, _ in provider.operations] == ["upload"]
        assert (await engine.run_once())["deferred"] == 1
        assert [name for name, _ in provider.operations] == ["upload"]
    assert len(calls) == (0 if mode == "unset" else 1)
    if calls:
        argv, payload = calls[0]
        assert argv[1:] == ["--retry-receipt"]
        assert Path(argv[0]).is_absolute()
        assert payload == (
            b'{"version":1,"now_bits":'
            + str(struct.unpack(">Q", struct.pack(">d", now))[0]).encode()
            + b',"attempts":0}\n'
        )

    if mode == "real":
        assert len(responses) == 1 and b'"next_bits"' in responses[0]


@pytest.mark.parametrize("mode", ["real", "unusable"])
async def test_uncertain_upload_reconciles_after_restart_with_opt_in(tmp_path, monkeypatch, mode):
    raw = os.environ.get("AI_MEMORY_RUST_SYNC_TEST_BIN")
    if mode == "real" and not raw:
        pytest.skip("Set AI_MEMORY_RUST_SYNC_TEST_BIN to exercise the real Rust adviser")
    flag = "AI_MEMORY_RUST_SYNC_RETRY_BIN"
    if mode == "real":
        monkeypatch.setenv(flag, raw)
    else:
        script = tmp_path / "synthetic-unusable-adviser"
        script.write_text("#!/bin/sh\nexit 2\n")
        script.chmod(0o700)
        monkeypatch.setenv(flag, str(script))

    remote = Remote()
    remote.lose_response = True
    path = tmp_path / "archive.sqlite"
    with Store(path) as store:
        store.ingest(conversation())
        await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md").run_once()
        stage, attempts = store.connection.execute(
            "SELECT stage,attempts FROM sync_jobs"
        ).fetchone()
        assert (stage, attempts) == ("uncertain", 1)
        assert len(remote.sources) == 1
    with Store(path) as store:
        with store.connection:
            store.connection.execute("UPDATE sync_jobs SET next_attempt=0")
        await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md").run_once()
        assert len([o for o in remote.operations if o[0] == "upload"]) == 1
        assert store.status()["sync_status"] == "up_to_date"


async def test_in_range_but_wrong_rust_deadline_cannot_accelerate_provider_retry(
    tmp_path, monkeypatch
):
    flag = "AI_MEMORY_RUST_SYNC_RETRY_BIN"
    native = tmp_path / "wrong-deadline"
    native.write_text(
        "#!/usr/bin/env python3\n"
        "import json, struct, sys\n"
        "if sys.argv[1:] != ['--retry-receipt']: sys.exit(2)\n"
        "request = json.load(sys.stdin)\n"
        "now = struct.unpack('>d', struct.pack('>Q', request['now_bits']))[0]\n"
        "bits = struct.unpack('>Q', struct.pack('>d', now + 30))[0]\n"
        "print(json.dumps({'version':1,'attempts':request['attempts'] + 1, 'next_bits':bits}))\n"
    )
    native.chmod(0o700)
    monkeypatch.setenv(flag, str(native))
    now = 1_756_303_408.0
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: now)
    provider = Remote()
    provider.fail_upload = True
    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md")
        engine.builder.build()
        engine._enqueue()
        with store.connection:
            store.connection.execute("UPDATE sync_jobs SET attempts=3")
        result = await engine.run_once()
        assert result["blocked"][0]["next_attempt"] == now + 240
        assert tuple(
            store.connection.execute("SELECT attempts,next_attempt,stage FROM sync_jobs").fetchone()
        ) == (4, now + 240, "pending")
        monkeypatch.setattr("ai_memory.sync.time.time", lambda: now + 31)
        assert (await engine.run_once())["deferred"] == 1
        assert [operation for operation, _ in provider.operations] == ["upload"]


async def test_normal_worker_reconciles_exact_witness_with_content_free_rust_receipt(
    tmp_path, monkeypatch
):
    from ai_memory import rust_sync_reconcile

    binary = os.environ.get("AI_MEMORY_RUST_SYNC_TEST_BIN")
    if not binary:
        pytest.skip("Set AI_MEMORY_RUST_SYNC_TEST_BIN to exercise the real worker")
    monkeypatch.setenv("AI_MEMORY_RUST_SYNC_RETRY_BIN", binary)
    real_child = rust_sync_reconcile._run_local_rust
    receipts = []

    def record_child(argv, **kwargs):
        assert argv[1:] == ["--reconcile-receipt"]
        receipt = real_child(argv, **kwargs)
        receipts.append((kwargs["request"], receipt))
        return receipt

    monkeypatch.setattr(rust_sync_reconcile, "_run_local_rust", record_child)
    path = tmp_path / "archive.sqlite"
    snapshot_dir = tmp_path / "md"
    provider = Remote()
    provider.lose_response = True
    with Store(path) as store:
        store.ingest(conversation(title="Synthetic Dot title not sent to local child"))
        await SyncEngine(store, SegmentBuilder(store), provider, snapshot_dir).run_once()
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "uncertain"
    with Store(path, existing=True) as store:
        with store.connection:
            store.connection.execute("UPDATE sync_jobs SET next_attempt=0")
        result = await SyncEngine(store, SegmentBuilder(store), provider, snapshot_dir).run_once()
        assert result["completed"] == 1
        assert [name for name, _ in provider.operations] == ["upload", "ready"]
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"
    assert len(receipts) == 1
    assert receipts[0][0] == b'{"version":1,"evidence":[1]}'
    assert receipts[0][1].strip() == b'{"candidate":0,"version":1}'
