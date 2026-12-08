"""Exercise the normal repair loop using a real native policy and synthetic editor."""
import json
import os
import shutil
import subprocess
from pathlib import Path
from unittest.mock import AsyncMock, Mock

import pytest

from ai_memory import notebook
from ai_memory.privacy import snapshot_sha256
from ai_memory.store import Store
from ai_memory.web_docs_journal import DocumentJournal
from ai_memory.web_docs_transport import DocsReconciliationRequired, DocsWebError

BEFORE = "synthetic previous text"
AFTER = "synthetic approved text 🧭"
DOC = "synthetic-doc"
PAIR = {"before": snapshot_sha256(BEFORE), "after": snapshot_sha256(AFTER)}
LEGACY = {"text": BEFORE, "repair": True}
FRESH = {**LEGACY, "repair_pending": None}
RETAINED = {**LEGACY, "repair_pending": PAIR}


@pytest.fixture
def native(tmp_path, monkeypatch):
    source = os.environ.get("BNEXT2_PROVIDER_BINARY") or notebook._inventory_binary()
    if source is None:
        pytest.skip("requires the bundled provider adapter or built test executable")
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
            request = json.loads(kwargs["input"])
            assert set(request) == {"kind", "request"}
            assert request["kind"] == "docs_repair"
            facts = request["request"]
            assert set(facts) == {"repair_present", "pending_present", "candidate"}
            assert type(facts["repair_present"]) is bool
            assert type(facts["pending_present"]) is bool
            assert facts["candidate"] in {"absent", "null", "hash_pair", "invalid"}
            calls.append((facts, result.stdout))
        return result

    monkeypatch.setattr(notebook.subprocess, "run", dispatch)
    return binary, calls


def editor_for(text):
    editor = Mock()
    editor.read_repair_base = AsyncMock(return_value={
        "text": text, "hash": snapshot_sha256(text), "revision": 3,
    })
    editor.call = AsyncMock()
    editor.write = AsyncMock(side_effect=AssertionError("no replay"))
    return editor


@pytest.mark.parametrize("record,route,expected", [
    (FRESH, b"fresh\n", "docs_web_uncertain"),
    (LEGACY, b"legacy\n", "docs_web_reconciliation_required"),
    (RETAINED, b"retained\n", "docs_web_reconciliation_required"),
])
async def test_read_failure_preserves_existing_proof_mode(native, tmp_path, record, route, expected):
    _, calls = native
    editor = editor_for(BEFORE)
    editor.read_repair_base.side_effect = DocsWebError("docs_web_uncertain")
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, editor, DOC)
        journal._save(record)
        with pytest.raises(DocsWebError) as caught:
            await journal.sync_mirror(AFTER)
        assert caught.value.code == expected
        assert journal._load() == record
    assert len(calls) == 1 and calls[0][1] == route
    editor.read_repair_base.assert_awaited_once_with(DOC)
    editor.call.assert_not_awaited()
    editor.write.assert_not_awaited()


@pytest.mark.parametrize("text,observation", [
    (BEFORE, "prior_revision"), ("synthetic unrelated", "other_revision"),
    (AFTER, None),
])
async def test_retained_save_needs_exact_candidate_proof(native, tmp_path, text, observation):
    _, calls = native
    editor = editor_for(text)
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, editor, DOC)
        journal._save(RETAINED)
        if observation:
            with pytest.raises(DocsReconciliationRequired) as caught:
                await journal.sync_mirror(AFTER)
            assert caught.value.observation == observation
            assert journal._load() == RETAINED
            editor.call.assert_not_awaited()
        else:
            assert await journal.sync_mirror(AFTER) == 0
            assert journal._load() == {"text": AFTER}
            editor.call.assert_awaited_once_with("close", id=DOC)
    assert len(calls) == 1 and calls[0][1] == b"retained\n"
    editor.read_repair_base.assert_awaited_once_with(DOC)
    editor.write.assert_not_awaited()


@pytest.mark.parametrize("record", [
    {**LEGACY, "repair_pending": {}},
    {**LEGACY, "repair_pending": {"before": "bad", "after": PAIR["after"]}},
    {**LEGACY, "repair_pending": False},
    {**RETAINED, "pending": {"id": "synthetic-packet", "text": AFTER}},
])
async def test_invalid_or_overlapping_journal_holds_before_read(native, tmp_path, record):
    _, calls = native
    editor = editor_for(AFTER)
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, editor, DOC)
        journal._save(record)
        with pytest.raises(DocsReconciliationRequired) as caught:
            await journal.sync_mirror(AFTER)
        assert caught.value.observation == "read_unavailable"
        assert journal._load() == record
    assert len(calls) == 1 and calls[0][1] == b"hold\n"
    assert editor.mock_calls == []


async def test_legacy_exact_target_only(native, tmp_path):
    _, calls = native
    editor = editor_for(BEFORE)
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, editor, DOC)
        journal._save(LEGACY)
        with pytest.raises(DocsReconciliationRequired) as caught:
            await journal.sync_mirror(AFTER)
        assert caught.value.observation == "other_revision"
        assert journal._load() == LEGACY
        editor.read_repair_base.return_value = {
            "text": AFTER, "hash": PAIR["after"], "revision": 4,
        }
        assert await journal.sync_mirror(AFTER) == 0
        assert journal._load() == {"text": AFTER}
    assert [reply for _, reply in calls] == [b"legacy\n", b"legacy\n"]
    editor.write.assert_not_awaited()


async def test_missing_helper_retains_legacy_proof(native, tmp_path):
    binary, calls = native
    binary.unlink()
    editor = editor_for(BEFORE)
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, editor, DOC)
        journal._save(RETAINED)
        with pytest.raises(DocsReconciliationRequired) as caught:
            await journal.sync_mirror(AFTER)
        assert caught.value.observation == "prior_revision"
        assert journal._load() == RETAINED
    assert not calls
    editor.write.assert_not_awaited()


async def test_failed_helper_holds_without_editor(native, tmp_path, monkeypatch):
    editor = editor_for(AFTER)
    failed = Mock(return_value=subprocess.CompletedProcess([], 2, b"", b""))
    monkeypatch.setattr(notebook.subprocess, "run", failed)
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, editor, DOC)
        journal._save(RETAINED)
        with pytest.raises(DocsReconciliationRequired) as caught:
            await journal.sync_mirror(AFTER)
        assert caught.value.observation == "read_unavailable"
        assert journal._load() == RETAINED
    failed.assert_called_once()
    assert editor.mock_calls == []
