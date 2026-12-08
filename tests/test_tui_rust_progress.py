"""Real Rust bridge tests for the existing Textual sync-progress review."""

import asyncio
import os
from pathlib import Path

import pytest

from mem_backend import Backend

EVENT = {
    "phase": "readiness",
    "tasks_processed": 1,
    "tasks_total": 4,
    "upload_bytes_acknowledged": 8192,
    "upload_seconds": 2,
    "segment_id": "SECRET_DO_NOT_PASS_TO_RUST",
    "auth": "SECRET_DO_NOT_PASS_TO_RUST",
}
EXPECTED = [
    "Багц · 1/4 боловсруулсан · 25%",
    "Markdown · 8.0 KiB · дундаж 4.0 KiB/с",
]


@pytest.fixture
def rust_progress_bin():
    path = os.environ.get("AI_MEMORY_RUST_PROGRESS_TEST_BIN")
    if not path:
        pytest.skip("set AI_MEMORY_RUST_PROGRESS_TEST_BIN to test actual compiled Rust")
    result = Path(path)
    assert result.is_absolute() and result.is_file()
    return result


async def test_real_rust_progress_does_not_open_archive(tmp_path, rust_progress_bin):
    db = tmp_path / "archive.sqlite"
    backend = Backend(db=db, rust_progress_bin=rust_progress_bin)
    assert await asyncio.to_thread(backend.render_rust_progress, EVENT, show_batch=True) == EXPECTED
    assert (
        await asyncio.to_thread(backend.render_rust_progress, EVENT, show_batch=False)
        == EXPECTED[1:]
    )
    assert list(tmp_path.iterdir()) == []


def test_only_validated_local_metrics_can_enter_rust(tmp_path):
    from mem_backend import rust_progress_payload

    assert rust_progress_payload(EVENT) == {
        "phase": "readiness",
        "tasks_processed": 1,
        "tasks_total": 4,
        "upload_bytes_acknowledged": 8192,
        "upload_seconds": 2,
    }
    assert (
        rust_progress_payload(
            {"phase": "token", "tasks_total": 2**65, "upload_seconds": float("nan")}
        )
        == {}
    )


@pytest.mark.parametrize("width", [54, 100])
def test_existing_textual_tui_uses_rust_progress_in_linux_pty(tmp_path, rust_progress_bin, width):
    import fcntl
    import pty
    import select
    import struct
    import subprocess
    import sys
    import termios
    import time

    root = Path(__file__).resolve().parents[1]
    runner = tmp_path / "offline_tui.py"
    runner.write_text(
        """
import sys
from pathlib import Path
from ai_memory.store import Store
from mem import Mem
from mem_backend import Backend

archive = Path(sys.argv[1])
with Store(archive):
    pass

class OfflineBackend(Backend):
    def snapshot(self):
        result = super().snapshot()
        result["sync_activity"] = {
            "phase": "upload", "tasks_processed": 1, "tasks_total": 4,
            "upload_bytes_acknowledged": 8192, "upload_seconds": 2,
        }
        return result

class OfflineApp(Mem):
    def poll_connection(self):
        pass

    def poll_notebook(self):
        pass

    def on_mount(self):
        super().on_mount()
        self.set_interval(0.1, self.finish)

    def finish(self):
        if self._rust_progress_cache:
            metrics = self.q("#p-home .ptransfer").render().plain
            if "25%" in metrics and "8.0 KiB" in metrics:
                self.exit("RUST_PROGRESS_VISIBLE")

app = OfflineApp(OfflineBackend(db=archive, rust_progress_bin=Path(sys.argv[2])))
print(app.run())
""",
        encoding="utf-8",
    )
    parent, child = pty.openpty()
    fcntl.ioctl(child, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
    env = os.environ | {"TERM": "xterm-256color", "PYTHONPATH": f"{root / 'src'}:{root}"}
    proc = subprocess.Popen(
        [sys.executable, str(runner), str(tmp_path / "fixture.sqlite"), str(rust_progress_bin)],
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
            if len(output) > 512 * 1024:
                pytest.fail("terminal output exceeded test limit")
        assert proc.wait(timeout=1) == 0, output[-4096:].decode(errors="replace")
        assert b"RUST_PROGRESS_VISIBLE" in output
    finally:
        os.close(parent)
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=2)


@pytest.mark.parametrize("payload", [b"x" * 1025, b"[]", b"not json"])
def test_rust_formatter_rejects_bad_records_without_echoing(rust_progress_bin, payload):
    import subprocess

    result = subprocess.run(
        [rust_progress_bin, "--show-batch"],
        input=payload,
        capture_output=True,
        check=False,
        timeout=5,
    )
    assert result.returncode == 2
    assert result.stdout == result.stderr == b""


def test_missing_opt_in_formatter_stays_python_fallback(tmp_path):
    from mem import Mem, sync_progress_lines

    app = Mem(Backend(db=tmp_path / "archive.sqlite"))
    assert app.project_sync_progress(EVENT) == sync_progress_lines(EVENT) == EXPECTED
    assert not app._rust_progress_cache


async def test_real_rust_progress_keeps_success_and_both_transfer_rates(
    tmp_path, rust_progress_bin
):
    backend = Backend(db=tmp_path / "archive.sqlite", rust_progress_bin=rust_progress_bin)
    event = {
        **EVENT,
        "tasks_completed": 0,
        "docs_write_bytes_acknowledged": 2048,
        "docs_write_seconds": 0.5,
    }
    assert await asyncio.to_thread(backend.render_rust_progress, event, show_batch=True) == [
        EXPECTED[0],
        "Дууссан · 0/4",
        EXPECTED[1],
        "Docs · 2.0 KiB · дундаж 4.0 KiB/с",
    ]


async def test_zero_elapsed_preserves_acknowledged_bytes_without_fabricating_rate(
    tmp_path, rust_progress_bin
):
    from ai_memory.sync_activity import progress_fields
    from mem import sync_progress_lines

    event = {
        "phase": "upload",
        **progress_fields(
            {
                "batch_id": 1,
                "tasks_processed": 1,
                "tasks_total": 4,
                "tasks_completed": 0,
                "upload_bytes_acknowledged": 8192,
                "upload_seconds": 0,
                "docs_write_bytes_acknowledged": 2048,
                "docs_write_seconds": 0.0,
            }
        ),
    }
    backend = Backend(db=tmp_path / "archive.sqlite", rust_progress_bin=rust_progress_bin)
    for show_batch in (True, False):
        expected = [EXPECTED[0], "Дууссан · 0/4"] if show_batch else []
        expected += ["Markdown · 8.0 KiB", "Docs · 2.0 KiB"]
        assert sync_progress_lines(event, show_batch=show_batch) == expected
        assert backend.render_rust_progress(event, show_batch=show_batch) == expected
