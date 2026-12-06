"""Synthetic bound candidate behind the shipping generated Rust native launcher."""

import argparse
import copy
import errno
import hashlib
import json
import os
import shutil
import socket
import sqlite3
import stat
import struct
import subprocess
import sys
import tempfile
import time
from contextlib import closing
from pathlib import Path

import check_isolated_bound_append as base

HELPER = (
    "import_writer::isolated_owner::transport::bound_host_guest"
    "::smoke_generated_browser_bound_receipt_helper"
)
PHASES = (
    "capture-disabled",
    "auto-enabled",
    "foreign-principal",
    "wrong-provider",
    "queue-aba",
    "lost-ack",
    "replay",
    "replay-byte-variant",
)


def message(identity, role, text, number):
    return {
        "role": role,
        "content": text,
        "metadata": {"id": identity},
        "parts": [{"id": f"p-{number}", "type": "text", "text": text}],
    }


PACKET = {
    "adapter": "chatgpt-web",
    "source": "chatgpt-web",
    "archive_instance_id": base.ARCHIVE,
    "conversations": [
        {
            "externalId": "bound-append",
            "title": "Synthetic Монгол 🦀",
            "provider": "openai",
            "metadata": {
                "url": "https://chatgpt.com/c/bound-append",
                "accountId": "synthetic-account",
                "capturePrincipal": ["synthetic-user", "synthetic-account"],
            },
            "messages": [
                message("sealed", "user", "Synthetic sealed turn", 1),
                message("open", "assistant", "Synthetic open turn", 2),
            ],
        }
    ],
}
APPENDED = copy.deepcopy(PACKET)
APPENDED["conversations"][0]["messages"].append(
    message("suffix", "user", "Synthetic new suffix", 3)
)


def client(endpoint, home, database):
    from ai_memory.native import register_isolated

    assert os.geteuid() == base.CLIENT_UID
    for flags in (os.O_RDONLY, os.O_RDWR):
        try:
            fd = os.open(database, flags)
        except OSError as error:
            assert error.errno in (errno.EACCES, errno.EPERM)
        else:
            os.close(fd)
            raise AssertionError("native caller obtained archive access")
    os.environ.update(HOME=str(home), XDG_CONFIG_HOME=str(home / ".config"))
    # A direct Rust capture must not enter any Python compatibility child.
    pin = home / "python-must-not-run"
    pin.write_text("#!/bin/sh\nexit 93\n")
    pin.chmod(0o700)
    executable = sys.executable
    try:
        sys.executable = str(pin)
        settings = register_isolated(
            base.ARCHIVE, "a" * 32, "chromium", endpoint, base.SERVICE_UID, reviewed=True
        )
    finally:
        sys.executable = executable
    assert settings["native_host_stdio"] == "rust"
    manifests = home / ".config/chromium/NativeMessagingHosts"

    def load(name):
        item = json.loads((manifests / (name + ".json")).read_text())
        assert "--isolated-native-stdio" in Path(item["path"]).read_text()
        return item

    paired = load("org.ai_memory.archive_" + base.ARCHIVE)
    discovery = load("org.ai_memory.connect_" + "a" * 32)

    def call(manifest, packet, origin=None, *, unconfirmed=False, trailer=b""):
        wire = json.dumps(packet, ensure_ascii=False).encode() + trailer
        completed = subprocess.run(
            [manifest["path"], origin or manifest["allowed_origins"][0]],
            input=struct.pack("=I", len(wire)) + wire,
            capture_output=True,
            timeout=15,
        )
        assert not completed.stderr
        if unconfirmed:
            assert (completed.returncode, completed.stdout) == (75, b"")
            return None
        assert completed.returncode == 0
        assert struct.unpack("=I", completed.stdout[:4])[0] == len(completed.stdout[4:])
        return json.loads(completed.stdout[4:])

    expected = {
        "status": "ok",
        "service": "ai-memory",
        "schema": 2,
        "archive_instance_id": base.ARCHIVE,
    }
    assert call(discovery, {"op": "discover"}) == expected
    assert call(paired, {"op": "check", "archive_instance_id": base.ARCHIVE}) == expected
    assert call(paired, APPENDED, "chrome-extension://" + "b" * 32 + "/") == {
        "error": "unauthorized"
    }
    assert call(paired, {**APPENDED, "archive_instance_id": "b" * 32}) == {
        "error": "archive_changed"
    }
    for phase in PHASES:
        packet = APPENDED
        if phase == "foreign-principal":
            packet = copy.deepcopy(APPENDED)
            packet["conversations"][0]["metadata"]["capturePrincipal"][0] = (
                "different-synthetic-user"
            )
        trailer = b" \n" if phase == "replay-byte-variant" else b""
        if trailer:
            original = json.dumps(packet, ensure_ascii=False).encode()
            assert hashlib.sha256(original).digest() != hashlib.sha256(original + trailer).digest()
        observed = call(paired, packet, unconfirmed=phase == "lost-ack", trailer=trailer)
        if phase != "lost-ack":
            assert observed == {"error": "requires_reconciliation"}, (phase, observed)
        print(phase, flush=True)
        assert sys.stdin.readline() == "verified\n"


def run(test_binary, shipping):
    from ai_memory.ingest import save_packet
    from ai_memory.privacy import MASKING_POLICY
    from ai_memory.store import Store

    assert os.geteuid() == 0 and sys.platform == "linux"
    with tempfile.TemporaryDirectory(dir="/run", prefix="memory-bound-host-") as temp:
        root = Path(temp)
        root.chmod(0o755)
        seed, expected = root / "seed.sqlite", root / "oracle.sqlite"
        base.PACKET = PACKET  # This process owns the isolated fixture.
        base.seed(seed)
        with Store(seed, existing=True) as store, store.connection:
            conn = store.connection
            conn.execute("UPDATE sync_jobs SET stage='cleanup',prior_source_ids='[]' WHERE id=1")
            conn.execute("UPDATE outbound_revisions SET masking_policy=?", (MASKING_POLICY,))
            conn.execute("UPDATE source_receipts SET masking_policy=?", (MASKING_POLICY,))
            conn.execute(
                "INSERT INTO settings VALUES ('bound_host_test_marker','\"generated-host-guest-only\"')"
            )
            conn.execute("INSERT INTO settings VALUES ('tui_auto_sync','false')")
        baseline = base.snapshot(seed)
        shutil.copyfile(seed, expected)
        archive, runtime, profile = root / "a", root / "s", root / "p"
        for path, uid, mode in (
            (archive, base.SERVICE_UID, 0o700),
            (runtime, base.SERVICE_UID, 0o711),
            (profile, base.CLIENT_UID, 0o700),
        ):
            path.mkdir(mode=mode)
            path.chmod(mode)
            os.chown(path, uid, uid)
        database = archive / "archive.sqlite"
        shutil.copyfile(seed, database)
        database.chmod(0o600)
        os.chown(database, base.SERVICE_UID, base.SERVICE_UID)
        endpoint = runtime / "w"
        refused = subprocess.run(
            [shipping, "--check-preprovisioned", archive, endpoint, str(base.CLIENT_UID)],
            **base.credential(base.SERVICE_UID),
            capture_output=True,
            timeout=20,
        )
        assert (
            refused.returncode == 1 and refused.stderr.strip() == b"writer_preflight_state_refused"
        )
        assert not endpoint.exists()

        def start(phase):
            proc = subprocess.Popen(
                [test_binary, "--ignored", "--exact", HELPER],
                **base.credential(base.SERVICE_UID),
                stdin=subprocess.DEVNULL,
                env=os.environ
                | {
                    "MEMORY_BOUND_HOST_TEST_ROOT": str(root),
                    "MEMORY_BOUND_HOST_TEST_PHASE": phase,
                },
            )
            deadline = time.monotonic() + 15
            while not endpoint.exists() or stat.S_IMODE(endpoint.stat().st_mode) != 0o666:
                if proc.poll() is not None or time.monotonic() >= deadline:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait()
                    raise AssertionError("synthetic owner failed to open its socket")
                time.sleep(0.03)
            return proc

        owner = start("initial")
        process = None
        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as outsider:
                outsider.settimeout(5)
                outsider.connect(str(endpoint))
                assert not outsider.recv(1)
            process = subprocess.Popen(
                [sys.executable, __file__, "--client", endpoint, profile, database],
                **base.credential(base.CLIENT_UID),
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                text=True,
            )
            with Store(expected, existing=True) as oracle:
                for phase in PHASES:
                    assert process.stdout.readline().strip() == phase
                    if phase == "lost-ack":
                        assert save_packet(oracle, APPENDED) == base.EXPECTED
                    actual = base.snapshot(database)
                    assert actual == base.snapshot(expected), phase
                    assert base.static_state(actual) == base.static_state(baseline), phase
                    assert not Path(str(database) + ".publish-request.lock").exists()
                    assert not Path(str(database) + ".publish-worker.lock").exists()
                    print("BOUND_GENERATED_HOST_CASE_PASS " + phase, flush=True)
                    if phase == "lost-ack":
                        assert owner.wait(timeout=10) == 0
                        assert not endpoint.exists()
                        # Recreate the exact prior queue rows between owner
                        # processes. A retained connection detects it, but a
                        # fresh connection starts with its own data_version.
                        with (
                            closing(sqlite3.connect(database)) as watching,
                            closing(sqlite3.connect(database)) as mutator,
                        ):
                            old = watching.execute("PRAGMA data_version").fetchone()[0]
                            with mutator:
                                mutator.execute(
                                    "UPDATE sync_jobs SET attempts=attempts+1 WHERE id=1"
                                )
                            with mutator:
                                mutator.execute(
                                    "UPDATE sync_jobs SET attempts=attempts-1 WHERE id=1"
                                )
                            assert watching.execute("PRAGMA data_version").fetchone()[0] != old
                            with closing(sqlite3.connect(database)) as fresh:
                                assert fresh.execute("PRAGMA data_version").fetchone()[0] == old
                            # Retain a writable handle until this comparison
                            # closes so SQLite can clean its fixture sidecars.
                            assert base.snapshot(database) == actual
                        print("BOUND_GENERATED_HOST_QUEUE_RESTART_AMBIGUITY", flush=True)
                        owner = start("recovery")
                    process.stdin.write("verified\n")
                    process.stdin.flush()
            assert process.wait(timeout=10) == 0
            assert owner.wait(timeout=10) == 0
        finally:
            for child in (process, owner):
                if child is not None and child.poll() is None:
                    child.kill()
                    child.wait()
        print("BOUND_GENERATED_BROWSER_HOST_PASS", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client", nargs=3, type=Path)
    parser.add_argument("--test-executable", type=Path)
    parser.add_argument("--shipping-writer", type=Path)
    parser.add_argument("--disposable-guest", action="store_true")
    args = parser.parse_args()
    if args.client:
        client(*args.client)
    elif args.disposable_guest and args.test_executable and args.shipping_writer and __debug__:
        run(args.test_executable, args.shipping_writer)
    else:
        parser.error("Test requires explicit disposable guest selection and enabled assertions")
