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
