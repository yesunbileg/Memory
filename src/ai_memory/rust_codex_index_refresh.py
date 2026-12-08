"""Wheel-owned metadata refresh for a selected, unchanged indexed Codex child."""

import csv
import json
import os
import re
import sqlite3
import stat
import sys
from contextlib import ExitStack
from pathlib import Path

from .archive_lock import archive_lock, current_archive_lock_fd
from .diagnostics import PublicInputError
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_codex_first import (
    _ENV,
    _MAX_BINARY,
    _MAX_WIRE,
    _UNCONFIRMED,
    _pinned_read,
    _reply,
    _private_dir,
    _scoped_local_hint,
    _wheel_artifact,
)
from .rust_sync_finish_cleanup import _seal_packet


def refresh_indexed_child(
    store, root, source, account, external_id, index, fingerprint, known_ids, *, append_from=None,
):
    """Return (handled, conversation ID); never replay a dispatched uncertain write."""
    started = False
    try:
        if (
            sys.platform != "linux" or os.geteuid() == 0 or account != "local"
            or any(os.environ.get(key) is not None for key in _ENV)
            or not hasattr(os, "memfd_create")
            or store.connection.in_transaction or source.parent != root
            or source.suffix != ".jsonl"
            or any(p.name.startswith(".") or p.name in {"sessions", "archived_sessions"}
                   for p in (source, *source.parents))
            or not isinstance(external_id, str) or not external_id
            or set(index) != {"title", "model"}
            or not all(isinstance(index[k], str) and index[k] for k in ("title", "model"))
            or json.loads(known_ids) != [external_id]
        ):
            return False, None
        archive = store.path
        if archive != Path.cwd().resolve() / "data/conversations.sqlite":
            return False, None
        _private_dir(archive.parent)
        _private_dir(root)
        actual = archive.lstat()
        identity = store.telemetry_file_identity
        if (
            identity != (actual.st_dev, actual.st_ino)
            or not stat.S_ISREG(actual.st_mode) or actual.st_uid != os.geteuid()
            or actual.st_nlink != 1 or stat.S_IMODE(actual.st_mode) != 0o600
        ):
            return False, None
        with archive_lock(archive), ExitStack() as cleanup:
            lease = current_archive_lock_fd(archive)
            if lease is None or not _scoped_local_hint(store.connection):
                return False, None
            archive_id, restored = store.connection.execute(
                """SELECT (SELECT value FROM main.settings WHERE key='archive_instance_id'),
                   EXISTS(SELECT 1 FROM main.settings WHERE key='restored_from')"""
            ).fetchone()
            if restored or (
                archive_id is not None and not re.fullmatch(r'"[0-9a-f]{32}"', archive_id)
            ):
                return False, None
            artifact, pin, size = _wheel_artifact()
            binary, _ = _pinned_read(artifact, _MAX_BINARY, pin, executable=True, installed=True)
            if len(binary) != size:
                return False, None
            executable = _seal_packet(binary, "memory-codex-first-executable")
            cleanup.callback(os.close, executable)
            os.fchmod(executable, 0o500)
            wire = json.dumps({
                "kind": "indexed-directory-append" if append_from is not None
                else "indexed-directory-refresh",
                "version": 1,
                **({"append_from": append_from} if append_from is not None else {}),
                "archive": str(archive), "device": identity[0], "inode": identity[1],
                "archive_id": archive_id,
                "root": str(root), "source": str(source), "external_id": external_id,
                "fingerprint": fingerprint, "known_ids": known_ids,
                "title": index["title"], "model": index["model"],
            }, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode()
            if len(wire) > _MAX_WIRE:
                return False, None
            packet = _seal_packet(wire, "memory-codex-first-packet")
            cleanup.callback(os.close, packet)
            started = True
            raw = _run_local_rust(
                [f"/proc/self/fd/{executable}", "--private-codex-first", str(packet)],
                child_errors={"codex_scope_refused", "codex_commit_unconfirmed"},
                inherited_stdin=lease, pass_fds=(executable, packet),
                response_limit=1024, timeout=20,
            )
            reply = json.loads(raw, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant)
            if not isinstance(reply, dict) or type(reply.get("version")) is not int:
                raise ValueError
            actual = archive.lstat()
            if (actual.st_dev, actual.st_ino) != identity:
                raise ValueError
            if append_from is not None:
                if reply == {"version": 1, "indexed_append": "portable"}:
                    return False, None
                if set(reply) != {"version", "indexed_append", "result"} or reply[
                    "indexed_append"
                ] != "complete":
                    raise ValueError
                verified = _reply(json.dumps({"version": 1, "result": reply["result"]}).encode())
                from .store import digest
                cid = "CX-" + digest(["codex", account, external_id])[:16].upper()
                if verified["conversation_ids"] != [cid] or verified["unchanged"]:
                    raise ValueError
                return True, cid
            # Only this explicit native pre-write refusal permits compatibility.
            if reply == {"version": 1, "indexed_refresh": "portable"}:
                return False, None
            from .store import digest
            cid = "CX-" + digest(["codex", account, external_id])[:16].upper()
            if reply not in (
                {"version": 1, "indexed_refresh": "complete", "conversation_id": cid},
                {"version": 1, "indexed_refresh": "complete", "conversation_id": None},
            ):
                raise ValueError
            return True, reply["conversation_id"]
    except (OSError, ValueError, TypeError, RuntimeError, KeyError, sqlite3.Error,
            csv.Error, _BridgeError):
        if started:
            raise PublicInputError(_UNCONFIRMED) from None
        return False, None
