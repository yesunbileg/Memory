"""Use the bundled Rust YAML publication validator for bounded Markdown input."""

import os
import subprocess
import sys

from ._native_helpers import bundled_helper

# Don't start a helper for ordinary snippets. The 2 MiB cap matches the Rust
# detector, and the CPython/Unicode version matches its checked-in oracle.
MIN_CHARS = 256 * 1024
_MAX_BYTES = 2 * 1024 * 1024
_SENSITIVE = b"yaml-guard-v1 sensitive\n"


def blocks_publication(text: str) -> bool:
    """Only a definite native hit matters; false never authorizes publication."""
    if not (
        MIN_CHARS <= len(text) <= _MAX_BYTES
        and sys.implementation.name == "cpython"
        and sys.version_info[:2] == (3, 12)
    ):
        return False
    try:
        binary = bundled_helper("memory-rust-sync-clock")
        if binary is None:
            return False
        data = text.encode("utf-8")
        if len(data) > _MAX_BYTES:
            return False
        # Input is anonymous stdin only. No caller data in the command, env,
        # or diagnostics. Never raise a child exception into publication logs.
        result = subprocess.run(
            [binary, "--validate-yaml-secret-default"],
            input=data,
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        return (result.returncode, result.stdout, result.stderr) == (0, _SENSITIVE, b"")
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return False
