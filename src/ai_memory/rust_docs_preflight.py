"""Local multipart journal routing. Send only structural flags to Rust."""

from .notebook import NotebookLMError, _native_provider_response
from .web_docs_transport import DocsReconciliationRequired

_REPLIES = {b"pending\n", b"repair_pending\n", b"hold\n", b"noop\n"}


def preflight_route(record):
    # Journal JSON is locally loaded. Refuse malformed non-object records rather
    # than treating one as a cleared journal. Never send its text or hashes.
    if type(record) is not dict:
        raise DocsReconciliationRequired("read_unavailable")
    facts = {
        "pending_present": "pending" in record,
        "repair_pending_present": "repair_pending" in record,
        "repair_pending_truthy": bool(record.get("repair_pending")),
        "repair_present": "repair" in record,
    }
    try:
        reply = _native_provider_response(
            {"kind": "docs_preflight", "request": facts}, _REPLIES
        )
    except NotebookLMError:
        # A present but unusable policy helper must not authorize editor access.
        raise DocsReconciliationRequired("read_unavailable") from None
    if reply is not None:
        return reply.decode("ascii").strip()
    # Source-only/unsupported platform compatibility, before editor transport.
    if facts["pending_present"]:
        return "pending"
    if facts["repair_pending_truthy"]:
        return "repair_pending"
    if facts["repair_present"] and not facts["repair_pending_present"]:
        return "hold"
    return "noop"
