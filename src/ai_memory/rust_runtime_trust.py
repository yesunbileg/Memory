"""Verify the exact versioned Linux runtime produced by stage_rust_runtime.py.

The caller must pin both the archive digest and full commit independently, for
example in trusted release metadata. Neither the included manifest nor an
adjacent checksum grants trust. Nothing is extracted, installed or executed.
"""

import hashlib
import hmac
import json
import os
import platform
import re
import stat
import sys
import tarfile
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import BinaryIO

_RUNTIME_BINARIES = (
    "memory-rust-catalog",
    "memory-rust-detached-import",
    "memory-rust-mcp",
    "memory-rust-progress",
    "memory-rust-sync-advisory",
    "memory-rust-terminal",
)
_RUNTIME_FORMATS = {1: _RUNTIME_BINARIES, 2: (*_RUNTIME_BINARIES, "memory-rust-cli")}
_SHA256 = re.compile(r"[0-9a-f]{64}")
_COMMIT = re.compile(r"[0-9a-f]{40}")
_MAX_MANIFEST = 16 * 1024
_MAX_BINARY = 32 * 1024 * 1024
_MAX_ARCHIVE = (
    max(map(len, _RUNTIME_FORMATS.values())) * _MAX_BINARY + _MAX_MANIFEST + 2 * tarfile.RECORDSIZE
)
_CHUNK = 1024 * 1024


class RuntimeTrustError(ValueError):
    """A fixed, path-free verification failure code."""


@dataclass(frozen=True)
class VerifiedRuntimeBinary:
    name: str
    bytes: int
    sha256: str


@dataclass(frozen=True)
class VerifiedRuntimeBundle:
    """Authenticated contents, not authorization to execute a pathname."""

    archive_sha256: str
    commit: str
    rust_version: str
    os: str
    architecture: str
    binaries: tuple[VerifiedRuntimeBinary, ...]
    format_version: int = 1


def verify_runtime_bundle(
    path: Path, *, expected_sha256: str, expected_commit: str
) -> VerifiedRuntimeBundle:
    """Authenticate one bounded CI bundle on its supported Linux x86-64 host."""
    if (
        not isinstance(expected_sha256, str)
        or not _SHA256.fullmatch(expected_sha256)
        or not isinstance(expected_commit, str)
        or not _COMMIT.fullmatch(expected_commit)
    ):
        raise RuntimeTrustError("invalid_trust_pin")
    if sys.platform != "linux" or platform.machine() != "x86_64":
        raise RuntimeTrustError("unsupported_host")
    try:
        # Hash and parse the same private snapshot, not two reads of a pathname.
        # Large bundles spill to a private anonymous temporary file, not a
        # tree of member paths and never a location from the archive.
        with tempfile.SpooledTemporaryFile(max_size=2 * _CHUNK, mode="w+b") as snapshot:
            _authenticate_copy(path, snapshot, expected_sha256)
            snapshot.seek(0)
            return _verify_contents(snapshot, expected_sha256, expected_commit)
    except OSError:
        raise RuntimeTrustError("runtime_unavailable") from None


def _stamp(st):
    return (
        st.st_dev,
        st.st_ino,
        st.st_size,
        st.st_mtime_ns,
        st.st_ctime_ns,
        st.st_nlink,
    )


def _authenticate_copy(path: Path, target: BinaryIO, expected: str) -> None:
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
    with os.fdopen(os.open(path, flags), "rb") as source:
        before = os.fstat(source.fileno())
        if (
            not stat.S_ISREG(before.st_mode)
            or before.st_nlink != 1
            or before.st_mode & 0o022
            or not tarfile.RECORDSIZE <= before.st_size <= _MAX_ARCHIVE
            or before.st_size % tarfile.RECORDSIZE
        ):
            raise RuntimeTrustError("unsafe_runtime_file")
        digest = hashlib.sha256()
        remaining = before.st_size
        while remaining:
            chunk = source.read(min(remaining, _CHUNK))
            if not chunk:
                raise RuntimeTrustError("runtime_changed")
            digest.update(chunk)
            target.write(chunk)
            remaining -= len(chunk)
        if source.read(1) or _stamp(os.fstat(source.fileno())) != _stamp(before):
            raise RuntimeTrustError("runtime_changed")
        if not hmac.compare_digest(digest.hexdigest(), expected):
            raise RuntimeTrustError("runtime_digest_mismatch")


def _member(source: BinaryIO, name: str, mode: int, low: int, high: int) -> int:
    """Accept exactly the regular, metadata-free header emitted by our packager."""
    header = source.read(tarfile.BLOCKSIZE)
    size_field = header[124:136]
    if len(header) != tarfile.BLOCKSIZE or not re.fullmatch(rb"[0-7]{11}\x00", size_field):
        raise RuntimeTrustError("invalid_runtime_member")
    size = int(size_field[:-1], 8)
    if not low <= size <= high:
        raise RuntimeTrustError("invalid_runtime_member")
    expected = tarfile.TarInfo(name)
    expected.size, expected.mode = size, mode
    # No archive-controlled names or tar extensions are interpreted. Exact
    # headers disallow link targets, magic variations, special permissions,
    # PAX/GNU indirection, alternate names, reordering, duplicates, and extras.
    if header != expected.tobuf(format=tarfile.PAX_FORMAT):
        raise RuntimeTrustError("invalid_runtime_member")
    return size


def _padding(source: BinaryIO, size: int) -> None:
    count = (-size) % tarfile.BLOCKSIZE
    if source.read(count) != bytes(count):
        raise RuntimeTrustError("invalid_runtime_padding")


def _json_object(items):
    result = {}
    for key, value in items:
        if key in result:
            raise RuntimeTrustError("invalid_runtime_manifest")
        result[key] = value
    return result


def _parse_manifest(data: bytes, commit: str) -> tuple[int, str, tuple[VerifiedRuntimeBinary, ...]]:
    try:
        obj = json.loads(data.decode("utf-8"), object_pairs_hook=_json_object)
    except (UnicodeError, ValueError, RecursionError):
        raise RuntimeTrustError("invalid_runtime_manifest") from None
    if not isinstance(obj, dict) or set(obj) != {
        "format_version",
        "commit",
        "rust_version",
        "os",
        "architecture",
        "binaries",
    }:
        raise RuntimeTrustError("invalid_runtime_manifest")
    version = obj["format_version"]
    names = _RUNTIME_FORMATS.get(version) if type(version) is int else None
    if names is None:
        raise RuntimeTrustError("invalid_runtime_manifest")
    if not isinstance(obj["commit"], str) or obj["commit"] != commit:
        raise RuntimeTrustError("runtime_commit_mismatch")
    if obj["os"] != "linux" or obj["architecture"] != "x86_64":
        raise RuntimeTrustError("runtime_platform_mismatch")
    rust_version = obj["rust_version"]
    entries = obj["binaries"]
    if (
        not isinstance(rust_version, str)
        or not re.fullmatch(r"rustc [\x20-\x7e]{1,154}", rust_version)
        or not isinstance(entries, list)
        or len(entries) != len(names)
    ):
        raise RuntimeTrustError("invalid_runtime_manifest")
    records = []
    for name, item in zip(names, entries, strict=True):
        if (
            not isinstance(item, dict)
            or set(item) != {"name", "bytes", "sha256"}
            or item["name"] != name
            or type(item["bytes"]) is not int
            or not 4 <= item["bytes"] <= _MAX_BINARY
            or not isinstance(item["sha256"], str)
            or not _SHA256.fullmatch(item["sha256"])
        ):
            raise RuntimeTrustError("invalid_runtime_manifest")
        records.append(VerifiedRuntimeBinary(name, item["bytes"], item["sha256"]))
    return version, rust_version, tuple(records)


def _verify_contents(source: BinaryIO, digest: str, commit: str) -> VerifiedRuntimeBundle:
    size = _member(source, "manifest.json", 0o644, 2, _MAX_MANIFEST)
    data = source.read(size)
    if len(data) != size:
        raise RuntimeTrustError("invalid_runtime_manifest")
    _padding(source, size)
    version, rust_version, records = _parse_manifest(data, commit)
    for item in records:
        _member(source, "bin/" + item.name, 0o755, item.bytes, item.bytes)
        digestor = hashlib.sha256()
        remaining = item.bytes
        while remaining:
            chunk = source.read(min(_CHUNK, remaining))
            if not chunk or (remaining == item.bytes and not chunk.startswith(b"\x7fELF")):
                raise RuntimeTrustError("invalid_runtime_binary")
            digestor.update(chunk)
            remaining -= len(chunk)
        if not hmac.compare_digest(digestor.hexdigest(), item.sha256):
            raise RuntimeTrustError("runtime_binary_digest_mismatch")
        _padding(source, item.bytes)
    # tarfile adds two empty blocks then rounds to a 10 KiB record. Refuse
    # anything else instead of silently accepting trailing data or a second tar.
    end = tarfile.BLOCKSIZE * 2
    end += (-(source.tell() + end)) % tarfile.RECORDSIZE
    if source.read(end + 1) != bytes(end):
        raise RuntimeTrustError("invalid_runtime_padding")
    return VerifiedRuntimeBundle(digest, commit, rust_version, "linux", "x86_64", records, version)
