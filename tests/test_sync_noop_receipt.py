import sqlite3
from contextlib import closing

from ai_memory.cli import sync_archive
from ai_memory.store import Store


async def test_unchanged_manual_sync_does_not_rewrite_preflight_receipt(tmp_path, monkeypatch):
    class NoRemoteWork:
        def __init__(self, *args):
            pass

        async def close(self):
            pass

    monkeypatch.setattr("ai_memory.notebook.NotebookLMAdapter", NoRemoteWork)
    database = tmp_path / "archive.sqlite"
    with Store(database) as store, closing(sqlite3.connect(database)) as observer:
        store.set_setting("notebook_id", "owned-synthetic")
        first = await sync_archive(store)
        assert first["completed"] == 0 and not first["blocked"]
        assert store.get_setting("sync_preflight_errors") == []
        data_version = observer.execute("PRAGMA main.data_version").fetchone()[0]

        second = await sync_archive(store)

        assert second == first
        assert observer.execute("PRAGMA main.data_version").fetchone()[0] == data_version
