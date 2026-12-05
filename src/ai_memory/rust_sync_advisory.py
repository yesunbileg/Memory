"""Project a closed portable backup into a provider-free Rust advisory request."""

from __future__ import annotations

import json
import re
import sqlite3
import time
from contextlib import closing
from pathlib import Path

from . import cold_archive
from .diagnostics import PublicInputError
from .revisions import SCHEMA_VERSION
from .rust_catalog import _BridgeError, _check_snapshot
from .store import Store, _validate_archive
from .web_docs_background import BACKGROUND_SESSION
from .web_docs_publication import DOCS_SETTING

_MAX_EPOCH = 253_402_300_799.0
_NOTEBOOK_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,127}\Z")
_V3_TABLES = {"outbound_revisions", "source_receipts", "legacy_job_snapshots", "registered_sources"}
_PREFLIGHT_ERRORS = {"archive_unavailable", "not_memory_archive", "snapshot_required"}
_ACTIVE_JOB_STAGES = {"uploading", "uncertain", "registered", "processing", "ready", "cleanup"}
_JOB_STAGES = _ACTIVE_JOB_STAGES | {"pending", "blocked", "missing"}


class SyncAdvisoryError(Exception):
    """Only the fixed code may cross the advisory boundary."""

    def __init__(self, code: str):
        super().__init__(code)
        self.code = code


def _stamp(path):
    try:
        return _check_snapshot(path)
    except _BridgeError as error:
        code = str(error)
        raise SyncAdvisoryError(
            code if code in _PREFLIGHT_ERRORS else "archive_unavailable"
        ) from None


def _epoch(value):
    return type(value) in (float, int) and 0 <= value <= _MAX_EPOCH


def _deadline(value):
    return value if value is None or _epoch(value) else "unknown"


def _project(conn, mode, now):
    # Store's constructor would chmod, switch to WAL and migrate.
    store = Store.__new__(Store)
    store.connection = conn
    notebook = store.get_setting("notebook_id")
    if notebook is None or notebook == "":
        binding = "unbound"
    elif type(notebook) is str and _NOTEBOOK_ID.fullmatch(notebook):
        binding = "bound"
    else:
        binding = "unknown"
    option = store.get_setting("tui_auto_sync", False)
    opted_in = option if type(option) is bool else None
    docs = store.get_setting(DOCS_SETTING)
    if docs is None or docs is False:
        docs_access = "not_needed"
    elif docs == BACKGROUND_SESSION or (type(docs) is int and docs > 0):
        docs_access = "unknown"
    else:
        docs_access = "route_unknown"

    status = store.status()
    auto_due = _deadline(store.auto_sync_due())
    job_evidence = conn.execute(
        """SELECT DISTINCT stage,new_source_id IS NOT NULL AS registered
            FROM sync_jobs WHERE stage NOT IN ('done','superseded','missing')"""
    ).fetchall()
    jobs = {row["stage"] for row in job_evidence}
    if conn.execute("SELECT 1 FROM sync_jobs WHERE stage='missing' LIMIT 1").fetchone():
        jobs.add("missing")
    has_registration = any(row["registered"] for row in job_evidence)
    runnable_queue = _deadline(
        conn.execute("""SELECT MIN(j.next_attempt) FROM sync_jobs j
            WHERE j.stage NOT IN ('done','superseded','missing')
            AND NOT EXISTS(SELECT 1 FROM sync_jobs hold
                WHERE hold.segment_id=j.segment_id AND hold.stage='missing')""").fetchone()[0]
    )
    # Manual mode does not borrow the auto timer. Some apparently pending
    # segments are missing-held or already have a job at a future time.
    hybrid_plan = (
        store.get_setting(cold_archive.PLAN)
        if docs and store.get_setting(cold_archive.ENABLED)
        else None
    )
    immediate = (
        bool(status["unassigned_messages"])
        or store._has_mapped_masking_replacement()
        or bool(
            conn.execute(
                """SELECT 1 FROM segments s LEFT JOIN source_map sm ON sm.segment_id=s.id
            WHERE s.state!='retired' AND s.id NOT IN (SELECT value FROM json_each(?))
            AND NOT EXISTS(SELECT 1 FROM sync_jobs hold WHERE hold.segment_id=s.id AND hold.stage='missing')
            AND (s.content_hash='' OR (
                (sm.source_id IS NULL OR sm.revision!=s.revision)
                AND NOT EXISTS(SELECT 1 FROM sync_jobs j WHERE j.segment_id=s.id AND j.revision=s.revision)))
            LIMIT 1""",
                (json.dumps(hybrid_plan["parents"] if hybrid_plan else []),),
            ).fetchone()
        )
    )
    has_docs_attempt = docs_access == "unknown" and (
        status["google_docs"]["updating_segments"] > 0
        or conn.execute("""SELECT 1 FROM google_docs_parts p JOIN segments s ON s.id=p.segment_id
            WHERE s.state!='retired' AND (p.creating=1 OR p.linking=1) LIMIT 1""").fetchone()
    )
    if not jobs <= _JOB_STAGES:
        recovery = "unknown"
    elif jobs & _ACTIVE_JOB_STAGES or has_registration or has_docs_attempt or hybrid_plan:
        recovery = "in_flight"
    elif "missing" in jobs and not immediate and runnable_queue is None and auto_due is None:
        recovery = "missing_only"
    else:
        recovery = "none"
    if immediate:
        manual_due = 0
    elif runnable_queue is not None:
        manual_due = runnable_queue
    elif status["sync_status"] == "pending" and recovery != "missing_only":
        manual_due = "unknown"
    else:
        manual_due = None
    import_failures = status["import_failures"]
    local_status = status["sync_status"]
    if recovery == "in_flight" and local_status in {"up_to_date", "no_sources"}:
        # Legacy status counters overlook a separate Docs recovery marker.
        # Do not send a contradictory idle+recovering wire request.
        local_status = "pending"
    return {
        "version": 1,
        "mode": mode,
        "now": now,
        "archive": "readable",
        "local_status": local_status,
        "unassigned_messages": status["unassigned_messages"],
        "pending_conversations": status["pending_conversations"],
        "pending_jobs": status["pending_jobs"],
        "eligible_sources": status["last_verified_remote"]["eligible_sources"],
        "import_failures": len(import_failures) if type(import_failures) is list else None,
        "recovery": recovery,
        "binding": binding,
        "opted_in": opted_in,
        "auto_due": auto_due,
        "manual_due": manual_due,
        # A stored login is not fresh proof of account or write permission.
        "notebook_access": "unknown",
        "docs_access": docs_access,
    }


def snapshot_facts(snapshot: Path, mode: str, *, now: float | None = None) -> dict:
    """Read one explicitly selected closed portable v3 Memory backup.

    The projection never mutates archives or contacts a provider. Its facts
    describe the selected copy rather than the current live archive.
    """
    if mode not in ("automatic", "manual"):
        raise SyncAdvisoryError("invalid_sync_mode")
    now = time.time() if now is None else now
    if not _epoch(now):
        raise SyncAdvisoryError("invalid_sync_clock")
    try:
        path = Path(snapshot).expanduser().absolute()
    except (OSError, RuntimeError, TypeError, ValueError):
        raise SyncAdvisoryError("archive_unavailable") from None
    before = _stamp(path)
    try:
        with closing(
            sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True, timeout=2)
        ) as conn:
            conn.row_factory = sqlite3.Row
            conn.executescript(
                "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;"
            )
            conn.execute("BEGIN")
            version = conn.execute("PRAGMA user_version").fetchone()[0]
            if not version:
                raise SyncAdvisoryError("not_memory_archive")
            if version != SCHEMA_VERSION:
                raise SyncAdvisoryError("unsupported_schema")
            _validate_archive(conn)
            tables = {
                row[0] for row in conn.execute("SELECT name FROM sqlite_schema WHERE type='table'")
            }
            if not _V3_TABLES <= tables:
                raise SyncAdvisoryError("not_memory_archive")
            facts = _project(conn, mode, now)
    except SyncAdvisoryError:
        raise
    except PublicInputError:
        raise SyncAdvisoryError("not_memory_archive") from None
    except (sqlite3.Error, OSError):
        raise SyncAdvisoryError("archive_unavailable") from None
    except (TypeError, ValueError, KeyError, IndexError, AttributeError, OverflowError):
        raise SyncAdvisoryError("invalid_sync_facts") from None
    try:
        after = _stamp(path)
    except SyncAdvisoryError:
        raise SyncAdvisoryError("snapshot_changed") from None
    if after != before:
        raise SyncAdvisoryError("snapshot_changed")
    return facts
