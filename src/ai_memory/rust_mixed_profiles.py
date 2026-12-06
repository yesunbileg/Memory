"""One exact certificate for independently safe fenced credential exports."""

import os
import re
import subprocess

from . import rust_env_profile, rust_json_profile, rust_yaml_profile
from ._native_helpers import bundled_helper
from .rust_env_profile import _verified_render

MASKING_POLICY = 3
_MIN_CHARS = 16 * 1024
_MIN_FIELDS = 128
_MAX_CHARS = 2 * 1024 * 1024
_MAX_FIELDS = 12_288
_MAX_SECTIONS = 64
_MAGIC = b"MVM1"
_FENCE = chr(96) * 3
_OPEN = re.compile(r"\x60{3}(env|dotenv|json|yaml|yml)\r?\n")
_CLOSE = re.compile(r"(?m)^\x60{3}(?:\r?\n|\Z)")
_BLANK = re.compile(r"[ \t]*(?:\r?\n|\Z)")
_TYPES = {
    "env": rust_env_profile,
    "dotenv": rust_env_profile,
    "json": rust_json_profile,
    "yaml": rust_yaml_profile,
    "yml": rust_yaml_profile,
}


def _profile(text: str, *, masked_only: bool = False) -> tuple[list[tuple[int, int]], bool] | None:
    if not _MIN_CHARS <= len(text) <= _MAX_CHARS or not text.isascii() or text.count(_FENCE) < 4:
        return None
    rows = []
    kinds = set()
    all_masked = True
    cursor = 0
    sections = 0
    while cursor < len(text):
        if blank := _BLANK.match(text, cursor):
            cursor = blank.end()
            continue
        opener = _OPEN.match(text, cursor)
        if opener is None or sections >= _MAX_SECTIONS:
            return None
        closer = _CLOSE.search(text, opener.end())
        if closer is None:
            return None
        kind = _TYPES[opener[1]]
        proof = kind._profile(text[cursor : closer.end()], masked_only=masked_only, section=True)
        if proof is None:
            return None
        spans, masked = proof
        if len(rows) + len(spans) > _MAX_FIELDS:
            return None
        rows.extend((cursor + start, cursor + end) for start, end in spans)
        all_masked &= masked
        kinds.add(kind)
        sections += 1
        cursor = closer.end()
    return (rows, all_masked) if len(kinds) >= 2 and len(rows) >= _MIN_FIELDS else None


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
            [binary, "--mask-mixed-profiles"],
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
