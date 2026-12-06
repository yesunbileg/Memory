"""Direct bundled writer for ordinary, already-verified sync cleanup."""

import fcntl
import json
import os
import stat
import struct
import sys
from pathlib import Path

from . import rust_live_sync_clock
from .archive_lock import current_archive_lock_fd
from .privacy import MASKING_POLICY
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys

_MAX_PACKET = 48 * 1024


def _private(path, *, directory=False):
    info = path.lstat()
    kind = (
        stat.S_ISDIR(info.st_mode)
        if directory
        else stat.S_ISREG(info.st_mode) and info.st_nlink == 1
    )
    if not kind or info.st_uid != os.geteuid() or info.st_mode & 0o077:
        raise ValueError
    return info


def _seal_packet(packet, name="memory-finish-cleanup"):
    fd = os.memfd_create(name, os.MFD_ALLOW_SEALING | os.MFD_CLOEXEC)
    try:
        with os.fdopen(fd, "wb", closefd=False) as sink:
            sink.write(packet)
        # Stable Linux UAPI constants; some Python Linux builds omit the names.
        seals = (
            getattr(fcntl, "F_SEAL_SEAL", 0x01)
            | getattr(fcntl, "F_SEAL_SHRINK", 0x02)
            | getattr(fcntl, "F_SEAL_GROW", 0x04)
            | getattr(fcntl, "F_SEAL_WRITE", 0x08)
        )
        fcntl.fcntl(fd, getattr(fcntl, "F_ADD_SEALS", 1033), seals)
    except BaseException:
        os.close(fd)
        raise
    return fd


def _job_key(job):
    return (
        job["id"],
        job["segment_id"],
        job["revision"],
        job["title"],
        job["new_source_id"],
        job["old_source_ids"],
    )


def _durable_completion(db, key):
    return (
        db.execute(
            """SELECT 1 FROM sync_jobs
           WHERE id=? AND segment_id=? AND revision=? AND title=? AND new_source_id=?
             AND old_source_ids=? AND stage='done' AND error IS NULL
             AND failure_phase IS NULL AND next_attempt=0""",
            key,
        ).fetchone()
        is not None
    )


def borrow_archive_writer(store, *, docs=False):
    """Validate local owner support before any native mutation is attempted."""
    db = store.connection
    if sys.platform != "linux" or not hasattr(os, "memfd_create") or db.in_transaction:
        return None
    binary = rust_live_sync_clock._binary()
    path = store.path
    lock = current_archive_lock_fd(path)
    identity = store.telemetry_file_identity
    if lock is None or identity is None:
        return None
    try:
        if not stat.S_ISREG(binary.lstat().st_mode):
            return None
        info = _private(path)
        _private(path.parent, directory=True)
        locked = _private(Path(f"{path}.sync.lock"))
        held = os.fstat(lock)
        if (info.st_dev, info.st_ino) != identity or (locked.st_dev, locked.st_ino) != (
            held.st_dev,
            held.st_ino,
        ):
            return None
        _private(Path(f"{path}-wal"))
        _private(Path(f"{path}-shm"))
    except (OSError, ValueError):
        return None
    if (
        db.execute("PRAGMA journal_mode").fetchone()[0] != "wal"
        or db.execute(
            """SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger')
                   OR EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE type='trigger')"""
        ).fetchone()[0]
    ):
        return None

    if docs:
        if (
            not store.get_setting("docs_web_session")
            or db.execute("SELECT 1 FROM settings WHERE key='cold_archive_plan'").fetchone()
        ):
            return None
    elif db.execute(
        "SELECT 1 FROM settings WHERE key IN ('docs_web_session','cold_archive_plan') LIMIT 1"
    ).fetchone():
        return None

    return binary, path, lock, identity


def finish_cleanup(store, job):
    """Return true if committed, false for uncertain/conflict, None before handoff.

    The synchronous child has no provider credentials or calls and can update
    only the attested ordinary cleanup row under the parent's archive fence.
    A child exit or timeout is not evidence it did not commit.
    """
    owner = borrow_archive_writer(store)
    if owner is None:
        return None
    binary, path, lock, identity = owner
    db = store.connection

    key = _job_key(job)
    stage = db.execute(
        """SELECT stage,attempts,next_attempt,error,failure_phase,prior_source_ids
           FROM sync_jobs WHERE id=? AND segment_id=? AND revision=? AND title=?
             AND new_source_id=? AND old_source_ids=?""",
        key,
    ).fetchone()
    if stage is None or stage[0] != "cleanup":
        return _durable_completion(db, key)

    # Restrict live ownership to already-attested ordinary mappings. Historical
    # SQLite shapes keep their original in-process compatibility path.
    ready = db.execute(
        """SELECT 1 FROM source_map m JOIN source_receipts r
                      ON r.source_id=m.source_id AND r.segment_id=m.segment_id AND r.revision=m.revision
           JOIN outbound_revisions o ON o.segment_id=r.segment_id AND o.revision=r.revision
                AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256
           WHERE m.segment_id=? AND m.revision=? AND m.source_id=?
             AND r.remote_state='ready' AND r.masking_policy=?""",
        (key[1], key[2], key[4], MASKING_POLICY),
    ).fetchone()
    if ready is None:
        return None

    packet = json.dumps(
        dict(
            version=1,
            archive=str(path),
            device=identity[0],
            inode=identity[1],
            job_id=key[0],
            segment=key[1],
            revision=key[2],
            title=key[3],
            source=key[4],
            old_sources=key[5],
            masking_policy=MASKING_POLICY,
            attempts=stage["attempts"],
            retry_bits=int.from_bytes(struct.pack(">d", stage["next_attempt"]), "big"),
            error=stage["error"],
            failure_phase=stage["failure_phase"],
            prior_sources=stage["prior_source_ids"],
        ),
        separators=(",", ":"),
    ).encode("ascii")
    if len(packet) > _MAX_PACKET:
        return None
    try:
        fd = _seal_packet(packet)
    except (OSError, ValueError):
        return None
    try:
        raw = _run_local_rust(
            [str(binary), "--finish-sync-cleanup", str(fd)],
            child_errors=set(),
            inherited_stdin=lock,
            pass_fds=(fd,),
            response_limit=128,
            timeout=0.75,
        )
        reply = json.loads(
            raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            type(reply) is dict
            and type(reply.get("version")) is int
            and reply == {"version": 1, "status": "conflict"}
        ):
            return False
    except (OSError, ValueError, RecursionError, _BridgeError):
        # Resolve both kill-before-commit and lost-ack after commit by observing
        # the persisted generation, without reentering provider operations.
        pass
    finally:
        os.close(fd)
    try:
        after = _private(path)
        if (after.st_dev, after.st_ino) != identity:
            return False
    except (OSError, ValueError):
        return False
    return _durable_completion(db, key)
