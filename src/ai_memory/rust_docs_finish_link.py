"""Atomically adopt a positively observed NotebookLM Drive identity."""

import json
import os
import sqlite3

from .outbound_policy import OUTBOUND_POLICY
from .privacy import snapshot_sha256
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer

_LINK = """SELECT p.document_id,p.source_id,p.creating,p.linking,p.written_hash,p.indexed_hash,
                  d.value AS docs,n.value AS notebook,journal.value AS journal,
                  receipt.value AS receipt, local_owner.value AS ownership,
                  EXISTS(SELECT 1 FROM registered_sources r WHERE r.source_id=?) AS registered
    FROM google_docs_parts p JOIN segments s ON s.id=p.segment_id
    JOIN sync_jobs j ON j.segment_id=s.id AND j.revision=s.revision
    JOIN outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
    JOIN settings d ON d.key='docs_web_session' JOIN settings n ON n.key='notebook_id'
    JOIN checkpoints journal ON journal.key='docs-web:'||p.document_id
    LEFT JOIN checkpoints receipt ON receipt.key=?
    LEFT JOIN checkpoints local_owner ON local_owner.key=?
    WHERE p.part=? AND p.segment_id=? AND s.revision=? AND j.id=? AND j.title=?
      AND o.sha256=? AND o.masking_policy=? AND s.state IN ('open','sealed')
      AND j.stage IN ('pending','blocked') AND j.new_source_id IS NULL"""


def finish_docs_link(store, authority, part, document_id, source_id, observed, *, before_claim):
    """Finish only the exact independently verified identity; None is portable."""
    if authority is None:
        return None
    owner = borrow_archive_writer(store, docs=True)
    if owner is None:
        return None
    if observed.get("id") != source_id or observed.get("drive_document_id") != document_id:
        return False
    binary, path, lock, identity = owner
    segment, revision, job_id, title, sha = authority
    request_key = f"docs-link-result:{segment}:{part}"
    ownership_key = f"docs-link-ownership:{source_id}"
    args = (source_id, request_key, ownership_key, part, *authority, OUTBOUND_POLICY)
    db = store.connection
    try:
        row = db.execute(_LINK, args).fetchone()
        if (
            row is None
            or row["document_id"] != document_id
            or row["source_id"] is not None
            or row["creating"]
            or row["linking"] not in (0, 1)
            or not row["written_hash"]
        ):
            return False
        retained = row["receipt"]
        created = retained is not None and json.loads(retained) == [document_id, source_id]
    except (ValueError, RecursionError, sqlite3.Error):
        return False

    packet = json.dumps(
        dict(
            version=1,
            archive=str(path),
            device=identity[0],
            inode=identity[1],
            segment=segment,
            revision=revision,
            part=part,
            job_id=job_id,
            title=title,
            outbound_sha256=sha,
            masking_policy=OUTBOUND_POLICY,
            docs_binding_sha256=snapshot_sha256(row["docs"]),
            notebook_binding_sha256=snapshot_sha256(row["notebook"]),
            document_id=document_id,
            source_id=source_id,
            linking=row["linking"],
            written_hash=row["written_hash"],
            indexed_hash=row["indexed_hash"],
            journal_sha256=snapshot_sha256(row["journal"]),
            retained_receipt_sha256=None if retained is None else snapshot_sha256(retained),
        ),
        separators=(",", ":"),
    ).encode("ascii")
    if len(packet) > _MAX_PACKET:
        return None
    try:
        fd = _seal_packet(packet, "memory-finish-docs-link")
    except (OSError, ValueError):
        return None
    try:
        before_claim()
    except BaseException:
        os.close(fd)
        raise
    try:
        raw = _run_local_rust(
            [str(binary), "--finish-docs-link", str(fd)],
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
            and receipt == {"version": 1, "status": "conflict"}
        ):
            return False
    except (OSError, ValueError, RecursionError, _BridgeError):
        # Independently re-observe the durable SQLite binding on a lost ACK.
        # Never ask either provider to link a second time.
        pass
    finally:
        os.close(fd)

    try:
        after = _private(path)
        if (after.st_dev, after.st_ino) != identity:
            return False
        current = db.execute(_LINK, args).fetchone()
    except (OSError, ValueError, sqlite3.Error):
        return False
    if current is None:
        return False
    expected = list(row)
    expected[1] = source_id
    expected[3] = 0
    expected[9] = None
    expected[10] = (
        row["ownership"]
        if row["ownership"] is not None
        else ("created" if created else "discovered")
    )
    expected[11] = int(bool(row["registered"]) or created)
    return tuple(current) == tuple(expected)
