import pytest
from test_store import conversation

from ai_memory import rust_terminal_session as terminal
from ai_memory.store import Store
from mem_backend import Backend


@pytest.mark.parametrize("spawned", [False, True])
async def test_reader_uses_legacy_only_before_native_launch(tmp_path, monkeypatch, spawned):
    pytest.importorskip("textual")
    from mem import ChatDialog, Mem

    class OfflineMem(Mem):
        def poll_notebook(self):
            pass

        def poll_connection(self):
            pass

    path = tmp_path / "reader.sqlite"
    with Store(path) as owner:
        owner.ingest(conversation())
    calls = []

    def preflight(*args):
        calls.append("prepare")
        return ("/native", b"fixture") if spawned else None

    def interrupted(*args):
        calls.append("started")
        return False

    monkeypatch.setattr(terminal, "prepare_inline_reader", preflight)
    monkeypatch.setattr(terminal, "run_inline_reader", interrupted)
    app = OfflineMem(Backend(path))
    async with app.run_test(size=(54, 32)) as pilot:
        for _ in range(25):
            if not app.archive_loading:
                break
            await pilot.pause(0.05)
        assert not app.archive_loading
        app.run_cmd("codex")
        app.run_cmd("reader")
        await app.workers.wait_for_complete()
        await pilot.pause()
        assert isinstance(app.screen, ChatDialog) is not spawned
        assert calls == (["prepare", "started"] if spawned else ["prepare"])
