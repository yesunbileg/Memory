"""Exercise the complete Rust fresh-profile command with synthetic paths.

Point AI_MEMORY_TEST_FRESH_HOST and AI_MEMORY_TEST_NATIVE_CLI at the exact built
binaries. Run pytest with a user-owned private basetemp, never a browser profile.
"""

import fcntl
import hashlib
import json
import os
import shutil
import sqlite3
import struct
import subprocess
import sys
import uuid
from contextlib import closing
from pathlib import Path

import pytest


@pytest.mark.skipif(sys.platform != "linux", reason="Linux ordinary native registration")
@pytest.mark.parametrize("seeded", [False, True])
def test_native_fresh_connect_installs_owned_pairing(tmp_path, seeded):
    helper = os.environ.get("AI_MEMORY_TEST_FRESH_HOST")
    cli = os.environ.get("AI_MEMORY_TEST_NATIVE_CLI")
    if not helper or not cli:
        pytest.skip("provide exact installed or candidate ELF paths")
    helper = Path(helper).resolve(strict=True)
    root = tmp_path.resolve(strict=True)
    executable = root / "ai-memory"
    shutil.copy2(cli, executable)
    db = root / "private Ω.sqlite"
    profile = root / "private config"
    ext = "a" * 32
    origin = f"chrome-extension://{ext}/"
    digest = hashlib.sha256(helper.read_bytes()).hexdigest()
    install = "--ordinary-connect-fresh"

    def run(*args, body=None):
        result = subprocess.run(
            [str(args[0]), *map(str, args[1:])],
            input=body,
            env={"HOME": str(root), "XDG_CONFIG_HOME": str(root), "LANG": "C.UTF-8"},
            cwd=root,
            capture_output=True,
            timeout=15,
            check=False,
        )
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert not result.stderr
        return result.stdout

    assert run(helper, "--ordinary-connect-fresh-protocol") == (
        b"memory-rust-ordinary-connect-fresh-v1\n"
    )
    run(executable, "--db", db, "init")
    args = (sys.executable, db, ext, "chromium", profile)
    registry = db.with_name(db.name + ".files") / "native" / ext

    def stored_id():
        with closing(sqlite3.connect(db)) as fixture:
            row = fixture.execute(
                "SELECT value FROM settings WHERE key='archive_instance_id'"
            ).fetchone()
        return None if row is None else json.loads(row[0])

    assert stored_id() is None  # init remains free of pairing side effects
    known_archive = "ab" * 16
    if seeded:
        with closing(sqlite3.connect(db)) as fixture:
            fixture.execute(
                "INSERT INTO settings(key,value) VALUES(?,?)",
                ("archive_instance_id", json.dumps(known_archive)),
            )
            fixture.commit()

    if not seeded:
        # Admission precedes identity allocation on known ineligible paths.
        assert run(helper, install, helper, "0" * 64, *args) == b"registration_refused\n"
        (profile / "NativeMessagingHosts").mkdir(parents=True)
        assert run(helper, install, helper, digest, *args) == b"existing_profile\n"
        assert stored_id() is None and not registry.exists()
        (profile / "NativeMessagingHosts").rmdir()
        profile.rmdir()
        lock_file = db.with_name(db.name + ".sync.lock")
        lock_file.touch(mode=0o600)
        with lock_file.open("r+") as lease:
            fcntl.flock(lease, fcntl.LOCK_EX)
            assert run(helper, install, helper, digest, *args) == b"registration_refused\n"
            assert stored_id() is None and not registry.exists() and not profile.exists()

    reply = json.loads(run(helper, install, helper, digest, *args))
    descriptor = registry / "extension-connection.json"
    assert reply == {
        "auto_connect": True,
        "browser": "chromium",
        "connection_file": str(descriptor),
        "transport": "native",
    }
    data = json.loads(descriptor.read_bytes())
    archive = data["archive_instance_id"]
    assert stored_id() == archive
    if seeded:
        assert archive == known_archive
    else:
        assert uuid.UUID(hex=archive).version == 4
        assert uuid.UUID(hex=archive).hex == archive

    failed = root / "refused profile"
    assert run(helper, install, helper, "0" * 64, *args[:-1], failed) == (b"registration_refused\n")
    assert not failed.exists() and stored_id() == archive
    plan = json.loads(
        run(
            helper,
            "--ordinary-registration-plan",
            helper,
            digest,
            sys.executable,
            db,
            registry,
            ext,
            archive,
        )
    )
    manifests = profile / "NativeMessagingHosts"
    artifacts = {
        "descriptor": (descriptor, 0o600),
        "host_launcher": (registry / "host", 0o700),
        "discovery_launcher": (registry / "discovery", 0o700),
        "host_manifest": (manifests / f"org.ai_memory.archive_{archive}.json", 0o600),
        "discovery_manifest": (manifests / f"org.ai_memory.connect_{ext}.json", 0o600),
    }
    for key, (path, mode) in artifacts.items():
        assert path.read_bytes() == plan[key].encode() and path.stat().st_mode & 0o777 == mode
    foreign = manifests / "com.example.other.json"
    foreign.write_bytes(b"foreign manifest")
    before = {key: (path.stat().st_ino, path.stat().st_mtime_ns)
              for key, (path, _) in artifacts.items()}
    assert json.loads(run(helper, install, helper, digest, *args)) == reply
    assert stored_id() == archive
    assert foreign.read_bytes() == b"foreign manifest"
    for key, (path, _) in artifacts.items():
        assert path.read_bytes() == plan[key].encode()
        assert (path.stat().st_ino, path.stat().st_mtime_ns) == before[key]

    discovery_manifest, mode = artifacts["discovery_manifest"]
    old_manifest = discovery_manifest.read_bytes()
    changed = json.loads(old_manifest)
    changed["description"] += " (user edited)"
    discovery_manifest.write_text(json.dumps(changed))
    edited = discovery_manifest.read_bytes()
    # A mismatch is not a verified no-op. Retain the prior compatibility
    # disposition; this command must not repair or overwrite the manifest.
    assert run(helper, install, helper, digest, *args) == b"existing_profile\n"
    assert discovery_manifest.read_bytes() == edited
    discovery_manifest.unlink()
    assert json.loads(run(helper, install, helper, digest, *args)) == reply
    assert discovery_manifest.read_bytes() == old_manifest
    assert discovery_manifest.stat().st_mode & 0o777 == mode
    discovery_manifest.unlink()
    linked = root / "other manifest"
    linked.write_bytes(old_manifest)
    linked.chmod(mode)
    discovery_manifest.symlink_to(linked)
    assert run(helper, install, helper, digest, *args) == b"existing_profile\n"
    assert discovery_manifest.is_symlink() and linked.read_bytes() == old_manifest
    discovery_manifest.unlink()
    discovery_manifest.write_bytes(old_manifest)
    discovery_manifest.chmod(mode)

    body = b'{"op":"discover"}'
    receipt = run(registry / "discovery", origin, body=struct.pack("=I", len(body)) + body)
    assert struct.unpack("=I", receipt[:4])[0] == len(receipt[4:])
    assert json.loads(receipt[4:]) == {
        "archive_instance_id": archive,
        "schema": 2,
        "service": "ai-memory",
        "status": "ok",
    }
