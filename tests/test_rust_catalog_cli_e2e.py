"""Exercise the actual Python CLI and compiled Rust reader on a synthetic backup."""

import json
import os
import sqlite3
import subprocess
import sys
from pathlib import Path

import pytest

from ai_memory.archive_files import backup_archive
from ai_memory.store import Store
from mem_backend import Backend

ROOT = Path(__file__).resolve().parents[1]


@pytest.fixture
def rust_binary():
    configured = os.environ.get("AI_MEMORY_RUST_TEST_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_RUST_TEST_BIN to the compiled Rust catalog for real E2E")
    path = Path(configured)
    assert path.is_absolute() and path.is_file() and os.access(path, os.X_OK)
    return path


def cli(tmp_path, *arguments):
    env = {
        **os.environ,
        "AI_MEMORY_DB": str(tmp_path / "default-must-not-open.sqlite"),
        "PYTHONPATH": os.pathsep.join((str(ROOT / "src"), str(ROOT))),
    }
    return subprocess.run(
        [sys.executable, "-m", "ai_memory", *(str(arg) for arg in arguments)],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=20,
    )


def create_archive(tmp_path):
    archive = tmp_path / "original.sqlite"
    backup = tmp_path / "synthetic % # ? Монгол.sqlite"
    private = "SYNTHETIC_TITLE_NOT_IN_CATALOG"
    timestamps = (
        ("2026-11-11T04:00:00+08:00", "2026-11-10T20:00:00Z"),
        ("2026-11-10T15:00:00+08:00", "2026-11-10T20:00:00+00:00"),
        ("1969-12-31T23:59:59.999999Z", None),
        (None, None),
    )
    ids = []
    with Store(archive) as store:
        for index, (started, updated) in enumerate(timestamps):
            ids.append(
                store.ingest(
                    {
                        "platform": "chatgpt",
                        "account": "SYNTHETIC_PRIVATE_ACCOUNT",
                        "external_id": f"catalog-case-{index}",
                        "title": private,
                        "created_at": started,
                        "updated_at": updated,
                        "messages": [
                            {
                                "native_id": str(sequence),
                                "sequence": sequence,
                                "role": "user",
                                "text": "Нууц SYNTHETIC_MESSAGE_NOT_IN_CATALOG\r\n",
                            }
                            for sequence in range(1, index + 2)
                        ],
                    }
                )
            )
        backup_archive(store, backup)
    return archive, backup, ids


def test_detached_rust_cli_chronological_page_matches_existing_python_projection(
    tmp_path, rust_binary
):
    archive, backup, ids = create_archive(tmp_path)
    before = backup.read_bytes(), backup.stat().st_mode
    original = archive.read_bytes()
    reader = Backend(repo=ROOT, db=archive)
    with reader._archive() as (conn, _):
        expected = reader._chats(conn, {})
        revisions = dict(conn.execute("SELECT id,revision FROM conversations"))
    expected = [
        {
            "id": row["id"],
            "epoch_seconds": row["ts"],
            "message_count": row["message_count"],
            "revision": revisions[row["id"]],
        }
        for row in expected
    ]

    for limit in (2, 4):
        result = cli(
            tmp_path,
            "rust-catalog",
            "--snapshot",
            backup,
            "--rust-bin",
            rust_binary,
            "--limit",
            limit,
        )
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert not result.stderr
        assert json.loads(result.stdout) == {
            "schema_version": 3,
            "page_version": 1,
            "items": expected[:limit],
            "has_more": len(expected) > limit,
        }
        assert "SYNTHETIC_" not in result.stdout

    assert (backup.read_bytes(), backup.stat().st_mode) == before
    assert archive.read_bytes() == original
    assert not list(tmp_path.glob(backup.name + "-*"))
    assert not (tmp_path / (backup.name + ".files")).exists()
    assert not (tmp_path / "default-must-not-open.sqlite").exists()
    shown = cli(tmp_path, "--db", archive, "show", ids[0])
    assert shown.returncode == 0, (shown.stdout, shown.stderr)
    assert json.loads(shown.stdout)["messages"][0]["text"].endswith("\r\n")


def test_detached_rust_cli_refuses_live_archive_and_keeps_errors_private(tmp_path, rust_binary):
    archive, backup, _ = create_archive(tmp_path)
    with sqlite3.connect(str(archive)) as owner:
        assert owner.execute("PRAGMA journal_mode=WAL").fetchone()[0] == "wal"
        for snapshot, code in (
            (archive, "snapshot_required"),
            (tmp_path / "PRIVATE_MISSING_PATH.sqlite", "archive_unavailable"),
        ):
            result = cli(
                tmp_path, "rust-catalog", "--snapshot", snapshot, "--rust-bin", rust_binary
            )
            assert result.returncode == 1, (result.stdout, result.stderr)
            error = json.loads(result.stdout)["error"]
            assert set(error) == {"code", "message"}
            assert error["code"] == code
            assert not result.stderr and str(snapshot) not in result.stdout
    sidecar = Path(str(backup) + "-journal")
    sidecar.write_bytes(b"")
    result = cli(tmp_path, "rust-catalog", "--snapshot", backup, "--rust-bin", rust_binary)
    assert result.returncode == 1, (result.stdout, result.stderr)
    error = json.loads(result.stdout)["error"]
    assert set(error) == {"code", "message"}
    assert error["code"] == "snapshot_required"
    assert not result.stderr and str(backup) not in result.stdout
    assert sidecar.read_bytes() == b""
    assert not (tmp_path / "PRIVATE_MISSING_PATH.sqlite").exists()


def test_incremental_ingest_and_rollback_keep_native_archive_views_fresh(tmp_path, rust_binary):
    archive, previous, ids = create_archive(tmp_path)
    current, rolled_back = (tmp_path / name for name in ("current.sqlite", "rolled-back.sqlite"))
    changed, _, _, _ = ids

    def incoming(updated, first, last):
        return {
            "platform": "chatgpt",
            "account": "SYNTHETIC_PRIVATE_ACCOUNT",
            "external_id": "catalog-case-0",
            "updated_at": updated,
            "messages": [
                {"native_id": native_id, "sequence": sequence, "role": role, "text": body}
                for native_id, sequence, role, body in (
                    ("1", 1, "user", first),
                    ("2", 2, "assistant", last),
                )
            ],
        }

    def native(snapshot, *options):
        result = subprocess.run(
            [str(rust_binary), "--snapshot", str(snapshot), *options],
            capture_output=True,
            text=True,
            timeout=15,
        )
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert not result.stderr
        return json.loads(result.stdout)

    def python_chronology():
        reader = Backend(repo=ROOT, db=archive)
        with reader._archive() as (conn, _):
            return [
                {
                    "id": row["id"],
                    "epoch_seconds": row["ts"],
                    "message_count": row["message_count"],
                    "revision": row["revision"],
                }
                for row in reader._chats(conn, {})
            ]

    def messages(snapshot):
        return native(snapshot, "--messages", changed, "--include-body")["items"]

    previous_bytes = previous.read_bytes()
    before = python_chronology()
    old_messages = messages(previous)
    with Store(archive) as store:
        committed = incoming("2026-11-11T00:00:00.000001+02:00", "Шинэ 😀\r\n", "new tail")
        assert store.ingest(committed) == changed
        visible = store.get_conversation(changed)
        after = python_chronology()
        assert after[0]["id"] == changed
        assert after[0]["revision"] == next(r["revision"] for r in before if r["id"] == changed) + 1
        assert after[0]["message_count"] == 2
        backup_archive(store, current)

        with pytest.raises(RuntimeError, match="synthetic interruption"):
            with store.import_transaction():
                assert (
                    store.ingest(
                        incoming("2026-12-11T00:00:00Z", "uncommitted edit", "uncommitted tail")
                    )
                    == changed
                )
                assert store.get_conversation(changed)["messages"][0]["text"] == "uncommitted edit"
                assert python_chronology() == after
                raise RuntimeError("synthetic interruption")
        assert store.get_conversation(changed) == visible
        backup_archive(store, rolled_back)

    assert native(previous, "--chronological")["items"] == before
    assert messages(previous) == old_messages
    assert previous.read_bytes() == previous_bytes
    fields = ("id", "sequence", "role", "kind", "text")
    exact_messages = [{key: row[key] for key in fields} for row in visible["messages"]]
    assert exact_messages[0]["id"] == old_messages[0]["id"]
    for snapshot in (current, rolled_back):
        assert native(snapshot, "--chronological")["items"] == after
        assert messages(snapshot) == exact_messages
        tail = native(snapshot, "--messages", changed, "--include-body", "--after-sequence", "1")
        assert tail["items"] == exact_messages[1:]
        assert tail["next_after_sequence"] is None
        assert not list(tmp_path.glob(snapshot.name + "-*"))
