"""Python source/CLI oracle for a synthetic same-identity writer rehearsal."""

import json
import os
import shutil
import sqlite3
import subprocess
import sys
from contextlib import closing
from pathlib import Path

from ai_memory.collectors import collect
from ai_memory.importer import _fingerprint


def setup(root):
    storage = root / "Монгол 🦀" / "storage"
    source = storage / "session" / "demo" / "ses_source.json"
    message = storage / "message" / "ses_source" / "msg_source.json"
    part = storage / "part" / "msg_source" / "prt_text.json"
    for path, value in (
        (
            source,
            {
                "id": "ses_source",
                "title": "Synthetic checkpoint",
                "directory": "/synthetic/project",
                "projectID": "demo",
                "time": {"created": 1000, "updated": 2000},
            },
        ),
        (
            message,
            {
                "id": "msg_source",
                "sessionID": "ses_source",
                "role": "user",
                "time": {"created": 1000},
            },
        ),
        (
            part,
            {
                "id": "prt_text",
                "messageID": "msg_source",
                "type": "text",
                "text": "Original synthetic Монгол 🧪\r\n",
            },
        ),
    ):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(value), encoding="utf-8")
    original = root / "python-oracle.sqlite"
    result = collect_cli(original, source, os.environ)
    assert result["imported_conversations"] == 1 and result["unchanged"] is False
    return {
        "source": str(source),
        "packet": collect("opencode", source),
        "fingerprint": fingerprint(source),
    }


def fingerprint(source):
    return _fingerprint("opencode", source, source, source.name, True)


def collect_cli(path, source, env):
    run = subprocess.run(
        [sys.executable, "-m", "ai_memory", "--db", str(path), "collect", "opencode", str(source)],
        env=env,
        check=True,
        capture_output=True,
        text=True,
        timeout=15,
    )
    assert not run.stderr
    result = json.loads(run.stdout)
    assert result["failed_files"] == 0
    return result


def opencode_rows(path, source):
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        return (
            db.execute(
                "SELECT * FROM conversations WHERE platform='opencode' ORDER BY id"
            ).fetchall(),
            db.execute(
                "SELECT m.* FROM messages m JOIN conversations c ON c.id=m.conversation_id "
                "WHERE c.platform='opencode' ORDER BY m.id"
            ).fetchall(),
            db.execute(
                "SELECT value FROM checkpoints WHERE key=?", (f"opencode:local:{source}",)
            ).fetchall(),
        )


def replay(path, source):
    oracle = opencode_rows(path.parent / "python-oracle.sqlite", source)
    assert oracle[0] and oracle[1] and oracle[2] == [(fingerprint(source),)]
    assert opencode_rows(path, source) == oracle
    # Without Node installed on PATH, success proves Python did not reparse
    # the source and did not simply deduplicate after reading it.
    env = {**os.environ, "PATH": str(path.parent / "synthetic-no-node")}
    assert shutil.which("node", path=env["PATH"]) is None
    result = collect_cli(path, source, env)
    assert result["imported_conversations"] == 0 and result["unchanged"] is True
    assert opencode_rows(path, source) == oracle
    return result


if __name__ == "__main__":
    task, *args = sys.argv[1:]
    if task == "setup":
        value = setup(Path(args[0]))
    elif task == "fingerprint":
        value = fingerprint(Path(args[0]))
    elif task == "replay":
        value = replay(Path(args[0]), Path(args[1]))
    else:
        raise ValueError("Unknown oracle task")
    print(json.dumps(value))
