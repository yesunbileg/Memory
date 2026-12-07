"""Direct established-source commit on the existing canonical archive fence.

The read snapshot produces a resident plan. The Rust writer takes its own
BEGIN IMMEDIATE, revalidates every original row and binding, then commits.
No Python mutation callback and no portable replay after native handoff.
"""

import ctypes
import json
import math
import os
import sqlite3
import struct

from .notebook import NotebookLMError
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_existing_reconciliation import (
    _eligible_scope,
    _fact,
    _receipt_facts,
    _verified_opcode,
    resident_reconciliation,
)
from .rust_sync_finish_cleanup import _private, _seal_packet, borrow_archive_writer
from .rust_sync_inventory_inprocess import _call_slot, inventory_planner_loaded

_CAP = 256 * 1024
_BINDING_KEYS = (
    "notebook_id", "archive_instance_id", "notebook_identity", "storage_path", "docs_web_session",
)
_WITNESS = """SELECT m.segment_id,m.source_id,m.revision,
       json_array(m.segment_id,m.source_id,m.revision,s.state,s.revision,s.content_hash,
                  j.id,j.title,j.stage,j.new_source_id,j.old_source_ids,j.attempts,
                  j.error,j.prior_source_ids,j.failure_phase,
                  c.value,r.source_id,r.segment_id,r.revision,r.masking_policy,
                  r.sha256,r.remote_state,o.masking_policy,o.sha256),
       s.state,j.id,j.stage,j.error,j.failure_phase,c.value,
       EXISTS(SELECT 1 FROM source_receipts rr JOIN outbound_revisions oo USING(segment_id,revision)
              WHERE rr.source_id=m.source_id AND rr.segment_id=m.segment_id
                AND rr.revision=m.revision AND rr.masking_policy=3
                AND oo.masking_policy=rr.masking_policy AND oo.sha256=rr.sha256),
       j.next_attempt,r.verified_at
FROM main.source_map m JOIN main.segments s ON s.id=m.segment_id
LEFT JOIN main.sync_jobs j ON j.segment_id=m.segment_id AND j.revision=m.revision
LEFT JOIN main.checkpoints c ON c.key='remote-absence:'||m.segment_id||':'||m.revision
LEFT JOIN main.source_receipts r ON r.source_id=m.source_id
LEFT JOIN main.outbound_revisions o ON o.segment_id=m.segment_id AND o.revision=m.revision
LIMIT 51"""


def capture_inventory_binding(db):
    """Pin a connection-local generation and the exact unparsed settings."""
    version = db.execute("PRAGMA main.data_version").fetchone()[0]
    rows = dict(db.execute(
        "SELECT key,value FROM main.settings WHERE key IN (?, ?, ?, ?, ?)",
        _BINDING_KEYS,
    ))
    return version, db.total_changes, tuple(rows.get(key) for key in _BINDING_KEYS)


def verify_inventory_binding(db, expected):
    current = capture_inventory_binding(db)
    if expected is not None and current != expected:
        raise NotebookLMError(
            "Mapped inventory binding changed; reconcile afresh.", "SnapshotError"
        )
    return current[2]


def _available():
    # The matching packaged ABI advertises this writer. Older wheels do not
    # start an unsupported child and can retain their existing path.
    if not inventory_planner_loaded():
        return False
    library = _call_slot(3)
    if library is None:
        return False
    marker = getattr(library, "memory_inventory_direct_commit_v1", None)
    if marker is None:
        return False
    marker.argtypes = ()
    marker.restype = ctypes.c_uint64
    return marker() == 1


def _float_bits(value):
    return None if value is None else int.from_bytes(struct.pack(">d", value), "big")


def _packet(store, inventory, now, path, identity, expected_binding):
    db = store.connection
    # Read-only transaction: nothing has been written or handed off. Rust
    # must compare this exact snapshot again under the actual write lock.
    db.execute("BEGIN")
    try:
        notebook, archive, account, storage, _docs = verify_inventory_binding(db, expected_binding)
        if not _eligible_scope(store, inventory):
            return None
        rows = _receipt_facts(db)
        if not 1 <= len(rows) <= 50:
            return None
        facts = [_fact(row, inventory) for row in rows]
        if any(fact is None for fact in facts):
            return None
        actions = resident_reconciliation(facts)
        if actions is None or len(actions) != len(rows) or not all(
            _verified_opcode(fact, action)
            for fact, action in zip(facts, actions, strict=True)
        ):
            return None
        witnessed = db.execute(_WITNESS).fetchall()
        if len(witnessed) != len(rows):
            return None
        by_key = {
            (row[0], row[1], row[2]): (row[3], _float_bits(row[11]), _float_bits(row[12]))
            for row in witnessed
        }
        if len(by_key) != len(rows):
            return None
        if notebook is None or type(json.loads(notebook)) is not str or not json.loads(notebook):
            return None
        binding = [archive, account, storage]
        items = []
        for row, fact, action in zip(rows, facts, actions, strict=True):
            key = (row["segment_id"], row["source_id"], row["revision"])
            if key not in by_key:
                return None
            witness, retry_bits, verified_bits = by_key[key]
            items.append(dict(segment=key[0], source=key[1], revision=key[2],
                              fact=fact, action=action, witness=witness,
                              retry_bits=retry_bits, verified_bits=verified_bits))
        raw = json.dumps(dict(
            version=1, archive=str(path), device=identity[0], inode=identity[1],
            notebook=notebook, binding=binding,
            now_bits=_float_bits(now), items=items,
        ), ensure_ascii=True, allow_nan=False, separators=(",", ":")).encode("ascii")
        return raw if len(raw) <= _CAP else None
    finally:
        db.rollback()


def commit_existing_inventory(store, inventory, now, *, expected_binding=None):
    """True only on an exact commit receipt; False only before handoff."""
    db = store.connection
    if db.in_transaction or not math.isfinite(now) or now < 0 or not _available():
        return False
    try:
        owner = borrow_archive_writer(store)
        if owner is None:
            return False
        binary, path, lock, identity = owner
        raw = _packet(store, inventory, now, path, identity, expected_binding)
        if raw is None:
            return False
        fd = _seal_packet(raw, "memory-mapped-inventory")
    except (OSError, ValueError, TypeError, OverflowError, RecursionError, sqlite3.Error):
        # Before handoff the ordinary existing owner remains safe.
        if db.in_transaction:
            raise
        return False
    try:
        # From this point a missing response is not evidence of rollback.
        response = _run_local_rust(
            [str(binary), "--commit-mapped-inventory", str(fd)],
            child_errors=set(), inherited_stdin=lock, pass_fds=(fd,),
            response_limit=128, timeout=0.75,
        )
        reply = json.loads(response.decode(), object_pairs_hook=_unique_keys,
                           parse_constant=_invalid_constant)
        after = _private(path)
        if ((after.st_dev, after.st_ino) == identity and type(reply) is dict
                and type(reply.get("version")) is int
                and reply == {"version": 1, "status": "committed"}):
            return True
    except (OSError, ValueError, RecursionError, _BridgeError):
        pass
    finally:
        os.close(fd)
    # The existing sync activity catches NotebookLMError and stops before
    # enqueue/drain. The code is local and allowlisted; no provider retry is
    # authorized. A later invocation needs a fresh provider observation.
    raise NotebookLMError("Mapped inventory commit not confirmed; reconcile afresh.", "SnapshotError")
