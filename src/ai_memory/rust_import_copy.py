"""Explicit local-only import: existing closed backup → new detached copy."""

import ctypes
import errno
import json
import os
import sqlite3
import stat
import tempfile
from contextlib import ExitStack, closing
from pathlib import Path

from .archive_files import _detach_restored_archive, workspace_for
from .diagnostics import PublicInputError
from .revisions import SCHEMA_VERSION
from .rust_catalog import (
    _BridgeError,
    _check_snapshot,
    _has_path,
    _invalid_constant,
    _run_local_rust,
    _unique_keys,
)
from .store import Store, _validate_archive

_MAX = 16 * 1024 * 1024
_PACKET_PREFIX = b'{"protocol_version":1,"conversations":'
_PRIVATE_TABLES = (
    "segments",
    "source_map",
    "sync_jobs",
    "source_receipts",
    "outbound_revisions",
    "registered_sources",
    "legacy_job_snapshots",
)
_CHILD_ERRORS = {
    "invalid_input",
    "unsupported_input",
    "packet_too_large",
    "stage_unavailable",
    "unsafe_stage",
    "stage_changed",
    "unsupported_archive",
    "unsupported_state",
    "requires_reconciliation",
    "archive_busy",
    "storage_failed",
    "commit_unconfirmed",
}
_ERRORS = {
    "copy_destination_exists": "Choose a new destination without an existing archive or workspace.",
    "copy_destination_unavailable": "The new destination directory is unavailable.",
    "snapshot_required": "Provide a closed portable backup, not a live archive.",
    "snapshot_changed": "The source backup changed during inspection.",
    "archive_unavailable": "The source backup is unavailable.",
    "not_memory_archive": "The source is not a supported Memory archive.",
    "unsupported_archive": "The writer requires a portable Memory schema v3 backup.",
    "unsupported_state": "Only a backup without publication or segment state is supported.",
    "invalid_input": "Provide a JSON array of supported normalized conversation records.",
    "unsupported_input": "These normalized records require the existing Python import path.",
    "packet_too_large": "The bounded input exceeds the writer limit.",
    "requires_reconciliation": "The input changes existing history and was not imported.",
    "commit_unconfirmed": "The isolated write could not be confirmed; no output was published.",
    "output_unverified": "The staged output failed checks; no archive was published.",
    "copy_durability_unconfirmed": "A verified copy may be present, but the directory could not confirm durability.",
    "copy_noclobber_unsupported": "An atomic no-replace move is unavailable; no archive was published.",
    "copy_location_unconfirmed": "A verified copy may have been published, but its location changed. Inspect it before retrying.",
    "rust_binary_unavailable": "Provide an absolute path to a trusted, executable Rust writer.",
    "rust_timeout": "The Rust writer timed out; no output was published.",
}
_SAFE_CODES = _CHILD_ERRORS | _ERRORS.keys()


def _safe_error(code):
    if code not in _SAFE_CODES and code not in {
        "rust_process_failed",
        "rust_invalid_response",
        "rust_output_too_large",
    }:
        code = "copy_destination_unavailable"
    return {"error": {"code": code, "message": _ERRORS.get(code, "No output was published.")}}


def _request(path: Path) -> tuple[bytes, int]:
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as handle:
            if not stat.S_ISREG(os.fstat(handle.fileno()).st_mode):
                raise _BridgeError("invalid_input")
            data = handle.read(_MAX + 1)
        if len(data) > _MAX:
            raise _BridgeError("packet_too_large")
        needs_canonical = False

        def read_int(token: str) -> int:
            nonlocal needs_canonical
            # Python canonicalizes -0 to 0. Keep doing that before Rust sees it.
            if token == "-0":
                needs_canonical = True
            return int(token)

        def read_float(token: str) -> float:
            nonlocal needs_canonical
            # Preserve Python rounding, and reject overflow to infinity as before.
            needs_canonical = True
            return float(token)

        rows = json.loads(
            data.decode("utf-8"),
            object_pairs_hook=_unique_keys,
            parse_constant=_invalid_constant,
            parse_int=read_int,
            parse_float=read_float,
        )
        if type(rows) is not list or not 1 <= len(rows) <= 100:
            raise _BridgeError("invalid_input")
        # With ordinary integer spellings, the old serialization would only
        # remove JSON whitespace or shorten escapes. Keep its full UTF-8 encode
        # check for escaped surrogate candidates (including unknown fields),
        # and its exact packet-size check whenever the raw frame might not fit.
        if (
            not needs_canonical
            and len(data) + len(_PACKET_PREFIX) + 1 <= _MAX
            and b"\\ud" not in data
            and b"\\uD" not in data
        ):
            return b"".join((_PACKET_PREFIX, data, b"}")), len(rows)
        payload = json.dumps(
            {"protocol_version": 1, "conversations": rows},
            ensure_ascii=False,
            separators=(",", ":"),
            allow_nan=False,
        ).encode("utf-8")
        if len(payload) > _MAX:
            raise _BridgeError("packet_too_large")
        return payload, len(rows)
    except (OSError, ValueError, RecursionError):
        raise _BridgeError("invalid_input") from None


def _owner_safe(conn):
    if conn.execute("PRAGMA user_version").fetchone()[0] != SCHEMA_VERSION:
        raise _BridgeError("unsupported_archive")
    _validate_archive(conn)
    if conn.execute("""SELECT EXISTS(
        SELECT 1 FROM sqlite_schema WHERE type='trigger' OR
        (type='table' AND (name GLOB 'google_docs_*' OR sql LIKE 'CREATE VIRTUAL TABLE%'))
    )""").fetchone()[0]:
        raise _BridgeError("unsupported_state")
    for table in _PRIVATE_TABLES:
        if conn.execute(f"SELECT 1 FROM main.{table} LIMIT 1").fetchone():
            raise _BridgeError("unsupported_state")


def _connect_snapshot(path):
    return sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True)


def _guard_output(path):
    if any(
        _has_path(member)
        for member in (
            path,
            workspace_for(path),
            *(Path(f"{path}{suffix}") for suffix in ("-journal", "-wal", "-shm")),
        )
    ):
        raise _BridgeError("copy_destination_exists")


def _progress(conn):
    # A successful append must advance an existing conversation's revision.
    # Verify that claimed progress even when the row count does not change.
    rows = conn.execute(
        "SELECT count(*), coalesce(sum(revision), 0) FROM main.conversations"
    ).fetchone()
    if any(type(value) is not int for value in rows):
        raise _BridgeError("output_unverified")
    return rows


def _stage(source, before, stage):
    with closing(_connect_snapshot(source)) as archived:
        archived.execute("PRAGMA query_only=ON;")
        archived.execute("PRAGMA trusted_schema=OFF;")
        archived.execute("BEGIN")
        _owner_safe(archived)
        fd = os.open(stage, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
        os.close(fd)
        with closing(sqlite3.connect(stage)) as copy:
            archived.backup(copy)
    try:
        after = _check_snapshot(source)
    except _BridgeError:
        raise _BridgeError("snapshot_changed") from None
    if before != after:
        raise _BridgeError("snapshot_changed")
    with closing(sqlite3.connect(stage.as_uri() + "?mode=rw", uri=True)) as copy:
        if copy.execute("PRAGMA journal_mode=DELETE").fetchone()[0] != "delete":
            raise _BridgeError("output_unverified")
        copy.execute("PRAGMA trusted_schema=OFF")
        _owner_safe(copy)
        store = Store.__new__(Store)
        store.connection = copy
        _detach_restored_archive(store)
        return _progress(copy)


def _receipt(raw, total):
    try:
        result = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique_keys)
        required = {"protocol_version", "inserted", "exact_replays"}
        if (
            type(result) is not dict
            or not required <= result.keys() <= (required | {"appended"})
            or type(result["protocol_version"]) is not int
            or result["protocol_version"] != 1
            or any(
                type(result[key]) is not int or not 0 <= result[key] <= total
                for key in ("inserted", "exact_replays")
            )
            or (
                "appended" in result
                and (type(result["appended"]) is not int or not 1 <= result["appended"] <= total)
            )
            or result["inserted"] + result["exact_replays"] + result.get("appended", 0) != total
        ):
            raise ValueError
        return result
    except (ValueError, RecursionError):
        raise _BridgeError("rust_invalid_response") from None


def _verify(stage, identity, expected):
    stamp = _check_snapshot(stage)
    if stamp[:2] != identity:
        raise _BridgeError("output_unverified")
    with closing(_connect_snapshot(stage)) as candidate:
        candidate.execute("PRAGMA trusted_schema=OFF;")
        candidate.execute("BEGIN")
        _owner_safe(candidate)
        if (
            candidate.execute("PRAGMA quick_check").fetchall() != [("ok",)]
            or candidate.execute("PRAGMA foreign_key_check").fetchone() is not None
            or _progress(candidate) != expected
        ):
            raise _BridgeError("output_unverified")
        disconnected = candidate.execute("""SELECT
            NOT EXISTS(SELECT 1 FROM settings WHERE key IN ('notebook_id','storage_path','docs_web_session'))
            AND EXISTS(SELECT 1 FROM settings WHERE key='tui_auto_sync' AND value='false')
            AND EXISTS(SELECT 1 FROM settings WHERE key='archive_instance_id')
        """).fetchone()[0]
        if not disconnected:
            raise _BridgeError("output_unverified")
    fd = os.open(stage, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(fd, "rb") as handle:
        st = os.fstat(handle.fileno())
        if (
            _snapshot_stamp(st) != stamp
            or not stat.S_ISREG(st.st_mode)
            or stat.S_IMODE(st.st_mode) != 0o600
            or st.st_nlink != 1
            or st.st_uid != os.geteuid()
        ):
            raise _BridgeError("output_unverified")
        os.fsync(handle.fileno())
        if _snapshot_stamp(os.fstat(handle.fileno())) != stamp:
            raise _BridgeError("output_unverified")
    return stamp


def _file_identity(info):
    return info.st_dev, info.st_ino


def _snapshot_stamp(info):
    return (*_file_identity(info), info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def _move_copy(stage_dir, stage_name, output_dir, output_name):
    """Publish one name atomically, never create a second link or clobber a name."""
    libc = ctypes.CDLL(None, use_errno=True)
    try:
        rename = libc.renameat2
    except AttributeError:
        raise _BridgeError("copy_noclobber_unsupported") from None
    rename.argtypes = (ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint)
    rename.restype = ctypes.c_int
    if rename(stage_dir, os.fsencode(stage_name), output_dir, os.fsencode(output_name), 1):
        error = ctypes.get_errno()
        if error in (errno.EEXIST, errno.ENOTEMPTY):
            raise _BridgeError("copy_destination_exists")
        if error in (errno.ENOSYS, errno.EINVAL, errno.EOPNOTSUPP):
            raise _BridgeError("copy_noclobber_unsupported")
        raise _BridgeError("copy_destination_unavailable")


def _publish_copy(stage, stamp, output, parent_identity):
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
    with ExitStack() as opened:
        stage_dir = os.open(stage.parent, flags)
        opened.callback(os.close, stage_dir)
        parent = os.open(output.parent, flags)
        opened.callback(os.close, parent)
        if _file_identity(os.fstat(parent)) != parent_identity:
            raise _BridgeError("copy_destination_unavailable")
        # SQLite's file was fsynced during verification. Check the same
        # closed bytes again through the pinned directory just before moving.
        os.fsync(stage_dir)
        before = os.stat(stage.name, dir_fd=stage_dir, follow_symlinks=False)
        if (
            _snapshot_stamp(before) != stamp
            or not stat.S_ISREG(before.st_mode)
            or stat.S_IMODE(before.st_mode) != 0o600
            or before.st_nlink != 1
            or before.st_uid != os.geteuid()
        ):
            raise _BridgeError("output_unverified")
        for suffix in ("-wal", "-shm", "-journal"):
            try:
                os.stat(stage.name + suffix, dir_fd=stage_dir, follow_symlinks=False)
            except FileNotFoundError:
                continue
            raise _BridgeError("output_unverified")
        _move_copy(stage_dir, stage.name, parent, output.name)
        try:
            os.fsync(stage_dir)
            os.fsync(parent)
        except OSError:
            raise _BridgeError("copy_durability_unconfirmed") from None
        try:
            if (
                _file_identity(output.parent.lstat()) != parent_identity
                # Rename itself can advance ctime; identity, size and mtime
                # must still match the verified stage.
                or _snapshot_stamp(output.lstat())[:4] != stamp[:4]
            ):
                raise _BridgeError("copy_location_unconfirmed")
        except OSError:
            raise _BridgeError("copy_location_unconfirmed") from None


def import_copy(source: Path, records: Path, output: Path, binary: Path) -> dict:
    """Publish a new copy only after a successful verified local transaction."""
    try:
        if not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
            raise _BridgeError("rust_binary_unavailable")
        output = output.expanduser().absolute()
        output = output.parent.resolve(strict=True) / output.name
        parent = output.parent.lstat()
        if not stat.S_ISDIR(parent.st_mode):
            raise _BridgeError("copy_destination_unavailable")
        _guard_output(output)
        source = source.expanduser().absolute()
        before = _check_snapshot(source)
        request, records_total = _request(records.expanduser())
        with tempfile.TemporaryDirectory(
            prefix=".memory-detached-import-", dir=output.parent, ignore_cleanup_errors=True
        ) as tmp:
            stage = Path(tmp) / "archive.sqlite"
            previous = _stage(source, before, stage)
            identity = _check_snapshot(stage)[:2]
            reply = _receipt(
                _run_local_rust(
                    [str(binary), "--staged-copy", str(stage)],
                    child_errors=_CHILD_ERRORS,
                    request=request,
                    request_limit=_MAX,
                ),
                records_total,
            )
            verified = _verify(
                stage,
                identity,
                (
                    previous[0] + reply["inserted"],
                    previous[1] + reply["inserted"] + reply.get("appended", 0),
                ),
            )
            _guard_output(output)
            _publish_copy(stage, verified, output, _file_identity(parent))
        return {
            "created_copy": True,
            "inserted": reply["inserted"],
            "exact_replays": reply["exact_replays"],
            **({"appended": reply["appended"]} if "appended" in reply else {}),
        }
    except _BridgeError as exc:
        return _safe_error(exc.args[0])
    except PublicInputError:
        return _safe_error("not_memory_archive")
    except (OSError, sqlite3.Error, ValueError, RuntimeError):
        return _safe_error("copy_destination_unavailable")
