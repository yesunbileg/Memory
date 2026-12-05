import pytest
from test_store import conversation
from test_sync import Remote

from ai_memory.auto_publish import STARTED_AT
from ai_memory.cli import sync_archive
from ai_memory.store import Store


@pytest.mark.parametrize("disabled_during", ["due_check", "adapter_construction"])
async def test_auto_off_after_due_does_not_start_provider_work(
    tmp_path, monkeypatch, disabled_during
):
    path = tmp_path / "archive.sqlite"
    calls = []

    class TracedRemote(Remote):
        async def list_sources(self):
            calls.append("inventory")
            return await super().list_sources()

        async def close(self):
            calls.append("close")

    remote = TracedRemote()
    with Store(path) as store, Store(path, existing=True) as writer:
        store.set_setting("notebook_id", "fixture-notebook")
        store.set_setting("tui_auto_sync", True)
        store.ingest(conversation())
        original_due = store.auto_sync_due

        def due_after_concurrent_stop():
            due = original_due()
            assert due == 0
            if disabled_during == "due_check":
                writer.set_setting("tui_auto_sync", False)
            return due

        def adapter(*_args):
            calls.append("construct")
            if disabled_during == "adapter_construction":
                writer.set_setting("tui_auto_sync", False)
            return remote

        monkeypatch.setattr(store, "auto_sync_due", due_after_concurrent_stop)
        monkeypatch.setattr("ai_memory.notebook.NotebookLMAdapter", adapter)
        result = await sync_archive(store, automatic=True)
        assert calls == ([] if disabled_during == "due_check" else ["construct", "close"])
        assert not remote.operations
        assert store.get_setting(STARTED_AT) is None
        assert result == {"automatic": "idle" if disabled_during == "due_check" else "stopped"}


async def test_auto_sync_setup_failure_still_records_debounce_attempt(tmp_path, monkeypatch):
    def adapter(*_args):
        raise ConnectionError("synthetic initialization failure")

    monkeypatch.setattr("ai_memory.notebook.NotebookLMAdapter", adapter)
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", "fixture-notebook")
        store.set_setting("tui_auto_sync", True)
        store.ingest(conversation())
        with pytest.raises(ConnectionError):
            await sync_archive(store, automatic=True)
        assert isinstance(store.get_setting(STARTED_AT), (int, float))
