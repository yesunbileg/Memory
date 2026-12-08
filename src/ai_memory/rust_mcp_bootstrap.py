"""Private SDK metadata and request classification for the Rust MCP owner."""

import asyncio
import os
from pathlib import Path
import socket
import sys
from importlib.metadata import version

from .rust_mcp_typed import serve_typed


def main():
    # No public stdio, CLI dispatch, archive, credentials, or provider calls.
    if sys.argv[1:] != ["--private-sdk-peer-v1"]:
        return 2
    try:
        with socket.socket(fileno=os.dup(0)) as connection:
            if connection.family != socket.AF_UNIX or connection.getsockname():
                return 2
            from mcp.types import LATEST_PROTOCOL_VERSION

            if version("mcp") != "1.30.0" or LATEST_PROTOCOL_VERSION != "2025-11-25":
                connection.sendall(b'{"sdk_unsupported":true}\n')
                return 0
            from notebooklm.paths import get_storage_path

            from .gateway import create_server

            startup = {
                "trusted_python": str(Path(sys.executable)),
                "default_storage": str(Path(get_storage_path()).expanduser().absolute()),
            }
            # The placeholder is never opened: the private channel refuses
            # application calls and leaves provider dispatch to Rust.
            server = create_server(Path("/"))
            asyncio.run(serve_typed(server, (None, connection), startup_extra=startup))
        return 0
    except (OSError, ValueError, RuntimeError, ImportError):
        return 1
