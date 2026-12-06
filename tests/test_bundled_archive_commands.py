import os
import sqlite3
import subprocess
import sys
from pathlib import Path

import pytest

from ai_memory import _native_helpers, archive_files, entrypoint
from ai_memory.diagnostics import PublicInputError
from ai_memory.store import Store


@pytest.fixture
def cli_binary(monkeypatch):
    path = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not path or sys.platform != "linux" or os.geteuid() == 0:
        pytest.skip("requires the compiled Linux native CLI and non-root account")
    expected = Path(path)

    def bundled(name):
        assert name == "memory-rust-cli"
        return expected

    monkeypatch.setattr(_native_helpers, "bundled_helper", bundled)
    return expected


def test_native_package_selector_is_relative_and_rejects_symlink(tmp_path, monkeypatch):
    if sys.platform != "linux" or os.uname().machine != "x86_64":
        pytest.skip("bundled wheels target Linux x86-64")
    monkeypatch.setattr(_native_helpers, "__file__", str(tmp_path / "_native_helpers.py"))
    monkeypatch.setenv("PATH", str(tmp_path / "external"))
    assert _native_helpers.bundled_helper("memory-rust-cli") is None
    external = tmp_path / "external"
    external.write_bytes(b"never executed")
    external.chmod(0o700)
    path = tmp_path / "memory-rust-cli"
    path.symlink_to(external)
    with pytest.raises(ValueError, match="helper unavailable"):
        _native_helpers.bundled_helper("memory-rust-cli")
    path.unlink()
    path.write_bytes(b"package-local stand-in")
    path.chmod(0o755)
    assert _native_helpers.bundled_helper("memory-rust-cli") == path
    path.chmod(0o777)
    with pytest.raises(ValueError, match="helper unavailable"):
        _native_helpers.bundled_helper("memory-rust-cli")
    with pytest.raises(ValueError, match="Unknown"):
        _native_helpers.bundled_helper("../native")


def test_normal_status_uses_installed_cli_without_managed_receipt(tmp_path, monkeypatch, capsys):
    if sys.platform != "linux" or os.geteuid() == 0:
        pytest.skip("unprivileged Linux route only")
    db = tmp_path / "fixture.sqlite"
    binary = tmp_path / "package/memory-rust-cli"
    monkeypatch.setattr(entrypoint, "_protected", lambda *_: (1,))
    monkeypatch.setattr(_native_helpers, "bundled_helper", lambda _: binary)
    monkeypatch.setattr(entrypoint, "_sealed_native", lambda *_: pytest.fail("managed path opened"))
    observed = []

    def run(args, **kwargs):
        observed.append(args[1:])
        assert kwargs["executable"] == os.fspath(binary)
        assert kwargs["pass_fds"] == ()
        response = (
            b"memory-rust-status-v1\n"
            if args[1:] == ["--supports-status"]
            else b'{"native":true}\n'
        )
        return subprocess.CompletedProcess(args, 0, response, b"")

    monkeypatch.setattr(subprocess, "run", run)
    assert entrypoint.main(["--db", str(db), "status"]) == 0
    assert capsys.readouterr().out == '{"native":true}\n'
    assert observed == [["--supports-status"], ["--db", str(db), "status"]]


def test_ordinary_backup_uses_native_copy(cli_binary, tmp_path, monkeypatch):
    path = tmp_path / "test.db"
    output = tmp_path / "backups" / "асуулт.db"
    monkeypatch.setattr(
        archive_files, "_publish_database", lambda *a, **k: pytest.fail("legacy copy opened")
    )
    with Store(path) as store:
        store.set_setting("native_fixture", "safe")
        assert archive_files.backup_archive(store, output) == {"backup": str(output), "schema": 3}
        with pytest.raises(PublicInputError, match="Destination already exists"):
            archive_files.backup_archive(store, output)
    assert output.stat().st_mode & 0o777 == 0o600
    with sqlite3.connect(output) as db:
        assert db.execute("PRAGMA journal_mode").fetchone()[0] == "delete"
        assert db.execute("PRAGMA quick_check").fetchone() == ("ok",)
        assert (
            db.execute("SELECT value FROM settings WHERE key='native_fixture'").fetchone()[0]
            == '"safe"'
        )
    assert not list(output.parent.glob(".memory-backup-stage-*"))


def test_concurrent_commit_prevents_native_backup_publication(cli_binary, tmp_path, monkeypatch):
    path = tmp_path / "archive.sqlite"
    output = tmp_path / "backup.sqlite"
    run = subprocess.run

    def interpose(*args, **kwargs):
        completed = run(*args, **kwargs)
        assert completed.returncode == 0
        with Store(path, existing=True) as outsider:
            outsider.set_setting("native_fixture", "committed later")
        return completed

    monkeypatch.setattr(subprocess, "run", interpose)
    with Store(path) as store:
        store.set_setting("native_fixture", "before")
        with pytest.raises(PublicInputError, match="Archive changed during backup"):
            archive_files.backup_archive(store, output)
        assert store.get_setting("native_fixture") == "committed later"
    assert not output.exists()
    assert not list(tmp_path.glob(".memory-backup-stage-*"))


def test_normal_status_uses_native_ordinary_wal(cli_binary, tmp_path, monkeypatch, capsys):
    from ai_memory import rust_cli_status

    db = tmp_path / "daily.sqlite"
    with Store(db) as store:
        expected = store.status()
    monkeypatch.setattr(rust_cli_status, "bundled_helper", lambda _: cli_binary)
    monkeypatch.setattr(Store, "status", lambda _: pytest.fail("ordinary command was not native"))
    assert entrypoint.main(["--db", str(db), "status"]) == 0
    import json

    assert json.loads(capsys.readouterr().out) == expected


def test_installed_wheel_uses_package_cli(tmp_path, monkeypatch, capsys):
    if not os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME"):
        pytest.skip("only run against the installed native wheel")
    for name in ("cli", "mcp", "native-discovery", "terminal"):
        binary = _native_helpers.bundled_helper(f"memory-rust-{name}")
        assert binary is not None
        assert binary.parent == Path(_native_helpers.__file__).resolve().parent

    db = tmp_path / "ordinary.sqlite"
    with Store(db) as store:
        expected = store.status()
    monkeypatch.setattr(Store, "status", lambda _: pytest.fail("ordinary status was not native"))
    monkeypatch.setattr(
        archive_files, "_publish_database", lambda *a, **k: pytest.fail("legacy backup opened")
    )
    assert entrypoint.main(["--db", str(db), "status"]) == 0
    import json

    assert json.loads(capsys.readouterr().out) == expected
    out = tmp_path / "actual-backup.sqlite"
    assert entrypoint.main(["--db", str(db), "backup", str(out)]) == 0
    assert json.loads(capsys.readouterr().out) == {"backup": str(out), "schema": 3}
    restored = tmp_path / "from-actual-wheel.sqlite"
    # Restore's reporting still calls Store.status after the staged writer
    # exits, so only forbid the portable disconnection here.
    monkeypatch.undo()
    monkeypatch.setattr(
        archive_files, "_detach_restored_archive", lambda *_: pytest.fail("legacy detach opened")
    )
    assert entrypoint.main(["--db", str(restored), "restore", str(out)]) == 0
    assert json.loads(capsys.readouterr().out)["restored"] == str(restored)


def test_normal_show_uses_native_ordinary_wal(cli_binary, tmp_path, monkeypatch, capsys):
    import json

    from test_store import conversation

    from ai_memory import rust_cli_status

    db = tmp_path / "ordinary.sqlite"
    payload = conversation(title="Монгол 🦀")
    with Store(db) as store:
        key = store.ingest(payload)
        expected = store.get_conversation(key)
    monkeypatch.setattr(rust_cli_status, "bundled_helper", lambda _: cli_binary)
    monkeypatch.setattr(
        Store, "get_conversation", lambda *_: pytest.fail("ordinary show fell back to Python")
    )
    assert entrypoint.main(["--db", str(db), "show", key]) == 0
    result = capsys.readouterr()
    assert not result.err
    assert json.loads(result.out) == expected


def test_normal_show_returns_legacy_missing_error(cli_binary, tmp_path, monkeypatch, capsys):
    import json

    from ai_memory import rust_cli_status

    db = tmp_path / "ordinary.sqlite"
    with Store(db):
        pass
    monkeypatch.setattr(rust_cli_status, "bundled_helper", lambda _: cli_binary)
    assert entrypoint.main(["--db", str(db), "show", "missing"]) == 1
    result = capsys.readouterr()
    assert not result.err
    assert json.loads(result.out)["error"]["code"] == "invalid_configuration"


def test_ordinary_restore_uses_native_disconnection(cli_binary, tmp_path, monkeypatch):
    from test_store import conversation

    from ai_memory.segments import SegmentBuilder

    original = tmp_path / "live-fixture.sqlite"
    backup = tmp_path / "backup.sqlite"
    restored = tmp_path / "restored.sqlite"
    with Store(original) as store:
        key = store.ingest(conversation())
        segment = SegmentBuilder(store).build()[0]["id"]
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("tui_auto_sync", True)
        store.set_setting("storage_path", "/synthetic/path-must-not-survive")
        old_id = store.get_setting("archive_instance_id")
        old_key = store.get_setting("receipt_key")
        with store.connection:
            store.connection.execute("INSERT INTO checkpoints VALUES('opencode:fixture','safe')")
            store.connection.execute("INSERT INTO checkpoints VALUES('remote:fixture','discard')")
        archive_files.backup_archive(store, backup)
    preserved = backup.read_bytes()
    reference = tmp_path / "portable.sqlite"
    with monkeypatch.context() as portable:
        portable.setattr(_native_helpers, "bundled_helper", lambda _: None)
        archive_files.restore_archive(reference, backup)
    with Store(reference, existing=True) as legacy:
        expected = tuple(
            legacy.connection.execute("SELECT key,value FROM checkpoints ORDER BY key")
        )
        expected = [tuple(row) for row in expected]
    monkeypatch.setattr(
        archive_files,
        "_detach_restored_archive",
        lambda *_: pytest.fail("restore fell back to Python disconnection"),
    )
    result = archive_files.restore_archive(restored, backup)
    assert result["restored"] == str(restored) and restored.exists()
    assert backup.read_bytes() == preserved
    with Store(restored, existing=True) as store:
        assert store.get_setting("archive_instance_id") != old_id
        assert store.get_setting("receipt_key") != old_key
        assert store.get_setting("notebook_id") is None
        assert store.get_setting("storage_path") is None
        assert store.get_setting("tui_auto_sync") is False
        assert store.get_setting("restored_from") == {
            "archive_instance_id": old_id,
            "notebook_id": "synthetic-notebook",
        }
        assert (
            store.connection.execute(
                "SELECT state FROM segments WHERE id=?", (segment,)
            ).fetchone()[0]
            == "retired"
        )
        assert [
            tuple(row)
            for row in store.connection.execute("SELECT key,value FROM checkpoints ORDER BY key")
        ] == expected
        assert ("opencode:fixture", "safe") in expected
        assert all(key != "remote:fixture" for key, _ in expected)
        assert store.get_conversation(key)["id"] == key


def test_restore_child_failure_leaves_no_output_or_workspace(cli_binary, tmp_path, monkeypatch):
    original = tmp_path / "live-fixture.sqlite"
    backup = tmp_path / "backup.sqlite"
    restored = tmp_path / "restored.sqlite"
    with Store(original) as store:
        archive_files.backup_archive(store, backup)

    def fail(args, **kwargs):
        assert args[1] == "--owner-detach-restore-staging"
        return subprocess.CompletedProcess(args, 1, b"", b"native diagnostic")

    monkeypatch.setattr(subprocess, "run", fail)
    with pytest.raises(PublicInputError, match="could not disconnect the staged copy"):
        archive_files.restore_archive(restored, backup)
    assert backup.is_file()
    assert not restored.exists() and not archive_files.workspace_for(restored).exists()
    assert not list(tmp_path.glob(".memory-restore-stage-*"))


def test_normal_auto_status_native_never_starts_the_worker(
    cli_binary, tmp_path, monkeypatch, capsys
):
    import json

    from ai_memory import auto_publish, rust_cli_status

    db = tmp_path / "auto.sqlite"
    with Store(db) as store:
        store.set_setting("notebook_id", "fixture-notebook")
        store.set_setting("tui_auto_sync", True)
    monkeypatch.setattr(rust_cli_status, "bundled_helper", lambda _: cli_binary)
    monkeypatch.setattr(auto_publish, "kick_sync", lambda *_: pytest.fail("status started sync"))
    seen = []
    run = subprocess.run

    def record(args, **kwargs):
        seen.append(list(args))
        return run(args, **kwargs)

    monkeypatch.setattr(subprocess, "run", record)
    assert entrypoint.main(["--db", str(db), "auto", "status"]) == 0
    assert seen == [[cli_binary, "--owner-auto-status", db]]
    assert json.loads(capsys.readouterr().out) == {
        "automatic_publication": True,
        "notebook_configured": True,
    }
