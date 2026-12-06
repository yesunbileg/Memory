"""Exercise the opaque bound-SQL binding fence in a disposable two-UID guest."""

import argparse
import errno
import json
import os
import shutil
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from check_isolated_bound_append import (
    ARCHIVE,
    CLIENT_UID,
    SERVICE_UID,
    credential,
    seed,
    snapshot,
)

HELPER = (
    "import_writer::isolated_owner::transport::bound_binding_guest"
    "::smoke_distinct_uid_bound_binding_helper"
)
SCOPE_CHANGED = {"version": 1, "error": "provider_binding_changed", "retryable": True}


def seed_binding(path):
    from ai_memory.store import Store

    seed(path)
    with Store(path, existing=True) as store:
        store.connection.executemany(
            "INSERT INTO settings VALUES (?,?)",
            [
                ("bound_binding_test_marker", json.dumps("memory-bound-binding-test-only")),
                ("notebook_identity", json.dumps({"display": "not-show-bind-value"})),
                ("notebook_login_profile", json.dumps("not-show-local-profile")),
                ("storage_path", json.dumps("/does-not-exist/do-not-read-session")),
                ("tui_auto_sync", "false"),
            ],
        )
        store.connection.commit()
    assert not Path(str(path) + "-wal").exists()


def exact(peer, count):
    chunks = bytearray()
    while len(chunks) < count:
        part = peer.recv(count - len(chunks))
        assert part
        chunks.extend(part)
    return chunks


def client(socket_path, db_path):
    # Use the existing mutual kernel peer check without enabling the
    # production client to accept this test-only retry/error extension.
    from ai_memory.isolated_browser_writer import _verified_peer

    assert os.geteuid() == CLIENT_UID
    for mode in (os.O_RDONLY, os.O_RDWR):
        try:
            descriptor = os.open(db_path, mode)
        except OSError as error:
            assert error.errno in (errno.EACCES, errno.EPERM)
        else:
            os.close(descriptor)
            raise AssertionError("archive is not service-UID isolated")

    def send():
        payload = json.dumps(
            {"version": 1, "archive_instance_id": ARCHIVE, "conversations": []},
        ).encode()
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
            peer.settimeout(10)
            peer.connect(str(socket_path))
            assert _verified_peer(peer, SERVICE_UID)
            peer.sendall(struct.pack("!I", len(payload)) + payload)
            peer.shutdown(socket.SHUT_WR)
            (size,) = struct.unpack("!I", exact(peer, 4))
            assert 1 <= size <= 4096
            value = json.loads(exact(peer, size))
            assert peer.recv(1) == b""
            return value

    assert send() == SCOPE_CHANGED
    assert send() == SCOPE_CHANGED
    assert send() == {
        "version": 1,
        "archive_instance_id": ARCHIVE,
        "receipt": {"conversations": 0, "created": 0, "updated": 0, "unchanged": 0},
    }


def run(test_binary, writer_binary):
    if sys.platform != "linux" or os.geteuid() != 0:
        raise SystemExit("Run only as guest root in a disposable Linux guest.")
    with tempfile.TemporaryDirectory(dir="/run", prefix="memory-bound-binding-") as name:
        root = Path(name)
        root.chmod(0o755)
        seed_file = root / "seed.sqlite"
        seed_binding(seed_file)
        before = snapshot(seed_file)

        archive = root / "a"
        archive.mkdir(mode=0o700)
        db = archive / "archive.sqlite"
        shutil.copyfile(seed_file, db)
        db.chmod(0o600)
        os.chown(db, SERVICE_UID, SERVICE_UID)
        os.chown(archive, SERVICE_UID, SERVICE_UID)
        runtime = root / "s"
        runtime.mkdir(mode=0o711)
        runtime.chmod(0o711)
        os.chown(runtime, SERVICE_UID, SERVICE_UID)
        address = runtime / "w"
        preflight = subprocess.run(
            [writer_binary, "--check-preprovisioned", archive, address, str(CLIENT_UID)],
            **credential(SERVICE_UID),
            capture_output=True,
            timeout=15,
        )
        assert (
            preflight.returncode == 1
            and preflight.stderr.strip() == b"writer_preflight_state_refused"
        )
        assert not address.exists()

        helper = subprocess.Popen(
            [test_binary, "--ignored", "--exact", HELPER],
            **credential(SERVICE_UID),
            stdin=subprocess.DEVNULL,
            env=os.environ | {"MEMORY_BOUND_BINDING_SYNTHETIC_ROOT": str(root)},
        )
        try:
            expires = time.monotonic() + 15
            while not address.exists() or stat.S_IMODE(address.stat().st_mode) != 0o666:
                assert helper.poll() is None and time.monotonic() < expires
                time.sleep(0.02)
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
                peer.settimeout(5)
                peer.connect(str(address))
                try:
                    peer.sendall(struct.pack("!I", 2) + b"{}")
                    assert peer.recv(1) == b""
                except (ConnectionResetError, BrokenPipeError):
                    pass
            subprocess.run(
                [sys.executable, __file__, "--client", address, db],
                **credential(CLIENT_UID),
                timeout=30,
                check=True,
            )
            assert helper.wait(timeout=15) == 0
        finally:
            if helper.poll() is None:
                helper.kill()
                helper.wait()

        actual = snapshot(db)
        assert actual[:2] == before[:2]
        assert all(actual[2][key] == before[2][key] for key in before[2] if key != "checkpoints")
        (probe,) = [r for r in actual[2]["checkpoints"] if r[1] == "bound-witness-probe"]
        assert [r for r in actual[2]["checkpoints"] if r != probe] == before[2]["checkpoints"]
        assert snapshot(seed_file) == before
        print(
            "DUAL_UID_BOUND_BINDING_FENCE_PASS: swap and ABA refused before mutation; stable witness committed one synthetic probe; scope remains disabled",
            flush=True,
        )


def main():
    if not __debug__:
        raise SystemExit("Requires assertions")
    if len(sys.argv) == 4 and sys.argv[1] == "--client":
        client(Path(sys.argv[2]), Path(sys.argv[3]))
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-executable", type=Path, required=True)
    parser.add_argument("--shipping-writer", type=Path, required=True)
    parser.add_argument("--disposable-guest", action="store_true", required=True)
    options = parser.parse_args()
    run(options.test_executable, options.shipping_writer)


if __name__ == "__main__":
    main()
