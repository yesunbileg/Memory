"""Real offline unconfigured /sync opens setup and can return without writes."""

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
async def test_unconfigured_setup_chooser_and_draft(
    tmp_path,
    rust_terminal,  # noqa: F811
    width,
    monkeypatch,
):
    if os.geteuid() == 0:
        pytest.skip("Native owner admission requires an unprivileged user")
    pytest.importorskip("textual")
    from textual.widgets import Input, Static

    from mem import Mem, NotebookDialog, NotebookForm
    from mem_backend import Backend

    monkeypatch.setattr("ai_memory.rust_terminal_session.prepare_local_connection", lambda *_: None)
    jobs = []

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

        def poll_auto_sync(self):
            pass

        def start_job(self, kind, value=""):
            jobs.append((kind, value))

    class OfflineBackend(Backend):
        def background_sync_timer_active(self):
            return False

        async def call(self, *args, **kwargs):
            raise AssertionError("No provider operations allowed")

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
        app = OfflineMem(OfflineBackend(path))
        async with app.run_test(size=(width, 30)) as pilot:
            for _ in range(50):
                if not app.archive_loading:
                    break
                await pilot.pause(0.05)
            assert not app.archive_loading
            app.run_cmd("sync")
            await pilot.pause()
            assert isinstance(app.screen, NotebookDialog)
            assert app.screen.focused.id == "create"
            await pilot.click("#attach")
            await pilot.pause()
            assert isinstance(app.screen, NotebookForm)
            assert app.screen.mode == "attach"
            await pilot.press("enter")
            assert "Талбарыг бөглөнө үү." in str(
                app.screen.query_one("#nb-validation", Static).render()
            )
            assert app.screen.focused.id == "nb-value"
            await pilot.press("escape")
            await pilot.pause()
            assert not jobs
            app.run_cmd("setup")
            await pilot.pause()
            await pilot.click("#create")
            await pilot.pause()
            assert isinstance(app.screen, NotebookForm) and app.screen.mode == "create"
            assert app.screen.query_one("#nb-value", Input).value == "AI Memory"
            await pilot.press("escape")
            await pilot.pause()
            assert not jobs
        assert list(store.connection.iterdump()) == before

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
            seen = bytearray()
            deadline = time.monotonic() + 6
            while not all(needle in seen for needle in needles) and time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    seen.extend(os.read(master, 8192))
                assert len(seen) < 1024 * 1024
            assert all(needle in seen for needle in needles), bytes(seen[-4096:])
            return seen

        def key(raw, *needles):
            os.write(master, raw)
            return until(*needles)

        prompt = b"Memory | native prompt pilot"
        chooser = "[Notebook үүсгэх]".encode()
        attached = "Бэлэн notebook холбох".encode()
        try:
            until(prompt, b"> ")
            key(b"/sync\r", chooser, "Холболт".encode())
            key(b"\t", "[Бэлэн notebook]".encode())
            key(b"\r", attached, b"> ")
            key(b"\r", "Талбарыг бөглөнө үү.".encode())
            key(b"\x1b[200~notebook-fixture\n/exit\x1b[201~", attached, b"> notebook-fixture")
            assert proc.poll() is None
            key(b"\x1b", prompt, b"Setup cancelled.")
            key(b"/setup\r", chooser)
            key(b"\r", b"> AI Memory")
            key(b"\x1b", prompt, b"Setup cancelled.")
            key(b"/setup\r", chooser)
            key(b"\r", b"> AI Memory")
            key(b"\r", prompt, b"Setup not submitted.")
            assert list(store.connection.iterdump()) == before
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
