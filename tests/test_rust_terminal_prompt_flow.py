"""Native prompt flow, with offline Textual facts and real PTY navigation."""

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


@pytest.mark.parametrize(("width", "height"), [(54, 30), (100, 30), (54, 8)])
async def test_native_prompt_flow(tmp_path, rust_terminal, width, height):  # noqa: F811
    if os.geteuid() == 0:
        pytest.skip("Native owner admission requires an unprivileged user")
    pytest.importorskip("textual")
    from mem import FlowCanvas, Mem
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
            raise AssertionError("No provider calls in flow fixture")

    launcher = tmp_path / "mem"
    shutil.copy2(rust_terminal, launcher)
    directory = tmp_path / "archive"
    directory.mkdir(mode=0o700)
    path = directory / "archive.sqlite"
    with Store(path) as store:
        store.ingest(conversation(title="Synthetic populated"))
        store.ingest(conversation(external_id="empty", title="Synthetic empty", messages=[]))
        store.archive_instance_id()
        before = list(store.connection.iterdump())
        app = OfflineMem(OfflineBackend(path))
        async with app.run_test(size=(width, 30)) as pilot:
            for _ in range(50):
                if not app.archive_loading:
                    break
                await pilot.pause(0.05)
            assert not app.archive_loading
            app.run_cmd("flow", "textual")
            await pilot.pause()
            assert isinstance(app.screen, FlowCanvas)
            counts = app.flow_counts()
            assert (counts["total"], counts["syncable"]) == (2, 1)
            await pilot.press("escape")

        master, tty = pty.openpty()
        initial = termios.tcgetattr(tty)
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
            return bytes(data)

        def key(raw, *needles):
            data.clear()
            os.write(master, raw)
            return until(*needles)

        title = b"Memory | local archive flow"
        footer = "Enter · ↑↓ · Esc/q".encode()
        connect = b"Tab: [Connect] Archive"
        archive = b"Tab: Connect [Archive]"
        prompt = b"Memory | native prompt pilot"
        fact = f"{counts['total']} чат · {counts['syncable']} chats have messages".encode()

        def flow_frame(raw, selection):
            frame = key(raw, title, selection, footer)
            body = frame.rsplit(b"\x1b[H\x1b[2J\x1b[?25l", 1)[-1].split(b"\x1b[", 1)[0]
            lines = body.decode().splitlines()
            assert len(lines) <= height - 3
            assert all(len(line) <= width - 1 for line in lines)
            return frame

        try:
            until(prompt, b"> ")
            assert os.readlink(f"/proc/{proc.pid}/exe") == str(launcher)
            first = flow_frame(b"/flow\r", connect)
            assert fact in first
            assert b"Read-only local flow." in first
            if height == 8:
                pages = [first]
                for _ in range(12):
                    pages.append(flow_frame(b"\x1b[6~", connect))
                assert b"NotebookLM sync" in b"".join(pages)
                assert fact not in pages[-1]
                for _ in range(12):
                    last = flow_frame(b"\x1b[5~", connect)
                assert fact in last
            flow_frame(b"\t", archive)
            flow_frame(b"\x1b[Z", connect)
            flow_frame(b"\x1b[200~/auto off\n/exit\x1b[201~", connect)
            key(b"\r", "Memory | Холболт (read-only)".encode(), b"Esc/q: return")
            key(b"\x1b", prompt, b"> ")
            flow_frame(b"/FLOW\r", connect)
            flow_frame(b"\t", archive)
            if height == 8:
                key(b"\r", b"Resize or Esc to return.")
                data.clear()
                fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
                until(b"Memory | archived chats", b"Esc: back")
                data.clear()
            else:
                key(b"\r", b"Memory | archived chats", b"Esc: back")
            key(b"q", prompt, b"> ")
            key(b"/flow invalid\r", b"Use /flow for read-only archive workflow.", b"> ")
            # Cancel without choosing either local navigation target.
            key(b"/flow\r", title, connect, footer)
            key(b"\x1b", prompt, b"> ")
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
