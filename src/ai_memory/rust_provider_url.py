"""Verify complete late provider-token and URL-userinfo native masks."""

import os
import re
import struct
import subprocess
import sys

from . import rust_cookie_guard as values
from . import rust_provider_guard as providers
from ._native_helpers import bundled_helper
from .rust_mask_pair import _required_supported_spans

_OFFSET = struct.Struct("<I")


def mask_provider_url_tail(
    text: str,
    provider_hints: tuple[str, ...],
    provider_pattern: re.Pattern[bytes],
    url_pattern: re.Pattern[str],
    requires_mask,
) -> str | None:
    if sys.implementation.name != "cpython" or sys.version_info[:2] != (3, 12):
        return None
    cut = providers._provider_tail_start(text, provider_hints)
    if cut is None:
        return None
    # Provider's hard whitespace fence cannot split any URL password match.
    # Do not infer a clear prefix if both required delimiters occur there.
    if text.find("://", 0, cut) >= 0 and text.find("@", 0, cut) >= 0:
        return None
    expected = _required_supported_spans(text, cut, url_pattern, requires_mask)
    if not expected:
        return None
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None:
            return None
        tail = text[cut:]
        encoded = tail.encode("utf-8")
        output = subprocess.run(
            [binary, "--mask-provider-url-tail"],
            input=b"PVQ1" + encoded,
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        reply = output.stdout
        if output.returncode or output.stderr or len(reply) < 8 or not reply.startswith(b"PVM1"):
            return None
        urls = 8 + _OFFSET.unpack_from(reply, 4)[0]
        if urls > len(reply):
            return None
        provider = providers._checked_mask(encoded, reply[8:urls], provider_pattern)
        if provider is None:
            return None
        patches = values._verified_cookie_patches(
            text,
            tail,
            cut,
            reply[urls:],
            url_pattern,
            requires_mask,
            expected=expected,
            magic=b"URM1",
        )
        if patches is None:
            return None
        return values._overlay(text[:cut] + provider, patches)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None
