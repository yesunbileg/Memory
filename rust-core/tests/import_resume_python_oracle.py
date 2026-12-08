"""Synthetic ordinary OpenCode CLI oracle run by the opt-in Rust test."""

import json
import sqlite3
import subprocess
import sys
from contextlib import closing
from pathlib import Path


def collect(db, source):
    run = subprocess.run(
        [sys.executable, "-m", "ai_memory", "--db", str(db), "collect", "opencode", str(source)],
        cwd=source.parents[4],
        check=True,
        capture_output=True,
        text=True,
        timeout=30,
    )
    result = json.loads(run.stdout)
    assert result["failed_files"] == 0
    with closing(sqlite3.connect(db)) as conn:
        row = conn.execute(
            "SELECT value FROM checkpoints WHERE key=?", (f"opencode:local:{source}",)
        ).fetchone()
    assert row is not None
    return result["unchanged"], row[0]


def main():
    root = Path(sys.argv[1]).resolve(strict=True)
    storage = root / "Монгол 🦀" / "storage"
    source = storage / "session" / "demo" / "ses_source.json"
    message = storage / "message" / "ses_source" / "msg_source.json"
    part = storage / "part" / "msg_source" / "prt_text.json"
    records = (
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
                "text": "Original synthetic text.",
            },
        ),
    )
    for path, document in records:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(document))
    before, after = root / "before.sqlite", root / "after.sqlite"
    imported, original = collect(before, source)
    assert imported is False
    assert collect(before, source) == (True, original)
    assert collect(after, source) == (False, original)

    # Only a dependent part changed. The CLI must revisit the explicit input.
    part.write_text(json.dumps({**records[-1][1], "text": "A new synthetic body 🐈."}))
    changed, refreshed = collect(after, source)
    assert changed is False and refreshed != original
    assert collect(after, source) == (True, refreshed)
    print(json.dumps({"source": str(source), "original": original, "refreshed": refreshed}))


if __name__ == "__main__":
    main()
