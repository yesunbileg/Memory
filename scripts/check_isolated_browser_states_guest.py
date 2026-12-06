"""Qualify asynchronous vendored browser checks without a real browser/profile."""

import argparse
import hashlib
import json
import os
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from check_isolated_browser_resume_guest import enroll_fixture, exact
from check_isolated_writer_dual_uid import (
    CLIENT_UID,
    INSTANCE,
    SERVICE_UID,
    credential,
    provision,
    rows,
)


def client(endpoint, home, node, scenario, state):
    os.environ.update(HOME=str(home), XDG_CONFIG_HOME=str(home / ".config"))
    if state == "enroll":
        enroll_fixture(endpoint, home)
        return
    if state == "enroll-workspace":
        from ai_memory.native import register_isolated

        original = sys.executable
        compat = home / "compat-python"
        compat.write_text(
            "#!/bin/sh\n"
            '[ "$#" -eq 4 ] && [ "$1" = "-m" ] && [ "$2" = "ai_memory.native" ] && \n'
            '  [ "$3" = "--isolated-normalize-only" ] || exit 91\n'
            'printf "%s\\n" "$4" >> "$HOME/compat.log"\n'
            f'exec "{original}" "$@"\n'
        )
        compat.chmod(0o700)
        try:
            sys.executable = str(compat)
            installed = register_isolated(
                INSTANCE, "a" * 32, "chromium", endpoint, SERVICE_UID, reviewed=True
            )
        finally:
            sys.executable = original
        assert installed["native_host_stdio"] == "rust"
        return
    if state == "foreign":
        from ai_memory.diagnostics import PublicInputError
        from ai_memory.native import register_isolated

        assert os.geteuid() != CLIENT_UID
        try:
            register_isolated(INSTANCE, "a" * 32, "chromium", endpoint, SERVICE_UID, reviewed=True)
        except PublicInputError:
            assert not (home / ".ai-memory-isolated-browser").exists()
            print("BROWSER_NATIVE_STATE_PASS foreign-unix-account: no enrollment", flush=True)
            return
        raise AssertionError("foreign local UID could enroll")
    manifests = home / ".config/chromium/NativeMessagingHosts"
    if state == "workspace-no-ack":
        manifest = json.loads((manifests / f"org.ai_memory.archive_{INSTANCE}.json").read_bytes())
        body = (home / "workspace-chatgpt.json").read_bytes()
        with subprocess.Popen(
            [manifest["path"], manifest["allowed_origins"][0]],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        ) as child:
            out, err = child.communicate(struct.pack("=I", len(body)) + body, timeout=22)
            assert (child.returncode, out, err) == (75, b"", b"")
            (home / "launcher-pid").write_text(str(child.pid))
        return
    subprocess.run([node, scenario, state, manifests, INSTANCE], check=True, timeout=70)


def drop_workspace_receipt(endpoint, marker):
    """Wires the ordinary compatibility capture to an authenticated fault peer."""
    assert os.geteuid() == SERVICE_UID
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        listener.bind(str(endpoint))
        endpoint.chmod(0o666)
        listener.listen(4)
        listener.settimeout(18)
        for check in (True, False):
            peer, _ = listener.accept()
            with peer:
                peer.settimeout(12)
                pid, uid, _ = struct.unpack(
                    "iII", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
                )
                assert pid > 0 and uid == CLIENT_UID
                (length,) = struct.unpack("!I", exact(peer, 4))
                assert 0 < length <= 2**24
                frame = json.loads(exact(peer, length))
                assert not peer.recv(1)
                assert frame["version"] == 1 and frame["archive_instance_id"] == INSTANCE
                if check:
                    assert frame["op"] == "check"
                    reply = json.dumps(
                        {"version": 1, "status": "ok", "archive_instance_id": INSTANCE}
                    ).encode()
                    peer.sendall(struct.pack("!I", len(reply)) + reply)
                    continue
                assert len(frame["conversations"]) == 1 and "op" not in frame
                row = frame["conversations"][0]
                assert row["messages"][0]["native_id"] == "upstream-message-id"
                marker.write_text(str(pid))
                # No reply after actual capture bytes; this fault peer owns no archive.


def fingerprint(db):
    """The logical rows and durable DB/WAL bytes must remain identical."""
    names = [db, Path(str(db) + "-wal")]
    return (
        rows(db),
        [
            hashlib.sha256(path.read_bytes()).hexdigest() if path.exists() else None
            for path in names
        ],
    )


def run(binary, node, scenario, schema, parent):
    assert os.geteuid() == 0 and sys.platform == "linux"
    assert all(path.is_absolute() for path in (binary, node, scenario, schema, parent))
    with tempfile.TemporaryDirectory(prefix="mw-states-", dir=parent) as directory:
        root = Path(directory)
        root.chmod(0o755)
        browser, foreign, runtime, archive, workspace = [
            root / name for name in ("b", "f", "r", "a", "w")
        ]
        other = SERVICE_UID + 2
        for path, uid, mode in (
            (browser, CLIENT_UID, 0o700),
            (workspace, CLIENT_UID, 0o700),
            (foreign, other, 0o700),
            (runtime, SERVICE_UID, 0o711),
            (archive, SERVICE_UID, 0o700),
        ):
            path.mkdir()
            path.chmod(mode)
            os.chown(path, uid, uid)
        db = archive / "archive.sqlite"
        provision(db, schema)
        os.chown(db, SERVICE_UID, SERVICE_UID)
        endpoint = runtime / "w"
        daemon = subprocess.Popen(
            [binary, "--preprovisioned", archive, endpoint, str(CLIENT_UID)],
            **credential(SERVICE_UID),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
        )

        def stage(state, home=browser, uid=CLIENT_UID):
            subprocess.run(
                [sys.executable, __file__, "--child", endpoint, home, node, scenario, state],
                **credential(uid),
                check=True,
                timeout=75,
            )

        try:
            limit = time.monotonic() + 12
            while not endpoint.exists() or stat.S_IMODE(endpoint.stat().st_mode) != 0o666:
                assert daemon.poll() is None and time.monotonic() < limit
                time.sleep(0.02)
            before = fingerprint(db)
            stage("enroll")
            stage("active")
            assert fingerprint(db) == before
            # Revoke local access, then restore the same enrolled endpoint.
            endpoint.chmod(0o660)
            stage("revoked")
            assert fingerprint(db) == before
            endpoint.chmod(0o666)
            stage("restored")
            stage("foreign", foreign, other)
            assert fingerprint(db) == before
            stage("capture")
            stage("enroll-workspace", workspace)
            stage("workspace", workspace)
            modes = (workspace / "compat.log").read_text().splitlines()
            assert modes == ["compare", "compare", "raw", "raw"], modes
        finally:
            daemon.terminate()
            try:
                daemon.wait(timeout=5)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()
        from ai_memory.ingest import save_packet
        from ai_memory.store import Store

        packet = json.loads((browser / "grouped-claude.json").read_bytes())
        expected = root / "expected.sqlite"
        provision(expected, schema)
        with Store(expected, existing=True) as oracle:
            assert save_packet(oracle, packet)["created"] == 1
            assert save_packet(oracle, packet)["unchanged"] == 1
            workspace_packet = json.loads((workspace / "workspace-chatgpt.json").read_bytes())
            assert save_packet(oracle, workspace_packet)["created"] == 1
            assert save_packet(oracle, workspace_packet)["unchanged"] == 1
            gemini = json.loads((workspace / "gemini-legacy.json").read_bytes())
            assert save_packet(oracle, gemini)["created"] == 1
            assert save_packet(oracle, gemini)["unchanged"] == 1
        assert rows(db) == rows(expected)
        previous = fingerprint(db)
        endpoint.unlink(missing_ok=True)
        marker = runtime / "peer-pid"
        with subprocess.Popen(
            [sys.executable, __file__, "--drop-workspace-receipt", endpoint, marker],
            **credential(SERVICE_UID),
        ) as fault:
            limit = time.monotonic() + 12
            try:
                while not endpoint.exists() or stat.S_IMODE(endpoint.stat().st_mode) != 0o666:
                    assert fault.poll() is None and time.monotonic() < limit
                    time.sleep(0.02)
                stage("workspace-no-ack", workspace)
                assert fault.wait(timeout=10) == 0
            finally:
                if fault.poll() is None:
                    fault.kill()
        assert marker.read_text() == (workspace / "launcher-pid").read_text()
        modes = (workspace / "compat.log").read_text().splitlines()
        assert modes == ["compare", "compare", "raw", "raw", "compare"], modes
        assert fingerprint(db) == previous
        print("BROWSER_COMPAT_RUST_NO_ACK_PASS: authenticated write from launcher PID", flush=True)
        print(
            "BROWSER_NATIVE_STATES_PASS: active/read, revoked, restored, foreign fenced; exact grouped and compatibility provider rows",
            flush=True,
        )


def main():
    if sys.argv[1:2] == ["--drop-workspace-receipt"] and len(sys.argv) == 4:
        drop_workspace_receipt(*(Path(value) for value in sys.argv[2:]))
        return
    if sys.argv[1:2] == ["--child"] and len(sys.argv) == 7:
        client(*(Path(value) for value in sys.argv[2:6]), sys.argv[6])
        return
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("binary", "node", "scenario", "schema", "work-parent"):
        parser.add_argument("--" + option, type=Path, required=True)
    parser.add_argument("--disposable-guest", required=True, action="store_true")
    args = parser.parse_args()
    if not __debug__:
        raise SystemExit("Run with assertions enabled")
    run(args.binary, args.node, args.scenario, args.schema, args.work_parent)


if __name__ == "__main__":
    main()
