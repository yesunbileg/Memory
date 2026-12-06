"""Retire a stale unsent job, without dispatch or predecessor transfer."""

import json
import os
import sqlite3
import struct

from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer


def supersede_unsent(store, job, current):
    """True only after durable supersession, False to hold, None before handoff."""
    if (
        job["old_source_ids"] != "[]"
        or job["new_source_id"] is not None
        or job["prior_source_ids"] is not None
        or job["failure_phase"] is not None
        or job["stage"] not in ("pending", "blocked")
    ):
        return None
    owner = borrow_archive_writer(store)
    if owner is None:
        return None
    db = store.connection
    if (
        db.execute(
            "SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='google_docs_parts'"
        ).fetchone()
        and db.execute(
            "SELECT 1 FROM main.google_docs_parts WHERE segment_id=?", (job["segment_id"],)
        ).fetchone()
    ):
        return None
    binary, path, lock, identity = owner
    key = (job["id"], job["segment_id"], job["revision"], job["title"])
    packet = json.dumps(
        dict(
            version=1,
            archive=str(path),
            device=identity[0],
            inode=identity[1],
            id=key[0],
            segment=key[1],
            revision=key[2],
            title=key[3],
            stage=job["stage"],
            attempts=job["attempts"],
            retry_bits=int.from_bytes(struct.pack(">d", job["next_attempt"]), "big"),
            error=job["error"],
            current_revision=current["revision"],
            current_state=current["state"],
        ),
        separators=(",", ":"),
    ).encode("ascii")
    if len(packet) > _MAX_PACKET:
        return None
    try:
        fd = _seal_packet(packet, "memory-supersede-unsent")
    except (OSError, ValueError):
        return None
    try:
        raw = _run_local_rust(
            [str(binary), "--supersede-unsent", str(fd)],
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
        # Do not run the portable update after unknown completion.
        pass
    finally:
        os.close(fd)

    try:
        info = _private(path)
        if (info.st_dev, info.st_ino) != identity:
            return False
        return (
            db.execute(
                """SELECT 1 FROM main.sync_jobs j JOIN main.segments s ON s.id=j.segment_id
               WHERE j.id=? AND j.segment_id=? AND j.revision=? AND j.title=?
                 AND j.stage='superseded' AND j.attempts=? AND j.next_attempt=? AND j.error IS ?
                 AND j.old_source_ids='[]' AND j.new_source_id IS NULL
                 AND j.prior_source_ids IS NULL AND j.failure_phase IS NULL
                 AND s.revision=? AND s.state=?""",
                (
                    *key,
                    job["attempts"],
                    job["next_attempt"],
                    job["error"],
                    current["revision"],
                    current["state"],
                ),
            ).fetchone()
            is not None
        )
    except (OSError, sqlite3.Error, ValueError):
        return False
