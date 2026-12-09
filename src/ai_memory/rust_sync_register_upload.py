"""Accept an SDK registration ID in Rust before the upload body can run."""

import json
import os
import re
import sqlite3
import struct

from .outbound_policy import OUTBOUND_POLICY
from .privacy import snapshot_sha256
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer

_SOURCE_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,127}\Z")


def record_upload_registration(
    store, claim, source, submitted_name, snapshot_sha, *, transport=None
):
    """Return True only for identical durable ownership, False if unproven.

    None means no native handoff took place. An unconfirmed native outcome
    may not be bypassed with a second write or a second provider attempt.
    """
    guard = getattr(transport, "registration_authorized", None)
    if claim is not None and guard is None:
        try:
            if store.connection.execute(
                "SELECT 1 FROM main.checkpoints WHERE key='markdown-attempt-binding:'||?",
                (claim["id"],),
            ).fetchone() is not None:
                return False
        except sqlite3.Error:
            return False
    if guard is not None and guard() is not True:
        return False
    if transport is None:
        try:
            owner = borrow_archive_writer(store)
        except sqlite3.Error:
            return False
        if owner is None or claim is None or not _SOURCE_ID.fullmatch(source):
            return None
        binary, path, lock, identity = owner
    else:
        # The persistent child already received an authenticated archive
        # fence. It revalidates it in its separate registration transaction.
        path, identity = store.path, store.telemetry_file_identity
        if identity is None or claim is None or not _SOURCE_ID.fullmatch(source):
            return False
    try:
        prior = json.loads(claim["prior_source_ids"])
    except (TypeError, ValueError, RecursionError):
        return False
    if type(prior) is not list or any(
        type(item) is not str or not _SOURCE_ID.fullmatch(item) for item in prior
    ):
        return False
    if len(prior) > 50 or len(set(prior)) != len(prior) or source in prior:
        return False
    if (
        claim["stage"] != "uploading"
        or claim["new_source_id"] is not None
        or claim["failure_phase"] is not None
    ):
        return False
    try:
        retry_bits = int.from_bytes(struct.pack(">d", claim["next_attempt"]), "big")
    except (OverflowError, TypeError, ValueError, struct.error):
        return False
    packet = json.dumps(
        dict(
            version=1,
            archive=str(path),
            device=identity[0],
            inode=identity[1],
            job_id=claim["id"],
            segment=claim["segment_id"],
            revision=claim["revision"],
            title=claim["title"],
            submitted_name=submitted_name,
            source=source,
            old_sources=claim["old_source_ids"],
            prior_sources=claim["prior_source_ids"],
            snapshot_sha256=snapshot_sha,
            masking_policy=OUTBOUND_POLICY,
            attempts=claim["attempts"],
            retry_bits=retry_bits,
            error=claim["error"],
        ),
        separators=(",", ":"),
    ).encode("ascii")
    if len(packet) > _MAX_PACKET:
        return None if transport is None else False
    fd = None
    if transport is None:
        try:
            fd = _seal_packet(packet, "memory-register-upload")
        except (OSError, ValueError):
            return None
    try:
        raw = (
            transport(packet)
            if transport is not None
            else _run_local_rust(
                [str(binary), "--register-sync-upload", str(fd)],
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
            and reply == {"version": 1, "status": "conflict"}
        ):
            return False
    except (OSError, ValueError, RecursionError, _BridgeError):
        # Re-observe durable ownership before letting this same callback
        # return. Do not invoke a second SDK callback or registration.
        pass
    finally:
        if fd is not None:
            os.close(fd)
    try:
        after = _private(path)
        if (after.st_dev, after.st_ino) != identity:
            return False
    except (OSError, ValueError):
        return False
    try:
        durable = store.connection.execute(
            """SELECT o.snapshot FROM sync_jobs j JOIN registered_sources r ON r.source_id=j.new_source_id
           JOIN outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
           WHERE j.id=? AND j.segment_id=? AND j.revision=? AND j.title=?
             AND j.new_source_id=? AND j.old_source_ids=? AND j.prior_source_ids=?
             AND j.stage='uploading' AND j.failure_phase IS NULL AND j.attempts=?
             AND j.next_attempt=? AND j.error IS ? AND o.masking_policy=? AND o.sha256=?
             AND ? = COALESCE(
                 NULLIF((SELECT json_extract(c.value, '$') FROM checkpoints c
                         WHERE c.key='markdown-upload-name:' || j.id), ''), j.title)""",
            (
                claim["id"],
                claim["segment_id"],
                claim["revision"],
                claim["title"],
                source,
                claim["old_source_ids"],
                claim["prior_source_ids"],
                claim["attempts"],
                claim["next_attempt"],
                claim["error"],
                OUTBOUND_POLICY,
                snapshot_sha,
                submitted_name,
            ),
        ).fetchone()
    except sqlite3.Error:
        return False
    return (durable is not None and snapshot_sha256(durable[0]) == snapshot_sha
            and (guard is None or guard() is True))
