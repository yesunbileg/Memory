import json
import os
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import make_retries_due
from test_web_docs_sync import Docs, Notebook

from ai_memory import rust_docs_finish_link as writer
from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory.archive_lock import current_archive_lock_fd
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs


class Crash(BaseException):
    """Simulate process death after a real Rust binding commit."""


@pytest.fixture
def link_clock(monkeypatch):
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
        "lost_worker_ack",
        "before_commit",
        "after_commit_crash",
        "remote_ack_lost",
        "wrong_drive_identity",
        "changed_body_hash",
        "prior_discovered",
    ],
)
async def test_docs_link_finalizer_preserves_exactly_once_and_provider_identity(
    fault,
    tmp_path,
    monkeypatch,
    link_clock,
):
    binary, actual = link_clock
    root = tmp_path
    archive = root / "archive"
    calls = []
    adds = []
    request_key = "docs-link-result:SEG-001:0"
    remembered_hash = None
    docs = Docs()

    class ObservedNotebook(Notebook):
        async def add_document(self, doc, title):
            sid = await super().add_document(doc, title)
            adds.append((doc, sid))
            if fault == "remote_ack_lost":
                raise TimeoutError("synthetic link result lost")
            if fault == "wrong_drive_identity":
                self.sources[sid]["drive_document_id"] = "unrelated-document"
            if fault == "prior_discovered":
                with store.connection:
                    store.connection.execute(
                        "INSERT INTO checkpoints VALUES(?, 'discovered')",
                        (f"docs-link-ownership:{sid}",),
                    )
            return sid

    notebook = ObservedNotebook()

    def invoke(argv, **kwargs):
        assert argv[:2] == [str(binary), "--finish-docs-link"]
        fd = int(argv[2])
        assert kwargs["pass_fds"] == (fd,)
        assert kwargs["inherited_stdin"] == current_archive_lock_fd(archive)
        packet = json.loads(os.pread(fd, 48 * 1024, 0))
        sid = packet["source_id"]
        assert notebook.sources[sid]["drive_document_id"] == packet["document_id"]
        calls.append(packet)
        assert len(adds) == 1
        row = store.connection.execute("SELECT source_id,linking FROM google_docs_parts").fetchone()
        assert tuple(row) == (None, 1)
        if len(calls) == 1:
            if fault == "before_commit":
                raise _BridgeError("synthetic interruption before WAL commit")
            if fault == "changed_body_hash":
                nonlocal remembered_hash
                remembered_hash = packet["written_hash"]
                with store.connection:
                    store.connection.execute(
                        "UPDATE google_docs_parts SET written_hash=?", ("0" * 64,)
                    )
        result = actual(argv, **kwargs)
        if len(calls) == 1 and fault == "changed_body_hash":
            assert json.loads(result)["status"] == "conflict"
            return result
        assert json.loads(result)["status"] == "committed"
        db = store.connection
        assert db.execute("SELECT source_id,linking FROM google_docs_parts").fetchone()[:] == (
            sid,
            0,
        )
        assert not db.execute("SELECT 1 FROM checkpoints WHERE key=?", (request_key,)).fetchone()
        if len(calls) == 1 and fault == "lost_worker_ack":
            raise _BridgeError("synthetic native ACK loss after WAL commit")
        if len(calls) == 1 and fault == "after_commit_crash":
            raise Crash
        return result

    monkeypatch.setattr(writer, "_run_local_rust", invoke)
    with Store(archive) as store:
        store.set_setting("notebook_id", "fixture-notebook")
        store.ingest(conversation())
        enable_web_docs(store, 8)
        engine = SyncEngine(store, SegmentBuilder(store), notebook, root / "out", docs_client=docs)
        if fault == "after_commit_crash":
            with pytest.raises(Crash):
                await engine.run_once()
        else:
            result = await engine.run_once()
            if fault in {"none", "lost_worker_ack", "remote_ack_lost", "prior_discovered"}:
                assert result["completed"] == 1
            else:
                assert result["blocked"][0]["reason"] == "docs_web_link_uncertain"
        doc, sid = adds[0]
        if fault == "wrong_drive_identity":
            assert not calls
            notebook.sources[sid]["drive_document_id"] = doc
        if fault == "changed_body_hash":
            with store.connection:
                store.connection.execute(
                    "UPDATE google_docs_parts SET written_hash=?", (remembered_hash,)
                )
        if fault in {"wrong_drive_identity", "changed_body_hash", "before_commit"}:
            assert store.connection.execute(
                "SELECT source_id,linking FROM google_docs_parts"
            ).fetchone()[:] == (
                None,
                1,
            )
            assert json.loads(
                store.connection.execute(
                    "SELECT value FROM checkpoints WHERE key=?", (request_key,)
                ).fetchone()[0]
            ) == [doc, sid]

    with Store(archive, existing=True) as store:
        make_retries_due(store)
        await SyncEngine(
            store, SegmentBuilder(store), notebook, root / "out", docs_client=docs
        ).run_once()
        db = store.connection
        assert db.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"
        provenance = db.execute(
            "SELECT value FROM checkpoints WHERE key=?", (f"docs-link-ownership:{sid}",)
        ).fetchone()[0]
        assert provenance == (
            "discovered" if fault in {"remote_ack_lost", "prior_discovered"} else "created"
        )
        assert bool(
            db.execute("SELECT 1 FROM registered_sources WHERE source_id=?", (sid,)).fetchone()
        ) is (fault != "remote_ack_lost")
    assert len(adds) == len(docs.writes) == 1
    assert len(calls) == (2 if fault in {"before_commit", "changed_body_hash"} else 1)
    assert [entry[0] for entry in notebook.operations] == ["ready"]


async def test_native_link_finalization_matches_portable_journal_bytes_and_effects(
    tmp_path,
    monkeypatch,
    link_clock,
):
    _, actual = link_clock
    installed = owner.rust_live_sync_clock
    results = []
    proofs = []
    frozen = 1_756_303_408.193_887

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(frozen, tz=tz)

    def record(argv, **kwargs):
        output = actual(argv, **kwargs)
        proofs.append(json.loads(output)["status"])
        return output

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: frozen)
    monkeypatch.setattr("ai_memory.web_docs_journal.uuid4", lambda: SimpleNamespace(hex="ab" * 16))
    monkeypatch.setattr(writer, "_run_local_rust", record)
    for label, clock in (
        ("legacy", SimpleNamespace(_binary=lambda: tmp_path / "missing")),
        ("rust", installed),
    ):
        monkeypatch.setattr(owner, "rust_live_sync_clock", clock)
        root = tmp_path / label
        root.mkdir(mode=0o700)
        with Store(root / "archive") as store:
            store.set_setting("archive_instance_id", "bb" * 16)
            store.set_setting("receipt_key", "aa" * 32)
            store.set_setting("notebook_id", "fixture")
            store.ingest(conversation())
            enable_web_docs(store, 8)
            docs, nb = Docs(), Notebook()
            outcome = await SyncEngine(
                store, SegmentBuilder(store), nb, root / "out", docs_client=docs
            ).run_once()
            results.append(
                (outcome, tuple(store.connection.iterdump()), docs.writes, nb.operations)
            )
    assert results[0] == results[1]
    assert proofs == ["committed"]
