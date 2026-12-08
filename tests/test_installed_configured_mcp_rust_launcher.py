"""An ordinary configured MCP starts with the installed Rust launcher."""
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
@pytest.mark.parametrize("terminate", [False, True], ids=["eof", "terminate-owner"])
async def test_configured_stdio_rust_process_owns_public_input(tmp_path, terminate):
    tmp_path.chmod(0o700)
    archive = tmp_path / "archive.sqlite"
    storage = tmp_path / "synthetic-storage.json"
    storage.write_text("{}")
    storage.chmod(0o600)
    with Store(archive) as store:
        store.archive_instance_id()
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("storage_path", str(storage))
    command = Path(sys.executable).absolute().with_name("ai-memory")
    child = await asyncio.create_subprocess_exec(
        command, "--db", archive, "mcp",
        stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
        env={"HOME": str(tmp_path), "PATH": os.defpath, "AI_MEMORY_TRACE": "1"},
    )

    async def send(message):
        child.stdin.write(json.dumps({"jsonrpc": "2.0", **message}).encode() + b"\n")
        await child.stdin.drain()

    async def receive():
        return json.loads(await child.stdout.readline())

    try:
        async with asyncio.timeout(12):
            await send({
                "id": "init", "method": "initialize",
                "params": {"protocolVersion": LATEST_PROTOCOL_VERSION, "capabilities": {},
                           "clientInfo": {"name": "test", "version": "1"}},
            })
            assert (await receive())["result"]["serverInfo"]["name"] == "AI Memory"
            assert Path(f"/proc/{child.pid}/exe").readlink() == command.with_name(
                "memory-rust-mcp-isolated"
            )
            await send({"method": "notifications/initialized"})
            await send({"id": "list", "method": "tools/list"})
            assert {t["name"] for t in (await receive())["result"]["tools"]} == {
                "memory_status", "memory_ask", "memory_ask_all_goals_requirements",
            }
            await send({"id": "bad", "method": "logging/setLevel", "params": {"level": 19}})
            assert (await receive())["error"]["code"] == -32602
            private_children = []
            for stat in Path("/proc").glob("[0-9]*/stat"):
                try:
                    ppid = stat.read_text().rsplit(")", 1)[1].split()[1]
                except (OSError, IndexError):
                    continue
                if ppid == str(child.pid):
                    private_children.append(stat)
            assert len(private_children) == 1
            if terminate:
                # Kill just the exact PID the client launched with public stdin open.
                child.terminate()
                assert not await child.stdout.read() and await child.wait() == -15
                stderr = await child.stderr.read()
                status = private_children[0]
                for _ in range(200):
                    try:
                        if status.read_text().rsplit(")", 1)[1].split()[0] == "Z":
                            break
                    except FileNotFoundError:
                        break
                    await asyncio.sleep(0.01)
                else:
                    pytest.fail("private SDK classifier still running after owner termination")
            else:
                child.stdin.close()
                trailing, stderr = await child.communicate()
                assert not trailing and child.returncode == 0
            assert b'"stage":"rust_configured_launcher_ready"' in stderr
            assert b'"stage":"rust_typed_stdio_ready"' not in stderr
    finally:
        if child.returncode is None:
            child.kill()
            await child.wait()
