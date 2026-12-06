"""Fail-closed writer admission tested with private archives and real CLI subprocesses."""

import os
import socket
import sqlite3
import subprocess
import sys
from contextlib import closing

import pytest
from test_archive_cli_writer_handoff import _build, _lease, _run, _selected
from test_archive_cli_writer_handoff import rehearsal as _rehearsal

from ai_memory.archive_writer_admission import (
    WriterAdmissionRefused,
    capture_writer_witness,
    require_writer_activation,
    require_writer_rollback,
)
from ai_memory.store import Store

rehearsal = _rehearsal


def test_same_uid_unix_peer_cannot_authorize_activation():
    left, right = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
    with left, right:
        with pytest.raises(WriterAdmissionRefused, match="^writer_uid_not_isolated$"):
            require_writer_activation(left)


def test_cli_preserves_old_archive_and_only_wal_changes_force_reconciliation(rehearsal):
    root, legacy, binary, conversation, replay, _ = rehearsal
    backup = root / "portable.sqlite"
    successor = root / "successor.sqlite"
    with _lease(root) as lease:
        _selected(root, legacy)
        require_old = capture_writer_witness(legacy)
        _run(root, lease, "--db", legacy, "backup", backup)
        assert _build(root, lease, backup, replay, successor, binary)["exact_replays"] == 1
        assert capture_writer_witness(legacy) == require_old

        with Store(successor, existing=True) as owner:
            witness = capture_writer_witness(successor)
            with pytest.raises(WriterAdmissionRefused, match="^writer_access_boundary_unverified$"):
                require_writer_rollback(successor, witness)
            owner.connection.execute("PRAGMA wal_autocheckpoint=0")
            before = successor.read_bytes()
            _run(root, lease, "--db", successor, "build")
            # SQLite stores small ordinary mutations in committed WAL frames.
            assert successor.read_bytes() == before
            assert os.stat(str(successor) + "-wal").st_size > 32
            with pytest.raises(WriterAdmissionRefused, match="^new_state_requires_reconciliation$"):
                require_writer_rollback(successor, witness)
            shown = _run(root, lease, "--db", successor, "show", conversation)
            assert shown["id"] == conversation
        assert capture_writer_witness(legacy) == require_old


def test_witness_covers_exact_text_after_nul_and_identity_replacement(rehearsal):
    root, legacy, *_ = rehearsal
    with _lease(root):
        witness = capture_writer_witness(legacy)
        with pytest.raises(WriterAdmissionRefused, match="^new_state_requires_reconciliation$"):
            require_writer_rollback(legacy, witness, acknowledged_write=True)
        with Store(legacy, existing=True) as store, store.connection:
            store.connection.execute(
                "UPDATE messages SET text=text || 'changed' WHERE id=(SELECT min(id) FROM messages)"
            )
        with pytest.raises(WriterAdmissionRefused, match="^new_state_requires_reconciliation$"):
            require_writer_rollback(legacy, witness)
        witness = capture_writer_witness(legacy)
        replacement = root / "replacement.sqlite"
        replacement.write_bytes(legacy.read_bytes())
        replacement.chmod(0o600)
        os.replace(replacement, legacy)
        with pytest.raises(WriterAdmissionRefused, match="^archive_identity_unverified$"):
            require_writer_rollback(legacy, witness)


def test_witness_refuses_a_commit_observed_during_its_snapshot(tmp_path, monkeypatch):
    from ai_memory import archive_writer_admission as admission

    path = tmp_path / "synthetic.sqlite"
    with Store(path) as writer:
        writer.archive_instance_id()
        stable = capture_writer_witness(path)
        original = admission._state

        def state_with_competing_commit(reader):
            pinned = original(reader)
            assert pinned == stable._digest
            with writer.connection:
                writer.connection.execute(
                    "INSERT INTO settings(key,value) VALUES('synthetic_cutover_probe','true')"
                )
            return pinned

        with monkeypatch.context() as patch:
            patch.setattr(admission, "_state", state_with_competing_commit)
            with pytest.raises(WriterAdmissionRefused, match="^archive_state_unverified$"):
                capture_writer_witness(path)

        assert capture_writer_witness(path) != stable


def test_uncommitted_wal_change_does_not_invalidate_committed_witness(tmp_path):
    path = tmp_path / "synthetic.sqlite"
    with Store(path) as writer:
        writer.archive_instance_id()
        stable = capture_writer_witness(path)
        writer.connection.execute("BEGIN IMMEDIATE")
        writer.connection.execute(
            "INSERT INTO settings(key,value) VALUES('synthetic_cutover_probe','true')"
        )
        try:
            assert capture_writer_witness(path) == stable
        finally:
            writer.connection.rollback()
        assert capture_writer_witness(path) == stable


def test_witness_refuses_external_commit_then_revert_despite_identical_digest(
    tmp_path, monkeypatch
):
    from ai_memory import archive_writer_admission as admission

    path = tmp_path / "synthetic.sqlite"
    with Store(path) as owner:
        owner.archive_instance_id()
        assert owner.connection.execute("PRAGMA journal_mode").fetchone()[0] == "wal"
        stable = admission.capture_writer_witness(path)
        calculate = admission._state

        def snapshot_with_transient_commits(reader):
            digest = calculate(reader)
            assert digest == stable._digest
            subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-c",
                    """
import sqlite3
import sys

with sqlite3.connect(sys.argv[1]) as db:
    db.execute("INSERT INTO settings(key,value) VALUES('synthetic_transient','true')")
    db.commit()
    assert db.execute(
        "SELECT count(*) FROM settings WHERE key='synthetic_transient'"
    ).fetchone() == (1,)
    db.execute("DELETE FROM settings WHERE key='synthetic_transient'")
    db.commit()
""",
                    str(path),
                ],
                check=True,
                timeout=10,
            )
            with closing(sqlite3.connect(path)) as fresh:
                assert calculate(fresh) == stable._digest
            return digest

        with monkeypatch.context() as patch:
            patch.setattr(admission, "_state", snapshot_with_transient_commits)
            with pytest.raises(
                admission.WriterAdmissionRefused, match="^archive_state_unverified$"
            ):
                admission.capture_writer_witness(path)
        assert admission.capture_writer_witness(path) == stable
