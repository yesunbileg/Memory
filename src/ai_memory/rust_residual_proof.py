"""Bounded Rust whole-field negative proof for strictly ordinary ASCII prose."""

import hashlib
import os
import re
import subprocess

from ._native_helpers import bundled_helper

MASKING_POLICY = 3
POLICY_GRAMMAR = bytes.fromhex("cae90a0f239d52d0f3e77bb7b8d54c894e364d5ca501356c7e9d11bc9464289e")
_MIN_BYTES = 256 * 1024
_MAX_BYTES = 2 * 1024 * 1024
_REQUEST = b"RNQ3"
_CLEAR = b"RNC3"
# Routing only, not a safety proof. Do not add a child when this is already
# the old unstructured class or when obvious Markdown/credential syntax
# will require the canonical check anyway.
_BLOCKED_SYNTAX = re.compile(r"[\[\](){}\\_/=&<>@|`]|\*{3}")


def clear_prose(text: str) -> bool:
    if (
        not _MIN_BYTES <= len(text) <= _MAX_BYTES
        or not text.isascii()
        or not any(c in text for c in (":", '"', "'"))
        or _BLOCKED_SYNTAX.search(text)
    ):
        return False
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None:
            return False
        data = text.encode("ascii")
        result = subprocess.run(
            [binary, "--prove-ascii-prose-negative"],
            input=_REQUEST + data,
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        return (
            result.returncode == 0
            and not result.stderr
            and len(result.stdout) == len(_CLEAR) + 32
            and result.stdout.startswith(_CLEAR)
            and result.stdout[4:] == hashlib.sha256(data).digest()
        )
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return False
