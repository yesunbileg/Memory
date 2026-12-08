import pytest
from test_store import conversation

from ai_memory.native import register
from ai_memory.store import Store
from mem_backend import Backend, BackendError


def create_chat(path, text):
    data = conversation()
    data["messages"][0]["text"] = text
    with Store(path) as store:
        store.ingest(data)


def test_native_registration_status_does_not_infer_unpaired_from_default_profile(
    tmp_path, monkeypatch
):
    monkeypatch.setenv("XDG_CONFIG_HOME", str(tmp_path / "default-config"))
    db = tmp_path / "archive.sqlite"
    profile = tmp_path / "custom-brave"
    result = register(db, "a" * 32, "brave", profile)
    assert result["auto_connect"] is True
    assert list((profile / "NativeMessagingHosts").glob("org.ai_memory.archive_*.json"))
    backend = Backend(db)
    assert backend.connection()["state"] == "unknown"
    register(db, "a" * 32, "brave")
    connection = backend.connection()
    assert connection["state"] == "registered"
    assert connection["browsers"] == ["Brave"]


@pytest.mark.parametrize("width", [140, 54])
async def test_textual_reader_clears_on_replacement_deletion_but_preserves_explicit_busy(
    tmp_path, monkeypatch, width
):
    pytest.importorskip("textual")
    from mem import ChatDialog, Mem

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

    db = tmp_path / "archive.sqlite"
    replacement = tmp_path / "replacement.sqlite"
    create_chat(db, "ORIGINAL_CONTENT")
    create_chat(replacement, "REPLACED_CONTENT")
    backend = Backend(db)
    (old_chat,) = backend.snapshot()["chats"]
    (new_chat,) = Backend(replacement).snapshot()["chats"]
    assert old_chat == new_chat
    app = OfflineMem(backend)

    async def until(pilot, condition):
        for _ in range(25):
            await pilot.pause(0.05)
            if condition():
                return
        raise AssertionError("Textual state did not update")

    async with app.run_test(size=(width, 42)) as pilot:
        await until(pilot, lambda: not app.archive_loading)
        app.open_provider("Codex")
        if width < 100:
            app.show_chat(old_chat["id"], dialog=True)
            await until(pilot, lambda: isinstance(app.screen, ChatDialog))
        await until(pilot, lambda: "ORIGINAL_CONTENT" in app.export_screenshot())
        with monkeypatch.context() as m:

            def busy():
                raise BackendError("busy", code="archive_busy")

            m.setattr(backend, "snapshot", busy)
            assert not await app.refresh_archive(force=True)
            await until(pilot, lambda: "ORIGINAL_CONTENT" in app.export_screenshot())
            assert "өмнөх мэдээлэл" in app.archive_state
            if width < 100:
                assert "Өмнөх" in app.screen.query_one("#dtitle").render().plain
        replacement.replace(db)
        assert await app.refresh_archive(force=True)
        if width < 100:
            await until(pilot, lambda: not isinstance(app.screen, ChatDialog))
            app.show_chat(new_chat["id"], dialog=True)
        await until(pilot, lambda: "REPLACED_CONTENT" in app.export_screenshot())
        assert "ORIGINAL_CONTENT" not in app.export_screenshot()
        db.unlink()
        assert not await app.refresh_archive(force=True)
        await pilot.pause()
        assert app.archive_error_code == "archive_missing"
        assert not app.chats and not app.chat_index and not app.sel
        assert not isinstance(app.screen, ChatDialog)
        assert "REPLACED_CONTENT" not in app.export_screenshot()
