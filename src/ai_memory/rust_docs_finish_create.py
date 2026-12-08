"""Persist candidate Docs identity and independently confirmed title separately."""

import json
import os
import sqlite3

from .outbound_policy import OUTBOUND_POLICY
from .privacy import snapshot_sha256
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer

_PART = """SELECT p.document_id,p.source_id,p.creating,p.linking,
                  d.value AS docs,n.value AS notebook,c.value AS name,instance.value AS archive_instance
    FROM google_docs_parts p JOIN segments s ON s.id=p.segment_id
    JOIN sync_jobs j ON j.segment_id=s.id AND j.revision=s.revision
    JOIN outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
    JOIN settings d ON d.key='docs_web_session' JOIN settings n ON n.key='notebook_id'
    LEFT JOIN settings instance ON instance.key='archive_instance_id'
    LEFT JOIN checkpoints c ON c.key='docs-create-name:'||p.segment_id||':'||p.part
    WHERE p.part=? AND p.segment_id=? AND s.revision=? AND j.id=? AND j.title=? AND o.sha256=?
      AND o.masking_policy=? AND s.state IN ('open','sealed') AND j.stage IN ('pending','blocked')
      AND j.new_source_id IS NULL"""


def finish_docs_create(
    store,
    authority,
    part,
    document_id,
    *,
    before_claim,
    creation_title=None,
    verified_title=None,
):
    """True for durable scoped state, False to hold, None before native handoff."""
    if authority is None:
        return None
    scoped = borrow_archive_writer(store, docs=True)
    if scoped is None:
        return None
    binary, path, lock, identity = scoped
    segment, revision, job_id, title, sha = authority
    confirmed = verified_title is not None
    if type(document_id) is not str or not document_id or (not confirmed and not creation_title):
        return False
    args = (part, *authority, OUTBOUND_POLICY)
    db = store.connection
    try:
        row = db.execute(_PART, args).fetchone()
        if (
            row is None
            or row["source_id"] is not None
            or row["creating"] != 1
            or row["linking"]
            or row["document_id"] != (document_id if confirmed else None)
        ):
            return False
        if row["name"] is None or row["archive_instance"] is None:
            # Legacy reservations predate the archive-specific title receipt.
            return None
        if not confirmed and json.loads(row["name"]) != creation_title:
            return False
    except (ValueError, RecursionError, sqlite3.Error):
        return False

    packet = json.dumps(
        dict(
            version=1,
            archive=str(path),
            device=identity[0],
            inode=identity[1],
            phase="confirmed_title" if confirmed else "candidate",
            segment=segment,
            revision=revision,
            part=part,
            job_id=job_id,
            title=title,
            outbound_sha256=sha,
            masking_policy=OUTBOUND_POLICY,
            docs_binding_sha256=snapshot_sha256(row["docs"]),
            notebook_binding_sha256=snapshot_sha256(row["notebook"]),
            creation_title_sha256=snapshot_sha256(row["name"]),
            document_id=document_id,
            verified_title=verified_title,
        ),
        separators=(",", ":"),
    ).encode("ascii")
    if len(packet) > _MAX_PACKET:
        return None
    try:
        fd = _seal_packet(packet, "memory-finish-docs-create")
    except (OSError, ValueError):
        return None
    try:
        before_claim()
    except BaseException:
        os.close(fd)
        raise
    try:
        raw = _run_local_rust(
            [str(binary), "--finish-docs-create", str(fd)],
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
            and reply
            == {
                "version": 1,
                "status": "conflict",
            }
        ):
            return False
    except (OSError, ValueError, RecursionError, _BridgeError):
        # Reconcile the durable row; never send a second browser create or rename.
        pass
    finally:
        os.close(fd)
    try:
        info = _private(path)
        if (info.st_dev, info.st_ino) != identity:
            return False
        current = db.execute(_PART, args).fetchone()
    except (OSError, ValueError, sqlite3.Error):
        return False
    expected = list(row)
    expected[0] = document_id
    expected[2] = 0 if confirmed else 1
    return current is not None and tuple(current) == tuple(expected)
