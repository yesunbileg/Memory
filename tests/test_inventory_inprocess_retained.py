"""Packaged scalar recovery on the ordinary retained Markdown /sync path."""

import asyncio
import os
import time
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_inventory_inprocess import ffi  # noqa: F401 - reuse the real built library fixture
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import rust_sync_inventory_inprocess as planner
from ai_memory import rust_sync_reconcile as reconcile
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.usefixtures("ffi")
@pytest.mark.parametrize("shape", ["empty", "exact", "duplicate", "unreadable", "claimed", "mismatch"])
async def test_retained_recovery_scalar_has_same_entire_journal_and_uncached_provider_effects(
    tmp_path, monkeypatch, shape
):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires the actual existing reconciliation clock")
    binary = Path(configured)
    monkeypatch.setattr(reconcile, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    monkeypatch.setattr(time, "time", lambda: 1_800_000_000.0)

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(1_800_000_000.0, tz=tz)

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)
    actual_clock = reconcile._run_local_rust
    actual_symbol = planner._call_slot

    async def run_case(native):
        directory = tmp_path / ("native" if native else "clock")
        directory.mkdir(mode=0o700)
        archive = directory / "archive.sqlite"
        calls = []
        receipts = []
        trace = []

        class WitnessProvider(Remote):
            async def list_sources(self):
                trace.append(("inventory", tuple(self.sources)))
                # Exactly the same independent HTTP-list wait in both arms.
                await asyncio.sleep(0.012)
                return await super().list_sources()

            async def get_source_text(self, ident):
                trace.append(("content", ident))
                return await super().get_source_text(ident)

        def clock(argv, **kwargs):
            assert not native, "qualified installed scalar road should never spawn a receipt helper"
            assert argv[:2] == [str(binary), "--reconcile-receipt"]
            assert b"private-witness" not in kwargs["request"]
            calls.append(kwargs["request"])
            return actual_clock(argv, **kwargs)

        wrappers = {}

        def slot(index):
            loaded = actual_symbol(index)
            if index != 13 or loaded is None:
                return loaded
            if id(loaded) not in wrappers:
                def capture(*args):
                    result = loaded(*args)
                    receipts.append((args, result))
                    return result

                # The real ctypes symbol is stable for the pinned package.
                wrappers[id(loaded)] = capture
            return wrappers[id(loaded)]

        with monkeypatch.context() as lane:
            lane.setattr(planner, "_PACKAGE", None)
            lane.setattr(planner, "_REJECTED", False)
            if not native:
                lane.setattr("ai_memory.sync.inventory_planner_available", lambda: False)
            lane.setattr(reconcile, "_run_local_rust", clock)
            lane.setattr(planner, "_call_slot", slot)
            remote = WitnessProvider()
            remote.lose_response = True
            with Store(archive) as store:
                store.set_setting("receipt_key", "67" * 32)
                store.ingest(conversation(title="private-witness"))
                engine = SyncEngine(store, SegmentBuilder(store), remote, directory / "md")
                first = await engine.run_once()
                assert first["completed"] == 0
                assert (
                    store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0]
                    == "uncertain"
                )
            (source,) = remote.sources
            if shape == "empty":
                remote.sources.clear()
            elif shape in {"duplicate", "unreadable"}:
                remote.sources["second"] = dict(remote.sources[source])
                if shape == "unreadable":
                    remote.sources["second"]["text"] = None
            elif shape == "mismatch":
                remote.sources[source]["text"] = "different synthetic body"
            with Store(archive, existing=True) as store:
                if shape == "claimed":
                    with store.connection:
                        store.connection.execute(
                            "INSERT INTO registered_sources VALUES(?)", (source,)
                        )
                for _ in range(1 if shape == "exact" else 2):
                    make_retries_due(store)
                    engine = SyncEngine(store, SegmentBuilder(store), remote, directory / "md")
                    result = await engine.run_once()
                    assert result["completed"] == int(shape == "exact")
                sql = tuple(store.connection.iterdump())
                snapshot = (trace, remote.operations, sql, result)
            if native:
                expected_mask = {
                    "empty": (0, 0, 0, 0),
                    "exact": (1, 1, 0, 0),
                    "duplicate": (2, 3, 0, 0),
                    "unreadable": (2, 1, 0, 2),
                    "claimed": (1, 0, 1, 0),
                    "mismatch": (1, 0, 0, 0),
                }[shape]
                count, exact, claimed, unreadable = expected_mask
                mask = (1 << count) - 1
                expected_phases = [
                    (0, count, 0, 0, mask, 0, 0, 0, 0),
                    (1, count, 0, 0, mask, mask, exact, claimed, unreadable),
                ]
                assert [args for args, _ in receipts] == expected_phases * (
                    1 if shape == "exact" else 2
                )
                assert not calls
            else:
                assert len(calls) == (1 if shape == "exact" else 2)
                assert not receipts
            assert [op for op, _ in remote.operations] == (
                ["upload", "ready"] if shape == "exact" else ["upload"]
            )
        return snapshot

    assert await run_case(False) == await run_case(True)


def test_retained_scalar_result_cannot_adopt_one_of_multiple_exact_ids(monkeypatch):
    monkeypatch.setattr(planner, "_call_slot", lambda _: lambda *args: 0)
    from ai_memory.rust_sync_reconcile import Evidence

    assert (
        planner.select_retained_inventory([Evidence.EXACT_UNCLAIMED, Evidence.EXACT_UNCLAIMED])
        is NotImplemented
    )
    assert (
        planner.select_retained_inventory([Evidence.EXACT_UNCLAIMED, Evidence.UNREADABLE])
        is NotImplemented
    )


@pytest.mark.usefixtures("ffi")
async def test_cold_retained_inventory_doesnt_wait_for_optional_loader(tmp_path, monkeypatch):
    from threading import Event

    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires the actual existing reconciliation clock")
    binary = Path(configured)
    monkeypatch.setattr(reconcile, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    entered, release, complete = Event(), Event(), Event()
    actual_clock = reconcile._run_local_rust
    calls = []

    def loader():
        entered.set()
        try:
            assert release.wait(3)
        finally:
            complete.set()

    def clock(argv, **kwargs):
        calls.append(argv[1])
        assert entered.is_set() and not complete.is_set()
        return actual_clock(argv, **kwargs)

    class Provider(Remote):
        async def list_sources(self):
            await asyncio.sleep(0.025)
            return await super().list_sources()

    monkeypatch.setattr("ai_memory.sync.prepare_inventory_planner", loader)
    monkeypatch.setattr(reconcile, "_run_local_rust", clock)
    remote = Provider()
    remote.lose_response = True
    try:
        with Store(tmp_path / "archive.sqlite") as store:
            store.ingest(conversation())
            engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
            assert (await engine.run_once())["completed"] == 0
            make_retries_due(store)
            assert (await engine.run_once())["completed"] == 1
            assert calls == ["--reconcile-receipt"]
            assert remote.operations[0][0] == "upload"
            assert len(remote.operations) == 2
    finally:
        release.set()
