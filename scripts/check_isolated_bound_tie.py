"""Exercise one private conflict retention/replay in a disposable two-UID Linux guest."""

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
    PACKET,
    SERVICE_UID,
    credential,
    seed,
    snapshot,
)

HELPER = (
    "import_writer::isolated_owner::transport::bound_tie_guest::smoke_distinct_uid_bound_tie_helper"
)
CLOCK = 1767315600000
NEWER = 1767402000000
ALT = 'Private tied alternative "Монгол 🦀"\n\tbinary\x00del\x7f'
FIRST = {"conversations": 1, "created": 0, "updated": 1, "unchanged": 0, "capture_conflicts": 1}
REPLAY = {"conversations": 1, "created": 0, "updated": 0, "unchanged": 1, "capture_conflicts": 1}


def raw_packet(clock=CLOCK, *, changed=True):
    browser = copy.deepcopy(PACKET)
    target = browser["conversations"][0]["messages"][0]
    target["updatedAt"] = clock
    if changed:
        target["content"] = ALT
    return browser


def seed_tie(path):
    from ai_memory.ingest import save_packet
    from ai_memory.store import Store

    seed(path)
    with Store(path, existing=True) as store:
        store.connection.execute(
            "INSERT INTO settings VALUES ('bound_tie_test_marker',?)",
            [json.dumps("memory-bound-tie-test-only")],
        )
        store.connection.commit()
        assert save_packet(store, raw_packet(changed=False)) == {
            "conversations": 1,
            "created": 0,
            "updated": 0,
            "unchanged": 1,
        }
    assert not Path(str(path) + "-wal").exists()


def client(socket_path, db_path):
    from ai_memory.ingest import _normalize_packet
    from ai_memory.isolated_browser_writer import BrowserWriterError, _exchange

    assert os.geteuid() == CLIENT_UID
    for mode in (os.O_RDONLY, os.O_RDWR):
        try:
            handle = os.open(db_path, mode)
        except OSError as error:
            assert error.errno in (errno.EACCES, errno.EPERM)
        else:
            os.close(handle)
            raise AssertionError("fixture's SQLite path not protected by service UID")

    def send(browser):
        body = json.dumps(
            {
                "version": 1,
                "archive_instance_id": ARCHIVE,
                "conversations": _normalize_packet(browser),
            },
            ensure_ascii=False,
        ).encode()
        response = _exchange(socket_path, SERVICE_UID, body, write=True)
        assert response.keys() == {"version", "archive_instance_id", "receipt"}
        assert response["archive_instance_id"] == ARCHIVE
        return response["receipt"]

    try:
        send(raw_packet(NEWER))
    except BrowserWriterError as error:
        assert str(error) == "requires_reconciliation"
    else:
        raise AssertionError("newer content was silently treated as a tie")
    assert send(raw_packet()) == FIRST
    assert send(raw_packet()) == REPLAY


def prove(test_binary, shipping_writer):
    if sys.platform != "linux" or os.geteuid() != 0:
        raise SystemExit("Run only as guest root in a disposable Linux guest")
    with tempfile.TemporaryDirectory(dir="/run", prefix="memory-bound-tie-") as temp:
        root = Path(temp)
        root.chmod(0o755)
        original = root / "seed.sqlite"
        seed_tie(original)
        before = snapshot(original)
        oracle = root / "oracle.sqlite"
        shutil.copyfile(original, oracle)
        archive = root / "a"
        archive.mkdir(mode=0o700)
        db = archive / "archive.sqlite"
        shutil.copyfile(original, db)
        db.chmod(0o600)
        os.chown(db, SERVICE_UID, SERVICE_UID)
        os.chown(archive, SERVICE_UID, SERVICE_UID)
        runtime = root / "s"
        runtime.mkdir(mode=0o711)
        runtime.chmod(0o711)
        os.chown(runtime, SERVICE_UID, SERVICE_UID)
        address = runtime / "w"

        refusal = subprocess.run(
            [shipping_writer, "--check-preprovisioned", archive, address, str(CLIENT_UID)],
            **credential(SERVICE_UID),
            capture_output=True,
            timeout=15,
        )
        assert (
            refusal.returncode == 1 and refusal.stderr.strip() == b"writer_preflight_state_refused"
        )
        assert not address.exists()

        helper = subprocess.Popen(
            [test_binary, "--ignored", "--exact", HELPER],
            **credential(SERVICE_UID),
            stdin=subprocess.DEVNULL,
            env=os.environ | {"MEMORY_BOUND_TIE_SYNTHETIC_ROOT": str(root)},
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
            assert helper.wait(timeout=10) == 0
        finally:
            if helper.poll() is None:
                helper.kill()
                helper.wait()

        from ai_memory.ingest import save_packet
        from ai_memory.store import Store

        with Store(oracle, existing=True) as store:
            assert save_packet(store, raw_packet()) == FIRST
            first = snapshot(oracle)
            assert save_packet(store, raw_packet()) == REPLAY
            assert snapshot(oracle) == first

        actual = snapshot(db)
        assert actual == first, [
            table for table in actual[2] if actual[2][table] != first[2].get(table)
        ]
        assert all(
            actual[2][table] == before[2][table]
            for table in actual[2]
            if table not in {"conversations", "checkpoints"}
        )
        assert actual[2]["conversations"][0][-1] == before[2]["conversations"][0][-1] + 1
        (alternate,) = [
            row for row in actual[2]["checkpoints"] if row[1].startswith("capture-conflict:")
        ]
        assert json.loads(alternate[2])["messages"][0]["text"] == ALT
        assert [row for row in actual[2]["checkpoints"] if row != alternate] == before[2][
            "checkpoints"
        ]
        assert snapshot(original) == before
        print(
            "DUAL_UID_BOUND_TIE_PARITY_PASS: exact alternate retained once, canonical rows/caches and aliases untouched; replay receipt matches Python",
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
    prove(args.test_executable, args.shipping_writer)


if __name__ == "__main__":
    main()
