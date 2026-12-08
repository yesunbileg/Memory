"""Private opt-in Rust message page for the existing show command."""

import json
import os
import re
from pathlib import Path

from .rust_catalog import (
    _ERRORS,
    _ID,
    _BridgeError,
    _check_snapshot,
    _invalid_constant,
    _run_local_rust,
    _unique_keys,
)

_MAX_PAGE_BYTES = 256 * 1024
_MAX_SEQUENCE = (1 << 63) - 1
_MESSAGE_ID = re.compile(r"[a-f0-9]{64}\Z")
_CHILD_ERRORS = {
    "archive_unavailable",
    "not_memory_archive",
    "snapshot_required",
    "unsupported_schema",
    "message_page_too_large",
    "chat_missing",
}
_SHOW_ERRORS = {
    "message_page_too_large": "The next message does not fit a page. Use metadata-only output.",
    "chat_missing": "The requested conversation is not in this backup.",
    "invalid_page_request": "Use an archive conversation ID and a valid page limit and cursor.",
}


def _page(raw, cid, limit, after, include_body):
    try:
        page = json.loads(
            raw.decode("utf-8"), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            type(page) is not dict
            or page.keys()
            != {
                "page_version",
                "schema_version",
                "conversation_id",
                "includes_body",
                "items",
                "next_after_sequence",
            }
            or type(page["page_version"]) is not int
            or page["page_version"] != 1
            or type(page["schema_version"]) is not int
            or page["schema_version"] != 3
            or page["conversation_id"] != cid
            or page["includes_body"] is not include_body
            or type(page["items"]) is not list
            or len(page["items"]) > limit
        ):
            raise ValueError
        columns = {"id", "sequence", "role", "kind"} | ({"text"} if include_body else set())
        ids = set()
        last = after
        for row in page["items"]:
            if (
                type(row) is not dict
                or row.keys() != columns
                or type(row["id"]) is not str
                or not _MESSAGE_ID.fullmatch(row["id"])
                or row["id"] in ids
                or type(row["sequence"]) is not int
                or not last < row["sequence"] <= _MAX_SEQUENCE
                or row["role"] not in ("user", "assistant")
                or row["kind"] not in ("text", "progress", "thinking_summary")
                or (include_body and type(row["text"]) is not str)
            ):
                raise ValueError
            if include_body:
                # Reject lone surrogates; stdout uses UTF-8.
                row["text"].encode("utf-8")
            ids.add(row["id"])
            last = row["sequence"]
        cursor = page["next_after_sequence"]
        if cursor is not None and (type(cursor) is not int or not page["items"] or cursor != last):
            raise ValueError
        return page
    except (ValueError, OverflowError, RecursionError):
        raise _BridgeError("rust_invalid_response") from None


def backup_message_page(
    snapshot: Path,
    binary: Path,
    conversation_id: str,
    *,
    limit: int = 50,
    after: int = 0,
    include_body: bool = False,
) -> dict:
    try:
        if (
            type(conversation_id) is not str
            or not _ID.fullmatch(conversation_id)
            or type(limit) is not int
            or not 1 <= limit <= 100
            or type(after) is not int
            or not 0 <= after <= _MAX_SEQUENCE
            or type(include_body) is not bool
        ):
            raise _BridgeError("invalid_page_request")
        if not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
            raise _BridgeError("rust_binary_unavailable")
        snapshot = snapshot.absolute()
        identity = _check_snapshot(snapshot)
        args = [
            str(binary),
            "--snapshot",
            str(snapshot),
            "--messages",
            conversation_id,
            "--limit",
            str(limit),
            "--after-sequence",
            str(after),
        ]
        if include_body:
            args.append("--include-body")
        raw = _run_local_rust(args, child_errors=_CHILD_ERRORS, response_limit=_MAX_PAGE_BYTES)
        if _check_snapshot(snapshot) != identity:
            raise _BridgeError("snapshot_required")
        return _page(raw, conversation_id, limit, after, include_body)
    except _BridgeError as error:
        code = error.args[0]
        return {
            "error": {
                "code": code,
                "message": (_SHOW_ERRORS | _ERRORS).get(
                    code, "The Rust reader could not return a page."
                ),
            }
        }
