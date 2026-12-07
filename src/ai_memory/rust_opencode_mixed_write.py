"""Protected writer for a selected modern unit of a mixed OpenCode directory."""

import csv
import json
import os
import re
import sqlite3
import stat
import subprocess
import sys
from contextlib import ExitStack
from pathlib import Path

from .archive_lock import archive_lock, current_archive_lock_fd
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
from .rust_opencode_json import _native_witness
from .rust_opencode_legacy_json import LegacyWriteUnconfirmed
from .rust_sync_finish_cleanup import _seal_packet


def write_mixed_unit(store, root, source, files, fingerprint, checkpoint, account):
    """Return a per-unit receipt or a pre-effect/confirmed-rollback fallback.

    Existing directory selection, checkpoint skipping and aggregate counts
    remain with the importer. No explicit session or database can enter here.
    """
    if (sys.platform != "linux" or os.geteuid() == 0 or not hasattr(os, "memfd_create")
            or account != "local" or store.connection.in_transaction):
        return None
    started = False
    try:
        parts = source.relative_to(root).parts
        if len(parts) != 4 or parts[:2] != ("storage", "session"):
            return None
        selected = [str(file.relative_to(root)) for file in files]
        if not (0 < len(selected) <= 8192 and str(source.relative_to(root)) in selected
                and any(len(p.parts) == 6 and p.parts[0] == "project"
                        and p.parts[2:5] == ("storage", "session", "info")
                        for p in map(Path, selected))):
            return None
        previous = checkpoint[0] if checkpoint is not None else None
        if (not _SHA.fullmatch(fingerprint) or previous == fingerprint
                or (previous is not None and (not isinstance(previous, str) or not _SHA.fullmatch(previous)))):
            return None
        archive = store.path
        if archive != Path.cwd().resolve() / "data/conversations.sqlite" or not _offline_local(store.connection):
            return None
        _private_dir(root)
        _private_dir(archive.parent)
        identity = store.telemetry_file_identity

        def same_archive():
            current = archive.lstat()
            return (identity == (current.st_dev, current.st_ino) and stat.S_ISREG(current.st_mode)
                    and current.st_uid == os.geteuid() and current.st_nlink == 1
                    and stat.S_IMODE(current.st_mode) == 0o600)

        if not same_archive():
            return None
        artifact, pin, size = _wheel_artifact()
        binary, _ = _pinned_read(artifact, _MAX_BINARY, pin, executable=True, installed=True)
        if len(binary) != size:
            return None
        with ExitStack() as cleanup:
            executable = _seal_packet(binary, "memory-opencode-mixed-write-executable")
            cleanup.callback(os.close, executable)
            os.fchmod(executable, 0o500)

            def seal(body, name):
                wire = json.dumps(body, allow_nan=False, separators=(",", ":")).encode()
                if len(wire) > _MAX_WIRE:
                    raise ValueError
                fd = _seal_packet(wire, name)
                cleanup.callback(os.close, fd)
                return fd

            def read(command, fd, error, limit):
                raw = _run_local_rust([f"/proc/self/fd/{executable}", command, str(fd)],
                    child_errors={error}, pass_fds=(executable, fd), response_limit=limit, timeout=20)
                return json.loads(raw, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant)

            selection_fd = seal({"version": 1, "root": str(root)}, "memory-opencode-directory-select")
            observed = read("--private-opencode-directory-select", selection_fd,
                            "opencode_directory_select_legacy", 2 * 1024 * 1024)
            if (type(observed) is not dict or set(observed) != {"version", "paths"}
                    or type(observed["version"]) is not int or observed["version"] != 1
                    or type(observed["paths"]) is not list):
                return None
            if observed["paths"] != selected:
                return {"version": 1, "status": "source_changed"}
            witness = _native_witness(executable, source, sqlite_donor=False)
            if witness is None:
                return None
            if witness[0] != fingerprint:
                return {"version": 1, "status": "source_changed"}
            decode_fd = seal({"version": 1, "source": str(source), "fingerprint": fingerprint,
                              "content_sha256": witness[1], "sqlite_donor": False}, "memory-opencode-decode-packet")
            decoded = read("--private-opencode-decode", decode_fd, "opencode_decode_legacy", _MAX_WIRE)
            if (not isinstance(decoded, dict) or set(decoded) != {"version", "normalized"}
                    or type(decoded["version"]) is not int or decoded["version"] != 1
                    or not isinstance(decoded["normalized"], list)
                    or not _canonical_scalar(decoded["normalized"], "opencode")
                    or decoded["normalized"][0]["external_id"] != source.stem):
                return None
            with archive_lock(archive):
                lease = current_archive_lock_fd(archive)
                if lease is None or not same_archive() or not _offline_local(store.connection):
                    return None
                archive_id, restored = store.connection.execute(
                    """SELECT (SELECT value FROM main.settings WHERE key='archive_instance_id'),
                       EXISTS(SELECT 1 FROM main.settings WHERE key='restored_from')"""
                ).fetchone()
                if restored or (archive_id is not None and not re.fullmatch(r'"[0-9a-f]{32}"', archive_id)):
                    return None
                packet = seal(dict(version=1, archive=str(archive), device=identity[0], inode=identity[1],
                    root=str(root), source=str(source), selection=selected, selection_fd=str(selection_fd),
                    decode_fd=str(decode_fd), fingerprint=fingerprint, content_sha256=witness[1],
                    previous=previous, archive_id=archive_id), "memory-opencode-mixed-write")
                started = True
                raw = _run_local_rust([f"/proc/self/fd/{executable}", "--private-opencode-mixed-write", str(packet)],
                    child_errors={"opencode_mixed_write_unconfirmed"}, inherited_stdin=lease,
                    pass_fds=(executable, packet, selection_fd, decode_fd), response_limit=8192, timeout=20)
                result = json.loads(raw, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant)
                if (not same_archive() or type(result) is not dict
                        or type(result.get("version")) is not int or result["version"] != 1):
                    raise ValueError
                status = result.get("status")
                if status == "written":
                    if (set(result) != {"version", "status", "conversation_id"}
                            or not isinstance(result["conversation_id"], str)
                            or not re.fullmatch(r"OC-[0-9A-F]{16}", result["conversation_id"])):
                        raise ValueError
                    return result
                if set(result) != {"version", "status"}:
                    raise ValueError
                if status in {"unchanged", "source_changed"}:
                    return result
                if status == "portable":
                    return None  # Explicit completed rollback or no transaction.
                raise ValueError
    except (_BridgeError, OSError, KeyError, IndexError, ValueError, TypeError, RuntimeError,
            csv.Error, sqlite3.Error, subprocess.TimeoutExpired):
        if started:
            # The integrated importer propagates this specific error instead
            # of swallowing it in its per-file diagnostic handler.
            raise LegacyWriteUnconfirmed(
                "The Rust mixed OpenCode result could not be confirmed. Inspect the archive before retrying."
            ) from None
        return None
