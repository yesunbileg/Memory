import json
import os
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import make_retries_due
from test_web_docs_sync import Docs, Notebook

from ai_memory import rust_docs_confirm_write as writer
from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory.archive_lock import current_archive_lock_fd
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs


class Crash(BaseException):
    """Stop after an actual scoped Rust commit, before acknowledging it."""


@pytest.fixture
def native_writer(monkeypatch):
    value = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not value:
        pytest.skip("requires built sync clock")
    binary = Path(value)
    monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    return binary, writer._run_local_rust


@pytest.mark.parametrize(
    "fault",
    [
        "none",
        "lost_ack",
        "precommit",
        "postcommit",
        "journal_change",
        "binding_change",
        "notebook_change",
        "revision_change",
    ],
)
async def test_manual_docs_confirm_survives_restart_without_replaying_save_or_link(
    tmp_path,
    monkeypatch,
    native_writer,
    fault,
):
    binary, actual = native_writer
    calls = []
    path = tmp_path / "archive"
    out = tmp_path / "md"
    docs, notebook = Docs(), Notebook()
    docs.lose_ack = True
    job_key = "docs-web:document-0"
    initial_journal = None

    def invoke(argv, **kwargs):
        assert argv[:2] == [str(binary), "--confirm-docs-write"]
        fd = int(argv[2])
        assert kwargs["pass_fds"] == (fd,)
        assert kwargs["inherited_stdin"] == current_archive_lock_fd(path)
        packet = json.loads(os.pread(fd, 48 * 1024, 0))
        calls.append(packet)
        assert packet["document_id"] == "document-0"
        assert packet["remote_revision"] == 1
        assert len(docs.writes) == 1
        assert "Sensitive private fixture note" not in repr(packet)
        if len(calls) == 1:
            if fault == "precommit":
                raise _BridgeError("synthetic shutdown before commit")
            if fault == "journal_change":
                changed = json.loads(initial_journal)
                changed["pending"]["id"] = "different-held-id"
                with store.connection:
                    store.connection.execute(
                        "UPDATE checkpoints SET value=? WHERE key=?",
                        (json.dumps(changed, ensure_ascii=False), job_key),
                    )
            if fault == "binding_change":
                store.set_setting("docs_web_session", 9)
            if fault == "notebook_change":
                # A cooperating notebook switch cannot occur under the lock.
                # Inject raw drift on this disposable fixture to test the SQL fence.
                with store.connection:
                    store.connection.execute(
                        "UPDATE settings SET value=? WHERE key='notebook_id'",
                        (json.dumps("other-notebook"),),
                    )
            if fault == "revision_change":
                with store.connection:
                    store.connection.execute("UPDATE segments SET revision=revision+1")
        response = actual(argv, **kwargs)
        if len(calls) == 1 and fault in {
            "journal_change",
            "binding_change",
            "notebook_change",
            "revision_change",
        }:
            assert json.loads(response)["status"] == "conflict"
            return response
        assert json.loads(response)["status"] == "committed"
        saved = store.connection.execute(
            "SELECT value FROM checkpoints WHERE key=?", (job_key,)
        ).fetchone()[0]
        assert saved == json.dumps({"text": docs.documents["document-0"]}, ensure_ascii=False)
        if len(calls) == 1 and fault == "lost_ack":
            raise _BridgeError("synthetic native acknowledgment lost")
        if len(calls) == 1 and fault == "postcommit":
            raise Crash
        return response

    monkeypatch.setattr(writer, "_run_local_rust", invoke)
    with Store(path) as store:
        store.set_setting("notebook_id", "fixture-notebook")
        enable_web_docs(store, 8)
        chat = conversation(title="Sensitive private fixture note ᠮᠣᠩᠭᠣᠯ 🐎")
        store.ingest(chat)
        initial = await SyncEngine(
            store, SegmentBuilder(store), notebook, out, docs_client=docs
        ).run_once()
        assert initial["blocked"][0]["reason"] == "docs_web_uncertain"
        (initial_journal,) = store.connection.execute(
            "SELECT value FROM checkpoints WHERE key=?", (job_key,)
        ).fetchone()
        assert "pending" in json.loads(initial_journal)
        assert len(docs.writes) == 1
        assert not notebook.sources

    with Store(path, existing=True) as store:
        engine = SyncEngine(store, SegmentBuilder(store), notebook, out, docs_client=docs)
        if fault == "postcommit":
            with pytest.raises(Crash):
                await engine.run_once()
            assert not notebook.sources
        else:
            result = await engine.run_once()
            if fault in {"none", "lost_ack"}:
                assert result["completed"] == 1 and result["docs_web_write_payload_bytes"] == 0
            else:
                assert result["blocked"][0]["reason"] == "docs_web_reconciliation_required"
                assert result["blocked"][0]["observation"] == (
                    "read_unavailable" if fault == "precommit" else "journal_changed"
                )
                assert not notebook.sources
                current = store.connection.execute(
                    "SELECT value FROM checkpoints WHERE key=?", (job_key,)
                ).fetchone()[0]
                assert "pending" in json.loads(current)
                if fault == "journal_change":
                    with store.connection:
                        store.connection.execute(
                            "UPDATE checkpoints SET value=? WHERE key=?", (initial_journal, job_key)
                        )
                if fault == "binding_change":
                    store.set_setting("docs_web_session", "background")
                if fault == "notebook_change":
                    with store.connection:
                        store.connection.execute(
                            "UPDATE settings SET value=? WHERE key='notebook_id'",
                            (json.dumps("fixture-notebook"),),
                        )
                if fault == "revision_change":
                    with store.connection:
                        store.connection.execute("UPDATE segments SET revision=revision-1")
    with Store(path, existing=True) as store:
        make_retries_due(store)
        await SyncEngine(store, SegmentBuilder(store), notebook, out, docs_client=docs).run_once()
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"
        final = store.connection.execute(
            "SELECT value FROM checkpoints WHERE key=?", (job_key,)
        ).fetchone()[0]
        assert final == json.dumps({"text": docs.documents["document-0"]}, ensure_ascii=False)
    assert len(docs.documents) == len(docs.writes) == len(notebook.sources) == 1
    assert [action for action, _ in notebook.operations] == ["ready"]
    assert len(calls) == (
        2
        if fault
        in {"precommit", "journal_change", "binding_change", "notebook_change", "revision_change"}
        else 1
    )


async def test_docs_missing_positive_remote_witness_never_invokes_worker(
    tmp_path, monkeypatch, native_writer
):
    docs, notebook = Docs(), Notebook()
    docs.lose_ack = True
    monkeypatch.setattr(
        writer, "_run_local_rust", lambda *a, **k: pytest.fail("unproved remote save")
    )
    with Store(tmp_path / "archive") as store:
        store.set_setting("notebook_id", "fixture-notebook")
        enable_web_docs(store, 8)
        store.ingest(conversation())
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "out", docs_client=docs
        )
        assert (await engine.run_once())["blocked"][0]["reason"] == "docs_web_uncertain"
        docs.documents["document-0"] = "other unsaved changes"
        result = await engine.run_once()
        assert result["blocked"][0]["observation"] == "other_revision"
        assert len(docs.writes) == 1 and not notebook.sources


async def test_native_docs_confirmation_matches_portable_bytes_and_status(
    tmp_path, monkeypatch, native_writer
):
    _, actual = native_writer
    native = owner.rust_live_sync_clock
    traces = []
    replies = []
    frozen = 1_756_303_408.193_887

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(frozen, tz=tz)

    def observe(argv, **kwargs):
        response = actual(argv, **kwargs)
        replies.append(json.loads(response)["status"])
        return response

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: frozen)
    monkeypatch.setattr("ai_memory.web_docs_journal.uuid4", lambda: SimpleNamespace(hex="ab" * 16))
    monkeypatch.setattr(writer, "_run_local_rust", observe)
    for label, clock in (
        ("portable", SimpleNamespace(_binary=lambda: tmp_path / "not-installed")),
        ("native", native),
    ):
        monkeypatch.setattr(owner, "rust_live_sync_clock", clock)
        root = tmp_path / label
        root.mkdir(mode=0o700)
        docs, notebook = Docs(), Notebook()
        docs.lose_ack = True
        with Store(root / "archive") as store:
            store.set_setting("receipt_key", "bb" * 32)
            store.set_setting("archive_instance_id", "cc" * 16)
            store.set_setting("notebook_id", "fixture-notebook")
            enable_web_docs(store, 8)
            chat = conversation()
            chat["messages"][0]["text"] = 'Үүл 🏔 "quote", newline\n, slash \\, unicode\u2028.'
            store.ingest(chat)
            engine = SyncEngine(
                store, SegmentBuilder(store), notebook, root / "out", docs_client=docs
            )
            failed = await engine.run_once()
            complete = await engine.run_once()
            trace = "\n".join(store.connection.iterdump()).encode()
            traces.append((failed, complete, docs.writes, notebook.operations, trace))
    assert traces[0] == traces[1]
    assert replies == ["committed"]
