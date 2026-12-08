"""Real Rust writer on a private output copy; no live ingest or provider."""

import json
import os
import sqlite3
import subprocess
import sys
from pathlib import Path

import pytest

from ai_memory.archive_files import backup_archive
from ai_memory.store import Store

ROOT = Path(__file__).resolve().parents[1]
ORACLE = ROOT / "rust-core/tests/fixtures/import_writer_oracle.json"


@pytest.fixture
def writer():
    configured = os.environ.get("AI_MEMORY_RUST_IMPORT_TEST_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_RUST_IMPORT_TEST_BIN to the compiled Rust writer for real E2E")
    binary = Path(configured)
    assert binary.is_absolute() and binary.is_file() and os.access(binary, os.X_OK)
    return binary


def run_cli(tmp, source, records, output, writer):
    return subprocess.run(
        [
            sys.executable,
            "-m",
            "ai_memory",
            "rust-import-copy",
            "--snapshot",
            str(source),
            "--records",
            str(records),
            "--output",
            str(output),
            "--rust-bin",
            str(writer),
        ],
        env={
            **os.environ,
            "PYTHONPATH": os.pathsep.join((str(ROOT / "src"), str(ROOT))),
            "AI_MEMORY_DB": str(tmp / "DEFAULT_ARCHIVE_MUST_NOT_OPEN.sqlite"),
        },
        cwd=tmp,
        capture_output=True,
        text=True,
        timeout=25,
    )


def state(path):
    with sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True) as conn:
        return [
            conn.execute(f"SELECT * FROM {table} ORDER BY 1").fetchall()
            for table in ("conversations", "messages", "checkpoints")
        ]


def test_rust_copy_import_matches_exact_python_rows_and_detaches(tmp_path, writer):
    fixture = json.loads(ORACLE.read_text())["input"]
    fixture[0]["messages"][0]["text"] += " Монгол" * 1500
    db = tmp_path / "live.sqlite"
    backup = tmp_path / "closed # Монгол.sqlite"
    with Store(db) as store:
        original_id = store.archive_instance_id()
        store.set_setting("notebook_id", "SYNTHETIC_PRIVATE_BINDING")
        backup_archive(store, backup)
    oracle = tmp_path / "python.sqlite"
    with Store(oracle) as store:
        for row in fixture:
            store.ingest(row, reconcile_order=True)
        python_backup = tmp_path / "python-backup.sqlite"
        backup_archive(store, python_backup)
    records = tmp_path / "synthetic.json"
    records.write_text(json.dumps(fixture, ensure_ascii=False))
    output = tmp_path / "result.sqlite"
    before = {p: (p.stat().st_mode, p.read_bytes()) for p in (db, backup, records)}
    result = run_cli(tmp_path, backup, records, output, writer)
    assert result.returncode == 0, (result.stdout, result.stderr)
    assert not result.stderr and "PRIVATE" not in result.stdout
    assert json.loads(result.stdout) == {
        "created_copy": True,
        "inserted": len(fixture),
        "exact_replays": 0,
    }
    assert state(output) == state(python_backup)
    assert output.stat().st_mode & 0o777 == 0o600
    assert {p: (p.stat().st_mode, p.read_bytes()) for p in before} == before
    assert not list(tmp_path.glob(output.name + "-*"))
    replay = tmp_path / "replay.sqlite"
    old_output = output.read_bytes()
    repeated = run_cli(tmp_path, output, records, replay, writer)
    assert repeated.returncode == 0, (repeated.stdout, repeated.stderr)
    assert json.loads(repeated.stdout) == {
        "created_copy": True,
        "inserted": 0,
        "exact_replays": len(fixture),
    }
    assert output.read_bytes() == old_output
    assert state(replay) == state(output)
    with Store(output, existing=True) as store:
        assert store.archive_instance_id() != original_id
        assert store.get_setting("notebook_id") is None
        assert store.get_setting("tui_auto_sync") is False
    assert not (tmp_path / "DEFAULT_ARCHIVE_MUST_NOT_OPEN.sqlite").exists()


def test_rust_copy_preflights_no_clobber_and_never_publishes_partial(tmp_path, writer):
    fixture = json.loads(ORACLE.read_text())["input"]
    base = tmp_path / "closed.sqlite"
    with Store(tmp_path / "live.sqlite") as store:
        store.ingest(fixture[0], reconcile_order=True)
        backup_archive(store, base)
    fixture[0]["messages"][0]["text"] += " EXPLICIT EDIT"
    records = tmp_path / "packet.json"
    records.write_text(json.dumps(list(reversed(fixture)), ensure_ascii=False))
    collision = tmp_path / "existing.sqlite"
    collision.write_bytes(b"ORIGINAL RETURN")
    output = tmp_path / "incomplete.sqlite"
    for name, error in [
        (collision, "copy_destination_exists"),
        (output, "requires_reconciliation"),
    ]:
        result = run_cli(tmp_path, base, records, name, writer)
        assert result.returncode == 1, (result.stdout, result.stderr)
        assert json.loads(result.stdout)["error"]["code"] == error
        assert not result.stderr and str(name) not in result.stdout
    assert collision.read_bytes() == b"ORIGINAL RETURN" and not output.exists()
    assert not list(tmp_path.glob(".memory-detached-import-*"))


@pytest.mark.parametrize(
    "counts",
    [{"inserted": 2, "exact_replays": 0}, {"inserted": 0, "exact_replays": 0, "appended": 2}],
)
def test_bad_subprocess_reply_cannot_publish_output(tmp_path, counts):
    archive = tmp_path / "source.sqlite"
    snapshot = tmp_path / "closed.sqlite"
    with Store(archive) as store:
        backup_archive(store, snapshot)
    records = tmp_path / "records.json"
    records.write_text(json.dumps(json.loads(ORACLE.read_text())["input"]))
    fake = tmp_path / "synthetic-writer"
    receipt = json.dumps({"protocol_version": 1, **counts})
    fake.write_text(f"#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{receipt}'\n")
    fake.chmod(0o700)
    output = tmp_path / "must-not-publish.sqlite"
    result = run_cli(tmp_path, snapshot, records, output, fake)
    assert result.returncode == 1 and not result.stderr
    assert json.loads(result.stdout)["error"]["code"] == "output_unverified"
    assert not output.exists() and not list(tmp_path.glob(".memory-detached-import-*"))


def test_raw_and_canonical_packets_produce_identical_rows_and_rollback(tmp_path, writer):
    fixture = json.loads(ORACLE.read_text())["input"]
    fixture[0]["messages"][0]["text"] = "Synthetic 🧪 / \x00 び \u2028\r\n"
    fixture[0]["unknown"] = {
        "future": "yes 😄",
        "int": 18446744073709551616,
        "named": {"a/b": "\x1e"},
    }
    raw_path = tmp_path / "raw.json"
    fallback_path = tmp_path / "canonical-required.json"
    raw_text = json.dumps(fixture, ensure_ascii=False, indent=4).replace("/", r"\/")
    raw_path.write_text(" \t" + raw_text + "\r\n", encoding="utf-8")
    fallback_path.write_text(json.dumps(fixture, ensure_ascii=True), encoding="utf-8")

    base = tmp_path / "backup.sqlite"
    with Store(tmp_path / "archive.sqlite") as store:
        backup_archive(store, base)
    before = base.read_bytes()
    outputs = [tmp_path / "a.sqlite", tmp_path / "b.sqlite"]
    for records, output in zip([raw_path, fallback_path], outputs, strict=True):
        result = run_cli(tmp_path, base, records, output, writer)
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert json.loads(result.stdout)["inserted"] == len(fixture)
    assert base.read_bytes() == before
    assert state(outputs[0]) == state(outputs[1])

    # A conflicting last conversation must never publish the first new one.
    edited = json.loads(raw_text)
    edited[0]["messages"][0]["text"] = "A conflicting edit"
    edited[1]["external_id"] = "new-synthetic-conversation"
    raw_path.write_text(json.dumps(edited[::-1], ensure_ascii=False, indent=2))
    fallback_path.write_text(json.dumps(edited[::-1], ensure_ascii=True))
    sources_before = [p.read_bytes() for p in outputs]
    for records, source in zip([raw_path, fallback_path], outputs, strict=True):
        out = tmp_path / "rollback.sqlite"
        result = run_cli(tmp_path, source, records, out, writer)
        assert result.returncode == 1 and not result.stderr
        assert json.loads(result.stdout)["error"]["code"] == "requires_reconciliation"
        assert not out.exists() and not list(tmp_path.glob(".memory-detached-import-*"))
    assert sources_before == [p.read_bytes() for p in outputs]


@pytest.mark.parametrize("advance_clock", [False, True], ids=["same-clock", "newer-offset-clock"])
def test_rust_copy_appends_exact_prefix_without_rewriting_history(tmp_path, writer, advance_clock):
    initial = json.loads(ORACLE.read_text())["input"][0]
    extended = json.loads(json.dumps(initial))
    if advance_clock:
        # Lexically older date, but a newer instant than the source's UTC clock.
        extended["updated_at"] = "2024-12-31T20:00:10.001-04:00"
    extended["messages"].append(
        {
            "native_id": "new/өгүүлбэр",
            "sequence": len(initial["messages"]) + 1,
            "role": "user",
            "kind": "text",
            "text": "Exact extension 🦀\r\n",
            "timestamp": "2025-01-01T00:00:10.123Z",
            "updated_at": "2025-01-01T00:00:10.123Z",
        }
    )
    source = tmp_path / "closed.sqlite"
    with Store(tmp_path / "python.sqlite") as store:
        conversation_id = store.ingest(initial, reconcile_order=True)
        backup_archive(store, source)
        store.ingest(extended, reconcile_order=True)
        expected = store.get_conversation(conversation_id)
        oracle = tmp_path / "python-append.sqlite"
        backup_archive(store, oracle)

    records = tmp_path / "append.json"
    records.write_text(json.dumps([extended], ensure_ascii=False))
    before = source.read_bytes()
    output = tmp_path / "extended.sqlite"
    result = run_cli(tmp_path, source, records, output, writer)
    assert result.returncode == 0, (result.stdout, result.stderr)
    assert json.loads(result.stdout) == {
        "created_copy": True,
        "inserted": 0,
        "exact_replays": 0,
        "appended": 1,
    }
    assert source.read_bytes() == before
    assert state(output) == state(oracle)
    old_versions = dict(state(source)[2])
    new_versions = dict(state(output)[2])
    changed_versions = {key for key in old_versions if old_versions[key] != new_versions[key]}
    inherited_ids = {row[0] for row in state(source)[1] if row[3] in {1, 2}}
    assert changed_versions == (
        {f"message-version:{message_id}" for message_id in inherited_ids}
        if advance_clock
        else set()
    )
    assert expected["revision"] == 2
    assert expected["messages"][-1]["text"] == "Exact extension 🦀\r\n"
    assert state(source)[1] == sorted(
        [row for row in state(output)[1] if row[3] < len(extended["messages"])]
    )
    replay = tmp_path / "replay-extended.sqlite"
    result = run_cli(tmp_path, output, records, replay, writer)
    assert result.returncode == 0, (result.stdout, result.stderr)
    assert json.loads(result.stdout) == {
        "created_copy": True,
        "inserted": 0,
        "exact_replays": 1,
    }
    assert state(replay) == state(output)
    shown = subprocess.run(
        [
            sys.executable,
            "-m",
            "ai_memory",
            "--db",
            str(replay),
            "show",
            conversation_id,
        ],
        env={**os.environ, "PYTHONPATH": os.pathsep.join((str(ROOT / "src"), str(ROOT)))},
        cwd=tmp_path,
        capture_output=True,
        text=True,
        timeout=25,
    )
    assert shown.returncode == 0 and not shown.stderr
    assert json.loads(shown.stdout) == expected

    # A shorter snapshot, a modified prefix and metadata changes are outside
    # this slice and must not silently become replays or partially publish.
    unsupported = [initial] + [json.loads(json.dumps(extended)) for _ in range(3)]
    for idx, mutated in enumerate(unsupported):
        if idx == 1:
            mutated["messages"][0]["text"] += "edited"
        if idx == 2:
            mutated["messages"][0]["updated_at"] = "2030-01-01T00:00:00.000Z"
        if idx == 3:
            mutated["title"] = "changed"
        records.write_text(json.dumps([mutated], ensure_ascii=False))
        refused = tmp_path / f"refused-{idx}.sqlite"
        result = run_cli(tmp_path, output, records, refused, writer)
        assert result.returncode == 1, (result.stdout, result.stderr)
        assert json.loads(result.stdout)["error"]["code"] == "requires_reconciliation"
        assert not refused.exists()
    if advance_clock:
        for label, clock in [
            ("stale", "2025-01-01T08:00:08+08:00"),
            ("equal-instant-different-spelling", "2025-01-01T04:00:09.000+04:00"),
            ("invalid-date", "2025-02-30T00:00:00.001Z"),
        ]:
            mutated = {**extended, "updated_at": clock}
            records.write_text(json.dumps([mutated], ensure_ascii=False))
            refused = tmp_path / f"refused-{label}.sqlite"
            result = run_cli(tmp_path, source, records, refused, writer)
            assert result.returncode == 1
            assert json.loads(result.stdout)["error"]["code"] == "requires_reconciliation"
            assert not refused.exists()
        without_suffix = {**initial, "updated_at": extended["updated_at"]}
        records.write_text(json.dumps([without_suffix], ensure_ascii=False))
        refused = tmp_path / "refused-clock-only.sqlite"
        result = run_cli(tmp_path, source, records, refused, writer)
        assert result.returncode == 1
        assert json.loads(result.stdout)["error"]["code"] == "requires_reconciliation"
        assert not refused.exists()
    assert source.read_bytes() == before
    assert not (tmp_path / "DEFAULT_ARCHIVE_MUST_NOT_OPEN.sqlite").exists()


def test_sigkill_after_copy_publication_leaves_one_verified_inode(tmp_path, writer):
    """Death before success/cleanup must not strand a second writable name."""
    source, output = tmp_path / "closed.sqlite", tmp_path / "candidate.sqlite"
    with Store(tmp_path / "original.sqlite") as store:
        original_id = store.archive_instance_id()
        backup_archive(store, source)
    source_bytes = source.read_bytes()
    records = tmp_path / "normalized.json"
    records.write_text(json.dumps(json.loads(ORACLE.read_text())["input"]))
    crashed = subprocess.run(
        [
            sys.executable,
            "-c",
            """
import os
import signal
import sys
from pathlib import Path

from ai_memory.cli import main

output = Path(sys.argv[sys.argv.index("--output") + 1])
parent = output.parent.stat()
sync = os.fsync

def crash_at_publication(fd):
    observed = os.fstat(fd)
    if (observed.st_dev, observed.st_ino) == (parent.st_dev, parent.st_ino) and output.exists():
        # Run the actual writer, staging, verify and publication first. Inject
        # a process death (not a simulated rename) before parent durability.
        os.kill(os.getpid(), signal.SIGKILL)
    sync(fd)

os.fsync = crash_at_publication
raise SystemExit(main())
""",
            "rust-import-copy",
            "--snapshot",
            str(source),
            "--records",
            str(records),
            "--output",
            str(output),
            "--rust-bin",
            str(writer),
        ],
        cwd=tmp_path,
        env={**os.environ, "PYTHONPATH": os.pathsep.join((str(ROOT / "src"), str(ROOT)))},
        capture_output=True,
        timeout=25,
    )
    assert crashed.returncode == -9 and not crashed.stdout and not crashed.stderr
    assert output.is_file()
    assert output.stat().st_nlink == 1
    assert not list(tmp_path.glob(".memory-detached-import-*/archive.sqlite"))
    before_retry = output.read_bytes()
    assert source.read_bytes() == source_bytes
    with sqlite3.connect(output.as_uri() + "?mode=ro&immutable=1", uri=True) as db:
        assert db.execute("PRAGMA quick_check").fetchall() == [("ok",)]
        assert db.execute("SELECT count(*) FROM conversations").fetchone()[0] == 2
        value = db.execute("SELECT value FROM settings WHERE key='archive_instance_id'").fetchone()[
            0
        ]
        assert json.loads(value) != original_id

    # A caller that received no receipt cannot replay into the selected name.
    retry = run_cli(tmp_path, source, records, output, writer)
    assert retry.returncode == 1
    assert json.loads(retry.stdout)["error"]["code"] == "copy_destination_exists"
    assert output.read_bytes() == before_retry


@pytest.mark.parametrize("change", ["in_place", "sidecar"])
def test_changed_verified_stage_is_not_published(tmp_path, writer, monkeypatch, change):
    from contextlib import closing

    from ai_memory import rust_import_copy

    source, output = tmp_path / "closed.sqlite", tmp_path / "candidate.sqlite"
    with Store(tmp_path / "original.sqlite") as store:
        backup_archive(store, source)
    original = source.read_bytes()
    records = tmp_path / "normalized.json"
    records.write_text(json.dumps(json.loads(ORACLE.read_text())["input"]))
    verify = rust_import_copy._verify

    def change_after_verify(stage, *args):
        verified = verify(stage, *args)
        before = stage.stat()
        if change == "in_place":
            with closing(sqlite3.connect(stage)) as conn, conn:
                conn.execute("INSERT INTO settings VALUES('notebook_id', '\"unverified\"')")
        else:
            Path(str(stage) + "-journal").touch()
        after = stage.stat()
        assert (after.st_dev, after.st_ino) == (before.st_dev, before.st_ino)
        return verified

    monkeypatch.setattr(rust_import_copy, "_verify", change_after_verify)
    result = rust_import_copy.import_copy(source, records, output, writer)
    assert result.get("error", {}).get("code") == "output_unverified", result
    assert not output.exists()
    assert not list(tmp_path.glob(".memory-detached-import-*"))
    assert source.read_bytes() == original
