"""Optional, content-free timing of manual sync reconciliation."""

import json
import os
import sys
from contextlib import contextmanager, suppress
from contextvars import ContextVar
from time import monotonic_ns

_timings = ContextVar("memory_sync_reconcile_timings", default=None)


@contextmanager
def reconcile_timing(*, automatic):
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
        measured = sum(duration for _, duration in providers.values())
        event = {
            "event": "memory_sync_reconcile",
            "total_ms": elapsed / 1e6,
            "local_and_enqueue_ms": max(0, elapsed - measured) / 1e6,
            "provider": {
                name: {"calls": calls, "ms": duration / 1e6}
                for name, (calls, duration) in providers.items()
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
