"""Synthetic installed-name PTY regression for the ordinary Rust prompt."""
import fcntl
import os
import pty
import select
import shutil
import struct
import subprocess
import sys
import termios
import time
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests"))
from test_installed_native_sync_progress import WORKER
from test_store import conversation
from ai_memory.store import Store


@pytest.mark.parametrize("width", [54, 100])
def test_hidden_manual_sync_stop_matches_textual(tmp_path, width):
    # The caller supplies the candidate binary, never the user's installed mem.
    binary = Path(os.environ["AI_MEMORY_PHASE6_TEST_BINARY"]).resolve(strict=True)
    tmp_path.chmod(0o700)
    archive = tmp_path / "archive.sqlite"
    with Store(archive) as store:
        store.archive_instance_id()
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("tui_auto_sync", False)
        store.ingest(conversation(external_id="publishable-worker-fixture"))
    before = archive.read_bytes()
    mem = tmp_path / "mem"
    shutil.copy2(binary, mem)
    shim = tmp_path / "mem-python"
    shim.write_text(f"#!{sys.executable}\n{WORKER}")
    shim.chmod(0o700)
    master, slave = pty.openpty()
    flags = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
    proc = subprocess.Popen(
        [mem, "--db", archive], stdin=slave, stdout=slave, stderr=slave,
        cwd=tmp_path, env={"TERM": "xterm-256color", "HOME": str(tmp_path),
                           "PATH": os.defpath},
    )

    def expect(*needles):
        data = bytearray()
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline and not all(n in data for n in needles):
            if select.select([master], [], [], 0.05)[0]:
                data.extend(os.read(master, 8192))
            assert proc.poll() is None, bytes(data[-4096:])
        assert all(n in data for n in needles), bytes(data[-4096:])
        assert Path(f"/proc/{proc.pid}/exe").resolve() == mem

    try:
        expect(b"> ")
        os.write(master, b"/sync\r")
        expect(b"Memory | manual sync", "Дууссан ажил · 1/5".encode())
        os.write(master, b"q")
        expect(b"> ")
        # Textual find_cmd strips leading slashes, lowercases names, and
        # cmd_stop ignores args. It must stop the one already-owned worker.
        os.write(master, b"//StOp ignored\r")
        expect(b"Stopping sync; waiting for worker cleanup.")
        os.write(master, b"/stop\r")
        expect(b"Sync already stopping or binding changed.")
        (tmp_path / "finish").touch()
        expect(b"Sync stopped; check archive for committed work.")
        assert (tmp_path / "events").read_text().splitlines() == [
            "started", "SIGINT", "released",
        ]
        os.write(master, b"/exit\r")
        assert proc.wait(timeout=5) == 0
        assert termios.tcgetattr(slave) == flags
    finally:
        if proc.poll() is None:
            # Cancel/clean up the fake worker even after a failed assertion.
            os.write(master, b"\x18")
            time.sleep(0.15)
            (tmp_path / "finish").touch()
            try:
                proc.wait(timeout=1)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        os.close(master)
        os.close(slave)
    assert archive.read_bytes() == before
