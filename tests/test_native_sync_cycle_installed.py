"""Ordinary installed sync follows the native cycle, using only synthetic transport."""

import json
import os
from pathlib import Path

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import cli, rust_sync_cycle
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed native runtime",
)

A = rust_sync_cycle.CycleAction
O = rust_sync_cycle.CycleOutcome
NOW = 1_756_303_408.193_887


def witness_native_cycles(monkeypatch, *, fail_after=None):
    """Observe commands from the real bundled ABI, not a substitute scheduler."""
    actual_open = rust_sync_cycle.open_native_cycle
    traces = []

    class Witness:
        def __init__(self, native, trace):
            self.native = native
            self.trace = trace

        def step(self, last, outcome=O.OK, flags=0):
            action = self.native.step(last, outcome, flags)
            self.trace.append(action)
            if last == fail_after:
                raise rust_sync_cycle.NativeCycleError("synthetic lost cycle acknowledgement")
            return action

    def open_cycle():
        native = actual_open()
        assert native is not None, "installed wheel must expose the native cycle ABI"
        trace = []
        traces.append(trace)
        return Witness(native, trace)

    monkeypatch.setattr("ai_memory.sync.open_native_cycle", open_cycle)
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: NOW)
    return traces


def assert_ordinary_traces(traces, count):
    assert len(traces) == count
    for trace in traces:
        assert trace[0] in {A.PREPARE_BUILD, A.PREPARE_REPORT}
        assert trace[1:] == [A.RECONCILE_ENQUEUE, A.DRAIN_INITIAL, A.FINISH]


@pytest.mark.asyncio
@pytest.mark.parametrize("lose_response", [False, True], ids=["ordinary", "lost-upload-ack"])
async def test_installed_native_cycle_does_not_repeat_upload(tmp_path, monkeypatch, lose_response):
    tmp_path.chmod(0o700)
    traces = witness_native_cycles(monkeypatch)
    assert "site-packages" in Path(rust_sync_cycle.__file__).parts
    path = tmp_path / "archive.sqlite"
    provider = Remote()
    provider.lose_response = lose_response
    with Store(path) as store:
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("archive_instance_id", "ab" * 16)
        store.ingest(conversation())
        first = await SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md").run_once()
        row = store.connection.execute("SELECT stage,attempts FROM sync_jobs").fetchone()
        if lose_response:
            assert first["completed"] == 0
            assert tuple(row) == ("uncertain", 1)
        else:
            assert first["completed"] == 1
            assert tuple(row) == ("done", 0)

    with Store(path, existing=True) as store:
        if lose_response:
            make_retries_due(store)
        second = await SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md").run_once()
        assert second["completed"] == int(lose_response)
        assert second["status"]["sync_status"] == "up_to_date"
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"

    assert [action for action, _ in provider.operations] == ["upload", "ready"]
    assert_ordinary_traces(traces, 2)


@pytest.mark.asyncio
async def test_installed_native_cycle_failure_never_enters_drain(tmp_path, monkeypatch):
    tmp_path.chmod(0o700)
    traces = witness_native_cycles(monkeypatch, fail_after=A.RECONCILE_ENQUEUE)
    provider = Remote()
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("archive_instance_id", "ab" * 16)
        store.ingest(conversation())
        result = await SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md").run_once()
        assert result["completed"] == 0
        assert result["blocked"] == [{"reason": "SnapshotError"}]
        assert result["status"]["sync_status"] == "pending"
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "pending"

    assert provider.operations == []
    assert traces == [[A.PREPARE_BUILD, A.RECONCILE_ENQUEUE, A.DRAIN_INITIAL]]


def test_installed_public_sync_command_uses_native_cycle(tmp_path, monkeypatch, capsys):
    tmp_path.chmod(0o700)
    traces = witness_native_cycles(monkeypatch)
    path = tmp_path / "archive.sqlite"
    assert cli.main(["--db", str(path), "init", "--notebook-id", "synthetic-notebook"]) == 0
    capsys.readouterr()
    with Store(path, existing=True) as store:
        store.ingest(conversation())

    class OfflineNotebook(Remote):
        async def close(self):
            pass

    provider = OfflineNotebook()

    def open_notebook(notebook_id, storage_path):
        assert notebook_id == "synthetic-notebook"
        assert storage_path is None
        return provider

    monkeypatch.setattr("ai_memory.notebook.NotebookLMAdapter", open_notebook)
    assert cli.main(["--db", str(path), "sync"]) == 0
    result = json.loads(capsys.readouterr().out)
    assert result["completed"] == 1
    assert result["status"]["sync_status"] == "up_to_date"
    assert [action for action, _ in provider.operations] == ["upload", "ready"]
    assert_ordinary_traces(traces, 1)
