"""An unconfirmed native upload must stop the ordinary installed batch."""

import json
import os
import signal
import subprocess
from pathlib import Path

import pytest
from test_native_sync_job_installed import admit_archive
from test_store import conversation
from test_sync import Remote
from test_upload_registration import SOURCE_ID, synthetic_sdk

from ai_memory import rust_sync_archive_queue as queue
from ai_memory.archive_lock import current_archive_lock_fd
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.skipif(
    os.getenv("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed runtime",
)
@pytest.mark.parametrize("fault", ["lost_receipt", "bad_observer", "missing_observer"])
async def test_unconfirmed_body_stops_before_next_job(tmp_path, monkeypatch, fault):
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    assert "site-packages" in Path(queue.__file__).parts
    events, traces, children = [], [], []
    adapter, _ = synthetic_sdk(monkeypatch, events)
    upload = adapter.upload_tracked
    remote = Remote()
    spawn = subprocess.Popen
    observe = queue._run_local_rust

    def launch(argv, *args, **kwargs):
        child = spawn(argv, *args, **kwargs)
        if argv[1] == "--claim-markdown-upload":
            assert kwargs["stdin"] == current_archive_lock_fd(path)
            children.append(child)
        return child

    def call(argv, **kwargs):
        if argv[1] != "--archive-run-result":
            return observe(argv, **kwargs)
        request = json.loads(os.pread(int(argv[2]), 65536, 0))
        assert request["outcome"] == "unconfirmed" and request["source"] == SOURCE_ID
        assert request["attempt_binding"] is None
        traces.append(request["job"]["job_id"])
        if fault == "missing_observer":
            raise _BridgeError("fixture observer executable unavailable")
        result = observe(argv, **kwargs)
        response = json.loads(result)
        assert response["state"] == "observe_uncertain" and response["decision"] == "stop"
        if fault == "bad_observer":
            response["decision"] = "continue"
            return json.dumps(response).encode()
        return result

    async def lost_body_receipt(file, title, callback):
        monkeypatch.setattr("test_upload_registration.TITLE", title)
        ident = await upload(file, title, callback)
        remote.sources[ident] = {"title": title, "text": file.read_text(), "ready": False}
        assert outcomes_before_finalize(store) == [("uploading", SOURCE_ID), ("pending", None)]
        # Remote body has returned; only the local finalization worker is lost.
        assert len(children) == 1
        os.kill(children[0].pid, signal.SIGKILL)
        children[0].wait(timeout=4)
        return ident

    def outcomes_before_finalize(store):
        return [tuple(r) for r in store.connection.execute(
            "SELECT stage,new_source_id FROM sync_jobs ORDER BY id")]

    monkeypatch.setattr(subprocess, "Popen", launch)
    monkeypatch.setattr(queue, "_run_local_rust", call)
    monkeypatch.setattr(adapter, "upload_tracked", lost_body_receipt)
    monkeypatch.setattr(adapter, "list_sources", remote.list_sources)
    try:
        with Store(path) as store:
            admit_archive(store)
            store.set_setting("notebook_id", adapter.notebook_id)
            for n in (1, 2):
                c = conversation(external_id=f"synthetic-{n}")
                c["messages"][0]["text"] = f"distinct synthetic transcript number {n}"
                store.ingest(c)
            result = await SyncEngine(
                store, SegmentBuilder(store, target_words=1), adapter, tmp_path / "md",
            ).run_once()
            assert result["completed"] == 0
            assert result["deferred"] == 1
            observed = next(x for x in result["blocked"]
                            if x["reason"] == "native_run_result_unconfirmed")
            assert observed["state"] == (
                "observe_uncertain" if fault == "lost_receipt" else "unknown")
            assert outcomes_before_finalize(store) == [("uploading", SOURCE_ID), ("pending", None)]
            assert store.connection.execute("SELECT source_id FROM registered_sources").fetchall()[0][0] == SOURCE_ID
        assert traces == [1] and len(children) == 1
        assert events.count("register") == events.count("start") == 1
        assert sum(isinstance(event, bytes) for event in events) == 1
        assert not remote.operations
    finally:
        await adapter.close()
