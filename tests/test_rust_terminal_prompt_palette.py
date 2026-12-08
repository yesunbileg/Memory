"""Native ordinary command palette with a dedicated synthetic archive and PTY."""

import fcntl
import json
import os
import pty
import select
import shutil
import struct
import subprocess
import termios
import time
from pathlib import Path

import pytest
from test_rust_terminal_preview import rust_terminal  # noqa: F401
from test_store import conversation

from ai_memory.store import Store


def test_compiled_palette_has_every_ordinary_command():
    pytest.importorskip("textual")
    from mem import COMMANDS

    catalog = (
        Path(__file__).resolve().parents[1]
        / "rust-core/src/bin/memory-rust-terminal/prompt_palette_catalog.json"
    )
    assert json.loads(catalog.read_text()) == [
        [c.name, c.title, c.desc, c.category] for c in COMMANDS
    ]


@pytest.mark.parametrize("width", [54, 100])
@pytest.mark.parametrize("configured", [False, True])
def test_default_palette_stays_native_and_dispatches(tmp_path, rust_terminal, width, configured):
    if os.geteuid() == 0:
        pytest.skip("Native archive owner must be unprivileged")
    mem = tmp_path / "mem"
    shutil.copy2(rust_terminal, mem)
    shim = mem.with_name("mem-python")
    shim.write_text("#!/bin/sh\n: > shim-called\nexit 17\n")
    shim.chmod(0o700)

    archive = tmp_path / "archive"
    archive.mkdir(mode=0o700)
    path = archive / "conversations.sqlite"
    with Store(path) as store:
        store.ingest(conversation(title="Synthetic command palette chat"))
        store.archive_instance_id()
        if configured:
            store.set_setting("notebook_id", "fixture-offline-notebook")
        before = list(store.connection.iterdump())

        master, tty = pty.openpty()
        baseline = termios.tcgetattr(tty)
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 24, width, 0, 0))
        proc = subprocess.Popen(
            [mem, "--db", path],
            cwd=tmp_path,
            env={"TERM": "xterm-256color", "HOME": str(tmp_path), "PATH": os.defpath},
            stdin=tty,
            stdout=tty,
            stderr=tty,
        )

        def receive(*needles):
            result = bytearray()
            deadline = time.monotonic() + 6
            while not all(needle in result for needle in needles) and time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    result.extend(os.read(master, 8192))
                assert len(result) < 1024 * 1024
            assert all(needle in result for needle in needles), bytes(result[-4096:])

        def key(raw, *needles):
            os.write(master, raw)
            receive(*needles)

        palette = "Командууд".encode()
        try:
            receive(b"> ")
            key(b"/palette\r", palette, b"/dashboard", b"/chats", b"/docs-connect")
            key(b"/nowhere\r", palette, "Үр дүн олдсонгүй".encode())
            key(b"\x1b", b"> ")
            key(b"\x10", palette, b"/chats")
            key(b"/chats", palette, b"/chats")
            key(b"\r", b"Synthetic command palette chat")
            key(b"q", b"> ")
            key(b"/ex\x10", palette)
            key(b"\x1b", b"> /ex")
            os.write(master, b"it\r")
            assert proc.wait(timeout=6) == 0
            assert termios.tcgetattr(tty) == baseline
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=6)
            os.close(master)
            os.close(tty)
        assert list(store.connection.iterdump()) == before
    assert not (tmp_path / "shim-called").exists()
