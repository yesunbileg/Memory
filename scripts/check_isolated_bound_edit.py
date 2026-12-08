"""Exercise one synthetic bound text edit; activation remains refused."""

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
    CLIENT_UID,
    EXPECTED,
    PACKET,
    SERVICE_UID,
    credential,
    seed,
    snapshot,
)

HELPER = (
    "import_writer::isolated_owner::transport::bound_edit_guest"
    "::smoke_distinct_uid_bound_edit_helper"
)
# Browser timestamps arrive as Unix milliseconds in the hstry wire format.
OLDER = 1767315600000
STALE = 1767229200000
NEWER = 1767402000000
NEW_TEXT = "Corrected private synthetic note Монгол 🦀"


def text_packet(clock, *, edit=False):
    packet = copy.deepcopy(PACKET)
    first, second = packet["conversations"][0]["messages"]
    first["updatedAt"] = clock
    second["updatedAt"] = OLDER
    if edit:
        first["content"] = NEW_TEXT
    return packet


def seed_edit(path):
    from ai_memory.ingest import save_packet
    from ai_memory.store import Store

    seed(path)
    with Store(path, existing=True) as store:
        store.connection.execute(
            "INSERT INTO settings VALUES ('bound_edit_test_marker',?)",
            [json.dumps("memory-bound-edit-test-only")],
        )
        store.connection.execute(
            """INSERT INTO segments(id,state,revision,created_at,content_hash,word_count)
               VALUES ('SEG-3','sealed',1,'2026-01-03','unrelated-retained-cache',5)""",
        )
        store.connection.commit()
        same = save_packet(store, text_packet(OLDER))
        assert same == {"conversations": 1, "created": 0, "updated": 0, "unchanged": 1}
    assert not Path(str(path) + "-wal").exists()


def read_free_client(socket_path, db_path):
    from ai_memory.isolated_browser_writer import BrowserWriterError, save_browser_packet

    assert os.geteuid() == CLIENT_UID
    for flags in (os.O_RDONLY, os.O_RDWR):
        try:
            handle = os.open(db_path, flags)
        except OSError as error:
            assert error.errno in (errno.EACCES, errno.EPERM)
        else:
            os.close(handle)
            raise AssertionError("bound SQLite is not service-UID isolated")
    for clock in (STALE, OLDER):
        try:
            save_browser_packet(socket_path, SERVICE_UID, text_packet(clock, edit=True))
        except BrowserWriterError as error:
            assert str(error) == "requires_reconciliation"
        else:
            raise AssertionError("stale or tied edit did not fail closed")
    assert save_browser_packet(socket_path, SERVICE_UID, text_packet(NEWER, edit=True)) == EXPECTED


def prove(root_binary, ship_binary):
    if os.geteuid() != 0 or sys.platform != "linux":
        raise SystemExit("Run only inside a disposable guest as guest root.")
    with tempfile.TemporaryDirectory(dir="/run", prefix="memory-bound-edit-") as temp:
        root = Path(temp)
        root.chmod(0o755)
        seed_file = root / "seed.sqlite"
        oracle = root / "python.sqlite"
        seed_edit(seed_file)
        initial = snapshot(seed_file)
        shutil.copyfile(seed_file, oracle)
        archive_dir = root / "a"
        archive_dir.mkdir(mode=0o700)
        destination = archive_dir / "archive.sqlite"
        shutil.copyfile(seed_file, destination)
        destination.chmod(0o600)
        os.chown(destination, SERVICE_UID, SERVICE_UID)
        os.chown(archive_dir, SERVICE_UID, SERVICE_UID)
        runtime = root / "s"
        runtime.mkdir(mode=0o711)
        runtime.chmod(0o711)
        os.chown(runtime, SERVICE_UID, SERVICE_UID)
        address = runtime / "w"

        refusal = subprocess.run(
            [ship_binary, "--check-preprovisioned", archive_dir, address, str(CLIENT_UID)],
            **credential(SERVICE_UID),
            capture_output=True,
            timeout=15,
        )
        assert (
            refusal.returncode == 1 and refusal.stderr.strip() == b"writer_preflight_state_refused"
        )
        assert not address.exists()

        helper = subprocess.Popen(
            [root_binary, "--ignored", "--exact", HELPER],
            **credential(SERVICE_UID),
            stdin=subprocess.DEVNULL,
            env=os.environ | {"MEMORY_BOUND_EDIT_SYNTHETIC_ROOT": str(root)},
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
                [sys.executable, __file__, "--client", address, destination],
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
            assert save_packet(store, text_packet(NEWER, edit=True)) == EXPECTED

        actual = snapshot(destination)
        expected = snapshot(oracle)
        assert actual == expected, [
            table for table in actual[2] if actual[2][table] != expected[2].get(table)
        ]
        unchanged = set(initial[2]) - {"conversations", "messages", "checkpoints", "segments"}
        assert all(initial[2][table] == actual[2][table] for table in unchanged)
        assert [row[5] for row in actual[2]["segments"]] == ["", "", "unrelated-retained-cache"]
        assert next(row for row in actual[2]["messages"] if row[3] == "sealed")[7] == NEW_TEXT
        clock_before = next(
            row for row in initial[2]["checkpoints"] if row[1].startswith("message-version:")
        )
        clock_after = next(row for row in actual[2]["checkpoints"] if row[1] == clock_before[1])
        assert clock_before[0] != clock_after[0] and clock_before[2] != clock_after[2]
        sibling_before = next(
            row
            for row in initial[2]["checkpoints"]
            if row[1].startswith("message-version:") and row[1] != clock_before[1]
        )
        sibling_after = next(row for row in actual[2]["checkpoints"] if row[1] == sibling_before[1])
        assert sibling_before[0] != sibling_after[0] and sibling_before[2] == sibling_after[2]
        assert snapshot(seed_file) == initial
        print(
            "DUAL_UID_BOUND_EDIT_PARITY_PASS: sealed/open caches, version rowid and all typed rows match Python; aliases, receipts and immutable snapshots unchanged",
            flush=True,
        )


def main():
    if not __debug__:
        raise SystemExit("Requires assertions.")
    if len(sys.argv) == 4 and sys.argv[1] == "--client":
        read_free_client(Path(sys.argv[2]), Path(sys.argv[3]))
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-executable", type=Path, required=True)
    parser.add_argument("--shipping-writer", type=Path, required=True)
    parser.add_argument("--disposable-guest", action="store_true", required=True)
    args = parser.parse_args()
    prove(args.test_executable, args.shipping_writer)


if __name__ == "__main__":
    main()
