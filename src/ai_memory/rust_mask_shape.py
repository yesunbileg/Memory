"""Apply large multiline masks without giving the local helper source text."""

import os
import re
import stat
import struct
import subprocess
from collections.abc import Iterable
from pathlib import Path

# Small spans use the in-process path; do not launch a process for ordinary
# single-line passwords. These bounds are mirrored by the Rust reader.
MIN_CHARS = 64 * 1024
MAX_CHARS = 2 * 1024 * 1024
_MAX_BREAKS = 16_384
_RECORD = struct.Struct("<Ic")
_COUNT = struct.Struct("<I")


def _binary() -> Path:
    return Path(__file__).with_name("memory-rust-sync-clock")


def render_mask(count: int, breaks) -> str | None:
    """Request stars plus the given CR/LF shape, or let Python apply the mask."""
    if not MIN_CHARS <= count <= MAX_CHARS:
        return None
    binary = _binary()
    try:
        mode = binary.lstat().st_mode
        if not stat.S_ISREG(mode) or mode & 0o022:
            return None
        packet = bytearray(b"MSK1" + _COUNT.pack(count))
        positions = []
        for match in breaks:
            if len(positions) >= _MAX_BREAKS:
                return None
            offset, line_break = match.start(), match.group().encode("ascii")
            if line_break not in (b"\r", b"\n") or not 0 <= offset < count:
                return None
            packet.extend(_RECORD.pack(offset, line_break))
            positions.append((offset, line_break[0]))
        if not positions:
            return None
        result = subprocess.run(
            [binary, "--render-mask-shape"],
            input=packet,
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None
    output = result.stdout
    # Neither a child failure nor arbitrary stdout can remove redaction,
    # change a newline, or alter an unrelated character.
    if (
        result.returncode
        or result.stderr
        or len(output) != count
        or output.count(b"*") != count - len(positions)
        or any(output[offset] != line_break for offset, line_break in positions)
    ):
        return None
    return output.decode("ascii")


MIN_BATCH_SPAN_CHARS = 1024
_MAX_BATCH_SHAPES = 2048
_SHAPE = struct.Struct("<II")


def render_masks(shapes: list[tuple[int, Iterable[re.Match[str]]]]) -> list[str] | None:
    """One batch of non-secret replacement shapes; verify full output."""
    total = sum(count for count, _ in shapes)
    if not 2 <= len(shapes) <= _MAX_BATCH_SHAPES or not MIN_CHARS <= total <= MAX_CHARS:
        return None
    binary = _binary()
    try:
        mode = binary.lstat().st_mode
        if not stat.S_ISREG(mode) or mode & 0o022:
            return None
        packet = bytearray(b"BMS1" + _COUNT.pack(len(shapes)))
        positions = []
        passed_chars = 0
        for count, breaks in shapes:
            # Single large spans already have their own measured fast path.
            if not MIN_BATCH_SPAN_CHARS <= count < MIN_CHARS:
                return None
            shape = bytearray()
            shape_breaks = 0
            for match in breaks:
                if len(positions) >= _MAX_BREAKS:
                    return None
                offset, line_break = match.start(), match.group().encode("ascii")
                if line_break not in (b"\r", b"\n") or not 0 <= offset < count:
                    return None
                shape.extend(_RECORD.pack(offset, line_break))
                positions.append((passed_chars + offset, line_break[0]))
                shape_breaks += 1
            if not shape_breaks:
                return None
            packet.extend(_SHAPE.pack(count, shape_breaks))
            packet.extend(shape)
            passed_chars += count
        result = subprocess.run(
            [binary, "--render-mask-shapes"],
            input=packet,
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None
    output = result.stdout
    if (
        result.returncode
        or result.stderr
        or len(output) != total
        or output.count(b"*") != total - len(positions)
        or any(output[offset] != line_break for offset, line_break in positions)
    ):
        return None
    decoded = output.decode("ascii")
    cursor = 0
    result_masks = []
    for count, _ in shapes:
        result_masks.append(decoded[cursor : cursor + count])
        cursor += count
    return result_masks
