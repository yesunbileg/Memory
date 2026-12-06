"""Official SDK proof for the reviewed local MCP service; disposable guest only."""

import argparse
import asyncio
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import time
from contextlib import closing
from pathlib import Path

from check_isolated_writer_dual_uid import (
    CLIENT_UID,
    INSTANCE,
    OTHER_INSTANCE,
    SERVICE_UID,
    credential,
    provision,
)

_SCOPE_ERROR = "isolated_local_scope_unavailable"
_CONFIG_ERROR = "ai-memory: invalid reviewed isolated MCP endpoint configuration."


def _launch(binary, endpoint, uid=SERVICE_UID, archive=INSTANCE):
    if binary.name == "ai-memory":
        return ["mcp"], {
            "AI_MEMORY_MCP_ISOLATED_ENDPOINT": str(endpoint),
            "AI_MEMORY_MCP_ISOLATED_SERVICE_UID": str(uid),
            "AI_MEMORY_MCP_ISOLATED_ARCHIVE_ID": archive,
            # Prove reviewed launch never reads a candidate default database.
            "AI_MEMORY_DB": str(endpoint.parent / "not-a-client-archive.sqlite"),
        }
    return _args(endpoint, uid, archive), {}


def _args(endpoint, uid=SERVICE_UID, archive=INSTANCE):
    return [
        "--isolated-socket",
        str(endpoint),
        "--isolated-service-uid",
        str(uid),
        "--isolated-archive-id",
        archive,
    ]


async def _client(binary, socket, filename, handoff):
    from mcp import ClientSession, StdioServerParameters
    from mcp.client.stdio import stdio_client

    assert os.geteuid() == CLIENT_UID
    try:
        os.close(os.open(filename, os.O_RDONLY))
    except PermissionError:
        pass
    else:
        raise AssertionError("SDK client obtained an archive handle")
    tools = ("memory_status", "memory_ask", "memory_ask_all_goals_requirements")
    args = ({}, {"question": "SYNTHETIC_QUESTION"}, {"topic": "SYNTHETIC_TOPIC"})

    async def tool_call(client, name, params):
        reply = await client.call_tool(name, params)
        payload = reply.structuredContent
        assert json.loads(reply.content[0].text) == payload
        assert reply.isError == ("error" in payload)
        assert "SYNTHETIC_" not in str(payload)
        assert str(socket) not in str(payload)
        assert INSTANCE not in str(payload)
        return payload

    launch_args, env = _launch(binary, socket)
    async with (
        asyncio.timeout(90),
        stdio_client(
            StdioServerParameters(command=str(binary), args=launch_args, env=env)
        ) as streams,
        ClientSession(*streams) as client,
    ):
        init = await client.initialize()
        assert init.serverInfo.name == "memory-rust-mcp"
        assert [entry.name for entry in (await client.list_tools()).tools] == list(tools)
        status = await tool_call(client, tools[0], args[0])
        assert status["notebook"] == {"configured": False, "connected": False}
        assert status["messages"] == 0
        assert status["sync_status"] == "no_sources"
        assert (await tool_call(client, tools[0], None)) == status
        assert (await tool_call(client, "SYNTHETIC_UNKNOWN_TOOL", {}))["error"][
            "code"
        ] == "unknown_tool"
        for name, params in zip(tools[1:], args[1:], strict=True):
            assert (await tool_call(client, name, params))["error"]["code"] == "not_configured"

        # Recheck a real writer-side SQLite commit inside this same native MCP
        # process, not a separate test process or retained startup snapshot.
        if binary.name == "ai-memory":
            (handoff / "revoke").touch()
            while not (handoff / "revoked").exists():
                await asyncio.sleep(0.025)
            assert (await tool_call(client, tools[0], None))["error"]["code"] == _SCOPE_ERROR
            # Envelope validation still works without accessing the service.
            assert (await tool_call(client, "SYNTHETIC_UNKNOWN_TOOL", {}))["error"][
                "code"
            ] == "unknown_tool"
            assert (await client.send_ping()).model_dump() == {"meta": None}
            (handoff / "restore").touch()
            while not (handoff / "restored").exists():
                await asyncio.sleep(0.025)
            assert (await tool_call(client, tools[0], {})) == status
        (handoff / "ready").touch()
        while not (handoff / "bound").exists():
            await asyncio.sleep(0.025)
        for name, params in zip(tools, args, strict=True):
            denied = await tool_call(client, name, params)
            assert set(denied) == {"error"} and denied["error"]["code"] == _SCOPE_ERROR
        (handoff / "checked").touch()
        while not (handoff / "unsupported").exists():
            await asyncio.sleep(0.025)
        for name, params in zip(tools, args, strict=True):
            denied = await tool_call(client, name, params)
            assert set(denied) == {"error"} and denied["error"]["code"] == _SCOPE_ERROR
        assert (await client.send_ping()).model_dump() == {"meta": None}
    print("DUAL_UID_MCP_SDK_PASS: all three tools, binding/mode changes fail closed", flush=True)


def _write_setting(filename, stage):
    assert os.geteuid() == SERVICE_UID
    with closing(sqlite3.connect(filename, timeout=15)) as db:
        if stage == "bound":
            db.execute("INSERT INTO settings VALUES('notebook_id', ?)", ('"fixture-bound"',))
        else:
            db.execute("DELETE FROM settings WHERE key='notebook_id'")
            db.execute("INSERT INTO settings VALUES('cold_archive_plan', ?)", ('{"held":true}',))
        db.commit()


def _before_input(mcp, args, env, caller, *, expected_status=1, expected_error=_SCOPE_ERROR):
    # A regular file's inherited open description shares its offset with the
    # child. No fallback or MCP parsing is allowed after preflight refusal.
    with tempfile.TemporaryFile() as incoming:
        incoming.write(b'{"jsonrpc":"2.0","id":1,"method":"ping"}\n')
        incoming.seek(0)
        refused = subprocess.run(
            [mcp, *args],
            env=os.environ | env,
            **credential(caller),
            stdin=incoming,
            capture_output=True,
            timeout=5,
        )
        assert incoming.tell() == 0
    assert refused.returncode == expected_status and refused.stdout == b"", refused
    assert refused.stderr == f"{expected_error}\n".encode(), refused


def run(writer, mcp, schema, parent):
    assert sys.platform == "linux" and os.geteuid() == 0
    assert all(path.is_absolute() for path in (writer, mcp, schema, parent))
    with tempfile.TemporaryDirectory(prefix="mcp-", dir=parent) as temporary:
        root = Path(temporary)
        root.chmod(0o755)
        archive, endpoint_home, handoff = root / "a", root / "e", root / "h"
        for path, uid, mode in (
            (archive, SERVICE_UID, 0o700),
            (endpoint_home, SERVICE_UID, 0o711),
            (handoff, CLIENT_UID, 0o700),
        ):
            path.mkdir()
            path.chmod(mode)
            os.chown(path, uid, uid)
        filename = archive / "archive.sqlite"
        provision(filename, schema)
        os.chown(filename, SERVICE_UID, SERVICE_UID)
        endpoint = endpoint_home / "w"

        def wait_for(path, proc):
            end = time.monotonic() + (15 if path == endpoint else 60)
            while not path.exists() or (
                path == endpoint and (path.stat().st_mode & 0o777) != 0o666
            ):
                assert proc.poll() is None and time.monotonic() < end, str(path)
                time.sleep(0.02)

        daemon = subprocess.Popen(
            [writer, "--preprovisioned", archive, endpoint, str(CLIENT_UID)],
            **credential(SERVICE_UID),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
        )
        harness = None
        try:
            wait_for(endpoint, daemon)
            for expected_uid, expected_archive, caller in (
                (SERVICE_UID, OTHER_INSTANCE, CLIENT_UID),
                (SERVICE_UID + 2, INSTANCE, CLIENT_UID),
                (SERVICE_UID, INSTANCE, SERVICE_UID + 2),
            ):
                args, env = _launch(mcp, endpoint, expected_uid, expected_archive)
                _before_input(mcp, args, env, caller)

            if mcp.name == "ai-memory":
                args, env = _launch(mcp, endpoint)
                incomplete = {key: value for key, value in env.items() if not key.endswith("ID")}
                _before_input(
                    mcp,
                    args,
                    incomplete,
                    CLIENT_UID,
                    expected_status=2,
                    expected_error=_CONFIG_ERROR,
                )
                _before_input(
                    mcp,
                    ["--db", "/not-a-fallback.sqlite", *args],
                    env,
                    CLIENT_UID,
                    expected_status=2,
                    expected_error=_CONFIG_ERROR,
                )
                args, missing = _launch(mcp, endpoint.with_name("missing"))
                _before_input(mcp, args, missing, CLIENT_UID)
            harness = subprocess.Popen(
                [sys.executable, __file__, "--client", mcp, endpoint, filename, handoff],
                **credential(CLIENT_UID),
            )
            if mcp.name == "ai-memory":
                wait_for(handoff / "revoke", harness)
                endpoint.chmod(0)
                (handoff / "revoked").touch()
                wait_for(handoff / "restore", harness)
                endpoint.chmod(0o666)
                (handoff / "restored").touch()
            for signal, stage in (("ready", "bound"), ("checked", "unsupported")):
                wait_for(handoff / signal, harness)
                subprocess.run(
                    [sys.executable, __file__, "--set", filename, stage],
                    **credential(SERVICE_UID),
                    timeout=30,
                    check=True,
                )
                (handoff / stage).touch()
            assert harness.wait(timeout=10) == 0
            args, env = _launch(mcp, endpoint)
            _before_input(mcp, args, env, CLIENT_UID)
            with closing(sqlite3.connect(filename.as_uri() + "?mode=ro", uri=True)) as db:
                assert db.execute("SELECT count(*) FROM messages").fetchone() == (0,)
            print("DUAL_UID_MCP_AUTH_PASS: foreign instance/UID and unsupported startup denied")
            if mcp.name == "ai-memory":
                print(
                    "DUAL_UID_BARE_MCP_PASS: enrolled launch, live revoke/restore and no stdin fallback"
                )
        finally:
            for process in (harness, daemon):
                if process is not None and process.poll() is None:
                    process.kill()
                    process.wait()


def main():
    if not __debug__:
        raise SystemExit("Use assertions in the disposable guest.")
    if sys.argv[1:2] == ["--client"]:
        asyncio.run(_client(*map(Path, sys.argv[2:])))
        return
    if sys.argv[1:2] == ["--set"]:
        _write_setting(Path(sys.argv[2]), sys.argv[3])
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--writer", type=Path, required=True)
    parser.add_argument("--mcp-bin", type=Path, required=True)
    parser.add_argument("--schema", type=Path, required=True)
    parser.add_argument("--work-parent", type=Path, required=True)
    parser.add_argument("--disposable-guest", action="store_true", required=True)
    args = parser.parse_args()
    run(args.writer, args.mcp_bin, args.schema, args.work_parent)


if __name__ == "__main__":
    main()
