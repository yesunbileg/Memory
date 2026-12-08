"""Ordinary unapproved /sync in installed mem uses the same bounded privacy owner."""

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
from test_installed_native_privacy_gate import SOURCE, approved, privacy_runtime, pytestmark


def events(path):
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


@pytest.mark.parametrize("width,case", [(54, "plain"), (100, "plain"), (100, "unsupported")])
def test_prompt_unapproved_selects_native_privacy_only_for_proven_plain(
    tmp_path, privacy_runtime, width, case,
):
    archive, segment, revision, title, sha, raw = approved(tmp_path, case, prepared=False)
    with closing(sqlite3.connect(archive)) as db:
        for table in ("outbound_revisions", "sync_jobs", "source_map", "source_receipts"):
            assert db.execute(f"SELECT count(*) FROM {table}").fetchone() == (0,)
    resident_log = privacy_runtime / "resident-privacy-events.jsonl"
    resident_log.unlink(missing_ok=True)
    (tmp_path / "sdk-fixture.json").write_text(json.dumps({"title": title, "lose_reply": False}))
    mem = privacy_runtime / "bin" / "mem"
    master, slave = pty.openpty()
    original = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
    proc = subprocess.Popen(
        [mem, "--db", archive], stdin=slave, stdout=slave, stderr=slave, cwd=tmp_path,
        env={"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "TERM": "xterm-256color",
             "LC_ALL": "C.UTF-8"},
    )

    def until(target):
        deadline = time.monotonic() + 15
        screen = bytearray()
        while target not in screen and time.monotonic() < deadline and proc.poll() is None:
            if select.select([master], [], [], 0.05)[0]:
                screen.extend(os.read(master, 8192))
                assert len(screen) < 2 * 1024 * 1024
        assert target in screen, bytes(screen[-4096:])

    try:
        until(b"> ")
        assert Path(os.readlink(f"/proc/{proc.pid}/exe")) == mem
        os.write(master, b"/sync\r")
        until(b"Sync completed")
        os.write(master, b"/exit\r")
        assert proc.wait(timeout=8) == 0
        assert termios.tcgetattr(slave) == original
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        os.close(master)
        os.close(slave)

    assert events(tmp_path / "privacy-events.jsonl") == []
    resident = events(resident_log)
    if case == "plain":
        assert resident == []
    else:
        assert [event[:2] for event in resident] == [["start", None], ["verify_outbound", sha]]
        assert len({pid for _, _, pid in resident}) == 1
    sdk = [event[0] for event in events(tmp_path / "sdk-events.jsonl")]
    assert not {"entered-python-cli", "entered-python-engine", "unexpected-delete"} & set(sdk)
    assert sdk.count("register") == sdk.count("start-after-durable-grant") == sdk.count("body") == 1
    assert sdk.index("start-after-durable-grant") < sdk.index("body") < sdk.index("readback")
    assert (tmp_path / "accepted-body").read_bytes() == raw
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT stage,new_source_id FROM sync_jobs").fetchall() == [("done", SOURCE)]
        assert db.execute("SELECT segment_id,revision,sha256,snapshot FROM outbound_revisions").fetchall() == [
            (segment, revision, sha, raw),
        ]
        assert db.execute("SELECT source_id,sha256,remote_state FROM source_receipts").fetchall() == [
            (SOURCE, sha, "ready"),
        ]
