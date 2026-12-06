import pytest
from test_store import conversation

from ai_memory import rust_terminal_session as terminal
from ai_memory.store import Store
from mem_backend import Backend


@pytest.mark.parametrize(
    ("choice", "selected", "modal"),
    [
        (("apply", [1]), {"Claude"}, False),
        (("apply", []), {"ChatGPT", "Claude", "Gemini", "Codex"}, False),
        (("cancel", []), {"ChatGPT", "Claude", "Gemini", "Codex"}, False),
        (("interrupted", []), {"ChatGPT", "Claude", "Gemini", "Codex"}, False),
        (None, {"ChatGPT", "Claude", "Gemini", "Codex"}, True),
    ],
)
async def test_provider_picker_commits_only_explicit_valid_selection(
    tmp_path, monkeypatch, choice, selected, modal
):
    pytest.importorskip("textual")
    from mem import DialogSelect, Mem

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

    path = tmp_path / "provider.sqlite"
    with Store(path) as owner:
        owner.ingest(conversation())
    monkeypatch.setattr(terminal, "prepare_provider_picker", lambda _: ("/native", b"fixture"))
    monkeypatch.setattr(terminal, "run_provider_picker", lambda *args: choice)
    app = OfflineMem(Backend(path))
    async with app.run_test(size=(54, 32)) as pilot:
        for _ in range(25):
            if not app.archive_loading:
                break
            await pilot.pause(0.05)
        assert not app.archive_loading
        app.run_cmd("codex")
        app.run_cmd("provider")
        await pilot.pause()
        assert isinstance(app.screen, DialogSelect) is modal
        assert app.providers == selected
        assert app.cur_prov == ("Claude" if choice == ("apply", [1]) else "Codex")
        if not modal:
            app.run_cmd("provider", "textual")
            await pilot.pause()
            assert isinstance(app.screen, DialogSelect)


@pytest.mark.parametrize(
    ("raw", "expected"),
    [
        (b'{"version":1,"marked":[0,2]}', ("apply", [0, 2])),
        (b'{"version":1,"marked":[]}', ("apply", [])),
        (b'{"version":1,"marked":null}', ("cancel", [])),
        (b'{"version":1,"marked":[1,1]}', ("interrupted", [])),
        (b'{"version":1,"marked":[true]}', ("interrupted", [])),
        (b'{"version":1,"marked":[3]}', ("interrupted", [])),
        (b'{"version":1,"marked":[2,0]}', ("interrupted", [])),
        (b'{"version":1,"marked":[],"marked":[0]}', ("interrupted", [])),
    ],
)
def test_choice_pipe_never_replays_malformed_output(monkeypatch, raw, expected):
    import os

    def run(prepared, suspend, command, sender):
        assert command == "--provider-picker-v1"
        os.write(sender, raw)
        return True

    monkeypatch.setattr(terminal, "_run_inline", run)
    assert terminal.run_provider_picker(("/native", b"fixture"), 3, None) == expected
