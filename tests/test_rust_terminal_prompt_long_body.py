"""Real PTY, exact Unicode chunk boundaries, and stale revision rejection."""

import fcntl
import os
import pty
import select
import shutil
import struct
import subprocess
import termios
import time

import pytest
from test_rust_terminal_preview import rust_terminal  # noqa: F401
from test_store import conversation

from ai_memory.store import Store


@pytest.mark.parametrize("width", [54, 100])
def test_native_prompt_streams_one_exact_large_body(tmp_path, rust_terminal, width):  # noqa: F811
    if os.geteuid() == 0:
        pytest.skip("Needs an unprivileged native archive owner")
    from mem_backend import Backend

    launcher = tmp_path / "mem"
    shutil.copy2(rust_terminal, launcher)
    shim = launcher.with_name("mem-python")
    shim.write_text("#!/bin/sh\n: > shim-called\nexit 19\n")
    shim.chmod(0o700)
    folder = tmp_path / "archive"
    folder.mkdir(mode=0o700)
    archive = folder / "archive.sqlite"

    # Alternating non-ASCII anchors and trailing emoji straddle an SQLite
    # character offset that necessarily differs from the UTF-8 byte offset.
    labels = [f"界-{i:02d}-😀" for i in range(34)]
    labels.insert(0, "FIRST_界")
    tail = "EXACT_終😀_SENTINEL"
    body = "".join(label + "😀" * (2048 - len(label)) for label in labels) + tail
    assert len(body.encode()) > 256 * 1024
    item = conversation(title="Large exact transcript")
    item["messages"][0]["text"] = body

    with Store(archive) as writer:
        cid = writer.ingest(item)
        writer.archive_instance_id()
        before = list(writer.connection.iterdump())
        [(role, text)] = Backend(archive).messages(cid)
        assert role == "Та" and text == body
        spans = [text[pos : pos + 2048] for pos in range(0, len(text), 2048)]
        master, tty = pty.openpty()
        initial = termios.tcgetattr(tty)
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
        proc = subprocess.Popen(
            [launcher, "--native-prompt-pilot", "--db", archive],
            cwd=tmp_path,
            env={"HOME": str(tmp_path), "TERM": "xterm-256color", "PATH": os.defpath},
            stdin=tty,
            stdout=tty,
            stderr=tty,
        )

        def until(*needles):
            seen = bytearray()
            deadline = time.monotonic() + 5
            while not all(needle in seen for needle in needles) and time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    seen.extend(os.read(master, 8192))
                assert len(seen) < 128 * 1024
            assert all(needle in seen for needle in needles), bytes(seen[-4096:])
            return seen

        def key(raw, *needles):
            os.write(master, raw)
            return until(*needles)

        def check_span(index, trigger):
            first = index * 2048
            last = first + len(spans[index])
            head = spans[index][:12].encode()
            label = f"Chars {first + 1}-{last}/{len(text)}".encode()
            rendered = key(trigger, label, head)
            assert b"Message excerpt" not in rendered
            assert b"\xef\xbf\xbd" not in rendered
            assert len(rendered) < 32 * 1024

        prompt = b"Memory | native prompt pilot"
        try:
            until(prompt, b"> ")
            key(b"/archive large exact\r", b"Selection 1/1")
            check_span(0, b"\r")
            key(b"q", prompt, b"> ")
            check_span(0, b"/reader\r")
            for i in range(1, len(spans)):
                check_span(i, b">")
            check_span(len(spans) - 2, b"<")
            check_span(len(spans) - 1, b">")
            assert before == list(writer.connection.iterdump())
            changed = conversation(title=item["title"])
            changed["messages"][0]["text"] = "NEW_REVISION_MUST_NOT_RENDER"
            assert writer.ingest(changed) == cid
            refused = key(b"<", b"Could not read the requested messages.")
            assert b"NEW_REVISION_MUST_NOT_RENDER" not in refused
            assert tail.encode() not in refused
            key(b"q", prompt, b"> ")
            os.write(master, b"/exit\r")
            assert proc.wait(timeout=5) == 0
            assert termios.tcgetattr(tty) == initial
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            os.close(master)
            os.close(tty)
    assert not (tmp_path / "shim-called").exists()
