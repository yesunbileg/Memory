import hashlib
import json
import os
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation
from test_sync import Remote, make_retries_due
from test_upload_registration import SOURCE_ID, synthetic_sdk

from ai_memory import rust_sync_finish_cleanup as owner
from ai_memory import rust_sync_link_ready as writer
from ai_memory.rust_catalog import _BridgeError
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


class Crash(BaseException):
    """Simulated termination after an actual Rust WAL commit."""


@pytest.fixture
def native_owner(monkeypatch):
    value = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not value:
        pytest.skip("requires built sync clock")
    binary = Path(value)
    monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
    return binary, writer._run_local_rust


@pytest.mark.parametrize(
    "fault",
    [
        "none",
        "lost_native_ack",
        "before_commit",
        "after_commit_crash",
        "changed_map",
        "changed_segment",
        "changed_bytes",
        "changed_both",
    ],
)
async def test_verified_provider_ready_link_is_atomic_and_never_resends_after_restart(
    fault,
    tmp_path,
    monkeypatch,
    native_owner,
):
    binary, actual = native_owner
    http = []
    packets = []
    adapter, _ = synthetic_sdk(monkeypatch, http)
    path = tmp_path / "archive"
    out = tmp_path / "out"
    store = None
    damaged = None

    class Gateway(Remote):
        async def upload_tracked(self, file, name, callback):
            monkeypatch.setattr("test_upload_registration.TITLE", name)
            source = await adapter.upload_tracked(file, name, callback)
            self.sources[source] = {"title": name, "text": file.read_text(), "ready": False}
            raise TimeoutError("synthetic provider acknowledgment lost after transferring bytes")

    remote = Gateway()

    def invoke(argv, **kwargs):
        assert argv[:2] == [str(binary), "--link-sync-ready"]
        fd = int(argv[2])
        assert kwargs["pass_fds"] == (fd,)
        packet = json.loads(os.pread(fd, 48 * 1024, 0))
        packets.append(packet)
        assert packet["source"] == SOURCE_ID
        assert packet["status"] == "processing"
        assert packet["failure_phase"] == "finalize_uncertain"
        assert packet["mapped_source"] == predecessor
        assert remote.sources[SOURCE_ID]["ready"] is True
        if len(packets) == 1:
            if fault == "before_commit":
                raise _BridgeError("stopped before readiness linkage")
            if fault == "changed_map":
                with store.connection:
                    store.connection.execute("UPDATE source_map SET revision=99")
            if fault == "changed_segment":
                with store.connection:
                    store.connection.execute(
                        "UPDATE segments SET revision=3 WHERE id=?", (packet["segment"],)
                    )
            if fault in {"changed_bytes", "changed_both"}:
                nonlocal damaged
                damaged = store.connection.execute(
                    "SELECT snapshot,sha256 FROM outbound_revisions WHERE revision=2"
                ).fetchone()[:]
                with store.connection:
                    if fault == "changed_both":
                        store.connection.execute(
                            "UPDATE outbound_revisions SET snapshot=X'00',sha256=? WHERE revision=2",
                            (hashlib.sha256(b"\0").hexdigest(),),
                        )
                    else:
                        store.connection.execute(
                            "UPDATE outbound_revisions SET snapshot=X'00' WHERE revision=2"
                        )
        result = actual(argv, **kwargs)
        ack = json.loads(result)
        if len(packets) == 1 and fault in {
            "changed_map",
            "changed_segment",
            "changed_bytes",
            "changed_both",
        }:
            assert ack["status"] == "conflict"
            return result
        assert ack["status"] == "committed"
        assert (
            store.connection.execute("SELECT source_id FROM source_map").fetchone()[0] == SOURCE_ID
        )
        assert (
            store.connection.execute(
                "SELECT stage FROM sync_jobs WHERE new_source_id=?", (SOURCE_ID,)
            ).fetchone()[0]
            == "cleanup"
        )
        if len(packets) == 1 and fault == "lost_native_ack":
            raise _BridgeError("stopped after Rust committed before delivering ACK")
        if len(packets) == 1 and fault == "after_commit_crash":
            raise Crash
        return result

    try:
        # Seed a known predecessor via a portable adapter. Its identity is
        # intentionally distinct from the synthetic pinned SDK's replacement.
        history = Remote()
        data = conversation()
        with Store(path) as store:
            store.ingest(data)
            assert (await SyncEngine(store, SegmentBuilder(store), history, out).run_once())[
                "completed"
            ] == 1
            predecessor = next(iter(history.sources))
            remote.sources = history.sources
            data["messages"][0]["text"] += " replacement"
            store.ingest(data)
            failed = await SyncEngine(store, SegmentBuilder(store), remote, out).run_once()
            assert failed["blocked"][0]["reason"] == "TimeoutError"
            assert (
                store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
                == predecessor
            )

        monkeypatch.setattr(writer, "_run_local_rust", invoke)
        with Store(path, existing=True) as store:
            make_retries_due(store)
            engine = SyncEngine(store, SegmentBuilder(store), remote, out)
            if fault == "after_commit_crash":
                with pytest.raises(Crash):
                    await engine.run_once()
                assert predecessor in remote.sources
            else:
                result = await engine.run_once()
                expected = fault in {"none", "lost_native_ack"}
                assert (result["completed"], result["deferred"]) == (
                    int(expected),
                    int(not expected),
                )
            if fault in {
                "before_commit",
                "changed_map",
                "changed_segment",
                "changed_bytes",
                "changed_both",
            }:
                assert (
                    store.connection.execute(
                        "SELECT 1 FROM source_receipts WHERE source_id=?", (SOURCE_ID,)
                    ).fetchone()
                    is None
                )
                assert (
                    store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
                    == predecessor
                )
                assert ("delete", predecessor) not in remote.operations
                with store.connection:
                    if fault == "changed_map":
                        store.connection.execute("UPDATE source_map SET revision=1")
                    if fault == "changed_segment":
                        store.connection.execute("UPDATE segments SET revision=2 WHERE revision=3")
                    if fault in {"changed_bytes", "changed_both"}:
                        store.connection.execute(
                            "UPDATE outbound_revisions SET snapshot=?,sha256=? WHERE revision=2",
                            damaged,
                        )

        with Store(path, existing=True) as store:
            make_retries_due(store)
            await SyncEngine(store, SegmentBuilder(store), remote, out).run_once()
            assert store.connection.execute(
                "SELECT stage,new_source_id FROM sync_jobs WHERE revision=2"
            ).fetchone()[:] == ("done", SOURCE_ID)
            assert store.connection.execute("SELECT source_id,revision FROM source_map").fetchone()[
                :
            ] == (
                SOURCE_ID,
                2,
            )
            assert (
                store.connection.execute(
                    "SELECT remote_state FROM source_receipts WHERE source_id=?", (SOURCE_ID,)
                ).fetchone()[0]
                == "ready"
            )
        assert remote.operations.count(("delete", predecessor)) == 1
        assert http.count("register") == http.count("start") == 1
        assert sum(isinstance(entry, bytes) for entry in http) == 1
    finally:
        await adapter.close()


@pytest.mark.parametrize("configured", [False, True], ids=["unconfigured", "configured"])
async def test_native_ready_link_matches_portable_table_bytes_and_status(
    tmp_path,
    monkeypatch,
    native_owner,
    configured,
):
    _, actual = native_owner
    installed = owner.rust_live_sync_clock
    proofs = []
    outputs = []
    now = 1_756_303_408.193_887

    class FrozenDateTime(datetime):
        @classmethod
        def now(cls, tz=None):
            return datetime.fromtimestamp(now, tz=tz)

    def proof(argv, **kwargs):
        result = actual(argv, **kwargs)
        proofs.append(json.loads(result)["status"])
        return result

    generation_writer = writer.run_generation_writer

    def proof_bound(binary, lock, packet, command, name, segment, expected, verify, capture):
        assert configured and command == "--link-sync-ready-bound"
        assert json.loads(packet)["version"] == 4
        generation = generation_writer(binary, lock, packet, command, name, segment, expected, verify, capture)
        assert generation is not None and generation != expected
        verify(baseline=generation)
        proofs.append("committed")
        return generation

    monkeypatch.setattr("ai_memory.segments.datetime", FrozenDateTime)
    monkeypatch.setattr("ai_memory.sync.time.time", lambda: now)
    monkeypatch.setattr(writer, "_run_local_rust", proof)
    monkeypatch.setattr(writer, "run_generation_writer", proof_bound)
    for label, state in [
        ("portable", SimpleNamespace(_binary=lambda: tmp_path / "missing")),
        ("native", installed),
    ]:
        monkeypatch.setattr(owner, "rust_live_sync_clock", state)
        root = tmp_path / label
        root.mkdir(mode=0o700)
        with Store(root / "archive") as store:
            store.set_setting("receipt_key", "bb" * 32)
            store.set_setting("archive_instance_id", "cc" * 16)
            if configured:
                store.set_setting("notebook_id", "synthetic-ready-link-parity")
            remote = Remote()
            engine = SyncEngine(store, SegmentBuilder(store), remote, root / "out")
            data = conversation()
            store.ingest(data)
            initial = await engine.run_once()
            data["messages"][0]["text"] += " changed"
            store.ingest(data)
            replacement = await engine.run_once()
            outputs.append(
                (
                    initial,
                    replacement,
                    remote.operations,
                    "\n".join(store.connection.iterdump()).encode(),
                )
            )
    assert outputs[0] == outputs[1]
    assert proofs == ["committed", "committed"]


async def test_docs_configured_archive_retains_portable_readiness_commit(
    tmp_path, monkeypatch, native_owner
):
    # Even a present but inactive Docs configuration is outside the scoped
    # Rust writer. A legacy markdown artifact must still complete normally.
    monkeypatch.setattr(writer, "_run_local_rust", lambda *a, **k: pytest.fail("unsupported Docs"))
    with Store(tmp_path / "archive") as store:
        store.set_setting("docs_web_session", None)
        store.ingest(conversation())
        remote = Remote()
        assert (
            await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "out").run_once()
        )["completed"] == 1
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"
