"""Pinned installed configured MCP refuses unadvertised logging via ordinary stdio."""

import asyncio
import json
import os
import sys
from pathlib import Path

import pytest
from mcp.types import LATEST_PROTOCOL_VERSION

from ai_memory.store import Store

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed runtime",
)


@pytest.mark.asyncio
@pytest.mark.parametrize("offline_native", [True, False], ids=["offline-native", "typed-compatibility"])
async def test_configured_wheel_serves_logging_control_errors(tmp_path, offline_native):
    tmp_path.chmod(0o700)
    archive = tmp_path / "archive.sqlite"
    with Store(archive) as store:
        store.archive_instance_id()
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("storage_path", str(tmp_path / "absent-storage.json"))
    command = Path(sys.executable).absolute().with_name("ai-memory")
    child = await asyncio.create_subprocess_exec(
        command, "--db", archive, "mcp",
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
        env={
            "HOME": str(tmp_path), "PATH": os.defpath,
            "AI_MEMORY_TRACE": "1", "LANG": "C.UTF-8",
            **({} if offline_native else {"AI_MEMORY_MCP_LOCAL_CANDIDATE": "0"}),
        },
    )

    async def send(packet):
        child.stdin.write(json.dumps({"jsonrpc": "2.0", **packet}).encode() + b"\n")
        await child.stdin.drain()

    async def receive():
        return json.loads(await child.stdout.readline())

    try:
        async with asyncio.timeout(15):
            await send({
                "id": "init", "method": "initialize",
                "params": {"protocolVersion": LATEST_PROTOCOL_VERSION, "capabilities": {},
                           "clientInfo": {"name": "fixture", "version": "1"}},
            })
            result = (await receive())["result"]
            assert "logging" not in result["capabilities"]
            await send({"method": "notifications/initialized"})
            for label, params, expected in [
                ("canonical", {"level": "warning"}, -32601),
                ("extra", {"level": "emergency", "unknown": True}, -32601),
                ("nullable-meta", {"level": "debug", "_meta": None}, -32601),
                ("malformed", {"level": 7}, -32602),
                ("unknown-level", {"level": "WARN"}, -32602),
                ("missing-level", {}, -32602),
                ("null-params", None, -32602),
                ("malformed-meta", {"level": "warning", "_meta": {"progressToken": []}}, -32602),
            ]:
                await send({"id": label, "method": "logging/setLevel", "params": params})
                reply = await receive()
                assert reply["id"] == label and reply["error"]["code"] == expected
            await send({"id": "list", "method": "tools/list"})
            tools = (await receive())["result"]["tools"]
            assert {item["name"] for item in tools} == {
                "memory_status", "memory_ask", "memory_ask_all_goals_requirements",
            }
            child.stdin.close()
            unread, stderr = await child.communicate()
            assert not unread and child.returncode == 0
            assert (b'"stage":"rust_typed_stdio_ready"' in stderr) is not offline_native
    finally:
        if child.returncode is None:
            child.kill()
            await child.wait()
