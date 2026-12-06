"""Exercise protected WAL browsing using the actual mem launcher and Linux terminal."""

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

from ai_memory.store import Store
from mem_backend import Backend

_ROOT = Path(__file__).resolve().parents[1]
_LAUNCHER = """
from pathlib import Path
from ai_memory import _native_helpers
import sys
binary = Path(sys.argv[1])
_native_helpers.bundled_helper = lambda name: (
    binary if name == "memory-rust-terminal" else None
)
sys.argv = ["mem", *sys.argv[2:]]
from mem import main
main()
"""


@pytest.fixture
def protected_wal(tmp_path):
    if sys.platform != "linux" or os.geteuid() == 0:
        pytest.skip("Protected terminal requires unprivileged Linux")
    directory = tmp_path / "protected"
    directory.mkdir(mode=0o700)
    db = directory / "user-archive.sqlite"
    with Store(db) as owner:
        packet = conversation(
            platform="codex",
            external_id="first",
            title="First Straße",
            created_at="2026-12-01T00:00:00Z",
        )
        packet["messages"][0]["text"] = "Synthetic first message"
        cid = owner.ingest(packet)
        files = [db, db.with_suffix(".sqlite-wal"), db.with_suffix(".sqlite-shm")]
        try:
            for file in files:
                file.chmod(0o400)
            directory.chmod(0o500)
            yield owner, db, files, cid
        finally:
            directory.chmod(0o700)
            for file in files:
                file.chmod(0o600)


def _environment():
    return {
        "TERM": "dumb",
        "PYTHONPATH": str(_ROOT / "src"),
        # Python may start with this environment variable; the native adapter
        # must not propagate it (covered directly in the launch-guard test).
        "SYNTHETIC_CREDENTIAL": "not-a-credential",
    }


def _launch(binary, db):
    return [sys.executable, "-c", _LAUNCHER, str(binary), "--rust-archive", "--db", str(db)]


def _receive_frame(master):
    data = bytearray()
    deadline = time.monotonic() + 4
    while b"Type a key, then Enter." not in data and time.monotonic() < deadline:
        if not select.select([master], [], [], 0.1)[0]:
            continue
        try:
            data.extend(os.read(master, 8192))
        except OSError as error:
            if error.errno != errno.EIO:
                raise
            break
        assert len(data) <= 65536
    output = data.decode()
    assert "Type a key, then Enter." in output, output
    return output


def test_mem_reads_fresh_wal_snapshots_without_writing(
    rust_terminal,  # noqa: F811
    protected_wal,
):
    pytest.importorskip("textual")
    owner, db, files, cid = protected_wal
    py = Backend(db, _ROOT)
    # Compare against the ordinary Python Mem backend using the same archive.
    title = py.snapshot()["chats"][0]["title"]
    body = py.messages(cid)[0][1]
    persistent = files[:2]  # SQLite read marks may touch SHM, never DB/WAL.
    initial = [file.read_bytes() for file in persistent]
    identities = [file.stat().st_ino for file in files]
    master, tty = pty.openpty()
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 80, 0, 0))
    settings = termios.tcgetattr(tty)
    settings[3] &= ~termios.ECHO
    termios.tcsetattr(tty, termios.TCSANOW, settings)
    try:
        proc = subprocess.Popen(
            _launch(rust_terminal, db),
            stdin=tty,
            stdout=tty,
            stderr=tty,
            cwd=_ROOT,
            env=_environment(),
        )
    finally:
        os.close(tty)
    try:

        def command(line):
            os.write(master, line.encode() + b"\n")
            return _receive_frame(master)

        assert title in _receive_frame(master)
        assert title in command("/archive STRASSE")
        assert body in command("")
        unavailable = command("/sync NOT_ECHOED")
        assert "Unavailable command" in unavailable and "NOT_ECHOED" not in unavailable
        assert [file.read_bytes() for file in persistent] == initial

        owner.connection.execute("BEGIN IMMEDIATE")
        new_title = "Committed between prompts"
        owner.connection.execute(
            "UPDATE conversations SET title=?,revision=revision+1 WHERE id=?",
            (new_title, cid),
        )
        assert title in command("/codex")
        assert py.snapshot()["chats"][0]["title"] == title
        owner.connection.commit()
        committed = [file.read_bytes() for file in persistent]
        assert py.snapshot()["chats"][0]["title"] == new_title
        stale = command("")
        assert "Could not read the requested messages." in stale and body not in stale
        assert new_title in command("/codex")
        assert body in command("")
        assert [file.read_bytes() for file in persistent] == committed
        assert [file.stat().st_ino for file in files] == identities
        assert sorted(p.name for p in db.parent.iterdir()) == sorted(p.name for p in files)

        # A changed safety envelope terminates rather than reading another path.
        files[0].chmod(0o600)
        os.write(master, b"/archive\n")
        assert proc.wait(timeout=4) != 0
        assert [file.read_bytes() for file in persistent] == committed
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        os.close(master)


def test_real_native_archive_rejects_non_terminal_without_reading(
    rust_terminal,  # noqa: F811
    protected_wal,
):
    _, db, _, _ = protected_wal
    child = subprocess.run(
        [rust_terminal, "--protected-live", str(db)],
        input=b"/archive\n",
        capture_output=True,
        timeout=3,
    )
    assert (child.returncode, child.stdout, child.stderr) == (
        1,
        b"",
        b"protected_terminal_requires_tty\n",
    )


def test_archive_adapter_uses_only_packaged_helper_without_credentials(monkeypatch):
    from ai_memory import rust_terminal_session as route

    class Tty:
        def isatty(self):
            return True

    class Replaced(Exception):
        pass

    binary = Path("/packaged/memory-rust-terminal")

    def packaged(name):
        assert name == binary.name
        return binary

    def execve(path, args, env):
        assert path == binary
        assert args == [str(binary), "--protected-live", "/private/owned.sqlite"]
        assert env == {"TERM": "dumb", "LC_ALL": "C.UTF-8"}
        raise Replaced

    monkeypatch.setattr(route.sys, "stdin", Tty())
    monkeypatch.setattr(route.sys, "stdout", Tty())
    monkeypatch.setenv("TERM", "dumb")
    monkeypatch.setenv("SYNTHETIC_CREDENTIAL", "not-a-credential")
    monkeypatch.setattr(route, "bundled_helper", packaged)
    monkeypatch.setattr(route.os, "execve", execve)
    with pytest.raises(Replaced):
        route.launch_protected_archive("/private/owned.sqlite")
    for path in ("owned.sqlite", "/private/../owned.sqlite"):
        with pytest.raises(ValueError, match="absolute --db path"):
            route.launch_protected_archive(path)

    monkeypatch.setattr(route, "bundled_helper", lambda name: None)
    with pytest.raises(ValueError, match="bundled Rust archive terminal is unavailable"):
        route.launch_protected_archive("/private/owned.sqlite")
