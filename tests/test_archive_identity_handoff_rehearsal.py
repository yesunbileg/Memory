"""Synthetic archive-identity handoff, not an owner election or public schema change."""

import hashlib
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from contextlib import closing
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.archive_files import backup_archive, restore_archive
from ai_memory.rust_runtime_install import RuntimeInstallError, _publish
from ai_memory.store import Store

pytestmark = pytest.mark.skipif(
    sys.platform != "linux", reason="atomic Linux no-clobber directory publication"
)
_PATH = "portable.sqlite"
_MANIFEST = "manifest.json"


def _hash(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _sync_dir(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def _atomic_generation(source, root, stop):
    """Test-only staged generation; attempt no network, fencing or live routing."""
    stage = Path(tempfile.mkdtemp(prefix=".generation-", dir=root))
    with tempfile.TemporaryDirectory(prefix=".restore-", dir=root) as temporary:
        restored = Path(temporary) / "disconnected.sqlite"
        restore_archive(restored, source)
        with Store(restored, existing=True) as disconnected:
            new_id = disconnected.get_setting("archive_instance_id")
            old_id = disconnected.get_setting("restored_from")["archive_instance_id"]
            assert new_id != old_id
            assert disconnected.get_setting("tui_auto_sync") is False
            assert disconnected.get_setting("notebook_id") is None
            backup_archive(disconnected, stage / _PATH)
    if stop == "portable-only":
        os._exit(41)
    with closing(sqlite3.connect((stage / _PATH).as_uri() + "?mode=ro", uri=True)) as db:
        assert db.execute("PRAGMA journal_mode").fetchone() == ("delete",)
        assert db.execute("PRAGMA quick_check").fetchone() == ("ok",)
        version = db.execute("PRAGMA user_version").fetchone()[0]
    record = {
        "format_version": 1,
        "schema_version": version,
        "source_instance_id": old_id,
        "archive_instance_id": new_id,
        "portable_sha256": _hash(stage / _PATH),
    }
    with (stage / _MANIFEST).open("xb") as file:
        os.fchmod(file.fileno(), 0o400)
        file.write(json.dumps(record, sort_keys=True).encode() + b"\n")
        file.flush()
        os.fsync(file.fileno())
    _sync_dir(stage)
    if stop == "before-publish":
        os._exit(42)
    fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        # Both generation members become visible at the exact same boundary.
        _publish(fd, stage.name, "generation")
        if stop == "after-publish":
            os._exit(43)
        os.fsync(fd)
    finally:
        os.close(fd)


def _read_generation(root):
    generation = root / "generation"
    assert {item.name for item in generation.iterdir()} == {_PATH, _MANIFEST}
    manifest = json.loads((generation / _MANIFEST).read_bytes())
    portable = generation / _PATH
    assert _hash(portable) == manifest["portable_sha256"]
    assert portable.read_bytes()[18:20] == b"\x01\x01"  # Portable rollback format.
    with closing(sqlite3.connect(portable.as_uri() + "?mode=ro", uri=True)) as db:
        instance = db.execute(
            "SELECT value FROM settings WHERE key='archive_instance_id'"
        ).fetchone()[0]
        assert json.loads(instance) == manifest["archive_instance_id"]
        assert db.execute("PRAGMA user_version").fetchone()[0] == manifest["schema_version"]
    assert not list(generation.glob(f"{_PATH}-*"))
    return portable, manifest


def _fork_generation(source, root, stop):
    return subprocess.run(
        [
            sys.executable,
            "-c",
            """from pathlib import Path
import sys
from test_archive_identity_handoff_rehearsal import _atomic_generation
_atomic_generation(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3])
""",
            str(source),
            str(root),
            stop,
        ],
        env={
            **os.environ,
            "PYTHONPATH": os.pathsep.join(
                [
                    str(Path(__file__).resolve().parent),
                    str(Path(__file__).resolve().parents[1] / "src"),
                ]
            ),
        },
        check=False,
        capture_output=True,
        timeout=15,
    )


@pytest.fixture
def seeded(tmp_path):
    source = tmp_path / "before-portable.sqlite"
    root = tmp_path / "generations"
    root.mkdir(mode=0o700)
    with Store(tmp_path / "legacy.sqlite") as legacy:
        old_id = legacy.archive_instance_id()
        legacy.ingest(conversation(external_id="shared-before-cutover"))
        backup_archive(legacy, source)
        before = source.read_bytes()
        yield legacy, source, old_id, root
        assert source.read_bytes() == before


@pytest.mark.parametrize("stop,rc", [("portable-only", 41), ("before-publish", 42)])
def test_death_before_directory_commit_never_publishes_partial_pair(seeded, stop, rc):
    legacy, source, _, root = seeded
    result = _fork_generation(source, root, stop)
    assert result.returncode == rc, result.stderr
    assert not (root / "generation").exists()
    (stage,) = root.glob(".generation-*")
    assert (stage / _PATH).is_file()
    assert (stage / _MANIFEST).is_file() is (stop == "before-publish")
    # Unpublished private scratch is not authority. Legacy store stays usable.
    legacy.ingest(conversation(external_id="legacy-after-aborted-rehearsal"))
    assert legacy.status()["conversations"] == 2


def test_death_after_atomic_publish_never_exposes_half_a_generation(seeded):
    legacy, source, old_id, root = seeded
    result = _fork_generation(source, root, "after-publish")
    assert result.returncode == 43, result.stderr
    # This is an abrupt exit, not a simulated machine/power failure: publication
    # is visible before parent fsync but durability is not asserted.
    portable, record = _read_generation(root)
    assert record["source_instance_id"] == old_id
    assert record["archive_instance_id"] != old_id
    assert legacy.archive_instance_id() == old_id
    assert portable.stat().st_ino != legacy.path.stat().st_ino


def test_one_generation_never_clobbers_an_earlier_published_pair(seeded):
    _, source, _, root = seeded
    _atomic_generation(source, root, "no-fault")
    data, manifest = _read_generation(root)
    before = data.read_bytes()
    with pytest.raises(RuntimeInstallError, match="^runtime_destination_exists$"):
        _atomic_generation(source, root, "no-fault")
    assert _read_generation(root)[1] == manifest and data.read_bytes() == before


def _rehearse_rollback(working, sealed, *, all_writers_drained, acknowledged_new_write=False):
    """Conservative fixture predicate, not a real production rollback operation."""
    if not all_writers_drained:
        return "writer_not_drained"
    if acknowledged_new_write:
        return "new_state_must_be_preserved_or_reconciled"
    # Pinned transactions include committed WAL records, unlike comparing only
    # the main SQLite file. This fixture compares whole local durable state.
    with (
        closing(sqlite3.connect(working.as_uri() + "?mode=ro", uri=True)) as current,
        closing(sqlite3.connect(sealed.as_uri() + "?mode=ro", uri=True)) as initial,
    ):
        for connection in (current, initial):
            connection.execute("BEGIN")
        return (
            "fixture_rollback_can_keep_pre_handoff_state"
            if tuple(current.iterdump()) == tuple(initial.iterdump())
            else "new_state_must_be_preserved_or_reconciled"
        )


def test_old_handle_cannot_modify_new_inode_and_new_writes_block_rollback(seeded, tmp_path):
    legacy, source, old_id, root = seeded
    _atomic_generation(source, root, "no-fault")
    sealed, manifest = _read_generation(root)
    writer = tmp_path / "new-authority.sqlite"
    shutil.copyfile(sealed, writer)
    writer.chmod(0o600)
    assert (
        _rehearse_rollback(writer, sealed, all_writers_drained=True)
        == "fixture_rollback_can_keep_pre_handoff_state"
    )
    assert (
        _rehearse_rollback(writer, sealed, all_writers_drained=True, acknowledged_new_write=True)
        == "new_state_must_be_preserved_or_reconciled"
    )
    with Store(writer, existing=True) as new_store:
        assert new_store.archive_instance_id() == manifest["archive_instance_id"] != old_id
        assert new_store.path.stat().st_ino != legacy.path.stat().st_ino
        # An already-admitted legacy handle still writes its *old* inode.
        # This verifies identity separation, not that the old client was fenced.
        legacy.ingest(conversation(external_id="only-old-handle"))
        assert legacy.status()["conversations"] == 2
        assert new_store.status()["conversations"] == 1
        assert _rehearse_rollback(writer, sealed, all_writers_drained=False) == "writer_not_drained"
        new_store.connection.execute("PRAGMA wal_autocheckpoint=0")
        checkpointed = writer.read_bytes()
        new_store.ingest(conversation(external_id="new-authority-acknowledged"))
        assert writer.read_bytes() == checkpointed  # The new state is only in WAL here.
        assert new_store.status()["conversations"] == 2
        assert (
            new_store.connection.execute(
                "SELECT external_id FROM conversations ORDER BY external_id"
            ).fetchall()[0][0]
            == "new-authority-acknowledged"
        )
        assert not legacy.connection.execute(
            "SELECT 1 FROM conversations WHERE external_id='new-authority-acknowledged'"
        ).fetchone()
        # Keep a pinned read-only connection across the writer's close, so
        # the rollback review must observe committed WAL, not file bytes.
        with closing(sqlite3.connect(writer.as_uri() + "?mode=ro", uri=True)) as reader:
            reader.execute("BEGIN")
            assert reader.execute("SELECT COUNT(*) FROM conversations").fetchone() == (2,)
            new_store.close()
            assert writer.read_bytes() == checkpointed
            assert (
                _rehearse_rollback(writer, sealed, all_writers_drained=True)
                == "new_state_must_be_preserved_or_reconciled"
            )
    assert _read_generation(root)[1] == manifest
