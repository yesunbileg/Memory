"""Ordinary native collect accepts explicitly local current-home archives and donors."""

import json
import os
import shutil
import sqlite3
import subprocess
import sys
from contextlib import closing
from pathlib import Path

import pytest


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1" or os.geteuid() == 0,
    reason="requires installed Rust-first Linux wheel under a non-root account",
)
@pytest.mark.parametrize("platform", ["codex", "opencode"])
def test_installed_collect_quoted_home_and_local_account(tmp_path, monkeypatch, platform):
    bindir = Path(sys.executable).absolute().parent
    native = tmp_path / "native"
    native.mkdir(mode=0o700)
    for name in ("ai-memory", "memory-rust-mcp-isolated"):
        shutil.copyfile(bindir / name, native / name)
        (native / name).chmod(0o700)
    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    archive = home / "data/conversations.sqlite"

    def run(*args):
        return subprocess.run(
            [native / "ai-memory", *args],
            cwd=home,
            env={"HOME": str(home), "XDG_CONFIG_HOME": str(home)},
            capture_output=True,
            check=False,
            timeout=12,
        )

    init = run("--db", str(archive), "init")
    assert init.returncode == 0, init.stderr
    if platform == "codex":
        source = home / "rollout.jsonl"
        records = [
            {
                "type": "session_meta",
                "timestamp": "2025-01-01T00:00:00Z",
                "payload": {
                    "id": "fixture-session",
                    "timestamp": "2025-01-01T00:00:00Z",
                    "cwd": "/synthetic",
                },
            },
            {
                "type": "response_item",
                "timestamp": "2025-01-01T00:00:01Z",
                "payload": {
                    "type": "message",
                    "id": "user-1",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "synthetic request"}],
                },
            },
        ]
        source.write_text("".join(json.dumps(row) + "\n" for row in records))
        source.chmod(0o600)
        expected_external_id = "fixture-session"
    else:
        monkeypatch.syspath_prepend(str(Path(__file__).resolve().parents[1] / "scripts"))
        from check_wheel_opencode_collect import sqlite_fixture

        source = sqlite_fixture(home / "donor", 1)
        expected_external_id = "ses_donor"
    spelling = "~/" + source.relative_to(home).as_posix()
    original = source.read_bytes()

    collected = run(
        "--db=~/data/conversations.sqlite", "collect", platform, spelling, "--account", "local"
    )
    assert collected.returncode == 0, collected.stderr
    assert collected.stderr == b""
    receipt = json.loads(collected.stdout)
    assert len(receipt["conversation_ids"]) == 1
    key = receipt["conversation_ids"][0]
    assert receipt == {
        "imported_conversations": 1,
        "conversation_ids": [key],
        "unchanged": False,
        "sources_without_visible_messages": 0,
        "failed_files": 0,
        "file_failures": [],
    }

    with closing(sqlite3.connect(archive)) as db:
        before = tuple(db.iterdump())
        assert db.execute("SELECT id,external_id,platform,account FROM conversations").fetchall() == [
            (key, expected_external_id, platform, "local")
        ]
    replay = run(
        "--db", "~/data/conversations.sqlite", "collect", platform, "--account=local", spelling
    )
    assert replay.returncode == 0, replay.stderr
    assert replay.stderr == b""
    assert json.loads(replay.stdout) == {
        **receipt,
        "imported_conversations": 0,
        "conversation_ids": [],
        "unchanged": True,
    }
    refused = run(
        "--db", "~/data/conversations.sqlite", "collect", platform, spelling, "--account", "other"
    )
    assert refused.returncode != 0
    with closing(sqlite3.connect(archive)) as db:
        assert tuple(db.iterdump()) == before
    assert source.read_bytes() == original
