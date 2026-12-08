"""Browser-owned Native Messaging channel. No network, user secrets or transcript logs."""

import argparse
import hashlib
import json
import os
import re
import shlex
import sqlite3
import stat
import struct
import sys
import tempfile
from contextlib import closing, contextmanager
from pathlib import Path

from .archive_files import workspace_for
from .diagnostics import PublicInputError
from .ingest import (
    DOT_WEB_ADAPTER,
    MAX_BODY_BYTES,
    ArchiveChanged,
    _normalize_packet,
    _verified_capture_accounts,
    save_packet,
)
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
    executable: Path, launcher: bytes, manifest_file: Path, manifest: bytes
) -> bool:
    """Register the immutable discovery alias, or report that another archive owns it."""
    try:
        _install(executable, launcher, 0o700)
        _install(manifest_file, manifest, 0o600)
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
                or info.st_nlink != 1
                or info.st_size > 65_536
            ):
                raise PublicInputError(message)
            return stream.read(65_537)
    except OSError:
        raise PublicInputError(message) from None


def _repair_candidate(
    path: Path, args: list[str], *, ordinary: list[str] | None = None, rendered=None
) -> tuple[Path, bytes, bytes]:
    previous = _owned_bytes(path, 0o700)
    suffix = b' "$@"\n'
    try:
        exec_lines = [
            line for line in previous.splitlines(keepends=True) if line.startswith(b"exec ")
        ]
        if len(exec_lines) != 1 or not exec_lines[0].endswith(suffix):
            raise ValueError
        old_args = shlex.split(exec_lines[0][len(b"exec ") : -len(suffix)].decode())
        selected_ordinary = ordinary is not None and _ordinary_launcher_matches(old_args, ordinary)
        if (
            not old_args
            or not Path(old_args[0]).is_absolute()
            or not (old_args[1:] == (ordinary or args)[1:] or selected_ordinary)
            or previous
            != (_ordinary_launcher_bytes(old_args) if selected_ordinary else _launcher(old_args))
        ):
            raise ValueError
    except (UnicodeError, ValueError):
        raise PublicInputError(
            "Existing native launcher is not the original generated launcher for this archive."
        ) from None
    if selected_ordinary and args[1] != "--ordinary-native-stdio":
        raise PublicInputError(
            "Native repair requires the bundled Rust host for this existing registration."
        )
    return (
        path,
        previous,
        rendered
        if rendered is not None
        else (_ordinary_launcher_bytes(args) if ordinary is not None else _launcher(args)),
    )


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


def _repair_launchers(candidates):
    """Best-effort rollback of only this repair's exact replaced launchers."""
    attempted = []
    try:
        for path, previous, replacement in candidates:
            if previous == replacement:
                continue
            attempted.append((path, previous, replacement))
            _replace_launcher(path, previous, replacement)
    except BaseException:
        for path, previous, replacement in reversed(attempted):
            try:
                _replace_launcher(path, replacement, previous)
            except (OSError, PublicInputError):
                # Another owner-visible edit is not ours to roll back.
                pass
        raise


def _ordinary_launcher_matches(previous, legacy):
    mode = "discover" if "--discover" in legacy[3:-3] else "paired"
    return (
        len(previous) == 8
        and previous[1:3] == ["--ordinary-native-stdio", mode]
        and re.fullmatch(r"[0-9a-f]{64}", previous[3])
        and Path(previous[4]).is_absolute()
        and previous[-3:] == legacy[-3:]
    )


def _ordinary_launcher(legacy, helper):
    if helper is None:
        return legacy
    binary, digest = helper
    mode = "discover" if "--discover" in legacy[3:-3] else "paired"
    return [binary, "--ordinary-native-stdio", mode, digest, legacy[0], *legacy[-3:]]


def _ordinary_launcher_bytes(args):
    if args[1] != "--ordinary-native-stdio":
        return _launcher(args)
    binary, _, mode, digest, python, path, archive, origin = args
    unavailable = [
        python,
        "-m",
        "ai_memory.native",
        "--ordinary-unavailable",
        mode,
        path,
        archive,
        origin,
    ]
    checked = shlex.quote(binary)
    # Hash before exec as well as inside the native helper. If the package
    # executable is absent or changed, only a fail-closed parser can run.
    preflight = (
        f'if ! [ -x {checked} ] || ! [ "$(/usr/bin/sha256sum < {checked} 2>/dev/null)" '
        f"= '{digest}  -' ]; then\n"
        f'  exec {shlex.join(unavailable)} "$@"\n'
        "fi\n"
    ).encode()
    generated = _launcher(args)
    return generated.replace(b"#!/bin/sh\n", b"#!/bin/sh\n" + preflight, 1)


def _ordinary_new_launcher(path, legacy, selected, *, expected_digest=None):
    # Do not replace a previous launcher during connect. Repair is required
    # to rewrite the path or pin after any binary change.
    try:
        if path.exists():
            stored = _owned_bytes(path, 0o700)
            original = _launcher(legacy)
            if stored == original or stored == selected:
                return stored
            if expected_digest is not None:
                sibling = Path(legacy[0]).with_name("memory-rust-native-discovery")
                if sibling.is_absolute() and os.access(sibling, os.X_OK):
                    if _native_executable_digest(sibling) == expected_digest:
                        alternate = _ordinary_launcher_bytes(
                            _ordinary_launcher(legacy, (str(sibling), expected_digest))
                        )
                        if stored == alternate:
                            return stored
    except (OSError, ValueError, PublicInputError):
        pass  # _install still rejects unrelated content or metadata.
    return selected


def _normal_pair(archive_id):
    return {
        "schema": 2,
        "application": "ai-memory",
        "transport": "native",
        "native_host": "org.ai_memory.archive_" + archive_id,
        "archive_instance_id": archive_id,
    }


def _json_artifact(value):
    return (json.dumps(value, indent=2) + "\n").encode()


def _native_repair_descriptor(content, helper):
    """Return a sealed identity from the pinned helper, or None for an older helper."""
    from .rust_catalog import _BridgeError, _run_local_rust

    if helper is None:
        return None
    binary, digest = helper
    try:
        protocol = _run_local_rust(
            [binary, "--ordinary-repair-descriptor-protocol"],
            child_errors=set(),
            response_limit=128,
            timeout=2.0,
        )
    except _BridgeError:
        protocol = None
    if protocol is None:
        # An older package does not implement this mode. Do not allow a
        # changed executable to select the Python compatibility parser.
        if _native_executable_digest(binary) != digest:
            raise ValueError
        return None
    if protocol != b"memory-rust-ordinary-repair-descriptor-v1\n":
        raise ValueError
    try:
        reply = _run_local_rust(
            [binary, "--ordinary-repair-descriptor", digest],
            child_errors=set(),
            request=struct.pack("=I", len(content)) + content,
            request_limit=65_540,
            response_limit=128,
            timeout=2.0,
        )
    except _BridgeError:
        raise ValueError from None
    match = re.fullmatch(rb"([0-9a-f]{32}) ([0-9a-f]{64})\n", reply)
    if match is None or match[2] != hashlib.sha256(content).hexdigest().encode("ascii"):
        raise ValueError
    return match[1].decode("ascii")


def _stored_repair_identity(descriptor, helper=None):
    error = "Native repair cannot verify the stored archive identity."
    try:
        content = _owned_bytes(descriptor, 0o600)
        native_id = _native_repair_descriptor(content, helper)
        if native_id is not None:
            return native_id, content
        pair = json.loads(content)
        archive_id = pair.get("archive_instance_id") if isinstance(pair, dict) else None
        if (
            not isinstance(archive_id, str)
            or not re.fullmatch(r"[0-9a-f]{32}", archive_id)
            or content != _json_artifact(_normal_pair(archive_id))
        ):
            raise ValueError
        return archive_id, content
    except (ValueError, PublicInputError, RecursionError, OSError):
        raise PublicInputError(error) from None


def _verified_repair_archive(db_path, archive_id, helper):
    from .rust_catalog import _BridgeError, _run_local_rust

    if helper is not None:
        binary, digest = helper

        def invoke(*args):
            return _run_local_rust(
                [binary, *args], child_errors=set(), response_limit=64, timeout=2.0
            )

        try:
            protocol = invoke("--ordinary-repair-protocol")
        except _BridgeError:
            protocol = None  # Existing ordinary host package before dedicated repair check.
        if protocol == b"memory-rust-ordinary-repair-v1\n":
            try:
                result = invoke("--ordinary-repair-check", str(db_path), archive_id, digest)
            except _BridgeError:
                return False
            if result != b"legacy_layout\n":
                return result == b"identity_ok\n"
        try:
            if _native_executable_digest(binary) != digest:
                return False
        except (OSError, ValueError):
            return False
    return _read_archive_identity(db_path) == archive_id


def _ordinary_registration_artifacts(helper, python, db, directory, extension, archive, expected):
    """Use the bundled renderer; exact Python receipts retain install authority."""
    from .rust_catalog import _BridgeError, _run_local_rust, _unique_keys

    if helper is None:
        return expected
    binary, digest = helper
    refused = (
        "Native registration artifacts could not be verified. Profile files were not replaced."
    )

    def invoke(*args, limit):
        return _run_local_rust(
            [binary, *args], child_errors=set(), response_limit=limit, timeout=3.0
        )

    try:
        protocol = invoke("--ordinary-registration-protocol", limit=64)
    except _BridgeError:
        protocol = None  # A package from before the Rust registration renderer.
    if protocol != b"memory-rust-ordinary-registration-v1\n":
        try:
            if _native_executable_digest(binary) != digest:
                raise ValueError
        except (OSError, ValueError):
            raise PublicInputError(refused) from None
        return expected
    try:
        reply = invoke(
            "--ordinary-registration-plan",
            binary,
            digest,
            python,
            str(db),
            str(directory),
            extension,
            archive,
            limit=65_536,
        )
        decoded = json.loads(reply, object_pairs_hook=_unique_keys)
        if (
            type(decoded) is not dict
            or decoded.keys() != expected.keys()
            or any(type(item) is not str for item in decoded.values())
        ):
            raise ValueError
        artifacts = {key: value.encode("utf-8") for key, value in decoded.items()}
        if artifacts != expected:
            raise ValueError
        return artifacts
    except (ValueError, TypeError, RecursionError, UnicodeError, _BridgeError):
        raise PublicInputError(refused) from None


def _ordinary_publish_fresh(helper, python, db, directory, extension, archive, profile, artifacts):
    """Use the Rust batch owner only for its supported fresh-directory scope."""
    from .rust_catalog import _BridgeError, _run_local_rust

    if helper is None or not profile.is_absolute():
        return False
    binary, pin = helper

    def invoke(*args):
        return _run_local_rust([binary, *args], child_errors=set(), response_limit=64, timeout=8.0)

    try:
        protocol = invoke("--ordinary-install-protocol")
    except _BridgeError:
        protocol = None
    if protocol != b"memory-rust-ordinary-install-v1\n":
        try:
            if _native_executable_digest(binary) != pin:
                raise ValueError
        except (OSError, ValueError):
            raise PublicInputError("The bundled native registration executable changed.") from None
        return False

    checked = hashlib.sha256(b"memory-ordinary-registration-artifacts-v1\0")
    for key in (
        "host_launcher",
        "discovery_launcher",
        "host_manifest",
        "discovery_manifest",
        "descriptor",
    ):
        content = artifacts[key]
        checked.update(len(content).to_bytes(8, "big"))
        checked.update(content)
    try:
        status = invoke(
            "--ordinary-registration-install",
            binary,
            pin,
            python,
            str(db),
            str(directory),
            extension,
            archive,
            str(profile),
            checked.hexdigest(),
        )
    except _BridgeError:
        status = b"registration_commit_unconfirmed\n"
    if status == b"installed\n":
        return True
    if status in {b"existing_profile\n", b"legacy_archive\n"}:
        return False
    if status == b"registration_commit_unconfirmed\n":
        raise PublicInputError(
            "Native registration could not confirm completion. Inspect the pairing before retrying."
        )
    raise PublicInputError("Native registration refused conflicting or unverified profile files.")


_PAIR_JOURNAL = ".memory-native-pair-v1"


@contextmanager
def _pair_setup_guard(directory):
    """Serialize legacy setup/single repair with the Rust directory owner."""
    import fcntl

    directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    error = "Native launcher pair repair is pending or another setup owns the directory."
    try:
        fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError:
        raise PublicInputError(error) from None
    try:
        try:
            info = os.fstat(fd)
            if info.st_uid != os.geteuid() or info.st_mode & 0o022:
                raise OSError
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            current = directory.lstat()
            if (current.st_dev, current.st_ino) != (info.st_dev, info.st_ino):
                raise OSError
            if os.path.lexists(directory / _PAIR_JOURNAL):
                raise OSError
        except OSError:
            raise PublicInputError(error) from None
        yield
    finally:
        os.close(fd)


def _ordinary_repair_pair(helper, python, db, directory, extension, archive, profile):
    """The Rust journal owner is exclusive; never retry with portable repair."""
    from .rust_catalog import _BridgeError, _run_local_rust

    if helper is None or not profile.is_absolute():
        raise PublicInputError("Native launcher pair repair requires the bundled journal owner.")
    binary, pin = helper
    try:
        reply = _run_local_rust(
            [
                binary,
                "--ordinary-repair-pair",
                binary,
                pin,
                python,
                str(db),
                str(directory),
                extension,
                archive,
                str(profile),
            ],
            child_errors=set(),
            response_limit=64,
            timeout=15.0,
        )
    except _BridgeError:
        reply = None
    if reply != b"pair_repaired\n":
        raise PublicInputError(
            "Native launcher pair repair refused or unconfirmed; retry setup with the same "
            "registration and helper. Existing journal evidence was not discarded."
        )


def _ordinary_repair_single(helper, python, db, directory, extension, archive, profile):
    """One stale launcher, both manifests owned: use the same durable journal."""
    from .rust_catalog import _BridgeError, _run_local_rust

    if helper is None or not profile.is_absolute():
        return False
    binary, pin = helper
    try:
        protocol = _run_local_rust(
            [binary, "--ordinary-repair-single-protocol"],
            child_errors=set(),
            response_limit=64,
            timeout=2.0,
        )
    except _BridgeError:
        protocol = None
    if protocol != b"memory-rust-ordinary-repair-single-v1\n":
        # A pinned older helper can retain the compatibility path. A changed
        # executable cannot select a weaker owner by failing the probe.
        try:
            if _native_executable_digest(binary) != pin:
                raise ValueError
        except (OSError, ValueError):
            raise PublicInputError("The bundled native registration executable changed.") from None
        return False
    try:
        reply = _run_local_rust(
            [
                binary,
                "--ordinary-repair-single",
                binary,
                pin,
                python,
                str(db),
                str(directory),
                extension,
                archive,
                str(profile),
            ],
            child_errors=set(),
            response_limit=64,
            timeout=15.0,
        )
    except _BridgeError:
        reply = None
    if reply == b"pair_repaired\n":
        return True
    if reply == b"legacy_layout\n":
        # Rust declined before staging any journal. The portable guard still
        # rejects a pending intent or competing owner before any mutation.
        return False
    raise PublicInputError(
        "Native launcher repair refused or unconfirmed; retry setup with the same "
        "registration and helper. Existing journal evidence was not discarded."
    )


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
    directory = workspace_for(db_path) / "native" / extension_id
    if directory.resolve() != directory:
        raise PublicInputError("Use a private archive directory, not a symbolic link.")
    descriptor = directory / "extension-connection.json"
    pending_pair = os.path.lexists(directory / _PAIR_JOURNAL)
    # Recover an already admitted repair on ordinary setup too. Never open
    # Store or create launchers before the stored descriptor is verified.
    repair = repair or pending_pair
    if repair:
        helper = (
            _native_launcher_for("ordinary", require_protocol=False)
            if os.access("/usr/bin/sha256sum", os.X_OK)
            else None
        )
        archive_id, stored_descriptor = _stored_repair_identity(descriptor, helper)
    else:
        with Store(db_path) as store:
            archive_id = store.archive_instance_id()
    if not isinstance(archive_id, str) or not re.fullmatch(r"[0-9a-f]{32}", archive_id):
        raise PublicInputError("Unsupported archive identity.")
    host_name = "org.ai_memory.archive_" + archive_id
    origin = f"chrome-extension://{extension_id}/"
    executable = directory / "host"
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
    if not repair:
        helper = (
            _native_launcher_for("ordinary", require_protocol=False)
            if os.access("/usr/bin/sha256sum", os.X_OK)
            else None
        )
    selected_args = _ordinary_launcher(args, helper)
    selected_discovery_args = _ordinary_launcher(discovery_args, helper)
    artifacts = _ordinary_registration_artifacts(
        helper,
        sys.executable,
        db_path,
        directory,
        extension_id,
        archive_id,
        {
            "host_launcher": _ordinary_launcher_bytes(selected_args),
            "discovery_launcher": _ordinary_launcher_bytes(selected_discovery_args),
            "host_manifest": _json_artifact(manifest),
            "discovery_manifest": _json_artifact(discovery_manifest),
            "descriptor": _json_artifact(_normal_pair(archive_id)),
        },
    )
    manifest_bytes = artifacts["host_manifest"]
    if repair:
        if (
            stored_descriptor != artifacts["descriptor"]
            or _owned_bytes(manifest_file, 0o600) != manifest_bytes
            or _owned_bytes(descriptor, 0o600) != stored_descriptor
        ):
            raise PublicInputError("Native repair cannot change the registered archive or origin.")
        discovery_bytes = artifacts["discovery_manifest"]
        try:
            auto_connect = _owned_bytes(discovery_manifest_file, 0o600) == discovery_bytes
        except PublicInputError:
            auto_connect = False
        if pending_pair:
            # A journal can legitimately have a missing live launcher. Its
            # owner must inspect the durable intent before the legacy parser.
            if not auto_connect:
                raise PublicInputError(
                    "Pending native pair repair requires its original discovery alias."
                )
            _ordinary_repair_pair(
                helper, sys.executable, db_path, directory, extension_id, archive_id, root
            )
        else:
            candidates = [
                _repair_candidate(
                    executable, selected_args, ordinary=args, rendered=artifacts["host_launcher"]
                )
            ]
            # Another archive can own the discovery alias; leave it untouched.
            if auto_connect:
                candidates.append(
                    _repair_candidate(
                        discovery_executable,
                        selected_discovery_args,
                        ordinary=discovery_args,
                        rendered=artifacts["discovery_launcher"],
                    )
                )
            changed = sum(previous != replacement for _, previous, replacement in candidates)
            if changed == 2:
                _ordinary_repair_pair(
                    helper, sys.executable, db_path, directory, extension_id, archive_id, root
                )
            elif (
                auto_connect
                and changed == 1
                and _ordinary_repair_single(
                    helper, sys.executable, db_path, directory, extension_id, archive_id, root
                )
            ):
                # Native success is the journal owner's durable receipt.
                # Never replace either launcher again through Python.
                pass
            else:
                with _pair_setup_guard(directory):
                    if not _verified_repair_archive(db_path, archive_id, helper):
                        raise PublicInputError(
                            "Native repair cannot verify the current archive identity."
                        )
                    if (
                        _owned_bytes(descriptor, 0o600) != stored_descriptor
                        or _owned_bytes(manifest_file, 0o600) != manifest_bytes
                        or (
                            auto_connect
                            and _owned_bytes(discovery_manifest_file, 0o600) != discovery_bytes
                        )
                    ):
                        raise PublicInputError(
                            "Native registration changed while it was being repaired."
                        )
                    _repair_launchers(candidates)
    elif _ordinary_publish_fresh(
        helper, sys.executable, db_path, directory, extension_id, archive_id, root, artifacts
    ):
        auto_connect = True
    else:
        with _pair_setup_guard(directory):
            _install(
                executable,
                _ordinary_new_launcher(
                    executable,
                    args,
                    artifacts["host_launcher"],
                    expected_digest=helper[1] if helper else None,
                ),
                0o700,
            )
            _install(manifest_file, manifest_bytes, 0o600)
            _install(descriptor, artifacts["descriptor"], 0o600)
            auto_connect = _install_discovery(
                discovery_executable,
                _ordinary_new_launcher(
                    discovery_executable,
                    discovery_args,
                    artifacts["discovery_launcher"],
                    expected_digest=helper[1] if helper else None,
                ),
                discovery_manifest_file,
                artifacts["discovery_manifest"],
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


def _browser_archive(path):
    """Qualify an ordinary private WAL path without opening SQLite."""
    if not path.is_absolute() or path.resolve() != path or os.geteuid() == 0:
        return None
    owner = os.geteuid()
    directory = path.parent.lstat()
    for parent in path.parents:
        info = directory if parent == path.parent else parent.lstat()
        if (
            not stat.S_ISDIR(info.st_mode)
            or info.st_uid not in {owner, 0}
            or (info.st_mode & 0o022 and not info.st_mode & stat.S_ISVTX)
            or (parent == path.parent and (info.st_uid != owner or info.st_mode & 0o022))
        ):
            return None
    if Path(f"{path}-journal").exists() or Path(f"{path}-journal").is_symlink():
        return None
    sidecars = []
    for candidate in (Path(f"{path}-wal"), Path(f"{path}-shm")):
        try:
            info = candidate.lstat()
        except FileNotFoundError:
            sidecars.append(None)
            continue
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != owner
            or info.st_mode & 0o077
            or info.st_nlink != 1
        ):
            return None
        sidecars.append(_browser_identity(info))
    flags = os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW
    with os.fdopen(os.open(path, flags), "rb", buffering=0) as stream:
        info = os.fstat(stream.fileno())
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != owner
            or info.st_mode & 0o077
            or info.st_nlink != 1
        ):
            return None
        header = stream.read(20)
    if header[:16] != b"SQLite format 3\0" or header[18:20] != b"\x02\x02":
        return None
    return (_browser_identity(info), _browser_identity(directory), *sidecars)


def _browser_identity(info):
    return info.st_dev, info.st_ino, info.st_mode, info.st_uid


def _browser_path_identities(path):
    return tuple(
        _browser_identity(p.lstat())
        for p in (path, path.parent, Path(f"{path}-wal"), Path(f"{path}-shm"))
    )


def _rust_browser_operation(args, capture: bytes | None = None, packet=None):
    """Read-only identity check or capture preflight under a paired archive lease.

    None selects the legacy path. A qualified helper failure never retries
    with the legacy writer.
    """
    from ._native_helpers import bundled_helper
    from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys

    if not sys.platform.startswith("linux"):
        return None
    try:
        binary = bundled_helper("memory-rust-native-discovery")
    except ValueError:
        return {"error": "archive_unavailable"}
    if binary is None:
        return None
    path = args.db
    try:
        selected = _browser_archive(path)
        if selected is None:
            return None
    except (OSError, RuntimeError):
        return {"error": "archive_changed"}

    if capture is None:
        mode = "--browser-lease-discover" if args.discover else "--browser-lease-check"
        packet = (
            {"op": "discover"}
            if args.discover
            else {"op": "check", "archive_instance_id": args.archive_id}
        )
        body = json.dumps(packet, separators=(",", ":")).encode("ascii")
        expected = {
            "status": "ok",
            "service": "ai-memory",
            "schema": 2,
            "archive_instance_id": args.archive_id,
        }
    else:
        mode = "--browser-lease-account-plan"
        # Send the exact browser bytes, not a reconstruction from Python's
        # parser, and never expose the binding digest in the browser reply.
        body = capture
        expected = {"capture": "accounts-v1", "sha256": hashlib.sha256(body).hexdigest()}
    try:
        # Maintain the same normal read-only SQLite lifecycle as the legacy
        # probe, with a transaction held until the independent worker exits.
        # SQLite may manage locking/SHM here; no Store or writable SQL is used.
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True, timeout=0.25)) as lease:
            lease.execute("PRAGMA query_only=ON")
            lease.execute("PRAGMA trusted_schema=OFF")
            lease.execute("BEGIN")
            lease.execute("SELECT 1 FROM main.sqlite_schema LIMIT 1").fetchone()
            files = _browser_path_identities(path)
            if any(
                before is not None and before != after
                for before, after in zip(selected, files, strict=True)
            ):
                return {"error": "archive_changed"}
            output = _run_local_rust(
                [str(binary), mode, str(path), args.archive_id, args.allowed_origin, args.origin],
                child_errors=set(),
                request=struct.pack("=I", len(body)) + body,
                request_limit=MAX_BODY_BYTES + 4,
                response_limit=8192 if capture is not None else 1024,
                timeout=4.0 if capture is not None else 1.5,
            )
            if _browser_path_identities(path) != files:
                return {"error": "archive_changed"}
    except _BridgeError:
        return {"error": "archive_unavailable"}
    except (sqlite3.DatabaseError, OSError):
        return {"error": "archive_changed"}

    # Never release arbitrary native stdout, partial frames or diagnostics.
    allowed_results = ({"error": "archive_changed"}, {"error": "archive_unavailable"})
    allowed_results += (expected,) if capture is None else ({"error": "invalid_payload"},)
    for allowed in allowed_results:
        encoded = json.dumps(allowed, separators=(",", ":")).encode("ascii")
        if output == struct.pack("=I", len(encoded)) + encoded:
            return allowed
    if capture is not None and len(output) >= 4:
        (size,) = struct.unpack("=I", output[:4])
        if size == len(output) - 4:
            try:
                plan = json.loads(
                    output[4:].decode("utf-8"),
                    object_pairs_hook=_unique_keys,
                    parse_constant=_invalid_constant,
                )
                if (
                    type(plan) is dict
                    and plan.keys() == {"capture", "sha256", "accounts"}
                    and all(plan[key] == value for key, value in expected.items())
                ):
                    return {
                        "verified_accounts": _verified_capture_accounts(packet, plan["accounts"])
                    }
            except (KeyError, StopIteration, TypeError, ValueError, RecursionError, _BridgeError):
                pass
    return {"error": "archive_unavailable"}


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
    op = packet.get("op")
    read_only = args.discover or op == "check"
    invalid_paired_discover = not args.discover and op == "discover"
    native = None
    if read_only:
        native = _rust_browser_operation(args)
        if native is not None:
            return native
    elif not invalid_paired_discover:
        native = _rust_browser_operation(args, capture=raw, packet=packet)
        if native is not None and "error" in native:
            return native
    if native is None and not _archive_unchanged(args.db, args.archive_id):
        return {"error": "archive_changed"}
    if invalid_paired_discover:
        return {"error": "invalid_payload"}
    if read_only:
        return {
            "status": "ok",
            "service": "ai-memory",
            "schema": 2,
            "archive_instance_id": args.archive_id,
        }
    commit = None
    try:
        with Store(args.db) as store:
            if store.get_setting("archive_instance_id") != args.archive_id:
                return {"error": "archive_changed"}
            commit = _BrowserCommit(store.connection)
            result = save_packet(
                store,
                packet,
                verified_accounts=None if native is None else native["verified_accounts"],
                transaction=commit.transaction,
            )
            if packet.get("adapter") != DOT_WEB_ADAPTER and (
                result["created"] or result["updated"]
            ):
                from .auto_publish import kick_sync

                kick_sync(store)
        return result
    except Exception:
        # Publication and connection close follow a durable local commit.
        # Their failure cannot be reported as a refused capture.
        if commit is not None and commit.attempted:
            raise _AmbiguousBrowserWrite from None
        raise


_ISOLATED_REGISTERED = "--isolated-registered"
_ISOLATED_ENROLL = "--enroll-isolated"
_WRITER_CONFIG_ERROR = "The reviewed isolated writer enrollment could not be verified."
_NO_ACK_EXIT = 75


class _AmbiguousBrowserWrite(Exception):
    """Leave a selected browser capture unacknowledged across an unknown commit."""


class _BrowserCommit:
    def __init__(self, db):
        self.db = db
        self.attempted = False

    @contextmanager
    def transaction(self):
        if self.db.in_transaction:
            raise RuntimeError("native capture requires a fresh transaction")
        self.db.execute("BEGIN IMMEDIATE")
        try:
            yield
        except BaseException:
            try:
                if self.db.in_transaction:
                    self.db.rollback()
            except Exception:
                raise _AmbiguousBrowserWrite from None
            raise
        else:
            # A commit exception is not proof that SQLite did not write.
            self.attempted = True
            self.db.commit()


def _strict_absolute(path):
    return path.is_absolute() and all(part not in {".", ".."} for part in path.parts)


def _secure_isolated_directory(path, leaf_mode=None):
    uid = os.geteuid()
    if not _strict_absolute(path) or uid == 0:
        raise PublicInputError(_WRITER_CONFIG_ERROR)
    for parent in (path, *path.parents):
        info = parent.lstat()
        if (
            not stat.S_ISDIR(info.st_mode)
            or info.st_uid not in {uid, 0}
            or (info.st_mode & 0o022 and not info.st_mode & stat.S_ISVTX)
            or (
                parent == path
                and leaf_mode is not None
                and (info.st_uid != uid or stat.S_IMODE(info.st_mode) != leaf_mode)
            )
        ):
            raise PublicInputError(_WRITER_CONFIG_ERROR)


def _verify_isolated_socket(path, service_uid):
    if (
        type(service_uid) is not int
        or service_uid <= 0
        or service_uid == os.geteuid()
        or not _strict_absolute(path)
        or path.resolve() != path
    ):
        raise PublicInputError(_WRITER_CONFIG_ERROR)
    for directory in path.parents:
        info = directory.lstat()
        if (
            not stat.S_ISDIR(info.st_mode)
            or info.st_uid not in {service_uid, 0}
            or info.st_mode & 0o022
            or (
                directory == path.parent
                and (info.st_uid != service_uid or stat.S_IMODE(info.st_mode) not in {0o711, 0o755})
            )
        ):
            raise PublicInputError(_WRITER_CONFIG_ERROR)
    info = path.lstat()
    if (
        not stat.S_ISSOCK(info.st_mode)
        or info.st_uid != service_uid
        or info.st_nlink != 1
        or stat.S_IMODE(info.st_mode) != 0o666
    ):
        raise PublicInputError(_WRITER_CONFIG_ERROR)


class _EnrollmentInstall:
    """No-clobber install journal; only remove unchanged objects we created."""

    def __init__(self):
        self.directories = []
        self.files = []

    def mkdir(self, path):
        try:
            path.mkdir(mode=0o700)
        except FileExistsError:
            return
        record = path.lstat()
        self.directories.append((path, (record.st_dev, record.st_ino)))

    @staticmethod
    def preexisting(path, content, mode):
        try:
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        except FileNotFoundError:
            return False
        except OSError:
            raise PublicInputError(
                "Existing native host files differ. They were not replaced."
            ) from None
        with os.fdopen(fd, "rb") as stream:
            info = os.fstat(stream.fileno())
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != os.geteuid()
                or stat.S_IMODE(info.st_mode) != mode
                or info.st_nlink != 1
                or info.st_size != len(content)
                or stream.read(len(content) + 1) != content
            ):
                raise PublicInputError("Existing native host files differ. They were not replaced.")
        return True

    def publish(self, artifacts):
        # Check every existing destination before publishing anything. The
        # exclusive hard-link publication handles a late competing creation.
        needed = [artifact for artifact in artifacts if not self.preexisting(*artifact)]
        for path, content, mode in needed:
            fd, name = tempfile.mkstemp(prefix=".enroll-", dir=path.parent)
            temporary = Path(name)
            try:
                with os.fdopen(fd, "wb") as stream:
                    stream.write(content)
                    stream.flush()
                    os.fchmod(stream.fileno(), mode)
                    os.fsync(stream.fileno())
                    info = os.fstat(stream.fileno())
                # Journal the staged inode before publication, so an
                # interrupt just after link cannot hide it from rollback.
                self.files.append((path, content, mode, (info.st_dev, info.st_ino)))
                os.link(temporary, path, follow_symlinks=False)
            finally:
                temporary.unlink(missing_ok=True)
        # Persist newly published leaf names and directory links. Exact
        # re-enrollment does not reopen old files for writing or chmod them.
        parents = {path.parent for path, *_ in self.files}
        parents.update(path.parent for path, _ in self.directories)
        for parent in parents:
            directory = os.open(parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)

    def rollback(self):
        for path, content, mode, identity in reversed(self.files):
            try:
                info = path.lstat()
                if (info.st_dev, info.st_ino) == identity and self.preexisting(path, content, mode):
                    path.unlink()
            except (OSError, PublicInputError):
                # A concurrent replacement is never removed.
                pass
        for path, identity in reversed(self.directories):
            try:
                info = path.lstat()
                if (
                    stat.S_ISDIR(info.st_mode)
                    and info.st_uid == os.geteuid()
                    and (info.st_dev, info.st_ino) == identity
                ):
                    path.rmdir()
            except OSError:
                pass


def _isolated_manifest_directory(path, install):
    if not _strict_absolute(path):
        raise PublicInputError(_WRITER_CONFIG_ERROR)
    for level in (*reversed(path.parents), path):
        try:
            _secure_isolated_directory(level)
        except FileNotFoundError:
            install.mkdir(level)
            _secure_isolated_directory(level)
    record = path.lstat()
    if record.st_uid != os.geteuid() or record.st_mode & 0o022:
        raise PublicInputError(_WRITER_CONFIG_ERROR)


def _isolated_config(path, expected_digest, archive_id, origin):
    from .isolated_browser_writer import _unique_fields

    _secure_isolated_directory(path.parent, 0o700)
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    with os.fdopen(os.open(path, flags), "rb") as stream:
        record = os.fstat(stream.fileno())
        if (
            not stat.S_ISREG(record.st_mode)
            or record.st_uid != os.geteuid()
            or stat.S_IMODE(record.st_mode) != 0o600
            or record.st_nlink != 1
            or not 1 <= record.st_size <= 4096
        ):
            raise PublicInputError(_WRITER_CONFIG_ERROR)
        raw = stream.read(4097)
    if len(raw) > 4096 or hashlib.sha256(raw).hexdigest() != expected_digest:
        raise PublicInputError(_WRITER_CONFIG_ERROR)
    data = json.loads(raw, object_pairs_hook=_unique_fields)
    if (
        type(data) is not dict
        or data.keys()
        != {"version", "archive_instance_id", "allowed_origin", "service_uid", "socket"}
        or type(data["version"]) is not int
        or data["version"] != 1
        or data["archive_instance_id"] != archive_id
        or data["allowed_origin"] != origin
        or type(data["socket"]) is not str
    ):
        raise PublicInputError(_WRITER_CONFIG_ERROR)
    socket_path = Path(data["socket"])
    service_uid = data["service_uid"]
    _verify_isolated_socket(socket_path, service_uid)
    return socket_path, service_uid


def register_isolated(
    archive_id: str,
    extension_id: str,
    browser: str,
    socket_path: Path,
    service_uid: int,
    *,
    reviewed: bool = False,
    user_data_dir: Path | None = None,
):
    """Explicitly enroll new launchers against an already provisioned service."""
    from .isolated_browser_writer import BrowserWriterError, query_browser_writer_identity

    if (
        reviewed is not True
        or sys.platform != "linux"
        or not re.fullmatch(r"[0-9a-f]{32}", archive_id)
        or not re.fullmatch(r"[a-p]{32}", extension_id)
        or browser not in _BROWSER_DIRECTORIES
    ):
        raise PublicInputError(_WRITER_CONFIG_ERROR)
    socket_path = Path(socket_path)
    install = _EnrollmentInstall()
    complete = False
    try:
        _verify_isolated_socket(socket_path, service_uid)
        if query_browser_writer_identity(socket_path, service_uid, archive_id) != archive_id:
            raise PublicInputError(_WRITER_CONFIG_ERROR)
        result = _install_isolated_registration(
            install, archive_id, extension_id, browser, socket_path, service_uid, user_data_dir
        )
        complete = True
        return result
    except (BrowserWriterError, OSError, ValueError) as error:
        if isinstance(error, PublicInputError):
            raise
        raise PublicInputError(_WRITER_CONFIG_ERROR) from None
    finally:
        if not complete:
            install.rollback()


def _isolated_native_launcher():
    """Pin the package-owned executable for reviewed isolated mode."""
    return _native_launcher_for("isolated", require_protocol=True)


def _native_executable_digest(binary):
    fd = os.open(binary, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(stream.fileno())
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid not in {0, os.geteuid()}
            or info.st_mode & 0o6022
            or not 4 <= info.st_size <= 32 * 1024 * 1024
        ):
            raise ValueError
        return hashlib.file_digest(stream, "sha256").hexdigest()


def _native_launcher_for(mode, *, require_protocol):
    """Pin an optional package-owned executable with the exact requested protocol."""
    from ._native_helpers import bundled_helper
    from .rust_catalog import _BridgeError, _run_local_rust

    try:
        binary = bundled_helper("memory-rust-native-discovery")
        if binary is None:
            return None
        try:
            protocol = _run_local_rust(
                [str(binary), f"--{mode}-native-protocol"],
                child_errors=set(),
                response_limit=128,
                timeout=3.0,
            )
        except _BridgeError:
            if not require_protocol:
                return None
            raise
        if protocol != f"memory-rust-{mode}-native-stdio-v1\n".encode("ascii"):
            if not require_protocol:
                return None
            raise ValueError
        digest = _native_executable_digest(binary)
        return str(binary), digest
    except (OSError, ValueError, _BridgeError):
        raise PublicInputError(_WRITER_CONFIG_ERROR) from None


def _install_isolated_registration(
    install,
    archive_id,
    extension_id,
    browser,
    socket_path,
    service_uid,
    user_data_dir,
):
    home = Path.home()
    _secure_isolated_directory(home)
    directory = home / ".ai-memory-isolated-browser" / archive_id / extension_id
    for level in (directory.parent.parent, directory.parent, directory):
        install.mkdir(level)
        _secure_isolated_directory(level, 0o700)

    origin = f"chrome-extension://{extension_id}/"
    config = directory / "writer.json"
    raw = (
        json.dumps(
            {
                "version": 1,
                "archive_instance_id": archive_id,
                "allowed_origin": origin,
                "service_uid": service_uid,
                "socket": str(socket_path),
            },
            separators=(",", ":"),
        )
        + "\n"
    ).encode("ascii")
    digest = hashlib.sha256(raw).hexdigest()

    config_home = Path(os.environ.get("XDG_CONFIG_HOME") or home / ".config")
    root = (
        user_data_dir.expanduser()
        if user_data_dir is not None
        else (config_home / _BROWSER_DIRECTORIES[browser])
    )
    manifest_dir = root / "NativeMessagingHosts"
    _isolated_manifest_directory(manifest_dir, install)
    host_name = "org.ai_memory.archive_" + archive_id
    discovery_name = "org.ai_memory.connect_" + extension_id
    native = _isolated_native_launcher()
    launcher_args = [sys.executable, "-m", "ai_memory.native", _ISOLATED_REGISTERED]

    def entry(mode, name):
        executable = directory / mode
        args = (
            [*launcher_args, mode, str(config), digest, archive_id, origin]
            if native is None
            else [
                native[0],
                "--isolated-native-stdio",
                mode,
                str(config),
                digest,
                native[1],
                sys.executable,
                archive_id,
                origin,
            ]
        )
        launcher = _launcher(args)
        metadata = {
            "name": name,
            "description": "AI Memory isolated Rust archive",
            "path": str(executable),
            "type": "stdio",
            "allowed_origins": [origin],
        }
        manifest = manifest_dir / (name + ".json")
        return (
            (executable, launcher, 0o700),
            (manifest, (json.dumps(metadata, indent=2) + "\n").encode(), 0o600),
        )

    launcher, manifest = entry("paired", host_name)
    discovery_launcher, discovery_manifest = entry("discover", discovery_name)
    descriptor = directory / "extension-connection.json"
    pair = {
        "schema": 2,
        "application": "ai-memory",
        "transport": "native",
        "native_host": host_name,
        "archive_instance_id": archive_id,
    }
    descriptor_artifact = (descriptor, (json.dumps(pair, indent=2) + "\n").encode(), 0o600)
    auto_connect = True
    try:
        install.preexisting(*discovery_launcher)
        install.preexisting(*discovery_manifest)
    except PublicInputError:
        # This alias may intentionally belong to a different archive. No
        # replacement and no new discovery launcher is staged for this case.
        auto_connect = False
    artifacts = [(config, raw, 0o600), launcher, descriptor_artifact]
    if auto_connect:
        artifacts.append(discovery_launcher)
    artifacts.append(manifest)
    if auto_connect:
        artifacts.append(discovery_manifest)
    install.publish(artifacts)
    _isolated_config(config, digest, archive_id, origin)
    return {
        "connection_file": str(descriptor),
        "transport": "native",
        "writer": "isolated-rust",
        "native_host_stdio": "rust" if native is not None else "python-compatible",
        "browser": browser,
        "auto_connect": auto_connect,
        "pairing": (
            "Click Check connection in the extension. If needed, choose its Connection file manually."
            if auto_connect
            else "In the extension, open Connect a different archive manually and choose Connection file."
        ),
    }


def _isolated_request(argv, stream, *, capture_only=False, normalized=False):
    from .isolated_browser_writer import (
        BrowserWriterError,
        _unique_fields,
        query_browser_writer_identity,
        save_browser_packet,
        save_normalized_browser_packet,
    )

    # These arguments are pinned ahead of the single browser-supplied origin.
    # No option parsing, DB path, environment override, or local Store path.
    if len(argv) != 6:
        return {"error": "unauthorized"}
    mode, config_path, digest, archive_id, allowed_origin, origin = argv
    if (
        origin != allowed_origin
        or not re.fullmatch(r"chrome-extension://[a-p]{32}/", allowed_origin)
        or mode not in {"paired", "discover"}
        or not re.fullmatch(r"[0-9a-f]{32}", archive_id)
        or not re.fullmatch(r"[0-9a-f]{64}", digest)
    ):
        return {"error": "unauthorized"}
    size = struct.unpack("=I", stream.read(4))[0]
    if size > MAX_BODY_BYTES:
        return {"error": "body_too_large"}
    raw = stream.read(size)
    if len(raw) != size:
        return {"error": "invalid_payload"}
    packet = json.loads(raw.decode("utf-8"))
    if mode == "discover":
        if packet != {"op": "discover"}:
            return {"error": "invalid_payload"}
    elif type(packet) is not dict or packet.get("archive_instance_id") != archive_id:
        return {"error": "archive_changed"}
    op = packet.get("op")
    if capture_only and (mode != "paired" or op in ("check", "discover")):
        return {"error": "invalid_payload"}
    try:
        socket_path, uid = _isolated_config(Path(config_path), digest, archive_id, allowed_origin)
    except (OSError, ValueError, RecursionError):
        return {"error": "archive_unavailable"}
    try:
        if query_browser_writer_identity(socket_path, uid, archive_id) != archive_id:
            return {"error": "archive_changed"}
        if mode == "discover" or op == "check":
            return {
                "status": "ok",
                "service": "ai-memory",
                "schema": 2,
                "archive_instance_id": archive_id,
            }
        if op == "discover":
            return {"error": "invalid_payload"}
        # No fallback or legacy auto-publish: the service alone is the writer.
        if not normalized:
            return save_browser_packet(socket_path, uid, packet)

        # Rust claimed the supported normalization scope. Compare complete
        # canonical records, including JSON types and exact text, before any
        # write transport. A malformed plan never selects compatibility.
        canonical_json = dict(
            separators=(",", ":"), sort_keys=True, ensure_ascii=False, allow_nan=False
        )
        oracle = json.dumps(_normalize_packet(packet), **canonical_json).encode("utf-8")
        try:
            (plan_size,) = struct.unpack("=I", stream.read(4))
            if not 0 < plan_size <= MAX_BODY_BYTES:
                return {"error": "archive_unavailable"}
            plan_bytes = stream.read(plan_size)
            if len(plan_bytes) != plan_size or stream.read(1):
                return {"error": "archive_unavailable"}
            plan = json.loads(plan_bytes.decode("utf-8"), object_pairs_hook=_unique_fields)
            if (
                type(plan) is not list
                or json.dumps(plan, **canonical_json).encode("utf-8") != oracle
            ):
                return {"error": "archive_unavailable"}
        except (ValueError, TypeError, RecursionError, struct.error):
            return {"error": "archive_unavailable"}
        return save_normalized_browser_packet(socket_path, uid, archive_id, plan)
    except BrowserWriterError as error:
        code = str(error)
        if code == "commit_unconfirmed":
            # A structured error makes the unchanged browser worker clear
            # its durable pending marker before quarantine. Disconnect without
            # a receipt so a restart still sees the possibly committed write.
            raise _AmbiguousBrowserWrite from None
        return {
            "error": code
            if code in {"archive_changed", "requires_reconciliation"}
            else "archive_unavailable",
        }


def _isolated_normalize(argv, stream):
    """Return only the canonical service body; no service or archive handles."""
    from .isolated_browser_writer import _unique_fields

    def read(limit):
        (size,) = struct.unpack("=I", stream.read(4))
        if not 0 < size <= limit:
            raise ValueError
        value = stream.read(size)
        if len(value) != size:
            raise ValueError
        return value

    def encode(value, *, sort=True):
        return json.dumps(
            value, separators=(",", ":"), sort_keys=sort, ensure_ascii=False, allow_nan=False
        ).encode("utf-8")

    try:
        if len(argv) != 1 or argv[0] not in {"raw", "compare"}:
            raise ValueError
        packet = json.loads(read(MAX_BODY_BYTES).decode("utf-8"))
        rows = _normalize_packet(packet)
        if argv[0] == "compare":
            try:
                plan = json.loads(
                    read(MAX_BODY_BYTES).decode("utf-8"), object_pairs_hook=_unique_fields
                )
                if type(plan) is not list or encode(plan) != encode(rows):
                    raise ValueError
            except (ValueError, TypeError, RecursionError, struct.error):
                return b'{"error":"archive_unavailable"}'
        if stream.read(1):
            raise ValueError
        archive_id = packet.get("archive_instance_id")
        if not isinstance(archive_id, str) or not re.fullmatch(r"[0-9a-f]{32}", archive_id):
            raise ValueError
        result = encode(
            {"version": 1, "archive_instance_id": archive_id, "conversations": rows}, sort=False
        )
        if len(result) > MAX_BODY_BYTES:
            raise ValueError
        return result
    except (ValueError, TypeError, UnicodeError, RecursionError, struct.error):
        return b'{"error":"invalid_payload"}'


def _ordinary_unavailable(argv, stream):
    """A failed executable pin never falls back to the archive or writer."""
    if len(argv) != 5:
        return {"error": "unauthorized"}
    mode, _path, archive, allowed, origin = argv
    if origin != allowed:
        return {"error": "unauthorized"}
    (size,) = struct.unpack("=I", stream.read(4))
    if size > MAX_BODY_BYTES:
        return {"error": "body_too_large"}
    raw = stream.read(size)
    if len(raw) != size:
        return {"error": "invalid_payload"}
    packet = json.loads(raw.decode("utf-8"))
    if mode == "discover" and packet != {"op": "discover"}:
        return {"error": "invalid_payload"}
    if mode == "paired" and (
        not isinstance(packet, dict) or packet.get("archive_instance_id") != archive
    ):
        return {"error": "archive_changed"}
    return {"error": "archive_unavailable"}


def _enroll_isolated(argv):
    parser = argparse.ArgumentParser(
        description="Enroll an already provisioned isolated Rust writer."
    )
    parser.add_argument("--reviewed", action="store_true")
    parser.add_argument("--archive-instance-id", required=True)
    parser.add_argument("--extension-id", required=True)
    parser.add_argument("--browser", choices=tuple(_BROWSER_DIRECTORIES), required=True)
    parser.add_argument("--socket", type=Path, required=True)
    parser.add_argument("--service-uid", type=int, required=True)
    parser.add_argument("--browser-user-data-dir", type=Path)
    args = parser.parse_args(argv)
    try:
        result = register_isolated(
            args.archive_instance_id,
            args.extension_id,
            args.browser,
            args.socket,
            args.service_uid,
            reviewed=args.reviewed,
            user_data_dir=args.browser_user_data_dir,
        )
    except (PublicInputError, OSError):
        parser.exit(1, _WRITER_CONFIG_ERROR + " Existing registrations were not replaced.\n")
    print(json.dumps(result))


def _native_response(call):
    try:
        result = call()
    except _AmbiguousBrowserWrite:
        raise SystemExit(_NO_ACK_EXIT) from None
    except ArchiveChanged:
        result = {"error": "archive_changed"}
    except (ValueError, TypeError, UnicodeError, RecursionError, struct.error):
        result = {"error": "invalid_payload"}
    except Exception:
        result = {"error": "archive_unavailable"}
    encoded = json.dumps(result, separators=(",", ":")).encode("ascii")
    sys.stdout.buffer.write(struct.pack("=I", len(encoded)) + encoded)


def main():
    # Legacy/browser runtimes only accept special modes at a fixed position,
    # so appended browser arguments cannot turn them into enrollment calls.
    first = sys.argv[1] if len(sys.argv) > 1 else None
    if first == "--ordinary-unavailable":
        return _native_response(lambda: _ordinary_unavailable(sys.argv[2:], sys.stdin.buffer))
    if first == "--isolated-normalize-only":
        result = _isolated_normalize(sys.argv[2:], sys.stdin.buffer)
        sys.stdout.buffer.write(struct.pack("=I", len(result)) + result)
        return
    if first == _ISOLATED_ENROLL:
        return _enroll_isolated(sys.argv[2:])
    if first in (_ISOLATED_REGISTERED, "--isolated-capture-only", "--isolated-capture-normalized"):
        return _native_response(
            lambda: _isolated_request(
                sys.argv[2:],
                sys.stdin.buffer,
                capture_only=first != _ISOLATED_REGISTERED,
                normalized=first == "--isolated-capture-normalized",
            )
        )
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--discover", action="store_true")
    parser.add_argument("db", type=Path)
    parser.add_argument("archive_id")
    parser.add_argument("allowed_origin")
    parser.add_argument("origin")
    args = parser.parse_args()
    return _native_response(lambda: _handle(args, sys.stdin.buffer))


if __name__ == "__main__":
    main()
