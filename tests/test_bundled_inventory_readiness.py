"""Replay normal existing-source observation without live services."""

import os
from itertools import product
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_web_docs_sync import Docs, Notebook

from ai_memory import rust_sync_inventory
from ai_memory.notebook import NotebookLMError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs


def install_fixture(monkeypatch, binary):
    monkeypatch.setattr(
        rust_sync_inventory, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary)
    )


def native_binary():
    path = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not path:
        pytest.skip("requires a built sync clock")
    return Path(path)


def test_native_inventory_matches_all_two_part_readiness_cases(monkeypatch):
    install_fixture(monkeypatch, native_binary())
    statuses = {
        (None, 0): (0, False),
        (False, 0): (1, False),
        (False, 1): (1, False),
        (False, 2): (0, False),
        (True, 0): (2, True),
        (True, 1): (2, False),
        (True, 2): (0, False),
    }
    pairs = list(product(statuses, repeat=2))
    facts = [observation for pair in pairs for observation in pair]
    groups = [[i, i + 1] for i in range(0, len(facts), 2)]
    assert rust_sync_inventory.classify_inventory(facts, groups) == (
        [statuses[fact][0] for fact in facts],
        [statuses[left][1] and statuses[right][1] for left, right in pairs],
    )


@pytest.mark.parametrize(
    "mode", ["portable", "native", "invalid", "forged", "false_missing", "false_hold"]
)
async def test_manual_multipart_inventory_does_not_clear_hold_without_every_link(
    mode, tmp_path, monkeypatch
):
    class CountedInventory(Notebook):
        calls = 0

        async def list_sources(self):
            self.calls += 1
            return await super().list_sources()

    notebook, docs = CountedInventory(), Docs()
    path = tmp_path / "archive.sqlite"
    fixtures = tmp_path / "markdown"
    data = conversation(title="Synthetic private fixture")
    data["messages"][0]["text"] = "Archived message with enough body text.\n" * 34
    monkeypatch.setattr("ai_memory.web_docs_journal.DOCS_LIMIT", 1170)
    with Store(path) as store:
        store.ingest(data)
        store.set_setting("notebook_id", "private-notebook")
        enable_web_docs(store, 8)
        engine = SyncEngine(store, SegmentBuilder(store), notebook, fixtures, docs_client=docs)
        assert (await engine.run_once())["completed"] == 1

    assert len(notebook.sources) == 2
    primary, secondary = list(notebook.sources)
    document_id = notebook.sources[secondary]["drive_document_id"]
    if mode == "native":
        binary = native_binary()
    else:
        binary = tmp_path / "clock"
        if mode != "portable":
            reply = {
                "invalid": '{"version":2,"states":[2,2],"recover":[true]}',
                "forged": '{"version":1,"states":[2,2],"recover":[true]}',
                "false_missing": '{"version":1,"states":[0,0],"recover":[false]}',
                "false_hold": '{"version":1,"states":[2,2],"recover":[false]}',
            }[mode]
            binary.write_text(
                "#!/bin/sh\n"
                '[ "$1" = --inventory-readiness ] || exit 1\n'
                "cat >/dev/null\n"
                f"printf '%s\\n' '{reply}'\n"
            )
            binary.chmod(0o700)
    install_fixture(monkeypatch, binary)
    if mode != "false_hold":
        notebook.sources[secondary]["drive_document_id"] = "wrong-document"
    remote_calls = notebook.calls
    operations = list(notebook.operations)
    writes = list(docs.writes)
    with Store(path, existing=True) as store:
        engine = SyncEngine(store, SegmentBuilder(store), notebook, fixtures, docs_client=docs)
        calls = []
        run_child = rust_sync_inventory._run_local_rust

        def record(argv, **kwargs):
            assert argv == [str(binary), "--inventory-readiness"]
            calls.append(kwargs["request"])
            return run_child(argv, **kwargs)

        monkeypatch.setattr(rust_sync_inventory, "_run_local_rust", record)

        def sql_state():
            return tuple(
                [tuple(row) for row in store.connection.execute(f"SELECT * FROM {table}")]
                for table in ("source_receipts", "sync_jobs", "checkpoints", "segments")
            )

        if mode not in {"portable", "native"}:
            before = sql_state()
            with pytest.raises(NotebookLMError, match="No inventory changes were applied"):
                await engine._reconcile_mapped_sources()
            assert sql_state() == before
            assert not store.connection.in_transaction
            assert notebook.calls == remote_calls + 1
        else:
            for observed, expected in [
                ("mismatch", "missing"),
                ("sparse", "missing"),
                ("matched", "done"),
            ]:
                if observed == "sparse":
                    del notebook.sources[secondary]["drive_document_id"]
                elif observed == "matched":
                    notebook.sources[secondary]["drive_document_id"] = document_id
                assert await engine._reconcile_mapped_sources() == []
                stage = store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0]
                assert stage == expected
                receipts = dict(
                    store.connection.execute("SELECT source_id,remote_state FROM source_receipts")
                )
                assert receipts == {
                    primary: "ready",
                    secondary: "missing" if observed == "mismatch" else "ready",
                }
                assert bool(
                    store.connection.execute(
                        "SELECT 1 FROM checkpoints WHERE key LIKE 'remote-absence:%'"
                    ).fetchone()
                ) == (expected == "missing")
            assert notebook.calls == remote_calls + 3

    assert notebook.operations == operations
    assert docs.writes == writes
    assert calls == (
        [
            b'{"version":1,"facts":[[true,0],[true,2]],"groups":[[0,1]]}',
            b'{"version":1,"facts":[[true,0],[true,1]],"groups":[[0,1]]}',
            b'{"version":1,"facts":[[true,0],[true,0]],"groups":[[0,1]]}',
        ]
        if mode == "native"
        else [b'{"version":1,"facts":[[true,0],[true,0]],"groups":[[0,1]]}']
        if mode == "false_hold"
        else [b'{"version":1,"facts":[[true,0],[true,2]],"groups":[[0,1]]}']
        if mode in {"invalid", "forged", "false_missing"}
        else []
    )
