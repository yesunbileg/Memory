"""Local Rust ownership of a definitively failed ordinary mapped source."""

import json
import math
import os
import sqlite3
import struct
from pathlib import Path

from .notebook import NotebookLMError
from .privacy import MASKING_POLICY, snapshot_sha256
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_docs_ready_writer import _helper_stamp, _pinned_helper
from .rust_sync_direct_reconciliation import capture_inventory_binding, verify_inventory_binding
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer

_CAPABILITY = "--mapped-failure-capability-v2"
_CAPABILITY_REPLY = b"memory-mapped-failure-v2\n"
_QUERY = Path(__file__).with_name("mapped-failure-witness.sql").read_text(encoding="utf-8")


def _read(db, job_id, source):
    row = db.execute(_QUERY, (job_id, source)).fetchone()
    if row is None:
        return None
    record = dict(row)
    for key in ("notebook", "identity", "storage"):
        if record[key] is not None:
            if type(record[key]) is not str:
                return None
            record[key] = snapshot_sha256(record[key])
    for key in ("next_attempt", "verified_at"):
        value = record.pop(key)
        if type(value) not in (int, float) or not math.isfinite(value):
            return None
        record[key + "_bits"] = int.from_bytes(struct.pack(">d", value), "big")
    return record


def _ids(raw):
    values = json.loads(raw)
    if (
        type(values) is not list
        or len(values) > 1024
        or any(type(x) is not str or not x or len(x) > 512 for x in values)
    ):
        raise ValueError("Unsupported cleanup identity ledger")
    return values


def capture_failure_witness(store, job_id, source, expected_binding):
    """Capture exact durable facts before a readiness wait, without provider I/O."""
    owner = borrow_archive_writer(store)
    if owner is None:
        return None
    db = store.connection
    try:
        _, archive, *_ = verify_inventory_binding(db, expected_binding)
        if type(archive) is not str:
            return None
        stamp = _helper_stamp(owner[0])
        if stamp is None:
            return None
        with _pinned_helper(owner[0], stamp) as binary_fd:
            reply = _run_local_rust(
                [f"/proc/self/fd/{binary_fd}", _CAPABILITY],
                child_errors=set(), pass_fds=(binary_fd,), response_limit=64, timeout=0.75,
            )
        if reply != _CAPABILITY_REPLY:
            return None
        current = _read(db, job_id, source)
        if (
            current is None
            or current["stage"] != "cleanup"
            or current["new_source"] != source
            or current["mapped_source"] != source
            or current["mapped_revision"] != current["revision"]
            or current["source_owner"] != current["segment"]
            or current["active_revision"] != current["revision"]
            or current["active_state"] == "retired"
            or current["phase"] is not None
            or current["notebook"] is None
            or current["policy"] != MASKING_POLICY
            or current["remote_state"] not in {"ready", "unready"}
            or not current["registered"]
            or current["adopted"]
            or current["held"]
        ):
            return None
        retained = list(dict.fromkeys([*_ids(current["old_sources"]), source]))
        return owner, current, json.dumps(retained), snapshot_sha256(archive), stamp, expected_binding
    except (OSError, ValueError, sqlite3.Error, RecursionError, _BridgeError, NotebookLMError):
        return None


def requeue_mapped_failure(store, witness):
    """Commit exact local requeue; false after stale/refused/unknown evidence."""
    initial_owner, observed, retained, archive, stamp, expected_binding = witness
    try:
        verify_inventory_binding(store.connection, expected_binding)
    except NotebookLMError:
        return False
    owner = borrow_archive_writer(store)
    if owner != initial_owner:
        return False
    binary, path, lock, (device, inode) = owner
    packet = json.dumps(
        {
            "version": 2,
            "archive_instance": archive,
            "archive": str(path),
            "device": device,
            "inode": inode,
            "observed": observed,
            "retained": retained,
        },
        ensure_ascii=True,
        allow_nan=False,
        separators=(",", ":"),
    ).encode("ascii")
    if len(packet) > _MAX_PACKET:
        return False
    try:
        fd = _seal_packet(packet, "memory-requeue-mapped-failure")
    except (OSError, ValueError):
        return False
    try:
        with _pinned_helper(binary, stamp) as binary_fd:
            raw = _run_local_rust(
                [f"/proc/self/fd/{binary_fd}", "--requeue-mapped-failure", str(fd)],
                child_errors=set(),
                inherited_stdin=lock,
                pass_fds=(fd, binary_fd),
                response_limit=128,
                timeout=0.75,
            )
        reply = json.loads(
            raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if reply == {"version": 2, "status": "conflict"}:
            return False
    except (OSError, ValueError, RecursionError, _BridgeError):
        pass  # Lost acknowledgment is not a license to retry locally or remotely.
    finally:
        os.close(fd)
    db = store.connection
    try:
        info = _private(path)
        if (info.st_dev, info.st_ino) != (device, inode) or db.in_transaction:
            return False
        db.execute("BEGIN")
        try:
            # A single read snapshot must prove both the raw archive binding
            # and the exact durable transition; neither alone can authorize it.
            after_binding = capture_inventory_binding(db)
            if after_binding[2] != expected_binding[2]:
                return False
            exact = _read(db, observed["id"], observed["new_source"]) == (
                observed
                | {
                    "stage": "pending",
                    "new_source": None,
                    "old_sources": retained,
                    "attempts": 0,
                    "next_attempt_bits": 0,
                    "error": None,
                    "mapped_source": None,
                    "mapped_revision": None,
                    "source_owner": None,
                }
            )
        finally:
            db.rollback()
        after = _private(path)
        return (
            exact
            and (after.st_dev, after.st_ino) == (device, inode)
            and capture_inventory_binding(db) == after_binding
        )
    except (OSError, ValueError, sqlite3.Error, RecursionError):
        return False
