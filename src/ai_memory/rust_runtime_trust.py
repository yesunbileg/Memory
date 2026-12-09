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


@dataclass(frozen=True)
class _RuntimeStagePlan:
    verified: VerifiedRuntimeBundle
    manifest_bytes: int
    archive_bytes: int
    offsets: tuple[int, ...]


def _check_bundle_pins(digest: str, commit: str) -> None:
    if (
        not isinstance(digest, str)
        or not _SHA256.fullmatch(digest)
        or not isinstance(commit, str)
        or not _COMMIT.fullmatch(commit)
    ):
        raise RuntimeTrustError("invalid_trust_pin")
    if sys.platform != "linux" or platform.machine() != "x86_64":
        raise RuntimeTrustError("unsupported_host")


def _check_native_pin(verifier, digest) -> None:
    if (
        not isinstance(verifier, Path)
        or not isinstance(digest, str)
        or not _SHA256.fullmatch(digest)
    ):
        raise RuntimeTrustError("invalid_native_verifier_pin")


def verify_runtime_bundle(
    path: Path,
    *,
    expected_sha256: str,
    expected_commit: str,
    native_verifier: Path | None = None,
    native_verifier_sha256: str | None = None,
) -> VerifiedRuntimeBundle:
    """Authenticate one bounded CI bundle on its supported Linux x86-64 host.

    Native verification is opt-in: the caller must independently trust and pin
    the verifier executable, not a helper supplied by the bundle being checked.
    No PATH/environment discovery, and no fallback after explicit selection.
    """
    _check_bundle_pins(expected_sha256, expected_commit)
    if native_verifier is not None or native_verifier_sha256 is not None:
        _check_native_pin(native_verifier, native_verifier_sha256)
        return _verify_native(
            path, expected_sha256, expected_commit, native_verifier, native_verifier_sha256
        )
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


_NATIVE_PROTOCOL = b"memory-rust-runtime-verify-v1\n"
_STAGE_PLAN_PROTOCOL = b"memory-rust-runtime-stage-plan-v1\n"
_NATIVE_REFUSALS = frozenset(
    {
        b"invalid_trust_pin\n",
        b"unsupported_host\n",
        b"runtime_unavailable\n",
        b"unsafe_runtime_file\n",
        b"runtime_changed\n",
        b"runtime_digest_mismatch\n",
        b"invalid_runtime_member\n",
        b"invalid_runtime_manifest\n",
        b"runtime_commit_mismatch\n",
        b"runtime_platform_mismatch\n",
        b"invalid_runtime_binary\n",
        b"runtime_binary_digest_mismatch\n",
        b"invalid_runtime_padding\n",
    }
)


def _seal_verifier(path: Path, expected: str) -> int:
    """Copy only a separately pinned trusted ELF into an immutable executable FD."""
    import fcntl

    from ._sealed_memfd import create_sealable_memfd

    if not path.is_absolute() or sys.platform != "linux":
        raise RuntimeTrustError("runtime_native_verifier_unavailable")
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
    source = os.open(path, flags)
    native = None
    try:
        before = os.fstat(source)
        if (
            not stat.S_ISREG(before.st_mode)
            or before.st_nlink != 1
            or before.st_uid not in {0, os.geteuid()}
            or before.st_mode & 0o6022
            or not before.st_mode & stat.S_IXUSR
            or not 4 <= before.st_size <= _MAX_BINARY
        ):
            raise RuntimeTrustError("runtime_native_verifier_unavailable")
        native = create_sealable_memfd("memory-runtime-verify")
        with (
            os.fdopen(source, "rb", closefd=False) as src,
            os.fdopen(native, "w+b", closefd=False) as copy,
        ):
            remaining = before.st_size
            while remaining:
                chunk = src.read(min(remaining, _CHUNK))
                if not chunk or (remaining == before.st_size and not chunk.startswith(b"\x7fELF")):
                    raise RuntimeTrustError("runtime_native_verifier_unavailable")
                copy.write(chunk)
                remaining -= len(chunk)
            if src.read(1) or _stamp(os.fstat(source)) != _stamp(before):
                raise RuntimeTrustError("runtime_native_verifier_unavailable")
            copy.flush()
            os.fchmod(native, 0o500)
            seals = (
                getattr(fcntl, "F_SEAL_WRITE", 8)
                | getattr(fcntl, "F_SEAL_GROW", 4)
                | getattr(fcntl, "F_SEAL_SHRINK", 2)
                | getattr(fcntl, "F_SEAL_SEAL", 1)
            )
            fcntl.fcntl(native, getattr(fcntl, "F_ADD_SEALS", 1033), seals)
            if fcntl.fcntl(native, getattr(fcntl, "F_GET_SEALS", 1034)) & seals != seals:
                raise RuntimeTrustError("runtime_native_verifier_unavailable")
            copy.seek(0)
            digest = hashlib.file_digest(copy, "sha256").hexdigest()
            if not hmac.compare_digest(digest, expected):
                raise RuntimeTrustError("runtime_native_verifier_digest_mismatch")
        os.lseek(native, 0, os.SEEK_SET)
        result, native = native, None
        return result
    finally:
        os.close(source)
        if native is not None:
            os.close(native)


def _native_receipt(data: bytes, digest: str, commit: str) -> VerifiedRuntimeBundle:
    """Validate the exact success schema and pins, not the archive a second time."""
    if not 2 <= len(data) <= _MAX_MANIFEST or not data.endswith(b"\n") or data.count(b"\n") != 1:
        raise RuntimeTrustError("invalid_runtime_native_receipt")
    try:
        obj = json.loads(data.decode("utf-8"), object_pairs_hook=_json_object)
        if not isinstance(obj, dict) or obj.pop("archive_sha256", None) != digest:
            raise RuntimeTrustError("invalid_runtime_native_receipt")
        version, rust_version, records = _validate_manifest(obj, commit)
    except (UnicodeError, ValueError, RecursionError):
        raise RuntimeTrustError("invalid_runtime_native_receipt") from None
    return VerifiedRuntimeBundle(digest, commit, rust_version, "linux", "x86_64", records, version)


def _native_stage_receipt(data: bytes, digest: str, commit: str) -> _RuntimeStagePlan:
    """Accept only a bounded, canonical, contiguous staging plan for the pinned archive."""
    code = "invalid_runtime_native_stage_plan"
    if not 2 <= len(data) <= _MAX_MANIFEST or not data.endswith(b"\n") or data.count(b"\n") != 1:
        raise RuntimeTrustError(code)
    try:
        obj = json.loads(data.decode("utf-8"), object_pairs_hook=_json_object)
        if not isinstance(obj, dict) or set(obj) != {
            "receipt",
            "manifest_bytes",
            "archive_bytes",
            "offsets",
        }:
            raise RuntimeTrustError(code)
        receipt = json.dumps(obj["receipt"], separators=(",", ":")).encode() + b"\n"
        verified = _native_receipt(receipt, digest, commit)
        manifest_bytes, archive_bytes, offsets = (
            obj["manifest_bytes"],
            obj["archive_bytes"],
            obj["offsets"],
        )
        if (
            type(manifest_bytes) is not int
            or not 2 <= manifest_bytes <= _MAX_MANIFEST
            or type(archive_bytes) is not int
            or not tarfile.RECORDSIZE <= archive_bytes <= _MAX_ARCHIVE
            or not isinstance(offsets, list)
            or len(offsets) != len(verified.binaries)
        ):
            raise RuntimeTrustError(code)
        block = tarfile.BLOCKSIZE
        cursor = block + ((manifest_bytes + block - 1) // block) * block
        for offset, binary in zip(offsets, verified.binaries, strict=True):
            if type(offset) is not int or offset != cursor + block:
                raise RuntimeTrustError(code)
            cursor = offset + ((binary.bytes + block - 1) // block) * block
        end = cursor + 2 * block
        record = tarfile.RECORDSIZE
        if archive_bytes != ((end + record - 1) // record) * record:
            raise RuntimeTrustError(code)
    except (UnicodeError, ValueError, RecursionError):
        raise RuntimeTrustError(code) from None
    return _RuntimeStagePlan(verified, manifest_bytes, archive_bytes, tuple(offsets))


def _plan_runtime_bundle(
    path: Path,
    *,
    expected_sha256: str,
    expected_commit: str,
    native_verifier: Path | None,
    native_verifier_sha256: str | None,
) -> _RuntimeStagePlan:
    """Use an independently pinned verifier; never fall back after plan selection."""
    _check_bundle_pins(expected_sha256, expected_commit)
    _check_native_pin(native_verifier, native_verifier_sha256)
    data = _invoke_native(
        path,
        expected_sha256,
        expected_commit,
        native_verifier,
        native_verifier_sha256,
        stage_plan=True,
    )
    return _native_stage_receipt(data, expected_sha256, expected_commit)


def _verify_native(
    path: Path, digest: str, commit: str, verifier: Path, verifier_digest: str
) -> VerifiedRuntimeBundle:
    return _native_receipt(
        _invoke_native(path, digest, commit, verifier, verifier_digest), digest, commit
    )


def _invoke_native(
    path: Path,
    digest: str,
    commit: str,
    verifier: Path,
    verifier_digest: str,
    *,
    stage_plan: bool = False,
) -> bytes:
    """Use one authenticated executable descriptor for probe and operation."""
    import subprocess

    try:
        native = _seal_verifier(verifier, verifier_digest)
        try:
            executable = f"/proc/self/fd/{native}"

            def invoke(args):
                return subprocess.run(
                    ["memory-rust-runtime-verify", *args],
                    executable=executable,
                    pass_fds=(native,),
                    env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    check=False,
                    timeout=120,
                )

            protocol_arg = (
                "--runtime-stage-plan-protocol" if stage_plan else "--runtime-verify-protocol"
            )
            protocol = _STAGE_PLAN_PROTOCOL if stage_plan else _NATIVE_PROTOCOL
            probe = invoke([protocol_arg])
            if probe.returncode != 0 or probe.stderr or probe.stdout != protocol:
                raise RuntimeTrustError("runtime_native_verifier_protocol_mismatch")
            args = [os.fspath(path), digest, commit]
            if stage_plan:
                args.insert(0, "--runtime-stage-plan")
            result = invoke(args)
        finally:
            os.close(native)
    except RuntimeTrustError:
        raise
    except (OSError, ValueError, subprocess.SubprocessError):
        raise RuntimeTrustError("runtime_native_verifier_unavailable") from None
    if result.returncode == 1 and not result.stdout and result.stderr in _NATIVE_REFUSALS:
        raise RuntimeTrustError(result.stderr.decode("ascii").rstrip("\n"))
    if result.returncode != 0 or result.stderr:
        raise RuntimeTrustError("runtime_native_verifier_failed")
    return result.stdout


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
    return _validate_manifest(obj, commit)


def _validate_manifest(obj, commit: str) -> tuple[int, str, tuple[VerifiedRuntimeBinary, ...]]:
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
