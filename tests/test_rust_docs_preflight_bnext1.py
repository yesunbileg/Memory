"""Ordinary multipart journal preflight with real local policy and mock editor."""

import json
import os
import shutil
import subprocess
from pathlib import Path
from unittest.mock import AsyncMock, Mock

import pytest

from ai_memory import notebook
from ai_memory.privacy import SensitiveData, snapshot_sha256
from ai_memory.store import Store
from ai_memory.web_docs_journal import DocumentJournal
from ai_memory.web_docs_publication import DocsPublisher, enable_web_docs
from ai_memory.web_docs_transport import DocsReconciliationRequired

BEFORE = "synthetic previous model"
AFTER = "synthetic retained model 🧭"
DOCUMENT = "synthetic-document"
PENDING = {"id": "synthetic-packet", "text": AFTER}
REPAIR = {"before": snapshot_sha256(BEFORE), "after": snapshot_sha256(AFTER)}


@pytest.fixture
def native(tmp_path, monkeypatch):
    source = os.environ.get("BNEXT1_PROVIDER_BINARY") or notebook._inventory_binary()
    if source is None:
        pytest.skip("requires the bundled provider adapter or built test executable")
    binary = tmp_path / notebook._INVENTORY_HELPER
    shutil.copyfile(source, binary)
    binary.chmod(0o700)
    monkeypatch.setattr(notebook, "__file__", str(tmp_path / "notebook.py"))
    calls = []
    original = subprocess.run

    def dispatch(args, **kwargs):
        reply = original(args, **kwargs)
        if args[-1] == "--provider-operation-v1":
            assert Path(args[0]) == binary
            request = json.loads(kwargs["input"])
            assert request["kind"] == "docs_preflight"
            assert set(request) == {"kind", "request"}
            assert set(request["request"]) == {
                "pending_present", "repair_pending_present",
                "repair_pending_truthy", "repair_present",
            }
            assert all(type(value) is bool for value in request["request"].values())
            calls.append((request, reply.stdout))
        return reply

    monkeypatch.setattr(notebook.subprocess, "run", dispatch)
    return binary, calls


@pytest.mark.parametrize(
    "record,route,observation,read_count",
    [
        ({"text": BEFORE}, b"noop\n", None, 0),
        ({"text": BEFORE, "repair": True, "repair_pending": None}, b"noop\n", None, 0),
        ({"text": BEFORE, "repair": True}, b"hold\n", "read_unavailable", 0),
        ({"text": BEFORE, "pending": PENDING}, b"pending\n", None, 1),
        ({"text": BEFORE, "repair": True, "repair_pending": REPAIR}, b"repair_pending\n", None, 1),
        # Pending retains precedence over the repair fields.
        ({"text": BEFORE, "pending": PENDING, "repair": True,
          "repair_pending": {"before": REPAIR["before"], "after": "0" * 64}},
         b"pending\n", None, 1),
    ],
)
async def test_real_native_preflight_routes_without_replay(native, tmp_path, record, route, observation, read_count):
    _, calls = native
    editor = Mock()
    editor.call = AsyncMock(return_value={"hash": snapshot_sha256(AFTER), "revision": 3})
    editor.write = AsyncMock(side_effect=AssertionError("no replay"))
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, editor, DOCUMENT)
        journal._save(record)
        if observation is None:
            await journal.preflight_pending()
        else:
            with pytest.raises(DocsReconciliationRequired) as caught:
                await journal.preflight_pending()
            assert caught.value.observation == observation
        assert journal._load() == record
    assert len(calls) == 1 and calls[0][1] == route
    assert editor.call.await_count == read_count
    if read_count:
        editor.call.assert_awaited_once_with("check", id=DOCUMENT)
    editor.write.assert_not_awaited()


@pytest.mark.parametrize("kind", ["pending", "repair_pending"])
async def test_unproved_prior_revision_stays_held(native, tmp_path, kind):
    _, calls = native
    editor = Mock()
    editor.call = AsyncMock(return_value={"hash": snapshot_sha256(BEFORE), "revision": 2})
    editor.write = AsyncMock(side_effect=AssertionError("no replay"))
    record = {"text": BEFORE, kind: PENDING if kind == "pending" else REPAIR}
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, editor, DOCUMENT)
        journal._save(record)
        with pytest.raises(DocsReconciliationRequired) as caught:
            await journal.preflight_pending()
        assert caught.value.observation == "prior_revision"
        assert journal._load() == record
    assert calls[0][1] == (kind + "\n").encode()
    editor.call.assert_awaited_once_with("check", id=DOCUMENT)
    editor.write.assert_not_awaited()


async def test_normal_publish_holds_legacy_part_before_any_editor_call(native, tmp_path):
    _, calls = native
    editor = Mock()
    remote = Mock()
    remote.list_sources = AsyncMock(return_value=[])
    with Store(tmp_path / "synthetic.sqlite") as store:
        store.set_setting("notebook_id", "synthetic-notebook")
        enable_web_docs(store, 1)
        db = store.connection
        with db:
            db.execute("INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES(?,'sealed',1,'2026-12-07',?)", ("SEG-001", snapshot_sha256(AFTER)))
            db.executemany("INSERT INTO google_docs_parts(segment_id,part,document_id) VALUES('SEG-001',?,?)", [(0, DOCUMENT), (1, "synthetic-other")])
        journal = DocumentJournal(store, editor, DOCUMENT)
        record = {"text": BEFORE, "repair": True}
        journal._save(record)
        before = [tuple(row) for row in db.execute("SELECT * FROM google_docs_parts ORDER BY part")]
        with pytest.raises(DocsReconciliationRequired) as caught:
            await DocsPublisher(store, remote, editor, Mock()).publish("SEG-001", AFTER)
        assert caught.value.observation == "read_unavailable"
        assert journal._load() == record
        assert [tuple(row) for row in db.execute("SELECT * FROM google_docs_parts ORDER BY part")] == before
        assert db.execute("SELECT count(*) FROM google_docs_publications").fetchone()[0] == 0
    remote.list_sources.assert_awaited_once()
    assert remote.mock_calls == [("list_sources", (), {})]
    assert editor.mock_calls == []
    assert len(calls) == 1 and calls[0][1] == b"hold\n"


async def test_present_invalid_helper_refuses_before_editor(native, tmp_path):
    binary, calls = native
    binary.chmod(0o722)  # present but not a trusted bundled executable
    editor = Mock()
    record = {"text": BEFORE, "pending": PENDING}
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, editor, DOCUMENT)
        journal._save(record)
        with pytest.raises(DocsReconciliationRequired) as caught:
            await journal.preflight_pending()
        assert caught.value.observation == "read_unavailable"
        assert journal._load() == record
    assert editor.mock_calls == [] and calls == []


async def test_absent_helper_keeps_pending_observation(native, tmp_path):
    binary, calls = native
    binary.unlink()
    editor = Mock()
    editor.call = AsyncMock(return_value={"hash": snapshot_sha256(AFTER), "revision": 3})
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, editor, DOCUMENT)
        journal._save({"text": BEFORE, "pending": PENDING})
        await journal.preflight_pending()
        assert journal._load() == {"text": BEFORE, "pending": PENDING}
    assert calls == []
    editor.call.assert_awaited_once_with("check", id=DOCUMENT)


async def test_pending_privacy_guard_precedes_editor_read(native, tmp_path):
    _, calls = native
    editor = Mock()
    record = {"text": BEFORE, "pending": {
        "id": "synthetic-packet",
        "text": 'app_password:\n  default: "synthetic-yaml-value with spaces"\n',
    }}
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, editor, DOCUMENT)
        journal._save(record)
        with pytest.raises(SensitiveData):
            await journal.preflight_pending()
        assert journal._load() == record
    assert len(calls) == 1 and calls[0][1] == b"pending\n"
    assert editor.mock_calls == []


async def test_failed_policy_execution_never_falls_back(native, tmp_path, monkeypatch):
    _, calls = native
    editor = Mock()
    record = {"text": BEFORE, "pending": PENDING}
    failed = Mock(return_value=subprocess.CompletedProcess([], 2, b"", b""))
    monkeypatch.setattr(notebook.subprocess, "run", failed)
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, editor, DOCUMENT)
        journal._save(record)
        with pytest.raises(DocsReconciliationRequired) as caught:
            await journal.preflight_pending()
        assert caught.value.observation == "read_unavailable"
        assert journal._load() == record
    failed.assert_called_once()
    assert calls == [] and editor.mock_calls == []


async def test_non_object_journal_is_not_noop(native, tmp_path):
    _, calls = native
    editor = Mock()
    with Store(tmp_path / "synthetic.sqlite") as store:
        journal = DocumentJournal(store, editor, DOCUMENT)
        journal._save([])
        with pytest.raises(DocsReconciliationRequired) as caught:
            await journal.preflight_pending()
        assert caught.value.observation == "read_unavailable"
        assert journal._load() == []
    assert calls == [] and editor.mock_calls == []
