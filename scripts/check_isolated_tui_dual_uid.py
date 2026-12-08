"""Run the installed read-only TUI against a synthetic service in a disposable Linux guest."""

import argparse
import fcntl
import os
import pty
import select
import sqlite3
import stat
import struct
import subprocess
import sys
import tempfile
import termios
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

PACKET = {
    "archive_instance_id": INSTANCE,
    "source": "synthetic-terminal",
    "adapter": "chatgpt-web",
    "conversations": [
        {
            "externalId": f"terminal-chat-{i}",
            "title": f"Terminal fixture {i}",
            "messages": [{"id": "1", "role": "user", "content": f"DUAL_UID_TUI_BODY_{i}"}],
        }
        for i in (1, 2)
    ],
}


def seed(socket, database):
    from ai_memory.isolated_browser_writer import save_browser_packet

    assert os.geteuid() == CLIENT_UID
    for flags in (os.O_RDONLY, os.O_RDWR):
        try:
            fd = os.open(database, flags)
        except PermissionError:
            pass
        else:
            os.close(fd)
            raise AssertionError("client obtained the private archive descriptor")
    assert save_browser_packet(socket, SERVICE_UID, PACKET) == {
        "conversations": 2,
        "created": 2,
        "updated": 0,
        "unchanged": 0,
    }


def terminal_env(root):
    return {
        "HOME": str(root),
        "XDG_STATE_HOME": str(root / "state"),
        "TERM": "xterm-256color",
        "PYTHONHOME": os.environ["PYTHONHOME"],
        "PYTHONPATH": os.environ["PYTHONPATH"],
        "PYTHONDONTWRITEBYTECODE": "1",
        "PYTHONHASHSEED": "0",
    }


def service_args(socket, ids, instance=INSTANCE):
    args = [
        "--isolated-socket",
        socket,
        "--isolated-service-uid",
        str(SERVICE_UID),
        "--isolated-archive-id",
        instance,
    ]
    for chat in ids:
        args.extend(("--chat-id", chat))
    return args


def enroll(mem, root, socket, ids):
    options = dict(
        env=terminal_env(root),
        cwd=root,
        capture_output=True,
        timeout=10,
        **credential(CLIENT_UID),
    )
    good = [mem, "--enroll-isolated-reader", *service_args(socket, ids)]
    bad = [mem, "--enroll-isolated-reader", *service_args(socket, ids, "f" * 32)]
    receipt = root / "state" / "ai-memory" / "isolated-reader-enrollment" / "scope.json"
    result = subprocess.run(bad, **options)
    assert result.returncode == 1 and not receipt.exists(), result
    result = subprocess.run(good, **options)
    assert result.returncode == 0 and b"bare mem" in result.stdout, result
    assert receipt.stat().st_uid == CLIENT_UID and receipt.stat().st_mode & 0o777 == 0o600
    saved = receipt.read_bytes()
    result = subprocess.run(bad, **options)
    assert result.returncode == 1 and receipt.read_bytes() == saved, result
    return receipt


def terminal(
    mem,
    root,
    socket,
    ids,
    width,
    *,
    uid=CLIENT_UID,
    instance=INSTANCE,
    expected=True,
    default=False,
    error=None,
):
    primary, tty = pty.openpty()
    term = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 34, width, 0, 0))
    args = [mem] if default else [mem, *service_args(socket, ids, instance)]
    env = terminal_env(root)
    try:
        child = subprocess.Popen(
            args, env=env, cwd=root, stdin=tty, stdout=tty, stderr=tty, **credential(uid)
        )
        data = bytearray()

        def receive(needle, timeout=8):
            finish = time.monotonic() + timeout
            while needle not in data and time.monotonic() < finish:
                if select.select([primary], [], [], 0.05)[0]:
                    data.extend(os.read(primary, 8192))
                assert len(data) < 65536
            assert needle in data, (needle, bytes(data))

        def press(key, needle):
            data.clear()
            os.write(primary, key)
            receive(needle)

        try:
            if not expected:
                assert child.wait(timeout=6) != 0
                while select.select([primary], [], [], 0.05)[0]:
                    data.extend(os.read(primary, 8192))
                    assert len(data) < 8192
                assert (
                    b"Memory | isolated archive" not in data and b"DUAL_UID_TUI_BODY_" not in data
                )
                code = error or (
                    b"archive_changed" if instance != INSTANCE else b"isolated_writer_unavailable"
                )
                assert code in data, bytes(data)
                return
            receive(ids[1].encode())
            process = Path(os.readlink(f"/proc/{child.pid}/exe"))
            if Path(mem).read_bytes().startswith(b"\x7fELF"):
                assert process == Path(mem).resolve()
            else:
                assert process.name == "memory-rust-terminal"
            assert ids[0].encode() in data and ids[1].encode() in data
            press(b"\x1b[B", ("> " + ids[1]).encode())
            press(b"\r", b"DUAL_UID_TUI_BODY_2")
            assert b"DUAL_UID_TUI_BODY_1" not in data
            press(b"q", b"Memory | isolated archive")
            press(b"\x1b[A", ("> " + ids[0]).encode())
            press(b"\r", b"DUAL_UID_TUI_BODY_1")
            assert b"DUAL_UID_TUI_BODY_2" not in data
            press(b"q", b"Memory | isolated archive")
            os.write(primary, b"q")
            assert child.wait(timeout=5) == 0
            assert termios.tcgetattr(tty) == term
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(5)
    finally:
        os.close(primary)
        os.close(tty)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--disposable-guest", action="store_true")
    parser.add_argument("--writer", type=Path)
    parser.add_argument("--schema", type=Path)
    parser.add_argument("--mem", type=Path)
    parser.add_argument("--seed", nargs=2, type=Path)
    args = parser.parse_args()
    if args.seed is not None:
        seed(*args.seed)
        return
    if not args.disposable_guest or os.geteuid() != 0:
        raise SystemExit("Run only as root in an explicitly disposable guest.")
    from ai_memory.store import digest

    with tempfile.TemporaryDirectory(prefix="reader-tui-", dir="/run") as tmp:
        root = Path(tmp)
        root.chmod(0o755)
        archive = root / "archive"
        private = root / "runtime"
        home = root / "client"
        for folder, uid, mode in (
            (archive, SERVICE_UID, 0o700),
            (private, SERVICE_UID, 0o711),
            (home, CLIENT_UID, 0o700),
        ):
            folder.mkdir(mode=mode)
            folder.chmod(mode)
            os.chown(folder, uid, uid)
        database = archive / "archive.sqlite"
        provision(database, args.schema)
        os.chown(database, SERVICE_UID, SERVICE_UID)
        socket = private / "writer"
        daemon = subprocess.Popen(
            [args.writer, "--preprovisioned", archive, socket, str(CLIENT_UID)],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            **credential(SERVICE_UID),
        )
        try:
            limit = time.monotonic() + 8
            while not socket.exists() or not stat.S_ISSOCK(socket.stat().st_mode):
                assert daemon.poll() is None and time.monotonic() < limit
                time.sleep(0.02)
            subprocess.run(
                [sys.executable, __file__, "--seed", socket, database],
                check=True,
                timeout=10,
                **credential(CLIENT_UID),
            )
            ids = [
                "CG-" + digest(["chatgpt", PACKET["source"], f"terminal-chat-{i}"])[:16].upper()
                for i in (1, 2)
            ]
            baseline = rows(database)
            wal = database.with_suffix(".sqlite-wal")
            persistence = (database.read_bytes(), wal.read_bytes())
            receipt = enroll(args.mem, home, socket, ids)
            shim = args.mem.with_name("mem-python")
            parked = args.mem.with_name("mem-python.parked")
            if shim.exists():
                shim.rename(parked)
            try:
                for width in (54, 100, 140):
                    terminal(args.mem, home, socket, ids, width, default=True)
                    assert rows(database) == baseline
                    assert (database.read_bytes(), wal.read_bytes()) == persistence
                    print(
                        f"DUAL_UID_INSTALLED_TUI_PASS width={width}: enrolled bare mem, scoped select/read, no writes",
                        flush=True,
                    )
            finally:
                if parked.exists():
                    parked.rename(shim)
            terminal(args.mem, home, socket, ids, 54)
            receipt.chmod(0o644)
            terminal(
                args.mem,
                home,
                socket,
                ids,
                54,
                default=True,
                expected=False,
                error=b"enrollment is unreadable",
            )
            receipt.chmod(0o600)
            socket.rename(private / "stopped")
            try:
                terminal(
                    args.mem,
                    home,
                    socket,
                    ids,
                    54,
                    default=True,
                    expected=False,
                    error=b"isolated_writer_unverified",
                )
            finally:
                (private / "stopped").rename(socket)
            terminal(args.mem, home, socket, ids, 54, uid=SERVICE_UID + 2, expected=False)
            terminal(args.mem, home, socket, ids, 54, instance="f" * 32, expected=False)
            result = subprocess.run(
                [args.mem, "--forget-isolated-reader"],
                env=terminal_env(home),
                cwd=home,
                capture_output=True,
                timeout=10,
                **credential(CLIENT_UID),
            )
            assert result.returncode == 0 and not receipt.exists(), result
            assert rows(database) == baseline
            assert (database.read_bytes(), wal.read_bytes()) == persistence
            with sqlite3.connect(database) as db:
                assert db.execute("PRAGMA quick_check").fetchone() == ("ok",)
            print(
                "DUAL_UID_INSTALLED_TUI_DENIAL_PASS: wrong peer/instance, no display or writes",
                flush=True,
            )
        finally:
            daemon.terminate()
            daemon.wait(timeout=6)


if __name__ == "__main__":
    main()
