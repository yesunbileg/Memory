"""Packaged successor ownership with fully synthetic private WAL fixtures."""

import json
import os
import sqlite3

import pytest

from ai_memory import rust_sync_successor as native
from ai_memory.archive_lock import archive_lock, current_archive_lock_fd
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SnapshotError, SyncEngine


@pytest.mark.parametrize("fault", ["normal", "lost_ack", "rebind", "old_helper"])
def test_native_successor_owns_default_enqueue(tmp_path, monkeypatch, fault):
    if os.getenv("AI_MEMORY_R30_INSTALLED_WHEEL") != "1":
        pytest.skip("requires installed wheel's bundled sync clock")
    archive = tmp_path / "fixture.sqlite"
    with Store(archive) as store:
        store.set_setting("notebook_id", "synthetic")
        store.set_setting("archive_instance_id", "synthetic-archive")
        db = store.connection
        names = ("eligible", "attested", "retired", "missing", "dot", "root", "child", "current")
        expected = {name: 1 for name in names}
        with db:
            db.executemany(
                "INSERT INTO segments(id,state,revision,created_at) VALUES(?,?,1,'fixture')",
                [(name, "retired" if name == "retired" else "sealed") for name in names],
            )
            db.executemany(
                "INSERT INTO source_map VALUES(?,?,1)",
                [(n, f"synthetic-{n}") for n in names],
            )
            db.execute(
                "INSERT INTO source_receipts VALUES('synthetic-attested','attested',1,3,'hash',0,'ready')"
            )
            db.execute("INSERT INTO segment_parents VALUES('child','root')")
            db.executemany(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id)
                VALUES(?,1,'synthetic-title',?,?)""",
                [
                    ("missing", "missing", None),
                    ("root", "registered", "known"),
                    ("current", "uncertain", None),
                ],
            )
            db.execute("INSERT INTO outbound_revisions VALUES('current',1,3,'hash',X'00')")
            db.execute(
                """INSERT INTO conversations(id,external_id,platform,account,models)
                VALUES('d','dot:fixture','chatgpt','fixture','[]')"""
            )
            db.execute(
                """INSERT INTO messages(id,conversation_id,native_id,sequence,role,kind,text,content_hash)
                VALUES('message','d','fixture',1,'user','text','synthetic','fixture')"""
            )
            db.execute("INSERT INTO segment_messages VALUES('dot','message',1)")

        calls = []
        original = native._run_local_rust

        def trace(argv, **kwargs):
            command = argv[1]
            assert argv[0].startswith("/proc/self/fd/")
            calls.append(command)
            if command == "--successor-capability-v1":
                assert "inherited_stdin" not in kwargs and len(kwargs["pass_fds"]) == 1
                if fault == "old_helper":
                    raise _BridgeError("unsupported capability")
                reply = original(argv, **kwargs)
                if fault == "rebind":
                    with sqlite3.connect(archive) as external:
                        external.execute(
                            "UPDATE settings SET value=? WHERE key='notebook_id'",
                            (json.dumps("other-synthetic"),),
                        )
                return reply
            assert command == "--prepare-sync-successor"
            assert kwargs["inherited_stdin"] == current_archive_lock_fd(archive)
            assert original(argv, **kwargs) == b"memory-sync-successor-v1 committed\n"
            if fault == "lost_ack" and calls.count(command) == 1:
                raise _BridgeError("lost synthetic acknowledgement")
            return b"memory-sync-successor-v1 committed\n"

        def never_fallback(_held):
            raise AssertionError("unexpected portable successor mutation")

        following = []
        monkeypatch.setattr(native, "_run_local_rust", trace)
        engine = SyncEngine(store, SegmentBuilder(store), None, tmp_path / "out")
        if fault != "old_helper":
            monkeypatch.setattr(engine, "_migrate_mapped_sources", never_fallback)
        monkeypatch.setattr(
            engine, "_fresh_outbound_writer", lambda *_: following.append(True) or True
        )
        with archive_lock(archive):
            if fault in {"lost_ack", "rebind"}:
                with pytest.raises(SnapshotError):
                    engine._enqueue()
                assert following == []
            else:
                engine._enqueue()
                assert following == [True]
            if fault == "lost_ack":
                engine._enqueue()
                assert following == [True]
        if fault != "rebind":
            expected.update(eligible=2, current=2)
        assert dict(db.execute("SELECT id,revision FROM segments")) == expected
        assert calls == ["--successor-capability-v1"] + (
            [] if fault in {"rebind", "old_helper"} else ["--prepare-sync-successor"]
        ) + (
            ["--successor-capability-v1", "--prepare-sync-successor"] if fault == "lost_ack" else []
        )
        assert db.execute("SELECT count(*) FROM sync_jobs").fetchone()[0] == 3
        assert {row[0] for row in db.execute("SELECT revision FROM source_map")} == {1}
