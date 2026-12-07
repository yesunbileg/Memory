"""Classify immutable Docs mirror evidence in the installed local Rust CLI.

No provider access or journal mutation. A present but failing helper holds the
candidate; an absent helper or noncanonical shape keeps portable semantics.
"""

import json
import re

from ._native_helpers import bundled_helper
from .rust_catalog import _BridgeError, _run_local_rust

_MAX_PACKET = 8 * 1024 * 1024
_HASH = re.compile(r"[0-9a-f]{64}\Z")
_PREFIX = re.compile(r"Memory publication receipt [0-9a-f]{24}\n\Z")


def _identifier(value):
    return type(value) is str and 0 < len(value) <= 512


def _revision(value):
    return type(value) is int and 0 <= value < 2**63


def _classify(packet, replies):
    try:
        wire = json.dumps(packet, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    except (ValueError, RecursionError):
        return None
    if len(wire) > _MAX_PACKET:
        return None
    try:
        binary = bundled_helper("memory-rust-cli")
        if binary is None:
            return None
        raw = _run_local_rust(
            [str(binary), "--classify-docs-mirror"],
            child_errors=set(),
            request=wire,
            request_limit=_MAX_PACKET,
            response_limit=32,
            timeout=3,
        )
    except (OSError, ValueError, RecursionError, _BridgeError):
        return "blocked"
    return replies.get(raw, "blocked")


def classify_source(row, mapping, inventory):
    """Classify a canonical attested mapping; None means portable input."""
    if type(mapping) is not dict or not mapping:
        return None
    source_id, document_id = row["source_id"], row["document_id"]
    segment_id = row["segment_id"]
    remote = inventory.get(source_id, {})
    if type(remote) is not dict:
        return None
    mapped_segment = mapping.get("segment_id")
    content_hash = mapping.get("content_hash")
    source_revision, revision = mapping.get("source_revision"), mapping.get("revision")
    remote_document_id = remote.get("drive_document_id")
    if (
        not all(_identifier(value) for value in (source_id, document_id, segment_id, mapped_segment))
        or mapping.get("source_id") != source_id
        or type(content_hash) is not str
        or (content_hash != "" and not _HASH.fullmatch(content_hash))
        or not _revision(source_revision)
        or not _revision(revision)
        or (remote_document_id is not None and not _identifier(remote_document_id))
    ):
        return None
    return _classify(
        dict(
            version=1,
            operation="source",
            segment_id=segment_id,
            mapped_segment=mapped_segment,
            content_hash=content_hash,
            source_revision=source_revision,
            revision=revision,
            document_id=document_id,
            remote_document_id=remote_document_id,
        ),
        {b"eligible\n": "eligible", b"skip\n": "skip"},
    )


def classify_committed_journal(text, prefix, written_hash):
    """Compare the committed receipt prefix and exact UTF-8 payload hash.

    The caller must reject *all* non-committed journal shapes before invoking
    this helper. Never send pending packets or repair records to the child.
    """
    if (
        type(text) is not str
        or len(text) > _MAX_PACKET
        or type(prefix) is not str
        or not _PREFIX.fullmatch(prefix)
        or type(written_hash) is not str
        or not _HASH.fullmatch(written_hash)
    ):
        return None
    return _classify(
        dict(version=1, operation="journal", text=text, prefix=prefix, written_hash=written_hash),
        {b"candidate\n": "candidate", b"blocked\n": "blocked"},
    )
