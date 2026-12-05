import asyncio
from pathlib import Path

import pytest

from mem_backend import Backend, Citation


@pytest.mark.parametrize("width", [54, 100])
@pytest.mark.parametrize("has_citations", [False, True])
async def test_indexing_progress_reaches_terminal_cells(width, request, has_citations):
    pytest.importorskip("textual")
    from mem import JobDialog, Mem

    class OfflineBackend(Backend):
        def __init__(self):
            super().__init__(Path("/nonexistent/synthetic-tui-unused.sqlite"))
            self.release = asyncio.Event()

        def snapshot(self):
            return {
                "chats": [],
                "status": {"notebook_configured": True},
                "auto_sync_preference": False,
                "connection": {},
            }

        def background_sync_timer_active(self):
            return False

        async def call(self, operation, question="", *, on_progress=None):
            assert operation == "sync"
            on_progress(
                {
                    "phase": "readiness",
                    "segment_id": "SEG-001",
                    "tasks_processed": 2,
                    "tasks_total": 5,
                    "tasks_completed": 1,
                    "upload_bytes_acknowledged": 8192,
                    "upload_seconds": 2,
                    "docs_write_bytes_acknowledged": 2048,
                    "docs_write_seconds": 0.5,
                }
            )
            await self.release.wait()
            return {"completed": 1, "deferred": 0}

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

    def cells():
        update = app.screen._compositor.render_full_update()
        return "\n".join("".join(strip.text for strip in line) for line in update.strips)

    async def until(pilot, condition):
        for _ in range(30):
            await pilot.pause(0.05)
            if condition():
                return
        assert condition()

    backend = OfflineBackend()
    app = OfflineMem(backend)
    async with app.run_test(size=(width, 24)) as pilot:
        try:
            await until(pilot, lambda: not app.archive_loading)
            if has_citations:
                app.ask_messages.append(
                    {"sources": [Citation("A saved excerpt", "dummy", 1, passage="Local excerpt.")]}
                )
                app.q("#home").remove_class("empty")
                for prompt in app.prompts:
                    prompt.refresh_meta()
            app.start_job("sync")
            await until(
                pilot,
                lambda: (
                    isinstance(app.screen, JobDialog)
                    and app.job.steps[-1].progress.get("phase") == "readiness"
                ),
            )
            for mode in ("modal", "footer"):
                await pilot.pause(0.25)
                rendered = cells()
                request.node.add_report_section("call", f"{width}-column {mode}", rendered)
                assert "индексжихийг хүлээж" in rendered or "Индекс хүлээж байна" in rendered
                assert "Багц · 2/5 боловсруулсан · 40%" in rendered
                assert "Дууссан · 1/5" in rendered
                assert "Markdown · 8.0 KiB · дундаж 4.0 KiB/с" in rendered
                assert "Docs · 2.0 KiB · дундаж 4.0 KiB/с" in rendered
                assert "100%" not in rendered
                assert app.job.status == "running"
                if mode == "modal":
                    await pilot.press("escape")
        finally:
            backend.release.set()
            await until(pilot, lambda: app.job is None or app.job.status != "running")


@pytest.mark.parametrize("width", [54, 100])
async def test_foreground_sync_progress_cannot_follow_replaced_archive(tmp_path, width):
    pytest.importorskip("textual")
    from test_store import conversation

    from ai_memory.store import Store
    from mem import JobDialog, Mem

    path = tmp_path / "archive.sqlite"
    replacement = tmp_path / "replacement.sqlite"
    for archive, label in ((path, "old"), (replacement, "new")):
        with Store(archive) as store:
            store.ingest(conversation(external_id=label))

    class PausedSync(Backend):
        callback = None

        def __init__(self):
            super().__init__(path)
            self.release = asyncio.Event()

        async def call(self, operation, question="", *, on_progress=None):
            assert operation == "sync"
            self.callback = on_progress
            on_progress(
                {
                    "phase": "readiness",
                    "tasks_processed": 2,
                    "tasks_total": 5,
                    "tasks_completed": 1,
                    "upload_bytes_acknowledged": 8192,
                    "upload_seconds": 2,
                }
            )
            await self.release.wait()
            return {"completed": 1}

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

    backend = PausedSync()
    app = OfflineMem(backend)

    def cells():
        update = app.screen._compositor.render_full_update()
        return "\n".join("".join(strip.text for strip in line) for line in update.strips)

    async def until(pilot, condition):
        for _ in range(30):
            await pilot.pause(0.05)
            if condition():
                return
        assert condition()

    async with app.run_test(size=(width, 24)) as pilot:
        try:
            await until(pilot, lambda: not app.archive_loading)
            app.start_job("sync")
            await until(pilot, lambda: "8.0 KiB" in cells())
            generation = app.archive_generation
            replacement.replace(path)
            assert await app.refresh_archive(force=True)
            assert app.archive_generation > generation
            # Let the old transport settle; do not start another.
            assert app.job.status == "running"
            assert not app.job.steps[-1].progress
            # A final callback from the old worker must not relabel the new archive.
            backend.callback(
                {
                    "phase": "upload",
                    "tasks_processed": 4,
                    "tasks_total": 5,
                    "tasks_completed": 3,
                    "upload_bytes_acknowledged": 16384,
                    "upload_seconds": 2,
                }
            )
            assert not app.job.steps[-1].progress
            for view in ("modal", "footer"):
                await pilot.pause(0.15)
                assert "KiB" not in cells()
                assert "Багц" not in cells()
                assert "Архив солигдсон" in cells()
                if view == "modal":
                    assert isinstance(app.screen, JobDialog)
                    await pilot.press("escape")
        finally:
            backend.release.set()
            await until(pilot, lambda: app.job.status != "running")
        assert app.job.error_code == "archive_changed"


async def test_status_timer_ignores_partially_unmounted_prompt_during_shutdown(tmp_path):
    pytest.importorskip("textual")
    from mem import Mem

    class OfflineBackend(Backend):
        def snapshot(self):
            return {
                "chats": [],
                "status": {"notebook_configured": True},
                "auto_sync_preference": False,
                "connection": {},
            }

        def background_sync_timer_active(self):
            return False

    class ClosingMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

        async def _close_all(self):
            try:
                prompt = self.prompts[0]
                assert not self.is_running
                await prompt.query_one(".ptransfer").remove()
                assert prompt.query_one(".pstatus")
                assert not list(prompt.query(".ptransfer"))
                self.spin = 11
                self._tick()
                assert self.spin == 11
            finally:
                await super()._close_all()

    app = ClosingMem(OfflineBackend(tmp_path / "unused.sqlite"))
    async with app.run_test(size=(100, 24)) as pilot:
        await pilot.pause()


@pytest.mark.parametrize("width", [54, 100])
async def test_background_status_fits_after_citation_sidebar_lays_out(tmp_path, width):
    pytest.importorskip("textual")
    from ai_memory.archive_lock import archive_lock
    from ai_memory.store import Store
    from ai_memory.sync_activity import sync_activity
    from mem import Mem

    archive = tmp_path / "archive.sqlite"
    with Store(archive) as store:
        store.set_setting("notebook_id", "synthetic-notebook")

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

        def _tick(self):
            # Verify the first laid-out render, not incidental repair by the timer.
            pass

    app = OfflineMem(Backend(archive))
    async with app.run_test(size=(width, 24)) as pilot:
        for _ in range(30):
            if not app.archive_loading:
                break
            await pilot.pause(0.05)
        assert not app.archive_loading
        with archive_lock(archive), sync_activity(archive, automatic=True) as publish:
            publish(
                {
                    "phase": "readiness",
                    "segment_id": "SEG-001",
                    "batch_id": 1,
                    "tasks_processed": 2,
                    "tasks_completed": 1,
                    "tasks_total": 5,
                    "upload_bytes_acknowledged": 8192,
                    "upload_seconds": 2,
                    "docs_write_bytes_acknowledged": 2048,
                    "docs_write_seconds": 0,
                }
            )
            assert await app.refresh_archive(force=True)
            app.ask_messages.append(
                {"sources": [Citation("A saved excerpt", "dummy", 1, passage="Local excerpt.")]}
            )
            app.q("#home").remove_class("empty")
            for prompt in app.prompts:
                prompt.refresh_meta()
            app.refresh_all()
            await pilot.pause()
            update = app.screen._compositor.render_full_update()
            cells = "\n".join("".join(strip.text for strip in line) for line in update.strips)
            assert "индексжихийг хүлээж" in cells or "Индекс хүлээж байна" in cells, cells
            assert "Багц · 2/5 боловсруулсан · 40%" in cells
            assert "Дууссан · 1/5" in cells
            assert "Markdown · 8.0 KiB · дундаж 4.0 KiB/с" in cells
            assert "Docs · 2.0 KiB" in cells and "Docs · 2.0 KiB · дундаж" not in cells
