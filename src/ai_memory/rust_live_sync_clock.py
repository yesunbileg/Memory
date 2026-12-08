"""Launch the wheel's read-only Rust scheduler, never a PATH or archive executable."""

import math
import os
import sqlite3
import stat
import subprocess
from pathlib import Path

from .outbound_policy import OUTBOUND_POLICY

_UNAVAILABLE = (False, None)


def _binary() -> Path:
    return Path(__file__).with_name("memory-rust-sync-clock")


def _identity(path):
    info = path.stat(follow_symlinks=False)
    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
        raise ValueError
    return info.st_dev, info.st_ino


def _change_stamp(store, identity, binary):
    # data_version observes other writers; total_changes covers commits
    # made through this same Store. Do not use a cached answer after an
    # editable install replaces the bundled clock at the same path.
    helper = binary.stat()
    return (
        identity,
        binary,
        (helper.st_dev, helper.st_ino, helper.st_size, helper.st_ctime_ns),
        store.connection.execute("PRAGMA main.data_version").fetchone()[0],
        store.connection.total_changes,
    )


def _read_clock(path: Path, identity, mode: str) -> bytes | None:
    binary = _binary()
    if identity is None or not binary.is_file():
        return None
    try:
        if _identity(path) != identity:
            return None
        result = subprocess.run(
            [binary, path, str(OUTBOUND_POLICY), mode],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        if not result.returncode and not result.stderr and _identity(path) == identity:
            return result.stdout
    except (OSError, ValueError, subprocess.TimeoutExpired):
        pass
    return None


def read_auto_due(path: Path, identity) -> tuple[bool, float | None]:
    """A native clock for a verified file identity, from committed rows only."""
    raw = _read_clock(path, identity, "auto")
    if raw == b"idle\n":
        return True, None
    if raw and raw.startswith(b"due ") and raw.endswith(b"\n"):
        try:
            due = float(raw[4:-1])
        except ValueError:
            return _UNAVAILABLE
        if math.isfinite(due) and due >= 0:
            return True, due
    return _UNAVAILABLE


def needs_local_preparation(store) -> bool:
    """Skip local rebuilding only on a current, explicit native no-work answer."""
    if store.connection.in_transaction:
        return True
    binary = _binary()
    identity = getattr(store, "telemetry_file_identity", None)
    if identity is None or not binary.is_file():
        return True
    try:
        stamp = _change_stamp(store, identity, binary)
        # A competing commit or replacement after the child read must not
        # suppress preparation based on the old snapshot.
        return (
            _read_clock(store.path, identity, "prepare") != b"unchanged\n"
            or _change_stamp(store, identity, binary) != stamp
            or _identity(store.path) != identity
        )
    except (OSError, ValueError, sqlite3.Error):
        return True


def live_auto_due(store) -> tuple[bool, float | None]:
    """Use committed local facts from one native read, or keep the Python clock."""
    if store.connection.in_transaction:
        return _UNAVAILABLE
    binary = _binary()
    identity = getattr(store, "telemetry_file_identity", None)
    if identity is None or not binary.is_file():
        return _UNAVAILABLE
    try:
        before = _identity(store.path)
        if before != identity:
            return _UNAVAILABLE
        stamp = _change_stamp(store, before, binary)
        cached = getattr(store, "_native_sync_clock", None)
        if cached is not None and cached[0] == stamp:
            if _identity(store.path) != before:
                return _UNAVAILABLE
            return True, cached[1]
        available, due = read_auto_due(store.path, before)
        if not available:
            return _UNAVAILABLE
        # The open Store's counters don't change when its path is replaced.
        # Ensure the clock still belongs to that path after reading the stamp.
        if _change_stamp(store, before, binary) != stamp or _identity(store.path) != before:
            return _UNAVAILABLE
        store._native_sync_clock = (stamp, due)
        return True, due
    except (OSError, ValueError, sqlite3.Error):
        pass
    return _UNAVAILABLE
