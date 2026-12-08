"""Private native /auto off effects with a real offline SQLite archive and PTY."""

import fcntl
import os
import pty
import select
import shutil
import struct
import subprocess
import termios
import time

import pytest
from test_rust_terminal_preview import rust_terminal  # noqa: F401
from test_store import conversation

from ai_memory.store import Store


@pytest.mark.parametrize(("width", "busy"), [(54, False), (100, False), (54, True)])
def test_prompt_auto_off_uses_no_python(tmp_path, rust_terminal, width, busy):  # noqa: F811
    if os.geteuid() == 0:
        pytest.skip("Native owner admission requires an unprivileged user")
    launcher = tmp_path / "mem"
    shutil.copy2(rust_terminal, launcher)
    shim = tmp_path / "mem-python"
    shim.write_text("#!/bin/sh\n: > shim-called\nexit 17\n")
    shim.chmod(0o700)
    directory = tmp_path / "archive"
    directory.mkdir(mode=0o700)
    path = directory / "archive.sqlite"
    with Store(path) as store:
        store.ingest(conversation())
        store.archive_instance_id()
        before = list(store.connection.iterdump())
        master, tty = pty.openpty()
        initial = termios.tcgetattr(tty)
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
        proc = subprocess.Popen(
            [launcher, "--native-prompt-pilot", "--db", path],
            env={"TERM": "xterm-256color", "HOME": str(tmp_path), "PATH": os.defpath},
            cwd=tmp_path,
            stdin=tty,
            stdout=tty,
            stderr=tty,
        )

        def until(needle):
            data = bytearray()
            deadline = time.monotonic() + 6
            while needle not in data and time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    data.extend(os.read(master, 8192))
                assert len(data) < 1024 * 1024
            assert needle in data, bytes(data[-4096:])

        try:
            until(b"Memory | native prompt pilot")
            if busy:
                store.connection.execute("BEGIN IMMEDIATE")
                os.write(master, b"/auto off\r")
                until(b"Auto sync change unconfirmed.")
                assert store.get_setting("tui_auto_sync") is None
                store.connection.rollback()
                # Releasing the reservation must not replay the refused write.
                os.write(master, b"/auto\r")
                until("Auto sync унтраалттай".encode())
                assert store.get_setting("tui_auto_sync") is None
            for _ in range(2):
                os.write(master, b"/auto off\r")
                until("Auto sync тохиргоо унтраалттай".encode())
                assert store.get_setting("tui_auto_sync") is False
            os.write(master, b"/exit\r")
            assert proc.wait(timeout=6) == 0
            assert termios.tcgetattr(tty) == initial
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=6)
            os.close(master)
            os.close(tty)
        assert not (tmp_path / "shim-called").exists()
        after = list(store.connection.iterdump())
        setting = "INSERT INTO \"settings\" VALUES('tui_auto_sync','false');"
        assert after.count(setting) == 1
        assert [line for line in after if line != setting] == before
