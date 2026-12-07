"""Read-only preview of the narrow, never-entered v3 Markdown migration lane.

This is not a migration/apply API and cannot authorize publication. It describes
one caller-pinned SQLite snapshot, never present or absent objects at a provider.
"""

import fcntl
import hashlib
import hmac
import json
import os
import re
import sqlite3
import stat
import time
from contextlib import closing
from dataclasses import dataclass
from pathlib import Path

from .diagnostics import PublicInputError
from .rust_catalog import _BridgeError, _check_snapshot, _has_path
from .store import _validate_archive

_SEGMENT = re.compile(r"SEG-[0-9]{3,32}")
_KEY = re.compile(r"[0-9a-f]{64}")
_MAX_SNAPSHOT = 128 * 1024 * 1024
_MAX_JOBS = 1024
_MAX_BLOB = 8 * 1024 * 1024
_TOTAL_BYTES = 32 * 1024 * 1024
_STAGE_HOLDS = {
    "uploading": "unresolved_upload",
    "uncertain": "unresolved_upload",
    "registered": "registered_or_finalizing",
    "processing": "registered_or_finalizing",
    "ready": "registered_or_finalizing",
    "cleanup": "cleanup_required",
    "missing": "confirmed_missing_hold",
}
_JOBS = """
SELECT j.id,j.stage,j.segment_id,j.revision,j.title,j.new_source_id,j.prior_source_ids,
       j.old_source_ids,j.failure_phase,j.attempts,j.next_attempt,j.error,
       s.revision,s.state,s.content_hash,o.masking_policy,o.sha256,length(o.snapshot),
       CASE WHEN typeof(o.snapshot)='blob' AND length(o.snapshot)<=?
            THEN o.snapshot END,
       EXISTS(SELECT 1 FROM main.legacy_job_snapshots l WHERE l.job_id=j.id),
       EXISTS(SELECT 1 FROM main.checkpoints k WHERE k.key='markdown-upload-name:' || j.id),
       j.segment_id IN (SELECT r.segment_id FROM main.source_receipts r WHERE r.segment_id IS NOT NULL),
       EXISTS(SELECT 1 FROM main.source_map m WHERE m.segment_id=j.segment_id),
       EXISTS(
           SELECT 1 FROM main.sync_jobs previous
           WHERE previous.segment_id=j.segment_id AND previous.id!=j.id
             AND (
                previous.stage IS NOT 'superseded' OR previous.new_source_id IS NOT NULL
                OR previous.prior_source_ids IS NOT NULL OR previous.old_source_ids IS NOT '[]'
                OR previous.failure_phase IS NOT NULL OR previous.attempts IS NOT 0
                OR previous.next_attempt IS NOT 0 OR previous.error IS NOT NULL
                OR EXISTS(SELECT 1 FROM main.legacy_job_snapshots l WHERE l.job_id=previous.id)
                OR EXISTS(SELECT 1 FROM main.checkpoints k WHERE k.key='markdown-upload-name:' || previous.id)
             )
       ),
       EXISTS(
           SELECT 1 FROM main.segment_parents lineage
           WHERE lineage.segment_id=j.segment_id OR lineage.parent_id=j.segment_id
       )
FROM main.sync_jobs j LEFT JOIN main.segments s ON s.id=j.segment_id
LEFT JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
WHERE j.stage IS NULL OR j.stage NOT IN ('done','superseded')
LIMIT ?
"""


@dataclass(frozen=True)
class MaskingV4Plan:
    candidates: int = 0
    holds: tuple[str, ...] = ()

    @property
    def eligible(self) -> bool:
        """Only means that local migration evidence was not blocked in this snapshot."""
        return not self.holds


def plan_v4(db: sqlite3.Connection) -> MaskingV4Plan:
    """Preview a caller-owned, pinned, query-only SQLite snapshot; never commit it."""
    try:
        if not db.in_transaction or db.execute("PRAGMA query_only").fetchone()[0] != 1:
            return MaskingV4Plan(holds=("read_snapshot_required",))
        if db.execute("PRAGMA main.user_version").fetchone()[0] != 3:
            return MaskingV4Plan(holds=("unsupported_schema",))
        return _inspect(db)
    except (sqlite3.Error, ValueError, TypeError, IndexError, OverflowError):
        return MaskingV4Plan(holds=("invalid_snapshot",))


def _inspect(db: sqlite3.Connection) -> MaskingV4Plan:
    # A restore deliberately discards provider journals while retaining Markdown
    # history. A new pending row cannot prove that restored content was never sent.
    if db.execute("SELECT 1 FROM main.settings WHERE key='restored_from'").fetchone():
        return MaskingV4Plan(holds=("restored_history_requires_review",))

    tables = {
        row[0] for row in db.execute("SELECT name FROM main.sqlite_schema WHERE type='table'")
    }
    if (
        tables & {"google_docs_parts", "google_docs_publications"}
        or db.execute(
            """SELECT 1 FROM main.settings WHERE key IN ('docs_web_session','cold_archive_plan')
           UNION ALL SELECT 1 FROM main.checkpoints WHERE key GLOB 'docs-*' LIMIT 1"""
        ).fetchone()
    ):
        return MaskingV4Plan(holds=("docs_or_cold_archive_review",))
    if db.execute("SELECT 1 FROM main.source_map LIMIT 1").fetchone():
        return MaskingV4Plan(holds=("mapped_sources_require_review",))

    if db.execute(
        """SELECT 1 FROM main.registered_sources
           UNION ALL SELECT 1 FROM main.checkpoints
           WHERE key GLOB 'source-adoption:*' OR key GLOB 'remote-absence:*'
           LIMIT 1"""
    ).fetchone():
        # Provider activity may not have been recorded as a source map.
        return MaskingV4Plan(holds=("remote_registration_requires_review",))

    key_row = db.execute(
        "SELECT value FROM main.settings WHERE key='receipt_key' AND typeof(value)='text' "
        "AND length(CAST(value AS BLOB))=66"
    ).fetchone()
    key = json.loads(key_row[0]) if key_row else None
    if not isinstance(key, str) or not _KEY.fullmatch(key):
        return MaskingV4Plan(holds=("missing_v3_provenance",))
    secret = bytes.fromhex(key)
    total = candidates = 0
    holds = set()
    for count, row in enumerate(db.execute(_JOBS, (_MAX_BLOB, _MAX_JOBS + 1)), start=1):
        size = row[17]
        total += size or 0
        if count > _MAX_JOBS or total > _TOTAL_BYTES:
            return MaskingV4Plan(holds=("preview_limit",))
        if (reason := _job_hold(row, secret)) is not None:
            holds.add(reason)
        else:
            candidates += 1
    return MaskingV4Plan(candidates=candidates, holds=tuple(sorted(holds)))


def _job_hold(row, secret):
    (
        _id,
        stage,
        segment,
        revision,
        title,
        new_source,
        prior,
        old,
        phase,
        attempts,
        retry,
        error,
        current,
        state,
        content_hash,
        policy,
        sha,
        _size,
        snapshot,
        legacy,
        submitted,
        receipt,
        mapping,
        prior_jobs,
        merged_lineage,
    ) = row
    if stage not in ("pending", "blocked"):
        return _STAGE_HOLDS.get(stage, "unknown_job_stage")
    if (
        new_source is not None
        or prior is not None
        or old != "[]"
        or phase is not None
        or attempts != 0
        or retry != 0
        or error is not None
        or legacy
        or submitted
        or receipt
        or mapping
        or prior_jobs
    ):
        # Even '[]' is evidence when stored in prior_source_ids: the upload
        # entry was committed after observing an empty provider inventory.
        return "not_proven_never_entered_upload"
    if merged_lineage:
        # A fresh segment ID after merging does not prove that the same
        # content has never entered upload. Keep related segments out of this
        # narrow preview until the full lineage can be classified.
        return "merged_lineage_requires_review"
    if (
        type(revision) is not int
        or revision < 1
        or revision != current
        or state not in ("open", "sealed")
        or not isinstance(segment, str)
        or not _SEGMENT.fullmatch(segment)
        or not isinstance(content_hash, str)
        or not _KEY.fullmatch(content_hash)
        or policy != 3
        or not isinstance(sha, str)
        or not _KEY.fullmatch(sha)
        or not isinstance(snapshot, bytes)
        or not hmac.compare_digest(hashlib.sha256(snapshot).hexdigest(), sha)
        or title != f"{segment}-r{revision}-{sha[:16]}.md"
    ):
        return "missing_v3_provenance"
    # Verify the immutable snapshot's exact owner-generated v3 receipt marker;
    # body text and key never enter the plan. This is local evidence only.
    receipt_marker = hmac.new(
        secret, f"ai-memory-outbound\n3\n{segment}\n{revision}".encode(), hashlib.sha256
    ).hexdigest()
    if not any(
        snapshot.startswith(
            (
                f"---\nschema: {schema}\nsegment_id: {segment}\nmasking_policy: 3\n"
                f"archive_receipt: {receipt_marker}\n"
            ).encode()
        )
        for schema in (1, 2)
    ):
        return "missing_v3_provenance"
    # Retained outbound Markdown is serialized as UTF-8. The header and
    # stored digest alone do not establish that the whole copy is decodable.
    try:
        snapshot.decode("utf-8")
    except UnicodeDecodeError:
        return "missing_v3_provenance"
    return None


def _native_snapshot_plan(binary: Path, path: Path) -> MaskingV4Plan:
    from .rust_catalog import _run_local_rust, _unique_keys

    raw = _run_local_rust(
        [str(binary), "--owner-mask-migration-preview-v1", str(path)],
        child_errors=set(),
        response_limit=4096,
    )
    record = json.loads(raw, object_pairs_hook=_unique_keys)
    allowed = {
        "archive_unavailable", "not_memory_archive", "snapshot_required",
        "snapshot_not_private", "snapshot_changed", "snapshot_busy", "preview_limit",
        "invalid_snapshot", "unsupported_schema", "read_snapshot_required",
        "unsafe_owner_settings", "restored_history_requires_review",
        "docs_or_cold_archive_review", "mapped_sources_require_review",
        "remote_registration_requires_review", "missing_v3_provenance",
        "unknown_job_stage", "not_proven_never_entered_upload",
        "merged_lineage_requires_review", *_STAGE_HOLDS.values(),
    }
    if (
        type(record) is not dict
        or record.keys() != {
            "scope", "applied", "remote_verified", "candidate_jobs", "blocked"
        }
        or record["scope"] != "local_snapshot_only"
        or record["applied"] is not False
        or record["remote_verified"] is not False
        or type(record["candidate_jobs"]) is not int
        or not 0 <= record["candidate_jobs"] <= _MAX_JOBS
        or type(record["blocked"]) is not list
        or any(type(reason) is not str or reason not in allowed for reason in record["blocked"])
        or record["blocked"] != sorted(set(record["blocked"]))
    ):
        raise _BridgeError("invalid_snapshot")
    return MaskingV4Plan(record["candidate_jobs"], tuple(record["blocked"]))


def snapshot_plan(snapshot: Path) -> dict:
    """Project only the explicitly selected private, closed backup."""
    try:
        from ._native_helpers import bundled_helper

        path = Path(snapshot).expanduser().absolute()
        native = bundled_helper("memory-rust-cli")
        # The installed helper is the sole snapshot/lock owner for this path.
        # A failed native classification is a hold, not permission to retry
        # against a potentially changed file through a second reader.
        plan = _read_snapshot(path) if native is None else _native_snapshot_plan(native, path)
    except _BridgeError as error:
        code = str(error)
        plan = MaskingV4Plan(
            holds=(
                code
                if code
                in {
                    "archive_unavailable",
                    "not_memory_archive",
                    "snapshot_required",
                    "snapshot_not_private",
                    "snapshot_changed",
                    "snapshot_busy",
                    "preview_limit",
                }
                else "invalid_snapshot",
            )
        )
    except (AttributeError, OSError, sqlite3.Error, PublicInputError, RuntimeError, ValueError):
        plan = MaskingV4Plan(holds=("invalid_snapshot",))
    return {
        "scope": "local_snapshot_only",
        "applied": False,
        "remote_verified": False,
        "candidate_jobs": plan.candidates,
        "blocked": list(plan.holds),
    }


def _read_snapshot(path: Path) -> MaskingV4Plan:
    stamp = _closed_stamp(path)
    with os.fdopen(
        os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC), "rb"
    ) as source:
        try:
            fcntl.flock(source.fileno(), fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError:
            raise _BridgeError("snapshot_busy") from None
        info = os.fstat(source.fileno())
        if not stat.S_ISREG(info.st_mode) or _identity(info) != stamp:
            raise _BridgeError("snapshot_changed")
        if info.st_uid != os.geteuid() or info.st_nlink != 1 or info.st_mode & 0o077:
            raise _BridgeError("snapshot_not_private")
        if info.st_size > _MAX_SNAPSHOT:
            raise _BridgeError("preview_limit")
        data = source.read(_MAX_SNAPSHOT + 1)
        if len(data) != info.st_size or _identity(os.fstat(source.fileno())) != stamp:
            raise _BridgeError("snapshot_changed")

        # SQLite never reopens a possibly replaced pathname or creates sidecars.
        with closing(sqlite3.connect(":memory:")) as db:
            db.deserialize(data)
            db.execute("PRAGMA query_only=ON")
            db.execute("PRAGMA trusted_schema=OFF")
            db.execute("PRAGMA temp_store=MEMORY")
            db.execute("BEGIN")
            deadline = time.monotonic() + 2
            db.set_progress_handler(lambda: int(time.monotonic() > deadline), 10_000)
            _validate_archive(db)
            if db.execute(
                """SELECT 1 FROM main.sqlite_schema
                   WHERE type IN ('view','trigger') OR sql LIKE 'CREATE VIRTUAL TABLE%' LIMIT 1"""
            ).fetchone():
                return MaskingV4Plan(holds=("invalid_snapshot",))
            plan = plan_v4(db)
        try:
            after = _closed_stamp(path)
        except _BridgeError:
            raise _BridgeError("snapshot_changed") from None
        if after != stamp or _identity(os.fstat(source.fileno())) != stamp:
            raise _BridgeError("snapshot_changed")
    return plan


def _closed_stamp(path: Path):
    # A backup should have no Memory writer or detached worker lock, either.
    if any(
        _has_path(Path(f"{path}{suffix}"))
        for suffix in (".sync.lock", ".publish-request.lock", ".publish-worker.lock")
    ):
        raise _BridgeError("snapshot_required")
    return _check_snapshot(path)


def _identity(info):
    return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)
