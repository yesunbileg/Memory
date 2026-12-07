"""Retire a stale unsent job, retaining predecessor obligations without dispatch."""

import json
import os
import sqlite3
import struct

from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer


def supersede_unsent(store, job, current):
    """True only after durable supersession, False to hold, None before handoff."""
    old = job["old_source_ids"]
    if (
        job["new_source_id"] is not None
        or job["prior_source_ids"] is not None
        or job["failure_phase"] is not None
        or job["stage"] not in ("pending", "blocked")
    ):
        return None
    try:
        obligations = json.loads(old)
    except (TypeError, ValueError, RecursionError):
        return None
    if (
        type(obligations) is not list
        or len(obligations) > 1024
        or any(
            type(item) is not str
            or not 0 < len(item) <= 512
            or any(not " " <= char <= "~" for char in item)
            for item in obligations
        )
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
            **({"old_source_ids": old} if old != "[]" else {}),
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
        # Check both sides of the same transition in one SQLite snapshot:
        # independent reads could combine incompatible local generations.
        return (
            db.execute(
                """WITH RECURSIVE descendants(id) AS (
                     SELECT :segment UNION SELECT sp.segment_id FROM main.segment_parents sp
                     JOIN descendants d ON sp.parent_id=d.id
                   )
                   SELECT 1 FROM main.sync_jobs j JOIN main.segments s ON s.id=j.segment_id
                   WHERE j.id=:id AND j.segment_id=:segment AND j.revision=:revision
                     AND j.title=:title AND j.stage='superseded'
                     AND j.attempts=:attempts AND j.next_attempt=:next_attempt
                     AND j.error IS :error AND j.old_source_ids=:old
                     AND j.new_source_id IS NULL AND j.prior_source_ids IS NULL
                     AND j.failure_phase IS NULL
                     AND s.revision=:current_revision AND s.state=:current_state
                     AND (:empty OR EXISTS (
                       SELECT 1 FROM main.sync_jobs target
                       JOIN main.segments successor ON successor.id=target.segment_id
                       JOIN descendants d ON d.id=target.segment_id
                       WHERE successor.state!='retired' AND successor.revision=target.revision
                         AND target.stage NOT IN ('done','missing','superseded')
                         AND CASE WHEN json_valid(target.old_source_ids) THEN
                           json_type(target.old_source_ids)='array' AND NOT EXISTS (
                             SELECT 1 FROM json_each(:old) wanted
                             WHERE NOT EXISTS (
                               SELECT 1 FROM json_each(target.old_source_ids) retained
                               WHERE retained.type='text' AND wanted.value=retained.value
                             )
                           )
                         ELSE 0 END
                     ))""",
                {
                    "id": key[0],
                    "segment": key[1],
                    "revision": key[2],
                    "title": key[3],
                    "attempts": job["attempts"],
                    "next_attempt": job["next_attempt"],
                    "error": job["error"],
                    "old": old,
                    "current_revision": current["revision"],
                    "current_state": current["state"],
                    "empty": not obligations,
                },
            ).fetchone()
            is not None
        )
    except (OSError, sqlite3.Error, ValueError):
        return False
