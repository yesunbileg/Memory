"""Own the exact local Docs receipt transition after indexed-text proof."""

import json
import re
from pathlib import Path

from .outbound_policy import OUTBOUND_POLICY
from .privacy import snapshot_sha256
from .revisions import OutboundSnapshotConflict
from .rust_sync_checkpoint_wait import run_generation_writer
from .rust_sync_finish_cleanup import _MAX_PACKET, borrow_archive_writer
from .web_docs_transport import DocsReconciliationRequired

_QUERY = Path(__file__).with_name("docs-index-checkpoint.sql").read_text(encoding="utf-8")


def _row(store, keys):
    row = store.connection.execute(_QUERY, keys).fetchone()
    return tuple(row) if row is not None else None


def _generation(store):
    db = store.connection
    return db.execute("PRAGMA main.data_version").fetchone()[0], db.total_changes


def _sha(value):
    return snapshot_sha256(json.dumps(value, ensure_ascii=False, separators=(",", ":")))


def capture_index_checkpoint(
    store, authority, part, document_id, source_id, wanted, receipt, model
):
    if authority is None:
        return None
    owner = borrow_archive_writer(store, docs=True)
    if owner is None:
        return None
    keys = (*authority, part, document_id, source_id, wanted, OUTBOUND_POLICY)
    observed = _row(store, keys)
    if observed is None or observed[0] == wanted:
        return None
    state = json.loads(observed[1])
    if (
        type(state) is not dict
        or list(state) != ["nonce", "pending"]
        or state["pending"] is not True
    ):
        return None
    nonce = state["nonce"]
    if (
        type(nonce) is not str
        or not re.fullmatch("[0-9a-f]{32}", nonce)
        or snapshot_sha256(f"{nonce}:{wanted}")[:24] != receipt
        or observed[1] != json.dumps(state)
        or observed[2] != json.dumps({"text": model}, ensure_ascii=False)
    ):
        return None
    final = wanted, json.dumps({"nonce": nonce, "pending": False}), *observed[2:]
    return owner, keys, observed, final, _generation(store), receipt


def finish_index_checkpoint(store, witness, verify_approval):
    owner, keys, observed, final, generation, receipt = witness
    binary, path, lock, (device, inode) = owner

    def verify(*, baseline=None):
        if (
            borrow_archive_writer(store, docs=True) != owner
            or _row(store, keys) != (observed if baseline is None else final)
            or _generation(store) != (generation if baseline is None else baseline)
        ):
            raise DocsReconciliationRequired("journal_changed")
        verify_approval()

    verify()
    packet = json.dumps(
        dict(
            version=1,
            archive=str(path),
            device=device,
            inode=inode,
            keys=keys,
            observed_sha256=_sha(observed),
            indexed_receipt=receipt,
        ),
        separators=(",", ":"),
    ).encode("ascii")
    if len(packet) > _MAX_PACKET:
        raise DocsReconciliationRequired("read_unavailable")
    try:
        result = run_generation_writer(
            binary,
            lock,
            packet,
            "--finish-docs-index",
            "memory-finish-docs-index",
            keys[0],
            generation,
            verify,
            lambda: _generation(store),
        )
    except OutboundSnapshotConflict:
        raise DocsReconciliationRequired("read_unavailable") from None
    if result is None:
        # A selected writer or lost ACK never authorizes another attempt.
        raise DocsReconciliationRequired("read_unavailable")
