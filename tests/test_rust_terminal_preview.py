"""Real offline Rust terminal smoke with a synthetic archive and Linux PTY."""

import errno
import fcntl
import os
import pty
import select
import struct
import subprocess
import termios
import time
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.archive_files import backup_archive
from ai_memory.store import Store


def make_backup(tmp_path):
    with Store(tmp_path / "live.sqlite") as store:
        c = conversation()
        c["title"] = "SYNTHETIC_PRIVATE_TITLE"
        c["created_at"] = "2026-01-01T08:00:00.123499+08:00"
        c["messages"][0]["text"] = "SYNTHETIC_PRIVATE_BODY"
        cid = store.ingest(c)
        older = conversation(external_id="older-instance")
        older["created_at"] = "2026-01-01T00:00:00.123401Z"
        store.ingest(older)
        backup = tmp_path / "SYNTHETIC_PRIVATE_BACKUP.sqlite"
        backup_archive(store, backup)
    return backup, cid


def read_pty(binary, path, width, *args):
    primary, tty = pty.openpty()
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 32, width, 0, 0))
    with subprocess.Popen(
        [str(binary), "--snapshot", str(path), *args],
        stdin=subprocess.DEVNULL,
        stdout=tty,
        stderr=tty,
        env={"COLUMNS": str(width)},
    ) as proc:
        os.close(tty)
        data = bytearray()
        deadline = time.monotonic() + 5
        try:
            while remaining := max(0, deadline - time.monotonic()):
                if not select.select([primary], [], [], remaining)[0]:
                    break
                try:
                    raw = os.read(primary, 4096)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    break  # Linux PTY EOF after the last slave fd closes.
                if not raw:
                    break
                data.extend(raw)
                assert len(data) <= 64 * 1024
            return proc.wait(timeout=max(0.1, deadline - time.monotonic())), data.decode()
        finally:
            os.close(primary)
            if proc.poll() is None:
                proc.kill()


@pytest.fixture
def rust_terminal():
    binary = os.environ.get("AI_MEMORY_RUST_TERMINAL_TEST_BIN")
    if not binary:
        pytest.skip("Set AI_MEMORY_RUST_TERMINAL_TEST_BIN for compiled terminal PTY test")
    path = Path(binary)
    assert path.is_absolute() and os.access(path, os.X_OK)
    return path


@pytest.mark.parametrize("width", [40, 100])
def test_detached_backup_in_real_pty(tmp_path, rust_terminal, width):
    backup, cid = make_backup(tmp_path)
    before = backup.read_bytes()
    code, rendered = read_pty(rust_terminal, backup, width, "--limit", "1", "--demo-progress")
    plain = rendered.splitlines()
    assert code == 0, rendered
    assert plain[0] == "Memory | offline backup preview"
    assert all(len(line) <= width for line in plain)
    assert cid in rendered
    assert "2026-01-01T00:00:00.123499Z" in rendered
    assert "First page only" in rendered
    assert "DEMO ONLY: no live sync" in rendered
    assert "25%" in rendered and "4.0 KiB/с" in rendered
    if width == 100:
        assert "Conversation ID     UTC" in rendered
    else:
        assert "Messages: 1" in rendered
    assert "SYNTHETIC_PRIVATE" not in rendered
    assert "\x1b" not in rendered
    assert before == backup.read_bytes()
    assert not any(Path(f"{backup}{suffix}").exists() for suffix in ("-wal", "-shm", "-journal"))


def test_rust_terminal_rejects_active_wal_without_echoing_path(tmp_path, rust_terminal):
    path = tmp_path / "SYNTHETIC_PRIVATE_LIVE.sqlite"
    with Store(path) as store:
        store.ingest(conversation())
        code, rendered = read_pty(rust_terminal, path, 40)
    assert code == 1
    assert rendered.strip() == "snapshot_required"


def test_offline_default_has_no_demonstration_telemetry(tmp_path, rust_terminal):
    backup, _ = make_backup(tmp_path)
    code, rendered = read_pty(rust_terminal, backup, 32)
    assert code == 0
    assert "Live sync is not shown offline." in rendered
    assert "DEMO ONLY" not in rendered and "KiB/с" not in rendered
    assert all(len(line) <= 32 for line in rendered.splitlines())
