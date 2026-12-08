"""Qualify flagless indexed suffix writes through the installed Codex owner."""

import json
import sqlite3
from contextlib import closing

import pytest
from test_collect_opencode_native_witness import _pair
from test_collect_opencode_native_witness import private_root as private_root_fixture
from test_collect_opencode_native_witness import pytestmark as native_wheel_required
from test_audit_collectors import response, write_rollout

from ai_memory import collectors, rust_codex_index_refresh
from ai_memory.importer import _fingerprint, collect_into
from ai_memory.rust_codex_first import _ENV
from ai_memory.store import Store

private_root = private_root_fixture
pytestmark = native_wheel_required


@pytest.mark.parametrize("fallback", [None, "index", "decode"])
def test_indexed_suffix_uses_native_only_with_exact_receipt(
    private_root, monkeypatch, fallback,
):
    from check_isolated_bound_append import snapshot

    def semantic(path):
        version, schema, rows = snapshot(path)
        # Replacing equal checkpoint values changes incidental rowids.
        rows["checkpoints"] = sorted(tuple(row[1:]) for row in rows["checkpoints"])
        return version, schema, rows

    for name in _ENV:
        monkeypatch.delenv(name, raising=False)
    roots, dbs = _pair(private_root)
    source = private_root / "indexed-suffix"
    source.mkdir(mode=0o700)
    rollout = source / "one.jsonl"
    initial = [
        {"type": "session_meta", "timestamp": "2026-01-01T00:00:00Z",
         "payload": {"id": "test", "timestamp": "2026-01-01T00:00:00Z", "cwd": "/synthetic"}},
        response("Synthetic indexed request", "2026-01-01T00:00:01Z", "first", "user"),
    ]
    write_rollout(rollout, initial)
    rollout.chmod(0o600)
    for number, title in ((4, "Lower must not win"), (5, "Indexed current")):
        sidecar = source / f"state_{number}.sqlite"
        with closing(sqlite3.connect(sidecar)) as index, index:
            index.execute("CREATE TABLE threads(id TEXT PRIMARY KEY,title TEXT,model TEXT)")
            index.execute("INSERT INTO threads VALUES ('test', ?, 'model-a')", (title,))
        sidecar.chmod(0o600)

    def collect(i):
        monkeypatch.chdir(roots[i])
        with Store(dbs[i], existing=True) as store:
            return collect_into(store, "codex", source)

    first = collect(0)
    assert first == collect(1) and first["imported_conversations"] == 1
    (cid,) = first["conversation_ids"]
    before = snapshot(dbs[0])
    assert before == snapshot(dbs[1])
    tail = [response("Synthetic indexed follow-up", "2026-01-01T00:00:02Z", "second", "user")]
    if fallback == "decode":
        tail.append({"type": "event_msg", "timestamp": "2026-01-01T00:00:02Z",
                     "payload": {"type": "task_complete"}})
    write_rollout(rollout, initial + tail)
    if fallback == "index":
        with closing(sqlite3.connect(sidecar)) as index, index:
            index.execute("UPDATE threads SET title='Changed before suffix'")

    with monkeypatch.context() as oracle:
        oracle.setattr(rust_codex_index_refresh, "refresh_indexed_child",
                       lambda *_args, **_kwargs: (False, None))
        expected = collect(1)
    assert expected["conversation_ids"] == [cid]

    replies = []
    run = rust_codex_index_refresh._run_local_rust

    def observe(argv, **kwargs):
        raw = run(argv, **kwargs)
        reply = json.loads(raw)
        assert argv[1] == "--private-codex-first"
        if fallback:
            assert snapshot(dbs[0]) == before
        replies.append(reply)
        return raw

    monkeypatch.setattr(rust_codex_index_refresh, "_run_local_rust", observe)
    if not fallback:
        def forbid(*_args, **_kwargs):
            pytest.fail("an admitted indexed suffix reached the portable writer")
        monkeypatch.setattr(collectors, "collect", forbid)
        monkeypatch.setattr(Store, "ingest", forbid)
    assert collect(0) == expected
    assert replies == ([{"version": 1, "indexed_append": "portable"}] if fallback else [
        {"version": 1, "indexed_append": "complete", "result": expected}
    ])
    assert semantic(dbs[0]) == semantic(dbs[1])
    file_key = f"codex:local:{source}:{rollout.name}"
    with closing(sqlite3.connect(dbs[0])) as db:
        checkpoints = dict(db.execute("SELECT key, value FROM checkpoints"))
    assert checkpoints[file_key] == _fingerprint("codex", source, rollout, rollout.name, False)
    assert checkpoints[f"codex-source-conversations:{file_key}"] == '["test"]'
    assert json.loads(checkpoints[f"codex-index:{file_key}:test"]) == {
        "title": "Changed before suffix" if fallback == "index" else "Indexed current",
        "model": "model-a",
    }
