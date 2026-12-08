"""Rust positive witnesses for complete simple password assignment lines."""

import os
import re
import subprocess

from ._native_helpers import bundled_helper

_MIN_CHARS = 256 * 1024
_TAIL_CHARS = 64 * 1024
# Routing only: avoid subprocess startup for obvious short, masked,
# templated, Unicode or compound values.
_ROUTE = re.compile(
    r"""(?aim)^[ \t]*(?:password|passwd|passphrase)[ \t]*=[ \t]*
    (?P<quote>['"]?)(?P<value>[A-Za-z0-9_*-]{9,})(?P=quote)[ \t]*\r?$""",
    re.VERBOSE,
)
_BEARER_ROUTE = re.compile(
    r"(?aim)^[ \t]*(?:proxy-)?authorization[ \t]*:[ \t]*"
    r"bearer[ \t]+(?P<value>[A-Za-z0-9_~+/.=*-]{9,})[ \t]*\r?$"
)
_SIMPLE = ("--validate-simple-password", b"simple-password-v1 sensitive\n")
_BOUNDED = ("--validate-bounded-assignments", b"bounded-assignment-v1 sensitive\n")


def has_unmasked_assignment(text: str) -> bool:
    """No-hit or unavailable never substitutes for the Python detector."""
    if len(text) < _MIN_CHARS:
        return False
    minimum = max(0, len(text) - _TAIL_CHARS)
    if minimum:
        newline = text.find("\n", minimum, minimum + 1024)
        if newline < 0:
            return False
        start = newline + 1
    else:
        start = 0
    tail = text[start:]
    folded_tail = tail.lower()
    bearer = "authorization" in folded_tail and any(
        len(value) >= 9 and value.strip("*")
        for match in _BEARER_ROUTE.finditer(tail)
        if (value := match["value"].rstrip("."))
    )
    if not bearer and (
        "pass" not in folded_tail
        or not any(
            value.count("*") != len(value) and (match["quote"] or value.lower() != "undefined")
            for match in _ROUTE.finditer(tail)
            if (value := match["value"])
        )
    ):
        return False
    mode, sensitive = _BOUNDED if bearer else _SIMPLE
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None:
            return False
        output = subprocess.run(
            [binary, mode],
            input=tail.encode("utf-8"),
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        return (output.returncode, output.stdout, output.stderr) == (0, sensitive, b"")
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return False
