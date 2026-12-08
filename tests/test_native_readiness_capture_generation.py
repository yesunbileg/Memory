"""Successful readiness on an old generation is not authorization to link."""

import asyncio
import json
import os
import sqlite3

import pytest
from test_native_sync_job_installed import admit_archive
from test_store import conversation
from test_sync import Remote

from ai_memory import rust_sync_read_retry
from ai_memory import sync as sync_module
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine

pytestmark = pytest.mark.skipif(
    os.environ.get("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired native runtime",
)


@pytest.mark.asyncio
@pytest.mark.parametrize("fault", ["unrelated", "own", "rebind", "receipt", "registration",
                                   "wrong_text", "missing", "second_edit", "cancel", "cancel_proof",
                                   "probe_rebind"])
async def test_readiness_capture_generation_requires_fresh_exact_proof(tmp_path, monkeypatch, fault):
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    first = conversation(external_id="first")
    second = conversation(external_id="second")
    first["messages"][0]["text"] = "first snapshot"
    second["messages"][0]["text"] = "stale snapshot"
    before = []
    observations = []
    links = []
    actual_link = sync_module.link_ready_source
    actual_readiness = sync_module.open_native_readiness

    native_retry_calls = []
    actual_retry_child = rust_sync_read_retry._run_local_rust

    def observe_retry_child(args, **kwargs):
        assert args[1] == "--observe-sync-read-retry"
        reply = actual_retry_child(args, **kwargs)
        native_retry_calls.append(reply)
        if fault == "probe_rebind" and len(native_retry_calls) == 1:
            # The child returned a positive old-generation observation.
            # A second connection changes and restores the same setting
            # before the Python receipt is consumed.
            with sqlite3.connect(path) as reader:
                before.extend((
                    list(reader.execute("SELECT * FROM sync_jobs WHERE segment_id='SEG-001'")),
                    list(reader.execute("SELECT * FROM outbound_revisions WHERE segment_id='SEG-001'")),
                ))
            with sqlite3.connect(path) as writer:
                writer.execute("INSERT INTO settings VALUES('notebook_identity', ?)",
                               (json.dumps("temporarily rebound"),))
                writer.commit()
                writer.execute("DELETE FROM settings WHERE key='notebook_identity'")
        return reply

    monkeypatch.setattr(rust_sync_read_retry, "_run_local_rust", observe_retry_child)

    def witness_native():
        native = actual_readiness()
        assert native is not None
        return native

    def witness_link(store, job, **kwargs):
        linked = actual_link(store, job, **kwargs)
        links.append((job["segment_id"], linked))
        return linked

    monkeypatch.setattr(sync_module, "open_native_readiness", witness_native)
    monkeypatch.setattr(sync_module, "link_ready_source", witness_link)

    def rows(db, sql, args=()):
        return [tuple(row) for row in db.execute(sql, args)]

    class CaptureRemote(Remote):
        changed = False

        async def wait_ready(self, source_id):
            await super().wait_ready(source_id)
            if not self.changed:
                self.changed = True
                with Store(path, existing=True) as writer:
                    db = writer.connection
                    before.extend((
                        rows(db, "SELECT * FROM sync_jobs WHERE segment_id='SEG-001'"),
                        rows(db, "SELECT * FROM outbound_revisions WHERE segment_id='SEG-001'"),
                    ))
                    edited = first if fault == "own" else second
                    edited["messages"][0]["text"] = "fresh snapshot"
                    writer.ingest(edited)
                    with db:
                        if fault == "rebind":
                            db.execute("INSERT OR REPLACE INTO settings VALUES('notebook_identity',?)",
                                       (json.dumps("other synthetic account"),))
                        elif fault == "registration":
                            db.execute("DELETE FROM registered_sources WHERE source_id=?", (source_id,))
                        elif fault == "receipt":
                            db.execute("""INSERT INTO source_receipts(source_id,segment_id,revision,
                                       masking_policy,sha256,verified_at,remote_state)
                                       SELECT ?,segment_id,revision,masking_policy,sha256,1,'ready'
                                       FROM outbound_revisions WHERE segment_id='SEG-001'""", (source_id,))
                if fault == "missing":
                    self.sources.pop(source_id)
                if fault == "cancel":
                    raise asyncio.CancelledError

        async def list_sources(self):
            if self.changed:
                observations.append("inventory")
            return await super().list_sources()

        async def get_source_text(self, source_id):
            observations.append(("known-source", source_id))
            if fault == "cancel_proof":
                raise asyncio.CancelledError
            if fault == "second_edit":
                second["messages"][0]["text"] = "newer snapshot"
                with Store(path, existing=True) as writer:
                    writer.ingest(second)
            text = await super().get_source_text(source_id)
            return text + " tampered" if fault == "wrong_text" else text

    remote = CaptureRemote()
    with Store(path) as store:
        admit_archive(store)
        store.ingest(first)
        store.ingest(second)
        engine = SyncEngine(store, SegmentBuilder(store, target_words=3), remote, tmp_path / "md")
        if fault in {"cancel", "cancel_proof"}:
            with pytest.raises(asyncio.CancelledError):
                await engine.run_once()
            result = None
        else:
            result = await engine.run_once()
        db = store.connection
        assert len(native_retry_calls) > 0
        assert native_retry_calls[0] == b'{"version":1,"eligible":true}\n'
        if fault == "registration":
            assert native_retry_calls[-1] == b'{"version":1,"eligible":false}\n'
        assert rows(db, "SELECT * FROM outbound_revisions WHERE segment_id='SEG-001'") == before[1]
        if fault == "unrelated":
            assert result["blocked"] == [] and result["completed"] == 2
            assert links == [("SEG-001", True), ("SEG-002", True)]
            assert observations[:2] == ["inventory", ("known-source", "source-1")]
            assert [a for a, _ in remote.operations] == ["upload", "ready", "upload", "ready"]
            assert any("fresh snapshot" in row["text"] for row in remote.sources.values())
            assert all("stale snapshot" not in row["text"] for row in remote.sources.values())
            assert len(rows(db, "SELECT * FROM source_receipts")) == 2
        else:
            if result is not None:
                assert result["blocked"] == [
                    {"segment_id": "SEG-001", "reason": "outbound_snapshot_conflict"}
                ]
                assert result["completed"] == 0
            assert not links
            expected = ["upload"] if fault == "probe_rebind" else ["upload", "ready"]
            assert [a for a, _ in remote.operations] == expected
            assert rows(db, "SELECT * FROM sync_jobs WHERE segment_id='SEG-001'") == before[0]
            assert rows(db, "SELECT * FROM source_map") == []
            assert len(rows(db, "SELECT * FROM source_receipts")) == (fault == "receipt")
            assert len(rows(db, "SELECT * FROM registered_sources")) == (fault != "registration")
            if fault in {"own", "rebind", "receipt", "registration", "cancel", "probe_rebind"}:
                assert observations == []
            elif fault == "missing":
                assert observations == ["inventory"]
            else:
                assert observations == ["inventory", ("known-source", "source-1")]
