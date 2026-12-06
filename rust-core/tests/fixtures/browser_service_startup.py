"""Synthetic shipping-binary admission proof; only run in a disposable Linux guest."""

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

SERVICE = 23001
CLIENT = 23002
INSTANCE = "0123456789abcdef0123456789abcdef"
PYTHON = "/usr/bin/python3"


def credential(uid):
    return {"user": uid, "group": uid, "extra_groups": [], "umask": 0o077}


def prepare(root, schema, case):
    archive = root / case
    archive.mkdir(mode=0o700)
    runtime = root / (case + "-socket")
    runtime.mkdir(mode=0o711)
    # Explicit modes, independent of the invoking process's umask.
    runtime.chmod(0o711)
    database = archive / "archive.sqlite"
    with closing(sqlite3.connect(database)) as connection:
        connection.executescript(schema)
        if case != "missing":
            connection.execute(
                "INSERT INTO settings VALUES ('archive_instance_id', ?)",
                (json.dumps(INSTANCE),),
            )
        if case == "bound":
            connection.execute(
                "INSERT INTO settings VALUES ('notebook_id', ?)",
                (json.dumps("synthetic-notebook"),),
            )
        connection.commit()
        assert connection.execute("PRAGMA journal_mode=WAL").fetchone() == ("wal",)
    archive.chmod(0o700)
    database.chmod(0o600)
    for path in (archive, database, runtime):
        os.chown(path, SERVICE, SERVICE)
    return archive, runtime / "w", database


def fingerprint(database):
    # SQLite may create or remove an empty WAL during read-only admission.
    # Compare the complete durable main bytes and all WAL bytes, not mere
    # sidecar existence or transient shared-memory lock state.
    wal = database.with_name(database.name + "-wal")
    return database.read_bytes(), wal.read_bytes() if wal.exists() else b""


def run_refused(binary, schema, root, case, error):
    archive, endpoint, database = prepare(root, schema, case)
    before = fingerprint(database)
    for flag, expected in (
        ("--check-preprovisioned", error),
        ("--preprovisioned", "writer_start_refused"),
    ):
        result = subprocess.run(
            [binary, flag, archive, endpoint, str(CLIENT)],
            **credential(SERVICE),
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        assert (result.returncode, result.stdout, result.stderr) == (1, "", expected + "\n")
        assert not os.path.lexists(endpoint)
        assert fingerprint(database) == before


CLIENT_PROBE = r"""
import json
import os
import socket
import struct
import sys

endpoint, database, service, client, instance = sys.argv[1:]
assert os.geteuid() == int(client) and client != service
# The legacy client cannot open the newly provisioned service-owned inode.
try:
    fd = os.open(database, os.O_RDWR)
except PermissionError:
    pass
else:
    os.close(fd)
    raise AssertionError("client could open private archive")

def exact(peer, n):
    result = bytearray()
    while len(result) < n:
        data = peer.recv(n - len(result))
        assert data, "truncated service response"
        result.extend(data)
    return result

with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
    peer.settimeout(5)
    peer.connect(endpoint)
    pid, uid, _ = struct.unpack("iII", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    assert pid > 0 and uid == int(service)
    body = json.dumps({"version": 1, "op": "identity"}).encode()
    peer.sendall(struct.pack("!I", len(body)) + body)
    peer.shutdown(socket.SHUT_WR)
    (size,) = struct.unpack("!I", exact(peer, 4))
    assert 0 < size < 1024
    assert json.loads(exact(peer, size)) == {
        "version": 1,
        "status": "ok",
        "archive_instance_id": instance,
    }
    assert peer.recv(1) == b""
"""


def run_eligible(binary, schema, root):
    archive, endpoint, database = prepare(root, schema, "eligible")
    before = fingerprint(database)
    args = [archive, endpoint, str(CLIENT)]
    checked = subprocess.run(
        [binary, "--check-preprovisioned", *args],
        **credential(SERVICE),
        capture_output=True,
        text=True,
        timeout=10,
        check=True,
    )
    assert checked.stdout == "writer_preflight_ok_not_activated\n"
    assert not checked.stderr and not os.path.lexists(endpoint)
    assert fingerprint(database) == before

    daemon = subprocess.Popen(
        [binary, "--preprovisioned", *args],
        **credential(SERVICE),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
    )
    try:
        deadline = time.monotonic() + 10
        while not endpoint.exists() or stat.S_IMODE(endpoint.stat().st_mode) != 0o666:
            assert daemon.poll() is None and time.monotonic() < deadline, "service not ready"
            time.sleep(0.02)
        subprocess.run(
            [
                PYTHON, "-I", "-c", CLIENT_PROBE, endpoint, database,
                str(SERVICE), str(CLIENT), INSTANCE,
            ],
            **credential(CLIENT),
            timeout=10,
            check=True,
        )
        assert daemon.poll() is None
        assert fingerprint(database) == before
    finally:
        if daemon.poll() is None:
            daemon.terminate()
            try:
                daemon.wait(timeout=5)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()


def main():
    assert sys.platform == "linux" and os.geteuid() == 0 and __debug__
    source, schema = sys.argv[1:]
    assert Path(source).is_absolute()
    assert Path("/run").resolve() == Path("/run")
    # Only this fresh fixture and copied shipping executable are touched.
    with tempfile.TemporaryDirectory(prefix="memory-startup-", dir="/run") as directory:
        root = Path(directory)
        root.chmod(0o755)
        binary = root / "writer"
        shutil.copyfile(source, binary)
        binary.chmod(0o755)
        run_refused(binary, schema, root, "bound", "writer_preflight_state_refused")
        run_refused(binary, schema, root, "missing", "writer_preflight_archive_refused")
        run_eligible(binary, schema, root)
    print("DUAL_UID_STARTUP_PASS: bound/missing denied without durable writes; unbound identity and private inode verified", flush=True)


if __name__ == "__main__":
    main()
