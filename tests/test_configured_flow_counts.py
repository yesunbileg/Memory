"""Offline integration between the configured Mem flow owner and the Rust view."""

import json
import os
import select
import struct
import subprocess
import sys
import time
import unittest
from pathlib import Path

from ai_memory.rust_terminal_session import configured_flow_snapshot


class ConfiguredFlowCounts(unittest.TestCase):
    def test_snapshot_emits_bounded_raw_counts_no_authority(self):
        baseline = {"total": 1234, "done": 12, "syncable": 1000, "docs_total": 8,
                    "docs_indexed": 13, "unrelated": "must not enter the pipe"}
        snapshot = configured_flow_snapshot(baseline, "NotebookLM\nready", "")
        self.assertEqual(snapshot, {
            "counts": dict(list(baseline.items())[:-1]),
            "notebook_label": "NotebookLM\nready",
            "archive_label": "",
        })
        for malformed in [
            ({**baseline, "total": True}, "label", ""),
            ({**baseline, "total": -1}, "label", ""),
            ({**baseline, "total": 2**64}, "label", ""),
            ({"docs_indexed": 9}, "label", ""),
            (baseline, "\x1b[2J", ""),
            (baseline, "label", "one\ntwo"),
            (baseline, "label\u202e", ""),
            (baseline, "x" * 513, ""),
            (baseline, "\n".join(["a" * 512] * 8), ""),
        ]:
            self.assertIsNone(configured_flow_snapshot(*malformed))

    def test_installed_protocol_renders_counts_and_returns_exact_revision(self):
        if sys.platform != "linux":
            self.skipTest("requires Linux PTY")
        binary = os.environ.get("AI_MEMORY_CFG_FLOW_TEST_BIN")
        if not binary and (target := os.environ.get("CARGO_TARGET_DIR")):
            binary = str(Path(target) / "debug" / "memory-rust-terminal")
        if not binary or not Path(binary).is_file():
            self.skipTest("set AI_MEMORY_CFG_FLOW_TEST_BIN to the paired Rust test binary")

        import fcntl
        import pty
        import termios

        binary = str(Path(binary).resolve())
        self.assertEqual(subprocess.check_output([binary, "--configured-flow-protocol"]),
                         b"memory-rust-configured-flow 2\n")
        payload = {"version": 2, "active": True, "revision": 13, "flow":
                   configured_flow_snapshot(
                       {"total": 1234, "done": 17, "syncable": 1024, "docs_total": 8,
                        "docs_indexed": 6}, "NotebookLM · fixture", "")}
        for width in (54, 100):
            with self.subTest(width=width):
                master, tty = pty.openpty()
                reader, writer = os.pipe2(os.O_NONBLOCK)
                response, result = os.pipe2(os.O_NONBLOCK)
                proc = None
                try:
                    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
                    before = termios.tcgetattr(tty)
                    proc = subprocess.Popen(
                        [binary, "--configured-flow-v2", str(reader), str(result)],
                        stdin=tty, stdout=tty, stderr=tty, pass_fds=(reader, result),
                        env={"TERM": "xterm-256color", "LC_ALL": "C.UTF-8"},
                    )
                    wire = json.dumps(payload, ensure_ascii=False).encode() + b"\n"
                    self.assertEqual(os.write(writer, wire), len(wire))
                    out = bytearray()
                    deadline = time.monotonic() + 7
                    rendered = "6/8 Docs индексжсэн".encode()
                    while rendered not in out and time.monotonic() < deadline:
                        if select.select([master], [], [], 0.1)[0]:
                            out.extend(os.read(master, 8192))
                        self.assertLess(len(out), 512 * 1024)
                    self.assertIn(rendered, out, bytes(out[-4096:]))
                    self.assertIn("1,234 чат".encode(), out)
                    self.assertIn("17/1,024 чат нийтлэгдсэн".encode(), out)
                    os.write(master, b"\t\r")
                    self.assertEqual(proc.wait(timeout=5), 0)
                    self.assertEqual(json.loads(os.read(response, 129)), {
                        "version": 1, "action": "chats", "revision": 13,
                    })
                    self.assertEqual(termios.tcgetattr(tty), before)
                finally:
                    if proc is not None and proc.poll() is None:
                        proc.kill()
                        proc.wait(timeout=5)
                    for fd in (master, tty, reader, writer, response, result):
                        os.close(fd)


if __name__ == "__main__":
    unittest.main()
