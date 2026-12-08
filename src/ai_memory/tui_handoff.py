"""Read one sealed native prompt handoff, never terminal text from argv."""

import hashlib
import json
import os
import re
import sqlite3
import stat
import sys
from contextlib import closing
from pathlib import Path

from .rust_catalog import _invalid_constant, _unique_keys
from .rust_prompt_sync import _guard_settings, _identity

_INPUT_LIMIT = 32_768
_EXPECTED = {"version", "path", "dev", "ino", "instance", "binding", "input"}
_UNBOUND = ("notebook_id", "storage_path", "notebook_identity", "notebook_login_profile",
            "docs_web_session", "tui_auto_sync", "cold_archive_plan")


def _setup_input(value):
    if type(value) is not dict or value.keys() != {"setup", "settings"}:
        return False
    fields = value["setup"]
    limits = {"mode": 6, "value": 512, "profile": 256, "account": 256}
    return (
        type(fields) is dict and fields.keys() == limits.keys()
        and fields["mode"] in ("create", "attach")
        and all(type(text) is str and len(text) <= limits[key]
                and not any(c in "\x00\r\n" for c in text) for key, text in fields.items())
        and type(value["settings"]) is str and re.fullmatch(r"[0-9a-f]{64}", value["settings"])
    )


def setup_settings_fingerprint(db):
    rows = db.execute(
        """SELECT key, CASE WHEN key='receipt_key' THEN NULL
                  WHEN typeof(value)='text' AND length(CAST(value AS BLOB))<=4096
                  THEN value END FROM main.settings ORDER BY key LIMIT 17"""
    ).fetchall()
    raw = json.dumps([tuple(row) for row in rows], ensure_ascii=False, separators=(",", ":"))
    return hashlib.sha256(raw.encode()).hexdigest()


def read_handoff(raw_fd: str, path: str):
    if sys.platform != "linux" or not raw_fd.isascii() or not raw_fd.isdecimal() or len(raw_fd) > 10:
        raise ValueError("Invalid installed TUI handoff")
    fd = int(raw_fd)
    if not 3 <= fd <= 2**31 - 1:
        raise ValueError("Invalid installed TUI handoff")
    import fcntl

    # Linux UAPI values, as used by rust_runtime_trust. Some CPython builds
    # omit these names even when the kernel implements the seal operations.
    seals = (
        getattr(fcntl, "F_SEAL_SEAL", 1)
        | getattr(fcntl, "F_SEAL_SHRINK", 2)
        | getattr(fcntl, "F_SEAL_GROW", 4)
        | getattr(fcntl, "F_SEAL_WRITE", 8)
    )
    with os.fdopen(fd, "rb") as stream:
        if (
            os.readlink(f"/proc/self/fd/{fd}") != "/memfd:memory-tui-handoff (deleted)"
            or fcntl.fcntl(fd, getattr(fcntl, "F_GET_SEALS", 1034)) & seals != seals
        ):
            raise ValueError("Invalid installed TUI handoff")
        # Size is immutable only after the kernel has verified the seals.
        info = os.fstat(fd)
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != os.geteuid()
            or not 0 < info.st_size <= _INPUT_LIMIT
        ):
            raise ValueError("Invalid installed TUI handoff")
        stream.seek(0)
        data = json.loads(
            stream.read(_INPUT_LIMIT + 1), object_pairs_hook=_unique_keys,
            parse_constant=_invalid_constant,
        )
    if (
        type(data) is not dict or data.keys() != _EXPECTED
        or type(data["version"]) is not int or data["version"] not in (1, 2)
        or (data["version"] == 2 and data["binding"] is not None)
        or type(data["path"]) is not str or data["path"] != path
        or any(type(data[key]) is not int or not 0 < data[key] < 2**64 for key in ("dev", "ino"))
        or type(data["instance"]) is not str or not re.fullmatch(r"[0-9a-f]{32}", data["instance"])
        or (data["binding"] is not None and (
            type(data["binding"]) is not str or not re.fullmatch(r"[0-9a-f]{64}", data["binding"])
        ))
        or (not _setup_input(data["input"]) and not (
            type(data["input"]) is str and len(data["input"]) <= 4000
            and not any(char in "\x00\r\n" for char in data["input"])
        ))
    ):
        raise ValueError("Invalid installed TUI handoff")
    guard_handoff(Path(path), data)
    return data


def guard_handoff(path: Path, ticket: dict) -> None:
    if path != Path(ticket["path"]):
        raise ValueError("Native prompt archive changed")
    _identity(path, ticket)
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=1)) as db:
        db.execute("PRAGMA query_only=ON")
        db.execute("PRAGMA trusted_schema=OFF")
        db.execute("BEGIN")
        if type(ticket.get("input")) is dict and (
            ticket["binding"] is not None
            or setup_settings_fingerprint(db) != ticket["input"]["settings"]
        ):
            raise ValueError("Native setup configuration changed")
        if ticket["binding"] is not None:
            _guard_settings(db, ticket)
        else:
            instance = db.execute(
                "SELECT value FROM main.settings WHERE key='archive_instance_id'"
            ).fetchone()
            if instance is None or json.loads(instance[0]) != ticket["instance"]:
                raise ValueError("Native prompt archive changed")
            args = ",".join("?" for _ in _UNBOUND)
            version2 = ticket.get("version") == 2
            if version2 and db.execute(
                "SELECT value FROM main.settings WHERE key='tui_auto_sync'"
            ).fetchone() != ("true",):
                raise ValueError("Native prompt configuration changed")
            if db.execute(
                f"SELECT 1 FROM main.settings WHERE key IN ({args}) "
                "AND NOT (? AND key='tui_auto_sync' AND value='true') "
                "AND value NOT IN ('null','false','\"\"','{}') LIMIT 1", (*_UNBOUND, version2)
            ).fetchone():
                raise ValueError("Native prompt configuration changed")
    _identity(path, ticket)
