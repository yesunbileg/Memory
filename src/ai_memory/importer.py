"""Incremental local import, per-file checkpoints, and isolated failures."""

import hashlib
import json
import sqlite3
import subprocess
from pathlib import Path

from .store import Store


def _opencode_sessions(root: Path) -> list[Path]:
    """Enumerate both JSON layouts without listing inside unselected symlinks."""
    from .collectors import selected_source
    from .rust_opencode_directory import select_directory_sessions

    native = select_directory_sessions(root)
    if native is not None:
        return native

    def entries(directory):
        if not directory.exists() and not directory.is_symlink():
            return []
        return sorted(selected_source(directory).iterdir())

    found = {}
    for legacy, projects in ((False, root / "storage/session"), (True, root / "project")):
        for project in entries(projects):
            if project.is_symlink() or not project.is_dir():
                continue
            for item in entries(project / "storage/session/info" if legacy else project):
                if item.match("ses_*.json"):
                    found.setdefault(item.name, item)
    return list(found.values())


def _fingerprint(platform, path, file, relative, json_layout):
    """Only stat native dependencies that could change this unit's visible data."""
    from .collectors import selected_source

    def stamp(p):
        st = selected_source(p).stat()
        return [str(p), st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns]

    def children(directory, pattern):
        if not directory.exists() and not directory.is_symlink():
            return []
        return sorted(selected_source(directory).glob(pattern))

    if json_layout:
        info = selected_source(file)
        session = info.stem
        # Match the adapter's native path shapes before enumerating dependencies.
        legacy = info.match("project/*/storage/session/info/ses_*.json")
        if not legacy and not info.match("storage/session/*/ses_*.json"):
            raise ValueError("Unsupported OpenCode session JSON path")
        base = info.parents[1] if legacy else info.parents[2]
        files = [info]
        parts = base / "part" / session if legacy else base / "part"
        for message in children(base / "message" / session, "msg_*.json"):
            files.append(message)
            files.extend(children(parts / message.stem, "prt_*.json"))
        input_data = [stamp(item) for item in files]
    elif platform == "opencode" and (path.is_dir() or path.name == "opencode.db"):
        database = path / "opencode.db" if path.is_dir() else path
        input_data = [
            stamp(item)
            for item in (database, Path(str(database) + "-wal"))
            if item.exists() or item.is_symlink()
        ]
    else:
        input_data = [relative, stamp(file)]
    return hashlib.sha256(json.dumps(input_data).encode()).hexdigest()


class _CodexRolloutChanged(Exception):
    """The known IDs no longer belong to the checkpointed rollout version."""


def _refresh_codex_index(
    store, path, account, file_key, external_id, index, fingerprint, known_ids,
    *, selected_file=None,
):
    """Refresh one checkpointed rollout's metadata without reparsing its text."""
    from .collectors import codex_thread_metadata

    cid = None
    if index is None:
        return None
    state_key = f"codex-index:{file_key}:{external_id}"
    serialized = json.dumps(index, sort_keys=True)
    saved = store.connection.execute(
        "SELECT value FROM checkpoints WHERE key=?", (state_key,)
    ).fetchone()
    if saved and saved[0] == serialized:
        return None
    if selected_file is not None:
        from .rust_codex_index_refresh import refresh_indexed_child

        handled, cid = refresh_indexed_child(
            store, path, selected_file, account, external_id, index, fingerprint, known_ids,
        )
        if handled:
            return cid
    with store.import_transaction():
        current = store.connection.execute(
            """SELECT
               (SELECT value FROM checkpoints WHERE key=?),
               (SELECT value FROM checkpoints WHERE key=?)""",
            (file_key, f"codex-source-conversations:{file_key}"),
        ).fetchone()
        # A newer writer may have replaced this rollout or removed the
        # conversation from the file. A matching index row alone proves neither.
        if tuple(current) != (fingerprint, known_ids):
            raise _CodexRolloutChanged
        saved = store.connection.execute(
            "SELECT value FROM checkpoints WHERE key=?", (state_key,)
        ).fetchone()
        if saved and saved[0] == serialized:
            return None
        # Verify the selected index row after reserving the archive writer.
        if codex_thread_metadata(path, external_id).get(external_id) != index:
            return None
        previous = store.connection.execute(
            "SELECT id,title,models,updated_at FROM conversations WHERE platform=? AND account=? AND external_id=?",
            ("codex", account, external_id),
        ).fetchone()
        if previous:
            title = index["title"]
            if not title and saved and json.loads(saved[0]).get("title"):
                first = store.connection.execute(
                    "SELECT text FROM messages WHERE conversation_id=? AND role='user' ORDER BY sequence LIMIT 1",
                    (previous["id"],),
                ).fetchone()
                title = " ".join(first[0].split()) if first else None
                if title and len(title) > 80:
                    title = title[:77] + "..."
            model = index["model"]
            if (
                saved
                or (title and title != previous["title"])
                or (model and model not in json.loads(previous["models"]))
            ):
                cid = store.ingest(
                    {
                        "platform": "codex",
                        "account": account,
                        "external_id": external_id,
                        "title": title or None,
                        "models": [model] if model else [],
                        "updated_at": previous["updated_at"],
                        "messages": [],
                    }
                )
        store.connection.execute(
            "INSERT OR REPLACE INTO checkpoints VALUES(?,?)",
            (state_key, serialized),
        )
    return cid


def collect_into(
    store: Store,
    platform: str,
    path: Path,
    account: str = "local",
) -> dict:
    if platform.lower() != "opencode":
        return _collect_into(store, platform, path, account, None)
    from .rust_opencode_legacy_json import LegacyJsonDecoder

    with LegacyJsonDecoder() as decoder:
        return _collect_into(store, platform, path, account, decoder)


def _collect_into(store, platform, path, account, legacy_decoder) -> dict:
    from .collectors import codex_rollout_files, codex_thread_metadata, collect, selected_source

    platform = platform.lower()
    if platform == "codex":
        from .rust_codex_first import collect_reviewed_codex

        reviewed = collect_reviewed_codex(store, path, account)
        if reviewed is not None:
            return reviewed
    elif platform == "opencode":
        from .rust_opencode_json import collect_wheel_opencode

        reviewed = collect_wheel_opencode(store, path, account)
        if reviewed is not None:
            return reviewed
    # Hash the selected source even when it is missing or inaccessible. Its
    # identity stays stable across failure/recovery, without retaining its path.
    path = Path(path).expanduser().absolute()
    source_id = hashlib.sha256(f"{platform}:{account}:{path}".encode()).hexdigest()[:16]
    try:
        path = selected_source(path)
        key = f"{platform}:{account}:{path}"
        opencode_json = False
        # An explicit session file references message/part files beyond its own mtime.
        explicit_session = platform == "opencode" and path.is_file() and path.suffix == ".json"
        if path.is_dir() and platform == "codex":
            files = codex_rollout_files(path)
            independent_files = True
        elif path.is_dir() and platform == "opencode" and not (path / "opencode.db").exists():
            files = _opencode_sessions(path)
            opencode_json = independent_files = bool(files)
            if not files:
                files = [path]
        else:
            files = [path]
            independent_files = False
    except OSError as error:
        category = (
            "source_missing"
            if isinstance(error, FileNotFoundError)
            else "source_permission"
            if isinstance(error, PermissionError)
            else "source_read"
        )
        _save_failures(store, source_id, {"scope": "source", "categories": [category]})
        raise
    ids = []
    failures = []
    unchanged_sources = 0
    sources_without_visible_messages = 0
    codex_archive_version = (
        store.connection.execute("PRAGMA main.data_version").fetchone()[0]
        if platform == "codex"
        else None
    )
    thread_metadata = codex_thread_metadata(path) if platform == "codex" else {}
    for file in files:
        relative = str(file.relative_to(path)) if independent_files else file.name
        try:
            fingerprint = _fingerprint(
                platform, path, file, relative, opencode_json or explicit_session
            )
        except (OSError, ValueError):
            failures.append(_file_failure(relative, "read"))
            continue
        file_key = f"{key}:{relative}" if independent_files else key
        checkpoint = store.connection.execute(
            "SELECT value FROM checkpoints WHERE key=?", (file_key,)
        ).fetchone()
        metadata_key = f"codex-source-conversations:{file_key}"
        known_ids = (
            store.connection.execute(
                "SELECT value FROM checkpoints WHERE key=?", (metadata_key,)
            ).fetchone()
            if platform == "codex"
            else None
        )
        if checkpoint and checkpoint[0] == fingerprint and (platform != "codex" or known_ids):
            # Refresh indexed titles without parsing unchanged JSONL. Pre-metadata
            # checkpoints are read once to establish this file's conversation IDs.
            if known_ids:
                try:
                    for external_id in json.loads(known_ids[0]):
                        cid = _refresh_codex_index(
                            store,
                            path,
                            account,
                            file_key,
                            external_id,
                            thread_metadata.get(external_id),
                            fingerprint,
                            known_ids[0],
                            selected_file=file if independent_files and file.parent == path else None,
                        )
                        if cid is not None:
                            ids.append(cid)
                except _CodexRolloutChanged:
                    failures.append(_file_failure(relative, "source_changed"))
                    continue
            unchanged_sources += 1
            continue
        # Keep enumeration, index refresh, unchanged accounting and failure
        # aggregation in this ordinary directory loop. A direct child has the
        # same stat fingerprint as an explicit file, but a distinct receipt key.
        # A dispatched worker error must escape the portable per-file handler:
        # its commit acknowledgement may have been lost.
        if (
            platform == "codex"
            and independent_files
            and not thread_metadata
            and file.parent == path
            and file.suffix == ".jsonl"
        ):
            native = collect_reviewed_codex(
                store, file, account,
                directory=(path, fingerprint, checkpoint[0] if checkpoint else None,
                           known_ids[0] if known_ids else None),
            )
            if native is not None:
                ids.extend(native["conversation_ids"])
                unchanged_sources += native["unchanged"]
                continue
        if (
            platform == "codex" and independent_files and thread_metadata
            and file.parent == path and file.suffix == ".jsonl" and checkpoint and known_ids
        ):
            from .rust_codex_index_refresh import refresh_indexed_child

            try:
                observed_ids = json.loads(known_ids[0])
            except (ValueError, TypeError):
                observed_ids = None
            if (
                isinstance(observed_ids, list) and len(observed_ids) == 1
                and isinstance(observed_ids[0], str) and observed_ids[0] in thread_metadata
            ):
                external_id = observed_ids[0]
                handled, cid = refresh_indexed_child(
                    store, path, file, account, external_id, thread_metadata[external_id],
                    fingerprint, known_ids[0], append_from=checkpoint[0],
                )
                if handled:
                    ids.append(cid)
                    continue
                # Do not feed an old stat/metadata observation to the portable
                # writer if the optional native inspection saw moving inputs.
                try:
                    stable = (
                        _fingerprint(platform, path, file, relative, False) == fingerprint
                        and codex_thread_metadata(path, external_id).get(external_id)
                        == thread_metadata[external_id]
                    )
                except (OSError, ValueError):
                    stable = False
                if not stable:
                    failures.append(_file_failure(relative, "source_changed"))
                    continue
        # Keep unconfirmed native writes outside the portable per-file
        # exception handler. Do not retry such a write in this invocation.
        if platform == "opencode" and independent_files and opencode_json:
            from .rust_opencode_mixed_write import write_mixed_unit

            receipt = write_mixed_unit(store, path, file, files, fingerprint, checkpoint, account)
            if receipt is not None:
                status = receipt["status"]
                if status == "written":
                    ids.append(receipt["conversation_id"])
                elif status == "unchanged":
                    unchanged_sources += 1
                else:
                    failures.append(_file_failure(relative, status))
                continue
        try:
            native = (legacy_decoder(path, file, fingerprint, account)
                      if legacy_decoder is not None and independent_files and opencode_json
                      else None)
            if native is not None:
                receipt = legacy_decoder.write(store, path, file, fingerprint, checkpoint, native)
                if receipt is not None:
                    status = receipt["status"]
                    if status == "written":
                        ids.append(receipt["conversation_id"])
                    elif status == "unchanged":
                        unchanged_sources += 1
                    else:
                        failures.append(_file_failure(relative, status))
                    continue
            conversations = native[0] if native is not None else None
            if conversations is None:
                conversations = collect(
                    platform,
                    file if independent_files else path,
                    account=account,
                    _index=thread_metadata if platform == "codex" else None,
                )
            with store.import_transaction():
                if native is not None:
                    # Preserve the exact per-file legacy receipt. A changed
                    # graph is deferred before any archive write or fallback.
                    try:
                        stable = _fingerprint(platform, path, file, relative, True) == fingerprint
                    except (OSError, ValueError):
                        stable = False
                    if not stable:
                        failures.append(_file_failure(relative, "source_changed"))
                        continue
                current = store.connection.execute(
                    "SELECT value FROM checkpoints WHERE key=?", (file_key,)
                ).fetchone()
                if current != checkpoint:
                    if current and current[0] == fingerprint:
                        # A competing importer already committed this version.
                        # The same rollout can have a newer Codex index snapshot.
                        unchanged_sources += 1
                    else:
                        # Keep the newer (or removed) checkpoint and retry later.
                        failures.append(_file_failure(relative, "source_changed"))
                    continue
                if (
                    codex_archive_version is not None
                    and conversations
                    and store.connection.execute("PRAGMA main.data_version").fetchone()[0]
                    != codex_archive_version
                    and any(
                        codex_thread_metadata(path, c["external_id"]).get(c["external_id"])
                        != thread_metadata.get(c["external_id"])
                        for c in conversations
                    )
                ):
                    # An archive writer may have refreshed the sidecar without
                    # moving the rollout checkpoint. Compare only the selected
                    # conversations, and only after an external archive commit.
                    failures.append(_file_failure(relative, "source_changed"))
                    continue
                accepted = [
                    store.ingest(c, reconcile_order=True, codex_snapshot=platform == "codex")
                    for c in conversations
                ]
                store.connection.execute(
                    "INSERT OR REPLACE INTO checkpoints VALUES(?,?)", (file_key, fingerprint)
                )
                if platform == "codex":
                    store.connection.execute(
                        "INSERT OR REPLACE INTO checkpoints VALUES(?,?)",
                        (metadata_key, json.dumps([c["external_id"] for c in conversations])),
                    )
                    store.connection.executemany(
                        "INSERT OR REPLACE INTO checkpoints VALUES(?,?)",
                        [
                            (
                                f"codex-index:{file_key}:{c['external_id']}",
                                json.dumps(thread_metadata[c["external_id"]], sort_keys=True),
                            )
                            for c in conversations
                            if c["external_id"] in thread_metadata
                        ],
                    )
            ids.extend(accepted)
            sources_without_visible_messages += not conversations
        except subprocess.TimeoutExpired:
            # Timeout exceptions can contain command paths and partial transcript
            # output. Persist only a bounded category, never the exception text.
            failures.append(_file_failure(relative, "timeout"))
        except (OSError, RuntimeError, ValueError, sqlite3.Error) as error:
            if legacy_decoder is not None:
                from .rust_opencode_legacy_json import LegacyWriteUnconfirmed
                if isinstance(error, LegacyWriteUnconfirmed):
                    raise
            failures.append(_file_failure(relative, "parse"))
    _save_failures(
        store,
        source_id,
        {
            "failed_files": len(failures),
            "categories": sorted({failure["category"] for failure in failures}),
        }
        if failures
        else None,
    )
    ids = list(dict.fromkeys(ids))
    return {
        "imported_conversations": len(ids),
        "conversation_ids": ids,
        "unchanged": bool(
            unchanged_sources and not ids and not failures and not sources_without_visible_messages
        ),
        "sources_without_visible_messages": sources_without_visible_messages,
        "failed_files": len(failures),
        "file_failures": failures,
    }


def _file_failure(relative: str, category: str) -> dict:
    return {"file_id": hashlib.sha256(relative.encode()).hexdigest()[:16], "category": category}


def _save_failures(store: Store, source_id: str, summary: dict | None):
    # Serialize the read/modify/write so two collectors cannot erase one
    # another's source diagnostics, including when one successfully recovers.
    with store.import_transaction():
        prior = store.get_setting("import_failures", [])
        remaining = [failure for failure in prior if failure.get("source_id") != source_id]
        if summary:
            remaining.append({"source_id": source_id, **summary})
        # Do not invalidate another collector's archive view when a poll
        # records exactly the same diagnostics.
        store.connection.execute(
            """INSERT INTO settings(key,value) VALUES('import_failures',?)
               ON CONFLICT(key) DO UPDATE SET value=excluded.value
               WHERE settings.value IS NOT excluded.value""",
            (json.dumps(remaining),),
        )
