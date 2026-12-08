"""Pinned scalar bridge for Rust sync registration readiness."""

import ctypes
from dataclasses import dataclass
from enum import IntEnum

from .rust_sync_inventory_inprocess import _call_slot


class ReadyObserved(IntEnum):
    UNOBSERVED = 0
    MISSING = 1
    NOT_READY = 2
    READY = 3


class ReadyAction(IntEnum):
    NO_REGISTRATION = 0
    OBSERVE_RECORDED_READY = 1
    WAIT_READY = 2
    LINK_READY = 3
    REMOTE_MISSING = 4


@dataclass(frozen=True)
class ReadyPlan:
    action: ReadyAction
    checkpoint: bool


class NativeReadinessError(RuntimeError):
    """An admitted readiness planner failed; never replay via compatibility."""


_OBSERVED_ACTIONS = {
    ReadyObserved.UNOBSERVED: ReadyAction.OBSERVE_RECORDED_READY,
    ReadyObserved.MISSING: ReadyAction.REMOTE_MISSING,
    ReadyObserved.NOT_READY: ReadyAction.WAIT_READY,
    ReadyObserved.READY: ReadyAction.LINK_READY,
}
_CHECKPOINT = 0x100


class _NativeReadiness:
    def __init__(self, plan):
        self._plan = plan
        self._closed = False

    def plan(
        self,
        *,
        confirmed: bool,
        recorded_ready: bool,
        finalize_uncertain: bool,
        observed: ReadyObserved = ReadyObserved.UNOBSERVED,
    ) -> ReadyPlan:
        if self._closed:
            raise NativeReadinessError("Native sync readiness planner is closed")
        self._closed = True
        if (
            any(type(flag) is not bool for flag in (confirmed, recorded_ready, finalize_uncertain))
            or type(observed) is not ReadyObserved
            or (observed is not ReadyObserved.UNOBSERVED and not (confirmed and recorded_ready))
        ):
            raise NativeReadinessError("Invalid native sync readiness input")
        flags = int(confirmed) | (int(recorded_ready) << 1) | (int(finalize_uncertain) << 2)
        # Reject forged receipts rather than trusting an unexpected link or checkpoint.
        if not confirmed:
            allowed = ReadyAction.NO_REGISTRATION
        elif not recorded_ready:
            allowed = ReadyAction.WAIT_READY
        else:
            allowed = _OBSERVED_ACTIONS[observed]
        allowed_checkpoint = allowed is ReadyAction.WAIT_READY and not finalize_uncertain
        try:
            raw = self._plan(flags, int(observed))
            if type(raw) is not int or not 0 <= raw <= (_CHECKPOINT | 4):
                raise ValueError("Invalid readiness receipt")
            action = ReadyAction(raw & 0xFF)
            checkpoint = bool(raw & _CHECKPOINT)
            if action is not allowed or checkpoint != allowed_checkpoint:
                raise ValueError("Readiness receipt conflicts with its evidence")
        except (ctypes.ArgumentError, OSError, TypeError, ValueError) as exc:
            raise NativeReadinessError("Invalid native sync readiness response") from exc
        self._closed = False
        return ReadyPlan(action, checkpoint)


def open_native_readiness() -> _NativeReadiness | None:
    """Admit the pinned capability before participating in readiness routing."""
    library = _call_slot(3)
    if library is None:
        return None
    try:
        plan = library["memory_inventory_sync_readiness_v1"]
    except AttributeError:
        return None
    plan.argtypes = (ctypes.c_uint64,) * 2
    plan.restype = ctypes.c_uint64
    return _NativeReadiness(plan)
