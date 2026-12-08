"""Read-only native admission for an ordinary registered-source readiness read."""

import json
import os
import sqlite3

from .privacy import MASKING_POLICY
from .revisions import OutboundSnapshotConflict
from .rust_catalog import _BridgeError, _run_local_rust
from .rust_docs_ready_writer import _helper_stamp, _pinned_helper
from .rust_sync_direct_reconciliation import capture_inventory_binding
from .rust_sync_finish_cleanup import _MAX_PACKET, _seal_packet, borrow_archive_writer


def observe_read_retry(engine, job, source_id, stage, phase):
    """Return the exact local classification; None means no native admission."""
    store, adapter = engine.store, engine.adapter
    job_id = job["id"]
    owner = borrow_archive_writer(store)
    if owner is None or type(job_id) is not int or job_id < 1 or not source_id:
        return None
    if (stage, phase) not in {("processing", "readiness"), ("ready", None)}:
        return None
    binary, path, lock, identity = owner
    db = store.connection
    binding = capture_inventory_binding(db)
    if not binding[2][0] or not binding[2][1] or binding[2][4] is not None:
        return None
    packet = json.dumps(
        dict(version=1, archive=str(path), device=identity[0], inode=identity[1],
             binding=binding[2], job_id=job_id, source_id=source_id, stage=stage,
             phase=phase, masking_policy=MASKING_POLICY),
        separators=(",", ":"),
    ).encode("ascii")
    if len(packet) > _MAX_PACKET:
        return None

    def verify():
        if (
            engine.store is not store or store.connection is not db
            or engine.adapter is not adapter or engine.docs_client is not None
            or borrow_archive_writer(store) != owner
            or capture_inventory_binding(db) != binding
        ):
            raise ValueError("Sync readiness read scope changed")

    try:
        stamp = _helper_stamp(binary)
        if not stamp:
            raise ValueError("Sync readiness read helper cannot be pinned")
        fd = _seal_packet(packet, "memory-sync-read-retry")
        try:
            with _pinned_helper(binary, stamp) as helper:
                verify()
                reply = _run_local_rust(
                    [f"/proc/self/fd/{helper}", "--observe-sync-read-retry", str(fd)],
                    child_errors=set(), inherited_stdin=lock, pass_fds=(helper, fd),
                    timeout=0.75, response_limit=64,
                )
        finally:
            os.close(fd)
        verify()
        if reply == b'{"version":1,"eligible":true}\n':
            return True
        if reply == b'{"version":1,"eligible":false}\n':
            return False
        raise ValueError("Invalid native sync readiness read receipt")
    except (OSError, ValueError, sqlite3.Error, _BridgeError) as exc:
        # Failure after native admission is not permission for another route.
        raise OutboundSnapshotConflict(job["segment_id"]) from exc
