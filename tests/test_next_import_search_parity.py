"""Synthetic incremental-import checkpoint and archive write parity."""

import json
import sqlite3
from contextlib import closing

from ai_memory import collectors
from ai_memory.importer import collect_into
from ai_memory.store import Store


def test_repeated_poll_keeps_checkpoint_and_does_not_commit_diagnostic_noop(tmp_path, monkeypatch):
    source = tmp_path / "sessions"
    source.mkdir()
    rollout = source / "test.jsonl"
    records = [
        {"type": "session_meta", "payload": {"id": "owned-fixture"}},
        {
            "type": "response_item",
            "timestamp": "2026-01-01T00:00:01Z",
            "payload": {
                "id": "owned-message",
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "Synthetic transcript"}],
            },
        },
    ]
    rollout.write_text("\n".join(json.dumps(item) for item in records) + "\n", encoding="utf-8")
    archive = tmp_path / "archive.sqlite"
    with (
        Store(archive) as store,
        closing(sqlite3.connect(archive.as_uri() + "?mode=ro", uri=True)) as observer,
    ):

        def version():
            return observer.execute("PRAGMA data_version").fetchone()[0]

        def checkpoints():
            return observer.execute("SELECT key,value FROM checkpoints ORDER BY key").fetchall()

        original_collect = collectors.collect

        def failed_collect(*_args, **_kwargs):
            raise RuntimeError("synthetic transient failure")

        start = version()
        assert store.get_setting("import_failures") is None
        monkeypatch.setattr(collectors, "collect", failed_collect)
        failed = collect_into(store, "codex", source)
        diagnostics = store.get_setting("import_failures")
        assert failed["failed_files"] == 1 and diagnostics[0]["categories"] == ["parse"]
        assert version() != start and checkpoints() == []

        after_error = version()
        assert collect_into(store, "codex", source) == failed
        assert store.get_setting("import_failures") == diagnostics
        assert checkpoints() == []
        assert version() == after_error

        monkeypatch.setattr(collectors, "collect", original_collect)
        accepted = collect_into(store, "codex", source)
        assert accepted["imported_conversations"] == 1 and not accepted["failed_files"]
        row = store.get_conversation(accepted["conversation_ids"][0])
        assert [message["text"] for message in row["messages"]] == ["Synthetic transcript"]
        assert store.get_setting("import_failures") == []
        saved, after_recovery = checkpoints(), version()
        assert saved and after_recovery != after_error

        monkeypatch.setattr(collectors, "collect", failed_collect)
        unchanged = collect_into(store, "codex", source)
        assert unchanged["unchanged"] and unchanged["failed_files"] == 0
        assert checkpoints() == saved and version() == after_recovery
        assert store.get_setting("import_failures") == []
