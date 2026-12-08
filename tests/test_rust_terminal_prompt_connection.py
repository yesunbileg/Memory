"""Native prompt connection settings with an offline Textual oracle."""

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


@pytest.mark.parametrize("width", [54, 100])
async def test_native_prompt_connection_round_trip(tmp_path, rust_terminal, width):  # noqa: F811
    if os.geteuid() == 0:
        pytest.skip("Native owner admission requires an unprivileged user")
    pytest.importorskip("textual")
    from mem import Mem, NotebookDialog
    from mem_backend import Backend

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

    class OfflineBackend(Backend):
        def background_sync_timer_active(self):
            return False

        async def call(self, *args, **kwargs):
            raise AssertionError("No provider calls in connection settings test")

    launcher = tmp_path / "mem"
    shutil.copy2(rust_terminal, launcher)
    directory = tmp_path / "archive"
    directory.mkdir(mode=0o700)
    path = directory / "archive.sqlite"
    with Store(path) as store:
        store.ingest(conversation())
        store.archive_instance_id()
        store.set_setting("tui_auto_sync", False)
        before = list(store.connection.iterdump())
        app = OfflineMem(OfflineBackend(path))
        async with app.run_test(size=(width, 30)) as pilot:
            for _ in range(50):
                if not app.archive_loading:
                    break
                await pilot.pause(0.05)
            assert not app.archive_loading
            app.run_cmd("status", "textual")
            await pilot.pause()
            assert isinstance(app.screen, NotebookDialog)
            details, configured = app.connection_details()
            assert not configured
            label = app.notebook_label()[0]
            assert label in details.plain
            assert app.auto_sync_preference is False
            await pilot.press("escape")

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

        title = "Memory | Холболт (read-only)".encode()
        footer = b"Esc/q: return"
        prompt = b"Memory | native prompt pilot"
        try:
            until(prompt, b"> ")
            assert os.readlink(f"/proc/{proc.pid}/exe") == str(launcher)
            key(
                b"/connect\r",
                title,
                label.encode(),
                "Auto sync унтраалттай".encode(),
                b"Receiver: not checked",
                footer,
            )
            key(b"\x1b[200~/auto off\n/exit\x1b[201~", title, footer)
            key(b"\r", title, footer)
            key(b"\x1b", prompt, b"> ")
            key(b"/STATUS\r", title, label.encode(), footer)
            key(b"q", prompt, b"> ")
            key(b"/connect textual\r", b"Use /connect or /status", b"> ")
            key(b"/archive\r", b"Memory | archived chats", b"Esc: back")
            key(b"q", prompt, b"> ")
            key(b"/exit\r", b"\x1b[?1049l")
            assert proc.wait(timeout=6) == 0
            assert termios.tcgetattr(tty) == initial
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=6)
            os.close(master)
            os.close(tty)
        assert list(store.connection.iterdump()) == before
