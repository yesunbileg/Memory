"""Owned single-launcher repair after moving the synthetic Rust binary."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys

import pytest


@pytest.mark.skipif(sys.platform != "linux", reason="Linux native host repair")
def test_native_explicit_repair_one_owned_launcher(tmp_path):
    worker = os.environ.get("AI_MEMORY_TEST_FRESH_HOST")
    native_cli = os.environ.get("AI_MEMORY_TEST_NATIVE_CLI")
    if not worker or not native_cli:
        pytest.skip("compiled host and CLI required")
    root = tmp_path.resolve(strict=True)
    cli = root / "ai-memory"
    old = root / "old-host"
    moved = root / "moved-host"
    # The bounded parser recognizes simple paths only.
    python = root / "python"
    shutil.copy2(native_cli, cli)
    shutil.copy2(worker, old)
    shutil.copy2(Path("/bin/sh").resolve(strict=True), python)
    archive = root / "fixture.sqlite"
    profile = root / "profile"
    ext = "a" * 32
    pin = hashlib.sha256(old.read_bytes()).hexdigest()

    def invoke(*args, body=None):
        proc = subprocess.run(
            list(map(str, args)), cwd=root, capture_output=True, timeout=12, input=body,
            env={"HOME": str(root), "XDG_CONFIG_HOME": str(root), "LANG": "C.UTF-8"},
        )
        assert proc.returncode == 0 and not proc.stderr, (proc.stdout, proc.stderr)
        return proc.stdout

    invoke(cli, "--db", archive, "init")
    result = json.loads(invoke(old, "--ordinary-connect-fresh", old, pin, python,
                               archive, ext, "chromium", profile))
    descriptor = Path(result["connection_file"])
    registry = descriptor.parent
    host = registry / "host"
    discovery = registry / "discovery"
    profiles = profile / "NativeMessagingHosts"
    instance = json.loads(descriptor.read_bytes())["archive_instance_id"]
    manifest = profiles / f"org.ai_memory.archive_{instance}.json"
    alias = profiles / f"org.ai_memory.connect_{ext}.json"
    old.rename(moved)
    original = host.read_bytes()
    repair = (moved, "--ordinary-repair-one-launcher", moved, pin, python,
              archive, ext, "chromium", profile)
    # Our alias still owns a second stale launcher, outside one-swap scope.
    assert invoke(*repair) == b"repair_unsupported\n"
    assert host.read_bytes() == original

    alias.write_bytes(b'{"foreign":"alias fixture"}\n')
    untouched = (descriptor, discovery, manifest, alias)
    before = tuple((item.read_bytes(), item.stat().st_ino) for item in untouched)
    host.write_bytes(original + b"# modified by user\n")
    assert invoke(*repair) == b"registration_refused\n"
    assert host.read_bytes().endswith(b"# modified by user\n")
    host.write_bytes(original)

    assert json.loads(invoke(*repair)) == {**result, "auto_connect": False}
    assert tuple((item.read_bytes(), item.stat().st_ino) for item in untouched) == before
    assert str(moved).encode() in host.read_bytes() and str(old).encode() not in host.read_bytes()
    assert not any(path.name.startswith(".memory-native-stage-") for path in registry.iterdir())

    packet = json.dumps({"op": "check", "archive_instance_id": instance}).encode()
    stdout = invoke(host, f"chrome-extension://{ext}/",
                    body=struct.pack("=I", len(packet)) + packet)
    assert struct.unpack("=I", stdout[:4])[0] == len(stdout[4:])
    assert json.loads(stdout[4:]) == {
        "status": "ok", "service": "ai-memory", "schema": 2, "archive_instance_id": instance,
    }


@pytest.mark.parametrize("stale", ["host", "discovery"])
def test_native_repairs_only_stale_mate_of_owned_pair(tmp_path, stale):
    worker = os.environ.get("AI_MEMORY_TEST_FRESH_HOST")
    native_cli = os.environ.get("AI_MEMORY_TEST_NATIVE_CLI")
    if not worker or not native_cli:
        pytest.skip("compiled host and CLI required")
    root = tmp_path.resolve(strict=True)
    cli = root / "ai-memory"
    old = root / "old-host"
    moved = root / "moved-host"
    python = root / "python"
    shutil.copy2(native_cli, cli)
    shutil.copy2(worker, old)
    shutil.copy2(Path("/bin/sh").resolve(strict=True), python)
    archive = root / "fixture.sqlite"
    profile = root / "profile"
    ext = "a" * 32
    pin = hashlib.sha256(old.read_bytes()).hexdigest()

    def invoke(*args, body=None):
        proc = subprocess.run(
            list(map(str, args)), cwd=root, capture_output=True, timeout=12, input=body,
            env={"HOME": str(root), "XDG_CONFIG_HOME": str(root), "LANG": "C.UTF-8"},
        )
        assert proc.returncode == 0 and not proc.stderr, (proc.stdout, proc.stderr)
        return proc.stdout

    invoke(cli, "--db", archive, "init")
    reply = json.loads(invoke(old, "--ordinary-connect-fresh", old, pin, python,
                              archive, ext, "chromium", profile))
    descriptor = Path(reply["connection_file"])
    registry = descriptor.parent
    instance = json.loads(descriptor.read_bytes())["archive_instance_id"]
    manifests = profile / "NativeMessagingHosts"
    selected = registry / stale
    mate = registry / ("host" if stale == "discovery" else "discovery")
    old.rename(moved)
    render = json.loads(invoke(moved, "--ordinary-registration-plan", moved, pin, python,
                               archive, registry, ext, instance))
    assert invoke(moved, "--ordinary-repair-paired-protocol") == (
        b"memory-rust-ordinary-repair-paired-v1\n"
    )
    repair = (moved, "--ordinary-repair-paired", moved, pin, python,
              archive, ext, "chromium", profile)
    original = selected.read_bytes()
    registration = [descriptor, *sorted(manifests.iterdir())]
    registration_before = [(path.read_bytes(), path.stat().st_ino) for path in registration]
    assert json.loads(invoke(*repair)) == reply
    assert selected.read_bytes() == render[selected.name + "_launcher"].encode()
    assert mate.read_bytes() == render[mate.name + "_launcher"].encode()
    assert [(path.read_bytes(), path.stat().st_ino) for path in registration] == registration_before
    assert not (registry / ".memory-native-pair-v1").exists()
    # Rehearse a compatible half-repair, without creating another journal:
    # the exact current mate must retain its inode and content.
    selected.write_bytes(original)
    untouched = [descriptor, mate, *sorted(manifests.iterdir())]
    snapshot = [(path.read_bytes(), path.stat().st_ino) for path in untouched]

    assert invoke(moved, "--ordinary-repair-one-launcher", *repair[2:]) == (
        b"repair_unsupported\n"
    )
    old_selected = selected.read_bytes()
    selected.write_bytes(old_selected + b"# edited launcher\n")
    assert invoke(*repair) == b"registration_refused\n"
    assert selected.read_bytes() == old_selected + b"# edited launcher\n"
    assert [(path.read_bytes(), path.stat().st_ino) for path in untouched] == snapshot
    selected.write_bytes(old_selected)

    assert json.loads(invoke(*repair)) == reply
    assert selected.read_bytes() == render[stale + "_launcher"].encode()
    assert [(path.read_bytes(), path.stat().st_ino) for path in untouched] == snapshot

    after = selected.stat().st_ino
    assert json.loads(invoke(*repair)) == reply
    assert selected.stat().st_ino == after  # both-current case is a no-op
    request = {"op": "discover"} if stale == "discovery" else {
        "op": "check", "archive_instance_id": instance,
    }
    packet = json.dumps(request).encode()
    framing = invoke(selected, f"chrome-extension://{ext}/",
                     body=struct.pack("=I", len(packet)) + packet)
    assert struct.unpack("=I", framing[:4])[0] == len(framing[4:])
    assert json.loads(framing[4:]) == {
        "status": "ok", "service": "ai-memory", "schema": 2, "archive_instance_id": instance,
    }
