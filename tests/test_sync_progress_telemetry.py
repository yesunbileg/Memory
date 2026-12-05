import json
import selectors
import subprocess
import sys
import time
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_sync import Remote, conversation, make_retries_due
from test_web_docs_sync import Docs, Notebook

from ai_memory import sync, web_docs_journal
from ai_memory.archive_lock import archive_lock
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync_activity import read_sync_activity, sync_activity
from ai_memory.web_docs_publication import enable_web_docs


@pytest.mark.parametrize("automatic", [False, True])
async def test_markdown_progress_uses_confirmed_utf8_bytes_and_separate_index_time(
    tmp_path, monkeypatch, automatic
):
    clock = [101.0]
    sizes = []
    events = []
    database = tmp_path / "archive.sqlite"
    monkeypatch.setattr(sync, "time", SimpleNamespace(time=time.time, monotonic=lambda: clock[0]))

    def observe(event):
        activity = read_sync_activity(database)
        assert activity is not None
        assert all(activity[key] == value for key, value in event.items())
        assert activity.get("automatic", False) is automatic
        events.append(event)

    class TimedRemote(Remote):
        async def upload(self, path, title):
            during = read_sync_activity(database)
            assert during["phase"] == "upload"
            assert "upload_bytes_acknowledged" not in during
            sizes.append(len(path.read_bytes()))
            clock[0] += 2.0
            return await super().upload(path, title)

        async def wait_ready(self, source_id):
            assert events[-1]["phase"] == "readiness"
            assert events[-1]["upload_seconds"] == 2.0
            clock[0] += 29.0
            return await super().wait_ready(source_id)

    with Store(database) as store:
        chat = conversation()
        chat["messages"][0]["text"] = "Локал туршилтын текст 🐎"
        store.ingest(chat)
        engine = sync.SyncEngine(
            store, SegmentBuilder(store), TimedRemote(), store.workspace / "sync", progress=observe
        )
        with archive_lock(database):
            result = await engine._run_once_locked(automatic=automatic)
        assert result["completed"] == 1
        assert events[0] == {"phase": "prepare"}
        assert sizes and events[-1]["upload_bytes_acknowledged"] == sizes[0]
        assert events[-1]["upload_seconds"] == 2.0
        assert (
            events[-1]["tasks_completed"]
            == events[-1]["tasks_processed"]
            == events[-1]["tasks_total"]
            == 1
        )
        assert {e["batch_id"] for e in events if "batch_id" in e} == {1}
        assert read_sync_activity(database) is None

        events.clear()
        with archive_lock(database):
            assert (await engine._run_once_locked(automatic=automatic))["completed"] == 0
        assert events
        assert all("upload_bytes_acknowledged" not in event for event in events)
        assert all("tasks_total" not in event for event in events)


async def test_docs_ack_payload_excludes_prepare_verify_index_and_lost_ack(tmp_path, monkeypatch):
    clock = [5.0]
    events = []
    monkeypatch.setattr(web_docs_journal, "time", SimpleNamespace(monotonic=lambda: clock[0]))

    class TimedDocs(Docs):
        async def call(self, *args, **kwargs):
            clock[0] += 13.0
            return await super().call(*args, **kwargs)

        async def write(self, *args, **kwargs):
            clock[0] += 2.0
            return await super().write(*args, **kwargs)

    class SlowIndex(Notebook):
        async def refresh_document(self, *args, **kwargs):
            clock[0] += 41.0
            return await super().refresh_document(*args, **kwargs)

    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", "synthetic-test-notebook")
        enable_web_docs(store, 1)
        chat = conversation()
        store.ingest(chat)
        docs = TimedDocs()
        docs.lose_ack = True
        engine = sync.SyncEngine(
            store,
            SegmentBuilder(store),
            SlowIndex(),
            store.workspace / "sync",
            docs_client=docs,
            progress=events.append,
        )
        result = await engine.run_once()
        assert result["blocked"]
        assert all("docs_write_bytes_acknowledged" not in event for event in events)

        make_retries_due(store)
        events.clear()
        result = await engine.run_once()
        assert not result["blocked"]
        assert all("docs_write_bytes_acknowledged" not in event for event in events)

        chat["messages"][0]["text"] += " Genuine synthetic update 🐎"
        store.ingest(chat)
        events.clear()
        result = await engine.run_once()
        assert not result["blocked"]
        ack = next(event for event in events if "docs_write_bytes_acknowledged" in event)
        assert ack["phase"] == "upload"
        assert ack["docs_write_bytes_acknowledged"] == result["docs_web_write_payload_bytes"] > 0
        assert ack["docs_write_seconds"] == 2.0
        assert any(event["phase"] == "readiness" for event in events)
        assert all("upload_bytes_acknowledged" not in event for event in events)


def test_sidecar_publishes_allowlisted_numeric_fields_only(tmp_path):
    path = tmp_path / "archive.sqlite"
    path.touch()
    with archive_lock(path), sync_activity(path, automatic=True) as publish:
        publish(
            {
                "phase": "upload",
                "segment_id": "SEG-009",
                "url": "synthetic URL is not a telemetry field",
                "batch_id": 1,
                "tasks_processed": True,
                "tasks_total": 2,
                "upload_bytes_acknowledged": 17,
                "upload_seconds": float("nan"),
                "docs_write_bytes_acknowledged": 957,
                "docs_write_seconds": 1.25,
            }
        )
        sidecar = Path(str(path) + ".sync-progress.json")
        written = json.loads(sidecar.read_text())
        assert set(written) == {
            "phase",
            "segment_id",
            "pid",
            "process_start",
            "archive_device",
            "archive_inode",
            "started_at",
            "updated_at",
            "automatic",
            "docs_write_bytes_acknowledged",
            "docs_write_seconds",
        }
        assert sidecar.stat().st_mode & 0o777 == 0o600
        assert read_sync_activity(path)["docs_write_bytes_acknowledged"] == 957
    assert not sidecar.exists()


def test_publisher_telemetry_is_bound_to_archive_inode(tmp_path):
    archive = tmp_path / "archive.sqlite"
    archive.write_bytes(b"old fixture")
    sidecar = Path(f"{archive}.sync-progress.json")
    with archive_lock(archive), sync_activity(archive) as publish:
        publish({"phase": "upload"})
        original_record = json.loads(sidecar.read_text())
        assert read_sync_activity(archive)["phase"] == "upload"
        # Legacy records from in-flight old runtimes have no binding proof.
        legacy = {
            key: value for key, value in original_record.items() if not key.startswith("archive_")
        }
        sidecar.write_text(json.dumps(legacy))
        assert read_sync_activity(archive) is None

        candidate = tmp_path / "replacement.sqlite"
        candidate.write_bytes(b"new fixture")
        candidate.replace(archive)
        publish({"phase": "readiness"})
        updated = json.loads(sidecar.read_text())
        assert updated["archive_inode"] == original_record["archive_inode"]
        assert updated["archive_inode"] != archive.stat().st_ino
        assert read_sync_activity(archive) is None

    with archive_lock(archive), sync_activity(archive) as publish:
        publish({"phase": "readiness"})
        state = read_sync_activity(archive)
        assert state["phase"] == "readiness"
        assert not any(key.startswith("archive_") for key in state)
    assert archive.read_bytes() == b"new fixture"


def test_another_process_holding_lock_does_not_revive_old_sync_telemetry(tmp_path):
    archive = tmp_path / "archive.sqlite"
    archive.touch()
    sidecar = Path(f"{archive}.sync-progress.json")
    with archive_lock(archive), sync_activity(archive) as publish:
        publish({"phase": "upload", "upload_bytes_acknowledged": 8192, "upload_seconds": 2})
        previous = sidecar.read_bytes()
        assert read_sync_activity(archive)["phase"] == "upload"

    # Simulate the old record surviving cleanup while the old process is still
    # alive and a distinct operation acquires the same archive lock.
    sidecar.write_bytes(previous)
    assert read_sync_activity(archive) is None
    script = """
import sys
from ai_memory.archive_lock import archive_lock
with archive_lock(sys.argv[1]):
    print("locked", flush=True)
    sys.stdin.read(1)
"""
    with subprocess.Popen(
        [sys.executable, "-c", script, str(archive)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    ) as child:
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(child.stdout, selectors.EVENT_READ)
                assert selector.select(timeout=5)
            assert child.stdout.readline().strip() == "locked"
            assert read_sync_activity(archive) is None
        finally:
            if child.poll() is None:
                child.terminate()
                child.wait(timeout=5)


async def test_batch_completion_excludes_errors_and_deferred_work(tmp_path):
    class FixtureEngine(sync.SyncEngine):
        async def _process(self, job):
            if job["segment_id"] == "SEG-001":
                return True
            raise RuntimeError("synthetic blocked fixture")

    events = []
    with Store(tmp_path / "archive.sqlite") as store:
        engine = FixtureEngine(
            store, SegmentBuilder(store), None, tmp_path / "sync", progress=events.append
        )
        with store.connection as db:
            for index in range(1, 4):
                segment = f"SEG-{index:03}"
                db.execute(
                    "INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES(?,'sealed',1,'2026-01-01','fixture')",
                    (segment,),
                )
                db.execute(
                    "INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt) VALUES(?,1,'opaque','pending',?)",
                    (segment, time.time() + 1800 if index == 3 else 0),
                )
        result = {"completed": 0, "deferred": 0, "blocked": []}
        await engine._drain_queue(result, set())
        assert (result["completed"], result["deferred"], len(result["blocked"])) == (1, 1, 1)
        assert events[-1]["tasks_total"] == events[-1]["tasks_processed"] == 3
        assert events[-1]["tasks_completed"] == 1
