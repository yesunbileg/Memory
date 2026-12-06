"""Cold and warm automatic reconcile against the real pinned SDK HTTP parser."""

import asyncio
import json
import os
import time
from pathlib import Path

import httpx
import pytest
from notebooklm import NotebookLMClient
from notebooklm.auth import AuthTokens
from notebooklm.options import ClientConfig, RetryOptions, WebBackendConfig
from notebooklm.rpc import RPCMethod
from test_bundled_inventory_warm import seed
from test_inventory_inprocess import ffi  # noqa: F401 - pytest fixture discovery
from test_notebook import offline_http

from ai_memory import publication
from ai_memory import rust_live_sync_clock as clock
from ai_memory import rust_sync_inventory_inprocess as scalar
from ai_memory.archive_lock import archive_lock
from ai_memory.notebook import NotebookLMAdapter, NotebookLMError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


def install_fake_inventory(lane, mode, sources, events):
    async def handler(request):
        method = request.url.params.get("rpcids")
        assert method == RPCMethod.GET_NOTEBOOK.value, "no other provider call is allowed"
        events.append((mode["kind"], method))
        await asyncio.sleep(0.02)
        if mode["kind"] == "cold-ready" and "load_complete" in mode:
            # Make this cold-positive fixture independent of test-runner CPU
            # contention. The instant provider fallback is tested separately.
            await asyncio.wait_for(mode["load_complete"].wait(), timeout=2)
            await asyncio.sleep(0.01)
        if mode["kind"] == "loss":
            raise httpx.ReadError("synthetic response loss", request=request)
        if mode["kind"] == "timeout":
            raise httpx.ReadTimeout("synthetic provider timeout", request=request)
        provider_rows = []
        for i, item in enumerate(sources):
            if i == 0 and mode["kind"] == "missing":
                continue
            unready = mode["kind"] == "bulk-unready" or (i == 0 and mode["kind"] == "unready")
            status = 1 if unready else 2
            provider_rows.append([[item["id"]], item["title"], None, [None, status]])
        # A foreign unready ID is real inventory, but not a managed mapping.
        provider_rows.append([["foreign"], "Foreign", None, [None, 1]])
        data = [["Fixture notebook", provider_rows, "notebook-1"]]
        raw = json.dumps(["wrb.fr", method, json.dumps(data), None, None])
        return httpx.Response(200, content=f")]}}'\n{len(raw)}\n{raw}\n".encode())

    offline_http(lane, handler)
    return NotebookLMAdapter(
        "notebook-1",
        client_factory=lambda _path: NotebookLMClient(
            AuthTokens(cookies={"SID": "offline"}, csrf_token="offline", session_id="offline"),
            config=ClientConfig(
                backend=WebBackendConfig(),
                retry=RetryOptions(rate_limit_max_retries=0, server_error_max_retries=0),
            ),
        ),
    )


@pytest.mark.usefixtures("ffi")
@pytest.mark.parametrize("automatic", [False, True])
async def test_real_inventory_matrix_matches_full_sqlite_and_wire(tmp_path, monkeypatch, automatic):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built original sync clock")
    binary = Path(configured)
    monkeypatch.setattr(clock, "_binary", lambda: binary)
    monkeypatch.setattr(time, "time", lambda: 1_800_000_000.0)
    actual_gate = publication.ready_gate_entry
    actual_queue = publication.unready_entry

    async def run_case(native):
        folder = tmp_path / ("native" if native else "previous")
        folder.mkdir(mode=0o700)
        path = folder / "archive.sqlite"
        mode = {"kind": "cold-ready"}
        events = []
        observed = []
        gates = []
        plans = []

        def getter():
            entry = actual_gate()
            assert entry is not None

            def record(*args):
                answer = entry(*args)
                gates.append((mode["kind"], args, answer))
                return answer

            return record

        def queue_getter():
            entry = actual_queue()
            assert entry is not None

            def record(*args):
                answer = entry(*args)
                plans.append((mode["kind"], args, answer))
                return answer

            return record

        with monkeypatch.context() as lane:
            lane.setattr(scalar, "_PACKAGE", None)
            lane.setattr(scalar, "_REJECTED", False)
            lane.setattr(publication, "ready_gate_entry", getter)
            lane.setattr(publication, "unready_entry", queue_getter)
            if not native:
                lane.setattr("ai_memory.sync.inventory_planner_loaded", lambda: False)
                lane.setattr("ai_memory.sync.inventory_planner_available", lambda: False)
            else:
                loop = asyncio.get_running_loop()
                complete = asyncio.Event()
                mode["load_complete"] = complete

                def load():
                    ready = scalar.prepare_inventory_planner()
                    loop.call_soon_threadsafe(complete.set)
                    return ready

                lane.setattr("ai_memory.sync.prepare_inventory_planner", load)
            with Store(path) as store:
                store.set_setting("receipt_key", "67" * 32)
                store.set_setting("archive_instance_id", "be" * 16)
                store.set_setting("notebook_id", "notebook-1")
                sources = seed(store, 3)
                adapter = install_fake_inventory(lane, mode, sources, events)
                engine = SyncEngine(store, SegmentBuilder(store), adapter, folder / "md")
                try:
                    for case in (
                        "cold-ready",
                        "warm-ready",
                        "loss",
                        "timeout",
                        "unready",
                        "missing",
                        "restore",
                        "bulk-unready",
                    ):
                        mode["kind"] = case
                        if case == "bulk-unready":
                            with store.connection:
                                store.connection.execute("DELETE FROM sync_jobs WHERE id=2")
                                store.connection.execute(
                                    """UPDATE sync_jobs SET attempts=3,next_attempt=42,
                                       error='retained-old-status' WHERE id=3"""
                                )
                        before = tuple(store.connection.iterdump())
                        if case in {"cold-ready", "warm-ready"}:
                            if automatic:
                                with archive_lock(path):
                                    result = await engine._run_once_locked(automatic=True)
                            else:
                                result = await engine.run_once()
                            assert result["completed"] == 0 and not result["blocked"]
                            after = tuple(store.connection.iterdump())
                            assert before != after or case == "warm-ready"
                        else:
                            # The full cycle could independently start readiness
                            # checks; this matrix isolates the mapped-observation stage.
                            engine._automatic = automatic
                            if case in {"loss", "timeout"}:
                                with pytest.raises(NotebookLMError) as error:
                                    await engine._reconcile_mapped_sources()
                                result = error.value.code
                                assert tuple(store.connection.iterdump()) == before
                            else:
                                result = await engine._reconcile_mapped_sources()
                                if case == "unready":
                                    assert (
                                        store.connection.execute(
                                            """SELECT j.stage||':'||r.remote_state
                                           FROM sync_jobs j JOIN source_receipts r
                                           ON r.source_id=j.new_source_id
                                           WHERE j.segment_id='SEG-001'"""
                                        ).fetchone()[0]
                                        == "cleanup:unready"
                                    )
                                if case == "missing":
                                    assert (
                                        store.connection.execute(
                                            "SELECT stage FROM sync_jobs WHERE segment_id='SEG-001'"
                                        ).fetchone()[0]
                                        == "missing"
                                    )
                                if case == "restore":
                                    assert (
                                        store.connection.execute(
                                            "SELECT stage FROM sync_jobs WHERE segment_id='SEG-001'"
                                        ).fetchone()[0]
                                        == "cleanup"
                                    )
                        if case == "bulk-unready":
                            assert [
                                tuple(row)
                                for row in store.connection.execute(
                                    """SELECT segment_id,stage,error,attempts,next_attempt
                                       FROM sync_jobs ORDER BY segment_id"""
                                )
                            ] == [
                                ("SEG-001", "cleanup", None, 0, 0),
                                ("SEG-002", "cleanup", None, 0, 0),
                                ("SEG-003", "cleanup", None, 0, 0),
                            ]
                        observed.append((case, result, tuple(store.connection.iterdump())))
                finally:
                    await adapter.close()
        if native:
            assert [name for name, _, response in gates if response == 2] == [
                "cold-ready",
                "warm-ready",
            ]
            assert not any(name in {"timeout", "loss"} for name, _, _ in gates)
            assert ("restore", (3, 7, 7, 2), 0) in gates
            assert ("bulk-unready", (0, 3, 0b101, 0b100), 0b010) in plans
            assert ("bulk-unready", (1, 3, 0b101, 0b100), 0b100) in plans
        else:
            assert not gates and not plans
        assert len(events) == 8
        return events, observed

    assert await run_case(False) == await run_case(True)


@pytest.mark.usefixtures("ffi")
def test_unready_cleanup_with_custom_sqlite_trigger_keeps_existing_apply_order(tmp_path):
    class NoProvider:
        def __getattr__(self, key):
            pytest.fail(f"local application cannot invoke {key}")

    assert scalar.prepare_inventory_planner()
    with Store(tmp_path / "archive.sqlite") as store:
        seed(store, 3)
        db = store.connection
        db.execute("DELETE FROM sync_jobs WHERE id=2")
        db.executescript(
            """CREATE TEMP TABLE witness(n INTEGER PRIMARY KEY,what TEXT,segment TEXT);
               CREATE TEMP TRIGGER read_updates AFTER UPDATE ON sync_jobs BEGIN
                 INSERT INTO witness(what,segment) VALUES('update',NEW.segment_id);
               END;
               CREATE TEMP TRIGGER read_inserts AFTER INSERT ON sync_jobs BEGIN
                 INSERT INTO witness(what,segment) VALUES('insert',NEW.segment_id);
               END;"""
        )
        engine = SyncEngine(store, SegmentBuilder(store), NoProvider(), tmp_path / "md")
        engine._queue_unready_sources({"SEG-001", "SEG-002", "SEG-003"}, use_inprocess=True)
        assert [
            tuple(row) for row in db.execute("SELECT what,segment FROM witness ORDER BY n")
        ] == [
            ("update", "SEG-001"),
            ("insert", "SEG-002"),
            ("update", "SEG-003"),
        ]
