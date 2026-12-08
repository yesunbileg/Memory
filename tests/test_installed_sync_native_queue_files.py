"""Configured ordinary sync publish queue files from its existing Rust WAL owner."""

import json
import os
import subprocess
from pathlib import Path

import pytest
from test_store import conversation
from test_sync import Remote

from ai_memory.archive_lock import archive_lock
from ai_memory.revisions import OutboundSnapshotConflict
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.getenv("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the installed paired sync clock",
)


@pytest.mark.parametrize("state", ["absent", "exact", "conflicting", "symlink", "lost_ack"])
def test_configured_native_queue_files(tmp_path, monkeypatch, state):
    tmp_path.chmod(0o700)
    archive = tmp_path / "archive.sqlite"
    remote = Remote()
    with Store(archive) as store:
        store.archive_instance_id()
        store.set_setting("notebook_id", "synthetic-notebook")
        store.ingest(conversation(
            external_id="synthetic-queue",
            messages=[{**conversation()["messages"][0],
                       "text": "Authorization: Bearer SyntheticQueueToken987654321"}],
        ))
        builder = SegmentBuilder(store)
        engine = SyncEngine(store, builder, remote, store.workspace / "sync")
        with archive_lock(store.path):
            builder.build()
        segment, revision = store.connection.execute("SELECT id,revision FROM segments").fetchone()
        _, text, title = engine._prepare_snapshot(segment, revision)
        raw = text.encode("utf-8")
        assert b"SyntheticQueueToken" not in raw
        original = None
        path = engine.output_dir / title
        if state in ("exact", "conflicting", "symlink"):
            store.workspace.mkdir(mode=0o700)
            engine.output_dir.mkdir(mode=0o700)
            if state == "symlink":
                original = tmp_path / "symlink-target"
                original.write_bytes(b"do not touch")
                path.symlink_to(original)
            else:
                path.write_bytes(raw if state == "exact" else b"wrong data")
                path.chmod(0o600)
                original = path
        inode = path.lstat().st_ino if path.is_symlink() or path.exists() else None

        def no_python_files(*args, **kwargs):
            pytest.fail("default configured sync retained the Python file writer")
        monkeypatch.setattr(engine, "_write_snapshot", no_python_files)

        spawned = []
        real_popen, real_wait = subprocess.Popen, subprocess.Popen.wait
        if state == "lost_ack":
            def spawn(argv, *args, **kwargs):
                child = real_popen(argv, *args, **kwargs)
                if len(argv) > 1 and argv[1] == "--append-fresh-outbound":
                    spawned.append(child)
                return child
            def wait(child, *args, **kwargs):
                result = real_wait(child, *args, **kwargs)
                if child in spawned and kwargs.get("timeout") == 0.75:
                    assert result == 0
                    raise subprocess.TimeoutExpired("withheld local acknowledgement", 0.75)
                return result
            monkeypatch.setattr(subprocess, "Popen", spawn)
            monkeypatch.setattr(real_popen, "wait", wait)

        with archive_lock(store.path):
            if state in ("conflicting", "symlink"):
                with pytest.raises(OutboundSnapshotConflict):
                    engine._enqueue()
            else:
                engine._enqueue()

        rows = store.connection.execute(
            """SELECT j.title,j.stage,j.attempts,j.old_source_ids,j.prior_source_ids,
                      o.masking_policy,o.snapshot,s.content_hash FROM sync_jobs j
               JOIN outbound_revisions o USING(segment_id,revision)
               JOIN segments s ON s.id=j.segment_id AND s.revision=j.revision"""
        ).fetchall()
        assert not remote.operations
        assert store.get_setting("notebook_id") == "synthetic-notebook"
        if state in ("conflicting", "symlink"):
            assert not rows and original.read_bytes() in (b"wrong data", b"do not touch")
        else:
            assert len(rows) == 1
            assert tuple(rows[0])[:7] == (title, "pending", 0, "[]", None, 3, raw)
            assert path.read_bytes() == raw and path.stat().st_mode & 0o777 == 0o600
        if inode is not None:
            assert path.lstat().st_ino == inode
        assert not list(engine.output_dir.glob(".memory-append-*.tmp"))

async def test_configured_manual_sync_retains_real_transport_phase(tmp_path, monkeypatch):
    from ai_memory import notebook
    from ai_memory.cli import sync_archive

    class FixtureRemote(Remote):
        async def close(self):
            pass

    remote = FixtureRemote()
    monkeypatch.setattr(notebook, "NotebookLMAdapter", lambda *_: remote)
    tmp_path.chmod(0o700)
    archive = tmp_path / "archive.sqlite"
    with Store(archive) as store:
        store.archive_instance_id()
        store.set_setting("notebook_id", "synthetic-notebook")
        store.ingest(conversation(external_id="manual-progression"))
        original = SyncEngine._write_snapshot
        calls = []

        def record(engine, *args, **kwargs):
            calls.append((args, kwargs))
            return original(engine, *args, **kwargs)

        monkeypatch.setattr(SyncEngine, "_write_snapshot", record)
        result = await sync_archive(store)
        assert result["completed"] == 1 and not result["blocked"]
        assert [op for op, *_ in remote.operations].count("upload") == 1
        assert [tuple(row) for row in store.connection.execute(
            "SELECT stage,attempts FROM sync_jobs"
        )] == [("done", 0)]
        assert not calls, "fresh local stage must be published by Rust"

def test_declined_file_scope_preserves_old_rust_sqlite_writer(tmp_path, monkeypatch):
    tmp_path.chmod(0o700)
    with Store(tmp_path / "archive.sqlite") as store:
        store.archive_instance_id()
        store.set_setting("notebook_id", "synthetic-notebook")
        store.ingest(conversation(external_id="compatibility-fixture"))
        store.workspace.mkdir(mode=0o755)
        store.workspace.chmod(0o755)
        engine = SyncEngine(store, SegmentBuilder(store), Remote(), store.workspace / "sync")
        real_popen = subprocess.Popen
        versions = []

        def observe(argv, *args, **kwargs):
            if len(argv) > 1 and argv[1] == "--append-fresh-outbound":
                versions.append(json.loads(os.pread(int(argv[2]), 4096, 0))["version"])
            return real_popen(argv, *args, **kwargs)

        monkeypatch.setattr(subprocess, "Popen", observe)
        with archive_lock(store.path):
            engine.builder.build()
            engine._enqueue()
        assert versions == [3, 1]  # Native v3 file-scope decline skips equivalent v2.
        assert store.connection.execute("SELECT count(*) FROM sync_jobs").fetchone()[0] == 1
        assert len(list(engine.output_dir.glob("*.md"))) == 1
        assert not engine.adapter.operations
