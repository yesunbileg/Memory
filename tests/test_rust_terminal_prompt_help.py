"""The native writable prompt's whole offline Help modal."""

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


def test_native_help_catalog_matches_stock_textual():
    pytest.importorskip("textual")
    from mem import COMMANDS, HELP_NOTE, HELP_SHORTCUT_TITLE, HELP_SHORTCUTS

    catalog = (
        Path(__file__).resolve().parents[1]
        / "rust-core/src/bin/memory-rust-terminal/prompt_help_catalog.json"
    )
    assert json.loads(catalog.read_text()) == {
        "version": 1,
        "width": 54,
        "commands": [[c.category, "/" + c.name, c.desc] for c in COMMANDS],
        "shortcut_title": HELP_SHORTCUT_TITLE,
        "shortcuts": [list(row) for row in HELP_SHORTCUTS],
        "note": HELP_NOTE,
    }


@pytest.mark.parametrize("width", [54, 100])
def test_native_prompt_help_owns_modal_and_returns_to_active_chat(
    tmp_path,
    rust_terminal,  # noqa: F811
    width,
):
    if os.geteuid() == 0:
        pytest.skip("Requires a native unprivileged archive owner")
    mem = tmp_path / "mem"
    shutil.copy2(rust_terminal, mem)
    shim = mem.with_name("mem-python")
    shim.write_text("#!/bin/sh\n: > shim-called\nexit 17\n")
    shim.chmod(0o700)
    directory = tmp_path / "archive"
    directory.mkdir(mode=0o700)
    path = directory / "archive.sqlite"
    with Store(path) as store:
        fixture = conversation(title="Help return fixture")
        fixture["messages"][0]["text"] = "UNCHANGED_LOCAL_TRANSCRIPT"
        store.ingest(fixture)
        store.archive_instance_id()
        before = list(store.connection.iterdump())
        master, tty = pty.openpty()
        baseline = termios.tcgetattr(tty)
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 18, width, 0, 0))
        proc = subprocess.Popen(
            [mem, "--native-prompt-pilot", "--db", path],
            cwd=tmp_path,
            env={"TERM": "xterm-256color", "HOME": str(tmp_path), "PATH": os.defpath},
            stdin=tty,
            stdout=tty,
            stderr=tty,
        )

        def until(*needles):
            result = bytearray()
            deadline = time.monotonic() + 6
            while not all(needle in result for needle in needles) and time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    result.extend(os.read(master, 8192))
                assert len(result) < 1024 * 1024
            assert all(needle in result for needle in needles), bytes(result[-4096:])
            return result

        def key(raw, *needles):
            os.write(master, raw)
            return until(*needles)

        prompt = b"Memory | native prompt pilot"
        help_header = "Тусламж".encode()
        help_top = (help_header, b"/dashboard", b"Local pilot")
        try:
            until(prompt, b"> ")
            key(b"/archive help return\r", b"Help return fixture")
            key(b"\r", b"UNCHANGED_LOCAL_TRANSCRIPT")
            key(b"q", prompt, b"> ")
            key(b"/help\r", *help_top)
            key(b"\x1b[6~", help_header, b"PgUp/PgDn")
            key(b"\x1b[F", help_header, b"Mouse: tab")
            key(b"\x1b[H", *help_top)
            key(b"\x1b[200~q\n/exit\n/auto off\x1b[201~", *help_top)
            key(b"\x1b", prompt, b"> ")
            key(b"/reader\r", b"UNCHANGED_LOCAL_TRANSCRIPT")
            key(b"q", prompt, b"> ")
            key(b"/help\r", *help_top)
            key(b"q", prompt, b"> ")
            key(b"/help\r", *help_top)
            key(b"\r", prompt, b"> ")
            assert os.readlink(f"/proc/{proc.pid}/exe") == str(mem)
            os.write(master, b"/exit\r")
            assert proc.wait(timeout=5) == 0
            assert termios.tcgetattr(tty) == baseline
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            os.close(master)
            os.close(tty)
        assert list(store.connection.iterdump()) == before
    assert not (tmp_path / "shim-called").exists()
