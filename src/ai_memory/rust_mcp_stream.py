"""Experimental single-interpreter Rust stdio front end with a strict handoff."""

import asyncio
import codecs
import io
import os
import socket
import subprocess
import sys
from pathlib import Path
from time import monotonic

from ._native_helpers import bundled_helper
from .diagnostics import PublicInputError

_MAGIC = b"memory-mcp-stream-v1\n"
_START_TIMEOUT = 0.20
# The protected native admission has its own 500-ms SQLite read budget.
_CONFIGURED_START_TIMEOUT = 1.0
_CONFIGURED_REFUSED = b"memory-mcp-block-v1\n"


def _close(child, connection):
    if connection is not None:
        connection.close()
    if child is not None:
        try:
            child.wait(timeout=_START_TIMEOUT)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()


def prepare_configured_stream(db_path):
    """Select the current installed SDK interpreter and default storage path.

    No Store, SDK client, credential contents or public MCP input are opened
    here. The Rust child admits the archive before emitting its typed hello.
    """
    try:
        if bundled_helper("memory-rust-mcp") is None:
            return None
        from notebooklm.paths import get_storage_path

        archive = Path(db_path).expanduser().resolve(strict=True)
        default_storage = Path(get_storage_path()).expanduser().absolute()
        # Do not resolve a virtualenv's interpreter symlink: -I must still
        # select the same installed Python environment as this gateway.
        python = Path(sys.executable)
        if not python.is_absolute() or not python.is_file() or not os.access(python, os.X_OK):
            return None
    except (OSError, ValueError, RuntimeError, ImportError):
        return None
    return prepare_stream(typed=True, configured=(archive, default_storage, python))


def prepare_stream(*, typed=False, configured=None):
    """Return a gated channel. Nothing has authorization to read stdin yet."""
    child = connection = endpoint = None
    trace_fd = None
    try:
        binary = bundled_helper("memory-rust-mcp")
        if binary is None:
            return None
        # Both endpoints are anonymous and noninheritable. Popen duplicates
        # only the selected endpoint into FD 2 of the known package helper.
        connection, endpoint = socket.socketpair()
        if configured is not None:
            if not typed:
                raise ValueError("Configured MCP requires typed transport.")
            argv = [binary, "--stdio-configured-v1", *configured]
        else:
            argv = [binary, "--stdio-typed-v2" if typed else "--stdio-stream-v1"]
        expected = b"memory-mcp-typed-v2\n" if typed else _MAGIC
        descriptors = ()
        if os.environ.get("AI_MEMORY_TYPED_PROFILE" if typed else "AI_MEMORY_TRACE") == "1":
            trace_fd = os.dup(2)
            argv.append(str(trace_fd))
            descriptors = (trace_fd,)
        child = subprocess.Popen(argv, stderr=endpoint, pass_fds=descriptors)
        endpoint.close()
        endpoint = None
        deadline = monotonic() + (
            _CONFIGURED_START_TIMEOUT if configured is not None else _START_TIMEOUT
        )
        hello = bytearray()
        while len(hello) < len(expected):
            remaining = deadline - monotonic()
            if remaining <= 0:
                raise TimeoutError("MCP relay handshake timed out.")
            connection.settimeout(remaining)
            chunk = connection.recv(len(expected) - len(hello))
            if not chunk:
                raise OSError("MCP relay handshake closed.")
            hello.extend(chunk)
        if configured is not None and hello == _CONFIGURED_REFUSED:
            # A selected protected read failed; do not reopen it through a
            # different owner. Still no public input has been released.
            raise PublicInputError("Configured MCP archive unavailable. Check the archive and retry.")
        if hello != expected:
            raise OSError("Invalid MCP relay handshake.")
        connection.settimeout(None)
        return child, connection
    except PublicInputError:
        _close(child, connection)
        raise
    except (OSError, ValueError):
        # No bootstrap was sent. An absent/old helper or an unsupported
        # archive may use ordinary compatibility without replaying a call.
        _close(child, connection)
        return None
    finally:
        if endpoint is not None:
            endpoint.close()
        if trace_fd is not None:
            os.close(trace_fd)


class _SdkSocket:
    """AsyncFile subset used by MCP SDK; match the original UTF-8 text reader."""

    def __init__(self, connection):
        self.connection = connection
        self.loop = asyncio.get_running_loop()
        self.decoder = io.IncrementalNewlineDecoder(
            codecs.getincrementaldecoder("utf-8")(errors="replace"), translate=True
        )
        self.pending = ""
        self.finished = False

    def __aiter__(self):
        return self

    async def __anext__(self):
        parts = []
        while True:
            line, separator, self.pending = self.pending.partition("\n")
            if separator:
                return "".join((*parts, line, separator))
            if line:
                parts.append(line)
            if self.finished:
                if parts:
                    return "".join(parts)
                raise StopAsyncIteration
            chunk = await self.loop.sock_recv(self.connection, 64 * 1024)
            self.finished = not chunk
            self.pending = self.decoder.decode(chunk, final=self.finished)

    async def write(self, text):
        await self.loop.sock_sendall(self.connection, text.encode("utf-8"))

    async def flush(self):
        # Socket writes already complete before the SDK processes more output.
        pass


async def serve_stream(server, channel):
    """After the one-byte start signal, never fall back to the original stdin."""
    from mcp.server.stdio import stdio_server

    child, connection = channel
    try:
        connection.setblocking(False)
        transport = _SdkSocket(connection)
        await transport.loop.sock_sendall(connection, b"\x01")
        async with stdio_server(transport, transport) as (rx, tx):
            await server.run(rx, tx, server.create_initialization_options())
    finally:
        _close(child, connection)
