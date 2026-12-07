"""R30 installed native writer: established mappings only, no provider traffic."""

import json
import os
import sqlite3
from contextlib import closing
from pathlib import Path
from threading import Event

import pytest
from test_bundled_inventory_warm import seed

from ai_memory import (
    publication,
    rust_live_sync_clock,
    sync,
)
from ai_memory import (
    rust_sync_direct_reconciliation as direct,
)
from ai_memory import (
    rust_sync_existing_reconciliation as previous,
)
from ai_memory import (
    rust_sync_inventory_inprocess as ffi,
)
from ai_memory.archive_lock import archive_lock, current_archive_lock_fd
from ai_memory.notebook import NotebookLMError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store


@pytest.fixture
def installed_native():
    if os.environ.get("AI_MEMORY_R30_INSTALLED_WHEEL") != "1":
        pytest.skip("requires AI_MEMORY_R30_INSTALLED_WHEEL=1 in the installed R30 wheel venv")
    binary = rust_live_sync_clock._binary()
    assert binary.is_file() and os.access(binary, os.X_OK)
    assert ffi._library_path().is_file()
    assert ffi.prepare_inventory_planner()
    assert direct._available()
    return binary


class SyntheticInventory:
    def __init__(self):
        self.rows = []
        self.reads = 0

    async def list_sources(self):
        self.reads += 1
        return [dict(row) for row in self.rows]

    def __getattr__(self, name):
        pytest.fail(f"unexpected synthetic inventory adapter operation: {name}")


def _setup(store, *, count=3):
    store.set_setting("notebook_id", "fixture-notebook")
    store.set_setting("receipt_key", "cd" * 32)
    store.set_setting("archive_instance_id", "ab" * 16)
    assert store.connection.execute("PRAGMA journal_mode").fetchone()[0] == "wal"
    for suffix in ("", "-wal", "-shm"):
        path = Path(f"{store.path}{suffix}")
        assert path.is_file() and not path.stat().st_mode & 0o077
    return seed(store, count)


def _no_portable(*args, **kwargs):
    pytest.fail("native handoff must not enter the portable mutation path")


def _witness_handoff(monkeypatch, binary, store, *, lose_ack=False):
    actual = direct._run_local_rust
    commits = []

    def instrument(argv, **kwargs):
        assert argv[:2] == [str(binary), "--commit-mapped-inventory"]
        assert kwargs["pass_fds"] == (int(argv[2]),)
        lock = current_archive_lock_fd(store.path)
        assert lock is not None and kwargs["inherited_stdin"] == lock
        assert not store.connection.in_transaction
        response = actual(argv, **kwargs)
        assert json.loads(response) == {"version": 1, "status": "committed"}
        commits.append(response)
        if lose_ack:
            raise OSError("synthetic lost commit acknowledgement")
        return response

    monkeypatch.setattr(direct, "_run_local_rust", instrument)
    monkeypatch.setattr(previous, "reconcile_existing", _no_portable)
    monkeypatch.setattr(publication, "classify_inventory", _no_portable)
    return commits


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "unready_stage,omitted_stage",
    [("done", "done"), (None, "cleanup"), ("cleanup", None)],
)
async def test_installed_default_direct_receipts_and_omission_recovery(
    tmp_path,
    monkeypatch,
    installed_native,
    unready_stage,
    omitted_stage,
):
    tmp_path.chmod(0o700)
    with Store(tmp_path / "archive.sqlite") as store:
        fixtures = _setup(store)
        with store.connection as db:
            for segment, stage in (("SEG-002", unready_stage), ("SEG-003", omitted_stage)):
                if stage is None:
                    db.execute("DELETE FROM sync_jobs WHERE segment_id=?", (segment,))
                else:
                    db.execute(
                        "UPDATE sync_jobs SET stage=?,attempts=1,next_attempt=42 "
                        "WHERE segment_id=?",
                        (stage, segment),
                    )
        adapter = SyntheticInventory()
        engine = sync.SyncEngine(store, SegmentBuilder(store), adapter, tmp_path / "out")
        commits = _witness_handoff(monkeypatch, installed_native, store)

        observations = [
            fixtures,
            [fixtures[0], dict(fixtures[1], ready=False)],
            fixtures,
        ]
        expected = [
            (("ready", "done"), ("ready", unready_stage), ("ready", omitted_stage)),
            (("ready", "done"), ("unready", "cleanup"), ("missing", "missing")),
            (("ready", "done"), ("ready", "cleanup"), ("ready", omitted_stage)),
        ]
        for index, (rows, states) in enumerate(zip(observations, expected, strict=True)):
            observed_at = 1_785_100_000.125 + index
            monkeypatch.setattr(publication.time, "time", lambda now=observed_at: now)
            adapter.rows = rows
            with archive_lock(store.path):
                assert await engine._reconcile_mapped_sources() == []
            db = store.connection
            observed = db.execute(
                "SELECT r.remote_state,j.stage,r.verified_at "
                "FROM source_receipts r LEFT JOIN sync_jobs j "
                "USING(segment_id,revision) ORDER BY r.segment_id"
            )
            assert tuple(map(tuple, observed)) == tuple(
                (state, stage, observed_at) for state, stage in states
            )
            assert [
                row[0]
                for row in db.execute(
                    "SELECT key FROM checkpoints WHERE key LIKE 'remote-absence:%'"
                )
            ] == (["remote-absence:SEG-003:1"] if index == 1 else [])
            assert len(commits) == adapter.reads == index + 1
            assert not db.in_transaction


@pytest.mark.asyncio
async def test_installed_direct_lost_ack_stops_before_portable_or_queue(
    tmp_path,
    monkeypatch,
    installed_native,
):
    tmp_path.chmod(0o700)
    with Store(tmp_path / "archive.sqlite") as store:
        fixtures = _setup(store)
        adapter = SyntheticInventory()
        adapter.rows = fixtures[:1]
        engine = sync.SyncEngine(store, SegmentBuilder(store), adapter, tmp_path / "out")
        commits = _witness_handoff(monkeypatch, installed_native, store, lose_ack=True)
        monkeypatch.setattr(engine, "_queue_unready_sources", _no_portable)

        with (
            archive_lock(store.path),
            pytest.raises(
                NotebookLMError,
                match="Mapped inventory commit not confirmed; reconcile afresh",
            ),
        ):
            await engine._reconcile_mapped_sources()

        assert len(commits) == adapter.reads == 1
        # Lost reply after a real commit is deliberately indistinguishable from
        # an interrupted helper; neither can authorize another write here.
        assert [
            row[0]
            for row in store.connection.execute("SELECT stage FROM sync_jobs ORDER BY segment_id")
        ] == ["done", "missing", "missing"]
        assert not store.connection.in_transaction



@pytest.mark.asyncio
async def test_installed_default_direct_on_cold_fast_observation(
    tmp_path, monkeypatch, installed_native
):
    tmp_path.chmod(0o700)
    prepared = Event()
    actual_prepare = sync.prepare_inventory_planner

    def prepare():
        try:
            return actual_prepare()
        finally:
            prepared.set()

    # Hide the completed ABI load from SyncEngine until the queued local loader
    # runs. The synthetic list returns immediately without yielding to it.
    monkeypatch.setattr(sync, "inventory_planner_loaded", prepared.is_set)
    monkeypatch.setattr(sync, "prepare_inventory_planner", prepare)
    with Store(tmp_path / "archive.sqlite") as store:
        adapter = SyntheticInventory()
        adapter.rows = _setup(store)
        engine = sync.SyncEngine(store, SegmentBuilder(store), adapter, tmp_path / "out")
        commits = _witness_handoff(monkeypatch, installed_native, store)
        with archive_lock(store.path):
            assert await engine._reconcile_mapped_sources() == []
        assert prepared.is_set() and len(commits) == adapter.reads == 1


@pytest.mark.asyncio
@pytest.mark.parametrize("restore_original", [False, True])
async def test_plain_inventory_rejects_rebind_during_provider_list(
    tmp_path, monkeypatch, restore_original
):
    tmp_path.chmod(0o700)
    with Store(tmp_path / "archive.sqlite") as store:
        _setup(store)

        class ReboundInventory(SyntheticInventory):
            async def list_sources(self):
                self.reads += 1
                # Simulate a local settings change while the provider request
                # is in flight, including a changed-then-restored binding.
                new_bindings = ["new-fixture-notebook"]
                if restore_original:
                    new_bindings.append("fixture-notebook")
                with closing(sqlite3.connect(store.path)) as other:
                    for binding in new_bindings:
                        with other:
                            other.execute(
                                "UPDATE settings SET value=? WHERE key='notebook_id'",
                                (json.dumps(binding),),
                            )
                return []

        adapter = ReboundInventory()
        engine = sync.SyncEngine(store, SegmentBuilder(store), adapter, tmp_path / "out")
        monkeypatch.setattr(engine, "_queue_unready_sources", _no_portable)
        monkeypatch.setattr(publication, "classify_inventory", _no_portable)
        monkeypatch.setattr(direct, "_run_local_rust", _no_portable)
        with (
            archive_lock(store.path),
            pytest.raises(NotebookLMError, match="Mapped inventory binding changed"),
        ):
            await engine._reconcile_mapped_sources()

        assert adapter.reads == 1
        assert [
            row[0]
            for row in store.connection.execute("SELECT stage FROM sync_jobs ORDER BY segment_id")
        ] == ["done"] * 3
        assert store.connection.execute(
            "SELECT COUNT(*) FROM checkpoints WHERE key LIKE 'remote-absence:%'"
        ).fetchone()[0] == 0
        assert not store.connection.in_transaction
