"""Complete verified masking for strict flat YAML credential exports."""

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
_MAGIC = b"YVM1"
_FENCE = chr(96) * 3
_OPEN = re.compile(r"\x60{3}(?:yaml|yml)\r?\n")
_SPECIAL = re.compile(r"(?:[ \t]*|---|\.\.\.)(?:\r?\n|\Z)")
_ROW = re.compile(
    r"""(?P<keyquote>['"]?)(?:password|passwd|passphrase|api_key|access_token|auth_token|refresh_token|client_secret|secret_key|secret)
    (?P=keyquote)[ \t]*:[ \t]*(?P<quote>['"])(?P<value>[A-Za-z0-9_*-]{9,})(?P=quote)[ \t]*(?:\r?\n|\Z)""",
    re.ASCII | re.IGNORECASE | re.VERBOSE,
)


def _scope(text: str) -> tuple[int, int] | None:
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
    bounds = _scope(text)
    if bounds is None:
        return None
    cursor, end = bounds
    rows = []
    all_masked = True
    while cursor < end:
        if special := _SPECIAL.match(text, cursor, end):
            cursor = special.end()
            continue
        row = _ROW.match(text, cursor, end)
        if row is None or len(rows) >= _MAX_FIELDS:
            return None
        value = row["value"]
        if value[:4].lower() == "your":
            return None
        current_masked = value.count("*") == len(value)
        if masked_only and not current_masked:
            return None
        all_masked &= current_masked
        rows.append(row.span("value"))
        cursor = row.end()
    return (rows, all_masked) if len(rows) >= minimum else None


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
            [binary, "--mask-yaml-profile"],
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
