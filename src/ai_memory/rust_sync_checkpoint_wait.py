"""Local durable transition before waiting for a known registered source."""

import json
import os
import sqlite3
import subprocess

from .revisions import OutboundSnapshotConflict
from .rust_docs_ready_writer import _helper_stamp, _pinned_helper
from .rust_sync_append_fresh import _close, _recv
from .rust_sync_finish_cleanup import _MAX_PACKET, _seal_packet, borrow_archive_writer


def checkpoint_wait(engine, job, source, expected, verify, capture):
    """Return a new generation after exact native commit, None before admission."""
    store = engine.store
    owner = borrow_archive_writer(store)
    if owner is None or not all(expected[2][:2]) or expected[2][4] is not None:
        return None
    if job["old_source_ids"] != "[]" or not store.connection.execute(
        """SELECT 1 FROM sync_jobs j JOIN registered_sources r ON r.source_id=j.new_source_id
           WHERE j.id=? AND j.stage='registered' AND j.failure_phase IS NULL
           AND j.new_source_id=?""",
        (job["id"], source),
    ).fetchone():
        return None
    binary, path, lock, identity = owner
    raw = json.dumps(dict(
        version=1, archive=str(path), device=identity[0], inode=identity[1],
        binding=expected[2], job=job["id"], segment=job["segment_id"],
        revision=job["revision"], title=job["title"], source=source,
    ), separators=(",", ":")).encode("ascii")
    if len(raw) > _MAX_PACKET:
        return None

    return run_generation_writer(
        binary, lock, raw, "--checkpoint-sync-wait", "memory-checkpoint-wait",
        job["segment_id"], expected, verify, capture,
    )


def run_generation_writer(binary, lock, raw, command, name, segment, expected, verify, capture):
    """Return a new generation only after a causally fenced native commit."""
    descriptors = []
    process = None
    try:
        stamp = _helper_stamp(binary)
        if not stamp:
            return None
        with _pinned_helper(binary, stamp) as executable:
            header = _seal_packet(raw, name)
            descriptors.append(header)
            gate, sender = os.pipe2(os.O_CLOEXEC)
            descriptors.extend((gate, sender))
            process = subprocess.Popen(
                [f"/proc/self/fd/{executable}", command, str(header), str(gate)],
                stdin=lock,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                pass_fds=(executable, header, gate),
                start_new_session=True,
                env={"PATH": os.defpath, "LC_ALL": "C"},
            )
            output = process.stdout.fileno()
            if not _recv(output, b"P", 0.75):
                raise ValueError("Native readiness transaction not confirmed")
            verify()
            if os.write(sender, b"C") != 1 or not _recv(output, b"K", 0.75):
                raise ValueError("Native readiness commit not confirmed")
            # Only the other connection's expected commit can be accepted.
            # Its unchanged data_version is checked after our sample.
            observed = capture()
            if observed[0] == expected[0] or observed[1:] != expected[1:]:
                raise ValueError("Native readiness handoff changed")
            verify(baseline=observed)
            if os.write(sender, b"F") != 1 or not _recv(output, b"A", 0.75):
                raise ValueError("Native readiness generation not confirmed")
            verify(baseline=observed)
            return observed
    except (OSError, ValueError, sqlite3.Error) as exc:
        # Loss after C is never permission to use another writer or start a wait.
        raise OutboundSnapshotConflict(segment) from exc
    finally:
        _close(process, descriptors)
