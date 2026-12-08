"""Read-only native decoder for selected legacy directory units, not a writer."""

import csv
import json
import os
import re
import sqlite3
import stat
import subprocess
import sys
from pathlib import Path

from .archive_lock import archive_lock, current_archive_lock_fd
from .diagnostics import PublicInputError
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_codex_first import (
    _MAX_BINARY,
    _MAX_WIRE,
    _SHA,
    _canonical_scalar,
    _offline_local,
    _pinned_read,
    _private_dir,
    _wheel_artifact,
)
from .rust_sync_finish_cleanup import _seal_packet


def _same_private_archive(archive, identity):
    current = archive.lstat()
    return (
        identity == (current.st_dev, current.st_ino)
        and stat.S_ISREG(current.st_mode)
        and current.st_uid == os.geteuid()
        and current.st_nlink == 1
        and stat.S_IMODE(current.st_mode) == 0o600
    )


class LegacyWriteUnconfirmed(PublicInputError):
    """Never run a second writer when the native commit is uncertain."""


class LegacyJsonDecoder:
    """Pin lazily once per ordinary collection; no archive or provider handle."""

    def __init__(self):
        self._attempted = False
        self._executable = None

    def __enter__(self):
        return self

    def __exit__(self, *_):
        if self._executable is not None:
            os.close(self._executable)
            self._executable = None

    def _open(self):
        if self._attempted:
            return self._executable
        self._attempted = True
        if sys.platform != "linux" or os.geteuid() == 0 or not hasattr(os, "memfd_create"):
            return None
        try:
            artifact, pin, size = _wheel_artifact()
            binary, _ = _pinned_read(artifact, _MAX_BINARY, pin, executable=True, installed=True)
            if len(binary) != size:
                return None
            fd = _seal_packet(binary, "memory-opencode-legacy-json-executable")
            try:
                os.fchmod(fd, 0o500)
            except BaseException:
                os.close(fd)
                raise
            self._executable = fd
        except (OSError, ValueError, RuntimeError, csv.Error):
            return None
        return self._executable

    def __call__(self, root, source, fingerprint, account):
        # The existing importer owns directory enumeration, precedence and
        # per-file checkpoint identity. Never select explicit or SQLite units.
        relative = source.relative_to(root).parts
        if (account != "local" or len(relative) != 6 or relative[0] != "project"
                or relative[2:5] != ("storage", "session", "info")
                or not source.name.startswith("ses_") or source.suffix != ".json"):
            return None
        executable = self._open()
        if executable is None:
            return None
        try:
            request = json.dumps({"version": 31, "source": str(source),
                                  "fingerprint": fingerprint}, allow_nan=False).encode()
            sealed = _seal_packet(request, "memory-opencode-decode-packet")
            try:
                response = _run_local_rust(
                    [f"/proc/self/fd/{executable}", "--private-opencode-decode", str(sealed)],
                    child_errors={"opencode_decode_legacy"}, pass_fds=(executable, sealed),
                    response_limit=_MAX_WIRE, timeout=20,
                )
            finally:
                os.close(sealed)
            reply = json.loads(response, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant)
            if (not isinstance(reply, dict) or set(reply) != {"version", "fingerprint", "content_sha256", "normalized"}
                    or type(reply["version"]) is not int or reply["version"] != 31
                    or reply["fingerprint"] != fingerprint
                    or not isinstance(reply["content_sha256"], str)
                    or not _SHA.fullmatch(reply["content_sha256"])):
                return None
            records = reply["normalized"]
            if not isinstance(records, list) or len(records) != 1:
                return None
            record = records[0]
            if (not isinstance(record, dict) or record.get("platform") != "opencode"
                    or record.get("account") != account or record.get("external_id") != source.stem
                    or not isinstance(record.get("messages"), list) or not record["messages"]):
                return None
            return records, reply["content_sha256"]
        except (_BridgeError, OSError, ValueError, RuntimeError, subprocess.TimeoutExpired):
            # This worker has no archive FD/path. Fallback is pre-effect only.
            return None

    def write(self, store, root, source, fingerprint, checkpoint, capture):
        """One selected ordinary unit; the Rust owner reconstructs the key and rows."""
        records, content_sha256 = capture
        started = False
        try:
            archive = store.path
            if (self._executable is None or store.connection.in_transaction
                    or archive != Path.cwd().resolve() / "data/conversations.sqlite"
                    or not _canonical_scalar(records, "opencode")
                    or not _offline_local(store.connection)):
                return None
            # The existing decoder remains usable on mixed layouts, but the
            # native writer only owns a closed ordinary legacy directory.
            if any(p.exists() or p.is_symlink() for p in (root / "storage", root / "opencode.db")):
                return None
            _private_dir(root)
            _private_dir(archive.parent)
            previous = checkpoint[0] if checkpoint is not None else None
            if previous is not None and (not isinstance(previous, str) or not _SHA.fullmatch(previous)):
                return None
            if previous == fingerprint:
                return None
            identity = store.telemetry_file_identity

            if not _same_private_archive(archive, identity):
                return None
            with archive_lock(archive):
                lease = current_archive_lock_fd(archive)
                if lease is None or not _same_private_archive(archive, identity) or not _offline_local(store.connection):
                    return None
                archive_id, restored = store.connection.execute(
                    """SELECT (SELECT value FROM main.settings WHERE key='archive_instance_id'),
                       EXISTS(SELECT 1 FROM main.settings WHERE key='restored_from')"""
                ).fetchone()
                if restored or (archive_id is not None and not re.fullmatch(r'"[0-9a-f]{32}"', archive_id)):
                    return None
                packet = _seal_packet(json.dumps(dict(
                    version=32, archive=str(archive), device=identity[0], inode=identity[1],
                    root=str(root), source=str(source), fingerprint=fingerprint,
                    content_sha256=content_sha256, previous=previous, archive_id=archive_id,
                ), allow_nan=False, separators=(",", ":")).encode(), "memory-opencode-json-packet")
                try:
                    started = True
                    response = _run_local_rust(
                        [f"/proc/self/fd/{self._executable}", "--private-opencode-json", str(packet)],
                        child_errors={"opencode_scope_refused", "opencode_commit_unconfirmed"},
                        inherited_stdin=lease, pass_fds=(self._executable, packet),
                        response_limit=8192, timeout=20,
                    )
                finally:
                    os.close(packet)
                reply = json.loads(response, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant)
                if (not _same_private_archive(archive, identity) or not isinstance(reply, dict)
                        or type(reply.get("version")) is not int or reply["version"] != 32):
                    raise ValueError
                status = reply.get("status")
                if status == "written":
                    if (set(reply) != {"version", "status", "conversation_id"}
                            or not isinstance(reply["conversation_id"], str)
                            or not re.fullmatch(r"OC-[0-9A-F]{16}", reply["conversation_id"])):
                        raise ValueError
                    return reply
                if set(reply) != {"version", "status"}:
                    raise ValueError
                if status in {"unchanged", "source_changed", "parse"}:
                    return reply
                if status == "portable":
                    # Positive proof of a completed rollback, not a failed call.
                    return None
                raise ValueError
        except (_BridgeError, OSError, KeyError, ValueError, TypeError, RuntimeError,
                sqlite3.Error, subprocess.TimeoutExpired):
            if started:
                raise LegacyWriteUnconfirmed(
                    "The Rust legacy OpenCode result could not be confirmed. Inspect the archive before retrying."
                ) from None
            return None
