"""The normal SDK gateway reuses its authenticated owner-leased Rust local reader."""

import json
import os
import sys
from pathlib import Path

import pytest
from mcp.shared.memory import create_connected_server_and_client_session
from test_rust_mcp_gateway import rust_bin
from test_store import conversation

from ai_memory import gateway, rust_mcp_local
from ai_memory.rust_mcp_citation_worker import LocalReadWorker
from ai_memory.store import Store

pytestmark = pytest.mark.skipif(
    sys.platform != "linux" or os.geteuid() == 0, reason="requires an unprivileged Linux WAL owner"
)


async def test_normal_sdk_reuses_native_status_worker_and_rechecks_binding(tmp_path, monkeypatch):
    binary = Path(rust_bin())
    db = tmp_path / "private" / "archive.sqlite"
    observed = []
    workers = []
    with Store(db) as store:
        store.ingest(conversation(title="SYNTHETIC_PRIVATE_TITLE"))

    class Observer(LocalReadWorker):
        def request(self, binary, packet):
            assert (
                b"SYNTHETIC_PRIVATE_TITLE" not in packet and b"Private remote query" not in packet
            )
            result = super().request(binary, packet)
            assert result is not None
            observed.append(json.loads(packet)["operation"])
            workers.append(self._process)
            return result

    monkeypatch.setattr(gateway, "LocalReadWorker", Observer)
    monkeypatch.setattr(rust_mcp_local, "bundled_helper", lambda _: binary)

    # Qualified normal stdio server configuration, no worker feature flag.
    canonical = gateway.MemoryApplication(db)
    async with create_connected_server_and_client_session(gateway.create_server(db)) as client:
        for name, args in (
            ("memory_status", {}),
            ("memory_ask", {"question": "Private remote query"}),
            ("memory_ask_all_goals_requirements", {"topic": "Private remote query"}),
            ("memory_status", {}),
        ):
            reply = await client.call_tool(name, args)
            assert reply.structuredContent == await canonical.call(name, args)
        assert observed == ["status", "deny", "deny", "status"]
        assert len({process.pid for process in workers}) == 1
        old = workers[0]
        assert old.poll() is None
        with Store(db, existing=True) as owner:
            owner.set_setting("notebook_id", "synthetic-bound-provider")
        # No allowed sources, so the canonical bound path never contacts a provider.
        bound = await client.call_tool("memory_ask", {"question": "Private remote query"})
        assert bound.structuredContent["error"]["code"] == "no_synced_sources"
        assert old.poll() is not None
        assert observed == ["status", "deny", "deny", "status"]
        with Store(db, existing=True) as owner:
            owner.connection.execute("DELETE FROM settings WHERE key='notebook_id'")
            owner.connection.commit()
        # The first unbound call clears the canonical provider cache. Native
        # routing resumes only after that canonical cleanup completes.
        for _ in range(2):
            restored = await client.call_tool("memory_status", {})
            assert restored.structuredContent == await canonical.call("memory_status", {})
        assert workers[-1].pid != old.pid
    assert all(process.poll() is not None for process in workers)


def test_local_worker_rejects_changed_inode_and_raced_binding_in_same_worker(tmp_path, monkeypatch):
    binary = Path(rust_bin())
    db = tmp_path / "private" / "archive.sqlite"
    monkeypatch.setattr(rust_mcp_local, "bundled_helper", lambda _: binary)
    worker = LocalReadWorker()
    try:
        with Store(db) as store:
            with store.read_snapshot():
                assert store.get_setting("notebook_id") is None
                device, inode = store.telemetry_file_identity
                payload = {
                    "version": 1,
                    "operation": "status",
                    "path": str(store.path),
                    "device": device,
                    "inode": inode + 1,
                }
                assert worker.request(binary, json.dumps(payload).encode()) is None
            assert rust_mcp_local.read_local(store, worker=worker)["messages"] == 0
            pid = worker._process.pid
            actual = worker.request

            def bind_then_read(binary, packet):
                with Store(db, existing=True) as other:
                    other.set_setting("notebook_id", "synthetic-raced-binding")
                return actual(binary, packet)

            monkeypatch.setattr(worker, "request", bind_then_read)
            assert rust_mcp_local.read_local(store, deny=True, worker=worker) is None
            assert worker._process.pid == pid
            assert store.get_setting("notebook_id") == "synthetic-raced-binding"
    finally:
        worker.close()


@pytest.mark.parametrize("ready", [True, False])
async def test_reviewed_bound_metadata_worker_only_projects_after_provider_check(
    tmp_path, monkeypatch, ready
):
    from types import SimpleNamespace

    from test_gateway import SimulatedNotebook, seed_archive

    from ai_memory import publication

    binary = Path(rust_bin())
    db = tmp_path / "private" / "bound.sqlite"
    seed_archive(db)
    with Store(db) as owner:
        owner.set_setting("synthetic_padding", "s" * (2 * 1024 * 1024))
    monkeypatch.setattr(publication, "time", SimpleNamespace(time=lambda: 1_800_000_000.0))

    class Fake(SimulatedNotebook):
        calls = 0

        async def list_sources(self):
            self.calls += 1
            return [{"id": "owned-source", "ready": ready}]

    actual_worker = LocalReadWorker
    remote = Fake()
    observed = []

    class Observer(actual_worker):
        def request(self, helper, packet):
            assert remote.calls == len(observed) + 2
            assert json.loads(packet)["operation"] == "archive-status"
            assert b"test-notebook" not in packet and b"owned-source" not in packet
            result = super().request(helper, packet)
            observed.append((self._process, result))
            return result

    monkeypatch.setattr(gateway, "NotebookLMAdapter", lambda *args: remote)
    monkeypatch.setattr(gateway, "LocalReadWorker", Observer)
    monkeypatch.setattr(rust_mcp_local, "bundled_helper", lambda _: binary)
    expected = await gateway.MemoryApplication(db, adapter=remote).call("memory_status", {})
    server = gateway.create_server(db, native_bound_metadata=True)
    async with create_connected_server_and_client_session(server) as client:
        for _ in range(3):
            result = await client.call_tool("memory_status", {})
            assert result.structuredContent == expected
    assert len(observed) == 3 and remote.calls == 4
    assert len({child.pid for child, _ in observed}) == 1
    assert all((result is not None) is ready for _, result in observed)
    assert observed[0][0].poll() is not None
