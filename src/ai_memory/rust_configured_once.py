"""Ordinary ask/check bridge; a dispatched request is never replayed."""

import json
import os
import subprocess
import sys
from pathlib import Path

from ._native_helpers import bundled_helper
from .rust_catalog import _invalid_constant, _unique_keys

_UNCERTAIN = {
    "error": {
        "code": "configured_request_unconfirmed",
        "message": "The configured request did not return a verified result. Check status before retrying.",
    }
}


def configured_tool_once(db_path, tool, arguments):
    if Path(os.environ.get("AI_MEMORY_RUST_MCP_VALIDATOR", "")).is_absolute():
        return None
    try:
        binary = bundled_helper("memory-rust-mcp")
        if binary is None:
            return None
        from notebooklm.paths import get_storage_path

        archive = Path(db_path).expanduser().absolute()
        if archive.resolve(strict=True) != archive:
            return None
        storage = Path(get_storage_path()).expanduser().absolute()
        python = Path(sys.executable)
        if not python.is_absolute() or not python.is_file() or not os.access(python, os.X_OK):
            return None
        wire = json.dumps(
            {"version": 1, "tool": tool, "arguments": arguments},
            ensure_ascii=False, separators=(",", ":"), allow_nan=False,
        ).encode()
        if len(wire) > 32 * 1024:
            return None
    except FileNotFoundError:
        return None
    except (OSError, ValueError, RuntimeError, ImportError):
        return None

    try:
        child = subprocess.run(
            [binary, "--configured-once-v1", archive, storage, python],
            input=wire, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            timeout=125, check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return _UNCERTAIN
    if child.returncode == 78 and not child.stdout:
        # The helper reserves 78 exclusively for pre-request non-admission.
        return None
    if child.returncode or not 0 < len(child.stdout) <= 4 * 1024 * 1024:
        return _UNCERTAIN
    try:
        result = json.loads(
            child.stdout, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant,
        )
        return result if type(result) is dict else _UNCERTAIN
    except (ValueError, RecursionError):
        return _UNCERTAIN
