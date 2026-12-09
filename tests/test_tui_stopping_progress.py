"""Exercise the visible stopping transition in the production job dialog."""

import os
import select
import struct
import subprocess
import sys
import time
from pathlib import Path

import pytest


@pytest.mark.skipif(sys.platform != "linux", reason="real Linux PTY")
@pytest.mark.parametrize("width", [54, 100])
def test_stopping_sync_replaces_stale_batch_percentage(tmp_path, width):
    import fcntl
    import pty
    import termios

    root = Path(__file__).resolve().parents[1]
    runner = tmp_path / "stopping_tui.py"
    runner.write_text(
        """\
import sys
import time
from pathlib import Path

from ai_memory.store import Store
from mem import Job, JobDialog, Mem, Step, _sync_phase_label
from mem_backend import Backend

db = Path(sys.argv[1])
with Store(db):
    pass

class OfflineApp(Mem):
    def poll_connection(self):
        pass

    def poll_notebook(self):
        pass

    def on_mount(self):
        super().on_mount()
        event = {"phase": "readiness", "tasks_processed": 2, "tasks_total": 3}
        self.job = Job("Sync", [
            Step("Локал архив унших", state="done"),
            Step("NotebookLM", state="running", detail=_sync_phase_label(event), progress=event),
        ])
        self.push_screen(JobDialog(lambda: self.job))
        # Observe actual periodic dialog refreshes rather than assuming
        # both independent timers run on time under CPU contention.
        self.deadline = time.monotonic() + 10
        self.set_timer(0.1, self.request_stop)

    def request_stop(self):
        body = self.screen.query_one("#jbody").render().plain
        if "66%" not in body or "индексжихийг хүлээж" not in body:
            assert time.monotonic() < self.deadline, body
            self.set_timer(0.1, self.request_stop)
            return
        self.job.status = "stopping"
        self.deadline = time.monotonic() + 10
        self.set_timer(0.1, self.finish)

    def finish(self):
        body = self.screen.query_one("#jbody").render().plain
        bar = self.screen.query_one("#jbar").render().plain
        if "Зогсоож байна" not in bar:
            assert time.monotonic() < self.deadline, bar
            self.set_timer(0.1, self.finish)
            return
        assert "66%" not in body, body
        assert "индексжихийг хүлээж" not in body, body
        assert "Зогсоож байна" in bar, bar
        self.exit("STOPPING_UI_VERIFIED")

result = OfflineApp(Backend(db=db)).run()
if result != "STOPPING_UI_VERIFIED":
    raise SystemExit(1)
print(result)
""",
        encoding="utf-8",
    )
    parent, child = pty.openpty()
    fcntl.ioctl(child, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
    env = os.environ | {"TERM": "xterm-256color", "PYTHONPATH": f"{root / 'src'}:{root}"}
    proc = subprocess.Popen(
        [sys.executable, str(runner), str(tmp_path / "fixture.sqlite")],
        stdin=child,
        stdout=child,
        stderr=child,
        env=env,
    )
    os.close(child)
    output = bytearray()
    try:
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if not select.select([parent], [], [], 0.1)[0]:
                continue
            try:
                data = os.read(parent, 65536)
            except OSError:
                break
            if not data:
                break
            output.extend(data)
            assert len(output) < 512 * 1024
        assert proc.wait(timeout=1) == 0, output[-4096:].decode(errors="replace")
        assert b"66%" in output
        assert "Зогсоож байна".encode() in output
        assert b"STOPPING_UI_VERIFIED" in output
    finally:
        os.close(parent)
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=2)
