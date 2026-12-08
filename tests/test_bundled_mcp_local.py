"""Exercise normal MCP with the bundled native process via the official SDK."""

import json
import os
import shutil
import sys
from pathlib import Path

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from test_rust_mcp_gateway import rust_bin
from test_store import conversation

import ai_memory
from ai_memory.gateway import GOALS_TOOL, MemoryApplication
from ai_memory.store import Store

pytestmark = pytest.mark.skipif(
    sys.platform != "linux" or os.uname().machine != "x86_64" or os.geteuid() == 0,
    reason="bundled MCP requires unprivileged Linux x86-64",
)


async def test_ordinary_stdio_routes_only_proven_local_scope(tmp_path):
    binary = rust_bin()
    # Stage the files in the same package-relative layout as the install; no
    # validator override, command switch, or database environment flag.
    staged = tmp_path / "staged"
    staged.mkdir()
    package = shutil.copytree(
        Path(ai_memory.__file__).parent,
        staged / "ai_memory",
        ignore=shutil.ignore_patterns("__pycache__"),
    )
    shutil.copy2(binary, package / "memory-rust-mcp")

    db = tmp_path / "state" / "archive.sqlite"
    secret = "SYNTHETIC_PRIVATE_MCP_NATIVE"
    with Store(db) as store:
        store.ingest(conversation(title=secret, account=secret))
    assert not db.with_name(db.name + "-wal").exists()
    args = StdioServerParameters(
        env={"PYTHONPATH": str(staged), "AI_MEMORY_TRACE": "1"},
        command=sys.executable,
        args=["-m", "ai_memory", "--db", str(db), "mcp"],
    )
    log = tmp_path / "mcp-stderr"
    app = MemoryApplication(db)
    calls = [
        ("memory_status", {}),
        ("memory_ask", {"question": secret}),
        (GOALS_TOOL, {"topic": secret}),
        ("memory_ask", {"question": ""}),
    ]

    async def check(client, tool, arguments):
        expected = await app.call(tool, arguments)
        result = await client.call_tool(tool, arguments)
        assert result.structuredContent == expected
        assert result.isError == ("error" in expected)
        assert secret not in str(result)

    with log.open("w+", encoding="utf-8") as errlog:
        async with stdio_client(args, errlog=errlog) as streams:
            async with ClientSession(*streams) as client:
                await client.initialize()
                listed = await client.list_tools()
                assert {tool.name for tool in listed.tools} == {name for name, _ in calls}
                for name, arguments in calls:
                    await check(client, name, arguments)
                # Changing scope mid-session must invalidate native eligibility.
                # Use an unbound alternate storage path, not a real credential.
                with Store(db, existing=True) as writer:
                    writer.set_setting("storage_path", str(tmp_path / "nonexistent-notebook-login"))
                for name, arguments in calls[:2]:
                    await check(client, name, arguments)
        errlog.seek(0)
        diagnostics = errlog.read()

    assert secret not in diagnostics
    stages = [
        json.loads(line)["stage"] for line in diagnostics.splitlines() if line.startswith("{")
    ]
    assert [stage for stage in stages if stage.startswith("rust_local_")] == [
        "rust_local_status",
        "rust_local_deny",
        "rust_local_deny",
    ]


async def test_bound_mcp_still_checks_provider_and_attributes_citation(tmp_path, monkeypatch):
    from mcp.shared.memory import create_connected_server_and_client_session
    from test_gateway import SimulatedNotebook, seed_archive

    from ai_memory import gateway, rust_mcp_citations, rust_mcp_local

    binary = rust_bin()
    db = tmp_path / "state" / "bound.sqlite"
    conversation_id, _, message_ids = seed_archive(db)
    children = []
    actual = rust_mcp_local._run_local_rust

    def instrument(argv, **kwargs):
        assert "request" not in kwargs
        children.append(argv)
        return actual(argv, **kwargs)

    remote = SimulatedNotebook(
        [
            {
                "source_id": "owned-source",
                "citation_number": 1,
                "cited_text": (
                    f"### {conversation_id} · 0002 · Assistant · 2026-11-10T10:01:00Z\n*******"
                ),
            }
        ]
    )
    monkeypatch.setattr(rust_mcp_local, "bundled_helper", lambda _: Path(binary))
    monkeypatch.setattr(rust_mcp_citations, "bundled_helper", lambda _: Path(binary))
    monkeypatch.setattr(rust_mcp_local, "_run_local_rust", instrument)
    monkeypatch.setattr(gateway, "NotebookLMAdapter", lambda *args: remote)

    async with create_connected_server_and_client_session(gateway.create_server(db)) as client:
        answer = await client.call_tool("memory_ask", {"question": "Earlier?"})
        assert answer.structuredContent["answer"] == "NotebookLM answer [1]"
        assert answer.structuredContent["sources"][0]["message_ids"] == [message_ids[1]]
        status = await client.call_tool("memory_status", {})
        assert status.structuredContent["notebook"]["connected"] is True

    assert remote.queries == [("Earlier?", ["owned-source"])]
    assert not children  # known binding skips only the redundant local probe


def test_new_binding_between_prefilter_and_native_read_defers(tmp_path, monkeypatch):
    from ai_memory import rust_mcp_local

    binary = rust_bin()
    db = tmp_path / "state" / "binding-race.sqlite"
    root = rust_mcp_local._run_local_rust
    monkeypatch.setattr(rust_mcp_local, "bundled_helper", lambda _: Path(binary))
    calls = []

    def bind_then_read(argv, **kwargs):
        calls.append(argv)
        with Store(db, existing=True) as writer:
            writer.set_setting("notebook_id", "synthetic-new-binding")
        return root(argv, **kwargs)

    monkeypatch.setattr(rust_mcp_local, "_run_local_rust", bind_then_read)
    with Store(db) as owner:
        assert rust_mcp_local.read_local(owner, deny=True) is None
        assert owner.get_setting("notebook_id") == "synthetic-new-binding"
    assert calls == [[binary, "--leased-local-v1", str(db), "deny"]]


@pytest.mark.parametrize("provider_ready", [True, False])
async def test_large_bound_status_stays_python_and_native_projection_is_internal(
    tmp_path, monkeypatch, provider_ready
):
    from types import SimpleNamespace

    from mcp.shared.memory import create_connected_server_and_client_session
    from test_gateway import SimulatedNotebook, seed_archive

    from ai_memory import gateway, publication, rust_mcp_local

    binary = rust_bin()
    db = tmp_path / "state" / "large-bound.sqlite"
    seed_archive(db)
    # Benign unrelated pages meet the production size floor without becoming
    # a provider source or changing any visible archive counts.
    with Store(db) as owner:
        owner.set_setting("synthetic_padding", "x" * (2 * 1024 * 1024))
    assert db.stat().st_size > 2 * 1024 * 1024
    monkeypatch.setattr(publication, "time", SimpleNamespace(time=lambda: 1_800_000_000.0))

    class Fake(SimulatedNotebook):
        inventory_calls = 0

        async def list_sources(self):
            self.inventory_calls += 1
            return [{"id": "owned-source", "ready": provider_ready}]

    remote = Fake()
    monkeypatch.setattr(gateway, "NotebookLMAdapter", lambda *args: remote)
    canonical = gateway.MemoryApplication(db, adapter=remote)
    expected = await canonical.call("memory_status", {})
    assert expected["notebook"]["connected"] is True
    assert remote.inventory_calls == 1

    native_attempts = []
    actual = rust_mcp_local._run_local_rust

    def instrument(argv, **kwargs):
        assert argv == [binary, "--leased-local-v1", str(db), "archive-status"]
        assert remote.inventory_calls == 2  # canonical provider already observed
        try:
            result = actual(argv, **kwargs)
        except rust_mcp_local._BridgeError:
            native_attempts.append(False)
            raise
        native_attempts.append(True)
        return result

    monkeypatch.setattr(rust_mcp_local, "bundled_helper", lambda _: Path(binary))
    monkeypatch.setattr(rust_mcp_local, "_run_local_rust", instrument)
    async with create_connected_server_and_client_session(gateway.create_server(db)) as client:
        status = await client.call_tool("memory_status", {})
    assert status.structuredContent == expected
    assert native_attempts == []  # no Rust aggregate subprocess on the default provider path
    assert remote.inventory_calls == 2

    with Store(db, existing=True) as owner:
        native = rust_mcp_local.read_archive_status(owner)
        assert native == (owner.status() if provider_ready else None)
    assert native_attempts == [provider_ready]
    assert remote.inventory_calls == 2  # no provider access in the internal projection
