import json
import os
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import make_retries_due
from test_web_docs_sync import Docs, Notebook

from ai_memory import rust_docs_claim_pending as writer
from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory.archive_lock import current_archive_lock_fd
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs


class Crash(BaseException):
    """Stop after an actual pending WAL commit and before any provider send."""


@pytest.fixture
def native_writer(monkeypatch):
    value = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not value:
        pytest.skip("requires the built sync clock")
    binary = Path(value)
    monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    return binary, writer._run_local_rust


@pytest.mark.parametrize(
    "fault",
    [
        "none",
        "worker_ack_lost",
        "before_commit",
        "after_commit_death",
        "provider_ack_lost",
        "outbound_drift",
        "journal_drift",
    ],
)
async def test_actual_docs_sync_cannot_send_before_exact_owned_pending_claim(
    fault,
    tmp_path,
    monkeypatch,
    native_writer,
):
    binary, actual = native_writer
    archive = tmp_path / "archive"
    out = tmp_path / "out"
    key = "docs-web:document-0"
    calls = []
    events = []

    class OrderedDocs(Docs):
        async def write(self, doc, transaction, before, after, commands, *, recovering):
            saved = store.connection.execute(
                "SELECT value FROM checkpoints WHERE key=?", (key,)
            ).fetchone()
            assert saved is not None and json.loads(saved[0])["pending"]["id"] == transaction
            assert events[-1] == "rust-commit"
            events.append("remote-write")
            return await super().write(
                doc, transaction, before, after, commands, recovering=recovering
            )

    docs, notebook = OrderedDocs(), Notebook()
    docs.lose_ack = fault == "provider_ack_lost"
    original = None

    def child(argv, **kwargs):
        assert argv[:2] == [str(binary), "--claim-docs-pending"]
        fd = int(argv[2])
        assert kwargs["pass_fds"] == (fd,)
        assert kwargs["inherited_stdin"] == current_archive_lock_fd(archive)
        packet = json.loads(os.pread(fd, 48 * 1024, 0))
        assert packet["document_id"] == "document-0"
        assert docs.writes == []
        calls.append(packet)
        if len(calls) == 1:
            if fault == "before_commit":
                raise _BridgeError("synthetic precommit process death")
            if fault == "outbound_drift":
                nonlocal original
                original = store.connection.execute(
                    "SELECT snapshot FROM outbound_revisions"
                ).fetchone()[0]
                with store.connection:
                    store.connection.execute("UPDATE outbound_revisions SET snapshot=X'00'")
            if fault == "journal_drift":
                with store.connection:
                    store.connection.execute(
                        "INSERT INTO checkpoints VALUES(?,?)", (key, '{"text": "different"}')
                    )
        response = actual(argv, **kwargs)
        if len(calls) == 1 and fault in {"outbound_drift", "journal_drift"}:
            assert json.loads(response)["status"] == "conflict"
            return response
        assert json.loads(response)["status"] == "committed"
        events.append("rust-commit")
        if len(calls) == 1 and fault == "worker_ack_lost":
            raise _BridgeError("synthetic dropped acknowledgment after commit")
        if len(calls) == 1 and fault == "after_commit_death":
            raise Crash
        return response

    monkeypatch.setattr(writer, "_run_local_rust", child)
    with Store(archive) as store:
        store.set_setting("notebook_id", "fixture")
        enable_web_docs(store, 8)
        store.ingest(conversation(title="Mongol 🐎"))
        engine = SyncEngine(store, SegmentBuilder(store), notebook, out, docs_client=docs)
        if fault == "after_commit_death":
            with pytest.raises(Crash):
                await engine.run_once()
            assert not docs.writes
        else:
            result = await engine.run_once()
            if fault in {"none", "worker_ack_lost"}:
                assert result["completed"] == 1
            elif fault == "provider_ack_lost":
                assert result["blocked"][0]["reason"] == "docs_web_uncertain"
            else:
                assert result["blocked"][0]["reason"] == "docs_web_reconciliation_required"
                assert not docs.writes and not notebook.sources
        if fault == "outbound_drift":
            with store.connection:
                store.connection.execute("UPDATE outbound_revisions SET snapshot=?", (original,))
        if fault == "journal_drift":
            with store.connection:
                store.connection.execute("DELETE FROM checkpoints WHERE key=?", (key,))

    with Store(archive, existing=True) as store:
        make_retries_due(store)
        engine = SyncEngine(store, SegmentBuilder(store), notebook, out, docs_client=docs)
        result = await engine.run_once()
        if fault == "after_commit_death":
            assert result["blocked"][0]["observation"] == "prior_revision"
            assert not docs.writes and not notebook.sources
            # Independently observe the exact pending result without the agent
            # rebroadcasting the packet, then finish the publication.
            held = json.loads(
                store.connection.execute(
                    "SELECT value FROM checkpoints WHERE key=?", (key,)
                ).fetchone()[0]
            )
            docs.documents["document-0"] = held["pending"]["text"]
            assert (await engine.run_once())["completed"] == 1
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"
    assert len(notebook.sources) == 1
    assert len(docs.writes) == int(fault != "after_commit_death")
    assert len(calls) == (2 if fault in {"before_commit", "outbound_drift", "journal_drift"} else 1)
    assert [action for action, _ in notebook.operations] == ["ready"]


async def test_large_docs_packet_uses_exact_portable_path(tmp_path, monkeypatch, native_writer):
    docs, notebook = Docs(), Notebook()
    monkeypatch.setattr(writer, "_run_local_rust", lambda *a, **k: pytest.fail("oversized wire"))
    with Store(tmp_path / "archive") as store:
        store.set_setting("notebook_id", "fixture")
        enable_web_docs(store, 8)
        chat = conversation()
        chat["messages"][0]["text"] = "ordinary document line\n" * 2300
        store.ingest(chat)
        result = await SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "out", docs_client=docs
        ).run_once()
        assert result["completed"] == 1 and len(docs.writes) == 1


async def test_native_pending_journal_bytes_match_portable_even_when_ack_is_lost(
    tmp_path,
    monkeypatch,
    native_writer,
):
    _, actual = native_writer
    binary = owner.rust_live_sync_clock
    results = []
    commits = []
    now = 1_756_303_408.193_887

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(now, tz=tz)

    def observe(argv, **kwargs):
        response = actual(argv, **kwargs)
        commits.append(json.loads(response)["status"])
        return response

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: now)
    monkeypatch.setattr("ai_memory.web_docs_journal.uuid4", lambda: SimpleNamespace(hex="ab" * 16))
    monkeypatch.setattr(writer, "_run_local_rust", observe)
    for label, state in (
        ("portable", SimpleNamespace(_binary=lambda: tmp_path / "missing")),
        ("native", binary),
    ):
        monkeypatch.setattr(owner, "rust_live_sync_clock", state)
        root = tmp_path / label
        root.mkdir(mode=0o700)
        docs, notebook = Docs(), Notebook()
        docs.lose_ack = True
        with Store(root / "archive") as store:
            store.set_setting("receipt_key", "bb" * 32)
            store.set_setting("archive_instance_id", "cc" * 16)
            store.set_setting("notebook_id", "fixture")
            enable_web_docs(store, 8)
            chat = conversation()
            chat["messages"][0]["text"] = 'Үүл 🏔 "quote"\nslash \\ end\u2028.'
            store.ingest(chat)
            engine = SyncEngine(
                store, SegmentBuilder(store), notebook, root / "out", docs_client=docs
            )
            first = await engine.run_once()
            before = "\n".join(store.connection.iterdump()).encode()
            second = await engine.run_once()
            after = "\n".join(store.connection.iterdump()).encode()
            results.append((first, before, second, after, docs.writes, notebook.operations))
    assert results[0] == results[1]
    assert commits == ["committed"]
