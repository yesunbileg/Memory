"""Ordinary bound queue selection cannot silently fall back after a bad capability."""

import os
from pathlib import Path

import pytest
from test_native_sync_job_installed import NOW, admit_archive
from test_store import conversation
from test_sync import Remote

from ai_memory import rust_sync_archive_queue as native
from ai_memory import sync as sync_module
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed native runtime",
)


def archive_state(store):
    db = store.connection
    return {
        "jobs": [
            tuple(r)
            for r in db.execute(
                "SELECT id,segment_id,revision,title,stage,attempts,new_source_id "
                "FROM sync_jobs ORDER BY id"
            )
        ],
        "outbound": [
            tuple(r)
            for r in db.execute(
                "SELECT segment_id,revision,masking_policy,sha256,snapshot "
                "FROM outbound_revisions ORDER BY segment_id,revision"
            )
        ],
        "map": [tuple(r) for r in db.execute("SELECT * FROM source_map ORDER BY segment_id")],
        "registered": [
            tuple(r)
            for r in db.execute("SELECT source_id FROM registered_sources ORDER BY source_id")
        ],
    }


@pytest.mark.asyncio
@pytest.mark.parametrize("fault", ["probe_error", "wrong_marker", "pin_unavailable"])
async def test_bound_default_queue_never_replans_after_selector_failure(tmp_path, monkeypatch, fault):
    tmp_path.chmod(0o700)
    assert "site-packages" in Path(native.__file__).parts
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: NOW)
    path = tmp_path / "db.sqlite"
    remote = Remote()
    original_run = native._run_local_rust
    original_stamp = native._helper_stamp
    original_plan = sync_module.plan_queue
    trace = []
    replans = []

    def wire(argv, **kwargs):
        trace.append(argv[1])
        if argv[1] == "--archive-queue-capability-v1":
            if fault == "probe_error":
                raise native._BridgeError("synthetic missing selector capability")
            if fault == "wrong_marker":
                return b"memory-archive-queue-obsolete\n"
        return original_run(argv, **kwargs)

    def stamp(binary):
        trace.append("pin")
        if fault == "pin_unavailable":
            return None
        return original_stamp(binary)

    def replan(*args, **kwargs):
        replans.append(True)
        return original_plan(*args, **kwargs)

    with Store(path) as store:
        admit_archive(store)
        store.ingest(conversation())
        with monkeypatch.context() as bad:
            bad.setattr(native, "_run_local_rust", wire)
            bad.setattr(native, "_helper_stamp", stamp)
            bad.setattr(sync_module, "plan_queue", replan)
            result = await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md").run_once()
        assert trace == (
            ["pin"] if fault == "pin_unavailable" else ["pin", "--archive-queue-capability-v1"]
        )
        assert replans == [], f"failed native selector used portable replan: {remote.operations}"
        assert result["completed"] == 0
        assert result["blocked"] == [{"reason": "native_queue_hold"}]
        assert remote.operations == []
        before = archive_state(store)
        assert [(r[4], r[5], r[6]) for r in before["jobs"]] == [("pending", 0, None)]
        assert before["outbound"] and before["map"] == before["registered"] == []
        assert store.connection.execute("PRAGMA integrity_check").fetchone()[0] == "ok"

    # A new invocation reads the same archive with the restored real selector.
    # No old pending job or immutable snapshot is replaced as part of recovery.
    with Store(path, existing=True) as store:
        assert archive_state(store) == before
        trace.clear()

        def observe(argv, **kwargs):
            trace.append(argv[1])
            return original_run(argv, **kwargs)

        monkeypatch.setattr(native, "_run_local_rust", observe)
        monkeypatch.setattr(sync_module, "plan_queue", replan)
        result = await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md").run_once()
        assert result["completed"] == 1
        assert replans == []
        assert trace[:4] == [
            "--archive-queue-capability-v1",
            "--select-archive-queue",
            "--archive-queue-admission-capability-v1",
            "--admit-archive-queue",
        ]
        after = archive_state(store)
        assert [(r[4], r[5], r[6]) for r in after["jobs"]] == [("done", 0, "source-1")]
        assert after["jobs"][0][:4] == before["jobs"][0][:4]
        assert after["outbound"] == before["outbound"]
        assert after["map"] == [("SEG-001", "source-1", 1)]
        assert [kind for kind, _ in remote.operations] == ["upload", "ready"]
        assert store.connection.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
