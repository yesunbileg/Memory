"""Release smoke for the actual wheel-installed mem executable outside a checkout."""

import errno
import fcntl
import os
import pty
import select
import struct
import subprocess
import tempfile
import termios
import time
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.store import Store


def test_wheel_mem_launch_and_native_provider_view_in_real_pty(tmp_path):
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to mem from an installed native [tui] wheel")
    if os.geteuid() == 0:
        pytest.skip("Native WAL reading requires unprivileged Linux")
    mem = Path(configured)
    assert mem.is_absolute() and os.access(mem, os.X_OK)
    outside = tmp_path / "outside"
    outside.mkdir(mode=0o700)
    db = outside / "archive.sqlite"
    packet = conversation(title="Installed wheel fixture")
    marker = b"INSTALLED_WHEEL_NATIVE_TRANSCRIPT"
    packet["messages"][0]["text"] = marker.decode()
    with Store(db) as owner:
        owner.ingest(packet)
    db_before = db.read_bytes()
    guard = outside / "guard"
    guard.mkdir()
    # Forbid both legacy paths. All launcher, wheel lookup, native worker
    # execution and terminal rendering stay real.
    (guard / "sitecustomize.py").write_text(
        "from ai_memory._mem_backend import Backend\n"
        "def deny(*args):\n"
        "    raise AssertionError('Expected installed Rust transcript')\n"
        "Backend._messages = staticmethod(deny)\n"
        "from ai_memory._mem_ui import Mem\n"
        "Mem._legacy_provider_view = deny\n"
        "from pathlib import Path\n"
        "Path(__file__).with_suffix('.enabled').touch()\n",
        encoding="utf-8",
    )
    env = {
        "PATH": os.defpath,
        "TERM": "xterm-256color",
        "HOME": str(outside),
        "PYTHONPATH": str(guard),
        "XDG_CONFIG_HOME": str(outside / "config"),
    }
    master, tty = pty.openpty()
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 42, 140, 0, 0))
    try:
        proc = subprocess.Popen(
            [mem, "--textual", "--db", db],
            stdin=tty,
            stdout=tty,
            stderr=tty,
            cwd=outside,
            env=env,
            start_new_session=True,
        )
    finally:
        os.close(tty)
    data = bytearray()

    def until(expected, *, seconds=12):
        deadline = time.monotonic() + seconds
        while expected not in data and time.monotonic() < deadline:
            if not select.select([master], [], [], 0.1)[0]:
                continue
            try:
                chunk = os.read(master, 8192)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                break
            if not chunk:
                break
            data.extend(chunk)
            assert len(data) <= 4 * 1024 * 1024
        assert expected in data, bytes(data[-8192:]).decode(errors="replace")

    try:
        until(b"Codex")
        # Avoid sending input mid-mount before Textual has focused the prompt.
        time.sleep(0.4)
        os.write(master, b"/codex\r")
        until(marker)
        assert (guard / "sitecustomize.enabled").is_file()
        os.write(master, b"\x03")
        until(b"ctrl+c")
        os.write(master, b"\x03")
        until(b"\x1b[?1049l")
        assert proc.wait(timeout=8) == 0
    finally:
        if proc.poll() is None:
            os.killpg(proc.pid, 15)
            proc.wait(timeout=5)
        os.close(master)
    assert db.read_bytes() == db_before


def test_installed_base_wheel_reports_missing_extra(tmp_path):
    configured = os.environ.get("AI_MEMORY_BASE_ONLY_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_BASE_ONLY_MEM_BIN to mem from a wheel without the tui extra")
    result = subprocess.run(
        [configured, "--help"],
        cwd=tmp_path,
        env={"PATH": os.defpath, "HOME": str(tmp_path)},
        capture_output=True,
        text=True,
        timeout=6,
    )
    assert result.returncode == 2
    assert result.stdout == ""
    assert result.stderr == "mem: install the 'tui' extra (ai-memory-archive[tui]).\n"


def test_installed_worker_without_checkout_or_remote(tmp_path):
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    python = Path(configured).with_name("python")
    db = tmp_path / "unconfigured.sqlite"
    with Store(db) as owner:
        owner.ingest(conversation())
    shadow = tmp_path / "ai_memory"
    shadow.mkdir()
    (shadow / "__init__.py").write_text("raise RuntimeError('working directory shadow package')\n")
    result = subprocess.run(
        [
            str(python),
            "-P",
            "-c",
            "import asyncio,sys; from ai_memory._mem_backend import Backend; "
            "assert Backend(sys.argv[1]).repo is None; "
            "assert asyncio.run(Backend(sys.argv[1]).call('check')) == "
            "{'notebook': {'configured': False, 'connected': False}}",
            str(db),
        ],
        cwd=tmp_path,
        env={"HOME": str(tmp_path), "PATH": os.defpath},
        capture_output=True,
        text=True,
        timeout=8,
    )
    assert (result.returncode, result.stdout, result.stderr) == (0, "", ""), result


def test_installed_native_only_mode_needs_no_textual(tmp_path):
    configured = os.environ.get("AI_MEMORY_NATIVE_ONLY_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_NATIVE_ONLY_MEM_BIN to native wheel mem without Textual")
    if os.geteuid() == 0:
        pytest.skip("Protected WAL reading requires unprivileged Linux")
    mem = Path(configured)
    python = mem.with_name("python")
    assert (
        subprocess.run(
            [
                python,
                "-c",
                "import importlib.util; assert importlib.util.find_spec('textual') is None",
            ],
            cwd=tmp_path,
            capture_output=True,
            timeout=3,
        ).returncode
        == 0
    )
    outside = tmp_path / "private"
    outside.mkdir(mode=0o700)
    db = outside / "archive.sqlite"
    with Store(db) as owner:
        owner.ingest(conversation(title="Native only protected fixture"))
        files = [db, db.with_suffix(".sqlite-wal"), db.with_suffix(".sqlite-shm")]
        try:
            for path in files:
                path.chmod(0o400)
            outside.chmod(0o500)
            master, tty = pty.openpty()
            try:
                proc = subprocess.Popen(
                    [mem, "--rust-archive", "--db", db],
                    stdin=tty,
                    stdout=tty,
                    stderr=tty,
                    cwd=tmp_path,
                    env={"PATH": os.defpath, "TERM": "dumb"},
                    start_new_session=True,
                )
            finally:
                os.close(tty)
            try:
                data = bytearray()
                deadline = time.monotonic() + 5
                while b"Type a key, then Enter." not in data and time.monotonic() < deadline:
                    if select.select([master], [], [], 0.1)[0]:
                        data.extend(os.read(master, 8192))
                    assert len(data) <= 65536
                assert b"Native only protected fixture" in data, bytes(data)
                os.write(master, b"/quit\n")
                assert proc.wait(timeout=3) == 0
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
                os.close(master)
        finally:
            outside.chmod(0o700)
            for path in files:
                path.chmod(0o600)


@pytest.mark.parametrize("width", [54, 140])
def test_wheel_mem_reader_owns_keys_then_resumes_textual(tmp_path, width):
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    mem = Path(configured)
    outside = tmp_path / "reader"
    outside.mkdir(mode=0o700)
    path = outside / "archive.sqlite"
    packet = conversation(title="Rust reader fixture")
    packet["messages"][0]["text"] = "\n".join(
        ["RUST_START", *[f"VIEW_LINE_{i:03}" for i in range(90)], "RUST_END"]
    )
    with Store(path) as owner:
        owner.ingest(packet)
    original = path.read_bytes()
    master, tty = pty.openpty()
    before = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 32, width, 0, 0))
    try:
        proc = subprocess.Popen(
            [mem, "--textual", "--db", path],
            stdin=tty,
            stdout=tty,
            stderr=tty,
            cwd=outside,
            start_new_session=True,
            env={
                "PATH": os.defpath,
                "TERM": "xterm-256color",
                "HOME": str(outside),
                "XDG_CONFIG_HOME": str(outside / "config"),
            },
        )
        data = bytearray()

        def until(expected: bytes):
            deadline = time.monotonic() + 8
            while expected not in data and time.monotonic() < deadline:
                if not select.select([master], [], [], 0.05)[0]:
                    continue
                try:
                    chunk = os.read(master, 8192)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    break
                if not chunk:
                    break
                data.extend(chunk)
                assert len(data) < 4 * 1024 * 1024
            assert expected in data, bytes(data[-4096:]).decode(errors="replace")

        def press(key, expected):
            data.clear()
            os.write(master, key)
            until(expected)

        try:
            until(b"\x1b[?1049h")
            time.sleep(0.8)
            press(b"/codex\r", b"Rust reader fixture")
            time.sleep(0.15)
            # Native help is unique; a legacy Rich modal cannot satisfy this check.
            press(b"/reader\r", b"Esc/q")
            until(b"RUST_START")
            assert b"RUST_END" not in data
            press(b"\x1b[6~", b"VIEW_LINE_050")
            press(b"\x1b[F", b"RUST_END")
            assert b"RUST_START" not in data
            press(b"\x1b[H", b"RUST_START")
            press(b"\x1b", b"\x1b[?1049h")  # Textual re-enters its alternate screen.
            until(b"Rust reader fixture")
            press(b"\x03", b"ctrl+c")
            press(b"\x03", b"\x1b[?1049l")
            assert proc.wait(timeout=5) == 0
            assert termios.tcgetattr(tty) == before
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, 15)
                proc.wait(timeout=5)
    finally:
        os.close(tty)
        os.close(master)
    assert path.read_bytes() == original


@pytest.mark.parametrize("width", [54, 140])
def test_wheel_mem_provider_picker_applies_keys_and_cancels_mouse_changes(tmp_path, width):
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    mem = Path(configured)
    outside = tmp_path / "picker"
    outside.mkdir(mode=0o700)
    path = outside / "archive.sqlite"
    with Store(path) as owner:
        owner.ingest(conversation(title="Codex selection fixture"))
        owner.ingest(
            conversation(
                platform="chatgpt",
                external_id="provider-picker-chatgpt",
                title="GPT selection fixture",
            )
        )
    original = path.read_bytes()
    master, tty = pty.openpty()
    before = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 32, width, 0, 0))
    try:
        proc = subprocess.Popen(
            [mem, "--textual", "--db", path],
            stdin=tty,
            stdout=tty,
            stderr=tty,
            cwd=outside,
            start_new_session=True,
            env={
                "PATH": os.defpath,
                "TERM": "xterm-256color",
                "HOME": str(outside),
                "XDG_CONFIG_HOME": str(outside / "config"),
            },
        )
        data = bytearray()

        def until(expected):
            deadline = time.monotonic() + 8
            while expected not in data and time.monotonic() < deadline:
                if not select.select([master], [], [], 0.05)[0]:
                    continue
                try:
                    chunk = os.read(master, 8192)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    break
                if not chunk:
                    break
                data.extend(chunk)
                assert len(data) < 4 * 1024 * 1024
            assert expected in data, bytes(data[-4096:]).decode(errors="replace")

        def press(key, expected):
            data.clear()
            os.write(master, key)
            until(expected)

        def picker():
            press(b"/provider\r", b"\x1b[?1003h\x1b[?1006h")
            until(b"Tab       Enter")

        try:
            until(b"\x1b[?1049h")
            time.sleep(0.8)
            press(b"/codex\r", b"Codex selection fixture")
            time.sleep(0.1)
            picker()
            assert b"[x] Codex" in data and b"[x] ChatGPT" in data and "1 чат".encode() in data
            # Advance from ChatGPT, Claude, Gemini to Codex. Tab removes it.
            press(b"\x1b[B\x1b[B\x1b[B\t", b"[ ] Codex")
            until(b"Tab       Enter")
            press(b"\r", b"\x1b[?1006l\x1b[?1003l")
            until(
                b"GPT selection fixture"
            )  # Shared existing handler promotes the first kept provider.
            time.sleep(0.1)

            picker()
            assert b"[ ] Codex" in data
            import re

            cell = re.search(rb"\x1b\[(\d+);(\d+)H\| (?:\x1b\[7m)?\[ \] Codex", data)
            assert cell is not None
            y, x = (int(v) for v in cell.groups())
            press(f"\x1b[<0;{x + 4};{y}M".encode(), b"[x] Codex")
            press(b"\x1b", b"\x1b[?1006l\x1b[?1003l")
            until(b"GPT selection fixture")
            time.sleep(0.1)
            picker()
            assert b"[ ] Codex" in data  # Cancel did not restore the scope.
            press(b"\x1b", b"\x1b[?1006l\x1b[?1003l")
            until(b"GPT selection fixture")
            press(b"\x03", b"ctrl+c")
            press(b"\x03", b"\x1b[?1049l")
            assert proc.wait(timeout=5) == 0
            assert termios.tcgetattr(tty) == before
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, 15)
                proc.wait(timeout=5)
    finally:
        os.close(tty)
        os.close(master)
    assert path.read_bytes() == original


@pytest.mark.parametrize("width", [54, 100, 140])
def test_wheel_mem_help_owns_events_and_restores_textual(tmp_path, width):
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    mem = Path(configured)
    outside = tmp_path / "help"
    outside.mkdir(mode=0o700)
    path = outside / "archive.sqlite"
    with Store(path) as owner:
        owner.ingest(conversation())
    original = path.read_bytes()
    guard = outside / "guard"
    guard.mkdir()
    (guard / "sitecustomize.py").write_text(
        "from ai_memory._mem_ui import Mem\n"
        "from pathlib import Path\n"
        "from rich.text import Text\n"
        "import subprocess\n"
        "start = subprocess.Popen\n"
        "def slow_first_help_probe(argv, *a, **kw):\n"
        "    marker = Path(__file__).with_suffix('.probe')\n"
        "    if isinstance(argv, list) and argv[1:] == ['--help-terminal-protocol'] and not marker.exists():\n"
        "        marker.touch()\n"
        "        argv = ['/bin/sh', '-c', 'sleep 0.22; exec \"$@\"', 'fixture', *argv]\n"
        "    return start(argv, *a, **kw)\n"
        "subprocess.Popen = slow_first_help_probe\n"
        "old = Mem._legacy_help_body\n"
        "def record(width):\n"
        "    Path(__file__).with_suffix('.legacy').touch()\n"
        "    return Text.assemble('PORTABLE_HELP_FIXTURE_MARKER', '\\n', old(width))\n"
        "Mem._legacy_help_body = staticmethod(record)\n",
        encoding="utf-8",
    )
    master, tty = pty.openpty()
    before = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 27, width, 0, 0))
    try:
        proc = subprocess.Popen(
            [mem, "--textual", "--db", path],
            stdin=tty,
            stdout=tty,
            stderr=tty,
            cwd=outside,
            start_new_session=True,
            env={
                "PATH": os.defpath,
                "TERM": "xterm-256color",
                "HOME": str(outside),
                "PYTHONPATH": str(guard),
                "XDG_CONFIG_HOME": str(outside / "config"),
            },
        )
        data = bytearray()

        def until(expected):
            deadline = time.monotonic() + 8
            while expected not in data and time.monotonic() < deadline:
                if not select.select([master], [], [], 0.05)[0]:
                    continue
                try:
                    chunk = os.read(master, 8192)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    break
                if not chunk:
                    break
                data.extend(chunk)
                assert len(data) < 4 * 1024 * 1024
            assert expected in data, bytes(data[-4096:]).decode(errors="replace")

        def key(raw, expected):
            data.clear()
            os.write(master, raw)
            until(expected)

        try:
            until(b"\x1b[?1049h")
            time.sleep(0.8)
            # The restored Textual frame can already mention /dashboard.
            key(b"/help\r", b"[Esc/q]")
            until(b"/dashboard")
            assert b"\x1b[?1049l" in data
            assert (guard / "sitecustomize.probe").exists()
            assert not (guard / "sitecustomize.legacy").exists()
            for height in (20, 27):
                data.clear()
                fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))
                until(f"\x1b[{height};1H".encode())
            key(b"\x1b[F", b"Mouse: tab")
            key(b"\x1b[H", b"/dashboard")
            # SGR wheel, then close by clicking the native close label.
            key(b"\x1b[<65;20;6M", "4–".encode())
            key(b"\x1b[<0;10;1M", b"\x1b[?1049h")
            time.sleep(0.4)
            key(b"/help textual\r", b"PORTABLE_HELP_FIXTURE_MARKER")
            assert b"[Esc/q]" not in data and b"\x1b[?1049l" not in data
            assert (guard / "sitecustomize.legacy").exists()
            os.write(master, b"\x1b")
            time.sleep(0.4)
            # The ordinary Ctrl+P selector takes over the terminal itself.
            # Select by editing a search and verify the existing help action.
            key(b"\x10", "Enter: ажиллуулах".encode())
            assert b"\x1b[?1049l" in data
            key(b"helpz", "Үр дүн олдсонгүй".encode())
            key(b"\x7f", b"/help")
            key(b"\r", b"[Esc/q]")
            until(b"/dashboard")
            os.write(master, b"q")
            time.sleep(0.4)
            key(b"\x10", "Enter: ажиллуулах".encode())
            key(b"\x1b", b"\x1b[?1049h")
            time.sleep(0.4)
            key(b"\x03", b"ctrl+c")
            key(b"\x03", b"\x1b[?1049l")
            assert proc.wait(timeout=5) == 0
            assert termios.tcgetattr(tty) == before
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, 15)
                proc.wait(timeout=5)
    finally:
        os.close(tty)
        os.close(master)
    assert path.read_bytes() == original


@pytest.mark.parametrize("width", [54, 100, 140])
@pytest.mark.parametrize("controls", ["rust", "textual"])
def test_installed_mem_sync_monitor_owner_and_native_frames(tmp_path, width, controls):
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    # This fixture exercises the Textual-owned backend and both of its
    # monitor renderers. The ordinary Rust prompt owns a different child
    # protocol (test_installed_native_sync_progress covers that path).
    import shutil
    import sys

    outside = tmp_path / "synthetic-sync"
    outside.mkdir(mode=0o700)
    path = outside / "archive.sqlite"
    with Store(path) as owner:
        owner.set_setting("notebook_id", "fixture-notebook")
        owner.ingest(conversation())
    replacement = outside / "replacement.sqlite"
    replacement.write_bytes(path.read_bytes())
    guard = outside / "guard"
    guard.mkdir()
    fixture = guard / "portable_fixture.py"
    fixture.write_text(
        """
import asyncio
import json
from pathlib import Path
from ai_memory._mem_backend import Backend
from ai_memory._mem_ui import JobDialog, Mem
root = Path(__file__).parent
Mem.poll_notebook = lambda self: None
Mem.poll_connection = lambda self: None
current_frame = JobDialog._current_sync_frame

def read_for_paint(self, job, width):
    frame = current_frame(self, job, width)
    if frame is not None:
        request = self._native_frame_request
        for index, step in enumerate(request["steps"]):
            phase = step["metrics"].get("phase")
            if phase:
                temporary = root / (phase + ".tmp")
                temporary.write_text(json.dumps(
                    {"request": request, "step": frame["steps"][index]},
                    ensure_ascii=False,
                ))
                temporary.replace(root / phase)
    return frame

JobDialog._current_sync_frame = read_for_paint

from ai_memory import rust_terminal_session
run_terminal = rust_terminal_session.run_owned_sync_terminal
async def trace_terminal(binary, suspend, snapshot):
    def checked_snapshot():
        request = snapshot()
        metrics = request["metrics"]
        if phase := metrics.get("phase"):
            target = root / ("owned-" + phase)
            temporary = target.with_suffix(".tmp")
            temporary.write_text(json.dumps(request))
            temporary.replace(target)
        return request
    result = await run_terminal(binary, suspend, checked_snapshot)
    if result == "stop" and (root / "swap-on-stop").exists():
        archive = root.parent / "archive.sqlite"
        (root.parent / "replacement.sqlite").replace(archive)
        (root / "swapped").touch()
    return result
rust_terminal_session.run_owned_sync_terminal = trace_terminal

attempt = 0

async def fake(self, operation, question="", *, on_progress=None):
    global attempt
    assert operation == "sync", "No real provider operation is allowed"
    attempt += 1
    common = {"tasks_total": 4, "segment_id": "SEG-001",
              "private": "FAKE_CONTEXT_MUST_NOT_ENTER_RENDERER",
              "planned_upload_bytes": 987654321}
    if attempt == 2:
        on_progress({**common, "phase": "upload", "tasks_processed": 0, "tasks_completed": 0,
                     "upload_bytes_acknowledged": 0, "upload_seconds": 0.0})
        (root / "retry").touch()
        try:
            while True:
                await asyncio.sleep(0.02)
        except asyncio.CancelledError:
            (root / "cancelled").touch()
            raise
    if attempt == 3:
        on_progress({**common, "phase": "upload", "tasks_processed": 0, "tasks_completed": 0})
        (root / "stale-job-running").touch()
        try:
            while not (root / "release-stale").exists():
                await asyncio.sleep(0.02)
        except asyncio.CancelledError:
            (root / "stale-job-cancelled").touch()
            raise
        (root / "stale-job-returned").touch()
        return {"completed": 0, "deferred": 1}
    assert attempt == 1
    for i, event in enumerate((
        {**common, "phase": "upload", "tasks_processed": 0, "tasks_completed": 0,
         "upload_bytes_acknowledged": 0, "upload_seconds": 0.0},
        {**common, "phase": "reconcile", "tasks_processed": 1, "tasks_completed": 0,
         "upload_bytes_acknowledged": 8192, "upload_seconds": 0.0},
        {**common, "phase": "readiness", "tasks_processed": 2, "tasks_completed": 1,
         "upload_bytes_acknowledged": 8192, "upload_seconds": 2.0},
    )):
        on_progress(event)
        while not (root / str(i)).exists():
            await asyncio.sleep(0.02)
    (root / "finished").touch()
    return {"completed": 1, "deferred": 1}

Backend.call = fake
""",
        encoding="utf-8",
    )
    # Use the actual installed launcher and a private trusted sibling which
    # imports the fixture explicitly; never depend on PYTHONPATH injection
    # into installed production handoffs or into a provider process.
    mem = outside / "mem"
    shutil.copy2(configured, mem)
    shim = outside / "mem-python"
    shim.write_text(
        f"#!{sys.executable}\n"
        "import os, runpy\n"
        "assert 'PYTHONPATH' not in os.environ and 'PYTHONHOME' not in os.environ\n"
        f"runpy.run_path({str(fixture)!r})\n"
        "from ai_memory.tui import compat_main\n"
        "raise SystemExit(compat_main())\n"
    )
    shim.chmod(0o700)
    master, tty = pty.openpty()
    before = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 34, width, 0, 0))
    try:
        proc = subprocess.Popen(
            [mem, "--textual", "--db", path],
            stdin=tty,
            stdout=tty,
            stderr=tty,
            cwd=outside,
            start_new_session=True,
            env={
                "PATH": os.defpath,
                "TERM": "xterm-256color",
                "HOME": str(outside),
                "XDG_CONFIG_HOME": str(outside / "config"),
            },
        )
        data = bytearray()

        def await_state(*, marker=None, evidence=None):
            deadline = time.monotonic() + 8
            while time.monotonic() < deadline:
                if (marker is None or marker in data) and (evidence is None or evidence.exists()):
                    return
                if not select.select([master], [], [], 0.05)[0]:
                    continue
                try:
                    chunk = os.read(master, 8192)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    break
                if not chunk:
                    break
                data.extend(chunk)
                assert len(data) < 4 * 1024 * 1024
            raise AssertionError((marker, evidence, bytes(data[-4096:]).decode(errors="replace")))

        try:
            await_state(marker=b"\x1b[?1049h")
            time.sleep(0.8)
            data.clear()
            call = b"/sync\r" if controls == "rust" else b"/sync textual\r"
            os.write(master, call)
            if controls == "rust":
                await_state(marker="[Зогсоох · Ctrl+X]".encode())
                assert b"\x1b[?1049l" in data
            import json

            for i, phase, needle in (
                (0, "upload", "Дууссан · 0/4"),
                (1, "reconcile", "Markdown · 8.0 KiB"),
                (2, "readiness", "Дууссан · 1/4"),
            ):
                evidence = guard / (("owned-" if controls == "rust" else "") + phase)
                await_state(marker=needle.encode(), evidence=evidence)
                raw = evidence.read_text()
                assert "planned_upload_bytes" not in raw and "FAKE_CONTEXT" not in raw
                assert "SEG-001" not in raw
                expected_phase = {
                    "upload": "Шинэ хувилбарыг илгээж байна",
                    "reconcile": "Одоо байгаа эхийг тулгаж байна",
                    "readiness": "Эх индексжихийг хүлээж байна",
                }[phase]
                if controls == "textual":
                    current = json.loads(raw)["step"]
                    assert current["phase"] == expected_phase
                    if i == 0:
                        assert "баталгаажуулалт" in current["metrics"][-1]
                    elif i == 1:
                        assert current["metrics"][-1] == "Markdown · 8.0 KiB"
                    else:
                        assert current["metrics"][-1] == "Markdown · 8.0 KiB · дундаж 4.0 KiB/с"
                else:
                    await_state(marker=expected_phase.encode())
                    assert json.loads(raw)["metrics"]["phase"] == phase
                if i == 2:
                    await_state(marker="дундаж 4.0 KiB/с".encode())
                    await_state(marker="индексжихийг".encode())
                    data.clear()
                    # Hiding the monitor must not stop/cancel the owner.
                    os.write(master, b"\x1b")
                    time.sleep(0.3)
                    assert not (guard / "finished").exists()
                    assert not (guard / "cancelled").exists()
                data.clear()
                (guard / str(i)).touch()
            await_state(evidence=guard / "finished")
            time.sleep(0.35)
            data.clear()
            os.write(master, call)
            await_state(marker="Дууссан · 0/4".encode(), evidence=guard / "retry")
            data.clear()
            if controls == "rust":
                os.write(master, b"\x1b[200~\x18\n\x1b[201~")
                await_state(marker="[Зогсоох · Ctrl+X]".encode())
                assert not (guard / "cancelled").exists()
            os.write(master, b"\x18")
            await_state(marker="Зогсоосон".encode(), evidence=guard / "cancelled")
            data.clear()
            os.write(master, b"\x1b")
            time.sleep(0.2)
            if controls == "rust":
                (guard / "swap-on-stop").touch()
                data.clear()
                os.write(master, call)
                await_state(
                    marker="[Зогсоох · Ctrl+X]".encode(), evidence=guard / "stale-job-running"
                )
                data.clear()
                os.write(master, b"\x18")
                await_state(marker=b"\x1b[?1049h", evidence=guard / "swapped")
                time.sleep(0.25)
                assert not (guard / "stale-job-cancelled").exists()
                (guard / "release-stale").touch()
                await_state(evidence=guard / "stale-job-returned")
                os.write(master, b"\x1b")
                time.sleep(0.2)
            os.write(master, b"\x03")
            await_state(marker=b"ctrl+c")
            os.write(master, b"\x03")
            await_state(marker=b"\x1b[?1049l")
            assert proc.wait(timeout=5) == 0
            assert termios.tcgetattr(tty) == before
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, 15)
                proc.wait(timeout=5)
    finally:
        os.close(tty)
        os.close(master)


@pytest.mark.parametrize("width", [54, 140])
def test_installed_mem_native_archive_search_edits_and_opens_real_chat(tmp_path, width):
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    mem = Path(configured)
    outside = tmp_path / "search"
    outside.mkdir(mode=0o700)
    archive = outside / "archive.sqlite"
    with Store(archive) as owner:
        owner.ingest(conversation(title="Unrelated fixture"))
        packet = conversation(
            platform="chatgpt", external_id="archive-search-strasse", title="Beta Straße"
        )
        packet["messages"][0]["text"] = "SELECTED_NATIVE_SEARCH_TRANSCRIPT"
        owner.ingest(packet)
    original = archive.read_bytes()
    master, tty = pty.openpty()
    before = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 32, width, 0, 0))
    try:
        proc = subprocess.Popen(
            [mem, "--db", archive],
            stdin=tty,
            stdout=tty,
            stderr=tty,
            cwd=outside,
            start_new_session=True,
            env={
                "PATH": os.defpath,
                "TERM": "xterm-256color",
                "HOME": str(outside),
                "XDG_CONFIG_HOME": str(outside / "config"),
            },
        )
        data = bytearray()

        def until(expected):
            deadline = time.monotonic() + 8
            while expected not in data and time.monotonic() < deadline:
                if not select.select([master], [], [], 0.05)[0]:
                    continue
                try:
                    chunk = os.read(master, 8192)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    break
                if not chunk:
                    break
                data.extend(chunk)
                assert len(data) < 4 * 1024 * 1024
            assert expected in data, bytes(data[-4096:]).decode(errors="replace")

        def key(raw, expected):
            data.clear()
            os.write(master, raw)
            until(expected)

        try:
            until(b"\x1b[?1049h")
            time.sleep(0.8)
            key(b"/archive STRASZ\r", b"\x1b[?1003h\x1b[?1006h")
            until("Үр дүн олдсонгүй".encode())
            data.clear()
            os.write(master, b"\r")  # No match: Enter must not leave the search.
            time.sleep(0.15)
            key(b"\x7f\x1b[200~SE\n\x1b[201~", "Beta Straße".encode())
            assert b"SELECTED_NATIVE_SEARCH_TRANSCRIPT" not in data
            assert b"Unrelated fixture" not in data
            key(b"\r", b"\x1b[?1006l\x1b[?1003l")
            until(b"SELECTED_NATIVE_SEARCH_TRANSCRIPT")
            if width < 100:
                os.write(master, b"\x1b")
                time.sleep(0.3)
            key(b"\x03", b"ctrl+c")
            key(b"\x03", b"\x1b[?1049l")
            assert proc.wait(timeout=5) == 0
            assert termios.tcgetattr(tty) == before
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, 15)
                proc.wait(timeout=5)
    finally:
        os.close(tty)
        os.close(master)
    assert archive.read_bytes() == original


def _enrollment_fixture(tmp_path, *, notebook=False):
    from ai_memory.archive_files import backup_archive

    folder = tmp_path / "isolated"
    folder.mkdir(mode=0o700)
    backup = folder / "archive.sqlite"
    with Store(tmp_path / "live.sqlite") as owner:
        packet = conversation(title="Enrolled isolated fixture")
        packet["messages"][0]["text"] = "NATIVE_ENROLLED_TRANSCRIPT"
        owner.ingest(packet)
        if notebook:
            owner.set_setting("notebook_id", "SYNTHETIC_ACCOUNT_BINDING")
        backup_archive(owner, backup)
    backup.chmod(0o400)
    folder.chmod(0o500)
    return backup


@pytest.mark.parametrize("width", [54, 100, 140])
def test_enrolled_archive_owns_ordinary_mem_without_textual(tmp_path, width):
    configured = os.environ.get("AI_MEMORY_NATIVE_ONLY_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_NATIVE_ONLY_MEM_BIN to native wheel mem without Textual")
    if os.geteuid() == 0:
        pytest.skip("Owner-enrolled terminal fixture uses unprivileged filesystem")
    mem = Path(configured)
    with mem.open("rb") as executable:
        elf = executable.read(4) == b"\x7fELF"
    shim = mem.with_name("mem-python")
    parked = mem.with_name("mem-python.ptystash")
    expected_executable = mem.resolve() if elf else None
    backup = _enrollment_fixture(tmp_path)
    original = backup.read_bytes()
    env = {
        "PATH": os.defpath,
        "TERM": "xterm-256color",
        "HOME": str(tmp_path),
        "XDG_STATE_HOME": str(tmp_path / "state"),
        "XDG_CONFIG_HOME": str(tmp_path / "config"),
    }

    def invoke(*args):
        return subprocess.run(
            [mem, *args], cwd=tmp_path, env=env, capture_output=True, text=True, timeout=6
        )

    def rejected_tty(*args):
        master, tty = pty.openpty()
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 34, width, 0, 0))
        try:
            result = subprocess.run(
                [mem, *args],
                cwd=tmp_path,
                env=env,
                stdin=tty,
                stdout=tty,
                stderr=tty,
                timeout=5,
            )
            assert result.returncode == 2
            assert b"install the 'tui' extra" in os.read(master, 4096)
        finally:
            os.close(master)
            os.close(tty)

    try:
        rejected_tty("--db", backup)
        adopted = invoke("--enroll-native-archive", "--db", backup)
        assert adopted.returncode == 0 and "Enrolled:" in adopted.stdout, adopted
        (receipt,) = (tmp_path / "state/ai-memory/native-archive-enrollment").glob("*.json")
        assert receipt.stat().st_mode & 0o777 == 0o600
        assert str(backup) not in receipt.read_text()
        rejected_tty("--textual", "--db", backup)
        if elf:
            help_reply = invoke("--help")
            shim_help = subprocess.run(
                [shim, "--help"], cwd=tmp_path, env=env, capture_output=True, text=True, timeout=6
            )
            assert (help_reply.returncode, help_reply.stdout, help_reply.stderr) == (
                shim_help.returncode,
                shim_help.stdout,
                shim_help.stderr,
            )
            assert shim.is_file() and not parked.exists()
            shim.rename(parked)

        master, tty = pty.openpty()
        before = termios.tcgetattr(tty)
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 34, width, 0, 0))
        try:
            proc = subprocess.Popen(
                [mem, f"--db={backup}"] if width == 100 else [mem, "--db", backup],
                stdin=tty,
                stdout=tty,
                stderr=tty,
                cwd=tmp_path,
                env=env,
                start_new_session=True,
            )
            data = bytearray()

            def until(needle):
                deadline = time.monotonic() + 6
                while needle not in data and time.monotonic() < deadline:
                    if not select.select([master], [], [], 0.05)[0]:
                        continue
                    data.extend(os.read(master, 8192))
                    assert len(data) < 512 * 1024
                assert needle in data, bytes(data[-4096:]).decode(errors="replace")

            def command(value, marker):
                data.clear()
                os.write(master, value + b"\n")
                until(marker)
                until(b"Type a key, then Enter.")

            try:
                until(b"Type a key, then Enter.")
                assert b"Enrolled isolated fixture" in data
                actual = Path(os.readlink(f"/proc/{proc.pid}/exe"))
                if expected_executable:
                    # The wheel's public executable owned the real session even
                    # with its only Python entry point removed.
                    assert actual == expected_executable and not shim.exists()
                else:
                    assert actual.name == "memory-rust-terminal"
                command(b"/help", b"Memory | archive help")
                assert b"/dashboard: local counts" in data
                command(b"/dashboard", b"Memory | local archive status")
                assert b"Chats: 1" in data and b"Messages: 1" in data
                assert b"NATIVE_ENROLLED_TRANSCRIPT" not in data
                command(b"/flow", b"Memory | local archive flow")
                assert b"Read-only snapshot" in data and b"[/sync]" not in data
                command(b"/status", b"Memory | offline connection status")
                assert b"Receiver: not checked" in data
                command(b"/setup", b"Unavailable command")
                command(b"", b"Enrolled isolated fixture")
                assert Path(os.readlink(f"/proc/{proc.pid}/exe")) == actual
                command(b"/codex", b"Enrolled isolated fixture")
                command(b"/archive isolated", b"Enrolled isolated fixture")
                command(b"", b"NATIVE_ENROLLED_TRANSCRIPT")
                command(b"/sync", b"Unavailable command")
                os.write(master, b"/quit\n")
                assert proc.wait(timeout=4) == 0
                assert termios.tcgetattr(tty) == before
            finally:
                if proc.poll() is None:
                    os.killpg(proc.pid, 15)
                    proc.wait(timeout=5)
        finally:
            os.close(master)
            os.close(tty)

        if parked.exists():
            parked.rename(shim)
        assert backup.read_bytes() == original
        assert list(backup.parent.iterdir()) == [backup]
        if elf:
            receipt.chmod(0o644)
            try:
                rejected_tty("--db", backup)
            finally:
                receipt.chmod(0o600)
            untouched = receipt.with_suffix(".original")
            receipt.rename(untouched)
            receipt.symlink_to(untouched)
            try:
                rejected_tty("--db", backup)
            finally:
                receipt.unlink()
                untouched.rename(receipt)
        # Changing inode metadata invalidates the exact opt-in receipt.
        backup.chmod(0o600)
        backup.chmod(0o400)
        rejected_tty("--db", backup)
        forgotten = invoke("--forget-native-archive", "--db", backup)
        assert forgotten.returncode == 0 and not receipt.exists()
    finally:
        if parked.exists():
            parked.rename(shim)
        backup.parent.chmod(0o700)


@pytest.mark.parametrize("condition", ["provider-bound", "not-isolated", "writable"])
def test_enrollment_rejects_unqualified_backups(tmp_path, condition):
    configured = os.environ.get("AI_MEMORY_NATIVE_ONLY_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_NATIVE_ONLY_MEM_BIN to native wheel mem")
    backup = _enrollment_fixture(tmp_path, notebook=condition == "provider-bound")
    if condition == "not-isolated":
        backup.parent.chmod(0o700)
        (backup.parent / "neighbor.txt").write_text("fixture")
        backup.parent.chmod(0o500)
    elif condition == "writable":
        backup.chmod(0o600)
    try:
        result = subprocess.run(
            [configured, "--enroll-native-archive", "--db", backup],
            cwd=tmp_path,
            env={"HOME": str(tmp_path), "XDG_STATE_HOME": str(tmp_path / "state")},
            capture_output=True,
            text=True,
            timeout=6,
        )
        assert result.returncode == 1
        assert "isolated read-only backup" in result.stderr
        assert "SYNTHETIC_ACCOUNT_BINDING" not in result.stderr
        assert not (tmp_path / "state").exists()
    finally:
        backup.parent.chmod(0o700)


def test_installed_isolated_reader_refuses_unverified_peer_before_input(tmp_path):
    configured = os.environ.get("AI_MEMORY_NATIVE_ONLY_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_NATIVE_ONLY_MEM_BIN to native wheel mem")
    # Linux sockaddr_un is short even when pytest's basetemp is not.
    short_fixture = tempfile.TemporaryDirectory(prefix="mem-peer-", dir="/tmp")
    endpoint = Path(short_fixture.name) / "unauthenticated.sock"
    endpoint.write_bytes(b"not a service socket")
    master, tty = pty.openpty()
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 34, 54, 0, 0))
    try:
        result = subprocess.run(
            [
                configured,
                "--isolated-socket",
                endpoint,
                "--isolated-service-uid",
                str(23001 if os.geteuid() != 23001 else 23002),
                "--isolated-archive-id",
                "a" * 32,
                "--chat-id",
                "CX-0123456789ABCDEF",
            ],
            stdin=tty,
            stdout=tty,
            stderr=tty,
            cwd=tmp_path,
            env={"PATH": os.defpath, "TERM": "xterm-256color", "HOME": str(tmp_path)},
            timeout=5,
        )
        assert result.returncode == 1
        observed = os.read(master, 4096)
        assert b"isolated_writer_unverified" in observed
        assert b"Memory | isolated archive" not in observed
        assert not list(tmp_path.iterdir())
        assert endpoint.read_bytes() == b"not a service socket"
        assert endpoint.read_bytes() == b"not a service socket"
    finally:
        os.close(tty)
        short_fixture.cleanup()
        os.close(master)


def test_installed_isolated_enrollment_invalid_scope_has_explicit_escape(tmp_path):
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    env = {
        "PATH": os.defpath,
        "HOME": str(tmp_path),
        "XDG_STATE_HOME": str(tmp_path / "state"),
        "TERM": "xterm-256color",
    }
    directory = tmp_path / "state" / "ai-memory" / "isolated-reader-enrollment"
    directory.mkdir(mode=0o700, parents=True)
    receipt = directory / "scope.json"
    receipt.write_text('{"version":1,"version":1,"scope":[]}', encoding="utf-8")
    receipt.chmod(0o600)

    def run(*args):
        return subprocess.run(
            [configured, *args],
            env=env,
            cwd=tmp_path,
            capture_output=True,
            text=True,
            timeout=7,
        )

    result = run()
    assert result.returncode == 1
    assert "enrollment is invalid" in result.stderr
    assert "Traceback" not in result.stderr
    assert not (tmp_path / ".local" / "share").exists()
    bypass = run("--textual", "--help")
    assert bypass.returncode == 0 and "AI Memory terminal client" in bypass.stdout
    assert "enrollment is invalid" not in bypass.stderr
    assert run("--forget-isolated-reader").returncode == 0
    assert not receipt.exists()


@pytest.mark.parametrize("width", [54, 100, 140])
def test_installed_local_flow_owns_navigation_and_hands_off_only_selected_action(tmp_path, width):
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    path = tmp_path / "archive.sqlite"
    with Store(path) as owner:
        packet = conversation(title="Synthetic offline route")
        owner.ingest(packet)
    original = path.read_bytes()
    guard = tmp_path / "guard"
    guard.mkdir()
    (guard / "sitecustomize.py").write_text(
        """
from pathlib import Path
from ai_memory._mem_backend import Backend
from ai_memory._mem_ui import Mem
Mem.poll_notebook = lambda self: None
Mem.poll_connection = lambda self: None
old = Mem.run_cmd
def traced(self, name, args=""):
    if name in ("connect", "sync", "chats"):
        Path(__file__).with_name(name).touch()
    return old(self, name, args)
Mem.run_cmd = traced
async def forbidden(*args, **kwargs):
    Path(__file__).with_name("provider-called").touch()
    raise AssertionError("Provider operation must not occur in offline workflow fixture")
Backend.call = forbidden
""",
        encoding="utf-8",
    )
    master, tty = pty.openpty()
    initial = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 34, width, 0, 0))
    try:
        proc = subprocess.Popen(
            [configured, "--db", path],
            stdin=tty,
            stdout=tty,
            stderr=tty,
            cwd=tmp_path,
            start_new_session=True,
            env={
                "HOME": str(tmp_path),
                "TERM": "xterm-256color",
                "PATH": os.defpath,
                "PYTHONPATH": str(guard),
                "XDG_CONFIG_HOME": str(tmp_path / "config"),
            },
        )
        data = bytearray()

        def until(needle):
            timeout = time.monotonic() + 8
            while needle not in data and time.monotonic() < timeout:
                if select.select([master], [], [], 0.05)[0]:
                    data.extend(os.read(master, 8192))
                assert len(data) < 1024 * 1024
            assert needle in data, (needle, bytes(data[-4096:]))

        def key(value, needle):
            data.clear()
            os.write(master, value)
            until(needle)

        try:
            until(b"\x1b[?1049h")
            time.sleep(0.9)
            key(b"/flow\r", "Ажлын урсгал  [Esc]".encode())
            until("0/1 чат нийтлэгдсэн".encode())
            # Pasted newline is inert and must not choose the initially focused Connect.
            key(b"\x1b[200~\n\r\x1b[201~", b"Tab/Enter")
            assert not (guard / "connect").exists()
            key(b"\t", ("\x1b[7m  [Чатууд]").encode())
            key(b"\x1b[Z", ("\x1b[7m  [Холболт]").encode())
            key(b"\t", ("\x1b[7m  [Чатууд]").encode())
            key(b"\r", b"Synthetic offline route")
            assert (guard / "chats").exists()
            assert not (guard / "connect").exists()
            assert not (guard / "sync").exists()
            key(b"\x1b", b"\x1b[?1049h")
            time.sleep(0.3)
            key(b"/status\r", "Холболт  [Esc]".encode())
            until(b"Brave")
            key(b"\t", ("\x1b[7m  [Бэлэн notebook]").encode())
            key(b"\r\r", "Notebook-ийн линк эсвэл ID".encode())
            os.write(master, b"\x1b")
            time.sleep(0.3)
            key(b"/connect\r", "Холболт  [Esc]".encode())
            key(b"\r\r", "Notebook-ийн нэр".encode())
            time.sleep(0.3)
            assert not (guard / "provider-called").exists()
            os.write(master, b"\x1b")
            time.sleep(0.3)
            key(b"/connect\r", "Холболт  [Esc]".encode())
            key(b"\x1b", b"\x1b[?1049h")
            time.sleep(0.3)
            key(b"/connect textual\r", "Холболт".encode())
            assert "Холболт  [Esc]".encode() not in data and b"\x1b[?1049l" not in data
            os.write(master, b"\x1b")
            time.sleep(0.3)
            key(b"/flow\r", "Ажлын урсгал  [Esc]".encode())
            key(b"\x1b", b"\x1b[?1049h")
            time.sleep(0.3)
            key(b"/flow\r", "Ажлын урсгал  [Esc]".encode())
            (guard / "chats").unlink()
            os.utime(path, None)  # Exact archive stamp no longer matches, bytes remain intact.
            key(b"\t", ("\x1b[7m  [Чатууд]").encode())
            key(b"\r", "Архив өөрчлөгдсөн".encode())
            assert not (guard / "chats").exists()
            time.sleep(0.3)
            key(b"/flow textual\r", "Ажлын урсгал".encode())
            assert "Ажлын урсгал  [Esc]".encode() not in data
            assert b"\x1b[?1049l" not in data
            os.write(master, b"\x1b")
            time.sleep(0.3)
            key(b"\x03", b"ctrl+c")
            key(b"\x03", b"\x1b[?1049l")
            assert proc.wait(timeout=5) == 0
            assert termios.tcgetattr(tty) == initial
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, 15)
                proc.wait(timeout=5)
    finally:
        os.close(tty)
        os.close(master)
    assert path.read_bytes() == original


@pytest.mark.parametrize("width", [54, 100, 140])
def test_native_writable_local_browse_uses_committed_reads_and_fixed_help_return(tmp_path, width):
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    mem = Path(configured)
    with mem.open("rb") as executable:
        if executable.read(4) != b"\x7fELF" or os.geteuid() == 0:
            pytest.skip("Requires native Linux mem as an unprivileged archive owner")
    private = tmp_path / "private"
    private.mkdir(mode=0o700)
    path = private / "archive.sqlite"
    env = {"TERM": "xterm-256color", "PATH": os.defpath, "HOME": str(tmp_path)}
    packet = conversation(title="Native writable committed fixture")
    packet["messages"][0]["text"] = "COMMITTED_WRITABLE_FIXTURE_BODY"
    with Store(path) as writer:
        writer.ingest(packet)
        original_instance = writer.archive_instance_id()
        wal = path.with_suffix(".sqlite-wal")
        before = (path.read_bytes(), wal.read_bytes())
        master, tty = pty.openpty()
        attrs = termios.tcgetattr(tty)
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 35, width, 0, 0))
        try:
            proc = subprocess.Popen(
                [mem, "--local-browse", "--db", path],
                env=env,
                cwd=tmp_path,
                stdin=tty,
                stdout=tty,
                stderr=tty,
                start_new_session=True,
            )
            data = bytearray()

            def until(needle):
                end = time.monotonic() + 8
                while needle not in data and time.monotonic() < end:
                    if select.select([master], [], [], 0.05)[0]:
                        data.extend(os.read(master, 8192))
                    assert len(data) < 1024 * 1024
                assert needle in data, (needle, bytes(data[-4096:]))

            def command(value, expected, *, prompt=True):
                data.clear()
                os.write(master, value + b"\n")
                until(expected)
                if prompt:
                    until(b"Type a key, then Enter.")

            try:
                until(b"Type a key, then Enter.")
                until(b"\x1b[?2004h")
                assert b"Native writable committed fixture" in data
                assert Path(os.readlink(f"/proc/{proc.pid}/exe")) == mem.resolve()
                command(b"", b"COMMITTED_WRITABLE_FIXTURE_BODY")
                data.clear()
                os.write(master, b"\x1b[200~/dashboard\n/quit\n/sync\x1b[201~")
                until(b"> /dashboard")  # Rust echoes only the first pasted line.
                time.sleep(0.15)
                assert b"private committed-read view (no writes)" not in data
                assert proc.poll() is None
                command(b"", b"private committed-read view (no writes)")
                assert b"Messages: 1" in data
                command(
                    "/dashboarЖ".encode() + b"\x7fd", b"private committed-read view (no writes)"
                )
                command(b"/sync", b"Unavailable command")
                command(b"/help textual extra", b"Memory | archive help")
                assert b"\x1b[?1049h" not in data
                assert (path.read_bytes(), wal.read_bytes()) == before
                command(b"/help textual", b"\x1b[?1049h", prompt=False)
                until("Тусламж".encode())
                # Do not retain the SQLite read transaction while the portable
                # screen owns input; even a complete checkpoint can finish.
                assert (
                    writer.connection.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0] == 0
                )
                data.clear()
                os.write(master, b"\x1b")
                until(b"Type a key, then Enter.")
                assert Path(os.readlink(f"/proc/{proc.pid}/exe")) == mem.resolve()
                command(b"/archive", b"Native writable committed fixture")
                command(b"/help textual", b"\x1b[?1049h", prompt=False)
                until("Тусламж".encode())
                replacement = "a" * 32 if original_instance != "a" * 32 else "b" * 32
                writer.set_setting("archive_instance_id", replacement)
                data.clear()
                os.write(master, b"\x1b")
                until(b"local_browse_archive_changed")
                assert proc.wait(timeout=5) != 0
                assert b"Type a key, then Enter." not in data
                assert termios.tcgetattr(tty) == attrs
                assert writer.get_setting("archive_instance_id") == replacement

                data.clear()
                proc = subprocess.Popen(
                    [mem, "--local-browse", "--db", path],
                    env=env,
                    cwd=tmp_path,
                    stdin=tty,
                    stdout=tty,
                    stderr=tty,
                    start_new_session=True,
                )
                until(b"\x1b[?2004h")
                data.clear()
                os.write(master, b"\x04")
                until(b"\x1b[?2004l")
                assert proc.wait(timeout=5) == 0
                assert termios.tcgetattr(tty) == attrs
            finally:
                if proc.poll() is None:
                    os.killpg(proc.pid, 15)
                    proc.wait(timeout=5)
        finally:
            os.close(master)
            os.close(tty)


def test_native_writable_local_browse_refuses_provider_binding(tmp_path):
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    mem = Path(configured)
    with mem.open("rb") as executable:
        if executable.read(4) != b"\x7fELF" or os.geteuid() == 0:
            pytest.skip("Requires native Linux mem as an unprivileged archive owner")
    path = tmp_path / "archive.sqlite"
    with Store(path) as writer:
        writer.ingest(conversation(title="DO_NOT_DISCLOSE_BOUND_FIXTURE"))
        writer.archive_instance_id()
        writer.set_setting("notebook_id", "SYNTHETIC_BINDING")
        db = path.read_bytes()
        wal_path = path.with_suffix(".sqlite-wal")
        wal = wal_path.read_bytes()
        master, tty = pty.openpty()
        try:
            proc = subprocess.run(
                [mem, "--local-browse", f"--db={path}"],
                cwd=tmp_path,
                env={"TERM": "xterm-256color", "PATH": os.defpath, "HOME": str(tmp_path)},
                stdin=tty,
                stdout=tty,
                stderr=tty,
                timeout=5,
            )
            assert proc.returncode == 1
            output = os.read(master, 4096)
            assert b"archive_not_eligible_for_native_enrollment" in output
            assert b"DO_NOT_DISCLOSE_BOUND_FIXTURE" not in output
            assert b"Type a key" not in output
            assert path.read_bytes() == db and wal_path.read_bytes() == wal
        finally:
            os.close(master)
            os.close(tty)


@pytest.mark.parametrize("width", [54, 100, 140])
def test_installed_citation_picker_and_passage_restore_exact_archived_message(tmp_path, width):
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    from ai_memory.segments import SegmentBuilder

    path = tmp_path / "archive.sqlite"
    with Store(path) as writer:
        packet = conversation(title="Citation fixture")
        second = dict(packet["messages"][0], native_id="m2", sequence=2, role="assistant")
        second["text"] = "EXACT_LINKED_CITATION_BODY"
        packet["messages"].append(second)
        cid = writer.ingest(packet)
        builder = SegmentBuilder(writer)
        segment = builder.build()[0]["id"]
        (revision,) = writer.connection.execute(
            "SELECT revision FROM segments WHERE id=?", (segment,)
        ).fetchone()
        source = "SYNTHETIC_PRIVATE_CITATION_SOURCE"
        writer.connection.execute(
            "INSERT INTO source_map VALUES(?,?,?)", (segment, source, revision)
        )
        writer.save_outbound(segment, revision, builder.render_outbound(segment))
        writer.attest_source(source, segment, revision)
        writer.connection.commit()
        message = writer.get_conversation(cid)["messages"][1]["id"]
    original = path.read_bytes()
    guard = tmp_path / "guard"
    guard.mkdir()
    (guard / "sitecustomize.py").write_text(
        f"""
from ai_memory._mem_backend import Backend, Citation
from ai_memory._mem_ui import Mem
Mem.poll_notebook = lambda self: None
Mem.poll_connection = lambda self: None
async def forbidden(*args, **kwargs):
    raise AssertionError("Citation controls must not invoke any provider")
Backend.call = forbidden
Mem.ask_citations = lambda self: [
    Citation("Cached old excerpt", "PRIVATE_STALE_SOURCE", 1, stale=True,
             passage="CACHED_CITATION_START\\n" + "middle line\\n" * 40 + "CACHED_CITATION_END"),
    Citation("Live message number two", {source!r}, {revision},
             chat_id={cid!r}, message_id={message!r}, number=2),
] if self.route == "home" else []
""",
        encoding="utf-8",
    )
    master, tty = pty.openpty()
    attrs = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 34, width, 0, 0))
    try:
        proc = subprocess.Popen(
            [configured, "--db", path],
            stdin=tty,
            stdout=tty,
            stderr=tty,
            cwd=tmp_path,
            start_new_session=True,
            env={
                "HOME": str(tmp_path),
                "TERM": "xterm-256color",
                "PATH": os.defpath,
                "PYTHONPATH": str(guard),
                "XDG_CONFIG_HOME": str(tmp_path / "config"),
            },
        )
        data = bytearray()

        def until(needle):
            deadline = time.monotonic() + 8
            while needle not in data and time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    data.extend(os.read(master, 8192))
                assert len(data) < 1024 * 1024
            assert needle in data, (needle, bytes(data[-4096:]))

        def key(value, needle):
            data.clear()
            os.write(master, value)
            until(needle)

        picker = "Enter: ишлэл нээх".encode()
        try:
            until(b"\x1b[?1049h")
            time.sleep(0.7)
            key(b"\x0f", picker)
            until(b"Cached old excerpt")
            assert b"PRIVATE_STALE_SOURCE" not in data and b"CACHED_CITATION_START" not in data
            key(b"cached", "Ишлэл хайх: cached".encode())
            key(b"\r", "Хуучин эхээс ишилсэн хэсэг  [Esc/q]".encode())
            until(b"CACHED_CITATION_START")
            assert b"EXACT_LINKED_CITATION_BODY" not in data
            key(b"\x1b[F", b"CACHED_CITATION_END")
            key(b"\x1b[H", b"CACHED_CITATION_START")
            key(b"\r", b"\x1b[?1049h")
            time.sleep(0.25)
            key(b"/sources\r", picker)
            os.utime(path, None)
            key(b"\r", "Архив эсвэл ишлэл өөрчлөгдсөн".encode())
            assert b"CACHED_CITATION_START" not in data
            time.sleep(0.3)
            key(b"/sources textual\r", "Мессежийн ишлэлүүд".encode())
            assert picker not in data and b"\x1b[?1049l" not in data
            os.write(master, b"\x1b")
            time.sleep(0.3)
            key(b"/sources\r", picker)
            key(b"number", b"Live message number two")
            key(b"\r", b"EXACT_LINKED_CITATION_BODY")
            until("ИШЛЭЛ".encode())
            assert b"#0002" in data
            if width < 100:
                os.write(master, b"\x1b")
                time.sleep(0.25)
            key(b"\x03", b"ctrl+c")
            key(b"\x03", b"\x1b[?1049l")
            assert proc.wait(timeout=5) == 0
            assert termios.tcgetattr(tty) == attrs
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, 15)
                proc.wait(timeout=5)
    finally:
        os.close(tty)
        os.close(master)
    assert path.read_bytes() == original


def test_installed_native_mem_does_not_admit_scope_via_missing_or_relative_home(tmp_path):
    configured = os.environ.get("AI_MEMORY_NATIVE_ONLY_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_NATIVE_ONLY_MEM_BIN to wheel-installed mem without Textual")
    mem = Path(configured)
    with mem.open("rb") as executable:
        if executable.read(4) != b"\x7fELF":
            pytest.skip("Requires native Linux mem")
    env = {"TERM": "xterm-256color", "PATH": os.defpath}

    def run(environment):
        return subprocess.run(
            [mem], env=environment, cwd=tmp_path, capture_output=True, text=True, timeout=6
        )

    absent = run(env)
    assert absent.returncode == 2 and "install the 'tui' extra" in absent.stderr
    for relative in ({"HOME": "relative"}, {"XDG_STATE_HOME": "relative", "HOME": str(tmp_path)}):
        rejected = run(env | relative)
        assert rejected.returncode == 1 and "enrollment is unreadable" in rejected.stderr
    assert not list(tmp_path.iterdir())


@pytest.mark.parametrize("width", [54, 100, 140])
def test_installed_configured_connection_rust_live_view_and_guarded_action(tmp_path, width):
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    path = tmp_path / "archive.sqlite"
    with Store(path) as writer:
        writer.set_setting("notebook_id", "fixture-notebook")
        writer.ingest(conversation())
    original = path.read_bytes()
    guard = tmp_path / "guard"
    guard.mkdir()
    (guard / "sitecustomize.py").write_text(
        """
from pathlib import Path
from ai_memory import rust_terminal_session as terminal
from ai_memory._mem_backend import Backend
from ai_memory._mem_ui import Job, Mem
root = Path(__file__).parent
Mem.poll_notebook = lambda self: None
Mem.poll_connection = lambda self: None
# Keep this installed UI test's synthetic status under its fixture owner. The
# archive itself stays immutable; the fixture below supplies every live update.
Mem.poll_archive = lambda self: None
load = Mem.load_initial_status
app = None
async def synthetic_load(self):
    global app
    await load(self)
    app = self
    self.notebook_status = {"id": "fixture-notebook", "connected": True,
                            "checked_at": "2026-12-06T10:00:00+00:00",
                            "account": "fixture@example.test", "title": "Cached notebook A"}
    def refresh_fixture():
        if (root / "update").exists() and not (root / "stale").exists():
            self.notebook_status["title"] = "Cached notebook B"
        if (root / "docs-mode").exists() and not (root / "stale").exists():
            self.archive_status["google_docs"] = {"documents": 9, "indexed_parts": 2}
        if (root / "active").exists() and self.job is None:
            self.job = Job("Fixture busy", kind="sync")
    self.set_interval(0.05, refresh_fixture)
    (root / "status-ready").touch()
Mem.load_initial_status = synthetic_load
run = terminal.run_configured_connection_terminal
async def tracked(binary, suspend, snapshot, **options):
    result = await run(binary, suspend, snapshot, **options)
    if isinstance(result, tuple) and (root / "stale").exists():
        if options.get("flow"):
            app.archive_status["google_docs"] = {"documents": 9, "indexed_parts": 3}
        else:
            app.notebook_status["title"] = "Changed before handoff"
    return result
terminal.run_configured_connection_terminal = tracked
old_action = Mem._connection_action
def traced_action(self, action):
    if action:
        with (root / "actions").open("a") as receipt:
            receipt.write(action + "\\n")
    return old_action(self, action)
Mem._connection_action = traced_action
def traced_sync(self, args=""):
    with (root / "sync-actions").open("a") as receipt:
        receipt.write("sync\\n")
    self.toast("Fixture sync handoff")
Mem.cmd_sync = traced_sync
async def forbidden(*args, **kwargs):
    (root / "provider-must-not-run").touch()
    raise AssertionError("No provider operation in this cached status fixture")
Backend.call = forbidden
""",
        encoding="utf-8",
    )
    master, tty = pty.openpty()
    attrs = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 34, width, 0, 0))
    try:
        proc = subprocess.Popen(
            [configured, "--db", path],
            stdin=tty,
            stdout=tty,
            stderr=tty,
            cwd=tmp_path,
            start_new_session=True,
            env={
                "HOME": str(tmp_path),
                "PATH": os.defpath,
                "TERM": "xterm-256color",
                "PYTHONPATH": str(guard),
                "XDG_CONFIG_HOME": str(tmp_path / "config"),
            },
        )
        data = bytearray()

        def until(needle):
            deadline = time.monotonic() + 8
            while needle not in data and time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    data.extend(os.read(master, 8192))
                assert len(data) < 1024 * 1024
            assert needle in data, (needle, bytes(data[-4096:]).decode("utf-8", "replace"))

        def key(value, needle):
            data.clear()
            os.write(master, value)
            until(needle)

        native_header = "Холболт · NotebookLM  [Esc]".encode()
        try:
            until(b"\x1b[?1049h")
            ready_deadline = time.monotonic() + 5
            while not (guard / "status-ready").exists() and time.monotonic() < ready_deadline:
                time.sleep(0.02)
            assert (guard / "status-ready").exists()
            key(b"/status\r", native_header)
            until(b"Cached notebook A")
            until(b"fixture@example.test")
            for height in (12, 34):
                data.clear()
                fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))
                until(f"\x1b[{height};1H".encode())
            data.clear()
            (guard / "update").touch()
            until(b"Cached notebook B")  # Existing owner timers ran while Rust held the TTY.
            key(b"\x1b[Z", "\x1b[7m[Урсгал]".encode())
            key(b"\r", "Ажлын урсгал · NotebookLM  [Esc]".encode())
            until(b"NotebookLM sync")
            assert not (guard / "sync-actions").exists()
            (guard / "docs-mode").touch()
            data.clear()
            until("2/9 Docs индексжсэн".encode())
            key(b"\x1b[Z", b"\x1b[7m[/sync]")
            (guard / "stale").touch()
            key(b"\r", "төлөв өөрчлөгдсөн".encode())
            assert not (guard / "sync-actions").exists()
            (guard / "stale").unlink()
            time.sleep(0.25)
            key(b"/flow\r", "Ажлын урсгал · NotebookLM  [Esc]".encode())
            until("2/9 Docs индексжсэн".encode())
            key(b"\x1b[Z", b"\x1b[7m[/sync]")
            os.write(master, b"\x1b[200~\r\x1b[201~")
            time.sleep(0.1)
            assert not (guard / "sync-actions").exists()
            key(b"\r", b"Fixture sync handoff")
            assert (guard / "sync-actions").read_text() == "sync\n"
            assert (guard / "actions").read_text() == "flow\n"
            time.sleep(0.25)
            key(b"/connect\r", native_header)
            until(b"Cached notebook B")
            (guard / "stale").touch()
            key(b"\r", "Холболтын төлөв өөрчлөгдсөн".encode())
            assert (guard / "actions").read_text() == "flow\n"
            (guard / "update").unlink()
            (guard / "stale").unlink()
            time.sleep(0.25)
            key(b"/connect\r", native_header)
            until(b"Changed before handoff")
            key(b"\r\r", "Google-д Brave-ээр нэвтрэх".encode())
            assert (guard / "actions").read_text() == "flow\nlogin\n"
            time.sleep(0.25)
            assert not (guard / "provider-must-not-run").exists()
            os.write(master, b"\x1b")
            time.sleep(0.25)
            (guard / "active").touch()
            time.sleep(0.2)
            key(b"/status\r", b"Changed before handoff")
            assert native_header not in data and b"\x1b[?1049l" not in data
            os.write(master, b"\x1b")
            time.sleep(0.25)
            key(b"/flow\r", "Ажлын урсгал".encode())
            assert b"\x1b[?1049l" not in data
            os.write(master, b"\x1b")
            time.sleep(0.25)
            key(b"\x03", b"ctrl+c")
            key(b"\x03", b"\x1b[?1049l")
            assert proc.wait(timeout=5) == 0
            assert termios.tcgetattr(tty) == attrs
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, 15)
                proc.wait(timeout=5)
    finally:
        os.close(tty)
        os.close(master)
    assert path.read_bytes() == original


@pytest.mark.parametrize("width", [54, 100, 140])
def test_installed_default_writable_prompt_matches_explicit_compatibility(tmp_path, width):
    """The installed default cannot lose writable input on an unadmitted archive."""
    configured = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not configured:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    guard = tmp_path / "guard"
    guard.mkdir()
    (guard / "sitecustomize.py").write_text(
        r"""
import json
import os
from pathlib import Path
from ai_memory._mem_backend import Backend
from ai_memory._mem_ui import Mem

trace = Path(os.environ["FIXTURE_PROMPT_TRACE"])
def record(*event):
    with trace.open("a", encoding="utf-8") as out:
        out.write(json.dumps(event, ensure_ascii=False) + "\n")
load = Mem.load_initial_status
async def ready(self):
    await load(self)
    record("ready")
Mem.load_initial_status = ready
Mem.poll_notebook = lambda self: None
Mem.poll_connection = lambda self: None
Mem.poll_auto_sync = lambda self: None
command = Mem.run_cmd
def routed(self, name, args=""):
    record("command", name, args)
    return command(self, name, args)
Mem.run_cmd = routed
def ask(self, text):
    record("question", text)
    self.toast("SYNTHETIC_QUESTION_RECEIPT")
Mem.ask = ask
async def forbidden(*args, **kwargs):
    record("network-forbidden")
    raise AssertionError("No provider work in prompt parity fixture")
Backend.call = forbidden
""",
        encoding="utf-8",
    )
    from json import loads

    def run_variant(variant, options):
        root = tmp_path / variant
        root.mkdir()
        path = root / "archive.sqlite"
        trace = root / "prompt.jsonl"
        with Store(path) as store:
            store.ingest(conversation())
        original = path.read_bytes()
        master, slave = pty.openpty()
        initial = termios.tcgetattr(slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 34, width, 0, 0))
        proc = subprocess.Popen(
            [configured, *options, "--db", path],
            stdin=slave,
            stdout=slave,
            stderr=slave,
            start_new_session=True,
            cwd=root,
            env={
                "TERM": "xterm-256color",
                "HOME": str(root),
                "PATH": os.defpath,
                "PYTHONPATH": str(guard),
                "FIXTURE_PROMPT_TRACE": str(trace),
            },
        )
        output = bytearray()
        try:

            def observed():
                return (
                    [loads(line) for line in trace.read_text().splitlines()]
                    if trace.exists()
                    else []
                )

            def drain():
                if select.select([master], [], [], 0.03)[0]:
                    output.extend(os.read(master, 8192))
                assert len(output) < 1024 * 1024

            def wait_for(predicate):
                end = time.monotonic() + 8
                while not predicate() and time.monotonic() < end:
                    drain()
                assert predicate(), (observed(), bytes(output[-2048:]).decode("utf-8", "replace"))

            wait_for(lambda: ["ready"] in observed())
            # Ctrl+D is Delete Right in the ordinary writable UI, not EOF.
            os.write(master, "МонголX".encode() + b"\x1b[D\x04\r")
            wait_for(lambda: ["question", "Монгол"] in observed())
            os.write(master, b"\x1b[200~Fixture question\n/sync\n/exit\x1b[201~")
            end = time.monotonic() + 0.25
            while time.monotonic() < end:
                drain()
            assert len(observed()) == 2 and proc.poll() is None
            os.write(master, b"\r")
            wait_for(lambda: ["question", "Fixture question"] in observed())
            # Up/Enter replays the existing Textual history, not the pasted suffix.
            os.write(master, b"\x1b[A\r")
            wait_for(lambda: observed().count(["question", "Fixture question"]) == 2)
            os.write(master, b"/NOT_A_COMMAND  exact arg  \r")
            wait_for(lambda: ["command", "NOT_A_COMMAND", "exact arg"] in observed())
            os.write(master, b"/dashboard\r")
            wait_for(lambda: "Архивын төлөв".encode() in output)
            wait_for(lambda: ["command", "dashboard", ""] in observed())
            os.write(master, b"/exit\r")
            wait_for(lambda: proc.poll() is not None)
            assert proc.returncode == 0
            assert termios.tcgetattr(slave) == initial
            assert path.read_bytes() == original
            return observed()
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, 15)
                proc.wait(timeout=5)
            os.close(master)
            os.close(slave)

    assert (
        run_variant("default", [])
        == run_variant("portable", ["--textual"])
        == [
            ["ready"],
            ["question", "Монгол"],
            ["question", "Fixture question"],
            ["question", "Fixture question"],
            ["command", "NOT_A_COMMAND", "exact arg"],
            ["command", "dashboard", ""],
            ["command", "exit", ""],
        ]
    )


@pytest.mark.parametrize("width", [54, 100, 140])
def test_installed_native_prompt_pilot_heads_writable_owner_and_typed_effect(tmp_path, width):
    import json

    executable = os.environ.get("AI_MEMORY_INSTALLED_MEM_BIN")
    if not executable:
        pytest.skip("Set AI_MEMORY_INSTALLED_MEM_BIN to wheel-installed mem")
    mem = Path(executable)
    with mem.open("rb") as binary:
        elf = binary.read(4) == b"\x7fELF"
    if os.geteuid() == 0 or not elf:
        pytest.skip("Native writable admission requires an unprivileged installed mem ELF")
    archive_dir = tmp_path / "archive"
    archive_dir.mkdir(mode=0o700)
    path = archive_dir / "archive.sqlite"
    env = {"TERM": "xterm-256color", "HOME": str(tmp_path), "PATH": os.defpath}
    packet = conversation(title="Synthetic pilot archive")
    with Store(path) as writer:
        writer.ingest(packet)
        instance = writer.archive_instance_id()
        before = writer.connection.execute("SELECT key,value FROM settings ORDER BY key").fetchall()
        original_messages = writer.connection.execute("SELECT * FROM messages").fetchall()

        # Direct worker negative test: even a structurally valid packet for
        # this inode cannot authorize a different archive instance.
        info = path.stat()
        wrong = "a" * 32 if instance != "a" * 32 else "b" * 32
        request = {
            "version": 1,
            "action": "auto_off",
            "request": 42,
            "path": str(path),
            "ino": info.st_ino,
            "dev": info.st_dev,
            "instance": wrong,
        }
        replied = subprocess.run(
            [mem.with_name("mem-python"), "--native-prompt-effect"],
            input=json.dumps(request).encode(),
            capture_output=True,
            env=env,
            check=True,
            timeout=6,
        )
        assert json.loads(replied.stdout) == {"version": 1, "request": 42, "applied": False}
        assert writer.get_setting("tui_auto_sync") is None

        master, tty = pty.openpty()
        initial = termios.tcgetattr(tty)
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
        received = bytearray()
        try:
            proc = subprocess.Popen(
                [mem, "--native-prompt-pilot", "--db", path],
                env=env,
                cwd=tmp_path,
                stdin=tty,
                stdout=tty,
                stderr=tty,
                start_new_session=True,
            )

            def until(needle):
                stop = time.monotonic() + 8
                while needle not in received and time.monotonic() < stop:
                    if select.select([master], [], [], 0.05)[0]:
                        received.extend(os.read(master, 8192))
                    assert len(received) < 2 * 1024 * 1024
                assert needle in received, bytes(received[-1024:])

            def key(raw, needle):
                received.clear()
                os.write(master, raw)
                until(needle)

            try:
                until(b"Memory | native prompt pilot")
                assert Path(os.readlink(f"/proc/{proc.pid}/exe")) == mem.resolve()
                key("/dashboarЖ".encode() + b"\x1b[D\x04d\r", "Архивын төлөв".encode())
                until(b"Messages: 1")
                key(b"\x1b[A", b"> /dashboard")
                key(b"\r", b"Messages: 1")
                key(b"/NOT_A_COMMAND  ignored\r", "Тодорхойгүй команд: /NOT_A_COMMAND".encode())
                key(b"/auto off now\r", b"/auto, /auto on, /auto off")
                key(b"/auto  ON  \r", b"Auto sync on unavailable in this pilot.")
                key(b"/auto\r", "Auto sync унтраалттай".encode())
                assert writer.get_setting("tui_auto_sync") is None
                assert (
                    writer.connection.execute(
                        "SELECT key,value FROM settings ORDER BY key"
                    ).fetchall()
                    == before
                )
                key(b"\x1b[200~/auto OFF\n/exit\n/sync\x1b[201~", b"> /auto OFF")
                time.sleep(0.2)
                assert proc.poll() is None and writer.get_setting("tui_auto_sync") is None
                key(b"\r", "Auto sync тохиргоо унтраалттай".encode())
                assert writer.get_setting("tui_auto_sync") is False
                key(b"/auto\r", "Auto sync унтраалттай".encode())
                assert Path(os.readlink(f"/proc/{proc.pid}/exe")) == mem.resolve()
                key(b"/exit\r", b"\x1b[?1049l")
                assert proc.wait(timeout=6) == 0
                assert termios.tcgetattr(tty) == initial
            finally:
                if proc.poll() is None:
                    os.killpg(proc.pid, 15)
                    proc.wait(timeout=6)
        finally:
            os.close(master)
            os.close(tty)
        after = writer.connection.execute("SELECT key,value FROM settings ORDER BY key").fetchall()
        assert [(row["key"], row["value"]) for row in after if row["key"] != "tui_auto_sync"] == [
            (row["key"], row["value"]) for row in before
        ]
        assert writer.connection.execute("SELECT * FROM messages").fetchall() == original_messages

    # Exercise the same actual installed portable command, not a mocked effect.
    expected = tmp_path / "portable.sqlite"
    guard = tmp_path / "portable_guard"
    guard.mkdir()
    (guard / "sitecustomize.py").write_text(
        """
from pathlib import Path
from ai_memory._mem_ui import Mem
Mem.poll_notebook = lambda self: None
Mem.poll_connection = lambda self: None
Mem.poll_auto_sync = lambda self: None
original_toast = Mem.toast
def record_toast(self, msg, kind="information"):
    if msg == "/auto, /auto on, /auto off":
        Path(__file__).with_suffix(".validation").write_text(kind)
    return original_toast(self, msg, kind)
Mem.toast = record_toast
load = Mem.load_initial_status
async def ready(self):
    await load(self)
    Path(__file__).with_suffix(".ready").touch()
Mem.load_initial_status = ready
""",
        encoding="utf-8",
    )
    with Store(expected) as portable:
        portable.ingest(packet)
        master, tty = pty.openpty()
        initial = termios.tcgetattr(tty)
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
        proc = subprocess.Popen(
            [mem, "--textual", "--db", expected],
            env=env | {"PYTHONPATH": str(guard)},
            cwd=tmp_path,
            stdin=tty,
            stdout=tty,
            stderr=tty,
            start_new_session=True,
        )
        data = bytearray()

        def wait_for(predicate):
            deadline = time.monotonic() + 8
            while not predicate() and time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    data.extend(os.read(master, 8192))
            assert predicate(), bytes(data[-2048:])

        try:
            wait_for(lambda: (guard / "sitecustomize.ready").exists())
            os.write(master, b"/auto off now\r")
            validation = guard / "sitecustomize.validation"
            wait_for(lambda: validation.exists() and validation.read_text() == "warning")
            assert portable.get_setting("tui_auto_sync") is None
            os.write(master, b"/auto OFF\r")
            wait_for(lambda: portable.get_setting("tui_auto_sync") is False)
            os.write(master, b"/exit\r")
            wait_for(lambda: proc.poll() is not None)
            assert proc.returncode == 0 and termios.tcgetattr(tty) == initial
        finally:
            if proc.poll() is None:
                os.killpg(proc.pid, 15)
                proc.wait(timeout=6)
            os.close(master)
            os.close(tty)
