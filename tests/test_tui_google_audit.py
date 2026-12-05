"""Offline Textual prompt and real TUI child-worker coverage for Google settings."""

import sys
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.archive_lock import archive_lock
from ai_memory.store import Store
from ai_memory.web_docs_publication import DOCS_SETTING, enable_web_docs
from mem_backend import Backend

# The executable is real Python, and the TUI sends JSON through the normal
# child's stdin. Replace only provider boundaries so no browser/account is read.
_FAKE_GOOGLE = """
from contextlib import contextmanager
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from ai_memory import notebook, web_docs_background
from ai_memory.web_docs_transport import DocsWebError

@contextmanager
def fake_import(profile, account):
    with TemporaryDirectory() as root:
        staged = Path(root) / "storage.json"
        staged.write_text('{"cookies": [], "notebooklm": {"account": {"authuser": 2}}}')
        yield staged

async def fake_notebook(storage, notebook_id, **kwargs):
    return {
        "id": notebook_id, "configured": True, "connected": True,
        "title": "Synthetic Notebook", "account": "profile@example.test",
        "ready_sources": 1, "role": "owner", "can_write": True,
        "checked_at": "2026-12-05T00:00:00+00:00",
    }, []

async def fake_docs(storage):
    if Path(os.environ["AUDIT_DOCS_READY"]).exists():
        return {"ready": True}
    return {"ready": False, "code": "docs_web_auth_required"}

async def require_docs(storage):
    if not (await fake_docs(storage))["ready"]:
        raise DocsWebError("docs_web_auth_required")

notebook._brave_storage = fake_import
notebook._inspect_notebook = fake_notebook
web_docs_background.probe_docs_login = fake_docs
web_docs_background.require_docs_ready = require_docs

from ai_memory import cli
async def fake_sync(store, *, progress=None, automatic=False, archive_cold=False):
    assert automatic
    marker = Path(os.environ["AUDIT_DOCS_READY"])
    marker.with_suffix(".auto-attempted").touch()
    return {"automatic": "idle"}

cli.sync_archive = fake_sync
"""


@pytest.fixture
def google_home(tmp_path, monkeypatch):
    pytest.importorskip("textual")
    from mem import Mem

    class OfflineMem(Mem):
        # Tests request provider checks explicitly; timers cannot race the pilot.
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

    repo = Path(__file__).resolve().parents[1]
    ready = tmp_path / "docs-ready"
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path / "config"))
    monkeypatch.setenv("AUDIT_DOCS_READY", str(ready))
    monkeypatch.setenv("AI_MEMORY_PYTHON", sys.executable)
    monkeypatch.setenv("PYTHONPATH", f"{tmp_path}:{repo / 'src'}:{repo}")
    (tmp_path / "sitecustomize.py").write_text(_FAKE_GOOGLE, encoding="utf-8")
    db = tmp_path / "archive.sqlite"
    with Store(db) as store:
        store.set_setting("notebook_id", "synthetic")
    return OfflineMem(Backend(db)), db, ready


async def until(pilot, predicate):
    for _ in range(80):
        if predicate():
            return
        await pilot.pause(0.025)
    raise AssertionError("Textual settings did not reach the expected state")


async def command(app, pilot, value):
    prompt = app.query_one("#p-home .pinput")
    prompt.focus()
    prompt.value = value
    await pilot.press("enter")


async def wait_job(app, pilot):
    from mem import JobDialog

    await until(
        pilot,
        lambda: isinstance(app.screen, JobDialog) and app.job.status not in {"running", "stopping"},
    )


async def test_google_login_and_auto_preferences_do_not_enable_docs(google_home):
    app, db, ready = google_home
    async with app.run_test(size=(110, 40)) as pilot:
        await until(pilot, lambda: not app.archive_loading)
        await command(app, pilot, "/docs-connect")
        await wait_job(app, pilot)
        assert app.job.error_code == "docs_web_auth_required"
        with Store(db, existing=True) as store:
            assert not store.get_setting(DOCS_SETTING)

        await pilot.press("escape")
        await command(app, pilot, "/auto on")
        await until(pilot, lambda: app.auto_sync_preference)
        ready.touch()
        await command(app, pilot, "/login")
        await wait_job(app, pilot)
        assert app.notebook_status["connected"]
        with Store(db, existing=True) as store:
            assert store.get_setting("tui_auto_sync") is True
            assert not store.get_setting(DOCS_SETTING)
            assert Path(store.get_setting("storage_path")).is_file()

        await pilot.press("escape")
        await command(app, pilot, "/docs-connect")
        await wait_job(app, pilot)
        assert app.job.status == "done"
        with Store(db, existing=True) as store:
            assert store.get_setting(DOCS_SETTING) == "background"

        await pilot.press("escape")
        await command(app, pilot, "/auto off")
        await until(pilot, lambda: not app.auto_sync_preference)
        with Store(db, existing=True) as store:
            assert store.get_setting("tui_auto_sync") is False
            assert store.get_setting(DOCS_SETTING) == "background"


async def test_partial_docs_login_and_busy_notebook_keep_distinct_status(google_home):
    from mem import NotebookDialog, NotebookForm

    app, db, ready = google_home
    with Store(db, existing=True) as store:
        enable_web_docs(store, "background")
    async with app.run_test(size=(110, 40)) as pilot:
        await until(pilot, lambda: not app.archive_loading)
        await command(app, pilot, "/connect")
        await until(pilot, lambda: isinstance(app.screen, NotebookDialog))
        await pilot.click("#login")
        await until(pilot, lambda: isinstance(app.screen, NotebookForm))
        await pilot.click("#nb-submit")
        await wait_job(app, pilot)
        assert app.job.status == "partial"
        assert app.notebook_status["connected"]
        with Store(db, existing=True) as store:
            assert store.get_setting(DOCS_SETTING) == "background"

        await pilot.press("escape")
        await command(app, pilot, "/connect")
        await until(pilot, lambda: isinstance(app.screen, NotebookDialog))
        content = app.screen.query_one(".nb-text").render().plain
        assert "Docs" in content and "/login" in content
        assert "нэвтрэлт шаардлагатай" in content or "нэвтрэлт батлагдаагүй" in content

        await pilot.press("escape")
        with archive_lock(db):
            await app.refresh_notebook_status()
            assert app.notebook_status.get("connected") is True
            assert (app.notebook_status.get("error") or {}).get("code") != "auth_required"

        # The archive has both opted-in automatic publication and real pending
        # local work. A known Docs sign-out must hold attempts without toggling
        # the saved preference or discarding the queue.
        with Store(db, existing=True) as store:
            store.set_setting("tui_auto_sync", True)
            store.ingest(conversation())
        assert await app.refresh_archive(force=True)
        assert app.auto_sync_preference and app.auto_sync_due == 0
        await pilot.pause()
        assert not (app.job and app.job.automatic)
        marker = ready.with_suffix(".auto-attempted")
        assert not marker.exists()

        ready.touch()
        await command(app, pilot, "/login")
        await wait_job(app, pilot)
        assert app.notebook_status["connected"]
        await pilot.press("escape")
        app.poll_auto_sync()
        await until(pilot, marker.exists)
