"""Wheel-paired or owner-reviewed first Codex rollout in the private default WAL."""

import base64
import csv
import hashlib
import hmac
import json
import os
import re
import sqlite3
import stat
import sys
import sysconfig
from contextlib import ExitStack
from datetime import datetime
from pathlib import Path

from .archive_lock import archive_lock, current_archive_lock_fd
from .configured_local_scope import configured_local_scope
from .diagnostics import PublicInputError
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys

_ENV = (
    "AI_MEMORY_RUST_CODEX_FIRST_BINARY",
    "AI_MEMORY_RUST_CODEX_FIRST_BINARY_SHA256",
    "AI_MEMORY_RUST_CODEX_FIRST_SOURCE_SHA256",
)
_SHA = re.compile("[0-9a-f]{64}")
_UTC_MILLIS = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3}Z")
_MAX_WIRE = 16 * 1024 * 1024
_MAX_BINARY = 32 * 1024 * 1024
_REFUSED = (
    "The reviewed Rust Codex first-rollout scope could not be verified; no fallback was attempted."
)
_UNCONFIRMED = (
    "The Rust Codex result could not be confirmed. Inspect the current archive before retrying."
)


def _private_dir(path: Path, *, private_leaf=True):
    uid = os.geteuid()
    if not path.is_absolute() or path.resolve(strict=True) != path:
        raise ValueError
    for directory in (path, *path.parents):
        item = directory.lstat()
        if not stat.S_ISDIR(item.st_mode) or item.st_uid not in (0, uid) or item.st_mode & 0o022:
            raise ValueError
    leaf = path.lstat()
    if private_leaf and (leaf.st_uid != uid or stat.S_IMODE(leaf.st_mode) != 0o700):
        raise ValueError


def _stamp(info):
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def _pinned_read(path, limit, pin, *, executable=False, installed=False):
    _private_dir(path.parent, private_leaf=not installed)
    if not path.is_absolute() or path.resolve(strict=True) != path:
        raise ValueError
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
    owners = (0, os.geteuid()) if installed else (os.geteuid(),)
    modes = (
        (0o400, 0o444, 0o600, 0o644, 0o500, 0o555, 0o700, 0o755)
        if installed
        else (0o500, 0o700)
        if executable
        else (0o600,)
    )
    with os.fdopen(os.open(path, flags), "rb") as source:
        before = os.fstat(source.fileno())
        mode = stat.S_IMODE(before.st_mode)
        if (
            not stat.S_ISREG(before.st_mode)
            or before.st_nlink != 1
            or before.st_uid not in owners
            or mode not in modes
            or (executable and not mode & 0o100)
            or not 0 < before.st_size <= limit
        ):
            raise ValueError
        data = source.read(limit + 1)
        if (
            len(data) != before.st_size
            or _stamp(os.fstat(source.fileno())) != _stamp(before)
            or _stamp(path.lstat()) != _stamp(before)
            or (pin is not None and not hmac.compare_digest(hashlib.sha256(data).hexdigest(), pin))
            or (executable and not data.startswith(b"\x7fELF"))
        ):
            raise ValueError
        return data, _stamp(before)


def _reply(payload, platform_prefix="CX", *, max_conversations=1):
    document = json.loads(
        payload,
        object_pairs_hook=_unique_keys,
        parse_constant=_invalid_constant,
    )
    if (
        not isinstance(document, dict)
        or set(document) != {"version", "result"}
        or type(document["version"]) is not int
        or document["version"] != 1
    ):
        raise ValueError
    result = document["result"]
    if not isinstance(result, dict) or result.keys() != {
        "imported_conversations",
        "conversation_ids",
        "unchanged",
        "sources_without_visible_messages",
        "failed_files",
        "file_failures",
    }:
        raise ValueError
    count, ids = result["imported_conversations"], result["conversation_ids"]
    if (
        type(count) is not int
        or not 0 <= count <= max_conversations
        or not isinstance(ids, list)
        or len(ids) != count
        or any(
            not isinstance(i, str) or not re.fullmatch(rf"{platform_prefix}-[0-9A-F]{{16}}", i)
            for i in ids
        )
        or len(set(ids)) != count
        or type(result["unchanged"]) is not bool
        or result["unchanged"] is not (count == 0)
        or any(
            type(result[k]) is not int or result[k] != 0
            for k in ("sources_without_visible_messages", "failed_files")
        )
        or result["file_failures"] != []
    ):
        raise ValueError
    return result


def _wheel_artifact():
    # An adjacent manifest from the installed wheel, not importlib's search
    # across sys.path (which could resolve unrelated metadata).
    package = Path(__file__).absolute().parent
    site = package.parent
    _private_dir(package, private_leaf=False)
    install_roots = {Path(sysconfig.get_path(key)) for key in ("purelib", "platlib")}
    if site not in install_roots or package.name != "ai_memory":
        raise ValueError
    manifests = list(site.glob("ai_memory_archive-*.dist-info"))
    if len(manifests) != 1:
        raise ValueError
    receipt, _ = _pinned_read(manifests[0] / "RECORD", 1024 * 1024, None, installed=True)
    name = "memory-rust-codex-first"
    rows = [
        row
        for row in csv.reader(receipt.decode("utf-8").splitlines(), strict=True)
        if row and row[0] == f"ai_memory/{name}"
    ]
    if len(rows) != 1 or len(rows[0]) != 3:
        raise ValueError
    _, digest, size_text = rows[0]
    if not re.fullmatch(r"sha256=[A-Za-z0-9_-]{43}", digest) or not re.fullmatch(
        r"[1-9][0-9]{0,7}", size_text
    ):
        raise ValueError
    encoded = digest.removeprefix("sha256=")
    raw_digest = base64.urlsafe_b64decode(encoded + "=")
    if base64.urlsafe_b64encode(raw_digest).decode().rstrip("=") != encoded:
        raise ValueError
    return package / name, raw_digest.hex(), int(size_text)


def _offline_local(connection):
    # Admission hint only. Rust repeats schema/state and fresh-row checks under
    # BEGIN IMMEDIATE using its own protected connection.
    return not connection.execute(
        """SELECT
             EXISTS(SELECT 1 FROM main.settings WHERE key IN
              ('notebook_id','storage_path','docs_web_session')
              OR (key='tui_auto_sync' AND value<>'false')
              OR (key='import_failures' AND value<>'[]'))
          OR EXISTS(SELECT 1 FROM main.segments)
          OR EXISTS(SELECT 1 FROM main.source_map)
          OR EXISTS(SELECT 1 FROM main.sync_jobs)
          OR EXISTS(SELECT 1 FROM main.source_receipts)
          OR EXISTS(SELECT 1 FROM main.registered_sources)
          OR EXISTS(SELECT 1 FROM main.outbound_revisions)
          OR EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
          OR EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger' OR
               (type='table' AND (name GLOB 'google_docs_*' OR sql LIKE 'CREATE VIRTUAL TABLE%')))
          OR EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE type='trigger')"""
    ).fetchone()[0]


def _monotonic_suffix(old_clock, new_clock, messages):
    clocks = [old_clock, *(m.get("timestamp") for m in messages)]
    if (
        not all(isinstance(clock, str) and _UTC_MILLIS.fullmatch(clock) for clock in clocks)
        or clocks[-1] != new_clock
        or clocks[1] <= old_clock
        or clocks != sorted(clocks)
    ):
        return False
    try:
        for clock in clocks:
            datetime.fromisoformat(clock)
    except ValueError:
        return False
    return True


def _scoped_local_hint(connection, *, configured=False):
    # SQLite's writer repeats this under BEGIN IMMEDIATE and verifies exact
    # schema. Existing local segment caches are intentionally not rejected.
    if (
        not configured
        and connection.execute(
            """SELECT EXISTS(SELECT 1 FROM main.settings WHERE key NOT IN
                ('receipt_key','archive_instance_id','tui_auto_sync','import_failures')
             OR (key='tui_auto_sync' AND value<>'false')
             OR (key='import_failures' AND value<>'[]'))
          OR EXISTS(SELECT 1 FROM main.source_map)
          OR EXISTS(SELECT 1 FROM main.sync_jobs)
          OR EXISTS(SELECT 1 FROM main.source_receipts)
          OR EXISTS(SELECT 1 FROM main.registered_sources)
          OR EXISTS(SELECT 1 FROM main.outbound_revisions)
          OR EXISTS(SELECT 1 FROM main.legacy_job_snapshots)
          OR EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type IN ('trigger','view') OR
               (type='table' AND (name GLOB 'google_docs_*' OR sql LIKE 'CREATE VIRTUAL TABLE%')))
          OR EXISTS(SELECT 1 FROM temp.sqlite_schema)"""
        ).fetchone()[0]
    ):
        return False
    # Configured scope has its own stronger schema/settings/provider check.
    return not connection.execute(
        """SELECT EXISTS(SELECT 1 FROM main.checkpoints WHERE key GLOB 'message-alias:*')
          OR EXISTS(SELECT 1 FROM main.checkpoints AS p WHERE p.key GLOB 'codex:*'
              AND NOT EXISTS(SELECT 1 FROM main.checkpoints AS related
                 WHERE related.key='codex-source-conversations:'||p.key))
          OR EXISTS(SELECT 1 FROM main.checkpoints AS p
              WHERE p.key GLOB 'codex-source-conversations:*'
              AND NOT EXISTS(SELECT 1 FROM main.checkpoints AS related
                 WHERE related.key=substr(p.key,length('codex-source-conversations:')+1)))"""
    ).fetchone()[0]


def _scoped_wheel_scope(connection, selected, stamp, record, *, configured=False, file_key=None):
    if not _scoped_local_hint(connection, configured=configured):
        return None, None
    key = file_key if file_key is not None else f"codex:local:{selected}"
    metadata_key = f"codex-source-conversations:{key}"
    source_id = record["external_id"]
    n_messages, exists, saved, ids, competing, indexed = connection.execute(
        """SELECT
             (SELECT count(*) FROM main.messages AS m JOIN main.conversations AS c
              ON c.id=m.conversation_id WHERE c.platform='codex'
              AND c.account='local' AND c.external_id=?1),
             EXISTS(SELECT 1 FROM main.conversations WHERE platform='codex'
               AND account='local' AND external_id=?1),
             (SELECT value FROM main.checkpoints WHERE key=?2),
             (SELECT value FROM main.checkpoints WHERE key=?3),
             EXISTS(SELECT 1 FROM main.checkpoints AS p
               WHERE p.key GLOB 'codex-source-conversations:*' AND p.key<>?3 AND
                 CASE WHEN json_valid(p.value) THEN CASE WHEN json_type(p.value)='array' THEN
                   EXISTS(SELECT 1 FROM json_each(p.value) AS j
                     WHERE j.type<>'text' OR j.value=?1)
                   ELSE 1 END ELSE 1 END),
             EXISTS(SELECT 1 FROM main.checkpoints WHERE key='codex-index:'||?2||':'||?1)""",
        (source_id, key, metadata_key),
    ).fetchone()
    if competing or indexed:
        return None, None
    if not exists and saved is None and ids is None:
        return "fresh", None
    if (
        not exists
        or not saved
        or not _SHA.fullmatch(saved)
        or ids != json.dumps([source_id])
        or not 0 < n_messages <= len(record["messages"])
    ):
        return None, None
    if n_messages == len(record["messages"]) and saved == stamp:
        return "replay", None
    if n_messages >= len(record["messages"]) or saved == stamp:
        return None, None
    return _wheel_append_scope(connection, record, n_messages, saved)


def _wheel_scope(connection, selected, stamp, record):
    file_key = f"codex:local:{selected}"
    n_conversations, n_messages, n_checkpoints, saved, ids, alias = connection.execute(
        """SELECT
             (SELECT count(*) FROM (SELECT 1 FROM main.conversations LIMIT 2)),
             (SELECT count(*) FROM main.messages),
             (SELECT count(*) FROM main.checkpoints),
             (SELECT value FROM main.checkpoints WHERE key=?),
             (SELECT value FROM main.checkpoints WHERE key=?),
             EXISTS(SELECT 1 FROM main.checkpoints WHERE key GLOB 'message-alias:*')""",
        (file_key, f"codex-source-conversations:{file_key}"),
    ).fetchone()
    if n_conversations == n_messages == n_checkpoints == 0:
        return "fresh", None
    messages = record["messages"]
    if (
        n_conversations != 1
        or not 0 < n_messages <= len(messages)
        or alias
        or not saved
        or not _SHA.fullmatch(saved)
        or ids != json.dumps([record["external_id"]])
        or n_checkpoints
        != 4
        + n_messages
        + sum(
            bool(msg.get("updated_at") or record.get("updated_at") or msg.get("timestamp"))
            for msg in messages[:n_messages]
        )
    ):
        return None, None
    if n_messages == len(messages) and saved == stamp:
        return "replay", None
    if n_messages >= len(messages) or saved == stamp:
        return None, None
    return _wheel_append_scope(connection, record, n_messages, saved)


def _wheel_append_scope(connection, record, n_messages, saved):
    # No metadata edits other than a canonical newer update clock. These
    # are admission hints; Rust verifies the complete prior transcript.
    messages = record["messages"]
    fields = ("title", "project", "created_at", "source_url")
    old = connection.execute(
        """SELECT title,project,created_at,source_url,models,updated_at,id
           FROM main.conversations WHERE platform='codex' AND account='local' AND external_id=?""",
        (record["external_id"],),
    ).fetchone()
    if old is None or tuple(old)[:-2] != (
        *(record.get(field) for field in fields),
        json.dumps(record["models"], ensure_ascii=False),
    ):
        return None, None
    new_clock = record.get("updated_at")
    if old[-2] != new_clock and not _monotonic_suffix(old[-2], new_clock, messages[n_messages:]):
        return None, None
    prior = connection.execute(
        """SELECT native_id,sequence,role,kind,text,timestamp,model
           FROM main.messages WHERE conversation_id=? ORDER BY sequence""",
        (old[-1],),
    )
    for previous, msg in zip(prior, messages[:n_messages], strict=True):
        if tuple(previous) != (
            msg["native_id"],
            msg["sequence"],
            msg["role"],
            msg.get("kind", "text"),
            msg["text"],
            msg.get("timestamp"),
            msg.get("model"),
        ):
            return None, None
    return "append", saved


def _canonical_scalar(records, platform="codex", *, allow_empty=False):
    if len(records) != 1:
        return False
    conversation = records[0]
    if (
        conversation["platform"] != platform
        or conversation["account"] != "local"
        or not conversation["external_id"].strip()
        or len(set(conversation["models"])) != len(conversation["models"])
        or (not allow_empty and not conversation["messages"])
    ):
        return False
    identities = set()
    for i, message in enumerate(conversation["messages"], 1):
        native = message["native_id"]
        if (
            not native.strip()
            or native in identities
            or message["sequence"] != i
            or message["role"] not in {"user", "assistant"}
            or message.get("kind", "text") not in {"text", "progress", "thinking_summary"}
            or message.get("native_aliases")
            or "first_record_id" in message
        ):
            return False
        identities.add(native)
    return True


def _native_codex_select_source(executable, source):
    """Resolve an explicit source with the already pinned Rust executable."""
    from .rust_sync_finish_cleanup import _seal_packet

    # Keep Python's home expansion (including named users); the child has
    # a minimal environment and must not infer a different HOME.
    wire = json.dumps({"version": 1, "source": str(Path(source).expanduser())}).encode()
    fd = _seal_packet(wire, "memory-codex-select-packet")
    try:
        response = _run_local_rust(
            [f"/proc/self/fd/{executable}", "--private-codex-select-source", str(fd)],
            child_errors={"codex_select_legacy"},
            pass_fds=(executable, fd),
            response_limit=8192,
            timeout=20,
        )
    except _BridgeError:
        return None
    finally:
        os.close(fd)
    try:
        payload = json.loads(
            response, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            isinstance(payload, dict)
            and payload.keys() == {"version", "source"}
            and type(payload["version"]) is int
            and payload["version"] == 1
            and isinstance(payload["source"], str)
            and "\x00" not in payload["source"]
            and Path(payload["source"]).is_absolute()
        ):
            return Path(payload["source"])
    except ValueError:
        pass
    return None


def _native_codex_prepare(executable, selected):
    """Get a source receipt from the same pinned Rust binary as the writer."""
    from .rust_sync_finish_cleanup import _seal_packet

    wire = json.dumps({"version": 1, "source": str(selected)}, ensure_ascii=False).encode()
    fd = _seal_packet(wire, "memory-codex-prepare-packet")
    try:
        response = _run_local_rust(
            [f"/proc/self/fd/{executable}", "--private-codex-prepare", str(fd)],
            child_errors={"codex_prepare_legacy"},
            pass_fds=(executable, fd),
            response_limit=8192,
            timeout=20,
        )
    except _BridgeError:
        # Older paired binaries and unsupported source scopes remain on
        # existing Python preflight. No writer has been started.
        return None
    finally:
        os.close(fd)
    try:
        payload = json.loads(
            response, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            isinstance(payload, dict)
            and payload.keys() == {"version", "fingerprint", "content_sha256", "identity"}
            and type(payload["version"]) is int
            and payload["version"] == 1
            and all(
                isinstance(payload[key], str) and _SHA.fullmatch(payload[key])
                for key in ("fingerprint", "content_sha256")
            )
            and isinstance(payload["identity"], list)
            and len(payload["identity"]) == 5
            and all(type(value) is int for value in payload["identity"])
            and payload["identity"][0] >= 0
            and payload["identity"][1] >= 0
            and 0 < payload["identity"][2] <= _MAX_WIRE
        ):
            return payload["fingerprint"], payload["content_sha256"], tuple(payload["identity"])
    except ValueError:
        pass
    return None


def _native_codex_records(executable, selected, fingerprint, content_sha256):
    # The sealed reader never receives an archive path or writer lease.
    from .rust_sync_finish_cleanup import _seal_packet

    wire = json.dumps(
        {
            "version": 1,
            "source": str(selected),
            "fingerprint": fingerprint,
            "content_sha256": content_sha256,
        },
        ensure_ascii=False,
        allow_nan=False,
    ).encode()
    fd = _seal_packet(wire, "memory-codex-decode-packet")
    try:
        response = _run_local_rust(
            [f"/proc/self/fd/{executable}", "--private-codex-decode", str(fd)],
            child_errors={"codex_decode_legacy"},
            pass_fds=(executable, fd),
            response_limit=_MAX_WIRE,
            timeout=20,
        )
    except _BridgeError:
        # The decoder never writes. Unknown input may use the existing
        # authoritative normalizer before the native writer is selected.
        return None
    finally:
        os.close(fd)
    try:
        payload = json.loads(
            response, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            isinstance(payload, dict)
            and payload.keys() == {"version", "normalized"}
            and type(payload["version"]) is int
            and payload["version"] == 1
            and isinstance(payload["normalized"], list)
        ):
            return payload["normalized"]
    except ValueError:
        pass
    return None


def _directory_witness(root, selected):
    # A private flat export has no Codex state sidecar. Even an unreadable or
    # broken-symlink candidate is outside this scope, not proof of no metadata.
    if selected.parent != root or any(
        p.name in {"sessions", "archived_sessions"} for p in (root, *root.parents)
    ):
        raise ValueError
    _private_dir(root)
    before = root.lstat()
    for n in range(1, 129):
        try:
            (root / f"state_{n}.sqlite").lstat()
        except FileNotFoundError:
            continue
        raise ValueError
    after = root.lstat()
    if (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino):
        raise ValueError
    return {"root": str(root), "device": before.st_dev, "inode": before.st_ino}


def collect_reviewed_codex(store, source, account, *, directory=None):
    """Return None only before dispatch, when default routing is ineligible.

    Directory context is supplied only by the ordinary incremental importer:
    selected root, current stat fingerprint, previous fingerprint and IDs.
    """
    choices = tuple(os.environ.get(key) for key in _ENV)
    automatic = all(choice is None for choice in choices)
    if directory is not None and not automatic:
        return None
    from .collectors import collect, selected_source
    from .importer import _fingerprint
    from .rust_sync_finish_cleanup import _seal_packet

    started = False
    try:
        artifact, binary_pin, source_pin = choices
        if (
            sys.platform != "linux"
            or os.geteuid() == 0
            or not hasattr(os, "memfd_create")
            or account != "local"
            or store.connection.in_transaction
        ):
            raise ValueError
        if automatic:
            artifact, binary_pin, wheel_size = _wheel_artifact()
        elif (
            not artifact
            or not binary_pin
            or not _SHA.fullmatch(binary_pin)
            or not source_pin
            or not _SHA.fullmatch(source_pin)
        ):
            raise ValueError
        archive = store.path
        if archive != Path.cwd().resolve() / "data/conversations.sqlite":
            raise ValueError
        _private_dir(archive.parent)
        original_identity = store.telemetry_file_identity
        actual = archive.lstat()
        if (
            original_identity != (actual.st_dev, actual.st_ino)
            or not stat.S_ISREG(actual.st_mode)
            or actual.st_uid != os.geteuid()
            or actual.st_nlink != 1
            or stat.S_IMODE(actual.st_mode) != 0o600
        ):
            raise ValueError

        def legacy_selection():
            selected = selected_source(source)
            if selected.suffix != ".jsonl" or any(
                p.name in {"sessions", "archived_sessions"} for p in selected.parents
            ):
                raise ValueError
            return selected

        selected = None if automatic else legacy_selection()

        with archive_lock(archive), ExitStack() as cleanup:
            lease = current_archive_lock_fd(archive)
            if lease is None:
                raise ValueError
            configured_local = None
            scoped_local = False
            offline = False
            owner_version = None
            if automatic:
                owner_version = store.connection.execute("PRAGMA main.data_version").fetchone()[0]
                offline = _offline_local(store.connection)
                if not offline:
                    configured_local = configured_local_scope(store.connection)
                    if configured_local is None and not _scoped_local_hint(store.connection):
                        return None
            binary, _ = _pinned_read(
                Path(artifact), _MAX_BINARY, binary_pin, executable=True, installed=automatic
            )
            if automatic and len(binary) != wheel_size:
                raise ValueError
            executable = _seal_packet(binary, "memory-codex-first-executable")
            cleanup.callback(os.close, executable)
            os.fchmod(executable, 0o500)
            if automatic:
                selected = _native_codex_select_source(executable, source)
                if selected is None:
                    # Older helpers and out-of-scope paths use the existing
                    # compatibility selection; both witnesses still apply.
                    selected = legacy_selection()
            directory_proof = None
            directory_key = None
            if directory is not None:
                root, expected_stamp, previous_stamp, previous_ids = directory
                # Keep configured/provider state and publication behaviour on
                # the ordinary path. Only scoped, unbound local writes here.
                if configured_local is not None or not _scoped_local_hint(store.connection):
                    return None
                directory_proof = _directory_witness(root, selected)
                directory_key = f"codex:local:{root}:{selected.name}"
                current = store.connection.execute(
                    """SELECT (SELECT value FROM main.checkpoints WHERE key=?),
                              (SELECT value FROM main.checkpoints WHERE key=?)""",
                    (directory_key, f"codex-source-conversations:{directory_key}"),
                ).fetchone()
                if tuple(current) != (previous_stamp, previous_ids):
                    return None
            prepared = _native_codex_prepare(executable, selected) if automatic else None
            if directory is not None and (prepared is None or prepared[0] != expected_stamp):
                return None
            if prepared is not None:
                stamp, source_pin, before = prepared
            else:
                source_bytes, before = _pinned_read(selected, _MAX_WIRE, source_pin)
                if automatic:
                    source_pin = hashlib.sha256(source_bytes).hexdigest()
                del source_bytes
                stamp = _fingerprint("codex", selected, selected, selected.name, False)
            records = (
                _native_codex_records(executable, selected, stamp, source_pin)
                if automatic
                else None
            )
            if records is None:
                # The directory caller owns the compatibility parse, including
                # its original metadata and failure accounting.
                if directory is not None:
                    return None
                records = collect("codex", selected, account="local", _index={})
            if prepared is not None:
                # Reuse the same sealed, pinned executable for the final
                # source witness. Compare content, fingerprint and physical
                # identity together; never downgrade a failed second witness.
                if _native_codex_prepare(executable, selected) != prepared:
                    raise ValueError
            else:
                _, after = _pinned_read(selected, _MAX_WIRE, source_pin)
                if before != after or stamp != _fingerprint(
                    "codex", selected, selected, selected.name, False
                ):
                    raise ValueError
            if not _canonical_scalar(records):
                raise ValueError
            wheel_scope, append_from = (None, None)
            if automatic:
                if directory is None and (offline or configured_local is not None):
                    wheel_scope, append_from = _wheel_scope(
                        store.connection, selected, stamp, records[0]
                    )
                if wheel_scope is None:
                    wheel_scope, append_from = _scoped_wheel_scope(
                        store.connection,
                        selected,
                        stamp,
                        records[0],
                        configured=configured_local is not None, file_key=directory_key,
                    )
                    scoped_local = wheel_scope is not None
                if wheel_scope is None:
                    return None
            if directory is not None:
                if wheel_scope not in {"fresh", "append"}:
                    return None
                if wheel_scope == "fresh" and (previous_stamp is not None or previous_ids is not None):
                    return None
                if wheel_scope == "append" and append_from != previous_stamp:
                    return None
                if _directory_witness(root, selected) != directory_proof:
                    return None
            if (configured_local is not None or scoped_local) and wheel_scope == "replay":
                # Preserve legacy handling if a prior exporter omitted the
                # empty ledger; do not manufacture settings on a replay.
                if not store.connection.execute(
                    "SELECT 1 FROM main.settings WHERE key='import_failures' AND value='[]'"
                ).fetchone():
                    return None
            wire = json.dumps(
                {
                    "version": 1,
                    "archive": str(archive),
                    "device": original_identity[0],
                    "inode": original_identity[1],
                    "source": str(selected),
                    "fingerprint": stamp,
                    "content_sha256": source_pin,
                    "normalized": records,
                    **({"fresh_only": True} if wheel_scope == "fresh" else {}),
                    **({"replay_only": True} if wheel_scope == "replay" else {}),
                    **({"append_from": append_from} if wheel_scope == "append" else {}),
                    **({"configured_local": configured_local} if configured_local else {}),
                    **({"scoped_local": True} if scoped_local else {}),
                    **({"directory": directory_proof} if directory_proof is not None else {}),
                },
                ensure_ascii=False,
                separators=(",", ":"),
                allow_nan=False,
            ).encode("utf-8")
            if len(wire) > _MAX_WIRE:
                raise ValueError
            packet_fd = _seal_packet(wire, "memory-codex-first-packet")
            cleanup.callback(os.close, packet_fd)
            if configured_local is not None and (
                configured_local_scope(store.connection) != configured_local
                or store.connection.execute("PRAGMA main.data_version").fetchone()[0]
                != owner_version
            ):
                raise PublicInputError(_REFUSED)
            if scoped_local and (
                not _scoped_local_hint(store.connection, configured=configured_local is not None)
                or store.connection.execute("PRAGMA main.data_version").fetchone()[0]
                != owner_version
            ):
                raise PublicInputError(_REFUSED)
            started = True
            output = _run_local_rust(
                [f"/proc/self/fd/{executable}", "--private-codex-first", str(packet_fd)],
                child_errors={"codex_scope_refused", "codex_commit_unconfirmed"},
                inherited_stdin=lease,
                pass_fds=(executable, packet_fd),
                response_limit=8192,
                timeout=20,
            )
            result = _reply(output)
            actual = archive.lstat()
            if original_identity != (actual.st_dev, actual.st_ino):
                raise ValueError
            if directory is None and (configured_local is not None or scoped_local):
                store._local_collect_no_publish = True
            return result
    except PublicInputError:
        raise
    except _BridgeError as error:
        raise PublicInputError(
            _REFUSED if str(error) == "codex_scope_refused" else _UNCONFIRMED
        ) from None
    except (
        KeyError,
        OSError,
        csv.Error,
        RuntimeError,
        sqlite3.Error,
        ValueError,
        TypeError,
    ):
        if automatic and not started:
            return None
        raise PublicInputError(_UNCONFIRMED if started else _REFUSED) from None
