import ctypes

import pytest

from ai_memory import rust_sync_cycle as bridge


class _Library:
    def __init__(self, step):
        self.step = step

    def __getitem__(self, name):
        assert name == "memory_inventory_sync_cycle_v1"
        return self.step


def test_cycle_bridge_capability_and_terminal(monkeypatch):
    calls = []
    sequence = iter([11, 2, 3, 9])

    def step(*args):
        calls.append(args)
        return next(sequence)

    monkeypatch.setattr(bridge, "_call_slot", lambda index: _Library(step) if index == 3 else None)
    native = bridge.open_native_cycle()
    a = bridge.CycleAction
    o = bridge.CycleOutcome
    assert step.argtypes == (ctypes.c_uint64,) * 3
    assert step.restype is ctypes.c_uint64
    assert native.step(a.START) is a.PREPARE_REPORT
    assert native.step(a.PREPARE_REPORT) is a.RECONCILE_ENQUEUE
    assert native.step(a.RECONCILE_ENQUEUE) is a.DRAIN_INITIAL
    assert native.step(a.DRAIN_INITIAL, o.COMPLETE) is a.FINISH
    with pytest.raises(bridge.NativeCycleError):
        native.step(a.FINISH)
    assert calls == [(0, 0, 0), (11, 0, 0), (2, 0, 0), (3, 1, 0)]


def test_cycle_bridge_absent_capability_declines_before_effects(monkeypatch):
    monkeypatch.setattr(bridge, "_call_slot", lambda _: None)
    assert bridge.open_native_cycle() is None

    class OldLibrary:
        def __getitem__(self, _):
            raise AttributeError("symbol absent")

    monkeypatch.setattr(bridge, "_call_slot", lambda _: OldLibrary())
    assert bridge.open_native_cycle() is None


@pytest.mark.parametrize("bad_result", [(1 << 64) - 1, True, 0, 3])
def test_cycle_bridge_bad_receipt_stops_without_retry(monkeypatch, bad_result):
    calls = []

    def step(*args):
        calls.append(args)
        return bad_result

    monkeypatch.setattr(bridge, "_call_slot", lambda _: _Library(step))
    native = bridge.open_native_cycle()
    with pytest.raises(bridge.NativeCycleError):
        native.step(bridge.CycleAction.START)
    with pytest.raises(bridge.NativeCycleError):
        native.step(bridge.CycleAction.START)
    assert calls == [(0, 0, 0)]
