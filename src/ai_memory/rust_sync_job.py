"""Pinned scalar bridge for the ordinary Rust sync-job router."""

import ctypes
from dataclasses import dataclass
from enum import IntEnum

from .rust_sync_inventory_inprocess import _call_slot


class JobAction(IntEnum):
    CLEANUP_ONLY = 0
    VALIDATE_THEN_FRESH = 1
    VALIDATE_THEN_OBSERVE = 2
    VALIDATE_EXISTING = 3
    CHECK_REGISTRATION = 4


@dataclass(frozen=True)
class JobPlan:
    action: JobAction
    finalize_uncertain: bool


class NativeJobRouteError(RuntimeError):
    """An admitted job router failed; do not replay using compatibility code."""


_STAGES = {
    "pending": 0,
    "blocked": 1,
    "uploading": 2,
    "uncertain": 3,
    "registered": 4,
    "processing": 5,
    "ready": 6,
    "cleanup": 7,
}
_UNCERTAIN = frozenset({"uploading", "uncertain"})
_REGISTERED = frozenset({"registered", "processing", "ready"})


def _allowed_action(stage: str, has_source: bool) -> JobAction:
    if stage == "cleanup":
        return JobAction.CLEANUP_ONLY
    if stage in _REGISTERED:
        return JobAction.CHECK_REGISTRATION
    if has_source:
        return JobAction.VALIDATE_EXISTING
    if stage in _UNCERTAIN:
        return JobAction.VALIDATE_THEN_OBSERVE
    return JobAction.VALIDATE_THEN_FRESH


class _NativeJobRouter:
    def __init__(self, plan):
        self._plan = plan
        self._closed = False

    def plan(
        self, stage: str, *, has_source: bool, finalize_uncertain: bool, adopted: bool
    ) -> JobPlan:
        if self._closed:
            raise NativeJobRouteError("Native sync job router is closed")
        # Do not let any invalid call or receipt be retried through this session.
        self._closed = True
        if (
            type(stage) is not str
            or stage not in _STAGES
            or any(type(flag) is not bool for flag in (has_source, finalize_uncertain, adopted))
            or (adopted and not has_source)
            # A retained finalize marker must never grant a fresh attempt.
            or (stage in {"pending", "blocked"} and not has_source and finalize_uncertain)
        ):
            raise NativeJobRouteError("Invalid native sync job input")
        flags = int(has_source) | (int(finalize_uncertain) << 1) | (int(adopted) << 2)
        expected_uncertain = (
            stage != "cleanup"
            and has_source
            and (stage in _UNCERTAIN or stage == "ready" or finalize_uncertain or adopted)
        )
        try:
            raw = self._plan(_STAGES[stage], flags)
            if type(raw) is not int or not 0 <= raw <= 0x104:
                raise ValueError
            action = JobAction(raw & 0xFF)
            uncertain = bool(raw & 0x100)
            if action != _allowed_action(stage, has_source) or uncertain != expected_uncertain:
                raise ValueError
        except (ctypes.ArgumentError, OSError, TypeError, ValueError) as exc:
            raise NativeJobRouteError("Invalid native sync job response") from exc
        self._closed = False
        return JobPlan(action, uncertain)


def open_native_job_router() -> _NativeJobRouter | None:
    """Admit the packaged v1 capability before any job routing or effects."""
    library = _call_slot(3)
    if library is None:
        return None
    try:
        plan = library["memory_inventory_sync_job_v1"]
    except AttributeError:
        return None
    plan.argtypes = (ctypes.c_uint64,) * 2
    plan.restype = ctypes.c_uint64
    return _NativeJobRouter(plan)
