"""Explicit Linux installer for an independently pinned Memory Rust runtime.

Installation only uses a caller-selected bundle with independent pins, and
never executes the bundle or opens an archive. A standalone destination never
authorizes runtime selection. The CLI's managed v2 setup may mark the pinned
installed read-only frontend for subsequent ordinary show requests.
"""

import ctypes
import errno
import hashlib
import hmac
import io
import json
import os
import re
import secrets
import stat
import tempfile
from contextlib import ExitStack, suppress
from dataclasses import asdict
from pathlib import Path
from typing import BinaryIO

from .rust_runtime_trust import (
    _MAX_MANIFEST,
    VerifiedRuntimeBundle,
    _authenticate_copy,
    _member,
    _padding,
    _plan_runtime_bundle,
    _RuntimeStagePlan,
    verify_runtime_bundle,
)
from .rust_runtime_trust import RuntimeTrustError as RuntimeTrustError

_CHILD = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,79}")
_PROVENANCE = "manifest.json"
_CHUNK = 1024 * 1024


class RuntimeInstallError(ValueError):
    """A fixed path-free installation failure code."""


def install_runtime_bundle(
    bundle: Path,
    destination: Path,
    *,
    expected_sha256: str,
    expected_commit: str,
    required_format: int | None = None,
    native_verifier: Path | None = None,
    native_verifier_sha256: str | None = None,
    native_stage_plan: bool = False,
) -> VerifiedRuntimeBundle:
    """Publish a new owner-only runtime directory once, never replace it.

    The destination's existing parent must be privately controlled by the
    current effective user. This protects against unrelated users, not someone
    who can already modify files as that same user.

    The optional native verifier and its independently trusted executable hash
    select the qualified read-only preflight; publication still reauthenticates
    the original bundle in a new private snapshot before writing any member.
    Explicit native_stage_plan additionally requires the staging-plan protocol;
    its authenticated offsets drive the real stage copy without Python tar
    header parsing. Older pinned verifiers remain compatible when not selected.
    """
    path = Path(destination)
    if not path.is_absolute() or ".." in path.parts or not _CHILD.fullmatch(path.name):
        raise RuntimeInstallError("invalid_runtime_destination")
    native_options = {}
    if native_verifier is not None or native_verifier_sha256 is not None:
        native_options = {
            "native_verifier": native_verifier,
            "native_verifier_sha256": native_verifier_sha256,
        }
    if type(native_stage_plan) is not bool:
        raise RuntimeInstallError("invalid_runtime_stage_selection")
    plan = None
    if native_stage_plan:
        plan = _plan_runtime_bundle(
            bundle,
            expected_sha256=expected_sha256,
            expected_commit=expected_commit,
            native_verifier=native_verifier,
            native_verifier_sha256=native_verifier_sha256,
        )
        verified = plan.verified
    else:
        verified = verify_runtime_bundle(
            bundle,
            expected_sha256=expected_sha256,
            expected_commit=expected_commit,
            **native_options,
        )
    if required_format is not None and verified.format_version != required_format:
        raise RuntimeInstallError("runtime_activation_requires_v2")
    published = False
    try:
        with ExitStack() as stack:
            if required_format == 2:
                # Do not create any managed directory before both pins verify.
                home = _directory_path(path.parent.parent)
                stack.callback(os.close, home)
                try:
                    os.mkdir(path.parent.name, 0o700, dir_fd=home)
                except FileExistsError:
                    pass
            parent = _directory_path(path.parent)
            stack.callback(os.close, parent)
            _check_private(parent)
            try:
                os.stat(path.name, dir_fd=parent, follow_symlinks=False)
            except FileNotFoundError:
                pass
            else:
                raise RuntimeInstallError("runtime_destination_exists")
            snapshot = stack.enter_context(
                tempfile.SpooledTemporaryFile(max_size=2 * _CHUNK, mode="w+b")
            )
            # Read the same digest again into our own spool. A substituted
            # download cannot supply different bytes after verification.
            _authenticate_copy(bundle, snapshot, verified.archive_sha256)
            if plan is not None and snapshot.tell() != plan.archive_bytes:
                raise RuntimeTrustError("invalid_runtime_native_stage_plan")
            snapshot.seek(0)
            stage_name = ".memory-runtime-" + secrets.token_hex(16)
            os.mkdir(stage_name, mode=0o700, dir_fd=parent)
            stage = bins = None
            try:
                stage = os.open(stage_name, _directory_flags(), dir_fd=parent)
                _check_private(stage)
                os.mkdir("bin", 0o700, dir_fd=stage)
                bins = os.open("bin", _directory_flags(), dir_fd=stage)
                _check_private(bins)
                if plan is None:
                    provenance = _populate(
                        snapshot, verified, stage, bins, managed=required_format == 2
                    )
                else:
                    provenance = _populate_plan(
                        snapshot, plan, stage, bins, managed=required_format == 2
                    )
                os.fsync(bins)
                os.fsync(stage)
                _require_same_parent(path.parent, parent)
                if not _same_directory(parent, stage_name, stage):
                    raise RuntimeInstallError("runtime_stage_changed")
                if required_format == 2:
                    _publish_managed_pin(parent, provenance)
                _publish(parent, stage_name, path.name)
                published = True
                os.fsync(parent)
                _require_same_parent(path.parent, parent, after_publish=True)
                if not _same_directory(parent, path.name, stage):
                    raise RuntimeInstallError("runtime_install_location_unconfirmed")
            finally:
                if not published:
                    with suppress(OSError):
                        if stage is None:
                            os.rmdir(stage_name, dir_fd=parent)
                        else:
                            _clean_stage(parent, stage_name, stage, bins, verified)
                if bins is not None:
                    os.close(bins)
                if stage is not None:
                    os.close(stage)
    except OSError:
        code = "runtime_install_durability_unconfirmed" if published else "runtime_install_failed"
        raise RuntimeInstallError(code) from None
    return verified


def _directory_flags() -> int:
    return os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC


def _directory_path(path: Path) -> int:
    """Walk each existing component without following any symlink."""
    fd = os.open("/", _directory_flags())
    try:
        for component in path.parts[1:]:
            child = os.open(component, _directory_flags(), dir_fd=fd)
            os.close(fd)
            fd = child
        return fd
    except BaseException:
        os.close(fd)
        raise


def _check_private(fd: int) -> None:
    st = os.fstat(fd)
    if st.st_uid != os.geteuid() or stat.S_IMODE(st.st_mode) != 0o700:
        raise RuntimeInstallError("unsafe_runtime_directory")


def _identity(st):
    return st.st_dev, st.st_ino


def _same_directory(parent: int, entry: str, expected: int) -> bool:
    try:
        st = os.stat(entry, dir_fd=parent, follow_symlinks=False)
    except FileNotFoundError:
        return False
    return stat.S_ISDIR(st.st_mode) and _identity(st) == _identity(os.fstat(expected))


def _require_same_parent(path: Path, parent: int, *, after_publish=False) -> None:
    try:
        reopened = _directory_path(path)
        try:
            _check_private(reopened)
            if _identity(os.fstat(reopened)) == _identity(os.fstat(parent)):
                return
        finally:
            os.close(reopened)
    except (OSError, RuntimeInstallError):
        pass
    code = "runtime_install_location_unconfirmed" if after_publish else "runtime_parent_changed"
    raise RuntimeInstallError(code)


def _populate(
    snapshot: BinaryIO, verified: VerifiedRuntimeBundle, stage: int, bins: int, *, managed: bool
) -> bytes:
    # Headers and payloads in this copy have the exact verified digest. Never
    # pass actual archive-controlled names to filesystem write operations.
    length = _member(snapshot, _PROVENANCE, 0o644, 2, _MAX_MANIFEST)
    snapshot.seek(length, io.SEEK_CUR)
    _padding(snapshot, length)
    for binary in verified.binaries:
        size = _member(snapshot, f"bin/{binary.name}", 0o755, binary.bytes, binary.bytes)
        _write_member(snapshot, size, bins, binary.name)
        _padding(snapshot, size)
    return _write_provenance(verified, stage, managed=managed)


def _populate_plan(
    snapshot: BinaryIO, plan: _RuntimeStagePlan, stage: int, bins: int, *, managed: bool
) -> bytes:
    # The native plan is bound to the reauthenticated archive digest. Only
    # canonical, validated offsets and allowlisted names reach the stage copy.
    for offset, binary in zip(plan.offsets, plan.verified.binaries, strict=True):
        snapshot.seek(offset)
        _write_file(snapshot, binary.bytes, bins, binary.name, 0o500, expected_sha256=binary.sha256)
    return _write_provenance(plan.verified, stage, managed=managed)


def _write_provenance(verified: VerifiedRuntimeBundle, stage: int, *, managed: bool) -> bytes:
    provenance = asdict(verified)
    if managed:
        provenance["purpose"] = "managed_native_show"
    record = json.dumps(provenance, sort_keys=True, indent=2).encode() + b"\n"
    _write_file(io.BytesIO(record), len(record), stage, _PROVENANCE, 0o400)
    return record


def _publish_managed_pin(parent: int, provenance: bytes) -> None:
    # The independently verified release gets an owner-only selection pin
    # outside its installed directory. Replacing a runtime directory and its
    # own receipt cannot select a binary without this separate trust record.
    sha = hashlib.sha256(provenance).hexdigest()
    name = f"trusted-{sha}.pin"
    content = (sha + "\n").encode("ascii")
    try:
        _write_file(io.BytesIO(content), len(content), parent, name, 0o400)
    except FileExistsError:
        flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
        with os.fdopen(os.open(name, flags, dir_fd=parent), "rb") as pin:
            record = os.fstat(pin.fileno())
            if (
                not stat.S_ISREG(record.st_mode)
                or record.st_uid != os.geteuid()
                or stat.S_IMODE(record.st_mode) != 0o400
                or record.st_nlink != 1
                or record.st_size != len(content)
                or pin.read(len(content) + 1) != content
            ):
                raise RuntimeInstallError("runtime_selection_pin_unconfirmed") from None
    os.fsync(parent)


def _write_member(source: BinaryIO, size: int, directory: int, name: str) -> None:
    _write_file(source, size, directory, name, 0o500)


def _write_file(
    source: BinaryIO,
    size: int,
    directory: int,
    name: str,
    mode: int,
    *,
    expected_sha256: str | None = None,
) -> None:
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC
    with os.fdopen(os.open(name, flags, mode, dir_fd=directory), "wb") as target:
        remaining = size
        digest = hashlib.sha256() if expected_sha256 is not None else None
        while remaining:
            chunk = source.read(min(remaining, _CHUNK))
            if not chunk:
                raise RuntimeInstallError("runtime_member_truncated")
            if digest is not None:
                if remaining == size and not chunk.startswith(b"\x7fELF"):
                    raise RuntimeTrustError("invalid_runtime_binary")
                digest.update(chunk)
            target.write(chunk)
            remaining -= len(chunk)
        if digest is not None and not hmac.compare_digest(digest.hexdigest(), expected_sha256):
            raise RuntimeTrustError("runtime_binary_digest_mismatch")
        target.flush()
        os.fchmod(target.fileno(), mode)
        os.fsync(target.fileno())


def _clean_stage(
    parent: int, name: str, stage: int, bins: int | None, verified: VerifiedRuntimeBundle
) -> None:
    # Delete only our known entries; never recurse into a replacement or link.
    if bins is not None and _same_directory(stage, "bin", bins):
        for binary in verified.binaries:
            with suppress(OSError):
                os.unlink(binary.name, dir_fd=bins)
    if bins is None or _same_directory(stage, "bin", bins):
        with suppress(OSError):
            os.rmdir("bin", dir_fd=stage)
    with suppress(OSError):
        os.unlink(_PROVENANCE, dir_fd=stage)
    if _same_directory(parent, name, stage):
        with suppress(OSError):
            os.rmdir(name, dir_fd=parent)


def _publish(parent: int, stage_name: str, destination_name: str) -> None:
    """Linux atomic directory rename with no replacement, no weaker fallback."""
    libc = ctypes.CDLL(None, use_errno=True)
    try:
        rename = libc.renameat2
    except AttributeError:
        raise RuntimeInstallError("runtime_noclobber_unsupported") from None
    rename.argtypes = (
        ctypes.c_int,
        ctypes.c_char_p,
        ctypes.c_int,
        ctypes.c_char_p,
        ctypes.c_uint,
    )
    rename.restype = ctypes.c_int
    rename_noreplace = 1
    if rename(
        parent, os.fsencode(stage_name), parent, os.fsencode(destination_name), rename_noreplace
    ):
        err = ctypes.get_errno()
        if err in (errno.EEXIST, errno.ENOTEMPTY):
            raise RuntimeInstallError("runtime_destination_exists")
        if err in (errno.ENOSYS, errno.EINVAL, errno.EOPNOTSUPP):
            raise RuntimeInstallError("runtime_noclobber_unsupported")
        raise RuntimeInstallError("runtime_install_failed")
