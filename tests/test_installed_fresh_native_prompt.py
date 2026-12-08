"""A normal freshly initialized archive must be eligible for the native prompt."""

import errno
import fcntl
import json
import os
import pty
import select
import sqlite3
import struct
import subprocess
import sys
import termios
import time
import uuid
from contextlib import closing
from pathlib import Path

import pytest


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1",
    reason="requires the installed Rust-first Linux wheel",
)
@pytest.mark.parametrize("width", (54, 100))
def test_fresh_default_archive_runs_ordinary_native_prompt(tmp_path, width):
    if os.geteuid() == 0:
        pytest.skip("native archive ownership requires a non-root account")
    bindir = Path(sys.executable).absolute().parent
    command, mem = bindir / "ai-memory", bindir / "mem"
    env = {"PATH": os.defpath, "HOME": str(tmp_path), "TERM": "xterm-256color"}
    result = subprocess.run(
        [command, "init"], cwd=tmp_path, env=env, capture_output=True, check=True, timeout=10
    )
    assert not result.stderr
    db = tmp_path / "data" / "conversations.sqlite"
    assert db.stat().st_mode & 0o777 == 0o600
    with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
        row = conn.execute(
            "SELECT value FROM settings WHERE key='archive_instance_id'"
        ).fetchone()
        assert row is not None
        identity = json.loads(row[0])
        assert uuid.UUID(hex=identity).hex == identity and uuid.UUID(hex=identity).version == 4
        before = list(conn.iterdump())

    # Repeating ordinary init must not replace a published instance.
    subprocess.run([command, "init"], cwd=tmp_path, env=env,
                   capture_output=True, check=True, timeout=10)
    with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
        row = conn.execute("SELECT value FROM settings WHERE key='archive_instance_id'").fetchone()
        assert row is not None and json.loads(row[0]) == identity

    master, tty = pty.openpty()
    original = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
    proc = subprocess.Popen([mem], cwd=tmp_path, env=env, stdin=tty, stdout=tty, stderr=tty)

    def until(needle):
        deadline = time.monotonic() + 8
        output = bytearray()
        while needle not in output and time.monotonic() < deadline:
            if not select.select([master], [], [], 0.05)[0]:
                continue
            try:
                chunk = os.read(master, 8192)
            except OSError as error:
                if error.errno == errno.EIO:
                    break
                raise
            if not chunk:
                break
            output.extend(chunk)
            assert len(output) < 2 * 1024 * 1024
        assert needle in output, bytes(output[-4096:])

    try:
        until(b"> ")
        assert Path(os.readlink(f"/proc/{proc.pid}/exe")) == mem
        os.write(master, b"/status\r")
        until("Memory | Холболт (read-only)".encode())
        os.write(master, b"\x1b")
        until(b"> ")
        os.write(master, b"/exit\r")
        assert proc.wait(timeout=8) == 0
        assert termios.tcgetattr(tty) == original
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        os.close(tty)
        os.close(master)
    with closing(sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)) as conn:
        assert list(conn.iterdump()) == before
