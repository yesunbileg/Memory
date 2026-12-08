"""Default installed Mem terminal with a network-free, protocol-compatible worker."""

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

from ai_memory.store import Store
from test_store import conversation


WORKER = r'''
import fcntl
import hashlib
import json
import os
import signal
import sys
import time
from pathlib import Path

assert sys.argv[1:] == ["--native-prompt-sync-worker"]
assert "PYTHONPATH" not in os.environ and "PYTHONHOME" not in os.environ
assert os.environ.get("PYTHONSAFEPATH") == "1"
request = json.load(sys.stdin)
expected = hashlib.sha256(b'notebook_id\0"synthetic-notebook"\0tui_auto_sync\0false\0')
assert request["version"] == 1 and request["binding"] == expected.hexdigest()
archive = Path(request["path"])
root = archive.parent

def record(event):
    with (root / "events").open("a") as out:
        out.write(event + "\n")

stopping = False

def stop(_number, _frame):
    global stopping
    record("SIGINT")
    stopping = True

signal.signal(signal.SIGINT, stop)
record("started")
with Path(str(archive) + ".sync.lock").open("w") as lease:
    fcntl.flock(lease, fcntl.LOCK_EX)
    sidecar = Path(str(archive) + ".sync-progress.json")
    tmp = sidecar.with_suffix(".tmp")
    try:
        started = time.time()
        process_start = Path("/proc/self/stat").read_text().rsplit(")", 1)[1].split()[19]
        identity = archive.stat()
        assert (request["dev"], request["ino"]) == (identity.st_dev, identity.st_ino)
        while not (root / "finish").exists():
            invalid = (root / "invalid").exists()
            phase = (
                "cleanup" if stopping else
                "upload" if (root / "uploading").exists() else "readiness"
            )
            data = dict(archive_device=identity.st_dev, archive_inode=identity.st_ino,
                pid=os.getpid(), process_start=process_start, started_at=started,
                updated_at=time.time(), phase=phase,
                batch_id=1, tasks_total=5, tasks_processed=9 if invalid else 2,
                tasks_completed=1, upload_bytes_acknowledged=0 if invalid else 2048,
                upload_seconds=2)
            tmp.write_text(json.dumps(data))
            tmp.replace(sidecar)
            time.sleep(0.03)
        assert stopping
    finally:
        sidecar.unlink(missing_ok=True)
record("released")
'''


@pytest.mark.skipif(
    os.getenv("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed runtime",
)
@pytest.mark.parametrize(("width", "legacy_pair"), [(54, False), (100, False), (140, False), (54, True)])
def test_installed_mem_progress_and_cancel(tmp_path, width, legacy_pair):
    tmp_path.chmod(0o700)
    archive = tmp_path / "archive.sqlite"
    with Store(archive) as store:
        store.archive_instance_id()
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("tui_auto_sync", False)
        store.ingest(conversation(external_id="publishable-worker-fixture"))
    original = archive.read_bytes()
    uploading = tmp_path / "uploading"
    uploading.touch()
    mem = tmp_path / "mem"
    shutil.copy2(_installed_mem(), mem)
    if legacy_pair:
        cc = shutil.which("cc")
        if cc is None:
            pytest.skip("compile a stand-in for the previous trusted native launcher")
        old = tmp_path / "old-launcher.c"
        old.write_text(r"""
#include <stdio.h>
#include <string.h>
int main(int n, char **args) {
    if (n == 2 && strcmp(args[1], "--native-launcher-protocol") == 0) {
        puts("ai-memory-native-launcher-v3");
        return 0;
    }
    return 76;  /* Old ELF knows no prompt worker. */
}
""")
        subprocess.run([cc, str(old), "-o", str(tmp_path / "ai-memory")], check=True, timeout=10)
    worker = tmp_path / "mem-python"
    worker.write_text(f"#!{sys.executable}\n{WORKER}")
    worker.chmod(0o700)
    master, tty = pty.openpty()
    flags = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
    proc = subprocess.Popen(
        [mem, "--db", archive], stdin=tty, stdout=tty, stderr=tty, cwd=tmp_path,
        env={
            "TERM": "xterm-256color",
            "HOME": str(tmp_path),
            "PATH": os.defpath,
            "PYTHONPATH": str(tmp_path / "not-used-pythonpath"),
            "PYTHONHOME": str(tmp_path / "not-used-pythonhome"),
        },
    )

    def until(*needles):
        expected = [text.encode() if isinstance(text, str) else text for text in needles]
        data = bytearray()
        end = time.monotonic() + 6
        while time.monotonic() < end and not all(x in data for x in expected):
            if select.select([master], [], [], 0.05)[0]:
                data.extend(os.read(master, 8192))
            if proc.poll() is not None:
                break
        assert all(x in data for x in expected), bytes(data[-4096:])
        return data

    def complete_progress_frame(*needles):
        caption = b"Memory | manual sync"
        footer = b"q/Esc hide; Ctrl-X stop"
        expected = [item.encode() for item in needles]
        data = bytearray()
        end = time.monotonic() + 6
        while time.monotonic() < end and proc.poll() is None:
            if select.select([master], [], [], 0.05)[0]:
                data.extend(os.read(master, 8192))
            for frame in data.split(caption)[1:]:
                if footer not in frame or not all(item in frame for item in expected):
                    continue
                body = frame.split(b"\x1b[", 1)[0].decode()
                assert all(len(line) <= width for line in body.splitlines())
                return frame
            assert len(data) < 2 * 1024 * 1024
        raise AssertionError((expected, bytes(data[-4096:])))

    try:
        until(b"> ")
        os.write(master, b"/sync\r")
        metrics = ("Дууссан ажил · 1/5", "Боловсруулсан ажил · 2/5",
                   "ACK · Markdown · 2.0 KiB · дундаж 1.0 KiB/с")
        frame = complete_progress_frame(*metrics, "Илгээж байна" if width == 54
                                        else "Шинэ хувилбарыг илгээж байна")
        assert b"NotebookLM" not in frame and b"40%" not in frame
        uploading.unlink()
        frame = complete_progress_frame(
            *metrics, "NotebookLM · Индекс хүлээж байна" if width == 54
            else "NotebookLM · Эх индексжихийг хүлээж байна",
            "Индекс баталгаажих хүртэл ажил дуусаагүй",
        )
        assert b"40%" not in frame
        os.write(master, b"q")
        until(b"> ")
        os.write(master, b"/sync\r")
        until("Дууссан ажил · 1/5")
        (tmp_path / "invalid").touch()
        until("Ажлын тоо · тодорхойгүй", "ACK хэмжээ/хурд · тодорхойгүй")
        os.write(master, b"\x18\x18")
        until(b"Stopping", b"cleanup not yet confirmed")
        (tmp_path / "finish").touch()
        until(b"Sync stopped; check archive for committed work.")
        assert (tmp_path / "events").read_text().splitlines() == ["started", "SIGINT", "released"]
        os.write(master, b"/exit\r")
        assert proc.wait(timeout=6) == 0
        assert termios.tcgetattr(tty) == flags
    finally:
        (tmp_path / "finish").touch()
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=6)
        os.close(master)
        os.close(tty)
    assert archive.read_bytes() == original

def _installed_mem():
    explicit = os.getenv("AI_MEMORY_PAIRED_WHEEL_BIN")
    return (Path(explicit) if explicit else Path(sys.executable).absolute().parent) / "mem"


@pytest.mark.skipif(
    os.getenv("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed runtime",
)
@pytest.mark.parametrize("state", ["empty", "dot", "busy", "stale-progress", "rebound"])
def test_installed_mem_local_sync_terminal_state(tmp_path, state):
    tmp_path.chmod(0o700)
    archive = tmp_path / "archive.sqlite"
    with Store(archive) as store:
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("sync_preflight_errors", [{"reason": "snapshot_error"}])
        if state == "dot":
            store.ingest(conversation(platform="chatgpt", external_id="dot:synthetic-fixture"))
        original_rows = {}
        for table, in store.connection.execute(
            "SELECT name FROM sqlite_schema WHERE type='table' AND name!='settings'"
        ):
            original_rows[table] = store.connection.execute(f'SELECT * FROM "{table}"').fetchall()
    lock = None
    if state == "busy":
        path = archive.with_name(archive.name + ".sync.lock")
        path.touch(mode=0o600)
        lock = path.open("rb+")
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    progress = archive.with_name(archive.name + ".sync-progress.json")
    if state == "stale-progress":
        progress.write_text("{}")
        progress.chmod(0o600)
    mem = tmp_path / "mem"
    shutil.copy2(_installed_mem(), mem)
    worker = tmp_path / "mem-python"
    worker.write_text("#!/bin/sh\ncat >/dev/null || exit 76\nprintf 'spawned' > fallback\nexit 77\n")
    worker.chmod(0o700)

    master, tty = pty.openpty()
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    proc = subprocess.Popen(
        [mem, "--db", archive], stdin=tty, stdout=tty, stderr=tty, cwd=tmp_path,
        env={"TERM": "xterm-256color", "HOME": str(tmp_path), "PATH": os.defpath},
    )

    def until(needle):
        data = bytearray()
        end = time.monotonic() + 6
        while time.monotonic() < end and needle not in data:
            if select.select([master], [], [], 0.05)[0]:
                data.extend(os.read(master, 8192))
        assert needle in data, bytes(data[-4096:])

    try:
        until(b"> ")
        if state == "rebound":
            with Store(archive) as store:
                store.set_setting("notebook_id", "another-synthetic-notebook")
        os.write(master, b"/sync\r")
        if state in {"empty", "dot"}:
            until(b"Sync complete: no publishable sources. Nothing sent.")
            # The sync returned its reserved ticket to Idle, without a
            # progress frame or helper owned by the prompt.
            os.write(master, b"/stop\r")
            until(b"No owned sync.")
        elif state == "busy":
            until(b"Another archive operation or sync worker is active.")
        elif state == "rebound":
            # The prompt's session-level owner fence may fire before the
            # command's own fence. Both outcomes refuse all work.
            until(b"mem: local_browse_archive_changed")
        else:
            until(b"Sync engine failed or has pending work")
        if state != "rebound":
            os.write(master, b"/exit\r")
        assert proc.wait(timeout=6) == (1 if state == "rebound" else 0)
    finally:
        if lock is not None:
            lock.close()
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=6)
        os.close(master)
        os.close(tty)

    assert (tmp_path / "fallback").exists() == (state == "stale-progress")
    assert progress.exists() == (state == "stale-progress")
    with Store(archive) as store:
        expected = [] if state in {"empty", "dot"} else [{"reason": "snapshot_error"}]
        assert store.get_setting("sync_preflight_errors") == expected
        for table, before in original_rows.items():
            assert store.connection.execute(f'SELECT * FROM "{table}"').fetchall() == before
