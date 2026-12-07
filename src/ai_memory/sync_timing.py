"""Optional, content-free timing of manual sync reconciliation and dispatch."""

import json
import os
import sys
from contextlib import contextmanager, suppress
from contextvars import ContextVar
from time import monotonic_ns

_timings = ContextVar("memory_sync_reconcile_timings", default=None)


def reconcile_timing(*, automatic):
    return _trace(
        automatic, "memory_sync_reconcile", "local_and_enqueue_ms", "provider"
    )


def dispatch_timing(*, automatic):
    return _trace(
        automatic, "memory_sync_dispatch", "uninstrumented_ms", "spans", omit_empty=True
    )


@contextmanager
def _trace(automatic, name, residual, breakdown, *, omit_empty=False):
    if automatic or os.environ.get("AI_MEMORY_SYNC_TRACE") != "1":
        yield
        return
    providers = {}
    token = _timings.set(providers)
    started = monotonic_ns()
    try:
        yield
    finally:
        elapsed = monotonic_ns() - started
        _timings.reset(token)
        if providers or not omit_empty:
            measured = sum(duration for _, duration in providers.values())
            event = {
                "event": name,
                "total_ms": elapsed / 1e6,
                residual: max(0, elapsed - measured) / 1e6,
                breakdown: {
                    stage: {"calls": calls, "ms": duration / 1e6}
                    for stage, (calls, duration) in providers.items()
                },
            }
            with suppress(OSError, ValueError):
                print(json.dumps(event), file=sys.stderr, flush=True)


@contextmanager
def provider_timing(stage):
    providers = _timings.get()
    if providers is None:
        yield
        return
    started = monotonic_ns()
    try:
        yield
    finally:
        calls, duration = providers.get(stage, (0, 0))
        providers[stage] = (calls + 1, duration + monotonic_ns() - started)
