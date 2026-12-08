"""Ordinary CLI status, using the bundled reader within a retained WAL lease."""

import json
import os
import subprocess

from ._native_helpers import bundled_helper
from .diagnostics import PublicInputError
from .entrypoint import _STATUS_SCOPE_UNPORTED

_SHOW_SCOPE_UNPORTED = b'{"error":{"code":"native_show_scope_unported"}}\n'


def _read(store, args, unavailable, unsupported, limit):
    try:
        executable = bundled_helper("memory-rust-cli")
    except ValueError:
        raise PublicInputError(unavailable) from None
    db = store.connection
    if executable is None or db.in_transaction:
        return None
    version = db.execute("PRAGMA data_version").fetchone()[0]
    with store.read_snapshot():
        db.execute("SELECT 1 FROM sqlite_schema LIMIT 1").fetchone()
        try:
            result = subprocess.run(
                [executable, args[0], store.path, *args[1:]],
                env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
                stdin=subprocess.DEVNULL,
                capture_output=True,
                check=False,
                timeout=3,
            )
        except (OSError, subprocess.TimeoutExpired):
            raise PublicInputError(unavailable) from None
    if db.execute("PRAGMA data_version").fetchone()[0] != version:
        raise PublicInputError("Archive changed during the read; retry the command")
    if (result.returncode, result.stdout, result.stderr) == (1, unsupported, b""):
        return None
    if result.returncode or result.stderr or not 0 < len(result.stdout) <= limit:
        raise PublicInputError(unavailable)
    try:
        report = json.loads(result.stdout)
    except (UnicodeError, ValueError):
        raise PublicInputError(unavailable) from None
    if type(report) is not dict:
        raise PublicInputError(unavailable)
    return report


def native_status(store):
    """Return a complete Rust status report, or None for an unsupported scope."""
    unavailable = "The bundled native reader could not complete archive status"
    report = _read(store, ["--owner-status"], unavailable, _STATUS_SCOPE_UNPORTED, 1_048_576)
    if report is not None and type(report.get("conversations")) is not int:
        raise PublicInputError(unavailable)
    return report


def native_show(store, conversation_id):
    """Read a complete bounded conversation, never a prefix of its transcript."""
    unavailable = "The bundled native reader could not complete the conversation read"
    report = _read(
        store, ["--owner-show", conversation_id], unavailable, _SHOW_SCOPE_UNPORTED, 16_777_216
    )
    if report is not None and (
        report.get("id") != conversation_id or type(report.get("messages")) is not list
    ):
        raise PublicInputError(unavailable)
    return report


def native_auto_status(store):
    """Ordinary status-only command; never enables or starts the automatic worker."""
    unavailable = "The bundled native reader could not read automatic sync status"
    report = _read(store, ["--owner-auto-status"], unavailable, b"", 4096)
    if report is not None and (
        report.keys() != {"automatic_publication", "notebook_configured"}
        or any(type(flag) is not bool for flag in report.values())
    ):
        raise PublicInputError(unavailable)
    return report
