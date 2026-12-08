"""Pinned scalar bridge to the Rust-owned ordinary sync cycle."""

import ctypes
from enum import IntEnum

from .rust_sync_inventory_inprocess import _call_slot


class CycleAction(IntEnum):
    START = 0
    PREPARE_BUILD = 1
    RECONCILE_ENQUEUE = 2
    DRAIN_INITIAL = 3
    MERGE_QUOTA = 4
    MERGE_CAPACITY = 5
    DRAIN_AFTER_MERGE = 6
    BUILD_ENQUEUE = 7
    DRAIN_FINAL = 8
    FINISH = 9
    REPORT_QUOTA_FINISH = 10
    PREPARE_REPORT = 11


class CycleOutcome(IntEnum):
    OK = 0
    COMPLETE = 1
    MERGE = 2
    STOPPED = 3


class NativeCycleError(RuntimeError):
    """An admitted native cycle cannot proceed; do not start a second cycle."""


_TERMINAL = frozenset({CycleAction.FINISH, CycleAction.REPORT_QUOTA_FINISH})


# Check only the forward topology, not policy: Rust selects which permitted
# action occurs for each set of facts. This also bounds a malformed receipt.
_NEXT = {
    CycleAction.START: (CycleAction.PREPARE_BUILD, CycleAction.PREPARE_REPORT),
    CycleAction.PREPARE_BUILD: (CycleAction.RECONCILE_ENQUEUE,),
    CycleAction.PREPARE_REPORT: (CycleAction.RECONCILE_ENQUEUE,),
    CycleAction.RECONCILE_ENQUEUE: (CycleAction.DRAIN_INITIAL,),
    CycleAction.DRAIN_INITIAL: (
        CycleAction.MERGE_QUOTA,
        CycleAction.MERGE_CAPACITY,
        CycleAction.FINISH,
    ),
    CycleAction.MERGE_QUOTA: (CycleAction.DRAIN_AFTER_MERGE,),
    CycleAction.MERGE_CAPACITY: (CycleAction.DRAIN_AFTER_MERGE,),
    CycleAction.DRAIN_AFTER_MERGE: (CycleAction.BUILD_ENQUEUE, CycleAction.FINISH),
    CycleAction.BUILD_ENQUEUE: (CycleAction.DRAIN_FINAL,),
    CycleAction.DRAIN_FINAL: (CycleAction.FINISH, CycleAction.REPORT_QUOTA_FINISH),
}


class _NativeCycle:
    def __init__(self, step):
        self._step = step
        self._last = CycleAction.START
        self._closed = False

    def step(
        self,
        last: CycleAction,
        outcome: CycleOutcome = CycleOutcome.OK,
        flags: int = 0,
    ) -> CycleAction:
        if self._closed:
            raise NativeCycleError("Native sync cycle is closed")
        # Disarm the session before validation and the foreign call. Neither a
        # caller error nor a rejected or malformed receipt can be retried.
        self._closed = True
        if (
            last is not self._last
            or type(outcome) is not CycleOutcome
            or type(flags) is not int
            or not 0 <= flags <= 7
        ):
            raise NativeCycleError("Invalid native sync cycle input")
        try:
            raw = self._step(int(last), int(outcome), flags)
            if type(raw) is not int:
                raise ValueError
            action = CycleAction(raw)
            if action not in _NEXT[last]:
                raise ValueError
        except (ctypes.ArgumentError, OSError, TypeError, ValueError) as exc:
            raise NativeCycleError("Invalid native sync cycle response") from exc
        self._last = action
        self._closed = action in _TERMINAL
        return action


def open_native_cycle() -> _NativeCycle | None:
    """Admit only a packaged v1 capability, before any cycle effects."""
    # Slot 3 is the CDLL obtained from the inventory loader's pinned inode.
    library = _call_slot(3)
    if library is None:
        return None
    try:
        # A fresh ctypes wrapper keeps this signature local to the session.
        step = library["memory_inventory_sync_cycle_v1"]
    except AttributeError:
        return None
    step.argtypes = (ctypes.c_uint64,) * 3
    step.restype = ctypes.c_uint64
    return _NativeCycle(step)
