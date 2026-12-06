import pytest
from test_rust_terminal_preview import rust_terminal  # noqa: F401
from test_store import conversation

from ai_memory import rust_terminal_session as terminal
from ai_memory.store import Store
from mem_backend import Backend


@pytest.mark.parametrize("width", [30, 50, 72, 100, 160])
def test_native_help_frame_preserves_every_command_and_shortcut(
    width,
    rust_terminal,  # noqa: F811
    monkeypatch,
):
    pytest.importorskip("textual")
    from mem import COMMANDS, HELP_NOTE, HELP_SHORTCUT_TITLE, HELP_SHORTCUTS, Mem

    monkeypatch.setattr(terminal, "bundled_helper", lambda _: rust_terminal)
    native = terminal.render_help_frame(
        width,
        [(c.category, "/" + c.name, c.desc) for c in COMMANDS],
        HELP_SHORTCUT_TITLE,
        HELP_SHORTCUTS,
        HELP_NOTE,
    )
    assert native is not None
    assert (
        "\n".join(left + right for _, left, right in native) == Mem._legacy_help_body(width).plain
    )


@pytest.mark.parametrize("native_supported", [False, True])
async def test_help_modal_retains_close_keys_and_renders_once_per_width(
    tmp_path, monkeypatch, native_supported
):
    pytest.importorskip("textual")
    from mem import DialogInfo, Mem

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

    path = tmp_path / "help.sqlite"
    with Store(path) as store:
        store.ingest(conversation())
    calls = []

    def native(width, commands, title, shortcuts, note):
        calls.append(width)
        return [("heading", "Native fixture", "")] if native_supported else None

    monkeypatch.setattr(terminal, "render_help_frame", native)
    app = OfflineMem(Backend(path))
    async with app.run_test(size=(54, 32)) as pilot:
        app.run_cmd("help")
        await pilot.pause()
        assert isinstance(app.screen, DialogInfo)
        original = app.screen
        original.refresh_body()
        original.refresh_body()
        assert len(calls) == 1
        await pilot.press("pagedown", "home", "escape")
        assert not isinstance(app.screen, DialogInfo)
        app.run_cmd("help")
        await pilot.pause()
        assert isinstance(app.screen, DialogInfo)
        assert len(calls) == (1 if native_supported else 2)
        await pilot.press("enter")
        assert not isinstance(app.screen, DialogInfo)
        app.run_cmd("help", "textual")
        await pilot.pause()
        assert isinstance(app.screen, DialogInfo)
        assert "Native fixture" not in app.screen.query_one("#ibody").render().plain
        await pilot.press("q")
        assert not isinstance(app.screen, DialogInfo)
