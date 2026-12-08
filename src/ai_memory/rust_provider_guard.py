"""Run the native provider verifier on late candidates in large snapshots."""

import os
import re
import struct
import subprocess

from ._native_helpers import bundled_helper

_MIN_CHARS = 256 * 1024
# Replacement cross-checks each Rust range; subprocess overhead starts paying
# back later than the positive-only verifier.
_MIN_MASK_CHARS = 1024 * 1024
_TAIL_CHARS = 64 * 1024
_SENSITIVE = b"provider-guard-v1 sensitive\n"
_MAYBE_SUFFIX = re.compile(r"[A-Za-z0-9_.-]{8}")
_RANGE = struct.Struct("<II")
_PROTOCOL = b"PRM1"
_MAX_RECORDS = 10_000


def _plausible(text: str, hints: tuple[str, ...]) -> bool:
    return any(
        (at := text.find(hint)) >= 0 and _MAYBE_SUFFIX.match(text, at + len(hint)) for hint in hints
    )


def has_unmasked_token(text: str, hints: tuple[str, ...]) -> bool:
    """Only positive evidence; normal Python still handles all other cases."""
    if len(text) < _MIN_CHARS:
        return False
    cut = max(0, len(text) - _TAIL_CHARS)
    tail = text[cut:]
    # Routing, not a policy matcher: avoid starting a helper for common
    # prefix-only examples, while Python handles every omitted edge case.
    if not _plausible(tail, hints):
        return False
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None:
            return False
        # When truncated, an artificial ASCII token character ensures a
        # candidate cannot acquire a false left boundary at the cut.
        data = (("X" if cut else "") + tail).encode("utf-8")
        output = subprocess.run(
            [binary, "--validate-provider-token"],
            input=data,
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        return (output.returncode, output.stdout, output.stderr) == (0, _SENSITIVE, b"")
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return False


def _checked_mask(tail: bytes, reply: bytes, pattern: re.Pattern[bytes]) -> str | None:
    if not reply.startswith(_PROTOCOL) or len(reply) > len(tail) + _RANGE.size * _MAX_RECORDS + 4:
        return None
    chunks = []
    source_offset = 0
    offset = len(_PROTOCOL)
    # Authenticate every coordinate against the original suffix's exact
    # non-overlapping regex sequence. Positive witnesses cannot conceal
    # omitted/overlapping matches. No unrelated source bytes came from Rust.
    for index, match in enumerate(pattern.finditer(tail)):
        if index >= _MAX_RECORDS or len(reply) - offset < _RANGE.size:
            return None
        start, end = _RANGE.unpack_from(reply, offset)
        if (start, end) != match.span():
            return None
        offset += _RANGE.size
        stop = offset + end - start
        replacement = reply[offset:stop]
        if len(replacement) != end - start or replacement.count(b"*") != len(replacement):
            return None
        chunks.extend((tail[source_offset:start], replacement))
        source_offset = end
        offset = stop
    if offset != len(reply):
        return None
    chunks.append(tail[source_offset:])
    return b"".join(chunks).decode("utf-8")


def _provider_tail_start(text: str, hints: tuple[str, ...]) -> int | None:
    if len(text) < _MIN_MASK_CHARS:
        return None
    minimum = max(0, len(text) - _TAIL_CHARS)
    if minimum:
        # The grammar has no whitespace, so a token can never cross this
        # fence. No hint before it means there can be no earlier provider hit.
        boundaries = (text.find(ch, minimum, minimum + 1024) for ch in " \t\r\n")
        boundary = min((offset for offset in boundaries if offset >= 0), default=-1)
        if boundary < 0:
            return None
        cut = boundary + 1
    else:
        cut = 0
    if not _plausible(text[cut:], hints) or any(text.find(hint, 0, cut) >= 0 for hint in hints):
        return None
    return cut


def mask_token_tail(text: str, hints: tuple[str, ...], pattern: re.Pattern[bytes]) -> str | None:
    """Render only an exact bounded provider domain, otherwise use Python."""
    cut = _provider_tail_start(text, hints)
    if cut is None:
        return None
    tail = text[cut:]
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None:
            return None
        data = tail.encode("utf-8")
        output = subprocess.run(
            [binary, "--mask-provider-tail"],
            input=data,
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        if output.returncode or output.stderr:
            return None
        masked = _checked_mask(data, output.stdout, pattern)
        return None if masked is None else text[:cut] + masked
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None
