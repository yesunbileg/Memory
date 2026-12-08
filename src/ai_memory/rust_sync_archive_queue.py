"""Bound ordinary queue selection from a Rust-owned archive read snapshot."""

import json
import os
import sqlite3
import struct
from collections.abc import Callable
from dataclasses import dataclass
from itertools import pairwise

from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_docs_ready_writer import _helper_stamp, _pinned_helper
from .rust_sync_direct_reconciliation import capture_inventory_binding
from .rust_sync_finish_cleanup import _MAX_PACKET, _seal_packet, borrow_archive_writer

_LIVE_STAGES = frozenset({
    "pending", "blocked", "uploading", "uncertain", "registered", "processing", "ready", "cleanup",
})
_LIMIT = 4096
_RESPONSE_LIMIT = 1024 * 1024


class NativeArchiveQueueError(RuntimeError):
    """An admitted queue failed; do not select an alternative batch."""


@dataclass(frozen=True)
class ArchiveQueue:
    entries: dict
    verify: Callable[..., None]
    admit: Callable
    verify_refresh: Callable
    unconfirmed_result: Callable

    def __len__(self):
        return len(self.entries)

    def __iter__(self):
        return iter(self.entries)


def select_archive_queue(engine, segment_ids):
    """Select the bound ordinary queue, or keep an explicit portable exception.

    An absent owner/binding or an oversized request is not an admitted scope.
    Once a bounded, bound native owner exists, a broken selector capability
    is a hold, not permission to switch to the legacy queue/retry planner.
    """
    store, adapter = engine.store, engine.adapter
    owner = borrow_archive_writer(store)
    if owner is None:
        return None
    binary, path, lock, identity = owner
    db = store.connection
    binding = capture_inventory_binding(db)
    if not binding[2][0] or not binding[2][1] or binding[2][4] is not None:
        return None

    cap = "--archive-queue-capability-v1"

    def verify(*, fresh=False):
        try:
            actual = capture_inventory_binding(db)
            if (
                engine.store is not store or store.connection is not db
                or engine.adapter is not adapter or engine.docs_client is not None
                or borrow_archive_writer(store) != owner
                or (actual != binding if fresh else actual[2] != binding[2])
            ):
                raise NativeArchiveQueueError("Archive queue scope changed")
        except (OSError, ValueError, sqlite3.Error) as exc:
            raise NativeArchiveQueueError("Archive queue scope unavailable") from exc

    try:
        scope = None if segment_ids is None else tuple(segment_ids)
        if scope is not None and (
            len(scope) > _LIMIT or any(type(key) is not str or not 0 < len(key.encode()) <= 128
                                       for key in scope)
        ):
            return None
        packet = json.dumps(
            dict(version=1, archive=str(path), device=identity[0], inode=identity[1],
                 binding=binding[2], scope=scope),
            separators=(",", ":"),
        ).encode("ascii")
        if len(packet) > _MAX_PACKET:
            return None
        stamp = _helper_stamp(binary)
        if not stamp:
            raise ValueError("Archive queue helper cannot be pinned")
        with _pinned_helper(binary, stamp) as helper:
            reply = _run_local_rust(
                [f"/proc/self/fd/{helper}", cap], child_errors=set(), pass_fds=(helper,),
                timeout=0.75, response_limit=64,
            )
    except (OSError, ValueError, TypeError, _BridgeError) as exc:
        verify(fresh=True)
        raise NativeArchiveQueueError("Archive queue selector unavailable") from exc
    if reply != b"memory-archive-queue-v1\n":
        verify(fresh=True)
        raise NativeArchiveQueueError("Required archive queue selector capability unavailable")

    verify(fresh=True)
    try:
        fd = _seal_packet(packet, "memory-archive-queue")
        try:
            with _pinned_helper(binary, stamp) as helper:
                raw = _run_local_rust(
                    [f"/proc/self/fd/{helper}", "--select-archive-queue", str(fd)],
                    child_errors=set(), inherited_stdin=lock, pass_fds=(helper, fd),
                    timeout=1.25, response_limit=_RESPONSE_LIMIT,
                )
        finally:
            os.close(fd)
        decoded = json.loads(
            raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant,
        )
        verify(fresh=True)
        if type(decoded) is not dict or type(decoded.get("version")) is not int:
            raise ValueError("Invalid queue response")
        if decoded == {"version": 1, "status": "capacity"}:
            # Native did not select anything and has no effects on the archive.
            return None
        if (
            set(decoded) != {"version", "status", "jobs"}
            or decoded["version"] != 1 or decoded["status"] != "selected"
            or type(decoded["jobs"]) is not list or len(decoded["jobs"]) > _LIMIT
        ):
            raise ValueError("Invalid queue selection")
        entries = {}
        for item in decoded["jobs"]:
            if type(item) is not list or len(item) != 3:
                raise ValueError("Invalid queue item")
            job_id, segment, revision = item
            if (
                type(job_id) is not int or not 0 < job_id < 2**63 or job_id in entries
                or type(revision) is not int or not 0 < revision < 2**63
                or type(segment) is not str or not 0 < len(segment.encode()) <= 128
                or (scope is not None and segment not in scope)
            ):
                raise ValueError("Invalid queue identity")
            entries[job_id] = (segment, revision)
        # Recheck membership and monotonic rank, without doing a second sort
        # or using this observation to dispatch an omitted job.
        scope_json = json.dumps(scope) if scope is not None else None
        eligibility = """j.stage NOT IN ('done','superseded','missing')
            AND NOT EXISTS(SELECT 1 FROM main.sync_jobs h
                WHERE h.segment_id=j.segment_id AND h.stage='missing')
            AND (?1 IS NULL OR j.segment_id IN (SELECT value FROM json_each(?1)))"""
        size = db.execute(
            f"SELECT count(*) FROM main.sync_jobs j WHERE {eligibility}", (scope_json,),
        ).fetchone()[0]
        actual = {
            job_id: (segment, revision, rank)
            for job_id, segment, revision, rank in db.execute(
                f"""SELECT j.id,j.segment_id,j.revision,CASE
                     WHEN j.stage IN ('uploading','uncertain','registered','processing','ready','cleanup')
                       THEN 0
                     WHEN EXISTS(SELECT 1 FROM main.segment_parents p WHERE p.segment_id=j.segment_id)
                       THEN 1 ELSE 2 END
                   FROM main.sync_jobs j WHERE {eligibility}
                     AND j.id IN (SELECT value FROM json_each(?2))""",
                (scope_json, json.dumps(list(entries))),
            )
        }
        verify(fresh=True)
        if size != len(entries) or {key: row[:2] for key, row in actual.items()} != entries:
            raise ValueError("Queue selection did not match the eligible archive identities")
        keys = [(actual[key][2], key) for key in entries]
        if any(left >= right for left, right in pairwise(keys)):
            raise ValueError("Queue selection did not preserve priority")
        def verify_refresh(witness):
            verify()
            if capture_inventory_binding(db) != witness:
                raise NativeArchiveQueueError("Refreshed queue job changed before dispatch")

        def admit(job_id, now, automatic):
            try:
                verify()
                current = capture_inventory_binding(db)
                segment, revision = entries[job_id]
                row = [job_id, segment, revision]
                request = json.dumps(
                    dict(job=dict(version=1, archive=str(path), device=identity[0], inode=identity[1],
                                  binding=binding[2], job_id=job_id, segment=segment, revision=revision),
                         now_bits=struct.unpack(">Q", struct.pack(">d", now))[0], automatic=automatic),
                    separators=(",", ":"),
                ).encode("ascii")
                if len(request) > _MAX_PACKET:
                    raise ValueError("Queue refresh request too large")
                fd = _seal_packet(request, "memory-archive-queue-admission")
                try:
                    with _pinned_helper(binary, stamp) as helper:
                        raw = _run_local_rust(
                            [f"/proc/self/fd/{helper}", "--admit-archive-queue", str(fd)],
                            child_errors=set(), inherited_stdin=lock, pass_fds=(helper, fd),
                            timeout=1.25, response_limit=1024,
                        )
                finally:
                    os.close(fd)
                verify_refresh(current)
                decoded = json.loads(
                    raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant,
                )
                if type(decoded) is not dict or type(decoded.get("version")) is not int:
                    raise ValueError("Invalid queue refresh response")
                if decoded in ({"version": 1, "status": "held"},
                               {"version": 1, "status": "stale"}):
                    return None
                if (
                    set(decoded) != {"version", "status", "job", "stage", "action"}
                    or decoded["version"] != 1 or decoded["status"] != "eligible"
                    or type(decoded["job"]) is not list or len(decoded["job"]) != 3
                    or type(decoded["job"][0]) is not int or type(decoded["job"][2]) is not int
                    or decoded["job"] != row
                    or type(decoded["stage"]) is not str or decoded["stage"] not in _LIVE_STAGES
                    or type(decoded["action"]) is not str
                    or decoded["action"] not in ("run", "defer", "report_local_only")
                ):
                    raise ValueError("Invalid queue refresh receipt")
                return decoded["stage"], current, decoded["action"]
            except (OSError, ValueError, KeyError, TypeError, RecursionError, sqlite3.Error,
                    _BridgeError) as exc:
                raise NativeArchiveQueueError("Native queue refresh could not be verified") from exc

        def unconfirmed_result(job_id, witness):
            if witness is None:
                return "unknown"
            try:
                verify()
                current = capture_inventory_binding(db)
                segment, revision = entries[job_id]
                request = json.dumps(
                    dict(witness, outcome="unconfirmed",
                         job=dict(version=1, archive=str(path), device=identity[0],
                                  inode=identity[1], binding=binding[2], job_id=job_id,
                                  segment=segment, revision=revision)),
                    separators=(",", ":"),
                ).encode("ascii")
                if len(request) > _MAX_PACKET:
                    return "unknown"
                fd = _seal_packet(request, "memory-archive-run-result")
                try:
                    with _pinned_helper(binary, stamp) as helper:
                        raw = _run_local_rust(
                            [f"/proc/self/fd/{helper}", "--archive-run-result", str(fd)],
                            child_errors=set(), inherited_stdin=lock, pass_fds=(helper, fd),
                            timeout=1.25, response_limit=1024,
                        )
                finally:
                    os.close(fd)
                verify_refresh(current)
                result = json.loads(
                    raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant,
                )
                if (type(result) is dict and set(result) == {"version", "job", "state", "decision"}
                    and type(result["version"]) is int and result["version"] == 1
                    and type(result["job"]) is list and len(result["job"]) == 3
                    and type(result["job"][0]) is int and type(result["job"][2]) is int
                    and result["job"] == [job_id, segment, revision]
                    and result["decision"] == "stop"
                    and result["state"] in ("unknown", "held", "unstarted", "superseded",
                                            "observe_uncertain", "observe_registered",
                                            "cleanup", "completed")):
                    return result["state"]
            except (OSError, ValueError, KeyError, TypeError, RecursionError, sqlite3.Error,
                    _BridgeError, NativeArchiveQueueError):
                pass
            return "unknown"

        try:
            with _pinned_helper(binary, stamp) as helper:
                admission_cap = _run_local_rust(
                    [f"/proc/self/fd/{helper}", "--archive-queue-admission-capability-v1"],
                    child_errors=set(), pass_fds=(helper,), timeout=0.75, response_limit=64,
                )
        except _BridgeError:
            admission_cap = None
        verify(fresh=True)
        if admission_cap != b"memory-archive-queue-admission-v1\n":
            raise NativeArchiveQueueError("Required archive queue admission capability unavailable")
        return ArchiveQueue(entries, verify, admit, verify_refresh, unconfirmed_result)
    except (OSError, ValueError, TypeError, RecursionError, sqlite3.Error, _BridgeError) as exc:
        raise NativeArchiveQueueError("Native archive queue receipt could not be verified") from exc
