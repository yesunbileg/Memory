"""Find native executables supplied by this installed package, never by PATH."""

import os
import stat
import sys
from pathlib import Path

_HELPERS = frozenset(
    {
        "memory-rust-cli",
        "memory-rust-docs",
        "memory-rust-sync-clock",
        "memory-rust-mcp",
        "memory-rust-terminal",
        "memory-rust-native-discovery",
        "memory-rust-notebooklm",
    }
)


def bundled_helper(name: str) -> Path | None:
    """Return the installed package's executable; reject an invalid present copy."""
    if name not in _HELPERS:
        raise ValueError("Unknown bundled Memory helper.")
    if sys.platform != "linux" or os.uname().machine != "x86_64":
        return None
    path = Path(__file__).resolve().with_name(name)
    try:
        record = path.lstat()
    except FileNotFoundError:
        return None
    except OSError:
        raise ValueError("Bundled Memory helper unavailable.") from None
    if (
        not stat.S_ISREG(record.st_mode)
        or record.st_uid not in {0, os.geteuid()}
        or record.st_mode & 0o6022
        or not os.access(path, os.X_OK)
    ):
        raise ValueError("Bundled Memory helper unavailable.")
    return path
