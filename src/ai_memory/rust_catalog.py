"""Explicit, private subprocess bridge for the experimental backup catalog."""

from __future__ import annotations

import json
import math
import os
import re
import select
import selectors
import signal
import stat
import subprocess
import time
from contextlib import suppress
from pathlib import Path

_TIMEOUT = 15.0
_MAX_STDOUT = 64 * 1024
_MAX_STDERR = 256
_ID = re.compile(r"(?:CG|CL|CX|CV|GM|OC)-[A-F0-9]{16}\Z")
_ERRORS = {
    "archive_unavailable": "The selected snapshot is unavailable.",
    "not_memory_archive": "The selected file is not a supported Memory backup.",
    "snapshot_required": "Provide a closed portable backup, not a live archive.",
    "unsupported_schema": "The Rust catalog requires a version 3 Memory backup.",
    "unsupported_timestamp": "The snapshot includes timestamps unsupported by the Rust catalog.",
    "rust_binary_unavailable": "Provide an absolute path to a trusted, executable Rust catalog.",
    "rust_invalid_limit": "Choose a result limit between 1 and 100.",
    "rust_process_failed": "The Rust catalog exited unsuccessfully.",
    "rust_invalid_response": "The Rust catalog returned an invalid response.",
    "rust_output_too_large": "The Rust catalog response exceeded the size limit.",
    "rust_timeout": "The Rust catalog did not finish in time.",
}
_CHILD_ERRORS = {
    "archive_unavailable",
    "not_memory_archive",
    "snapshot_required",
    "unsupported_schema",
    "unsupported_timestamp",
}


class _BridgeError(Exception):
    pass


def _check_snapshot(path: Path) -> tuple[int, int, int, int, int]:
    if any(_has_path(Path(f"{path}{suffix}")) for suffix in ("-wal", "-shm", "-journal")):
        raise _BridgeError("snapshot_required")
    try:
        if not stat.S_ISREG(path.lstat().st_mode):
            raise _BridgeError("archive_unavailable")
        flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
        with os.fdopen(os.open(path, flags), "rb", buffering=0) as source:
            st = os.fstat(source.fileno())
            if not stat.S_ISREG(st.st_mode):
                raise _BridgeError("archive_unavailable")
            header = source.read(100)
    except (OSError, ValueError):
        raise _BridgeError("archive_unavailable") from None
    if len(header) != 100 or header[:16] != b"SQLite format 3\0":
        raise _BridgeError("not_memory_archive")
    if header[18:20] != b"\x01\x01":
        raise _BridgeError("snapshot_required")
    return st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns


def _has_path(path: Path) -> bool:
    try:
        path.lstat()
    except FileNotFoundError:
        return False
    except (OSError, ValueError):
        raise _BridgeError("archive_unavailable") from None
    return True


def _run(binary: Path, snapshot: Path, limit: int) -> bytes:
    return _run_local_rust(
        [str(binary), "--snapshot", str(snapshot), "--chronological", "--limit", str(limit)],
        child_errors=_CHILD_ERRORS,
    )


def _run_local_rust(
    argv: list[str],
    *,
    child_errors: set[str],
    request: bytes | None = None,
    error_json: bool = False,
    request_limit: int = select.PIPE_BUF,
    response_limit: int = _MAX_STDOUT,
    timeout: float = _TIMEOUT,
    inherited_stdin: int | None = None,
    pass_fds: tuple[int, ...] = (),
) -> bytes:
    if request is not None and (inherited_stdin is not None or len(request) > request_limit):
        raise _BridgeError("rust_invalid_request")
    try:
        process = subprocess.Popen(
            argv,
            stdin=(
                inherited_stdin
                if inherited_stdin is not None
                else subprocess.DEVNULL
                if request is None
                else subprocess.PIPE
            ),
            pass_fds=pass_fds,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env={"PATH": os.defpath, "LC_ALL": "C"},
            start_new_session=True,
        )
    except (OSError, ValueError):
        raise _BridgeError("rust_binary_unavailable") from None
    complete = False
    try:
        with process.stdout as stdout, process.stderr as stderr, selectors.DefaultSelector() as sel:
            stdin = process.stdin
            offset = 0
            if stdin is not None:
                if not request:
                    stdin.close()
                else:
                    os.set_blocking(stdin.fileno(), False)
                    sel.register(stdin, selectors.EVENT_WRITE)
            sel.register(stdout, selectors.EVENT_READ, (response_limit, bytearray()))
            sel.register(stderr, selectors.EVENT_READ, (_MAX_STDERR, bytearray()))
            out, err = (sel.get_key(stream).data[1] for stream in (stdout, stderr))
            deadline = time.monotonic() + timeout
            while sel.get_map():
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise _BridgeError("rust_timeout")
                for key, _ in sel.select(remaining):
                    if key.fileobj is stdin:
                        try:
                            offset += os.write(key.fd, request[offset : offset + 8192])
                        except BlockingIOError:
                            continue
                        except BrokenPipeError:
                            sel.unregister(stdin)
                            stdin.close()
                            continue
                        if offset == len(request):
                            sel.unregister(stdin)
                            stdin.close()
                        continue
                    cap, data = key.data
                    chunk = os.read(key.fd, min(8192, cap + 1 - len(data)))
                    if not chunk:
                        sel.unregister(key.fileobj)
                        continue
                    data.extend(chunk)
                    if len(data) > cap:
                        raise _BridgeError("rust_output_too_large")
            status = process.wait(timeout=max(0.0, deadline - time.monotonic()))
            complete = True
    except TimeoutError:
        raise _BridgeError("rust_timeout") from None
    except subprocess.TimeoutExpired:
        raise _BridgeError("rust_timeout") from None
    except OSError:
        raise _BridgeError("rust_process_failed") from None
    finally:
        if process.stdin is not None:
            process.stdin.close()
        if not complete:
            with suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGKILL)
            process.wait()
    if status:
        code = bytes(err).strip().decode("ascii", errors="replace")
        if error_json and not out and status in {1, 2}:
            try:
                record = json.loads(code, object_pairs_hook=_unique_keys)
                code = (
                    record["error"]
                    if type(record) is dict
                    and record.keys() == {"version", "error"}
                    and type(record["version"]) is int
                    and record["version"] == 1
                    and type(record["error"]) is str
                    else ""
                )
            except (ValueError, RecursionError):
                code = ""
        allowed = {1, 2} if error_json else {1}
        raise _BridgeError(
            code
            if status in allowed and not out and code in child_errors
            else "rust_process_failed"
        )
    if err:
        raise _BridgeError("rust_invalid_response")
    return bytes(out)


def _unique_keys(pairs):
    data = dict(pairs)
    if len(pairs) != len(data):
        raise ValueError
    return data


def _invalid_constant(_value):
    raise ValueError


def _decode(raw: bytes, limit: int) -> dict:
    try:
        data = json.loads(
            raw.decode("utf-8"), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            type(data) is not dict
            or data.keys() != {"schema_version", "page_version", "items", "has_more"}
            or type(data["schema_version"]) is not int
            or data["schema_version"] != 3
            or type(data["page_version"]) is not int
            or data["page_version"] != 1
            or type(data["items"]) is not list
            or type(data["has_more"]) is not bool
        ):
            raise ValueError
        items = data["items"]
        if len(items) > limit or (data["has_more"] and len(items) != limit):
            raise ValueError
        previous = None
        ids = set()
        for item in items:
            if type(item) is not dict or item.keys() != {
                "id",
                "epoch_seconds",
                "message_count",
                "revision",
            }:
                raise ValueError
            cid, timestamp = item["id"], item["epoch_seconds"]
            if (
                type(cid) is not str
                or not _ID.fullmatch(cid)
                or cid in ids
                or type(timestamp) not in (float, int)
                or not math.isfinite(timestamp)
                or type(item["message_count"]) is not int
                or not 0 <= item["message_count"] <= 2**63 - 1
                or type(item["revision"]) is not int
                or not 1 <= item["revision"] <= 2**63 - 1
            ):
                raise ValueError
            sort_key = (-timestamp, cid)
            if previous is not None and sort_key <= previous:
                raise ValueError
            previous = sort_key
            ids.add(cid)
    except (ValueError, OverflowError, RecursionError):
        raise _BridgeError("rust_invalid_response") from None
    return data


def chronological_backup(snapshot: Path, binary: Path, limit: int = 50) -> dict:
    """Read one page from an explicitly selected closed backup; no fallback."""
    try:
        if type(limit) is not int or not 1 <= limit <= 100:
            raise _BridgeError("rust_invalid_limit")
        if not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
            raise _BridgeError("rust_binary_unavailable")
        snapshot = snapshot.absolute()
        before = _check_snapshot(snapshot)
        raw = _run(binary, snapshot, limit)
        if before != _check_snapshot(snapshot):
            raise _BridgeError("snapshot_required")
        return _decode(raw, limit)
    except _BridgeError as error:
        code = error.args[0]
        return {"error": {"code": code, "message": _ERRORS[code]}}
