"""Compare independent native and Textual readers over a synthetic WAL archive."""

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
async def test_selected_chat_reader_reopens_exact_archive_revision(
    tmp_path, rust_terminal, monkeypatch, width  # noqa: F811
):
    if os.geteuid() == 0:
        pytest.skip("Native owner admission needs an unprivileged Linux process")
    pytest.importorskip("textual")
    from mem import ChatDialog, Mem
    from mem_backend import Backend

    # Exercise Textual's fallback reader, not the optional native handoff.
    monkeypatch.setattr("ai_memory.rust_terminal_session.prepare_inline_reader", lambda *_: None)

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

        def poll_auto_sync(self):
            pass

    class OfflineBackend(Backend):
        def background_sync_timer_active(self):
            return False

        async def call(self, *args, **kwargs):
            raise AssertionError("No external requests in the local-reader fixture")

    launcher = tmp_path / "mem"
    shutil.copy2(rust_terminal, launcher)
    shim = launcher.with_name("mem-python")
    shim.write_text("#!/bin/sh\n: > shim-called\nexit 17\n")
    shim.chmod(0o700)
    archive = tmp_path / "archive"
    archive.mkdir(mode=0o700)
    path = archive / "archive.sqlite"
    base = conversation()["messages"][0]
    target = conversation(
        title="Duplicate Straße title",
        external_id="selected",
        created_at="2026-12-01T00:00:00Z",
        messages=[
            dict(base, native_id=f"m{n}", sequence=n, text=f"TARGET_{n:03d}") for n in range(1, 61)
        ],
    )
    other = conversation(
        title=target["title"],
        external_id="not-selected",
        created_at="2026-12-02T00:00:00Z",
        messages=[dict(base, text="WRONG_DUPLICATE_CHAT")],
    )
    with Store(path) as writer:
        chat_id = writer.ingest(target)
        writer.ingest(other)
        writer.archive_instance_id()
        before = list(writer.connection.iterdump())
        app = OfflineMem(OfflineBackend(path))
        async with app.run_test(size=(width, 30)) as pilot:
            for _ in range(60):
                if not app.archive_loading:
                    break
                await pilot.pause(0.05)
            assert not app.archive_loading
            # Common endpoint of selecting a search result in the real app.
            app.open_chat(chat_id)
            await pilot.pause()
            if isinstance(app.screen, ChatDialog):
                await pilot.press("escape")
            app.run_cmd("reader")
            for _ in range(40):
                if isinstance(app.screen, ChatDialog):
                    break
                await pilot.pause(0.05)
            assert isinstance(app.screen, ChatDialog)
            assert app.screen.chat.id == chat_id
            assert len(app.screen.chat.messages) == 60
            await pilot.press("escape")
        assert list(writer.connection.iterdump()) == before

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

        def until(*needles):
            data = bytearray()
            deadline = time.monotonic() + 6
            while not all(needle in data for needle in needles) and time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    data.extend(os.read(master, 8192))
                assert len(data) < 1024 * 1024
            assert all(needle in data for needle in needles), bytes(data[-4096:])
            return data

        def key(raw, *needles):
            os.write(master, raw)
            return until(*needles)

        prompt = b"Memory | native prompt pilot"
        try:
            until(prompt, b"> ")
            assert os.readlink(f"/proc/{proc.pid}/exe") == str(launcher)
            key(b"/reader\r", prompt, "/reader командыг".encode())
            key(b"/archive STRASSE\r", b"Memory | archive search", b"Selection 1/2")
            key(b"\x1b[B", b"Selection 2/2")
            key(b"\r", b"TARGET_001")
            key(b"q", prompt, b"> ")
            assert b"WRONG_DUPLICATE_CHAT" not in key(b"/reader\r", b"TARGET_001")
            key(b"\x1b[6~", b"TARGET_051")
            key(b"\x1b[5~", b"TARGET_001")
            key(b"\x1b", prompt, b"> ")
            assert list(writer.connection.iterdump()) == before
            changed = dict(target, messages=[dict(row) for row in target["messages"]])
            changed["messages"][0]["text"] = "NEW_REVISION"
            assert writer.ingest(changed) == chat_id
            assert b"NEW_REVISION" not in key(b"/reader\r", prompt, b"Archive selection changed.")
            key(b"/archive strasse\r", b"Selection 1/2")
            key(b"\x1b[B", b"Selection 2/2")
            key(b"\r", b"NEW_REVISION")
            key(b"q", prompt, b"> ")
            key(b"/reader\r", b"NEW_REVISION")
            key(b"q", prompt, b"> ")
            key(b"/dashboard\r", "Архивын төлөв".encode())
            key(b"/reader\r", prompt, "/reader командыг".encode())
            os.write(master, b"/exit\r")
            assert proc.wait(timeout=5) == 0
            assert termios.tcgetattr(tty) == initial
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            os.close(master)
            os.close(tty)
        assert not (tmp_path / "shim-called").exists()
