"""Ordinary backup caller admission and executable qualification (synthetic only)."""

import json
import os
import shutil
import sqlite3
import subprocess
import sys
from pathlib import Path

import pytest

from ai_memory import _native_helpers, archive_files
from ai_memory.diagnostics import PublicInputError
from ai_memory.store import Store

REPORT = {
    "schema_version": 3,
    "integrity_ok": True,
    "pending_snapshots": 0,
    "immutable_snapshots": 0,
    "legacy_snapshots": 0,
    "recovery_bytes": 0,
    "recovery_within_native_restore_limits": True,
}


@pytest.fixture
def package(tmp_path, monkeypatch):
    if sys.platform != "linux" or os.uname().machine != "x86_64" or os.geteuid() == 0:
        pytest.skip("unprivileged Linux x86-64 native route")
    package = tmp_path / "package"
    package.mkdir(mode=0o700)
    monkeypatch.setattr(archive_files, "__file__", str(package / "archive_files.py"))
    monkeypatch.setattr(_native_helpers, "bundled_helper", lambda name: None)
    return package


def stand_in(package):
    path = package / "memory-rust-maintenance"
    path.write_bytes(b"synthetic stand-in; subprocess is mocked")
    path.chmod(0o700)
    return path


def test_missing_helper_keeps_portable_backup(package, tmp_path, monkeypatch):
    monkeypatch.setenv("PATH", str(package))
    monkeypatch.setattr(subprocess, "run", lambda *a, **k: pytest.fail("unexpected process"))
    with Store(tmp_path / "source.sqlite") as store:
        assert archive_files.backup_archive(store, tmp_path / "out.sqlite")["schema"] == 3


def test_present_untrusted_helper_refused(package, tmp_path):
    binary = stand_in(package)
    binary.chmod(0o777)
    with Store(tmp_path / "source.sqlite") as store:
        with pytest.raises(PublicInputError, match="verifier unavailable"):
            archive_files.backup_archive(store, tmp_path / "out.sqlite")
    assert not (tmp_path / "out.sqlite").exists()


def test_qualified_caller_invokes_private_closed_copy(package, tmp_path, monkeypatch):
    binary = stand_in(package)
    observed = []

    def run(args, **kwargs):
        assert args[0] == binary
        observed.append(args[1])
        if args[1] == "--maintenance-protocol":
            return subprocess.CompletedProcess(args, 0, b"memory-rust-maintenance-backup-v1\n", b"")
        stage = args[2]
        assert stage.parent.stat().st_mode & 0o777 == 0o700
        assert stage.stat().st_mode & 0o777 == 0o600
        assert not stage.with_name(stage.name + "-wal").exists()
        assert not (tmp_path / "out.sqlite").exists()
        with sqlite3.connect(stage.as_uri() + "?mode=ro", uri=True) as db:
            assert db.execute("PRAGMA journal_mode").fetchone() == ("delete",)
            assert db.execute("PRAGMA user_version").fetchone() == (3,)
        return subprocess.CompletedProcess(args, 0, json.dumps(REPORT).encode(), b"")

    monkeypatch.setattr(subprocess, "run", run)
    output = tmp_path / "out.sqlite"
    with Store(tmp_path / "source.sqlite") as store:
        assert archive_files.backup_archive(store, output) == {"backup": str(output), "schema": 3}
    assert observed == ["--maintenance-protocol", "--verify-backup"]
    assert output.is_file()
    assert not list(tmp_path.glob(".memory-backup-verify-*"))


@pytest.mark.parametrize(
    "bad",
    [
        b"wrong capability",
        b"{}",
        json.dumps(dict(REPORT, schema_version=True)).encode(),
        json.dumps(dict(REPORT, pending_snapshots=1)).encode(),
        json.dumps(dict(REPORT, recovery_within_native_restore_limits=1)).encode(),
        json.dumps(dict(REPORT, extra="private")).encode(),
        b'{"schema_version":3,' + json.dumps(REPORT).encode()[1:],
        b"x" * 1025,
    ],
)
def test_native_refusal_never_publishes_or_falls_back(package, tmp_path, monkeypatch, bad):
    stand_in(package)

    def run(args, **kwargs):
        if args[1] == "--maintenance-protocol":
            response = bad if bad == b"wrong capability" else b"memory-rust-maintenance-backup-v1\n"
        else:
            response = bad
        return subprocess.CompletedProcess(args, 0, response, b"")

    monkeypatch.setattr(subprocess, "run", run)
    output = tmp_path / "out.sqlite"
    with Store(tmp_path / "source.sqlite") as store:
        with pytest.raises(PublicInputError):
            archive_files.backup_archive(store, output)
    assert not output.exists()
    assert not list(tmp_path.glob(".memory-backup-verify-*"))


@pytest.mark.parametrize("failure", ["exit", "timeout", "stderr", "mutation", "sidecar"])
def test_bad_stage_or_process_preserves_destination(package, tmp_path, monkeypatch, failure):
    stand_in(package)

    def run(args, **kwargs):
        if args[1] == "--maintenance-protocol":
            return subprocess.CompletedProcess(args, 0, b"memory-rust-maintenance-backup-v1\n", b"")
        if failure == "timeout":
            raise subprocess.TimeoutExpired(args, 30)
        if failure == "mutation":
            with args[2].open("ab") as file:
                file.write(b"changed")
        if failure == "sidecar":
            args[2].with_name(args[2].name + "-journal").write_bytes(b"fixture")
        return subprocess.CompletedProcess(
            args,
            1 if failure == "exit" else 0,
            json.dumps(REPORT).encode(),
            b"private fixture" if failure == "stderr" else b"",
        )

    monkeypatch.setattr(subprocess, "run", run)
    output = tmp_path / "out.sqlite"
    output.write_bytes(b"existing destination")
    with Store(tmp_path / "source.sqlite") as store:
        with pytest.raises(PublicInputError):
            archive_files.backup_archive(store, output)
    assert output.read_bytes() == b"existing destination"
    assert not list(tmp_path.glob(".memory-backup-verify-*"))


def test_real_binary_ordinary_backup_and_corrupt_refusal(package, tmp_path, monkeypatch):
    value = os.environ.get("AI_MEMORY_RUST_MAINTENANCE_TEST_BIN")
    if not value:
        pytest.skip("requires the actual compiled maintenance executable")
    binary = package / "memory-rust-maintenance"
    shutil.copyfile(Path(value), binary)
    binary.chmod(0o700)
    run = subprocess.run
    observed = []

    def record(args, **kwargs):
        observed.append(args[1])
        return run(args, **kwargs)

    monkeypatch.setattr(subprocess, "run", record)
    source = tmp_path / "source.sqlite"
    output = tmp_path / "out.sqlite"
    with Store(source) as store:
        store.set_setting("fixture", "safe")
        archive_files.backup_archive(store, output)
    assert observed == ["--maintenance-protocol", "--verify-backup"]
    with sqlite3.connect(output) as db:
        assert db.execute("SELECT value FROM settings WHERE key='fixture'").fetchone() == ('"safe"',)
        assert db.execute("PRAGMA integrity_check").fetchone() == ("ok",)
    assert output.stat().st_mode & 0o777 == 0o600
    # Corrupt a private source with an orphan, keeping it SQLite-readable.
    with sqlite3.connect(source) as db:
        db.execute("PRAGMA foreign_keys=OFF")
        db.execute("INSERT INTO outbound_revisions VALUES('missing',1,3,'bad',X'00')")
    failed = tmp_path / "failed.sqlite"
    with Store(source, existing=True) as store:
        with pytest.raises(PublicInputError, match="Archive integrity check failed"):
            archive_files.backup_archive(store, failed)
    assert not failed.exists()
    assert observed[-2:] == ["--maintenance-protocol", "--verify-backup"]


@pytest.mark.parametrize("outcome", ["ok", "source_changed", "refused"])
def test_native_copy_rechecks_source_after_verifier(package, tmp_path, monkeypatch, outcome):
    from contextlib import closing

    maintenance = stand_in(package)
    cli = package / "memory-rust-cli"
    monkeypatch.setattr(_native_helpers, "bundled_helper", lambda name: cli)
    source = tmp_path / "source.sqlite"
    output = tmp_path / "out.sqlite"
    observed = []

    def run(args, **kwargs):
        observed.append(args[1])
        if args[0] == cli:
            assert args[1] == "--owner-backup-staging"
            stage = args[3]
            with closing(sqlite3.connect(source)) as reader:
                with closing(sqlite3.connect(stage)) as dest:
                    reader.backup(dest)
                    dest.execute("PRAGMA journal_mode=DELETE")
            stage.chmod(0o600)
            return subprocess.CompletedProcess(args, 0, b"memory-rust-backup-v1\n", b"")
        assert args[0] == maintenance
        if args[1] == "--maintenance-protocol":
            return subprocess.CompletedProcess(args, 0, b"memory-rust-maintenance-backup-v1\n", b"")
        assert args[1] == "--verify-backup"
        if outcome == "source_changed":
            with closing(sqlite3.connect(source)) as outsider, outsider:
                outsider.execute("INSERT INTO settings VALUES('external_fixture','true')")
        return subprocess.CompletedProcess(
            args, int(outcome == "refused"), json.dumps(REPORT).encode(), b""
        )

    monkeypatch.setattr(subprocess, "run", run)
    with Store(source) as store:
        if outcome == "ok":
            assert archive_files.backup_archive(store, output)["schema"] == 3
            assert output.exists()
        else:
            match = "Archive changed during backup" if outcome == "source_changed" else "integrity check failed"
            with pytest.raises(PublicInputError, match=match):
                archive_files.backup_archive(store, output)
            assert not output.exists()
    assert observed == ["--maintenance-protocol", "--owner-backup-staging", "--verify-backup"]
    assert not list(tmp_path.glob(".memory-backup-stage-*"))


@pytest.mark.parametrize("native_copy", [False, True])
def test_source_commit_during_capability_probe_refuses_backup(package, tmp_path, monkeypatch, native_copy):
    from contextlib import closing

    maintenance = stand_in(package)
    cli = package / "memory-rust-cli"
    monkeypatch.setattr(_native_helpers, "bundled_helper", lambda name: cli if native_copy else None)
    source = tmp_path / "source.sqlite"
    output = tmp_path / "out.sqlite"
    observed = []

    def run(args, **kwargs):
        observed.append(args[1])
        assert args == [maintenance, "--maintenance-protocol"]
        with closing(sqlite3.connect(source)) as outsider, outsider:
            outsider.execute("INSERT INTO settings VALUES('external_probe_fixture','true')")
        return subprocess.CompletedProcess(args, 0, b"memory-rust-maintenance-backup-v1\n", b"")

    monkeypatch.setattr(subprocess, "run", run)
    with Store(source) as store:
        with pytest.raises(PublicInputError, match="Archive changed during backup"):
            archive_files.backup_archive(store, output)
        assert store.get_setting("external_probe_fixture") is True
    assert observed == ["--maintenance-protocol"]
    assert not output.exists()
    assert not list(tmp_path.glob(".memory-backup-*"))
