"""Installed local flow and unbound connection using a disposable Linux PTY."""

import errno
import fcntl
import os
import pty
import select
import sqlite3
import struct
import subprocess
import sys
import termios
import time
from contextlib import closing
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.store import Store


def _dump(path):
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        return tuple(db.iterdump())


@pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1"
    or sys.platform != "linux"
    or os.geteuid() == 0,
    reason="requires the installed Rust-first wheel on unprivileged Linux",
)
@pytest.mark.parametrize("width", [54, 100])
@pytest.mark.parametrize("configured", [False, True])
def test_installed_flow_and_connect_are_read_only(tmp_path, width, configured):
    root = tmp_path / "work"
    home = tmp_path / "home"
    root.mkdir(mode=0o700)
    home.mkdir(mode=0o700)
    # No inherited account settings, real HOME, PATH extras, or provider tokens.
    env = {
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_DATA_HOME": str(home / "data"),
        "TERM": "xterm-256color",
        "PATH": os.defpath,
    }
    bindir = Path(sys.executable).absolute().parent
    command, mem = bindir / "ai-memory", bindir / "mem"
    result = subprocess.run(
        [command, "init"], cwd=root, env=env, capture_output=True, check=True, timeout=10
    )
    assert not result.stderr
    archive = root / "data/conversations.sqlite"
    with Store(archive, existing=True) as store:
        store.ingest(conversation(title="Synthetic populated"))
        store.ingest(conversation(external_id="synthetic-empty", messages=[]))
        if configured:
            store.set_setting("notebook_id", "fixture-notebook-no-provider")
        else:
            assert store.get_setting("notebook_id") is None
        assert not store.get_setting("tui_auto_sync")
    before = _dump(archive)

    master, tty = pty.openpty()
    proc = None
    try:
        initial = termios.tcgetattr(tty)
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
        # No pilot, compatibility, or alternative archive flags.
        proc = subprocess.Popen([mem], cwd=root, env=env, stdin=tty, stdout=tty, stderr=tty)

        def until(*needles):
            out = bytearray()
            deadline = time.monotonic() + 8
            while not all(needle in out for needle in needles):
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                if not select.select([master], [], [], min(remaining, 0.05))[0]:
                    continue
                try:
                    chunk = os.read(master, 8192)
                except OSError as exc:
                    if exc.errno == errno.EIO:
                        break
                    raise
                if not chunk:
                    break
                out.extend(chunk)
                assert len(out) < 2 * 1024 * 1024
            assert all(needle in out for needle in needles), bytes(out[-4096:])

        def send(keys, *needles):
            os.write(master, keys)
            until(*needles)

        flow_title = b"Memory | local archive flow"
        flow_footer = "Enter · ↑↓ · Esc/q".encode()
        connection = (
            "Memory | Холболт (read-only)".encode(),
            "NotebookLM тохируулаагүй · /setup".encode(),
            "Auto sync унтраалттай".encode(),
            b"Receiver: not checked",
            b"Esc/q: return",
        )
        until(b"> ")
        assert Path(os.readlink(f"/proc/{proc.pid}/exe")) == mem.resolve()
        if configured:
            send(
                b"/flow\r",
                flow_title,
                "2 чат · 1 chats have messages".encode(),
                "NotebookLM тохируулсан · /check".encode(),
                "0/1 чат нийтлэгдсэн".encode(),
                b"Tab: [Connect] Archive /sync",
                flow_footer,
            )
            assert Path(os.readlink(f"/proc/{proc.pid}/exe")) == mem.resolve()
            send(b"\x1b[Z", flow_title, b"Tab: Connect Archive [/sync]", flow_footer)
            send(b"\x1b", b"> ")
        else:
            send(
                b"/flow\r",
                flow_title,
                "2 чат · 1 chats have messages".encode(),
                b"Read-only local flow.",
                b"Tab: [Connect] Archive",
                flow_footer,
            )
            send(b"\t", flow_title, b"Tab: Connect [Archive]", flow_footer)
            send(b"\x1b[Z", flow_title, b"Tab: [Connect] Archive", flow_footer)
            send(b"\r", *connection)
            send(b"\x1b", b"> ")
            send(b"/connect\r", *connection)
            send(b"q", b"> ")
        send(b"/exit\r", b"\x1b[?1049l")
        assert proc.wait(timeout=6) == 0
        assert termios.tcgetattr(tty) == initial
    finally:
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait(timeout=6)
        os.close(master)
        os.close(tty)

    assert _dump(archive) == before
