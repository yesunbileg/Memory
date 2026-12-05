import asyncio
import sqlite3
import sys
import time
from contextlib import closing
from pathlib import Path

import pytest
from test_store import conversation
from test_sync import Remote

from ai_memory.archive_lock import ArchiveBusyError
from ai_memory.cli import sync_archive
from ai_memory.store import Store
from ai_memory.sync_activity import read_sync_activity

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from mem_backend import Backend  # noqa: E402


async def test_status_counts_current_chats_and_does_not_treat_empty_as_current(tmp_path):
    from ai_memory.segments import SegmentBuilder
    from ai_memory.sync import SyncEngine

    with Store(tmp_path / "archive.sqlite") as store:
        assert store.status()["sync_status"] == "no_sources"

        first = conversation()
        store.ingest(first)
        remote = Remote()
        await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md").run_once()
        store.ingest(conversation(external_id="local-only"))
        status = store.status()
        assert status["conversations"] == 2
        assert status["ready_conversations"] == 1
        assert status["pending_conversations"] == 1
        assert status["sync_status"] == "pending"

        first["messages"][0]["text"] = "Changed since upload"
        store.ingest(first)
        status = Backend(store.path).snapshot()["status"]
        assert status["ready_conversations"] == 0
        assert status["pending_conversations"] == 2


async def test_shared_source_refresh_only_counts_changed_chats(tmp_path):
    from ai_memory.segments import SegmentBuilder
    from ai_memory.sync import SyncEngine

    with Store(tmp_path / "archive.sqlite") as store:
        first = conversation()
        edited = store.ingest(first)
        unchanged = store.ingest(conversation(external_id="unchanged"))
        builder = SegmentBuilder(store)
        engine = SyncEngine(store, builder, Remote(), tmp_path / "md")
        assert (await engine.run_once())["completed"] == 1

        first["messages"][0]["text"] = "Updated message"
        store.ingest(first)
        new = store.ingest(conversation(external_id="new"))
        backend = Backend(store.path)
        for _ in range(2):  # Both the dirty segment and its rebuilt revision.
            view = backend.snapshot()
            assert view["status"]["pending_segments"] == 1
            assert view["status"]["ready_conversations"] == 1
            assert view["status"]["pending_conversations"] == 2
            assert {chat["id"]: chat["nb"] for chat in view["chats"]} == {
                edited: "pending",
                unchanged: "done",
                new: "pending",
            }
            assert store.status()["pending_conversations"] == 2
            builder.build()

        assert (await engine.run_once())["completed"] == 1
        assert backend.snapshot()["status"]["pending_conversations"] == 0


async def test_auto_sync_detects_new_chats_edits_and_retry_deadlines(tmp_path, monkeypatch):
    remote = Remote()

    async def close():
        pass

    remote.close = close
    monkeypatch.setattr("ai_memory.notebook.NotebookLMAdapter", lambda *_: remote)
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", "notebook-test")
        backend = Backend(store.path)
        assert backend.snapshot()["auto_sync"] is False
        backend.set_auto_sync(False)
        assert backend.snapshot()["auto_sync"] is False
        backend.set_auto_sync(True)
        assert Backend(store.path).snapshot()["auto_sync"] is True
        assert backend.snapshot()["auto_sync_due"] is None

        chat = conversation()
        store.ingest(chat)
        assert backend.snapshot()["auto_sync_due"] == 0
        backend.set_auto_sync(False)
        assert await sync_archive(store, automatic=True) == {"automatic": "idle"}
        assert not remote.operations
        backend.set_auto_sync(True)
        assert (await sync_archive(store, automatic=True))["completed"] == 1
        assert backend.snapshot()["auto_sync_due"] is None
        previous = list(remote.operations)
        assert await sync_archive(store, automatic=True) == {"automatic": "idle"}
        assert remote.operations == previous

        chat["messages"][0]["text"] = "Edited after first sync"
        store.ingest(chat)
        assert backend.snapshot()["auto_sync_due"] == 0
        remote.fail_upload = True
        result = await sync_archive(store)
        deadline = result["blocked"][0]["next_attempt"]
        assert backend.snapshot()["auto_sync_due"] == deadline > time.time()
        assert await sync_archive(store, automatic=True) == {"automatic": "idle"}

        store.ingest(conversation(external_id="another-chat"))
        assert backend.snapshot()["auto_sync_due"] == 0
        backend.set_auto_sync(False)
        assert Backend(store.path).snapshot()["auto_sync"] is False


async def test_auto_sync_respects_external_stop_and_exclusive_archive_lock(tmp_path, monkeypatch):
    entered = asyncio.Event()

    class PausedRemote(Remote):
        async def list_sources(self):
            entered.set()
            await asyncio.Future()

        async def close(self):
            pass

    monkeypatch.setattr("ai_memory.notebook.NotebookLMAdapter", lambda *_: PausedRemote())
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", "notebook-test")
        backend = Backend(store.path)
        backend.set_auto_sync(True)
        store.ingest(conversation())
        job = asyncio.create_task(sync_archive(store, automatic=True))
        try:
            await asyncio.wait_for(entered.wait(), timeout=2)
            assert read_sync_activity(store.path)["automatic"] is True
            with pytest.raises(ArchiveBusyError):
                await sync_archive(store, automatic=True)
            backend.set_auto_sync(False)
            assert await asyncio.wait_for(job, timeout=3) == {"automatic": "stopped"}
            assert read_sync_activity(store.path) is None
            assert store.status()["pending_conversations"] == 1
        finally:
            if not job.done():
                job.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await job


async def test_auto_sync_replaces_old_masking_policy_even_with_no_chat_changes(
    tmp_path, monkeypatch
):
    from ai_memory.privacy import MASKING_POLICY

    class Notebook(Remote):
        async def close(self):
            pass

    remote = Notebook()
    monkeypatch.setattr("ai_memory.notebook.NotebookLMAdapter", lambda *_: remote)
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", "notebook-test")
        store.ingest(conversation())
        await sync_archive(store)
        old = next(iter(remote.sources))
        Backend(store.path).set_auto_sync(True)
        assert store.auto_sync_due() is None

        with store.connection:
            store.connection.execute(
                "UPDATE source_receipts SET masking_policy=?", (MASKING_POLICY - 1,)
            )
        assert store.auto_sync_due() == 0
        assert (await sync_archive(store, automatic=True))["completed"] == 1
        assert len(remote.sources) == 1 and old not in remote.sources
        assert store.auto_sync_due() is None


def test_auto_sync_waits_for_manual_recovery_of_a_missing_source(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", "notebook-test")
        backend = Backend(store.path)
        backend.set_auto_sync(True)
        with store.connection as conn:
            conn.execute("INSERT INTO segments(id,state,created_at) VALUES('S','open','today')")
            conn.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES('S',0,'S','missing')"
            )
        assert backend.snapshot()["auto_sync_due"] is None


def test_snapshot_reads_old_publication_flags_without_applying_them(tmp_path):
    path = tmp_path / "legacy.sqlite"
    with Store(path) as store:
        cid = store.ingest(conversation())
    with closing(sqlite3.connect(path)) as conn:
        with conn:
            conn.execute("ALTER TABLE conversations ADD COLUMN consent INTEGER NOT NULL DEFAULT 1")
            conn.execute("UPDATE conversations SET consent=0 WHERE id=?", (cid,))
            conn.execute("PRAGMA user_version=2")
        snapshot = Backend(path).snapshot()
        assert snapshot["chats"][0]["id"] == cid
        assert snapshot["chats"][0]["nb"] == "pending"
        assert snapshot["status"]["pending_conversations"] == 1
        assert conn.execute("PRAGMA user_version").fetchone()[0] == 2
        assert (
            conn.execute("SELECT consent FROM conversations WHERE id=?", (cid,)).fetchone()[0] == 0
        )


@pytest.mark.parametrize(
    ("probe_result", "expected"),
    [
        ("ok", "online"),
        ("unauthorized", "invalid"),
        ("different_archive", "invalid"),
        ("incompatible", "unverified"),
    ],
)
def test_receiver_probe_requires_evidence_for_online_or_offline(
    tmp_path, monkeypatch, probe_result, expected
):
    from ai_memory import connection

    db = tmp_path / "archive.sqlite"
    with Store(db):
        pass
    connection.prepare_connection(db)
    monkeypatch.setattr(connection, "check_running_receiver", lambda *_: probe_result)
    backend = Backend(db)
    assert backend.connection()["state"] == "configured"
    assert backend.connection(probe=True)["state"] == expected


async def test_publication_count_distinguishes_current_mapping_from_missing_verified_source(
    tmp_path,
):
    from ai_memory.segments import SegmentBuilder
    from ai_memory.sync import SyncEngine

    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation())
        await SyncEngine(store, SegmentBuilder(store), Remote(), tmp_path / "md").run_once()
        backend = Backend(store.path)
        ready = backend.snapshot()["status"]
        assert ready["segments_needing_publication"] == 0
        assert ready["ready_conversations"] == 1
        with store.connection:
            store.connection.execute("UPDATE source_receipts SET remote_state='missing'")
        # The SQLite revision mapping remains current, but the source is not usable.
        raw = store.status()
        assert raw["pending_segments"] == 0
        assert raw["last_verified_remote"]["eligible_sources"] == 0
        snapshot = backend.snapshot()
        assert snapshot["status"]["pending_conversations"] == 1
        assert snapshot["status"]["segments_needing_publication"] == 1
        assert snapshot["chats"][0]["parts"] == (0, 1)


@pytest.mark.parametrize("operation", ["check", "login"])
async def test_notebook_worker_reports_archive_busy_not_auth_failure(
    tmp_path, monkeypatch, operation
):
    from ai_memory.archive_lock import archive_lock

    db = tmp_path / "archive.sqlite"
    with Store(db):
        pass
    monkeypatch.setenv("AI_MEMORY_PYTHON", sys.executable)
    backend = Backend(db)
    with archive_lock(db):
        result = await backend.call(operation, {})
    assert result["error"]["code"] == "archive_busy"


@pytest.mark.parametrize(
    ("payload", "exit_status", "accepted"),
    [
        ({"status": {"sync_status": "up_to_date"}}, 1, False),
        ({"status": {"sync_status": "pending"}}, 1, True),
        ({"status": {"sync_status": "pending"}, "blocked": [{"reason": "timeout"}]}, 1, True),
        ({"error": {"code": "network_error"}}, 1, True),
        ({"status": {"sync_status": "pending"}}, 130, False),
    ],
)
async def test_sync_worker_exit_cannot_be_reported_as_success(
    tmp_path, monkeypatch, payload, exit_status, accepted
):
    import json

    from mem_backend import BackendError

    actual_spawn = asyncio.create_subprocess_exec

    async def spawn(_python, *_args, **kwargs):
        return await actual_spawn(
            sys.executable,
            "-c",
            "import sys; print(sys.argv[1]); sys.exit(int(sys.argv[2]))",
            json.dumps(payload),
            str(exit_status),
            **kwargs,
        )

    monkeypatch.setenv("AI_MEMORY_PYTHON", sys.executable)
    monkeypatch.setattr(asyncio, "create_subprocess_exec", spawn)
    backend = Backend(tmp_path / "archive.sqlite")
    if accepted:
        assert await backend.call("sync") == payload
    else:
        with pytest.raises(BackendError):
            await backend.call("sync")


@pytest.mark.parametrize("enabled", [True, False])
def test_auto_sync_rejects_non_memory_database_without_mutation(tmp_path, enabled):
    from mem_backend import BackendError

    path = tmp_path / "unrelated.sqlite"
    with closing(sqlite3.connect(path)) as db, db:
        db.executescript("""
            PRAGMA user_version=3;
            CREATE TABLE conversations(id TEXT PRIMARY KEY);
            CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT);
            INSERT INTO settings VALUES('tui_auto_sync','"unrelated setting"');
            """)
    before = path.read_bytes()
    with pytest.raises(BackendError) as error:
        Backend(path).set_auto_sync(enabled)
    assert error.value.code == "archive_incompatible"
    assert path.read_bytes() == before
    assert list(tmp_path.iterdir()) == [path]


def test_auto_sync_admits_legacy_memory_without_migrating_it(tmp_path):
    from ai_memory.store import SCHEMA

    path = tmp_path / "archive.sqlite"
    with closing(sqlite3.connect(path)) as db, db:
        db.executescript(SCHEMA)
        schema = db.execute("SELECT * FROM sqlite_schema ORDER BY name").fetchall()
        journal_mode = db.execute("PRAGMA journal_mode").fetchone()[0]
    backend = Backend(path)
    for enabled, value in ((True, "true"), (False, "false")):
        backend.set_auto_sync(enabled)
        with closing(sqlite3.connect(path)) as db:
            assert db.execute("PRAGMA user_version").fetchone()[0] == 1
            assert db.execute("PRAGMA journal_mode").fetchone()[0] == journal_mode
            assert db.execute("SELECT * FROM sqlite_schema ORDER BY name").fetchall() == schema
            assert db.execute("SELECT * FROM settings").fetchall() == [("tui_auto_sync", value)]
