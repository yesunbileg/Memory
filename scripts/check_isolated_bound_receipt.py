"""Test-only receipt read-to-write ownership inside a synthetic two-UID guest."""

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
    EXPECTED,
    SERVICE_UID,
    appended,
    credential,
    seed,
    snapshot,
)

HELPER = (
    "import_writer::isolated_owner::transport::bound_receipt_guest"
    "::smoke_distinct_uid_bound_receipt_helper"
)
CASES = (
    "missing-job",
    "wrong-notebook",
    "wrong-source",
    "wrong-snapshot",
    "not-ready",
    "wrong-ticket",
    "wrong-archive",
    "expired",
    "queue-aba",
    "stable",
    "replay",
)


def read(sock, size):
    incoming = bytearray()
    while len(incoming) < size:
        chunk = sock.recv(size - len(incoming))
        assert chunk
        incoming.extend(chunk)
    return incoming


def rpc(address, op, *, archive_instance_id=ARCHIVE, **fields):
    from ai_memory.isolated_browser_writer import _verified_peer

    body = json.dumps(
        {"version": 1, "archive_instance_id": archive_instance_id, "op": op, **fields}
    ).encode()
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as transport:
        transport.settimeout(10)
        transport.connect(str(address))
        assert _verified_peer(transport, SERVICE_UID)
        transport.sendall(struct.pack("!I", len(body)) + body)
        transport.shutdown(socket.SHUT_WR)
        size = struct.unpack("!I", read(transport, 4))[0]
        assert 0 < size <= 4096
        reply = json.loads(read(transport, size))
        assert transport.recv(1) == b""
        return reply


def client(address, db):
    from ai_memory.ingest import _normalize_packet

    assert os.geteuid() == CLIENT_UID
    for mode in (os.O_RDONLY, os.O_RDWR):
        try:
            fd = os.open(db, mode)
        except OSError as error:
            assert error.errno in (errno.EACCES, errno.EPERM)
        else:
            os.close(fd)
            raise AssertionError("client obtained a direct archive handle")
    prior = None
    for case in CASES:
        if case == "replay":
            assert prior and rpc(address, "commit", ticket=prior) == {
                "version": 1,
                "error": "ticket_required",
            }
        else:
            result = rpc(
                address,
                "prepare",
                job=2 if case == "missing-job" else 1,
                conversations=_normalize_packet(appended()),
            )
            if case in CASES[:5]:
                assert result == {"version": 1, "error": "receipt_unverified"}
            else:
                assert set(result) == {"version", "archive_instance_id", "ticket"}
                assert result["version"] == 1 and result["archive_instance_id"] == ARCHIVE
                ticket = result["ticket"]
                assert len(ticket) == 64 and all(c in "0123456789abcdef" for c in ticket)
                assert ticket != prior
                if case == "wrong-ticket":
                    ticket = "0" * 64
                if case == "stable":
                    print("active-ticket " + ticket, flush=True)
                    assert sys.stdin.readline() == "foreign-denied\n"
                receipt = rpc(
                    address,
                    "commit",
                    ticket=ticket,
                    archive_instance_id=("f" * 32) if case == "wrong-archive" else ARCHIVE,
                )
                if case in {"wrong-ticket", "wrong-archive", "expired"}:
                    assert receipt == {"version": 1, "error": "ticket_required"}
                elif case == "queue-aba":
                    assert receipt == {
                        "version": 1,
                        "error": "receipt_scope_changed",
                        "retryable": True,
                    }
                else:
                    assert case == "stable"
                    assert receipt == {
                        "version": 1,
                        "archive_instance_id": ARCHIVE,
                        "receipt": EXPECTED,
                    }
                    prior = ticket
        print(case, flush=True)
        assert sys.stdin.readline() == "verified\n"


def run(test_binary, shipping):
    from ai_memory.ingest import save_packet
    from ai_memory.privacy import MASKING_POLICY
    from ai_memory.store import Store

    if os.geteuid() != 0 or sys.platform != "linux":
        raise SystemExit("Run only inside a disposable Linux guest as guest root")
    with tempfile.TemporaryDirectory(dir="/run", prefix="memory-bound-receipt-") as temporary:
        root = Path(temporary)
        root.chmod(0o755)
        seed_file, oracle = root / "seed.sqlite", root / "python.sqlite"
        seed(seed_file)
        with Store(seed_file, existing=True) as archive:
            db = archive.connection
            db.execute("UPDATE sync_jobs SET stage='cleanup',prior_source_ids='[]' WHERE id=1")
            db.execute("UPDATE outbound_revisions SET masking_policy=?", [MASKING_POLICY])
            db.execute("UPDATE source_receipts SET masking_policy=?", [MASKING_POLICY])
            db.execute(
                "INSERT INTO settings VALUES ('bound_receipt_test_marker','\"receipt-guest-only\"')"
            )
            db.commit()
        baseline = snapshot(seed_file)
        shutil.copyfile(seed_file, oracle)
        archive = root / "a"
        archive.mkdir(mode=0o700)
        db_path = archive / "archive.sqlite"
        shutil.copyfile(seed_file, db_path)
        db_path.chmod(0o600)
        runtime = root / "s"
        runtime.mkdir()
        runtime.chmod(0o711)
        for item in (archive, db_path, runtime):
            os.chown(item, SERVICE_UID, SERVICE_UID)
        address = runtime / "w"
        closed = subprocess.run(
            [shipping, "--check-preprovisioned", archive, address, str(CLIENT_UID)],
            **credential(SERVICE_UID),
            capture_output=True,
            timeout=15,
        )
        assert closed.returncode == 1 and closed.stderr.strip() == b"writer_preflight_state_refused"
        assert not address.exists()
        service = subprocess.Popen(
            [test_binary, "--ignored", "--exact", HELPER],
            **credential(SERVICE_UID),
            stdin=subprocess.DEVNULL,
            env=os.environ | {"MEMORY_BOUND_RECEIPT_SYNTHETIC_ROOT": str(root)},
        )
        proc = None
        try:
            deadline = time.monotonic() + 10
            while not address.exists() or stat.S_IMODE(address.stat().st_mode) != 0o666:
                assert service.poll() is None and time.monotonic() < deadline
                time.sleep(0.02)
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as foreign:
                foreign.settimeout(5)
                foreign.connect(str(address))
                assert foreign.recv(1) == b""
            proc = subprocess.Popen(
                [sys.executable, __file__, "--client", address, db_path],
                **credential(CLIENT_UID),
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                text=True,
            )
            with Store(oracle, existing=True) as legacy:
                for case in CASES:
                    if case == "stable":
                        tag, ticket = proc.stdout.readline().strip().split()
                        assert tag == "active-ticket"
                        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as foreign:
                            foreign.settimeout(5)
                            foreign.connect(str(address))
                            body = json.dumps(
                                {
                                    "version": 1,
                                    "op": "commit",
                                    "archive_instance_id": ARCHIVE,
                                    "ticket": ticket,
                                }
                            ).encode()
                            try:
                                foreign.sendall(struct.pack("!I", len(body)) + body)
                                assert foreign.recv(1) == b""
                            except (BrokenPipeError, ConnectionResetError):
                                pass
                        proc.stdin.write("foreign-denied\n")
                        proc.stdin.flush()
                    assert proc.stdout.readline().strip() == case, case
                    if case == "stable":
                        assert save_packet(legacy, appended()) == EXPECTED
                    expected = snapshot(oracle)
                    observed = snapshot(db_path)
                    assert observed == expected, case
                    for table in (
                        "sync_jobs",
                        "source_map",
                        "registered_sources",
                        "source_receipts",
                        "outbound_revisions",
                        "legacy_job_snapshots",
                    ):
                        assert observed[2][table] == baseline[2][table], (case, table)
                    proc.stdin.write("verified\n")
                    proc.stdin.flush()
            assert proc.wait(timeout=10) == 0
            assert service.wait(timeout=10) == 0
        finally:
            for child in (proc, service):
                if child is not None and child.poll() is None:
                    child.kill()
                    child.wait()
        print("BOUND_RECEIPT_HANDSHAKE_DUAL_UID_PASS", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--client", nargs=2, type=Path)
    parser.add_argument("--test-executable", type=Path)
    parser.add_argument("--shipping-writer", type=Path)
    parser.add_argument("--disposable-guest", action="store_true")
    args = parser.parse_args()
    if args.client:
        client(*args.client)
    elif args.disposable_guest and args.test_executable and args.shipping_writer:
        run(args.test_executable, args.shipping_writer)
    else:
        parser.error("Test requires explicit disposable guest selection")
