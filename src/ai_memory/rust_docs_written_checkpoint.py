"""Finalize or invalidate local receipt hashes for the exact current editor model."""

import json
import re
from pathlib import Path

from .outbound_policy import OUTBOUND_POLICY
from .privacy import snapshot_sha256
from .revisions import OutboundSnapshotConflict
from .rust_docs_index_checkpoint import _generation, _sha
from .rust_sync_checkpoint_wait import run_generation_writer
from .rust_sync_finish_cleanup import _MAX_PACKET, borrow_archive_writer
from .web_docs_transport import DocsReconciliationRequired

_QUERY = Path(__file__).with_name("docs-written-checkpoint.sql").read_text(encoding="utf-8")
_HASH = re.compile(r"[a-f0-9]{64}\Z")
_NONCE = re.compile(r"[a-f0-9]{32}\Z")


def _row(store, keys):
    found = store.connection.execute(_QUERY, keys).fetchone()
    return tuple(found) if found is not None else None


def capture_written_checkpoint(
    store, authority, part, document_id, source_id, wanted, model, *, invalidate=False
):
    if authority is None or source_id is None:
        return None
    owner = borrow_archive_writer(store, docs=True)
    if owner is None:
        return None
    keys = (*authority, part, document_id, source_id, OUTBOUND_POLICY)
    generation = _generation(store)
    observed = _row(store, keys)
    if observed is None:
        return None
    written, indexed, raw_receipt, raw_journal, *_ = observed
    if invalidate and (written, indexed) != (wanted, wanted):
        return None
    if not invalidate and (written == wanted or (indexed is not None and indexed != written)):
        return None
    if written is not None and not _HASH.fullmatch(written):
        return None
    if raw_journal != json.dumps({"text": model}, ensure_ascii=False):
        return None
    receipt = wanted[:24]
    if raw_receipt is not None:
        state = json.loads(raw_receipt)
        if (
            type(state) is not dict
            or list(state) != ["nonce", "pending"]
            or type(state["pending"]) is not bool
            or (state["pending"] and indexed is not None)
            or type(state["nonce"]) is not str
            or not _NONCE.fullmatch(state["nonce"])
            or raw_receipt != json.dumps(state)
        ):
            return None
        receipt = snapshot_sha256(f"{state['nonce']}:{wanted}")[:24]
    prefix = f"Memory publication receipt {receipt}\n"
    if not model.startswith(prefix) or snapshot_sha256(model[len(prefix) :]) != wanted:
        return None
    if _generation(store) != generation:
        raise DocsReconciliationRequired("journal_changed")
    final = (None, None, *observed[2:]) if invalidate else (wanted, *observed[1:])
    return owner, keys, observed, final, generation, snapshot_sha256(model), wanted


def finish_written_checkpoint(store, witness, remote_revision, verify_approval, *, rejected=None):
    owner, keys, observed, final, generation, model_hash, wanted = witness
    binary, path, lock, (device, inode) = owner
    if final[0] is None:
        if (
            rejected not in {"docs_web_conflict", "docs_web_uncertain"}
            or remote_revision is not None
        ):
            raise DocsReconciliationRequired("read_unavailable")
    elif (
        rejected is not None or type(remote_revision) is not int or not 0 <= remote_revision < 2**53
    ):
        raise DocsReconciliationRequired("read_unavailable")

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
            wanted=wanted,
            model_sha256=model_hash,
            remote_revision=remote_revision,
            rejected=rejected,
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
            "--finish-docs-written",
            "memory-finish-docs-written",
            keys[0],
            generation,
            verify,
            lambda: _generation(store),
        )
    except OutboundSnapshotConflict:
        raise DocsReconciliationRequired("read_unavailable") from None
    if result is None:
        raise DocsReconciliationRequired("read_unavailable")
