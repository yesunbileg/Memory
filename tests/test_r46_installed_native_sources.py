"""The ordinary installed prompt shows empty sources without starting Textual."""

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

from ai_memory.store import Store

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed runtime",
)


@pytest.mark.parametrize("width", [54, 100])
@pytest.mark.parametrize("view", ["sources", "connections"])
def test_configured_local_views_stay_in_native_mem(tmp_path, width, view):
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    with Store(path) as store:
        store.archive_instance_id()
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("tui_auto_sync", False)
    original = path.read_bytes()
    mem = Path(sys.executable).absolute().with_name("mem")
    master, tty = pty.openpty()
    flags = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
    proc = subprocess.Popen(
        [mem, "--db", path], stdin=tty, stdout=tty, stderr=tty, cwd=tmp_path,
        env={"TERM": "xterm-256color", "HOME": str(tmp_path), "PATH": os.defpath},
    )

    def receive(needle):
        data = bytearray()
        limit = time.monotonic() + 8
        while needle not in data and time.monotonic() < limit:
            if select.select([master], [], [], 0.05)[0]:
                data.extend(os.read(master, 8192))
            if proc.poll() is not None:
                break
        assert needle in data, bytes(data[-4096:])

    try:
        receive(b"> ")
        if view == "sources":
            for raw in (b"/sources\r", b"\x0f", b"/SOURCES synthetic\r"):
                os.write(master, raw)
                receive("Нээх боломжтой мессежийн ишлэл алга".encode())
                assert os.readlink(f"/proc/{proc.pid}/exe") == str(mem)
        else:
            for raw in (b"/connect\r", b"/status\r"):
                os.write(master, raw)
                receive("Холболт · NotebookLM".encode())
                assert os.readlink(f"/proc/{proc.pid}/exe") == str(mem)
                os.write(master, b"q")
                receive(b"> ")
        os.write(master, b"/exit\r")
        assert proc.wait(timeout=6) == 0
        assert termios.tcgetattr(tty) == flags
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=6)
        os.close(master)
        os.close(tty)
    assert path.read_bytes() == original
