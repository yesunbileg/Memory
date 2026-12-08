"""Actual native writer for a definitively failed, already-mapped source."""

import json
import os
import shutil
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due

from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory.notebook import NotebookLMError
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.parametrize(
    "fault", ["normal", "lost_ack", "drift", "rebind", "aba", "before_child", "not_ready", "old_helper"]
)
async def test_mapped_failure_retires_only_the_confirmed_local_mapping(
    tmp_path, monkeypatch, fault
):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("requires built sync clock")
    binary = tmp_path / "packaged-sync-clock"
    shutil.copy2(Path(configured), binary)
    calls = []
    probes = []
    archive = tmp_path / "archive.db"
    output = tmp_path / "md"
    fail_id = None

    class Provider(Remote):
        async def wait_ready(self, source_id):
            if source_id != fail_id:
                await super().wait_ready(source_id)
                return
            if fault == "drift":
                with store.connection:
                    store.connection.execute("UPDATE sync_jobs SET attempts=7")
            if fault == "rebind":
                store.set_setting("notebook_identity", {"account": "other@example.invalid"})
            if fault == "aba":
                with store.connection:
                    row = store.connection.execute(
                        "SELECT value FROM settings WHERE key='notebook_id'"
                    ).fetchone()
                    store.connection.execute(
                        "UPDATE settings SET value=? WHERE key='notebook_id'",
                        (json.dumps("temporarily-rebound"),),
                    )
                    store.connection.execute(
                        "UPDATE settings SET value=? WHERE key='notebook_id'", (row[0],)
                    )
            reason = "not_ready" if fault == "not_ready" else "processing_failed"
            raise NotebookLMError("fixture, never a live provider", reason)

    provider = Provider()
    with Store(archive) as store:
        store.set_setting("notebook_id", "fixture")
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), provider, output)
        assert (await engine.run_once())["completed"] == 1
        fail_id = next(iter(provider.sources))
        provider.sources[fail_id]["ready"] = False

        from ai_memory import rust_docs_ready_writer as trusted
        from ai_memory import rust_sync_mapped_failure as native

        monkeypatch.setattr(trusted, "bundled_helper", lambda name: binary)

        monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
        actual = native._run_local_rust

        def invoke(args, **kwargs):
            assert args[0].startswith("/proc/self/fd/")
            assert Path(args[0]).resolve() == binary
            if args[1] == "--mapped-failure-capability-v2":
                assert len(args) == 2 and len(kwargs["pass_fds"]) == 1
                assert "inherited_stdin" not in kwargs
                probes.append(args)
                if fault == "old_helper":
                    raise _BridgeError("unsupported capability")
                return actual(args, **kwargs)
            assert args[1] == "--requeue-mapped-failure" and len(kwargs["pass_fds"]) == 2
            calls.append(args)
            if fault == "before_child":
                raise _BridgeError("fixture could not confirm writer launch")
            reply = actual(args, **kwargs)
            if fault == "lost_ack":
                assert json.loads(reply)["status"] == "committed"
                raise _BridgeError("fixture lost child receipt after commit")
            return reply

        monkeypatch.setattr(native, "_run_local_rust", invoke)
        monkeypatch.delenv("AI_MEMORY_EXPERIMENT_NATIVE_MAPPED_FAILURE", raising=False)
        before = list(provider.operations)
        result = await engine.run_once()
        assert provider.operations == before
        assert len(probes) == 1
        commit_calls = int(fault in {"normal", "lost_ack", "before_child"})
        assert len(calls) == commit_calls
        if fault in {"drift", "rebind", "aba", "before_child"}:
            assert result["deferred"] >= 1

        row = store.connection.execute("SELECT * FROM sync_jobs").fetchone()
        mapped = store.connection.execute("SELECT source_id FROM source_map").fetchone()
        if fault in {"drift", "rebind", "aba", "before_child", "not_ready"}:
            assert mapped[0] == fail_id
            assert (row["stage"], row["new_source_id"], row["old_source_ids"]) == (
                "cleanup",
                fail_id,
                "[]",
            )
            return
        assert mapped is None
        assert (row["stage"], row["new_source_id"], json.loads(row["old_source_ids"])) == (
            "pending",
            None,
            [fail_id],
        )
        assert fail_id in provider.sources
        assert (output / row["title"]).is_file()

    # Only the ordinary next due sync may publish and delete; a lost ACK in
    # the local Rust mutation cannot send or delete a source or duplicate a job.
    fail_id = None
    with Store(archive, existing=True) as store:
        make_retries_due(store)
        assert (await SyncEngine(store, SegmentBuilder(store), provider, output).run_once())[
            "completed"
        ] == 1
        assert len(provider.sources) == 1
        assert len(calls) == commit_calls
        subsequent = provider.operations[len(before) :]
        assert sum(operation == "upload" for operation, _ in subsequent) == 1
        assert [operation for operation, _ in subsequent].index("ready") < [
            operation for operation, _ in subsequent
        ].index("delete")
