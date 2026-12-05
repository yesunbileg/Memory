"""Cheap, fail-closed selection for a locally installed native show reader.

The managed receipt was published by the offline installer after checking
independently trusted, explicit bundle pins. Its owner and the running
application are a single local trust boundary; an attacker with this same UID
can already edit the Python environment or archive. No archive, installer
TAR, PATH entry, or adjacent external checksum can authorize a native binary.
"""

import os
import sys

_FORMAT = 2
_NAME = "memory-rust-cli"
_UNKNOWN_CHAT = (
    b'{"error": {"code": "invalid_configuration", "message": '
    b'"Invalid input or configuration; check the selected archive and command arguments."}}\n'
)


def managed_runtime():
    from pathlib import Path

    return Path.home() / ".ai-memory-runtime" / "native-show-v2"


def _request(args):
    from pathlib import Path

    if len(args) == 2 and args[0] == "show":
        path, cid = os.environ.get("AI_MEMORY_DB", "data/conversations.sqlite"), args[1]
    elif len(args) == 4 and args[0] == "--db" and args[2] == "show":
        path, cid = args[1], args[3]
    elif len(args) == 3 and args[0].startswith("--db=") and args[1] == "show":
        path, cid = args[0][5:], args[2]
    else:
        return None
    if not path or not cid or path.startswith("-") or cid.startswith("-"):
        return None
    return Path(path).expanduser().absolute(), cid


def _protected(path, uid):
    import stat

    parent = path.parent
    if parent.resolve(strict=True) != parent:
        return False
    identities = []
    for index, ancestor in enumerate((parent, *parent.parents)):
        record = ancestor.lstat()
        if (
            not stat.S_ISDIR(record.st_mode)
            or record.st_uid not in {0, uid}
            or (record.st_mode & 0o022 and not record.st_mode & stat.S_ISVTX)
            or (index == 0 and (record.st_uid != uid or record.st_mode & 0o222))
        ):
            return False
        identities.append((record.st_dev, record.st_ino, record.st_mode, record.st_uid))
    for name in (path, path.with_name(path.name + "-wal"), path.with_name(path.name + "-shm")):
        record = name.lstat()
        if (
            record.st_uid != uid
            or not stat.S_ISREG(record.st_mode)
            or record.st_mode & 0o277
            or record.st_nlink != 1
        ):
            return False
        identities.append((record.st_dev, record.st_ino, record.st_mode, record.st_uid))
    return tuple(identities)


def _private_directory(path, uid, stack):
    import stat

    if not path.is_absolute() or ".." in path.parts:
        raise ValueError
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY | os.O_CLOEXEC
    current = os.open("/", flags)
    stack.callback(os.close, current)
    for name in path.parts[1:]:
        child = os.open(name, flags, dir_fd=current)
        stack.callback(os.close, child)
        record = os.fstat(child)
        if record.st_uid not in {0, uid} or (
            record.st_mode & 0o022 and not record.st_mode & stat.S_ISVTX
        ):
            raise ValueError
        current = child
    record = os.fstat(current)
    if record.st_uid != uid or stat.S_IMODE(record.st_mode) != 0o700:
        raise ValueError
    return current


def _file(directory, name, uid, mode, limit, stack):
    import stat

    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
    stream = stack.enter_context(os.fdopen(os.open(name, flags, dir_fd=directory), "rb"))
    record = os.fstat(stream.fileno())
    if (
        record.st_uid != uid
        or not stat.S_ISREG(record.st_mode)
        or stat.S_IMODE(record.st_mode) != mode
        or record.st_nlink != 1
        or not 1 <= record.st_size <= limit
    ):
        raise ValueError
    return stream, record.st_size


def _receipt(record):
    import re

    if (
        type(record) is not dict
        or record.get("format_version") != _FORMAT
        or record.get("purpose") != "managed_native_show"
        or not re.fullmatch(r"[0-9a-f]{40}", record.get("commit", ""))
        or not re.fullmatch(r"[0-9a-f]{64}", record.get("archive_sha256", ""))
        or record.get("os") != "linux"
        or record.get("architecture") != "x86_64"
    ):
        raise ValueError
    matches = [row for row in record.get("binaries", ()) if row.get("name") == _NAME]
    if len(matches) != 1:
        raise ValueError
    item = matches[0]
    if (
        type(item.get("bytes")) is not int
        or not 4 <= item["bytes"] <= 32 * 1024 * 1024
        or not re.fullmatch(r"[0-9a-f]{64}", item.get("sha256", ""))
    ):
        raise ValueError
    return item["bytes"], item["sha256"]


def _sealed_native(path, uid, stack):
    import fcntl
    import hashlib
    import json
    import stat

    managed = _private_directory(path.parent, uid, stack)
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
    runtime = os.open(path.name, flags, dir_fd=managed)
    stack.callback(os.close, runtime)
    rt = os.fstat(runtime)
    if rt.st_uid != uid or stat.S_IMODE(rt.st_mode) != 0o700:
        raise ValueError
    receipt, length = _file(runtime, "manifest.json", uid, 0o400, 16 * 1024, stack)
    data = receipt.read(length + 1)
    if len(data) != length:
        raise ValueError
    envelope = hashlib.sha256(data).hexdigest()
    trusted, size = _file(managed, f"trusted-{envelope}.pin", uid, 0o400, 65, stack)
    if size != 65 or trusted.read(66) != (envelope + "\n").encode("ascii"):
        raise ValueError
    size, wanted = _receipt(json.loads(data))

    bins = os.open("bin", flags, dir_fd=runtime)
    stack.callback(os.close, bins)
    ds = os.fstat(bins)
    if ds.st_uid != uid or stat.S_IMODE(ds.st_mode) != 0o700:
        raise ValueError
    source, length = _file(bins, _NAME, uid, 0o500, size, stack)
    if length != size:
        raise ValueError
    native = os.memfd_create(_NAME, os.MFD_ALLOW_SEALING | os.MFD_CLOEXEC)
    stack.callback(os.close, native)
    digest = hashlib.sha256()
    with os.fdopen(native, "wb", closefd=False) as output:
        remaining = size
        while remaining:
            block = source.read(min(remaining, 1024 * 1024))
            if not block or (remaining == size and not block.startswith(b"\x7fELF")):
                raise ValueError
            digest.update(block)
            output.write(block)
            remaining -= len(block)
        if source.read(1) or digest.hexdigest() != wanted:
            raise ValueError
    os.fchmod(native, 0o500)
    fcntl.fcntl(
        native,
        # Linux fcntl ABI (some Python builds omit the header constants).
        getattr(fcntl, "F_ADD_SEALS", 1033),
        getattr(fcntl, "F_SEAL_WRITE", 8)
        | getattr(fcntl, "F_SEAL_GROW", 4)
        | getattr(fcntl, "F_SEAL_SHRINK", 2)
        | getattr(fcntl, "F_SEAL_SEAL", 1),
    )
    return native


def _unchanged(path, uid, before):
    try:
        return _protected(path, uid) == before
    except (OSError, RuntimeError):
        return False


def _archive_changed():
    print(
        '{"error":{"code":"native_show_archive_changed",'
        '"message":"Archive changed during the read; retry the command."}}'
    )
    return 1


def _native(args):
    if (
        sys.platform != "linux"
        or os.uname().machine != "x86_64"
        or not hasattr(os, "memfd_create")
        or os.geteuid() == 0
        or "show" not in args
    ):
        return None
    from contextlib import ExitStack

    try:
        request = _request(args)
        if request is None:
            return None
        db, cid = request
        uid = os.geteuid()
        before = _protected(db, uid)
    except (OSError, RuntimeError, ValueError):
        return None
    if not before:
        return None
    result = None
    selected = False
    try:
        with ExitStack() as stack:
            descriptor = _sealed_native(managed_runtime(), uid, stack)
            if not _unchanged(db, uid, before):
                return _archive_changed()
            import subprocess

            # After selecting this protected archive and executable, never
            # retry via the legacy Store, which opens the database for writes.
            selected = True
            try:
                result = subprocess.run(
                    [_NAME, "--db", os.fspath(db), "show", cid],
                    executable=f"/proc/self/fd/{descriptor}",
                    pass_fds=(descriptor,),
                    env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
                    capture_output=True,
                    check=False,
                    timeout=2,
                )
            except subprocess.TimeoutExpired:
                pass
    except (AttributeError, OSError, RuntimeError, TypeError, ValueError):
        pass
    # Do not release the candidate's bytes or reopen via legacy until the
    # observed identities still match. Rust independently gates its own read.
    if not _unchanged(db, uid, before):
        return _archive_changed()
    if result is not None and not result.stderr:
        if result.returncode == -2:
            return 130
        if (result.returncode == 0 and result.stdout) or (
            result.returncode == 1 and result.stdout == _UNKNOWN_CHAT
        ):
            sys.stdout.buffer.write(result.stdout)
            return result.returncode
    if selected:
        print(
            '{"error":{"code":"native_show_unavailable",'
            '"message":"The native reader could not complete this protected read. '
            'The archive was not reopened for writing."}}'
        )
        return 1
    return None


def main(argv=None):
    args = sys.argv[1:] if argv is None else argv
    try:
        status = _native(args)
    except KeyboardInterrupt:
        return 130
    if status is not None:
        return status if status >= 0 else 128 - status
    from .cli import main as legacy

    return legacy(args)
