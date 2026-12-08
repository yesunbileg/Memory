"""Default installed sync dispatch and failure journal policy."""

import json
import math
import stat
import struct
from enum import StrEnum

from . import rust_live_sync_clock
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_inventory_inprocess import dispatch_entry, journal_entry
from .rust_sync_queue_order import _STAGE_CODE

# Classification facts only. The helper has no provider access or authority.
MANUAL_REVIEW = 0
RETRYABLE = 1
BATCH_BLOCKING = 2


def _bits(number):
    return struct.unpack(">Q", struct.pack(">d", number))[0]


def _receipt(phase, **fields):
    binary = rust_live_sync_clock._binary()
    try:
        if not stat.S_ISREG(binary.lstat().st_mode):
            return None
        packet = json.dumps({"version": 1, "phase": phase, **fields}, separators=(",", ":"))
        raw = _run_local_rust(
            [str(binary), "--dispatch-journal"],
            child_errors=set(),
            request=packet.encode("ascii"),
            request_limit=512,
            response_limit=160,
            timeout=0.25,
        )
        result = json.loads(
            raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if type(result) is dict and type(result.get("version")) is int and result["version"] == 1:
            return result
    except (OSError, ValueError, RecursionError, _BridgeError):
        pass
    return None


def native_dispatch(job, now, *, changed, review, hold, use_inprocess=False):
    """Return a deadline gate, or None for the exact portable decision."""
    try:
        stage = _STAGE_CODE[job["stage"]]
        deadline_bits = _bits(job["next_attempt"])
        now_bits = _bits(now)
    except (KeyError, OverflowError, TypeError, ValueError):
        return None
    if use_inprocess and (entry := dispatch_entry()) is not None:
        registered = job["new_source_id"] is not None
        flags = int(registered) | (int(changed) << 1) | (int(review) << 2) | (int(hold) << 3)
        action = entry(stage, now_bits, deadline_bits, flags)
        if action == 0:
            return False
        if (
            action == 1
            and not hold
            and (review or job["next_attempt"] <= now or (changed and stage < 2 and not registered))
        ):
            return True
    result = _receipt(
        "dispatch",
        stage=stage,
        now_bits=now_bits,
        deadline_bits=deadline_bits,
        registered=job["new_source_id"] is not None,
        changed=changed,
        review=review,
        hold=hold,
    )
    if result is not None and result.keys() == {"version", "action"}:
        if result["action"] == "defer":
            return False
        # The child has the same positive-receipt fence as the scalar path.
        # A changed snapshot cannot accelerate a registered/uncertain job.
        if (
            result["action"] == "run"
            and not hold
            and stage < _STAGE_CODE["missing"]
            and (
                review
                or job["next_attempt"] <= now
                or (changed and stage < 2 and job["new_source_id"] is None)
            )
        ):
            return True
    return None


def portable_processing_failure(*, has_source, owned, mapped, processing, finalize_uncertain):
    """Exact portable decision for the ordinary terminal processing failure."""
    if not (has_source and owned and not mapped and processing):
        return "preserve"
    return "hold_uncertain" if finalize_uncertain else "cleanup"


def native_processing_failure(**facts):
    """Ask Rust for a processing failure decision using only boolean facts.

    The receipt is advisory. Recheck the safety fence at the Python provider
    boundary; the helper must never grant a destructive action on its own.
    """
    if facts.keys() != {"has_source", "owned", "mapped", "processing", "finalize_uncertain"}:
        return None
    if any(type(value) is not bool for value in facts.values()):
        return None
    result = _receipt("processing_failure", **facts)
    if (
        result is not None
        and result.keys() == {"version", "action"}
        and result["action"] == portable_processing_failure(**facts)
    ):
        return result["action"]
    return None


class DrainNext(StrEnum):
    FINISH = "finish"
    DEFER_CHANGED = "defer_changed"
    REBUILD_CHANGED = "rebuild_changed"


_DRAIN_OUTCOMES = {"complete": 0, "blocked": 1, "merge": 2, "hold": 3, "retry_stop": 4}


def portable_drain_continuation(outcome, *, changed, outbound_conflict):
    if not changed or outbound_conflict or outcome == "hold":
        return DrainNext.FINISH
    if outcome in ("merge", "retry_stop"):
        return DrainNext.DEFER_CHANGED
    return DrainNext.REBUILD_CHANGED


def native_drain_continuation(outcome, *, changed, outbound_conflict):
    """Return a typed next action; malformed receipts cannot authorize a revisit."""
    if (
        type(outcome) is not str
        or outcome not in _DRAIN_OUTCOMES
        or type(changed) is not bool
        or type(outbound_conflict) is not bool
    ):
        return None
    result = _receipt(
        "drain_continuation",
        outcome=_DRAIN_OUTCOMES[outcome],
        changed=changed,
        outbound_conflict=outbound_conflict,
    )
    expected = portable_drain_continuation(
        outcome, changed=changed, outbound_conflict=outbound_conflict
    )
    if (
        type(result) is dict
        and result.keys() == {"version", "action"}
        and type(result["version"]) is int
        and result["version"] == 1
        and result["action"] == expected.value
    ):
        return expected
    return None


def native_failure(disposition, now, attempts, *, use_inprocess=False):
    """Return (action, attempts, retry deadline), without mutating the journal."""
    if type(attempts) is not int or not 0 <= attempts < 2**63 - 1:
        return None
    try:
        now_bits = _bits(now)
    except (TypeError, ValueError, OverflowError):
        return None
    if use_inprocess and (entry := journal_entry()) is not None:
        action_scalar = entry(0, disposition, now_bits, attempts)
        if disposition == action_scalar == MANUAL_REVIEW:
            return "review", None, None
        if action_scalar == disposition and disposition in (RETRYABLE, BATCH_BLOCKING):
            deadline_bits = entry(1, disposition, now_bits, attempts)
            deadline = struct.unpack(">d", struct.pack(">Q", deadline_bits))[0]
            if math.isfinite(deadline) and now < deadline == now + min(
                3600, 30 << min(attempts, 7)
            ):
                action = "retry_stop" if disposition == BATCH_BLOCKING else "retry_continue"
                return action, attempts + 1, deadline
    result = _receipt("failure", disposition=disposition, now_bits=now_bits, attempts=attempts)
    if result is None:
        return None
    action = result.get("action")
    if disposition == MANUAL_REVIEW:
        if action == "review" and result.keys() == {"version", "action"}:
            return action, None, None
        return None
    if (
        action not in ("retry_continue", "retry_stop")
        or (action == "retry_stop") != (disposition == BATCH_BLOCKING)
        or result.keys() != {"version", "action", "attempts", "next_bits"}
        or type(result["attempts"]) is not int
        or result["attempts"] != attempts + 1
        or type(result["next_bits"]) is not int
        or not 0 <= result["next_bits"] < 2**64
    ):
        return None
    deadline = struct.unpack(">d", struct.pack(">Q", result["next_bits"]))[0]
    # Numeric output is checked at the provider safety boundary: accepting
    # an in-range but too-early receipt would let a regression shorten backoff.
    if math.isfinite(deadline) and now < deadline == now + min(3600, 30 << min(attempts, 7)):
        return action, result["attempts"], deadline
    return None


class Predispatch(StrEnum):
    RUN = "run"
    DEFER = "defer"
    REPORT_LOCAL_ONLY = "report_local_only"
    REPORT_CUTOVER = "report_cutover"


_PREDISPATCH_FLAGS = (
    "local_only",
    "lineage_held",
    "report_cutover",
    "automatic",
    "automatic_review",
    "review_required",
    "uncertain_doc",
    "recoverable_doc",
    "registered",
    "snapshot_changed",
)


def _predispatch_fence(stage, facts):
    """Independent hard holds, not permission to send or resolve an attempt."""
    if stage >= _STAGE_CODE["missing"]:
        return Predispatch.DEFER
    if facts["local_only"]:
        return Predispatch.REPORT_LOCAL_ONLY
    if stage < 2 and facts["lineage_held"]:
        return Predispatch.REPORT_CUTOVER if facts["report_cutover"] else Predispatch.DEFER
    if facts["automatic"] and facts["automatic_review"]:
        return Predispatch.DEFER
    return None


def _predispatch_deadline(stage, now, deadline, facts):
    return (
        facts["review_required"]
        or (not facts["automatic"] and facts["uncertain_doc"] and facts["recoverable_doc"])
        or not deadline > now
        or (stage < 2 and not facts["registered"] and facts["snapshot_changed"])
    )


def portable_predispatch(job, now, **facts):
    stage = _STAGE_CODE.get(job["stage"], _STAGE_CODE["missing"])
    return _predispatch_fence(stage, facts) or (
        Predispatch.RUN
        if _predispatch_deadline(stage, now, job["next_attempt"], facts)
        else Predispatch.DEFER
    )


def _native_predispatch_scalar(stage, now_bits, deadline_bits, flags):
    # Resolve the optional extension only through the existing pinned library.
    from .rust_sync_inventory_inprocess import _call_slot

    library = _call_slot(3)
    if library is None:
        return None
    import ctypes

    entry = getattr(library, "memory_inventory_predispatch_v1", None)
    if entry is None:
        return None
    entry.argtypes = (ctypes.c_uint64,) * 4
    entry.restype = ctypes.c_uint64
    action = entry(stage, now_bits, deadline_bits, flags)
    actions = tuple(Predispatch)
    return actions[action] if action < len(actions) else None


def native_predispatch(job, now, *, use_inprocess=False, **facts):
    """Read-only Rust admission receipt bound to this still-selected job's facts."""
    if facts.keys() != set(_PREDISPATCH_FLAGS) or any(
        type(value) is not bool for value in facts.values()
    ):
        return None
    try:
        stage = _STAGE_CODE[job["stage"]]
        now_bits = _bits(now)
        deadline_bits = _bits(job["next_attempt"])
    except (KeyError, OverflowError, TypeError, ValueError):
        return None
    action = None
    if use_inprocess:
        flags = sum(int(facts[name]) << bit for bit, name in enumerate(_PREDISPATCH_FLAGS))
        action = _native_predispatch_scalar(stage, now_bits, deadline_bits, flags)
    if action is None:
        result = _receipt(
            "predispatch", stage=stage, now_bits=now_bits, deadline_bits=deadline_bits, **facts
        )
        if result is None or result.keys() != {"version", "action"}:
            return None
        try:
            action = Predispatch(result["action"])
        except (TypeError, ValueError):
            return None
    # The live Python owner retains only hard fences and a positive receipt
    # check. The helper cannot bypass a held lineage or widen retry eligibility.
    fence = _predispatch_fence(stage, facts)
    if fence is not None:
        return action if action == fence else None
    if action == Predispatch.DEFER:
        return action
    if action == Predispatch.RUN and _predispatch_deadline(stage, now, job["next_attempt"], facts):
        return action
    return None
