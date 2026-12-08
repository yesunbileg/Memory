"""Batch policy-3 lexical/applied plans; no whole-field clear verdict."""

import hashlib
import json
import os
import re
import subprocess

from . import (
    rust_authorization_header_rule,
    rust_command_password_rule,
    rust_database_flag_rule,
    rust_jwt_rule,
    rust_pgpass_rule,
    rust_query_rule,
    rust_webhook_rule,
)
from ._native_helpers import bundled_helper

MASKING_POLICY = 3
_VERSION = 10
_OPERATION = "policy3_batch_spans"
_MAX_TEXT_BYTES = 2 * 1024 * 1024
_MAX_WIRE = 16 * 1024 * 1024
_MAX_REPLY = 7 * 512 * 1024
# Fixed order is shared by the Rust envelope, independent of dictionary order.
_RULES = (
    ("webhook", rust_webhook_rule, re.UNICODE),
    ("jwt", rust_jwt_rule, re.UNICODE),
    ("credential_query", rust_query_rule, re.IGNORECASE | re.UNICODE),
    ("database_password_flag", rust_database_flag_rule, re.MULTILINE | re.UNICODE),
    ("authorization_header", rust_authorization_header_rule, re.IGNORECASE | re.UNICODE),
    ("pgpass", rust_pgpass_rule, re.MULTILINE | re.UNICODE),
    ("command_password", rust_command_password_rule, re.MULTILINE | re.IGNORECASE | re.UNICODE),
)


def _selected(text, patterns, covered):
    selected = {}
    for label, rule, flags in _RULES:
        pattern = patterns.get(label)
        if (
            label in covered
            or rule.MASKING_POLICY != MASKING_POLICY
            or pattern is None
            or pattern.pattern != rule._PATTERN
            or pattern.flags != flags
        ):
            continue
        if label == "webhook":
            hinted = any(prefix in text for prefix in rule._PREFIXES)
        elif label == "jwt":
            hinted = "eyJ" in text
        elif label == "command_password":
            hinted = rule.admits(text)
        else:
            hinted = rule._CUE.search(text) is not None
        if hinted:
            selected[label] = (rule, pattern)
    return selected


def _verify(text, raw, reply, selected, requires_mask):
    # Envelope failure means no family is trusted. A family-level failure
    # only discards that family's result. Never treat refusal as no matches.
    fallback = dict.fromkeys(selected)
    if not 0 < len(reply) <= _MAX_REPLY:
        return fallback
    receipt = json.loads(reply)
    checksum = hashlib.sha256(raw).hexdigest()
    if (
        type(receipt) is not list
        or len(receipt) != 3
        or type(receipt[0]) is not int
        or receipt[0] != _VERSION
        or receipt[1] != checksum
        or type(receipt[2]) is not list
        or len(receipt[2]) != len(selected)
        or any(
            type(entry) is not list or len(entry) != 2 or entry[0] != label
            for label, entry in zip(selected, receipt[2], strict=True)
        )
    ):
        return fallback
    for label, candidate in receipt[2]:
        if type(candidate) is not list:
            continue
        rule, pattern = selected[label]
        # Reuse the exact standalone completeness/greediness/Unicode proof.
        # The adapted receipt binds the same original batch bytes; no new
        # helper invocation or match semantics are introduced here.
        if len(candidate) > rule._MAX_SPANS:
            continue
        try:
            if label in {"database_password_flag", "pgpass", "command_password"}:
                fallback[label] = rule.verified_applied_spans(text, candidate, requires_mask)
                continue
            if label == "authorization_header":
                fallback[label] = rule.verified_assignment_plan(text, candidate, requires_mask)
                continue
            adapted = json.dumps(
                [rule._VERSION, checksum, candidate], separators=(",", ":")
            ).encode("utf-8")
            spans = rule._verified_spans(text, pattern, raw, adapted)
            if spans is not None:
                fallback[label] = (
                    [span for span in spans if requires_mask(text, span)]
                    if label == "credential_query"
                    else spans
                )
        except (ValueError, RecursionError):
            continue
    return fallback


def plan(text, patterns, covered, policy, requires_mask):
    """Return attempted families -> spans or None; {} preserves single routing.

    For two or more admitted families, or a standalone applied family,
    attempt exactly one child. All selected families are recorded even on
    failure, so the caller uses the canonical regex without a second attempt.
    Standalone routing for the three older families is unchanged.
    """
    if type(text) is not str or policy != MASKING_POLICY or not text:
        return {}
    selected = _selected(text, patterns, covered)
    if len(selected) < 2 and not (
        "database_password_flag" in selected
        or "authorization_header" in selected
        or "pgpass" in selected
        or "command_password" in selected
    ):
        return {}
    fallback = dict.fromkeys(selected)
    if len(text) > _MAX_TEXT_BYTES:
        return fallback
    try:
        binary = bundled_helper("memory-rust-cli")
        if binary is None or len(text.encode("utf-8")) > _MAX_TEXT_BYTES:
            return fallback
        raw = json.dumps(
            {
                "version": _VERSION,
                "operation": _OPERATION,
                "masking_policy": MASKING_POLICY,
                "families": list(selected),
                "text": text,
            },
            ensure_ascii=False,
            separators=(",", ":"),
        ).encode("utf-8")
        if len(raw) > _MAX_WIRE:
            return fallback
        result = subprocess.run(
            [binary, "--render-masked-outbound"],
            input=raw,
            capture_output=True,
            check=False,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            timeout=3,
        )
        if result.returncode or result.stderr:
            return fallback
        return _verify(text, raw, result.stdout, selected, requires_mask)
    except (OSError, ValueError, RecursionError, subprocess.TimeoutExpired):
        return fallback
