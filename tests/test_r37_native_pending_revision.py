"""Exact installed pending revision ownership, without provider access."""

import json
import os
import sqlite3

import pytest

from ai_memory import rust_sync_pending_revision as native
from ai_memory.archive_lock import archive_lock, current_archive_lock_fd
from ai_memory.privacy import snapshot_sha256
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store, digest
from ai_memory.sync import SyncEngine, _filename


@pytest.mark.parametrize(
    "fault", ["normal", "lost_ack", "changed_binding", "conflicting_receipt", "staged_tamper"]
)
@pytest.mark.asyncio
async def test_rust_pending_revision_reconstructs_or_stops(tmp_path, monkeypatch, fault):
    if os.getenv("AI_MEMORY_R30_INSTALLED_WHEEL") != "1":
        pytest.skip("requires the installed native sync clock")
    archive = tmp_path / "fixture.sqlite"
    output = tmp_path / "out"
    segment = "SEG-0001"
    original = "Example fixture with private field"
    text = "Example fixture with exact text"
    hash_original = digest(original)
    old = f"{segment}-r1-{hash_original[:16]}.md"
    title = _filename(segment, 1, text)
    with Store(archive) as store:
        store.set_setting("notebook_id", "synthetic")
        store.set_setting("archive_instance_id", "synthetic-archive")
        db = store.connection
        with db:
            db.execute(
                """INSERT INTO segments(id,state,revision,content_hash,created_at)
                   VALUES(?,'sealed',1,?,'fixture')""",
                (segment, hash_original),
            )
            db.execute(
                "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(1,?,1,?)",
                (segment, old),
            )
            if fault in {"lost_ack", "changed_binding"}:
                db.execute(
                    "INSERT INTO segments(id,state,created_at) VALUES('later','sealed','fixture')"
                )
                db.execute(
                    "INSERT INTO sync_jobs(id,segment_id,revision,title) VALUES(2,'later',1,'later.md')"
                )
            if fault == "conflicting_receipt":
                db.execute("INSERT INTO outbound_revisions VALUES(?,1,3,'other',X'00')", (segment,))
        engine = SyncEngine(store, SegmentBuilder(store), None, output)
        monkeypatch.setattr(engine, "_prepare_snapshot", lambda *_: (original, text, title))

        calls = []
        run = native._run_local_rust

        def trace(argv, **kwargs):
            command = argv[1]
            calls.append(command)
            assert argv[0].startswith("/proc/self/fd/")
            if fault == "staged_tamper" and command == "--commit-sync-pending-revision-v2":
                assert (output / title).read_bytes() == text.encode()
                (output / title).write_bytes(b"synthetic unexpected staged bytes")
            reply = run(argv, **kwargs)
            if command == "--pending-revision-capability-v2":
                assert "inherited_stdin" not in kwargs and len(kwargs["pass_fds"]) == 1
                if fault == "changed_binding":
                    with sqlite3.connect(archive) as external:
                        external.execute(
                            "UPDATE settings SET value=? WHERE key='notebook_id'",
                            (json.dumps("other-synthetic"),),
                        )
            else:
                assert command == "--commit-sync-pending-revision-v2"
                assert kwargs["inherited_stdin"] == current_archive_lock_fd(archive)
                if fault != "staged_tamper":
                    assert (output / title).read_bytes() == text.encode()
                if fault == "lost_ack":
                    assert reply == b"memory-sync-pending-revision-v2 committed\n"
                    raise _BridgeError("synthetic lost acknowledgement")
            return reply

        def deny_portable(*_):
            raise AssertionError("pending revision replayed by Python")

        monkeypatch.setattr(native, "_run_local_rust", trace)
        monkeypatch.setattr(store, "save_outbound", deny_portable)
        job = db.execute("SELECT * FROM sync_jobs WHERE id=1").fetchone()
        with archive_lock(archive):
            if fault == "normal":
                engine._migrate_pending_snapshot(job)
            elif fault in {"lost_ack", "changed_binding"}:
                processed = []
                process = engine._process

                async def trace_process(candidate):
                    processed.append(candidate["id"])
                    assert candidate["id"] == 1, "later job ran after unconfirmed commit"
                    return await process(candidate)

                monkeypatch.setattr(engine, "_process", trace_process)
                result = {"blocked": [], "completed": 0, "deferred": 0}
                assert await engine._drain_queue(result, set()) == "blocked"
                assert processed == [1]
                assert result == {
                    "blocked": [{"segment_id": segment, "reason": "outbound_snapshot_conflict"}],
                    "completed": 0,
                    "deferred": 1,
                }
                assert [
                    tuple(row)
                    for row in db.execute(
                        "SELECT id,stage,attempts,next_attempt,error,failure_phase FROM sync_jobs "
                        "ORDER BY id"
                    )
                ] == [(1, "pending", 0, 0, None, None), (2, "pending", 0, 0, None, None)]
            else:
                with pytest.raises(native.PendingRevisionUnconfirmed, match="not confirmed"):
                    engine._migrate_pending_snapshot(job)
        assert calls == ["--pending-revision-capability-v2"] + (
            [] if fault == "changed_binding" else ["--commit-sync-pending-revision-v2"]
        )
        committed = fault in {"normal", "lost_ack"}
        assert tuple(db.execute("SELECT title,stage,attempts FROM sync_jobs").fetchone()) == (
            title if committed else old,
            "pending",
            0,
        )
        row = db.execute("SELECT masking_policy,sha256,snapshot FROM outbound_revisions").fetchone()
        if committed:
            assert tuple(row) == (4, snapshot_sha256(text), text.encode())
        elif fault == "conflicting_receipt":
            assert tuple(row) == (3, "other", b"\0")
        else:
            assert row is None
            if fault != "staged_tamper":
                assert not output.exists()
        assert not (output / old).exists()
