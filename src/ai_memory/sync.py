"""Single-worker persistent upload → verify → map → delete state machine."""

import asyncio
import json
import logging
import os
import re
import sqlite3
import stat
import tempfile
import time
from collections.abc import Callable
from contextlib import ExitStack, contextmanager, nullcontext, suppress
from pathlib import Path

from . import cold_archive, source_names
from .archive_files import prune_completed_snapshots
from .archive_lock import archive_lock, current_archive_lock_fd
from .diagnostics import failure_code
from .notebook import NotebookLMAdapter, NotebookLMError, validate_source_inventory
from .outbound_policy import OUTBOUND_POLICY
from .privacy import MASKING_POLICY, snapshot_sha256
from .private_io import sync_directory, write_private_text
from .publication import forget_inventory_omission, observe_inventory, ordinary_unready_cleanup
from .revisions import OutboundSnapshotConflict
from .rust_live_sync_clock import needs_local_preparation
from .rust_raw_outbound import RawOutboundRenderError
from .rust_sync_adopt_retained import adopt_retained
from .rust_sync_append_fresh import append_fresh
from .rust_sync_archive_queue import ArchiveQueue, NativeArchiveQueueError, select_archive_queue
from .rust_sync_checkpoint_wait import checkpoint_wait
from .rust_sync_claim_markdown import MarkdownWriterPool, claim_markdown
from .rust_sync_cleanup import CleanupPlanUnavailable, plan_cleanup, plan_markdown_cleanup
from .rust_sync_cycle import CycleAction, CycleOutcome, NativeCycleError, open_native_cycle
from .rust_sync_dispatch_journal import (
    BATCH_BLOCKING,
    MANUAL_REVIEW,
    RETRYABLE,
    DrainNext,
    Predispatch,
    native_drain_continuation,
    native_failure,
    native_predispatch,
    native_processing_failure,
    portable_drain_continuation,
    portable_predispatch,
    portable_processing_failure,
)
from .rust_sync_failure_receipt import record_sync_failure
from .rust_sync_finish_cleanup import (
    CleanupBindingChanged,
    capture_cleanup_detach,
    cleanup_detach_current,
    finish_cleanup,
)
from .rust_sync_holds import upload_holds
from .rust_sync_inventory_inprocess import (
    inventory_planner_available,
    inventory_planner_loaded,
    prepare_inventory_planner,
)
from .rust_sync_job import JobAction, NativeJobRouteError, open_native_job_router
from .rust_sync_link_ready import link_ready_source
from .rust_sync_queue_order import plan_queue
from .rust_sync_read_retry import observe_read_retry
from .rust_sync_readiness import (
    NativeReadinessError,
    ReadyAction,
    ReadyObserved,
    open_native_readiness,
)
from .rust_sync_reconcile import (
    MAX_CANDIDATES,
    Evidence,
    prepare_reconciliation,
    select_reconciliation,
)
from .rust_sync_register_upload import record_upload_registration
from .rust_sync_resume_ambiguous import resume_known_source
from .rust_sync_retry import rust_retry
from .rust_sync_supersede_unsent import supersede_unsent
from .segments import CapacityError, SegmentBuilder, SourceBudgetError
from .store import LOCAL_ONLY_DOT_SEGMENTS_SQL, Store, digest
from .sync_activity import observed_archive_file_identity, progress_fields, sync_activity
from .sync_schedule import read_hold_roots
from .sync_timing import dispatch_timing, provider_timing, reconcile_timing
from .web_docs_publication import DOCS_SETTING, docs_source_ownership, retain_docs_link_protection
from .web_docs_transport import DocsReconciliationRequired

logger = logging.getLogger(__name__)


class SourceQuota(RuntimeError):
    pass


class SpareSlotNeeded(RuntimeError):
    pass


class SnapshotError(RuntimeError):
    pass


class _DispatchDeferred(RuntimeError):
    """The selected job is no longer eligible; do not update its retry state."""


class _UnconfirmedMarkdown(_DispatchDeferred):
    """A dispatched transfer has no confirmed local body receipt."""

    def __init__(self, transport, source):
        super().__init__("Markdown upload receipt was not confirmed")
        witness = getattr(transport, "run_result_witness", None)
        self.witness = witness(source) if witness is not None else None


class _BoundSyncReadFailure(RuntimeError):
    """A retryable provider observation failed in an exact ordinary scope."""

    def __init__(self, kind, binding, *, journal_version=3, snapshot_sha=None, generation=None):
        super().__init__(kind)
        self.code = kind
        self.binding = binding
        self.journal_version = journal_version
        self.snapshot_sha = snapshot_sha
        self.generation = generation


_CLEANUP_READ_RETRIES = {
    "timeout", "TimeoutError", "network_error", "ConnectionError", "rate_limited", "auth_required",
}


class UploadUncertain(RuntimeError):
    pass


class _NoUncertainCandidate(UploadUncertain):
    """Validated inventory provides no candidate, rather than an ambiguous match."""

    code = "UploadUncertain"


def _filename(segment_id: str, revision: int, text: str) -> str:
    return f"{segment_id}-r{revision}-{snapshot_sha256(text)[:16]}.md"


def _record_outbound_conflict(result, error):
    result["blocked"].append({"segment_id": error.segment_id, "reason": error.code})
    result["deferred"] += 1


def _has_outbound_conflict(result):
    return any(item.get("reason") == OutboundSnapshotConflict.code for item in result["blocked"])


def republish(store, segment_id):
    """Local, explicit recovery authorization; never contacts the provider."""
    db = store.connection
    with archive_lock(store.path), db:
        row = db.execute(
            """SELECT sm.source_id FROM source_map sm
            JOIN segments s ON s.id=sm.segment_id
            WHERE sm.segment_id=? AND s.state!='retired' AND EXISTS (
            SELECT 1 FROM sync_jobs j WHERE j.segment_id=sm.segment_id AND j.stage='missing')""",
            (segment_id,),
        ).fetchone()
        if not row:
            raise ValueError("Select an active segment with a confirmed missing source")
        if store.get_setting(DOCS_SETTING):
            missing = db.execute(
                """SELECT p.source_id FROM google_docs_parts p JOIN source_receipts r USING(source_id)
                   WHERE p.segment_id=? AND r.remote_state='missing'""",
                (segment_id,),
            ).fetchall()
            for source in missing:
                retain_docs_link_protection(store, source[0])
            db.execute(
                """UPDATE google_docs_parts SET source_id=NULL,indexed_hash=NULL
                WHERE segment_id=? AND source_id IN
                    (SELECT source_id FROM source_receipts WHERE remote_state='missing')""",
                (segment_id,),
            )
        db.execute("DELETE FROM source_map WHERE segment_id=?", (segment_id,))
        forget_inventory_omission(db, segment_id)
        db.execute("UPDATE segments SET revision=revision+1 WHERE id=?", (segment_id,))
        db.execute(
            "UPDATE sync_jobs SET stage='pending',new_source_id=NULL,next_attempt=0,error=NULL WHERE segment_id=? AND stage='missing'",
            (segment_id,),
        )
    return {
        "republish_authorized": segment_id,
        "action": "Run sync to publish the current revision.",
    }


class SyncEngine:
    # Use the packaged owner for a fresh bounded batch when it admits the archive.
    _fresh_outbound_writer = None
    _fresh_outbound_prewarmer = None

    def __init__(
        self,
        store: Store,
        builder: SegmentBuilder,
        adapter,
        output_dir: Path,
        *,
        progress: Callable[[dict[str, str | int | float]], None] | None = None,
        docs_client=None,
        native_failure_writer=False,
        authenticated_resume_session=None,
    ):
        self.store, self.builder, self.adapter = store, builder, adapter
        self._authenticated_resume_session = authenticated_resume_session
        # Native durable failure journaling is an explicit qualified experiment.
        # A hold is sticky for this engine; do not automatically retry an
        # ambiguous handoff or an unqualified writer.
        self._native_failure_writer = native_failure_writer is True
        self._native_failure_hold = None
        self._markdown_writer_pool = None
        self._docs_ready_pool = None
        self.output_dir = Path(output_dir)
        self.progress = progress
        self._activity = None
        self._automatic = False
        self.docs_client = docs_client
        self.docs_write_payload_bytes = 0
        self._reset_progress()

    def _reset_progress(self):
        self._batch = None
        self._batch_serial = 0
        self._completed_jobs: set[int] = set()
        self._transfer_progress = {}
        self._last_phase = ("prepare", None)

    def _ack_payload(self, size, seconds, *, docs=False):
        size_key, time_key = (
            ("docs_write_bytes_acknowledged", "docs_write_seconds")
            if docs
            else ("upload_bytes_acknowledged", "upload_seconds")
        )
        sample = progress_fields({size_key: size, time_key: seconds})
        if sample:
            for key, value in sample.items():
                self._transfer_progress[key] = self._transfer_progress.get(key, 0) + value
            self._emit_progress(*self._last_phase)

    def _ack_docs_payload(self, size, seconds):
        self._ack_payload(size, seconds, docs=True)

    def _emit_progress(self, phase: str, segment_id: str | None = None) -> None:
        self._last_phase = phase, segment_id
        event = {"phase": phase, **self._transfer_progress}
        if self._batch is not None:
            processed, total, completed = self._batch
            event.update(
                batch_id=self._batch_serial,
                tasks_processed=processed,
                tasks_total=total,
                tasks_completed=completed,
            )
        if segment_id and re.fullmatch(r"SEG-[0-9]{3,}", segment_id):
            event["segment_id"] = segment_id
        if self._activity:
            self._activity(event)
        if self.progress:
            try:
                self.progress(event)
            except Exception:
                # Progress delivery is advisory. A closed consumer must not alter the queue.
                self.progress = None

    def _prepare_snapshot(self, segment_id: str, revision: int) -> tuple[str, str, str]:
        """Validate the local render, then make its immutable raw snapshot."""
        self._emit_progress("prepare", segment_id)
        segment = self.store.connection.execute(
            "SELECT revision,content_hash FROM segments WHERE id=?", (segment_id,)
        ).fetchone()
        if segment is None or segment["revision"] != revision:
            raise SnapshotError("Segment changed before its snapshot was validated")
        original = self.builder.render(segment_id)
        if digest(original) != segment["content_hash"]:
            raise SnapshotError("Segment changed before its snapshot was validated")
        text = self.builder.render_outbound(segment_id)
        limit = (
            cold_archive.MAX_WORDS
            if cold_archive.markdown_segment(self.store, segment_id)
            else 500_000
        )
        if len(text.split()) > limit:
            raise SnapshotError("Snapshot exceeds the source word ceiling")
        title = _filename(segment_id, revision, text)
        return original, text, title

    _prepare_snapshot_contract = _prepare_snapshot

    def _prepare_native_verified_snapshot(self, segment_id: str, revision: int) -> tuple[str, str]:
        """The reserved Rust transaction already verified the exact original."""
        self._emit_progress("prepare", segment_id)
        text = self.builder.render_outbound_native(segment_id)
        if text is None:
            # Formatter admission is not policy approval. A supported V
            # witness can use the authoritative portable formatter, but the
            # final bytes must pass the same gate before any commit vote.
            text = self.builder.render_outbound(segment_id)
        if len(text.split()) > 500_000:
            raise SnapshotError("Snapshot exceeds the source word ceiling")
        return text, _filename(segment_id, revision, text)

    def _write_snapshot(self, title: str, text: str, *, segment_id: str) -> Path:
        self.output_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
        path = self.output_dir / title

        def check_existing() -> None:
            try:
                fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
                try:
                    info = os.fstat(fd)
                    if stat.S_ISREG(info.st_mode):
                        expected = text.encode("utf-8")
                        if info.st_size == len(expected):
                            with os.fdopen(fd, "rb", closefd=False) as existing:
                                if existing.read(len(expected) + 1) == expected:
                                    return
                finally:
                    os.close(fd)
            except FileNotFoundError:
                raise
            except OSError:
                pass
            raise OutboundSnapshotConflict(segment_id)

        try:
            check_existing()
        except FileNotFoundError:
            # A previous run can leave a complete file before SQLite commits.
            # Never overwrite it, including a file that arrives after our check.
            try:
                write_private_text(path, text, overwrite=False)
            except FileExistsError:
                try:
                    check_existing()
                except FileNotFoundError:
                    raise OutboundSnapshotConflict(segment_id) from None
                sync_directory(path.parent)
        else:
            # A previous create can leave exact bytes after directory sync
            # failed. Reusing them must not acknowledge an unsynced entry.
            sync_directory(path.parent)
        return path

    def _migrate_pending_snapshot(self, job):
        """Replace a legacy unredacted pending snapshot after validating it exactly."""
        original, safe_text, safe_title = self._prepare_snapshot(job["segment_id"], job["revision"])
        old_title = job["title"]
        old_path = self.output_dir / old_title
        old_title_for_original = (
            f"{job['segment_id']}-r{job['revision']}-{digest(original)[:16]}.md"
        )
        if self.docs_client is None and type(self.builder) is SegmentBuilder:
            from .rust_sync_pending_revision import (
                PendingRevisionUnconfirmed,
                commit_pending_revision,
            )

            native = commit_pending_revision(
                self.store, job, content_hash=digest(original), legacy_title=old_title_for_original,
                text=safe_text, title=safe_title, output=self.output_dir, stage=self._write_snapshot,
            )
            if native is True:
                return
            if native is False:
                raise PendingRevisionUnconfirmed(job["segment_id"])
        if not old_path.exists():
            saved = self.store.connection.execute(
                "SELECT snapshot FROM legacy_job_snapshots WHERE job_id=? AND title=?",
                (job["id"], old_title),
            ).fetchone()
            if saved:
                self._write_snapshot(
                    old_title, bytes(saved[0]).decode("utf-8"), segment_id=job["segment_id"]
                )
        self.store.save_outbound(job["segment_id"], job["revision"], safe_text)
        if old_title == safe_title:
            self._write_snapshot(safe_title, safe_text, segment_id=job["segment_id"])
            return
        if old_path.exists():
            current_text = old_path.read_bytes().decode("utf-8")
            if current_text != original or old_title != old_title_for_original:
                raise SnapshotError("Pending snapshot differs from its validated revision")

        self._write_snapshot(safe_title, safe_text, segment_id=job["segment_id"])
        with self.store.connection:
            self.store.connection.execute(
                """UPDATE sync_jobs SET title=?,stage='pending',error=NULL,next_attempt=0,attempts=0
                WHERE id=?""",
                (safe_title, job["id"]),
            )
        old_path.unlink(missing_ok=True)

    def _carry_old_sources(self, segment_id, source_ids):
        """Attach cleanup IDs to the next live replacement in a segment lineage."""
        source_ids = list(dict.fromkeys(source_ids))
        if not source_ids:
            return True
        row = self.store.connection.execute(
            """WITH RECURSIVE descendants(id,depth) AS (
                   SELECT ?,0
                   UNION ALL
                   SELECT sp.segment_id,d.depth+1 FROM segment_parents sp
                   JOIN descendants d ON sp.parent_id=d.id
               )
               SELECT j.id,j.old_source_ids FROM sync_jobs j
               JOIN segments s ON s.id=j.segment_id
               JOIN descendants d ON d.id=j.segment_id
               WHERE s.state!='retired' AND j.revision=s.revision
                 AND j.stage NOT IN ('missing','superseded')
                 AND (j.stage!='done' OR EXISTS (
                       SELECT 1 FROM source_map sm JOIN source_receipts r USING(source_id)
                       WHERE sm.segment_id=j.segment_id AND sm.revision=j.revision
                       AND sm.source_id=j.new_source_id AND r.remote_state='ready'))
               ORDER BY (j.stage='done'),d.depth,j.id DESC LIMIT 1""",
            (segment_id,),
        ).fetchone()
        if row is None:
            return False
        old_ids = list(dict.fromkeys(json.loads(row["old_source_ids"]) + source_ids))
        with self.store.connection:
            self.store.connection.execute(
                """UPDATE sync_jobs SET old_source_ids=?,
                   stage=CASE WHEN stage='done' THEN 'cleanup' ELSE stage END
                   WHERE id=?""",
                (json.dumps(old_ids), row["id"]),
            )
        return True

    async def _prove_legacy_inflight(self, job) -> bytes | None:
        """An ID or matching title alone is not proof that this upload landed."""
        source_id = job["new_source_id"]
        if not source_id or not self._owns(source_id):
            return None
        title = job["title"]
        prefix = re.escape(f"{job['segment_id']}-r{job['revision']}-")
        if not re.fullmatch(prefix + r"[a-f0-9]{16,64}\.md", title):
            return None
        saved = self.store.connection.execute(
            "SELECT snapshot FROM legacy_job_snapshots WHERE job_id=? AND title=?",
            (job["id"], title),
        ).fetchone()
        path = self.output_dir / title
        if path.is_symlink():
            return None
        try:
            raw = path.read_bytes() if path.is_file() else None
            if saved is not None:
                if raw is not None and raw != saved[0]:
                    return None
                raw = saved[0]
            if not raw:
                return None
            text = raw.decode("utf-8")
        except (OSError, UnicodeError):
            return None
        suffix = title.removeprefix(f"{job['segment_id']}-r{job['revision']}-").removesuffix(".md")
        if not (digest(text).startswith(suffix) or snapshot_sha256(raw).startswith(suffix)):
            return None
        self._emit_progress("reconcile", job["segment_id"])
        try:
            matches = [
                s
                for s in await self._list_sources(timing_stage="legacy_inventory")
                if s["id"] == source_id
            ]
            if len(matches) != 1 or matches[0]["title"] != source_names.submitted_markdown_name(
                self.store, job
            ):
                return None
            with provider_timing("legacy_source_proof"):
                observed = await self.adapter.get_source_text(source_id)
            return raw if observed == text else None
        except (NotebookLMError, ConnectionError, TimeoutError):
            return None

    async def _migrate_inflight_snapshot(self, job):
        """Prepare a legacy replacement only outside an unresolved upload attempt."""
        db = self.store.connection
        saved = db.execute(
            "SELECT snapshot FROM outbound_revisions WHERE segment_id=? AND revision=? AND masking_policy=?",
            (job["segment_id"], job["revision"], OUTBOUND_POLICY),
        ).fetchone()
        if saved:
            # Current-format jobs already have immutable validated bytes independently of files.
            path = self.output_dir / job["title"]
            if job["stage"] not in ("registered", "ready") and not path.exists():
                self._write_snapshot(
                    job["title"], bytes(saved[0]).decode("utf-8"), segment_id=job["segment_id"]
                )
            return
        legacy = await self._prove_legacy_inflight(job)
        if legacy is None:
            # Preserve the original ID and bytes for a future evidence-only check.
            with db:
                db.execute("UPDATE sync_jobs SET stage='uncertain' WHERE id=?", (job["id"],))
            raise UploadUncertain("Legacy upload lacks ownership or content evidence")
        old_ids = json.loads(job["old_source_ids"])
        old_ids.append(job["new_source_id"])
        with db:
            db.execute(
                "INSERT OR IGNORE INTO legacy_job_snapshots(job_id,title,snapshot) VALUES(?,?,?)",
                (job["id"], job["title"], legacy),
            )
            archived = db.execute(
                "SELECT title,snapshot FROM legacy_job_snapshots WHERE job_id=?", (job["id"],)
            ).fetchone()
            if tuple(archived) != (job["title"], legacy):
                raise SnapshotError("Legacy snapshot conflicts with the original archive")
        current = db.execute(
            "SELECT revision,state FROM segments WHERE id=?", (job["segment_id"],)
        ).fetchone()
        if current["revision"] != job["revision"] or current["state"] == "retired":
            if old_ids and not self._carry_old_sources(job["segment_id"], old_ids):
                raise SnapshotError("Stale upload has no active replacement")
            with db:
                db.execute(
                    "UPDATE sync_jobs SET stage='superseded',error=NULL WHERE id=?", (job["id"],)
                )
            job["stage"] = "superseded"
            return
        _, safe_text, safe_title = self._prepare_snapshot(job["segment_id"], job["revision"])
        if safe_title == job["title"] and safe_text.encode("utf-8") != legacy:
            raise SnapshotError("Replacement title collides with the original archive")
        self._write_snapshot(safe_title, safe_text, segment_id=job["segment_id"])
        with db:
            self.store.save_outbound(job["segment_id"], job["revision"], safe_text)
            db.execute(
                """UPDATE sync_jobs SET title=?,stage='pending',new_source_id=NULL,
                 old_source_ids=?,error=NULL,next_attempt=0 WHERE id=?""",
                (safe_title, json.dumps(list(dict.fromkeys(old_ids))), job["id"]),
            )
        if job["title"] != safe_title:
            (self.output_dir / job["title"]).unlink(missing_ok=True)
        job.update(
            title=safe_title,
            stage="pending",
            new_source_id=None,
            old_source_ids=json.dumps(old_ids),
        )

    def _legacy_upload_holds(self, *, include_identified=True):
        """Keep older ambiguous sends from being bypassed by a new revision or merge."""
        held = {
            row[0]
            for row in self.store.connection.execute(
                """WITH RECURSIVE held(id) AS (
                    SELECT j.segment_id FROM sync_jobs j
                    WHERE j.stage IN ('uploading','uncertain','processing','registered','ready')
                      AND (? OR j.new_source_id IS NULL)
                      AND NOT EXISTS (
                        SELECT 1 FROM outbound_revisions o
                        WHERE o.segment_id=j.segment_id AND o.revision=j.revision
                          AND o.masking_policy=?
                      )
                    UNION
                    SELECT p.segment_id FROM segment_parents p JOIN held h ON p.parent_id=h.id
                )
                SELECT id FROM held""",
                (include_identified, OUTBOUND_POLICY),
            )
        }
        # A cold compaction plan only attaches lineage after new sources are ready.
        plan = self.store.get_setting(cold_archive.PLAN)
        if plan and held.intersection(plan["parents"]):
            held.update(plan["children"])
        return held

    def _local_only_dot_segments(self):
        return {row[0] for row in self.store.connection.execute(LOCAL_ONLY_DOT_SEGMENTS_SQL)}

    def _contains_local_only_dot(self, segment_id):
        return bool(
            self.store.connection.execute(
                f"SELECT 1 FROM ({LOCAL_ONLY_DOT_SEGMENTS_SQL}) WHERE segment_id=?",
                (segment_id,),
            ).fetchone()
        )

    def _dispatch_upload_holds(self, *, native=True, cutover_only=False):
        """Fence new sends while any earlier attempt could already be remote."""
        db = self.store.connection
        roots = read_hold_roots(db, cutover_only=cutover_only)
        local_only = set() if cutover_only else self._local_only_dot_segments()
        if not roots:
            return local_only
        edges = set(
            tuple(row) for row in db.execute("SELECT parent_id,segment_id FROM segment_parents")
        )
        plan = self.store.get_setting(cold_archive.PLAN)
        if plan:
            edges.update(
                (parent, child) for parent in plan["parents"] for child in plan["children"]
            )
        return (
            upload_holds(
                roots,
                edges,
                native=native,
                use_inprocess=self.docs_client is None and inventory_planner_loaded(),
            )
            | local_only
        )

    def _migrate_mapped_sources(self, held):
        """Schedule a replacement when an older archive mapped an unredacted source."""
        db = self.store.connection
        with db:
            db.execute(
                """UPDATE segments SET revision=revision+1
                WHERE state!='retired' AND id NOT IN (SELECT value FROM json_each(?))
                AND NOT EXISTS(SELECT 1 FROM sync_jobs j WHERE j.segment_id=segments.id AND j.stage='missing') AND EXISTS (SELECT 1 FROM source_map sm
                  WHERE sm.segment_id=segments.id AND sm.revision=segments.revision
                    AND NOT EXISTS (SELECT 1 FROM source_receipts r WHERE r.source_id=sm.source_id
                    AND r.masking_policy IN (?,?)))""",
                (json.dumps(sorted(held)), MASKING_POLICY, OUTBOUND_POLICY),
            )

    async def _recover_terminal_upload_failure(self, job):
        """Retry a known failed upload body without adopting or deleting its partial source."""
        if (
            job["stage"] != "processing"
            or not job["new_source_id"]
            or job["failure_phase"] != "upload"
            or job["error"] not in {"network_error", "timeout", "upload_registration_failed"}
        ):
            return
        partial_id = job["new_source_id"]
        self._emit_progress("reconcile", job["segment_id"])
        sources = await self._list_sources(timing_stage="terminal_failure_inventory")
        partial = next((source for source in sources if source["id"] == partial_id), None)
        if partial and partial["title"] != source_names.submitted_markdown_name(self.store, job):
            mapped = self.store.connection.execute(
                "SELECT 1 FROM source_map WHERE source_id=?", (partial_id,)
            ).fetchone()
            if mapped:
                raise SnapshotError("Registered source title mismatch; mapped source retained")
            with self.store.connection:
                self.store.connection.execute(
                    "UPDATE sync_jobs SET stage='pending',new_source_id=NULL WHERE id=?",
                    (job["id"],),
                )
            job.update(stage="pending", new_source_id=None)
            return
        if partial and partial.get("ready"):
            return

        old_ids = list(dict.fromkeys(json.loads(job["old_source_ids"]) + [partial_id]))
        with self.store.connection:
            self.store.connection.execute(
                """UPDATE sync_jobs SET stage='pending',new_source_id=NULL,old_source_ids=?
                WHERE id=?""",
                (json.dumps(old_ids), job["id"]),
            )
        job.update(
            stage="pending",
            new_source_id=None,
            old_source_ids=json.dumps(old_ids),
        )

    def _enqueue_entries(self, segment_ids):
        db = self.store.connection
        from .rust_sync_enqueue_plan import enqueue_plan

        planned = enqueue_plan(self.store, segment_ids) if OUTBOUND_POLICY == MASKING_POLICY else None
        if planned is not None:
            # Migrating an old pending file can end the caller's SQLite
            # transaction. A cached missing job or row ID cannot survive
            # that boundary, even if a subsequent write starts a new one.
            cached = db.in_transaction
            for row, job_id in planned:
                if not cached:
                    current = db.execute(
                        "SELECT * FROM sync_jobs WHERE segment_id=? AND revision=?",
                        (row["id"], row["revision"]),
                    ).fetchone()
                else:
                    current = (
                        db.execute("SELECT * FROM sync_jobs WHERE id=?", (job_id,)).fetchone()
                        if job_id is not None
                        else None
                    )
                yield row, current
                cached = cached and db.in_transaction
            return
        # An identified attempt may need an already-staged successor to
        # receive cleanup ownership. Preparing it is not permission to send.
        held = self._legacy_upload_holds(include_identified=False) | self._local_only_dot_segments()
        plan = self.store.get_setting(cold_archive.PLAN)
        parents = set(plan["parents"]) if plan else set()
        rows = db.execute(
            """SELECT s.* FROM segments s LEFT JOIN source_map sm ON s.id=sm.segment_id
               WHERE s.state!='retired' AND s.content_hash!=''
                 AND NOT EXISTS(SELECT 1 FROM sync_jobs j WHERE j.segment_id=s.id AND j.stage='missing')
                 AND (sm.source_id IS NULL OR sm.revision!=s.revision) ORDER BY s.rowid"""
        ).fetchall()
        for row in rows:
            if (
                row["id"] in held
                or row["id"] in parents
                or (segment_ids is not None and row["id"] not in segment_ids)
            ):
                continue
            existing = db.execute(
                "SELECT * FROM sync_jobs WHERE segment_id=? AND revision=?",
                (row["id"], row["revision"]),
            ).fetchone()
            yield row, existing

    def _advance_unstarted_masked_jobs(self):
        """Only proven unstarted policy-3 jobs may become a fresh raw revision."""
        db = self.store.connection
        with db:
            db.execute("BEGIN IMMEDIATE")
            # A Docs job may still be pending after the editor received bytes.
            # The Markdown proof below cannot establish a Docs job was unsent.
            if self.docs_client is not None or self.store.get_setting(DOCS_SETTING) or db.execute(
                """SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table'
                    AND name IN ('google_docs_parts','google_docs_publications'))
                    OR EXISTS(SELECT 1 FROM checkpoints WHERE key>='docs-' AND key<'docs.')"""
            ).fetchone()[0]:
                return
            db.execute(
                """UPDATE segments SET revision=revision+1
                   WHERE state IN ('open','sealed') AND content_hash!=''
                     AND EXISTS(
                       SELECT 1 FROM sync_jobs j JOIN outbound_revisions o
                         ON o.segment_id=j.segment_id AND o.revision=j.revision
                       WHERE j.segment_id=segments.id AND j.revision=segments.revision
                         AND o.masking_policy=? AND j.stage IN ('pending','blocked')
                         AND j.attempts=0 AND j.new_source_id IS NULL
                         AND j.prior_source_ids IS NULL AND j.old_source_ids='[]'
                         AND j.error IS NULL AND j.failure_phase IS NULL
                         AND NOT EXISTS(SELECT 1 FROM checkpoints c WHERE c.key IN
                           ('markdown-attempt-binding:'||j.id,'markdown-upload-name:'||j.id)))
                     AND NOT EXISTS(SELECT 1 FROM sync_jobs j
                       WHERE j.segment_id=segments.id AND j.stage IN
                         ('missing','uploading','uncertain','registered','processing','ready','cleanup'))
                     AND NOT EXISTS(SELECT 1 FROM outbound_revisions o
                       WHERE o.segment_id=segments.id AND o.revision>segments.revision)""",
                (MASKING_POLICY,),
            )

    def _enqueue(self, *, segment_ids=None, prewarmed_writer=None):
        db = self.store.connection
        if segment_ids is None:
            if OUTBOUND_POLICY != MASKING_POLICY:
                self._advance_unstarted_masked_jobs()
            successor = None
            if self.docs_client is None and OUTBOUND_POLICY == MASKING_POLICY:
                from .rust_sync_successor import prepare_legacy_successors

                successor = prepare_legacy_successors(self.store)
            if successor is False:
                raise SnapshotError("Legacy successor preparation was not confirmed")
            if successor is None:
                self._migrate_mapped_sources(
                    self._legacy_upload_holds() | self._local_only_dot_segments()
                )

        def use_prewarmed(_store, candidates, prepare, write):
            return prewarmed_writer.claim(candidates, prepare, write)

        writer = use_prewarmed if prewarmed_writer is not None else self._fresh_outbound_writer
        if (
            writer is not None
            and segment_ids is None
            and self.docs_client is None
            and type(self.builder) is SegmentBuilder
        ):
            native = writer(
                self.store,
                lambda: self._enqueue_entries(segment_ids),
                self._prepare_snapshot,
                self._write_snapshot,
                **({"native_files": True} if writer is append_fresh and type(self) is SyncEngine
                   and self.output_dir == self.store.workspace / "sync" else {}),
            )
            if native is True:
                return
            if native is False:
                raise SnapshotError("Fresh outbound batch commit was not confirmed")
        with db:
            db.execute("BEGIN IMMEDIATE")
            visited = set()
            entries = iter(self._enqueue_entries(segment_ids))
            while (entry := next(entries, None)) is not None:
                row, existing = entry
                key = (row["id"], row["revision"])
                if key in visited:
                    continue
                visited.add(key)
                if existing:
                    if (
                        existing["stage"] in ("pending", "blocked")
                        and not existing["new_source_id"]
                        and not self._legacy_policy_snapshot(existing)
                    ):
                        self._migrate_pending_snapshot(existing)
                    if not db.in_transaction:
                        # Legacy migration commits before removing the old file.
                        # Take a new write reservation and rebuild the remaining
                        # selection, not just the next job ID, before preparing
                        # any more immutable snapshots.
                        entries.close()
                        db.execute("BEGIN IMMEDIATE")
                        entries = iter(self._enqueue_entries(segment_ids))
                    continue
                _, text, title = self._prepare_snapshot(row["id"], row["revision"])
                self.store.save_outbound(row["id"], row["revision"], text)
                db.execute(
                    "INSERT INTO sync_jobs(segment_id,revision,title) VALUES(?,?,?)",
                    (row["id"], row["revision"], title),
                )
                # Keep immutable raw snapshots only while a revision needs sync/reconciliation.
                self._write_snapshot(title, text, segment_id=row["id"])

    def _owns(self, source_id):
        if not isinstance(source_id, str) or not source_id:
            return False
        provenance = docs_source_ownership(self.store, source_id)
        if provenance is not None:
            return provenance == "created"
        if self._adopted(source_id):
            return False
        return self._has_registration(source_id)

    def _adopted(self, source_id):
        return bool(
            self.store.connection.execute(
                "SELECT 1 FROM checkpoints WHERE key=?", (f"source-adoption:{source_id}",)
            ).fetchone()
        )

    def _has_registration(self, source_id):
        return bool(
            self.store.connection.execute(
                """SELECT 1 FROM registered_sources WHERE source_id=?
               UNION SELECT 1 FROM source_receipts WHERE source_id=?""",
                (source_id, source_id),
            ).fetchone()
        )

    def _old_sources(self, segment_id):
        sources = [
            r[0]
            for r in self.store.connection.execute(
                """WITH RECURSIVE ancestors(id) AS (
            SELECT ? UNION SELECT sp.parent_id FROM segment_parents sp JOIN ancestors a ON sp.segment_id=a.id)
            SELECT sm.source_id FROM source_map sm JOIN ancestors a ON a.id=sm.segment_id""",
                (segment_id,),
            )
        ]
        if self.docs_client is not None:
            sources.extend(
                r[0]
                for r in self.store.connection.execute(
                    """WITH RECURSIVE ancestors(id) AS (
                SELECT ? UNION SELECT sp.parent_id FROM segment_parents sp JOIN ancestors a ON sp.segment_id=a.id)
                SELECT p.source_id FROM google_docs_parts p JOIN ancestors a ON a.id=p.segment_id
                WHERE p.source_id IS NOT NULL""",
                    (segment_id,),
                )
            )
        return list(dict.fromkeys(sources))

    async def _publish_docs(self, job):
        from .web_docs_publication import DocsPublisher
        from .web_docs_transport import DocsWebError

        db = self.store.connection
        segment, revision = job["segment_id"], job["revision"]
        if self._contains_local_only_dot(segment):
            return None
        snapshot = db.execute(
            """SELECT snapshot,sha256,masking_policy FROM outbound_revisions
            WHERE segment_id=? AND revision=?""",
            (segment, revision),
        ).fetchone()
        if (
            not snapshot
            or snapshot["masking_policy"] != OUTBOUND_POLICY
            or not isinstance(raw := snapshot["snapshot"], bytes)
        ):
            raise OutboundSnapshotConflict(segment)
        try:
            text = raw.decode("utf-8")
        except UnicodeError:
            raise OutboundSnapshotConflict(segment) from None
        sha = snapshot_sha256(raw)
        if sha != snapshot["sha256"] or _filename(segment, revision, text) != job["title"]:
            raise OutboundSnapshotConflict(segment)
        old = list(dict.fromkeys(json.loads(job["old_source_ids"]) + self._old_sources(segment)))
        with db:
            db.execute("BEGIN IMMEDIATE")
            if self._pending_snapshot_changed(job["id"]):
                raise SnapshotError("Pending segment changed before Google Docs publication")
            if segment in self._dispatch_upload_holds(native=False):
                return None
            self._check_outbound_approval(job, raw, sha)

        def protect_publication():
            if self._pending_snapshot_changed(job["id"]):
                raise SnapshotError("Pending segment changed during Google Docs publication")
            if segment in self._dispatch_upload_holds(native=False):
                raise UploadUncertain("An earlier upload remains unresolved")
            self._check_outbound_approval(job, raw, sha)

        publisher = DocsPublisher(
            self.store,
            self.adapter,
            self.docs_client,
            self._emit_progress,
            on_write=self._ack_docs_payload,
            before_mutation=protect_publication,
            pending_claim=(segment, revision, job["id"], job["title"], sha),
        )
        plan = self.store.get_setting(cold_archive.PLAN)
        quota_predecessors = list(old)
        if plan and segment in plan["children"]:
            for parent in plan["parents"]:
                quota_predecessors.extend(self._old_sources(parent))
        replaceable = [
            source_id for source_id in dict.fromkeys(quota_predecessors) if self._owns(source_id)
        ]
        try:
            sources = await publisher.publish(
                segment,
                text,
                replaceable=replaceable,
            )
        except DocsWebError as error:
            if error.code == "SourceQuota":
                raise SourceQuota(str(error)) from None
            if error.code == "SpareSlotNeeded":
                raise SpareSlotNeeded(str(error)) from None
            raise
        finally:
            self.docs_write_payload_bytes += publisher.write_payload_bytes
        # Publication eligibility changes atomically with all parts of this revision.
        with db:
            db.execute("BEGIN IMMEDIATE")
            protect_publication()
            for source in sources:
                self.store.attest_source(source, segment, revision)
            db.execute(
                "INSERT OR REPLACE INTO source_map VALUES(?,?,?)", (segment, sources[0], revision)
            )
            db.execute(
                """UPDATE google_docs_publications SET ready_revision=?,updating=0,part_count=?
                WHERE segment_id=?""",
                (revision, len(sources), segment),
            )
            db.execute(
                """UPDATE sync_jobs SET stage='cleanup',new_source_id=?,old_source_ids=?,
                error=NULL WHERE id=?""",
                (sources[0], json.dumps([sid for sid in old if sid not in sources]), job["id"]),
            )
        return dict(db.execute("SELECT * FROM sync_jobs WHERE id=?", (job["id"],)).fetchone())

    @staticmethod
    def _verify_mapped_failure_binding(db, expected_binding):
        from .rust_sync_direct_reconciliation import verify_inventory_binding

        try:
            verify_inventory_binding(db, expected_binding)
        except NotebookLMError:
            raise _DispatchDeferred("Mapped failure binding changed; reconcile afresh") from None

    def _requeue_failed_mapping(self, mapping, *, expected_binding=None):
        """Requeue a confirmed processing failure without losing cleanup obligations."""
        db = self.store.connection
        with db:
            if expected_binding is not None:
                if not db.in_transaction:
                    db.execute("BEGIN IMMEDIATE")
                self._verify_mapped_failure_binding(db, expected_binding)
            db.execute("DELETE FROM source_map WHERE source_id=?", (mapping["source_id"],))
            job = db.execute(
                "SELECT * FROM sync_jobs WHERE segment_id=? AND new_source_id=?",
                (mapping["segment_id"], mapping["source_id"]),
            ).fetchone()
            if job:
                db.execute(
                    """UPDATE sync_jobs SET stage='pending',new_source_id=NULL,
                    error=NULL,next_attempt=0,attempts=0 WHERE id=?""",
                    (job["id"],),
                )
        self._enqueue()
        # Keep the failed ID until its replacement is verified.
        self._carry_old_sources(mapping["segment_id"], [mapping["source_id"]])

    def _queue_unready_sources(self, segment_ids, *, use_inprocess=False):
        if not segment_ids:
            return
        # Any part can make the publication unavailable. The job stays anchored
        # to its primary mapping so cleanup checks the complete revision.
        db = self.store.connection
        with db:
            if use_inprocess and not db.in_transaction:
                db.execute("BEGIN IMMEDIATE")
            mappings = db.execute(
                "SELECT * FROM source_map WHERE segment_id IN (SELECT value FROM json_each(?))",
                (json.dumps(sorted(segment_ids)),),
            ).fetchall()
            if use_inprocess and ordinary_unready_cleanup(db, mappings):
                return
            for mapping in mappings:
                db.execute(
                    """INSERT OR IGNORE INTO sync_jobs
                    (segment_id,revision,title,stage,new_source_id)
                    VALUES(?,?,?,'cleanup',?)""",
                    (
                        mapping["segment_id"],
                        mapping["revision"],
                        f"{mapping['segment_id']}-r{mapping['revision']}-check.md",
                        mapping["source_id"],
                    ),
                )
                db.execute(
                    """UPDATE sync_jobs SET stage='cleanup',new_source_id=?,
                    error=NULL,attempts=0,next_attempt=0
                    WHERE segment_id=? AND revision=? AND stage='done'""",
                    (mapping["source_id"], mapping["segment_id"], mapping["revision"]),
                )

    async def _list_sources(self, *, resident_preflight=False, timing_stage="notebook_inventory"):
        """Reject ambiguous inventory before recording readiness or acting on absence."""
        with provider_timing(timing_stage):
            sources = await self.adapter.list_sources()
        if resident_preflight and self._ordinary_inventory_preflight():
            return validate_source_inventory(sources, resident_preflight=True)
        return validate_source_inventory(sources)

    def _ordinary_inventory_preflight(self, *, require_loaded=True):
        # Exclude active and historical Docs stores. This route cannot
        # authorize a retry or act on any Google Docs evidence.
        return (
            (not require_loaded or inventory_planner_loaded())
            and self.docs_client is None
            and not self.store.get_setting(DOCS_SETTING)
            and not self.store.connection.execute(
                """SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table'
                               AND name IN ('google_docs_parts','google_docs_publications'))
                   OR EXISTS(SELECT 1 FROM checkpoints WHERE key>='docs-' AND key<'docs.')
                   OR EXISTS(SELECT 1 FROM sync_jobs WHERE failure_phase='google_docs_cutover')"""
            ).fetchone()[0]
        )

    async def _reconcile_mapped_sources(self):
        if not self.store.connection.execute("SELECT 1 FROM source_map LIMIT 1").fetchone():
            return []
        if self.docs_client is not None and self.store.get_setting(DOCS_SETTING):
            from .web_docs_background import BackgroundDocsTransport

            # Only warm a real background driver when stable local candidates
            # exist. Provider inventory still decides whether any read is due.
            if isinstance(self.docs_client, BackgroundDocsTransport):
                stable_mirror = self.store.connection.execute(
                    """SELECT 1 FROM google_docs_parts p
                       JOIN google_docs_publications d USING(segment_id)
                       WHERE d.updating=0 AND p.part<d.part_count AND p.document_id IS NOT NULL
                         AND p.written_hash=p.indexed_hash LIMIT 1"""
                ).fetchone()
                if stable_mirror:
                    async with self.docs_client.overlap_reconciliation_start():
                        return await self._observe_mapped_sources()
        return await self._observe_mapped_sources()

    async def _observe_mapped_sources(self):
        # An inventory exception is unknown state, never proof of absence.
        load = None
        docs_enabled = bool(self.store.get_setting(DOCS_SETTING))
        expected_binding = None
        if self.docs_client is None and not docs_enabled:
            from .rust_sync_direct_reconciliation import capture_inventory_binding

            expected_binding = capture_inventory_binding(self.store.connection)
        docs_ready_lease = None
        ready_binding = None
        ready_packaged = None
        if docs_enabled and os.environ.get("AI_MEMORY_EXPERIMENT_DOCS_READY_WRITER") == "1":
            from .rust_docs_ready_writer import begin_ready_docs_observation, refresh_ready_docs

            docs_ready_lease = self._docs_ready_pool
            ready_binding = begin_ready_docs_observation(self.store, docs_ready_lease)
        elif docs_enabled:
            from .rust_docs_ready_writer import (
                begin_packaged_docs_observation,
                refresh_packaged_ready_docs,
            )

            ready_packaged = begin_packaged_docs_observation(self.store)
        resident = inventory_planner_loaded()
        if not resident and inventory_planner_available():
            # Overlap the checked local ABI load with the independent list.
            load = asyncio.create_task(asyncio.to_thread(prepare_inventory_planner))
        try:
            observed = (
                await self._list_sources(resident_preflight=True)
                if self._ordinary_inventory_preflight()
                else await self._list_sources()
            )
            sources = {source["id"]: source for source in observed}
            if load is not None and (
                load.done() or (self.docs_client is None and not docs_enabled)
            ):
                # A cold plain sync must not take the portable path merely
                # because the fresh list completed before the packaged loader.
                with suppress(Exception):
                    resident = await load
        finally:
            if load is not None:
                if not load.done():
                    load.cancel()
                elif not load.cancelled():
                    # Retrieve local loader failure even if the list raised.
                    load.exception()
        docs_refreshed = None
        if ready_binding is not None:
            docs_refreshed = refresh_ready_docs(
                self.store, ready_binding, sources, docs_ready_lease
            )
        elif ready_packaged is not None:
            docs_refreshed = refresh_packaged_ready_docs(self.store, ready_packaged, sources)
        if docs_refreshed is None:
            use_inprocess = resident and self.docs_client is None and not docs_enabled
            ordinary = use_inprocess and self._ordinary_inventory_preflight()
            self._queue_unready_sources(
                observe_inventory(
                    self.store,
                    list(sources.values()),
                    use_inprocess=use_inprocess,
                    use_grouped_resident=resident and docs_enabled,
                    resident_preflight=ordinary,
                    reconcile_batch=ordinary,
                    expected_binding=expected_binding,
                ),
                use_inprocess=use_inprocess,
            )
        if self.docs_client is not None:
            from .web_docs_publication import DocsPublisher

            publisher = DocsPublisher(
                self.store, self.adapter, self.docs_client, self._emit_progress
            )
            return await publisher.reconcile_mirrors(sources)
        return []

    def _source_id_reserved(self, source_id):
        return bool(
            self.store.connection.execute(
                """SELECT 1 FROM source_map WHERE source_id=?
                   UNION ALL SELECT 1 FROM sync_jobs WHERE new_source_id=? LIMIT 1""",
                (source_id, source_id),
            ).fetchone()
            or self._has_registration(source_id)
            or self._adopted(source_id)
            or docs_source_ownership(self.store, source_id) is not None
        )

    async def _prove_uncertain_registration(
        self, job, sources, text: str, excluded_ids: set[str]
    ) -> str:
        """A title selects candidates; exactly one new and unclaimed ID proves a match."""
        try:
            prior = json.loads(job["prior_source_ids"])
        except (TypeError, ValueError, RecursionError):
            prior = None
        if (
            type(prior) is not list
            or not isinstance(sources, list)
            or len(prior) > MAX_CANDIDATES
            or len(sources) > MAX_CANDIDATES
            or any(not isinstance(value, str) or not value for value in prior)
            or len(set(prior)) != len(prior)
        ):
            raise UploadUncertain("Missing complete upload evidence; no retry or deletion")
        title = source_names.submitted_markdown_name(self.store, job)
        try:
            candidates, session = prepare_reconciliation(
                prior,
                excluded_ids,
                sources,
                title,
                use_inprocess=(
                    self.docs_client is None
                    and inventory_planner_loaded()
                    and not self.store.get_setting(DOCS_SETTING)
                ),
            )
        except ValueError:
            raise UploadUncertain("Inconsistent upload evidence; no retry or deletion") from None
        evidence = []
        for source_id in candidates:
            with provider_timing("uncertain_source_proof"):
                observed = await self.adapter.get_source_text(source_id)
            if not isinstance(observed, str):
                evidence.append(Evidence.UNREADABLE)
            elif observed != text:
                evidence.append(Evidence.NO_MATCH)
            elif self._source_id_reserved(source_id):
                evidence.append(Evidence.EXACT_CLAIMED)
            else:
                evidence.append(Evidence.EXACT_UNCLAIMED)
        if session is not None:
            # A concurrent Docs mode change cannot broaden the resident route.
            selected = (
                session.select(evidence)
                if self.docs_client is None and not self.store.get_setting(DOCS_SETTING)
                else None
            )
        else:
            selected = select_reconciliation(
                evidence,
                use_inprocess=(
                    self.docs_client is None
                    and inventory_planner_loaded()
                    and not self.store.get_setting(DOCS_SETTING)
                ),
            )
        if selected is None:
            if not candidates and all(
                source["id"] in prior or source["id"] in excluded_ids
                or isinstance(source.get("title"), str) and bool(source["title"].strip())
                for source in sources
            ):
                raise _NoUncertainCandidate("Could not prove exactly one upload; no retry or deletion")
            raise UploadUncertain("Could not prove exactly one upload; no retry or deletion")
        return candidates[selected]

    def _record_registration(self, job, source_id, old_ids, *, adopted=False):
        db = self.store.connection
        previous_sources = json.dumps(old_ids)
        with db:
            if adopted:
                db.execute("BEGIN IMMEDIATE")
                if self._source_id_reserved(source_id):
                    raise UploadUncertain("Source identity already has local ownership evidence")
                changed = db.execute(
                    """UPDATE sync_jobs SET stage='processing',new_source_id=?,old_source_ids=?,
                       failure_phase='finalize_uncertain'
                       WHERE id=? AND stage IN ('uploading','uncertain')
                         AND new_source_id IS NULL AND prior_source_ids IS ? AND title=?""",
                    (source_id, previous_sources, job["id"], job["prior_source_ids"], job["title"]),
                ).rowcount
                if changed != 1:
                    raise UploadUncertain("Earlier upload evidence changed before reconciliation")
                db.execute(
                    "INSERT INTO checkpoints(key,value) VALUES(?, 'discovered')",
                    (f"source-adoption:{source_id}",),
                )
            else:
                if job["new_source_id"] is None:
                    # Legacy adapters return their ID after transfer. Never
                    # attest an identity previously reserved by another job.
                    db.execute("BEGIN IMMEDIATE")
                    if self._source_id_reserved(source_id):
                        raise UploadUncertain("Returned source identity is already reserved")
                db.execute("INSERT OR IGNORE INTO registered_sources VALUES(?)", (source_id,))
                db.execute(
                    """UPDATE sync_jobs SET stage='registered',new_source_id=?,old_source_ids=?,
                       failure_phase=NULL WHERE id=?""",
                    (source_id, previous_sources, job["id"]),
                )
        job.update(new_source_id=source_id, old_source_ids=previous_sources)

    async def _delete_verified(self, source_id, *, verify_binding=None):
        if not self._owns(source_id):
            raise SnapshotError("Source deletion requires verified ownership")
        try:
            await self.adapter.delete(source_id)
        except Exception as exc:
            if failure_code(exc) != "remote_missing":
                raise
        finally:
            if verify_binding is not None:
                verify_binding()
        try:
            inventory = await self._list_sources()
        finally:
            if verify_binding is not None:
                verify_binding()
        if any(source["id"] == source_id for source in inventory):
            raise NotebookLMError(
                "NotebookLM source removal is not yet confirmed.", "failed_source_cleanup"
            )
        return inventory

    async def _upload_and_record(
        self, job, path, old_ids, payload_bytes, snapshot_sha, *, transport=None
    ):
        db = self.store.connection
        title = source_names.submitted_markdown_name(self.store, job)
        claim = db.execute("SELECT * FROM sync_jobs WHERE id=?", (job["id"],)).fetchone()
        before = claim["prior_source_ids"]
        prior_ids = set(json.loads(before or "[]"))
        native_registration_failed = False
        from .rust_sync_direct_reconciliation import capture_inventory_binding

        registration_binding = capture_inventory_binding(db)[2]
        registration_identity = observed_archive_file_identity(self.store.path)
        registration_lock = current_archive_lock_fd(self.store.path)

        def new_registration(source_id):
            return isinstance(source_id, str) and bool(source_id) and source_id not in prior_ids

        def record_before_transfer(source_id):
            nonlocal native_registration_failed
            if not new_registration(source_id) or job["new_source_id"] is not None:
                raise UploadUncertain("File registration did not return a new source identity")
            native = None
            if transport is not None:
                native = record_upload_registration(
                    self.store, claim, source_id, title, snapshot_sha, transport=transport
                )
            if native is False:
                # The SDK wraps callback errors and may attach the rejected ID.
                # An unconfirmed native outcome cannot be salvaged as a fresh
                # ID in the exception path or permit another upload.
                native_registration_failed = True
                raise UploadUncertain("File registration did not durably match the upload claim")
            if native is True:
                job["new_source_id"] = source_id
                return
            with db:
                db.execute("BEGIN IMMEDIATE")
                live = db.execute("SELECT * FROM sync_jobs WHERE id=?", (job["id"],)).fetchone()
                approved = db.execute(
                    "SELECT masking_policy,sha256,snapshot FROM outbound_revisions WHERE segment_id=? AND revision=?",
                    (job["segment_id"], job["revision"]),
                ).fetchone()
                if (
                    live is None or tuple(live) != tuple(claim)
                    or approved is None or approved["masking_policy"] != OUTBOUND_POLICY
                    or approved["sha256"] != snapshot_sha
                    or snapshot_sha256(approved["snapshot"]) != snapshot_sha
                    or capture_inventory_binding(db)[2] != registration_binding
                    or observed_archive_file_identity(self.store.path) != registration_identity
                    or current_archive_lock_fd(self.store.path) != registration_lock
                ):
                    native_registration_failed = True
                    raise UploadUncertain("Registration binding changed before transfer")
                if self._source_id_reserved(source_id):
                    # Inventory can temporarily omit an earlier registration.
                    # Its durable local ownership must stop transfer anyway.
                    raise UploadUncertain("File registration returned an already reserved identity")
                db.execute("INSERT OR IGNORE INTO registered_sources VALUES(?)", (source_id,))
                db.execute(
                    "UPDATE sync_jobs SET new_source_id=? WHERE id=?", (source_id, job["id"])
                )
            job["new_source_id"] = source_id

        try:
            tracked = getattr(self.adapter, "upload_tracked", None)
            started = time.monotonic()
            if tracked is None:
                source_id = await self.adapter.upload(path, title)
            else:
                source_id = await tracked(path, title, record_before_transfer)
            elapsed = time.monotonic() - started
            if not new_registration(source_id) or (tracked and source_id != job["new_source_id"]):
                raise UploadUncertain("Upload returned an unverified source identity")
            if transport is None:
                self._record_registration(job, source_id, old_ids)
        except Exception as exc:
            # notebooklm-py carries registration IDs on partial upload failures.
            partial = (
                None
                if native_registration_failed
                else job["new_source_id"] or getattr(exc, "source_id", None)
            )
            definitely_not_sent = not native_registration_failed and getattr(
                exc, "definitely_not_sent", False
            )
            if (
                transport is not None
                and not native_registration_failed
                and not definitely_not_sent
                and partial == job["new_source_id"]
                and new_registration(partial)
                and (body_failure := failure_code(exc)) in {"timeout", "network_error"}
            ):
                settled = transport.finish_body(partial, failure=body_failure)
                if settled is True:
                    # The existing failure scheduler still owns retry timing.
                    raise
                if settled is False:
                    raise _UnconfirmedMarkdown(transport, partial) from None
            with db:
                db.execute("BEGIN IMMEDIATE")
                reserved_elsewhere = isinstance(partial, str) and (
                    partial != job["new_source_id"]
                    and (partial in prior_ids or self._source_id_reserved(partial))
                )
                if new_registration(partial) and not reserved_elsewhere:
                    db.execute("INSERT OR IGNORE INTO registered_sources VALUES(?)", (partial,))
                    db.execute(
                        """UPDATE sync_jobs SET new_source_id=?,stage='processing',failure_phase=?,error=?
                        WHERE id=?""",
                        (
                            partial,
                            "upload" if definitely_not_sent else "finalize_uncertain",
                            failure_code(exc),
                            job["id"],
                        ),
                    )
                else:
                    db.execute(
                        "UPDATE sync_jobs SET stage=? WHERE id=?",
                        (
                            "pending"
                            if definitely_not_sent and not reserved_elsewhere
                            else "uncertain",
                            job["id"],
                        ),
                    )
            raise
        if transport is not None:
            final = transport.finish_body(source_id)
            if final is False:
                # Keep the exact earlier registered ID. A restart independently
                # checks readiness/content; neither side repeats the upload body.
                raise _UnconfirmedMarkdown(transport, source_id)
            if final is None:
                self._record_registration(job, source_id, old_ids)
            else:
                job.update(new_source_id=source_id, old_source_ids=json.dumps(old_ids))
        self._ack_payload(payload_bytes, elapsed)

    async def _finish_registration_before_stopping(
        self, job, path, old_ids, payload_bytes, snapshot_sha, *, transport=None
    ):
        # Keep the lock and adapter until the in-flight write has recorded its outcome.
        operation = asyncio.create_task(
            self._upload_and_record(
                job, path, old_ids, payload_bytes, snapshot_sha, transport=transport
            )
        )
        try:
            await asyncio.shield(operation)
        except asyncio.CancelledError:
            with suppress(Exception):
                await asyncio.shield(operation)
            raise

    def _pending_snapshot_changed(self, job_id: int) -> bool:
        """An unsent job can be rebuilt after capture changes its local segment."""
        return bool(
            self.store.connection.execute(
                """SELECT 1 FROM sync_jobs j JOIN segments s ON s.id=j.segment_id
                   WHERE j.id=? AND j.new_source_id IS NULL
                     AND j.stage IN ('pending','blocked','superseded')
                     AND (j.stage='superseded' OR s.state='retired'
                          OR s.revision!=j.revision OR s.content_hash='')""",
                (job_id,),
            ).fetchone()
        )

    def _fresh_capture_invalidated_snapshot(self, job, text):
        """Recognize only a never-dispatched, still-exact historical snapshot.

        This permits rebuilding, not using the invalidated inventory or claiming
        an upload. The ordinary preparation and publication fences run again.
        """
        db = self.store.connection
        live = db.execute("SELECT * FROM sync_jobs WHERE id=?", (job["id"],)).fetchone()
        if (
            live is None or dict(live) != job
            or job["stage"] != "pending" or job["attempts"] != 0
            or job["new_source_id"] is not None or job["prior_source_ids"] is not None
            or job["old_source_ids"] != "[]" or job["failure_phase"] is not None
            or job["error"] is not None
            or self._contains_local_only_dot(job["segment_id"])
            or not self._pending_snapshot_changed(job["id"])
        ):
            return False
        raw = text.encode("utf-8")
        return db.execute(
            """SELECT 1 FROM outbound_revisions o
               WHERE o.segment_id=? AND o.revision=? AND o.masking_policy=?
                 AND o.sha256=? AND o.snapshot=?
                 AND NOT EXISTS(SELECT 1 FROM sync_jobs j WHERE j.segment_id=o.segment_id
                     AND (j.stage IN ('missing','uploading','uncertain','registered','processing','ready','cleanup')
                          OR j.new_source_id IS NOT NULL OR j.prior_source_ids IS NOT NULL))
                 AND NOT EXISTS(SELECT 1 FROM source_map m WHERE m.segment_id=o.segment_id)
                 AND NOT EXISTS(SELECT 1 FROM source_receipts r WHERE r.segment_id=o.segment_id)
                 AND NOT EXISTS(SELECT 1 FROM sync_jobs j JOIN checkpoints c
                     ON c.key IN ('markdown-attempt-binding:'||j.id,'markdown-upload-name:'||j.id)
                     WHERE j.segment_id=o.segment_id)""",
            (job["segment_id"], job["revision"], OUTBOUND_POLICY, snapshot_sha256(raw), raw),
        ).fetchone() is not None

    def _eligible_preupload_journal(self, job, binding):
        # Admit only a current first publication with no previous source or
        # dispatch evidence. Rust repeats this classification under its lock.
        if (
            not all(binding[2][:2])
            or binding[2][4] is not None
            or self.store.get_setting(cold_archive.PLAN)
            or not self._ordinary_inventory_preflight(require_loaded=False)
            or job["stage"] not in {"pending", "blocked"}
            or job["failure_phase"] is not None
            or job["new_source_id"] is not None
            or job["prior_source_ids"] is not None
            or job["old_source_ids"] != "[]"
        ):
            return False
        return self.store.connection.execute(
            """SELECT 1 FROM segments s WHERE s.id=? AND s.revision=?
               AND s.state IN ('open','sealed') AND NOT EXISTS(
                   SELECT 1 FROM source_map WHERE segment_id=s.id)
               AND NOT EXISTS(SELECT 1 FROM source_receipts WHERE segment_id=s.id)
               AND NOT EXISTS(SELECT 1 FROM segment_parents WHERE segment_id=s.id)
               AND NOT EXISTS(SELECT 1 FROM sync_jobs j WHERE j.segment_id=s.id
                   AND (j.stage IN ('missing','uploading','uncertain','registered','processing','ready','cleanup')
                        OR j.new_source_id IS NOT NULL OR j.prior_source_ids IS NOT NULL
                        OR j.old_source_ids!='[]' OR j.failure_phase IS NOT NULL))
               AND NOT EXISTS(SELECT 1 FROM sync_jobs j JOIN checkpoints c
                   ON c.key IN ('markdown-attempt-binding:'||j.id,'markdown-upload-name:'||j.id)
                   WHERE j.segment_id=s.id)""",
            (job["segment_id"], job["revision"]),
        ).fetchone() is not None

    def _check_outbound_approval(self, job, raw, sha):
        """Recheck the selected job and exact authorized bytes before publication."""
        row = self.store.connection.execute(
            """SELECT COALESCE(o.masking_policy=? AND o.sha256=? AND o.snapshot=?, 0)
               FROM sync_jobs j
               JOIN segments s ON s.id=j.segment_id AND s.revision=j.revision
               LEFT JOIN outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
               WHERE j.id=? AND j.segment_id=? AND j.revision=? AND j.title=?
                 AND j.stage=? AND j.stage IN ('pending','blocked') AND j.new_source_id IS NULL
                 AND j.prior_source_ids IS ? AND j.old_source_ids=?
                 AND s.state IN ('open','sealed') AND s.content_hash<>''""",
            (
                OUTBOUND_POLICY,
                sha,
                raw,
                job["id"],
                job["segment_id"],
                job["revision"],
                job["title"],
                job["stage"],
                job["prior_source_ids"],
                job["old_source_ids"],
            ),
        ).fetchone()
        if row is None:
            raise _DispatchDeferred
        if not row[0]:
            raise OutboundSnapshotConflict(job["segment_id"])

    def _unmapped_read_retryable(self, job, source_id, stage, phase):
        if not self._ordinary_inventory_preflight():
            return False
        native = observe_read_retry(self, job, source_id, stage, phase)
        if native is not None:
            return native
        return self.store.connection.execute(
            """SELECT 1 FROM sync_jobs j
          JOIN segments s ON s.id=j.segment_id AND s.revision=j.revision
          JOIN outbound_revisions o ON o.segment_id=j.segment_id
            AND o.revision=j.revision AND o.masking_policy=?
          JOIN registered_sources r ON r.source_id=j.new_source_id
          WHERE j.id=? AND j.new_source_id=? AND j.stage=?
            AND j.failure_phase IS ? AND j.old_source_ids='[]'
            AND s.state IN ('open','sealed')
            AND NOT EXISTS(SELECT 1 FROM source_map
              WHERE source_id=r.source_id OR segment_id=j.segment_id)
            AND NOT EXISTS(SELECT 1 FROM source_receipts WHERE source_id=r.source_id)
            AND NOT EXISTS(SELECT 1 FROM sync_jobs
              WHERE new_source_id=r.source_id AND id!=j.id)
            AND NOT EXISTS(SELECT 1 FROM checkpoints
              WHERE key IN ('markdown-attempt-binding:'||j.id,
                 'source-adoption:'||r.source_id,'docs-link-ownership:'||r.source_id))
            AND CASE WHEN json_valid(j.prior_source_ids)
              THEN json_type(j.prior_source_ids)='array'
                AND NOT EXISTS (SELECT 1 FROM json_each(j.prior_source_ids)
                  WHERE type!='text' OR value=r.source_id)
              ELSE 0 END
          """,
            (OUTBOUND_POLICY, job["id"], source_id, stage, phase),
        ).fetchone() is not None

    async def _process(self, job) -> bool:
        with ExitStack() as resources:
            return await self._process_scoped(job, resources)

    def _legacy_policy_snapshot(self, job):
        row = self.store.connection.execute(
            "SELECT masking_policy FROM outbound_revisions WHERE segment_id=? AND revision=?",
            (job["segment_id"], job["revision"]),
        ).fetchone()
        return row is not None and row[0] == MASKING_POLICY

    async def _process_scoped(self, job, resources) -> bool:
        adopted_transport = None
        db = self.store.connection
        job = dict(job)
        if self._contains_local_only_dot(job["segment_id"]):
            return False
        entered_stage = job["stage"]
        if entered_stage != "cleanup" and self._legacy_policy_snapshot(job):
            current = db.execute(
                "SELECT revision,state FROM segments WHERE id=?", (job["segment_id"],)
            ).fetchone()
            if (
                entered_stage in {"pending", "blocked"} and job["attempts"] == 0
                and job["new_source_id"] is None and job["prior_source_ids"] is None
                and job["old_source_ids"] == "[]" and job["failure_phase"] is None
                and job["error"] is None
                and current is not None and current["revision"] != job["revision"]
            ):
                with db:
                    db.execute(
                        "UPDATE sync_jobs SET stage='superseded' WHERE id=? AND stage=?",
                        (job["id"], entered_stage),
                    )
                return False
            raise _DispatchDeferred("Historical publication requires reconciliation")
        # Only attempts with a durable bound-attempt marker enter this
        # protocol. Never backfill an account identity from a legacy row.
        # Once tagged, an unfinished attempt may not fall through to v1
        # linkage, legacy readiness or upload, even on an unsupported stage.
        if (
            entered_stage
            in {"pending", "blocked", "uploading", "uncertain", "processing", "registered", "ready"}
            and db.execute(
                "SELECT 1 FROM checkpoints WHERE key=?",
                (f"markdown-attempt-binding:{job['id']}",),
            ).fetchone()
        ):
            source = job["new_source_id"]
            supported = (
                self.docs_client is None
                and not self.store.get_setting(DOCS_SETTING)
                and not self.store.get_setting(cold_archive.PLAN)
                and job["old_source_ids"] == "[]"
                and source is not None
                and not db.execute(
                    "SELECT 1 FROM segment_parents WHERE segment_id=?",
                    (job["segment_id"],),
                ).fetchone()
            )
            if supported:
                self._emit_progress("reconcile", job["segment_id"])
                # This span includes local proof and commit as well as provider waits.
                with provider_timing("authenticated_resume"):
                    resumed = await resume_known_source(
                        self.store,
                        job,
                        self._authenticated_resume_session,
                        adopted=self._adopted(source),
                    )
                if resumed:
                    # Linkage committed together with the phase repair; the
                    # existing next dispatch owns cleanup, not another upload.
                    return False
            raise _DispatchDeferred("Authenticated restart linkage not confirmed")
        path = self.output_dir / job["title"]
        current = db.execute(
            "SELECT revision,state FROM segments WHERE id=?", (job["segment_id"],)
        ).fetchone()
        if (
            job["stage"] in ("pending", "blocked")
            and not job["new_source_id"]
            and (current["revision"] != job["revision"] or current["state"] == "retired")
        ):
            native = (
                supersede_unsent(self.store, job, current) if self.docs_client is None else None
            )
            if native is False:
                raise _DispatchDeferred("Stale unsent revision supersession was not confirmed")
            if native is None:
                old_ids = json.loads(job["old_source_ids"])
                if old_ids and not self._carry_old_sources(job["segment_id"], old_ids):
                    raise SnapshotError("Stale upload cleanup has no active replacement job")
                with db:
                    db.execute("UPDATE sync_jobs SET stage='superseded' WHERE id=?", (job["id"],))
            path.unlink(missing_ok=True)
            return False
        if job["stage"] in ("uploading", "processing", "uncertain", "registered", "ready"):
            await self._migrate_inflight_snapshot(job)
            if job["stage"] == "superseded":
                return False
            path = self.output_dir / job["title"]
        await self._recover_terminal_upload_failure(job)
        if (
            entered_stage not in ("pending", "blocked")
            and job["stage"] in ("pending", "blocked")
            and job["segment_id"] in self._dispatch_upload_holds()
        ):
            # A recovered job may become sendable inside this method, bypassing
            # the batch's pending guard. Other unresolved attempts still fence it.
            return False
        if (
            self.docs_client is not None
            and job["stage"] in ("pending", "blocked")
            and not cold_archive.markdown_segment(self.store, job["segment_id"])
        ):
            job = await self._publish_docs(job)
            if job is None:
                return False
        route = None
        if (
            self.docs_client is None
            and type(self.builder) is SegmentBuilder
            and current_archive_lock_fd(self.store.path) is not None
            and not self.store.get_setting(DOCS_SETTING)
            and job["stage"]
            in {"pending", "blocked", "uploading", "uncertain", "registered", "processing", "ready", "cleanup"}
        ):
            if (
                job["stage"] in {"pending", "blocked"}
                and not job["new_source_id"]
                and job["failure_phase"] == "finalize_uncertain"
            ):
                raise OutboundSnapshotConflict(job["segment_id"])
            try:
                router = open_native_job_router()
                if router is not None:
                    source = job["new_source_id"]
                    adopted = bool(source and job["stage"] != "cleanup" and self._adopted(source))
                    route = router.plan(
                        job["stage"],
                        has_source=bool(source),
                        finalize_uncertain=job["failure_phase"] == "finalize_uncertain",
                        adopted=adopted,
                    )
            except NativeJobRouteError as exc:
                # Fail before the generic error journal or any later job can dispatch.
                raise OutboundSnapshotConflict(job["segment_id"]) from exc
        cleanup_only = (
            job["stage"] == "cleanup" if route is None else route.action == JobAction.CLEANUP_ONLY
        )
        verify_readiness = None
        guard_ready_link = False
        if not cleanup_only:
            # Registration can survive a crash or ambiguous finalize even
            # though body transfer has not returned. An inventory omission
            # does not make that earlier send safe to repeat.
            finalize_uncertain = (
                route.finalize_uncertain
                if route is not None
                else bool(
                    job["new_source_id"]
                    and (
                        job["stage"] in {"uploading", "uncertain", "ready"}
                        or job["failure_phase"] == "finalize_uncertain"
                        or self._adopted(job["new_source_id"])
                    )
                )
            )
            validate_snapshot = (
                job["stage"] not in {"registered", "processing", "ready"}
                if route is None
                else route.action != JobAction.CHECK_REGISTRATION
            )
            if validate_snapshot:
                # No local text leaves the machine until every byte (including metadata) passes.
                if not path.exists():
                    if current["revision"] != job["revision"]:
                        raise RuntimeError("Pending revision snapshot missing; archive retained")
                    self._migrate_pending_snapshot(job)
                    latest = db.execute(
                        "SELECT * FROM sync_jobs WHERE id=?", (job["id"],)
                    ).fetchone()
                    if route is not None:
                        live = db.execute(
                            "SELECT revision,state FROM segments WHERE id=?", (job["segment_id"],)
                        ).fetchone()
                        # A migration may rewrite the title and reset retries, but may
                        # not widen a native decision into a different dispatch scope.
                        if (
                            latest is None
                            or live is None
                            or tuple(live) != tuple(current)
                            or live["state"] == "retired"
                            or any(
                                latest[key] != job[key]
                                for key in (
                                    "id", "segment_id", "revision", "stage", "new_source_id",
                                    "failure_phase", "old_source_ids", "prior_source_ids",
                                )
                            )
                            or self.docs_client is not None
                            or self.store.get_setting(DOCS_SETTING)
                            or current_archive_lock_fd(self.store.path) is None
                            or self._contains_local_only_dot(job["segment_id"])
                            or db.execute(
                                "SELECT 1 FROM checkpoints WHERE key=?",
                                (f"markdown-attempt-binding:{job['id']}",),
                            ).fetchone()
                        ):
                            raise OutboundSnapshotConflict(job["segment_id"])
                        source = latest["new_source_id"]
                        latest_adopted = bool(source and self._adopted(source))
                        if latest_adopted != adopted:
                            raise OutboundSnapshotConflict(job["segment_id"])
                        try:
                            if router.plan(
                                latest["stage"],
                                has_source=bool(source),
                                finalize_uncertain=latest["failure_phase"] == "finalize_uncertain",
                                adopted=latest_adopted,
                            ) != route:
                                raise OutboundSnapshotConflict(job["segment_id"])
                        except NativeJobRouteError as exc:
                            raise OutboundSnapshotConflict(job["segment_id"]) from exc
                    job = dict(latest)
                    path = self.output_dir / job["title"]
                text = path.read_bytes().decode("utf-8")
                expected = _filename(job["segment_id"], job["revision"], text)
                if expected != job["title"] or len(text.split()) > 500_000:
                    raise SnapshotError("Pending snapshot differs from its validated revision")
                if not (
                    job["stage"] in ("uploading", "uncertain")
                    and current["revision"] != job["revision"]
                ):
                    _, expected_text, expected_title = self._prepare_snapshot(
                        job["segment_id"], job["revision"]
                    )
                    if text != expected_text or job["title"] != expected_title:
                        raise SnapshotError("Pending snapshot differs from its validated revision")
                observe_registration = (
                    job["stage"] in {"uploading", "uncertain"}
                    if route is None
                    else route.action == JobAction.VALIDATE_THEN_OBSERVE
                )
                fresh_registration = (
                    not job["new_source_id"] and not observe_registration
                    if route is None
                    else route.action == JobAction.VALIDATE_THEN_FRESH
                )
                if (observe_registration and not job["new_source_id"]) or fresh_registration:
                    verify_observer = None
                    observer_sha = snapshot_sha256(text) if observe_registration else None
                    if (
                        observe_registration and route is not None
                        and job["stage"] == "uncertain" and job["new_source_id"] is None
                        and job["failure_phase"] is None and job["old_source_ids"] == "[]"
                        and self._ordinary_inventory_preflight()
                        and not self.store.get_setting(cold_archive.PLAN)
                        and db.execute(
                            """SELECT 1 FROM segments s JOIN outbound_revisions o
                                 ON o.segment_id=s.id AND o.revision=s.revision
                               WHERE s.id=? AND s.revision=? AND s.state IN ('open','sealed')
                                 AND o.masking_policy=? AND o.sha256=?
                                 AND NOT EXISTS(SELECT 1 FROM source_map WHERE segment_id=s.id)
                                 AND NOT EXISTS(SELECT 1 FROM source_receipts WHERE segment_id=s.id)
                                 AND NOT EXISTS(SELECT 1 FROM checkpoints
                                   WHERE key='markdown-attempt-binding:'||?)
                               """, (job["segment_id"], job["revision"], OUTBOUND_POLICY,
                                     observer_sha, job["id"]),
                        ).fetchone()
                    ):
                        from .rust_sync_direct_reconciliation import capture_inventory_binding

                        observer_binding = capture_inventory_binding(db)
                        observer_store, observer_adapter = self.store, self.adapter
                        observer_path = observer_store.path
                        observer_lock = current_archive_lock_fd(observer_path)
                        observer_file = observed_archive_file_identity(observer_path)
                        observer_notebook = (
                            observer_adapter.notebook_id
                            if type(observer_adapter) is NotebookLMAdapter else None
                        )

                        def verify_observer(*, baseline=observer_binding):
                            if (
                                self.store is not observer_store or self.store.connection is not db
                                or self.store.path != observer_path or self.adapter is not observer_adapter
                                or self.docs_client is not None or observer_file is None
                                or observed_archive_file_identity(observer_path) != observer_file
                                or observer_lock is None
                                or current_archive_lock_fd(observer_path) != observer_lock
                                or capture_inventory_binding(db) != baseline
                                or (type(observer_adapter) is NotebookLMAdapter and (
                                    observer_adapter.notebook_id != observer_notebook
                                    or observer_store.get_setting("notebook_id") != observer_notebook
                                ))
                            ):
                                raise OutboundSnapshotConflict(job["segment_id"])
                    self._emit_progress("reconcile", job["segment_id"])
                    verify_fresh_binding = None
                    if observe_registration:
                        load = None
                        if (
                            self.docs_client is None
                            and not job["new_source_id"]
                            and not inventory_planner_loaded()
                            and inventory_planner_available()
                            and not self.store.get_setting(DOCS_SETTING)
                        ):
                            # Reuse the pre-existing independent listing. No
                            # provider validation or additional wait is moved.
                            load = asyncio.create_task(asyncio.to_thread(prepare_inventory_planner))
                        try:
                            if verify_observer is not None:
                                verify_observer()
                            with provider_timing("uncertain_inventory"):
                                sources = await self.adapter.list_sources()
                        finally:
                            if load is not None:
                                if not load.done():
                                    load.cancel()
                                elif not load.cancelled():
                                    with suppress(Exception):
                                        load.result()
                            if verify_observer is not None:
                                verify_observer()
                    else:
                        verify_fresh_binding = None
                        if route is not None:
                            from .rust_sync_direct_reconciliation import capture_inventory_binding

                            expected_binding = capture_inventory_binding(db)
                            expected_store, expected_adapter = self.store, self.adapter
                            expected_path = expected_store.path
                            expected_file = expected_store.telemetry_file_identity
                            expected_lock = current_archive_lock_fd(expected_path)
                            expected_notebook = getattr(expected_adapter, "notebook_id", None)

                            def verify_fresh_binding(*, allow_rebuild=False, baseline=None):
                                if (
                                    self.store is not expected_store
                                    or self.store.connection is not db
                                    or self.store.path != expected_path
                                    or expected_file is None
                                    or observed_archive_file_identity(expected_path) != expected_file
                                    or self.adapter is not expected_adapter
                                    or self.docs_client is not None
                                    or expected_lock is None
                                    or current_archive_lock_fd(expected_path) != expected_lock
                                    or getattr(expected_adapter, "notebook_id", None) != expected_notebook
                                    or (
                                        type(expected_adapter) is NotebookLMAdapter
                                        and self.store.get_setting("notebook_id") != expected_notebook
                                    )
                                ):
                                    raise OutboundSnapshotConflict(job["segment_id"])
                                actual = capture_inventory_binding(db)
                                if actual == (expected_binding if baseline is None else baseline):
                                    return
                                # External capture invalidates this inventory. Never
                                # reuse it, even if the old approval still exists.
                                if (
                                    allow_rebuild and fresh_registration
                                    and actual[0] != expected_binding[0]
                                    and actual[1:] == expected_binding[1:]
                                    and not self.store.get_setting(DOCS_SETTING)
                                    and not self.store.get_setting(cold_archive.PLAN)
                                    and self._fresh_capture_invalidated_snapshot(job, text)
                                    and capture_inventory_binding(db) == actual
                                ):
                                    raise SnapshotError("Pending segment changed during inventory")
                                raise OutboundSnapshotConflict(job["segment_id"])

                            verify_fresh_binding()
                        inventory_returned = False
                        try:
                            sources = await self._list_sources()
                            inventory_returned = True
                        except (NotebookLMError, TimeoutError, ConnectionError) as exc:
                            kind = failure_code(exc)
                            if (
                                verify_fresh_binding is not None and fresh_registration
                                and kind in _CLEANUP_READ_RETRIES
                                and self._eligible_preupload_journal(job, expected_binding)
                            ):
                                verify_fresh_binding()
                                raise _BoundSyncReadFailure(
                                    kind, expected_binding, journal_version=7,
                                    snapshot_sha=snapshot_sha256(text),
                                    generation=(verify_fresh_binding, lambda: capture_inventory_binding(db)),
                                ) from None
                            raise
                        finally:
                            if verify_fresh_binding is not None:
                                verify_fresh_binding(allow_rebuild=inventory_returned)
                    excluded_ids = set(json.loads(job["old_source_ids"]))
                    old = list(
                        dict.fromkeys(
                            json.loads(job["old_source_ids"]) + self._old_sources(job["segment_id"])
                        )
                    )
                    if observe_registration:
                        try:
                            new_id = await self._prove_uncertain_registration(
                                job, sources, text, excluded_ids
                            )
                        except _NoUncertainCandidate:
                            if verify_observer is not None:
                                verify_observer()
                                guarded = all(observer_binding[2][:2])
                                raise _BoundSyncReadFailure(
                                    "UploadUncertain", observer_binding, journal_version=8 if guarded else 6,
                                    snapshot_sha=observer_sha,
                                    generation=(
                                        (verify_observer, lambda: capture_inventory_binding(db))
                                        if guarded else None
                                    ),
                                ) from None
                            raise
                        if verify_observer is not None:
                            verify_observer()
                        if (
                            self.docs_client is None
                            and type(self.adapter) is NotebookLMAdapter
                            and OUTBOUND_POLICY == MASKING_POLICY
                            and current["revision"] == job["revision"]
                            and current["state"] != "retired"
                        ):
                            adopted_transport = resources.enter_context(
                                adopt_retained(
                                    self.store, job, new_id, old, text, self.adapter.notebook_id
                                )
                            )
                        if adopted_transport == "conflict":
                            raise UploadUncertain(
                                "Earlier upload evidence changed before reconciliation"
                            )
                        if adopted_transport is False:
                            raise _DispatchDeferred("Retained source adoption was not confirmed")
                        if adopted_transport is None:
                            self._record_registration(job, new_id, old, adopted=True)
                        else:
                            job.update(new_source_id=new_id, old_source_ids=json.dumps(old))
                        finalize_uncertain = True
                    else:
                        # Account for foreign sources too, and reserve the 50th slot for replacement.
                        if len(sources) >= 50 and job["error"] in {
                            "network_error",
                            "timeout",
                            "upload_registration_failed",
                        }:
                            terminal_partials = [
                                source
                                for source in sources
                                if source["id"] in excluded_ids
                                and self._owns(source["id"])
                                and source["title"]
                                == source_names.submitted_markdown_name(self.store, job)
                                and not source.get("ready")
                                and not db.execute(
                                    "SELECT 1 FROM source_map WHERE source_id=?",
                                    (source["id"],),
                                ).fetchone()
                            ]
                            if terminal_partials:
                                self._emit_progress("cleanup", job["segment_id"])
                            for partial in terminal_partials:
                                # Reuse the validated read immediately after
                                # the last deletion, before any other await.
                                if verify_fresh_binding is None:
                                    sources = await self._delete_verified(partial["id"])
                                else:
                                    verify_fresh_binding()
                                    sources = await self._delete_verified(
                                        partial["id"], verify_binding=verify_fresh_binding
                                    )
                        if len(sources) >= 50:
                            raise SourceQuota(
                                "No free upload slot; existing remote sources preserved"
                            )
                        plan = self.store.get_setting(cold_archive.PLAN)
                        if (
                            not old
                            and len(sources) >= 49
                            and (not plan or job["segment_id"] not in plan["children"])
                        ):
                            raise SpareSlotNeeded(
                                "Merge archive sources before growing into the spare slot"
                            )
                        # Upload the validated bytes, not a second read of the mutable journal
                        # file. Keep the private copy alive until shielded registration settles.
                        with tempfile.TemporaryDirectory(prefix="ai-memory-stage-") as directory:
                            upload_path = Path(directory) / job["title"]
                            write_private_text(upload_path, text)
                            # File size is the staged UTF-8 payload, not transport bytes.
                            payload_bytes = upload_path.stat().st_size
                            raw = text.encode("utf-8")
                            approved_sha = snapshot_sha256(raw)
                            inventory_ids = [source["id"] for source in sources]
                            if verify_fresh_binding is not None:
                                verify_fresh_binding()
                            lease = (
                                claim_markdown(
                                    self.store,
                                    job,
                                    raw,
                                    approved_sha,
                                    old,
                                    inventory_ids,
                                    self.adapter.notebook_id,
                                    self._markdown_writer_pool,
                                )
                                if self.docs_client is None
                                and type(self.adapter) is NotebookLMAdapter
                                and OUTBOUND_POLICY == MASKING_POLICY
                                else nullcontext(None)
                            )
                            with lease as transport:
                                if transport is False:
                                    if self._pending_snapshot_changed(job["id"]):
                                        raise SnapshotError("Pending segment changed before upload")
                                    self._check_outbound_approval(job, raw, approved_sha)
                                    raise _DispatchDeferred(
                                        "Markdown upload claim was not confirmed"
                                    )
                                if transport is None:
                                    with db:
                                        db.execute("BEGIN IMMEDIATE")
                                        if verify_fresh_binding is not None:
                                            verify_fresh_binding()
                                        if self._pending_snapshot_changed(job["id"]):
                                            raise SnapshotError(
                                                "Pending segment changed before upload"
                                            )
                                        if job["segment_id"] in self._dispatch_upload_holds(
                                            native=False
                                        ):
                                            # Recheck after awaiting remote inventory, on the same
                                            # transaction that would claim an outbound attempt.
                                            raise _DispatchDeferred
                                        self._check_outbound_approval(job, raw, approved_sha)
                                        source_names.set_markdown_submission_name(self.store, job)
                                        db.execute(
                                            "UPDATE sync_jobs SET stage='uploading',old_source_ids=?,prior_source_ids=?,failure_phase=NULL WHERE id=?",
                                            (
                                                json.dumps(old),
                                                json.dumps([s["id"] for s in sources]),
                                                job["id"],
                                            ),
                                        )
                                self._emit_progress("upload", job["segment_id"])
                                await self._finish_registration_before_stopping(
                                    job,
                                    upload_path,
                                    old,
                                    payload_bytes,
                                    approved_sha,
                                    transport=transport,
                                )
            source_id = job["new_source_id"]
            readiness = None
            if (
                route is not None
                and adopted_transport is None
                and current["revision"] == job["revision"]
                and current["state"] != "retired"
                and self.docs_client is None
                and not self.store.get_setting(DOCS_SETTING)
                and not self.store.get_setting(cold_archive.PLAN)
            ):
                try:
                    readiness = open_native_readiness()
                except NativeReadinessError as exc:
                    raise OutboundSnapshotConflict(job["segment_id"]) from exc
            ready_stage = job["stage"] == "ready"
            if readiness is None:
                if not (self._has_registration(source_id) or self._adopted(source_id)):
                    raise SnapshotError("No confirmed registration or matching source evidence")
                ready = False
                if ready_stage:
                    self._emit_progress("readiness", job["segment_id"])
                    inventory = await self._list_sources()
                    observed = next((row for row in inventory if row["id"] == source_id), None)
                    if observed is None:
                        # An inventory omission cannot authorize repeating an earlier send.
                        raise NotebookLMError("NotebookLM source is missing.", "remote_missing")
                    ready = observed.get("ready") is True
                needs_ready_checkpoint = not ready and not finalize_uncertain
                wait_ready = not ready
            else:
                from .rust_sync_direct_reconciliation import capture_inventory_binding

                def capture_readiness_binding():
                    try:
                        return capture_inventory_binding(db)
                    except sqlite3.Error as exc:
                        raise OutboundSnapshotConflict(job["segment_id"]) from exc

                expected_binding = capture_readiness_binding()
                confirmed = self._has_registration(source_id) or self._adopted(source_id)
                expected_store, expected_adapter = self.store, self.adapter
                expected_path = expected_store.path
                expected_file = expected_store.telemetry_file_identity
                expected_lock = current_archive_lock_fd(expected_path)
                expected_notebook = getattr(expected_adapter, "notebook_id", None)

                def verify_readiness(*, advance=0, linked=False, external_capture=False, baseline=None):
                    actual = capture_readiness_binding()
                    try:
                        notebook_matches = (
                            type(expected_adapter) is not NotebookLMAdapter
                            or expected_store.get_setting("notebook_id") == expected_notebook
                        )
                    except (ValueError, sqlite3.Error) as exc:
                        raise OutboundSnapshotConflict(job["segment_id"]) from exc
                    expected = (
                        expected_binding[0], expected_binding[1] + advance, expected_binding[2]
                    ) if baseline is None else baseline
                    # Only the successful wait's recovery gate may inspect an
                    # external generation; it does not accept readiness itself.
                    comparison = 2 if linked else 1 if external_capture else 0
                    if (
                        self.store is not expected_store
                        or self.store.connection is not db
                        or self.store.path != expected_path
                        or expected_file is None
                        or observed_archive_file_identity(expected_path) != expected_file
                        or self.adapter is not expected_adapter
                        or self.docs_client is not None
                        or expected_lock is None
                        or current_archive_lock_fd(expected_path) != expected_lock
                        or actual[comparison:] != expected[comparison:]
                        or getattr(expected_adapter, "notebook_id", None) != expected_notebook
                        or not notebook_matches
                    ):
                        raise OutboundSnapshotConflict(job["segment_id"])
                    return actual

                def readiness_witness():
                    # Only a normally acknowledged, unmapped first publication is
                    # eligible. Never widen an ambiguous/adopted or replacement attempt.
                    if (
                        not self._unmapped_read_retryable(job, source_id, "processing", "readiness")
                        or self.store.get_setting(cold_archive.PLAN)
                        or self._contains_local_only_dot(job["segment_id"])
                    ):
                        return None
                    segment = job["segment_id"]
                    live = db.execute("SELECT * FROM sync_jobs WHERE id=?", (job["id"],)).fetchone()
                    local = db.execute("SELECT * FROM segments WHERE id=?", (segment,)).fetchone()
                    approved = db.execute(
                        "SELECT * FROM outbound_revisions WHERE segment_id=? AND revision=?",
                        (segment, job["revision"]),
                    ).fetchone()
                    if (
                        live is None or local is None or approved is None
                        or any(live[k] != job[k] for k in (
                            "id", "segment_id", "revision", "title", "new_source_id", "old_source_ids"
                        ))
                        or local["revision"] != job["revision"] or not local["content_hash"]
                        or approved["masking_policy"] != OUTBOUND_POLICY
                        or not isinstance(raw := approved["snapshot"], bytes)
                        or snapshot_sha256(raw) != approved["sha256"]
                        or _filename(segment, job["revision"], raw) != job["title"]
                        or db.execute("SELECT 1 FROM sync_jobs WHERE segment_id=? AND stage='missing'",
                                      (segment,)).fetchone()
                        or db.execute("SELECT 1 FROM source_receipts WHERE segment_id=?", (segment,)).fetchone()
                    ):
                        return None
                    # Capture exact active journal, approval, identity, and name facts.
                    # Compare settings too: the inventory binding only covers five keys.
                    def rows(sql, params=()):
                        return tuple(tuple(row) for row in db.execute(sql, params))
                    return {
                        "job": tuple(live), "segment": tuple(local),
                        "content_hash": local["content_hash"],
                        "approval": tuple(approved), "raw": raw,
                        "settings": rows("SELECT * FROM settings ORDER BY key"),
                        "jobs": rows("SELECT * FROM sync_jobs WHERE segment_id=? ORDER BY id", (segment,)),
                        "markers": rows("SELECT * FROM checkpoints WHERE key IN (?,?,?,?) ORDER BY key", (
                            f"markdown-upload-name:{job['id']}", f"markdown-attempt-binding:{job['id']}",
                            f"source-adoption:{source_id}", f"source-display-name:{source_id}",
                        )),
                        "submitted_name": source_names.submitted_markdown_name(self.store, job),
                    }

                def readiness_plan(observed=ReadyObserved.UNOBSERVED):
                    verify_readiness()
                    try:
                        return readiness.plan(
                            confirmed=confirmed,
                            recorded_ready=ready_stage,
                            finalize_uncertain=finalize_uncertain,
                            observed=observed,
                        )
                    except NativeReadinessError as exc:
                        raise OutboundSnapshotConflict(job["segment_id"]) from exc

                def checkpoint_readiness(stage, failure_phase):
                    nonlocal expected_binding
                    if (stage, failure_phase) == ("processing", "readiness") and not ready_stage and OUTBOUND_POLICY == MASKING_POLICY:
                        native = checkpoint_wait(
                            self, job, source_id, expected_binding, verify_readiness, capture_readiness_binding,
                        )
                        if native is not None:
                            expected_binding = native
                            verify_readiness()
                            return
                    # The sole permitted generation change is this exact row.
                    # Check before commit so an unexpected trigger rolls back.
                    with db:
                        db.execute("BEGIN IMMEDIATE")
                        verify_readiness()
                        changed = db.execute(
                            """UPDATE sync_jobs SET stage=?,failure_phase=?,
                               error=CASE WHEN ?='ready' THEN NULL ELSE error END
                               WHERE id=? AND segment_id=? AND revision=? AND title=?
                                 AND new_source_id=? AND old_source_ids=?""",
                            (
                                stage, failure_phase, stage, job["id"], job["segment_id"],
                                job["revision"], job["title"], source_id, job["old_source_ids"],
                            ),
                        ).rowcount
                        if changed != 1:
                            raise OutboundSnapshotConflict(job["segment_id"])
                        next_binding = verify_readiness(advance=1)
                    expected_binding = next_binding
                    verify_readiness()

                plan = readiness_plan()
                if plan.action == ReadyAction.NO_REGISTRATION:
                    raise SnapshotError("No confirmed registration or matching source evidence")
                if plan.action == ReadyAction.OBSERVE_RECORDED_READY:
                    self._emit_progress("readiness", job["segment_id"])
                    verify_readiness()
                    try:
                        inventory = await self._list_sources()
                    finally:
                        verify_readiness()
                    observed = next((row for row in inventory if row["id"] == source_id), None)
                    plan = readiness_plan(
                        ReadyObserved.MISSING if observed is None
                        else ReadyObserved.READY if observed.get("ready") is True
                        else ReadyObserved.NOT_READY
                    )
                if plan.action == ReadyAction.REMOTE_MISSING:
                    binding = verify_readiness()
                    if self._unmapped_read_retryable(job, source_id, "ready", None):
                        raise _BoundSyncReadFailure("remote_missing", binding, journal_version=5)
                    raise NotebookLMError("NotebookLM source is missing.", "remote_missing")
                if plan.action not in {ReadyAction.WAIT_READY, ReadyAction.LINK_READY}:
                    raise OutboundSnapshotConflict(job["segment_id"])
                needs_ready_checkpoint = plan.checkpoint
                wait_ready = plan.action == ReadyAction.WAIT_READY
            if wait_ready:
                failure_phase = "finalize_uncertain" if finalize_uncertain else "readiness"
                if verify_readiness is None:
                    with db:
                        db.execute(
                            "UPDATE sync_jobs SET stage='processing',failure_phase=? WHERE id=?",
                            (failure_phase, job["id"]),
                        )
                else:
                    checkpoint_readiness("processing", failure_phase)
                self._emit_progress("readiness", job["segment_id"])
                # An acknowledged upload stays fenced across readiness failures.
                if verify_readiness is not None:
                    verify_readiness()
                witness = None
                if verify_readiness is not None and not finalize_uncertain and not ready_stage:
                    witness = readiness_witness()
                    verify_readiness()
                wait_returned = False
                cancelled = False
                try:
                    await self.adapter.wait_ready(source_id)
                    wait_returned = True
                except asyncio.CancelledError:
                    cancelled = True
                    raise
                except NotebookLMError as exc:
                    if (
                        verify_readiness is not None
                        and failure_phase == "readiness"
                        and not ready_stage
                        and exc.code in {"timeout", "network_error", "not_ready",
                                         "rate_limited", "auth_required"}
                    ):
                        binding = verify_readiness()
                        if self._unmapped_read_retryable(job, source_id, "processing", "readiness"):
                            raise _BoundSyncReadFailure(exc.code, binding, journal_version=4) from None
                    raise
                finally:
                    if verify_readiness is not None and not wait_returned and not cancelled:
                        verify_readiness()
                if verify_readiness is not None and wait_returned:
                    actual = verify_readiness(external_capture=True)
                    if actual != expected_binding:
                        task = asyncio.current_task()
                        if task is not None and task.cancelling():
                            raise asyncio.CancelledError
                        # Successful readiness on the old generation is not a
                        # proof on this generation. Revalidate the exact active
                        # publication, then independently observe the known ID.
                        try:
                            if witness is None or readiness_witness() != witness:
                                raise OutboundSnapshotConflict(job["segment_id"])
                            raw = witness["raw"]
                            text = raw.decode("utf-8")
                            segment = job["segment_id"]
                            if (
                                digest(self.builder.render(segment)) != witness["content_hash"]
                                or self.builder.render_outbound(segment) != text
                                or capture_readiness_binding() != actual
                            ):
                                raise OutboundSnapshotConflict(segment)
                            expected_binding = actual
                            verify_readiness()
                            inventory = await self._list_sources()
                            if task is not None and task.cancelling():
                                raise asyncio.CancelledError
                            verify_readiness()
                            matches = [row for row in inventory if row["id"] == source_id]
                            if (len(matches) != 1 or matches[0].get("ready") is not True
                                or matches[0].get("title") != witness["submitted_name"]):
                                raise OutboundSnapshotConflict(segment)
                            observed = await self.adapter.get_source_text(source_id)
                            if task is not None and task.cancelling():
                                raise asyncio.CancelledError
                            verify_readiness()
                            if type(observed) is not str or observed != text or readiness_witness() != witness:
                                raise OutboundSnapshotConflict(segment)
                            verify_readiness()
                        except (asyncio.CancelledError, OutboundSnapshotConflict):
                            raise
                        except Exception as exc:
                            raise OutboundSnapshotConflict(job["segment_id"]) from exc
            if verify_readiness is not None:
                verify_readiness()
            guard_ready_link = (
                verify_readiness is not None and needs_ready_checkpoint and not finalize_uncertain
                and all(expected_binding[2][:2])
            )

            def advance_ready_link(new_binding):
                nonlocal expected_binding
                expected_binding = new_binding

            # For a previously ambiguous send, keep the fence until the
            # readiness proof and mapping commit together.
            native_linked = None
            if (
                self.docs_client is None
                and current["revision"] == job["revision"]
                and current["state"] != "retired"
            ):
                native_linked = (
                    link_ready_source(
                        self.store, job, checkpoint=needs_ready_checkpoint,
                        **({"binding": expected_binding[2]} if verify_readiness is not None else {}),
                        **({
                            "generation": (
                                expected_binding, verify_readiness, capture_readiness_binding, advance_ready_link,
                            ),
                        } if guard_ready_link else {}),
                    )
                    if adopted_transport is None
                    else link_ready_source(self.store, job, transport=adopted_transport)
                )
            if native_linked is None and needs_ready_checkpoint:
                # Unsupported bindings/schema keep the same durable
                # readiness checkpoint before their portable link step.
                if verify_readiness is None:
                    with db:
                        db.execute(
                            "UPDATE sync_jobs SET stage='ready',error=NULL,failure_phase=NULL WHERE id=?",
                            (job["id"],),
                        )
                else:
                    checkpoint_readiness("ready", None)
            if native_linked is False:
                if verify_readiness is not None:
                    # A lost native link receipt is not proof the child did not commit.
                    raise OutboundSnapshotConflict(job["segment_id"])
                raise _DispatchDeferred("Ready source linkage was not confirmed")
            if native_linked is None:
                with db:
                    if verify_readiness is not None:
                        db.execute("BEGIN IMMEDIATE")
                        verify_readiness()
                    if current["revision"] != job["revision"] or current["state"] == "retired":
                        if not self._carry_old_sources(
                            job["segment_id"],
                            [job["new_source_id"], *json.loads(job["old_source_ids"])],
                        ):
                            raise SnapshotError("Replacement cleanup pending")
                        db.execute(
                            "UPDATE sync_jobs SET stage='superseded',error=NULL,failure_phase=NULL WHERE id=?",
                            (job["id"],),
                        )
                        return False
                    self.store.attest_source(
                        job["new_source_id"], job["segment_id"], job["revision"]
                    )
                    db.execute(
                        "INSERT OR REPLACE INTO source_map(segment_id,source_id,revision) VALUES(?,?,?)",
                        (job["segment_id"], job["new_source_id"], job["revision"]),
                    )
                    db.execute(
                        "UPDATE sync_jobs SET stage='cleanup',error=NULL,failure_phase=NULL WHERE id=?",
                        (job["id"],),
                    )
        self._emit_progress("cleanup", job["segment_id"])
        if verify_readiness is not None:
            # Linkage intentionally changes the SQLite generation. It cannot
            # authorize cleanup against a different archive or remote binding.
            verify_readiness(linked=not guard_ready_link or native_linked is not True)
        old_ids = json.loads(job["old_source_ids"])
        mapped_failure_binding = None
        cleanup_scope = None
        if self.docs_client is None and not self.store.get_setting(DOCS_SETTING):
            from .rust_sync_direct_reconciliation import capture_inventory_binding

            mapped_failure_binding = capture_inventory_binding(db)
            if old_ids == [] and not self.store.get_setting(cold_archive.PLAN):
                cleanup_store, cleanup_adapter = self.store, self.adapter
                cleanup_path = cleanup_store.path
                cleanup_identity = observed_archive_file_identity(cleanup_path)
                cleanup_lock = current_archive_lock_fd(cleanup_path)
                cleanup_notebook = (
                    cleanup_adapter.notebook_id
                    if type(cleanup_adapter) is NotebookLMAdapter else None
                )
                cleanup_scope = True
        def verify_cleanup_scope():
            if cleanup_scope is not None and (
                self.store is not cleanup_store
                or self.store.connection is not db
                or self.store.path != cleanup_path
                or self.adapter is not cleanup_adapter
                or self.docs_client is not None
                or (type(cleanup_adapter) is NotebookLMAdapter and (
                    cleanup_adapter.notebook_id != cleanup_notebook
                    or cleanup_store.get_setting("notebook_id") != cleanup_notebook
                ))
                or observed_archive_file_identity(cleanup_path) != cleanup_identity
                or current_archive_lock_fd(cleanup_path) != cleanup_lock
            ):
                raise OutboundSnapshotConflict(job["segment_id"])
            if mapped_failure_binding is not None:
                try:
                    self._verify_mapped_failure_binding(db, mapped_failure_binding)
                except _DispatchDeferred:
                    if cleanup_scope is not None:
                        raise OutboundSnapshotConflict(job["segment_id"]) from None
                    raise

        try:
            sources = {s["id"]: s for s in await self._list_sources()}
        except Exception as exc:
            kind = failure_code(exc)
            if cleanup_scope is not None and kind in _CLEANUP_READ_RETRIES:
                verify_cleanup_scope()
                if not self._ordinary_inventory_preflight():
                    raise
                # Only this read-only inventory operation can admit the bound
                # retry writer. Uncertain upload, wait and delete keep their
                # own recovery semantics and must not reach this writer.
                witness = db.execute(
                    """SELECT 1 FROM sync_jobs j JOIN source_map m
                          ON m.segment_id=j.segment_id AND m.revision=j.revision
                            AND m.source_id=j.new_source_id
                       JOIN source_receipts r ON r.source_id=m.source_id
                         AND r.segment_id=m.segment_id AND r.revision=m.revision
                       JOIN outbound_revisions o ON o.segment_id=r.segment_id
                         AND o.revision=r.revision AND o.sha256=r.sha256
                         AND o.masking_policy=r.masking_policy
                       JOIN segments s ON s.id=m.segment_id AND s.revision=m.revision
                       WHERE j.id=? AND j.stage='cleanup' AND j.failure_phase IS NULL
                         AND r.remote_state='ready' AND r.masking_policy=?
                         AND s.state IN ('open','sealed')
                         AND NOT EXISTS(SELECT 1 FROM checkpoints
                           WHERE key IN ('markdown-attempt-binding:'||j.id,
                              'source-adoption:'||m.source_id,'docs-link-ownership:'||m.source_id))
                       """,
                    (job["id"], OUTBOUND_POLICY),
                ).fetchone()
                if witness is not None:
                    raise _BoundSyncReadFailure(kind, mapped_failure_binding) from None
            raise
        verify_cleanup_scope()
        replacement_ids = [job["new_source_id"]]
        plan = self.store.get_setting(cold_archive.PLAN)
        # The keeper's revision can change after a missing-source hold. Its
        # whole plan still owns the retirement of the predecessor sources.
        finishing_archive = bool(
            plan and "cleanup" in plan and plan["children"][0] == job["segment_id"]
        )
        previous_cleanup = []
        docs_parts = {}
        if self.docs_client is not None:
            docs_parts = {
                row["source_id"]: row
                for row in db.execute(
                    """SELECT p.source_id,p.document_id,p.indexed_hash FROM google_docs_parts p
                    JOIN google_docs_publications d USING(segment_id)
                    WHERE p.segment_id=? AND d.ready_revision=? AND d.updating=0
                      AND p.part<d.part_count AND p.source_id IS NOT NULL ORDER BY p.part""",
                    (job["segment_id"], job["revision"]),
                )
            }
            replacement_ids.extend(
                source_id for source_id in docs_parts if source_id not in replacement_ids
            )

        def require_replacements():
            if any(
                source_id not in sources
                or (
                    source_id in docs_parts
                    and sources[source_id].get(
                        "drive_document_id", docs_parts[source_id]["document_id"]
                    )
                    != docs_parts[source_id]["document_id"]
                )
                for source_id in replacement_ids
            ):
                observe_inventory(self.store, list(sources.values()))
                raise NotebookLMError(
                    "Replacement missing; predecessors retained until identity is confirmed",
                    "remote_missing",
                )

        require_replacements()
        rechecked = False
        for source_id in replacement_ids:
            if sources[source_id].get("ready") is True:
                continue
            self._emit_progress("readiness", job["segment_id"])
            failed_witness = None
            if mapped_failure_binding is not None and source_id == job["new_source_id"]:
                from .rust_sync_mapped_failure import capture_failure_witness

                self._verify_mapped_failure_binding(db, mapped_failure_binding)
                failed_witness = capture_failure_witness(
                    self.store, job["id"], source_id, mapped_failure_binding
                )
            try:
                if source_id in docs_parts:
                    from .web_docs_publication import DocsPublisher

                    publisher = DocsPublisher(
                        self.store, self.adapter, self.docs_client, self._emit_progress
                    )
                    await publisher.recheck_index(docs_parts[source_id])
                else:
                    await self.adapter.wait_ready(source_id)
            except Exception as exc:
                if source_id not in docs_parts and failure_code(exc) == "processing_failed":
                    # A confirmed failed replacement is not a valid mapping.
                    # Retain it and every predecessor until a new source is ready.
                    if mapped_failure_binding is not None:
                        self._verify_mapped_failure_binding(db, mapped_failure_binding)
                    if failed_witness is None:
                        self._requeue_failed_mapping(
                            {"segment_id": job["segment_id"], "source_id": job["new_source_id"]},
                            expected_binding=mapped_failure_binding,
                        )
                    else:
                        from .rust_sync_mapped_failure import requeue_mapped_failure

                        if not requeue_mapped_failure(self.store, failed_witness):
                            raise _DispatchDeferred(
                                "Mapped failure requeue was not confirmed"
                            ) from None
                        # Keep the existing local snapshot preparation
                        # and any other eligible work in this invocation.
                        self._enqueue()
                raise
            if mapped_failure_binding is not None:
                self._verify_mapped_failure_binding(db, mapped_failure_binding)
            rechecked = True
            self._emit_progress("cleanup", job["segment_id"])
        if rechecked and (docs_parts or finishing_archive):
            sources = {source["id"]: source for source in await self._list_sources()}
            require_replacements()
            if any(sources[source_id].get("ready") is not True for source_id in docs_parts):
                observe_inventory(self.store, list(sources.values()))
                raise NotebookLMError("Replacement document is still indexing", "not_ready")
        if finishing_archive:
            self._queue_unready_sources(
                observe_inventory(self.store, list(sources.values())).intersection(plan["children"])
            )
            verified = cold_archive.ready_replacements(self.store, plan)
            if (
                not verified
                or job["new_source_id"] not in verified
                or not db.execute(
                    "SELECT 1 FROM source_map WHERE segment_id=? AND revision=? AND source_id=?",
                    (job["segment_id"], job["revision"], job["new_source_id"]),
                ).fetchone()
            ):
                raise SnapshotError("Archive replacements must all be ready before cleanup")
            replacement_ids = sorted(verified)
            previous_cleanup = db.execute(
                """SELECT id,new_source_id,old_source_ids FROM sync_jobs
                   WHERE segment_id=? AND id!=? AND (id=? OR stage='cleanup')""",
                (job["segment_id"], job["id"], plan["cleanup"]),
            ).fetchall()
            for previous in previous_cleanup:
                old_ids.extend(json.loads(previous["old_source_ids"]))
                if previous["new_source_id"]:
                    old_ids.append(previous["new_source_id"])
        cleanup_steps = self._plan_predecessor_cleanup(
            old_ids, replacement_ids, sources, docs_parts, finishing_archive
        )
        if (
            mapped_failure_binding is not None
            and OUTBOUND_POLICY == MASKING_POLICY
            and (cleanup_steps or old_ids == [])
            and not rechecked
            and not finishing_archive
            and not plan
            and sources.get(job["new_source_id"], {}).get("ready") is True
            and all(
                not delete_remote and sid not in sources for delete_remote, sid in cleanup_steps
            )
        ):
            self._verify_mapped_failure_binding(db, mapped_failure_binding)
            submitted = source_names.submitted_markdown_name(self.store, job)
            actual = sources[job["new_source_id"]].get("title")
            # Do not bypass a new local name attestation or readiness write.
            if submitted == job["title"] or actual != submitted:
                try:
                    known_absent = capture_cleanup_detach(
                        self.store,
                        job,
                        cleanup_steps,
                        binding=mapped_failure_binding,
                    )
                    if known_absent is not None:
                        if finish_cleanup(self.store, job, detach=known_absent) is not True:
                            if old_ids == []:
                                raise OutboundSnapshotConflict(job["segment_id"])
                            raise _DispatchDeferred("Cleanup completion was not confirmed")
                        path.unlink(missing_ok=True)
                        return True
                except CleanupBindingChanged:
                    if old_ids == []:
                        raise OutboundSnapshotConflict(job["segment_id"]) from None
                    raise _DispatchDeferred("Predecessor cleanup binding changed") from None
            self._verify_mapped_failure_binding(db, mapped_failure_binding)
        with db:
            submitted = source_names.submitted_markdown_name(self.store, job)
            actual = sources.get(job["new_source_id"], {}).get("title")
            if submitted != job["title"] and actual == submitted:
                source_names.record_verified_name(self.store, job["new_source_id"], submitted)
            db.executemany(
                """UPDATE source_receipts SET remote_state='ready',verified_at=?
                   WHERE source_id=? AND segment_id=? AND revision=? AND remote_state!='ready'""",
                [(time.time(), sid, job["segment_id"], job["revision"]) for sid in replacement_ids],
            )
        native_detach = (
            capture_cleanup_detach(self.store, job, cleanup_steps)
            if (
                os.environ.get("AI_MEMORY_EXPERIMENT_NATIVE_CLEANUP_DETACH") == "1"
                and self.docs_client is None
                and not finishing_archive
                and not plan
                and sources.get(job["new_source_id"], {}).get("ready") is True
            )
            else None
        )
        for delete_remote, old_id in cleanup_steps:
            if native_detach is not None and not cleanup_detach_current(self.store, native_detach):
                raise _DispatchDeferred("Predecessor cleanup scope changed")
            if not self._owns(old_id):
                continue
            if not delete_remote and old_id in sources:
                # A detach-only decision cannot become remote delete authority.
                raise NotebookLMError(
                    "Predecessor inventory changed; cleanup needs a new plan",
                    "failed_source_cleanup",
                )
            if delete_remote and old_id in sources:
                sources = {source["id"]: source for source in await self._delete_verified(old_id)}
                # Verification refreshed the whole inventory. Do not use the
                # earlier replacement observation to authorize another delete
                # or report completion after this newer evidence contradicts it.
                require_replacements()
                if any(
                    sources[source_id].get("ready") is not True for source_id in replacement_ids
                ):
                    observe_inventory(self.store, list(sources.values()))
                    raise NotebookLMError(
                        "Replacement is not ready; remaining predecessors retained",
                        "not_ready",
                    )
            if native_detach is not None:
                continue
            with db:
                db.execute("DELETE FROM source_map WHERE source_id=?", (old_id,))
                if self.docs_client is not None:
                    db.execute(
                        "UPDATE google_docs_parts SET source_id=NULL,indexed_hash=NULL WHERE source_id=?",
                        (old_id,),
                    )
        if native_detach is not None and (
            sources.get(job["new_source_id"], {}).get("ready") is not True
            or any(sid in sources for sid in native_detach[3])
        ):
            raise _DispatchDeferred("Verified predecessor inventory changed")
        native_finished = (
            (
                finish_cleanup(self.store, job, detach=native_detach)
                if native_detach is not None
                else finish_cleanup(self.store, job)
            )
            if self.docs_client is None and not finishing_archive and not plan and OUTBOUND_POLICY == MASKING_POLICY
            else None
        )
        if native_finished is False:
            raise _DispatchDeferred("Cleanup completion was not confirmed")
        if native_finished is True:
            path.unlink(missing_ok=True)
            return True
        with db:
            db.execute(
                "UPDATE sync_jobs SET stage='done',error=NULL,failure_phase=NULL,next_attempt=0 WHERE id=?",
                (job["id"],),
            )
            if finishing_archive:
                db.executemany(
                    "UPDATE sync_jobs SET stage='superseded',error=NULL WHERE id=? AND stage='cleanup'",
                    ((previous["id"],) for previous in previous_cleanup),
                )
                db.executemany(
                    "INSERT OR IGNORE INTO segment_parents VALUES(?,?)",
                    ((job["segment_id"], parent) for parent in plan["parents"]),
                )
                db.execute("DELETE FROM settings WHERE key=?", (cold_archive.PLAN,))
        path.unlink(missing_ok=True)
        return True

    def _plan_predecessor_cleanup(self, old_ids, replacement_ids, sources, docs_parts, finishing):
        if not old_ids:
            return ()
        if type(old_ids) is not list or any(not isinstance(sid, str) or not sid for sid in old_ids):
            raise SnapshotError("Predecessor cleanup observation is invalid")
        replacements = set(replacement_ids)
        candidates = [
            {
                "id": sid,
                "owned": self._owns(sid),
                "present": sid in sources,
                "replacement": sid in replacements,
            }
            for sid in dict.fromkeys(old_ids)
        ]
        if (
            type(self.adapter) is NotebookLMAdapter
            and self.docs_client is None
            and not (docs_parts or finishing)
        ):
            try:
                native = plan_markdown_cleanup(candidates)
            except CleanupPlanUnavailable:
                raise SnapshotError("Bundled predecessor cleanup proof unavailable") from None
            if native is not None:
                steps, _ = native
                return steps
        destructive = any(
            item["owned"] and item["present"] and not item["replacement"] for item in candidates
        )
        links = []
        if destructive:
            expected_links = (
                (source_id, part["document_id"]) for source_id, part in docs_parts.items()
            )
            if finishing and self.store.get_setting(DOCS_SETTING):
                # Retirement belongs to the whole hybrid plan; check every
                # verified Docs replacement, not just the keeper's parts.
                expected_links = self.store.connection.execute(
                    """SELECT source_id,document_id FROM google_docs_parts
                    WHERE source_id IN (SELECT value FROM json_each(?))""",
                    (json.dumps(replacement_ids),),
                )
            links = [
                {
                    "source_id": sid,
                    "expected_document_id": expected,
                    "observed_document_id": sources.get(sid, {}).get("drive_document_id"),
                }
                for sid, expected in expected_links
            ]
        try:
            native = plan_cleanup(candidates, links)
        except CleanupPlanUnavailable:
            raise SnapshotError("Bundled predecessor cleanup proof unavailable") from None

        if native is None:
            # Compatibility for a portable wheel with no native helper.
            reason = (
                "unverified_replacement_link"
                if any(
                    not link["expected_document_id"]
                    or link["observed_document_id"] != link["expected_document_id"]
                    for link in links
                )
                else None
            )
            steps = [
                (item["present"], item["id"])
                for item in candidates
                if item["owned"] and not item["replacement"]
            ]
        else:
            steps, reason = native
        if reason == "unverified_replacement_link":
            raise NotebookLMError(
                "Replacement identity unverified; predecessors retained",
                "docs_web_link_uncertain",
            )
        if reason:
            raise SnapshotError("Predecessor cleanup observation is invalid")
        return steps

    async def _drain_queue(self, result, changed, *, segment_ids=None):
        db = self.store.connection
        # Reconciliation/cleanup for retired parents always finishes before later uploads.
        try:
            jobs = (
                select_archive_queue(self, segment_ids)
                if OUTBOUND_POLICY == MASKING_POLICY and self._ordinary_inventory_preflight(require_loaded=False) and not self.store.get_setting(cold_archive.PLAN)
                else None
            )
        except (NativeArchiveQueueError, sqlite3.Error):
            result["blocked"].append({"reason": "native_queue_hold"})
            result["deferred"] += 1
            return "hold"
        if jobs is None:
            jobs = plan_queue(
                db,
                segment_ids,
                use_inprocess=self.docs_client is None and inventory_planner_loaded(),
            )
        if jobs is None:
            rows = db.execute("""SELECT id,segment_id FROM sync_jobs j WHERE stage NOT IN ('done','superseded','missing') AND NOT EXISTS (SELECT 1 FROM sync_jobs hold WHERE hold.segment_id=j.segment_id AND hold.stage='missing')
                ORDER BY CASE WHEN stage IN ('uploading','uncertain','registered','processing','ready','cleanup') THEN 0
                WHEN EXISTS(SELECT 1 FROM segment_parents p WHERE p.segment_id=j.segment_id) THEN 1 ELSE 2 END,id""")
            jobs = [
                row["id"] for row in rows if segment_ids is None or row["segment_id"] in segment_ids
            ]
        if jobs:
            self._batch_serial += 1
            self._batch = [0, len(jobs), 0]
            self._emit_progress("reconcile")
        previous_pool = self._markdown_writer_pool
        pool = (
            MarkdownWriterPool()
            if len(jobs) > 1
            and self.docs_client is None
            and type(self.adapter) is NotebookLMAdapter
            and OUTBOUND_POLICY == MASKING_POLICY
            else None
        )
        dispatch_load = None
        if (
            len(jobs) > 1
            and self.docs_client is None
            and not inventory_planner_loaded()
            and inventory_planner_available()
            and not self.store.get_setting(DOCS_SETTING)
        ):
            # The first dispatch retains the established helper. Optional FFI
            # startup overlaps the queue's already-authorized provider waits.
            dispatch_load = asyncio.create_task(asyncio.to_thread(prepare_inventory_planner))
        try:
            with (
                dispatch_timing(automatic=self._automatic),
                pool if pool is not None else nullcontext(),
            ):
                self._markdown_writer_pool = pool
                return await self._drain_batch(result, changed, jobs)
        finally:
            if dispatch_load is not None:
                if not dispatch_load.done():
                    dispatch_load.cancel()
                elif not dispatch_load.cancelled():
                    with suppress(Exception):
                        dispatch_load.result()
            self._markdown_writer_pool = previous_pool
            self._batch = None

    async def _drain_batch(self, result, changed, jobs):
        db = self.store.connection
        owned = jobs if isinstance(jobs, ArchiveQueue) else None
        held = self._dispatch_upload_holds() if owned is None else set()
        reported_cutovers = set()
        first = True
        for job_id in jobs:
            cancelled = False
            refreshed = None
            try:
                if owned is not None:
                    try:
                        owned.verify(fresh=first)
                        refreshed = owned.admit(job_id, time.time(), self._automatic)
                        first = False
                        if refreshed is None:
                            continue
                    except NativeArchiveQueueError:
                        result["blocked"].append({"reason": "native_queue_hold"})
                        result["deferred"] += 1
                        return "hold"
                    first = False
                job = db.execute(
                    """SELECT * FROM sync_jobs j WHERE id=?
                    AND stage NOT IN ('done','superseded','missing')
                    AND NOT EXISTS (SELECT 1 FROM sync_jobs hold
                        WHERE hold.segment_id=j.segment_id AND hold.stage='missing')""",
                    (job_id,),
                ).fetchone()
                if refreshed is not None and (job is None or job["stage"] != refreshed[0]):
                    result["blocked"].append({"reason": "native_queue_hold"})
                    result["deferred"] += 1
                    return "hold"
                if job is None:
                    continue
                segment = job["segment_id"]
                if owned is not None and owned.entries[job_id] != (segment, job["revision"]):
                    result["blocked"].append({"reason": "native_queue_hold"})
                    result["deferred"] += 1
                    return "hold"
                if refreshed is not None:
                    action = Predispatch(refreshed[2])
                else:
                    local_only = self._contains_local_only_dot(segment)
                    tentative_hold = not local_only and job["stage"] in ("pending", "blocked")
                    if tentative_hold and segment in held:
                        # An earlier job in this batch may have proved an old
                        # attempt and carried it to this successor.
                        held = self._dispatch_upload_holds()
                    lineage_held = tentative_hold and segment in held
                    report_cutover = (
                        lineage_held
                        and segment not in reported_cutovers
                        and segment in self._dispatch_upload_holds(native=False, cutover_only=True)
                    )
                    # Gather live evidence without changing the provider binding.
                    # Cheap, absolute holds need no further SQLite observations.
                    now = time.time()
                    facts = dict(
                        local_only=local_only,
                        lineage_held=lineage_held,
                        report_cutover=report_cutover,
                        automatic=self._automatic,
                        automatic_review=False,
                        review_required=job["error"] == DocsReconciliationRequired.code_value,
                        uncertain_doc=job["error"] == "docs_web_uncertain",
                        recoverable_doc=False,
                        registered=job["new_source_id"] is not None,
                        snapshot_changed=False,
                    )
                    if not local_only and not lineage_held:
                        if not self._automatic and facts["uncertain_doc"]:
                            # Only an exact pending/repair Docs journal allows
                            # immediate observation; uncertainty alone does not.
                            facts["recoverable_doc"] = (
                                db.execute(
                                    """SELECT 1 FROM google_docs_parts p JOIN checkpoints c
                                   ON c.key='docs-web:' || p.document_id
                                   WHERE p.segment_id=? AND CASE WHEN json_valid(c.value)
                                   THEN json_type(c.value,'$.pending')='object'
                                     OR json_type(c.value,'$.repair_pending')='object' ELSE 0 END""",
                                    (segment,),
                                ).fetchone()
                                is not None
                            )
                        if self._automatic:
                            facts["automatic_review"] = (
                                db.execute(
                                    """SELECT 1 FROM sync_jobs WHERE segment_id=? AND error=?
                                   AND stage NOT IN ('done','superseded','missing')""",
                                    (segment, DocsReconciliationRequired.code_value),
                                ).fetchone()
                                is not None
                            )
                        now = time.time()
                        if (
                            not facts["review_required"]
                            and not facts["recoverable_doc"]
                            and not facts["automatic_review"]
                            and tentative_hold
                            and not facts["registered"]
                            and job["next_attempt"] > now
                        ):
                            facts["snapshot_changed"] = self._pending_snapshot_changed(job_id)

                    action = native_predispatch(
                        job,
                        now,
                        use_inprocess=self.docs_client is None and inventory_planner_loaded(),
                        **facts,
                    )
                    if action is None:
                        action = portable_predispatch(job, now, **facts)
                if action != Predispatch.RUN:
                    if action == Predispatch.REPORT_LOCAL_ONLY:
                        result["blocked"].append(
                            {
                                "segment_id": segment,
                                "reason": "SnapshotError",
                                "detail": "Segment contains local-only Dot content; stored data retained.",
                            }
                        )
                    elif action == Predispatch.REPORT_CUTOVER:
                        reported_cutovers.add(segment)
                        result["blocked"].append(
                            {
                                "segment_id": segment,
                                "reason": "legacy_docs_cutover_unresolved",
                                "detail": (
                                    "Verify the earlier Markdown upload before publishing "
                                    "this lineage. Its original attempt was retained."
                                ),
                            }
                        )
                    result["deferred"] += 1
                    continue
                if refreshed is not None:
                    try:
                        owned.verify_refresh(refreshed[1])
                    except (NativeArchiveQueueError, sqlite3.Error):
                        result["blocked"].append({"reason": "native_queue_hold"})
                        result["deferred"] += 1
                        return "hold"
                try:
                    if await self._process(job):
                        # Cold compaction processes its keeper again to clean up
                        # superseded sources. Count that pass in the batch, not
                        # as a second completed job in the run.
                        if job["id"] not in self._completed_jobs:
                            self._completed_jobs.add(job["id"])
                            result["completed"] += 1
                        self._batch[2] += 1
                except SpareSlotNeeded:
                    return "merge"
                except _UnconfirmedMarkdown as exc:
                    result["deferred"] += 1
                    if owned is not None:
                        state = owned.unconfirmed_result(job_id, exc.witness)
                        result["blocked"].append({
                            "segment_id": segment, "reason": "native_run_result_unconfirmed",
                            "state": state,
                        })
                        return "hold"
                except _DispatchDeferred:
                    result["deferred"] += 1
                except OutboundSnapshotConflict as exc:
                    _record_outbound_conflict(result, exc)
                    return "blocked"
                except Exception as exc:
                    if isinstance(exc, SnapshotError) and self._pending_snapshot_changed(job["id"]):
                        changed.add(job["segment_id"])
                        continue
                    kind = failure_code(exc)
                    if kind == "processing_failed":
                        latest = db.execute(
                            "SELECT new_source_id,stage,failure_phase FROM sync_jobs WHERE id=?",
                            (job["id"],),
                        ).fetchone()
                        failed = latest["new_source_id"]
                        mapped = db.execute(
                            "SELECT 1 FROM source_map WHERE source_id=?", (failed,)
                        ).fetchone()
                        facts = dict(
                            has_source=bool(failed),
                            owned=bool(failed and self._owns(failed)),
                            mapped=bool(mapped),
                            processing=latest["stage"] == "processing",
                            finalize_uncertain=latest["failure_phase"] == "finalize_uncertain",
                        )
                        decision = (
                            native_processing_failure(**facts) if self.docs_client is None else None
                        )
                        if decision is None:
                            decision = portable_processing_failure(**facts)
                        if decision == "hold_uncertain":
                            # A delete RPC can return normally for an unknown
                            # source; absence cannot resolve an ambiguous send.
                            kind = "UploadUncertain"
                        elif decision == "cleanup":
                            try:
                                self._emit_progress("cleanup", job["segment_id"])
                                present = {source["id"] for source in await self._list_sources()}
                                if failed in present:
                                    await self._delete_verified(failed)
                                with db:
                                    db.execute(
                                        """UPDATE sync_jobs SET stage='pending',new_source_id=NULL,
                                           failure_phase=NULL WHERE id=?""",
                                        (job["id"],),
                                    )
                            except Exception:
                                # Retry cleanup without discarding a committed source.
                                kind = "failed_source_cleanup"
                    disposition = RETRYABLE
                    if isinstance(exc, DocsReconciliationRequired):
                        disposition = MANUAL_REVIEW
                    elif isinstance(exc, SourceQuota) or kind in {
                        "auth_required",
                        "docs_web_auth_required",
                    }:
                        disposition = BATCH_BLOCKING
                    failed_at, previous_attempts = time.time(), job["attempts"]
                    journal = native_failure(
                        disposition,
                        failed_at,
                        previous_attempts,
                        use_inprocess=self.docs_client is None and inventory_planner_loaded(),
                    )
                    if journal is None:
                        if disposition == MANUAL_REVIEW:
                            journal = ("review", None, None)
                        else:
                            retry = rust_retry(failed_at, previous_attempts)
                            if retry is None:
                                retry = (
                                    previous_attempts + 1,
                                    failed_at + min(3600, 30 * 2 ** min(previous_attempts, 7)),
                                )
                            action = (
                                "retry_stop" if disposition == BATCH_BLOCKING else "retry_continue"
                            )
                            journal = (action, *retry)
                    action, attempts, next_attempt = journal
                    if action == "review":
                        with db:
                            db.execute(
                                """UPDATE sync_jobs SET error=?,failure_phase=?
                                   WHERE id=?""",
                                (kind, exc.observation, job["id"]),
                            )
                        result["blocked"].append(
                            {
                                "segment_id": job["segment_id"],
                                "reason": kind,
                                "observation": exc.observation,
                            }
                        )
                        logger.warning("Sync %s: %s (%s)", job["segment_id"], kind, exc.observation)
                        continue
                    bound_retry = isinstance(exc, _BoundSyncReadFailure)
                    experimental_retry = self._native_failure_writer and self.docs_client is None
                    native = None
                    if bound_retry or experimental_retry:
                        native = record_sync_failure(
                            self.store,
                            job,
                            kind=kind,
                            exception_class=(
                                "source_quota" if isinstance(exc, SourceQuota) else "ordinary"
                            ),
                            expected_action=action,
                            failed_at=failed_at,
                            enabled=True,
                            **(
                                {"binding": exc.binding, "bound_version": exc.journal_version,
                                 **({"snapshot_sha": exc.snapshot_sha} if exc.snapshot_sha else {}),
                                 **({"generation": exc.generation} if exc.generation else {})}
                                if bound_retry else {}
                            ),
                        )
                    if native is False or (native is None and (
                        experimental_retry or (bound_retry and exc.generation is not None)
                    )):
                        self._native_failure_hold = {
                            "segment_id": job["segment_id"],
                            "reason": "native_failure_receipt_hold",
                        }
                        result["blocked"].append(dict(self._native_failure_hold))
                        result["deferred"] += 1
                        return "hold"
                    if native is not None:
                        action, attempts, next_attempt = native
                    else:
                        # Older paired helpers can still use the portable writer,
                        # but must not journal stale inventory against a new scope.
                        with db:
                            if bound_retry:
                                from .rust_sync_direct_reconciliation import (
                                    capture_inventory_binding,
                                )

                                db.execute("BEGIN IMMEDIATE")
                                if capture_inventory_binding(db) != exc.binding:
                                    _record_outbound_conflict(
                                        result, OutboundSnapshotConflict(job["segment_id"])
                                    )
                                    return "blocked"
                            db.execute(
                                """UPDATE sync_jobs SET attempts=attempts+1,next_attempt=?,error=? WHERE id=?""",
                                (next_attempt, kind, job["id"]),
                            )
                    failure = {
                        "segment_id": job["segment_id"],
                        "reason": kind,
                        "attempts": attempts,
                        "next_attempt": next_attempt,
                    }
                    result["blocked"].append(failure)
                    # The persisted deadline suppresses repeated scan messages, including restarts.
                    logger.warning(
                        "Sync %s: %s; retry at %.0f (attempt %s)",
                        job["segment_id"],
                        kind,
                        next_attempt,
                        failure["attempts"],
                    )
                    if action == "retry_stop":
                        # A batch-wide stop is not a recoverable per-job block.
                        # Keep Docs on its established outcome contract.
                        return "retry_stop" if self.docs_client is None else "blocked"
            except asyncio.CancelledError:
                cancelled = True
                raise
            finally:
                if not cancelled:
                    self._batch[0] += 1
                    self._emit_progress(*self._last_phase)
        return (
            "blocked"
            if any(
                f.get("reason") not in {"UploadUncertain", "CapacityError"}
                for f in result["blocked"]
            )
            else "complete"
        )

    async def _drain(self, result):
        changed: set[str] = set()
        outcome = await self._drain_queue(result, changed)
        # Only a dirty first pass needs the native continuation decision.
        # Docs remains on the established portable route.
        facts = dict(changed=bool(changed), outbound_conflict=_has_outbound_conflict(result))
        continuation = (
            native_drain_continuation(outcome, **facts)
            if changed and self.docs_client is None
            else None
        )
        if continuation is None:
            continuation = portable_drain_continuation(outcome, **facts)
        if continuation != DrainNext.REBUILD_CHANGED:
            if continuation == DrainNext.DEFER_CHANGED:
                result["deferred"] += len(changed)
            return "blocked" if outcome == "retry_stop" else outcome

        # Capture can continue throughout the sync. Rebuild once and leave
        # further edits pending so a busy conversation cannot stall the run.
        try:
            self._build_segments(result)
            self._enqueue()
        except OutboundSnapshotConflict as exc:
            _record_outbound_conflict(result, exc)
            return "blocked"
        except (SnapshotError, RawOutboundRenderError):
            result["blocked"].append({"reason": "SnapshotError"})
            return "blocked"
        still_changed: set[str] = set()
        outcome = await self._drain_queue(result, still_changed, segment_ids=changed)
        result["deferred"] += len(still_changed)
        return "blocked" if outcome == "retry_stop" else outcome

    def _build_segments(self, result):
        self._emit_progress("prepare")
        try:
            self.builder.build()
        except SourceBudgetError:
            pass
        except CapacityError as exc:
            result["blocked"].extend(
                getattr(self.builder, "blocked", [])
                or [{"reason": "CapacityError", "detail": str(exc)}]
            )
        else:
            result["blocked"].extend(getattr(self.builder, "blocked", []))

    async def _archive_inactive(self, result):
        db = self.store.connection
        plan = self.store.get_setting(cold_archive.PLAN)
        if not plan:
            if self.store.get_setting(cold_archive.NEXT_CHECK, 0) > time.time():
                return
            self._emit_progress("prepare")
            plan = cold_archive.stage_replacement(self.builder, await self._list_sources())
            self.store.set_setting(cold_archive.NEXT_CHECK, time.time() + 86_400)
            if not plan:
                return
        children = set(plan["children"])
        with db:
            db.execute("BEGIN IMMEDIATE")
            for (segment_id,) in db.execute(
                """SELECT id FROM segments WHERE state!='retired' AND content_hash=''
                AND id IN (SELECT value FROM json_each(?)) ORDER BY id""",
                (json.dumps(sorted(children)),),
            ).fetchall():
                self.builder._refresh(segment_id)
        self._enqueue(segment_ids=children)
        await self._drain_queue(result, set(), segment_ids=children)
        if "cleanup" in plan or _has_outbound_conflict(result):
            return
        inventory = {source["id"] for source in await self._list_sources() if source.get("ready")}
        with db:
            db.execute("BEGIN IMMEDIATE")
            replacements = cold_archive.ready_replacements(self.store, plan)
            if not replacements or not replacements <= inventory:
                return
            keeper = plan["children"][0]
            job = db.execute(
                """SELECT j.id,j.old_source_ids FROM sync_jobs j JOIN source_map s
                USING(segment_id,revision) WHERE s.segment_id=? AND j.stage='done'""",
                (keeper,),
            ).fetchone()
            if not job:
                return
            old = list(
                dict.fromkeys(
                    old_id
                    for parent in plan["parents"]
                    for old_id in self._old_sources(parent)
                    if old_id not in replacements
                )
            )
            db.executemany(
                "UPDATE segments SET state='retired' WHERE id=?",
                ((p,) for p in plan["parents"]),
            )
            db.execute(
                "UPDATE sync_jobs SET stage='cleanup',old_source_ids=? WHERE id=?",
                (json.dumps(old), job["id"]),
            )
            plan["cleanup"] = job["id"]
            db.execute(
                "UPDATE settings SET value=? WHERE key=?", (json.dumps(plan), cold_archive.PLAN)
            )
        await self._drain_queue(result, set(), segment_ids={keeper})

    async def run_once(self) -> dict:
        """Run one sync cycle with exclusive archive/notebook-binding ownership."""
        with archive_lock(self.store.path):
            return await self._run_once_locked()

    @contextmanager
    def _docs_inventory_writer(self):
        if os.environ.get("AI_MEMORY_EXPERIMENT_DOCS_READY_WRITER") != "1":
            yield
            return
        from .rust_docs_ready_writer import ReadyDocsLease

        with ReadyDocsLease() as lease:
            self._docs_ready_pool = lease
            try:
                yield
            finally:
                self._docs_ready_pool = None

    async def _run_once_locked(self, *, automatic=False, archive_only=False) -> dict:
        """Run while the caller holds archive_lock(self.store.path).

        CLI callers acquire the lock before reading settings or constructing the
        adapter, then retain it across this await. Direct callers use run_once.
        """
        self._reset_progress()
        self._automatic = automatic
        with (
            self._docs_inventory_writer(),
            sync_activity(
                self.store.path,
                automatic=automatic,
                store_file_identity=self.store.telemetry_file_identity,
            ) as self._activity,
        ):
            try:
                with suppress(OSError):
                    prune_completed_snapshots(self.store, self.output_dir)
                if archive_only:
                    result = {"completed": 0, "deferred": 0, "blocked": []}
                    try:
                        await self._archive_inactive(result)
                    except OutboundSnapshotConflict as exc:
                        _record_outbound_conflict(result, exc)
                    result["status"] = self.store.status()
                    result["archive_pending"] = bool(self.store.get_setting(cold_archive.PLAN))
                    return result
                return await self._run_with_activity()
            finally:
                self._activity = None
                self._automatic = False

    async def _reconcile_and_enqueue(self, result):
        prewarmer = self._fresh_outbound_prewarmer
        worker = (
            prewarmer(self.store, require_inventory=True)
            if prewarmer is not None
            and OUTBOUND_POLICY == MASKING_POLICY
            and self.docs_client is None
            and type(self.builder) is SegmentBuilder
            else None
        )
        with worker if worker is not None else nullcontext():
            with reconcile_timing(automatic=self._automatic):
                self._emit_progress("reconcile")
                result["blocked"].extend(await self._reconcile_mapped_sources())
                if worker is None:
                    self._enqueue()
                else:
                    self._enqueue(prewarmed_writer=worker)

    async def _run_native_cycle(self, cycle, result):
        """Execute scoped effects in the order selected by the packaged Rust driver."""
        action = CycleAction.START
        outcome = CycleOutcome.OK
        flags = 4 if needs_local_preparation(self.store) else 0
        seen: set[CycleAction] = set()
        try:
            while True:
                action = cycle.step(action, outcome, flags=flags)
                if action in seen or action == CycleAction.START:
                    raise NativeCycleError("Invalid sync cycle action")
                seen.add(action)
                outcome = CycleOutcome.OK
                flags = 0
                if action == CycleAction.PREPARE_BUILD:
                    try:
                        self._build_segments(result)
                    except RawOutboundRenderError:
                        result["blocked"].append({"reason": "SnapshotError"})
                        break
                elif action == CycleAction.PREPARE_REPORT:
                    self._emit_progress("prepare")
                elif action == CycleAction.RECONCILE_ENQUEUE:
                    try:
                        await self._reconcile_and_enqueue(result)
                    except OutboundSnapshotConflict as exc:
                        _record_outbound_conflict(result, exc)
                        break
                    except (SnapshotError, RawOutboundRenderError):
                        result["blocked"].append({"reason": "SnapshotError"})
                        break
                    except (NotebookLMError, ConnectionError, TimeoutError) as exc:
                        result["blocked"].append({"reason": failure_code(exc)})
                        result["status"] = self.store.status()
                        result["status"]["sync_status"] = "pending"
                        return result
                elif action in (
                    CycleAction.DRAIN_INITIAL,
                    CycleAction.DRAIN_AFTER_MERGE,
                    CycleAction.DRAIN_FINAL,
                ):
                    try:
                        drained = await self._drain(result)
                    except OutboundSnapshotConflict as exc:
                        if action == CycleAction.DRAIN_INITIAL:
                            raise
                        _record_outbound_conflict(result, exc)
                        break
                    except CapacityError as exc:
                        if action == CycleAction.DRAIN_INITIAL:
                            raise
                        result["blocked"].append({"reason": "CapacityError", "detail": str(exc)})
                        break
                    outcome = {
                        "complete": CycleOutcome.COMPLETE,
                        "merge": CycleOutcome.MERGE,
                        "blocked": CycleOutcome.STOPPED,
                        "retry_stop": CycleOutcome.STOPPED,
                        "hold": CycleOutcome.STOPPED,
                    }.get(drained)
                    if outcome is None:
                        raise NativeCycleError("Invalid sync drain outcome")
                    if action == CycleAction.DRAIN_INITIAL and outcome != CycleOutcome.STOPPED:
                        status = self.store.status()
                        if (
                            status["unassigned_messages"]
                            and status["segments"] >= self.builder.max_active
                        ):
                            flags |= 1
                        if self.store.get_setting(cold_archive.PLAN):
                            flags |= 2
                elif action in (
                    CycleAction.MERGE_QUOTA,
                    CycleAction.MERGE_CAPACITY,
                    CycleAction.BUILD_ENQUEUE,
                ):
                    try:
                        self._emit_progress("prepare")
                        if action == CycleAction.BUILD_ENQUEUE:
                            self.builder.build()
                        else:
                            self.builder.merge_oldest(
                                include_open=action == CycleAction.MERGE_QUOTA
                            )
                        self._enqueue()
                    except OutboundSnapshotConflict as exc:
                        _record_outbound_conflict(result, exc)
                        break
                    except CapacityError as exc:
                        result["blocked"].append({"reason": "CapacityError", "detail": str(exc)})
                        break
                elif action in (CycleAction.FINISH, CycleAction.REPORT_QUOTA_FINISH):
                    if action == CycleAction.REPORT_QUOTA_FINISH:
                        result["blocked"].append(
                            {
                                "reason": "SourceQuota",
                                "detail": "Another merge is needed; retry sync",
                            }
                        )
                    break
                else:
                    raise NativeCycleError("Unexpected sync cycle action")
        except NativeCycleError:
            # A driver selected for this invocation is never replaced by
            # compatibility code after an uncertain transition.
            result["blocked"].append({"reason": "SnapshotError"})
            result["status"] = self.store.status()
            result["status"]["sync_status"] = "pending"
            return result
        result["status"] = self.store.status()
        if self._native_failure_hold is not None:
            result["status"]["sync_status"] = "pending"
        return result

    async def _run_with_activity(self) -> dict:
        result = {"completed": 0, "deferred": 0, "blocked": []}
        if self._native_failure_hold is not None:
            # No automatic replay on this engine after an uncertain handoff.
            # A new invocation needs authoritative durable reconciliation.
            result["blocked"].append(dict(self._native_failure_hold))
            result["deferred"] = 1
            result["status"] = self.store.status()
            return result
        self.docs_write_payload_bytes = 0
        if (
            self.docs_client is None
            and type(self.builder) is SegmentBuilder
            and current_archive_lock_fd(self.store.path) is not None
            and not self.store.get_setting(DOCS_SETTING)
        ):
            cycle = open_native_cycle()
            if cycle is not None:
                return await self._run_native_cycle(cycle, result)
        try:
            hybrid = self.docs_client is not None and self.store.get_setting(cold_archive.ENABLED)
            if needs_local_preparation(self.store):
                if hybrid:
                    cold_archive.stage_unassigned(self.builder)
                self._build_segments(result)
            else:
                self._emit_progress("prepare")
            await self._reconcile_and_enqueue(result)
        except OutboundSnapshotConflict as exc:
            _record_outbound_conflict(result, exc)
            result["status"] = self.store.status()
            return result
        except (SnapshotError, RawOutboundRenderError):
            result["blocked"].append({"reason": "SnapshotError"})
            result["status"] = self.store.status()
            return result
        except (NotebookLMError, ConnectionError, TimeoutError) as exc:
            result["blocked"].append({"reason": failure_code(exc)})
            result["status"] = self.store.status()
            result["status"]["sync_status"] = "pending"
            return result
        drained = await self._drain(result)
        if drained in {"complete", "merge"}:
            # One merge per invocation bounds network work; a daemon can continue next cycle.
            status = self.store.status()
            if not self.store.get_setting(cold_archive.PLAN) and (
                drained == "merge"
                or status["unassigned_messages"]
                and status["segments"] >= self.builder.max_active
            ):
                try:
                    self._emit_progress("prepare")
                    self.builder.merge_oldest(include_open=drained == "merge")
                    self._enqueue()
                    if await self._drain(result) == "complete":
                        self._emit_progress("prepare")
                        self.builder.build()
                        self._enqueue()
                        if await self._drain(result) == "merge":
                            result["blocked"].append(
                                {
                                    "reason": "SourceQuota",
                                    "detail": "Another merge is needed; retry sync",
                                }
                            )
                except OutboundSnapshotConflict as exc:
                    _record_outbound_conflict(result, exc)
                except CapacityError as exc:
                    result["blocked"].append({"reason": "CapacityError", "detail": str(exc)})
        if hybrid and not _has_outbound_conflict(result):
            try:
                await self._archive_inactive(result)
            except OutboundSnapshotConflict as exc:
                _record_outbound_conflict(result, exc)
            except (
                CapacityError,
                SnapshotError,
                NotebookLMError,
                ConnectionError,
                TimeoutError,
            ) as exc:
                result["blocked"].append({"reason": failure_code(exc)})
        result["status"] = self.store.status()
        if result["status"]["sync_status"] == "up_to_date" and any(
            "document_segment" in item for item in result["blocked"]
        ):
            result["status"]["sync_status"] = "pending"
        if self.docs_client is not None:
            result["docs_web_write_payload_bytes"] = self.docs_write_payload_bytes
        return result
