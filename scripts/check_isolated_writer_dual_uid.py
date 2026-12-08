"""Explicit synthetic dual-UID smoke. Run as root inside a disposable Linux guest only."""

import argparse
import errno
import hashlib
import json
import os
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

INSTANCE = "0123456789abcdef0123456789abcdef"
OTHER_INSTANCE = "abcdef0123456789abcdef0123456789"
SERVICE_UID = 23001
CLIENT_UID = 23002
PACKET = {
    "archive_instance_id": INSTANCE,
    "source": "synthetic",
    "adapter": "chatgpt-web",
    "conversations": [
        {
            "externalId": "smoke",
            "title": "Монгол 🦀",
            "messages": [{"id": "one", "role": "user", "content": "Synthetic question"}],
        },
    ],
}
QUERIES = (
    "SELECT * FROM conversations ORDER BY id",
    "SELECT * FROM messages ORDER BY conversation_id,sequence",
    "SELECT * FROM checkpoints ORDER BY key",
)


def synthetic_chat_id():
    from ai_memory.store import digest

    return "CG-" + digest(["chatgpt", PACKET["source"], "smoke"])[:16].upper()


def credential(uid):
    return {"user": uid, "group": uid, "extra_groups": [], "umask": 0o077}


def provision(filename, schema):
    with closing(sqlite3.connect(filename)) as db:
        db.executescript(schema.read_text(encoding="utf-8"))
        db.execute("INSERT INTO settings VALUES ('archive_instance_id',?)", (json.dumps(INSTANCE),))
        db.commit()
        assert db.execute("PRAGMA journal_mode=WAL").fetchone() == ("wal",)
    filename.chmod(0o600)
    assert not any(Path(str(filename) + suffix).exists() for suffix in ("-wal", "-shm"))


def rows(filename):
    with closing(sqlite3.connect(filename.as_uri() + "?mode=ro", uri=True)) as db:
        return [db.execute(query).fetchall() for query in QUERIES]


def child_clients(socket_path, archive, expected_uid, action):
    # Deliberately import the actual client only after privilege drop.
    from ai_memory.isolated_browser_writer import (
        BrowserWriterError,
        query_browser_writer_identity,
        read_browser_writer_show,
        read_browser_writer_status,
        save_browser_packet,
    )

    assert os.geteuid() == CLIENT_UID
    for flags in (os.O_RDONLY, os.O_RDWR):
        try:
            fd = os.open(archive, flags)
        except OSError as exc:
            assert exc.errno in (errno.EACCES, errno.EPERM)
        else:
            os.close(fd)
            raise AssertionError("client obtained a legacy SQLite handle")
    if action == "wrong_service":
        try:
            query_browser_writer_identity(socket_path, expected_uid)
        except BrowserWriterError as exc:
            assert str(exc) == "writer_unverified"
            return
        raise AssertionError("client accepted wrong service identity")

    if action == "status":
        assert query_browser_writer_identity(socket_path, expected_uid) == INSTANCE
        assert query_browser_writer_identity(socket_path, expected_uid, INSTANCE) == INSTANCE
        try:
            query_browser_writer_identity(socket_path, expected_uid, OTHER_INSTANCE)
        except BrowserWriterError as exc:
            assert str(exc) == "archive_changed"
        else:
            raise AssertionError("status accepted mismatched archive identity")
        return

    if action == "projection":
        home = socket_path.parent.parent / "client"
        identity = synthetic_chat_id()
        (home / "projected-status.json").write_bytes(
            read_browser_writer_status(socket_path, expected_uid, INSTANCE),
        )
        (home / "projected-show.json").write_bytes(
            read_browser_writer_show(socket_path, expected_uid, INSTANCE, identity),
        )
        for read, wrong, code in (
            (read_browser_writer_status, [OTHER_INSTANCE], "archive_changed"),
            (read_browser_writer_show, [INSTANCE, "missing"], "chat_missing"),
            (read_browser_writer_show, [OTHER_INSTANCE, identity], "archive_changed"),
        ):
            try:
                read(socket_path, expected_uid, *wrong)
            except BrowserWriterError as exc:
                assert str(exc) == code
            else:
                raise AssertionError("projection accepted unrelated archive or ID")
        return

    if action == "launcher":
        test_enrolled_launcher(socket_path, expected_uid)
        return

    bad = PACKET | {"archive_instance_id": OTHER_INSTANCE}
    try:
        save_browser_packet(socket_path, expected_uid, bad)
    except BrowserWriterError as exc:
        assert str(exc) == "requires_reconciliation"
    else:
        raise AssertionError("writer accepted mismatched archive identity")
    receipt = save_browser_packet(socket_path, expected_uid, PACKET)
    assert receipt == {"conversations": 1, "created": 1, "updated": 0, "unchanged": 0}
    PACKET["conversations"][0]["messages"].append(
        {"id": "two", "role": "assistant", "content": "Synthetic answer"}
    )
    receipt = save_browser_packet(socket_path, expected_uid, PACKET)
    assert receipt == {"conversations": 1, "created": 0, "updated": 1, "unchanged": 0}
    receipt = save_browser_packet(socket_path, expected_uid, PACKET)
    assert receipt == {"conversations": 1, "created": 0, "updated": 0, "unchanged": 1}


def test_enrolled_launcher(socket_path, service_uid):
    home = socket_path.parent.parent / "client"
    env = os.environ | {"HOME": str(home), "XDG_CONFIG_HOME": str(home / ".config")}
    extension = "a" * 32
    enrolled = subprocess.run(
        [
            sys.executable,
            "-m",
            "ai_memory.native",
            "--enroll-isolated",
            "--reviewed",
            "--archive-instance-id",
            INSTANCE,
            "--extension-id",
            extension,
            "--browser",
            "chromium",
            "--socket",
            socket_path,
            "--service-uid",
            str(service_uid),
        ],
        env=env,
        check=True,
        capture_output=True,
        text=True,
        timeout=25,
    )
    installation = json.loads(enrolled.stdout)
    if os.environ.get("MEMORY_GUEST_EXPECT_RUST_NATIVE") == "1":
        assert installation["native_host_stdio"] == "rust", installation
    package = json.loads(Path(installation["connection_file"]).read_text())
    assert package["archive_instance_id"] == INSTANCE and installation["auto_connect"]
    manifests = home / ".config/chromium/NativeMessagingHosts"

    def exchange(name, payload, *, browser_origin=None):
        manifest = json.loads((manifests / (name + ".json")).read_text())
        if os.environ.get("MEMORY_GUEST_EXPECT_RUST_NATIVE") == "1":
            assert "--isolated-native-stdio" in Path(manifest["path"]).read_text()
        origin = manifest["allowed_origins"][0] if browser_origin is None else browser_origin
        framed = json.dumps(payload).encode("utf-8")
        result = subprocess.run(
            [manifest["path"], origin],
            input=struct.pack("=I", len(framed)) + framed,
            env=env,
            check=True,
            capture_output=True,
            timeout=25,
        ).stdout
        assert len(result) >= 4
        assert struct.unpack("=I", result[:4]) == (len(result) - 4,)
        return json.loads(result[4:])

    paired = package["native_host"]
    prefixed = "org.ai_memory.connect_" + extension
    health = {"status": "ok", "service": "ai-memory", "schema": 2, "archive_instance_id": INSTANCE}
    assert exchange(prefixed, {"op": "discover"}) == health
    assert exchange(paired, {"op": "check", "archive_instance_id": INSTANCE}) == health
    assert exchange(paired, {"op": "check", "archive_instance_id": OTHER_INSTANCE}) == {
        "error": "archive_changed",
    }
    assert exchange(
        prefixed, {"op": "discover"}, browser_origin="chrome-extension://" + "b" * 32 + "/"
    ) == {
        "error": "unauthorized",
    }
    PACKET["conversations"][0]["messages"].append(
        {"id": "two", "role": "assistant", "content": "Synthetic answer"},
    )
    assert exchange(paired, PACKET) == {
        "conversations": 1,
        "created": 0,
        "updated": 0,
        "unchanged": 1,
    }
    print(
        "DUAL_UID_ENROLLED_LAUNCHER_PASS: discover, check, origin denial, idempotent capture",
        flush=True,
    )


def unauthorized_probe(socket_path):
    # Both root and a distinct, unconfigured ordinary UID must be denied.
    assert os.geteuid() in (0, SERVICE_UID + 2)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
        peer.settimeout(3)
        peer.connect(str(socket_path))
        try:
            raw = json.dumps(
                {
                    "version": 1,
                    "op": "show",
                    "archive_instance_id": INSTANCE,
                    "chat_id": synthetic_chat_id(),
                }
            ).encode()
            peer.sendall(struct.pack("!I", len(raw)) + raw)
            peer.shutdown(socket.SHUT_WR)
            assert peer.recv(1) == b""
        except (ConnectionResetError, BrokenPipeError):
            pass


def smoke_cli_reads(cli_binary, socket_path, client_home):
    identity = synthetic_chat_id()

    def invoke(*args, uid=CLIENT_UID, archive=INSTANCE, service=SERVICE_UID):
        return subprocess.run(
            [
                cli_binary,
                "--isolated-socket",
                socket_path,
                "--isolated-service-uid",
                str(service),
                "--isolated-archive-id",
                archive,
                *args,
            ],
            **credential(uid),
            capture_output=True,
            timeout=20,
        )

    for command, args in (("status", ()), ("show", (identity,))):
        observed = invoke(command, *args)
        assert observed.returncode == 0, observed.stdout
        assert observed.stdout == (client_home / f"projected-{command}.json").read_bytes()

    for result, expected in (
        (invoke("status", archive=OTHER_INSTANCE), "archive_changed"),
        (invoke("show", identity, archive=OTHER_INSTANCE), "archive_changed"),
        (invoke("show", "missing"), "chat_missing"),
        (invoke("show", identity, service=SERVICE_UID + 2), "isolated_writer_unverified"),
        (invoke("show", identity, uid=SERVICE_UID + 2), "isolated_writer_unavailable"),
    ):
        assert result.returncode == 1
        reply = json.loads(result.stdout)
        assert set(reply) == {"error"} and reply["error"]["code"] == expected

    print(
        "DUAL_UID_RUST_CLI_PASS: canonical status/show, foreign archive and UID denied", flush=True
    )


def run(binary, schema, work_parent, cli_binary=None):
    if os.geteuid() != 0 or sys.platform != "linux":
        raise SystemExit("Run only as root inside an explicitly disposable Linux guest.")
    if (
        not binary.is_absolute()
        or not work_parent.is_absolute()
        or (cli_binary is not None and not cli_binary.is_absolute())
    ):
        raise SystemExit("Use absolute binary and fixture-parent paths.")
    with tempfile.TemporaryDirectory(prefix="mw-", dir=work_parent) as temporary:
        root = Path(temporary)
        root.chmod(0o755)
        archive, runtime = root / "a", root / "s"
        client_home = root / "client"
        client_home.mkdir(mode=0o700)
        os.chown(client_home, CLIENT_UID, CLIENT_UID)
        archive.mkdir(mode=0o700)
        runtime.mkdir(mode=0o711)
        runtime.chmod(0o711)
        filename = archive / "archive.sqlite"
        provision(filename, schema)
        os.chown(filename, SERVICE_UID, SERVICE_UID)
        os.chown(archive, SERVICE_UID, SERVICE_UID)
        os.chown(runtime, SERVICE_UID, SERVICE_UID)
        socket_path = runtime / "w"
        args = [archive, socket_path, str(CLIENT_UID)]
        preflight = subprocess.run(
            [binary, "--check-preprovisioned", *args],
            **credential(SERVICE_UID),
            capture_output=True,
            text=True,
            timeout=15,
        )
        assert preflight.returncode == 0, preflight.stderr
        assert preflight.stdout == "writer_preflight_ok_not_activated\n"
        assert not socket_path.exists() and rows(filename) == [[], [], []]

        daemon = subprocess.Popen(
            [binary, "--preprovisioned", *args],
            **credential(SERVICE_UID),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
        )
        try:
            expires = time.monotonic() + 10
            while True:
                assert daemon.poll() is None, "writer did not start"
                if socket_path.exists() and stat.S_IMODE(socket_path.stat().st_mode) == 0o666:
                    break
                assert time.monotonic() < expires, "writer socket not created"
                time.sleep(0.02)
            unauthorized_probe(socket_path)
            subprocess.run(
                [sys.executable, __file__, "--unauthorized-probe", socket_path],
                **credential(SERVICE_UID + 2),
                timeout=10,
                check=True,
            )
            for uid, action in (
                (SERVICE_UID + 2, "wrong_service"),
                (SERVICE_UID, "status"),
                (SERVICE_UID, "correct"),
                (SERVICE_UID, "launcher"),
                (SERVICE_UID, "projection"),
            ):
                subprocess.run(
                    [sys.executable, __file__, "--child", socket_path, filename, str(uid), action],
                    **credential(CLIENT_UID),
                    timeout=90 if action == "launcher" else 30,
                    check=True,
                )
                if action in ("wrong_service", "status"):
                    assert rows(filename) == [[], [], []]
                    print(f"DUAL_UID_IDENTITY_{action.upper()}_PASS: no stored rows", flush=True)
                elif action == "correct":
                    baseline = rows(filename)
                else:
                    assert rows(filename) == baseline
            if cli_binary is not None:
                smoke_cli_reads(cli_binary, socket_path, client_home)
                assert rows(filename) == baseline
        finally:
            daemon.terminate()
            try:
                daemon.wait(timeout=5)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()

        from ai_memory.ingest import save_packet
        from ai_memory.store import Store

        reference = root / "reference.sqlite"
        provision(reference, schema)
        with Store(reference, existing=True) as store:
            save_packet(store, PACKET)
            PACKET["conversations"][0]["messages"].append(
                {"id": "two", "role": "assistant", "content": "Synthetic answer"}
            )
            save_packet(store, PACKET)
            save_packet(store, PACKET)
            expected_status = (
                json.dumps(store.status(), ensure_ascii=False, indent=2) + "\n"
            ).encode()
            expected_show = (
                json.dumps(
                    store.get_conversation(synthetic_chat_id()),
                    ensure_ascii=False,
                    indent=2,
                )
                + "\n"
            ).encode()
            assert (client_home / "projected-status.json").read_bytes() == expected_status
            assert (client_home / "projected-show.json").read_bytes() == expected_show
        assert rows(filename) == rows(reference)
        with closing(sqlite3.connect(filename)) as db:
            assert db.execute("PRAGMA quick_check").fetchall() == [("ok",)]
            assert not db.execute("PRAGMA foreign_key_check").fetchall()
        print(
            "DUAL_UID_PROJECTIONS_PASS: exact status/show bytes, mismatches denied, no writes",
            flush=True,
        )
        print(
            "DUAL_UID_WRITER_SMOKE_PASS: authenticated service/client, denied legacy access, exact rows",
            flush=True,
        )


def normalized_pages(data):
    data = bytearray(data)
    data[18:20] = b"\0" * 2
    data[24:28] = b"\0" * 4
    data[92:100] = b"\0" * 8
    return bytes(data)


def portable_schema_witness(filename):
    digest = hashlib.sha256(b"memory-v3-schema-v1\0")
    with closing(sqlite3.connect(filename.as_uri() + "?mode=ro", uri=True)) as db:
        for key in ("user_version", "schema_version", "application_id"):
            number = db.execute("PRAGMA " + key).fetchone()[0]
            digest.update(number.to_bytes(8, "big", signed=True))
        for kind, name, table, page, sql in db.execute(
            "SELECT type,name,tbl_name,rootpage,sql FROM sqlite_schema ORDER BY type,name",
        ):
            digest.update(b"R")
            for field in (kind, name, table, sql):
                if field is None:
                    digest.update(b"N")
                else:
                    raw = field.encode()
                    digest.update(b"T" + len(raw).to_bytes(8, "big") + raw)
            digest.update(page.to_bytes(8, "big", signed=True))
    return digest.hexdigest()


def provision_existing(binary, schema, work_parent, cli_binary=None):
    """Qualify the existing-archive migration independently of launcher tests."""
    from ai_memory.ingest import save_packet
    from ai_memory.store import Store

    if os.geteuid() != 0 or sys.platform != "linux" or not work_parent.is_absolute():
        raise SystemExit("Run only as root inside an explicitly disposable Linux guest.")
    with tempfile.TemporaryDirectory(prefix="mp-", dir=work_parent) as temporary:
        root = Path(temporary)
        root.chmod(0o755)
        portable = root / "portable.sqlite"
        provision(portable, schema)
        with Store(portable, existing=True) as store:
            save_packet(store, PACKET)
            followup = json.loads(json.dumps(PACKET))
            followup["conversations"][0]["messages"].append(
                {"id": "two", "role": "assistant", "content": "Synthetic answer"},
            )
            save_packet(store, followup)
            expected = rows(portable)
            expected_status = (
                json.dumps(store.status(), ensure_ascii=False, indent=2) + "\n"
            ).encode()
            expected_show = (
                json.dumps(
                    store.get_conversation(synthetic_chat_id()), ensure_ascii=False, indent=2
                )
                + "\n"
            ).encode()
        with closing(sqlite3.connect(portable)) as db:
            assert db.execute("PRAGMA journal_mode=DELETE").fetchone() == ("delete",)
        observed_bytes = portable.read_bytes()
        st = portable.stat()
        sha = hashlib.sha256(observed_bytes).hexdigest()

        archive = root / "a"
        archive.mkdir(mode=0o700)
        os.chown(archive, SERVICE_UID, SERVICE_UID)
        runtime = root / "s"
        runtime.mkdir(mode=0o711)
        runtime.chmod(0o711)
        os.chown(runtime, SERVICE_UID, SERVICE_UID)
        client_home = root / "client"
        client_home.mkdir(mode=0o700)
        os.chown(client_home, CLIENT_UID, CLIENT_UID)
        socket_path = runtime / "w"
        destination = archive / "archive.sqlite"

        def send(
            *,
            expected_identity=INSTANCE,
            expected_sha=sha,
            peer=CLIENT_UID,
            input_path=portable,
            operation="--provision-portable",
        ):
            # Only root opens the original portable fixture and only for
            # reading. The restricted service receives that descriptor on
            # stdin, never a path it can reopen or replace.
            with input_path.open("rb") as source:
                return subprocess.run(
                    [binary, operation, archive, str(peer), expected_identity, expected_sha],
                    **credential(SERVICE_UID),
                    stdin=source,
                    capture_output=True,
                    timeout=40,
                )

        bound = root / "bound.sqlite"
        with closing(sqlite3.connect(bound)) as db:
            with closing(sqlite3.connect(portable.as_uri() + "?mode=ro", uri=True)) as original:
                original.backup(db)
            db.executescript("""
                INSERT INTO settings VALUES ('notebook_id','"fixture-binding-do-not-echo"');
                INSERT INTO settings VALUES ('docs_web_session','"background"');
                INSERT INTO settings VALUES ('tui_auto_sync','true');
                INSERT INTO segments(id,state,created_at,content_hash)
                  VALUES ('SEG-1','open','2026-01-01','private-open-hash');
                INSERT INTO segments(id,state,created_at,content_hash)
                  VALUES ('SEG-2','sealed','2026-01-01','private-sealed-hash');
                INSERT INTO segment_messages(segment_id,message_id,position)
                  SELECT 'SEG-1',id,sequence FROM messages;
                INSERT INTO source_map VALUES ('SEG-2','fixture-alias-do-not-echo',1);
                INSERT INTO registered_sources VALUES ('fixture-alias-do-not-echo');
                INSERT INTO source_receipts
                  VALUES ('fixture-alias-do-not-echo','SEG-2',1,1,'secret-hash',1.0,'ready');
                INSERT INTO sync_jobs(id,segment_id,revision,title)
                  VALUES (1,'SEG-2',1,'fixture-job-title-do-not-echo');
                INSERT INTO outbound_revisions
                  VALUES ('SEG-2',1,1,'fixture-outbound-do-not-echo',x'0001');
            """)
        old_bound = bound.read_bytes()
        bound_sha = hashlib.sha256(old_bound).hexdigest()
        bound_args = {"input_path": bound, "expected_sha": bound_sha}
        refusal = send(**bound_args)
        assert refusal.returncode == 1 and refusal.stderr.strip() == b"provision_unsupported_scope"
        dry = send(**bound_args, operation="--assess-portable")
        assert dry.returncode == 0, dry.stderr
        report = json.loads(dry.stdout)
        assert report["source_sha256"] == bound_sha
        assert report["schema_sha256"] == portable_schema_witness(bound)
        assert report["published"] is False and report["activated"] is False
        assert report["assessment"]["offline_scope_admitted"] is False
        observed = {
            row["contract"]: row["witness_rows"] for row in report["assessment"]["blockers"]
        }
        assert observed == {
            "notebook_binding_and_legacy_ownership": 1,
            "docs_revision_and_browser_session_handoff": 1,
            "auto_sync_quiescence_and_ack_handoff": 1,
            "open_segment_cache_invalidation": 1,
            "sealed_and_retired_segment_immutability": 1,
            "segment_message_metadata_and_parent_graph": 2,
            "provider_mapping_and_alias_ownership": 2,
            "source_receipt_reconciliation": 1,
            "pending_sync_recovery_and_request_ack": 1,
            "immutable_outbound_payload_and_legacy_replay": 1,
        }
        assert all(
            needle not in dry.stdout for needle in (b"do-not-echo", b"private-", b"secret-hash")
        )
        assert (
            bound.read_bytes() == old_bound
            and not any(archive.iterdir())
            and not socket_path.exists()
        )
        print(
            "DUAL_UID_BOUND_ASSESSMENT_PASS: exact blockers only, no values, no publication or activation",
            flush=True,
        )
        for params, error in (
            ({"peer": SERVICE_UID}, "provision_directory_unverified"),
            ({"expected_sha": "f" * 64}, "provision_input_unverified"),
            ({"expected_identity": OTHER_INSTANCE}, "provision_archive_changed"),
        ):
            result = send(**params)
            assert result.returncode == 1 and result.stderr.strip().decode() == error, result
            assert not any(archive.iterdir())
        result = send()
        assert result.returncode == 0, result.stderr
        receipt = json.loads(result.stdout)
        published = destination.read_bytes()
        dst = destination.stat()
        assert not socket_path.exists()
        assert {p.name for p in archive.iterdir()} == {"archive.sqlite"}
        assert (
            dst.st_uid == SERVICE_UID and stat.S_IMODE(dst.st_mode) == 0o600 and dst.st_nlink == 1
        )
        # Inspect a private administrative copy so the fixture's root user
        # cannot accidentally create root-owned SQLite WAL/SHM files in the
        # service directory before the genuine nonroot preflight.
        witness_copy = root / "witness.sqlite"
        witness_copy.write_bytes(published)
        assert dst.st_ino != st.st_ino and rows(witness_copy) == expected
        assert observed_bytes[18:20] == bytes([1, 1])
        assert published[18:20] == bytes([2, 2])
        assert normalized_pages(observed_bytes) == normalized_pages(published)
        assert receipt == {
            "version": 1,
            "archive_instance_id": INSTANCE,
            "source_sha256": sha,
            "provisioned_sha256": hashlib.sha256(published).hexdigest(),
            "normalized_page_sha256": hashlib.sha256(normalized_pages(published)).hexdigest(),
            "schema_sha256": portable_schema_witness(portable),
            "bytes": len(observed_bytes),
            "activated": False,
        }
        assert receipt["schema_sha256"] == portable_schema_witness(witness_copy)
        have = send()
        assert have.returncode == 1 and have.stderr.strip() == b"provision_destination_exists"
        assert destination.stat().st_ino == dst.st_ino and destination.read_bytes() == published
        assert (
            portable.read_bytes() == observed_bytes
            and portable.stat().st_mtime_ns == st.st_mtime_ns
        )

        args = [archive, socket_path, str(CLIENT_UID)]
        checked = subprocess.run(
            [binary, "--check-preprovisioned", *args],
            **credential(SERVICE_UID),
            capture_output=True,
            timeout=20,
            check=True,
        )
        assert checked.stdout == b"writer_preflight_ok_not_activated\n" and not socket_path.exists()
        print(
            "DUAL_UID_PROVISION_PASS: exact pages/schema/identity, private fresh inode, not activated",
            flush=True,
        )
        daemon = subprocess.Popen(
            [binary, "--preprovisioned", *args],
            **credential(SERVICE_UID),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
        )
        try:
            expires = time.monotonic() + 10
            while not socket_path.exists() or stat.S_IMODE(socket_path.stat().st_mode) != 0o666:
                assert daemon.poll() is None and time.monotonic() < expires
                time.sleep(0.02)
            unauthorized_probe(socket_path)
            subprocess.run(
                [sys.executable, __file__, "--unauthorized-probe", socket_path],
                **credential(SERVICE_UID + 2),
                timeout=10,
                check=True,
            )
            subprocess.run(
                [
                    sys.executable,
                    __file__,
                    "--child",
                    socket_path,
                    destination,
                    str(SERVICE_UID),
                    "projection",
                ],
                **credential(CLIENT_UID),
                timeout=45,
                check=True,
            )
            assert (client_home / "projected-status.json").read_bytes() == expected_status
            assert (client_home / "projected-show.json").read_bytes() == expected_show
            if cli_binary is not None:
                smoke_cli_reads(cli_binary, socket_path, client_home)
            if os.environ.get("MEMORY_GUEST_EXPECT_RUST_NATIVE") == "1":
                subprocess.run(
                    [
                        sys.executable,
                        __file__,
                        "--child",
                        socket_path,
                        destination,
                        str(SERVICE_UID),
                        "launcher",
                    ],
                    **credential(CLIENT_UID),
                    timeout=90,
                    check=True,
                )
            assert rows(destination) == expected
        finally:
            daemon.terminate()
            try:
                daemon.wait(timeout=5)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()
        assert portable.read_bytes() == observed_bytes
        print(
            "DUAL_UID_MIGRATED_PROJECTIONS_PASS: original rows and canonical read bytes; foreign access denied",
            flush=True,
        )


def main():
    if not __debug__:
        raise SystemExit("Run this smoke test with assertions enabled.")
    if len(sys.argv) == 3 and sys.argv[1] == "--unauthorized-probe":
        unauthorized_probe(Path(sys.argv[2]))
        return
    if len(sys.argv) == 6 and sys.argv[1] == "--child":
        child_clients(Path(sys.argv[2]), Path(sys.argv[3]), int(sys.argv[4]), sys.argv[5])
        return
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--cli-binary", type=Path)
    parser.add_argument("--provision-only", action="store_true")
    parser.add_argument("--schema", type=Path, required=True)
    parser.add_argument("--work-parent", type=Path, required=True)
    parser.add_argument("--disposable-guest", action="store_true", required=True)
    args = parser.parse_args()
    if args.provision_only:
        provision_existing(args.binary, args.schema, args.work_parent, args.cli_binary)
    else:
        run(args.binary, args.schema, args.work_parent, args.cli_binary)


if __name__ == "__main__":
    main()
