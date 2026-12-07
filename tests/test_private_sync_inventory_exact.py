"""Exercise real SDK parsing and ordinary sync offline."""

from contextlib import asynccontextmanager

import pytest
from notebooklm._web.sources.listing import SourceLister
from test_bundled_inventory_warm import seed
from test_store import conversation
from test_sync import Remote

from ai_memory.notebook import NotebookLMAdapter, NotebookLMError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.parametrize("mode", ["malformed", "conflicting", "identical"])
async def test_sdk_inventory_does_not_normalize_away_uncertain_evidence(tmp_path, mode):
    source_id = "private-source-0"
    row = [[source_id], "sample title", [None, None, None, None, 2], [None, 2]]
    extra = {
        "malformed": ["incomplete"],
        "conflicting": [[source_id], "another title", [None, None, None, None, 2], [None, 1]],
        "identical": row,
    }[mode]

    class RPC:
        calls = 0

        async def rpc_call(self, *_args, **_kwargs):
            self.calls += 1
            return [[None, [row, extra]]]

    rpc = RPC()
    parser = SourceLister(rpc)

    @asynccontextmanager
    async def fake_client(_):
        yield type("SDK", (), {"sources": parser})()

    adapter = NotebookLMAdapter("fixture-notebook", client_factory=fake_client)
    try:
        with Store(tmp_path / "archive") as store:
            seed(store, 1)
            before = tuple(store.connection.iterdump())
            engine = SyncEngine(store, SegmentBuilder(store), adapter, tmp_path / "out")
            if mode == "identical":
                assert await engine._reconcile_mapped_sources() == []
                assert (
                    store.connection.execute("SELECT remote_state FROM source_receipts").fetchone()[
                        0
                    ]
                    == "ready"
                )
            else:
                with pytest.raises(NotebookLMError) as exc:
                    await engine._reconcile_mapped_sources()
                assert source_id not in str(exc.value)
                assert tuple(store.connection.iterdump()) == before
            assert rpc.calls == 1
    finally:
        await adapter.close()


@pytest.mark.parametrize("fill_after_delete", [False, True])
async def test_quota_retry_reuses_only_verified_post_delete_list(tmp_path, fill_after_delete):
    class Counted(Remote):
        def __init__(self):
            super().__init__()
            self.trace = []

        async def list_sources(self):
            self.trace.append("list")
            return await super().list_sources()

        async def delete(self, source_id):
            self.trace.append("delete")
            await super().delete(source_id)
            if fill_after_delete and source_id == "partial":
                self.sources["other-account-slot"] = {"title": "foreign", "ready": True}

        async def upload(self, path, title):
            self.trace.append("upload")
            return await super().upload(path, title)

    remote = Counted()
    with Store(tmp_path / "archive") as store:
        store.ingest(conversation())
        builder = SegmentBuilder(store)
        builder.build()
        engine = SyncEngine(store, builder, remote, tmp_path / "out")
        engine._enqueue()
        with store.connection:
            store.connection.execute(
                """UPDATE sync_jobs SET error='network_error',
                   old_source_ids='["partial"]' WHERE id=1"""
            )
            store.connection.execute("INSERT INTO registered_sources VALUES('partial')")
        title = store.connection.execute("SELECT title FROM sync_jobs WHERE id=1").fetchone()[0]
        remote.sources["partial"] = {"title": title, "ready": False}
        remote.sources.update(
            {f"foreign-{i}": {"title": "foreign", "ready": True} for i in range(49)}
        )
        result = await engine.run_once()
        assert remote.trace[:3] == ["list", "delete", "list"]
        if fill_after_delete:
            assert remote.trace == ["list", "delete", "list"]
            assert result["completed"] == 0
            assert "other-account-slot" in remote.sources
        else:
            assert remote.trace[3] == "upload"
            assert result["completed"] == 1
        assert all(f"foreign-{i}" in remote.sources for i in range(49))


@pytest.mark.parametrize("broken_inventory", [False, True])
async def test_docs_worker_starts_alongside_one_inventory_read(
    tmp_path, monkeypatch, broken_inventory
):
    import asyncio

    from ai_memory.web_docs_background import BackgroundDocsTransport
    from ai_memory.web_docs_publication import DocsPublisher, enable_web_docs

    started = asyncio.Event()
    finish = asyncio.Event()
    worker_ready = asyncio.Event()
    trace = []

    class Docs(BackgroundDocsTransport):
        async def _start_worker(self):
            trace.append("browser-start")
            started.set()
            try:
                await finish.wait()
            except asyncio.CancelledError:
                trace.append("browser-cancel")
                raise
            trace.append("browser-ready")
            worker_ready.set()

        async def _close_worker(self):
            trace.append("browser-close")

    class Notebook(Remote):
        async def list_sources(self):
            trace.append("inventory")
            await asyncio.wait_for(started.wait(), 1.0)
            if broken_inventory:
                raise NotebookLMError("synthetic inventory unavailable", "network_error")
            finish.set()
            return self.rows

    async def check_mirrors(self, inventory):
        assert inventory["private-source-0"]["ready"]
        await asyncio.wait_for(worker_ready.wait(), 1)
        trace.append("docs-check")
        return []

    monkeypatch.setattr(DocsPublisher, "reconcile_mirrors", check_mirrors)
    with Store(tmp_path / "archive") as store:
        store.set_setting("notebook_id", "fixture-notebook")
        enable_web_docs(store, 1)
        sources = seed(store, 1)
        notebook = Notebook()
        notebook.rows = sources
        with store.connection:
            store.connection.execute("INSERT INTO google_docs_publications VALUES('SEG-001',1,0,1)")
            store.connection.execute(
                """INSERT INTO google_docs_parts(segment_id,part,document_id,written_hash,indexed_hash)
                   VALUES('SEG-001',0,'fixture-doc','H','H')"""
            )
        before = tuple(store.connection.iterdump())
        engine = SyncEngine(
            store,
            SegmentBuilder(store),
            notebook,
            tmp_path / "out",
            docs_client=Docs(tmp_path / "unused-profile"),
        )
        if broken_inventory:
            with pytest.raises(NotebookLMError, match="inventory unavailable"):
                await engine._reconcile_mapped_sources()
            assert trace == ["inventory", "browser-start", "browser-cancel", "browser-close"]
            assert tuple(store.connection.iterdump()) == before
        else:
            assert await engine._reconcile_mapped_sources() == []
            assert trace == ["inventory", "browser-start", "browser-ready", "docs-check"]


async def test_single_failed_warm_attempt_is_reused_by_first_docs_call(tmp_path):
    import asyncio

    from ai_memory.web_docs_background import BackgroundDocsTransport
    from ai_memory.web_docs_transport import DocsWebError

    entered = asyncio.Event()
    attempts = 0

    class NoAuth(BackgroundDocsTransport):
        async def _start_worker(self):
            nonlocal attempts
            attempts += 1
            entered.set()
            raise DocsWebError("docs_web_auth_required", definitely_not_sent=True)

    client = NoAuth(tmp_path / "unused")
    async with client.overlap_reconciliation_start():
        await asyncio.wait_for(entered.wait(), 1)
        with pytest.raises(DocsWebError) as exc:
            await client._run_script(tmp_path / "unused-script")
        assert exc.value.code == "docs_web_auth_required"
        assert attempts == 1
