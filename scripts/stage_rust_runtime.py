"""Package the same release executables that passed Memory's integration tests."""

import argparse
import hashlib
import io
import json
import os
import platform
import re
import stat
import sys
import tarfile
import tempfile
from pathlib import Path

_BINS = (
    "memory-rust-catalog",
    "memory-rust-detached-import",
    "memory-rust-mcp",
    "memory-rust-progress",
    "memory-rust-sync-advisory",
    "memory-rust-terminal",
)
_BIN_FORMATS = {1: _BINS, 2: (*_BINS, "memory-rust-cli")}
_MAX_BINARY = 32 * 1024 * 1024


def read_binary(path: Path) -> bytes:
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as src:
        st = os.fstat(src.fileno())
        if not (
            stat.S_ISREG(st.st_mode)
            and st.st_mode & stat.S_IXUSR
            and 4 <= st.st_size <= _MAX_BINARY
        ):
            raise ValueError("Unexpected release executable")
        data = src.read(_MAX_BINARY + 1)
        after = os.fstat(src.fileno())
    if (
        not data.startswith(b"\x7fELF")
        or len(data) != st.st_size
        or after.st_mtime_ns != st.st_mtime_ns
        or after.st_ctime_ns != st.st_ctime_ns
    ):
        raise ValueError("Release executable changed or is not ELF")
    return data


def add(archive: tarfile.TarFile, name: str, data: bytes, mode: int) -> None:
    info = tarfile.TarInfo(name)
    info.size = len(data)
    info.mode = mode
    archive.addfile(info, io.BytesIO(data))


def package(
    bin_dir: Path, output: Path, commit: str, rust_version: str, *, format_version: int = 1
) -> None:
    if not re.fullmatch(r"[a-f0-9]{40}", commit) or len(rust_version) > 160:
        raise ValueError("Invalid build provenance")
    if output.exists() or output.is_symlink():
        raise FileExistsError("Runtime output already exists")
    names = _BIN_FORMATS.get(format_version) if type(format_version) is int else None
    if names is None:
        raise ValueError("Unsupported bundle format")
    binaries = [(name, read_binary(bin_dir / name)) for name in names]
    manifest = {
        "format_version": format_version,
        "commit": commit,
        "rust_version": rust_version,
        "os": sys.platform,
        "architecture": platform.machine(),
        "binaries": [
            {"name": name, "bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}
            for name, data in binaries
        ],
    }
    handle, temporary = tempfile.mkstemp(prefix=".memory-rust-", dir=output.parent)
    try:
        with os.fdopen(handle, "wb") as target, tarfile.open(fileobj=target, mode="w") as archive:
            metadata = json.dumps(manifest, indent=2, sort_keys=True).encode() + b"\n"
            add(archive, "manifest.json", metadata, 0o644)
            for name, data in binaries:
                add(archive, f"bin/{name}", data, 0o755)
        # Atomic no-clobber publication on the same filesystem.
        os.link(temporary, output)
    finally:
        os.unlink(temporary)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--commit", required=True)
    parser.add_argument("--rust-version", required=True)
    parser.add_argument(
        "--format-version",
        type=int,
        choices=_BIN_FORMATS,
        default=1,
        help="Version 2 additionally includes the protected native CLI front end",
    )
    args = parser.parse_args()
    try:
        package(
            args.bin_dir,
            args.output,
            args.commit,
            args.rust_version,
            format_version=args.format_version,
        )
    except (OSError, ValueError):
        print(
            "Could not package the verified Rust runtime; output was not replaced", file=sys.stderr
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
