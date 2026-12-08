"""Verify privacy refusal in the production sync dialog and dashboard."""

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
def test_sensitive_sync_warning_is_safe_and_actionable(tmp_path, width):
    import fcntl
    import pty
    import termios

    root = Path(__file__).resolve().parents[1]
    runner = tmp_path / "sensitive_tui.py"
    runner.write_text(
        """\
import sys
from pathlib import Path

from ai_memory.store import Store
from mem import JobDialog, Mem
from mem_backend import Backend

db = Path(sys.argv[1])
with Store(db) as store:
    store.set_setting("notebook_id", "synthetic")
blocked = {
    "reason": "SensitiveData",
    "message": "SYNTHETIC_REPORT_MUST_NOT_BE_ECHOED",
}

class OfflineBackend(Backend):
    def snapshot(self, *args, **kwargs):
        result = super().snapshot(*args, **kwargs)
        result["status"]["sync_preflight_errors"] = [blocked]
        return result

    async def call(self, operation, question="", *, on_progress=None):
        assert operation == "sync"
        return {"blocked": [blocked]}

class OfflineApp(Mem):
    def poll_connection(self):
        pass

    def poll_notebook(self):
        pass

    def on_mount(self):
        super().on_mount()
        self.set_interval(0.1, self.advance)

    def advance(self):
        if self.archive_loading:
            return
        if self.job:
            if self.job.status == "running":
                return
            assert isinstance(self.screen, JobDialog)
            body = self.screen.query_one("#jbody").render().plain
            if "Ажиллаж байна" in self.screen.query_one("#jbar").render().plain:
                return
            assert "Нууц утга илэрсэн тул синк саатлаа." in body, body
            assert "дахин импортлоно уу" in body, body
            assert "SensitiveData" not in body, body
            assert "SYNTHETIC_REPORT_MUST_NOT_BE_ECHOED" not in body
            self.exit("SENSITIVE_UI_VERIFIED")
            return
        assert self.notice()[0] == "dashboard", self.notice()
        self.refresh_dash()
        dashboard = self.q("#d-nb").render().plain
        assert "Нууц утга илэрсэн тул синк саатлаа." in dashboard, dashboard
        assert "дахин импортлоно уу" in dashboard, dashboard
        assert "SYNTHETIC_REPORT_MUST_NOT_BE_ECHOED" not in dashboard
        self.start_job("sync")

result = OfflineApp(OfflineBackend(db=db)).run()
if result != "SENSITIVE_UI_VERIFIED":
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
        deadline = time.monotonic() + 15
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
        assert "Нууц утга".encode() in output
        assert b"SYNTHETIC_REPORT_MUST_NOT_BE_ECHOED" not in output
        assert b"SENSITIVE_UI_VERIFIED" in output
    finally:
        os.close(parent)
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=2)
