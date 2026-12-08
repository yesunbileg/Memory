"""Run ordinary offline reconciliation through the actual Rust receipt writer."""

import os
import shutil
from pathlib import Path

import pytest
from test_private_docs_resident_inventory import prepare
from test_sync import Remote

from ai_memory import publication, rust_live_sync_clock
from ai_memory.archive_lock import archive_lock
from ai_memory.notebook import NotebookLMError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.mark.parametrize(
    "fault",
    [
        "normal", "lost_ack", "before_commit", "binding_changed", "receipt_changed",
        "mismatched", "old_helper",
    ],
)
async def test_exact_docs_receipt_refresh_real_rust_and_no_replay(tmp_path, monkeypatch, fault):
    helper = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not helper:
        pytest.skip("actual sync clock required")
    from ai_memory import rust_docs_ready_writer as writer

    packaged = tmp_path / "memory-rust-sync-clock"
    shutil.copy2(helper, packaged)
    monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: packaged)
    monkeypatch.setattr(writer, "bundled_helper", lambda _: packaged)
    monkeypatch.delenv("AI_MEMORY_EXPERIMENT_DOCS_READY_WRITER", raising=False)
    monkeypatch.setattr(writer.time, "time", lambda: 500.25)
    portable = fault in {"mismatched", "old_helper"}
    actual = writer._run_local_rust
    invocations = []
    probes = []

    def dispatch(argv, **kwargs):
        if argv[1] == "--docs-ready-writer-capability-v1":
            assert len(argv) == 2 and argv[0].startswith("/proc/self/fd/")
            assert kwargs.get("inherited_stdin") is None
            assert kwargs["pass_fds"] == (int(argv[0].split("/")[-1]),)
            probes.append(1)
            if fault == "old_helper":
                raise writer._BridgeError("old helper does not advertise writer")
            return actual(argv, **kwargs)
        invocations.append(argv[1])
        assert argv[1] == "--refresh-sync-docs-ready"
        assert argv[0].startswith("/proc/self/fd/")
        assert kwargs["pass_fds"] == (int(argv[2]), int(argv[0].split("/")[-1]))
        if fault == "before_commit":
            raise writer._BridgeError("stopped before commit")
        if fault == "binding_changed":
            store.set_setting("notebook_identity", {"account": "different@example.invalid"})
        if fault == "receipt_changed":
            with store.connection:
                store.connection.execute(
                    "UPDATE source_receipts SET verified_at=45 WHERE source_id='private-source-0'"
                )
        reply = actual(argv, **kwargs)
        if fault == "lost_ack":
            raise writer._BridgeError("lost committed receipt")
        return reply

    monkeypatch.setattr(writer, "_run_local_rust", dispatch)
    original_observe = publication.observe_inventory
    calls = []

    def portable_observe(*args, **kwargs):
        calls.append(1)
        assert portable
        return original_observe(*args, **kwargs)

    monkeypatch.setattr("ai_memory.sync.observe_inventory", portable_observe)
    with Store(tmp_path / "archive") as store:
        inventory = prepare(store)
        # All current mappings need a positive exact Drive link and existing
        # durable receipt. Include the ordinary primary of the second segment.
        with store.connection:
            store.connection.execute("INSERT INTO google_docs_publications VALUES('SEG-002',1,0,1)")
            store.connection.execute(
                """INSERT INTO google_docs_parts(segment_id,part,document_id,source_id)
                   VALUES('SEG-002',0,'expected-second','private-source-1')"""
            )
        inventory[0]["drive_document_id"] = "expected-primary"
        inventory[1]["drive_document_id"] = "expected-second"
        inventory.append(
            {
                "id": "private-tail",
                "ready": True,
                "title": "tail",
                "drive_document_id": "unrelated" if fault == "mismatched" else "expected-tail",
            }
        )
        remote = Remote()
        remote.sources = {
            source["id"]: {key: value for key, value in source.items() if key != "id"}
            for source in inventory
        }
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "out")
        before = tuple(
            store.connection.execute(
                "SELECT source_id, remote_state, verified_at FROM source_receipts ORDER BY source_id"
            ).fetchall()
        )
        with archive_lock(store.path):
            if fault in {"before_commit", "binding_changed", "receipt_changed"}:
                with pytest.raises(NotebookLMError, match="not confirmed"):
                    await engine._reconcile_mapped_sources()
            else:
                assert await engine._reconcile_mapped_sources() == []
        after = tuple(
            store.connection.execute(
                "SELECT source_id, remote_state, verified_at FROM source_receipts ORDER BY source_id"
            ).fetchall()
        )
        if fault in {"before_commit", "binding_changed"}:
            assert before == after
        elif fault == "receipt_changed":
            assert [tuple(row) for row in after] == [
                (row[0], row[1], 45 if row[0] == "private-source-0" else row[2]) for row in before
            ]
        elif not portable:
            assert [(row[0], row[1], row[2]) for row in after] == [
                (row[0], "ready", 500.25) for row in before
            ]
        elif fault == "mismatched":
            assert [(row[0], row[1]) for row in after] == [
                ("private-source-0", "ready"),
                ("private-source-1", "ready"),
                ("private-tail", "missing"),
            ]
        else:
            assert [(row[0], row[1], row[2]) for row in after] == [
                (row[0], "ready", 500.25) for row in before
            ]
        assert len(probes) == 1
        assert len(invocations) == int(not portable)
        assert len(calls) == int(portable)
        assert remote.operations == []


@pytest.mark.parametrize("later", ["normal", "lost_ack", "binding_changed"])
async def test_two_observations_share_one_locked_rust_worker(tmp_path, monkeypatch, later):
    helper = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not helper:
        pytest.skip("actual sync clock required")
    monkeypatch.setattr(rust_live_sync_clock, "_binary", lambda: Path(helper))
    monkeypatch.setenv("AI_MEMORY_EXPERIMENT_DOCS_READY_WRITER", "1")
    from ai_memory import rust_docs_ready_writer as writer

    actual_spawn = writer.subprocess.Popen
    actual_receive = writer._receive
    real_send = writer.ReadyDocsLease.send
    processes = []
    replies = []
    candidate_sends = []
    timestamps = iter([500.25, 500.50])
    monkeypatch.setattr(writer.time, "time", lambda: next(timestamps))
    monkeypatch.setattr(
        writer, "_run_local_rust", lambda *_a, **_k: pytest.fail("unexpected one-shot writer")
    )
    monkeypatch.setattr(
        "ai_memory.sync.observe_inventory", lambda *_a, **_k: pytest.fail("unexpected Python write")
    )

    def spawn(*args, **kwargs):
        child = actual_spawn(*args, **kwargs)
        if args[0][1] == "--refresh-sync-docs-ready-session":
            processes.append(child)
        return child

    monkeypatch.setattr(writer.subprocess, "Popen", spawn)

    def receive(*args, **kwargs):
        message = actual_receive(*args, **kwargs)
        replies.append(message)
        if later == "lost_ack" and len(replies) == 3:
            raise writer._BridgeError("synthetic second acknowledgement lost")
        return message

    def send(self, owner, packet):
        candidate_sends.append(1)
        if later == "binding_changed" and len(candidate_sends) == 2:
            store.set_setting("notebook_identity", {"account": "different@example.invalid"})
        return real_send(self, owner, packet)

    monkeypatch.setattr(writer, "_receive", receive)
    monkeypatch.setattr(writer.ReadyDocsLease, "send", send)

    class Counted(Remote):
        reads = 0

        async def list_sources(self):
            self.reads += 1
            # The local process is already started before this provider await.
            assert len(processes) == 1
            return await super().list_sources()

    with Store(tmp_path / "archive") as store:
        inventory = prepare(store)
        with store.connection:
            store.connection.execute("INSERT INTO google_docs_publications VALUES('SEG-002',1,0,1)")
            store.connection.execute(
                """INSERT INTO google_docs_parts(segment_id,part,document_id,source_id)
                   VALUES('SEG-002',0,'expected-second','private-source-1')"""
            )
        inventory[0]["drive_document_id"] = "expected-primary"
        inventory[1]["drive_document_id"] = "expected-second"
        inventory.append(
            {
                "id": "private-tail",
                "ready": True,
                "title": "tail",
                "drive_document_id": "expected-tail",
            }
        )
        remote = Counted()
        remote.sources = {
            source["id"]: {k: v for k, v in source.items() if k != "id"} for source in inventory
        }
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "out")
        with archive_lock(store.path), engine._docs_inventory_writer():
            for expected in (500.25, 500.50):
                if later == "binding_changed" and expected == 500.50:
                    with pytest.raises(NotebookLMError, match="not confirmed"):
                        await engine._reconcile_mapped_sources()
                    persisted = 500.25
                else:
                    assert await engine._reconcile_mapped_sources() == []
                    persisted = expected
                assert [
                    row[0]
                    for row in store.connection.execute(
                        "SELECT DISTINCT verified_at FROM source_receipts"
                    )
                ] == [persisted]
                assert len(processes) == 1
                if expected == 500.25:
                    assert processes[0].poll() is None
        assert processes[0].poll() is not None
        assert remote.reads == 2 and remote.operations == []


@pytest.mark.parametrize("marker", ["remote-absence:private", "sync-attempt-account-v1:private"])
def test_retained_marker_does_not_launch_ready_writer_but_keeps_binding_witness(
    tmp_path, monkeypatch, marker
):
    from ai_memory import rust_docs_ready_writer as writer

    class Lease:
        def prewarm(self, _):
            pytest.fail("a retained marker already rules out the ready writer")

    monkeypatch.setenv("AI_MEMORY_EXPERIMENT_DOCS_READY_WRITER", "1")
    monkeypatch.setattr(writer, "borrow_archive_writer", lambda *a, **k: object())
    with Store(tmp_path / "archive") as store:
        store.set_setting("docs_web_session", {"profile": "synthetic"})
        store.set_setting("notebook_id", "private-notebook")
        with store.connection:
            store.connection.execute("INSERT INTO checkpoints VALUES (?, '{}')", (marker,))
        before = writer.begin_ready_docs_observation(store, Lease())
        assert before is not None
        store.set_setting("notebook_identity", {"account": "rebound@example.invalid"})
        with pytest.raises(NotebookLMError, match="not confirmed"):
            writer.refresh_ready_docs(store, before, {}, Lease())
