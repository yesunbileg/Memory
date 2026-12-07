"""Opt-in Rust predecessor ownership through ordinary sync, synthetic providers only."""

import json
import os
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.parametrize("fault", ["normal", "lost_ack", "before_child", "rebind"])
async def test_known_remote_removal_detaches_exact_map_and_finishes_in_rust(tmp_path, monkeypatch, fault):
    if not (configured := os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")):
        pytest.skip("requires built sync clock")
    binary = Path(configured)
    calls = []
    extra = "associated-old-source"

    class Provider(Remote):
        async def delete(self, source_id):
            await super().delete(source_id)
            if fault == "rebind" and source_id == original:
                store.set_setting("notebook_identity", {"account": "other@example.invalid"})

    remote = Provider()
    with Store(tmp_path / "db") as store:
        data = conversation()
        store.set_setting("notebook_id", "fixture")
        store.ingest(data)
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 1
        original = next(iter(remote.sources))
        remote.sources[extra] = dict(remote.sources[original])
        data["messages"][0]["text"] += " revised"
        store.ingest(data)
        engine.builder.build()
        engine._enqueue()
        with store.connection:
            store.connection.execute(
                "INSERT INTO segments(id,state,revision,created_at) VALUES('old','retired',1,'2026-12-01')"
            )
            store.connection.execute("INSERT INTO source_map VALUES('old',?,1)", (extra,))
            store.connection.execute("INSERT INTO registered_sources VALUES(?)", (extra,))
            store.connection.execute(
                "UPDATE sync_jobs SET old_source_ids=? WHERE stage='pending'",
                (json.dumps([original, extra]),),
            )

        actual = owner._run_local_rust

        def invoke(args, **kwargs):
            assert args[:2] == [str(binary), "--finish-sync-cleanup"]
            request = json.loads(os.pread(kwargs["pass_fds"][0], 48 * 1024, 0))
            assert request["version"] == 2
            assert request["maps"] == [[extra, "old", 1]]
            assert store.connection.execute(
                "SELECT source_id FROM source_map WHERE segment_id='old'"
            ).fetchone()[0] == extra
            calls.append(request)
            if fault == "before_child" and len(calls) == 1:
                raise _BridgeError("fixture launch not confirmed")
            reply = actual(args, **kwargs)
            if fault == "lost_ack":
                assert json.loads(reply)["status"] == "committed"
                raise _BridgeError("fixture lost acknowledgment after commit")
            return reply

        monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
        monkeypatch.setattr(owner, "_run_local_rust", invoke)
        monkeypatch.setenv("AI_MEMORY_EXPERIMENT_NATIVE_CLEANUP_DETACH", "1")

        result = await engine.run_once()
        assert ("delete", original) in remote.operations
        if fault == "rebind":
            assert not calls and result["deferred"] >= 1
            assert ("delete", extra) not in remote.operations
            assert store.connection.execute(
                "SELECT source_id FROM source_map WHERE segment_id='old'"
            ).fetchone()[0] == extra
            return
        assert ("delete", extra) in remote.operations and len(calls) == 1
        if fault == "before_child":
            assert result["deferred"] >= 1
            assert store.connection.execute(
                "SELECT stage FROM sync_jobs WHERE revision=2"
            ).fetchone()[0] == "cleanup"
            make_retries_due(store)
            before = list(remote.operations)
            result = await engine.run_once()
            assert remote.operations == before and len(calls) == 2
        assert result["completed"] == 1
        assert store.connection.execute(
            "SELECT stage FROM sync_jobs WHERE revision=2"
        ).fetchone()[0] == "done"
        assert not store.connection.execute(
            "SELECT 1 FROM source_map WHERE segment_id='old'"
        ).fetchone()
