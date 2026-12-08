"""Actual Rust native launch plus unchanged JS browser worker in a disposable guest."""

import argparse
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

from check_isolated_writer_dual_uid import (
    CLIENT_UID,
    INSTANCE,
    SERVICE_UID,
    credential,
    provision,
    rows,
)


def enroll_fixture(endpoint, home):
    from ai_memory.native import register_isolated

    assert os.geteuid() == CLIENT_UID
    os.environ.update(HOME=str(home), XDG_CONFIG_HOME=str(home / ".config"))
    # No approved read or canonical capture should invoke the Python
    # compatibility child. Enrollment uses this absolute path as its pin.
    unavailable = home / "no-python-child"
    unavailable.write_text(
        "#!/bin/sh\nprintf '%s\\n' 'unexpected Python compatibility branch' >&2\nexit 97\n"
    )
    unavailable.chmod(0o700)
    original = sys.executable
    try:
        sys.executable = str(unavailable)
        installed = register_isolated(
            INSTANCE, "a" * 32, "chromium", endpoint, SERVICE_UID, reviewed=True
        )
    finally:
        sys.executable = original
    assert installed["native_host_stdio"] == "rust"
    manifests = home / ".config/chromium/NativeMessagingHosts"
    for manifest in manifests.glob("*.json"):
        data = json.loads(manifest.read_bytes())
        assert "--isolated-native-stdio" in Path(data["path"]).read_text()
    return manifests


def client(endpoint, home, node, scenario):
    manifests = enroll_fixture(endpoint, home)
    subprocess.run(
        [node, scenario],
        check=True,
        timeout=120,
        env=os.environ
        | {
            "AI_MEMORY_SYNTHETIC_NATIVE_MANIFESTS": str(manifests),
            "AI_MEMORY_SYNTHETIC_ARCHIVE_ID": INSTANCE,
            "AI_MEMORY_SYNTHETIC_PACKET_ORACLE": str(home / "packet.json"),
            "AI_MEMORY_SYNTHETIC_CRASH_POINT": "1",
        },
    )


def exact(sock, length):
    result = bytearray()
    while len(result) < length:
        part = sock.recv(length - len(result))
        if not part:
            raise EOFError("truncated synthetic writer frame")
        result.extend(part)
    return bytes(result)


def drop_writer(path, marker):
    assert os.geteuid() == SERVICE_UID
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
        listener.bind(str(path))
        path.chmod(0o666)
        listener.listen(8)
        listener.settimeout(65)
        for _ in range(6):
            peer, _ = listener.accept()
            with peer:
                peer.settimeout(12)
                pid, uid, _ = struct.unpack(
                    "iII",
                    peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12),
                )
                assert pid > 0 and uid == CLIENT_UID
                (length,) = struct.unpack("!I", exact(peer, 4))
                assert 0 < length <= 16 * 1024 * 1024
                request = json.loads(exact(peer, length))
                assert not peer.recv(1)
                assert request["archive_instance_id"] == INSTANCE
                assert request["version"] == 1
                if request.get("op") == "check":
                    response = json.dumps(
                        {"version": 1, "status": "ok", "archive_instance_id": INSTANCE},
                        separators=(",", ":"),
                    ).encode()
                    peer.sendall(struct.pack("!I", len(response)) + response)
                    continue
                assert request.keys() == {"version", "archive_instance_id", "conversations"}
                assert len(request["conversations"]) == 1
                assert (
                    request["conversations"][0]["messages"][0]["native_id"] == "synthetic-native-id"
                )
                marker.write_text("authorized capture consumed; no reply\n")
                # Abruptly lose the reply once authenticated capture bytes have arrived.
                # This synthetic fault server owns no archive; the first scenario
                # separately proves actual commit, delivery loss and exact replay.
                return
    raise AssertionError("fault writer saw no capture")


def client_no_ack(endpoint, home, packet_path):
    manifests = enroll_fixture(endpoint, home)
    host = "org.ai_memory.archive_" + INSTANCE
    manifest = json.loads((manifests / (host + ".json")).read_bytes())
    origin = manifest["allowed_origins"][0]

    def invoke(packet, caller):
        body = json.dumps(packet, ensure_ascii=False).encode()
        return subprocess.run(
            [manifest["path"], caller],
            input=struct.pack("=I", len(body)) + body,
            capture_output=True,
            timeout=20,
        )

    healthy = invoke({"op": "check", "archive_instance_id": INSTANCE}, origin)
    assert healthy.returncode == 0 and not healthy.stderr
    assert struct.unpack("=I", healthy.stdout[:4]) == (len(healthy.stdout) - 4,)
    assert json.loads(healthy.stdout[4:])["archive_instance_id"] == INSTANCE
    refused = invoke({"op": "check", "archive_instance_id": INSTANCE}, "unknown")
    assert refused.returncode == 0 and not refused.stderr
    assert json.loads(refused.stdout[4:]) == {"error": "unauthorized"}
    uncertain = invoke(json.loads(packet_path.read_bytes()), origin)
    assert uncertain.returncode == 75 and not uncertain.stdout and not uncertain.stderr


def exercise_authoritative_disconnect(root, browser):
    fault_runtime, fault_browser = root / "fault-runtime", root / "fault-browser"
    for path, uid, mode in (
        (fault_runtime, SERVICE_UID, 0o711),
        (fault_browser, CLIENT_UID, 0o700),
    ):
        path.mkdir()
        path.chmod(mode)
        os.chown(path, uid, uid)
    endpoint, marker = fault_runtime / "w", fault_runtime / "witness"
    owner = subprocess.Popen(
        [sys.executable, __file__, "--drop-writer", endpoint, marker],
        **credential(SERVICE_UID),
        stdout=subprocess.DEVNULL,
        stdin=subprocess.DEVNULL,
    )
    try:
        limit = time.monotonic() + 12
        while not endpoint.exists() or stat.S_IMODE(endpoint.stat().st_mode) != 0o666:
            assert owner.poll() is None and time.monotonic() < limit
            time.sleep(0.02)
        subprocess.run(
            [
                sys.executable,
                __file__,
                "--client-no-ack",
                endpoint,
                fault_browser,
                browser / "packet.json",
            ],
            **credential(CLIENT_UID),
            check=True,
            timeout=60,
        )
        assert owner.wait(timeout=10) == 0
        assert marker.read_text() == "authorized capture consumed; no reply\n"
    finally:
        if owner.poll() is None:
            owner.kill()
            owner.wait()
    print(
        "REAL_RUST_NO_ACK_PASS: authoritative peer consumed capture; launcher exit 75 without bytes; healthy/refusal frames preserved",
        flush=True,
    )


def run(binary, node, scenario, schema, work_parent):
    if os.geteuid() != 0 or sys.platform != "linux":
        raise SystemExit("Only run as root inside a disposable Linux guest")
    assert all(path.is_absolute() for path in (binary, node, scenario, schema, work_parent))
    with tempfile.TemporaryDirectory(prefix="bw-resume-", dir=work_parent) as location:
        root = Path(location)
        root.chmod(0o755)
        browser, runtime, archive = [root / name for name in ("browser", "socket", "archive")]
        for path, uid, mode in (
            (browser, CLIENT_UID, 0o700),
            (runtime, SERVICE_UID, 0o711),
            (archive, SERVICE_UID, 0o700),
        ):
            path.mkdir()
            path.chmod(mode)
            os.chown(path, uid, uid)
        database = archive / "archive.sqlite"
        provision(database, schema)
        os.chown(database, SERVICE_UID, SERVICE_UID)
        endpoint = runtime / "w"
        owner = subprocess.Popen(
            [binary, "--preprovisioned", archive, endpoint, str(CLIENT_UID)],
            **credential(SERVICE_UID),
            stdout=subprocess.DEVNULL,
            stdin=subprocess.DEVNULL,
        )
        try:
            limit = time.monotonic() + 12
            while not endpoint.exists() or stat.S_IMODE(endpoint.stat().st_mode) != 0o666:
                assert owner.poll() is None and time.monotonic() < limit
                time.sleep(0.02)
            subprocess.run(
                [sys.executable, __file__, "--child", endpoint, browser, node, scenario],
                **credential(CLIENT_UID),
                check=True,
                timeout=135,
            )
        finally:
            owner.terminate()
            try:
                owner.wait(timeout=5)
            except subprocess.TimeoutExpired:
                owner.kill()
                owner.wait()
        from ai_memory.ingest import save_packet
        from ai_memory.store import Store

        packet = json.loads((browser / "packet.json").read_bytes())
        expected = root / "oracle.sqlite"
        provision(expected, schema)
        with Store(expected, existing=True) as oracle:
            first = save_packet(oracle, packet)
            second = save_packet(oracle, packet)
            assert first["created"] == 1 and second["unchanged"] == 1
        assert rows(database) == rows(expected)
        exercise_authoritative_disconnect(root, browser)
        assert rows(database) == rows(expected)
        print(
            "REAL_RUST_BROWSER_RESUME_PASS: unchanged JS worker, direct startup/write, lost delivery, no retry, exact replay rows",
            flush=True,
        )


def main():
    if sys.argv[1:2] == ["--drop-writer"] and len(sys.argv) == 4:
        drop_writer(*(Path(value) for value in sys.argv[2:]))
        return
    if sys.argv[1:2] == ["--client-no-ack"] and len(sys.argv) == 5:
        client_no_ack(*(Path(value) for value in sys.argv[2:]))
        return
    if len(sys.argv) == 6 and sys.argv[1] == "--child":
        client(*(Path(value) for value in sys.argv[2:]))
        return
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("binary", "node", "scenario", "schema", "work-parent"):
        parser.add_argument("--" + option, required=True, type=Path)
    parser.add_argument("--disposable-guest", action="store_true", required=True)
    args = parser.parse_args()
    if not __debug__:
        raise SystemExit("Run with assertions enabled")
    run(args.binary, args.node, args.scenario, args.schema, args.work_parent)


if __name__ == "__main__":
    main()
