"""Default Textual archive transcript delegates to real Rust on qualified WAL."""

import errno
import fcntl
import os
import pty
import select
import struct
import subprocess
import sys
import termios
import time
from pathlib import Path

import pytest
from test_rust_terminal_preview import rust_terminal  # noqa: F401
from test_store import conversation

from ai_memory import rust_terminal_session as terminal
from ai_memory.store import Store
from mem_backend import Backend

_ROOT = Path(__file__).resolve().parents[1]
_BODY = "Native transcript synthetic message"


@pytest.fixture
def archive(tmp_path):
    if sys.platform != "linux" or os.geteuid() == 0:
        pytest.skip("Leased Rust transcript requires unprivileged Linux")
    directory = tmp_path / "private"
    directory.mkdir(mode=0o700)
    path = directory / "archive.sqlite"
    packet = conversation(
        platform="codex",
        title="Native transcript fixture",
        created_at="2026-12-01T00:00:00Z",
    )
    packet["messages"][0]["text"] = _BODY
    packet["messages"].append(
        {
            **packet["messages"][0],
            "native_id": "m2",
            "sequence": 9,
            "role": "assistant",
            "kind": "thinking_summary",
            "text": "Assistant summary body",
        }
    )
    with Store(path) as store:
        cid = store.ingest(packet)
        store.connection.execute(
            "UPDATE messages SET text=? WHERE conversation_id=? AND role='user'",
            (_BODY + "\r\nTabbed\t☃\rSecond\x00\x08\x0b\x1f\x7f\x9f\nThird", cid),
        )
        store.connection.commit()
    # Cold WAL with no retained owner: ordinary Backend's existing read
    # transaction is enough to open/retain it. It must not write DB/WAL.
    assert not path.with_suffix(".sqlite-wal").exists()
    return path, cid


def test_normal_backend_uses_complete_native_projection(
    archive,
    rust_terminal,  # noqa: F811
    monkeypatch,
):
    path, cid = archive
    backend = Backend(path, _ROOT)
    with backend._archive() as (conn, _):
        legacy = backend._messages(conn, cid)
    assert legacy == [
        ("Та", _BODY + "\nTabbed\t☃\nSecond\nThird"),
        ("AI", "Assistant summary body"),
    ]
    before = path.read_bytes()

    def bundled(name):
        assert name == "memory-rust-terminal"
        return rust_terminal

    def no_legacy(*args):
        raise AssertionError("The ordinary transcript did not use the packaged child")

    monkeypatch.setattr(terminal, "bundled_helper", bundled)
    monkeypatch.setattr(Backend, "_messages", no_legacy)
    assert backend.messages(cid) == legacy
    assert path.read_bytes() == before


def test_oversized_native_slice_falls_back_whole(
    archive,
    rust_terminal,  # noqa: F811
    monkeypatch,
):
    path, cid = archive
    with Store(path) as owner:
        owner.connection.execute(
            "UPDATE messages SET text=? WHERE conversation_id=? AND role='user'",
            ("x" * (512 * 1024), cid),
        )
        owner.connection.commit()
    expected = Backend(path, _ROOT).messages(cid)
    monkeypatch.setattr(terminal, "bundled_helper", lambda _: rust_terminal)
    calls = []
    old = Backend._messages

    def legacy(conn, chat):
        calls.append(chat)
        return old(conn, chat)

    monkeypatch.setattr(Backend, "_messages", staticmethod(legacy))
    assert Backend(path, _ROOT).messages(cid) == expected
    assert calls == [cid]


def test_concurrent_revision_falls_back_to_pinned_snapshot(
    archive,
    rust_terminal,  # noqa: F811
    monkeypatch,
):
    path, cid = archive
    backend = Backend(path, _ROOT)
    original = backend.messages(cid)
    monkeypatch.setattr(terminal, "bundled_helper", lambda _: rust_terminal)
    with Store(path) as owner:
        native = terminal.read_leased_transcript

        def advance(*args):
            owner.connection.execute(
                "UPDATE conversations SET revision=revision+1 WHERE id=?", (cid,)
            )
            owner.connection.execute(
                "UPDATE messages SET text='new committed body' WHERE conversation_id=? AND role='user'",
                (cid,),
            )
            owner.connection.commit()
            result = native(*args)
            assert result is None, "The child must not mix the old revision with a new transcript"
            return result

        with monkeypatch.context() as scope:
            scope.setattr(terminal, "read_leased_transcript", advance)
            assert backend.messages(cid) == original
        assert backend.messages(cid) == [
            ("Та", "new committed body"),
            ("AI", "Assistant summary body"),
        ]


_PTY_DRIVER = """
import sys
from pathlib import Path
from ai_memory import rust_terminal_session as route
from mem import Mem
from mem_backend import Backend
binary, path, repo = map(Path, sys.argv[1:])
route.bundled_helper = lambda name: binary if name == "memory-rust-terminal" else None
class OfflineBackend(Backend):
    async def call(self, *args, **kwargs):
        raise AssertionError("Unexpected provider call")
    def background_sync_timer_active(self):
        return False
    @staticmethod
    def _messages(*args):
        raise AssertionError("Expected native transcript from standard Mem route")
class OfflineMem(Mem):
    def poll_notebook(self):
        pass
    def poll_connection(self):
        pass
    def on_mount(self):
        super().on_mount()
        self.set_interval(0.1, self._open_once)
    def _open_once(self):
        if not self.archive_loading and self.route != "prov":
            self.run_cmd("codex")
OfflineMem(OfflineBackend(path, repo)).run()
"""


def test_ordinary_textual_terminal_paints_native_message_via_pty(
    archive,
    rust_terminal,  # noqa: F811
    tmp_path,
):
    pytest.importorskip("textual")
    path, _ = archive
    master, tty = pty.openpty()
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 140, 0, 0))
    try:
        proc = subprocess.Popen(
            [sys.executable, "-c", _PTY_DRIVER, rust_terminal, path, _ROOT],
            stdin=tty,
            stdout=tty,
            stderr=tty,
            cwd=_ROOT,
            env={
                "TERM": "xterm-256color",
                "PYTHONPATH": str(_ROOT / "src"),
                "XDG_CONFIG_HOME": str(tmp_path / "no-provider-config"),
                "HOME": str(tmp_path),
            },
        )
    finally:
        os.close(tty)
    try:
        data = bytearray()
        deadline = time.monotonic() + 10
        while _BODY.encode() not in data and time.monotonic() < deadline:
            if not select.select([master], [], [], 0.1)[0]:
                continue
            try:
                data.extend(os.read(master, 8192))
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                break
            assert len(data) <= 2 * 1024 * 1024
        assert _BODY.encode() in data, bytes(data[-4096:]).decode(errors="replace")
        assert b"Second" in data
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        os.close(master)
