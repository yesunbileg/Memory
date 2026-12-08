"""Calculate plain-text edits without placing unchanged text in an upload."""

import json
import os
import stat
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from itertools import accumulate
from pathlib import Path
from unicodedata import category, unidata_version

from ._native_helpers import bundled_helper
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys

_MAX_DIFF_WORK = 1_000_000
_NATIVE_REQUEST_LIMIT = 8 * 1024 * 1024
_NATIVE_RESPONSE_LIMIT = 16 * 1024 * 1024
_NATIVE_BINARY: ContextVar[Path | None] = ContextVar("local_docs_delta_binary", default=None)


@contextmanager
def local_native_text_edits(binary: Path):
    """Explicit trusted caller qualification only; never read environment or PATH."""
    binary = Path(binary)
    if not binary.is_absolute():
        raise ValueError("Native Docs planner requires an absolute path")
    token = _NATIVE_BINARY.set(binary)
    try:
        yield
    finally:
        _NATIVE_BINARY.reset(token)


@dataclass(frozen=True)
class TextEdit:
    start: int
    end: int
    text: str


def utf16_length(text: str) -> int:
    return len(text.encode("utf-16-le")) // 2


def _common_prefix(before: str, after: str) -> int:
    for index, (old, new) in enumerate(zip(before, after, strict=False)):
        if old != new:
            return index
    return min(len(before), len(after))


def _unsafe_boundary(text: str, index: int) -> bool:
    return 0 < index < len(text) and (
        category(text[index]).startswith("M") or "\u200d" in text[index - 1 : index + 1]
    )


def _trim_edit(before: str, after: str, offset: int) -> TextEdit:
    prefix = _common_prefix(before, after)
    end = _common_prefix(before[prefix:][::-1], after[prefix:][::-1])
    while _unsafe_boundary(before, prefix) or _unsafe_boundary(after, prefix):
        prefix -= 1
    while _unsafe_boundary(before, len(before) - end) or _unsafe_boundary(after, len(after) - end):
        end -= 1
    old_end, new_end = len(before) - end, len(after) - end
    return TextEdit(
        offset + utf16_length(before[:prefix]),
        offset + utf16_length(before[:old_end]),
        after[prefix:new_end],
    )


def _myers_opcodes(old_lines: list[str], new_lines: list[str], max_distance: int):
    """Find line edits in O((N + M)D), stopping at the caller's work budget."""
    n, m = len(old_lines), len(new_lines)
    frontier, trace = {1: 0}, []
    for distance in range(max_distance + 1):
        trace.append(frontier.copy())
        for diagonal in range(-distance, distance + 1, 2):
            if diagonal == -distance or (
                diagonal != distance
                and frontier.get(diagonal - 1, -1) < frontier.get(diagonal + 1, -1)
            ):
                x = frontier.get(diagonal + 1, 0)
            else:
                x = frontier.get(diagonal - 1, 0) + 1
            y = x - diagonal
            while x < n and y < m and old_lines[x] == new_lines[y]:
                x += 1
                y += 1
            frontier[diagonal] = x
            if x < n or y < m:
                continue
            operations = []
            x, y = n, m
            for step in range(distance, -1, -1):
                previous = trace[step]
                diagonal = x - y
                if diagonal == -step or (
                    diagonal != step
                    and previous.get(diagonal - 1, -1) < previous.get(diagonal + 1, -1)
                ):
                    previous_diagonal = diagonal + 1
                else:
                    previous_diagonal = diagonal - 1
                px = previous.get(previous_diagonal, 0)
                py = px - previous_diagonal
                while x > px and y > py:
                    operations.append("equal")
                    x -= 1
                    y -= 1
                if step:
                    if x == px:
                        operations.append("insert")
                        y -= 1
                    else:
                        operations.append("delete")
                        x -= 1
            while x and y:
                operations.append("equal")
                x -= 1
                y -= 1
            operations.extend(["delete"] * x)
            operations.extend(["insert"] * y)
            operations.reverse()
            return _opcodes_from_operations(operations)
    return None


def _opcodes_from_operations(operations: list[str]):
    opcodes, old_index, new_index, change_start = [], 0, 0, None

    def flush_change():
        nonlocal change_start
        if change_start is None:
            return
        old_start, new_start = change_start
        tag = (
            "replace"
            if old_start < old_index and new_start < new_index
            else "delete"
            if old_start < old_index
            else "insert"
        )
        opcodes.append((tag, old_start, old_index, new_start, new_index))
        change_start = None

    for operation in operations:
        if operation == "equal":
            flush_change()
            if opcodes and opcodes[-1][0] == "equal":
                tag, a, _, c, _ = opcodes[-1]
                opcodes[-1] = (tag, a, old_index + 1, c, new_index + 1)
            else:
                opcodes.append(("equal", old_index, old_index + 1, new_index, new_index + 1))
            old_index += 1
            new_index += 1
        else:
            if change_start is None:
                change_start = (old_index, new_index)
            if operation == "delete":
                old_index += 1
            else:
                new_index += 1
    flush_change()
    return opcodes


def text_edits(before: str, after: str) -> list[TextEdit]:
    """Return non-overlapping edits in descending order, at zero-based UTF-16 offsets."""
    binary = _NATIVE_BINARY.get()
    if binary is not None:
        return _native_text_edits(binary, before, after)
    # Qualify before dispatch. Unsupported Unicode or a deliberately changed
    # work budget stays with the incumbent planner. A dispatched failure never
    # selects a different edit plan while a journal packet may be retained.
    if (
        _MAX_DIFF_WORK == 1_000_000 and unidata_version == "15.0.0"
        and type(before) is str and type(after) is str
        and len(before) + len(after) < _NATIVE_REQUEST_LIMIT
    ):
        try:
            bundled = bundled_helper("memory-rust-docs")
        except ValueError:
            from .web_docs_transport import DocsWebError

            raise DocsWebError("docs_web_text_edits_failed") from None
        if bundled is not None:
            try:
                packet = _docs_planning_packet(before, after)
            except UnicodeError:
                packet = None
            if packet is not None and len(packet) <= _NATIVE_REQUEST_LIMIT:
                return _native_text_edits(bundled, before, after, packet=packet)
    return _python_text_edits(before, after)


def _docs_planning_packet(before: str, after: str) -> bytes:
    return json.dumps(
        dict(version=1, unicode_version=unidata_version, before=before, after=after),
        ensure_ascii=False,
        separators=(",", ":"),
    ).encode("utf-8")


def _native_text_edits(
    binary: Path, before: str, after: str, *, packet: bytes | None = None,
) -> list[TextEdit]:
    try:
        st = binary.lstat()
        if (
            not stat.S_ISREG(st.st_mode)
            or st.st_uid not in {0, os.geteuid()}
            or st.st_mode & 0o6022
            or not os.access(binary, os.X_OK)
            or unidata_version != "15.0.0"
        ):
            raise ValueError
        if packet is None:
            packet = _docs_planning_packet(before, after)
        raw = _run_local_rust(
            [str(binary), "--text-edits-v1"],
            request=packet,
            request_limit=_NATIVE_REQUEST_LIMIT,
            response_limit=_NATIVE_RESPONSE_LIMIT,
            child_errors=set(),
        )
        rows = json.loads(raw, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant)
        if type(rows) is not list or len(rows) > 256:
            raise ValueError
        old = before.encode("utf-16-le")
        cursor = len(old) // 2
        pieces = []
        edits = []
        for row in rows:
            if type(row) is not dict or row.keys() != {"start", "end", "text"}:
                raise ValueError
            start, end, text = row["start"], row["end"], row["text"]
            if (
                type(start) is not int
                or type(end) is not int
                or type(text) is not str
                or not 0 <= start <= end <= cursor
            ):
                raise ValueError
            # A UTF-16 position cannot point into the second half of a surrogate pair.
            if any(pos * 2 < len(old) and 0xDC <= old[pos * 2 + 1] <= 0xDF for pos in (start, end)):
                raise ValueError
            pieces.extend((old[end * 2 : cursor * 2], text.encode("utf-16-le")))
            cursor = start
            edits.append(TextEdit(start, end, text))
        pieces.append(old[: cursor * 2])
        if b"".join(reversed(pieces)) != after.encode("utf-16-le"):
            raise ValueError
        return edits
    except (OSError, ValueError, RecursionError, _BridgeError):
        # Keep a retained pending record conservative; do not retry a different planner.
        from .web_docs_transport import DocsWebError

        raise DocsWebError("docs_web_text_edits_failed") from None


def _python_text_edits(before: str, after: str) -> list[TextEdit]:
    if before == after:
        return []
    if after.startswith(before) or before.startswith(after):
        return [_trim_edit(before, after, 0)]
    old_lines = before.splitlines(keepends=True)
    new_lines = after.splitlines(keepends=True)
    max_distance = min(256, _MAX_DIFF_WORK // max(1, len(old_lines) + len(new_lines)))
    opcodes = _myers_opcodes(old_lines, new_lines, max_distance)
    if opcodes is None:
        # Large unrelated rewrites exceed the edit budget; use one exact bounded patch.
        return [_trim_edit(before, after, 0)]
    offsets = list(accumulate(map(utf16_length, old_lines), initial=0))
    return [
        _trim_edit("".join(old_lines[a:b]), "".join(new_lines[c:d]), offsets[a])
        for tag, a, b, c, d in reversed(opcodes)
        if tag != "equal"
    ]
