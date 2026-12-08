"""Offline parity for the wheel's whole native archive enrollment lifecycle."""

import fcntl
import os
import pty
import select
import shutil
import stat
import struct
import subprocess
import termios
import time
from pathlib import Path

import pytest
from test_installed_mem_wheel import _enrollment_fixture


@pytest.mark.parametrize("width", [54, 100])
def test_installed_enroll_browse_forget_is_native(tmp_path, width):
    configured = os.environ.get("AI_MEMORY_NATIVE_ONLY_MEM_BIN")
    if not configured or os.geteuid() == 0:
        pytest.skip("Requires an unprivileged Linux native mem wheel")
    installed = Path(configured)
    launch = tmp_path / "mem"
    shutil.copy2(installed, launch)
    # Only the executable is copied out of the installed wheel. A host
    # interpreter, package import or ambient PATH cannot serve this shim.
    shim = launch.with_name("mem-python")
    shim.write_text("#!/bin/sh\n: > shim-called\nexit 17\n")
    shim.chmod(0o700)
    portable = installed.with_name("mem-python")
    backup = _enrollment_fixture(tmp_path)
    before = backup.read_bytes()
    original = {
        "PATH": os.defpath,
        "HOME": str(tmp_path),
        "TERM": "xterm-256color",
    }
    native_env = original | {"XDG_STATE_HOME": str(tmp_path / "native")}
    legacy_env = original | {"XDG_STATE_HOME": str(tmp_path / "legacy")}
    enroll = ["--enroll-native-archive", "--db", backup]
    forget = ["--forget-native-archive", f"--db={backup}"]

    def call(exe, args, env):
        reply = subprocess.run(
            [exe, *args],
            cwd=tmp_path,
            env=env,
            capture_output=True,
            timeout=6,
        )
        return reply.returncode, reply.stdout, reply.stderr

    def receipt(label):
        (item,) = (tmp_path / label / "ai-memory" / "native-archive-enrollment").glob("*.json")
        return item

    try:
        rust = call(launch, enroll, native_env)
        assert rust[0] == 0 and b"Enrolled:" in rust[1]
        assert rust == call(portable, enroll, legacy_env)
        native = receipt("native")
        legacy = receipt("legacy")
        assert native.name == legacy.name
        assert native.read_bytes() == legacy.read_bytes()
        assert stat.S_IMODE(native.stat().st_mode) == 0o600
        assert not (tmp_path / "shim-called").exists()

        master, tty = pty.openpty()
        baseline = termios.tcgetattr(tty)
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 34, width, 0, 0))
        proc = subprocess.Popen(
            [launch, "--db", backup],
            cwd=tmp_path,
            env=native_env,
            stdin=tty,
            stdout=tty,
            stderr=tty,
        )
        try:
            seen = bytearray()
            deadline = time.monotonic() + 5
            while b"Type a key, then Enter." not in seen and time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    seen.extend(os.read(master, 8192))
                assert len(seen) < 512 * 1024
            assert b"Type a key, then Enter." in seen and b"Enrolled isolated fixture" in seen
            assert Path(os.readlink(f"/proc/{proc.pid}/exe")) == launch
            os.write(master, b"/quit\n")
            assert proc.wait(timeout=4) == 0
            assert termios.tcgetattr(tty) == baseline
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            os.close(master)
            os.close(tty)

        assert call(portable, forget, native_env) == call(launch, forget, legacy_env)
        assert not native.exists() and not legacy.exists()
        assert call(launch, forget, native_env) == (0, b"Native archive enrollment removed.\n", b"")
        assert not (tmp_path / "shim-called").exists()
        assert backup.read_bytes() == before and list(backup.parent.iterdir()) == [backup]
    finally:
        backup.parent.chmod(0o700)


def test_installed_enrollment_refuses_redirected_state(tmp_path):
    configured = os.environ.get("AI_MEMORY_NATIVE_ONLY_MEM_BIN")
    if not configured or os.geteuid() == 0:
        pytest.skip("Requires an unprivileged Linux native mem wheel")
    destination = tmp_path / "other"
    destination.mkdir()
    state = tmp_path / "state"
    state.symlink_to(destination, target_is_directory=True)
    backup = _enrollment_fixture(tmp_path)
    try:
        result = subprocess.run(
            [configured, "--enroll-native-archive", "--db", backup],
            cwd=tmp_path,
            env={"HOME": str(tmp_path), "XDG_STATE_HOME": str(state)},
            capture_output=True,
            timeout=5,
        )
        assert result.returncode == 1
        assert b"state is unavailable" in result.stderr
        assert list(destination.iterdir()) == []
    finally:
        backup.parent.chmod(0o700)
