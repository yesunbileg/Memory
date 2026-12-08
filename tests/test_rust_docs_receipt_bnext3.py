"""Ordinary submitted-save admission with synthetic editor replies only."""
import json
import os
import shutil
import subprocess
from pathlib import Path
from unittest.mock import AsyncMock

import pytest

from ai_memory import notebook
from ai_memory.privacy import snapshot_sha256
from ai_memory.store import Store
from ai_memory.web_docs_journal import DocumentJournal
from ai_memory.web_docs_transport import DocsReconciliationRequired, DocsWebError, WebDocsTransport


@pytest.fixture
def native(tmp_path, monkeypatch):
    source = os.environ.get("BNEXT3_PROVIDER_BINARY") or notebook._inventory_binary()
    if source is None:
        pytest.skip("requires built provider adapter")
    binary = tmp_path / notebook._INVENTORY_HELPER
    shutil.copyfile(source, binary)
    binary.chmod(0o700)
    monkeypatch.setattr(notebook, "__file__", str(tmp_path / "notebook.py"))
    calls = []
    original = subprocess.run

    def dispatch(args, **kwargs):
        result = original(args, **kwargs)
        if args[-1] == "--provider-operation-v1":
            assert Path(args[0]) == binary
            packet = json.loads(kwargs["input"])
            assert packet["kind"] == "docs_receipt"
            assert set(packet["request"]) == {
                "previous", "bytes", "http", "transformed", "server_revision", "range",
            }
            assert b"synthetic-private" not in kwargs["input"]
            calls.append((packet["request"], result.stdout))
        return result

    monkeypatch.setattr(notebook.subprocess, "run", dispatch)
    return binary, calls


def receipt():
    return {
        "status": "submitted", "previous": 7, "bytes": 258,
        "ack": {"http": 200, "metadata": {
            "needsTransformOnClient": False, "serverRevision": 7,
            "unrelated": "synthetic-private",
        }, "revisionRanges": [[8, 8]]},
    }


@pytest.mark.parametrize("case, expected", [
    ("exact", "confirmed"), ("boolean", "uncertain"),
    ("float", "uncertain"), ("multiple", "uncertain"),
    ("wrong_range", "uncertain"), ("wrong_revision", "uncertain"),
    ("zero_bytes", "uncertain"), ("bad_http", "uncertain"),
    ("transform", "conflict"), ("bad_http_transform", "uncertain"),
    ("overflow", "uncertain"), ("last_exact", "confirmed"),
    ("missing_ack", "uncertain"),
])
async def test_ordinary_write_receipt(native, case, expected):
    _, calls = native
    result = receipt()
    ack = result["ack"]
    if case == "boolean":
        ack["revisionRanges"] = [[True, 8]]
    elif case == "float":
        ack["metadata"]["serverRevision"] = 7.0
    elif case == "multiple":
        ack["revisionRanges"].append([8, 8])
    elif case == "wrong_range":
        ack["revisionRanges"] = [[8, 9]]
    elif case == "wrong_revision":
        ack["metadata"]["serverRevision"] = 6
    elif case == "zero_bytes":
        result["bytes"] = 0
    elif case == "bad_http":
        ack["http"] = 300
    elif case in {"transform", "bad_http_transform"}:
        ack["metadata"]["needsTransformOnClient"] = True
        ack.pop("revisionRanges")
        if case == "bad_http_transform":
            ack["http"] = 500
    elif case in {"overflow", "last_exact"}:
        previous = (1 << 53) - (1 if case == "overflow" else 2)
        result["previous"] = ack["metadata"]["serverRevision"] = previous
        ack["revisionRanges"] = [[previous + 1, previous + 1]]
    elif case == "missing_ack":
        result.pop("ack")
    transport = WebDocsTransport()
    transport.call = AsyncMock(return_value=result)
    if expected == "confirmed":
        assert await transport.write("doc", "tx", "before", "after", [], recovering=False) == 258
    else:
        with pytest.raises(DocsWebError) as caught:
            await transport.write("doc", "tx", "before", "after", [], recovering=False)
        assert caught.value.code == f"docs_web_{expected}"
        assert not caught.value.definitely_not_sent
        if expected == "uncertain":
            assert caught.value.diagnostic == "save_ack_invalid"
    assert len(calls) == 1 and calls[0][1] == (expected + "\n").encode()
    assert transport.call.await_count == 1


@pytest.mark.parametrize("mode", ["bad_revision", "transformed", "helper_failure"])
async def test_pending_journal_retained_and_no_resend(native, tmp_path, mode):
    binary, calls = native
    before = "synthetic prior\n"
    after = "synthetic approved 🧭\n"
    result = receipt()
    if mode == "bad_revision":
        result["ack"]["revisionRanges"] = [[9, 9]]
    elif mode == "transformed":
        result["ack"]["metadata"]["needsTransformOnClient"] = True
    else:
        binary.write_bytes(b"#!/bin/sh\nexit 2\n")
    transport = WebDocsTransport()
    writes = []

    async def call(action, **payload):
        if action == "prepare":
            return {"status": "ready"}
        if action == "write":
            writes.append(payload)
            return result
        assert action == "check"
        return {"hash": snapshot_sha256(before), "revision": 7}

    transport.call = AsyncMock(side_effect=call)
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, transport, "doc")
        journal._save({"text": before})
        with pytest.raises(DocsWebError) as caught:
            await journal.sync(after)
        assert caught.value.code == (
            "docs_web_conflict" if mode == "transformed" else "docs_web_uncertain"
        )
        retained = journal._load()
        assert retained == {"text": before, "pending": {"id": writes[0]["transaction"], "text": after}}
        raw = store.connection.execute("SELECT value FROM checkpoints WHERE key=?", (journal.key,)).fetchone()[0]
        with pytest.raises(DocsReconciliationRequired) as held:
            await journal.sync(after)
        assert held.value.observation == "prior_revision"
        assert journal._load() == retained
        assert store.connection.execute("SELECT value FROM checkpoints WHERE key=?", (journal.key,)).fetchone()[0] == raw
    assert len(writes) == 1 and len(calls) == 1


async def test_source_only_exact_receipt(monkeypatch):
    monkeypatch.setattr(notebook, "_inventory_binary", lambda: None)
    transport = WebDocsTransport()
    good = receipt()
    bad = receipt()
    bad["ack"]["revisionRanges"] = [[9, 9]]
    transport.call = AsyncMock(side_effect=[good, bad])
    assert await transport.write("doc", "tx", "before", "after", [], recovering=False) == 258
    with pytest.raises(DocsWebError) as caught:
        await transport.write("doc", "tx", "before", "after", [], recovering=False)
    assert caught.value.code == "docs_web_uncertain"


@pytest.mark.parametrize("lost_receipt", [False, True])
async def test_journal_adoption_requires_exact_receipt_or_independent_read(native, tmp_path, lost_receipt):
    binary, calls = native
    before = "synthetic prior\n"
    after = "synthetic approved\n"
    transport = WebDocsTransport()
    writes = []
    reads = []
    result = receipt()
    if lost_receipt:
        binary.write_bytes(b"#!/bin/sh\nexit 2\n")

    async def call(action, **payload):
        if action == "prepare":
            return {"status": "ready"}
        if action == "write":
            writes.append(payload)
            return result
        if action == "close":
            return {}
        assert action == "check"
        reads.append(payload)
        return {"hash": snapshot_sha256(after), "revision": 8}

    transport.call = AsyncMock(side_effect=call)
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, transport, "doc")
        journal._save({"text": before})
        if lost_receipt:
            with pytest.raises(DocsWebError) as caught:
                await journal.sync(after)
            assert caught.value.code == "docs_web_uncertain"
            assert journal._load()["pending"]["text"] == after
            assert await journal.sync(after) == 0
            assert len(reads) == 1
        else:
            assert await journal.sync(after) == 258
            assert not reads
        assert journal._load() == {"text": after}
    assert len(writes) == len(calls) == 1
