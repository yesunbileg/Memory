"""Compare native archive commands with Python mem over a disposable SQLite backup."""

import errno
import fcntl
import os
import pty
import select
import struct
import subprocess
import termios
import time

import pytest
from test_rust_terminal_preview import rust_terminal  # noqa: F401
from test_store import conversation

from ai_memory.archive_files import backup_archive
from ai_memory.store import Store
from mem_backend import Backend


@pytest.mark.parametrize("width,exit_command", [(54, "/quit"), (100, "/exit")])
async def test_local_archive_commands_match_python(
    tmp_path,
    rust_terminal,  # noqa: F811
    width,
    exit_command,
):
    pytest.importorskip("textual")
    from mem import DialogInfo, DialogSelect, Mem

    class OfflineBackend(Backend):
        def background_sync_timer_active(self):
            return False

        async def call(self, *args, **kwargs):
            raise AssertionError("No provider calls in the archive command test")

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

    path = tmp_path / "closed.sqlite"
    with Store(tmp_path / "original.sqlite") as store:
        for platform, date, title in (
            ("chatgpt", 5, "Alpha newest"),
            ("chatgpt", 4, "Alpha second"),
            ("codex", 3, "Beta newest"),
            ("codex", 2, "Beta Straße Σ"),
            ("opencode", 1, "Gamma oldest"),
        ):
            store.ingest(
                conversation(
                    platform=platform,
                    external_id=title,
                    title=title,
                    project="Төслийн архив" if platform == "opencode" else "",
                    created_at=f"2026-12-0{date}T00:00:00Z",
                )
            )
        backup_archive(store, path)
    before = path.read_bytes()
    app = OfflineMem(OfflineBackend(path))
    expected = {}
    async with app.run_test(size=(width, 32)) as pilot:
        for _ in range(25):
            if not app.archive_loading:
                break
            await pilot.pause(0.05)
        assert not app.archive_loading
        for command, provider in (
            ("codex", "Codex"),
            ("opencode", "OpenCode"),
            ("gemini", "Gemini"),
            ("chatgpt", "ChatGPT"),
        ):
            app.run_cmd(command)
            await pilot.pause()
            assert app.route == "prov" and app.cur_prov == provider
            expected[provider] = [row.title for row in app.prov_chats(provider)]
        app.run_cmd("archive")
        await pilot.pause()
        assert isinstance(app.screen, DialogSelect)
        # Use the same archive ordering used to populate the Python dialogue.
        expected["all"] = [
            row.title for row in sorted(app.chats, key=lambda row: (-row.ts, row.id))
        ]
        await pilot.press("escape")
        queries = ["STRASSE σ", "төслийн архив", "CoDeX", "missing match"]
        for query in queries:
            app.run_cmd("archive", query)
            await pilot.pause()
            assert isinstance(app.screen, DialogSelect)
            expected[query] = [row.title for row in app.screen.shown][:2]
            await pilot.press("escape")
        app.run_cmd("help")
        await pilot.pause()
        assert isinstance(app.screen, DialogInfo)
        app.run_cmd(exit_command[1:])

    assert expected["Codex"] == ["Beta newest", "Beta Straße Σ"]
    assert expected["OpenCode"] == ["Gamma oldest"]
    assert expected["Gemini"] == []
    assert expected["STRASSE σ"] == ["Beta Straße Σ"]
    assert expected["төслийн архив"] == ["Gamma oldest"]
    assert expected["CoDeX"] == expected["Codex"]
    assert expected["missing match"] == []
    assert expected["all"][:2] == ["Alpha newest", "Alpha second"]

    master, tty = pty.openpty()
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 32, width, 0, 0))
    termios_settings = termios.tcgetattr(tty)
    termios_settings[3] &= ~termios.ECHO
    termios.tcsetattr(tty, termios.TCSANOW, termios_settings)

    def frame():
        data = bytearray()
        deadline = time.monotonic() + 3
        while b"Type a key, then Enter." not in data and time.monotonic() < deadline:
            if not select.select([master], [], [], 0.1)[0]:
                continue
            try:
                data.extend(os.read(master, 8192))
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise
                break
            assert len(data) <= 65536
        s = data.decode()
        assert "Type a key, then Enter." in s, s
        assert all(len(line) <= width for line in s.splitlines()), s
        return s

    proc = subprocess.Popen(
        [str(rust_terminal), "--snapshot", str(path), "--limit", "2"],
        stdin=tty,
        stdout=tty,
        stderr=tty,
        env={"TERM": "dumb"},
    )
    os.close(tty)
    try:

        def command(line):
            os.write(master, line.encode() + b"\n")
            return frame()

        def assert_titles(render, titles):
            assert [name for name in expected["all"] if name in render] == titles
            assert [render.index(name) for name in titles] == sorted(
                render.index(name) for name in titles
            )

        assert_titles(frame(), expected["all"][:2])
        assert_titles(command("/CoDeX"), expected["Codex"])
        assert "Memory | archived messages" in command("")
        assert "Memory | archive help" in command("/help")
        assert "Memory | archived messages" in command("h")
        assert_titles(command("/opencode"), expected["OpenCode"])
        assert_titles(command("/gemini"), expected["Gemini"])
        assert_titles(command("/archive"), expected["all"][:2])
        assert_titles(command("/chatgpt"), expected["ChatGPT"])
        for mode, query in zip(("chats", "archive", "chats", "archive"), queries, strict=True):
            result = command(f"/{mode} {query}")
            assert "Memory | archive search" in result
            assert_titles(result, expected[query])
        assert "No matching conversations." in result
        assert_titles(command("/chats STRASSE σ"), expected["STRASSE σ"])
        assert "Memory | archived messages" in command("")
        unsafe = command("/sync SYNTHETIC_NOT_ECHOED")
        assert "Unavailable command" in unsafe and "SYNTHETIC_NOT_ECHOED" not in unsafe
        assert_titles(command("/chats"), expected["all"][:2])
        os.write(master, exit_command.encode() + b"\n")
        assert proc.wait(timeout=3) == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        os.close(master)
    assert path.read_bytes() == before
    assert sorted(p.name for p in tmp_path.glob("closed.sqlite*")) == ["closed.sqlite"]
