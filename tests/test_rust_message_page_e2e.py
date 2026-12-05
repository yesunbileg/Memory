"""Actual Rust catalog subprocess on a synthetic Python-produced backup."""

import hashlib
import json
import os
import sqlite3
import subprocess
from pathlib import Path

import pytest

from ai_memory.archive_files import backup_archive
from ai_memory.store import Store


@pytest.fixture
def catalog():
    configured = os.environ.get("AI_MEMORY_RUST_TEST_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_RUST_TEST_BIN to the compiled Rust catalog")
    binary = Path(configured)
    assert binary.is_absolute() and binary.is_file() and os.access(binary, os.X_OK)
    return binary


def run(catalog, snapshot, *args):
    return subprocess.run(
        [str(catalog), "--snapshot", str(snapshot), *map(str, args)],
        capture_output=True,
        text=True,
        timeout=15,
    )


def conversation(*bodies):
    return {
        "platform": "chatgpt",
        "external_id": "synthetic",
        "account": "local",
        "messages": [
            {"native_id": str(i), "sequence": i, "role": "user", "text": text}
            for i, text in enumerate(bodies, 1)
        ],
    }


def test_message_page_metadata_default_and_explicit_body_parity(tmp_path, catalog):
    live = tmp_path / "live.sqlite"
    backup = tmp_path / "synthetic # Монгол.sqlite"
    with Store(live) as store:
        cid = store.ingest(
            conversation(*(f" SYNTHETIC_PRIVATE_Ө 😀 {n}\r\n\x00 " for n in (1, 2, 3)))
        )
        expected = store.get_conversation(cid)["messages"]
        backup_archive(store, backup)
    before = hashlib.sha256(backup.read_bytes()).hexdigest(), backup.stat().st_mode
    brief = run(catalog, backup, "--messages", cid, "--limit", 2)
    assert brief.returncode == 0 and not brief.stderr
    summary = json.loads(brief.stdout)
    assert "SYNTHETIC_PRIVATE" not in brief.stdout
    assert summary["next_after_sequence"] == 2 and summary["includes_body"] is False
    fields = ("id", "sequence", "role", "kind")
    assert summary["items"] == [{key: row[key] for key in fields} for row in expected[:2]]
    first = run(catalog, backup, "--messages", cid, "--limit", 2, "--include-body")
    assert first.returncode == 0 and not first.stderr
    first_page = json.loads(first.stdout)
    assert first_page["includes_body"] is True
    assert first_page["items"] == [
        {key: row[key] for key in (*fields, "text")} for row in expected[:2]
    ]
    later = run(catalog, backup, "--messages", cid, "--after-sequence", 2, "--include-body")
    assert later.returncode == 0 and not later.stderr
    after_page = json.loads(later.stdout)
    assert after_page["next_after_sequence"] is None
    assert after_page["items"][0]["text"] == expected[2]["text"]
    assert (hashlib.sha256(backup.read_bytes()).hexdigest(), backup.stat().st_mode) == before
    assert not list(tmp_path.glob(backup.name + "-*"))
    with sqlite3.connect(backup.as_uri() + "?mode=ro&immutable=1", uri=True) as db:
        plan = db.execute(
            "EXPLAIN QUERY PLAN SELECT id FROM messages WHERE conversation_id=? AND sequence>? ORDER BY sequence LIMIT 50",
            (cid, 0),
        ).fetchall()
    assert any("SEARCH" in p[3] and "conversation_id=? AND sequence>?" in p[3] for p in plan)


def test_live_and_too_large_body_stay_private(tmp_path, catalog):
    live, backup = tmp_path / "X_PRIVATE_live.sqlite", tmp_path / "closed.sqlite"
    with Store(live) as store:
        cid = store.ingest(conversation("X_PRIVATE_" + "a" * (256 * 1024)))
        backup_archive(store, backup)
        result = run(catalog, live, "--messages", cid, "--include-body")
        assert (result.returncode, result.stdout, result.stderr.strip()) == (
            1,
            "",
            "snapshot_required",
        )
    oversized = run(catalog, backup, "--messages", cid, "--include-body")
    assert (oversized.returncode, oversized.stdout, oversized.stderr.strip()) == (
        1,
        "",
        "message_page_too_large",
    )
    metadata = run(catalog, backup, "--messages", cid)
    assert metadata.returncode == 0 and "X_PRIVATE_" not in metadata.stdout
    missing = run(catalog, backup, "--messages", "CG-0000000000000000")
    assert (missing.returncode, missing.stdout, missing.stderr.strip()) == (1, "", "chat_missing")


def test_encoded_byte_budget_has_a_lossless_cursor(tmp_path, catalog):
    backup = tmp_path / "closed.sqlite"
    first = "\x00" * 25000  # Encodes as six bytes each, despite the small DB value.
    second = "Монгол 😀" * 10000
    with Store(tmp_path / "live.sqlite") as store:
        cid = store.ingest(conversation(first, second))
        backup_archive(store, backup)
    visible = run(catalog, backup, "--messages", cid, "--include-body")
    assert visible.returncode == 0 and len(visible.stdout.encode()) <= 256 * 1024
    page = json.loads(visible.stdout)
    assert [m["text"] for m in page["items"]] == [first]
    assert page["next_after_sequence"] == 1
    next_page = run(catalog, backup, "--messages", cid, "--after-sequence", 1, "--include-body")
    assert next_page.returncode == 0
    assert [m["text"] for m in json.loads(next_page.stdout)["items"]] == [second]
