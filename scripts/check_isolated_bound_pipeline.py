"""Exercise one integrated bound append/edit/tie pipeline in a disposable Linux guest."""

import argparse
import copy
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
    PACKET,
    SERVICE_UID,
    credential,
    seed,
    snapshot,
)

HELPER = (
    "import_writer::isolated_owner::transport::bound_pipeline_guest"
    "::smoke_distinct_uid_bound_pipeline_helper"
)
CASES = ("append-aba", "append", "edit-swap", "edit-rollback", "edit", "tie", "replay")
OLDER = 1767315600000
NEWER = 1767402000000


def packet(case):
    output = copy.deepcopy(PACKET)
    messages = output["conversations"][0]["messages"]
    messages[0]["updatedAt"] = OLDER
    if case != "seed":
        messages.append({"id": "new", "role": "user", "content": "Synthetic appended turn"})
    if case in {"edit-swap", "edit-rollback", "edit", "tie", "replay"}:
        messages[0]["updatedAt"] = NEWER
        messages[0]["content"] = "Synthetic corrected sealed turn Монгол"
    if case in {"tie", "replay"}:
        messages[0]["content"] = 'Synthetic tied alternate "Монгол"\n\x00'
    return output


def receipt_for(case):
    if case == "tie":
        return EXPECTED | {"capture_conflicts": 1}
    if case == "replay":
        return EXPECTED | {"updated": 0, "unchanged": 1, "capture_conflicts": 1}
    return EXPECTED


def seed_pipeline(path):
    from ai_memory.ingest import save_packet
    from ai_memory.store import Store

    seed(path)
    with Store(path, existing=True) as store:
        store.connection.execute(
            "INSERT INTO settings VALUES ('bound_pipeline_test_marker',?)",
            [json.dumps("memory-bound-pipeline-test-only")],
        )
        store.connection.commit()
        assert save_packet(store, packet("seed")) == {
            "conversations": 1,
            "created": 0,
            "updated": 0,
            "unchanged": 1,
        }
    assert not Path(str(path) + "-wal").exists()


def receive(sock, count):
    value = bytearray()
    while len(value) < count:
        part = sock.recv(count - len(value))
        assert part
        value.extend(part)
    return value


def client(socket_path, db_file):
    from ai_memory.ingest import _normalize_packet
    from ai_memory.isolated_browser_writer import _verified_peer

    assert os.geteuid() == CLIENT_UID
    for flags in (os.O_RDONLY, os.O_RDWR):
        try:
            descriptor = os.open(db_file, flags)
        except OSError as error:
            assert error.errno in (errno.EACCES, errno.EPERM)
        else:
            os.close(descriptor)
            raise AssertionError("client obtained a direct SQLite handle")

    for case in CASES:
        frame = json.dumps(
            {
                "version": 1,
                "archive_instance_id": ARCHIVE,
                "conversations": _normalize_packet(packet(case)),
            },
            ensure_ascii=False,
        ).encode()
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(10)
            sock.connect(str(socket_path))
            assert _verified_peer(sock, SERVICE_UID)
            sock.sendall(struct.pack("!I", len(frame)) + frame)
            sock.shutdown(socket.SHUT_WR)
            (length,) = struct.unpack("!I", receive(sock, 4))
            assert 0 < length <= 4096
            response = json.loads(receive(sock, length))
            assert sock.recv(1) == b""
        if case in {"append-aba", "edit-swap"}:
            assert response == {
                "version": 1,
                "error": "provider_binding_changed",
                "retryable": True,
            }
        elif case == "edit-rollback":
            assert response == {"version": 1, "error": "fixture_rollback"}
        else:
            assert response == {
                "version": 1,
                "archive_instance_id": ARCHIVE,
                "receipt": receipt_for(case),
            }
        print(case, flush=True)
        assert sys.stdin.readline() == "verified\n"


def run(test_binary, writer_binary):
    if os.geteuid() != 0 or sys.platform != "linux":
        raise SystemExit("Run only inside a disposable Linux guest as guest root")
    with tempfile.TemporaryDirectory(dir="/run", prefix="memory-bound-pipeline-") as temporary:
        root = Path(temporary)
        root.chmod(0o755)
        seed_file, oracle = root / "seed.sqlite", root / "python.sqlite"
        seed_pipeline(seed_file)
        baseline = snapshot(seed_file)
        shutil.copyfile(seed_file, oracle)
        archive = root / "a"
        archive.mkdir(mode=0o700)
        db_path = archive / "archive.sqlite"
        shutil.copyfile(seed_file, db_path)
        db_path.chmod(0o600)
        os.chown(db_path, SERVICE_UID, SERVICE_UID)
        os.chown(archive, SERVICE_UID, SERVICE_UID)
        runtime = root / "s"
        runtime.mkdir(mode=0o711)
        runtime.chmod(0o711)
        os.chown(runtime, SERVICE_UID, SERVICE_UID)
        address = runtime / "w"

        gate = subprocess.run(
            [writer_binary, "--check-preprovisioned", archive, address, str(CLIENT_UID)],
            **credential(SERVICE_UID),
            capture_output=True,
            timeout=15,
        )
        assert gate.returncode == 1 and gate.stderr.strip() == b"writer_preflight_state_refused"
        assert not address.exists()

        helper = subprocess.Popen(
            [test_binary, "--ignored", "--exact", HELPER],
            **credential(SERVICE_UID),
            stdin=subprocess.DEVNULL,
            env=os.environ | {"MEMORY_BOUND_PIPELINE_SYNTHETIC_ROOT": str(root)},
        )
        proc = None
        try:
            expires = time.monotonic() + 15
            while not address.exists() or stat.S_IMODE(address.stat().st_mode) != 0o666:
                assert helper.poll() is None and time.monotonic() < expires
                time.sleep(0.02)
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as probe:
                probe.settimeout(5)
                probe.connect(str(address))
                try:
                    probe.sendall(struct.pack("!I", 2) + b"{}")
                    assert probe.recv(1) == b""
                except (ConnectionResetError, BrokenPipeError):
                    pass

            from ai_memory.ingest import save_packet
            from ai_memory.store import Store

            proc = subprocess.Popen(
                [sys.executable, __file__, "--client", address, db_path],
                **credential(CLIENT_UID),
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                text=True,
            )
            with Store(oracle, existing=True) as legacy:
                previous = baseline
                for case in CASES:
                    assert proc.stdout.readline().strip() == case
                    if case not in {"append-aba", "edit-swap", "edit-rollback"}:
                        assert save_packet(legacy, packet(case)) == receipt_for(case)
                    expected = snapshot(oracle)
                    observed = snapshot(db_path)
                    assert observed == expected, [
                        key for key in observed[2] if observed[2][key] != expected[2].get(key)
                    ]
                    if case in {"append-aba", "edit-swap", "edit-rollback", "replay"}:
                        assert previous == observed
                    previous = observed
                    print(f"DUAL_UID_BOUND_PIPELINE_STEP_PASS: {case}; 14 typed tables", flush=True)
                    proc.stdin.write("verified\n")
                    proc.stdin.flush()
            proc.stdin.close()
            assert proc.wait(timeout=10) == 0
            assert helper.wait(timeout=10) == 0
        finally:
            if proc is not None and proc.poll() is None:
                proc.kill()
                proc.wait()
            if helper.poll() is None:
                helper.kill()
                helper.wait()

        final = snapshot(db_path)
        assert len(final[2]["messages"]) == len(baseline[2]["messages"]) + 1
        assert final[2]["conversations"][0][-1] == baseline[2]["conversations"][0][-1] + 3
        assert [row for row in final[2]["checkpoints"] if row[1].startswith("capture-conflict:")]
        assert all(
            final[2][key] == baseline[2][key]
            for key in baseline[2]
            if key not in {"conversations", "messages", "checkpoints", "segments"}
        )
        assert snapshot(seed_file) == baseline
        print(
            "DUAL_UID_BOUND_PIPELINE_PASS: same WAL owner; append/edit/tie/replay, stale binding and rollback matched Python; shipping gate refused",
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
    args = parser.parse_args()
    run(args.test_executable, args.shipping_writer)


if __name__ == "__main__":
    main()
