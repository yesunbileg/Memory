"""Synthetic native fresh connect ownership test; no browser or provider session.

Provide exact ELF paths with AI_MEMORY_TEST_FRESH_HOST and
AI_MEMORY_TEST_NATIVE_CLI. The test pairs one test extension, with an archive
from native init that is deliberately missing its *archive* identity.
"""

import fcntl
import json
import os
import re
import shutil
import sqlite3
import struct
import subprocess
import sys
from contextlib import closing
from pathlib import Path

import pytest

pytestmark = pytest.mark.skipif(sys.platform != "linux", reason="Linux fd ownership contract")
EXTENSION = "a" * 32


def identity(path):
    with closing(sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True)) as db:
        return db.execute("SELECT value FROM settings WHERE key='archive_instance_id'").fetchone()


def snapshot(paths):
    return [(path.read_bytes(), path.stat().st_ino, path.stat().st_mode) for path in paths]


def node(exe, origin, payload, invoke):
    raw = json.dumps(payload).encode()
    reply = invoke(exe, origin, body=struct.pack("=I", len(raw)) + raw)
    assert reply.returncode == 0 and not reply.stderr
    size = struct.unpack("=I", reply.stdout[:4])[0]
    assert size == len(reply.stdout[4:])
    return json.loads(reply.stdout[4:])


@pytest.mark.parametrize("legacy_wins", [False, True])
def test_fresh_identity_fenced_during_connect_and_reused_when_reconnecting(tmp_path, legacy_wins):
    configured_cli = os.environ.get("AI_MEMORY_TEST_NATIVE_CLI")
    configured_helper = os.environ.get("AI_MEMORY_TEST_FRESH_HOST")
    if not configured_cli or not configured_helper:
        pytest.skip("requires the compiled native CLI and discovery host")
    root = tmp_path.resolve(strict=True)
    install = root / "installed-bin"
    install.mkdir(mode=0o700)
    cli = install / "ai-memory"
    host = install / "memory-rust-native-discovery"
    shutil.copy2(configured_cli, cli)
    shutil.copy2(configured_helper, host)
    assert cli.read_bytes()[:4] == host.read_bytes()[:4] == b"\x7fELF"
    interpreter = install / "python"
    # Synthetic relocated wheel interpreter. Copying an owned executable
    # avoids relying on the sandbox's remapped owner for system Python.
    shutil.copy2(Path("/bin/sh").resolve(strict=True), interpreter)
    shim = install / "ai-memory-python"
    shim.write_text(f"#!{interpreter}\nexit 72\n")
    shim.chmod(0o700)
    db = root / "archive.sqlite"
    profile = root / "fresh-profile"
    reconnect = root / "reconnect-profile"
    registry = root / "archive.sqlite.files" / "native" / EXTENSION
    env = {"HOME": str(root), "XDG_CONFIG_HOME": str(root), "LANG": "C.UTF-8"}

    def invoke(*args, body=None):
        return subprocess.run(
            list(map(str, args)),
            input=body,
            cwd=root,
            env=env,
            capture_output=True,
            timeout=12,
            check=False,
        )

    def connect(path):
        return invoke(
            cli,
            "--db",
            db,
            "connect",
            "--extension-id",
            EXTENSION,
            "--browser",
            "chromium",
            "--browser-user-data-dir",
            path,
        )

    started = invoke(cli, "--db", db, "init")
    assert started.returncode == 0 and not started.stderr, (started.stdout, started.stderr)
    assert identity(db) is None
    profile.mkdir(mode=0o700)
    reconnect.mkdir(mode=0o700)
    lock = Path(f"{db}.sync.lock")
    fd = os.open(lock, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        refused = connect(profile)
        assert refused.returncode == 1 and not refused.stdout, (
            refused.returncode,
            refused.stdout,
            refused.stderr,
        )
        assert b"registration" in refused.stderr
        assert identity(db) is None
        assert not registry.exists() and not (profile / "NativeMessagingHosts").exists()
    finally:
        os.close(fd)

    # A portable Store that never took the app flock must still be excluded
    # by SQLite's real write owner. No profile files or fallback on this busy result.
    with closing(sqlite3.connect(db, isolation_level=None)) as live_owner:
        live_owner.execute("BEGIN IMMEDIATE")
        refused = connect(profile)
        assert refused.returncode == 1 and not refused.stdout, (
            refused.returncode,
            refused.stdout,
            refused.stderr,
        )
        assert b"registration" in refused.stderr
        assert identity(db) is None
        assert not registry.exists() and not (profile / "NativeMessagingHosts").exists()
        if legacy_wins:
            live_owner.execute(
                "INSERT INTO settings(key,value) VALUES('archive_instance_id',?)",
                (json.dumps("12" * 16),),
            )
            live_owner.commit()
        else:
            live_owner.rollback()

    accepted = connect(profile)
    assert accepted.returncode == 0 and not accepted.stderr, (
        accepted.returncode,
        accepted.stdout,
        accepted.stderr,
    )
    installed = json.loads(accepted.stdout)
    descriptor = registry / "extension-connection.json"
    assert installed == {
        "auto_connect": True,
        "browser": "chromium",
        "connection_file": str(descriptor),
        "transport": "native",
    }
    assigned = json.loads(identity(db)[0])
    assert re.fullmatch(r"[0-9a-f]{32}", assigned)
    if legacy_wins:
        assert assigned == "12" * 16
    data = json.loads(descriptor.read_bytes())
    assert data["archive_instance_id"] == assigned
    manifest_dir = profile / "NativeMessagingHosts"
    paired = manifest_dir / f"org.ai_memory.archive_{assigned}.json"
    discover = manifest_dir / f"org.ai_memory.connect_{EXTENSION}.json"
    artifacts = [descriptor, registry / "host", registry / "discovery", paired, discover]
    before = snapshot(artifacts)
    origin = f"chrome-extension://{EXTENSION}/"
    discovery = node(registry / "discovery", origin, {"op": "discover"}, invoke)
    assert discovery == {
        "archive_instance_id": assigned,
        "schema": 2,
        "service": "ai-memory",
        "status": "ok",
    }
    assert json.loads(paired.read_bytes())["allowed_origins"] == [origin]
    assert json.loads(discover.read_bytes())["allowed_origins"] == [origin]

    # A new profile is an ordinary reconnect to the same durable archive.
    # It may publish its own manifests, but must reuse the stable registry and ID.
    reconnected = connect(reconnect)
    assert reconnected.returncode == 0 and not reconnected.stderr, (
        reconnected.returncode,
        reconnected.stdout,
        reconnected.stderr,
    )
    assert json.loads(reconnected.stdout) == installed
    assert json.loads(identity(db)[0]) == assigned
    assert snapshot(artifacts) == before
    assert sorted(path.name for path in (reconnect / "NativeMessagingHosts").iterdir()) == [
        paired.name,
        discover.name,
    ]
