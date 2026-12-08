"""Use Rust for definite Google-cookie residuals in large Markdown snapshots."""

import os
import re
import struct
import subprocess
import sys

from ._native_helpers import bundled_helper

_MIN_CHARS = 256 * 1024
_MIN_MASK_CHARS = 1024 * 1024
_MAX_RECORDS = 10_000
_PACKET = b"CRM1"
_RECORD = struct.Struct("<III")
_MAX_TAIL_CHARS = 64 * 1024
_SENSITIVE = b"cookie-guard-v1 sensitive\n"
# Preserve the longest supported name and its actual left Unicode boundary.
_MARKER_CONTEXT = len("__Secure-1PSID=") - len("SID=") + 1


def _cookie_tail_start(text: str, minimum: int) -> int | None:
    if not (
        len(text) >= minimum
        and sys.implementation.name == "cpython"
        and sys.version_info[:2] == (3, 12)
    ):
        return None
    first = text.find("SID=")
    if first < 0:
        return None
    start = max(0, first - _MARKER_CONTEXT)
    if len(text) - start > _MAX_TAIL_CHARS:
        return None
    # Fast routing only. Leave short, masked, or obvious placeholder-shaped
    # values on the Python path, including any later cookie in that input.
    value_hint = text[first + 4 : first + 13]
    if (
        len(value_hint) < 9
        or value_hint.startswith(("<", "*"))
        or any(char.isspace() or char in ";,\"'" for char in value_hint)
    ):
        return None
    return start


def has_unmasked_cookie(text: str) -> bool:
    """Only a definite hit; no-hit/unsupported inputs still use Python."""
    start = _cookie_tail_start(text, _MIN_CHARS)
    if start is None:
        return False
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None:
            return False
        # Every supported name contains SID=. Cropping before the first such
        # name removes no previous cookie match or eligible nested match.
        data = text[start:].encode("utf-8")
        result = subprocess.run(
            [binary, "--validate-google-cookie"],
            input=data,
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        return (result.returncode, result.stdout, result.stderr) == (0, _SENSITIVE, b"")
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return False


def _required_spans(text: str, cut: int, pattern: re.Pattern[str], requires_mask):
    for match in pattern.finditer(text, cut):
        span = match.span("value")
        if requires_mask(text, span):
            yield span


def _verified_cookie_patches(
    text: str,
    tail: str,
    cut: int,
    reply: bytes,
    pattern: re.Pattern[str],
    requires_mask,
    *,
    expected: list[tuple[int, int]] | None = None,
    magic: bytes = _PACKET,
) -> list[tuple[int, int, str]] | None:
    if not reply.startswith(magic) or len(reply) > len(tail) + _RECORD.size * _MAX_RECORDS + len(
        magic
    ):
        return None
    patches = []
    offset = len(magic)
    chars_seen = bytes_seen = 0
    spans = expected if expected is not None else _required_spans(text, cut, pattern, requires_mask)
    for start, end in spans:
        relative_start, relative_end = start - cut, end - cut
        if len(patches) >= _MAX_RECORDS or len(reply) - offset < _RECORD.size:
            return None
        native_start, native_end, count = _RECORD.unpack_from(reply, offset)
        expected_start = bytes_seen + len(tail[chars_seen:relative_start].encode("utf-8"))
        expected_end = expected_start + len(tail[relative_start:relative_end].encode("utf-8"))
        if (native_start, native_end, count) != (expected_start, expected_end, end - start):
            return None
        offset += _RECORD.size
        mask = reply[offset : offset + count]
        if len(mask) != count or mask.count(b"*") != count:
            return None
        patches.append((start, end, mask.decode("ascii")))
        offset += count
        chars_seen, bytes_seen = relative_end, expected_end
    return patches if offset == len(reply) else None


def mask_cookie_tail(
    text: str,
    source: str,
    pattern: re.Pattern[str],
    requires_mask,
) -> str | None:
    """Apply native cookie replacements only after exact original-scope proof."""
    start = _cookie_tail_start(text, _MIN_MASK_CHARS)
    if start is None or len(text) != len(source):
        return None
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None:
            return None
        tail = text[start:]
        result = subprocess.run(
            [binary, "--mask-google-cookie-tail"],
            input=tail.encode("utf-8"),
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        if result.returncode or result.stderr:
            return None
        patches = _verified_cookie_patches(text, tail, start, result.stdout, pattern, requires_mask)
        if patches is None:
            return None
        return _overlay(source, patches)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None


def _overlay(source: str, patches: list[tuple[int, int, str]]) -> str:
    # Always overlay on the already masked source; never copy raw text back.
    chunks = []
    cursor = 0
    for left, right, stars in patches:
        chunks.extend((source[cursor:left], stars))
        cursor = right
    chunks.append(source[cursor:])
    return "".join(chunks)
