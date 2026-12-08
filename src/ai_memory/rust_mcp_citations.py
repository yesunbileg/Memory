"""Native citation attribution after the gateway's provider/scope checks."""

import hmac
import json
import secrets

from ._native_helpers import bundled_helper
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_mcp_passage import PassageArchive
from .rust_mcp_sync_health import large_archive, pending_witness

_MAX_REFS = 64
_MAX_SEGMENTS = 16
_MAX_ROWS = 512
_MAX_QUOTE_CHARS = 8192
_MAX_BYTES = 192 * 1024
_MIN_BODY_COVERAGE = 8192


def _packet(
    store,
    refs,
    frozen,
    scope,
    load_index,
    *,
    body=False,
    health_scope=None,
    health_coverage=False,
    warm_body=False,
):
    key = secrets.token_bytes(32)

    def digest(value, domain="heading"):
        return hmac.digest(key, f"{domain}\0{value}".encode(), "sha256").hex()

    def receipt(sid, mapping):
        fields = [sid, mapping["segment_id"], mapping["source_revision"], mapping["sha256"]]
        return digest(json.dumps(fields, separators=(",", ":")), "receipt")

    def stale(mapping):
        return not mapping["content_hash"] or mapping["source_revision"] != mapping["revision"]

    wire_refs, evidence_refs, segments = [], [], []
    evidence, slots, sources = [], {}, []
    row_count = 0
    ref_count = 0
    uses_body = False
    indexes, archives = {}, {}
    if not (0 < len(refs) <= _MAX_REFS and 0 < len(frozen) <= 64 and scope.keys() == frozen.keys()):
        return None
    sources_by_slot = {sid: slot for slot, sid in enumerate(frozen)}
    # Classify provider evidence locally. Never hand the child a raw quote,
    # snapshot, or transcript text.
    for ref in refs:
        sid = ref["source_id"]
        if sid not in scope:
            return None
        mapping = scope[sid]
        is_stale = stale(mapping)
        quote = ref.get("cited_text")
        sources.append(
            {
                "source_id": sid,
                "cited_text": quote,
                "citation_number": ref.get("citation_number"),
                "segment_id": mapping["segment_id"],
                "revision": mapping["source_revision"],
                "stale": is_stale,
            }
        )
        if is_stale or not quote:
            wire_refs.append((sources_by_slot[sid], None))
            evidence_refs.append(None)
            continue
        if len(quote) > _MAX_QUOTE_CHARS:
            return None
        lines = {line for line in quote.splitlines() if line.startswith("### ")}
        if not lines:
            if len(quote) >= 24:
                if not (body or warm_body) or ref_count >= (16 if body else 1):
                    return None
                if not body and "*" in quote:
                    return None
                ref_count += 1
                uses_body = True
                wire_refs.append((sources_by_slot[sid], quote))
                evidence_refs.append((mapping["segment_id"], None))
                continue
            wire_refs.append((sources_by_slot[sid], None))
            evidence_refs.append(None)
            continue
        if len(lines) > 64:
            return None
        hashes = sorted(digest(line) for line in lines)
        wire_refs.append((sources_by_slot[sid], hashes))
        evidence_refs.append((mapping["segment_id"], hashes))
    if not any(ref is not None for ref in evidence_refs):
        return None

    # A default body proof must save the existing full status aggregation;
    # on small or unsupported archives the canonical matcher is faster.
    if uses_body and not body and not large_archive(store):
        return None

    for i, ref in enumerate(evidence_refs):
        if ref is None:
            continue
        segment_id, hashes = ref
        if segment_id not in slots:
            if len(segments) == _MAX_SEGMENTS:
                return None
            index = load_index(store, segment_id, bounded=True)
            if index is None:
                return None
            indexes[segment_id] = index
            headings, messages = index
            row_count += len(messages)
            if row_count > _MAX_ROWS:
                return None
            slots[segment_id] = len(segments)
            # load_index already removes headings appearing verbatim in any
            # message body. These are archive witnesses, not provider claims.
            rows = [(digest(line), cid, mid, order) for line, (order, cid, mid) in headings.items()]
            segments.append((digest(segment_id, "segment"), rows))
            evidence.append({mid: (cid, order, hashed) for hashed, cid, mid, order in rows})
        if hashes is None:
            source_slot, quote = wire_refs[i]
            mapping = scope[sources[i]["source_id"]]
            if segment_id not in archives:
                archives[segment_id] = PassageArchive(
                    store, indexes[segment_id], mapping, digest, narrow=not body
                )
            archive = archives[segment_id]
            if archive.revision != mapping["source_revision"] or archive.sha != digest(
                mapping["sha256"], "immutable-snapshot"
            ):
                return None
            candidate = archive.proof(quote)
            if candidate is None:
                return None
            passage_witness, hashes = candidate
            wire_refs[i] = (source_slot, passage_witness)
            evidence_refs[i] = (slots[segment_id], hashes[:1], True)
        else:
            evidence_refs[i] = (slots[segment_id], hashes)
    # All selected receipt commitments are checked, including sources absent
    # from the response. The child never sees their real IDs or receipt hashes.
    scope_rows = [
        (
            receipt(sid, frozen[sid]),
            receipt(sid, scope[sid]),
            digest(frozen[sid]["segment_id"], "segment"),
            digest(scope[sid]["segment_id"], "segment"),
            bool(stale(scope[sid])),
        )
        + (
            (
                digest(frozen[sid]["sha256"], "immutable-snapshot"),
                digest(scope[sid]["sha256"], "immutable-snapshot"),
            )
            if uses_body
            else ()
        )
        for sid in frozen
    ]
    version = 3 if uses_body else 2
    wire = {"version": version, "scope": scope_rows, "segments": segments, "references": wire_refs}
    expected_health = None
    witness = None
    if health_scope is not None:
        minimum = {"minimum": _MIN_BODY_COVERAGE} if uses_body and not body else {}
        witness = pending_witness(store, health_scope, coverage=health_coverage, **minimum)
    if uses_body and (witness is None or "coverage" not in witness):
        if not body:
            return None
        witness = None
    if witness is not None:
        version = wire["version"] = 5 if uses_body else 4
        wire["sync_health"] = witness
        expected_health = (
            "up_to_date"
            if "coverage" in witness and all(total == ready for total, ready in witness["coverage"])
            else "pending"
        )
    packet = json.dumps(wire, separators=(",", ":")).encode("ascii")
    return version, packet, evidence_refs, evidence, sources, expected_health


def _response(data, refs, evidence, sources, *, expected_health=None):
    if (
        type(data) is not dict
        or data.keys()
        != (
            {"version", "groups", "sync_status"}
            if expected_health is not None
            else {"version", "groups"}
        )
        or (expected_health is not None and data["sync_status"] != expected_health)
        or type(data["version"]) is not int
        or data["version"] != 1
        or type(data["groups"]) is not list
        or len(data["groups"]) != len(refs)
    ):
        return None
    output = []
    projected_quote_chars = 0
    for ref, groups, source in zip(refs, data["groups"], sources, strict=True):
        if type(groups) is not list or (ref is None and groups):
            return None
        if ref is not None and len(ref) == 3 and bool(groups) != bool(ref[1]):
            return None
        projected_quote_chars += len(source["cited_text"] or "") * max(len(groups), 1)
        if projected_quote_chars > 256 * 1024 or len(output) + max(len(groups), 1) > 256:
            return None
        if not groups:
            output.append(source)
            continue
        rows = evidence[ref[0]]
        cited = set(ref[1])
        seen_cids, seen_mids = set(), set()
        first_order = -1
        for group in groups:
            if type(group) is not list or len(group) != 2:
                return None
            cid, mids = group
            if type(cid) is not str or cid in seen_cids or type(mids) is not list or not mids:
                return None
            seen_cids.add(cid)
            previous = -1
            for mid in mids:
                if type(mid) is not str or mid in seen_mids or mid not in rows:
                    return None
                owner, order, hashed = rows[mid]
                if owner != cid or order <= previous or hashed not in cited:
                    return None
                seen_mids.add(mid)
                previous = order
            order = rows[mids[0]][1]
            if order <= first_order:
                return None
            first_order = order
            output.append({**source, "conversation_id": cid, "message_ids": mids})
    return output


def project_citations(
    store,
    refs,
    frozen,
    scope,
    load_index,
    *,
    body=False,
    worker=None,
    health_scope=None,
    metadata=None,
    health_coverage=False,
):
    """Return scoped heading or qualified body citations, or defer the whole operation."""
    try:
        binary = bundled_helper("memory-rust-mcp")
        if binary is None:
            if worker is not None:
                worker.close()
            return None
        if (
            projection := _packet(
                store,
                refs,
                frozen,
                scope,
                load_index,
                body=body,
                health_scope=health_scope if worker is not None and metadata is not None else None,
                health_coverage=health_coverage,
                warm_body=health_coverage
                and metadata is not None
                and worker is not None
                and worker.running,
            )
        ) is None:
            return None
        version, packet, wire_refs, evidence, sources, expected_health = projection
        if worker is not None:
            result = (
                worker.request(binary, packet, reuse_only=True)
                if version == 5 and not body
                else worker.request(binary, packet)
            )
        else:
            raw = _run_local_rust(
                [str(binary), f"--project-heading-citations-v{version}"],
                request=packet,
                request_limit=_MAX_BYTES,
                response_limit=_MAX_BYTES,
                child_errors={"citation_projection_deferred"},
                timeout=0.75,
            )
            result = json.loads(
                raw, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
            )
        citations = _response(result, wire_refs, evidence, sources, expected_health=expected_health)
        if worker is not None and result is not None and citations is None:
            worker.reject()
        if citations is not None and version in (4, 5):
            metadata["sync_status"] = result["sync_status"]
        return citations
    except (_BridgeError, KeyError, TypeError, ValueError, RecursionError):
        return None
