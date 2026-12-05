import asyncio
import os
import signal
import sys
from contextlib import suppress
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import mem_backend  # noqa: E402


def synthetic_backend(tmp_path, monkeypatch, body):
    """Run a local synthetic subprocess with no remote or archive access."""
    worker = tmp_path / "worker"
    worker.write_text(f"#!{sys.executable}\n{body}")
    worker.chmod(0o700)
    monkeypatch.setenv("AI_MEMORY_PYTHON", str(worker))
    monkeypatch.setattr(mem_backend, "_SYNC_STOP_GRACE", 0.1)
    return mem_backend.Backend(tmp_path / "archive.sqlite")


_ANNOUNCE = """
import json, os, signal, time
signal.signal(signal.SIGINT, signal.SIG_IGN)
print(json.dumps({'progress': {'pid': os.getpid()}}), flush=True)
"""


async def test_user_cancel_stops_sync_independently_of_operation_deadline(tmp_path, monkeypatch):
    backend = synthetic_backend(tmp_path, monkeypatch, _ANNOUNCE + "time.sleep(60)\n")
    loop = asyncio.get_running_loop()
    started = loop.create_future()
    task = asyncio.create_task(
        backend.call("sync", on_progress=lambda event: started.set_result(event["pid"]))
    )
    pid = await asyncio.wait_for(started, 3)
    try:
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await asyncio.wait_for(asyncio.shield(task), 3)
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)
    finally:
        if not task.done():
            with suppress(ProcessLookupError):
                os.killpg(pid, signal.SIGKILL)
            with suppress(asyncio.CancelledError):
                await task


async def test_oversized_sync_output_raises_safe_error_and_reaps_child(tmp_path, monkeypatch):
    backend = synthetic_backend(
        tmp_path,
        monkeypatch,
        _ANNOUNCE + "print(json.dumps({'status': 'x' * 1_100_000}), flush=True)\ntime.sleep(60)\n",
    )
    seen = []
    try:
        with pytest.raises(mem_backend.BackendError) as caught:
            await asyncio.wait_for(backend.call("auto-sync", on_progress=seen.append), 3)
        assert caught.value.code == "worker_output_too_large"
        (started,) = seen
        with pytest.raises(ProcessLookupError):
            os.kill(started["pid"], 0)
    finally:
        for event in seen:
            with suppress(ProcessLookupError):
                os.killpg(event["pid"], signal.SIGKILL)


async def test_sync_cancel_allows_child_to_checkpoint_before_exiting(tmp_path, monkeypatch):
    checkpoint = tmp_path / "checkpoint"
    backend = synthetic_backend(
        tmp_path,
        monkeypatch,
        f"""
import json, os, signal, time
from pathlib import Path
def checkpoint_and_exit(signum, frame):
    Path({str(checkpoint)!r}).write_text('checkpointed')
    raise SystemExit(0)
signal.signal(signal.SIGINT, checkpoint_and_exit)
print(json.dumps({{'progress': {{'pid': os.getpid()}}}}), flush=True)
time.sleep(60)
""",
    )
    monkeypatch.setattr(mem_backend, "_SYNC_STOP_GRACE", 1.0)
    started = asyncio.get_running_loop().create_future()
    task = asyncio.create_task(
        backend.call("sync", on_progress=lambda event: started.set_result(event["pid"]))
    )
    pid = await asyncio.wait_for(started, 3)
    try:
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await asyncio.wait_for(asyncio.shield(task), 3)
        assert checkpoint.read_text() == "checkpointed"
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)
    finally:
        if not task.done():
            with suppress(ProcessLookupError):
                os.killpg(pid, signal.SIGKILL)
            with suppress(asyncio.CancelledError):
                await task


async def test_sync_accepts_final_json_without_trailing_newline(tmp_path, monkeypatch):
    backend = synthetic_backend(
        tmp_path, monkeypatch, 'import sys\nsys.stdout.write(\'{"status": "done"}\')\n'
    )
    assert await backend.call("sync") == {"status": "done"}
