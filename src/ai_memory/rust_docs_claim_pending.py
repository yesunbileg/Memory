"""Persist a bounded Docs save packet before the publisher can send it."""

import json
import os
import sqlite3

from .outbound_policy import OUTBOUND_POLICY
from .privacy import snapshot_sha256
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer

_BOUND_JOB = """SELECT p.segment_id,p.part,s.revision,j.id,j.title,o.sha256,
                       d.value,n.value,c.value AS journal
    FROM google_docs_parts p JOIN segments s ON s.id=p.segment_id
    JOIN sync_jobs j ON j.segment_id=s.id AND j.revision=s.revision
    JOIN outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
    JOIN settings d ON d.key='docs_web_session'
    JOIN settings n ON n.key='notebook_id'
    LEFT JOIN checkpoints c ON c.key='docs-web:'||p.document_id
    WHERE p.document_id=? AND s.id=? AND s.revision=? AND j.id=? AND j.title=?
      AND o.sha256=? AND o.masking_policy=? AND s.state IN ('open','sealed')
      AND j.stage IN ('pending','blocked') AND j.new_source_id IS NULL"""


def claim_docs_pending(store, document_id, previous, pending, authority):
    """True for exact durable ownership, an observation to hold, None if unsupported."""
    owner = borrow_archive_writer(store, docs=True)
    if owner is None or set(previous) != {"text"}:
        return None
    binary, path, lock, identity = owner
    db = store.connection
    criteria = (document_id, *authority, OUTBOUND_POLICY)
    try:
        bound = db.execute(_BOUND_JOB, criteria).fetchone()
        if bound is None:
            return "journal_changed"
        segment, part, revision, key, title, outbound_sha, docs, notebook, journal = bound
        recorded = {"text": ""} if journal is None else json.loads(journal)
        if recorded != previous:
            return "journal_changed"
    except (ValueError, RecursionError, sqlite3.Error):
        return "read_unavailable"
    packet = json.dumps(
        dict(
            version=1,
            archive=str(path),
            device=identity[0],
            inode=identity[1],
            docs_binding_sha256=snapshot_sha256(docs),
            notebook_binding_sha256=snapshot_sha256(notebook),
            document_id=document_id,
            segment=segment,
            part=part,
            revision=revision,
            job_id=key,
            job_title=title,
            outbound_sha256=outbound_sha,
            masking_policy=OUTBOUND_POLICY,
            journal_sha256=None if journal is None else snapshot_sha256(journal),
            before_sha256=snapshot_sha256(previous["text"]),
            pending_id=pending["id"],
            pending_text=pending["text"],
            pending_sha256=snapshot_sha256(pending["text"]),
        ),
        separators=(",", ":"),
        ensure_ascii=False,
    ).encode("utf-8")
    if len(packet) > _MAX_PACKET:
        return None
    try:
        fd = _seal_packet(packet, "memory-claim-docs")
    except (OSError, ValueError):
        return None
    try:
        raw = _run_local_rust(
            [str(binary), "--claim-docs-pending", str(fd)],
            child_errors=set(),
            inherited_stdin=lock,
            pass_fds=(fd,),
            response_limit=128,
            timeout=0.75,
        )
        receipt = json.loads(
            raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            type(receipt) is dict
            and type(receipt.get("version")) is int
            and receipt
            == {
                "version": 1,
                "status": "conflict",
            }
        ):
            return "journal_changed"
    except (OSError, ValueError, RecursionError, _BridgeError):
        # Only this original caller owns the right to proceed. Re-prove its
        # exact packet before calling the provider, even after a lost reply.
        pass
    finally:
        os.close(fd)
    try:
        after = _private(path)
        if (after.st_dev, after.st_ino) != identity:
            return "journal_changed"
        current = db.execute(_BOUND_JOB, criteria).fetchone()
    except (OSError, ValueError, sqlite3.Error):
        return "read_unavailable"
    expected = json.dumps({"text": previous["text"], "pending": pending}, ensure_ascii=False)
    return (
        True
        if current is not None and tuple(current) == (*tuple(bound)[:-1], expected)
        else "read_unavailable"
    )
