"""Regression coverage for R30's unflagged import paths in the installed wheel."""

import json
import sqlite3
from contextlib import closing

import pytest
from test_collect_opencode_native_witness import _fixture, _pair
from test_collect_opencode_native_witness import private_root as private_root_fixture
from test_collect_opencode_native_witness import pytestmark as native_wheel_required
from test_import_contract import turns
from test_opencode_recovery import session_files

from ai_memory import collectors, rust_codex_index_refresh, rust_opencode_mixed_write
from ai_memory.importer import _fingerprint, collect_into
from ai_memory.rust_codex_first import _ENV
from ai_memory.store import Store

private_root = private_root_fixture
pytestmark = native_wheel_required


def _native_results(monkeypatch, bridge, command):
    run = bridge._run_local_rust
    replies = []

    def record(argv, **kwargs):
        raw = run(argv, **kwargs)
        if argv[1] == command:
            replies.append(json.loads(raw))
        return raw

    monkeypatch.setattr(bridge, "_run_local_rust", record)
    return replies


def _collect(db, platform, source):
    with Store(db, existing=True) as store:
        return collect_into(store, platform, source)


def _checkpoints(db):
    with Store(db, existing=True) as store:
        return dict(store.connection.execute("SELECT key,value FROM checkpoints"))


def _only_unchanged(first):
    return {**first, "imported_conversations": 0, "conversation_ids": [], "unchanged": True}


def _must_not_fallback(*_args, **_kwargs):
    pytest.fail("admitted unit reached portable import or metadata write")


def test_indexed_codex_default_refresh_and_replay(private_root, monkeypatch):
    from check_isolated_bound_append import snapshot

    for key in _ENV:
        monkeypatch.delenv(key, raising=False)
    roots, dbs = _pair(private_root)
    source = private_root / "indexed-export"
    source.mkdir(mode=0o700)
    rollout = source / "one.jsonl"
    turns(rollout, [("first", "Synthetic indexed request", 1)])
    rollout.chmod(0o600)
    sidecar = source / "state_5.sqlite"
    with closing(sqlite3.connect(sidecar)) as index, index:
        index.execute("CREATE TABLE threads(id TEXT PRIMARY KEY,title TEXT,model TEXT)")
        index.execute("INSERT INTO threads VALUES ('test','Indexed initial','model-a')")
    sidecar.chmod(0o600)

    initial = []
    for root, db in zip(roots, dbs, strict=True):
        monkeypatch.chdir(root)
        initial.append(_collect(db, "codex", source))
    first, oracle_first = initial
    assert first == oracle_first
    assert first["failed_files"] == 0 and first["imported_conversations"] == 1
    (cid,) = first["conversation_ids"]
    before = _checkpoints(dbs[0])
    file_key = f"codex:local:{source}:{rollout.name}"
    index_key = f"codex-index:{file_key}:test"
    assert before[index_key] == '{"model": "model-a", "title": "Indexed initial"}'
    assert before[file_key] == _fingerprint("codex", source, rollout, rollout.name, False)
    assert before[f"codex-source-conversations:{file_key}"] == '["test"]'

    with closing(sqlite3.connect(sidecar)) as index, index:
        index.execute("UPDATE threads SET title='Indexed updated Монгол',model='model-b'")

    monkeypatch.chdir(roots[1])
    with monkeypatch.context() as ctx:
        ctx.setattr(rust_codex_index_refresh, "refresh_indexed_child", lambda *_: (False, None))
        assert _collect(dbs[1], "codex", source) == first
    monkeypatch.chdir(roots[0])
    receipts = _native_results(monkeypatch, rust_codex_index_refresh, "--private-codex-first")
    monkeypatch.setattr(collectors, "collect", _must_not_fallback)
    monkeypatch.setattr(Store, "ingest", _must_not_fallback)
    assert _collect(dbs[0], "codex", source) == first
    assert receipts == [{"version": 1, "indexed_refresh": "complete", "conversation_id": cid}]
    after = snapshot(dbs[0])
    assert after == snapshot(dbs[1])
    assert _checkpoints(dbs[0]) == {
        **before,
        index_key: json.dumps({"model": "model-b", "title": "Indexed updated Монгол"}),
    }
    with Store(dbs[0], existing=True) as store:
        conversation = store.get_conversation(cid)
    assert conversation["title"] == "Indexed updated Монгол"
    assert conversation["models"] == ["model-a", "model-b"]
    assert [row["text"] for row in conversation["messages"]] == ["Synthetic indexed request"]

    receipts.clear()
    assert _collect(dbs[0], "codex", source) == _only_unchanged(first)
    assert receipts == []
    assert snapshot(dbs[0]) == after


def test_mixed_opencode_default_selected_unit_write_and_replay(private_root, monkeypatch):
    from check_isolated_bound_append import snapshot

    modern, _ = _fixture(private_root, "graph")
    source = modern.parents[3]
    # A duplicate legacy mirror must not take ownership; a separate legacy
    # sibling makes the directory genuinely mixed after deduplication.
    session_files(source, "old", modern.stem, "Unselected legacy mirror")
    legacy, _, _ = session_files(source, "old", "ses_legacy", "Selected legacy sibling")
    for path in (source / "project", *(source / "project").rglob("*")):
        path.chmod(0o700 if path.is_dir() else 0o600)
    roots, dbs = _pair(private_root)

    monkeypatch.chdir(roots[1])
    with monkeypatch.context() as ctx:
        ctx.setattr(rust_opencode_mixed_write, "write_mixed_unit", lambda *_: None)
        expected = _collect(dbs[1], "opencode", source)
    assert expected["failed_files"] == 0 and expected["imported_conversations"] == 2

    monkeypatch.chdir(roots[0])
    receipts = _native_results(
        monkeypatch,
        rust_opencode_mixed_write,
        "--private-opencode-mixed-write",
    )
    collect = collectors.collect
    ingest = Store.ingest

    def collect_without_modern(platform, path, **kwargs):
        if path == modern:
            _must_not_fallback()
        return collect(platform, path, **kwargs)

    def ingest_without_modern(store, conversation, **kwargs):
        if conversation["external_id"] == modern.stem:
            _must_not_fallback()
        return ingest(store, conversation, **kwargs)

    monkeypatch.setattr(collectors, "collect", collect_without_modern)
    monkeypatch.setattr(Store, "ingest", ingest_without_modern)
    assert _collect(dbs[0], "opencode", source) == expected
    cid = expected["conversation_ids"][0]
    assert receipts == [{"version": 1, "status": "written", "conversation_id": cid}]
    expected_checkpoints = {}
    for selected in (modern, legacy):
        relative = str(selected.relative_to(source))
        expected_checkpoints[f"opencode:local:{source}:{relative}"] = _fingerprint(
            "opencode",
            source,
            selected,
            relative,
            True,
        )
    checkpoints = _checkpoints(dbs[0])
    assert {
        k: v for k, v in checkpoints.items() if k.startswith("opencode:local:")
    } == expected_checkpoints
    after = snapshot(dbs[0])
    assert after == snapshot(dbs[1])
    with Store(dbs[0], existing=True) as store:
        selected = store.get_conversation(cid)
        assert selected["external_id"] == modern.stem
        assert [row["text"] for row in selected["messages"]] == ["Initial synthetic Монгол 🧪\r\n"]

    receipts.clear()
    monkeypatch.setattr(collectors, "collect", _must_not_fallback)
    monkeypatch.setattr(Store, "ingest", _must_not_fallback)
    assert _collect(dbs[0], "opencode", source) == _only_unchanged(expected)
    assert receipts == []
    assert snapshot(dbs[0]) == after
