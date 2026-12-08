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


class CleanupBindingChanged(RuntimeError):
    """The captured provider observation no longer belongs to this archive scope."""


def _verify_cleanup_binding(db, binding):
    from .notebook import NotebookLMError
    from .rust_sync_direct_reconciliation import verify_inventory_binding

    try:
        verify_inventory_binding(db, binding)
    except NotebookLMError as exc:
        if exc.code != "SnapshotError":
            raise
        raise CleanupBindingChanged("Predecessor cleanup binding changed") from None


def capture_cleanup_detach(store, job, steps, *, binding=None):
    """Capture the exact local cleanup scope before provider deletion."""
    if binding is None and os.environ.get("AI_MEMORY_EXPERIMENT_NATIVE_CLEANUP_DETACH") != "1":
        return None
    owner = borrow_archive_writer(store)
    empty = not steps
    if owner is None or len(steps) > 64 or (
        empty and (binding is None or json.loads(job["old_source_ids"]) != [])
    ):
        return None
    if binding is not None:
        from .rust_docs_ready_writer import _helper_stamp, _pinned_helper

        # The capability process does not inherit archive data or its lock.
        if not binding[2][0] or not binding[2][1] or any(
            delete_remote for delete_remote, _ in steps
        ):
            return None
        try:
            stamp = _helper_stamp(owner[0])
            if not stamp:
                return None
            version = 4 if empty else 3
            with _pinned_helper(owner[0], stamp) as binary_fd:
                capability = _run_local_rust(
                    [f"/proc/self/fd/{binary_fd}", f"--cleanup-detach-capability-v{version}"],
                    child_errors=set(), pass_fds=(binary_fd,), response_limit=64, timeout=0.75,
                )
            if capability != f"memory-cleanup-detach-v{version}\n".encode("ascii"):
                return None
        except (OSError, ValueError, _BridgeError):
            return None
    from .rust_sync_mapped_failure import _read

    db = store.connection
    try:
        db.execute("BEGIN")
        if binding is not None:
            _verify_cleanup_binding(db, binding)
        current = _read(db, job["id"], job["new_source_id"])
        if (
            current is None
            or current["stage"] != "cleanup"
            or current["active_revision"] != current["revision"]
            or current["active_state"] not in {"open", "sealed"}
            or current["mapped_source"] != job["new_source_id"]
            or current["mapped_revision"] != current["revision"]
            or current["source_owner"] != current["segment"]
            or not current["notebook"]
            or current["remote_state"] != "ready"
            or current["policy"] != MASKING_POLICY
            or current["held"]
        ):
            return None
        ids = [sid for _, sid in steps]
        rows = db.execute(
            """SELECT source_id,segment_id,revision FROM main.source_map
               WHERE source_id IN (SELECT value FROM json_each(?)) ORDER BY source_id""",
            (json.dumps(ids),),
        ).fetchall()
        if not rows and not empty:
            return None
        detach = owner, current, [tuple(row) for row in rows], ids
        if binding is not None:
            if {row[0] for row in rows} != set(ids) or any(
                row[1] == current["segment"]
                or not db.execute(
                    """SELECT (EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=?1)
                              OR EXISTS(SELECT 1 FROM main.source_receipts WHERE source_id=?1))
                       AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key IN
                            ('source-adoption:'||?1,'docs-link-ownership:'||?1))""",
                    (row[0],),
                ).fetchone()[0]
                for row in rows
            ):
                return None
            return (*detach, (binding, stamp, version))
        return detach
    finally:
        db.rollback()


def cleanup_detach_current(store, detach):
    from .rust_sync_mapped_failure import _read

    initial_owner, observed, rows, ids = detach[:4]
    if borrow_archive_writer(store) != initial_owner:
        return False
    db = store.connection
    try:
        db.execute("BEGIN")
        if _read(db, observed["id"], observed["new_source"]) != observed:
            return False
        actual = db.execute(
            """SELECT source_id,segment_id,revision FROM main.source_map
               WHERE source_id IN (SELECT value FROM json_each(?)) ORDER BY source_id""",
            (json.dumps(ids),),
        ).fetchall()
        return [tuple(row) for row in actual] == rows
    finally:
        db.rollback()


def _witnessed_done(db, observed, rows, *, binding=None):
    """Resolve an acknowledgment only from one durable SQLite snapshot."""
    from .rust_sync_mapped_failure import _read

    try:
        db.execute("BEGIN")
        if binding is not None:
            from .rust_sync_direct_reconciliation import capture_inventory_binding

            if capture_inventory_binding(db)[2] != binding[2]:
                return False
        actual = _read(db, observed["id"], observed["new_source"])
        expected = observed | {"stage": "done", "error": None, "phase": None, "next_attempt_bits": 0}
        return actual == expected and not db.execute(
            """SELECT 1 FROM main.source_map
               WHERE source_id IN (SELECT value FROM json_each(?)) LIMIT 1""",
            (json.dumps([row[0] for row in rows]),),
        ).fetchone()
    finally:
        db.rollback()


def finish_cleanup(store, job, *, detach=None):
    """Return true if committed, false for uncertain/conflict, None before handoff.

    The synchronous child has no provider credentials or calls and can update
    only the attested ordinary cleanup row under the parent's archive fence.
    A child exit or timeout is not evidence it did not commit.
    """
    owner = borrow_archive_writer(store)
    if owner is None or (detach is not None and owner != detach[0]):
        return False if detach is not None else None
    binary, path, lock, identity = owner
    db = store.connection

    key = _job_key(job)
    stage = db.execute(
        """SELECT stage,attempts,next_attempt,error,failure_phase,prior_source_ids
           FROM sync_jobs WHERE id=? AND segment_id=? AND revision=? AND title=?
             AND new_source_id=? AND old_source_ids=?""",
        key,
    ).fetchone()
    qualified = detach[4] if detach and len(detach) == 5 else None
    if stage is None or stage[0] != "cleanup":
        return (
            _witnessed_done(db, *detach[1:3], binding=qualified[0] if qualified else None)
            if detach else _durable_completion(db, key)
        )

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
        return False if detach else None

    if qualified:
        _verify_cleanup_binding(db, qualified[0])
    request = dict(
        version=qualified[2] if qualified else 2 if detach else 1,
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
    )
    if detach:
        request.update(observed=detach[1], maps=detach[2])
    if qualified:
        if qualified[2] == 4:
            request["binding"] = qualified[0][2]
        else:
            request["archive_instance"] = qualified[0][2][1]
    packet = json.dumps(request, separators=(",", ":")).encode("ascii")
    if len(packet) > _MAX_PACKET:
        return False if detach else None
    try:
        fd = _seal_packet(packet)
    except (OSError, ValueError):
        return False if detach else None
    try:
        kwargs = dict(
            child_errors=set(), inherited_stdin=lock, response_limit=128, timeout=0.75,
        )
        if qualified:
            from .rust_docs_ready_writer import _pinned_helper

            with _pinned_helper(binary, qualified[1]) as binary_fd:
                raw = _run_local_rust(
                    [f"/proc/self/fd/{binary_fd}", "--finish-sync-cleanup", str(fd)],
                    pass_fds=(fd, binary_fd), **kwargs,
                )
        else:
            raw = _run_local_rust(
                [str(binary), "--finish-sync-cleanup", str(fd)], pass_fds=(fd,), **kwargs,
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
    if detach:
        return _witnessed_done(db, *detach[1:3], binding=qualified[0] if qualified else None)
    return _durable_completion(db, key)
