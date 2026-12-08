"""Parity checks for the Rust replacement of the archive-free Help view."""

import os
import select
import struct
import subprocess
import sys
import time
from pathlib import Path
from types import ModuleType

import pytest

from ai_memory import _native_helpers, tui


def _terminal_binary() -> Path:
    root = Path(__file__).resolve().parents[1]
    targets = [root / "rust-core" / "target", root.parent / "target"]
    if configured := os.environ.get("CARGO_TARGET_DIR"):
        targets.insert(0, Path(configured))
    for target in targets:
        for profile in ("debug", "release"):
            binary = target / profile / "memory-rust-terminal"
            if binary.is_file() and os.access(binary, os.X_OK):
                return binary.resolve()
    pytest.skip("Build memory-rust-terminal before running the PTY tests")


@pytest.mark.skipif(sys.platform != "linux", reason="real Linux PTY")
@pytest.mark.parametrize("width", [54, 100])
def test_offline_help_renders_navigates_and_restores_tty(width, tmp_path):
    import fcntl
    import pty
    import termios

    binary = _terminal_binary()
    master, tty = pty.openpty()
    proc = None
    output = bytearray()

    def until(needle):
        limit = time.monotonic() + 7
        while needle not in output and time.monotonic() < limit:
            if select.select([master], [], [], 0.1)[0]:
                output.extend(os.read(master, 65536))
            assert len(output) < 512 * 1024
        assert needle in output, bytes(output[-4096:])

    try:
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 20, width, 0, 0))
        before = termios.tcgetattr(tty)
        proc = subprocess.Popen(
            [binary, "--offline-help-view"],
            stdin=tty,
            stdout=tty,
            stderr=tty,
            env={"TERM": "xterm-256color", "HOME": str(tmp_path)},
            cwd=tmp_path,
        )
        until(b"/dashboard")
        assert "Тусламж".encode() in output
        assert b"\x1b[?1049h" in output
        os.write(master, b"\x1b[6~")
        until("19–".encode())
        until(b"/setup")
        os.write(master, b"q")
        assert proc.wait(timeout=5) == 0
        assert termios.tcgetattr(tty) == before
        until(b"\x1b[?1049l")
        assert not list(tmp_path.iterdir())
    finally:
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait(timeout=2)
        os.close(tty)
        os.close(master)


@pytest.mark.parametrize("mode", ["native", "forced-textual", "not-a-tty", "exec-fails", "untrusted"])
def test_installed_offline_help_routes_only_to_the_bundled_view(monkeypatch, mode, tmp_path):
    selected = tmp_path / "memory-rust-terminal"
    routed = []
    entered = []
    shim = ModuleType("ai_memory._mem_ui")
    shim.run_offline_help_view = lambda: entered.append(True)
    monkeypatch.setitem(sys.modules, "ai_memory._mem_ui", shim)
    monkeypatch.setattr(sys, "argv", ["mem-python", "--offline-help-view"])
    monkeypatch.setattr(sys, "platform", "linux")
    monkeypatch.setattr(os, "isatty", lambda _: mode != "not-a-tty")
    monkeypatch.delenv("AI_MEMORY_FORCE_TEXTUAL", raising=False)
    if mode == "forced-textual":
        monkeypatch.setenv("AI_MEMORY_FORCE_TEXTUAL", "1")
    def helper(name):
        assert name == "memory-rust-terminal"
        if mode == "untrusted":
            raise ValueError("Bundled Memory helper unavailable.")
        return selected

    monkeypatch.setattr(_native_helpers, "bundled_helper", helper)

    def dispatch(path, args):
        routed.append((path, args))
        if mode == "exec-fails":
            raise FileNotFoundError(path)
        raise SystemExit(0)

    monkeypatch.setattr(os, "execv", dispatch)
    if mode == "native":
        with pytest.raises(SystemExit) as stopped:
            tui.compat_main()
        assert stopped.value.code == 0
    else:
        assert tui.compat_main() is None

    native_call = [(str(selected), [str(selected), "--offline-help-view"])]
    assert routed == (native_call if mode in ("native", "exec-fails") else [])
    assert entered == ([] if mode == "native" else [True])
