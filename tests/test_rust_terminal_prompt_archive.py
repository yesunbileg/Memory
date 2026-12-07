"""Real native prompt archive navigation on private synthetic WAL fixtures."""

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
def test_native_prompt_archive_round_trip(tmp_path, rust_terminal, width):  # noqa: F811
    if os.geteuid() == 0:
        pytest.skip("Native owner admission requires an unprivileged user")
    # Exercise the actual installed-name dispatch, with no compatibility shim.
    launcher = tmp_path / "mem"
    shutil.copy2(rust_terminal, launcher)
    directory = tmp_path / "archive"
    directory.mkdir(mode=0o700)
    path = directory / "archive.sqlite"
    with Store(path) as store:
        for platform, title, text, date in (
            ("chatgpt", "Newest chat", "FIRST_SYNTHETIC_BODY", 2),
            ("codex", "Straße Σ chat", "SECOND_SYNTHETIC_BODY", 1),
        ):
            item = conversation(
                platform=platform,
                external_id=title,
                title=title,
                created_at=f"2026-12-0{date}T00:00:00Z",
            )
            item["messages"][0]["text"] = text
            store.ingest(item)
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

        footer = b"Esc: back  q: return to prompt"
        prompt = b"Memory | native prompt pilot"
        try:
            until(prompt, b"> ")
            assert os.readlink(f"/proc/{proc.pid}/exe") == str(launcher)
            key(b"/archive\r", b"Memory | archived chats", b"Newest chat", footer)
            key(b"\x1b[B", b"Selection 2/2", footer)
            key(b"\r", b"Memory | archived messages", b"SECOND_SYNTHETIC_BODY", footer)
            key(b"\x1b", b"Memory | archived chats", b"Selection 2/2", footer)
            key(b"\x1b", prompt, b"> ")
            key("/chats STRASSE σ\r".encode(), b"Memory | archive search", b"Selection 1/1", footer)
            key(b"\r", b"SECOND_SYNTHETIC_BODY", footer)
            key(b"q", prompt, b"> ")
            key(b"/archive missing\r", b"No matching conversations.", footer)
            key(b"\x1b[200~/auto off\n/exit\x1b[201~", b"No matching conversations.", footer)
            assert store.get_setting("tui_auto_sync") is None
            key(b"q", prompt, b"> ")
            key(b"/chatgpt\r", b"Memory | ChatGPT archived chats", b"Newest chat", footer)
            key(b"\r", b"FIRST_SYNTHETIC_BODY", footer)
            key(b"\x1b", b"Memory | ChatGPT archived chats", footer)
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
