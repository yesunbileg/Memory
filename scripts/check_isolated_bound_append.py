"""Exercise one synthetic bound append contract in a disposable two-UID Linux guest."""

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

ARCHIVE = "ff0123456789abcdef0123456789abcd"
MARKER = "memory-bound-append-test-only"
SERVICE_UID = 23001
CLIENT_UID = 23002
HELPER = (
    "import_writer::isolated_owner::transport::bound_append_guest"
    "::smoke_distinct_uid_bound_append_helper"
)
PACKET = {
    "adapter": "chatgpt-web",
    "source": "synthetic",
    "archive_instance_id": ARCHIVE,
    "conversations": [
        {
            "externalId": "bound-append",
            "title": "Synthetic Монгол 🦀",
            "messages": [
                {"id": "sealed", "role": "user", "content": "Synthetic sealed turn"},
                {"id": "open", "role": "assistant", "content": "Synthetic open turn"},
            ],
        }
    ],
}
EXPECTED = {"conversations": 1, "created": 0, "updated": 1, "unchanged": 0}


def credential(uid):
    return {"user": uid, "group": uid, "extra_groups": [], "umask": 0o077}


def appended():
    packet = copy.deepcopy(PACKET)
    packet["conversations"][0]["messages"].append(
        {"id": "suffix", "role": "user", "content": "Synthetic new suffix"}
    )
    return packet


def snapshot(path):
    """All logical tables and rowids, byte BLOBs, schema and version, not WAL bytes."""
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        schema = db.execute(
            "SELECT type,name,tbl_name,rootpage,sql FROM sqlite_schema ORDER BY type,name"
        ).fetchall()
        tables = {}
        for kind, name, *_ in schema:
            if kind == "table":
                escaped = name.replace('"', '""')
                tables[name] = db.execute(
                    f'SELECT rowid,* FROM "{escaped}" ORDER BY rowid'
                ).fetchall()
        version = db.execute("PRAGMA user_version").fetchone()[0]
        assert db.execute("PRAGMA quick_check").fetchall() == [("ok",)]
        assert db.execute("PRAGMA foreign_key_check").fetchall() == []
        return version, schema, tables


def static_state(state):
    """Only the validated open-segment cache and append rows may differ."""
    version, schema, tables = state
    preserved = {
        name: rows
        for name, rows in tables.items()
        if name not in {"conversations", "messages", "checkpoints", "segments"}
    }
    preserved["sealed"] = [row for row in tables["segments"] if row[1] == "SEG-1"]
    # There are no source clocks in this witness, so the append doesn't change
    # any prior checkpoint. Compare these rather than ignoring the table.
    preserved["checkpoints"] = tables["checkpoints"]
    return version, schema, preserved


def seed(path):
    from ai_memory.ingest import save_packet
    from ai_memory.store import Store

    with Store(path) as store:
        db = store.connection
        db.execute("INSERT INTO settings VALUES ('archive_instance_id',?)", [json.dumps(ARCHIVE)])
        db.execute(
            "INSERT INTO settings VALUES ('bound_append_test_marker',?)", [json.dumps(MARKER)]
        )
        db.execute("INSERT INTO settings VALUES ('notebook_id',?)", ['"synthetic-bound-provider"'])
        db.commit()
        assert save_packet(store, PACKET)["created"] == 1
        db.executescript("""
            INSERT INTO segments(id,state,revision,created_at,content_hash,word_count)
              VALUES ('SEG-1','sealed',1,'2026-01-01','prior-sealed-cache',12),
                     ('SEG-2','open',1,'2026-01-02','prior-open-cache',8);
            INSERT INTO segment_messages
              SELECT CASE native_id WHEN 'sealed' THEN 'SEG-1' ELSE 'SEG-2' END,id,1 FROM messages;
            INSERT INTO segment_metadata
              SELECT 'SEG-1',id,'{"source":"synthetic immutable"}' FROM conversations;
            INSERT INTO segment_metadata
              SELECT 'SEG-2',id,'{"source":"synthetic open"}' FROM conversations;
            INSERT INTO segment_parents VALUES ('SEG-2','SEG-1');
            INSERT INTO source_map VALUES ('SEG-1','synthetic-provider-alias',1);
            INSERT INTO registered_sources VALUES ('synthetic-provider-alias');
            INSERT INTO sync_jobs(id,segment_id,revision,title,stage,new_source_id)
              VALUES (1,'SEG-1',1,'synthetic pending outbound','registered','synthetic-provider-alias');
        """)
        raw = b"synthetic committed snapshot\n"
        sha = hashlib.sha256(raw).hexdigest()
        db.execute("INSERT INTO outbound_revisions VALUES ('SEG-1',1,1,?,?)", (sha, raw))
        db.execute(
            """INSERT INTO source_receipts
                VALUES ('synthetic-provider-alias','SEG-1',1,1,?,100.0,'ready')""",
            [sha],
        )
        db.execute("INSERT INTO legacy_job_snapshots VALUES (1,'synthetic legacy',?)", [b"legacy"])
        db.execute("INSERT INTO checkpoints VALUES ('synthetic-alias-identity','untouched')")
        db.commit()
    assert not Path(str(path) + "-wal").exists()


def client(socket_path, db_path):
    from ai_memory.isolated_browser_writer import save_browser_packet

    assert os.geteuid() == CLIENT_UID
    for mode in (os.O_RDONLY, os.O_RDWR):
        try:
            handle = os.open(db_path, mode)
        except OSError as error:
            assert error.errno in (errno.EACCES, errno.EPERM)
        else:
            os.close(handle)
            raise AssertionError("authenticated client acquired direct SQLite access")
    assert save_browser_packet(socket_path, SERVICE_UID, appended()) == EXPECTED


def prove(root_binary, ship_binary):
    if os.geteuid() != 0 or sys.platform != "linux":
        raise SystemExit("Run only inside a disposable guest as guest root.")
    with tempfile.TemporaryDirectory(dir="/run", prefix="memory-bound-append-") as temp:
        root = Path(temp)
        root.chmod(0o755)
        seed_file, oracle = root / "seed.sqlite", root / "python.sqlite"
        seed(seed_file)
        baseline = snapshot(seed_file)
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
        assert refusal.returncode == 1
        assert refusal.stderr.strip() == b"writer_preflight_state_refused"
        assert not address.exists()

        helper = subprocess.Popen(
            [root_binary, "--ignored", "--exact", HELPER],
            **credential(SERVICE_UID),
            stdin=subprocess.DEVNULL,
            env=os.environ | {"MEMORY_BOUND_APPEND_SYNTHETIC_ROOT": str(root)},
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
                timeout=25,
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
            assert save_packet(store, appended()) == EXPECTED

        actual = snapshot(destination)
        expected = snapshot(oracle)
        assert actual == expected, [
            table for table in actual[2] if actual[2][table] != expected[2].get(table)
        ]
        assert static_state(actual) == static_state(baseline)
        assert snapshot(seed_file) == baseline
        open_segment = next(row for row in actual[2]["segments"] if row[1] == "SEG-2")
        assert open_segment[2:] == ("open", 1, "2026-01-02", "", 8)
        assert len(actual[2]["messages"]) == 3
        assert actual[2]["conversations"][0][-1] == baseline[2]["conversations"][0][-1] + 1
        print(
            "DUAL_UID_BOUND_APPEND_PARITY_PASS: open cache invalidated; all typed tables, schema and receipts match Python; production gate refused",
            flush=True,
        )


def main():
    if not __debug__:
        raise SystemExit("Requires assertions.")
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
