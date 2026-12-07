"""Native provider scope with offline Textual parity and executable PTY coverage."""

import fcntl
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


@pytest.mark.parametrize(("width", "height"), [(54, 30), (100, 30), (54, 8)])
async def test_native_prompt_provider_scope(tmp_path, rust_terminal, width, height):  # noqa: F811
    if os.geteuid() == 0:
        pytest.skip("Native owner admission requires an unprivileged user")
    pytest.importorskip("textual")
    from mem import DialogSelect, Mem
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
            raise AssertionError("No provider operations in scope fixture")

    launcher = tmp_path / "mem"
    shutil.copy2(rust_terminal, launcher)
    directory = tmp_path / "archive"
    directory.mkdir(mode=0o700)
    empty_path = tmp_path / "empty-path"
    empty_path.mkdir()
    path = directory / "archive.sqlite"
    with Store(path) as store:
        for platform in ("chatgpt", "claude", "codex", "opencode"):
            item = conversation(platform=platform, external_id=platform, title=f"Scope {platform}")
            item["messages"][0]["text"] = f"SYNTHETIC_BODY_{platform}"
            store.ingest(item)
        store.archive_instance_id()
        before = list(store.connection.iterdump())
        app = OfflineMem(OfflineBackend(path))
        async with app.run_test(size=(width, 30)) as pilot:
            for _ in range(50):
                if not app.archive_loading:
                    break
                await pilot.pause(0.05)
            assert not app.archive_loading
            app.run_cmd("provider", "textual")
            await pilot.pause()
            assert isinstance(app.screen, DialogSelect)
            options = [(opt.title, opt.footer) for opt in app.provider_options()]
            assert options == [
                ("ChatGPT", "1 чат"),
                ("Claude", "1 чат"),
                ("Gemini", "0 чат"),
                ("Codex", "1 чат"),
                ("OpenCode", "1 чат"),
            ]
            await pilot.press("tab", "down", "tab", "tab", "tab", "enter")
            await pilot.pause()
            assert app.providers == {"Claude"}
            assert [chat.title for chat in app.scoped()] == ["Scope claude"]

        master, tty = pty.openpty()
        original = termios.tcgetattr(tty)
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))
        proc = subprocess.Popen(
            [launcher, "--native-prompt-pilot", "--db", path],
            env={"TERM": "xterm-256color", "HOME": str(tmp_path), "PATH": str(empty_path)},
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
            assert os.readlink(f"/proc/{proc.pid}/exe") == str(launcher)
            assert not Path(f"/proc/{proc.pid}/task/{proc.pid}/children").read_text().strip()
            return bytes(data)

        def key(raw, *needles):
            data.clear()
            os.write(master, raw)
            return until(*needles)

        title = "Provider шүүлтүүр".encode()
        footer = b"Esc: cancel"
        prompt = b"Memory | native prompt pilot"
        archive_footer = b"Esc: back  q: return to prompt"
        selected = "1 provider сонголоо".encode()
        rejected = "Дор хаяж нэг provider сонгоно уу".encode()
        try:
            until(prompt, b"> ")
            first = key(b"/provider\r", title, b"> [x] ChatGPT", footer)
            for name, count in options[:4]:
                assert f"[x] {name} · {count}".encode() in first
            key(b"\t", title, b"> [x] Claude", footer)
            key(b"\x1b[B", title, b"> [x] Gemini", footer)
            key(b"\t", title, b"> [x] Codex", footer)
            key(b"\t", title, "> [x] OpenCode · 1 чат".encode(), footer)
            key(b"\t", title, b"> [ ] OpenCode", footer)
            key(b"\r", prompt, selected, b"> ")
            key(b"/providers\r", title, b"> [ ] ChatGPT", b"[x] Claude", footer)
            key(b"\x1b[B", title, b"> [x] Claude", footer)
            key(b"\t", title, b"[ ] Claude", b"> [ ] Gemini", footer)
            key(b"\r", prompt, rejected, b"> ")
            key(b"/provider\r", title, b"> [ ] ChatGPT", b"[x] Claude", footer)
            key(b"\t", title, b"[x] ChatGPT", b"> [x] Claude", footer)
            key(b"\x1b[200~/auto off\n/exit\x1b[201~", title, b"> [x] Claude", footer)
            key(b"\x1b", prompt, b"Provider selection cancelled.", b"> ")
            if height == 8:
                fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
            shown = key(b"/archive\r", b"Selection 1/1", b"Scope claude", archive_footer)
            assert b"Scope chatgpt" not in shown
            assert b"Scope codex" not in shown
            key(b"\r", b"SYNTHETIC_BODY_claude", archive_footer)
            key(b"q", prompt, b"> ")
            key(b"/chats chatgpt\r", b"No matching conversations.", archive_footer)
            key(b"q", prompt, b"> ")
            key(b"/chats scope\r", b"Selection 1/1", b"Scope claude", archive_footer)
            key(b"q", prompt, b"> ")
            key(b"/chatgpt\r", b"Scope chatgpt", archive_footer)
            key(b"q", prompt, b"> ")
            key(
                b"/archive\r", b"Selection 1/2", b"Scope claude", b"Scope chatgpt", archive_footer
            )
            key(b"q", prompt, b"> ")
            key(b"/flow\r", b"Memory | local archive flow", b"Tab: [Connect] Archive")
            key(b"\t", b"Tab: Connect [Archive]")
            key(b"\r", b"Selection 1/2", archive_footer)
            key(b"q", prompt, b"> ")
            key(b"/provider\r", title, b"> [x] ChatGPT", b"[x] Claude", footer)
            key(b"\x1b[B", title, b"> [x] Claude", footer)
            key(b"\x1b[B", title, b"> [ ] Gemini", footer)
            key(b"\t", title, b"> [ ] Codex", footer)
            key(b"\t", title, b"> [ ] OpenCode", footer)
            key(b"\t", title, b"> [x] OpenCode", footer)
            key(b"\r", prompt, "5 provider сонголоо".encode(), b"> ")
            key(b"/archive\r", b"Selection 1/4", archive_footer)
            key(b"q", prompt, b"> ")
            data.clear()
            os.write(master, b"/exit\r")
            assert proc.wait(timeout=6) == 0
            assert termios.tcgetattr(tty) == original
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=6)
            os.close(master)
            os.close(tty)
        assert list(store.connection.iterdump()) == before
