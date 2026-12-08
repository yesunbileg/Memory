"""Exact full-field redaction of a constrained dotenv credential export."""

import os
import re
import struct
import subprocess

from ._native_helpers import bundled_helper

MASKING_POLICY = 3
_MIN_CHARS = 16 * 1024
_MIN_ROWS = 128
_MAX_CHARS = 2 * 1024 * 1024
_MAX_ROWS = 12_288
_RECORD = struct.Struct("<II")
_MAGIC = b"EVM1"
_ROW = re.compile(
    r"""[ \t]*(?:password|passwd|passphrase|api_key|access_token|auth_token|refresh_token|client_secret|secret_key|secret)
    [ \t]*=[ \t]*(?P<quote>['"]?)(?P<value>[A-Za-z0-9_*-]{9,})(?P=quote)[ \t]*(?:\r?\n|\Z)""",
    re.ASCII | re.IGNORECASE | re.VERBOSE,
)
_OPEN = re.compile(r"\x60{3}(?:env|dotenv)\r?\n")
_BLANK = re.compile(r"[ \t]*(?:\r?\n|\Z)")
_FENCE = "\x60" * 3


def _profile(
    text: str, *, masked_only: bool = False, section: bool = False
) -> tuple[list[tuple[int, int]], bool] | None:
    minimum = 1 if section else _MIN_ROWS
    min_chars = 0 if section else _MIN_CHARS
    if not min_chars <= len(text) <= _MAX_CHARS or not text.isascii():
        return None
    opener = _OPEN.match(text)
    if opener is not None:
        for closer in (_FENCE + "\r\n", _FENCE + "\n", _FENCE):
            if text.endswith(closer):
                end = len(text) - len(closer)
                if end > opener.end() and text[end - 1] == "\n":
                    break
        else:
            return None
        cursor = opener.end()
    else:
        end, cursor = len(text), 0
    rows = []
    all_masked = True
    while cursor < end:
        if blank := _BLANK.match(text, cursor, end):
            cursor = blank.end()
            continue
        row = _ROW.match(text, cursor, end)
        if row is None or len(rows) >= _MAX_ROWS:
            return None
        value = row["value"]
        if value[:4].lower() == "your" or (not row["quote"] and value.lower() == "undefined"):
            return None
        existing_mask = value.count("*") == len(value)
        if masked_only and not existing_mask:
            return None
        all_masked &= existing_mask
        rows.append(row.span("value"))
        cursor = row.end()
    return (rows, all_masked) if len(rows) >= minimum else None


def is_verified_masked_profile(text: str) -> bool:
    """A complete stars-only dotenv export cannot trigger any policy family."""
    return _profile(text, masked_only=True) is not None


def _verified_render(
    text: str, rows: list[tuple[int, int]], reply: bytes, magic: bytes = _MAGIC
) -> str | None:
    if (
        not reply.startswith(magic)
        or len(reply) > len(text) + len(magic) + len(rows) * _RECORD.size
    ):
        return None
    chunks = []
    offset = len(magic)
    cursor = 0
    for start, end in rows:
        if len(reply) - offset < _RECORD.size or _RECORD.unpack_from(reply, offset) != (start, end):
            return None
        offset += _RECORD.size
        size = end - start
        patch = reply[offset : offset + size]
        if len(patch) != size or patch.count(b"*") != size:
            return None
        chunks.extend((text[cursor:start], patch.decode("ascii")))
        cursor = end
        offset += size
    if offset != len(reply):
        return None
    chunks.append(text[cursor:])
    return "".join(chunks)


def mask_complete_profile(text: str) -> str | None:
    """Return native output only when it covers the entire independent profile."""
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
            [binary, "--mask-env-profile"],
            input=text.encode("ascii"),
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        if output.returncode or output.stderr:
            return None
        return _verified_render(text, rows, output.stdout)
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return None
