"""Compare installed SDK behavior through the delegated native MCP transport."""

import asyncio
import os
import sys
from pathlib import Path

import pytest
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.types import LATEST_PROTOCOL_VERSION
from test_rust_mcp_gateway import rust_bin

from ai_memory.store import Store


def _stream_args(python, binary, path, *, mode="normal"):
    # Run the actual wheel CLI with its internal gate enabled for this test;
    # the production entrypoint intentionally does not activate the prototype.
    setting = "native_typed_transport" if mode.startswith("typed") else "native_stream"
    hook = (
        "import functools, sys; from pathlib import Path; "
        "from ai_memory import gateway, rust_mcp_stream; from ai_memory.entrypoint import main; "
        f"gateway.stdio_main=functools.partial(gateway.stdio_main,{setting}=True); "
    )
    if mode.endswith("missing"):
        hook += "rust_mcp_stream.bundled_helper=lambda _:None; "
    elif mode.endswith("broken"):
        hook += f"rust_mcp_stream.bundled_helper=lambda _:Path({str(binary)!r}); "
    elif "AI_MEMORY_RUST_MCP_WHEEL_PYTHON" not in os.environ:
        hook += f"rust_mcp_stream.bundled_helper=lambda _:Path({str(binary)!r}); "
    return [python, "-I", "-c", hook + "main(sys.argv[1:])", "--db", path, "mcp"]


@pytest.mark.skipif(
    LATEST_PROTOCOL_VERSION != "2025-11-25", reason="unqualified protocol is passed through"
)
async def test_relay_lists_natively_and_keeps_live_binding_on_canonical_sdk(tmp_path):
    python = Path(os.environ.get("AI_MEMORY_RUST_MCP_WHEEL_PYTHON", sys.executable)).absolute()
    binary = rust_bin()
    path = tmp_path / "live.sqlite"
    with Store(path):
        pass
    log = tmp_path / "stderr"
    params = StdioServerParameters(
        command=binary,
        args=["--stdio-relay-v1", str(python), str(path)],
        env={"AI_MEMORY_TRACE": "1"},
    )

    with log.open("w+", encoding="utf-8") as stderr:
        async with asyncio.timeout(15), stdio_client(params, errlog=stderr) as streams:
            async with ClientSession(*streams) as client:
                init = await client.initialize()
                assert init.serverInfo.name == "AI Memory"
                assert init.protocolVersion == LATEST_PROTOCOL_VERSION
                first = await client.list_tools()
                second = await client.list_tools()
                assert first == second
                assert [tool.name for tool in first.tools] == [
                    "memory_status",
                    "memory_ask",
                    "memory_ask_all_goals_requirements",
                ]
                assert (await client.send_ping()).model_dump() == {"meta": None}
                arguments = {"question": "SYNTHETIC_LOCAL_ONLY"}
                offline = await client.call_tool("memory_ask", arguments)
                assert offline.structuredContent["error"]["code"] == "not_configured"

                with Store(path) as writer:
                    writer.set_setting("notebook_id", "synthetic-fixture-binding")
                # With no verified archive sources, neither branch can contact
                # a remote provider. The reply must no longer be offline.
                bound = await client.call_tool("memory_ask", arguments)
                assert bound.structuredContent["error"]["code"] == "no_synced_sources"
                with Store(path) as writer:
                    writer.connection.execute("DELETE FROM settings WHERE key = 'notebook_id'")
                    writer.connection.commit()
                after = await client.call_tool("memory_ask", arguments)
                assert after.structuredContent == offline.structuredContent
                invalid = await client.call_tool("memory_ask", {"question": []})
                assert invalid.structuredContent["error"]["code"] == "invalid_question"

        stderr.seek(0)
        logs = stderr.read()
    assert logs.count('"stage":"rust_stdio_tools_list"') == 1
    assert "SYNTHETIC_LOCAL_ONLY" not in logs
    assert "synthetic-fixture-binding" not in logs


@pytest.mark.skipif(LATEST_PROTOCOL_VERSION != "2025-11-25", reason="unqualified SDK")
@pytest.mark.parametrize(
    "wide_metadata", [0, 128, 1200], ids=["ordinary", "wide-metadata", "beyond-f64"]
)
async def test_official_sdk_unbound_session_can_bind_unbind_and_reuse_stdin(
    tmp_path, wide_metadata
):
    from mcp import types
    from test_gateway import decode, seed_archive

    wheel_python = os.environ.get("AI_MEMORY_RUST_MCP_WHEEL_PYTHON")
    python = Path(wheel_python or sys.executable).absolute()
    binary = rust_bin()
    snapshots = []
    for typed in (False, True):
        archive = tmp_path / f"lifecycle-{typed}.sqlite"
        cid, _, _ = seed_archive(archive)

        def simulate_external_unbinding(path):
            # A synthetic mutation from another owner exercises fail-closed
            # behavior; the application itself disallows replacing a binding
            # while an archive has source receipts.
            with Store(path) as writer:
                writer.connection.execute("DELETE FROM settings WHERE key = 'notebook_id'")
                writer.connection.commit()

        simulate_external_unbinding(archive)
        calls = tmp_path / f"provider-calls-{typed}"
        quote = f"### {cid} · 0002 · Assistant · 2026-11-10T10:01:00Z"
        bootstrap = f"""
import functools,sys
from pathlib import Path
from ai_memory import gateway, rust_mcp_stream
from ai_memory.entrypoint import main
class FakeProvider:
    def __init__(self, binding, *other):
        assert binding == "test-notebook"
    async def list_sources(self):
        return [{{"id":"owned-source","ready":True}},{{"id":"not-owned","ready":True}}]
    async def ask(self, question, source_ids):
        assert source_ids == ["owned-source"]
        with Path({str(calls)!r}).open("a") as evidence:
            evidence.write("one permitted provider call\\n")
        return {{"answer":"Synthetic bound result","references":[
            {{"source_id":"owned-source","cited_text":{quote!r}}}
        ]}}
    async def close(self):
        pass
gateway.NotebookLMAdapter=FakeProvider
"""
        if typed:
            bootstrap += (
                "gateway.stdio_main=functools.partial(gateway.stdio_main,"
                "native_typed_transport=True)\n"
            )
            if not wheel_python:
                bootstrap += f"rust_mcp_stream.bundled_helper=lambda _:Path({binary!r})\n"
        bootstrap += "raise SystemExit(main(sys.argv[1:]))\n"
        launch = StdioServerParameters(
            command=str(python),
            args=["-I", "-c", bootstrap, "--db", str(archive), "mcp"],
            env={"AI_MEMORY_TRACE": "1"},
        )
        with (tmp_path / f"trace-{typed}").open("w+") as log:
            async with (
                asyncio.timeout(20),
                stdio_client(launch, errlog=log) as streams,
                ClientSession(*streams) as session,
            ):
                init = await session.initialize()
                tools = await session.list_tools()
                args = {"question": "A synthetic private question."}
                offline = decode(await session.call_tool("memory_ask", args))
                assert offline["error"]["code"] == "not_configured"
                invalid = decode(await session.call_tool("memory_ask", {"question": []}))
                assert invalid["error"]["code"] == "invalid_question"
                assert not decode(await session.call_tool("memory_status"))["notebook"][
                    "configured"
                ]
                assert not calls.exists()

                with Store(archive) as writer:
                    writer.set_setting("notebook_id", "test-notebook")
                if wide_metadata:
                    params = types.CallToolRequestParams.model_validate(
                        {
                            "name": "memory_ask",
                            "arguments": args,
                            "_meta": {"progressToken": 2**wide_metadata},
                            "task": {
                                "ttl": 2**100 if wide_metadata == 128 else -(2**wide_metadata)
                            },
                        }
                    )
                    response = await session.send_request(
                        types.ClientRequest(types.CallToolRequest(params=params)),
                        types.CallToolResult,
                    )
                else:
                    response = await session.call_tool("memory_ask", args)
                bound = decode(response)
                assert bound["answer"] == "Synthetic bound result"
                assert len(bound["sources"]) == 1
                assert bound["sources"][0]["message_ids"]
                status = decode(await session.call_tool("memory_status"))
                assert status["notebook"]["connected"]

                simulate_external_unbinding(archive)
                after = decode(await session.call_tool("memory_ask", args))
                assert after["error"]["code"] == "not_configured"
                assert not decode(await session.call_tool("memory_status"))["notebook"][
                    "configured"
                ]
                assert await session.list_tools() == tools
                assert (await session.send_ping()).model_dump() == {"meta": None}
                assert calls.read_text().splitlines() == ["one permitted provider call"]
                snapshots.append((init, tools, invalid, offline, bound, after))
            log.seek(0)
            trace = log.read()
            assert ('"stage":"rust_typed_stdio_ready"' in trace) == typed
            assert "A synthetic private question." not in trace
    assert snapshots[0] == snapshots[1]


@pytest.mark.skipif(LATEST_PROTOCOL_VERSION != "2025-11-25", reason="unqualified SDK")
async def test_installed_sdk_lists_opaque_pages_with_wide_control_metadata(tmp_path):
    from mcp import types

    python = Path(os.environ.get("AI_MEMORY_RUST_MCP_WHEEL_PYTHON", sys.executable)).absolute()
    archive = tmp_path / "paging.sqlite"
    with Store(archive):
        pass
    expected = None
    for mode in ("normal", "typed"):
        if mode == "normal":
            launch = [
                str(python),
                "-I",
                "-c",
                "import sys; from ai_memory.entrypoint import main; raise SystemExit(main(sys.argv[1:]))",
                "--db",
                str(archive),
                "mcp",
            ]
        else:
            launch = _stream_args(str(python), rust_bin(), str(archive), mode=mode)
        params = StdioServerParameters(
            command=launch[0], args=launch[1:], env={"AI_MEMORY_TRACE": "1"}
        )
        with (tmp_path / f"page-{mode}.log").open("w+") as logs:
            async with (
                asyncio.timeout(15),
                stdio_client(params, errlog=logs) as streams,
                ClientSession(*streams) as session,
            ):
                assert (await session.send_ping()).model_dump() == {"meta": None}
                init = await session.initialize()
                first = await session.list_tools()
                for token in (2**128, -(10**350), "synthetic-opaque-progress"):
                    params = types.PaginatedRequestParams.model_validate(
                        {
                            "cursor": "SYNTHETIC_CURSOR · Монгол 🐧",
                            "_meta": {"progressToken": token},
                            "task": {"ttl": 2**100},
                        }
                    )
                    page = await session.list_tools(params=params)
                    assert page == first and page.nextCursor is None
                    pong = await session.send_request(
                        types.ClientRequest(types.PingRequest(params=params)),
                        types.EmptyResult,
                    )
                    assert pong.model_dump() == {"meta": None}
                if expected is None:
                    expected = init, first
                else:
                    assert expected == (init, first)
            logs.seek(0)
            trace = logs.read()
            assert ('"stage":"rust_typed_stdio_ready"' in trace) == (mode == "typed")
            assert "SYNTHETIC_CURSOR" not in trace


async def test_typed_paging_control_errors_match_direct_raw_sdk(tmp_path):
    import json

    python = Path(os.environ.get("AI_MEMORY_RUST_MCP_WHEEL_PYTHON", sys.executable)).absolute()
    archive = tmp_path / "raw-pages.sqlite"
    with Store(archive):
        pass
    binary = rust_bin()
    cases = (
        b'{"cursor":"opaque","_meta":{"progressToken":12.0}}',
        b'{"cursor":"opaque","_meta":{"progressToken":true}}',
        b'{"cursor":"opaque","_meta":{"progressToken":1e18}}',
        b'{"cursor":"opaque","_meta":{"progressToken":12.5}}',
        b'{"cursor":"opaque","_meta":{"progressToken":1e20}}',
        b'{"cursor":8}',
        b'{"task":{"ttl":12.0}}',
        b'{"task":{}}',
        b'{"_meta":"SYNTHETIC_DIAGNOSTIC"}',
    )
    all_replies = []
    for mode in ("normal", "typed"):
        if mode == "normal":
            args = [
                str(python),
                "-I",
                "-c",
                "import sys; from ai_memory.entrypoint import main; raise SystemExit(main(sys.argv[1:]))",
                "--db",
                str(archive),
                "mcp",
            ]
        else:
            args = _stream_args(str(python), binary, str(archive), mode=mode)
        child = await asyncio.create_subprocess_exec(
            *args,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        try:
            async with asyncio.timeout(15):
                child.stdin.write(
                    b'{"jsonrpc":"2.0","id":0,"method":"initialize","params":{'
                    b'"protocolVersion":"2025-11-25","capabilities":{},'
                    b'"clientInfo":{"name":"synthetic","version":"1"}}}\n'
                )
                await child.stdin.drain()
                assert json.loads(await child.stdout.readline())["id"] == 0
                replies = []
                for id_, packet in enumerate(cases, 1):
                    child.stdin.write(
                        b'{"jsonrpc":"2.0","id":%d,"method":"tools/list","params":' % id_
                        + packet
                        + b"}\n"
                    )
                    await child.stdin.drain()
                    reply = json.loads(await child.stdout.readline())
                    assert reply["id"] == id_
                    replies.append(reply)
                all_replies.append(replies)
                child.stdin.close()
                stdout, stderr = await child.communicate()
                assert not stdout and b"SYNTHETIC_DIAGNOSTIC" not in stderr
                assert child.returncode == 0
        finally:
            if child.returncode is None:
                child.kill()
                await child.wait()
    assert all_replies[0] == all_replies[1]
    assert [reply.get("error", {}).get("code") for reply in all_replies[0]] == [
        None,
        None,
        None,
        -32602,
        -32602,
        -32602,
        -32602,
        None,
        -32602,
    ]


@pytest.mark.parametrize("protocol", ["2025-06-18", "2025-11-25"])
@pytest.mark.parametrize(
    "mode", ["relay", "stream", "typed", "missing", "broken", "typed-missing", "typed-broken"]
)
async def test_relay_preserves_sdk_protocol_errors_and_notifications(tmp_path, protocol, mode):
    import json

    python = Path(os.environ.get("AI_MEMORY_RUST_MCP_WHEEL_PYTHON", sys.executable)).absolute()
    path = tmp_path / "live.sqlite"
    with Store(path):
        pass
    binary = rust_bin()
    fixture = [
        {
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": protocol,
                "capabilities": {},
                "clientInfo": {"name": "differential test", "version": "1"},
            },
        },
        {"method": "notifications/initialized"},
        {"id": 2, "method": "tools/list"},
        {"id": 3, "method": "tools/list", "params": {}},
        {"method": "notifications/cancelled", "params": {"requestId": 900, "reason": "test"}},
        {"id": 4, "method": "ping"},
        {"id": 5, "method": "nonexistent/method"},
        {
            "id": 6,
            "method": "tools/call",
            "params": {"name": "memory_ask", "arguments": {"question": ""}},
        },
    ]

    async def replay(args):
        env = {**os.environ, "AI_MEMORY_TRACE": "1"}
        child = await asyncio.create_subprocess_exec(
            *args,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            env=env,
        )
        results = []
        try:
            async with asyncio.timeout(12):
                for request in fixture:
                    child.stdin.write((json.dumps({"jsonrpc": "2.0", **request}) + "\n").encode())
                    await child.stdin.drain()
                    if "id" in request:
                        frame = json.loads(await child.stdout.readline())
                        assert frame["id"] == request["id"]
                        results.append(frame)
                child.stdin.close()
                unread, log = await child.communicate()
                assert not unread and child.returncode == 0
                return results, log
        finally:
            if child.returncode is None:
                child.kill()
                await child.wait()

    canonical, _ = await replay([python, "-I", "-m", "ai_memory", "--db", path, "mcp"])
    if mode == "relay":
        command = [binary, "--stdio-relay-v1", python, path]
    elif mode.endswith("broken"):
        stub = tmp_path / "bad-handshake"
        wrong = b"memory-mcp-typed-v1\n" if mode.startswith("typed") else b"broken version\n"
        stub.write_text(
            f"#!{python}\nimport socket, sys\n"
            "client=socket.socket(fileno=2);"
            f"client.sendall({wrong!r})\n"
        )
        stub.chmod(0o700)
        command = _stream_args(python, stub, path, mode=mode)
    else:
        command = _stream_args(python, binary, path, mode=mode)
    delegated, logs = await replay(command)
    assert delegated == canonical
    expected = int(protocol == "2025-11-25" and mode in ("relay", "stream"))
    assert logs.count(b'"stage":"rust_stdio_tools_list"') == expected
    assert logs.count(b'"stage":"rust_typed_stdio_ready"') == int(mode == "typed")


@pytest.mark.parametrize("stream", ["direct", "stream", "typed"])
async def test_direct_and_stream_cancel_real_sdk_call_and_recover_after_bad_frame(tmp_path, stream):
    import json

    from test_gateway import seed_archive

    python = Path(os.environ.get("AI_MEMORY_RUST_MCP_WHEEL_PYTHON", sys.executable)).absolute()
    binary = rust_bin()
    db = tmp_path / "bound.sqlite"
    seed_archive(db, decision="Synthetic archive message.")
    marker = tmp_path / "fake-provider"
    request_id = 18446744073709551616
    bootstrap = f"""
import asyncio, functools, sys
from pathlib import Path
from ai_memory import gateway, rust_mcp_stream
from ai_memory.entrypoint import main
class FakeProvider:
    def __init__(self, *args):
        self.marker = Path({str(marker)!r})
    async def list_sources(self):
        return [{{"id":"owned-source","ready":True}}]
    async def ask(self, question, source_ids=None):
        assert source_ids == ["owned-source"]
        if question == "Synthetic hold":
            self.marker.with_suffix(".start").touch()
            try:
                await asyncio.Future()
            finally:
                self.marker.with_suffix(".cancelled").touch()
        if question == "Synthetic binding race":
            self.marker.with_suffix(".binding").touch()
            while not self.marker.with_suffix(".release").exists():
                await asyncio.sleep(0.01)
        return {{"answer":"synthetic result","references":[{{"source_id":"owned-source"}}]}}
    async def close(self):
        pass
gateway.NotebookLMAdapter=FakeProvider
"""
    if stream != "direct":
        setting = "native_typed_transport" if stream == "typed" else "native_stream"
        bootstrap += f"gateway.stdio_main=functools.partial(gateway.stdio_main,{setting}=True)\n"
        if "AI_MEMORY_RUST_MCP_WHEEL_PYTHON" not in os.environ:
            bootstrap += f"rust_mcp_stream.bundled_helper=lambda _:Path({binary!r})\n"
    bootstrap += "main(sys.argv[1:])\n"
    child = await asyncio.create_subprocess_exec(
        python,
        "-I",
        "-c",
        bootstrap,
        "--db",
        db,
        "mcp",
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
        env={**os.environ, "AI_MEMORY_TRACE": "1"},
    )

    async def send(payload):
        wire = (
            payload
            if isinstance(payload, bytes)
            else json.dumps({"jsonrpc": "2.0", **payload}).encode()
        )
        child.stdin.write(wire + b"\n")
        await child.stdin.drain()

    async def receive():
        return json.loads(await child.stdout.readline())

    try:
        async with asyncio.timeout(12):
            await send(
                {
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "clientInfo": {"name": "fake provider client", "version": "1"},
                    },
                }
            )
            assert (await receive())["id"] == 1
            await send({"method": "notifications/initialized"})
            for id_ in (2, 3):
                await send({"id": id_, "method": "tools/list"})
                assert len((await receive())["result"]["tools"]) == 3

            # First ping qualifies its SDK behavior before Rust can serve it.
            for id_ in (4, 5):
                await send({"id": id_, "method": "ping"})
                assert (await receive())["result"] == {}

            await send(
                {
                    "id": request_id,
                    "method": "tools/call",
                    "params": {"name": "memory_ask", "arguments": {"question": "Synthetic hold"}},
                }
            )
            while not marker.with_suffix(".start").exists():
                await asyncio.sleep(0.01)
            if stream == "typed":
                await send(
                    {
                        "id": "overlength",
                        "method": "ping",
                        "params": {"_meta": {"padding": "x" * (4 * 1024 * 1024)}},
                    }
                )
                notice = await receive()
                assert notice["method"] == "notifications/message"
                await send({"id": "healthy-while-held", "method": "ping"})
                assert (await receive())["id"] == "healthy-while-held"
                assert not marker.with_suffix(".cancelled").exists()
            await send(
                {"method": "notifications/cancelled", "params": {"requestId": str(request_id)}}
            )
            await send(
                {"method": "notifications/cancelled", "params": {"requestId": float(request_id)}}
            )
            await send({"id": "not-cancelled", "method": "ping"})
            assert (await receive())["id"] == "not-cancelled"
            assert not marker.with_suffix(".cancelled").exists()
            await send(
                {
                    "method": "notifications/cancelled",
                    "params": {"requestId": request_id, "reason": "test"},
                }
            )
            assert await receive() == {
                "jsonrpc": "2.0",
                "id": request_id,
                "error": {"code": 0, "message": "Request cancelled"},
            }
            assert marker.with_suffix(".cancelled").exists()

            await send(b"{bad-json")
            assert await receive() == {
                "method": "notifications/message",
                "params": {
                    "level": "error",
                    "logger": "mcp.server.exception_handler",
                    "data": "Internal Server Error",
                },
                "jsonrpc": "2.0",
            }
            await send({"id": 7, "method": "ping"})
            assert (await receive())["result"] == {}
            await send(
                {
                    "id": 8,
                    "method": "tools/call",
                    "params": {
                        "name": "memory_ask",
                        "arguments": {"question": "Synthetic recovery"},
                    },
                }
            )
            assert (await receive())["result"]["structuredContent"]["answer"] == "synthetic result"
            await send(
                {
                    "id": "race-while-reading",
                    "method": "tools/call",
                    "params": {
                        "name": "memory_ask",
                        "arguments": {"question": "Synthetic binding race"},
                    },
                }
            )
            while not marker.with_suffix(".binding").exists():
                await asyncio.sleep(0.01)
            with Store(db) as writer:
                writer.set_setting(
                    "notebook_identity", {"account": "synthetic", "checked_at": "2026-12-06"}
                )
            marker.with_suffix(".release").touch()
            raced = await receive()
            assert raced["id"] == "race-while-reading"
            raced_payload = raced["result"]["structuredContent"]
            assert raced_payload["error"]["code"] == "unverified_sources"
            assert "answer" not in raced_payload and "sources" not in raced_payload
            with Store(db) as writer:
                writer.connection.execute("DELETE FROM settings WHERE key='notebook_id'")
                writer.connection.commit()
            await send(
                {
                    "id": 9,
                    "method": "tools/call",
                    "params": {
                        "name": "memory_ask",
                        "arguments": {"question": "Synthetic after rebind"},
                    },
                }
            )
            after = (await receive())["result"]["structuredContent"]
            assert after["error"]["code"] == "not_configured"
            child.stdin.close()
            remaining, log = await child.communicate()
            assert not remaining and child.returncode == 0
    finally:
        if child.returncode is None:
            child.kill()
            await child.wait()
    assert log.count(b'"stage":"rust_stdio_tools_list"') == int(stream == "stream")
    assert log.count(b'"stage":"rust_stdio_ping"') == int(stream == "stream")
    assert log.count(b'"stage":"rust_typed_stdio_ready"') == int(stream == "typed")
    assert b"Synthetic hold" not in log


async def test_nonblocking_socket_matches_sdk_fragmented_text_and_lengths():
    import io
    import socket

    from ai_memory.rust_mcp_stream import _SdkSocket

    chunks = [b"a\r", b"\nb\rC", b"\n\xf0\x9f", b"\x98\x80\xff\n", b"x" * (2**17), b"\r"]
    expected = list(
        io.TextIOWrapper(io.BytesIO(b"".join(chunks)), encoding="utf-8", errors="replace")
    )
    receiver, sender = socket.socketpair()
    with receiver, sender:
        receiver.setblocking(False)
        sender.setblocking(False)
        stream = _SdkSocket(receiver)
        loop = asyncio.get_running_loop()

        async def send_fragments():
            for chunk in chunks:
                await loop.sock_sendall(sender, chunk)
                await asyncio.sleep(0)
            sender.shutdown(socket.SHUT_WR)

        writer = asyncio.create_task(send_fragments())
        assert [line async for line in stream] == expected
        await writer
        await stream.write("out 😀\n")
        await stream.flush()
        assert await loop.sock_recv(sender, 8192) == "out 😀\n".encode()


async def test_typed_chunk_stays_bounded_after_socket_backpressure():
    import socket

    from ai_memory.rust_mcp_typed import _RESULT_CHUNK, _Channel, _LargeReply

    rx, tx = socket.socketpair()
    with rx, tx:
        rx.setblocking(False)
        tx.setblocking(False)
        tx.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
        payload = b"x" * _RESULT_CHUNK
        untouched = b"unpublished" * 15000
        stream = _LargeReply(7, payload + untouched)
        channel = _Channel(tx)
        expected = channel.encode({"token": 7, "result_chunk": len(payload)}) + payload
        task = asyncio.create_task(channel.write_chunk(stream))
        await asyncio.sleep(0)
        assert not task.done()
        # A cancellation can drop all unstarted bytes while this one chunk
        # is partially on the socket. Its frame still must finish exactly.
        stream.data = None
        async with asyncio.timeout(5):
            output = bytearray()
            while len(output) < len(expected):
                output += await channel.loop.sock_recv(rx, 8192)
            assert await task
        assert output == expected
        assert stream.offset == len(payload)
        assert not await channel.write_chunk(stream)


async def test_typed_sdk_cold_start_and_all_unimplemented_request_envelopes(tmp_path):
    """Direct installed SDK is the oracle for method recognition and validation."""
    import json

    python = Path(os.environ.get("AI_MEMORY_RUST_MCP_WHEEL_PYTHON", sys.executable)).absolute()
    path = tmp_path / "fixture.sqlite"
    with Store(path):
        pass
    init = {
        "method": "initialize",
        "params": {
            "protocolVersion": "2099-01-01",
            "capabilities": {},
            "clientInfo": {"name": "Synthetic client", "version": "1"},
        },
    }
    unsupported = {
        "completion/complete": {
            "ref": {"type": "ref/prompt", "name": "synthetic"},
            "argument": {"name": "item", "value": "x"},
        },
        "logging/setLevel": {"level": "warning"},
        "prompts/get": {"name": "synthetic", "arguments": {"key": "value"}},
        "prompts/list": None,
        "resources/list": None,
        "resources/templates/list": {"cursor": "opaque"},
        "resources/read": {"uri": "fixture://synthetic"},
        "resources/subscribe": {"uri": "fixture://synthetic"},
        "resources/unsubscribe": {"uri": "fixture://synthetic"},
        "tasks/get": {"taskId": "opaque"},
        "tasks/result": {"taskId": "opaque"},
        "tasks/list": None,
        "tasks/cancel": {"taskId": "opaque"},
    }
    fixture = [
        ({"id": "early-ping", "method": "ping"},),
        ({"id": "early-list", "method": "tools/list"},),
        ({"id": "early-resources", "method": "resources/list"},),
        ({"id": "wrong-envelope", "method": "ping", "params": 3},),
        ({"id": "hello", **init},),
        (
            {"method": "notifications/initialized"},
            {"method": "notifications/nonexistent", "params": {"anything": True}},
            {"method": "notifications/cancelled", "params": {"requestId": "nobody"}},
            {
                "method": "notifications/cancelled",
                "params": {"requestId": {"SYNTHETIC_DO_NOT_ECHO": True}},
            },
            {"id": None, "method": "ping"},
            {"id": "after-notifications", "method": "ping"},
        ),
        ({"id": "bad-cursor", "method": "tools/list", "params": {"cursor": 5}},),
        (
            {
                "id": "task-metadata",
                "method": "tools/call",
                "params": {"name": "memory_ask", "arguments": {}, "task": {}},
            },
        ),
        (
            {
                "id": "malformed-task-metadata",
                "method": "tools/call",
                "params": {"name": "memory_ask", "arguments": {}, "task": {"ttl": "bad"}},
            },
        ),
        ({"id": "unknown-method", "method": "unknown/method"},),
        ({"id": "repeat-init", **init},),
    ]
    for method, params in unsupported.items():
        fixture.append(({"id": method, "method": method, "params": params},))
        bad = {"_meta": ["SYNTHETIC_DO_NOT_ECHO"], **(params or {})}
        fixture.append(({"id": f"invalid-{method}", "method": method, "params": bad},))
        if method in ("resources/list", "resources/templates/list", "prompts/list"):
            fixture.append(
                (
                    {
                        "id": f"wide-{method}",
                        "method": method,
                        "params": {
                            "cursor": "synthetic",
                            "_meta": {"progressToken": 2**1200},
                            "task": {"ttl": -(2**1200)},
                        },
                    },
                )
            )
            fixture.append(
                ({"id": f"bad-cursor-{method}", "method": method, "params": {"cursor": 5}},)
            )

    async def replay(args):
        child = await asyncio.create_subprocess_exec(
            *args,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            env={**os.environ, "AI_MEMORY_TRACE": "1"},
        )
        results = []
        try:
            async with asyncio.timeout(20):
                for batch in fixture:
                    for packet in batch:
                        wire = json.dumps({"jsonrpc": "2.0", **packet})
                        child.stdin.write(wire.encode() + b"\n")
                    await child.stdin.drain()
                    results.append(json.loads(await child.stdout.readline()))
                child.stdin.close()
                unread, log = await child.communicate()
                assert not unread and child.returncode == 0
                return results, log
        finally:
            if child.returncode is None:
                child.kill()
                await child.wait()

    direct, direct_log = await replay([python, "-I", "-m", "ai_memory", "--db", path, "mcp"])
    assert b"SYNTHETIC_DO_NOT_ECHO" not in direct_log
    assert b"MCP SDK diagnostic withheld." in direct_log
    typed, log = await replay(_stream_args(python, rust_bin(), path, mode="typed"))
    assert typed == direct
    assert b"SYNTHETIC_DO_NOT_ECHO" not in log
    indexed = {packet.get("id"): packet for packet in direct}
    for method in unsupported:
        assert indexed[method]["error"]["code"] == -32601
        assert indexed[f"invalid-{method}"]["error"]["code"] == -32602
    assert b'"stage":"rust_typed_stdio_ready"' in log


def test_private_sdk_redacts_mcp_session_root_only_and_only_in_scope(caplog):
    import logging

    from ai_memory.notebook import _private_sdk_logging

    session_source = compile(
        "logging.warning('synthetic SDK root diagnostic')",
        "/fixture/mcp/shared/session.py",
        "exec",
    )
    unrelated_source = compile(
        "logging.warning('synthetic unrelated root diagnostic')",
        "/fixture/another/session.py",
        "exec",
    )
    with _private_sdk_logging():
        exec(session_source, {"logging": logging})
        exec(unrelated_source, {"logging": logging})
    exec(session_source, {"logging": logging})
    assert caplog.messages == [
        "MCP SDK diagnostic withheld.",
        "synthetic unrelated root diagnostic",
        "synthetic SDK root diagnostic",
    ]


@pytest.mark.parametrize("typed", [False, True])
async def test_typed_oversized_frame_is_discarded_and_healthy_messages_still_run(tmp_path, typed):
    """The candidate's frame limit is deliberately not the normal SDK contract."""
    import json
    from contextlib import suppress

    python = Path(os.environ.get("AI_MEMORY_RUST_MCP_WHEEL_PYTHON", sys.executable)).absolute()
    path = tmp_path / "absent.sqlite"
    argv = [python, "-I", "-m", "ai_memory", "--db", path, "mcp"]
    if typed:
        argv = _stream_args(python, rust_bin(), path, mode="typed")
    child = await asyncio.create_subprocess_exec(
        *argv,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
        env={**os.environ, "AI_MEMORY_TRACE": "1"},
    )
    line = {
        "jsonrpc": "2.0",
        "id": 1,
        "method": "ping",
        "params": {"_meta": {"padding": "x" * (4 * 1024 * 1024)}},
    }
    try:
        async with asyncio.timeout(12):
            child.stdin.write(json.dumps(line).encode() + b"\n")
            with suppress(BrokenPipeError, ConnectionResetError):
                await child.stdin.drain()
            response = json.loads(await child.stdout.readline())
            if typed:
                assert response["method"] == "notifications/message"
                assert response["params"]["data"] == "Internal Server Error"
                child.stdin.write(b'{"jsonrpc":"2.0","id":2,"method":"ping"}\n')
                await child.stdin.drain()
                assert json.loads(await child.stdout.readline()) == {
                    "jsonrpc": "2.0",
                    "id": 2,
                    "result": {},
                }
            else:
                assert response == {"jsonrpc": "2.0", "id": 1, "result": {}}
            child.stdin.close()
            remaining, stderr = await child.communicate()
            assert not remaining
            assert (b'"stage":"rust_typed_stdio_ready"' in stderr) == typed
            assert not path.exists()
    finally:
        if child.returncode is None:
            child.kill()
            await child.wait()


def _large_fixture_params(tmp_path, archive, typed, *, pause=False):
    python = Path(os.environ.get("AI_MEMORY_RUST_MCP_WHEEL_PYTHON", sys.executable)).absolute()
    bootstrap = r"""
import asyncio,functools,sys
from pathlib import Path
from ai_memory import gateway, rust_mcp_stream, rust_mcp_typed
from ai_memory.entrypoint import main
class FakeProvider:
    def __init__(self,*args): pass
    async def list_sources(self): return [{"id":"owned-source","ready":True}]
    async def ask(self,question,source_ids):
        assert source_ids == ["owned-source"]
        if question == "Synthetic large response":
            answer = "Synthetic streamed Unicode \n Монгол 🐧 " * 110000
        elif question == "Synthetic exceeds limit":
            answer = "SYNTHETIC_UNEXPOSED_SENTINEL" * 340000
        else:
            answer = "Synthetic small result: Монгол 🐧"
        return {"answer":answer,"references":[{"source_id":"owned-source"}]}
    async def close(self): pass
gateway.NotebookLMAdapter=FakeProvider
"""
    if pause:
        bootstrap += f"""
first_chunk = Path({str(tmp_path / "first-chunk")!r})
finish = Path({str(tmp_path / "continue-stream")!r})
original_write = rust_mcp_typed._Channel.write_chunk
async def pause_after_chunk(self, stream):
    sent = await original_write(self, stream)
    if sent and not first_chunk.exists():
        first_chunk.touch()
        while not finish.exists():
            await asyncio.sleep(.005)
    return sent
rust_mcp_typed._Channel.write_chunk=pause_after_chunk
"""
    bootstrap += f"gateway.stdio_main=functools.partial(gateway.stdio_main,native_typed_transport={typed!r})\n"
    if typed and "AI_MEMORY_RUST_MCP_WHEEL_PYTHON" not in os.environ:
        bootstrap += f"rust_mcp_stream.bundled_helper=lambda _:Path({rust_bin()!r})\n"
    bootstrap += "raise SystemExit(main(sys.argv[1:]))\n"
    return StdioServerParameters(
        command=str(python),
        args=["-I", "-c", bootstrap, "--db", str(archive), "mcp"],
        env={"AI_MEMORY_TRACE": "1"},
    )


async def test_installed_sdk_streams_large_results_with_direct_parity(tmp_path):
    import hashlib
    import json

    from test_gateway import seed_archive

    archive = tmp_path / "synthetic.sqlite"
    seed_archive(archive)
    expected = ("Synthetic streamed Unicode \n Монгол 🐧 " * 110000).encode()
    observed = {}
    for typed in (False, True):
        log_path = tmp_path / f"sdk-traces-{typed}"
        with log_path.open("w+") as log:
            async with (
                asyncio.timeout(25),
                stdio_client(
                    _large_fixture_params(tmp_path, archive, typed), errlog=log
                ) as streams,
                ClientSession(*streams) as session,
            ):
                await session.initialize()
                large, small, ping = await asyncio.gather(
                    session.call_tool("memory_ask", {"question": "Synthetic large response"}),
                    session.call_tool("memory_ask", {"question": "Synthetic small response"}),
                    session.send_ping(),
                )
                assert not large.isError
                assert hashlib.sha256(large.structuredContent["answer"].encode()).digest() == (
                    hashlib.sha256(expected).digest()
                )
                assert json.loads(large.content[0].text) == large.structuredContent
                observed[typed] = large
                assert small.structuredContent["answer"] == "Synthetic small result: Монгол 🐧"
                assert ping.model_dump() == {"meta": None}
                if typed:
                    rejected = await session.call_tool(
                        "memory_ask", {"question": "Synthetic exceeds limit"}
                    )
                    assert rejected.structuredContent["error"]["code"] == "mcp_result_too_large"
                    assert "SYNTHETIC_UNEXPOSED_SENTINEL" not in str(rejected)
                    assert (await session.send_ping()).model_dump() == {"meta": None}
            log.seek(0)
            traces = log.read()
        assert ('"stage":"rust_typed_stdio_ready"' in traces) == typed
        assert "SYNTHETIC_UNEXPOSED_SENTINEL" not in traces
    assert observed[True] == observed[False]


async def test_installed_sdk_cancels_only_its_partially_streamed_result(tmp_path):
    from mcp import types
    from mcp.shared.exceptions import McpError
    from test_gateway import seed_archive

    archive = tmp_path / "synthetic.sqlite"
    seed_archive(archive)
    launch = _large_fixture_params(tmp_path, archive, True, pause=True)
    with (tmp_path / "cancel-logs").open("w+") as logs:
        async with (
            asyncio.timeout(20),
            stdio_client(launch, errlog=logs) as streams,
            ClientSession(*streams) as session,
        ):
            await session.initialize()
            id_ = session._request_id
            task = asyncio.create_task(
                session.call_tool("memory_ask", {"question": "Synthetic large response"})
            )
            try:
                while not (tmp_path / "first-chunk").exists():
                    await asyncio.sleep(0.005)
                # Ping stays entirely in Rust while the private reply is held.
                assert (await session.send_ping()).model_dump() == {"meta": None}
                await session.send_notification(
                    types.ClientNotification(
                        types.CancelledNotification(
                            params=types.CancelledNotificationParams(requestId=id_)
                        )
                    )
                )
                # FIFO on public input: observing this reply proves Rust has
                # accepted cancellation before the private chunk resumes.
                assert (await session.send_ping()).model_dump() == {"meta": None}
                (tmp_path / "continue-stream").touch()
                with pytest.raises(McpError) as error:
                    await task
                assert error.value.error.code == 0
                small = await session.call_tool(
                    "memory_ask", {"question": "Synthetic small response"}
                )
                assert small.structuredContent["answer"] == "Synthetic small result: Монгол 🐧"
                assert len((await session.list_tools()).tools) == 3
            finally:
                (tmp_path / "continue-stream").touch()
                if not task.done():
                    task.cancel()
                    await asyncio.gather(task, return_exceptions=True)
        logs.seek(0)
        assert "Synthetic streamed Unicode" not in logs.read()


async def test_typed_pending_limit_never_submits_or_replays_an_excess_tool(tmp_path):
    import json
    import socket

    binary = rust_bin()
    connection, endpoint = socket.socketpair()
    child = await asyncio.create_subprocess_exec(
        binary,
        "--stdio-typed-v2",
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=endpoint,
    )
    endpoint.close()
    connection.setblocking(False)
    reader, writer = await asyncio.open_unix_connection(sock=connection)

    async def submit(*requests):
        for request in requests:
            frame = json.dumps({"jsonrpc": "2.0", **request}).encode()
            child.stdin.write(frame + bytes([10]))
        await child.stdin.drain()

    def call(id_):
        return {
            "id": id_,
            "method": "tools/call",
            "params": {"name": "memory_ask", "arguments": {"question": f"Synthetic {id_}"}},
        }

    try:
        async with asyncio.timeout(10):
            assert (await reader.readline()).strip() == b"memory-mcp-typed-v2"
            start = {
                "version": 2,
                "initialize": {
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "AI Memory"},
                },
                "tool_list": {"tools": [{}, {}, {}]},
            }
            writer.write(json.dumps(start).encode() + bytes([10]))
            await writer.drain()
            first = call(1)
            first["params"].update(
                {
                    "_meta": {"progressToken": 2**1200, "private": "SYNTHETIC_PRIVATE_META"},
                    "task": {"ttl": -(2**1200)},
                    "ignored": {"huge": 10**350},
                }
            )
            await submit({"method": "notifications/initialized"}, first, *map(call, range(2, 66)))
            refused = json.loads(await child.stdout.readline())
            assert refused["id"] == 65 and refused["error"]["code"] == -32000
            await submit(
                {
                    "id": "invalid-in-full",
                    "method": "tools/call",
                    "params": {"name": "memory_ask", "arguments": []},
                }
            )
            invalid = json.loads(await child.stdout.readline())
            assert invalid["id"] == "invalid-in-full" and invalid["error"]["code"] == -32602
            for method in ("resources/list", "resources/templates/list", "prompts/list"):
                await submit(
                    {
                        "id": method,
                        "method": method,
                        "params": {"cursor": "opaque", "_meta": {"progressToken": 2**1200}},
                    }
                )
                reply = json.loads(await child.stdout.readline())
                assert reply["id"] == method and reply["error"]["code"] == -32601
            await submit(
                {
                    "id": "control",
                    "method": "resources/read",
                    "params": {"uri": "fixture://synthetic"},
                }
            )
            waiting = [json.loads(await reader.readline()) for _ in range(33)]
            dispatched = [packet for packet in waiting if packet["op"] == "call"]
            (control,) = [packet for packet in waiting if packet["op"] == "classify"]
            assert control["method"] == "resources/read"
            assert all(set(packet) == {"op", "token", "name", "arguments"} for packet in dispatched)
            assert "SYNTHETIC_PRIVATE_META" not in json.dumps(dispatched)
            assert [packet["arguments"]["question"] for packet in dispatched] == [
                f"Synthetic {i}" for i in range(1, 33)
            ]
            writer.write(
                json.dumps({"token": control["token"], "valid_request": True}).encode()
                + bytes([10])
            )
            await writer.drain()
            control_reply = json.loads(await child.stdout.readline())
            assert control_reply["id"] == "control" and control_reply["error"]["code"] == -32601

            await submit(
                {
                    "method": "notifications/cancelled",
                    "params": {"requestId": 33, "reason": "synthetic queued cancellation"},
                }
            )
            cancelled = json.loads(await child.stdout.readline())
            assert cancelled["id"] == 33 and cancelled["error"]["code"] == 0
            await submit(call(3))
            duplicate = json.loads(await child.stdout.readline())
            assert duplicate["id"] == 3 and duplicate["error"]["code"] == -32602
            await submit(call(66))
            resumed = []
            for expected_id, packet in enumerate(dispatched, start=1):
                writer.write(
                    json.dumps({"token": packet["token"], "result": {}}).encode() + bytes([10])
                )
                await writer.drain()
                assert json.loads(await child.stdout.readline())["id"] == expected_id
                resumed.append(json.loads(await reader.readline()))
            assert [packet["op"] for packet in resumed] == ["call"] * 32
            assert [packet["arguments"]["question"] for packet in resumed] == [
                f"Synthetic {i}" for i in (*range(34, 65), 66)
            ]
            assert len({packet["token"] for packet in dispatched + resumed}) == 64
    finally:
        writer.close()
        await writer.wait_closed()
        if child.returncode is None:
            child.kill()
            await child.wait()


async def test_typed_raw_request_ids_match_direct_installed_sdk(tmp_path):
    import json

    python = Path(os.environ.get("AI_MEMORY_RUST_MCP_WHEEL_PYTHON", sys.executable)).absolute()
    db = tmp_path / "unused.sqlite"

    def request(raw_id, method="ping", params=None):
        return (
            b'{"jsonrpc":"2.0","id":'
            + raw_id
            + b',"method":'
            + json.dumps(method).encode()
            + b',"params":'
            + json.dumps(params).encode()
            + b"}"
        )

    init = {
        "protocolVersion": "2025-11-25",
        "capabilities": {},
        "clientInfo": {"name": "Synthetic client", "version": "1"},
    }
    unsigned = b"18446744073709551616"
    negative = b"-184467440737095516160000"
    limit = b"9" * 4300
    fixture = [
        [request(b"1", "initialize", init)],
        [request(unsigned)],
        [request(negative)],
        [request(b"-0")],
        [request(b"0")],
        [request(b'"0"')],
        [request(b'"18446744073709551616"')],
        [request(limit)],
        [request(negative, "resources/list")],
        [request(unsigned, "tools/call", {"name": "synthetic unknown tool"})],
        [request(unsigned, "unknown/synthetic")],
        [request(b"9" * 4301)],
        [
            *map(request, [b"1.0", b"-0.0", b"1e3", b"true", b"null", b"{}", b"[]"]),
            request(b"2"),
        ],
    ]

    async def replay(args):
        child = await asyncio.create_subprocess_exec(
            *args,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            env={**os.environ, "AI_MEMORY_TRACE": "1"},
        )
        results = []
        try:
            async with asyncio.timeout(15):
                for requests in fixture:
                    for packet in requests:
                        child.stdin.write(packet + bytes([10]))
                    await child.stdin.drain()
                    results.append(json.loads(await child.stdout.readline()))
                child.stdin.close()
                unread, stderr = await child.communicate()
                assert not unread and child.returncode == 0
                assert unsigned not in stderr and limit not in stderr
                return results, stderr
        finally:
            if child.returncode is None:
                child.kill()
                await child.wait()

    direct, _ = await replay([python, "-I", "-m", "ai_memory", "--db", db, "mcp"])
    typed, log = await replay(_stream_args(python, rust_bin(), db, mode="typed"))
    assert b'"stage":"rust_typed_stdio_ready"' in log
    assert typed == direct
    assert [item.get("id") for item in direct] == [
        1,
        int(unsigned),
        int(negative),
        0,
        0,
        "0",
        unsigned.decode(),
        int(limit),
        int(negative),
        int(unsigned),
        int(unsigned),
        None,
        2,
    ]
    assert direct[-2]["method"] == "notifications/message"
    assert not db.exists()


@pytest.mark.parametrize("typed", [False, True])
async def test_official_sdk_uses_large_signed_ids_for_real_calls(tmp_path, typed):
    python = Path(os.environ.get("AI_MEMORY_RUST_MCP_WHEEL_PYTHON", sys.executable)).absolute()
    archive = tmp_path / "no-archive.sqlite"
    binary = rust_bin()
    if typed:
        command, *args = _stream_args(python, binary, archive, mode="typed")
    else:
        command, *args = [python, "-I", "-m", "ai_memory", "--db", archive, "mcp"]
    launch = StdioServerParameters(
        command=str(command), args=[str(arg) for arg in args], env={"AI_MEMORY_TRACE": "1"}
    )
    with (tmp_path / "sdk-ids.log").open("w+") as logs:
        async with asyncio.timeout(10), stdio_client(launch, errlog=logs) as streams:
            async with ClientSession(*streams) as session:
                await session.initialize()
                # Seed the SDK's own correlation counter across both native
                # numeric boundaries; send the normal protocol methods.
                session._request_id = -184467440737095516160000
                assert (await session.send_ping()).model_dump() == {"meta": None}
                session._request_id = 18446744073709551616
                result = await session.call_tool("memory_ask", {"question": ""})
                assert result.isError
                assert result.structuredContent["error"]["code"] == "invalid_question"
        logs.seek(0)
        text = logs.read()
    assert ('"stage":"rust_typed_stdio_ready"' in text) == typed
    assert "18446744073709551616" not in text
    assert not archive.exists()


@pytest.mark.parametrize(("typed", "count"), [(False, 65), (True, 64)])
async def test_official_sdk_burst_preserves_admitted_provider_calls(tmp_path, typed, count):
    from test_gateway import seed_archive

    python = Path(os.environ.get("AI_MEMORY_RUST_MCP_WHEEL_PYTHON", sys.executable)).absolute()
    db = tmp_path / "fixture.sqlite"
    entered = tmp_path / "entered"
    release = tmp_path / "release"
    seed_archive(db)
    bootstrap = f"""
import asyncio, functools, sys
from pathlib import Path
from ai_memory import gateway, rust_mcp_stream
from ai_memory.entrypoint import main
class Provider:
    def __init__(self,*args): pass
    async def list_sources(self):
        return [{{"id":"owned-source","ready":True}}]
    async def ask(self,question,source_ids):
        assert source_ids == ["owned-source"]
        with Path({str(entered)!r}).open("a") as marker:
            marker.write(question + chr(10))
        while not Path({str(release)!r}).exists():
            await asyncio.sleep(.005)
        return {{"answer":question,"references":[{{"source_id":"owned-source"}}]}}
    async def close(self): pass
gateway.NotebookLMAdapter=Provider
gateway.stdio_main=functools.partial(gateway.stdio_main,native_typed_transport={typed!r})
"""
    if typed and "AI_MEMORY_RUST_MCP_WHEEL_PYTHON" not in os.environ:
        bootstrap += f"rust_mcp_stream.bundled_helper=lambda _:Path({rust_bin()!r})\n"
    bootstrap += "raise SystemExit(main(sys.argv[1:]))\n"
    launch = StdioServerParameters(
        command=str(python),
        args=["-I", "-c", bootstrap, "--db", str(db), "mcp"],
        env={"AI_MEMORY_TRACE": "1"},
    )
    questions = [f"Synthetic burst {number}" for number in range(count)]
    with (tmp_path / "stdio.log").open("w+") as stderr:
        async with asyncio.timeout(25), stdio_client(launch, errlog=stderr) as streams:
            async with ClientSession(*streams) as client:
                await client.initialize()
                tasks = [
                    asyncio.create_task(client.call_tool("memory_ask", {"question": question}))
                    for question in questions
                ]
                try:
                    while not entered.exists():
                        await asyncio.sleep(0.005)
                    assert (await client.send_ping()).model_dump() == {"meta": None}
                    assert not any(task.done() for task in tasks)
                    release.touch()
                    replies = await asyncio.gather(*tasks)
                    assert [reply.structuredContent["answer"] for reply in replies] == questions
                    assert sorted(entered.read_text().splitlines()) == sorted(questions)
                finally:
                    release.touch()
                    for task in tasks:
                        task.cancel()
                    await asyncio.gather(*tasks, return_exceptions=True)
        stderr.seek(0)
        assert ('"stage":"rust_typed_stdio_ready"' in stderr.read()) == typed


async def test_interleaved_private_chunks_do_not_delay_a_ready_sibling():
    import json
    import socket

    link, peer = socket.socketpair()
    process = await asyncio.create_subprocess_exec(
        rust_bin(),
        "--stdio-typed-v2",
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=peer,
        limit=256 * 1024,
    )
    peer.close()
    link.setblocking(False)
    reader, writer = await asyncio.open_unix_connection(sock=link)

    def wire(value):
        return json.dumps(value, ensure_ascii=False).encode() + bytes([10])

    try:
        async with asyncio.timeout(10):
            assert (await reader.readline()).strip() == b"memory-mcp-typed-v2"
            writer.write(
                wire(
                    {
                        "version": 2,
                        "initialize": {
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "AI Memory"},
                        },
                        "tool_list": {"tools": [{}, {}, {}]},
                    }
                )
            )
            await writer.drain()
            process.stdin.write(wire({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            for id_ in ("large", "sibling"):
                process.stdin.write(
                    wire(
                        {
                            "jsonrpc": "2.0",
                            "id": id_,
                            "method": "tools/call",
                            "params": {"name": "memory_status"},
                        }
                    )
                )
            await process.stdin.drain()
            big, small = [json.loads(await reader.readline())["token"] for _ in range(2)]
            payload = {"structuredContent": {"text": "synthetic Монгол 🐧" * 3500}}
            encoded = wire(payload).rstrip(bytes([10]))
            bound = 65536
            writer.write(wire({"token": big, "result_begin": len(encoded)}))
            writer.write(wire({"token": big, "result_chunk": bound}) + encoded[:bound])
            writer.write(wire({"token": small, "result": {"structuredContent": {"ok": True}}}))
            await writer.drain()
            assert json.loads(await process.stdout.readline()) == {
                "jsonrpc": "2.0",
                "id": "sibling",
                "result": {"structuredContent": {"ok": True}},
            }
            tail = encoded[bound:]
            writer.write(wire({"token": big, "result_chunk": len(tail)}) + tail)
            await writer.drain()
            assert json.loads(await process.stdout.readline()) == {
                "jsonrpc": "2.0",
                "id": "large",
                "result": payload,
            }
            for id_ in ("bad", "after-bad"):
                process.stdin.write(
                    wire(
                        {
                            "jsonrpc": "2.0",
                            "id": id_,
                            "method": "tools/call",
                            "params": {"name": "memory_status"},
                        }
                    )
                )
            await process.stdin.drain()
            bad, after = [json.loads(await reader.readline())["token"] for _ in range(2)]
            sentinel = b'{\n"synthetic_not_public":true}'
            writer.write(wire({"token": bad, "result_begin": len(sentinel)}))
            writer.write(wire({"token": bad, "result_chunk": len(sentinel)}) + sentinel)
            writer.write(wire({"token": after, "result": {"structuredContent": {"ok": True}}}))
            await writer.drain()
            line = await process.stdout.readline()
            assert b"synthetic_not_public" not in line
            refused = json.loads(line)
            assert refused["id"] == "bad"
            assert refused["result"]["structuredContent"]["error"]["code"] == "mcp_result_invalid"
            assert json.loads(await process.stdout.readline()) == {
                "jsonrpc": "2.0",
                "id": "after-bad",
                "result": {"structuredContent": {"ok": True}},
            }
    finally:
        writer.close()
        await writer.wait_closed()
        if process.returncode is None:
            process.kill()
            await process.wait()


async def test_cancelled_private_manifest_does_not_exhaust_sibling_budget():
    import json
    import socket

    link, peer = socket.socketpair()
    process = await asyncio.create_subprocess_exec(
        rust_bin(),
        "--stdio-typed-v2",
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=peer,
        limit=16 * 1024 * 1024,
    )
    peer.close()
    link.setblocking(False)
    reader, writer = await asyncio.open_unix_connection(sock=link)

    def wire(value):
        return json.dumps(value).encode() + b"\n"

    async def submit(method, **fields):
        process.stdin.write(wire({"jsonrpc": "2.0", "method": method, **fields}))
        await process.stdin.drain()

    async def call(id_):
        await submit("tools/call", id=id_, params={"name": "memory_status"})
        packet = json.loads(await reader.readline())
        assert packet["op"] == "call"
        return packet["token"]

    try:
        async with asyncio.timeout(20):
            assert (await reader.readline()).strip() == b"memory-mcp-typed-v2"
            writer.write(
                wire(
                    {
                        "version": 2,
                        "initialize": {
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "AI Memory"},
                        },
                        "tool_list": {"tools": [{}, {}, {}]},
                    }
                )
            )
            await writer.drain()
            await submit("notifications/initialized")
            abandoned = await call("abandoned")
            barrier = await call("barrier")
            sibling = await call("sibling")
            writer.write(wire({"token": abandoned, "result_begin": 16 * 1024 * 1024}))
            writer.write(wire({"token": abandoned, "result_chunk": 1}) + b"{")
            writer.write(wire({"token": barrier, "result": {}}))
            await writer.drain()
            assert json.loads(await process.stdout.readline())["id"] == "barrier"

            await submit("notifications/cancelled", params={"requestId": "abandoned"})
            assert json.loads(await reader.readline()) == {
                "op": "cancel",
                "token": abandoned,
            }

            # The fake peer deliberately delays the cancellation acknowledgement.
            # A valid sibling slightly above 8 MiB must still fit the receiver's
            # 24 MiB budget once the abandoned 16 MiB allocation is discarded.
            payload = b'{"text":"' + b"x" * (8 * 1024 * 1024) + b'"}'
            writer.write(wire({"token": sibling, "result_begin": len(payload)}))
            for offset in range(0, len(payload), 65536):
                chunk = payload[offset : offset + 65536]
                writer.write(wire({"token": sibling, "result_chunk": len(chunk)}) + chunk)
                await writer.drain()
            reply = json.loads(await process.stdout.readline())
            assert reply["id"] == "sibling"
            assert "text" in reply["result"]
            assert len(reply["result"]["text"]) == 8 * 1024 * 1024
            assert set(reply["result"]["text"]) == {"x"}

            # In-flight cancelled bytes may still arrive before the acknowledgement.
            # They must be drained without releasing any partial public result.
            writer.write(wire({"token": abandoned, "result_chunk": 2}) + b"xx")
            writer.write(wire({"token": abandoned, "cancelled": True}))
            await writer.drain()
            cancelled = json.loads(await process.stdout.readline())
            assert cancelled["id"] == "abandoned"
            assert cancelled["error"]["code"] == 0
            await submit("ping", id="after")
            assert json.loads(await process.stdout.readline())["id"] == "after"
    finally:
        writer.close()
        await writer.wait_closed()
        if process.returncode is None:
            process.kill()
            await process.wait()
