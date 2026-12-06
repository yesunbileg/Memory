"""Predecessor ordering on the ordinary sync path with the pinned SDK offline."""

import json
from datetime import datetime
from urllib.parse import parse_qs

import httpx
import pytest
from notebooklm import NotebookLMClient
from notebooklm.auth import AuthTokens
from notebooklm.options import ClientConfig, RetryOptions, WebBackendConfig
from notebooklm.rpc import RPCMethod
from test_bundled_inventory_warm import clock  # noqa: F401
from test_inventory_inprocess import ffi  # noqa: F401
from test_notebook import offline_http
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import rust_sync_cleanup as cleanup
from ai_memory import rust_sync_inventory_inprocess as scalar
from ai_memory.notebook import NotebookLMAdapter
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.usefixtures("ffi", "clock")
async def test_actual_sdk_cleanup_ordinal_restart_matches_wire(tmp_path, monkeypatch):
    observations = []
    monkeypatch.setattr("time.time", lambda: 1_756_303_408.193_887)

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime(2026, 12, 5, tzinfo=tz)

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)
    actual_wire = cleanup.subprocess.run

    async def run_lane(native):
        with monkeypatch.context() as lane, Store(tmp_path / f"archive-{native}") as store:
            store.set_setting("receipt_key", "bb" * 32)
            store.set_setting("archive_instance_id", "cc" * 16)
            fixture = conversation()
            store.ingest(fixture)
            initial = Remote()
            out = tmp_path / f"md-{native}"
            portable = SyncEngine(store, SegmentBuilder(store), initial, out)
            assert (await portable.run_once())["completed"] == 1
            predecessor = next(iter(initial.sources))
            fixture["messages"][0]["text"] = "updated revision"
            store.ingest(fixture)
            initial.fail_delete = True
            await portable.run_once()
            assert predecessor in initial.sources
            cloud = dict(initial.sources)
            events = []
            planner = []
            lose = True

            def observe_wire(argv, **kwargs):
                if argv[-1] == "--plan-cleanup":
                    planner.append("wire")
                return actual_wire(argv, **kwargs)

            lane.setattr(cleanup.subprocess, "run", observe_wire)
            assert scalar.prepare_inventory_planner()
            actual_scalar = cleanup.resident_cleanup_planner()

            def choose():
                if not native:
                    return None

                def selected(*args):
                    planner.append("scalar")
                    return actual_scalar(*args)

                return selected

            lane.setattr(cleanup, "resident_cleanup_planner", choose)

            async def provider(request):
                nonlocal lose
                method = request.url.params["rpcids"]
                events.append(method)
                if method == RPCMethod.GET_NOTEBOOK.value:
                    data = [
                        [
                            "Offline",
                            [
                                [[source_id], source["title"], None, [None, 2]]
                                for source_id, source in cloud.items()
                            ],
                            "notebook-1",
                        ]
                    ]
                elif method == RPCMethod.DELETE_SOURCE.value:
                    body = (await request.aread()).decode()
                    assert predecessor in parse_qs(body)["f.req"][0]
                    assert list(cloud).count(predecessor) == 1
                    del cloud[predecessor]
                    if lose:
                        lose = False
                        raise httpx.ReadError("offline lost remove response", request=request)
                    data = [True]
                else:
                    pytest.fail(f"unexpected offline provider call {method}")
                chunk = json.dumps(["wrb.fr", method, json.dumps(data), None, None])
                return httpx.Response(200, content=f")]}}'\n{len(chunk)}\n{chunk}\n".encode())

            offline_http(lane, provider)

            def engine():
                adapter = NotebookLMAdapter(
                    "notebook-1",
                    client_factory=lambda _path: NotebookLMClient(
                        AuthTokens(
                            cookies={"SID": "offline"}, csrf_token="offline", session_id="offline"
                        ),
                        config=ClientConfig(
                            backend=WebBackendConfig(),
                            retry=RetryOptions(
                                rate_limit_max_retries=0, server_error_max_retries=0
                            ),
                        ),
                    ),
                )
                return SyncEngine(store, SegmentBuilder(store), adapter, out)

            states = []
            for _ in range(2):
                make_retries_due(store)
                app = engine()
                try:
                    result = await app.run_once()
                finally:
                    await app.adapter.close()
                states.append((result, tuple(store.connection.iterdump())))
            assert events.count(RPCMethod.DELETE_SOURCE.value) == 1
            assert planner == ["scalar" if native else "wire"] * 2
            assert states[0][0]["completed"] == 0
            assert states[1][0]["completed"] == 1
            observations.append((states, events, list(cloud)))

    await run_lane(False)
    await run_lane(True)
    assert observations[0] == observations[1]


def test_scalar_cleanup_bad_receipt_never_falls_through(monkeypatch):
    candidates = [
        {"owned": False, "present": True, "replacement": False, "id": "foreign"},
        {"owned": True, "present": False, "replacement": False, "id": "absent"},
        {"owned": True, "present": True, "replacement": True, "id": "replacement"},
    ]
    monkeypatch.setattr(cleanup, "resident_cleanup_planner", lambda: lambda *_: 0b111)
    with pytest.raises(cleanup.CleanupPlanUnavailable):
        cleanup.plan_markdown_cleanup(candidates)
    monkeypatch.setattr(cleanup, "resident_cleanup_planner", lambda: lambda *_: 0b010)
    assert cleanup.plan_markdown_cleanup(candidates) == ([(False, "absent")], None)
