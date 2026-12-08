"""Private canonical SDK backend for the Rust MCP relay."""

import asyncio
import sys
from pathlib import Path

from .gateway import stdio_main


def main():
    if len(sys.argv) != 2 or not Path(sys.argv[1]).is_absolute():
        raise SystemExit(2)
    asyncio.run(stdio_main(Path(sys.argv[1])))


if __name__ == "__main__":
    main()
