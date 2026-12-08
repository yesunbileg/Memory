"""Text changes accepted by the Google Docs web editor's save operation."""

from .web_text_delta import TextEdit


def editor_commands(edits: list[TextEdit]) -> list[dict]:
    """Encode UTF-16 edits against the original document, from end to start."""
    commands = []
    next_start = None
    for edit in edits:
        if not 0 <= edit.start <= edit.end or next_start is not None and edit.end > next_start:
            raise ValueError("Document edits overlap or are out of order")
        next_start = edit.start
        if edit.start < edit.end:
            # The editor's delete indices are one-based and inclusive.
            commands.append({"ty": "ds", "si": edit.start + 1, "ei": edit.end})
        if edit.text:
            commands.append({"ty": "is", "ibi": edit.start + 1, "s": edit.text})
    return [{"ty": "mlti", "mts": commands}] if commands else []


def confirmed_revision(acknowledgement: dict, previous: int) -> int | None:
    """Accept only the next revision without a concurrent-edit transformation."""
    if type(previous) is not int or previous < 0:
        return None
    expected = previous + 1
    metadata = acknowledgement.get("metadata")
    if not isinstance(metadata, dict):
        return None
    ranges = acknowledgement.get("revisionRanges")
    if (
        metadata.get("needsTransformOnClient") is False
        and type(metadata.get("serverRevision")) is int
        and metadata.get("serverRevision") == previous
        and ranges == [[expected, expected]]
        and all(type(number) is int for number in ranges[0])
    ):
        return expected
    return None


_MAX_SAFE_INTEGER = (1 << 53) - 1
_RECEIPT_REPLIES = {b"confirmed\n", b"conflict\n", b"uncertain\n"}


def _bridge_integer(value):
    # Only bounded, exact JS integers can be evidence from the ordinary worker.
    return value if type(value) is int and 0 <= value <= _MAX_SAFE_INTEGER else None


def submitted_receipt(result):
    """Classify the already received save receipt, never submit or retry a save."""
    from .notebook import NotebookLMError, _native_provider_response

    ack = result.get("ack")
    ack = ack if isinstance(ack, dict) else {}
    metadata = ack.get("metadata")
    metadata = metadata if isinstance(metadata, dict) else {}
    ranges = ack.get("revisionRanges")
    pair = None
    if (
        isinstance(ranges, list) and len(ranges) == 1
        and isinstance(ranges[0], list) and len(ranges[0]) == 2
    ):
        start, end = map(_bridge_integer, ranges[0])
        if start is not None and end is not None:
            pair = [start, end]
    transformed = metadata.get("needsTransformOnClient")
    facts = {
        "previous": _bridge_integer(result.get("previous")),
        "bytes": _bridge_integer(result.get("bytes")),
        "http": _bridge_integer(ack.get("http")),
        "transformed": transformed if type(transformed) is bool else None,
        "server_revision": _bridge_integer(metadata.get("serverRevision")),
        "range": pair,
    }
    try:
        reply = _native_provider_response(
            {"kind": "docs_receipt", "request": facts}, _RECEIPT_REPLIES
        )
    except NotebookLMError:
        # Dispatch already occurred. A failed helper cannot turn a lost receipt
        # into a no-send result or authorize a second provider call.
        return "uncertain"
    if reply is not None:
        return reply.decode("ascii").strip()
    # Same bounded proof on source-only or unsupported-platform installs.
    previous, count, http = facts["previous"], facts["bytes"], facts["http"]
    if previous is None or not count or http is None or not 200 <= http < 300:
        return "uncertain"
    if facts["transformed"] is True:
        return "conflict"
    if (
        previous < _MAX_SAFE_INTEGER
        and facts["transformed"] is False
        and facts["server_revision"] == previous
        and pair == [previous + 1, previous + 1]
    ):
        return "confirmed"
    return "uncertain"
