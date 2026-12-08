"""Qualification bridge: private application calls, not relayed SDK frames."""

import asyncio
import json
import os
import sys
from collections import deque
from contextlib import suppress
from dataclasses import dataclass
from time import monotonic_ns

from .rust_mcp_stream import _close

_MAX_FRAME = 4 * 1024 * 1024
_MAX_ACTIVE = 32
_MAX_LARGE_RESULT = 16 * 1024 * 1024
_MAX_LARGE_RETAINED = 24 * 1024 * 1024
_RESULT_CHUNK = 64 * 1024


@dataclass(slots=True)
class _LargeReply:
    token: int
    data: bytes | None
    offset: int = 0
    timing: dict[str, int] | None = None
    socket_ns: int = 0


class _Channel:
    def __init__(self, connection):
        self.connection = connection
        self.loop = asyncio.get_running_loop()
        self.pending = bytearray()
        self.write_lock = asyncio.Lock()

    async def receive(self):
        searched = 0
        while (end := self.pending.find(b"\n", searched)) == -1:
            searched = len(self.pending)
            if searched >= _MAX_FRAME:
                raise OSError("Oversized MCP application frame.")
            data = await self.loop.sock_recv(self.connection, 64 * 1024)
            if not data:
                if self.pending:
                    raise OSError("Truncated MCP application frame.")
                return None
            self.pending += data
        if end >= _MAX_FRAME:
            raise OSError("Oversized MCP application frame.")
        packet = bytes(self.pending[:end])
        del self.pending[: end + 1]
        return json.loads(packet)

    @staticmethod
    def encode(frame):
        packet = json.dumps(frame, separators=(",", ":"), ensure_ascii=True).encode() + b"\n"
        if len(packet) > _MAX_FRAME:
            raise OSError("Oversized MCP application control reply.")
        return packet

    @classmethod
    def encode_result(cls, token, payload):
        # Use the SDK's own JSON serializer exactly once. The typed envelope
        # adds only a numeric correlation token; all content remains escaped.
        prefix = f'{{"token":{token},"result":'.encode("ascii")
        if len(prefix) + len(payload) + 2 > _MAX_FRAME:
            if len(payload) > _MAX_LARGE_RESULT:
                return cls.encode({"token": token, "result_too_large": True})
            return _LargeReply(token, payload)
        return b"".join((prefix, payload, b"}\n"))

    async def write_chunk(self, current):
        async with self.write_lock:
            if current.data is None:
                return False
            end = min(current.offset + _RESULT_CHUNK, len(current.data))
            header = self.encode({"token": current.token, "result_chunk": end - current.offset})
            # The view lives only through the nonblocking syscall. On partial
            # writes copy only the outstanding chunk bytes across an await,
            # so cancellation can still release the complete result buffer.
            with memoryview(current.data)[current.offset : end] as chunk:
                try:
                    written = self.connection.sendmsg([header, chunk])
                except (BlockingIOError, InterruptedError):
                    written = 0
                remaining_header = header[min(len(header), written) :]
                remaining_chunk = bytes(chunk[max(0, written - len(header)) :])
            current.offset = end
            if remaining_header or remaining_chunk:
                await self.loop.sock_sendall(self.connection, remaining_header + remaining_chunk)
            return True

    async def write(self, packet):
        async with self.write_lock:
            await self.loop.sock_sendall(self.connection, packet)


async def serve_typed(server, channel, *, startup_extra=None):
    from importlib.metadata import PackageNotFoundError, version

    from mcp import types
    from mcp.types import LATEST_PROTOCOL_VERSION
    from pydantic import TypeAdapter, ValidationError

    child, connection = channel
    tasks = {}
    profiling = os.environ.get("AI_MEMORY_TYPED_PROFILE") == "1"
    try:
        # This transport supports the pinned protocol revision. Read metadata
        # from the SDK handlers rather than maintaining another tool schema.
        if LATEST_PROTOCOL_VERSION != "2025-11-25":
            return
        options = server.create_initialization_options()
        init = types.InitializeResult(
            protocolVersion=LATEST_PROTOCOL_VERSION,
            serverInfo=types.Implementation(
                name=options.server_name, version=options.server_version
            ),
            capabilities=options.capabilities,
            instructions=options.instructions,
        ).model_dump(mode="json", by_alias=True, exclude_none=True)
        list_tools = server.request_handlers[types.ListToolsRequest]
        call_tool = server.request_handlers[types.CallToolRequest]
        result_bytes = TypeAdapter(types.CallToolResult).dump_json
        tools = await list_tools(types.ListToolsRequest(method="tools/list"))

        # An older or unpinned SDK keeps its per-request classifier. Only
        # certify unsupported controls when no corresponding handler exists.
        try:
            pinned_sdk = version("mcp") == "1.30.0"
        except PackageNotFoundError:
            pinned_sdk = False
        native_tasks_list = pinned_sdk and types.ListTasksRequest not in server.request_handlers
        native_task_id_controls = pinned_sdk and all(
            request not in server.request_handlers
            for request in (types.GetTaskRequest, types.GetTaskPayloadRequest, types.CancelTaskRequest)
        )
        set_level_request = getattr(types, "SetLevelRequest", None)
        native_logging_set_level = (
            pinned_sdk and set_level_request is not None
            and set_level_request not in server.request_handlers
        )
        connection.setblocking(False)
        wire = _Channel(connection)
        async with server.lifespan(server):
            await wire.write(
                wire.encode(
                    {
                        **(startup_extra or {}),
                        "version": 2,
                        "native_tasks_list": native_tasks_list,
                        "native_task_id_controls": native_task_id_controls,
                        "native_logging_set_level": native_logging_set_level,
                        "initialize": init,
                        "tool_list": tools.model_dump(
                            mode="json", by_alias=True, exclude_none=True
                        ),
                    }
                )
            )

            if startup_extra is None and os.environ.get("AI_MEMORY_TRACE") == "1":
                print('{"stage":"rust_typed_stdio_ready"}', file=sys.stderr, flush=True)
            replies = asyncio.Queue(maxsize=_MAX_ACTIVE * 2)
            large_replies = {}
            retained = 0

            def release_large(token):
                nonlocal retained
                if (large := large_replies.pop(token, None)) is not None:
                    retained -= len(large.data)
                    large.data = None

            async def write_replies():
                streams = deque()
                while True:
                    if streams:
                        with suppress(asyncio.QueueEmpty):
                            reply, timing = replies.get_nowait()
                            if isinstance(reply, _LargeReply):
                                streams.append(reply)
                            else:
                                await write_packet(reply, timing)
                    else:
                        reply, timing = await replies.get()
                        if isinstance(reply, _LargeReply):
                            streams.append(reply)
                        else:
                            await write_packet(reply, timing)
                    if not streams:
                        continue
                    current = streams.popleft()
                    if current.data is None:
                        continue
                    if current.offset == 0:
                        if current.timing is not None:
                            current.timing["queue_ns"] = (
                                monotonic_ns() - current.timing["queued_ns"]
                            )
                        await wire.write(
                            wire.encode({"token": current.token, "result_begin": len(current.data)})
                        )
                    started = monotonic_ns() if current.timing is not None else 0
                    if not await wire.write_chunk(current):
                        continue
                    if current.timing is not None:
                        current.socket_ns += monotonic_ns() - started
                    if current.data is not None:
                        if current.offset < len(current.data):
                            streams.append(current)
                        else:
                            release_large(current.token)
                            if current.timing is not None:
                                print(
                                    json.dumps(
                                        {
                                            **current.timing,
                                            "typed_phase": "python_large",
                                            "socket_ns": current.socket_ns,
                                            "stream_ns": monotonic_ns()
                                            - current.timing["queued_ns"],
                                        }
                                    ),
                                    file=sys.stderr,
                                    flush=True,
                                )
                    # Do not starve the provider/cancel reader in a fast
                    # local socket loop, or monopolize the reply queue.
                    await asyncio.sleep(0)

            async def write_packet(packet, timing):
                started = monotonic_ns() if timing is not None else 0
                await wire.write(packet)
                if timing is not None:
                    print(
                        json.dumps(
                            {
                                **timing,
                                "typed_phase": "python",
                                "queue_ns": started - timing["queued_ns"],
                                "socket_ns": monotonic_ns() - started,
                            }
                        ),
                        file=sys.stderr,
                        flush=True,
                    )

            async def enqueue(packet, timing=None):
                await replies.put((packet, timing))

            async def acknowledge_cancel(token, task):
                if task is not None:
                    task.cancel()
                    with suppress(asyncio.CancelledError):
                        await task
                release_large(token)
                await enqueue(wire.encode({"token": token, "cancelled": True}))

            async def run(token, name, arguments, received):
                nonlocal retained
                started = monotonic_ns() if profiling else 0
                try:
                    request = types.CallToolRequest(
                        method="tools/call",
                        params=types.CallToolRequestParams(name=name, arguments=arguments),
                    )
                    result = await call_tool(request)
                    computed = monotonic_ns() if profiling else 0
                    if type(result) is types.CallToolResult:
                        payload = result_bytes(result, by_alias=True, exclude_none=True)
                    else:
                        payload = result.model_dump_json(by_alias=True, exclude_none=True).encode()
                    packet = wire.encode_result(token, payload)
                    del payload
                    if isinstance(packet, _LargeReply):
                        size = len(packet.data)
                        if retained + size > _MAX_LARGE_RETAINED:
                            packet = wire.encode({"token": token, "result_too_large": True})
                        else:
                            large_replies[token] = packet
                            retained += size
                    timing = None
                    if profiling:
                        queued = monotonic_ns()
                        timing = {
                            "token": token,
                            "accept_ns": started - received,
                            "application_ns": computed - started,
                            "encode_ns": queued - computed,
                            "queued_ns": queued,
                        }
                    if isinstance(packet, _LargeReply):
                        packet.timing, timing = timing, None
                    await enqueue(packet, timing)
                finally:
                    if tasks.get(token) is asyncio.current_task():
                        tasks.pop(token, None)

            try:
                async with asyncio.TaskGroup() as group:
                    writer = group.create_task(write_replies())
                    while (packet := await wire.receive()) is not None:
                        if (
                            type(packet) is not dict
                            or type(token := packet.get("token")) is not int
                        ):
                            raise OSError("Invalid MCP application frame.")
                        if packet.get("op") == "cancel" and packet.keys() == {"op", "token"}:
                            group.create_task(acknowledge_cancel(token, tasks.get(token)))
                        elif (
                            packet.get("op") == "classify"
                            and packet.keys() == {"op", "token", "method", "params"}
                            and type(packet["method"]) is str
                            and (packet["params"] is None or type(packet["params"]) is dict)
                        ):
                            try:
                                types.ClientRequest.model_validate(
                                    {"method": packet["method"], "params": packet["params"]}
                                )
                            except ValidationError:
                                valid = False
                            else:
                                valid = True
                            await enqueue(wire.encode({"token": token, "valid_request": valid}))
                        elif (
                            startup_extra is None
                            and packet.get("op") == "call"
                            and packet.keys() == {"op", "token", "name", "arguments"}
                            and type(packet["name"]) is str
                            and type(packet["arguments"]) is dict
                            and token not in tasks
                            and len(tasks) < _MAX_ACTIVE
                        ):
                            tasks[token] = group.create_task(
                                run(
                                    token,
                                    packet["name"],
                                    packet["arguments"],
                                    monotonic_ns() if profiling else 0,
                                )
                            )
                        else:
                            raise OSError("Invalid MCP application operation.")
                    for task in tasks.values():
                        task.cancel()
                    writer.cancel()
            finally:
                tasks.clear()
    finally:
        _close(child, connection)
