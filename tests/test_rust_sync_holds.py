"""The existing worker's local policy cannot authorize a provider operation."""

import json

import pytest

from ai_memory import rust_sync_holds


@pytest.mark.parametrize(
    "receipt",
    [
        {"version": 1, "held": []},
        {"version": 1, "held": ["SEG-001", "SEG-003"]},
        {"version": 1, "held": ["SEG-001", "SEG-002", "SEG-003", "SEG-999"]},
        {"version": True, "held": ["SEG-001", "SEG-002", "SEG-003"]},
    ],
)
def test_unclosed_native_result_falls_back_to_same_safe_local_fence(monkeypatch, receipt):
    monkeypatch.setenv("AI_MEMORY_RUST_SYNC_RETRY_BIN", "/bin/true")
    monkeypatch.setattr(
        rust_sync_holds,
        "_run_local_rust",
        lambda *_args, **_kwargs: json.dumps(receipt).encode(),
    )
    assert rust_sync_holds.upload_holds(
        {"SEG-001"},
        {("SEG-001", "SEG-002"), ("SEG-002", "SEG-003"), ("SEG-003", "SEG-001")},
    ) == {"SEG-001", "SEG-002", "SEG-003"}


def test_real_worker_hold_is_used_without_recomputing(monkeypatch):
    import os

    binary = os.environ.get("AI_MEMORY_RUST_SYNC_TEST_BIN")
    if not binary:
        pytest.skip("Set AI_MEMORY_RUST_SYNC_TEST_BIN to use the real worker")
    monkeypatch.setenv("AI_MEMORY_RUST_SYNC_RETRY_BIN", binary)

    def unexpected_fallback(*_args):
        pytest.fail("A valid native receipt was not used")

    monkeypatch.setattr(rust_sync_holds, "_python_holds", unexpected_fallback)
    assert rust_sync_holds.upload_holds(
        {"SEG-001"}, {("SEG-001", "SEG-002"), ("SEG-002", "SEG-003")}
    ) == {"SEG-001", "SEG-002", "SEG-003"}
