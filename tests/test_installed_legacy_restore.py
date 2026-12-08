"""Closed v3 legacy recovery with the ordinary Rust CLI and a Python sentinel."""
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess

import pytest

from ai_memory.store import Store, digest
from ai_memory.segments import SegmentBuilder
from test_store import conversation


@pytest.fixture
def archive(tmp_path):
    if os.geteuid() == 0 or not os.environ.get("AI_MEMORY_C04_CLI_ELF"):
        pytest.skip("requires the built native CLI under a private non-root account")
    binary = Path(os.environ["AI_MEMORY_C04_CLI_ELF"])
    bindir = tmp_path / "bin"
    bindir.mkdir(mode=0o700)
    command = bindir / "ai-memory"
    shutil.copy2(binary, command)
    sentinel = bindir / "ai-memory-python"
    sentinel.write_text("#!/bin/sh\nprintf 'compatibility invoked\\n' >&2\nexit 72\n")
    sentinel.chmod(0o700)
    home = tmp_path / "home"
    home.mkdir(mode=0o700)
    source, backup = tmp_path / "source.sqlite", tmp_path / "portable.sqlite"
    body = 'Synthetic legacy "quoted" Монгол 🦀\r\n\t\u0001\n'.encode()
    old = b"immutable earlier outbound bytes\r\n"
    with Store(source) as store:
        cid = store.ingest(conversation())
        store.set_setting("notebook_id", "synthetic-notebook")
        segment = SegmentBuilder(store).build()[0]
        sid, rev = segment["id"], segment["revision"]
        with store.connection:
            store.save_outbound(sid, rev, old)
            legacy_rev = rev + 1
            title = f"{sid}-r{legacy_rev}-{digest(body.decode())[:16]}.md"
            job = store.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,?,?,'processing')",
                (sid, legacy_rev, title),
            ).lastrowid
            store.connection.execute("INSERT INTO legacy_job_snapshots VALUES(?,?,?)", (job, title, body))
            store.connection.execute("INSERT INTO checkpoints VALUES(?,?)", ("codex:local:synthetic", '{"offset":42}'))
            store.connection.execute("INSERT INTO checkpoints VALUES(?,?)", ("sync:synthetic", '"remote"'))
    def run(*args):
        return subprocess.run([command, *map(str,args)], cwd=tmp_path,
                              env={"HOME":str(home), "XDG_CONFIG_HOME":str(home), "PATH":str(bindir)},
                              capture_output=True, timeout=12)
    result = run("--db", source, "backup", backup)
    assert result.returncode == 0, (result.returncode, result.stdout, result.stderr)
    return run, source, backup, cid, title, body


def history(path):
    with sqlite3.connect(path.as_uri()+"?mode=ro", uri=True) as db:
        return {table: db.execute(f"SELECT * FROM {table} ORDER BY rowid").fetchall()
                for table in ("conversations", "messages", "segment_messages", "segment_metadata",
                              "segment_parents", "outbound_revisions")}


def test_closed_legacy_restore_native(archive, tmp_path, monkeypatch):
    run, source, backup, cid, title, body = archive
    before_source, before_backup = source.read_bytes(), backup.read_bytes()
    expected = history(backup)
    # Actual existing portable restore, with bundled helper intentionally absent.
    from ai_memory import _native_helpers, archive_files
    monkeypatch.setattr(_native_helpers, "bundled_helper", lambda name: None)
    oracle = tmp_path / "portable-reference.sqlite"
    archive_files.restore_archive(oracle, backup)
    assert (oracle.with_suffix(".sqlite.files") / "prior-sync" / title).read_bytes() == body
    assert history(oracle) == expected
    target = tmp_path / "restored.sqlite"
    out = run("--db", target, "restore", backup)
    assert out.returncode == 0 and not out.stderr, (out.returncode, out.stdout, out.stderr)
    assert json.loads(out.stdout)["restored"] == str(target)
    prior = target.with_suffix(".sqlite.files") / "prior-sync" / title
    assert prior.read_bytes() == body and prior.stat().st_mode & 0o777 == 0o600
    assert history(target) == expected
    with sqlite3.connect(backup.as_uri()+"?mode=ro", uri=True) as orig, sqlite3.connect(target.as_uri()+"?mode=ro", uri=True) as db:
        assert db.execute("PRAGMA user_version").fetchone() == (3,)
        assert db.execute("PRAGMA foreign_key_check").fetchall() == []
        assert db.execute("SELECT * FROM checkpoints ORDER BY key").fetchall() == orig.execute("SELECT * FROM checkpoints WHERE key GLOB 'codex:*' OR key GLOB 'message-version:*' OR key GLOB 'message-alias:*' ORDER BY key").fetchall()
        assert db.execute("SELECT count(*) FROM sync_jobs").fetchone() == (0,)
        assert db.execute("SELECT count(*) FROM legacy_job_snapshots").fetchone() == (0,)
        assert db.execute("SELECT count(*) FROM segments WHERE state!='retired'").fetchone() == (0,)
        assert db.execute("SELECT id,revision,created_at,content_hash,word_count FROM segments").fetchall() == orig.execute("SELECT id,revision,created_at,content_hash,word_count FROM segments").fetchall()
        for key in ("archive_instance_id", "receipt_key"):
            assert db.execute("SELECT value FROM settings WHERE key=?", (key,)).fetchone() != orig.execute("SELECT value FROM settings WHERE key=?", (key,)).fetchone()
    target_before = target.read_bytes()
    reused = run("--db", target, "restore", backup)
    assert reused.returncode == 1 and target.read_bytes() == target_before and prior.read_bytes() == body
    assert source.read_bytes() == before_source and backup.read_bytes() == before_backup
    assert not list(tmp_path.glob(".memory-rust-restore-*"))


@pytest.mark.parametrize("sql", ["UPDATE legacy_job_snapshots SET snapshot=X'FF'", "UPDATE legacy_job_snapshots SET title='wrong'", "UPDATE legacy_job_snapshots SET snapshot=X'61'"])
def test_bad_legacy_restore_refuses_before_publication(archive, tmp_path, sql):
    run, source, backup, cid, title, body = archive
    with sqlite3.connect(backup) as db:
        db.execute(sql)
    before = backup.read_bytes()
    target = tmp_path / "denied.sqlite"
    out = run("--db", target, "restore", backup)
    assert out.returncode == 1, (out.returncode, out.stdout, out.stderr)
    assert b"compatibility invoked" not in out.stderr
    assert not target.exists() and not target.with_suffix(".sqlite.files").exists()
    assert not list(tmp_path.glob(".memory-rust-restore-*"))
    assert backup.read_bytes() == before


def add_current_pending(backup):
    with sqlite3.connect(backup) as db:
        sid, rev, sha, body = db.execute(
            "SELECT segment_id,revision,sha256,snapshot FROM outbound_revisions"
        ).fetchone()
        title = f"{sid}-r{rev}-{sha[:16]}.md"
        db.execute("INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,?,?,'pending')",
                   (sid, rev, title))
    return title, body


def test_mixed_recovery_native(archive, tmp_path, monkeypatch):
    run, source, backup, _, legacy_title, legacy_body = archive
    current_title, current_body = add_current_pending(backup)
    before_source, before = source.read_bytes(), backup.read_bytes()
    expected = history(backup)
    from ai_memory import _native_helpers, archive_files
    monkeypatch.setattr(_native_helpers, "bundled_helper", lambda name: None)
    oracle = tmp_path / "mixed-reference.sqlite"
    archive_files.restore_archive(oracle, backup)
    target = tmp_path / "mixed.sqlite"
    out = run("--db", target, "restore", backup)
    assert out.returncode == 0 and not out.stderr, (out.returncode, out.stdout, out.stderr)
    assert json.loads(out.stdout)["restored"] == str(target)
    for path in (oracle, target):
        prior = path.with_suffix(".sqlite.files") / "prior-sync"
        assert {file.name: file.read_bytes() for file in prior.iterdir()} == {
            legacy_title: legacy_body, current_title: current_body,
        }
        assert all(file.stat().st_mode & 0o777 == 0o600 for file in prior.iterdir())
        assert history(path) == expected
    with sqlite3.connect(backup.as_uri()+"?mode=ro", uri=True) as orig, sqlite3.connect(target.as_uri()+"?mode=ro", uri=True) as db:
        assert db.execute("PRAGMA user_version").fetchone() == (3,)
        assert db.execute("PRAGMA foreign_key_check").fetchall() == []
        assert db.execute("SELECT * FROM checkpoints ORDER BY key").fetchall() == orig.execute("SELECT * FROM checkpoints WHERE key GLOB 'codex:*' OR key GLOB 'message-version:*' OR key GLOB 'message-alias:*' ORDER BY key").fetchall()
        assert db.execute("SELECT count(*) FROM sync_jobs").fetchone() == (0,)
        assert db.execute("SELECT count(*) FROM legacy_job_snapshots").fetchone() == (0,)
        assert db.execute("SELECT id,revision,created_at,content_hash,word_count FROM segments").fetchall() == orig.execute("SELECT id,revision,created_at,content_hash,word_count FROM segments").fetchall()
        for key in ("archive_instance_id", "receipt_key"):
            assert db.execute("SELECT value FROM settings WHERE key=?", (key,)).fetchone() != orig.execute("SELECT value FROM settings WHERE key=?", (key,)).fetchone()
    target_before = target.read_bytes()
    reused = run("--db", target, "restore", backup)
    assert reused.returncode == 1 and target.read_bytes() == target_before
    prior = target.with_suffix(".sqlite.files") / "prior-sync"
    assert (prior / legacy_title).read_bytes() == legacy_body
    assert (prior / current_title).read_bytes() == current_body
    assert source.read_bytes() == before_source and backup.read_bytes() == before
    assert not list(tmp_path.glob(".memory-rust-restore-*"))


@pytest.mark.parametrize("sql", [
    "UPDATE legacy_job_snapshots SET snapshot=X'FF'",
    "UPDATE outbound_revisions SET sha256='bad'",
    "UPDATE sync_jobs SET title='../escape.md' WHERE revision=(SELECT revision FROM outbound_revisions)",
    "INSERT OR REPLACE INTO settings VALUES('restored_from','not-json')",
])
def test_mixed_corruption_refuses_without_publication(archive, tmp_path, sql):
    run, _, backup, _, _, _ = archive
    add_current_pending(backup)
    with sqlite3.connect(backup) as db:
        db.execute(sql)
    before = backup.read_bytes()
    target = tmp_path / "mixed-denied.sqlite"
    out = run("--db", target, "restore", backup)
    assert out.returncode == 1 and b"compatibility invoked" not in out.stderr, (out.returncode, out.stdout, out.stderr)
    assert not target.exists() and not target.with_suffix(".sqlite.files").exists()
    assert not list(tmp_path.glob(".memory-rust-restore-*"))
    assert backup.read_bytes() == before


@pytest.mark.parametrize("mixed", [False, True])
def test_multiple_legacy_recovery_retains_compatibility(archive, tmp_path, mixed):
    run, _, backup, _, _, _ = archive
    if mixed:
        add_current_pending(backup)
    with sqlite3.connect(backup) as db:
        sid, rev = db.execute("SELECT segment_id,revision FROM sync_jobs ORDER BY id LIMIT 1").fetchone()
        rev += 1
        text = "second historical snapshot"
        title = f"{sid}-r{rev}-{digest(text)[:16]}.md"
        job = db.execute("INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,?,?,'pending')", (sid, rev, title)).lastrowid
        db.execute("INSERT INTO legacy_job_snapshots VALUES(?,?,?)", (job, title, text.encode()))
    before = backup.read_bytes()
    target = tmp_path / "unsupported.sqlite"
    out = run("--db", target, "restore", backup)
    assert out.returncode == 72 and b"compatibility invoked" in out.stderr
    assert not target.exists() and not target.with_suffix(".sqlite.files").exists()
    assert backup.read_bytes() == before


def test_existing_recovery_workspace_is_never_overwritten(archive, tmp_path):
    run, _, backup, _, title, _ = archive
    target = tmp_path / "collision.sqlite"
    prior = target.with_suffix(".sqlite.files") / "prior-sync"
    prior.mkdir(parents=True, mode=0o700)
    existing = prior / title
    existing.write_bytes(b"previous recovery bytes")
    before = backup.read_bytes()
    result = run("--db", target, "restore", backup)
    assert result.returncode == 1 and b"compatibility invoked" not in result.stderr
    assert not target.exists() and existing.read_bytes() == b"previous recovery bytes"
    assert backup.read_bytes() == before
    assert not list(tmp_path.glob(".memory-rust-restore-*"))


def test_failed_detach_rolls_back_staged_copy(archive, tmp_path):
    run, _, backup, _, _, _ = archive
    # Valid SQLite and valid recovery payload, but malformed provenance makes
    # native detachment fail after the private staged copy has been created.
    with sqlite3.connect(backup) as db:
        db.execute("INSERT OR REPLACE INTO settings VALUES('restored_from','not-json')")
    before = backup.read_bytes()
    target = tmp_path / "bad-detach.sqlite"
    result = run("--db", target, "restore", backup)
    assert result.returncode == 1 and b"compatibility invoked" not in result.stderr
    assert not target.exists() and not target.with_suffix(".sqlite.files").exists()
    assert not list(tmp_path.glob(".memory-rust-restore-*"))
    assert backup.read_bytes() == before


def test_single_legacy_maintenance_receipt_is_accepted(archive):
    from ai_memory.archive_files import _verify_backup_copy

    binary = os.environ.get("AI_MEMORY_RUST_MAINTENANCE_TEST_BIN")
    if not binary:
        pytest.skip("requires compiled maintenance binary")
    _, _, backup, _, _, _ = archive
    before = backup.read_bytes()
    _verify_backup_copy(Path(binary), backup)
    assert backup.read_bytes() == before


def test_mixed_maintenance_receipt_is_accepted(archive):
    from ai_memory.archive_files import _verify_backup_copy

    binary = os.environ.get("AI_MEMORY_RUST_MAINTENANCE_TEST_BIN")
    if not binary:
        pytest.skip("requires compiled maintenance binary")
    _, _, backup, _, _, _ = archive
    add_current_pending(backup)
    before = backup.read_bytes()
    _verify_backup_copy(Path(binary), backup)
    assert backup.read_bytes() == before
