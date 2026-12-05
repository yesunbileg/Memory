import pytest

from ai_memory.store import Store
from ai_memory.web_docs_publication import enable_web_docs
from mem_backend import Backend


@pytest.mark.parametrize("size", [(140, 42), (54, 24), (40, 22)])
async def test_docs_auth_failure_stays_visible_and_login_button_fits(tmp_path, size):
    pytest.importorskip("textual")
    from mem import JobDialog, Mem, NotebookDialog

    path = tmp_path / "archive.sqlite"
    with Store(path) as store:
        store.set_setting("notebook_id", "sample")
        enable_web_docs(store, 1)
        store.set_setting("sync_preflight_errors", [{"reason": "docs_web_auth_required"}])

    class OfflineBackend(Backend):
        async def call(self, operation, question="", *, on_progress=None):
            assert operation == "login"
            return {
                "notebook": {"id": "sample", "connected": True, "can_write": True},
                "google_docs": {"ready": False, "enabled": True, "code": "docs_web_auth_required"},
            }

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

    async def until(pilot, condition):
        for _ in range(30):
            await pilot.pause(0.04)
            if condition():
                return
        raise AssertionError("TUI did not update")

    app = OfflineMem(OfflineBackend(path))
    async with app.run_test(size=size) as pilot:
        await until(pilot, lambda: not app.archive_loading)
        assert app.notice()[0] == "login"
        app.start_job("login")
        await until(
            pilot, lambda: isinstance(app.screen, JobDialog) and app.job.status != "running"
        )
        assert app.job.status == "partial"
        await until(pilot, lambda: "Docs" in app.screen.query_one("#jbar").render().plain)
        await pilot.press("escape")
        app.cmd_connect()
        await until(pilot, lambda: isinstance(app.screen, NotebookDialog))
        assert "Docs нэвтрэлт шаардлагатай" in app.screen.query_one(".nb-text").render().plain
        actions = app.screen.query_one(".nb-actions").region
        for action in ("login", "docs-connect", "check", "flow"):
            button = app.screen.query_one(f"#{action}")
            assert button.region.right <= actions.right
            assert button.region.bottom <= actions.bottom


async def test_flow_missing_archive_does_not_label_it_as_empty(tmp_path):
    pytest.importorskip("textual")
    from mem import Mem
    from mem_flow import FlowCanvas

    app = Mem(Backend(tmp_path / "missing.sqlite"))
    async with app.run_test(size=(54, 24)) as pilot:
        for _ in range(30):
            await pilot.pause(0.04)
            if not app.archive_loading:
                break
        assert app.archive_error_code == "archive_missing"
        app.cmd_flow()
        await pilot.pause()
        assert isinstance(app.screen, FlowCanvas)
        labels = app.screen.status_labels()
        assert labels["archive"] == "Архивын файл олдсонгүй"
        assert "0/0" not in labels["sync"]
        await pilot.press("escape")
        app.cmd_dashboard()
        await pilot.pause()
        assert "Архивын файл олдсонгүй" in app.q("#d-flow").render().plain
        assert "Хадгалсан чат · 0" not in app.q("#d-flow").render().plain


@pytest.mark.parametrize(
    "toml, expected",
    [
        ('[project]\nversion = "0.9.14"\n', "mem 0.9.14"),
        (None, "mem"),
        ("[[project", "mem"),
    ],
)
async def test_version_uses_selected_repository_and_does_not_guess(tmp_path, toml, expected):
    pytest.importorskip("textual")
    from mem import Mem

    backend = Backend(tmp_path / "missing.sqlite")
    backend.repo = tmp_path / "selected"
    backend.repo.mkdir()
    if toml is not None:
        (backend.repo / "pyproject.toml").write_text(toml)
    app = Mem(backend)
    async with app.run_test(size=(54, 24)) as pilot:
        await pilot.pause()
        assert app.q("#sb-ver").render().plain == expected


async def test_busy_check_keeps_last_verified_connection(tmp_path):
    pytest.importorskip("textual")
    from mem import Mem

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

    class BusyBackend(Backend):
        async def call(self, operation, question="", *, on_progress=None):
            assert operation == "check"
            return {"error": {"code": "archive_busy"}}

    db_path = tmp_path / "archive.sqlite"
    with Store(db_path) as store:
        store.set_setting("notebook_id", "sample")
    app = OfflineMem(BusyBackend(db_path))
    async with app.run_test(size=(54, 24)) as pilot:
        for _ in range(30):
            await pilot.pause(0.04)
            if not app.archive_loading:
                break
        app.update_notebook_status({"notebook": {"id": "sample", "connected": True}})
        await app.refresh_notebook_status()
        assert app.notebook_status["connected"] is True
        assert "архив завгүй" in app.notebook_label()[0]
        assert app.notice()[0] != "login"


async def test_auto_docs_auth_hold_preserves_preference_and_resumes(tmp_path):
    pytest.importorskip("textual")
    from mem import Mem

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

    path = tmp_path / "archive.sqlite"
    with Store(path) as store:
        store.set_setting("notebook_id", "sample")
        enable_web_docs(store, 1)
        store.set_setting("tui_auto_sync", True)
        store.set_setting("sync_preflight_errors", [{"reason": "docs_web_auth_required"}])

    app = OfflineMem(Backend(path))
    starts = []
    app.start_job = lambda kind, *_args: starts.append(kind)
    async with app.run_test(size=(54, 24)) as pilot:
        for _ in range(30):
            await pilot.pause(0.04)
            if not app.archive_loading:
                break
        app.auto_sync_due = 0
        app.poll_auto_sync()
        assert starts == []
        assert app.auto_sync is True and app.auto_sync_preference is True
        assert app.q("#sb-auto").render().plain == "Auto ON · /login"
        app.cmd_sync()
        assert starts == ["sync"]  # Manual retry still works.

        app.archive_status["sync_preflight_errors"] = []
        app.docs_login_status = {"ready": False, "code": "docs_web_auth_required"}
        app.poll_auto_sync()
        assert starts == ["sync"]
        app.docs_login_status = {"ready": False, "code": "docs_web_unavailable"}
        app.poll_auto_sync()
        assert starts == ["sync", "auto"]  # Not blocked by generic probe failures.
        app.docs_login_status = {"ready": True}
        app.poll_auto_sync()
        assert starts == ["sync", "auto", "auto"]
