"""Bounded installed Rust owner for local Docs publication cutover and legacy mode normalization."""

import json
import os
import sqlite3

from .diagnostics import PublicInputError
from .rust_catalog import _BridgeError, _run_local_rust
from .rust_docs_ready_writer import _helper_stamp, _pinned_helper
from .rust_sync_direct_reconciliation import capture_inventory_binding
from .rust_sync_finish_cleanup import _private, _seal_packet, borrow_archive_writer


def check_binding(db, expected):
    if capture_inventory_binding(db) != expected:
        raise PublicInputError("Archive binding changed while enabling Google Docs. Try again.")


def _plain_first_cutover(db, binding):
    try:
        instance = json.loads(binding[1]) if binding[1] is not None else None
    except (ValueError, TypeError):
        return False
    return (
        type(instance) is str
        and bool(instance)
        and binding[4] is None
        and not db.execute(
            """SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                                 WHERE name IN ('google_docs_parts','google_docs_publications'))
                      OR EXISTS(SELECT 1 FROM main.settings WHERE key='cold_archive_plan')
                      OR EXISTS(SELECT 1 FROM main.sync_jobs
                                WHERE failure_phase='google_docs_cutover')
                      OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key>='docs-' AND key<'docs.')"""
        ).fetchone()[0]
    )


def _legacy_normalization(db, binding):
    try:
        instance = json.loads(binding[1])
        legacy = json.loads(binding[4])
    except (ValueError, TypeError):
        return False
    return (
        type(instance) is str
        and bool(instance)
        and type(legacy) is int
        and 0 < legacy <= (1 << 63) - 1
        and db.execute(
            """SELECT (SELECT COUNT(*) FROM main.sqlite_schema WHERE type='table'
                           AND name IN ('google_docs_parts','google_docs_publications')) = 2
                    AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key='cold_archive_plan')"""
        ).fetchone()[0]
    )


def _committed_for_scope(db, expected, archive, identity):
    if db.in_transaction:
        return False
    try:
        before = _private(archive)
        if (before.st_dev, before.st_ino) != identity:
            return False
        db.execute("BEGIN")
        try:
            observed = capture_inventory_binding(db)[2]
            if observed != (*expected[2][:4], '"background"'):
                return False
        finally:
            db.rollback()
        after = _private(archive)
        return (after.st_dev, after.st_ino) == identity
    except (OSError, ValueError, sqlite3.Error):
        return False


def commit_docs_enable(store, expected):
    """None is pre-dispatch compatibility; unclear post-dispatch outcomes stop."""
    db = store.connection
    check_binding(db, expected)
    if _plain_first_cutover(db, expected[2]):
        version, command = 1, "--commit-docs-enable"
    elif _legacy_normalization(db, expected[2]):
        version, command = 2, "--normalize-docs-enable"
    else:
        return None
    owner = borrow_archive_writer(store, docs=version == 2)
    if owner is None:
        return None
    binary, archive, lock, (device, inode) = owner
    attempted = False
    try:
        stamp = _helper_stamp(binary)
        if not stamp:
            return None
        with _pinned_helper(binary, stamp) as executable:
            reply = _run_local_rust(
                [f"/proc/self/fd/{executable}", f"--docs-enable-capability-v{version}"],
                child_errors=set(),
                pass_fds=(executable,),
                response_limit=64,
                timeout=0.75,
            )
            if reply != f"memory-docs-enable-v{version}\n".encode("ascii"):
                return None
            packet = json.dumps(
                dict(
                    version=version,
                    archive=str(archive),
                    device=device,
                    inode=inode,
                    binding=expected[2],
                ),
                separators=(",", ":"),
            ).encode("ascii")
            if len(packet) > 32 * 1024:
                return None
            fd = _seal_packet(packet, "memory-docs-enable")
            try:
                check_binding(db, expected)
                if (
                    borrow_archive_writer(store, docs=version == 2) != owner
                    or _helper_stamp(binary) != stamp
                ):
                    return None
                # From here an unsuccessful reply does not establish that the
                # SQLite transaction had no effects.
                attempted = True
                try:
                    reply = _run_local_rust(
                        [f"/proc/self/fd/{executable}", command, str(fd)],
                        child_errors=set(),
                        inherited_stdin=lock,
                        pass_fds=(fd, executable),
                        response_limit=128,
                        timeout=2.0,
                    )
                except (_BridgeError, OSError, ValueError):
                    reply = None
            finally:
                os.close(fd)
    except PublicInputError:
        raise
    except (_BridgeError, OSError, ValueError):
        if not attempted:
            return None
        reply = None
    for result in ("committed", "uncertain", "in-progress"):
        if reply != f'{{"version":{version},"status":"{result}"}}\n'.encode("ascii"):
            continue
        if result != "committed" or _committed_for_scope(db, expected, archive, (device, inode)):
            return result
    raise PublicInputError(
        "The Google Docs cutover could not be confirmed. Check current status before trying again."
    )
