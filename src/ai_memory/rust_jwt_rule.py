"""Complete standalone policy-3 JWT span planning; not an upload verdict."""

import hashlib
import json
import os
import re
import subprocess

from ._native_helpers import bundled_helper

MASKING_POLICY = 3
_VERSION = 8
_OPERATION = "policy3_jwt_spans"
_MAX_TEXT_BYTES = 2 * 1024 * 1024
_MAX_WIRE = 16 * 1024 * 1024
_MAX_REPLY = 512 * 1024
_MAX_SPANS = 10_000
_PATTERN = r"\beyJ[A-Za-z0-9_-]{12,}\.[A-Za-z0-9_-]{12,}\.[A-Za-z0-9_-]{12,}"
_BOUNDARY = re.compile(r"\b")


def _unaccounted_start(text, left, right):
    # A JWT must begin with this exact case-sensitive literal at a Python
    # word boundary. Include prefixes crossing the right edge of the gap,
    # but do not count the next claimed start itself. Use the running
    # interpreter's boundary semantics, not Rust's Unicode properties.
    stop = min(len(text), right + 2)
    while left < right:
        at = text.find("eyJ", left, stop)
        if at < 0 or at >= right:
            return False
        if _BOUNDARY.match(text, at):
            return True
        left = at + 1
    return False


def _verified_spans(text, pattern, raw, reply):
    if not 0 < len(reply) <= _MAX_REPLY:
        return None
    receipt = json.loads(reply)
    if (
        type(receipt) is not list
        or len(receipt) != 3
        or type(receipt[0]) is not int
        or receipt[0] != _VERSION
        or receipt[1] != hashlib.sha256(raw).hexdigest()
        or type(receipt[2]) is not list
        or len(receipt[2]) > _MAX_SPANS
    ):
        return None
    spans = []
    cursor = 0
    for pair in receipt[2]:
        if type(pair) is not list or len(pair) != 2:
            return None
        start, end = pair
        if (
            type(start) is not int
            or type(end) is not int
            or not cursor <= start < end <= len(text)
            or _unaccounted_start(text, cursor, start)
        ):
            return None
        # Verify the actual left boundary and full greedy extent against
        # the original text, not a sliced value with artificial boundaries.
        match = pattern.match(text, start)
        if match is None or match.span() != (start, end):
            return None
        spans.append((start, end))
        cursor = end
    if _unaccounted_start(text, cursor, len(text)):
        # Includes malformed candidates and Unicode table disagreements.
        # Never interpret a partial or unsupported receipt as a clean field.
        return None
    return spans


def mask_ranges(text, pattern, policy):
    """Return complete code-point spans, or None for canonical fallback.

    A JWT match starts with 'e', contains two literal dots and is at least
    41 characters long. No existing _requires_mask exemption can apply.
    The ordinary residual detector remains independent of this plan.
    """
    if (
        type(text) is not str
        or policy != MASKING_POLICY
        or pattern.pattern != _PATTERN
        or pattern.flags != re.UNICODE
        or not 0 < len(text) <= _MAX_TEXT_BYTES
        or "eyJ" not in text
    ):
        return None
    try:
        binary = bundled_helper("memory-rust-cli")
        if binary is None or len(text.encode("utf-8")) > _MAX_TEXT_BYTES:
            return None
        raw = json.dumps(
            {
                "version": _VERSION,
                "operation": _OPERATION,
                "masking_policy": MASKING_POLICY,
                "text": text,
            },
            ensure_ascii=False,
            separators=(",", ":"),
        ).encode("utf-8")
        if len(raw) > _MAX_WIRE:
            return None
        result = subprocess.run(
            [binary, "--render-masked-outbound"],
            input=raw,
            capture_output=True,
            check=False,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            timeout=3,
        )
        if result.returncode or result.stderr:
            return None
        return _verified_spans(text, pattern, raw, result.stdout)
    except (OSError, ValueError, RecursionError, subprocess.TimeoutExpired):
        return None
