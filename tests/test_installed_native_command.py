"""Exercise the installed Rust entry executable, not a checkout launcher."""

import json
import os
import shutil
import sqlite3
import subprocess
import sys
import uuid
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.store import Store


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1",
    reason="run in the installed Rust-first Linux wheel",
)
def test_installed_native_entrypoint_can_run_without_compatibility_for_protected_reads(tmp_path):
    import fcntl

    if os.geteuid() == 0:
        pytest.skip("protected read requires a non-root account")
    bindir = Path(sys.executable).absolute().parent
    command = bindir / "ai-memory"
    shim = bindir / "ai-memory-python"
    saved = bindir / "ai-memory-python.test-disabled"
    assert command.read_bytes().startswith(b"\x7fELF")
    assert shim.is_file() and not saved.exists()
    ordinary = subprocess.run(
        [command, "--help"], cwd=tmp_path, capture_output=True, check=True, timeout=10
    )
    assert ordinary.stdout.startswith(b"usage: ai-memory ")
    outside = tmp_path / "fixture"
    outside.mkdir(mode=0o700)
    db = outside / "archive.sqlite"
    with Store(db) as store:
        key = store.ingest(conversation(title="Монгол 🦀"))
        expected = store.status(), store.get_conversation(key)
        expected_backup = list(store.connection.iterdump())
        original_instance = store.get_setting("archive_instance_id")
        files = [db, db.with_suffix(".sqlite-wal"), db.with_suffix(".sqlite-shm")]
        lock = db.with_suffix(".sqlite.sync.lock")
        lock.touch(mode=0o600)
        shim.rename(saved)
        try:
            fresh = tmp_path / "native-private" / "fresh-native.sqlite"
            made = subprocess.run(
                [command, "--db", fresh, "init"],
                cwd=tmp_path,
                capture_output=True,
                check=True,
                timeout=5,
            )
            assert not made.stderr and fresh.stat().st_mode & 0o777 == 0o600
            assert fresh.parent.stat().st_mode & 0o777 == 0o700
            assert not list(fresh.parent.glob(".memory-init-rust-*"))
            with Store(fresh, existing=True) as empty:
                assert json.loads(made.stdout) == empty.status()
                assert empty.connection.execute("PRAGMA user_version").fetchone()[0] == 3
                fresh_identity = empty.get_setting("archive_instance_id")
                assert fresh_identity == uuid.UUID(hex=fresh_identity).hex
                assert uuid.UUID(hex=fresh_identity).version == 4
            configured = tmp_path / "configured.sqlite"
            storage = tmp_path / "synthetic-auth-source.json"
            ready = subprocess.run(
                [
                    command,
                    "--db",
                    configured,
                    "init",
                    "--storage",
                    storage,
                    "--notebook-id",
                    "synthetic-notebook",
                ],
                cwd=tmp_path,
                capture_output=True,
                check=True,
                timeout=5,
            )
            assert not ready.stderr and not storage.exists()
            with Store(configured, existing=True) as owner:
                configured_identity = owner.get_setting("archive_instance_id")
                assert configured_identity != fresh_identity
                assert uuid.UUID(hex=configured_identity).version == 4
                assert owner.get_setting("notebook_id") == "synthetic-notebook"
                assert owner.get_setting("storage_path") == str(storage)
                assert json.loads(ready.stdout) == owner.status()
            # argparse accepts attached long-option values. The installed
            # native setup route must not require its Python sibling for them.
            attached = tmp_path / "attached.sqlite"
            attached_storage = tmp_path / "synthetic=auth-source.json"
            attached_ready = subprocess.run(
                [
                    command,
                    f"--db={attached}",
                    "init",
                    "--notebook-id=synthetic-notebook",
                    f"--storage={attached_storage}",
                ],
                cwd=tmp_path,
                capture_output=True,
                check=True,
                timeout=5,
            )
            assert attached_ready.stdout == ready.stdout
            assert attached_ready.stderr == ready.stderr == b""
            assert attached.stat().st_mode & 0o777 == 0o600
            assert not attached_storage.exists()
            with Store(attached, existing=True) as owner:
                assert owner.get_setting("notebook_id") == "synthetic-notebook"
                assert owner.get_setting("storage_path") == str(attached_storage)
                assert json.loads(attached_ready.stdout) == owner.status()
            # Reuse the existing fail-closed initializer: attached options
            # must not permit creation when an old sidecar is present.
            refused = tmp_path / "attached-refused.sqlite"
            refused_wal = refused.with_suffix(".sqlite-wal")
            refused_wal.write_bytes(b"preserve this sidecar")
            failed = subprocess.run(
                [command, "--db", refused, "init", "--notebook-id=synthetic-notebook"],
                cwd=tmp_path,
                capture_output=True,
                check=False,
                timeout=5,
            )
            assert failed.returncode == 1 and failed.stderr == b""
            assert json.loads(failed.stdout)["error"]["code"] == (
                "archive_initialization_sidecars_present"
            )
            assert not refused.exists()
            assert refused_wal.read_bytes() == b"preserve this sidecar"
            dangling = tmp_path / "unsafe-init.sqlite"
            sidecar = dangling.with_suffix(".sqlite-wal")
            sidecar.write_bytes(b"old sidecar must remain")
            rejected = subprocess.run(
                [command, "--db", dangling, "init"],
                cwd=tmp_path,
                capture_output=True,
                check=False,
                timeout=5,
            )
            assert rejected.returncode == 1
            assert (
                json.loads(rejected.stdout)["error"]["code"]
                == "archive_initialization_sidecars_present"
            )
            assert not dangling.exists() and sidecar.read_bytes() == b"old sidecar must remain"
            for file in files:
                file.chmod(0o400)
            outside.chmod(0o500)
            observed = [
                subprocess.run(
                    [command, "--db", db, *args],
                    cwd=tmp_path,
                    capture_output=True,
                    check=True,
                    timeout=5,
                )
                for args in (["status"], ["show", key])
            ]
            assert all(not result.stderr for result in observed)
            assert tuple(json.loads(result.stdout) for result in observed) == expected
            backup = tmp_path / "Монгол archive.sqlite"
            backup_args = [command, "--db", db, "backup", backup]
            original = [path.read_bytes() for path in files]
            copied = subprocess.run(backup_args, capture_output=True, check=True, timeout=10)
            assert copied.stderr == b""
            assert (
                copied.stdout
                == (
                    json.dumps({"backup": str(backup), "schema": 3}, indent=2, ensure_ascii=False)
                    + "\n"
                ).encode()
            )
            assert backup.stat().st_mode & 0o777 == 0o600
            with sqlite3.connect(backup) as portable:
                assert portable.execute("PRAGMA journal_mode").fetchone() == ("delete",)
                assert list(portable.iterdump()) == expected_backup
            baseline = backup.read_bytes()
            exists = subprocess.run(backup_args, capture_output=True, check=False, timeout=10)
            assert exists.returncode == 1
            assert json.loads(exists.stdout)["error"]["code"] == "invalid_configuration"
            assert backup.read_bytes() == baseline
            waiting_backup = tmp_path / "cannot-backup-while-held.sqlite"
            with lock.open("rb") as held:
                fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
                busy = subprocess.run(
                    [*backup_args[:-1], waiting_backup],
                    capture_output=True,
                    check=False,
                    timeout=10,
                )
                assert busy.returncode == 1 and not waiting_backup.exists()
                assert json.loads(busy.stdout)["error"]["code"] == "operation_failed"
            blocked_path = tmp_path / "unused.sqlite"
            dangling = tmp_path / "unused.sqlite-wal"
            dangling.symlink_to(tmp_path / "missing")
            blocked = subprocess.run(
                [*backup_args[:-1], blocked_path], capture_output=True, check=False, timeout=10
            )
            assert blocked.returncode == 1 and not blocked_path.exists() and dangling.is_symlink()
            assert not list(tmp_path.glob(".memory-rust-backup-*"))
            assert [path.read_bytes() for path in files] == original
            restored = tmp_path / "Сэргээсэн archive.sqlite"
            restored_args = [command, "--db", restored, "restore", backup]
            imported = subprocess.run(restored_args, capture_output=True, check=True, timeout=10)
            assert imported.stderr == b""
            assert restored.stat().st_mode & 0o777 == 0o600
            workspace = restored.with_suffix(".sqlite.files")
            assert workspace.stat().st_mode & 0o777 == 0o700
            with Store(restored, existing=True) as detached:
                assert detached.get_conversation(key) == expected[1]
                assert detached.get_setting("archive_instance_id") != original_instance
                assert detached.get_setting("restored_from") == {
                    "archive_instance_id": original_instance,
                    "notebook_id": None,
                }
                assert detached.get_setting("tui_auto_sync") is False
                assert (
                    imported.stdout
                    == (
                        json.dumps(
                            {"restored": str(restored), "status": detached.status()},
                            indent=2,
                            ensure_ascii=False,
                        )
                        + "\n"
                    ).encode()
                )
            prior = restored.read_bytes()
            refused = subprocess.run(restored_args, capture_output=True, check=False, timeout=10)
            assert refused.returncode == 1 and restored.read_bytes() == prior
            assert backup.read_bytes() == baseline
            assert not list(tmp_path.glob(".memory-rust-restore-*"))
            # Unported calls never pick a Python command from PATH or cwd.
            malicious = tmp_path / shim.name
            malicious.write_text("#!/bin/sh\nprintf 'wrong launcher\\n'\n")
            malicious.chmod(0o755)
            blocked = subprocess.run(
                [command, "--help"],
                cwd=tmp_path,
                env={"PATH": str(tmp_path)},
                capture_output=True,
                check=False,
                timeout=5,
            )
            assert blocked.returncode == 1 and not blocked.stdout
            assert b"compatibility command unavailable" in blocked.stderr
        finally:
            outside.chmod(0o700)
            for file in files:
                file.chmod(0o600)
            saved.rename(shim)


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1",
    reason="run in the installed Rust-first Linux wheel",
)
def test_installed_cli_owns_ordinary_writable_archive_reads(tmp_path):
    if os.geteuid() == 0:
        pytest.skip("native WAL reader requires a non-root account")
    bindir = Path(sys.executable).absolute().parent
    shim = bindir / "ai-memory-python"
    saved = bindir / "ai-memory-python.test-disabled"
    db = tmp_path / "archive.sqlite"
    with Store(db) as store:
        key = store.ingest(conversation(title="Өдөр тутмын Rust уншилт"))
        status = store.status()
        show = store.get_conversation(key)
        expected_backup = list(store.connection.iterdump())
    wal = db.with_suffix(".sqlite-wal")
    shm = db.with_suffix(".sqlite-shm")
    assert not wal.exists() and not shm.exists()
    original = db.read_bytes()
    shim.rename(saved)
    try:

        def read(*verb):
            return subprocess.run(
                [bindir / "ai-memory", "--db", db, *verb],
                capture_output=True,
                timeout=10,
            )

        for verb, expected in (
            (("status",), status),
            (("show", key), show),
            (("auto", "status"), {"automatic_publication": False, "notebook_configured": False}),
        ):
            answer = read(*verb)
            assert (answer.returncode, answer.stderr, json.loads(answer.stdout)) == (
                0,
                b"",
                expected,
            )
        assert db.read_bytes() == original
        assert not wal.exists() and not shm.exists()
        # The new archive has no lock yet. Rust creates the same permanent
        # cooperative lock before publishing its portable copy.
        lock = db.with_suffix(".sqlite.sync.lock")
        assert not lock.exists()
        saved_backup = tmp_path / "ordinary-backup.sqlite"
        copied = read("backup", saved_backup)
        assert copied.returncode == 0 and not copied.stderr
        assert lock.stat().st_mode & 0o777 == 0o600
        with sqlite3.connect(saved_backup) as out:
            assert list(out.iterdump()) == expected_backup
        assert db.read_bytes() == original
        assert not wal.exists() and not shm.exists()
        with Store(db, existing=True) as store:
            store.set_setting("tui_auto_sync", True)
            assert json.loads(read("auto", "status").stdout)["automatic_publication"] is True
            assert json.loads(read("status").stdout) == store.status()
            before = [line for line in store.connection.iterdump() if "'tui_auto_sync'" not in line]
            disabled = read("auto", "off")
            assert disabled.returncode == 0 and not disabled.stderr
            assert json.loads(disabled.stdout) == {
                "automatic_publication": False,
                "notebook_configured": False,
            }
            assert store.get_setting("tui_auto_sync") is False
            assert [
                line for line in store.connection.iterdump() if "'tui_auto_sync'" not in line
            ] == before
            store.set_setting("tui_auto_sync", True)
        assert not wal.exists() and not shm.exists()
        assert read("auto", "off").returncode == 0
        assert json.loads(read("auto", "status").stdout)["automatic_publication"] is False
        assert not wal.exists() and not shm.exists()
        poison = tmp_path / "not-a-sidecar"
        poison.write_bytes(b"synthetic sentinel")
        wal.symlink_to(poison)
        denied = read("status")
        assert denied.returncode == 1
        assert json.loads(denied.stdout)["error"]["code"] == "native_status_unavailable"
        assert wal.is_symlink() and poison.read_bytes() == b"synthetic sentinel"
    finally:
        saved.rename(shim)


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1",
    reason="run in the installed Rust-first Linux wheel",
)
def test_installed_restore_keeps_verified_pending_snapshot_out_of_the_new_queue(tmp_path):
    if os.geteuid() == 0:
        pytest.skip("native archive restore requires a non-root account")
    from ai_memory.segments import SegmentBuilder

    bindir = Path(sys.executable).absolute().parent
    command = bindir / "ai-memory"
    shim = bindir / "ai-memory-python"
    saved = bindir / "ai-memory-python.test-disabled"
    db = tmp_path / "source.sqlite"
    backup = tmp_path / "portable.sqlite"
    restored = tmp_path / "restored.sqlite"
    text = "Synthetic redacted snapshot 🦀\r\nМонгол хэл\r\n".encode()

    with Store(db) as owner:
        key = owner.ingest(conversation(title="pending snapshot test"))
        owner.set_setting("notebook_id", "synthetic-notebook")
        segment = SegmentBuilder(owner).build()[0]
        sid, rev = segment["id"], segment["revision"]
        with owner.connection:
            sha = owner.save_outbound(sid, rev, text)
            title = f"{sid}-r{rev}-{sha[:16]}.md"
            owner.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id) "
                "VALUES(?,?,?,'processing','synthetic-old-owner')",
                (sid, rev, title),
            )
            owner.connection.execute(
                "INSERT INTO source_map VALUES(?,?,?)", (sid, "synthetic-old-owner", rev)
            )
            owner.connection.execute(
                "INSERT INTO registered_sources VALUES(?)", ("synthetic-old-owner",)
            )
            owner.attest_source("synthetic-old-owner", sid, rev)
        expected = owner.get_conversation(key)
    shim.rename(saved)
    try:
        subprocess.run([command, "--db", db, "backup", backup], check=True, capture_output=True)
        original = backup.read_bytes()
        actual = subprocess.run(
            [command, "--db", restored, "restore", backup],
            check=True,
            capture_output=True,
            timeout=10,
        )
        assert not actual.stderr
        assert json.loads(actual.stdout)["restored"] == str(restored)
        prior = restored.with_suffix(".sqlite.files") / "prior-sync"
        retained = prior / title
        assert retained.read_bytes() == text
        assert prior.stat().st_mode & 0o777 == 0o700
        assert retained.stat().st_mode & 0o777 == 0o600
        with Store(restored, existing=True) as new:
            assert new.get_conversation(key) == expected
            assert new.get_setting("notebook_id") is None
            for table in ("sync_jobs", "source_map", "registered_sources", "source_receipts"):
                assert new.connection.execute(f"SELECT count(*) FROM {table}").fetchone()[0] == 0
            assert (
                new.connection.execute("SELECT snapshot FROM outbound_revisions").fetchone()[0]
                == text
            )
        assert backup.read_bytes() == original
        bad = tmp_path / "bad-portable.sqlite"
        shutil.copyfile(backup, bad)
        bad.chmod(0o600)
        with sqlite3.connect(bad) as db_bad:
            db_bad.execute("UPDATE outbound_revisions SET sha256=?", ("0" * 64,))
        denied = tmp_path / "must-not-publish.sqlite"
        refusal = subprocess.run(
            [command, "--db", denied, "restore", bad],
            capture_output=True,
            timeout=10,
        )
        assert refusal.returncode == 1
        assert not denied.exists() and not denied.with_suffix(".sqlite.files").exists()
        assert not list(tmp_path.glob(".memory-rust-restore-*"))
        assert backup.read_bytes() == original
    finally:
        saved.rename(shim)


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the bundled Linux MCP and native CLI executables",
)
def test_installed_native_mcp_refuses_missing_isolated_service_before_stdout(tmp_path):
    if os.geteuid() == 0:
        pytest.skip("isolated client must be unprivileged")
    bin_dir = Path(sys.executable).absolute().parent
    native = bin_dir / "ai-memory"
    sibling = bin_dir / "memory-rust-mcp-isolated"
    assert sibling.read_bytes().startswith(b"\x7fELF")
    result = subprocess.run(
        [
            native,
            "--isolated-socket",
            tmp_path / "absent.sock",
            "--isolated-service-uid",
            "23001" if os.geteuid() != 23001 else "23003",
            "--isolated-archive-id",
            "a" * 32,
            "mcp",
        ],
        cwd=tmp_path,
        input=b'{"jsonrpc":"2.0","id":1,"method":"ping"}\n',
        capture_output=True,
        timeout=4,
    )
    assert result.returncode != 0 and not result.stdout and result.stderr
    assert not (tmp_path / "data").exists()
    assert b"Traceback" not in result.stderr


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1",
    reason="run in the installed Rust-first Linux wheel",
)
def test_installed_docs_recovery_matches_python_without_compatibility(tmp_path):
    from ai_memory.segments import SegmentBuilder
    from ai_memory.web_docs_background import BACKGROUND_SESSION
    from ai_memory.web_docs_publication import docs_recovery, enable_web_docs

    bindir = Path(sys.executable).absolute().parent
    command, shim = bindir / "ai-memory", bindir / "ai-memory-python"
    saved = shim.with_name(shim.name + ".docs-recovery-disabled")
    assert command.read_bytes().startswith(b"\x7fELF") and shim.is_file() and not saved.exists()
    db = tmp_path / "recovery.sqlite"
    with Store(db) as store:

        def run(*args):
            return subprocess.run(
                [command, "--db", db, "docs-recovery", *args],
                cwd=tmp_path,
                capture_output=True,
                check=False,
                timeout=8,
            )

        def compare(*args):
            key = args[-1].split("=", 1)[-1] if args else None
            expected = json.dumps(docs_recovery(store, key), ensure_ascii=False, indent=2)
            answer = run(*args)
            assert (answer.returncode, answer.stdout, answer.stderr) == (
                0,
                (expected + "\n").encode(),
                b"",
            )
            assert b"private-target" not in answer.stdout

        shim.rename(saved)
        try:
            compare()
            store.set_setting("notebook_id", "synthetic-notebook")
            store.ingest(conversation(title="Recovery fixture"))
            sid = SegmentBuilder(store).build()[0]["id"]
            enable_web_docs(store, BACKGROUND_SESSION)
            with store.connection:
                store.connection.executemany(
                    "INSERT INTO google_docs_parts(segment_id,part,document_id,creating,linking) "
                    "VALUES (?,?,?,?,?)",
                    [
                        (sid, 0, None, 1, 0),
                        (sid, 1, None, 1, 0),
                        (sid, 2, "titled", 1, 0),
                        (sid, 3, "linked", 0, 1),
                        (sid, 4, "pending", 0, 1),
                        (sid, 5, "repair", 0, 0),
                        (sid, 6, "corrupt", 0, 1),
                        (sid, 7, "finished", 0, 0),
                    ],
                )
                store.connection.executemany(
                    "INSERT INTO checkpoints VALUES (?,?)",
                    [
                        (f"docs-create-name:{sid}:1", json.dumps("Recovery Монгол")),
                        (
                            "docs-web:pending",
                            '{"text":"private-target","pending":{"id":"nonce","text":"example"}}',
                        ),
                        ("docs-web:repair", '{"text":"private-target","repair":true}'),
                        ("docs-web:corrupt", '{"text":"private-target",'),
                    ],
                )
                store.connection.execute(
                    "INSERT INTO sync_jobs(segment_id,revision,title,stage,error,failure_phase) "
                    "VALUES(?,1,'synthetic','blocked','docs_web_reconciliation_required','prior_revision')",
                    (sid,),
                )
            before = list(store.connection.iterdump())
            compare()
            compare("--segment-id", sid)
            compare(f"--segment-id={sid}")
            compare("--segment-id", "unknown")
            assert list(store.connection.iterdump()) == before
        finally:
            saved.rename(shim)


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1",
    reason="run in the installed Rust-first Linux wheel",
)
@pytest.mark.parametrize(
    "case", ["eligible", "uncertain", "lock", "sidecar", "public", "busy", "symlink"]
)
def test_installed_migration_preview_admits_only_a_closed_private_copy(tmp_path, case):
    import fcntl
    from contextlib import ExitStack

    from ai_memory.archive_files import backup_archive
    from ai_memory.mask_policy_migration import snapshot_plan
    from ai_memory.segments import SegmentBuilder
    from ai_memory.sync import SyncEngine

    bindir = Path(sys.executable).absolute().parent
    command, shim = bindir / "ai-memory", bindir / "ai-memory-python"
    saved = shim.with_name(shim.name + ".migration-preview-disabled")
    assert command.read_bytes().startswith(b"\x7fELF") and shim.is_file() and not saved.exists()
    snapshot = tmp_path / "closed.sqlite"
    ignored = tmp_path / "no-live-store" / "ignored.sqlite"
    with Store(tmp_path / "donor.sqlite") as store:
        store.ingest(conversation(title="Private test donor"))
        builder = SegmentBuilder(store)
        builder.build()
        SyncEngine(store, builder, None, tmp_path / "sync")._enqueue()
        if case == "uncertain":
            with store.connection:
                store.connection.execute("UPDATE sync_jobs SET stage='uncertain'")
        backup_archive(store, snapshot)
    before = snapshot.read_bytes()
    path = snapshot
    with ExitStack() as stack:
        if case == "lock":
            snapshot.with_name(snapshot.name + ".publish-worker.lock").touch()
        if case == "sidecar":
            snapshot.with_name(snapshot.name + "-journal").touch()
        if case == "public":
            snapshot.chmod(0o644)
        if case == "busy":
            file = stack.enter_context(snapshot.open("rb"))
            fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if case == "symlink":
            path = snapshot.with_name("link-to-closed.sqlite")
            path.symlink_to(snapshot)
        expected = snapshot_plan(path)
        assert expected["candidate_jobs"] == int(case == "eligible")
        assert expected["applied"] is False and expected["remote_verified"] is False
        shim.rename(saved)
        try:
            answer = subprocess.run(
                [command, "--db", ignored, "masking-migration-plan", "--snapshot", path.name],
                cwd=tmp_path,
                check=False,
                capture_output=True,
                timeout=8,
            )
        finally:
            saved.rename(shim)
        assert (answer.returncode, answer.stdout, answer.stderr) == (
            int(bool(expected["blocked"])),
            (json.dumps(expected, indent=2) + "\n").encode(),
            b"",
        )
    assert snapshot.read_bytes() == before and not ignored.parent.exists()
    assert not snapshot.with_name(snapshot.name + "-wal").exists()
    assert not snapshot.with_name(snapshot.name + "-shm").exists()


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1",
    reason="run in the installed Rust-first Linux wheel",
)
@pytest.mark.parametrize("case", ["unbound", "disabled", "fresh", "busy", "retry", "due"])
def test_installed_automatic_sync_rust_idle_owns_exact_scheduler_admission(tmp_path, case):
    import fcntl
    from contextlib import ExitStack

    from ai_memory.segments import SegmentBuilder
    from ai_memory.sync import SyncEngine

    bindir = Path(sys.executable).absolute().parent
    command, shim = bindir / "ai-memory", bindir / "ai-memory-python"
    db = tmp_path / "native-auto.sqlite"
    assert command.read_bytes().startswith(b"\x7fELF") and shim.is_file()
    marker = tmp_path / "compatibility-child"
    tripwire = tmp_path / "guard"
    tripwire.mkdir()
    (tripwire / "sitecustomize.py").write_text(
        f"import os, pathlib\npathlib.Path({str(marker)!r}).touch()\nos._exit(73)\n"
    )
    with Store(db) as store, ExitStack() as stack:
        if case != "unbound":
            store.set_setting("notebook_id", "synthetic")
        store.set_setting("tui_auto_sync", case != "disabled")
        if case in {"retry", "due"}:
            store.ingest(conversation(title="Automatic gate fixture"))
            builder = SegmentBuilder(store)
            builder.build()
            SyncEngine(store, builder, None, tmp_path / "sync")._enqueue()
            if case == "retry":
                with store.connection:
                    store.connection.execute(
                        "UPDATE sync_jobs SET stage='blocked',next_attempt=4250000000"
                    )
                assert store._auto_sync_due_python() == 4250000000
            else:
                assert store._auto_sync_due_python() == 0
        if case == "busy":
            lock = stack.enter_context(db.with_name(db.name + ".sync.lock").open("wb"))
            os.fchmod(lock.fileno(), 0o600)
            fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        before = list(store.connection.iterdump())
        answer = subprocess.run(
            [command, "--db", db, "sync", "--automatic"],
            cwd=tmp_path,
            env={**os.environ, "PYTHONPATH": str(tripwire)},
            check=False,
            capture_output=True,
            timeout=8,
        )
        assert (answer.returncode, answer.stdout, answer.stderr) == (
            73 if case == "due" else 0,
            b"",
            b"",
        )
        assert marker.exists() == (case == "due")
        assert list(store.connection.iterdump()) == before


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1",
    reason="run in the installed Rust-first Linux wheel",
)
def test_installed_opencode_json_source_preparation_matches_python(tmp_path, monkeypatch):
    from ai_memory import rust_opencode_json as oracle
    from ai_memory.collectors import selected_source

    helper = Path(oracle.__file__).with_name("memory-rust-codex-first")
    assert helper.read_bytes().startswith(b"\x7fELF")
    # Isolate only the lexical layout slice. The actual collector still
    # requires its private directory, source identity and sealed-packet guards.
    monkeypatch.setattr(oracle, "_private_dir", lambda path: None)
    modern = tmp_path / "Монгол" / "storage" / "session" / "project"
    cases = [
        modern / "ses_a.json",
        modern / "ses_A-9_0.json",
        modern / ("ses_" + "x" * 124 + ".json"),
        modern / ("ses_" + "x" * 125 + ".json"),
        modern / "ses_.json",
        modern / "ses_é.json",
        modern / "ses_a.JSON",
        modern / "ses_a.json.zst",
        modern / "msg_a.json",
        modern / "opencode.db",
        tmp_path / "storage" / "sessions" / "project" / "ses_a.json",
        tmp_path / "project" / "p" / "storage" / "session" / "info" / "ses_a.json",
        tmp_path / "wrong" / "session" / "project" / "ses_a.json",
    ]
    for source in cases:
        source.parent.mkdir(parents=True, exist_ok=True)
        source.write_bytes(b"synthetic; layout does not decode content")
        selected = selected_source(source)
        try:
            storage, sid = oracle._layout(selected)
            expected = {"storage": str(storage), "session_id": sid}
        except ValueError:
            expected = None
        observed = subprocess.run(
            [helper, "--private-opencode-json-source", selected],
            capture_output=True,
            timeout=5,
        )
        if expected is None:
            assert observed.returncode == 1
            assert observed.stdout == b""
            assert observed.stderr == b"archive_scope_refused\n"
        else:
            assert observed.returncode == 0 and observed.stderr == b""
            assert json.loads(observed.stdout) == expected
        assert source.read_bytes() == b"synthetic; layout does not decode content"

    # No filesystem lookup is part of this pure preparation step.
    absent = modern / "ses_missing.json"
    assert not absent.exists()
    ready = subprocess.run(
        [helper, "--private-opencode-json-source", absent],
        capture_output=True,
        check=True,
        timeout=5,
    )
    assert json.loads(ready.stdout) == {
        "storage": str(modern.parent.parent),
        "session_id": "ses_missing",
    }
    assert not absent.exists() and ready.stderr == b""
    for args in [
        ["--private-opencode-json-source"],
        ["--private-opencode-json-source", "storage/session/project/ses_a.json"],
        ["--private-opencode-json-source", str(modern / ".." / "project" / "ses_a.json")],
        ["--private-opencode-json-source", str(absent), "extra"],
    ]:
        refused = subprocess.run([helper, *args], capture_output=True, timeout=5)
        assert refused.returncode == 1
        assert refused.stdout == b"" and refused.stderr == b"archive_scope_refused\n"


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1",
    reason="run in the installed Rust-first Linux wheel",
)
def test_installed_opencode_selected_source_matches_python(tmp_path, monkeypatch):
    from ai_memory import rust_opencode_json as oracle
    from ai_memory.collectors import selected_source

    helper = Path(oracle.__file__).with_name("memory-rust-codex-first")
    # Compare selection, not authorization to read or write the archive.
    monkeypatch.setattr(oracle, "_private_dir", lambda path: None)
    root = tmp_path.resolve()
    project = root / "Монгол 🦀" / "storage" / "session" / "project"
    project.mkdir(parents=True)
    session = project / "ses_a.json"
    session.write_bytes(b"synthetic JSON")
    donor = root / "opencode.db"
    donor.write_bytes(b"synthetic donor")
    wrong = root / "wrong.json"
    wrong.write_bytes(b"synthetic wrong layout")
    alias = project / "ses_alias.json"
    alias.symlink_to(session)
    directory_alias = root / "alias"
    directory_alias.symlink_to(project, target_is_directory=True)
    donor_alias = root / "other"
    donor_alias.mkdir()
    (donor_alias / "opencode.db").symlink_to(donor)
    bad_name = project / "ses_.json"
    bad_name.write_bytes(b"synthetic invalid session name")
    cases = [
        str(session),
        str(donor),
        str(session.relative_to(root)),
        "opencode.db",
        "./opencode.db",
        str(project / ".." / "project" / session.name),
        str(project) + "//" + session.name,
        str(alias),
        str(directory_alias / session.name),
        str(donor_alias / "opencode.db"),
        str(wrong),
        str(bad_name),
        str(project / "ses_missing.json"),
        str(root / "missing" / "opencode.db"),
        str(root),
        str(project / "not-a-session.txt"),
    ]
    monkeypatch.chdir(root)
    for argument in cases:
        supplied = Path(argument)
        try:
            if supplied.suffix != ".json" and supplied.name != "opencode.db":
                raise ValueError
            selected = selected_source(supplied)
            is_sqlite = selected.name == "opencode.db"
            if not is_sqlite:
                oracle._layout(selected)
            expected = {"source": str(selected), "sqlite_donor": is_sqlite}
        except (OSError, ValueError):
            expected = None
        observed = subprocess.run(
            [helper, "--private-opencode-select-source", argument],
            cwd=root,
            capture_output=True,
            timeout=5,
        )
        if expected is None:
            assert (observed.returncode, observed.stdout, observed.stderr) == (
                1,
                b"",
                b"archive_scope_refused\n",
            )
        else:
            assert observed.returncode == 0 and observed.stderr == b""
            assert json.loads(observed.stdout) == expected

    # Home expansion is deliberately outside this bounded native slice.
    # No implicit user directory lookup or source creation is authorized.
    for args in [
        ["--private-opencode-select-source", "~/opencode.db"],
        ["--private-opencode-select-source"],
        ["--private-opencode-select-source", str(donor), "extra"],
    ]:
        refused = subprocess.run([helper, *args], capture_output=True, timeout=5)
        assert (refused.returncode, refused.stdout, refused.stderr) == (
            1,
            b"",
            b"archive_scope_refused\n",
        )
    assert session.read_bytes() == b"synthetic JSON"
    assert donor.read_bytes() == b"synthetic donor"
    assert alias.is_symlink() and directory_alias.is_symlink()
    assert not (project / "ses_missing.json").exists()


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1",
    reason="run in the installed Rust-first Linux wheel",
)
@pytest.mark.parametrize("case", ["unbound", "bound_empty", "bound_due"])
def test_installed_auto_enable_preserves_original_wake_path(tmp_path, case):
    from ai_memory.segments import SegmentBuilder
    from ai_memory.sync import SyncEngine

    command = Path(sys.executable).absolute().parent / "ai-memory"
    archive = tmp_path / "auto-enable.sqlite"
    marker = tmp_path / "compatibility-entry"
    tripwire = tmp_path / "tripwire"
    tripwire.mkdir()
    (tripwire / "sitecustomize.py").write_text(
        f"import os, pathlib\npathlib.Path({str(marker)!r}).touch()\nos._exit(73)\n"
    )
    with Store(archive) as store:
        if case != "unbound":
            store.set_setting("notebook_id", "synthetic")
        if case == "bound_due":
            store.ingest(conversation(title="Idle enable wake fixture"))
            builder = SegmentBuilder(store)
            builder.build()
            SyncEngine(store, builder, None, tmp_path / "sync")._enqueue()
        before = list(store.connection.iterdump())
        result = subprocess.run(
            [command, "--db", archive, "auto", "on"],
            cwd=tmp_path,
            env={**os.environ, "PYTHONPATH": str(tripwire)},
            capture_output=True,
            timeout=8,
        )
        if case == "bound_due":
            assert result.returncode == 73 and marker.exists()
            assert list(store.connection.iterdump()) == before
        else:
            assert result.returncode == 0 and not result.stderr and not marker.exists()
            assert json.loads(result.stdout) == {
                "automatic_publication": True,
                "notebook_configured": case == "bound_empty",
            }
            assert store.get_setting("tui_auto_sync") is True
