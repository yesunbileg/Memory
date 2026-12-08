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
import unicodedata
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.archive_files import backup_archive
from ai_memory.store import Store


def make_backup(tmp_path):
    with Store(tmp_path / "live.sqlite") as store:
        c = conversation()
        c["title"] = "SYNTHETIC_PRIVATE_TITLE"
        c["account"] = "SYNTHETIC_PRIVATE_ACCOUNT"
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


@pytest.mark.parametrize("width", [54, 100])
@pytest.mark.parametrize("replace_archive", [False, True])
def test_live_sync_monitor_uses_verified_producer_and_leaves_sync_untouched(
    tmp_path, rust_terminal, width, replace_archive
):
    import json

    from ai_memory.sync_activity import _process_start, read_sync_activity, sync_activity

    archive = tmp_path / "SYNTHETIC_PRIVATE_LIVE.sqlite"
    archive.touch()
    lock_path = Path(f"{archive}.sync.lock")
    progress_path = Path(f"{archive}.sync-progress.json")
    master, tty = pty.openpty()
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 24, width, 0, 0))

    def wait_for(pattern):
        data = bytearray()
        deadline = time.monotonic() + 4
        while pattern.encode() not in data and time.monotonic() < deadline:
            if select.select([master], [], [], 0.1)[0]:
                try:
                    data.extend(os.read(master, 4096))
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    break
                assert len(data) <= 16 * 1024
        text = data.decode()
        assert pattern in text, text
        assert "SYNTHETIC_PRIVATE" not in text
        assert all(len(line) <= width for line in text.splitlines())
        return text

    try:
        with lock_path.open("wb") as lock, sync_activity(archive) as publish:
            fcntl.flock(lock, fcntl.LOCK_EX)
            publish(
                {
                    "phase": "upload",
                    "batch_id": 1,
                    "tasks_processed": 2,
                    "tasks_total": 3,
                }
            )
            with subprocess.Popen(
                [str(rust_terminal), "--watch-sync", str(archive)],
                stdin=tty,
                stdout=tty,
                stderr=tty,
                env={"COLUMNS": str(width)},
            ) as proc:
                try:
                    os.close(tty)
                    tty = -1
                    unacknowledged = wait_for("эхний баталгаажуулалт")
                    assert "66%" in unacknowledged and "KiB/с" not in unacknowledged
                    assert "Дууссан" not in unacknowledged
                    publish(
                        {
                            "phase": "upload",
                            "batch_id": 1,
                            "tasks_processed": 2,
                            "tasks_total": 3,
                            "tasks_completed": 1,
                            "upload_bytes_acknowledged": 8192,
                            "upload_seconds": 2,
                        }
                    )
                    upload = wait_for("4.0 KiB/с")
                    assert "66%" in upload and "Дууссан · 1/3" in upload
                    publish(
                        {
                            "phase": "readiness",
                            "batch_id": 1,
                            "tasks_processed": 2,
                            "tasks_total": 3,
                            "tasks_completed": 1,
                            "upload_bytes_acknowledged": 8192,
                            "upload_seconds": 2,
                        }
                    )
                    os.write(master, b"r\n")
                    readiness = wait_for("4.0 KiB/с")
                    assert "индекс" in readiness.casefold() and "66%" in readiness
                    assert "100%" not in readiness and "Дууссан · 1/3" in readiness
                    # A matching process start alone must not authorize a
                    # sidecar when that process does not own the archive lock.
                    original = json.loads(progress_path.read_bytes())
                    # Current PID, inode and owned lock prove activity, not
                    # validity of independently recorded numeric samples.
                    malformed_metrics = {
                        **original,
                        "phase": "reconcile",
                        "batch_id": 0,
                        "upload_bytes_acknowledged": 2**53,
                        "docs_write_bytes_acknowledged": 1024,
                        "docs_write_seconds": 2,
                    }
                    progress_path.write_text(json.dumps(malformed_metrics), encoding="utf-8")
                    python_activity = read_sync_activity(archive)
                    assert python_activity["docs_write_bytes_acknowledged"] == 1024
                    assert "tasks_processed" not in python_activity
                    assert "upload_bytes_acknowledged" not in python_activity
                    os.write(master, b"r\n")
                    sanitized = wait_for("512 B/с")
                    assert "тулгаж" in sanitized.casefold()
                    assert "Docs · 1.0 KiB" in sanitized
                    assert "Багц" not in sanitized and "Дууссан" not in sanitized
                    assert "Markdown" not in sanitized and "GiB" not in sanitized

                    forged = {
                        **original,
                        "pid": proc.pid,
                        "process_start": _process_start(proc.pid),
                    }
                    progress_path.write_text(json.dumps(forged), encoding="utf-8")
                    os.write(master, b"r\n")
                    unverified = wait_for("No verified active sync.")
                    assert "66%" not in unverified and "KiB/с" not in unverified
                    if replace_archive:
                        # Even the genuine producer's activity belongs to the
                        # original inode, not to the archive now at this path.
                        replacement = tmp_path / "replacement.sqlite"
                        replacement.write_bytes(b"replacement fixture")
                        replacement.replace(archive)
                        progress_path.write_text(json.dumps(original), encoding="utf-8")
                        os.write(master, b"r\n")
                        closed = wait_for("Sync was not stopped.")
                        assert "Archive changed" in closed
                        assert "66%" not in closed and "KiB/с" not in closed
                    else:
                        os.write(master, b"q\n")
                        wait_for("Sync was not stopped.")
                    assert proc.wait(timeout=3) == 0
                    assert progress_path.exists()  # publisher still holds the lock
                finally:
                    if proc.poll() is None:
                        proc.kill()
        assert not progress_path.exists()
        assert archive.read_bytes() == (b"replacement fixture" if replace_archive else b"")
    finally:
        os.close(master)
        if tty != -1:
            os.close(tty)


@pytest.mark.parametrize("width", [54, 100])
def test_new_monitor_rejects_old_publisher_after_archive_replacement(
    tmp_path, rust_terminal, width
):
    from ai_memory.archive_lock import archive_lock
    from ai_memory.sync_activity import read_sync_activity, sync_activity

    archive = tmp_path / "SYNTHETIC_PRIVATE_LIVE.sqlite"
    archive.touch()
    sidecar = Path(f"{archive}.sync-progress.json")
    with archive_lock(archive), sync_activity(archive) as publish:
        publish({"phase": "readiness", "batch_id": 1, "tasks_processed": 2, "tasks_total": 3})
        assert read_sync_activity(archive)["phase"] == "readiness"
        replacement = tmp_path / "replacement.sqlite"
        replacement.write_bytes(b"replacement")
        replacement.replace(archive)
        # The same genuine publisher is alive and still holds the archive lock.
        # Even fresh telemetry from that publisher now describes the old file.
        publish({"phase": "upload", "batch_id": 1, "tasks_processed": 2, "tasks_total": 3})
        assert sidecar.exists()
        master, tty = pty.openpty()
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 24, width, 0, 0))
        try:
            with subprocess.Popen(
                [str(rust_terminal), "--watch-sync", str(archive)],
                stdin=tty,
                stdout=tty,
                stderr=tty,
            ) as proc:
                try:
                    data = bytearray()
                    deadline = time.monotonic() + 4
                    while b"No verified active sync." not in data and time.monotonic() < deadline:
                        if select.select([master], [], [], 0.1)[0]:
                            data.extend(os.read(master, 4096))
                    assert b"No verified active sync." in data, data.decode()
                    assert b"66%" not in data
                    os.write(master, b"q\n")
                    assert proc.wait(timeout=3) == 0
                finally:
                    if proc.poll() is None:
                        proc.kill()
        finally:
            os.close(master)
            os.close(tty)
        assert read_sync_activity(archive) is None
        assert archive.read_bytes() == b"replacement"
        assert sidecar.exists()


@pytest.mark.parametrize("width", [54, 100])
def test_snapshot_uses_real_chat_navigation_when_both_streams_are_tty(
    tmp_path, rust_terminal, width
):
    archive = tmp_path / "private.sqlite"
    bronze = tmp_path / "private-backup.sqlite"
    with Store(archive) as store:
        fixture = conversation(
            title="Жинхэнэ гарчиг\x1b]52;c;AAAA\x07\u202e\nүргэлжлэл",
            account="work-account\u009b31m",
        )
        example = fixture["messages"][0]
        fixture["messages"] = [
            {
                **example,
                "native_id": f"native-{seq}",
                "sequence": seq,
                "text": f"Synthetic body {seq:03}\x1b]52;c;AAAA\x07",
            }
            for seq in range(1, 52)
        ]
        store.ingest(fixture)
        blank_id = store.ingest(
            conversation(
                external_id="missing-title",
                platform="gemini",
                account="other-account",
                title="  ",
                created_at="2026-01-01T00:00:00Z",
            )
        )
        untitled_id = store.ingest(
            conversation(
                external_id="null-title",
                account="wide-account-" + ("高" * 200),
                title=None,
                created_at="2025-01-01T00:00:00Z",
            )
        )
        backup_archive(store, bronze)
    before = bronze.read_bytes()
    before_files = sorted(tmp_path.iterdir())
    master, tty = pty.openpty()
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 24, width, 0, 0))
    env = {"TERM": "dumb"}

    def frame_until(signature):
        data = bytearray()
        deadline = time.monotonic() + 5
        prompt = b"Type a key, then Enter."
        while (
            signature.encode() not in data or prompt not in data
        ) and time.monotonic() < deadline:
            if not select.select([master], [], [], 0.1)[0]:
                continue
            try:
                data.extend(os.read(master, 8192))
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                break
            assert len(data) <= 64 * 1024
        text = data.decode()
        assert signature in text and prompt in data, text
        assert not any(ch in text for ch in "\x1b\x07\x9b\u202e")
        assert "private-backup.sqlite" not in text
        assert all(
            sum(2 if unicodedata.east_asian_width(ch) in "WF" else 1 for ch in line) <= width
            for line in text.splitlines()
        )
        return text

    try:
        with subprocess.Popen(
            [str(rust_terminal), "--snapshot", str(bronze)],
            stdin=tty,
            stdout=tty,
            stderr=tty,
            env=env,
        ) as proc:
            try:
                os.close(tty)
                tty = -1
                list_screen = frame_until("Selection 1/3")
                assert "Memory | archived chats" in list_screen
                assert ("UTC" in list_screen) == (width == 100)
                assert "Жинхэнэ гарчиг" in list_screen
                assert "Codex" in list_screen and "work-account" in list_screen
                assert blank_id in list_screen and untitled_id in list_screen
                assert "wide-account-高" in list_screen and "…" in list_screen
                assert "Gemini" in list_screen and "other-account" in list_screen
                os.write(master, b"j\n")
                assert f"> {blank_id}" in frame_until("Selection 2/3")
                os.write(master, b"k\n")
                frame_until("Selection 1/3")
                os.write(master, b"\n")
                reader = frame_until("Synthetic body 001")
                assert "Memory | archived messages" in reader
                assert "Жинхэнэ гарчиг" in reader and "work-account" in reader
                os.write(master, b"j\n")
                frame_until("Synthetic body 002")
                os.write(master, b"]\n")
                frame_until("Synthetic body 051")
                os.write(master, b"[\n")
                frame_until("Synthetic body 001")
                os.write(master, b"h\n")
                assert "Synthetic body" not in frame_until("Selection 1/3")
                os.write(master, b"q\n")
                assert proc.wait(timeout=3) == 0
            finally:
                if proc.poll() is None:
                    proc.kill()
    finally:
        os.close(master)
        if tty != -1:
            os.close(tty)
    assert before == bronze.read_bytes()
    assert sorted(tmp_path.iterdir()) == before_files


def test_snapshot_redirected_stdout_stays_metadata_only(tmp_path, rust_terminal):
    backup, _ = make_backup(tmp_path)
    master, tty = pty.openpty()
    try:
        result = subprocess.run(
            [str(rust_terminal), "--snapshot", str(backup)],
            stdin=tty,
            capture_output=True,
            text=True,
            timeout=3,
            check=True,
        )
    finally:
        os.close(master)
        os.close(tty)
    assert "Memory | offline backup preview" in result.stdout
    assert "SYNTHETIC_PRIVATE" not in result.stdout
    assert result.stderr == ""


def test_interactive_snapshot_rejects_live_wal_before_rendering(tmp_path, rust_terminal):
    path = tmp_path / "private-active.sqlite"
    with Store(path) as store:
        store.ingest(conversation())
        master, tty = pty.openpty()
        try:
            with subprocess.Popen(
                [str(rust_terminal), "--snapshot", str(path)], stdin=tty, stdout=tty, stderr=tty
            ) as proc:
                try:
                    assert proc.wait(timeout=3) == 1
                    assert select.select([master], [], [], 3)[0]
                    assert os.read(master, 4096).decode().strip() == "snapshot_required"
                finally:
                    if proc.poll() is None:
                        proc.kill()
        finally:
            os.close(master)
            os.close(tty)


@pytest.mark.parametrize("width", [54, 100])
@pytest.mark.parametrize(
    "seconds, expected",
    [(1e-120, "e114 GiB/с"), (1e-310, "Markdown · 8.0 KiB")],
)
def test_live_monitor_keeps_confirmed_bytes_for_extreme_positive_durations(
    tmp_path, rust_terminal, width, seconds, expected
):
    from ai_memory.archive_lock import archive_lock
    from ai_memory.sync_activity import read_sync_activity, sync_activity

    archive = tmp_path / "archive.sqlite"
    archive.touch()
    with archive_lock(archive), sync_activity(archive) as publish:
        publish(
            {
                "phase": "upload",
                "batch_id": 1,
                "tasks_processed": 2,
                "tasks_total": 3,
                "tasks_completed": 1,
                "upload_bytes_acknowledged": 8192,
                "upload_seconds": seconds,
            }
        )
        assert read_sync_activity(archive)["upload_bytes_acknowledged"] == 8192
        master, tty = pty.openpty()
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 24, width, 0, 0))
        try:
            with subprocess.Popen(
                [str(rust_terminal), "--watch-sync", str(archive)],
                stdin=tty,
                stdout=tty,
                stderr=tty,
                env={},
            ) as proc:
                try:
                    data = bytearray()
                    deadline = time.monotonic() + 4
                    while (
                        b"Markdown" not in data
                        and "эхний баталгаажуулалт".encode() not in data
                        and time.monotonic() < deadline
                    ):
                        if select.select([master], [], [], 0.1)[0]:
                            data.extend(os.read(master, 4096))
                    os.write(master, b"q\n")
                    assert proc.wait(timeout=3) == 0
                    while select.select([master], [], [], 0)[0]:
                        data.extend(os.read(master, 4096))
                    rendered = data.decode()
                    assert all(len(line) <= width for line in rendered.splitlines()), rendered
                    assert "Дууссан · 1/3" in rendered
                    assert "Markdown · 8.0 KiB" in rendered, rendered
                    assert expected in rendered, rendered
                    assert "эхний баталгаажуулалт" not in rendered
                    if seconds == 1e-310:
                        assert "/с" not in rendered
                finally:
                    if proc.poll() is None:
                        proc.kill()
        finally:
            os.close(master)
            os.close(tty)


@pytest.mark.parametrize("width", [54, 100])
async def test_live_monitor_reports_real_sync_engine_progress(tmp_path, rust_terminal, width):
    import asyncio

    from test_sync import Remote

    from ai_memory.segments import SegmentBuilder
    from ai_memory.sync import SyncEngine
    from ai_memory.sync_activity import read_sync_activity
    from mem import sync_progress_lines

    archive = tmp_path / "archive.sqlite"
    master, tty = pty.openpty()
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 24, width, 0, 0))

    def wait_for(pattern, *, after=None):
        data = bytearray()
        marker = (pattern + "\r\n").encode()
        prefix = (after + "\r\n").encode() if after else b""

        def settled():
            if not prefix:
                return marker in data
            pos = data.find(prefix)
            return pos != -1 and data.find(marker, pos + len(prefix)) != -1

        deadline = time.monotonic() + 4
        while not settled() and time.monotonic() < deadline:
            if select.select([master], [], [], 0.05)[0]:
                data.extend(os.read(master, 4096))
                assert len(data) <= 16 * 1024
        rendered = data.decode()
        assert settled(), rendered
        assert all(len(line) <= width for line in rendered.splitlines())
        assert "SYNTHETIC_PRIVATE" not in rendered
        return rendered

    readiness_label = "Индекс хүлээж байна" if width == 54 else "Эх индексжихийг хүлээж байна"
    acknowledged = []

    class ObservedRemote(Remote):
        async def upload(self, path, title):
            if not acknowledged:
                unacknowledged = wait_for("Хурд · эхний баталгаажуулалт хүлээж байна")
                assert "Багц · 0/2 боловсруулсан · 0%" in unacknowledged
                assert "Дууссан · 0/2" in unacknowledged
                assert "Markdown" not in unacknowledged
            await asyncio.sleep(0.01)
            source = await super().upload(path, title)
            acknowledged.append(path.stat().st_size)
            return source

        async def wait_ready(self, source):
            activity = read_sync_activity(archive)
            assert activity["phase"] == "readiness"
            assert activity["upload_bytes_acknowledged"] == sum(acknowledged)
            assert activity["upload_seconds"] > 0
            completed = len(acknowledged) - 1
            assert activity["tasks_completed"] == activity["tasks_processed"] == completed
            python_metrics = sync_progress_lines(activity)
            assert f"Дууссан · {completed}/2" in python_metrics
            # Read until the full acknowledgement/rate line. The readiness
            # frame may be split across PTY reads but fits either requested width.
            rendered = wait_for(python_metrics[-1], after=readiness_label)
            assert readiness_label in rendered
            assert python_metrics[-1].startswith("Markdown · ")
            assert all(line in rendered for line in python_metrics)
            assert "/с" in python_metrics[-1]
            await super().wait_ready(source)

    try:
        with Store(archive) as store:
            for n in range(2):
                chat = conversation(external_id=f"conversation-{n}")
                chat["messages"][0]["text"] = f"SYNTHETIC_PRIVATE {n}"
                store.ingest(chat)
            with subprocess.Popen(
                [str(rust_terminal), "--watch-sync", str(archive)],
                stdin=tty,
                stdout=tty,
                stderr=tty,
                env={},
            ) as proc:
                try:
                    wait_for("No verified active sync.")
                    engine = SyncEngine(
                        store,
                        SegmentBuilder(store, target_words=2, max_words=10),
                        ObservedRemote(),
                        tmp_path / "out",
                    )
                    result = await engine.run_once()
                    assert result["completed"] == 2 and result["blocked"] == []
                    assert len(acknowledged) == 2
                    wait_for("No verified active sync.")
                    os.write(master, b"q\n")
                    wait_for("Monitor closed. Sync was not stopped.")
                    assert proc.wait(timeout=3) == 0
                finally:
                    if proc.poll() is None:
                        proc.kill()
    finally:
        os.close(master)
        os.close(tty)
