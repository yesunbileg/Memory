import json
import os
import shutil
from pathlib import Path

import pytest
from test_store import conversation
from test_web_docs_sync import Docs, Notebook

from ai_memory import publication, rust_sync_inventory_journal
from ai_memory.notebook import NotebookLMError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs


@pytest.fixture
def journal_binary():
    value = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not value:
        pytest.skip("requires the built sync clock")
    return Path(value)


async def _multipart_fixture(tmp_path, monkeypatch):
    archive = tmp_path / "archive.sqlite"
    notebook, docs = Notebook(), Docs()
    chat = conversation(title="Synthetic private journal fixture")
    chat["messages"][0]["text"] = "Archived message with enough body text.\n" * 34
    monkeypatch.setattr("ai_memory.web_docs_journal.DOCS_LIMIT", 1170)
    with Store(archive) as store:
        store.ingest(chat)
        store.set_setting("notebook_id", "private-notebook")
        enable_web_docs(store, 8)
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "md", docs_client=docs
        )
        assert (await engine.run_once())["completed"] == 1
    sources = await notebook.list_sources()
    assert len(sources) == 2
    assert all(
        source.get("ready") is True and source.get("drive_document_id") for source in sources
    )
    return archive, notebook, docs, sources


@pytest.mark.parametrize("initial", [None, "done", "cleanup", "pending"])
async def test_native_inventory_journal_replays_same_table_bytes_as_portable(
    initial,
    tmp_path,
    monkeypatch,
    journal_binary,
):
    archive, notebook, docs, sources = await _multipart_fixture(tmp_path, monkeypatch)
    source_id = sources[0]["id"]
    secondary_id = sources[1]["id"]
    operations = list(notebook.operations)
    writes = list(docs.writes)
    native = tmp_path / "native.sqlite"
    shutil.copyfile(archive, native)
    monkeypatch.setattr(publication.time, "time", lambda: 1_756_303_408.193_887)
    calls = []
    original = rust_sync_inventory_journal._run_local_rust

    def instrument(argv, **kwargs):
        assert argv == [str(journal_binary), "--inventory-journal"]
        response = original(argv, **kwargs)
        calls.append((json.loads(kwargs["request"]), json.loads(response)))
        return response

    monkeypatch.setattr(rust_sync_inventory_journal, "_run_local_rust", instrument)
    sparse = [dict(source) for source in sources]
    del sparse[1]["drive_document_id"]

    def replay(path, binary):
        monkeypatch.setattr(publication, "inventory_journal_binary", lambda: binary)
        snapshots = []
        with Store(path) as store:
            db = store.connection
            with db:
                if initial is None:
                    db.execute("DELETE FROM sync_jobs")
                else:
                    db.execute("UPDATE sync_jobs SET stage=?,next_attempt=99", (initial,))
                db.execute("UPDATE segments SET state='open'")
            assert publication.observe_inventory(store, []) == set()
            stage, held_source = db.execute("SELECT stage,new_source_id FROM sync_jobs").fetchone()
            assert (stage, held_source) == ("missing", source_id)
            assert db.execute("SELECT state FROM segments").fetchone()[0] == "sealed"
            snapshots.append("\n".join(db.iterdump()).encode())

            assert publication.observe_inventory(store, sparse) == set()
            assert db.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "missing"
            snapshots.append("\n".join(db.iterdump()).encode())

            old_sha = db.execute(
                "SELECT sha256 FROM source_receipts WHERE source_id=?", (secondary_id,)
            ).fetchone()[0]
            with db:
                db.execute(
                    "UPDATE source_receipts SET sha256=? WHERE source_id=?",
                    ("0" * 64, secondary_id),
                )
            assert publication.observe_inventory(store, sources) == set()
            assert db.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "missing"
            snapshots.append("\n".join(db.iterdump()).encode())
            with db:
                db.execute(
                    "UPDATE source_receipts SET sha256=? WHERE source_id=?", (old_sha, secondary_id)
                )
            assert publication.observe_inventory(store, sources) == set()
            saved = db.execute("SELECT stage,next_attempt FROM sync_jobs").fetchone()
            if initial is None:
                assert saved is None
            else:
                assert tuple(saved) == (initial if initial != "pending" else "missing", 0)
            assert not db.execute(
                "SELECT 1 FROM checkpoints WHERE key LIKE 'remote-absence:%'"
            ).fetchone()
            snapshots.append("\n".join(db.iterdump()).encode())
        return snapshots

    assert replay(archive, None) == replay(native, journal_binary)
    assert calls[0][1]["absence_actions"] == [
        {None: 1, "done": 2, "cleanup": 3, "pending": 0}[initial],
        0,
    ]
    for request, response in calls:
        assert source_id not in repr((request, response))
        assert secondary_id not in repr((request, response))
    assert notebook.operations == operations
    assert docs.writes == writes


async def test_forged_native_omission_capture_rolls_back_all_updates(
    tmp_path,
    monkeypatch,
    journal_binary,
):
    archive, notebook, docs, _ = await _multipart_fixture(tmp_path, monkeypatch)
    operations, writes = list(notebook.operations), list(docs.writes)
    monkeypatch.setattr(publication, "inventory_journal_binary", lambda: journal_binary)
    monkeypatch.setattr(
        rust_sync_inventory_journal,
        "_run_local_rust",
        lambda *a, **k: b'{"version":1,"absence_actions":[3,0],"recovery_actions":[]}',
    )
    with Store(archive) as store:
        before = tuple(store.connection.iterdump())
        with pytest.raises(NotebookLMError, match="No inventory changes were applied"):
            publication.observe_inventory(store, [])
        assert tuple(store.connection.iterdump()) == before
        assert not store.connection.in_transaction
    assert notebook.operations == operations
    assert docs.writes == writes


async def test_custom_temp_trigger_keeps_portable_observation_order(tmp_path, monkeypatch):
    archive, _, _, sources = await _multipart_fixture(tmp_path, monkeypatch)
    monkeypatch.setattr(
        publication, "inventory_journal_binary", lambda: pytest.fail("changed trigger order")
    )
    with Store(archive) as store:
        db = store.connection
        db.executescript("""
        CREATE TEMP TABLE observed_journal(event TEXT);
        CREATE TEMP TRIGGER observe_receipt AFTER UPDATE ON source_receipts BEGIN
            INSERT INTO observed_journal VALUES('receipt:' || NEW.source_id);
        END;
        CREATE TEMP TRIGGER observe_job AFTER UPDATE ON sync_jobs BEGIN
            INSERT INTO observed_journal VALUES('job:' || NEW.stage);
        END;
        """)
        assert publication.observe_inventory(store, []) == set()
        assert [row[0] for row in db.execute("SELECT event FROM observed_journal")] == [
            f"receipt:{sources[0]['id']}",
            "job:missing",
            f"receipt:{sources[1]['id']}",
            "job:missing",
        ]
