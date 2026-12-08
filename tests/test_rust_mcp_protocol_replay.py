"""Replay ordinary MCP initialization and read-only offline responses in Rust."""

import asyncio
import json
import os
import sys
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.archive_files import backup_archive
from ai_memory.store import Store

_PRIVATE = "SYNTHETIC_PRIVATE_MCP_REPLAY_203"
_VERSIONS_IN_COMMON = ("2024-11-05", "2025-03-26", "2025-06-18")


def _call(version):
    messages = [
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": {"name": "fixture", "version": "0.1.0"},
            },
        },
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "memory_status", "arguments": {}},
        },
        {
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "memory_ask", "arguments": {"question": ""}},
        },
    ]
    return messages


async def _replay(command, frames):
    # Read each response while the pipe is open; the SDK may discard in-flight
    # responses if the client closes stdin before reading them.
    process = await asyncio.create_subprocess_exec(
        *command,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    outputs = []
    try:
        async with asyncio.timeout(15):
            for frame in frames:
                process.stdin.write((json.dumps(frame) + "\n").encode())
                await process.stdin.drain()
                if "id" in frame:
                    assert (row := await process.stdout.readline()), await process.stderr.read()
                    assert _PRIVATE not in row.decode()
                    answer = json.loads(row)
                    assert answer["id"] == frame["id"]
                    outputs.append(answer["result"])
            process.stdin.close()
            tail, diagnostics = await process.communicate()
            assert process.returncode == 0, diagnostics.decode()
            assert not tail and _PRIVATE not in diagnostics.decode()
    finally:
        if process.returncode is None:
            process.kill()
            await process.wait()
    return outputs


@pytest.fixture
def offline_archive(tmp_path):
    live = tmp_path / "live.sqlite"
    snapshot = tmp_path / "backup.sqlite"
    with Store(live) as store:
        packet = conversation(title=_PRIVATE, account=_PRIVATE)
        packet["messages"][0]["text"] = _PRIVATE
        store.ingest(packet)
        backup_archive(store, snapshot)
    return live, snapshot


@pytest.mark.parametrize("version", _VERSIONS_IN_COMMON)
async def test_rust_mcp_replays_ordinary_negotiation_and_offline_tools(offline_archive, version):
    binary = os.environ.get("AI_MEMORY_RUST_MCP_TEST_BIN")
    if not binary:
        pytest.skip("Set AI_MEMORY_RUST_MCP_TEST_BIN to run Rust-vs-SDK replay")
    live, snapshot = offline_archive
    original_snapshot = snapshot.read_bytes(), snapshot.stat().st_mode
    frames = _call(version)
    baseline = await _replay(
        [
            sys.executable,
            "-c",
            "import asyncio, sys; from pathlib import Path; "
            "from ai_memory.gateway import stdio_main; asyncio.run(stdio_main(Path(sys.argv[1])))",
            str(live),
        ],
        frames,
    )
    candidate = await _replay([binary, "--snapshot", str(snapshot), "--source-eligibility"], frames)
    assert baseline[0]["protocolVersion"] == candidate[0]["protocolVersion"] == version

    # Rust advertises two extra detached diagnostics. Its ordinary offline tools
    # keep the input/output contract; descriptions advertise their limited scope.
    def public_contract(listed):
        return {
            tool["name"]: (tool["inputSchema"], tool["outputSchema"])
            for tool in listed["tools"]
            if not tool["name"].startswith("memory_snapshot_")
        }

    assert public_contract(candidate[1]) == public_contract(baseline[1])
    for actual, expected in zip(candidate[2:], baseline[2:], strict=True):
        assert actual["isError"] is expected["isError"]
        assert actual["structuredContent"] == expected["structuredContent"]
        assert json.loads(actual["content"][0]["text"]) == actual["structuredContent"]
    assert (snapshot.read_bytes(), snapshot.stat().st_mode) == original_snapshot
    assert not list(snapshot.parent.glob(snapshot.name + "-*"))


@pytest.mark.parametrize("version", ("2025-11-25", "2099-01-01"))
async def test_rust_mcp_negotiates_own_highest_implemented_protocol(offline_archive, version):
    binary = os.environ.get("AI_MEMORY_RUST_MCP_TEST_BIN")
    if not binary:
        pytest.skip("Set AI_MEMORY_RUST_MCP_TEST_BIN to run the Rust negotiation test")
    _, snapshot = offline_archive
    outputs = await _replay(
        [binary, "--snapshot", str(Path(snapshot)), "--source-eligibility"], _call(version)
    )
    assert outputs[0]["protocolVersion"] == "2025-06-18"
