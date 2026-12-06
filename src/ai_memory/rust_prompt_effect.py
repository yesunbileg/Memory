"""Private fixed-width-in-scope effect worker; never owns an interactive terminal."""

from __future__ import annotations

import json
import os
import re
import stat
import sys
from pathlib import Path


def _apply(packet: dict) -> bool:
    from ._mem_backend import Backend, BackendError

    path = Path(packet["path"])
    expected = packet["dev"], packet["ino"]

    def matches(info):
        return (
            stat.S_ISREG(info.st_mode)
            and info.st_uid == os.geteuid()
            and info.st_nlink == 1
            and not info.st_mode & 0o077
            and (info.st_dev, info.st_ino) == expected
        )

    opened = None
    try:
        if not path.is_absolute() or path.resolve(strict=True) != path:
            return False
        parent = path.parent.lstat()
        if (
            not stat.S_ISDIR(parent.st_mode)
            or parent.st_uid != os.geteuid()
            or parent.st_mode & 0o077
        ):
            return False
        opened = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK)
        if not matches(os.fstat(opened)) or not matches(path.lstat()):
            return False
        backend = Backend(path)
        with backend._archive(writable=True) as (conn, _):
            view = backend._view(conn)
            if (
                view.get_setting("archive_instance_id") != packet["instance"]
                or conn.execute(
                    """SELECT EXISTS(SELECT 1 FROM main.settings
                       WHERE key IN ('notebook_id','storage_path','docs_web_session',
                                     'notebook_identity','tui_auto_sync')
                       AND value NOT IN ('null','false','""','{}'))"""
                ).fetchone()[0]
                or not matches(os.fstat(opened))
                or not matches(path.lstat())
            ):
                return False
            conn.execute("SELECT id FROM conversations LIMIT 0")
            # Use the same established setting method within this reservation:
            # no Store constructor, implicit migration, provider, or job.
            view.set_setting("tui_auto_sync", False)
            return matches(path.lstat())
    except (BackendError, OSError, ValueError):
        return False
    finally:
        if opened is not None:
            os.close(opened)


def worker_main() -> int:
    from .rust_catalog import _unique_keys

    if not all(stat.S_ISFIFO(os.fstat(fd).st_mode) for fd in (0, 1)):
        return 2
    try:
        data = sys.stdin.buffer.read(4097)
        if not 1 <= len(data) <= 4096:
            return 2
        packet = json.loads(data.decode("utf-8"), object_pairs_hook=_unique_keys)
        if (
            type(packet) is not dict
            or packet.keys() != {"version", "action", "request", "path", "dev", "ino", "instance"}
            or type(packet["version"]) is not int
            or packet["version"] != 1
            or packet["action"] != "auto_off"
            or any(
                type(packet[k]) is not int or not 1 <= packet[k] < 2**64
                for k in ("request", "dev", "ino")
            )
            or type(packet["path"]) is not str
            or not 1 <= len(packet["path"]) <= 1024
            or "\0" in packet["path"]
            or type(packet["instance"]) is not str
            or not re.fullmatch("[a-f0-9]{32}", packet["instance"])
        ):
            return 2
        applied = _apply(packet)
        print(json.dumps({"version": 1, "request": packet["request"], "applied": applied}))
        return 0
    except (OSError, ValueError, RuntimeError, RecursionError):
        return 2
