"""Exercise installed readiness routing with a private archive and fake provider."""

import os
import sqlite3
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_native_sync_job_installed import NOW, admit_archive
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import rust_sync_checkpoint_wait, rust_sync_readiness
from ai_memory import sync as sync_module
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed native runtime",
)


def witness_readiness(monkeypatch, *, invalid=False):
    actual_open = rust_sync_readiness.open_native_readiness
    assert "site-packages" in Path(rust_sync_readiness.__file__).parts
    traces = []

    class Witness:
        def __init__(self, native):
            self.native = native

        def plan(self, **flags):
            plan = self.native.plan(**flags)
            traces.append(
                (
                    flags["confirmed"],
                    flags["recorded_ready"],
                    flags["finalize_uncertain"],
                    int(flags.get("observed", 0)),
                    int(plan.action),
                    plan.checkpoint,
                )
            )
            if invalid:
                # Exercise the installed Python decoder's fail-closed path.
                return type(self.native)(lambda *_: 0xFFFF).plan(**flags)
            return plan

    def open_witness():
        native = actual_open()
        assert native is not None, "installed wheel must expose the native readiness ABI"
        return Witness(native)

    monkeypatch.setattr("ai_memory.sync.open_native_readiness", open_witness)
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: NOW)
    return traces


def rows(db, sql):
    return [tuple(row) for row in db.execute(sql)]


def job_state(db):
    return rows(db, "SELECT stage,new_source_id,failure_phase FROM sync_jobs ORDER BY id")


def source_map(db):
    return rows(db, "SELECT source_id FROM source_map ORDER BY source_id")


def registrations(db):
    return rows(db, "SELECT source_id FROM registered_sources ORDER BY source_id")


def journal(db):
    return rows(db, "SELECT * FROM sync_jobs ORDER BY id"), source_map(db), registrations(db)


@pytest.mark.asyncio
async def test_installed_readiness_wait_and_atomic_link(tmp_path, monkeypatch):
    tmp_path.chmod(0o700)
    traces = witness_readiness(monkeypatch)
    path = tmp_path / "archive.sqlite"
    observations = []
    linked_state = []
    real_link = sync_module.link_ready_source

    def observe_link(store, job, **kwargs):
        linked = real_link(store, job, **kwargs)
        with sqlite3.connect(path) as db:
            linked_state.append((kwargs["checkpoint"], linked, job_state(db), source_map(db)))
        return linked

    monkeypatch.setattr(sync_module, "link_ready_source", observe_link)

    class ObservingRemote(Remote):
        async def wait_ready(self, source_id):
            with sqlite3.connect(path) as db:
                observations.append((job_state(db), source_map(db), registrations(db)))
            return await super().wait_ready(source_id)

    remote = ObservingRemote()
    with Store(path) as store:
        admit_archive(store)
        store.ingest(conversation())
        result = await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md").run_once()
        assert result["completed"] == 1
    with Store(path, existing=True) as store:
        assert job_state(store.connection) == [("done", "source-1", None)]
        assert source_map(store.connection) == [("source-1",)]

    assert observations == [([("processing", "source-1", "readiness")], [], [("source-1",)])]
    assert linked_state == [(True, True, [("cleanup", "source-1", None)], [("source-1",)])]
    assert traces == [(True, False, False, 0, 2, True)]
    assert [action for action, _ in remote.operations] == ["upload", "ready"]


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("observation", "next_action"), [(1, 4), (2, 2), (3, 3)], ids=["missing", "unready", "ready"]
)
async def test_installed_readiness_observes_ready_without_reupload(
    tmp_path, monkeypatch, observation, next_action
):
    tmp_path.chmod(0o700)
    traces = witness_readiness(monkeypatch)
    path = tmp_path / "archive.sqlite"
    remote = Remote()
    remote.fail_ready = True
    with Store(path) as store:
        admit_archive(store)
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 0
        # Simulate the durable readiness checkpoint surviving an interruption
        # before the link transaction, followed by a new observation.
        db = store.connection
        with db:
            db.execute("UPDATE sync_jobs SET stage='ready',failure_phase=NULL,error=NULL")
        make_retries_due(store)
        remote.operations.clear()
        remote.fail_ready = False
        if observation == 1:
            remote.sources.pop("source-1")
        else:
            remote.sources["source-1"]["ready"] = observation == 3
        result = await engine.run_once()
        if observation == 1:
            assert result["completed"] == 0
            assert job_state(db)[0][:2] == ("ready", "source-1")
            assert source_map(db) == []
            assert registrations(db) == [("source-1",)]
        else:
            assert result["completed"] == 1
            assert source_map(db) == [("source-1",)]

    assert traces[-2:] == [
        (True, True, True, 0, 1, False),
        (True, True, True, observation, next_action, False),
    ]
    assert remote.operations == ([("ready", "source-1")] if observation == 2 else [])


@pytest.mark.asyncio
async def test_installed_readiness_finalize_uncertainty_preserves_fence(tmp_path, monkeypatch):
    tmp_path.chmod(0o700)
    traces = witness_readiness(monkeypatch)
    path = tmp_path / "archive.sqlite"
    observations = []

    class TrackingRemote(Remote):
        async def upload_tracked(self, path, title, on_registered):
            source_id = await super().upload(path, title)
            on_registered(source_id)
            raise TimeoutError("synthetic lost finalize response")

        async def wait_ready(self, source_id):
            with sqlite3.connect(path) as db:
                observations.append((job_state(db), source_map(db)))
            return await super().wait_ready(source_id)

    remote = TrackingRemote()
    with Store(path) as store:
        admit_archive(store)
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 0
        assert source_map(store.connection) == []
        make_retries_due(store)
        assert (await engine.run_once())["completed"] == 1
        assert job_state(store.connection) == [("done", "source-1", None)]
        assert source_map(store.connection) == [("source-1",)]

    assert observations == [([("processing", "source-1", "finalize_uncertain")], [])]
    assert traces[-1] == (True, False, True, 0, 2, False)
    assert [action for action, _ in remote.operations] == ["upload", "ready"]


@pytest.mark.asyncio
async def test_installed_readiness_invalid_receipt_stops_drain(tmp_path, monkeypatch):
    tmp_path.chmod(0o700)
    traces = witness_readiness(monkeypatch, invalid=True)
    remote = Remote()
    with Store(tmp_path / "archive.sqlite") as store:
        admit_archive(store)
        for index in range(2):
            chat = conversation(external_id=f"invalid-ready-{index}")
            chat["messages"][0]["text"] = f"synthetic readiness route number {index}"
            store.ingest(chat)
        engine = SyncEngine(store, SegmentBuilder(store, target_words=1), remote, tmp_path / "md")
        result = await engine.run_once()
        assert result["completed"] == 0
        assert result["blocked"]
        assert job_state(store.connection) == [
            ("registered", "source-1", None),
            ("pending", None, None),
        ]
        assert source_map(store.connection) == []
        assert registrations(store.connection) == [("source-1",)]

    assert traces == [(True, False, False, 0, 2, True)]
    assert [action for action, _ in remote.operations] == ["upload"]


@pytest.mark.asyncio
async def test_installed_readiness_rebind_during_wait_protects_journal(tmp_path, monkeypatch):
    tmp_path.chmod(0o700)
    traces = witness_readiness(monkeypatch)
    path = tmp_path / "archive.sqlite"
    before_rebind = []

    class RebindingRemote(Remote):
        async def wait_ready(self, source_id):
            with sqlite3.connect(path) as db:
                before_rebind.append(journal(db))
                db.execute(
                    "UPDATE settings SET value=? WHERE key='notebook_id'",
                    ('"synthetic-rebound-notebook"',),
                )
            return await super().wait_ready(source_id)

    remote = RebindingRemote()
    with Store(path) as store:
        admit_archive(store)
        for index in range(2):
            chat = conversation(external_id=f"rebound-ready-{index}")
            chat["messages"][0]["text"] = f"synthetic readiness rebind number {index}"
            store.ingest(chat)
        engine = SyncEngine(store, SegmentBuilder(store, target_words=1), remote, tmp_path / "md")
        result = await engine.run_once()
        assert result["completed"] == 0
        assert result["blocked"]
        assert store.get_setting("notebook_id") == "synthetic-rebound-notebook"
        assert before_rebind == [journal(store.connection)]
        assert source_map(store.connection) == []

    assert traces == [(True, False, False, 0, 2, True)]
    assert [action for action, _ in remote.operations] == ["upload", "ready"]


@pytest.mark.asyncio
@pytest.mark.parametrize("committed", [False, True], ids=["no-commit", "lost-commit-receipt"])
async def test_installed_readiness_unclear_link_receipt_stops_batch(
    tmp_path, monkeypatch, committed
):
    tmp_path.chmod(0o700)
    traces = witness_readiness(monkeypatch)
    real_link = sync_module.link_ready_source
    path = tmp_path / "archive.sqlite"
    before_refusal = []

    def lose_link_receipt(store, job, **kwargs):
        assert kwargs["checkpoint"] is True
        if committed:
            assert real_link(store, job, **kwargs) is True
        with sqlite3.connect(path) as db:
            before_refusal.append(journal(db))
        return False

    monkeypatch.setattr(sync_module, "link_ready_source", lose_link_receipt)
    remote = Remote()
    with Store(path) as store:
        admit_archive(store)
        for index in range(2):
            chat = conversation(external_id=f"lost-link-{index}")
            chat["messages"][0]["text"] = f"synthetic unclear link receipt number {index}"
            store.ingest(chat)
        engine = SyncEngine(store, SegmentBuilder(store, target_words=1), remote, tmp_path / "md")
        result = await engine.run_once()
        assert result["completed"] == 0
        assert result["blocked"]
        assert before_refusal == [journal(store.connection)]
        assert job_state(store.connection) == [
            ("cleanup", "source-1", None)
            if committed
            else ("processing", "source-1", "readiness"),
            ("pending", None, None),
        ]
        assert source_map(store.connection) == ([("source-1",)] if committed else [])

    assert traces == [(True, False, False, 0, 2, True)]
    assert [action for action, _ in remote.operations] == ["upload", "ready"]


@pytest.mark.asyncio
async def test_installed_readiness_child_refuses_transaction_binding_race(tmp_path, monkeypatch):
    tmp_path.chmod(0o700)
    traces = witness_readiness(monkeypatch)
    real_subprocess = rust_sync_checkpoint_wait.subprocess
    path = tmp_path / "archive.sqlite"
    before_rebind = []

    def run_after_rebind(argv, **kwargs):
        if argv[1] == "--link-sync-ready-bound":
            assert not before_rebind, "the uncertain linkage cannot be replayed within the drain"
            with sqlite3.connect(path) as db:
                before_rebind.append(journal(db))
                db.execute(
                    "UPDATE settings SET value=? WHERE key='notebook_id'",
                    ('"synthetic-child-race-notebook"',),
                )
        return real_subprocess.Popen(argv, **kwargs)

    monkeypatch.setattr(rust_sync_checkpoint_wait, "subprocess", SimpleNamespace(
        Popen=run_after_rebind, PIPE=real_subprocess.PIPE, DEVNULL=real_subprocess.DEVNULL,
    ))
    remote = Remote()
    with Store(path) as store:
        admit_archive(store)
        for index in range(2):
            chat = conversation(external_id=f"child-link-race-{index}")
            chat["messages"][0]["text"] = f"synthetic child link race number {index}"
            store.ingest(chat)
        engine = SyncEngine(store, SegmentBuilder(store, target_words=1), remote, tmp_path / "md")
        result = await engine.run_once()
        assert result["completed"] == 0
        assert result["blocked"]
        assert store.get_setting("notebook_id") == "synthetic-child-race-notebook"
        assert before_rebind == [journal(store.connection)]
        assert job_state(store.connection) == [
            ("processing", "source-1", "readiness"),
            ("pending", None, None),
        ]
        assert source_map(store.connection) == []

    assert traces == [(True, False, False, 0, 2, True)]
    assert [action for action, _ in remote.operations] == ["upload", "ready"]
