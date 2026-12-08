"""Plan a live sync batch with the installed Rust queue policy."""

import json
import stat
from itertools import pairwise

from . import rust_live_sync_clock
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_inventory_inprocess import queue_rank_entry

_MAX_ROWS = 4096
_MAX_WIRE = 128 * 1024
_STAGES = (
    "pending",
    "blocked",
    "uploading",
    "uncertain",
    "registered",
    "processing",
    "ready",
    "cleanup",
    "missing",
)
_STAGE_CODE = dict(zip(_STAGES, range(len(_STAGES)), strict=True))
_MISSING = _STAGE_CODE["missing"]


def _rank_small(facts, rank):
    held = {segment for segment, stage, _, _ in facts if stage == _MISSING}
    eligible = recovery = parents = 0
    for index, (segment, stage, parent, scoped) in enumerate(facts):
        bit = 1 << index
        if scoped and segment not in held:
            eligible |= bit
        if 2 <= stage <= 7:
            recovery |= bit
        if parent:
            parents |= bit
    high, middle, low = groups = tuple(
        rank(group, len(facts), eligible, recovery, parents) for group in range(3)
    )
    if (
        (high | middle | low) != eligible
        or (high & middle) | (middle & low) | (high & low)
        or high & ~recovery
        or middle & (recovery | ~parents)
        or low & (recovery | parents)
    ):
        return None
    order = []
    for mask in groups:
        while mask:
            bit = mask & -mask
            order.append(bit.bit_length() - 1)
            mask ^= bit
    return order


def plan_queue(db, segment_ids, *, use_inprocess=False):
    """Return the selected SQLite IDs or None for the exact portable query.

    Only ordinal facts enter the child. No source IDs, filesystem paths, or
    archive bytes cross the bridge. Execution rechecks the selected jobs.
    """
    binary = rust_live_sync_clock._binary()
    try:
        rank = queue_rank_entry() if use_inprocess else None
        # Older wheels keep the same subprocess/checkpoint path.
        if rank is None and not stat.S_ISREG(binary.lstat().st_mode):
            return None
        rows = db.execute(
            """SELECT j.id,j.segment_id,j.stage,
               EXISTS(SELECT 1 FROM segment_parents p WHERE p.segment_id=j.segment_id)
               FROM sync_jobs j WHERE stage NOT IN ('done','superseded')
               ORDER BY j.id LIMIT ?""",
            (_MAX_ROWS + 1,),
        ).fetchall()
        if len(rows) > _MAX_ROWS:
            return None
        if not rows:
            return []
        segments = {}
        facts = [
            (
                segments.setdefault(segment, len(segments)),
                _STAGE_CODE[stage],
                bool(parent),
                segment_ids is None or segment in segment_ids,
            )
            for _, segment, stage, parent in rows
        ]
        if rank is not None and len(facts) <= 50:
            ranked = _rank_small(facts, rank)
            if ranked is not None:
                return [rows[index][0] for index in ranked]
        if rank is not None and not stat.S_ISREG(binary.lstat().st_mode):
            return None
        raw = _run_local_rust(
            [str(binary), "--queue-order"],
            child_errors=set(),
            request=json.dumps({"version": 1, "jobs": facts}, separators=(",", ":")).encode(
                "ascii"
            ),
            request_limit=_MAX_WIRE,
            response_limit=_MAX_WIRE,
            timeout=0.25,
        )
        receipt = json.loads(
            raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            type(receipt) is not dict
            or receipt.keys() != {"version", "order"}
            or type(receipt["version"]) is not int
            or receipt["version"] != 1
            or type(receipt["order"]) is not list
            or len(receipt["order"]) > len(facts)
        ):
            return None
        # Check completeness and safety independently; Rust owns sorting.
        held = {segment for segment, stage, _, _ in facts if stage == _MISSING}
        eligible = {
            i for i, (segment, _, _, scoped) in enumerate(facts) if scoped and segment not in held
        }
        order = receipt["order"]
        if (
            any(type(i) is not int or i not in eligible for i in order)
            or len(order) != len(eligible)
            or len(set(order)) != len(order)
        ):
            return None
        # Completeness alone does not prove recovery-before-children-before-
        # ordinary work. Verify the returned order in linear time, without
        # sorting again or accepting a later job ahead of its priority class.
        keys = [
            (0 if 2 <= facts[i][1] <= 7 else 1 if facts[i][2] else 2, i)
            for i in order
        ]
        if any(left >= right for left, right in pairwise(keys)):
            return None
        return [rows[i][0] for i in order]
    except (OSError, ValueError, KeyError, RecursionError, _BridgeError):
        return None
