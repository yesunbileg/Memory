"""Standalone policy-3 query-value spans; never a whole-field clear verdict."""

import hashlib
import json
import os
import re
import subprocess

from ._native_helpers import bundled_helper

MASKING_POLICY = 3
_VERSION = 9
_OPERATION = "policy3_credential_query_spans"
_MAX_TEXT_BYTES = 2 * 1024 * 1024
_MAX_WIRE = 16 * 1024 * 1024
_MAX_REPLY = 512 * 1024
_MAX_SPANS = 10_000
_PATTERN = r"(?i)[?&](?:token|access_token|auth_token|api_key|sig)=(?P<value>[^\s&<>\"'`]+)"
# The prefix plus one admitted value character proves a match can start.
# Empty query values therefore never cause a helper process on their own.
_CUE = re.compile(r"(?i)[?&](?:token|access_token|auth_token|api_key|sig)=(?=[^\s&<>\"'`])")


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
        ):
            return None
        # A candidate cannot be omitted: the earliest unconsumed prefix
        # must belong to this span. A successful match consumes nested
        # question-mark cues within its greedy value.
        cue = _CUE.search(text, cursor)
        if cue is None or cue.end() != start:
            return None
        match = pattern.match(text, cue.start())
        if match is None or match.span("value") != (start, end):
            return None
        spans.append((start, end))
        cursor = end
    if _CUE.search(text, cursor) is not None:
        return None
    return spans


def mask_ranges(text, pattern, policy, requires_mask):
    """Return qualified original code-point spans, or None to use the oracle.

    The native plan includes all lexical matches, even placeholders and
    already-masked values. The owner applies the exact context-dependent
    _requires_mask rule to the original text, not a sliced or masked copy.
    """
    if (
        type(text) is not str
        or policy != MASKING_POLICY
        or pattern.pattern != _PATTERN
        or pattern.flags != (re.IGNORECASE | re.UNICODE)
        or not 0 < len(text) <= _MAX_TEXT_BYTES
        or _CUE.search(text) is None
    ):
        return None
    try:
        binary = bundled_helper("memory-rust-cli")
        if binary is None or len(text.encode("utf-8")) > _MAX_TEXT_BYTES:
            return None
        raw = json.dumps(
            {"version": _VERSION, "operation": _OPERATION,
             "masking_policy": MASKING_POLICY, "text": text},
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
        spans = _verified_spans(text, pattern, raw, result.stdout)
        if spans is None:
            return None
        return [span for span in spans if requires_mask(text, span)]
    except (OSError, ValueError, RecursionError, subprocess.TimeoutExpired):
        return None
