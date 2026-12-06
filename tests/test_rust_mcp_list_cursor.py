"""Replay first-page discovery with a nullable cursor over both stdio servers."""

import asyncio
import json
import os
import sys

import pytest
import test_rust_mcp_protocol_replay as protocol

offline_archive = protocol.offline_archive

_PRIVATE_CURSOR = "PRIVATE_MCP_CURSOR_REPLAY"


async def _discover(command, *, check_unsupported_cursor=False):
    process = await asyncio.create_subprocess_exec(
        *command,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )

    async def exchange(frame):
        process.stdin.write((json.dumps(frame) + "\n").encode())
        await process.stdin.drain()
        if "id" in frame:
            response = json.loads(await process.stdout.readline())
            assert response["id"] == frame["id"]
            return response
        return None

    try:
        async with asyncio.timeout(15):
            initialize, initialized, tools, *_ = protocol._call("2025-06-18")
            assert "result" in await exchange(initialize)
            await exchange(initialized)
            omitted = await exchange(tools)
            explicit = await exchange({**tools, "id": 3, "params": {"cursor": None, "_meta": {}}})
            if check_unsupported_cursor:
                invalid = await exchange({**tools, "id": 4, "params": {"cursor": _PRIVATE_CURSOR}})
                assert invalid == {
                    "jsonrpc": "2.0",
                    "id": 4,
                    "error": {"code": -32602, "message": "Invalid params"},
                }
                recovered = await exchange({**tools, "id": 5})
                assert recovered["result"] == omitted["result"]
            process.stdin.close()
            tail, diagnostics = await process.communicate()
            assert process.returncode == 0, diagnostics.decode()
            assert not tail and _PRIVATE_CURSOR not in diagnostics.decode()
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()
    assert "result" in omitted and explicit.get("result") == omitted["result"], explicit
    assert omitted["result"].get("nextCursor") is None


async def test_rust_mcp_list_accepts_explicit_null_cursor(offline_archive):
    binary = os.environ.get("AI_MEMORY_RUST_MCP_TEST_BIN")
    if not binary:
        pytest.skip("Set AI_MEMORY_RUST_MCP_TEST_BIN to run discovery replay")
    live, snapshot = offline_archive
    before = snapshot.read_bytes(), snapshot.stat().st_mode
    await _discover(
        [
            sys.executable,
            "-c",
            "import asyncio, sys; from pathlib import Path; "
            "from ai_memory.gateway import stdio_main; asyncio.run(stdio_main(Path(sys.argv[1])))",
            str(live),
        ],
    )
    await _discover(
        [binary, "--snapshot", str(snapshot), "--source-eligibility"],
        check_unsupported_cursor=True,
    )
    assert (snapshot.read_bytes(), snapshot.stat().st_mode) == before
    assert not list(snapshot.parent.glob(snapshot.name + "-*"))
