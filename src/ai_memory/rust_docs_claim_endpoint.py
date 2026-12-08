"""Scope the durable pre-network fences for Docs creation and Notebook linking."""

import json
import os
import sqlite3

from .outbound_policy import OUTBOUND_POLICY
from .privacy import snapshot_sha256
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer

_GATE = """SELECT p.document_id,p.source_id,p.creating,p.linking,p.written_hash,p.indexed_hash,
                  d.value AS docs,n.value AS notebook,c.value AS proof
    FROM google_docs_parts p JOIN segments s ON s.id=p.segment_id
    JOIN sync_jobs j ON j.segment_id=s.id AND j.revision=s.revision
    JOIN outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
    JOIN settings d ON d.key='docs_web_session' JOIN settings n ON n.key='notebook_id'
    LEFT JOIN checkpoints c ON c.key=?
    WHERE p.part=? AND p.segment_id=? AND s.revision=? AND j.id=? AND j.title=? AND o.sha256=?
      AND o.masking_policy=? AND s.state IN ('open','sealed') AND j.stage IN ('pending','blocked')
      AND j.new_source_id IS NULL"""


def claim_docs_endpoint(
    store, authority, part, action, *, before_claim, document_id=None, creation_title=None
):
    """True for a proved local fence, False for hold, None for portable."""
    if authority is None:
        return None
    owner = borrow_archive_writer(store, docs=True)
    if owner is None:
        return None
    binary, path, lock, identity = owner
    segment, revision, job_id, title, sha = authority
    if action == "create" and document_id is None and creation_title:
        proof_key = f"docs-create-name:{segment}:{part}"
        index = 2
    elif action == "link" and document_id:
        proof_key = f"docs-web:{document_id}"
        index = 3
    else:
        return False
    args = (proof_key, part, *authority, OUTBOUND_POLICY)
    db = store.connection
    try:
        row = db.execute(_GATE, args).fetchone()
        if row is None or row["document_id"] != document_id or row["source_id"] is not None:
            return False
        if row["creating"] or row["linking"] or not row["proof"]:
            return False
        proof = json.loads(row["proof"])
        if action == "create" and proof != creation_title:
            return False
        if action == "link" and (
            not isinstance(proof, dict)
            or proof.keys() != {"text"}
            or not isinstance(proof["text"], str)
            or not row["written_hash"]
        ):
            return False
    except (ValueError, RecursionError, sqlite3.Error):
        return False
    packet = json.dumps(
        dict(
            version=1,
            archive=str(path),
            device=identity[0],
            inode=identity[1],
            action=action,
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
            creating=row["creating"],
            linking=row["linking"],
            written_hash=row["written_hash"],
            indexed_hash=row["indexed_hash"],
            authority_sha256=snapshot_sha256(row["proof"]),
        ),
        separators=(",", ":"),
    ).encode("ascii")
    if len(packet) > _MAX_PACKET:
        return None
    try:
        fd = _seal_packet(packet, "memory-claim-docs-endpoint")
    except (OSError, ValueError):
        return None
    try:
        before_claim()
    except BaseException:
        os.close(fd)
        raise
    try:
        raw = _run_local_rust(
            [str(binary), "--claim-docs-endpoint", str(fd)],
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
            return False
    except (OSError, ValueError, RecursionError, _BridgeError):
        pass
    finally:
        os.close(fd)
    try:
        after = _private(path)
        if (after.st_dev, after.st_ino) != identity:
            return False
        current = db.execute(_GATE, args).fetchone()
    except (OSError, ValueError, sqlite3.Error):
        return False
    expected = list(row)
    expected[index] = 1
    return current is not None and tuple(current) == tuple(expected)
