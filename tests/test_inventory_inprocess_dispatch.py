"""The installed scalar planner gates ordinary queue and retry work in place."""

import asyncio
import os
import time
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_inventory_inprocess import ffi  # noqa: F401 - reuse the built library
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import rust_sync_dispatch_journal as dispatch
from ai_memory import rust_sync_inventory_inprocess as scalar
from ai_memory import rust_sync_queue_order as queue
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

NOW = 1_800_000_000.0


@pytest.fixture
def clock_binary(monkeypatch):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    binary = Path(configured)
    clock = SimpleNamespace(_binary=lambda: binary)
    monkeypatch.setattr(dispatch, "rust_live_sync_clock", clock)
    monkeypatch.setattr(queue, "rust_live_sync_clock", clock)
    return binary


@pytest.mark.usefixtures("ffi")
async def test_warm_inprocess_queue_dispatch_retry_exactly_match_prior_receipts(
    tmp_path, monkeypatch, clock_binary
):
    monkeypatch.setattr(time, "time", lambda: NOW)

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(NOW, tz=tz)

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)
    assert scalar.prepare_inventory_planner()

    class UncertainProvider(Remote):
        def __init__(self):
            super().__init__()
            self.reads = []

        async def list_sources(self):
            self.reads.append(("inventory", tuple(self.sources)))
            return await super().list_sources()

        async def get_source_text(self, source):
            self.reads.append(("contents", source))
            return await super().get_source_text(source)

        async def upload(self, path, title):
            if not self.operations:
                self.fail_upload = True
                try:
                    return await super().upload(path, title)
                finally:
                    self.fail_upload = False
            return await super().upload(path, title)

    async def run_case(native):
        directory = tmp_path / ("scalar" if native else "child")
        directory.mkdir(mode=0o700)
        remote = UncertainProvider()
        remote.lose_response = True
        calls = []

        def track(actual):
            def run(argv, **kwargs):
                assert not native
                assert argv[0] == str(clock_binary)
                calls.append(argv[1])
                return actual(argv, **kwargs)

            return run

        with monkeypatch.context() as lane:
            if not native:
                lane.setattr("ai_memory.sync.inventory_planner_loaded", lambda: False)
                lane.setattr("ai_memory.sync.inventory_planner_available", lambda: False)
            lane.setattr(queue, "_run_local_rust", track(queue._run_local_rust))
            lane.setattr(dispatch, "_run_local_rust", track(dispatch._run_local_rust))
            path = directory / "archive.sqlite"
            with Store(path) as store:
                store.set_setting("receipt_key", "67" * 32)
                for value in ("first", "second"):
                    store.ingest(conversation(external_id=value))
                builder = SegmentBuilder(store, target_words=3)
                before = await SyncEngine(store, builder, remote, directory / "md").run_once()
                first = tuple(store.connection.iterdump())
                assert before["completed"] == 0
            with Store(path, existing=True) as store:
                make_retries_due(store)
                builder = SegmentBuilder(store, target_words=3)
                after = await SyncEngine(store, builder, remote, directory / "md").run_once()
                assert after["completed"] == 2
                final = tuple(store.connection.iterdump())
        return (before, after, first, final, remote.operations, remote.reads), calls

    previous, launched = await run_case(False)
    actual, native_launches = await run_case(True)
    assert actual == previous
    assert launched.count("--queue-order") == 2
    assert launched.count("--dispatch-journal") == 6
    assert not native_launches
    assert actual[-2][2] == ("ready", "source-2")


@pytest.mark.usefixtures("ffi")
async def test_cold_queue_overlaps_load_and_rechecks_deadline_after_prior_provider_call(
    tmp_path, monkeypatch, clock_binary
):
    monkeypatch.setattr(time, "time", lambda: NOW)
    calls = []
    real_policy = dispatch._run_local_rust

    def legacy(argv, **kwargs):
        assert argv[:2] == [str(clock_binary), "--dispatch-journal"]
        calls.append(argv[1])
        return real_policy(argv, **kwargs)

    monkeypatch.setattr(dispatch, "_run_local_rust", legacy)
    path = tmp_path / "archive.sqlite"
    injected = False

    class ObserveProvider(Remote):
        async def list_sources(self):
            await asyncio.sleep(0.025)
            return await super().list_sources()

        async def wait_ready(self, source):
            nonlocal injected
            if not injected:
                injected = True
                with Store(path, existing=True) as capture, capture.connection:
                    capture.connection.execute(
                        "UPDATE sync_jobs SET next_attempt=? WHERE id=2", (NOW + 45,)
                    )
            await super().wait_ready(source)

    remote = ObserveProvider()
    with Store(path) as store:
        for value in ("first", "second", "third"):
            store.ingest(conversation(external_id=value))
        engine = SyncEngine(store, SegmentBuilder(store, target_words=3), remote, tmp_path / "md")
        result = await engine.run_once()
        assert (result["completed"], result["deferred"]) == (2, 1)
        assert tuple(
            store.connection.execute(
                "SELECT stage,new_source_id,next_attempt FROM sync_jobs WHERE id=2"
            ).fetchone()
        ) == ("pending", None, NOW + 45)
        assert calls == ["--dispatch-journal"]
        make_retries_due(store)
        assert (await engine.run_once())["completed"] == 1
    assert [action for action, _ in remote.operations] == ["upload", "ready"] * 3
    assert calls == ["--dispatch-journal"]


@pytest.mark.usefixtures("ffi")
def test_scalar_positive_cant_shorten_backoff_or_replace_rank_fence(monkeypatch):
    assert scalar.prepare_inventory_planner()
    monkeypatch.setattr(dispatch, "dispatch_entry", lambda: lambda *_: 1)
    monkeypatch.setattr(dispatch, "_receipt", lambda *_, **__: None)
    pending = {"stage": "pending", "new_source_id": None, "next_attempt": NOW + 30}
    assert (
        dispatch.native_dispatch(
            pending, NOW, changed=False, review=False, hold=False, use_inprocess=True
        )
        is None
    )
    facts = [(0, 0, False, True), (1, 6, False, True)]
    assert queue._rank_small(facts, lambda group, *_: (1, 0, 2)[group]) is None
