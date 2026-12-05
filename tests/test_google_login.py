"""Unified Google entry points with no real browser profile or provider access."""

import json
from contextlib import contextmanager
from pathlib import Path

import pytest

from ai_memory import notebook, web_docs_background
from ai_memory.cli import main
from ai_memory.store import Store
from ai_memory.web_docs_transport import DocsWebError

SYNTHETIC_SESSION = {
    "cookies": [{"value": "synthetic-test-session"}],
    "notebooklm": {"account": {"authuser": 2, "email": "profile@example.test"}},
}
AUTOMATION_FLAGS = {"docs_web_session": None, "tui_auto_sync": False}


@pytest.fixture
def google(tmp_path, monkeypatch):
    calls = []
    staged = tmp_path / "staged.json"
    result = {"docs_error": None, "notebook_error": None}

    @contextmanager
    def browser(profile, account):
        calls.append(("import", profile, account))
        staged.write_text(json.dumps(SYNTHETIC_SESSION), encoding="utf-8")
        try:
            yield staged
        finally:
            staged.unlink()

    async def inspect(storage, notebook_id, *, account, bound):
        assert storage == staged
        assert json.loads(storage.read_text()) == SYNTHETIC_SESSION
        calls.append(("notebook", notebook_id, account, bound))
        if result["notebook_error"]:
            raise result["notebook_error"]
        return dict(
            id=notebook_id,
            configured=True,
            connected=True,
            title="Fixture",
            account="profile@example.test",
            ready_sources=0,
            role="owner",
            can_write=True,
            checked_at="2026-01-02",
        ), []

    class FakeDocs:
        def __init__(self, storage):
            self.path = storage

        async def release(self):
            calls.append(("close",))

        async def call(self, action):
            assert self.path == staged
            assert json.loads(self.path.read_text()) == SYNTHETIC_SESSION
            calls.append(("docs", action))
            if result["docs_error"]:
                raise result["docs_error"]
            return {"status": "ready"}

    monkeypatch.setattr(notebook, "_brave_storage", browser)
    monkeypatch.setattr(notebook, "_inspect_notebook", inspect)
    monkeypatch.setattr(web_docs_background, "BackgroundDocsTransport", FakeDocs)
    return calls, result


def test_terminal_login_imports_once_and_does_not_enable_docs(google, tmp_path, capsys):
    calls, _ = google
    db = tmp_path / "one.sqlite"
    other_db = tmp_path / "two.sqlite"
    shared = tmp_path / "explicit-shared-session.json"
    shared.write_text("keep the external session")
    for path in (db, other_db):
        with Store(path) as store:
            store.set_setting("storage_path", str(shared))
            store.set_setting("notebook_id", "bound-notebook")
            store.set_setting("tui_auto_sync", False)

    assert (
        main(
            [
                "--db",
                str(db),
                "google-login",
                "--profile",
                "Profile 2",
                "--account",
                "profile@example.test",
            ]
        )
        == 0
    )
    response = json.loads(capsys.readouterr().out)
    assert response["notebook"]["connected"]
    assert response["google_docs"] == {"ready": True, "enabled": False}
    assert response["google_storage"] == {"scope": "archive_private", "previous_storage_kept": True}
    assert "synthetic-test-session" not in json.dumps(response)
    assert calls == [
        ("import", "Profile 2", "profile@example.test"),
        ("notebook", "bound-notebook", "profile@example.test", True),
        ("docs", "ping"),
        ("close",),
    ]
    with Store(db, existing=True) as store:
        saved = Path(store.get_setting("storage_path"))
        assert saved.parent == store.workspace
        assert saved.stat().st_mode & 0o777 == 0o600
        assert json.loads(saved.read_text()) == SYNTHETIC_SESSION
        assert {key: store.get_setting(key) for key in AUTOMATION_FLAGS} == AUTOMATION_FLAGS
    with Store(other_db, existing=True) as store:
        assert store.get_setting("storage_path") == str(shared)
    assert shared.read_text() == "keep the external session"


@pytest.mark.parametrize("enabled", [False, True])
def test_docs_auth_failure_does_not_discard_valid_notebook_login(google, tmp_path, enabled):
    calls, result = google
    db = tmp_path / "archive.sqlite"
    result["docs_error"] = DocsWebError("docs_web_auth_required")
    with Store(db) as store:
        store.set_setting("notebook_id", "bound-notebook")
        if enabled:
            store.set_setting("docs_web_session", "background")
        store.set_setting(
            "sync_preflight_errors",
            [
                {"reason": "auth_required"},
                {"reason": "docs_web_auth_required"},
            ],
        )

    response = notebook.login_from_brave(db)
    assert response["notebook"]["connected"]
    assert response["google_docs"] == {
        "ready": False,
        "code": "docs_web_auth_required",
        "enabled": enabled,
    }
    assert calls[-2:] == [("docs", "ping"), ("close",)]
    with Store(db, existing=True) as store:
        original = Path(store.get_setting("storage_path"))
        assert original.is_file()
        assert bool(store.get_setting("docs_web_session")) == enabled
        assert store.get_setting("sync_preflight_errors") == [{"reason": "docs_web_auth_required"}]
    result["docs_error"] = None
    notebook.login_from_brave(db)
    with Store(db, existing=True) as store:
        assert store.get_setting("sync_preflight_errors") == []
        assert Path(store.get_setting("storage_path")).is_file()
    assert not original.exists()


def test_notebook_auth_failure_leaves_current_credentials_untouched(google, tmp_path):
    calls, result = google
    db = tmp_path / "archive.sqlite"
    shared = tmp_path / "external.json"
    shared.write_text("unchanged")
    result["notebook_error"] = notebook.NotebookLMAuthError()
    with Store(db) as store:
        store.set_setting("notebook_id", "bound-notebook")
        store.set_setting("storage_path", str(shared))
    with pytest.raises(notebook.NotebookLMAuthError):
        notebook.login_from_brave(db)
    with Store(db) as store:
        assert store.get_setting("storage_path") == str(shared)
    assert shared.read_text() == "unchanged"
    assert [call[0] for call in calls] == ["import", "notebook"]
