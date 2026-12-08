"""Native auto preference draft: no new persistence or provider effects."""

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


@pytest.mark.parametrize(("width", "height", "initial"), [(54, 30, None), (100, 30, False), (54, 8, None)])
def test_native_auto_settings(tmp_path, rust_terminal, width, height, initial):  # noqa: F811
    if os.geteuid() == 0:
        pytest.skip("Native owner admission requires an unprivileged user")
    launcher = tmp_path / "mem"
    shutil.copy2(rust_terminal, launcher)
    directory = tmp_path / "archive"
    directory.mkdir(mode=0o700)
    path = directory / "archive.sqlite"
    with Store(path) as store:
        store.ingest(conversation())
        store.archive_instance_id()
        if initial is not None:
            store.set_setting("tui_auto_sync", initial)
        before = list(store.connection.iterdump())
        master, tty = pty.openpty()
        original = termios.tcgetattr(tty)
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))
        proc = subprocess.Popen(
            [launcher, "--native-prompt-pilot", "--db", path],
            env={"TERM": "xterm-256color", "HOME": str(tmp_path), "PATH": os.defpath},
            cwd=tmp_path,
            stdin=tty,
            stdout=tty,
            stderr=tty,
        )
        data = bytearray()

        def until(*needles):
            deadline = time.monotonic() + 8
            while not all(needle in data for needle in needles) and time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    data.extend(os.read(master, 8192))
                assert len(data) < 2 * 1024 * 1024
            assert all(needle in data for needle in needles), bytes(data[-4096:])

        def key(raw, *needles):
            data.clear()
            os.write(master, raw)
            until(*needles)

        prompt = b"Memory | native prompt pilot"
        title = b"Memory | auto settings"
        draft = b"Enter: review"
        review = b"Enter: confirm"
        try:
            until(prompt, b"> ")
            assert os.readlink(f"/proc/{proc.pid}/exe") == str(launcher)
            key(b"/auto edit\r", title, b"> off", draft)
            key(b"\x15bad\r", title, b"Use on or off.", b"> bad", draft)
            key(b"\x15ON\r", title, b"Draft: on", review)
            key(b"\x7f", title, b"> ON", draft)
            key(b"\r", title, b"Draft: on", review)
            key(b"\x1b[200~/auto off\n/exit\x1b[201~", title, b"Draft: on", review)
            key(b"\x1b", prompt, b"Auto settings cancelled", b"> ")
            assert list(store.connection.iterdump()) == before
            key(b"/auto edit\r", title, b"> off", draft)
            key(b"\x15on\r", title, b"Draft: on", review)
            key(b"\r", prompt, b"Auto sync on unavailable", b"> ")
            assert list(store.connection.iterdump()) == before
            key(b"/auto edit\r", title, b"> off", draft)
            key(b"\r", title, b"Draft: off", review)
            key(b"\r", prompt, b"Auto sync already off", b"> ")
            assert store.get_setting("tui_auto_sync") is initial
            assert list(store.connection.iterdump()) == before
            key(b"/auto edit\r", title, b"> off", draft)
            key(b"\x04", prompt, b"Auto settings cancelled", b"> ")
            key(b"/exit\r", b"\x1b[?1049l")
            assert proc.wait(timeout=6) == 0
            assert termios.tcgetattr(tty) == original
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=6)
            os.close(master)
            os.close(tty)
        assert list(store.connection.iterdump()) == before
