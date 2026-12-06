"""Adopt a verified retained Docs save without reaching the provider again."""

import json
import os
import sqlite3

from .privacy import snapshot_sha256
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer

_BOUND_PART = """SELECT p.segment_id,p.part,s.revision,binding.value,notebook.value,c.value AS journal
    FROM google_docs_parts p JOIN segments s ON s.id=p.segment_id
    JOIN settings binding ON binding.key='docs_web_session'
    JOIN settings notebook ON notebook.key='notebook_id'
    JOIN checkpoints c ON c.key='docs-web:' || p.document_id
    WHERE p.document_id=? AND s.state IN ('open','sealed')"""


def confirm_docs_write(store, document_id, record, remote_sha, remote_revision):
    """Return True on proof, an observation for a hold, or None if unsupported."""
    owner = borrow_archive_writer(store, docs=True)
    if owner is None:
        return None
    binary, path, lock, identity = owner
    if set(record) != {"text", "pending"} or set(record["pending"]) != {"id", "text"}:
        return None
    pending = record["pending"]
    if (
        type(pending["id"]) is not str
        or not 0 < len(pending["id"]) <= 128
        or type(remote_revision) is not int
        or not 0 <= remote_revision < 2**63
        or snapshot_sha256(pending["text"]) != remote_sha
    ):
        return "journal_changed"
    db = store.connection
    try:
        bound = db.execute(_BOUND_PART, (document_id,)).fetchone()
        if bound is None:
            return "journal_changed"
        segment, part, revision, binding, notebook, journal = bound
        if json.loads(journal) != record:
            return "journal_changed"
    except (sqlite3.Error, ValueError, RecursionError):
        return "read_unavailable"
    packet = json.dumps(
        dict(
            version=1,
            archive=str(path),
            device=identity[0],
            inode=identity[1],
            docs_binding_sha256=snapshot_sha256(binding),
            notebook_binding_sha256=snapshot_sha256(notebook),
            document_id=document_id,
            segment=segment,
            part=part,
            revision=revision,
            pending_id=pending["id"],
            journal_sha256=snapshot_sha256(journal),
            before_sha256=snapshot_sha256(record["text"]),
            remote_sha256=remote_sha,
            remote_revision=remote_revision,
        ),
        separators=(",", ":"),
    ).encode("ascii")
    if len(packet) > _MAX_PACKET:
        return None
    try:
        fd = _seal_packet(packet, "memory-confirm-docs")
    except (OSError, ValueError):
        return None
    try:
        raw = _run_local_rust(
            [str(binary), "--confirm-docs-write", str(fd)],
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
        # A lost worker reply does not prove absence of the local commit.
        # Re-observe exact bytes; never rerun the already observed Docs save.
        pass
    finally:
        os.close(fd)
    try:
        after = _private(path)
        if (after.st_dev, after.st_ino) != identity:
            return "journal_changed"
        current = db.execute(_BOUND_PART, (document_id,)).fetchone()
    except (OSError, ValueError, sqlite3.Error):
        return "read_unavailable"
    expected = json.dumps({"text": pending["text"]}, ensure_ascii=False)
    return (
        True
        if current is not None
        and tuple(current)
        == (
            segment,
            part,
            revision,
            binding,
            notebook,
            expected,
        )
        else "read_unavailable"
    )
