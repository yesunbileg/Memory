"""Select portable scripts or the paired native wheel launchers."""

import os

from hatchling.metadata.plugin.interface import MetadataHookInterface


class CustomMetadataHook(MetadataHookInterface):
    def update(self, metadata):
        native = os.environ.get("AI_MEMORY_BUILD_NATIVE_COMMAND") == "1"
        native_mem = os.environ.get("AI_MEMORY_BUILD_NATIVE_MEM") == "1"
        if native and not os.environ.get("AI_MEMORY_BUILD_NATIVE_CLI"):
            raise ValueError("A native command wheel requires the verified native CLI binary")
        if native_mem and not os.environ.get("AI_MEMORY_BUILD_NATIVE_TERMINAL"):
            raise ValueError("A native mem wheel requires the verified native terminal binary")
        metadata["scripts"] = {
            "ai-memory-python" if native else "ai-memory": "ai_memory.entrypoint:main",
            "mem-python" if native_mem else "mem": (
                "ai_memory.tui:compat_main" if native_mem else "ai_memory.tui:main"
            ),
        }
        if native:
            metadata["scripts"]["ai-memory-mcp-sdk-bootstrap"] = "ai_memory.rust_mcp_bootstrap:main"
