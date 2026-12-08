"""Frame an already selected raw outbound document with the installed Rust CLI."""

import json

from ._native_helpers import bundled_helper
from .diagnostics import PublicInputError
from .rust_catalog import _BridgeError, _run_local_rust

_MAX_BYTES = 16 * 1024 * 1024
_METADATA = ("platform", "title", "created_at", "updated_at")


class RawOutboundRenderError(PublicInputError):
    """A selected Rust renderer did not return an admissible raw snapshot."""

    def __init__(self):
        super().__init__("Rust could not prepare the outbound snapshot; nothing was sent for it.")


def native_render_raw(schema, segment_id, receipt, rows, metadata_for, heading_for):
    """None only before dispatch; a selected native failure stops publication."""
    if len(rows) > 500_000:
        return None
    try:
        binary = bundled_helper("memory-rust-cli")
        if binary is None:
            return None
        metadata = {}
        messages = []
        used = 0
        for row in rows:
            key = row["conversation_id"]
            if key not in metadata:
                stored = metadata_for(key)
                fields = {name: stored[name] for name in _METADATA}
                models = stored["models"]
                if (
                    stored["id"] != key
                    or any(v is not None and type(v) is not str for v in fields.values())
                    or type(models) is not list
                    or any(type(v) is not str for v in models)
                ):
                    return None
                used += sum(len((v or "").encode()) for v in fields.values())
                used += sum(len(v.encode()) for v in models)
                metadata[key] = {"id": key, **fields, "models": models}
            heading = heading_for(row, metadata[key]["platform"])
            body = row["text"]
            used += len(heading.encode()) + len(body.encode())
            if used > _MAX_BYTES:
                return None
            messages.append(
                {"conversation_id": key, "sequence": row["sequence"], "heading": heading, "body": body}
            )
        raw = json.dumps(
            {
                "version": 4, "schema": schema, "segment_id": segment_id, "receipt": receipt,
                "metadata": list(metadata.values()), "messages": messages,
            },
            ensure_ascii=False, separators=(",", ":"),
        ).encode()
        if len(raw) > _MAX_BYTES:
            return None
    except (KeyError, OSError, ValueError, RecursionError):
        return None
    try:
        result = _run_local_rust(
            [str(binary), "--render-raw-outbound"],
            request=raw,
            child_errors=set(),
            request_limit=_MAX_BYTES,
            response_limit=_MAX_BYTES,
            timeout=3.0,
        )
        prefix = (
            f"---\nschema: {schema}\nsegment_id: {segment_id}\nmasking_policy: 4\n"
            f"archive_receipt: {receipt}\ntimezone: Asia/Ulaanbaatar\n---\n\n# {segment_id}\n"
        ).encode()
        if not result.startswith(prefix):
            raise ValueError
        return result.decode("utf-8")
    except (OSError, ValueError, _BridgeError):
        raise RawOutboundRenderError() from None
