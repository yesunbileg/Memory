"""Synthetic owner-supervised exact Native Messaging replay, never production admission."""

import argparse
import errno
import fcntl
import hashlib
import json
import os
import shutil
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
from check_isolated_bound_browser_host import APPENDED, PACKET

HELPER = (
    "import_writer::isolated_owner::transport::bound_exact_receipt_guest"
    "::smoke_generated_bound_exact_receipt"
)
TABLES = {"synthetic_queue_generation", "synthetic_exact_browser_receipt"}
# The guest Python build omits these exported constants. Linux's fixed
# fcntl UAPI uses F_LINUX_SPECIFIC_BASE (1024) plus 9/10, and seal bits 0..3.
ADD_SEALS = getattr(fcntl, "F_ADD_SEALS", 1033)
GET_SEALS = getattr(fcntl, "F_GET_SEALS", 1034)
SEALS = 0x000F


def enroll(endpoint, profile, database):
    from ai_memory.native import register_isolated

    assert os.geteuid() == base.CLIENT_UID
    try:
        fd = os.open(database, os.O_RDONLY)
    except OSError as error:
        assert error.errno in (errno.EACCES, errno.EPERM)
    else:
        os.close(fd)
        raise AssertionError("browser UID can read protected archive")
    os.environ.update(HOME=str(profile), XDG_CONFIG_HOME=str(profile / ".config"))
    pinned = profile / "python-must-not-run"
    pinned.write_text("#!/bin/sh\nexit 93\n")
    pinned.chmod(0o700)
    sys.executable = str(pinned)
    result = register_isolated(
        base.ARCHIVE, "a" * 32, "chromium", endpoint, base.SERVICE_UID, reviewed=True
    )
    assert result["native_host_stdio"] == "rust"


def mutate_queue(database):
    """All synthetic queue changes advance owner state in the same SQL commits."""
    assert os.geteuid() == base.SERVICE_UID
    with closing(sqlite3.connect(database)) as db:
        for change in (1, -1):
            with db:
                db.execute("UPDATE sync_jobs SET attempts=attempts+? WHERE id=1", (change,))
                db.execute("UPDATE synthetic_queue_generation SET epoch=epoch+1 WHERE singleton=1")


def clean_snapshot(path):
    version, schema, contents = base.snapshot(path)
    return (
        version,
        [row for row in schema if row[2] not in TABLES],
        {name: table for name, table in contents.items() if name not in TABLES},
    )


def watch_ledger(database):
    with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as db:
        return (
            db.execute("SELECT epoch FROM synthetic_queue_generation").fetchone()[0],
            db.execute("SELECT * FROM synthetic_exact_browser_receipt").fetchall(),
        )


def launch(owner, manifest, raw, *, wrong_pid=False, attest=True):
    # Only the fixture supervisor sees and can provide the private control
    # record. The unprivileged launcher gets the immutable input FD itself.
    assert os.geteuid() == 0
    frame = struct.pack("=I", len(raw)) + raw
    fd = os.memfd_create(
        "bound-fixture-stdin", getattr(os, "MFD_ALLOW_SEALING", 2) | getattr(os, "MFD_CLOEXEC", 1)
    )
    try:
        assert os.write(fd, frame) == len(frame)
        fcntl.fcntl(fd, ADD_SEALS, SEALS)
        assert fcntl.fcntl(fd, GET_SEALS) == SEALS
        try:
            os.pwrite(fd, b"x", 4)
        except OSError as error:
            assert error.errno == errno.EPERM
        else:
            raise AssertionError("fixture frame was mutable")
        witnessed = os.pread(fd, len(frame), 0)
        assert witnessed == frame
        os.lseek(fd, 0, os.SEEK_SET)
        with subprocess.Popen(
            [manifest["path"], manifest["allowed_origins"][0]],
            **base.credential(base.CLIENT_UID),
            stdin=fd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        ) as child:
            if attest:
                owner.stdin.write(
                    json.dumps(
                        {
                            "pid": child.pid + int(wrong_pid),
                            "uid": base.CLIENT_UID,
                            "archive": base.ARCHIVE,
                            "raw": witnessed[4:].decode(),
                            "raw_sha256": hashlib.sha256(witnessed).hexdigest(),
                        },
                        ensure_ascii=False,
                    ).encode()
                    + b"\n"
                )
            else:
                owner.stdin.write(b"\n")
            owner.stdin.flush()
            out, err = child.communicate(timeout=18)
            assert not err
            if child.returncode == 75:
                assert not out
                return None
            assert child.returncode == 0
            assert struct.unpack("=I", out[:4])[0] == len(out[4:])
            return json.loads(out[4:])
    finally:
        os.close(fd)


def run(test_binary, shipping):
    from ai_memory.ingest import save_packet
    from ai_memory.privacy import MASKING_POLICY
    from ai_memory.store import Store

    assert os.geteuid() == 0 and sys.platform == "linux"
    with tempfile.TemporaryDirectory(dir="/run", prefix="memory-bound-exact-") as temp:
        root = Path(temp)
        root.chmod(0o755)
        seed, expected = root / "seed.sqlite", root / "oracle.sqlite"
        base.PACKET = PACKET
        base.seed(seed)
        with Store(seed, existing=True) as fixture, fixture.connection:
            db = fixture.connection
            db.execute("UPDATE sync_jobs SET stage='cleanup',prior_source_ids='[]' WHERE id=1")
            db.execute("UPDATE outbound_revisions SET masking_policy=?", (MASKING_POLICY,))
            db.execute("UPDATE source_receipts SET masking_policy=?", (MASKING_POLICY,))
            db.executescript("""
                INSERT INTO settings VALUES ('bound_exact_marker','"supervisor-only"');
                INSERT INTO settings VALUES ('tui_auto_sync','false');
                CREATE TABLE synthetic_queue_generation(
                    singleton INTEGER PRIMARY KEY CHECK(singleton=1), epoch INTEGER NOT NULL
                );
                INSERT INTO synthetic_queue_generation VALUES(1,0);
                CREATE TABLE synthetic_exact_browser_receipt(
                    archive TEXT NOT NULL, caller_uid INTEGER NOT NULL, raw_sha TEXT NOT NULL,
                    projection_sha TEXT NOT NULL, queue_epoch INTEGER NOT NULL, queue_sha TEXT NOT NULL,
                    conversations INTEGER NOT NULL, created INTEGER NOT NULL,
                    updated INTEGER NOT NULL, unchanged INTEGER NOT NULL,
                    PRIMARY KEY(archive,caller_uid,raw_sha)
                );
            """)
        shutil.copyfile(seed, expected)
        baseline = clean_snapshot(seed)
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

        def start(phase):
            proc = subprocess.Popen(
                [test_binary, "--ignored", "--exact", HELPER],
                **base.credential(base.SERVICE_UID),
                stdin=subprocess.PIPE,
                env=os.environ
                | {
                    "MEMORY_BOUND_EXACT_TEST_ROOT": str(root),
                    "MEMORY_BOUND_EXACT_TEST_PHASE": phase,
                },
            )
            deadline = time.monotonic() + 15
            while not endpoint.exists() or stat.S_IMODE(endpoint.stat().st_mode) != 0o666:
                if proc.poll() is not None or time.monotonic() >= deadline:
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait()
                    raise AssertionError("attested fixture owner could not bind socket")
                time.sleep(0.03)
            return proc

        def foreground(*args, uid):
            subprocess.run(
                [sys.executable, __file__, *args], **base.credential(uid), check=True, timeout=30
            )

        raw = json.dumps(APPENDED, ensure_ascii=False).encode()
        changed_raw = raw + b" \n"
        assert json.loads(raw) == json.loads(changed_raw)
        denial = {"error": "requires_reconciliation"}
        owner = start("initial")
        try:
            foreground("--client-enroll", endpoint, profile, database, uid=base.CLIENT_UID)
            manifests = profile / ".config/chromium/NativeMessagingHosts"
            manifest = json.loads(
                (manifests / ("org.ai_memory.archive_" + base.ARCHIVE + ".json")).read_text()
            )
            assert "--isolated-native-stdio" in Path(manifest["path"]).read_text()
            assert launch(owner, manifest, raw) is None
            assert owner.wait(timeout=10) == 0
            print("BOUND_EXACT_RECEIPT_COMMIT_WITH_LOST_ACK_PASS", flush=True)

            with Store(expected, existing=True) as oracle:
                assert save_packet(oracle, APPENDED) == base.EXPECTED

            # Keep an existing writable SQLite handle during root-side
            # inspection so its final close cleans read-only WAL sidecars.
            with closing(sqlite3.connect(database)) as db:
                db.execute("BEGIN IMMEDIATE")
                db.rollback()
                expected_rows = clean_snapshot(expected)
                assert clean_snapshot(database) == expected_rows
                assert base.static_state(expected_rows) == base.static_state(baseline)
                first_epoch, first_ledger = watch_ledger(database)
                assert first_epoch == 0 and len(first_ledger) == 1
                assert first_ledger[0][0:3] == (
                    base.ARCHIVE,
                    base.CLIENT_UID,
                    hashlib.sha256(struct.pack("=I", len(raw)) + raw).hexdigest(),
                )
                assert first_ledger[0][-4:] == (1, 0, 1, 0)

            owner = start("replay")
            assert launch(owner, manifest, raw) == base.EXPECTED
            assert launch(owner, manifest, changed_raw) == denial
            assert launch(owner, manifest, raw, wrong_pid=True) == denial
            assert launch(owner, manifest, raw, attest=False) == denial
            assert owner.wait(timeout=10) == 0
            print("BOUND_EXACT_RECEIPT_RESTART_RAW_AND_PID_PASS", flush=True)

            foreground("--mutate-queue", database, uid=base.SERVICE_UID)
            owner = start("changed")
            assert launch(owner, manifest, raw) == denial
            assert owner.wait(timeout=10) == 0
            assert clean_snapshot(database) == expected_rows
            assert watch_ledger(database) == (2, first_ledger)
            assert not Path(str(database) + ".publish-request.lock").exists()
            assert not Path(str(database) + ".publish-worker.lock").exists()
            print("BOUND_EXACT_RECEIPT_GENERATION_ABA_DENIED", flush=True)
        finally:
            if owner.poll() is None:
                owner.kill()
                owner.wait()
        print("BOUND_EXACT_BROWSER_RECEIPT_PASS", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client-enroll", nargs=3, type=Path)
    parser.add_argument("--mutate-queue", type=Path)
    parser.add_argument("--test-executable", type=Path)
    parser.add_argument("--shipping-writer", type=Path)
    parser.add_argument("--disposable-guest", action="store_true")
    args = parser.parse_args()
    if args.client_enroll:
        enroll(*args.client_enroll)
    elif args.mutate_queue:
        mutate_queue(args.mutate_queue)
    elif args.disposable_guest and args.test_executable and args.shipping_writer and __debug__:
        run(args.test_executable, args.shipping_writer)
    else:
        parser.error("Test requires explicit disposable guest selection")
