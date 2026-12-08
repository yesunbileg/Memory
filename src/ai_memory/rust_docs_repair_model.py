"""Reserve a fresh local repair receipt before any new editor write."""

import json
import re
from pathlib import Path
from uuid import uuid4

from .outbound_policy import OUTBOUND_POLICY
from .revisions import OutboundSnapshotConflict
from .rust_docs_index_checkpoint import _generation, _sha
from .rust_sync_checkpoint_wait import run_generation_writer
from .rust_sync_finish_cleanup import _MAX_PACKET, borrow_archive_writer
from .web_docs_transport import DocsReconciliationRequired

_QUERY = Path(__file__).with_name("docs-repair-model.sql").read_text(encoding="utf-8")
_HASH = re.compile(r"[a-f0-9]{64}\Z")
_NONCE = re.compile(r"[a-f0-9]{32}\Z")


def capture_repair_generation(store, authority, journal):
    # A prior pending/retained repair can legitimately rebind the journal
    # through another native owner. That compatibility case is not new repair.
    if authority is None:
        return None
    external = _generation(store)[0]
    if journal._load().keys() != {"text"} or _generation(store)[0] != external:
        return None
    return external


def reserve_repair_model(store, authority, row, verify_approval, external_generation):
    if authority is None or verify_approval is None or external_generation is None:
        return False
    if len(authority) != 5:
        return False
    owner = borrow_archive_writer(store, docs=True)
    if owner is None or row["indexed_hash"] is None or row["source_id"] is None:
        return False
    generation = _generation(store)
    if generation[0] != external_generation:
        raise DocsReconciliationRequired("journal_changed")
    keys = (*authority, row["part"], row["document_id"], row["source_id"], OUTBOUND_POLICY)

    def query():
        current = store.connection.execute(_QUERY, keys).fetchone()
        return tuple(current) if current is not None else None

    witness = query()
    if witness is None:
        return False
    indexed, raw_receipt, written, raw_journal, *_ = witness
    if (indexed, written) != (row["indexed_hash"], row["written_hash"]):
        raise DocsReconciliationRequired("journal_changed")
    if not all(type(value) is str and _HASH.fullmatch(value) for value in (indexed, written)):
        return False
    if raw_receipt is not None:
        receipt = json.loads(raw_receipt)
        if (
            type(receipt) is not dict
            or list(receipt) != ["nonce", "pending"]
            or receipt["pending"] is not False
            or type(receipt["nonce"]) is not str
            or not _NONCE.fullmatch(receipt["nonce"])
            or raw_receipt != json.dumps(receipt)
        ):
            return False
    journal = json.loads(raw_journal)
    if (
        type(journal) is not dict
        or list(journal) != ["text", "repair", "repair_pending"]
        or type(journal["text"]) is not str
        or journal["repair"] is not True
        or journal["repair_pending"] is not None
        or len(journal["text"].encode("utf-8")) > 4 * 1024 * 1024
    ):
        return False

    binary, path, lock, (device, inode) = owner
    nonce = uuid4().hex
    final = None, json.dumps({"nonce": nonce, "pending": True}), *witness[2:]

    def verify(*, baseline=None):
        if (
            borrow_archive_writer(store, docs=True) != owner
            or query() != (witness if baseline is None else final)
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
            observed_sha256=_sha(witness),
            nonce=nonce,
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
            "--reserve-docs-repair-model",
            "memory-docs-repair-model",
            authority[0],
            generation,
            verify,
            lambda: _generation(store),
        )
    except OutboundSnapshotConflict:
        raise DocsReconciliationRequired("read_unavailable") from None
    if result is None:
        raise DocsReconciliationRequired("read_unavailable")
    return True
