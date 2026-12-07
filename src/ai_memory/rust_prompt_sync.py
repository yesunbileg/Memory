"""Private installed Rust prompt worker; reuses the ordinary CLI sync engine."""
from __future__ import annotations

import hashlib
import json
import os
import re
import sqlite3
import stat
import sys
from contextlib import closing
from pathlib import Path


def _identity(path, packet):
    info = path.lstat()
    parent = path.parent.lstat()
    if (
        not path.is_absolute() or path.resolve(strict=True) != path
        or not stat.S_ISREG(info.st_mode) or info.st_nlink != 1
        or info.st_uid != os.geteuid() or info.st_mode & 0o077
        or not stat.S_ISDIR(parent.st_mode) or parent.st_uid != os.geteuid()
        or parent.st_mode & 0o022
        or (info.st_dev, info.st_ino) != (packet["dev"], packet["ino"])
    ):
        raise ValueError("Native prompt archive changed or unavailable")


def _guard_settings(conn, packet):
    rows = dict(conn.execute(
        "SELECT key,value FROM main.settings WHERE key IN "
        "('archive_instance_id','notebook_id','storage_path','notebook_identity',"
        "'notebook_login_profile','docs_web_session','tui_auto_sync','cold_archive_plan') "
        "ORDER BY key"
    ))
    digest = hashlib.sha256()
    for key, value in rows.items():
        if key == "archive_instance_id":
            continue
        if type(value) is not str or "\0" in value or len(value.encode("utf-8")) > 65_536:
            raise ValueError("Native prompt manual sync scope unavailable")
        digest.update(key.encode("utf-8") + b"\0" + value.encode("utf-8") + b"\0")
    if packet["binding"] != digest.hexdigest():
        raise ValueError("Native prompt binding changed")
    values = {key: json.loads(value) for key, value in rows.items()}
    notebook = values.get("notebook_id")
    if (
        values.get("archive_instance_id") != packet["instance"]
        or not isinstance(notebook, str) or not notebook
        or values.get("docs_web_session") not in (None, False, "", {})
        or values.get("tui_auto_sync") not in (None, False, "", {})
        or values.get("cold_archive_plan") not in (None, False, "", {})
    ):
        raise ValueError("Native prompt manual sync scope unavailable")


def guard_store(store, packet):
    """Called inside sync_archive's existing cooperative archive lock."""
    path = Path(packet["path"])
    if store.path != path or store.telemetry_file_identity != (packet["dev"], packet["ino"]):
        raise ValueError("Native prompt archive changed")
    _identity(path, packet)
    _guard_settings(store.connection, packet)
    _identity(path, packet)


def worker_main() -> int:
    from .rust_catalog import _unique_keys

    if not stat.S_ISFIFO(os.fstat(0).st_mode):
        return 2
    try:
        raw = sys.stdin.buffer.read(4097)
        if not 1 <= len(raw) <= 4096:
            return 2
        packet = json.loads(raw.decode("utf-8"), object_pairs_hook=_unique_keys)
        if (
            type(packet) is not dict
            or packet.keys() != {"version", "path", "dev", "ino", "instance", "binding"}
            or type(packet["version"]) is not int or packet["version"] != 1
            or any(type(packet[k]) is not int or not 0 < packet[k] < 2**64 for k in ("dev", "ino"))
            or not isinstance(packet["path"], str) or not 1 <= len(packet["path"]) <= 1024
            or "\0" in packet["path"]
            or not isinstance(packet["binding"], str) or not re.fullmatch(r"[a-f0-9]{64}", packet["binding"])
            or not isinstance(packet["instance"], str) or not re.fullmatch(r"[a-f0-9]{32}", packet["instance"])
        ):
            return 2
        path = Path(packet["path"])
        _identity(path, packet)
        # Refuse stale donor/identity before Store's constructor. The ordinary
        # engine repeats this check inside its existing publication lock.
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=1)) as conn:
            conn.execute("PRAGMA query_only=ON")
            conn.execute("PRAGMA trusted_schema=OFF")
            _guard_settings(conn, packet)
        _identity(path, packet)
        from .cli import main

        # No new provider, transport, endpoint, or retry. CLI owns status and
        # failure semantics. Rust renders the established lock-fenced sidecar.
        return main(["--db", str(path), "sync"], expected_prompt_archive=packet) or 0
    except KeyboardInterrupt:
        return 130
    except (OSError, ValueError, RuntimeError, sqlite3.Error, RecursionError):
        return 2
