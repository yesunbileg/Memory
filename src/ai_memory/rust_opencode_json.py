"""Wheel-paired transactional writer for an explicit private OpenCode JSON graph."""

import csv
import hashlib
import json
import os
import re
import sqlite3
import stat
import subprocess
import sys
from contextlib import ExitStack
from datetime import datetime
from pathlib import Path

from .archive_lock import archive_lock, current_archive_lock_fd
from .configured_local_scope import configured_local_scope as _configured_local_scope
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
    _reply,
    _wheel_artifact,
)
from .rust_sync_finish_cleanup import _seal_packet

_MAX_FILES = 512
_REFUSED = "The Rust OpenCode JSON scope was refused; no fallback was attempted."
_UNCONFIRMED = (
    "The Rust OpenCode result could not be confirmed. Inspect the archive before retrying."
)


def _stem(path, prefix):
    match = re.fullmatch(rf"({prefix}[a-zA-Z0-9_-]{{1,124}})\.json", path.name)
    if not match:
        raise ValueError
    return match[1]


def _layout(source):
    project = source.parent
    session = project.parent
    storage = session.parent
    if session.name != "session" or storage.name != "storage":
        raise ValueError
    _private_dir(project)
    _private_dir(storage)
    return storage, _stem(source, "ses_")


def _children(path, prefix):
    try:
        path.lstat()
    except FileNotFoundError:
        return []
    _private_dir(path)
    result = []
    for entry in path.iterdir():
        _stem(entry, prefix)
        result.append(entry)
        if len(result) > _MAX_FILES:
            raise ValueError
    return sorted(result)


def _graph_witness(source):
    storage, sid = _layout(source)
    message_root, part_root = storage / "message", storage / "part"
    _private_dir(message_root)
    _private_dir(part_root)
    stats = []
    directories = []

    def current(directory, optional):
        try:
            meta = directory.lstat()
        except FileNotFoundError:
            if optional:
                return None
            raise
        _private_dir(directory)
        return [meta.st_dev, meta.st_ino, meta.st_mtime_ns, meta.st_ctime_ns]

    def watch(directory, optional=False):
        directories.append((directory, optional, current(directory, optional)))

    for directory in (source.parent, source.parent.parent, storage, message_root, part_root):
        watch(directory)
    message_directory = message_root / sid
    watch(message_directory, optional=True)
    content = hashlib.sha256(b"memory-opencode-json-graph-v1\0")
    remaining = _MAX_WIRE

    def add(path):
        nonlocal remaining
        if len(stats) >= _MAX_FILES:
            raise ValueError
        raw, (_, inode, size, mtime, ctime) = _pinned_read(path, remaining, None)
        name = str(path)
        encoded = name.encode("utf-8")
        if len(encoded) > 8192:
            raise ValueError
        remaining -= size
        stats.append([name, inode, size, mtime, ctime])
        content.update(len(encoded).to_bytes(8, "big"))
        content.update(encoded)
        content.update(size.to_bytes(8, "big"))
        content.update(raw)

    add(source)
    for message in _children(message_directory, "msg_"):
        add(message)
        parts = part_root / _stem(message, "msg_")
        watch(parts, optional=True)
        for part in _children(parts, "prt_"):
            add(part)
    for directory, optional, stamp in directories:
        if current(directory, optional) != stamp:
            raise ValueError
    content.update(json.dumps([[str(p), s] for p, _, s in directories]).encode())
    return hashlib.sha256(json.dumps(stats).encode()).hexdigest(), content.hexdigest()


def _closed_sqlite_witness(source):
    parent = source.parent
    _private_dir(parent)

    def guard():
        for suffix in ("-wal", "-shm", "-journal"):
            try:
                Path(str(source) + suffix).lstat()
            except FileNotFoundError:
                continue
            raise ValueError
        item = parent.lstat()
        return [item.st_dev, item.st_ino, item.st_mtime_ns, item.st_ctime_ns]

    parent_stamp = guard()
    raw, (_, inode, size, mtime, ctime) = _pinned_read(source, _MAX_WIRE, None)
    if (
        len(raw) < 100
        or raw[:16] != b"SQLite format 3\0"
        or raw[18:20] != b"\x01\x01"
        or guard() != parent_stamp
    ):
        raise ValueError
    name = str(source)
    encoded = name.encode("utf-8")
    if len(encoded) > 8192:
        raise ValueError
    content = hashlib.sha256(b"memory-opencode-closed-sqlite-v1\0")
    content.update(len(encoded).to_bytes(8, "big"))
    content.update(encoded)
    content.update(size.to_bytes(8, "big"))
    content.update(raw)
    content.update(json.dumps([[str(parent), parent_stamp]]).encode())
    return hashlib.sha256(
        json.dumps([[name, inode, size, mtime, ctime]]).encode()
    ).hexdigest(), content.hexdigest()


def _stable_replay_scope(connection, key):
    return connection.execute(
        """SELECT (SELECT count(*) FROM main.conversations)=1
            AND EXISTS(SELECT 1 FROM main.conversations WHERE platform='opencode' AND account='local')
            AND EXISTS(SELECT 1 FROM main.messages)
            AND EXISTS(SELECT 1 FROM main.settings WHERE key='import_failures' AND value='[]')
            AND NOT EXISTS(SELECT 1 FROM main.checkpoints AS p WHERE p.key<>?
                AND NOT EXISTS(SELECT 1 FROM main.messages AS m
                    WHERE p.key='message-version:'||m.id AND length(p.value)>0))""",
        (key,),
    ).fetchone()[0]


def _exclusive_directory_ledger(connection, key):
    return connection.execute(
        """SELECT (SELECT count(*) FROM main.conversations) BETWEEN 1 AND 16
            AND NOT EXISTS(SELECT 1 FROM main.conversations
                           WHERE platform<>'opencode' OR account<>'local')
            AND NOT EXISTS(SELECT 1 FROM main.checkpoints p WHERE p.key<>?
                           AND p.key NOT GLOB 'message-version:*')""",
        (key,),
    ).fetchone()[0]


def _configured_source_counts(connection, key, external_id):
    # OpenCode's legacy checkpoint records a fingerprint, not conversation
    # membership. Never infer which source owns one of many local sessions.
    return connection.execute(
        """SELECT
            (SELECT count(*) FROM main.conversations
             WHERE platform='opencode' AND account='local'),
            (SELECT count(*) FROM main.messages AS m JOIN main.conversations AS c
             ON c.id=m.conversation_id WHERE c.platform='opencode' AND c.account='local'
             AND c.external_id=?2),
            (SELECT count(*) FROM main.checkpoints AS p WHERE p.key=?1 OR EXISTS(
             SELECT 1 FROM main.messages AS m JOIN main.conversations AS c
             ON c.id=m.conversation_id WHERE c.platform='opencode' AND c.account='local'
             AND c.external_id=?2 AND p.key='message-version:'||m.id)),
            EXISTS(SELECT 1 FROM main.checkpoints WHERE key GLOB 'message-alias:*'
             OR (key GLOB 'opencode:local:*' AND key<>?1))""",
        (key, external_id),
    ).fetchone()


def _stable_scope(connection, saved, record, *, configured_key=None):
    if configured_key is not None:
        n_conversations, n_messages, n_checkpoints, ambiguous = _configured_source_counts(
            connection, configured_key, record["external_id"]
        )
        if ambiguous:
            return False
    else:
        n_conversations, n_messages, n_checkpoints = connection.execute(
            """SELECT (SELECT count(*) FROM main.conversations),
                      (SELECT count(*) FROM main.messages),
                      (SELECT count(*) FROM main.checkpoints)"""
        ).fetchone()
    if saved is None:
        return n_conversations == n_messages == n_checkpoints == 0
    messages = record["messages"]
    if n_conversations != 1 or not 0 < n_messages < len(messages):
        return False
    old = connection.execute(
        """SELECT title,project,created_at,source_url,models,updated_at,id
           FROM main.conversations WHERE platform='opencode' AND account='local' AND external_id=?""",
        (record["external_id"],),
    ).fetchone()
    fields = ("title", "project", "created_at", "source_url")
    if old is None or tuple(old)[:-2] != (
        *(record.get(field) for field in fields),
        json.dumps(record["models"], ensure_ascii=False),
    ):
        return False
    old_clock, new_clock = old[-2], record.get("updated_at")
    if old_clock != new_clock:
        if not old_clock or not new_clock:
            return False
        try:
            before = datetime.fromisoformat(old_clock)
            after = datetime.fromisoformat(new_clock)
            if before.tzinfo is None or after.tzinfo is None or after <= before:
                return False
        except ValueError:
            return False
    if n_checkpoints != 1 + sum(
        bool(m.get("updated_at") or old_clock or m.get("timestamp")) for m in messages[:n_messages]
    ):
        return False
    prior = connection.execute(
        """SELECT native_id,sequence,role,kind,text,timestamp,model
           FROM main.messages WHERE conversation_id=? ORDER BY sequence""",
        (old[-1],),
    )
    return all(
        tuple(row)
        == (
            m["native_id"],
            m["sequence"],
            m["role"],
            m.get("kind", "text"),
            m["text"],
            m.get("timestamp"),
            m.get("model"),
        )
        for row, m in zip(prior, messages[:n_messages], strict=True)
    )


def _native_source_request(executable, command, packet_name, error, body):
    """Read-only sealed request; it carries no archive path or writer lease."""
    request = json.dumps(body, allow_nan=False).encode()
    sealed = _seal_packet(request, packet_name)
    try:
        response = _run_local_rust(
            [f"/proc/self/fd/{executable}", command, str(sealed)],
            child_errors={error},
            pass_fds=(executable, sealed),
            response_limit=8192,
            timeout=20,
        )
    except _BridgeError:
        return None
    finally:
        os.close(sealed)
    try:
        result = json.loads(
            response, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            isinstance(result, dict)
            and type(result.get("version")) is int
            and result["version"] == 1
        ):
            return result
    except ValueError:
        pass
    return None


def _native_select_source(executable, source):
    # Preserve the caller's home expansion; the child inherits no HOME.
    expanded = Path(source).expanduser()
    result = _native_source_request(
        executable,
        "--private-opencode-select",
        "memory-opencode-select-packet",
        "opencode_select_legacy",
        {"version": 1, "source": str(expanded)},
    )
    if (
        result is None
        or result.keys() != {"version", "source", "sqlite_donor", "session_id"}
        or not isinstance(result["source"], str)
        or "\x00" in result["source"]
        or type(result["sqlite_donor"]) is not bool
    ):
        return None
    selected = Path(result["source"])
    donor = result["sqlite_donor"]
    sid = result["session_id"]
    if not selected.is_absolute() or selected != Path(os.path.abspath(expanded)):
        return None
    if donor:
        if selected.name != "opencode.db" or sid is not None:
            return None
    elif (
        not isinstance(sid, str)
        or not re.fullmatch(r"ses_[a-zA-Z0-9_-]{1,124}", sid)
        or selected.name != sid + ".json"
    ):
        return None
    return selected, donor, sid


def _native_witness(executable, selected, *, sqlite_donor):
    result = _native_source_request(
        executable,
        "--private-opencode-witness",
        "memory-opencode-witness-packet",
        "opencode_witness_legacy",
        {"version": 1, "source": str(selected), "sqlite_donor": sqlite_donor},
    )
    if (
        result is not None
        and result.keys() == {"version", "fingerprint", "content_sha256"}
        and all(
            isinstance(result[key], str) and _SHA.fullmatch(result[key])
            for key in ("fingerprint", "content_sha256")
        )
    ):
        return result["fingerprint"], result["content_sha256"]
    return None


def _native_records(executable, selected, measured, *, sqlite_donor, directory_batch=False):
    request = json.dumps(
        {
            "version": 1,
            "source": str(selected),
            "fingerprint": measured[0],
            "content_sha256": measured[1],
            "sqlite_donor": sqlite_donor,
            **({"directory_batch": True} if directory_batch else {}),
        },
        ensure_ascii=False,
        allow_nan=False,
    ).encode()
    sealed = _seal_packet(request, "memory-opencode-decode-packet")
    try:
        response = _run_local_rust(
            [f"/proc/self/fd/{executable}", "--private-opencode-decode", str(sealed)],
            child_errors={"opencode_decode_legacy"},
            pass_fds=(executable, sealed),
            response_limit=_MAX_WIRE,
            timeout=20,
        )
    except _BridgeError:
        # This process never opens the archive. Unknown layouts and decoder
        # failures may take the prior Node path before any writer is started.
        return None
    finally:
        os.close(sealed)
    try:
        result = json.loads(
            response, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            isinstance(result, dict)
            and result.keys() == {"version", "normalized"}
            and type(result["version"]) is int
            and result["version"] == 1
            and isinstance(result["normalized"], list)
        ):
            return result["normalized"]
    except ValueError:
        pass
    return None


def _native_configured_donor(executable, selected, previous):
    """Capture, classify replay and normalize one closed donor in Rust."""
    request = json.dumps(
        {"version": 2, "source": str(selected), "previous": previous},
        ensure_ascii=False,
        allow_nan=False,
    ).encode()
    sealed = _seal_packet(request, "memory-opencode-decode-packet")
    try:
        response = _run_local_rust(
            [f"/proc/self/fd/{executable}", "--private-opencode-decode", str(sealed)],
            child_errors={"opencode_decode_legacy"},
            pass_fds=(executable, sealed),
            response_limit=_MAX_WIRE,
            timeout=20,
        )
    except _BridgeError:
        # Older helpers or unsupported donors retain the existing preflight.
        return None
    finally:
        os.close(sealed)
    try:
        result = json.loads(
            response, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            isinstance(result, dict)
            and result.keys() == {"version", "fingerprint", "content_sha256", "normalized"}
            and type(result["version"]) is int
            and result["version"] == 2
            and all(
                isinstance(result[key], str) and _SHA.fullmatch(result[key])
                for key in ("fingerprint", "content_sha256")
            )
        ):
            measured = result["fingerprint"], result["content_sha256"]
            records = result["normalized"]
            if (previous == measured[0] and records is None) or (
                previous != measured[0] and isinstance(records, list)
            ):
                return measured, records
    except ValueError:
        pass
    return None


def collect_wheel_opencode(store, source, account):
    # No Codex owner pins can authorize this writer.
    if (
        sys.platform != "linux"
        or os.geteuid() == 0
        or not hasattr(os, "memfd_create")
        or account != "local"
        or store.connection.in_transaction
    ):
        return None
    from .collectors import collect, selected_source
    from .importer import _fingerprint

    started = False
    try:
        source = Path(source)
        directory_id = None
        if source.expanduser().is_dir():
            root = selected_source(source)
            _private_dir(root)
            # Refuse ambiguous directory layouts even though the old adapter
            # currently prefers SQLite. Broken symlinks count as entries too.
            if any(os.path.lexists(root / name) for name in ("storage", "project")):
                return None
            info = root.lstat()
            directory_id = [info.st_dev, info.st_ino]
            source = root / "opencode.db"
            if not source.is_file():
                return None
        elif source.suffix != ".json" and source.name != "opencode.db":
            return None
        archive = store.path
        if archive != Path.cwd().resolve() / "data/conversations.sqlite":
            return None
        artifact, pin, wheel_size = _wheel_artifact()
        _private_dir(archive.parent)
        identity = store.telemetry_file_identity
        current = archive.lstat()
        if (
            identity != (current.st_dev, current.st_ino)
            or not stat.S_ISREG(current.st_mode)
            or current.st_uid != os.geteuid()
            or current.st_nlink != 1
            or stat.S_IMODE(current.st_mode) != 0o600
        ):
            return None
        with archive_lock(archive), ExitStack() as cleanup:
            lease = current_archive_lock_fd(archive)
            if lease is None:
                return None
            binary, _ = _pinned_read(artifact, _MAX_BINARY, pin, executable=True, installed=True)
            if len(binary) != wheel_size:
                return None
            executable = _seal_packet(binary, "memory-opencode-json-executable")
            cleanup.callback(os.close, executable)
            os.fchmod(executable, 0o500)
            selection = _native_select_source(executable, source)
            if selection is None:
                selected = selected_source(source)
                sqlite_donor = selected.name == "opencode.db"
                sid = None if sqlite_donor else _layout(selected)[1]
            else:
                selected, sqlite_donor, sid = selection
            if directory_id is not None and (selection is None or not sqlite_donor):
                return None
            witness = _closed_sqlite_witness if sqlite_donor else _graph_witness
            configured_local = None
            owner_version = store.connection.execute("PRAGMA main.data_version").fetchone()[0]
            if not _offline_local(store.connection):
                if not sqlite_donor:
                    return None
                configured_local = _configured_local_scope(store.connection)
                if configured_local is None:
                    return None
            archive_id, restored = store.connection.execute(
                """SELECT (SELECT value FROM main.settings WHERE key='archive_instance_id'),
                   EXISTS(SELECT 1 FROM main.settings WHERE key='restored_from')"""
            ).fetchone()
            if restored or (
                archive_id is not None and not re.fullmatch(r'"[0-9a-f]{32}"', archive_id)
            ):
                return None
            key = f"opencode:local:{selected.parent if directory_id is not None else selected}"
            previous = store.connection.execute(
                "SELECT value FROM main.checkpoints WHERE key=?", (key,)
            ).fetchone()
            previous = previous[0] if previous else None
            if previous is not None and not _SHA.fullmatch(previous):
                return None
            directory_batch = (
                directory_id is not None
                and previous is None
                and sqlite_donor
                and configured_local is None
            )
            prepared = (
                _native_configured_donor(executable, selected, previous)
                if configured_local is not None and sqlite_donor and selection is not None
                else None
            )
            if prepared is not None:
                # The closed donor receipt has the exact legacy metadata
                # fingerprint: source stat only, with no WAL companion.
                # The decoder computed it and normalized from the same image.
                measured, records = prepared
                fingerprint = measured[0]
                replay = previous == fingerprint
                if replay:
                    # Configured-local replay remains legacy and parse-less.
                    return None
                native = measured
            else:
                fingerprint = _fingerprint(
                    "opencode", selected, selected, selected.name, not sqlite_donor
                )
                replay = previous == fingerprint
                if replay and (
                    not sqlite_donor
                    or configured_local is not None
                    or not (
                        _exclusive_directory_ledger(store.connection, key)
                        if directory_id is not None
                        else _stable_replay_scope(store.connection, key)
                    )
                ):
                    # Preserve legacy no-Node replay outside the native donor scope.
                    return None
                native = _native_witness(executable, selected, sqlite_donor=sqlite_donor)
                if replay and directory_id is not None and native is None:
                    raise PublicInputError(_REFUSED)
                measured = native if native is not None else witness(selected)
                if measured[0] != fingerprint:
                    return None
                if replay:
                    records = []
                else:
                    records = _native_records(
                        executable,
                        selected,
                        measured,
                        sqlite_donor=sqlite_donor,
                        directory_batch=directory_batch,
                    )
                    if records is None:
                        if configured_local is not None or directory_id is not None:
                            return None
                        records = collect("opencode", selected, account="local")
            # Do not downgrade an unavailable or changed final native receipt.
            final = (
                _native_witness(executable, selected, sqlite_donor=sqlite_donor)
                if native is not None
                else witness(selected)
            )
            if measured != final or (
                not replay
                and (
                    not (
                        1 <= len(records) <= 16
                        and all(
                            _canonical_scalar([row], "opencode", allow_empty=True)
                            for row in records
                        )
                        and len({row["external_id"] for row in records}) == len(records)
                        if directory_batch
                        else _canonical_scalar(records, "opencode")
                    )
                    or (sid is not None and records[0]["external_id"] != sid)
                    or not _stable_scope(
                        store.connection,
                        previous,
                        records[0],
                        configured_key=key if configured_local is not None else None,
                    )
                )
            ):
                return None
            wire = json.dumps(
                dict(
                    version=1,
                    archive=str(archive),
                    device=identity[0],
                    inode=identity[1],
                    source=str(selected),
                    **({"directory_id": directory_id} if directory_id is not None else {}),
                    **({"directory_batch": True} if directory_batch else {}),
                    fingerprint=fingerprint,
                    content_sha256=measured[1],
                    previous=previous,
                    archive_id=archive_id,
                    configured_local=configured_local,
                    sqlite_donor=sqlite_donor,
                    replay_only=replay,
                    normalized=records,
                ),
                ensure_ascii=False,
                separators=(",", ":"),
                allow_nan=False,
            ).encode()
            if len(wire) > _MAX_WIRE:
                return None
            packet = _seal_packet(wire, "memory-opencode-json-packet")
            cleanup.callback(os.close, packet)
            if configured_local is not None and (
                _configured_local_scope(store.connection) != configured_local
                or store.connection.execute("PRAGMA main.data_version").fetchone()[0]
                != owner_version
            ):
                # An admitted binding changed; do not reopen an import path
                # under the replacement configuration on this invocation.
                raise PublicInputError(_REFUSED)
            started = True
            response = _run_local_rust(
                [f"/proc/self/fd/{executable}", "--private-opencode-json", str(packet)],
                child_errors={"opencode_scope_refused", "opencode_commit_unconfirmed"},
                inherited_stdin=lease,
                pass_fds=(executable, packet),
                response_limit=8192,
                timeout=20,
            )
            result = _reply(response, "OC", max_conversations=16 if directory_batch else 1)
            if directory_batch and result["imported_conversations"] != len(records):
                raise ValueError
            current = archive.lstat()
            if result["unchanged"] != replay or identity != (current.st_dev, current.st_ino):
                raise ValueError
            if configured_local is not None:
                store._local_collect_no_publish = True
            return result
    except PublicInputError:
        raise
    except _BridgeError as error:
        raise PublicInputError(
            _REFUSED if str(error) == "opencode_scope_refused" else _UNCONFIRMED
        ) from None
    except (
        OSError,
        KeyError,
        RuntimeError,
        ValueError,
        TypeError,
        csv.Error,
        sqlite3.Error,
        subprocess.TimeoutExpired,
    ):
        if started:
            raise PublicInputError(_UNCONFIRMED) from None
        return None
