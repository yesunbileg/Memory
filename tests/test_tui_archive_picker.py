import pytest
from test_store import conversation

from ai_memory import rust_terminal_session as terminal
from ai_memory.store import Store
from mem_backend import Backend


@pytest.mark.parametrize("outcome", [("pick", 0), ("cancel", None), ("interrupted", None), None])
async def test_archive_picker_reuses_ordinary_open_chat_and_never_replays(
    tmp_path, monkeypatch, outcome
):
    pytest.importorskip("textual")
    from mem import DialogSelect, Mem

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

    path = tmp_path / "archive.sqlite"
    with Store(path) as owner:
        chat_id = owner.ingest(conversation(title="Straße"))
    observed = []

    def capture(query, rows):
        assert query == "STRASSE"
        assert len(rows) == 1
        assert rows[0]["title"] == "Straße"
        assert chat_id not in repr(rows)
        return ("/native", b"fixture")

    monkeypatch.setattr(terminal, "prepare_archive_picker", capture)
    monkeypatch.setattr(terminal, "run_archive_picker", lambda *args: outcome)
    app = OfflineMem(Backend(path))
    monkeypatch.setattr(app, "open_chat", lambda cid: observed.append(cid))
    async with app.run_test(size=(54, 32)) as pilot:
        for _ in range(25):
            if not app.archive_loading:
                break
            await pilot.pause(0.05)
        assert not app.archive_loading
        app.run_cmd("archive", "STRASSE")
        await pilot.pause()
        assert isinstance(app.screen, DialogSelect) is (outcome is None)
        assert observed == ([chat_id] if outcome == ("pick", 0) else [])


def test_archive_picker_rejects_invalid_result_after_launch(monkeypatch):
    import os

    def bad_reply(packet, suspend, command, sender):
        assert command == "--archive-search-v1"
        os.write(sender, b'{"version":1,"selected":true}')
        return True

    monkeypatch.setattr(terminal, "_run_inline", bad_reply)
    assert terminal.run_archive_picker(("/native", b"fixture"), 3, None) == (
        "interrupted",
        None,
    )
