import json
import sqlite3

import pytest
from test_store import conversation
from test_web_docs_sync import Docs, Notebook

from ai_memory import rust_docs_repair_model as repair
from ai_memory import rust_live_sync_clock
from ai_memory import rust_sync_checkpoint_wait as protocol
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs


@pytest.mark.parametrize("mode", ["exact", "editor_aba", "external_aba", "lost_ack"])
async def test_installed_docs_revision_repairs_via_native_receipt(tmp_path, monkeypatch, mode):
    if not rust_live_sync_clock._binary().is_file():
        pytest.skip("requires installed paired wheel")
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"

    class ObservedDocs(Docs):
        interleave = False

        async def call(self, action, **payload):
            if action == "prepare" and self.interleave:
                self.interleave = False
                aba()
            return await super().call(action, **payload)

    docs, notebook = ObservedDocs(), Notebook()
    capture = conversation(external_id="synthetic-docs-managed")
    runner = repair.run_generation_writer
    actual_recv = protocol._recv
    launches, trace, reservations = [], [], []

    def aba():
        other = sqlite3.connect(path)
        try:
            (old,) = other.execute("SELECT indexed_hash FROM google_docs_parts").fetchone()
            with other:
                other.execute("UPDATE google_docs_parts SET indexed_hash=NULL")
            with other:
                other.execute("UPDATE google_docs_parts SET indexed_hash=?", (old,))
        finally:
            other.close()

    def observe(*args):
        assert args[3] == "--reserve-docs-repair-model"
        launches.append(args[3])
        if mode == "external_aba":
            aba()

        def recv(fd, expected, timeout):
            got = actual_recv(fd, expected, timeout)
            if got:
                trace.append(expected)
            return got and not (mode == "lost_ack" and expected == b"K")

        with monkeypatch.context() as scoped:
            scoped.setattr(protocol, "_recv", recv)
            try:
                return runner(*args)
            finally:
                part = store.connection.execute(
                    "SELECT indexed_hash,document_id FROM google_docs_parts"
                ).fetchone()
                receipt = store.connection.execute(
                    "SELECT value FROM checkpoints WHERE key=?", (f"docs-receipt:{part[1]}",)
                ).fetchone()
                reservations.append((part[0], json.loads(receipt[0]) if receipt else None))

    monkeypatch.setattr(repair, "run_generation_writer", observe)
    with Store(path) as store:
        store.set_setting("notebook_id", "fixture")
        store.ingest(capture)
        enable_web_docs(store, 8)
        engine = SyncEngine(
            store, SegmentBuilder(store), notebook, tmp_path / "output", docs_client=docs
        )
        assert (await engine.run_once())["completed"] == 1
        (document,) = docs.documents
        old_index = store.connection.execute(
            "SELECT indexed_hash FROM google_docs_parts"
        ).fetchone()[0]
        docs.documents[document] += " remote-only divergence"
        capture["messages"][0]["text"] += " local next revision"
        store.ingest(capture)
        docs.interleave = mode == "editor_aba"
        result = await engine.run_once()
        if mode == "editor_aba":
            assert not docs.interleave and not launches and not trace
            assert (
                store.connection.execute("SELECT indexed_hash FROM google_docs_parts").fetchone()[0]
                == old_index
            )
            assert not store.connection.execute(
                "SELECT 1 FROM checkpoints WHERE key=?", (f"docs-receipt:{document}",)
            ).fetchone()
            assert result["completed"] == 0
            assert len(docs.writes) == 1
            return
        assert launches == ["--reserve-docs-repair-model"]
        assert (
            trace
            == {
                "exact": [b"P", b"K", b"A"],
                "external_aba": [b"P"],
                "lost_ack": [b"P", b"K"],
            }[mode]
        )
        index, receipt = reservations[0]
        if mode == "external_aba":
            assert index == old_index and receipt is None
        else:
            assert index is None and receipt["pending"] is True
        assert result["completed"] == int(mode == "exact")
        assert len(docs.writes) == (2 if mode == "exact" else 1)
