import asyncio

import pytest

from ai_memory.store import Store
from mem_backend import Backend

_UPLOAD = {"phase": "upload", "segment_id": "SEG-001", "tasks_processed": 0, "tasks_total": 4}
_INDEX = {
    "phase": "readiness",
    "segment_id": "SEG-001",
    "tasks_processed": 1,
    "tasks_completed": 0,
    "tasks_total": 4,
    "upload_bytes_acknowledged": 8192,
    "upload_seconds": 2,
    "docs_write_bytes_acknowledged": 2048,
    "docs_write_seconds": 0.5,
}


def test_snapshot_conflict_explains_that_the_archive_was_retained():
    pytest.importorskip("textual")
    from mem import sync_failure_text

    assert sync_failure_text({"reason": "outbound_snapshot_conflict", "segment_id": "SEG-001"}) == (
        "SEG-001 · Баталгаажуулсан хуулбар зөрсөн тул илгээгээгүй. Архивыг хэвээр үлдээсэн."
    )


def test_rates_do_not_imply_known_percent_or_unsigned_ack():
    pytest.importorskip("textual")
    from mem import sync_progress_lines

    uncounted = {"phase": "upload", "docs_write_bytes_acknowledged": 8192, "docs_write_seconds": 2}
    assert sync_progress_lines(uncounted) == [
        "Багцын нийт хэмжээ тодорхойгүй",
        "Docs · 8.0 KiB · дундаж 4.0 KiB/с",
    ]
    assert sync_progress_lines(_UPLOAD) == [
        "Багц · 0/4 боловсруулсан · 0%",
        "Хурд · эхний баталгаажуулалт хүлээж байна",
    ]
    for pairs in (
        {"tasks_processed": 10, "tasks_total": 1},
        {"tasks_processed": True, "tasks_total": 1},
        {"tasks_processed": 0, "tasks_total": 0},
        {"docs_write_bytes_acknowledged": 0, "docs_write_seconds": 1},
        {"upload_bytes_acknowledged": 1, "upload_seconds": float("inf")},
        {"upload_bytes_acknowledged": 2**63, "upload_seconds": 1},
    ):
        assert sync_progress_lines({"phase": "readiness", **pairs}) == []
    for impossible in (True, -1, 2, "1"):
        assert sync_progress_lines(
            {**_INDEX, "tasks_completed": impossible}
        ) == sync_progress_lines(
            {key: value for key, value in _INDEX.items() if key != "tasks_completed"}
        )
    almost = {"tasks_processed": 999, "tasks_total": 1000}
    assert sync_progress_lines(almost)[0].endswith("99%")


@pytest.mark.parametrize("size", [(100, 24), (54, 24)])
async def test_textual_job_and_background_transfer_progress(tmp_path, size):
    pytest.importorskip("textual")
    from mem import JobDialog, Mem

    db = tmp_path / "archive.sqlite"
    with Store(db) as store:
        store.set_setting("notebook_id", "synthetic-id")

    class OfflineBackend(Backend):
        def __init__(self):
            super().__init__(db)
            self.ack = asyncio.Event()
            self.finish = asyncio.Event()
            self.sidecar = None

        def snapshot(self):
            snapshot = super().snapshot()
            if self.sidecar:
                snapshot["sync_activity"] = self.sidecar
            return snapshot

        async def call(self, operation, question="", *, on_progress=None):
            assert operation == "sync"
            on_progress(_UPLOAD)
            await self.ack.wait()
            on_progress(_INDEX)
            await self.finish.wait()
            return {"completed": 1, "deferred": 0}

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

    backend = OfflineBackend()
    app = OfflineMem(backend)

    def job_text():
        if isinstance(app.screen, JobDialog):
            return app.screen.query_one("#jbody").render().plain
        return ""

    async def until(pilot, condition):
        for _ in range(25):
            await pilot.pause(0.05)
            if condition():
                return
        raise AssertionError("Textual state did not update: " + job_text())

    async with app.run_test(size=size) as pilot:
        await until(pilot, lambda: not app.archive_loading)
        app.start_job("sync")
        await until(pilot, lambda: "0%" in job_text())
        assert "Илгээж" in job_text() or "илгээж" in job_text()
        assert "эхний баталгаажуулалт" in job_text()
        assert "KiB/с" not in job_text()
        backend.ack.set()
        await until(pilot, lambda: "25%" in job_text())
        assert "индексжихийг хүлээж" in job_text()
        assert "Дууссан · 0/4" in job_text()
        assert "Markdown · 8.0 KiB · дундаж 4.0 KiB/с" in job_text()
        assert "Docs · 2.0 KiB · дундаж 4.0 KiB/с" in job_text()
        assert "100%" not in job_text()
        await pilot.press("escape")
        metrics = app.q("#p-home .ptransfer")
        await until(pilot, lambda: "25%" in metrics.render().plain and metrics.region.height >= 4)
        assert metrics.region.bottom <= size[1]
        assert "Docs · 2.0 KiB · дундаж 4.0 KiB/с" in metrics.render().plain
        assert "Дууссан · 0/4" in metrics.render().plain
        backend.finish.set()
        await until(pilot, lambda: app.job.status == "done" and not metrics.display)

        # Simulate a sync started by another process, observed through snapshot activity.
        backend.sidecar = {**_INDEX, "upload_seconds": 0, "docs_write_seconds": 0.0}
        await app.refresh_archive(force=True)
        await until(pilot, lambda: metrics.display and "25%" in metrics.render().plain)
        assert "хүлээж" in app.q("#p-home .pstatus").render().plain
        background = metrics.render().plain
        assert "Дууссан · 0/4" in background
        assert "Markdown · 8.0 KiB" in background and "Docs · 2.0 KiB" in background
        assert "KiB/с" not in background
