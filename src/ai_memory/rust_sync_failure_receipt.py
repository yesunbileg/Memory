"""Bundled writer for observed Markdown retries.

None: unavailable before handoff. False: hold, never replay a provider or
fall back to a Python journal write. A tuple means a verified native commit.
"""

import json
import math
import os
import sqlite3

from .archive_lock import current_archive_lock_fd
from .diagnostics import SAFE_FAILURES
from .revisions import OutboundSnapshotConflict
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_checkpoint_wait import run_generation_writer
from .rust_sync_dispatch_journal import _bits
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer

_STAGES = frozenset(
    ("pending", "blocked", "uploading", "uncertain", "registered", "processing", "ready", "cleanup")
)
_FIELDS = (
    "id",
    "segment_id",
    "revision",
    "title",
    "stage",
    "attempts",
    "next_attempt",
    "error",
    "failure_phase",
    "new_source_id",
    "prior_source_ids",
    "old_source_ids",
)
_KEY = _FIELDS[:4]


def _row(db, job_id):
    return db.execute(
        "SELECT " + ",".join(_FIELDS) + " FROM sync_jobs WHERE id=?", (job_id,)
    ).fetchone()


def record_sync_failure(
    store, original_job, *, kind, exception_class, expected_action, failed_at,
    enabled=False, binding=None, bound_version=3, snapshot_sha=None, generation=None,
):
    """Persist an observed failure under the caller's existing archive fence.

    The caller attests actual exception control flow after cleanup, not a type
    inferred from a diagnostic. No provider calls. A missing receipt is a
    hold even if the row appears committed; never retry blindly.
    """
    if enabled is not True:
        return None
    if (
        type(kind) is not str
        or (kind not in SAFE_FAILURES and kind != "operation_failed")
        or kind.startswith("docs_web_")
        or kind == "outbound_snapshot_conflict"
        or exception_class not in ("ordinary", "source_quota")
    ):
        return None
    if type(bound_version) is not int or bound_version not in (3, 4, 5, 6, 7, 8):
        return False
    if bound_version != 3 and binding is None:
        return False
    version = bound_version if binding is not None else 2
    if (version in (6, 7, 8)) != (snapshot_sha is not None) or (version in (7, 8)) != (generation is not None):
        return False
    action = (
        "retry_stop"
        if exception_class == "source_quota" or kind == "auth_required"
        else "retry_continue"
    )
    if expected_action != action:
        return False
    try:
        attempts = original_job["attempts"]
        if (
            type(attempts) is not int
            or not 0 <= attempts < 2**63 - 1
            or type(failed_at) not in (int, float)
            or not math.isfinite(failed_at)
            or failed_at < 0
        ):
            return None
        deadline = failed_at + min(3600, 30 << min(attempts, 7))
        if not math.isfinite(deadline) or deadline <= failed_at:
            return None
        owner = borrow_archive_writer(store)
        if owner is None:
            return None
        binary, path, lock, identity = owner
        db = store.connection
        stamp = None
        if binding is not None:
            from .rust_sync_direct_reconciliation import capture_inventory_binding
        if binding is not None and generation is None:
            from .rust_docs_ready_writer import _helper_stamp, _pinned_helper

            if capture_inventory_binding(db) != binding:
                return False
            if not binding[2][0] or not binding[2][1] or binding[2][4] is not None:
                return None
            stamp = _helper_stamp(binary)
            if stamp is None:
                return None
            with _pinned_helper(binary, stamp) as binary_fd:
                cap = _run_local_rust(
                    [f"/proc/self/fd/{binary_fd}", f"--failure-journal-capability-v{version}"],
                    child_errors=set(), pass_fds=(binary_fd,), response_limit=64, timeout=0.75,
                )
            if capture_inventory_binding(db) != binding:
                return False
            if cap != f"memory-failure-journal-v{version}\n".encode("ascii"):
                return None
        current = _row(db, original_job["id"])
        if (
            current is None
            or any(current[key] != original_job[key] for key in _KEY)
            or current["attempts"] != attempts
            or current["stage"] not in _STAGES
        ):
            return False
        if not math.isfinite(current["next_attempt"]) or current["next_attempt"] < 0:
            return False
        witness = dict(
            version=1,
            archive=str(path),
            device=identity[0],
            inode=identity[1],
            id=current["id"],
            segment=current["segment_id"],
            revision=current["revision"],
            title=current["title"],
            stage=current["stage"],
            attempts=attempts,
            deadline_bits=_bits(current["next_attempt"]),
            error=current["error"],
            failure_phase=current["failure_phase"],
            source=current["new_source_id"],
            prior_sources=current["prior_source_ids"],
            old_sources=current["old_source_ids"],
            failed_at_bits=_bits(failed_at),
            kind=kind,
        )
        packet = json.dumps(
            dict(
                version=version,
                witness=witness,
                exception_class=exception_class,
                original_attempts=attempts,
                expected_action=action,
                **({"binding": binding[2]} if binding is not None else {}),
                **({"snapshot_sha": snapshot_sha} if snapshot_sha is not None else {}),
            ),
            separators=(",", ":"),
            allow_nan=False,
        ).encode("ascii")
        if len(packet) > _MAX_PACKET:
            return None
        fd = None if generation is not None else _seal_packet(packet, "memory-failure-journal")
    except _BridgeError:
        if binding is not None and capture_inventory_binding(db) != binding:
            return False
        return None
    except (OSError, ValueError, TypeError, OverflowError, KeyError, IndexError, sqlite3.Error):
        return False if binding is not None else None

    # Once handed off, even a transport failure can be a committed write.
    try:
        kwargs = dict(child_errors=set(), inherited_stdin=lock, response_limit=256, timeout=0.75)
        advanced = None
        if generation is not None:
            verify, capture = generation
            advanced = run_generation_writer(
                binary, lock, packet, "--record-sync-failure-bound", "memory-failure-journal",
                current["segment_id"], binding, verify, capture,
            )
            if advanced is None:
                return False
        else:
            if stamp is None:
                raw = _run_local_rust(
                    [str(binary), "--record-sync-failure", str(fd)], pass_fds=(fd,), **kwargs,
                )
            else:
                with _pinned_helper(binary, stamp) as binary_fd:
                    if capture_inventory_binding(db) != binding:
                        return False
                    raw = _run_local_rust(
                        [f"/proc/self/fd/{binary_fd}", "--record-sync-failure", str(fd)],
                        pass_fds=(fd, binary_fd), **kwargs,
                    )
            reply = json.loads(
                raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
            )
        expected = dict(
            version=version,
            status="committed",
            action=action,
            attempts=attempts + 1,
            next_bits=_bits(deadline),
        )
        if generation is None and (
            type(reply) is not dict
            or any(type(reply.get(key)) is not int for key in ("version", "attempts", "next_bits"))
            or reply != expected
        ):
            return False
        after = _private(path)
        if (
            (after.st_dev, after.st_ino) != identity
            or current_archive_lock_fd(path) != lock
            or db.in_transaction
        ):
            return False
        if binding is not None:
            db.execute("BEGIN")
        try:
            if binding is not None and capture_inventory_binding(db)[2] != binding[2]:
                return False
            if advanced is not None:
                verify(baseline=advanced)
            durable = _row(db, current["id"])
            if durable is None:
                return False
            for key in _FIELDS:
                if key == "next_attempt":
                    if _bits(durable[key]) != expected["next_bits"]:
                        return False
                elif durable[key] != {"attempts": attempts + 1, "error": kind}.get(key, current[key]):
                    return False
            return action, attempts + 1, deadline
        finally:
            if binding is not None:
                db.rollback()
    except (
        OSError,
        ValueError,
        TypeError,
        OverflowError,
        RecursionError,
        sqlite3.Error,
        _BridgeError,
        OutboundSnapshotConflict,
    ):
        return False
    finally:
        if fd is not None:
            os.close(fd)
