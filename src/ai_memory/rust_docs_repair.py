"""Select the local single-document repair proof mode before editor I/O."""

import re

from .notebook import NotebookLMError, _native_provider_response
from .web_docs_transport import DocsReconciliationRequired

_REPLIES = {b"legacy\n", b"fresh\n", b"retained\n", b"hold\n"}


def repair_route(record):
    if type(record) is not dict:
        raise DocsReconciliationRequired("read_unavailable")
    # Only describe the retained hash pair's shape. The actual digests, text,
    # identities and proof comparison must remain in the existing journal.
    candidate = record.get("repair_pending")
    if "repair_pending" not in record:
        shape = "absent"
    elif candidate is None:
        shape = "null"
    elif type(candidate) is dict and all(
        type(candidate.get(key)) is str and re.fullmatch(r"[0-9a-f]{64}", candidate[key])
        for key in ("before", "after")
    ):
        shape = "hash_pair"
    else:
        shape = "invalid"
    facts = {
        "repair_present": "repair" in record,
        "pending_present": "pending" in record,
        "candidate": shape,
    }
    try:
        reply = _native_provider_response({"kind": "docs_repair", "request": facts}, _REPLIES)
    except NotebookLMError:
        raise DocsReconciliationRequired("read_unavailable") from None
    if reply is None:
        # Same local proof obligations on source-only installations.
        route = (
            {"absent": "legacy", "null": "fresh", "hash_pair": "retained"}.get(shape, "hold")
            if facts["repair_present"] and not facts["pending_present"]
            else "hold"
        )
    else:
        route = reply.decode("ascii").strip()
    if route == "hold":
        raise DocsReconciliationRequired("read_unavailable")
    return route
