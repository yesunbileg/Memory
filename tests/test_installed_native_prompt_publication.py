"""Installed Rust prompt over the prepared owner and pinned SDK mock Web backend."""

import fcntl
import json
import os
import pty
import select
import sqlite3
import struct
import subprocess
import termios
import time
from contextlib import closing
from pathlib import Path

import pytest
from test_installed_native_fresh_publication_r73 import (
    SOURCE,
    isolated_fresh_sdk,
    pytestmark,
    seed,
)


@pytest.mark.parametrize("width,outcome,state", [
    (54, "done", "prepared"), (100, "done", "prepared"),
    (54, "lost", "prepared"), (54, "stop", "prepared"), (100, "stop", "prepared"),
    (54, "done", "built"), (100, "stop", "built"),
    (100, "done", "unbuilt"), (54, "lost", "unbuilt"),
])
def test_ordinary_prompt_publication(tmp_path, isolated_fresh_sdk, width, outcome, state):
    if state == "unbuilt":
        archive = seed(tmp_path, unbuilt=True)
        segment, title, raw = "SEG-001", None, None
        with closing(sqlite3.connect(archive)) as db:
            assert db.execute("SELECT count(*) FROM segments").fetchone() == (0,)
    else:
        archive, segment, _, _, title, raw = seed(tmp_path, prepared=(state == "prepared"))
    if state != "prepared":
        with closing(sqlite3.connect(archive)) as db:
            assert db.execute("SELECT count(*) FROM sync_jobs").fetchone() == (0,)
    (tmp_path / "sdk-fixture.json").write_text(json.dumps({
        "title": title, "lose_reply": outcome == "lost", "stop_at_wait": outcome == "stop",
    }))
    mem = isolated_fresh_sdk / "bin" / "mem"
    master, tty = pty.openpty()
    original = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
    proc = subprocess.Popen(
        [mem, "--db", archive], cwd=tmp_path, stdin=tty, stdout=tty, stderr=tty,
        env={"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "TERM": "xterm-256color",
             "LC_ALL": "C.UTF-8"},
    )

    def until(needle):
        deadline = time.monotonic() + 15
        output = bytearray()
        while needle not in output and time.monotonic() < deadline and proc.poll() is None:
            if select.select([master], [], [], 0.05)[0]:
                output.extend(os.read(master, 8192))
                assert len(output) < 2 * 1024 * 1024
        assert needle in output, bytes(output[-4096:])
        return output

    try:
        until(b"> ")
        assert Path(os.readlink(f"/proc/{proc.pid}/exe")) == mem
        os.write(master, b"/sync\r")
        if outcome == "stop":
            marker = tmp_path / "sdk-events.jsonl"
            deadline = time.monotonic() + 12
            while time.monotonic() < deadline and (
                not marker.exists() or '"wait"' not in marker.read_text()
            ):
                time.sleep(0.03)
            assert '"wait"' in marker.read_text()
            proof = until("Дундаж: илгээх зөвшөөрлөөс ACK хүртэл".encode())
            frame = proof.rsplit(b"Memory | manual sync", 1)[-1]
            assert "Дууссан ажил · 0/1".encode() in frame
            assert f"ACK · Markdown · {len(raw)} B · дундаж".encode() in frame
            assert "NotebookLM ·".encode() in frame
            assert b"Sync completed" not in frame
            body = frame.split(b"\x1b[", 1)[0].decode()
            assert all(len(row) <= width for row in body.splitlines())
            os.write(master, b"\x18")
            until(b"Sync stopped")
        elif outcome == "lost":
            until(b"Sync publication not confirmed")
        else:
            until(b"Sync completed")
        os.write(master, b"/exit\r")
        assert proc.wait(timeout=8) == 0
        assert termios.tcgetattr(tty) == original
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        os.close(tty)
        os.close(master)
    trace = [json.loads(line) for line in (tmp_path / "sdk-events.jsonl").read_text().splitlines()]
    names = [name for name, _ in trace]
    assert not {"entered-python-cli", "entered-python-engine", "unexpected-delete"} & set(names)
    assert names.count("start-after-durable-grant") == names.count("body") == 1
    transferred = (tmp_path / "accepted-body").read_bytes()
    if raw is not None:
        assert transferred == raw
    else:
        with closing(sqlite3.connect(archive)) as db:
            assert db.execute("SELECT snapshot FROM outbound_revisions WHERE segment_id=?",
                              (segment,)).fetchone() == (transferred,)
    with closing(sqlite3.connect(archive)) as db:
        row = db.execute(
            "SELECT stage,new_source_id,failure_phase FROM sync_jobs WHERE segment_id=?", (segment,)
        ).fetchone()
        if outcome == "done":
            assert row == ("done", SOURCE, None)
            assert db.execute(
                "SELECT source_id FROM source_map WHERE segment_id=?", (segment,)
            ).fetchone() == (SOURCE,)
        else:
            assert row in {
                ("uploading", SOURCE, None), ("registered", SOURCE, None),
                ("processing", SOURCE, "readiness"), ("processing", SOURCE, "finalize_uncertain"),
            }
            assert db.execute("SELECT count(*) FROM source_map").fetchone() == (0,)
            assert db.execute("SELECT count(*) FROM source_receipts").fetchone() == (0,)
    with Path(str(archive) + ".sync.lock").open("rb") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
