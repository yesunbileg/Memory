"""Private, single-operation SDK transport; the Rust caller owns all authorization.

No archive access, prompt masking, source selection, or citation approval here.
The existing SDK adapter alone owns authentication and its ordinary client calls.
"""

import asyncio
import json
import os
import sys
from pathlib import Path

MAX_REQUEST = 2 * 1024 * 1024
MAX_RESPONSE = 16 * 1024 * 1024
ERRORS = frozenset({
    "auth_required", "rate_limited", "remote_missing", "processing_failed",
    "not_ready", "timeout", "network_error", "notebooklm_error",
})


def _unique(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate key")
        result[key] = value
    return result


def _bad_constant(_value):
    raise ValueError("invalid constant")


def _read(stream):
    raw = stream.readline(MAX_REQUEST + 1)
    if not raw:
        return None
    if len(raw) > MAX_REQUEST or not raw.endswith(b"\n"):
        raise ValueError("invalid frame")
    value = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique,
                       parse_constant=_bad_constant)
    if type(value) is not dict:
        raise ValueError("invalid frame")
    return value


def _write(stream, sequence, op, *, payload=None, error=None):
    reply = {"version": 1, "sequence": sequence, "op": op,
             "payload": payload, "error": error}
    raw = json.dumps(reply, ensure_ascii=True, allow_nan=False,
                     separators=(",", ":")).encode("ascii") + b"\n"
    if len(raw) > MAX_RESPONSE:
        raise ValueError("oversized reply")
    # BufferedWriter handles partial writes on the pipe.
    stream.write(raw)
    stream.flush()


def _frame(frame, sequence, op, keys):
    return (type(frame) is dict and frame.keys() == {"version", "sequence", "op", *keys}
            and type(frame["version"]) is int and frame["version"] == 1
            and type(frame["sequence"]) is int and frame["sequence"] == sequence
            and frame["op"] == op)


def _text(value):
    return type(value) is str and bool(value) and "\x00" not in value


async def _serve_cleanup(reader, writer, frame, *, factory, error_code):
    """Two strict inventory reads and at most one wait on a pinned source."""
    notebook, storage, source = frame["notebook_id"], frame["storage_path"], frame["source"]
    if (
        not _text(notebook) or not notebook.strip() or not _text(source)
        or not 1 <= len(source) <= 128 or not source.isascii()
        or any(not (ch.isalnum() or ch in "_-") for ch in source)
        or (storage is not None and not _text(storage))
    ):
        return
    remote = factory(notebook, Path(storage) if storage is not None else None)
    try:
        _write(writer, 1, "open_cleanup", payload=True)
        second = None
        for sequence in range(2, 6):
            frame = await asyncio.to_thread(_read, reader)
            if sequence > 2 and _frame(frame, sequence, "close", set()):
                closing, remote = remote, None
                await closing.close()
                _write(writer, sequence, "close", payload=True)
                return
            operation = "cleanup_inventory" if sequence in (2, 3) else "cleanup_wait"
            if not _frame(frame, sequence, operation, set()) or sequence == 5:
                return
            try:
                if operation == "cleanup_inventory":
                    payload = await remote.list_sources()
                    if sequence == 3:
                        second = payload
                else:
                    # A ready or missing observation cannot authorize a wait.
                    known = [row for row in second if row.get("id") == source]
                    if len(known) != 1 or known[0].get("ready") is not False:
                        return
                    await remote.wait_ready(source)
                    payload = True
            except Exception as exc:
                code = error_code(exc)
                closing, remote = remote, None
                await closing.close()
                _write(writer, sequence, operation, error=code if code in ERRORS else "notebooklm_error")
                return
            _write(writer, sequence, operation, payload=payload)
    finally:
        if remote is not None:
            await remote.close()


async def serve(reader, writer, *, factory, error_code):
    """One pinned adapter per status/retrieval, with at most one list and one ask."""
    remote = None
    try:
        frame = await asyncio.to_thread(_read, reader)
        if _frame(frame, 1, "open_cleanup", {"notebook_id", "storage_path", "source"}):
            await _serve_cleanup(reader, writer, frame, factory=factory, error_code=error_code)
            return
        if not _frame(frame, 1, "open", {"notebook_id", "storage_path"}):
            return
        notebook, storage = frame["notebook_id"], frame["storage_path"]
        if not _text(notebook) or not notebook.strip() or (
            storage is not None and not _text(storage)
        ):
            return
        remote = factory(notebook, Path(storage) if storage is not None else None)
        _write(writer, 1, "open", payload=True)
        frame = await asyncio.to_thread(_read, reader)
        if not _frame(frame, 2, "inventory", set()):
            return
        try:
            result = await remote.list_sources()
        except Exception as exc:
            code = error_code(exc)
            closing, remote = remote, None
            await closing.close()
            _write(writer, 2, "inventory", error=code if code in ERRORS else "notebooklm_error")
            return
        _write(writer, 2, "inventory", payload=result)
        frame = await asyncio.to_thread(_read, reader)
        if _frame(frame, 3, "close", set()):
            closing, remote = remote, None
            await closing.close()
            _write(writer, 3, "close", payload=True)
            return
        if not _frame(frame, 3, "ask", {"question", "source_ids", "configured_prompt"}):
            return
        question, ids = frame["question"], frame["source_ids"]
        if (type(question) is not str or not question.strip() or len(question) > 4000
                or type(ids) is not list or not ids or not all(_text(s) for s in ids)
                or len(set(ids)) != len(ids) or type(frame["configured_prompt"]) is not bool):
            return
        remote.use_configured_prompt = frame["configured_prompt"]
        try:
            result = await remote.ask(question, source_ids=ids)
        except Exception as exc:
            code = error_code(exc)
            closing, remote = remote, None
            await closing.close()
            _write(writer, 3, "ask", error=code if code in ERRORS else "notebooklm_error")
            return
        closing, remote = remote, None
        await closing.close()
        _write(writer, 3, "ask", payload=result)
    finally:
        if remote is not None:
            await remote.close()


def main():
    if len(sys.argv) != 1 or not sys.flags.isolated:
        return 2
    # Keep SDK output away from the private protocol even for direct fd writes.
    # The Rust parent also discards stderr. No diagnostics include payloads.
    with os.fdopen(os.dup(sys.stdout.fileno()), "wb") as writer:
        with open(os.devnull, "wb") as sink:
            os.dup2(sink.fileno(), sys.stdout.fileno())
            os.dup2(sink.fileno(), sys.stderr.fileno())
        try:
            from .diagnostics import failure_code
            from .notebook import NotebookLMAdapter

            asyncio.run(serve(sys.stdin.buffer, writer, factory=NotebookLMAdapter,
                              error_code=failure_code))
        except Exception:
            return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
