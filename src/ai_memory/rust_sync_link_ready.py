"""Bundle-owned local ready-link commit; provider readiness stays caller-owned."""

import json
import os
import sqlite3
import struct
import time

from .outbound_policy import OUTBOUND_POLICY
from .privacy import MASKING_POLICY, snapshot_sha256
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_checkpoint_wait import run_generation_writer
from .rust_sync_finish_cleanup import (
    _MAX_PACKET,
    _job_key,
    _private,
    _seal_packet,
    borrow_archive_writer,
)


def _bits(value):
    return int.from_bytes(struct.pack(">d", value), "big")


def link_ready_source(
    store, job, *, checkpoint=False, transport=None, resume=None, binding=None, generation=None,
):
    """True after exact durable linkage, False to defer, None if unsupported.

    Must be called only after positive provider readiness. The child has
    no provider credentials, and cannot schedule retries or delete anything.
    The ordinary new checkpoint, when requested, is a separate durable
    commit before linkage so losing linkage never discards known readiness.
    """
    if OUTBOUND_POLICY != MASKING_POLICY and resume is None and transport is None:
        return None  # The installed v3 owner cannot attest raw publication.
    if generation is not None and (binding is None or transport is not None or resume is not None):
        return False
    if resume is not None and (checkpoint or transport is not None):
        return False
    if binding is not None:
        if (
            resume is not None
            or transport is not None
            or type(binding) not in {tuple, list}
            or len(binding) != 5
            or any(value is not None and type(value) is not str for value in binding)
        ):
            return False
        binding = tuple(binding)
        from .rust_sync_direct_reconciliation import capture_inventory_binding
    db = store.connection
    if transport is None:
        owner = borrow_archive_writer(store)
        if owner is None:
            return False if resume is not None else None
        binary, path, lock, identity = owner
    else:
        # Adoption lent the existing scoped child its archive lock. The
        # paired child still revalidates that same file/binding, WAL, schema
        # and exact facts under BEGIN IMMEDIATE. No second probe/launch is
        # needed here; the durable post-commit check remains independent.
        path, identity = store.path, store.telemetry_file_identity
        if identity is None or db.in_transaction:
            return False
    key = _job_key(job)
    row = db.execute(
        """SELECT j.stage,j.failure_phase,j.error,j.attempts,j.next_attempt,
                  j.prior_source_ids,m.source_id AS mapped_source,m.revision AS mapped_revision
           FROM sync_jobs j LEFT JOIN source_map m ON m.segment_id=j.segment_id
           WHERE j.id=? AND j.segment_id=? AND j.revision=? AND j.title=?
             AND j.new_source_id=? AND j.old_source_ids=?""",
        key,
    ).fetchone()
    if row is None:
        return False
    stages = (
        {("processing", "readiness")}
        if checkpoint
        else {("ready", None), ("processing", "finalize_uncertain")}
    )
    if resume is None:
        if (row["stage"], row["failure_phase"]) not in stages:
            return False
    elif any(row[name] != job[name] for name in (
        "stage", "failure_phase", "error", "attempts", "next_attempt", "prior_source_ids"
    )) or row["mapped_source"] is not None or row["mapped_revision"] is not None:
        return False
    # Do not hand an unclassified historical mapping to a detached writer.
    if row["prior_source_ids"] is None:
        return None if transport is None and resume is None else False
    snapshot = db.execute(
        "SELECT masking_policy FROM outbound_revisions WHERE segment_id=? AND revision=?",
        (key[1], key[2]),
    ).fetchone()
    if snapshot is None or snapshot[0] not in (3, 4):
        return False
    policy = snapshot[0]
    verified_at = time.time()
    try:
        retry_bits, observed_bits = _bits(row["next_attempt"]), _bits(verified_at)
    except (TypeError, ValueError, OverflowError, struct.error):
        return None if transport is None and resume is None else False
    packet = json.dumps(
        dict(
            version=4 if generation is not None else 3 if binding is not None else 2 if resume is not None else 1,
            archive=str(path),
            device=identity[0],
            inode=identity[1],
            job_id=key[0],
            segment=key[1],
            revision=key[2],
            title=key[3],
            source=key[4],
            old_sources=key[5],
            prior_sources=row["prior_source_ids"],
            status=row["stage"],
            failure_phase=row["failure_phase"],
            error=row["error"],
            attempts=row["attempts"],
            retry_bits=retry_bits,
            observed_bits=observed_bits,
            mapped_source=row["mapped_source"],
            mapped_revision=row["mapped_revision"],
            masking_policy=policy,
            **({"resume": resume} if resume is not None else {}),
            **({"binding": binding} if binding is not None else {}),
        ),
        separators=(",", ":"),
    ).encode("ascii")
    if len(packet) > _MAX_PACKET:
        return None if transport is None and resume is None else False
    fd = None
    if binding is not None:
        try:
            if capture_inventory_binding(db)[2] != binding:
                return False
        except sqlite3.Error:
            return False
    advanced = None
    if generation is not None:
        expected, verify, capture, _ = generation
        if expected[2] != binding:
            return False
        advanced = run_generation_writer(
            binary, lock, packet, "--link-sync-ready-bound", "memory-link-ready",
            key[1], expected, verify, capture,
        )
        # Unknown outcome or generation is never repaired by observing a
        # durable receipt alone; the second witness is required for cleanup.
        if advanced is None:
            return False
        verify(baseline=advanced)
    else:
        if transport is None:
            try:
                fd = _seal_packet(packet, "memory-link-ready")
            except (OSError, ValueError):
                return False if resume is not None else None
        try:
            raw = (
                transport(packet)
                if transport is not None
                else _run_local_rust(
                    [str(binary), "--link-sync-ready", str(fd)],
                    child_errors=set(),
                    inherited_stdin=lock,
                    pass_fds=(fd,),
                    response_limit=128,
                    timeout=0.75,
                )
            )
            reply = json.loads(
                raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
            )
            if (
                type(reply) is dict
                and type(reply.get("version")) is int
                and reply
                == {
                    "version": 1,
                    "status": "conflict",
                }
            ):
                return False
        except (OSError, ValueError, RecursionError, _BridgeError):
            # Child exits do not distinguish rollback from a lost commit receipt.
            pass
        finally:
            if fd is not None:
                os.close(fd)
    try:
        after = _private(path)
        if (after.st_dev, after.st_ino) != identity:
            return False
        if binding is not None:
            db.execute("BEGIN")
        try:
            if binding is not None and capture_inventory_binding(db)[2] != binding:
                return False
            durable = db.execute(
                """SELECT o.snapshot,o.sha256 FROM sync_jobs j
                   JOIN source_map m ON m.segment_id=j.segment_id AND m.revision=j.revision AND m.source_id=j.new_source_id
                   JOIN source_receipts r ON r.source_id=m.source_id AND r.segment_id=m.segment_id AND r.revision=m.revision
                   JOIN outbound_revisions o ON o.segment_id=r.segment_id AND o.revision=r.revision
                      AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256
                   WHERE j.id=? AND j.segment_id=? AND j.revision=? AND j.title=?
                     AND j.new_source_id=? AND j.old_source_ids=? AND j.prior_source_ids IS ?
                     AND j.stage='cleanup' AND j.error IS NULL AND j.failure_phase IS NULL
                     AND j.attempts=? AND j.next_attempt=?
                     AND r.remote_state='ready' AND r.masking_policy=? AND r.verified_at=?""",
                (
                    *key,
                    row["prior_source_ids"],
                    row["attempts"],
                    row["next_attempt"],
                    policy,
                    verified_at,
                ),
            ).fetchone()
        finally:
            if binding is not None:
                db.rollback()
    except (OSError, ValueError, sqlite3.Error):
        return False
    if durable is None or type(durable[0]) is not bytes:
        return False
    sha = snapshot_sha256(durable[0])
    success = (
        sha == durable[1]
        and key[3] == f"{key[1]}-r{key[2]}-{sha[:16]}.md"
        and (resume is None or sha == resume["target_sha256"])
    )
    if success and generation is not None:
        verify(baseline=advanced)
        generation[3](advanced)
    return success
