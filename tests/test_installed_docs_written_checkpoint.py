import sqlite3

import pytest
from test_store import conversation
from test_web_docs_sync import Docs, Notebook

from ai_memory import rust_docs_written_checkpoint as writer
from ai_memory import rust_live_sync_clock
from ai_memory import rust_sync_checkpoint_wait as protocol
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs


@pytest.mark.parametrize("mode", ["exact", "editor_aba", "pre_begin_aba", "lost_ack"])
async def test_installed_owned_doc_written_hash_requires_exact_read(tmp_path, monkeypatch, mode):
    if not rust_live_sync_clock._binary().is_file():
        pytest.skip("requires installed paired wheel")
    path = tmp_path / "archive.sqlite"
    tmp_path.chmod(0o700)
    trace, launched, committed = [], [], []
    before_editor = False

    def read_state(db):
        return tuple(
            db.execute("SELECT written_hash,indexed_hash FROM google_docs_parts").fetchone()
        )

    def aba():
        other = sqlite3.connect(path)
        try:
            (old,) = other.execute("SELECT written_hash FROM google_docs_parts").fetchone()
            with other:
                other.execute("UPDATE google_docs_parts SET written_hash=NULL")
            with other:
                other.execute("UPDATE google_docs_parts SET written_hash=?", (old,))
        finally:
            other.close()

    class ObservedDocs(Docs):
        async def call(self, action, **payload):
            nonlocal before_editor
            result = await super().call(action, **payload)
            if action == "check" and before_editor:
                before_editor = False
                aba()
            return result

    docs, notebook = ObservedDocs(), Notebook()
    actual_runner, actual_recv = writer.run_generation_writer, protocol._recv

    def observe(*args):
        assert args[3] == "--finish-docs-written"
        launched.append(args[3])
        if mode == "pre_begin_aba":
            aba()

        def recv(fd, marker, timeout):
            received = actual_recv(fd, marker, timeout)
            if received:
                trace.append(marker)
            return received and not (mode == "lost_ack" and marker == b"K")

        with monkeypatch.context() as scoped:
            scoped.setattr(protocol, "_recv", recv)
            try:
                return actual_runner(*args)
            finally:
                committed.append(read_state(store.connection))

    monkeypatch.setattr(writer, "run_generation_writer", observe)
    capture = conversation(external_id="native-written-fixture")
    with Store(path) as store:
        store.set_setting("notebook_id", "fixture")
        store.ingest(capture)
        enable_web_docs(store, 8)
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "output", docs_client=docs
        )
        assert (await engine.run_once())["completed"] == 1
        old = read_state(store.connection)
        capture["messages"][0]["text"] += " synthetic next revision"
        store.ingest(capture)
        before_editor = mode == "editor_aba"
        result = await engine.run_once()
        assert len(docs.writes) == 2
        assert result["completed"] == int(mode == "exact")
        if mode == "editor_aba":
            assert not before_editor and not launched and not trace
            assert read_state(store.connection) == old
            return
        assert launched == ["--finish-docs-written"]
        assert (
            trace
            == {
                "exact": [b"P", b"K", b"A"],
                "pre_begin_aba": [b"P"],
                "lost_ack": [b"P", b"K"],
            }[mode]
        )
        if mode == "pre_begin_aba":
            assert committed == [old]
        else:
            assert committed[0][0] != old[0]
            assert committed[0][1] == old[1]  # This owner does not certify indexing.
        if mode != "exact":
            assert read_state(store.connection)[1] == old[1]


@pytest.mark.parametrize("mode", ["conflict", "uncertain", "editor_aba", "lost_ack"])
async def test_installed_post_index_docs_refusal_invalidates_only_exact_receipt(
    tmp_path, monkeypatch, mode
):
    if not rust_live_sync_clock._binary().is_file():
        pytest.skip("requires installed paired wheel")
    path = tmp_path / "archive.sqlite"
    tmp_path.chmod(0o700)
    armed = indexed = injected = False
    trace = []

    class RefusingDocs(Docs):
        async def call(self, action, **payload):
            nonlocal injected
            result = await super().call(action, **payload)
            if action == "check" and armed and indexed and not injected:
                injected = True
                if mode == "uncertain":
                    return {**result, "revision": None}
                if mode == "editor_aba":
                    with sqlite3.connect(path) as other:
                        (value,) = other.execute(
                            "SELECT value FROM settings WHERE key='notebook_id'"
                        ).fetchone()
                        with other:
                            other.execute("UPDATE settings SET value='aba' WHERE key='notebook_id'")
                        with other:
                            other.execute(
                                "UPDATE settings SET value=? WHERE key='notebook_id'", (value,)
                            )
                return {**result, "hash": "0" * 64}
            return result

    class IndexWitness(Notebook):
        async def refresh_document(self, *args, **kwargs):
            nonlocal indexed
            await super().refresh_document(*args, **kwargs)
            if armed:
                indexed = True

    docs, notebook = RefusingDocs(), IndexWitness()
    actual_runner, actual_recv = writer.run_generation_writer, protocol._recv

    def observe(*args):
        if not indexed:
            return actual_runner(*args)

        def recv(fd, marker, timeout):
            received = actual_recv(fd, marker, timeout)
            if received:
                trace.append(marker)
            return received and not (mode == "lost_ack" and marker == b"K")

        with monkeypatch.context() as scoped:
            scoped.setattr(protocol, "_recv", recv)
            return actual_runner(*args)

    monkeypatch.setattr(writer, "run_generation_writer", observe)
    capture = conversation(external_id="docs-refusal-fixture")
    with Store(path) as store:
        store.set_setting("notebook_id", "fixture")
        store.ingest(capture)
        enable_web_docs(store, 8)
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "output", docs_client=docs
        )
        assert (await engine.run_once())["completed"] == 1
        capture["messages"][0]["text"] += " synthetic next revision"
        store.ingest(capture)
        armed = True
        result = await engine.run_once()
        assert indexed and injected and len(docs.writes) == 2 and result["completed"] == 0
        hashes = tuple(
            store.connection.execute(
                "SELECT written_hash,indexed_hash FROM google_docs_parts"
            ).fetchone()
        )
        if mode == "editor_aba":
            assert hashes[0] is not None and hashes[0] == hashes[1]
            assert trace == []
        else:
            assert hashes == (None, None)
            assert trace == ([b"P", b"K"] if mode == "lost_ack" else [b"P", b"K", b"A"])
