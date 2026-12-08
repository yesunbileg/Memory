"""Exercise the generated Chromium launchers with a bundled synthetic worker."""

import fcntl
import hashlib
import json
import os
import shutil
import sqlite3
import struct
import subprocess
import sys
from contextlib import closing
from pathlib import Path

import pytest

from ai_memory.store import Store

SRC = Path(__file__).resolve().parents[1] / "src" / "ai_memory"


@pytest.mark.skipif(
    sys.platform != "linux" or getattr(os, "geteuid", lambda: 0)() == 0,
    reason="Linux native WAL owner guard",
)
def test_registered_host_uses_bundled_checks_and_capture_preflight(tmp_path):
    helper = os.environ.get("AI_MEMORY_RUST_NATIVE_DISCOVERY_TEST_BIN")
    if not helper:
        pytest.skip("Set the compiled discovery helper path")
    source = tmp_path / "lib"
    installed = shutil.copytree(SRC, source / "ai_memory")
    worker = installed / "memory-rust-native-discovery"
    shutil.copy2(helper, worker)
    db = tmp_path / "ordinary archive ' Ω 🦀 # %.sqlite"
    extension = "a" * 32
    profile = tmp_path / "browser"
    env = {**os.environ, "PYTHONPATH": str(source), "XDG_CONFIG_HOME": str(profile)}
    paired = subprocess.run(
        [
            sys.executable,
            "-m",
            "ai_memory",
            "--db",
            str(db),
            "connect",
            "--extension-id",
            extension,
            "--browser",
            "chromium",
        ],
        cwd=tmp_path,
        env=env,
        capture_output=True,
        check=True,
        timeout=10,
    )
    settings = json.loads(Path(json.loads(paired.stdout)["connection_file"]).read_bytes())
    archive_id = settings["archive_instance_id"]
    manifests = profile / "chromium" / "NativeMessagingHosts"
    write = json.loads((manifests / (settings["native_host"] + ".json")).read_bytes())
    discover = json.loads(
        (manifests / ("org.ai_memory.connect_" + extension + ".json")).read_bytes()
    )

    trap = tmp_path / "must-not-start-python" / "ai_memory"
    trap.mkdir(parents=True)
    (trap / "__init__.py").write_text("")
    (trap / "native.py").write_text("raise SystemExit(72)\n")

    def request(host, payload, origin=None, *, require_rust=False):
        data = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        output = subprocess.run(
            [host["path"], origin or host["allowed_origins"][0]],
            cwd=tmp_path,
            env={**env, "PYTHONPATH": str(trap.parent)} if require_rust else env,
            input=struct.pack("=I", len(data)) + data,
            capture_output=True,
            check=True,
            timeout=10,
        )
        assert not output.stderr
        assert struct.unpack("=I", output.stdout[:4])[0] == len(output.stdout[4:])
        return json.loads(output.stdout[4:])

    check_packet = {"op": "check", "archive_instance_id": archive_id}
    discovery_packet = {"op": "discover"}
    reply = {"status": "ok", "service": "ai-memory", "schema": 2, "archive_instance_id": archive_id}
    # An ordinary idle archive, with no writer already open, qualifies too.
    digest = db.read_bytes()
    for manifest in (discover, write):
        assert "--ordinary-native-stdio" in Path(manifest["path"]).read_text()
    assert request(discover, discovery_packet, require_rust=True) == reply
    assert request(write, check_packet, require_rust=True) == reply
    for host in (discover, write):
        assert request(host, bytes([255]), require_rust=True) == {"error": "invalid_payload"}
    if node := shutil.which("node"):
        scenario = SRC.parents[1] / "scripts/check_browser_native_states.mjs"
        startup = subprocess.run(
            [node, scenario, "active", manifests, archive_id],
            cwd=tmp_path,
            env={**env, "PYTHONPATH": str(trap.parent)},
            capture_output=True,
            check=True,
            timeout=12,
        )
        assert startup.stdout == b"BROWSER_NATIVE_STATE_PASS active\n" and not startup.stderr
    assert db.read_bytes() == digest
    assert request(write, {**check_packet, "archive_instance_id": "0" * 32}) == {
        "error": "archive_changed"
    }
    assert request(discover, discovery_packet, "chrome-extension://" + "b" * 32 + "/") == {
        "error": "unauthorized"
    }
    assert request(discover, {"op": "check"}, require_rust=True) == {"error": "invalid_payload"}
    assert request(write, check_packet, require_rust=True) == reply
    with Store(db) as owner:
        owner.connection.execute("PRAGMA wal_autocheckpoint=0")
        owner.connection.execute("BEGIN IMMEDIATE")
        owner.connection.execute(
            "UPDATE settings SET value=? WHERE key='archive_instance_id'",
            (json.dumps("e" * 32),),
        )
        assert request(write, check_packet, require_rust=True) == reply
        owner.connection.rollback()
    # Revoking access or substituting the registered inode cannot acknowledge
    # the old binding and must not enter Python.
    db.chmod(0)
    assert request(write, check_packet, require_rust=True) == {"error": "archive_changed"}
    db.chmod(0o600)
    db.rename(tmp_path / "held.sqlite")
    db.symlink_to(tmp_path / "held.sqlite")
    assert request(discover, discovery_packet, require_rust=True) == {"error": "archive_changed"}
    db.unlink()
    (tmp_path / "held.sqlite").rename(db)
    assert request(write, check_packet, require_rust=True) == reply

    packet = {
        "archive_instance_id": archive_id,
        "adapter": "chatgpt-web",
        "source": "chatgpt-web",
        "conversations": [
            {
                "externalId": "synthetic",
                "metadata": {"accountId": "account-1", "capturePrincipal": ["user-1", "account-1"]},
                "messages": [
                    {"role": "user", "content": "fixture"},
                    {
                        "role": "assistant",
                        "content": "private reasoning",
                        "metadata": {"channel": "analysis"},
                    },
                ],
            }
        ],
    }
    invalid_principal = {
        **packet,
        "conversations": [
            {
                **packet["conversations"][0],
                "metadata": {
                    "accountId": "account-1",
                    "capturePrincipal": ["user-1", "someone-else"],
                },
            }
        ],
    }
    assert request(write, invalid_principal) == {"error": "invalid_payload"}
    malformed_envelope = {**packet, "conversations": [42]}
    bad_message = {
        **packet,
        "conversations": [{"externalId": "not-written", "messages": [{"content": 42}]}],
    }
    assert request(write, malformed_envelope) == {"error": "invalid_payload"}
    assert request(write, bad_message) == {"error": "invalid_payload"}
    assert db.read_bytes() == digest

    # A broken selected worker must not turn into fallback success. Neither a
    # diagnostic nor an otherwise plausible receipt for different bytes can
    # advance the actual writer.
    saved = worker.stat().st_mode
    worker.chmod(0o600)
    assert request(write, check_packet) == {"error": "archive_unavailable"}
    assert request(write, packet) == {"error": "archive_unavailable"}
    assert request(write, {**packet, "archive_instance_id": "x" * 32}) == {
        "error": "archive_changed"
    }
    assert request(write, packet, "chrome-extension://" + "b" * 32 + "/") == {
        "error": "unauthorized"
    }
    worker.chmod(0o700)
    worker.write_bytes(b"#!/bin/sh\nprintf 'unframed synthetic private text'\n")
    assert request(discover, discovery_packet) == {"error": "archive_unavailable"}
    # A digest that correctly binds the incoming frame still does not permit
    # a forged destination account, including a falsely omitted principal.
    packet_digest = hashlib.sha256(json.dumps(packet).encode()).hexdigest()
    for forged_slot in [[0, "0" * 64], [0, None], [4, None], [True, None]]:
        mismatch = json.dumps(
            {"capture": "accounts-v1", "sha256": packet_digest, "accounts": [forged_slot]},
            separators=(",", ":"),
        ).encode()
        frame = struct.pack("=I", len(mismatch)) + mismatch
        worker.write_text(f"#!{sys.executable}\nimport sys\nsys.stdout.buffer.write({frame!r})\n")
        assert request(write, packet) == {"error": "archive_unavailable"}
    assert db.read_bytes() == digest
    shutil.copy2(helper, worker)
    worker.chmod(saved)
    assert request(write, packet) == {
        "conversations": 1,
        "created": 1,
        "updated": 0,
        "unchanged": 0,
    }
    assert request(write, packet)["unchanged"] == 1

    room = "a" * 64 + "~" + "b" * 32
    dot_packet = {
        "archive_instance_id": archive_id,
        "adapter": "dot-web",
        "source": "dot-web",
        "conversations": [
            {
                "externalId": "dot:" + room,
                "metadata": {
                    "accountId": "account-1",
                    "capturePrincipal": ["user-1", "account-1"],
                    "url": "https://chatgpt.com/dots/" + room,
                },
                "messages": [{"id": "dot-1", "role": "assistant", "content": "Dot fixture"}],
            }
        ],
    }
    assert request(write, dot_packet)["created"] == 1
    assert request(write, dot_packet)["unchanged"] == 1

    with Store(db) as owner:
        owner.connection.execute("PRAGMA wal_autocheckpoint=0")
        owner.set_setting("archive_instance_id", "f" * 32)
        wal = Path(f"{db}-wal")
        committed = wal.read_bytes()
        assert len(committed) > 32
        assert request(discover, discovery_packet, require_rust=True) == {
            "error": "archive_changed"
        }
        assert request(write, check_packet, require_rust=True) == {"error": "archive_changed"}
        assert request(write, packet) == {"error": "archive_changed"}
        assert request(write, malformed_envelope) == {"error": "archive_changed"}
        assert wal.read_bytes() == committed
        expected_account = (
            "browser-principal-v1:" + hashlib.sha256(b'["user-1","account-1"]').hexdigest()
        )
        assert [
            row[0] for row in owner.connection.execute("SELECT account FROM conversations")
        ] == [expected_account, expected_account]
        assert sorted(row[0] for row in owner.connection.execute("SELECT text FROM messages")) == [
            "Dot fixture",
            "fixture",
        ]


@pytest.mark.skipif(
    sys.platform != "linux" or getattr(os, "geteuid", lambda: 0)() == 0,
    reason="Linux native WAL owner guard",
)
def test_existing_normal_registration_changes_only_with_explicit_repair(tmp_path):
    helper = os.environ.get("AI_MEMORY_RUST_NATIVE_DISCOVERY_TEST_BIN")
    if not helper:
        pytest.skip("Set the compiled discovery helper path")
    source = tmp_path / "lib"
    installed = shutil.copytree(
        SRC, source / "ai_memory", ignore=shutil.ignore_patterns("memory-rust-native-discovery")
    )
    worker = installed / "memory-rust-native-discovery"
    db = tmp_path / "archive.sqlite"
    extension = "a" * 32
    browser = tmp_path / "browser"
    env = {**os.environ, "PYTHONPATH": str(source), "XDG_CONFIG_HOME": str(browser)}
    args = [
        sys.executable,
        "-m",
        "ai_memory",
        "--db",
        str(db),
        "connect",
        "--extension-id",
        extension,
        "--browser",
        "chromium",
    ]

    def connect(*extra, check=True):
        return subprocess.run(
            args + list(extra), cwd=tmp_path, env=env, capture_output=True, check=check, timeout=10
        )

    descriptor = Path(json.loads(connect().stdout)["connection_file"])
    before = descriptor.read_bytes()
    manifests = sorted((browser / "chromium" / "NativeMessagingHosts").glob("*.json"))
    assert len(manifests) == 2
    manifest_bytes = [manifest.read_bytes() for manifest in manifests]
    launchers = [Path(json.loads(body)["path"]) for body in manifest_bytes]
    previous = [path.read_bytes() for path in launchers]
    assert all(
        b"ai_memory.native" in body and b"--ordinary-native-stdio" not in body for body in previous
    )
    shutil.copy2(helper, worker)
    connect()
    assert [path.read_bytes() for path in launchers] == previous
    archive_before = db.read_bytes()
    installed_native = installed / "native.py"
    code = installed_native.read_text()
    needle = "def _read_archive_identity(db: Path) -> str | None:\n"
    assert code.count(needle) == 1
    installed_native.write_text(
        code.replace(
            needle,
            needle
            + '    raise AssertionError("qualified native repair must not read via Python")\n',
        )
    )
    connect("--repair-native")
    repaired = [path.read_bytes() for path in launchers]
    assert all(b"--ordinary-native-stdio" in body for body in repaired)
    assert [manifest.read_bytes() for manifest in manifests] == manifest_bytes
    assert descriptor.read_bytes() == before
    assert db.read_bytes() == archive_before
    connect("--repair-native")
    assert [path.read_bytes() for path in launchers] == repaired

    original_archive_id = json.loads(before)["archive_instance_id"]
    with Store(db) as archive:
        archive.set_setting("archive_instance_id", "f" * 32)
    revoked = connect("--repair-native", check=False)
    assert revoked.returncode != 0 and b"current archive identity" in revoked.stdout
    assert [path.read_bytes() for path in launchers] == repaired
    with Store(db) as archive:
        archive.set_setting("archive_instance_id", original_archive_id)

    descriptor.write_bytes(before + b" ")
    edited = connect("--repair-native", check=False)
    assert edited.returncode != 0 and b"stored archive identity" in edited.stdout
    assert [path.read_bytes() for path in launchers] == repaired
    descriptor.write_bytes(before)

    worker.unlink()
    unavailable = connect("--repair-native", check=False)
    assert unavailable.returncode != 0 and b"requires the bundled Rust host" in unavailable.stdout
    assert [path.read_bytes() for path in launchers] == repaired
    assert [manifest.read_bytes() for manifest in manifests] == manifest_bytes
    assert descriptor.read_bytes() == before


@pytest.mark.skipif(
    sys.platform != "linux" or getattr(os, "geteuid", lambda: 0)() == 0,
    reason="Linux native WAL owner guard",
)
def test_ordinary_real_launcher_direct_capture_crash_replay_and_bound_fence(tmp_path):
    from ai_memory.ingest import save_packet

    helper = os.environ.get("AI_MEMORY_RUST_NATIVE_DISCOVERY_TEST_BIN")
    node = shutil.which("node")
    if not helper or not node:
        pytest.skip("Compiled discovery helper and Node are required")
    source = tmp_path / "lib"
    installed = shutil.copytree(SRC, source / "ai_memory")
    shutil.copy2(helper, installed / "memory-rust-native-discovery")
    db, expected, packet_file = (
        tmp_path / name for name in ("local.sqlite", "oracle.sqlite", "packet.json")
    )
    browser = tmp_path / "browser"
    env = {**os.environ, "PYTHONPATH": str(source), "XDG_CONFIG_HOME": str(browser)}
    args = [
        sys.executable,
        "-m",
        "ai_memory",
        "--db",
        str(db),
        "connect",
        "--extension-id",
        "a" * 32,
        "--browser",
        "chromium",
    ]
    enrollment = subprocess.run(
        args, cwd=tmp_path, env=env, capture_output=True, check=True, timeout=10
    )
    descriptor = json.loads(Path(json.loads(enrollment.stdout)["connection_file"]).read_text())
    archive_id = descriptor["archive_instance_id"]
    manifests = browser / "chromium" / "NativeMessagingHosts"
    manifest = json.loads((manifests / (descriptor["native_host"] + ".json")).read_text())

    trap = tmp_path / "must-not-write-in-python" / "ai_memory"
    trap.mkdir(parents=True)
    (trap / "__init__.py").write_text("")
    (trap / "native.py").write_text("raise SystemExit(72)\n")
    poisoned = {**env, "PYTHONPATH": str(trap.parent)}
    scenario = SRC.parents[1] / "scripts/check_browser_native_resume.mjs"
    result = subprocess.run(
        [node, scenario],
        cwd=tmp_path,
        env={
            **poisoned,
            "AI_MEMORY_SYNTHETIC_NATIVE_MANIFESTS": str(manifests),
            "AI_MEMORY_SYNTHETIC_ARCHIVE_ID": archive_id,
            "AI_MEMORY_SYNTHETIC_PACKET_ORACLE": str(packet_file),
            "AI_MEMORY_SYNTHETIC_CRASH_POINT": "1",
        },
        capture_output=True,
        check=True,
        timeout=35,
    )
    assert b'"durablePending":true' in result.stdout
    assert b'"autoRetryScheduled":false' in result.stdout
    assert b"BROWSER_NATIVE_RECEIPT_PASS" in result.stdout and not result.stderr
    packet = json.loads(packet_file.read_text())

    def rows(path):
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as conn:
            return [
                conn.execute(sql).fetchall()
                for sql in (
                    "SELECT * FROM conversations ORDER BY id",
                    "SELECT * FROM messages ORDER BY conversation_id,sequence",
                    "SELECT * FROM checkpoints ORDER BY key",
                )
            ]

    def capture(value, environment=poisoned, origin=None):
        encoded = json.dumps(value, ensure_ascii=False).encode()
        return subprocess.run(
            [manifest["path"], origin or manifest["allowed_origins"][0]],
            cwd=tmp_path,
            env=environment,
            input=struct.pack("=I", len(encoded)) + encoded,
            capture_output=True,
            timeout=10,
        )

    with Store(expected) as oracle:
        oracle.set_setting("archive_instance_id", archive_id)
        assert save_packet(oracle, packet)["created"] == 1
        assert save_packet(oracle, packet)["unchanged"] == 1
    baseline = rows(db)
    assert baseline == rows(expected)
    assert len(baseline[0]) == len(baseline[1]) == 1

    wrong = capture(packet, origin="chrome-extension://" + "b" * 32 + "/")
    assert wrong.returncode == 0 and not wrong.stderr
    assert json.loads(wrong.stdout[4:]) == {"error": "unauthorized"}

    def renamed(name):
        original = packet["conversations"][0]
        return {
            **original,
            "externalId": name,
            "metadata": {**original["metadata"], "url": "https://chatgpt.com/c/" + name},
        }

    # Rust inserts the first row before discovering the second row is out of
    # scope. It can enter the old writer only after explicit rollback succeeds.
    altered = {**packet["conversations"][0], "title": "Unsupported same-clock edit"}
    mismatch = {**packet, "conversations": [renamed("synthetic-rolled-back"), altered]}
    declined = capture(mismatch)
    assert (declined.returncode, declined.stdout, declined.stderr) == (75, b"", b"")
    assert rows(db) == baseline

    existing = packet["conversations"][0]
    latest = {
        **packet,
        "conversations": [
            {
                **existing,
                "updatedAt": 1700000100000,
                "messages": [
                    *existing["messages"],
                    {
                        "role": "user",
                        "content": "Exact suffix",
                        "createdAt": 1700000099000,
                        "metadata": {"id": "stable-suffix-id"},
                        "parts": [{"id": "p-1", "type": "text", "text": "Exact suffix"}],
                    },
                ],
            }
        ],
    }
    appended = capture(latest)
    assert appended.returncode == 0 and not appended.stderr
    assert json.loads(appended.stdout[4:])["updated"] == 1
    with Store(expected) as oracle:
        assert save_packet(oracle, latest)["updated"] == 1
    baseline = rows(db)
    assert baseline == rows(expected)
    stale = capture(packet)
    assert (stale.returncode, stale.stdout, stale.stderr) == (75, b"", b"")
    stale_portable = capture(packet, env)
    assert stale_portable.returncode == 0 and not stale_portable.stderr
    assert json.loads(stale_portable.stdout[4:])["unchanged"] == 1
    assert rows(db) == baseline

    room = "d" * 64 + "~" + "e" * 32
    dot = {
        "source": "dot-web",
        "adapter": "dot-web",
        "archive_instance_id": archive_id,
        "conversations": [
            {
                "externalId": "dot:" + room,
                "provider": "openai",
                "title": "Synthetic Dot",
                "metadata": {
                    "url": "https://chatgpt.com/dots/" + room,
                    "accountId": "verified-dot-account",
                    "capturePrincipal": ["verified-dot-user", "verified-dot-account"],
                },
                "messages": [
                    {
                        "role": "assistant",
                        "content": "Visible Dot",
                        "createdAt": 1700000199000,
                        "metadata": {"id": "provider-dot-native"},
                    }
                ],
            }
        ],
    }
    for key in ("created", "unchanged"):
        receipt = capture(dot)
        assert receipt.returncode == 0 and not receipt.stderr
        assert json.loads(receipt.stdout[4:])[key] == 1
        with Store(expected) as oracle:
            assert save_packet(oracle, dot)[key] == 1
    baseline = rows(db)
    assert baseline == rows(expected)

    claude_file = tmp_path / "claude-packet.json"
    claude_restart = subprocess.run(
        [node, scenario],
        cwd=tmp_path,
        env={
            **poisoned,
            "AI_MEMORY_SYNTHETIC_NATIVE_MANIFESTS": str(manifests),
            "AI_MEMORY_SYNTHETIC_ARCHIVE_ID": archive_id,
            "AI_MEMORY_SYNTHETIC_PACKET_ORACLE": str(claude_file),
            "AI_MEMORY_SYNTHETIC_CRASH_POINT": "1",
            "AI_MEMORY_SYNTHETIC_PROVIDER": "claude",
        },
        capture_output=True,
        check=True,
        timeout=35,
    )
    assert b'"durablePending":true' in claude_restart.stdout
    assert b'"autoRetryScheduled":false' in claude_restart.stdout
    assert b"BROWSER_NATIVE_RECEIPT_PASS" in claude_restart.stdout and not claude_restart.stderr
    claude = json.loads(claude_file.read_text())
    with Store(expected) as oracle:
        assert save_packet(oracle, claude)["created"] == 1
        assert save_packet(oracle, claude)["unchanged"] == 1
    baseline = rows(db)
    assert baseline == rows(expected)
    wrong_group = {**claude, "source": "claude-web-unproven"}
    incomplete = {**claude, "conversations": [{**claude["conversations"][0], "incomplete": True}]}
    for unsuitable in (wrong_group, incomplete):
        portable_only = capture(unsuitable)
        assert (portable_only.returncode, portable_only.stdout, portable_only.stderr) == (
            75,
            b"",
            b"",
        )
        assert rows(db) == baseline
    legacy_group = capture(wrong_group, env)
    assert legacy_group.returncode == 0 and not legacy_group.stderr
    assert json.loads(legacy_group.stdout[4:])["unchanged"] == 1
    assert rows(db) == baseline
    bad_account = {
        **claude,
        "conversations": [
            {
                **claude["conversations"][0],
                "metadata": {
                    **claude["conversations"][0]["metadata"],
                    "capturePrincipal": ["synthetic-user", "foreign-org"],
                },
            }
        ],
    }
    refused = capture(bad_account, env)
    assert refused.returncode == 0 and not refused.stderr
    assert json.loads(refused.stdout[4:]) == {"error": "invalid_payload"}
    assert rows(db) == baseline

    fresh = {**packet, "conversations": [renamed("synthetic-fenced")]}
    lock = Path(str(db) + ".sync.lock")
    with lock.open("rb") as owner:
        fcntl.flock(owner.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        busy = capture(fresh)
        assert (busy.returncode, busy.stdout, busy.stderr) == (75, b"", b"")
        assert rows(db) == baseline

    def binding_state():
        with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
            setting_rows = conn.execute("SELECT * FROM settings ORDER BY key").fetchall()
            tracker = conn.execute(
                "SELECT (SELECT count(*) FROM segments), (SELECT count(*) FROM registered_sources),"
                " (SELECT count(*) FROM sync_jobs), (SELECT count(*) FROM source_receipts)"
            ).fetchone()
            return setting_rows, tracker

    with Store(db) as owner:
        owner.set_setting("notebook_id", "synthetic-binding")
        owner.set_setting("tui_auto_sync", False)
    configured = binding_state()
    assert configured[1] == (0, 0, 0, 0)
    with Store(db) as owner, owner.connection:
        owner.connection.execute("CREATE INDEX synthetic_noncanonical ON conversations(title)")
    noncanonical = capture(fresh)
    assert (noncanonical.returncode, noncanonical.stdout, noncanonical.stderr) == (75, b"", b"")
    assert rows(db) == baseline
    with Store(db) as owner, owner.connection:
        owner.connection.execute("DROP INDEX synthetic_noncanonical")

    configured_packet = tmp_path / "configured-packet.json"
    configured_restart = subprocess.run(
        [node, scenario],
        cwd=tmp_path,
        env={
            **poisoned,
            "AI_MEMORY_SYNTHETIC_NATIVE_MANIFESTS": str(manifests),
            "AI_MEMORY_SYNTHETIC_ARCHIVE_ID": archive_id,
            "AI_MEMORY_SYNTHETIC_PACKET_ORACLE": str(configured_packet),
            "AI_MEMORY_SYNTHETIC_CRASH_POINT": "1",
            "AI_MEMORY_SYNTHETIC_EXTERNAL_ID": "synthetic-fenced",
        },
        capture_output=True,
        check=True,
        timeout=35,
    )
    assert b'"durablePending":true' in configured_restart.stdout
    assert b'"autoRetryScheduled":false' in configured_restart.stdout
    assert b"BROWSER_NATIVE_RECEIPT_PASS" in configured_restart.stdout
    assert not configured_restart.stderr
    assert json.loads(configured_packet.read_text()) == fresh
    with Store(expected) as oracle:
        assert save_packet(oracle, fresh)["created"] == 1
        assert save_packet(oracle, fresh)["unchanged"] == 1
    assert rows(db) == rows(expected)
    assert binding_state() == configured
    assert not Path(str(db) + ".publish-request.lock").exists()
    assert not Path(str(db) + ".publish-worker.lock").exists()
    configured_claude_file = tmp_path / "configured-claude.json"
    configured_claude_restart = subprocess.run(
        [node, scenario],
        cwd=tmp_path,
        env={
            **poisoned,
            "AI_MEMORY_SYNTHETIC_NATIVE_MANIFESTS": str(manifests),
            "AI_MEMORY_SYNTHETIC_ARCHIVE_ID": archive_id,
            "AI_MEMORY_SYNTHETIC_PACKET_ORACLE": str(configured_claude_file),
            "AI_MEMORY_SYNTHETIC_CRASH_POINT": "1",
            "AI_MEMORY_SYNTHETIC_EXTERNAL_ID": "synthetic-configured-claude",
            "AI_MEMORY_SYNTHETIC_PROVIDER": "claude",
        },
        capture_output=True,
        check=True,
        timeout=35,
    )
    assert b'"durablePending":true' in configured_claude_restart.stdout
    assert b'"autoRetryScheduled":false' in configured_claude_restart.stdout
    assert b"BROWSER_NATIVE_RECEIPT_PASS" in configured_claude_restart.stdout
    assert not configured_claude_restart.stderr
    configured_claude = json.loads(configured_claude_file.read_text())
    assert configured_claude["source"] == "claude-web-d3c4b5a6"
    with Store(expected) as oracle:
        assert save_packet(oracle, configured_claude)["created"] == 1
        assert save_packet(oracle, configured_claude)["unchanged"] == 1
    assert rows(db) == rows(expected)
    assert binding_state() == configured
    assert not Path(str(db) + ".publish-request.lock").exists()
    assert not Path(str(db) + ".publish-worker.lock").exists()
    def gemini_record(name, account="gemini-account-" + "2" * 64):
        return {
            "externalId": name,
            "title": "Synthetic Gemini",
            "createdAt": None,
            "updatedAt": 1700000000000,
            "model": None,
            "provider": "google",
            "metadata": {
                "url": "https://gemini.google.com/app/" + name,
                "accountId": account,
            },
            "messages": [{
                "role": "user",
                "content": "Synthetic Gemini question",
                "createdAt": None,
                "model": None,
                "parts": [{"id": "p-1", "type": "text", "text": "Synthetic Gemini question"}],
                "metadata": {"id": "r_initial:user"},
            }],
        }

    gemini_batch = {
        "archive_instance_id": archive_id,
        "adapter": "gemini",
        "source": "gemini-web",
        "conversations": [gemini_record("synthetic-a"), gemini_record("synthetic-b")],
    }
    with Store(expected) as oracle:
        for created, unchanged in ((2, 0), (0, 2)):
            receipt = {"conversations": 2, "created": created, "updated": 0, "unchanged": unchanged}
            output = capture(gemini_batch)
            assert (output.returncode, output.stderr) == (0, b""), output.stdout
            assert json.loads(output.stdout[4:]) == save_packet(oracle, gemini_batch) == receipt
            assert rows(db) == rows(expected)
    assert binding_state() == configured

    baseline = rows(db)
    original = configured_claude["conversations"][0]
    other = {
        **original,
        "externalId": "other-native-thread",
        "metadata": {
            "url": "https://claude.ai/chat/other-native-thread",
            "orgId": "another-synthetic-org",
            "capturePrincipal": ["synthetic-user", "another-synthetic-org"],
        },
    }
    mixed_claude = {
        **configured_claude,
        "source": "claude-web",
        "conversations": [original, other],
    }
    # A proven single-room Dot replay is native on this local-only binding.
    replay = capture(dot)
    assert replay.returncode == 0 and not replay.stderr
    assert json.loads(replay.stdout[4:]) == {
        "conversations": 1,
        "created": 0,
        "updated": 0,
        "unchanged": 1,
    }
    assert rows(db) == baseline
    assert binding_state() == configured

    declined = capture(mixed_claude)
    assert (declined.returncode, declined.stdout, declined.stderr) == (75, b"", b"")
    assert rows(db) == baseline
    assert binding_state() == configured

    next_packet = {**packet, "conversations": [renamed("synthetic-provider-fenced")]}
    with Store(db) as owner:
        owner.set_setting("tui_auto_sync", True)
    for active_packet in (next_packet, configured_claude, dot, gemini_batch):
        active = capture(active_packet)
        assert (active.returncode, active.stdout, active.stderr) == (75, b"", b"")
    assert rows(db) == baseline
    with Store(db) as owner:
        owner.set_setting("tui_auto_sync", False)
        with owner.connection:
            owner.connection.execute("INSERT INTO registered_sources VALUES ('synthetic-history')")
    existing_state = binding_state()
    assert existing_state[1] == (0, 1, 0, 0)
    for with_history in (next_packet, configured_claude, dot, gemini_batch):
        denied = capture(with_history)
        assert (denied.returncode, denied.stdout, denied.stderr) == (75, b"", b"")
    assert binding_state() == existing_state
    assert rows(db) == baseline
    # The preexisting same-user path still owns archives with provider state.
    compatible = capture(next_packet, env)
    assert compatible.returncode == 0 and not compatible.stderr
    assert json.loads(compatible.stdout[4:]) == {
        "conversations": 1,
        "created": 1,
        "updated": 0,
        "unchanged": 0,
    }
    assert binding_state() == existing_state


@pytest.mark.skipif(
    sys.platform != "linux" or getattr(os, "geteuid", lambda: 0)() == 0,
    reason="Linux native WAL owner guard",
)
@pytest.mark.parametrize(
    ("provider", "variant", "fault"),
    [("chatgpt", "workspace", "after-commit"), ("gemini", "default", "invalid-receipt")],
)
def test_ordinary_compatibility_exact_writer_and_native_ack(tmp_path, provider, variant, fault):
    from ai_memory.ingest import save_packet

    helper = os.environ.get("AI_MEMORY_RUST_NATIVE_DISCOVERY_TEST_BIN")
    node = shutil.which("node")
    if not helper or not node:
        pytest.skip("Compiled discovery helper and Node are required")
    source = tmp_path / "lib"
    installed = shutil.copytree(SRC, source / "ai_memory")
    shutil.copy2(helper, installed / "memory-rust-native-discovery")
    # Only this disposable local copy injects failures. The actual Store and
    # packet still perform the actual transaction; no synthetic rows are used.
    native = installed / "native.py"
    content = native.read_text()
    before = "            self.db.commit()\n"
    assert content.count(before) == 1
    content = content.replace(
        before,
        before
        + """            if os.environ.get("AI_MEMORY_SYNTHETIC_COMMIT_FAULT") == "after-commit":
                raise sqlite3.OperationalError("synthetic diagnostic: commit succeeded; receipt fault")
""",
    )
    before = '    sys.stdout.buffer.write(struct.pack("=I", len(encoded)) + encoded)\n'
    assert content.count(before) == 1
    content = content.replace(
        before,
        """    if os.environ.get("AI_MEMORY_SYNTHETIC_COMMIT_FAULT") == "invalid-receipt":
        encoded = b'{"conversations":2,"created":2,"updated":0,"unchanged":0}'
"""
        + before,
    )
    before = 'if __name__ == "__main__":\n'
    content = content.replace(
        before,
        """_real_ingest_outcome = Store.ingest_outcome
def _synthetic_precommit(self, *args, **kwargs):
    result = _real_ingest_outcome(self, *args, **kwargs)
    if os.environ.get("AI_MEMORY_SYNTHETIC_COMMIT_FAULT") == "before-commit":
        raise sqlite3.OperationalError("synthetic diagnostic: write rolled back")
    return result
Store.ingest_outcome = _synthetic_precommit

"""
        + before,
    )
    native.write_text(content)
    db = tmp_path / "local.sqlite"
    oracle_path = tmp_path / "oracle.sqlite"
    packet_file = tmp_path / "packet.json"
    browser = tmp_path / "browser"
    env = {**os.environ, "PYTHONPATH": str(source), "XDG_CONFIG_HOME": str(browser)}
    enrollment = subprocess.run(
        [
            sys.executable,
            "-m",
            "ai_memory",
            "--db",
            str(db),
            "connect",
            "--extension-id",
            "a" * 32,
            "--browser",
            "chromium",
        ],
        cwd=tmp_path,
        env=env,
        capture_output=True,
        check=True,
        timeout=10,
    )
    descriptor = json.loads(Path(json.loads(enrollment.stdout)["connection_file"]).read_text())
    archive_id = descriptor["archive_instance_id"]
    manifests = browser / "chromium" / "NativeMessagingHosts"
    manifest = json.loads((manifests / (descriptor["native_host"] + ".json")).read_text())
    assert "--ordinary-native-stdio" in Path(manifest["path"]).read_text()
    scenario = SRC.parents[1] / "scripts/check_browser_native_resume.mjs"
    result = subprocess.run(
        [node, scenario],
        cwd=tmp_path,
        env={
            **env,
            "AI_MEMORY_SYNTHETIC_NATIVE_MANIFESTS": str(manifests),
            "AI_MEMORY_SYNTHETIC_ARCHIVE_ID": archive_id,
            "AI_MEMORY_SYNTHETIC_PACKET_ORACLE": str(packet_file),
            "AI_MEMORY_SYNTHETIC_CRASH_POINT": "1",
            "AI_MEMORY_SYNTHETIC_PROVIDER": provider,
            "AI_MEMORY_SYNTHETIC_WIRE_VARIANT": variant,
            "AI_MEMORY_SYNTHETIC_COMMIT_FAULT": fault,
            "AI_MEMORY_SYNTHETIC_EXPECT_HOST_NO_ACK": "1",
        },
        capture_output=True,
        check=True,
        timeout=35,
    )
    assert b'"durablePending":true' in result.stdout
    assert b'"autoRetryScheduled":false' in result.stdout
    assert b"BROWSER_NATIVE_RECEIPT_PASS" in result.stdout and not result.stderr
    packet = json.loads(packet_file.read_text())
    assert (
        packet["source"].startswith("chatgpt-web-")
        if provider == "chatgpt"
        else (packet["conversations"][0]["messages"][0]["metadata"]["id"] == "record:1")
    )

    def rows(path):
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as conn:
            return [
                conn.execute(sql).fetchall()
                for sql in (
                    "SELECT * FROM conversations ORDER BY id",
                    "SELECT * FROM messages ORDER BY conversation_id,sequence",
                    "SELECT * FROM checkpoints ORDER BY key",
                )
            ]

    with Store(oracle_path) as oracle:
        oracle.set_setting("archive_instance_id", archive_id)
        assert save_packet(oracle, packet)["created"] == 1
        assert save_packet(oracle, packet)["unchanged"] == 1
    baseline = rows(db)
    assert baseline == rows(oracle_path)
    assert len(baseline[0]) == len(baseline[1]) == 1

    packet["conversations"][0]["externalId"] = "synthetic-rolled-back"
    data = json.dumps(packet, ensure_ascii=False).encode()
    precommit = subprocess.run(
        [manifest["path"], manifest["allowed_origins"][0]],
        cwd=tmp_path,
        env={**env, "AI_MEMORY_SYNTHETIC_COMMIT_FAULT": "before-commit"},
        input=struct.pack("=I", len(data)) + data,
        capture_output=True,
        check=True,
        timeout=10,
    )
    assert not precommit.stderr
    assert struct.unpack("=I", precommit.stdout[:4])[0] == len(precommit.stdout[4:])
    assert json.loads(precommit.stdout[4:]) == {"error": "archive_unavailable"}
    assert rows(db) == baseline


@pytest.mark.skipif(
    sys.platform != "linux" or getattr(os, "geteuid", lambda: 0)() == 0,
    reason="Linux native private archive guard",
)
def test_normal_read_and_repair_on_clean_rollback_archive(tmp_path):
    helper = os.environ.get("AI_MEMORY_RUST_NATIVE_DISCOVERY_TEST_BIN")
    if not helper:
        pytest.skip("Set the compiled discovery helper path")
    source = tmp_path / "lib"
    installed = shutil.copytree(SRC, source / "ai_memory")
    shutil.copy2(helper, installed / "memory-rust-native-discovery")
    native = installed / "native.py"
    code = native.read_text()
    signature = "def _read_archive_identity(db: Path) -> str | None:\n"
    assert code.count(signature) == 1
    native.write_text(
        code.replace(
            signature,
            signature
            + (
                '    if os.environ.get("MEMORY_FIXTURE_POISON_REPAIR"):\n'
                '        raise AssertionError("rollback archive opened by Python repair")\n'
            ),
        )
    )
    db, profile = tmp_path / "legacy rollback.sqlite", tmp_path / "browser"
    extension = "a" * 32
    env = {**os.environ, "PYTHONPATH": str(source), "XDG_CONFIG_HOME": str(profile)}
    args = [
        sys.executable,
        "-m",
        "ai_memory",
        "--db",
        str(db),
        "connect",
        "--extension-id",
        extension,
        "--browser",
        "chromium",
    ]
    enrollment = subprocess.run(
        args, cwd=tmp_path, env=env, capture_output=True, check=True, timeout=10
    )
    descriptor = Path(json.loads(enrollment.stdout)["connection_file"])
    stored = descriptor.read_bytes()
    pair = json.loads(stored)
    archive = pair["archive_instance_id"]
    manifests = profile / "chromium" / "NativeMessagingHosts"
    manifest = json.loads((manifests / (pair["native_host"] + ".json")).read_text())
    discover = json.loads(
        (manifests / ("org.ai_memory.connect_" + extension + ".json")).read_text()
    )
    with closing(sqlite3.connect(db)) as conn:
        assert conn.execute("PRAGMA journal_mode=DELETE").fetchone() == ("delete",)

    trap = tmp_path / "must-not-read-in-python" / "ai_memory"
    trap.mkdir(parents=True)
    (trap / "__init__.py").write_text("")
    (trap / "native.py").write_text("raise SystemExit(72)\n")
    poisoned = {**env, "PYTHONPATH": str(trap.parent)}
    before = db.read_bytes()
    assert before[18:20] == b"\x01\x01"

    def launch(host, packet, child_env=poisoned, origin=None, *, no_ack=False):
        body = json.dumps(packet).encode()
        operation = subprocess.run(
            [host["path"], origin or host["allowed_origins"][0]],
            cwd=tmp_path,
            env=child_env,
            input=struct.pack("=I", len(body)) + body,
            capture_output=True,
            timeout=12,
        )
        assert not operation.stderr
        if no_ack:
            assert (operation.returncode, operation.stdout) == (75, b"")
            return None
        assert operation.returncode == 0
        assert struct.unpack("=I", operation.stdout[:4])[0] == len(operation.stdout[4:])
        return json.loads(operation.stdout[4:])

    expected = {"status": "ok", "service": "ai-memory", "schema": 2, "archive_instance_id": archive}
    check = {"op": "check", "archive_instance_id": archive}
    assert launch(discover, {"op": "discover"}) == expected
    assert launch(manifest, check) == expected
    assert launch(manifest, check, origin="chrome-extension://" + "b" * 32 + "/") == {
        "error": "unauthorized"
    }
    assert launch(manifest, {**check, "archive_instance_id": "f" * 32}) == {
        "error": "archive_changed"
    }
    if node := shutil.which("node"):
        active = subprocess.run(
            [
                node,
                SRC.parents[1] / "scripts/check_browser_native_states.mjs",
                "active",
                manifests,
                archive,
            ],
            env=poisoned,
            cwd=tmp_path,
            capture_output=True,
            check=True,
            timeout=18,
        )
        assert active.stdout == b"BROWSER_NATIVE_STATE_PASS active\n" and not active.stderr
    repaired = subprocess.run(
        [*args, "--repair-native"],
        cwd=tmp_path,
        env={**env, "MEMORY_FIXTURE_POISON_REPAIR": "1"},
        capture_output=True,
        check=True,
        timeout=12,
    )
    assert descriptor.read_bytes() == stored
    assert json.loads(repaired.stdout)["auto_connect"]
    assert db.read_bytes() == before
    assert not any(Path(str(db) + suffix).exists() for suffix in ("-wal", "-shm", "-journal"))

    with closing(sqlite3.connect(db)) as writer:
        writer.execute("BEGIN IMMEDIATE")
        writer.execute(
            "UPDATE settings SET value=? WHERE key='archive_instance_id'", (json.dumps("f" * 32),)
        )
        assert Path(str(db) + "-journal").is_file()
        # An external rollback writer is an independent pre-switch decline,
        # not permission to reinterpret its pending UUID.
        assert launch(manifest, check) == {"error": "archive_unavailable"}
        assert launch(manifest, check, child_env=env) == expected
        writer.rollback()
    assert db.read_bytes() == before
    assert launch(manifest, check) == expected

    packet = {
        "adapter": "chatgpt-web",
        "source": "chatgpt-web",
        "archive_instance_id": archive,
        "conversations": [
            {
                "externalId": "stable-legacy",
                "provider": "openai",
                "metadata": {
                    "url": "https://chatgpt.com/c/stable-legacy",
                    "accountId": "account-1",
                    "capturePrincipal": ["user-1", "account-1"],
                },
                "messages": [
                    {
                        "role": "user",
                        "content": "synthetic text",
                        "metadata": {"id": "stable-id"},
                        "parts": [{"id": "p-1", "type": "text", "text": "synthetic text"}],
                    }
                ],
            }
        ],
    }
    launch(manifest, packet, no_ack=True)
    assert db.read_bytes() == before
    assert launch(manifest, packet, child_env=env) == {
        "conversations": 1,
        "created": 1,
        "updated": 0,
        "unchanged": 0,
    }
    assert launch(manifest, packet)["unchanged"] == 1


@pytest.mark.skipif(sys.platform != "linux", reason="Linux Native Messaging registration planner")
@pytest.mark.parametrize("fault", [None, "launcher", "descriptor", "manifest", "duplicate"])
def test_rust_registration_uses_exact_plan_and_fences_forged_artifacts(
    tmp_path, monkeypatch, fault
):
    from ai_memory import _native_helpers, native, rust_catalog
    from ai_memory.diagnostics import PublicInputError

    binary = os.environ.get("AI_MEMORY_RUST_NATIVE_DISCOVERY_TEST_BIN")
    if not binary:
        pytest.skip("Set the compiled discovery helper path")
    installed = tmp_path / "helper ' Ω 🦀"
    shutil.copy2(binary, installed)
    monkeypatch.setattr(
        _native_helpers,
        "bundled_helper",
        lambda name: installed if name == "memory-rust-native-discovery" else None,
    )
    profile = tmp_path / "isolated profile"
    db = tmp_path / "archive ' Ω 🦀.sqlite"
    extension = "a" * 32
    plans = []
    run = rust_catalog._run_local_rust

    statuses = []

    def intercept(command, **kwargs):
        if fault == "install-unconfirmed" and command[1] == "--ordinary-registration-install":
            return b"registration_commit_unconfirmed\n"
        response = run(command, **kwargs)
        if command[1] == "--ordinary-registration-install":
            statuses.append(response)
        if command[1] != "--ordinary-registration-plan":
            return response
        artifacts = json.loads(response)
        plans.append(artifacts.copy())
        if fault is None:
            return response
        if fault == "launcher":
            artifacts["host_launcher"] += "# synthetic unauthorized change\n"
        if fault == "descriptor":
            artifacts["descriptor"] = artifacts["descriptor"].replace('"schema": 2', '"schema": 3')
        if fault == "manifest":
            artifacts["discovery_manifest"] = artifacts["discovery_manifest"].replace(
                extension, "b" * 32
            )
        if fault == "duplicate":
            return b'{"host_launcher":"first","host_launcher":"second"}\n'
        return json.dumps(artifacts).encode()

    monkeypatch.setattr(rust_catalog, "_run_local_rust", intercept)
    if fault is not None:
        with pytest.raises(PublicInputError, match="artifacts could not be verified"):
            native.register(db, extension, "chromium", profile)
        assert len(plans) == 1
        assert not statuses
        assert not (profile / "NativeMessagingHosts").exists()
        assert not (native.workspace_for(db) / "native" / extension).exists()
        return
    installed_pair = native.register(db, extension, "chromium", profile)
    descriptor = Path(installed_pair["connection_file"])
    manifest_dir = profile / "NativeMessagingHosts"
    pair = json.loads(descriptor.read_text())
    outputs = {
        "host_launcher": descriptor.parent / "host",
        "discovery_launcher": descriptor.parent / "discovery",
        "descriptor": descriptor,
        "host_manifest": manifest_dir / (pair["native_host"] + ".json"),
        "discovery_manifest": manifest_dir / ("org.ai_memory.connect_" + extension + ".json"),
    }
    assert len(plans) == 1 and statuses == [b"installed\n"]
    for artifact, file in outputs.items():
        assert file.read_bytes() == plans[0][artifact].encode()
    assert all(
        outputs[key].stat().st_mode & 0o777 == 0o700
        for key in (
            "host_launcher",
            "discovery_launcher",
        )
    )
    assert all(
        outputs[key].stat().st_mode & 0o777 == 0o600
        for key in (
            "descriptor",
            "host_manifest",
            "discovery_manifest",
        )
    )
    artifact_before = descriptor.read_bytes()
    native.register(db, extension, "chromium", profile, repair=True)
    assert plans == [plans[0], plans[0]]
    assert descriptor.read_bytes() == artifact_before

    first_files = {key: file.read_bytes() for key, file in outputs.items()}
    fault = "launcher"
    with pytest.raises(PublicInputError, match="artifacts could not be verified"):
        native.register(db, extension, "chromium", profile, repair=True)
    assert {key: file.read_bytes() for key, file in outputs.items()} == first_files
    fault = None

    other = tmp_path / "other archive.sqlite"
    second = native.register(other, extension, "chromium", profile)
    assert not second["auto_connect"]
    assert statuses == [b"installed\n", b"existing_profile\n"]
    assert not native.register(other, extension, "chromium", profile, repair=True)["auto_connect"]
    assert {key: file.read_bytes() for key, file in outputs.items()} == first_files

    fault = "install-unconfirmed"
    untouched = tmp_path / "independent fresh profile"
    with pytest.raises(PublicInputError, match="could not confirm completion"):
        native.register(tmp_path / "uncertain.sqlite", extension, "chromium", untouched)
    assert not (untouched / "NativeMessagingHosts").exists()
