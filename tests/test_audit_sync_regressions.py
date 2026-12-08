from types import SimpleNamespace

from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import auto_publish
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


async def test_link_is_local_only_until_opt_in_and_manual_sync_still_works(tmp_path, monkeypatch):
    launched = []
    monkeypatch.setattr(
        auto_publish,
        "subprocess",
        SimpleNamespace(
            Popen=lambda *a, **kw: launched.append(a), DEVNULL=auto_publish.subprocess.DEVNULL
        ),
    )
    path = tmp_path / "archive.sqlite"
    with Store(path) as store:
        store.ingest(conversation())
        store.set_setting("notebook_id", "synthetic-notebook")
        assert store.get_setting("tui_auto_sync") is None
        assert store.auto_sync_due() is None
        auto_publish.kick_sync(store)
        assert not launched
        remote = Remote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, store.workspace / "sync")
        assert (await engine.run_once())["completed"] == 1
        store.set_setting("tui_auto_sync", True)

    with Store(path, existing=True) as store:
        assert store.get_setting("tui_auto_sync") is True
        store.ingest(conversation(external_id="another"))
        assert store.auto_sync_due() == 0
        auto_publish.kick_sync(store)
        assert launched
        store.set_setting("tui_auto_sync", False)

    with Store(path, existing=True) as store:
        assert store.get_setting("tui_auto_sync") is False
        assert store.auto_sync_due() is None
        auto_publish.kick_sync(store)
        assert len(launched) == 1


async def test_unconfirmed_delete_remains_queued_across_reopen(tmp_path):
    class DelayedDelete(Remote):
        confirm = False

        async def delete(self, source_id):
            if not self.confirm:
                self.operations.append(("delete_ack", source_id))
                return
            await super().delete(source_id)

    remote = DelayedDelete()
    path = tmp_path / "archive.sqlite"
    with Store(path) as store:
        chat = conversation()
        store.ingest(chat)
        engine = SyncEngine(store, SegmentBuilder(store), remote, store.workspace / "sync")
        assert (await engine.run_once())["completed"] == 1
        (old_id,) = remote.sources
        chat["messages"][0]["text"] = "updated synthetic memory"
        store.ingest(chat)
        blocked = await engine.run_once()
        assert blocked["completed"] == 0
        assert [b["reason"] for b in blocked["blocked"]] == ["failed_source_cleanup"]
        assert blocked["status"]["sync_status"] != "up_to_date"
        assert old_id in remote.sources
        row = store.connection.execute(
            "SELECT stage,new_source_id FROM sync_jobs ORDER BY id DESC"
        ).fetchone()
        assert row["stage"] == "cleanup"
        replacement = row["new_source_id"]

    with Store(path, existing=True) as store:
        remote.confirm = True
        make_retries_due(store)
        engine = SyncEngine(store, SegmentBuilder(store), remote, store.workspace / "sync")
        done = await engine.run_once()
        assert done["completed"] == 1
        assert not done["blocked"]
        assert done["status"]["sync_status"] == "up_to_date"
        assert set(remote.sources) == {replacement}
        assert sum(phase == "upload" for phase, _ in remote.operations) == 2


async def test_upload_reads_validated_bytes_not_later_workspace_changes(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation())
        directory = store.workspace / "sync"
        expected = []

        def edit_workspace(event):
            if (
                event["phase"] == "reconcile"
                and event.get("segment_id") == "SEG-001"
                and not expected
            ):
                (path,) = directory.glob("*.md")
                expected.append(path.read_bytes())
                path.write_bytes(b"synthetic local editor write")

        class ObserveStage(Remote):
            async def upload(self, path, title):
                self.stage = path
                assert path.parent != directory
                assert path.parent.stat().st_mode & 0o777 == 0o700
                assert path.stat().st_mode & 0o777 == 0o600
                return await super().upload(path, title)

        remote = ObserveStage()
        engine = SyncEngine(
            store, SegmentBuilder(store), remote, directory, progress=edit_workspace
        )
        result = await engine.run_once()
        assert result["completed"] == 1
        assert (next(iter(remote.sources.values()))["text"].encode("utf-8")) == expected[0]
        assert not remote.stage.exists()
