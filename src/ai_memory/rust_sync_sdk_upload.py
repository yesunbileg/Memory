"""Private one-shot pinned NotebookLM SDK transport; no archive or SQL owner."""

from __future__ import annotations

import asyncio
import fcntl
import hashlib
import json
import os
import re
import stat
import sys
from contextlib import suppress
from pathlib import Path

from ._sealed_memfd import create_sealable_memfd
from .notebook import NotebookLMAdapter

_MAX_LINE = 8192
_MAX_SNAPSHOT = 128 * 1024 * 1024
_SEALS = (
    getattr(fcntl, "F_SEAL_SEAL", 1)
    | getattr(fcntl, "F_SEAL_SHRINK", 2)
    | getattr(fcntl, "F_SEAL_GROW", 4)
    | getattr(fcntl, "F_SEAL_WRITE", 8)
)
_REQUEST_ID = re.compile(r"[a-f0-9]{32}\Z")
_SHA = re.compile(r"[a-f0-9]{64}\Z")
_NOTEBOOK_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,127}\Z")
_SOURCE_ID = _NOTEBOOK_ID
_TITLE = re.compile(r"SEG-[0-9]{1,18}-r[1-9][0-9]{0,17}-([a-f0-9]{16})\.md\Z")


def _unique(pairs):
    values = dict(pairs)
    if len(values) != len(pairs):
        raise ValueError("duplicate key")
    return values


def _read(stream):
    raw = stream.readline(_MAX_LINE + 1)
    if not raw.endswith(b"\n") or len(raw) > _MAX_LINE:
        raise ValueError("invalid frame")
    body = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique)
    if type(body) is not dict:
        raise ValueError("invalid frame")
    return body


def _emit(stream, kind, request_id, *, source_id=None):
    frame = {"kind": kind, "request_id": request_id}
    if source_id is not None:
        frame["source_id"] = source_id
    raw = (json.dumps(frame, separators=(",", ":")) + "\n").encode("ascii")
    if stream.write(raw) != len(raw):
        raise OSError("short frame")
    stream.flush()


def _matches(pattern, text):
    return type(text) is str and bool(pattern.fullmatch(text))


def _storage(value):
    return value is None or (
        type(value) is str and value.startswith("/") and "\0" not in value
        and len(value.encode("utf-8")) <= 4096
    )


def _request(stream, resident=None, initial=None):
    frame = _read(stream) if initial is None else initial
    keys = {"kind", "request_id", "notebook_id", "storage_path", "title", "sha256", "size"}
    if resident is not None:
        keys.update({"inventory_sha256"})
        if "retain_ready" in frame:
            keys.add("retain_ready")
            if frame["retain_ready"] is not True:
                raise ValueError("invalid readiness choice")
        if any(frame.get(key) != expected for key, expected in resident.items()):
            raise ValueError("upload was not approved for resident inventory")
    if (
        frame.keys() != keys
        or frame["kind"] != "upload"
        or not _matches(_REQUEST_ID, frame["request_id"])
        or not _matches(_NOTEBOOK_ID, frame["notebook_id"])
        or not _matches(_SHA, frame["sha256"])
        or type(frame["size"]) is not int
        or not 1 <= frame["size"] <= _MAX_SNAPSHOT
        or not _matches(_TITLE, frame["title"])
        or _TITLE.fullmatch(frame["title"]).group(1) != frame["sha256"][:16]
    ):
        raise ValueError("invalid request")
    if not _storage(frame["storage_path"]):
        raise ValueError("invalid storage path")
    return frame


def _create_sealable_memfd():
    return create_sealable_memfd("ai-memory-approved-upload")


def _snapshot(stream, fd, size, sha256):
    digest = hashlib.sha256()
    remaining = size
    with os.fdopen(os.dup(fd), "wb") as snapshot:
        while remaining:
            chunk = stream.read(min(remaining, 65536))
            if not chunk:
                raise ValueError("truncated snapshot")
            snapshot.write(chunk)
            digest.update(chunk)
            remaining -= len(chunk)
    if digest.hexdigest() != sha256:
        raise ValueError("snapshot digest mismatch")
    fcntl.fcntl(fd, getattr(fcntl, 'F_ADD_SEALS', 1033), _SEALS)
    if fcntl.fcntl(fd, getattr(fcntl, 'F_GET_SEALS', 1034)) & _SEALS != _SEALS:
        raise OSError("snapshot seals incomplete")
    os.lseek(fd, 0, os.SEEK_SET)


async def _exchange(stream, output, adapter_factory=NotebookLMAdapter, *, resident=None, initial=None):
    """Tests supply a real pinned SDK wired to its offline MockTransport here."""
    context, resident_adapter, pinned_sdk = (
        resident if resident is not None else (None, None, None)
    )
    request = _request(stream, context, initial)
    ident = request["request_id"]
    registered = None
    granted = False
    retain_ready = resident is not None and request.get("retain_ready") is True

    def record(source_id):
        nonlocal registered, granted
        if resident_adapter is not None and resident_adapter._client is not pinned_sdk:
            raise ValueError("resident SDK session changed")
        if registered is not None or not _matches(_SOURCE_ID, source_id):
            raise ValueError("invalid SDK registration")
        registered = source_id
        _emit(output, "registration", ident, source_id=source_id)
        want = {"kind": "registration_committed", "request_id": ident, "source_id": source_id}
        if _read(stream) != want or (not retain_ready and stream.read(1)):
            raise ValueError("missing exact durable grant")
        if resident_adapter is not None and resident_adapter._client is not pinned_sdk:
            raise ValueError("resident SDK session changed")
        # The parent closes its grant pipe immediately. Nothing in the SDK
        # registration callback returns to start the upload until then.
        granted = True

    fd = None
    adapter = None
    try:
        fd = _create_sealable_memfd()
        _snapshot(stream, fd, request["size"], request["sha256"])
        storage = request["storage_path"]
        adapter = resident_adapter
        if adapter is None:
            adapter = adapter_factory(request["notebook_id"], Path(storage) if storage else None)
        elif adapter._client is not pinned_sdk:
            raise ValueError("resident SDK session changed")
        returned = await adapter.upload_tracked(
            Path("/proc/self/fd") / str(fd), request["title"], record
        )
        if not granted or returned != registered:
            raise ValueError("unconfirmed source identity")
        _emit(output, "complete", ident, source_id=registered)
        if retain_ready:
            await _prove_and_close(stream, output, request, registered, fd, adapter, pinned_sdk)
    except Exception:
        # A failed registration RPC may itself have created a source. Even
        # when there is no observed source ID, never assert that replay is safe.
        _emit(output, "unconfirmed", ident, source_id=registered)
    finally:
        if adapter is not None and resident is None:
            with suppress(Exception):
                await adapter.close()
        if fd is not None:
            os.close(fd)


def _write_inventory(output, kind, request_id, sources, *, source_id=None):
    if type(sources) is not list:
        raise ValueError("invalid strict inventory")
    encoded = json.dumps(sources, separators=(",", ":"), sort_keys=True, ensure_ascii=True)
    digest = hashlib.sha256(encoded.encode("ascii")).hexdigest()
    header = {"kind": kind, "request_id": request_id, "inventory_sha256": digest}
    if source_id is not None:
        header["source_id"] = source_id
    prefix = json.dumps(header, separators=(",", ":"), ensure_ascii=True)
    frame = (prefix[:-1] + ',"sources":' + encoded + "}\n").encode("ascii")
    if len(frame) > 48 * 1024 or output.write(frame) != len(frame):
        raise ValueError("invalid inventory frame size")
    output.flush()
    return digest


def _compare_exact_text(text, request, fd):
    if type(text) is not str or len(text) > request["size"]:
        return False
    raw = text.encode("utf-8")
    if len(raw) != request["size"] or hashlib.sha256(raw).hexdigest() != request["sha256"]:
        return False
    for offset in range(0, len(raw), 65536):
        chunk = raw[offset:offset + 65536]
        if os.pread(fd, len(chunk), offset) != chunk:
            return False
    return True


async def _strict_indexed_text(adapter, sdk, source):
    """Keep the pinned SDK renderer; independently pin its raw reply identity."""
    from notebooklm import NotebookLMClient
    from notebooklm._web.rows.sources import SourceFulltextRow
    from notebooklm._web.sources import WebSourcesAPI
    from notebooklm._web.sources.content import SourceContentRenderer
    from notebooklm.rpc import RPCMethod

    sources = sdk.sources
    renderer = getattr(sources, "_content", None)
    if (
        type(sdk) is not NotebookLMClient
        or type(sources) is not WebSourcesAPI
        or getattr(sources.get_fulltext, "__func__", None) is not WebSourcesAPI.get_fulltext
        or type(renderer) is not SourceContentRenderer
        or getattr(renderer.get_fulltext, "__func__", None) is not SourceContentRenderer.get_fulltext
    ):
        raise ValueError("unsupported strict readback boundary")
    original = renderer._rpc
    seen = False

    class ExactSourceRead:
        async def rpc_call(self, method, params, **options):
            nonlocal seen
            if (
                seen or method != RPCMethod.GET_SOURCE or params != [[source], [2], [2]]
                or options != {"source_path": f"/notebook/{adapter.notebook_id}", "allow_null": True}
            ):
                raise ValueError("unexpected readback request")
            seen = True
            payload = await original.rpc_call(method, params, **options)
            descriptor = SourceFulltextRow(payload).descriptor
            # SourceFulltext.source_id is populated from the caller's argument
            # by the pinned SDK, not independently from the provider reply.
            if descriptor is None or descriptor[0] != [source]:
                raise ValueError("wrong readback source")
            return payload

    guard = ExactSourceRead()
    renderer._rpc = guard
    try:
        result = await adapter.get_source_text(source)
        if not seen or renderer._rpc is not guard:
            raise ValueError("missing strict readback witness")
        return result
    finally:
        renderer._rpc = original


async def _prove_and_close(stream, output, request, source, fd, adapter, pinned_sdk):
    """Read-only same-session continuation. Never send another upload body."""
    ident = request["request_id"]
    exact = {"request_id": ident, "source_id": source}

    def pinned():
        if adapter._client is not pinned_sdk:
            raise ValueError("resident SDK session changed")

    # The archive owner supplies this only after it journals the exact body
    # acknowledgement. No readiness polling is launched while that is pending.
    if _read(stream) != {"kind": "prove_indexed", "sha256": request["sha256"], **exact}:
        raise ValueError("missing exact readiness request")
    pinned()
    timer = asyncio.timeout(150)
    task = asyncio.current_task()
    initial_cancellations = task.cancelling() if task is not None else 0
    async with timer:
        await adapter.wait_ready(source)
        pinned()
        text = await _strict_indexed_text(adapter, pinned_sdk, source)
        pinned()
    if (
        timer.expired() or (task is not None and task.cancelling() > initial_cancellations)
        or not _compare_exact_text(text, request, fd)
    ):
        raise ValueError("unconfirmed indexed content")
    data = json.dumps(
        {"kind": "indexed", "indexed_sha256": request["sha256"], **exact},
        separators=(",", ":"),
    ).encode("ascii") + b"\n"
    if output.write(data) != len(data):
        raise OSError("short readiness frame")
    output.flush()
    # Post-link observation is a distinct explicit request. Keep the same
    # connected client; a reconnect, EOF or lost response cannot imply done.
    next_request = _read(stream)
    if next_request == {"kind": "cleanup_inventory", **exact}:
        pinned()
        timer = asyncio.timeout(30)
        async with timer:
            sources = await adapter.list_sources()
            pinned()
        if timer.expired():
            raise ValueError("unconfirmed cleanup observation")
        _write_inventory(output, "cleanup_inventory", ident, sources, source_id=source)
        next_request = _read(stream)
    if next_request != {"kind": "close", **exact} or stream.read(1):
        raise ValueError("invalid close")
    pinned()
    _emit(output, "closed", ident, source_id=source)


async def _resident_exchange(stream, output, adapter_factory=NotebookLMAdapter):
    """Unwired resident contract for one strict inventory + exact same SDK upload.

    No CLI routes here until the authoritative gateway consumes the strict
    inventory and returns its exact hash with the complete outbound approval.
    """
    request = _read(stream)
    if (
        request.keys() != {"kind", "request_id", "notebook_id", "storage_path"}
        or request["kind"] != "inventory"
        or not _matches(_REQUEST_ID, request["request_id"])
        or not _matches(_NOTEBOOK_ID, request["notebook_id"])
        or not _storage(request["storage_path"])
    ):
        raise ValueError("invalid inventory request")
    storage = request["storage_path"]
    adapter = adapter_factory(request["notebook_id"], Path(storage) if storage else None)
    closed = False
    try:
        sources = await adapter.list_sources()
        pinned_sdk = adapter._client
        if pinned_sdk is None:
            raise ValueError("strict inventory did not pin a connected SDK")
        # This route admits only a first publication: one spare replacement
        # slot is reserved. The gateway still applies its entire own policy.
        if type(sources) is not list or len(sources) > 100:
            raise ValueError("unqualified inventory")
        digest = _write_inventory(output, "inventory_complete", request["request_id"], sources)
        context = {key: request[key] for key in ("request_id", "notebook_id", "storage_path")}
        context["inventory_sha256"] = digest
        next_request = _read(stream)
        if next_request == {"kind": "relist", "request_id": request["request_id"],
                            "inventory_sha256": digest}:
            if adapter._client is not pinned_sdk:
                raise ValueError("resident SDK session changed")
            timer = asyncio.timeout(30)
            async with timer:
                sources = await adapter.list_sources()
            if timer.expired() or adapter._client is not pinned_sdk:
                raise ValueError("unconfirmed second inventory")
            if type(sources) is not list or len(sources) > 100:
                raise ValueError("unqualified second inventory")
            digest = _write_inventory(output, "inventory_relisted", request["request_id"], sources)
            context["inventory_sha256"] = digest
            next_request = _read(stream)
        if next_request == {"kind": "decline", "request_id": request["request_id"]}:
            if stream.read(1):
                raise ValueError("unexpected data after decline")
            await adapter.close()
            closed = True
            _emit(output, "declined", request["request_id"])
            return
        if len(sources) >= 49:
            raise ValueError("not eligible for first publication")
        await _exchange(stream, output, resident=(context, adapter, pinned_sdk), initial=next_request)
    finally:
        if not closed:
            with suppress(Exception):
                await adapter.close()


def main():
    try:
        if (
            sys.platform != "linux" or sys.argv[1:] != ["--resident"]
            or not stat.S_ISFIFO(os.fstat(0).st_mode)
            or not stat.S_ISFIFO(os.fstat(1).st_mode)
        ):
            return 2
        from .rust_worker_parent import bind

        if not bind(os.environ.get("AI_MEMORY_PRIVATE_WORKER_PARENT", "")):
            return 2
        asyncio.run(_resident_exchange(sys.stdin.buffer, sys.stdout.buffer))
        return 0
    except (OSError, ValueError, TypeError, RecursionError):
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
