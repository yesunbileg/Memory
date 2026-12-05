"""Include the already built Rust scheduler in the Linux distribution wheel."""

import os
import platform
import sys
from pathlib import Path

from hatchling.builders.hooks.plugin.interface import BuildHookInterface


class CustomBuildHook(BuildHookInterface):
    def initialize(self, version, build_data):
        configured = os.environ.get("AI_MEMORY_BUILD_SYNC_CLOCK")
        if not configured or self.target_name != "wheel" or version != "standard":
            return
        if sys.platform != "linux" or platform.machine() != "x86_64":
            raise ValueError("The bundled sync clock is built for Linux x86-64")
        binary = Path(configured).resolve(strict=True)
        with binary.open("rb") as source:
            if source.read(4) != b"\x7fELF" or not os.access(binary, os.X_OK):
                raise ValueError("The bundled sync clock is not an executable ELF binary")
        build_data["force_include"][str(binary)] = "ai_memory/memory-rust-sync-clock"
        build_data["pure_python"] = False
        build_data["tag"] = "py3-none-linux_x86_64"
