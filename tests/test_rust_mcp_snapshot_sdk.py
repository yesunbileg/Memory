"""Smoke the detached Rust transport with the actual Python MCP SDK."""

import asyncio
import json
import os
from pathlib import Path

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from test_store import conversation

from ai_memory.archive_files import backup_archive
from ai_memory.store import Store


async def test_official_sdk_only_sees_detached_rust_metadata(tmp_path):
    configured = os.environ.get("AI_MEMORY_RUST_MCP_TEST_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_RUST_MCP_TEST_BIN to smoke test the real Rust MCP binary")
    binary = Path(configured)
    assert binary.is_absolute() and binary.is_file() and os.access(binary, os.X_OK)
    snapshot = tmp_path / "SYNTHETIC_PRIVATE_PATH Монгол.sqlite"
    secret = "SYNTHETIC_PRIVATE_SOURCE_TEXT"
    with Store(tmp_path / "live.sqlite") as store:
        packet = conversation(title=secret, account=secret)
        packet["messages"][0]["text"] = secret
        store.ingest(packet)
        backup_archive(store, snapshot)
    original = snapshot.read_bytes(), snapshot.stat().st_mode
    parameters = StdioServerParameters(command=str(binary), args=["--snapshot", str(snapshot)])
    async with asyncio.timeout(15), stdio_client(parameters) as streams:
        async with ClientSession(*streams) as client:
            initial = await client.initialize()
            assert initial.protocolVersion == "2025-06-18"
            assert initial.serverInfo.name == "memory-rust-mcp"
            listed = await client.list_tools()
            (tool,) = listed.tools
            assert tool.name == "memory_snapshot_counts"
            assert tool.inputSchema["additionalProperties"] is False
            assert tool.annotations.readOnlyHint
            result = await client.call_tool(tool.name, {})
            assert result.isError is False
            assert result.structuredContent == {
                "schema_version": 3,
                "conversations": 1,
                "messages": 1,
                "active_segments": 0,
                "mapped_sources": 0,
                "pending_jobs": 0,
            }
            assert json.loads(result.content[0].text) == result.structuredContent
            assert str(snapshot) not in str(result) and secret not in str(result)
    assert (snapshot.read_bytes(), snapshot.stat().st_mode) == original
    assert not list(tmp_path.glob(snapshot.name + "-*"))
