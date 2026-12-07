"""Policy-3 complete webhook spans from the installed local Rust detector.

A receipt is only a span plan for this one regex family, never a clean-field
verdict. The owner keeps its independent residual check and all other rules.
"""

import hashlib
import json
import os
import re
import subprocess

from ._native_helpers import bundled_helper

MASKING_POLICY = 3
_VERSION = 7
_OPERATION = "policy3_webhook_spans"
_MAX_TEXT_BYTES = 2 * 1024 * 1024
_MAX_WIRE = 16 * 1024 * 1024
_MAX_SPANS = 10_000
_MAX_REPLY = 512 * 1024
_PATTERN = (
    r"https://(?:hooks\.slack\.com/services/[A-Za-z0-9]+/[A-Za-z0-9]+/[A-Za-z0-9_-]+"
    r"|discord(?:app)?\.com/api/webhooks/[0-9]+/[A-Za-z0-9_-]+)"
)
_PREFIXES = (
    "https://hooks.slack.com/services/",
    "https://discord.com/api/webhooks/",
    "https://discordapp.com/api/webhooks/",
)
_TOKEN_CHARS = frozenset("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-")


def _possible_start(text, left, right):
    # Check every possible literal start in [left,right), including a prefix
    # ending after the right boundary. No per-gap regex rescan is necessary.
    return any(
        text.find(prefix, left, min(len(text), right + len(prefix) - 1)) >= 0
        for prefix in _PREFIXES
    )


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
            # Full-match only the claimed range, not all source matches.
            # The right boundary must also be greedy for the policy's final +.
            or pattern.fullmatch(text, start, end) is None
            or (end < len(text) and text[end] in _TOKEN_CHARS)
            or _possible_start(text, cursor, start)
        ):
            return None
        spans.append((start, end))
        cursor = end
    # An omitted or malformed literal prefix anywhere in the gaps is NOT
    # evidence of absence. Let the complete canonical oracle handle it.
    if _possible_start(text, cursor, len(text)):
        return None
    return spans


def mask_ranges(text, pattern, policy):
    """Return ordered Python-code-point spans, or None for canonical fallback.

    The unchanged grammar has no placeholders/context exemptions: all matches
    start with 'h', contain a fixed URL prefix, and are longer than eight
    characters. Python's _requires_mask therefore always accepts them.
    """
    if (
        type(text) is not str
        or policy != MASKING_POLICY
        or pattern.pattern != _PATTERN
        or pattern.flags != re.UNICODE
        or not 0 < len(text) <= _MAX_TEXT_BYTES
        or not any(prefix in text for prefix in _PREFIXES)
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
