"""Ordinary MCP memory_status parity on explicitly supported closed backups."""

import asyncio
import json
import os
import shutil
import sys
from contextlib import AsyncExitStack
from pathlib import Path

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.shared.exceptions import McpError

from ai_memory.archive_files import backup_archive
from ai_memory.store import Store


@pytest.fixture
def binary():
    path = os.environ.get("AI_MEMORY_RUST_MCP_TEST_BIN")
    if not path:
        pytest.skip("Set AI_MEMORY_RUST_MCP_TEST_BIN to the real Rust MCP binary")
    return path


async def client(stack, params):
    streams = await stack.enter_async_context(stdio_client(params))
    session = await stack.enter_async_context(ClientSession(*streams))
    await session.initialize()
    return session


def packet(identifier):
    return {
        "platform": "chatgpt",
        "account": "SYNTHETIC_PRIVATE_ACCOUNT",
        "external_id": identifier,
        "title": "SYNTHETIC_PRIVATE_HEADER",
        "messages": [
            {
                "native_id": "fixture",
                "sequence": 1,
                "role": "user",
                "text": "SYNTHETIC_PRIVATE_TRANSCRIPT",
            }
        ],
    }


@pytest.mark.parametrize("pending", [False, True])
async def test_ordinary_status_matches_python_sdk_on_unbound_snapshots(tmp_path, binary, pending):
    snapshot = tmp_path / "SYNTHETIC_PRIVATE_BACKUP.sqlite"
    oracle = tmp_path / "python.sqlite"
    with Store(tmp_path / "owner.sqlite") as store:
        if pending:
            db = store.connection
            first = store.ingest(packet("one"))
            store.ingest(packet("two"))
            first_message = db.execute(
                "SELECT id FROM messages WHERE conversation_id=?", (first,)
            ).fetchone()[0]
            db.execute(
                "INSERT INTO segments(id,state,revision,created_at) VALUES ('SYNTHETIC_PRIVATE_SEG','sealed',2,'2026-01-01')"
            )
            db.execute(
                "INSERT INTO segment_messages VALUES ('SYNTHETIC_PRIVATE_SEG',?,0)",
                (first_message,),
            )
            db.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES ('SYNTHETIC_PRIVATE_SEG',2,'opaque','missing')"
            )
            db.execute("INSERT INTO checkpoints VALUES ('capture-conflict:test','{}')")
            db.commit()
        backup_archive(store, snapshot)
    shutil.copyfile(snapshot, oracle)
    before = snapshot.read_bytes(), snapshot.stat().st_mode

    root = Path(__file__).resolve().parents[1]
    python = StdioServerParameters(
        command=sys.executable,
        env={"PYTHONPATH": str(root / "src"), "AI_MEMORY_RUST_MCP_VALIDATOR": ""},
        args=["-m", "ai_memory", "--db", str(oracle), "mcp"],
    )
    rust = StdioServerParameters(
        command=binary, args=["--snapshot", str(snapshot), "--source-eligibility"]
    )
    async with asyncio.timeout(15), AsyncExitStack() as stack:
        py = await client(stack, python)
        rs = await client(stack, rust)
        py_tools = {t.name: t for t in (await py.list_tools()).tools}
        rs_tools = {t.name: t for t in (await rs.list_tools()).tools}
        assert set(py_tools) == {
            "memory_status",
            "memory_ask",
            "memory_ask_all_goals_requirements",
        }
        assert set(py_tools) <= set(rs_tools)
        actual = rs_tools["memory_status"]
        expected = py_tools["memory_status"]
        assert actual.inputSchema == expected.inputSchema
        assert actual.outputSchema == expected.outputSchema
        result = await rs.call_tool(actual.name, {})
        reference = await py.call_tool(actual.name, {})
        assert result.isError is reference.isError is False
        assert result.structuredContent == reference.structuredContent
        assert json.loads(result.content[0].text) == json.loads(reference.content[0].text)
        fields = result.structuredContent
        assert fields["last_verified_remote"] == {"managed_sources": [], "eligible_sources": 0}
        assert fields["notebook"] == {"configured": False, "connected": False}
        assert fields["pending_jobs"] == int(pending)
        assert fields["unassigned_messages"] == int(pending)
        assert fields["sync_status"] == ("pending" if pending else "no_sources")
        args = {"path": "SYNTHETIC_PRIVATE_REQUEST"}
        error = await rs.call_tool(actual.name, args)
        expected_error = await py.call_tool(actual.name, args)
        assert error.isError is expected_error.isError is True
        assert error.structuredContent == expected_error.structuredContent
        assert "SYNTHETIC_PRIVATE" not in str((actual, result, error))
        for name, param in (
            ("memory_ask", "question"),
            ("memory_ask_all_goals_requirements", "topic"),
        ):
            denied_tool = rs_tools[name]
            py_tool = py_tools[name]
            assert denied_tool.inputSchema == py_tool.inputSchema
            assert denied_tool.outputSchema == py_tool.outputSchema
            assert denied_tool.annotations.openWorldHint is False
            cap = py_tool.inputSchema["properties"][param]["maxLength"]
            test_cases = [
                ({param: "SYNTHETIC_PRIVATE_PROMPT"}, "not_configured"),
                ({param: "🦀" * cap}, "not_configured"),
                ({param: "🦀" * (cap + 1)}, "invalid_question"),
                ({param: "\x1c\u3000 "}, "invalid_question"),
                ({param: {"SYNTHETIC_PRIVATE_PROMPT": True}}, "invalid_question"),
                ({param: "SYNTHETIC_PRIVATE_PROMPT", "extra": True}, "invalid_question"),
                ({}, "invalid_question"),
            ]
            for arguments, expected_code in test_cases:
                actual_denial = await rs.call_tool(name, arguments)
                python_denial = await py.call_tool(name, arguments)
                assert actual_denial.isError is python_denial.isError is True
                data = actual_denial.structuredContent
                assert data == python_denial.structuredContent
                assert data == json.loads(actual_denial.content[0].text)
                assert data["error"]["code"] == expected_code
                assert "sources" not in data and "answer" not in data
                assert "SYNTHETIC_PRIVATE" not in str(actual_denial)
    assert (snapshot.read_bytes(), snapshot.stat().st_mode) == before
    assert not list(tmp_path.glob(snapshot.name + "-*"))


@pytest.mark.parametrize(
    "unsupported", ["binding", "import_diagnostics", "sync_diagnostics", "malformed_storage"]
)
async def test_unproven_status_is_not_advertised_on_snapshot(tmp_path, binary, unsupported):
    snapshot = tmp_path / "closed.sqlite"
    with Store(tmp_path / "owner.sqlite") as store:
        if unsupported == "binding":
            store.set_setting("notebook_id", "SYNTHETIC_PRIVATE_NOTEBOOK")
        elif unsupported == "import_diagnostics":
            store.set_setting("import_failures", [{"message": "SYNTHETIC_PRIVATE"}])
        elif unsupported == "sync_diagnostics":
            store.set_setting("sync_preflight_errors", [{"reason": "SYNTHETIC_PRIVATE"}])
        else:
            store.connection.execute(
                "INSERT INTO settings VALUES('storage_path','SYNTHETIC_PRIVATE_INVALID_JSON')"
            )
            store.connection.commit()
        backup_archive(store, snapshot)
    rust = StdioServerParameters(
        command=binary, args=["--snapshot", str(snapshot), "--source-eligibility"]
    )
    async with asyncio.timeout(15), AsyncExitStack() as stack:
        rust = await client(stack, rust)
        listed = (await rust.list_tools()).tools
        assert {tool.name for tool in listed} == {
            "memory_snapshot_counts",
            "memory_snapshot_source_eligibility",
        }
        assert "SYNTHETIC_PRIVATE" not in str(listed)
        with pytest.raises(McpError, match="Invalid params") as denied:
            await rust.call_tool("memory_ask", {"question": "SYNTHETIC_PRIVATE_PROMPT"})
        assert "SYNTHETIC_PRIVATE" not in str(denied.value)
