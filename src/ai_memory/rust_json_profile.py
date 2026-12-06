"""Exact complete masking for supported flat JSON credential exports."""

import os
import re
import subprocess

from ._native_helpers import bundled_helper
from .rust_env_profile import _verified_render

MASKING_POLICY = 3
_MIN_CHARS = 16 * 1024
_MIN_FIELDS = 128
_MAX_CHARS = 2 * 1024 * 1024
_MAX_FIELDS = 12_288
_PER_OBJECT = 64
_MAGIC = b"JVM1"
_FENCE = chr(96) * 3
_OPEN = re.compile(r"\x60{3}json\r?\n")
_WS = re.compile(r"[ \t\r\n]*")
_FIELD = re.compile(
    r'(?i)"(?:password|api_key|access_token|auth_token|client_secret|secret)"'
    r'[ \t]*:[ \t]*"(?P<value>[A-Za-z0-9_*-]{9,})"',
    re.ASCII,
)


def _body_bounds(text: str) -> tuple[int, int] | None:
    opener = _OPEN.match(text)
    if opener is None:
        return 0, len(text)
    for closer in (_FENCE + "\r\n", _FENCE + "\n", _FENCE):
        if text.endswith(closer):
            end = len(text) - len(closer)
            if end > opener.end() and text[end - 1] == "\n":
                return opener.end(), end
    return None


def _profile(
    text: str, *, masked_only: bool = False, section: bool = False
) -> tuple[list[tuple[int, int]], bool] | None:
    minimum = 1 if section else _MIN_FIELDS
    min_chars = 0 if section else _MIN_CHARS
    if not min_chars <= len(text) <= _MAX_CHARS or not text.isascii():
        return None
    bounds = _body_bounds(text)
    if bounds is None:
        return None
    start, end = bounds
    cursor = _WS.match(text, start, end).end()
    array = text[cursor : cursor + 1] == "["
    if array:
        cursor = _WS.match(text, cursor + 1, end).end()
    rows = []
    all_masked = True
    while cursor < end and text[cursor] == "{":
        opening = cursor
        cursor += 1
        for _ in range(_PER_OBJECT):
            cursor = _WS.match(text, cursor, end).end()
            # Legacy assignment parsing checks for a preceding mapping
            # opener or comparison syntax on the same physical line.
            newline = max(text.rfind("\n", opening, cursor), text.rfind("\r", opening, cursor))
            if newline >= 0 and text[newline + 1 : cursor].strip(" \t"):
                return None
            match = _FIELD.match(text, cursor, end)
            if match is None or len(rows) >= _MAX_FIELDS:
                return None
            value = match["value"]
            if value[:4].lower() == "your":
                return None
            current_masked = value.count("*") == len(value)
            if masked_only and not current_masked:
                return None
            all_masked &= current_masked
            rows.append(match.span("value"))
            cursor = _WS.match(text, match.end(), end).end()
            if text[cursor : cursor + 1] == "}":
                cursor = _WS.match(text, cursor + 1, end).end()
                break
            if text[cursor : cursor + 1] != ",":
                return None
            cursor += 1
        else:
            return None
        if not array:
            return (rows, all_masked) if cursor == end and len(rows) >= minimum else None
        if text[cursor : cursor + 1] == "]":
            cursor = _WS.match(text, cursor + 1, end).end()
            return (rows, all_masked) if cursor == end and len(rows) >= minimum else None
        if text[cursor : cursor + 1] != ",":
            return None
        cursor = _WS.match(text, cursor + 1, end).end()
    return None


def is_verified_masked_profile(text: str) -> bool:
    return _profile(text, masked_only=True) is not None


def mask_complete_profile(text: str) -> str | None:
    admitted = _profile(text)
    if admitted is None:
        return None
    rows, all_masked = admitted
    if all_masked:
        return text
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None:
            return None
        output = subprocess.run(
            [binary, "--mask-json-credentials"],
            input=text.encode("ascii"),
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        if output.returncode or output.stderr:
            return None
        return _verified_render(text, rows, output.stdout, _MAGIC)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None
