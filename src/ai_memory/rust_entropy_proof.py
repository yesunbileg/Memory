"""Admit native entropy negatives only with an independently verified proof."""

import os
import struct
import subprocess

from ._native_helpers import bundled_helper

_MIN_CHARS = 256 * 1024
_MAX_BYTES = 2 * 1024 * 1024
_MAX_RUNS = 10_000
_RUN = struct.Struct("<II")
_PREFIX = b"EPC1"
_MIN_TOKEN = 28
_EDGE_CHARS = 4096
PYTHON_TOKEN_PATTERN = r"(?<![A-Za-z0-9_-])[A-Za-z0-9_-]{28,}"
_LONG = b"\0" * _MIN_TOKEN
_SHAPE = bytes(
    ord("L")
    if 65 <= code <= 90 or 97 <= code <= 122
    else ord("D")
    if 48 <= code <= 57
    else ord("T")
    if code in b"_-"
    else ord("S")
    for code in range(256)
)
_TOKEN = bytes(0 if code in b"LDT" else 1 for code in range(256))


def _long_run(tokens: bytes, cursor: int) -> tuple[int, int] | None:
    start = tokens.find(_LONG, cursor)
    if start < 0:
        return None
    end = tokens.find(b"\1", start + _MIN_TOKEN)
    return start, len(tokens) if end < 0 else end


def _mixed(shape: bytes, bounds: tuple[int, int]) -> bool:
    start, end = bounds
    return shape.find(b"D", start, end) >= 0 and shape.find(b"L", start, end) >= 0


def _verify(shape: bytes, tokens: bytes, reply: bytes) -> bool:
    limit = len(_PREFIX) + _MAX_RUNS * _RUN.size
    if not reply.startswith(_PREFIX) or len(reply) > limit:
        return False
    records = reply[len(_PREFIX) :]
    if len(records) % _RUN.size:
        return False
    cursor = 0
    # C-level searches independently prove every maximal token run. Missing,
    # reordered, partial, or mixed runs never suppress Python's detector.
    for bounds in _RUN.iter_unpack(records):
        if _long_run(tokens, cursor) != bounds or _mixed(shape, bounds):
            return False
        cursor = bounds[1]
    return _long_run(tokens, cursor) is None


def _has_mixed_edge(text: str) -> bool:
    size = len(text)
    for edge in (text[:_EDGE_CHARS], text[size - _EDGE_CHARS :]):
        shape = edge.encode("utf-8").translate(_SHAPE)
        tokens = shape.translate(_TOKEN)
        cursor = 0
        while (bounds := _long_run(tokens, cursor)) is not None:
            if _mixed(shape, bounds):
                return True
            cursor = bounds[1]
    return False


def no_possible_candidates(text: str) -> bool:
    """No mixed entropy token exists in this complete bounded text."""
    if not _MIN_CHARS <= len(text) <= _MAX_BYTES:
        return False
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None or _has_mixed_edge(text):
            return False
        data = text.encode("utf-8")
        if len(data) > _MAX_BYTES:
            return False
        # The entropy regex is explicitly ASCII. All non-ASCII bytes
        # become separators, exactly as their original decoded characters.
        shape = data.translate(_SHAPE)
        tokens = shape.translate(_TOKEN)
        first = _long_run(tokens, 0)
        if first is not None and _mixed(shape, first):
            return False
        output = subprocess.run(
            [binary, "--prove-no-entropy-runs"],
            input=b"EPR1" + shape,
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        if output.returncode or output.stderr:
            return False
        return _verify(shape, tokens, output.stdout)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return False
