"""Browser-owned Native Messaging channel. No network, user secrets or transcript logs."""

import argparse
import json
import os
import re
import shlex
import sqlite3
import stat
import struct
import sys
import tempfile
from contextlib import closing
from pathlib import Path

from .archive_files import workspace_for
from .diagnostics import PublicInputError
from .ingest import DOT_WEB_ADAPTER, MAX_BODY_BYTES, ArchiveChanged, save_packet
from .store import Store

_BROWSER_DIRECTORIES = {
    "brave": "BraveSoftware/Brave-Browser",
    "chrome": "google-chrome",
    "chromium": "chromium",
}


def _install(path: Path, content: bytes, mode: int):
    """Create exclusively. Never overwrite an existing or foreign host registration."""
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    try:
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode)
    except FileExistsError:
        if (
            path.is_symlink()
            or not path.is_file()
            or path.stat().st_uid != os.getuid()
            or stat.S_IMODE(path.stat().st_mode) != mode
            or path.stat().st_size != len(content)
            or path.read_bytes() != content
        ):
            raise PublicInputError(
                "Existing native host files differ. They were not replaced."
            ) from None
        return
    with os.fdopen(fd, "wb") as stream:
        stream.write(content)
        stream.flush()
        os.fsync(stream.fileno())


def _install_discovery(
    executable: Path, launcher: bytes, manifest_file: Path, manifest: dict
) -> bool:
    """Register the immutable discovery alias, or report that another archive owns it."""
    content = (json.dumps(manifest, indent=2) + "\n").encode()
    try:
        _install(executable, launcher, 0o700)
        _install(manifest_file, content, 0o600)
    except PublicInputError:
        return False
    return True


def _launcher(args: list[str]) -> bytes:
    return ("#!/bin/sh\nexec " + shlex.join(args) + ' "$@"\n').encode()


def _owned_bytes(path: Path, mode: int) -> bytes:
    """Read a small existing registration file without following links."""
    message = "Native repair requires existing owned registration files with original settings."
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as stream:
            info = os.fstat(stream.fileno())
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != os.getuid()
                or stat.S_IMODE(info.st_mode) != mode
                or info.st_size > 65_536
            ):
                raise PublicInputError(message)
            return stream.read(65_537)
    except OSError:
        raise PublicInputError(message) from None


def _repair_candidate(path: Path, args: list[str]) -> tuple[Path, bytes, bytes]:
    previous = _owned_bytes(path, 0o700)
    prefix, suffix = b"#!/bin/sh\nexec ", b' "$@"\n'
    try:
        if not previous.startswith(prefix) or not previous.endswith(suffix):
            raise ValueError
        old_args = shlex.split(previous[len(prefix) : -len(suffix)].decode())
        if (
            not old_args
            or not Path(old_args[0]).is_absolute()
            or old_args[1:] != args[1:]
            or previous != _launcher(old_args)
        ):
            raise ValueError
    except (UnicodeError, ValueError):
        raise PublicInputError(
            "Existing native launcher is not the original generated launcher for this archive."
        ) from None
    return path, previous, _launcher(args)


def _replace_launcher(path: Path, previous: bytes, replacement: bytes):
    if previous == replacement:
        return
    fd, name = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    temporary = Path(name)
    try:
        with os.fdopen(fd, "wb") as stream:
            os.fchmod(stream.fileno(), 0o700)
            stream.write(replacement)
            stream.flush()
            os.fsync(stream.fileno())
        if _owned_bytes(path, 0o700) != previous:
            raise PublicInputError("Native launcher changed while it was being repaired.")
        os.replace(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


def register(
    db_path: Path,
    extension_id: str,
    browser: str,
    user_data_dir: Path | None = None,
    *,
    repair: bool = False,
):
    if not re.fullmatch(r"[a-p]{32}", extension_id):
        raise PublicInputError("Use the 32-letter ID displayed by the installed extension.")
    if not sys.platform.startswith("linux"):
        raise PublicInputError(
            "Automatic native host registration currently supports Linux Chrome/Chromium."
        )
    if browser not in _BROWSER_DIRECTORIES:
        raise PublicInputError("Choose brave, chrome or chromium.")
    db_path = Path(db_path).expanduser().resolve()
    if repair:
        archive_id = _read_archive_identity(db_path)
    else:
        with Store(db_path) as store:
            archive_id = store.archive_instance_id()
    if not isinstance(archive_id, str) or not re.fullmatch(r"[0-9a-f]{32}", archive_id):
        raise PublicInputError("Unsupported archive identity.")
    host_name = "org.ai_memory.archive_" + archive_id
    origin = f"chrome-extension://{extension_id}/"
    directory = workspace_for(db_path) / "native" / extension_id
    if directory.resolve() != directory:
        raise PublicInputError("Use a private archive directory, not a symbolic link.")
    executable = directory / "host"
    descriptor = directory / "extension-connection.json"
    config_home = Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config")
    folder = _BROWSER_DIRECTORIES[browser]
    root = (
        user_data_dir.expanduser().resolve() if user_data_dir is not None else config_home / folder
    )
    manifest_file = root / "NativeMessagingHosts" / (host_name + ".json")
    args = [sys.executable, "-m", "ai_memory.native", str(db_path), archive_id, origin]
    manifest = {
        "name": host_name,
        "description": "AI Memory local archive",
        "path": str(executable),
        "type": "stdio",
        "allowed_origins": [origin],
    }
    pair = {
        "schema": 2,
        "application": "ai-memory",
        "transport": "native",
        "native_host": host_name,
        "archive_instance_id": archive_id,
    }
    discovery_host = "org.ai_memory.connect_" + extension_id
    discovery_executable = directory / "discovery"
    discovery_manifest_file = root / "NativeMessagingHosts" / (discovery_host + ".json")
    discovery_args = [
        sys.executable,
        "-m",
        "ai_memory.native",
        "--discover",
        str(db_path),
        archive_id,
        origin,
    ]
    discovery_manifest = {
        "name": discovery_host,
        "description": "AI Memory local archive discovery",
        "path": str(discovery_executable),
        "type": "stdio",
        "allowed_origins": [origin],
    }
    manifest_bytes = (json.dumps(manifest, indent=2) + "\n").encode()
    pair_bytes = (json.dumps(pair, indent=2) + "\n").encode()
    if repair:
        if (
            _owned_bytes(manifest_file, 0o600) != manifest_bytes
            or _owned_bytes(descriptor, 0o600) != pair_bytes
        ):
            raise PublicInputError("Native repair cannot change the registered archive or origin.")
        candidates = [_repair_candidate(executable, args)]
        discovery_bytes = (json.dumps(discovery_manifest, indent=2) + "\n").encode()
        try:
            auto_connect = _owned_bytes(discovery_manifest_file, 0o600) == discovery_bytes
        except PublicInputError:
            auto_connect = False
        # Another archive can own the discovery alias; leave it untouched.
        if auto_connect:
            candidates.append(_repair_candidate(discovery_executable, discovery_args))
        for candidate in candidates:
            _replace_launcher(*candidate)
    else:
        _install(executable, _launcher(args), 0o700)
        _install(manifest_file, manifest_bytes, 0o600)
        _install(descriptor, pair_bytes, 0o600)
        auto_connect = _install_discovery(
            discovery_executable,
            _launcher(discovery_args),
            discovery_manifest_file,
            discovery_manifest,
        )
    return {
        "connection_file": str(descriptor),
        "transport": "native",
        "browser": browser,
        "auto_connect": auto_connect,
    }


def _read_archive_identity(db: Path) -> str | None:
    if not db.is_file() or db.is_symlink():
        return None
    # Probe before Store() can initialize, migrate or chmod an unrelated file at
    # the previous path. Then recheck on the connection that performs the write.
    try:
        with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as probe:
            row = probe.execute(
                "SELECT value FROM settings WHERE key='archive_instance_id'"
            ).fetchone()
            value = json.loads(row[0]) if row is not None else None
            return value if isinstance(value, str) else None
    except (sqlite3.DatabaseError, ValueError):
        return None


def _archive_unchanged(db: Path, archive_id: str) -> bool:
    return _read_archive_identity(db) == archive_id


def _handle(args, stream):
    if args.origin != args.allowed_origin:
        return {"error": "unauthorized"}
    size = struct.unpack("=I", stream.read(4))[0]
    if size > MAX_BODY_BYTES:
        return {"error": "body_too_large"}
    raw = stream.read(size)
    if len(raw) != size:
        return {"error": "invalid_payload"}
    packet = json.loads(raw.decode("utf-8"))
    if args.discover:
        if packet != {"op": "discover"}:
            return {"error": "invalid_payload"}
    elif not isinstance(packet, dict) or packet.get("archive_instance_id") != args.archive_id:
        return {"error": "archive_changed"}
    if not _archive_unchanged(args.db, args.archive_id):
        return {"error": "archive_changed"}
    if not args.discover and packet.get("op") == "discover":
        return {"error": "invalid_payload"}
    if args.discover or packet.get("op") == "check":
        return {
            "status": "ok",
            "service": "ai-memory",
            "schema": 2,
            "archive_instance_id": args.archive_id,
        }
    with Store(args.db) as store:
        if store.get_setting("archive_instance_id") != args.archive_id:
            return {"error": "archive_changed"}
        result = save_packet(store, packet)
        if packet.get("adapter") != DOT_WEB_ADAPTER and (result["created"] or result["updated"]):
            from .auto_publish import kick_sync

            kick_sync(store)
        return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--discover", action="store_true")
    parser.add_argument("db", type=Path)
    parser.add_argument("archive_id")
    parser.add_argument("allowed_origin")
    parser.add_argument("origin")
    args = parser.parse_args()
    try:
        result = _handle(args, sys.stdin.buffer)
    except ArchiveChanged:
        result = {"error": "archive_changed"}
    except (ValueError, TypeError, UnicodeError, RecursionError, struct.error):
        result = {"error": "invalid_payload"}
    except Exception:
        result = {"error": "archive_unavailable"}
    encoded = json.dumps(result, separators=(",", ":")).encode("ascii")
    sys.stdout.buffer.write(struct.pack("=I", len(encoded)) + encoded)


if __name__ == "__main__":
    main()
