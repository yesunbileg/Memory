"""Archive-specific files, immutable exports and portable SQLite backups."""

import json
import os
import re
import shutil
import sqlite3
import tempfile
from pathlib import Path
from uuid import uuid4

from .diagnostics import PublicInputError
from .privacy import snapshot_sha256
from .private_io import write_private_text


def workspace_for(path):
    db = Path(path).expanduser().resolve()
    return db.with_name(db.name + ".files")


def _require_no_sqlite_sidecars(path):
    # SQLite may inspect these files when the published basename is reopened.
    # They belong to earlier work, not to this fully validated copy.
    for suffix in ("-wal", "-shm", "-journal"):
        sidecar = path.with_name(path.name + suffix)
        if sidecar.exists() or sidecar.is_symlink():
            raise PublicInputError("Destination has an existing SQLite sidecar; select a new path")


def _maintenance_run(binary, *args, timeout):
    import subprocess

    failure = "Archive integrity check failed; native backup verification failed"
    try:
        result = subprocess.run(
            [binary, *args],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            check=False,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            timeout=timeout,
        )
    except (OSError, subprocess.TimeoutExpired):
        raise PublicInputError(failure) from None
    if result.returncode or result.stderr or len(result.stdout) > 1024:
        raise PublicInputError(failure)
    return result.stdout


def _backup_verifier():
    """Optional package-local v1 verifier; never select it from PATH or environment."""
    import stat
    import sys

    if sys.platform != "linux" or os.uname().machine != "x86_64" or os.geteuid() == 0:
        return None
    binary = Path(__file__).resolve().with_name("memory-rust-maintenance")
    failure = "Bundled Memory backup verifier unavailable"
    try:
        record = binary.lstat()
    except FileNotFoundError:
        return None
    except OSError:
        raise PublicInputError(failure) from None
    # Match the installed helper ownership/executable policy. This lane-local
    # selector avoids a change to the shared helper allowlist.
    if (
        not stat.S_ISREG(record.st_mode)
        or record.st_uid not in {0, os.geteuid()}
        or record.st_mode & 0o6022
        or not os.access(binary, os.X_OK)
    ):
        raise PublicInputError(failure)
    if _maintenance_run(binary, "--maintenance-protocol", timeout=2) != (
        b"memory-rust-maintenance-backup-v1\n"
    ):
        raise PublicInputError(failure)
    return binary


def _verify_backup_copy(binary, path):
    """Admit only the exact aggregate v1 receipt for a closed private staging copy."""
    import stat

    failure = "Archive integrity check failed; native backup verification failed"

    def identity():
        record = path.lstat()
        if (
            not stat.S_ISREG(record.st_mode)
            or record.st_uid != os.geteuid()
            or stat.S_IMODE(record.st_mode) != 0o600
            or record.st_nlink != 1
            or not record.st_size
        ):
            raise PublicInputError(failure)
        return (
            record.st_dev,
            record.st_ino,
            record.st_size,
            record.st_mtime_ns,
            record.st_ctime_ns,
            record.st_mode,
            record.st_uid,
            record.st_nlink,
        )

    def unique_object(pairs):
        result = dict(pairs)
        if len(result) != len(pairs):
            raise ValueError("duplicate receipt field")
        return result

    counts = ("pending_snapshots", "immutable_snapshots", "legacy_snapshots", "recovery_bytes")
    try:
        _require_no_sqlite_sidecars(path)
        before = identity()
        raw = _maintenance_run(binary, "--verify-backup", path, timeout=30)
        report = json.loads(raw, object_pairs_hook=unique_object)
        if (
            not isinstance(report, dict)
            or set(report) != set(counts)
            | {"schema_version", "integrity_ok", "recovery_within_native_restore_limits"}
            or type(report["schema_version"]) is not int
            or report["schema_version"] != 3
            or report["integrity_ok"] is not True
            or any(type(report[key]) is not int or not 0 <= report[key] < 2**64 for key in counts)
            or report["pending_snapshots"]
            != report["immutable_snapshots"] + report["legacy_snapshots"]
            or report["recovery_within_native_restore_limits"]
            is not (
                (report["legacy_snapshots"] == 0
                 or (report["legacy_snapshots"] == 1 and 1 <= report["pending_snapshots"] <= 2))
                and report["pending_snapshots"] <= 256
                and report["recovery_bytes"] <= 16 * 1024 * 1024
            )
        ):
            raise PublicInputError(failure)
        _require_no_sqlite_sidecars(path)
        if identity() != before:
            raise PublicInputError(failure)
    except (OSError, ValueError, UnicodeError, RecursionError):
        raise PublicInputError(failure) from None


def _publish_database(connection, destination, *, inspect_copy=None, verify_copy=None):
    """Check a complete private copy before making its destination visible."""
    from contextlib import nullcontext

    if inspect_copy is not None and verify_copy is not None:
        raise ValueError("backup verification cannot replace restore validation")
    path = Path(destination).expanduser().absolute()
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    # Native verification requires a canonical private staging directory;
    # legacy restore/migration and unbundled backup retain their old staging.
    staging = (
        tempfile.TemporaryDirectory(prefix=".memory-backup-verify-", dir=path.parent)
        if verify_copy is not None
        else nullcontext(path.parent)
    )
    with staging as parent:
        fd, name = tempfile.mkstemp(prefix=".memory-db-", dir=parent)
        os.close(fd)
        temporary = Path(name)
        try:
            dest = sqlite3.connect(temporary)
            try:
                connection.backup(dest)
                dest.execute("PRAGMA journal_mode=DELETE")
                # Only the qualified native backup route replaces these
                # checks with integrity_check and foreign_key_check in Rust.
                if verify_copy is None and (
                    dest.execute("PRAGMA quick_check").fetchone()[0] != "ok"
                    or dest.execute("PRAGMA foreign_key_check").fetchone() is not None
                ):
                    raise PublicInputError("Archive integrity check failed")
            finally:
                dest.close()
            if verify_copy is not None:
                verify_copy(temporary.resolve())
            result = inspect_copy(temporary) if inspect_copy else path
            with temporary.open("rb") as file:
                os.fsync(file.fileno())
            _require_no_sqlite_sidecars(path)
            try:
                os.link(temporary, path)
            except FileExistsError:
                raise PublicInputError("Destination already exists; select a new path") from None
        finally:
            temporary.unlink(missing_ok=True)
    return result

def _valid_title(title):
    return isinstance(title, str) and re.fullmatch(r"SEG-\d+-r\d+-[a-f0-9]{16,64}\.md", title)


def prune_completed_snapshots(store, directory):
    """Remove exact redundant work files while the caller holds the archive lock."""
    directory = Path(directory)
    if directory.is_symlink() or not directory.is_dir():
        return []
    removed = []
    for path in directory.iterdir():
        if not _valid_title(path.name) or path.is_symlink() or not path.is_file():
            continue
        rows = store.connection.execute(
            """SELECT j.stage,j.segment_id,j.revision,o.snapshot,o.sha256
               FROM sync_jobs j LEFT JOIN outbound_revisions o
               ON o.segment_id=j.segment_id AND o.revision=j.revision WHERE j.title=?""",
            (path.name,),
        ).fetchall()
        if len(rows) != 1:
            continue
        stage, segment, revision, snapshot, sha = rows[0]
        if (
            stage not in {"done", "superseded"}
            or snapshot is None
            or not sha
            or path.name != f"{segment}-r{revision}-{sha[:16]}.md"
        ):
            continue
        try:
            if (
                path.stat().st_size == len(snapshot)
                and path.read_bytes() == snapshot
                and snapshot_sha256(snapshot) == sha
            ):
                path.unlink()
                removed.append(path.name)
        except OSError:
            continue
    return removed


def legacy_bytes(store, job):
    """Read only a filename and digest proven by this old archive's job."""
    from .store import digest

    title = job["title"]
    if not _valid_title(title):
        return None
    for directory in (store.workspace / "sync", store.path.parent / "sync"):
        file = directory / title
        if directory.is_symlink() or file.is_symlink() or not file.is_file():
            continue
        data = file.read_bytes()
        try:
            expected = digest(data.decode("utf-8"))[:16]
        except UnicodeError:
            continue
        if title == f"{job['segment_id']}-r{job['revision']}-{expected}.md":
            return data
    # Reconstruct only when both the archived revision's original content hash
    # and the job's historical filename independently match the candidate.
    from .privacy import redact_sensitive
    from .segments import SegmentBuilder

    segment = store.connection.execute(
        "SELECT revision,content_hash FROM segments WHERE id=?", (job["segment_id"],)
    ).fetchone()
    if segment and segment["revision"] == job["revision"] and segment["content_hash"]:
        original = SegmentBuilder(store).render(job["segment_id"])
        if digest(original) == segment["content_hash"]:
            for candidate in (original, redact_sensitive(original)):
                if title == f"{job['segment_id']}-r{job['revision']}-{digest(candidate)[:16]}.md":
                    return candidate.encode("utf-8")
    return None


def _snapshot_text(data):
    if not isinstance(data, bytes):
        raise PublicInputError("Invalid pending snapshot bytes; archive retained")
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError:
        raise PublicInputError("Pending snapshot is not valid UTF-8; archive retained") from None


def _snapshots(db):
    for row in db.execute("""SELECT j.id,j.stage,j.segment_id,j.revision,j.title,
        o.snapshot,o.sha256,l.snapshot AS legacy,l.title AS legacy_title
        FROM sync_jobs j LEFT JOIN outbound_revisions o
        ON o.segment_id=j.segment_id AND o.revision=j.revision
        LEFT JOIN legacy_job_snapshots l ON l.job_id=j.id
        WHERE j.stage NOT IN ('done','superseded','cleanup','missing')"""):
        title = row["title"]
        data = row["snapshot"]
        if not _valid_title(title):
            raise PublicInputError("Invalid pending snapshot filename; archive retained")
        prefix = f"{row['segment_id']}-r{row['revision']}-"
        if not title.startswith(prefix):
            raise PublicInputError("Invalid pending snapshot revision; archive retained")
        if data is not None:
            text = _snapshot_text(data)
            if (
                snapshot_sha256(data) != row["sha256"]
                or title != prefix + row["sha256"][:16] + ".md"
            ):
                raise PublicInputError("Pending snapshot checksum mismatch; archive retained")
        elif row["legacy"] is not None and row["legacy_title"] == title:
            from .store import digest

            data = row["legacy"]
            text = _snapshot_text(data)
            if title != prefix + digest(text)[:16] + ".md":
                raise PublicInputError("Legacy snapshot checksum mismatch; archive retained")
        else:
            raise PublicInputError(
                "Pending snapshot unavailable; no incomplete backup was published"
            )
        yield title, text


def _run_native_backup(binary, store, path, verifier=None, *, source_version=None):
    import stat
    import subprocess

    from .revisions import SCHEMA_VERSION

    db = store.connection
    failure = "The verified native backup could not complete; no backup was published"
    changed = "Archive changed during backup; no backup was published"
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    _require_no_sqlite_sidecars(path)
    if path.exists() or path.is_symlink():
        raise PublicInputError("Destination already exists; select a new path")
    with tempfile.TemporaryDirectory(prefix=".memory-backup-stage-", dir=path.parent) as work:
        stage = Path(work).resolve() / "candidate.sqlite"
        version = db.execute("PRAGMA data_version").fetchone()[0]
        if source_version is not None and version != source_version:
            raise PublicInputError(changed)
        with db:
            # An ordinary SQLite read transaction pins the WAL/SHM already
            # owned by Store. The native reader uses its own pinned snapshot.
            db.execute("BEGIN")
            db.execute("SELECT 1 FROM sqlite_schema LIMIT 1").fetchone()
            try:
                result = subprocess.run(
                    [binary, "--owner-backup-staging", store.path, stage],
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    check=False,
                    env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
                    timeout=30,
                )
            except (OSError, subprocess.TimeoutExpired):
                raise PublicInputError(failure) from None
            if (result.returncode, result.stdout, result.stderr) != (
                0,
                b"memory-rust-backup-v1\n",
                b"",
            ):
                raise PublicInputError(failure)
        # With both read transactions closed, notice any intervening commit
        # before publication, including writers outside our cooperative lock.
        if db.execute("PRAGMA data_version").fetchone()[0] != version:
            raise PublicInputError(changed)
        try:
            record = stage.lstat()
        except OSError:
            raise PublicInputError(failure) from None
        if (
            not stat.S_ISREG(record.st_mode)
            or record.st_uid != os.geteuid()
            or stat.S_IMODE(record.st_mode) != 0o600
            or record.st_nlink != 1
            or not record.st_size
        ):
            raise PublicInputError(failure)
        if verifier is not None:
            _verify_backup_copy(verifier, stage)
            # The additional verification may take time. Preserve the source
            # change fence immediately before publication.
            if db.execute("PRAGMA data_version").fetchone()[0] != version:
                raise PublicInputError(changed)
        _require_no_sqlite_sidecars(path)
        try:
            os.link(stage, path)
        except FileExistsError:
            raise PublicInputError("Destination already exists; select a new path") from None
    return {"backup": str(path), "schema": SCHEMA_VERSION}


def backup_archive(store, destination):
    from ._native_helpers import bundled_helper
    from .archive_lock import archive_lock
    from .revisions import SCHEMA_VERSION

    try:
        native = bundled_helper("memory-rust-cli")
    except ValueError:
        raise PublicInputError("Bundled Memory backup helper unavailable") from None
    with archive_lock(store.path):
        db = store.connection
        # The maintenance capability probe is part of the backup operation.
        # Do not let a commit during that subprocess reset our source fence.
        version = db.execute("PRAGMA data_version").fetchone()[0]
        verifier = _backup_verifier()
        if db.execute("PRAGMA data_version").fetchone()[0] != version:
            raise PublicInputError("Archive changed during backup; no backup was published")
        if native is not None:
            return _run_native_backup(
                native,
                store,
                Path(destination).expanduser().absolute(),
                verifier,
                source_version=version,
            )
        # Keep validation and sqlite3_backup pinned to the same WAL snapshot.
        with db:
            db.execute("BEGIN")
            for _ in _snapshots(db):
                pass
            if verifier is None:
                result = _publish_database(db, destination)
            else:
                result = _publish_database(
                    db, destination, verify_copy=lambda path: _verify_backup_copy(verifier, path)
                )
    return {"backup": str(result), "schema": SCHEMA_VERSION}


def _detach_restored_archive(store):
    """A backup is source history, not a transferable remote ownership lease."""
    db = store.connection
    previous = store.get_setting("restored_from", {})
    notebook_id = store.get_setting("notebook_id") or (
        previous.get("notebook_id") if isinstance(previous, dict) else None
    )
    provenance = {
        "archive_instance_id": store.get_setting("archive_instance_id"),
        "notebook_id": notebook_id,
    }
    with db:
        db.execute("BEGIN IMMEDIATE")
        db.execute("DELETE FROM settings WHERE key!='import_failures'")
        db.executemany(
            "INSERT INTO settings(key,value) VALUES(?,?)",
            (
                ("restored_from", json.dumps(provenance)),
                ("archive_instance_id", json.dumps(uuid4().hex)),
                ("receipt_key", json.dumps(os.urandom(32).hex())),
                ("tui_auto_sync", "false"),
            ),
        )
        # Only provider-independent capture/import checkpoints transfer. All
        # journals, one-time confirmations and remote ownership proofs stay
        # with the original archive and portable backup.
        db.execute("""DELETE FROM checkpoints WHERE NOT (
            key GLOB 'capture-conflict:*' OR key GLOB 'message-alias:*'
            OR key GLOB 'message-version:*' OR key GLOB 'codex:*'
            OR key GLOB 'codex-order:*' OR key GLOB 'codex-meta-rank:*'
            OR key GLOB 'codex-message-rank:*' OR key GLOB 'codex-index:*'
            OR key GLOB 'codex-source-conversations:*' OR key GLOB 'opencode:*'
            OR key GLOB 'cold-markdown:*')""")
        for table in (
            "legacy_job_snapshots",
            "sync_jobs",
            "source_map",
            "source_receipts",
            "registered_sources",
        ):
            db.execute(f"DELETE FROM {table}")
        db.execute("DROP TABLE IF EXISTS google_docs_parts")
        db.execute("DROP TABLE IF EXISTS google_docs_publications")
        # Keep local segment history and immutable outbound bytes. A future
        # build assigns the still-local messages to a new publication series.
        db.execute("UPDATE segments SET state='retired' WHERE state!='retired'")


def restore_archive(destination, backup):
    from ._native_helpers import bundled_helper
    from .revisions import SCHEMA_VERSION
    from .store import Store

    try:
        native = bundled_helper("memory-rust-cli")
    except ValueError:
        raise PublicInputError("Bundled Memory restore helper unavailable") from None

    def restored_status(candidate):
        # SQLite quick_check alone can't detect missing application tables.
        if native is not None:
            import subprocess

            # Retain the existing v2 schema upgrade on this private copy.
            # There is no competing Python writer during the native rekey.
            with Store(candidate, existing=True):
                pass
            failure = "The native restore could not disconnect the staged copy"
            try:
                result = subprocess.run(
                    [native, "--owner-detach-restore-staging", candidate.resolve()],
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    check=False,
                    timeout=30,
                    env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
                )
            except (OSError, subprocess.TimeoutExpired):
                raise PublicInputError(failure) from None
            if (result.returncode, result.stdout, result.stderr) != (
                0,
                b"memory-rust-restore-v1\n",
                b"",
            ):
                raise PublicInputError(failure)
        with Store(candidate, existing=True) as restored:
            if native is None:
                _detach_restored_archive(restored)
            status = restored.status()
            if restored.connection.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0]:
                raise PublicInputError("Could not finalize disconnected archive copy")
            return status

    path = Path(destination).expanduser().absolute()
    if path.exists() or path.is_symlink() or workspace_for(path).exists():
        raise PublicInputError("Restore requires a new archive path and workspace")
    _require_no_sqlite_sidecars(path)
    source = Path(backup).expanduser().resolve()
    if not source.is_file():
        raise PublicInputError("Backup does not exist")
    db = sqlite3.connect(source.as_uri() + "?mode=ro", uri=True)
    db.row_factory = sqlite3.Row
    work = workspace_for(path)
    owned = False
    try:
        with db:
            db.execute("BEGIN")
            if db.execute("PRAGMA user_version").fetchone()[0] not in (2, SCHEMA_VERSION):
                raise PublicInputError("Restore requires a version 2 or 3 portable backup")
            path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
            work.mkdir(mode=0o700)
            owned = True
            for title, text in _snapshots(db):
                sync_dir = work / "prior-sync"
                sync_dir.mkdir(mode=0o700, exist_ok=True)
                write_private_text(sync_dir / title, text)
            if native is None:
                status = _publish_database(db, path, inspect_copy=restored_status)
            else:
                with tempfile.TemporaryDirectory(
                    prefix=".memory-restore-stage-", dir=path.parent
                ) as staging:
                    staged = Path(staging) / "restore.sqlite"
                    status = _publish_database(db, staged, inspect_copy=restored_status)
                    _require_no_sqlite_sidecars(path)
                    try:
                        os.link(staged, path)
                    except FileExistsError:
                        raise PublicInputError(
                            "Destination already exists; select a new path"
                        ) from None
    except BaseException:
        if owned:
            shutil.rmtree(work)
        raise
    finally:
        db.close()
    return {"restored": str(path), "status": status}


def export_segments(store, builder, destination=None):
    """Stage an entire immutable export on the destination filesystem."""
    parent = (
        store.workspace / "exports" if destination is None else Path(destination).absolute().parent
    )
    parent.mkdir(mode=0o700, exist_ok=True, parents=True)
    stage = Path(tempfile.mkdtemp(prefix=".partial-", dir=parent))
    target = (
        parent / ("export-" + stage.name.removeprefix(".partial-"))
        if destination is None
        else Path(destination).absolute()
    )
    try:
        if (
            target.is_symlink()
            or target.exists()
            and (not target.is_dir() or any(target.iterdir()))
        ):
            raise PublicInputError(
                "Export destination must be new or empty; existing files were retained"
            )
        ids = []
        with store.connection as db:
            db.execute("BEGIN")
            for row in db.execute("SELECT id FROM segments WHERE state!='retired' ORDER BY rowid"):
                ids.append(row[0])
                write_private_text(stage / (row[0] + ".md"), builder.render(row[0]))
        stage.rename(target)
        return {"segments": ids, "output": str(target)}
    finally:
        if stage.exists():
            shutil.rmtree(stage)
