"""Bounded native body-word planning for the existing SQLite segment builder."""

import json
import os
import sqlite3
import subprocess
from dataclasses import dataclass

from ._native_helpers import bundled_helper
from .rust_catalog import _invalid_constant, _unique_keys

_MAX_ITEMS = 65_536
_MAX_WIRE = 1024 * 1024


@dataclass(frozen=True)
class MembershipPlan:
    assigned: int
    starts: tuple[int, ...]
    budget_exhausted: bool
    seal_after_last: bool
    write_chunk: int
    refresh_slots: tuple[int, ...] | None = None


def _matches_words(plan, words, target, active, max_active, open_words):
    """Verify a compact receipt without executing the per-message owner loop."""
    count, cuts = plan.assigned, plan.starts
    if (
        not 0 <= count <= len(words)
        or len(cuts) > max_active
        or any(not 0 <= start < count for start in cuts)
        or any(a >= b for a, b in zip(cuts, cuts[1:], strict=False))
        or active + len(cuts) > max_active
        or plan.budget_exhausted != (count < len(words))
        or (plan.budget_exhausted and active + len(cuts) != max_active)
    ):
        return False
    used = open_words
    starts = cuts if cuts and cuts[0] == 0 else (0, *cuts)
    cut_set = set(cuts)
    if count:
        for start, end in zip(starts, (*starts[1:], count), strict=True):
            if start in cut_set:
                if used is not None and (used == 0 or used + words[start] <= target):
                    return False
                used = 0
            elif used is None:
                return False
            # Counts are nonnegative. A nonempty segment must fit, but an
            # empty segment may accept one over-target item. Check the last
            # append to prove all prior monotonic prefixes fit as well.
            previous = used + sum(words[start : end - 1])
            used = previous + words[end - 1]
            if previous and used > target:
                return False
    if not plan.budget_exhausted:
        return not plan.seal_after_last
    full = used is not None and used > 0 and used + words[count] > target
    return (used is None or full) and plan.seal_after_last is bool(full)


def apply_native_membership(db, pending, plan, open_id, position, open_segment):
    """Apply the already-validated groups. Never fall back after the first write."""
    assert db.in_transaction
    sid = open_id
    touched = set()
    starts = plan.starts if plan.starts and plan.starts[0] == 0 else (0, *plan.starts)
    cut_set = set(plan.starts)
    if plan.assigned:
        for start, end in zip(starts, (*starts[1:], plan.assigned), strict=True):
            if start in cut_set:
                if sid is not None:
                    db.execute("UPDATE segments SET state='sealed' WHERE id=?", (sid,))
                sid = open_segment()
                position = 0
            assert sid is not None
            touched.add(sid)
            for chunk_start in range(start, end, plan.write_chunk):
                chunk_end = min(end, chunk_start + plan.write_chunk)
                count = chunk_end - chunk_start
                placeholders = ",".join(["(?,?,?)"] * count)
                parameters = tuple(
                    item
                    for index in range(chunk_start, chunk_end)
                    for item in (sid, pending[index]["id"], position + index - chunk_start)
                )
                db.execute(f"INSERT INTO segment_messages VALUES {placeholders}", parameters)
                position += count
    if plan.seal_after_last:
        db.execute("UPDATE segments SET state='sealed' WHERE id=?", (sid,))
    return touched


def planner_available():
    try:
        return bundled_helper("memory-rust-cli") is not None
    except ValueError:
        return False


def native_plan(
    db, words, target_words, max_words, max_active, open_words, *, refresh_rows=None
):
    incremental = refresh_rows is not None
    if not (0 if incremental else 1) <= len(words) <= _MAX_ITEMS or not db.in_transaction:
        return None
    try:
        binary = bundled_helper("memory-rust-cli")
        if binary is None:
            return None
        # Custom triggers can change ownership actions after a planned insert.
        # The portable loop re-observes SQLite after each such operation.
        if any(
            db.execute(
                f"SELECT 1 FROM {domain}.sqlite_schema WHERE type='trigger' LIMIT 1"
            ).fetchone()
            for domain in ("main", "temp")
        ):
            return None
        active = db.execute("SELECT COUNT(*) FROM segments WHERE state!='retired'").fetchone()[0]
        write_chunk = min(db.getlimit(sqlite3.SQLITE_LIMIT_VARIABLE_NUMBER) // 3, 512)
        if write_chunk < 1:
            return None
        payload = {
            "version": 2,
            "pending_words": words,
            "target_words": target_words,
            "max_words": max_words,
            "max_active": max_active,
            "active": active,
            "open_words": open_words,
        }
        if incremental:
            if len(refresh_rows) != active or active > max_active:
                return None
            payload = {
                "version": 3,
                "membership": payload,
                "refresh_rows": [
                    {"dirty": not row["content_hash"], "open": row["state"] == "open"}
                    for row in refresh_rows
                ],
            }
        raw = json.dumps(payload, separators=(",", ":")).encode()
        if len(raw) > _MAX_WIRE:
            return None
        result = subprocess.run(
            [binary, "--plan-segment-membership"],
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            input=raw,
            capture_output=True,
            check=False,
            timeout=2,
        )
        if result.returncode or result.stderr or not 0 < len(result.stdout) <= _MAX_WIRE:
            return None
        receipt = json.loads(
            result.stdout, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
    except (OSError, ValueError, RecursionError, subprocess.TimeoutExpired):
        return None
    fields = {"version", "assigned", "starts", "seal_after_last", "budget_exhausted"}
    if incremental:
        fields.add("refresh_slots")
    if (
        type(receipt) is not dict
        or receipt.keys() != fields
        or type(receipt["version"]) is not int
        or receipt["version"] != (3 if incremental else 2)
        or type(receipt["assigned"]) is not int
        or type(receipt["starts"]) is not list
        or len(receipt["starts"]) > max_active
        or any(type(cut) is not int for cut in receipt["starts"])
        or type(receipt["seal_after_last"]) is not bool
        or type(receipt["budget_exhausted"]) is not bool
    ):
        return None
    refresh_slots = None
    if incremental:
        slots = receipt["refresh_slots"]
        if (
            type(slots) is not list
            or len(slots) > active
            or any(type(slot) is not int or not 0 <= slot < active for slot in slots)
            or any(a >= b for a, b in zip(slots, slots[1:], strict=False))
        ):
            return None
        # Check exact coverage against the locked owner snapshot. Neither a
        # missing dirty revision nor a surplus clean revision may be applied.
        append = receipt["assigned"] > 0 and (
            not receipt["starts"] or receipt["starts"][0] != 0
        )
        expected = tuple(
            slot for slot, row in enumerate(refresh_rows)
            if not row["content_hash"] or (append and row["state"] == "open")
        )
        refresh_slots = tuple(slots)
        if refresh_slots != expected:
            return None
    plan = MembershipPlan(
        receipt["assigned"],
        tuple(receipt["starts"]),
        receipt["budget_exhausted"],
        receipt["seal_after_last"],
        write_chunk,
        refresh_slots,
    )
    return (
        plan if _matches_words(plan, words, target_words, active, max_active, open_words) else None
    )
