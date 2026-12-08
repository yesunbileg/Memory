"""Run the installed sync job router against a disposable archive and fake transport."""

import os
import sqlite3
from pathlib import Path

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import rust_sync_job
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed native runtime",
)
A = rust_sync_job.JobAction
NOW = 1_756_303_408.193_887


def witness_native_jobs(monkeypatch, *, invalid=False):
    actual_open = rust_sync_job.open_native_job_router
    traces = []
    assert "site-packages" in Path(rust_sync_job.__file__).parts

    class Witness:
        def __init__(self, native):
            self.native = native

        def plan(self, stage, **flags):
            plan = self.native.plan(stage, **flags)
            traces.append((stage, flags["has_source"], plan.action))
            if invalid:
                # Keep bridge validation in the path, but inject a malformed scalar
                # as if the shipped native ABI returned an unexpected receipt.
                broken = rust_sync_job._NativeJobRouter(lambda *_: 0xFFFF)
                return broken.plan(stage, **flags)
            return plan

    def open_jobs():
        native = actual_open()
        assert native is not None, "installed wheel must expose the native job ABI"
        return Witness(native)

    monkeypatch.setattr("ai_memory.sync.open_native_job_router", open_jobs)
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: NOW)
    return traces


def admit_archive(store):
    store.set_setting("notebook_id", "synthetic-notebook")
    store.set_setting("archive_instance_id", "ab" * 16)


def job_rows(store):
    return [
        tuple(row)
        for row in store.connection.execute(
            "SELECT stage,attempts,new_source_id FROM sync_jobs ORDER BY id"
        )
    ]


@pytest.mark.asyncio
@pytest.mark.parametrize("lose_response", [False, True], ids=["ordinary", "lost-upload-ack"])
async def test_installed_job_router_does_not_repeat_upload(tmp_path, monkeypatch, lose_response):
    tmp_path.chmod(0o700)
    traces = witness_native_jobs(monkeypatch)
    path = tmp_path / "archive.sqlite"
    provider = Remote()
    provider.lose_response = lose_response
    with Store(path) as store:
        admit_archive(store)
        store.ingest(conversation())
        first = await SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md").run_once()
        assert first["completed"] == int(not lose_response)
        assert traces == [("pending", False, A.VALIDATE_THEN_FRESH)]
        assert job_rows(store) == [
            ("uncertain", 1, None) if lose_response else ("done", 0, "source-1")
        ]

    with Store(path, existing=True) as store:
        engine = SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md")
        if lose_response:
            # A temporary inventory omission is not evidence that the upload
            # never happened. Force an observation-only pass before restoring it.
            evidence = provider.sources.pop("source-1")
            make_retries_due(store)
            unavailable = await engine.run_once()
            assert unavailable["completed"] == 0
            assert job_rows(store)[0][::2] == ("uncertain", None)
            assert traces[-1] == ("uncertain", False, A.VALIDATE_THEN_OBSERVE)
            assert [action for action, _ in provider.operations] == ["upload"]
            provider.sources["source-1"] = evidence
            make_retries_due(store)
        second = await engine.run_once()
        assert second["completed"] == int(lose_response)
        assert second["status"]["sync_status"] == "up_to_date"
        assert job_rows(store)[0][::2] == ("done", "source-1")

    assert [action for action, _ in provider.operations] == ["upload", "ready"]
    if lose_response:
        assert len(traces) == 3
        assert traces[-1] in (
            ("uncertain", False, A.VALIDATE_THEN_OBSERVE),
            ("uncertain", True, A.VALIDATE_EXISTING),
            ("registered", True, A.CHECK_REGISTRATION),
        )
    else:
        assert len(traces) == 1


@pytest.mark.asyncio
async def test_installed_job_router_invalid_reply_stops_drain(tmp_path, monkeypatch):
    tmp_path.chmod(0o700)
    traces = witness_native_jobs(monkeypatch, invalid=True)
    provider = Remote()
    with Store(tmp_path / "archive.sqlite") as store:
        admit_archive(store)
        for i in range(2):
            c = conversation(external_id=f"synthetic-{i}")
            c["messages"][0]["text"] = f"distinct synthetic conversation number {i}"
            store.ingest(c)
        result = await SyncEngine(
            store, SegmentBuilder(store, target_words=1), provider, tmp_path / "md"
        ).run_once()
        assert result["completed"] == 0
        assert result["blocked"]
        assert job_rows(store) == [("pending", 0, None), ("pending", 0, None)]

    assert provider.operations == []
    assert traces == [("pending", False, A.VALIDATE_THEN_FRESH)]


@pytest.mark.asyncio
async def test_installed_job_router_cleanup_does_not_upload_again(tmp_path, monkeypatch):
    tmp_path.chmod(0o700)
    traces = witness_native_jobs(monkeypatch)
    provider = Remote()
    with Store(tmp_path / "archive.sqlite") as store:
        admit_archive(store)
        c = conversation()
        store.ingest(c)
        engine = SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 1
        c["messages"][0]["text"] = "synthetic replacement text"
        store.ingest(c)

        provider.fail_delete = True
        await engine.run_once()
        assert job_rows(store)[-1][0] == "cleanup"
        before = len(provider.operations)
        provider.fail_delete = False
        make_retries_due(store)
        assert (await engine.run_once())["completed"] == 1
        assert job_rows(store)[-1][0] == "done"

    assert traces[-1] == ("cleanup", True, A.CLEANUP_ONLY)
    assert ("delete", "source-1") in provider.operations[before:]
    assert "upload" not in [action for action, _ in provider.operations[before:]]


@pytest.mark.asyncio
async def test_installed_job_router_processing_reuses_registered_source(tmp_path, monkeypatch):
    tmp_path.chmod(0o700)
    traces = witness_native_jobs(monkeypatch)
    provider = Remote()
    provider.fail_ready = True
    with Store(tmp_path / "archive.sqlite") as store:
        admit_archive(store)
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), provider, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 0
        stage, _, source = job_rows(store)[0]
        assert stage in {"registered", "processing"}
        assert source == "source-1"

        provider.fail_ready = False
        make_retries_due(store)
        assert (await engine.run_once())["completed"] == 1
        assert job_rows(store)[0][::2] == ("done", source)

    assert traces[-1] == (stage, True, A.CHECK_REGISTRATION)
    assert provider.operations[-1] == ("ready", source)
    assert [action for action, _ in provider.operations].count("upload") == 1


@pytest.mark.parametrize("stage", ["pending", "blocked"])
def test_installed_job_router_rejects_fresh_with_uncertain_finalize(stage):
    assert "site-packages" in Path(rust_sync_job.__file__).parts
    router = rust_sync_job.open_native_job_router()
    assert router is not None, "installed wheel must expose the native job ABI"
    fresh_effects = []

    def plan_and_dispatch():
        plan = router.plan(
            stage,
            has_source=False,
            finalize_uncertain=True,
            adopted=False,
        )
        if plan.action == A.VALIDATE_THEN_FRESH:
            fresh_effects.append(stage)

    with pytest.raises(rust_sync_job.NativeJobRouteError):
        plan_and_dispatch()
    assert fresh_effects == []


@pytest.mark.asyncio
async def test_installed_job_router_refuses_rebind_during_inventory(tmp_path, monkeypatch):
    tmp_path.chmod(0o700)
    traces = witness_native_jobs(monkeypatch)
    path = tmp_path / "archive.sqlite"
    before_rebind = []

    def publication_journal(db):
        return (
            db.execute("SELECT * FROM sync_jobs ORDER BY id").fetchall(),
            db.execute("SELECT * FROM source_map ORDER BY source_id").fetchall(),
            db.execute("SELECT * FROM registered_sources ORDER BY source_id").fetchall(),
        )

    class RebindingRemote(Remote):
        async def list_sources(self):
            if traces and not before_rebind:
                # Simulate a legacy writer bypassing the cooperative lock during
                # the first fresh job's inventory request, after native planning.
                with sqlite3.connect(path) as db:
                    before_rebind.append(publication_journal(db))
                    db.execute(
                        "UPDATE settings SET value=? WHERE key='notebook_id'",
                        ('"synthetic-rebound-notebook"',),
                    )
            return await super().list_sources()

    provider = RebindingRemote()
    with Store(path) as store:
        admit_archive(store)
        for i in range(2):
            c = conversation(external_id=f"synthetic-rebind-{i}")
            c["messages"][0]["text"] = f"distinct synthetic rebind conversation {i}"
            store.ingest(c)
        result = await SyncEngine(
            store, SegmentBuilder(store, target_words=1), provider, tmp_path / "md"
        ).run_once()
        assert store.get_setting("notebook_id") == "synthetic-rebound-notebook"
        assert result["completed"] == 0
        assert result["blocked"]
        assert job_rows(store) == [("pending", 0, None), ("pending", 0, None)]

    with sqlite3.connect(path) as db:
        assert before_rebind == [publication_journal(db)]
    assert provider.operations == []
    assert traces == [("pending", False, A.VALIDATE_THEN_FRESH)]
