"""Use an installed Rust helper to recognize unmasked private-key blocks."""

import os
import re
import struct
import subprocess

from ._native_helpers import bundled_helper

# The in-process regex wins for ordinary short/simple keys. Prefer the
# indexed Rust parser when many openings overlap in a substantial snapshot.
_MIN_CHARS = 256 * 1024
_MIN_OPEN_MARKERS = 16
_MIN_MASK_CHARS = 512 * 1024
_MIN_MASK_MARKERS = 24
_BEGIN = "-----BEGIN "
_END = "-----END "
_MAX_BYTES = 2 * 1024 * 1024
_SENSITIVE = b"pem-guard-v1 sensitive\n"


def _pem_tail_start(
    text: str,
    first_marker: int | None = None,
    *,
    minimum: int | None = None,
    markers: int | None = None,
) -> int | None:
    minimum = _MIN_CHARS if minimum is None else minimum
    markers = _MIN_OPEN_MARKERS if markers is None else markers
    if not minimum <= len(text) <= _MAX_BYTES:
        return None
    first = text.find(_BEGIN) if first_marker is None else first_marker
    if first < 0 or "PRIVATE KEY" not in text:
        return None
    first_close = text.find(_END, first + len(_BEGIN))
    search_end = len(text) if first_close < 0 else first_close
    cursor = first + len(_BEGIN)
    for _ in range(markers - 1):
        at = text.find(_BEGIN, cursor, search_end)
        if at < 0:
            return None
        cursor = at + len(_BEGIN)
    return first


def has_unmasked_payload(text: str, first_marker: int | None = None) -> bool:
    """Return positive evidence only. Python independently handles no-hits."""
    first = _pem_tail_start(text, first_marker)
    if first is None:
        return False
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None:
            return False
        # Prefix text cannot supply an opening or a matching close to this
        # first marker. Keep it out of the child entirely.
        data = text[first:].encode("utf-8")
        if len(data) > _MAX_BYTES:
            return False
        # Anonymous stdin only. Never put content into argv, environment,
        # output exceptions, or diagnostic logging.
        result = subprocess.run(
            [binary, "--validate-pem-key"],
            input=data,
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        return (result.returncode, result.stdout, result.stderr) == (0, _SENSITIVE, b"")
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return False


_PATCH = struct.Struct("<III")
_MARKER = b"KPM1"
_LINE_END = re.compile(r"[\r\n]")
_MAX_RECORDS = 10_000


def _verified_pem_source(tail, source, cut, reply, expected_ranges) -> str | None:
    if not reply.startswith(_MARKER) or len(reply) > len(tail) + _PATCH.size * _MAX_RECORDS + 4:
        return None
    chunks = []
    offset = len(_MARKER)
    char_cursor = byte_cursor = 0
    for start, end in expected_ranges(tail):
        if len(reply) - offset < _PATCH.size:
            return None
        byte_start = byte_cursor + len(tail[char_cursor:start].encode("utf-8"))
        value = tail[start:end]
        byte_end = byte_start + len(value.encode("utf-8"))
        count = end - start
        if _PATCH.unpack_from(reply, offset) != (byte_start, byte_end, count):
            return None
        offset += _PATCH.size
        raw = reply[offset : offset + count]
        if len(raw) != count:
            return None
        breaks = 0
        for match in _LINE_END.finditer(value):
            if raw[match.start()] != ord(match[0]):
                return None
            breaks += 1
        if raw.count(b"*") != count - breaks:
            return None
        left = 0 if not chunks else cut + char_cursor
        chunks.extend((source[left : cut + start], raw.decode("ascii")))
        offset += count
        char_cursor, byte_cursor = end, byte_end
    if offset != len(reply):
        return None
    if not chunks:
        return source
    chunks.append(source[cut + char_cursor :])
    return "".join(chunks)


def mask_pem_tail(text: str, source: str, expected_ranges) -> str | None:
    """Apply native masks only after independently certifying complete coverage."""
    cut = _pem_tail_start(text, minimum=_MIN_MASK_CHARS, markers=_MIN_MASK_MARKERS)
    if cut is None or len(text) != len(source):
        return None
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None:
            return None
        tail = text[cut:]
        output = subprocess.run(
            [binary, "--mask-pem-tail"],
            input=tail.encode("utf-8"),
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        if output.returncode or output.stderr:
            return None
        return _verified_pem_source(tail, source, cut, output.stdout, expected_ranges)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None
