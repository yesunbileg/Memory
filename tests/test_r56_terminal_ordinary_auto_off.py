"""No provider or Python handoff for the admitted default local auto-off command."""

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
def test_ordinary_local_auto_off_stays_in_rust(tmp_path, rust_terminal, width, busy):  # noqa: F811
    if os.geteuid() == 0:
        pytest.skip("native owner admission requires an unprivileged user")
    launcher = tmp_path / "mem"
    shutil.copy2(rust_terminal, launcher)
    shim = launcher.with_name("mem-python")
    shim.write_text("#!/bin/sh\n: > shim-called\nexit 17\n")
    shim.chmod(0o700)
    archive_dir = tmp_path / "archive"
    archive_dir.mkdir(mode=0o700)
    archive = archive_dir / "sample.sqlite"
    with Store(archive) as store:
        store.ingest(conversation(title="Synthetic ordinary auto-off chat"))
        store.archive_instance_id()
        before = list(store.connection.iterdump())
        master, slave = pty.openpty()
        tty_before = termios.tcgetattr(slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, width, 0, 0))
        proc = subprocess.Popen(
            [launcher, "--db", archive],
            cwd=tmp_path,
            env={"TERM": "xterm-256color", "HOME": str(tmp_path), "PATH": os.defpath},
            stdin=slave,
            stdout=slave,
            stderr=slave,
        )

        def expect(*needles):
            frame = bytearray()
            deadline = time.monotonic() + 6
            while not all(item in frame for item in needles) and time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    frame.extend(os.read(master, 8192))
                assert len(frame) < 2 * 1024 * 1024
                assert proc.poll() is None, bytes(frame[-4096:])
            assert all(item in frame for item in needles), bytes(frame[-4096:])
            assert os.readlink(f"/proc/{proc.pid}/exe") == str(launcher)
            assert not (tmp_path / "shim-called").exists()

        def run(command, receipt):
            os.write(master, command)
            expect(receipt, b"> ")

        try:
            expect(b"> ")
            run(b"/auto off now\r", b"/auto, /auto on, /auto off")
            assert list(store.connection.iterdump()) == before
            if busy:
                store.connection.execute("BEGIN IMMEDIATE")
                run(b"/auto off\r", b"Auto sync change unconfirmed.")
                assert store.get_setting("tui_auto_sync") is None
                store.connection.rollback()
                run(b"/auto\r", "Auto sync унтраалттай".encode())
                assert list(store.connection.iterdump()) == before
            for _ in range(2):
                run(b"/AuTo  oFf\r", "Auto sync тохиргоо унтраалттай".encode())
                assert store.get_setting("tui_auto_sync") is False
            os.write(master, b"/exit\r")
            assert proc.wait(timeout=6) == 0
            assert termios.tcgetattr(slave) == tty_before
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=6)
            os.close(master)
            os.close(slave)

        after = list(store.connection.iterdump())
        native_setting = 'INSERT INTO "settings" VALUES(\'tui_auto_sync\',\'false\');'
        assert after.count(native_setting) == 1
        assert [line for line in after if line != native_setting] == before
        assert not (tmp_path / "shim-called").exists()
