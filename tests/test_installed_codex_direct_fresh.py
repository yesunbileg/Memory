"""Exercise unflagged collect on a private archive through the installed native route."""
import json
import os
from pathlib import Path
import shutil
import sqlite3
import sys
import subprocess

import pytest

@pytest.mark.skipif(not os.environ.get("AI_MEMORY_R8_CLI_ELF"), reason="requires exact CLI ELF")
def test_stock_private_first_codex_collect_does_not_start_python(tmp_path):
    binary = Path(os.environ["AI_MEMORY_R8_CLI_ELF"])
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir(mode=0o700)
    command = bin_dir / "ai-memory"
    shutil.copy2(binary, command)
    sentinel = bin_dir / "ai-memory-python"
    sentinel.write_text("#!/bin/sh\nprintf 'compatibility invoked\\n' >&2\nexit 72\n")
    sentinel.chmod(0o700)
    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    env = {"HOME": str(home), "XDG_CONFIG_HOME": str(home), "PATH": str(bin_dir)}
    def run(*args):
        return subprocess.run([command, *args], cwd=tmp_path, env=env, capture_output=True, timeout=12)
    assert run("init").returncode == 0
    rollout = tmp_path / "rollout.jsonl"
    records = [
        {"type": "session_meta", "timestamp": "2025-01-01T00:00:00Z",
         "payload": {"id": "fixture-session", "timestamp": "2025-01-01T00:00:00Z", "cwd": "/synthetic"}},
        {"type": "response_item", "timestamp": "2025-01-01T00:00:01Z",
         "payload": {"type": "message", "id": "user-1", "role": "user",
                     "content": [{"type": "input_text", "text": "synthetic request"}]}},
        {"type": "response_item", "timestamp": "2025-01-01T00:00:02Z",
         "payload": {"type": "message", "id": "assistant-1", "role": "assistant",
                     "content": [{"type": "output_text", "text": "synthetic answer"}]}},
    ]
    rollout.write_text("".join(json.dumps(row) + "\n" for row in records))
    rollout.chmod(0o600)
    unsupported = tmp_path / "unsupported.jsonl"
    unsupported.write_text("not valid JSON")
    unsupported.chmod(0o600)
    declined = run("collect", "codex", unsupported.name)
    assert declined.returncode == 72 and b"compatibility invoked" in declined.stderr
    assert json.loads(run("status").stdout)["messages"] == 0
    archive = tmp_path / "data" / "conversations.sqlite"
    reference = tmp_path / "reference.sqlite"
    shutil.copy2(archive, reference)
    result = run("collect", "codex", rollout.name)
    assert result.returncode == 0 and not result.stderr, (result.stderr, result.stdout)
    receipt = json.loads(result.stdout)
    assert receipt == {
        "imported_conversations": 1, "conversation_ids": receipt["conversation_ids"],
        "unchanged": False, "sources_without_visible_messages": 0,
        "failed_files": 0, "file_failures": [],
    }
    assert len(receipt["conversation_ids"]) == 1
    assert json.loads(run("status").stdout)["messages"] == 2
    # The same committed donor must use the Rust read-only verifier.
    def rows(path):
        with sqlite3.connect(path) as db:
            return [db.execute(f"SELECT rowid,* FROM {table} ORDER BY rowid").fetchall()
                    for table in ("conversations", "messages", "checkpoints", "settings")]

    before = rows(archive)
    replay = run("collect", "codex", rollout.name)
    assert replay.returncode == 0 and not replay.stderr, (replay.stderr, replay.stdout)
    assert json.loads(replay.stdout) == {
        **receipt, "imported_conversations": 0, "conversation_ids": [], "unchanged": True,
    }
    assert rows(archive) == before

    if node_dir := os.environ.get("AI_MEMORY_R8_NODE_DIR"):
        reference_result = subprocess.run(
            [sys.executable, "-c", "from ai_memory.cli import main; raise SystemExit(main())",
             "--db", reference, "collect", "codex", rollout.name],
            cwd=tmp_path,
            env={**env, "PATH": node_dir + os.pathsep + os.defpath},
            capture_output=True, timeout=15,
        )
        assert reference_result.returncode == 0, (reference_result.stderr, reference_result.stdout)
        # Portable routing constructs the same object using a different key
        # order. Installed native-helper stdout is verified separately.
        assert json.loads(reference_result.stdout) == receipt
        assert rows(reference) == rows(archive)

    records.append(
        {"type": "response_item", "timestamp": "2025-01-01T00:00:03Z",
         "payload": {"type": "message", "id": "user-2", "role": "user",
                     "content": [{"type": "input_text", "text": "synthetic follow-up"}]}},
    )
    rollout.write_text("".join(json.dumps(row) + "\n" for row in records))
    append = run("collect", "codex", rollout.name)
    assert append.returncode == 0 and not append.stderr, (append.stderr, append.stdout)
    assert json.loads(append.stdout) == receipt
    assert json.loads(run("status").stdout)["messages"] == 3
    after = rows(archive)
    replay = run("collect", "codex", rollout.name)
    assert replay.returncode == 0 and json.loads(replay.stdout)["unchanged"]
    assert rows(archive) == after
