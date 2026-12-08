import time

import pytest
from test_store import conversation

from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store, digest
from ai_memory.sync import SyncEngine


def make_retries_due(store):
    """Simulate reaching persisted retry deadlines without sleeping in a test."""
    with store.connection:
        store.connection.execute("UPDATE sync_jobs SET next_attempt=0")


class Remote:
    """Explicit in-memory service simulator; not a NotebookLM retrieval engine."""

    def __init__(self):
        self.sources = {}
        self.operations = []
        self.fail_upload = False
        self.lose_response = False
        self.fail_ready = False
        self.fail_delete = False
        self.peak_sources = 0

    async def list_sources(self):
        return [dict(id=k, **v) for k, v in self.sources.items()]

    async def get_source_text(self, source_id):
        return self.sources[source_id]["text"]

    async def upload(self, path, title):
        self.operations.append(("upload", title))
        if self.fail_upload:
            exc = ConnectionError("synthetic network failure before registration")
            exc.definitely_not_sent = True
            raise exc
        key = f"source-{len(self.operations)}"
        self.sources[key] = {
            "title": title,
            "ready": False,
            "text": path.read_bytes().decode("utf-8"),
        }
        self.peak_sources = max(self.peak_sources, len(self.sources))
        if self.lose_response:
            self.lose_response = False
            raise TimeoutError("response lost after remote created source")
        return key

    async def wait_ready(self, source_id):
        self.operations.append(("ready", source_id))
        if self.fail_ready:
            raise TimeoutError("processing not ready")
        self.sources[source_id]["ready"] = True

    async def delete(self, source_id):
        self.operations.append(("delete", source_id))
        if self.fail_delete:
            raise ConnectionError("synthetic deletion failure")
        self.sources.pop(source_id, None)


async def test_progress_reports_live_segment_phases_during_replacement(tmp_path):
    progress = []

    class ObservedRemote(Remote):
        async def upload(self, path, title):
            assert progress[-1]["phase"] == "upload"
            assert progress[-1]["segment_id"] == "SEG-001"
            return await super().upload(path, title)

        async def wait_ready(self, source_id):
            assert progress[-1]["phase"] == "readiness"
            assert progress[-1]["segment_id"] == "SEG-001"
            await super().wait_ready(source_id)

        async def delete(self, source_id):
            assert progress[-1]["phase"] == "cleanup"
            assert progress[-1]["segment_id"] == "SEG-001"
            await super().delete(source_id)

    with Store(tmp_path / "db") as store:
        chat = conversation()
        store.ingest(chat)
        remote = ObservedRemote()
        engine = SyncEngine(
            store, SegmentBuilder(store), remote, tmp_path / "md", progress=progress.append
        )
        assert (await engine.run_once())["completed"] == 1
        old_id = next(iter(remote.sources))
        progress.clear()
        chat["messages"][0]["text"] = "replacement revision"
        store.ingest(chat)
        result = await engine.run_once()

    assert result["completed"] == 1
    assert result["blocked"] == []
    assert progress[:2] == [{"phase": "prepare"}, {"phase": "reconcile"}]
    assert [event["phase"] for event in progress[-5:]] == [
        "upload",
        "upload",
        "readiness",
        "cleanup",
        "cleanup",
    ]
    assert progress[-5]["tasks_processed"] == 0
    assert progress[-1]["tasks_processed"] == progress[-1]["tasks_total"] == 1
    assert "upload_bytes_acknowledged" not in progress[-5]
    assert progress[-4]["upload_bytes_acknowledged"] > 0
    assert old_id not in remote.sources


@pytest.mark.asyncio
async def test_sync_rebuilds_a_pending_snapshot_changed_by_capture(tmp_path):
    path = tmp_path / "db"
    first = conversation(external_id="first")
    second = conversation(external_id="second")
    first["messages"][0]["text"] = "first snapshot"
    second["messages"][0]["text"] = "stale snapshot"

    class ConcurrentCapture(Remote):
        async def wait_ready(self, source_id):
            await super().wait_ready(source_id)
            if self.sources[source_id]["title"].startswith("SEG-001-"):
                second["messages"][0]["text"] = "fresh snapshot"
                with Store(path, existing=True) as writer:
                    writer.ingest(second)

    with Store(path) as store:
        store.ingest(first)
        store.ingest(second)
        remote = ConcurrentCapture()
        engine = SyncEngine(store, SegmentBuilder(store, target_words=3), remote, tmp_path / "md")
        result = await engine.run_once()
        assert result["blocked"] == []
        assert result["completed"] == 2
        assert result["status"]["sync_status"] == "up_to_date"
        assert len(remote.sources) == 2
        assert any("fresh snapshot" in row["text"] for row in remote.sources.values())
        assert all("stale snapshot" not in row["text"] for row in remote.sources.values())


@pytest.mark.asyncio
async def test_sync_rechecks_pending_snapshot_after_remote_inventory(tmp_path):
    path = tmp_path / "db"
    c = conversation()
    c["messages"][0]["text"] = "stale snapshot"

    class ConcurrentCapture(Remote):
        changed = False

        async def list_sources(self):
            if not self.changed:
                self.changed = True
                c["messages"][0]["text"] = "fresh snapshot"
                with Store(path, existing=True) as writer:
                    writer.ingest(c)
            return await super().list_sources()

    with Store(path) as store:
        store.ingest(c)
        remote = ConcurrentCapture()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        result = await engine.run_once()
        assert result["blocked"] == []
        assert result["completed"] == 1
        assert result["status"]["sync_status"] == "up_to_date"
        [source] = remote.sources.values()
        assert "fresh snapshot" in source["text"]
        assert "stale snapshot" not in source["text"]
        assert sum(kind == "upload" for kind, _ in remote.operations) == 1


@pytest.mark.asyncio
async def test_sync_defers_a_segment_that_changes_again_during_the_retry(tmp_path):
    path = tmp_path / "db"
    c = conversation()

    class BusyCapture(Remote):
        checks = 0

        async def list_sources(self):
            self.checks += 1
            c["messages"][0]["text"] = f"capture edit {self.checks}"
            with Store(path, existing=True) as writer:
                writer.ingest(c)
            return await super().list_sources()

    with Store(path) as store:
        store.ingest(c)
        remote = BusyCapture()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        result = await engine.run_once()
        assert result["blocked"] == []
        assert result["completed"] == 0
        assert result["deferred"] == 1
        assert result["status"]["sync_status"] == "pending"
        assert remote.checks == 2
        assert not remote.operations


@pytest.mark.asyncio
async def test_replace_waits_for_ready_and_unchanged_sync_is_noop(tmp_path):
    with Store(tmp_path / "db") as store:
        c = conversation()
        store.ingest(c)
        b = SegmentBuilder(store)
        remote = Remote()
        engine = SyncEngine(store, b, remote, tmp_path / "segments")
        await engine.run_once()
        old_id = next(iter(remote.sources))
        before = len(remote.operations)
        await engine.run_once()
        assert len(remote.operations) == before
        c["messages"][0]["text"] = "new revision"
        store.ingest(c)
        remote.fail_ready = True
        await engine.run_once()
        assert old_id in remote.sources
        assert store.connection.execute("SELECT source_id FROM source_map").fetchone()[0] == old_id
        remote.fail_ready = False
        make_retries_due(store)
        await engine.run_once()
        assert old_id not in remote.sources
        assert len(remote.sources) == 1
        assert remote.operations[-2][0] == "ready"
        assert remote.operations[-1] == ("delete", old_id)
        assert store.status()["sync_status"] == "up_to_date"


@pytest.mark.asyncio
async def test_ambiguous_upload_reconciles_after_restart_without_duplicate(tmp_path):
    remote = Remote()
    remote.lose_response = True
    path = tmp_path / "db"
    with Store(path) as store:
        store.ingest(conversation())
        await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md").run_once()
        job = store.connection.execute("SELECT * FROM sync_jobs").fetchone()
        assert job["attempts"] == 1
        assert job["next_attempt"] > time.time()
        assert len(remote.sources) == 1
    with Store(path) as store:
        make_retries_due(store)
        await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md").run_once()
        assert len([o for o in remote.operations if o[0] == "upload"]) == 1
        assert store.status()["sync_status"] == "up_to_date"


@pytest.mark.asyncio
async def test_offline_retry_and_cleanup_persist(tmp_path):
    remote = Remote()
    remote.fail_upload = True
    with Store(tmp_path / "db") as store:
        c = conversation()
        store.ingest(c)
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        await engine.run_once()
        assert store.status()["pending_jobs"] == 1
        attempts = len(remote.operations)
        await engine.run_once()
        assert len(remote.operations) == attempts
        make_retries_due(store)
        remote.fail_upload = False
        await engine.run_once()
        assert store.status()["sync_status"] == "up_to_date"
        c["messages"][0]["text"] = "edited message"
        store.ingest(c)
        remote.fail_delete = True
        await engine.run_once()
        assert len(remote.sources) == 2
        assert store.status()["pending_jobs"] == 1
        uploads = len([o for o in remote.operations if o[0] == "upload"])
        make_retries_due(store)
        remote.fail_delete = False
        await engine.run_once()
        assert len(remote.sources) == 1
        assert len([o for o in remote.operations if o[0] == "upload"]) == uploads


@pytest.mark.asyncio
async def test_real_49_source_overflow_uses_only_one_spare_slot(tmp_path):
    with Store(tmp_path / "db") as store:
        for n in range(50):
            c = conversation(external_id=f"conversation-{n}")
            c["messages"][0]["text"] = f"message {n}"
            store.ingest(c)
        b = SegmentBuilder(store, target_words=2, max_words=10, max_active=49)
        remote = Remote()
        engine = SyncEngine(store, b, remote, tmp_path / "md")
        await engine.run_once()
        assert remote.peak_sources == 50
        assert len(remote.sources) <= 49
        assert store.status()["messages"] == 50
        assert store.status()["unassigned_messages"] == 0
        assert store.status()["sync_status"] == "up_to_date"
        uploaded = "\n".join(s["text"] for s in remote.sources.values())
        for n in range(50):
            assert f"message {n}\n" in uploaded


@pytest.mark.asyncio
async def test_upload_preserves_exact_credential_text_and_local_original(tmp_path):
    with Store(tmp_path / "db") as store:
        remote = Remote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        secret_value = "SyntheticPass987654!"
        secret_text = f"password = '{secret_value}'"
        secret = conversation(
            external_id="synthetic-secret",
            title="Credentials test",
            messages=[dict(conversation()["messages"][0], text=secret_text)],
        )
        store.ingest(secret)
        result = await engine.run_once()
        assert not result["blocked"]
        assert len(remote.sources) == 1
        uploaded = next(iter(remote.sources.values()))["text"]
        assert secret_text in uploaded
        conversation_id = store.connection.execute(
            "SELECT id FROM conversations WHERE external_id='synthetic-secret'"
        ).fetchone()[0]
        assert store.get_conversation(conversation_id)["messages"][0]["text"] == secret_text
        status = store.status()
        assert status["sync_status"] == "up_to_date"
        assert status["ready_conversations"] == 1
        assert status["pending_conversations"] == 0
        assert remote.operations[0][0] == "upload"
        snapshot = next((tmp_path / "md").glob("*.md"), None)
        assert snapshot is None  # completed sync removes its immutable local snapshot


@pytest.mark.asyncio
async def test_existing_foreign_sources_respected_at_quota(tmp_path):
    with Store(tmp_path / "db") as store:
        store.ingest(conversation())
        remote = Remote()
        remote.sources = {f"foreign-{n}": {"title": "foreign", "ready": True} for n in range(50)}
        result = await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md").run_once()
        assert len(remote.sources) == 50
        assert remote.operations == []
        assert result["blocked"]


@pytest.mark.asyncio
async def test_sync_lock_blocks_second_worker(tmp_path):
    import fcntl

    with Store(tmp_path / "db") as store:
        with open(str(store.path) + ".sync.lock", "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with pytest.raises(RuntimeError, match="worker"):
                await SyncEngine(store, SegmentBuilder(store), Remote(), tmp_path / "md").run_once()


@pytest.mark.asyncio
async def test_edit_during_failed_merge_invalidates_retired_parent_citation(tmp_path):
    from ai_memory.gateway import _reference_sources

    with Store(tmp_path / "db") as store:
        remote = Remote()
        builder = SegmentBuilder(store, target_words=2, max_words=10, max_active=3)
        for n in range(3):
            c = conversation(external_id=f"c{n}")
            c["messages"][0]["text"] = f"message {n}"
            store.ingest(c)
        engine = SyncEngine(store, builder, remote, tmp_path / "md")
        await engine.run_once()
        parent = store.connection.execute(
            "SELECT source_id FROM source_map WHERE segment_id='SEG-001'"
        ).fetchone()[0]
        cited = remote.sources[parent]["text"]
        c = conversation(external_id="c3")
        c["messages"][0]["text"] = "message 3"
        store.ingest(c)
        remote.fail_ready = True
        await engine.run_once()
        assert (
            store.connection.execute("SELECT state FROM segments WHERE id='SEG-001'").fetchone()[0]
            == "retired"
        )
        c = conversation(external_id="c0")
        c["messages"][0]["text"] = "edited zero"
        store.ingest(c)
        refs = _reference_sources(store, [{"source_id": parent, "cited_text": cited}])
        assert all("message_ids" not in r for r in refs)


@pytest.mark.asyncio
async def test_invalid_edited_segment_is_never_enqueued_or_uploaded(tmp_path):
    with Store(tmp_path / "db") as store:
        c = conversation()
        c["messages"][0]["text"] = "small"
        store.ingest(c)
        builder = SegmentBuilder(store, target_words=10, max_words=20)
        builder.build()
        c["messages"][0]["text"] = "huge " * 21
        store.ingest(c)
        remote = Remote()
        result = await SyncEngine(store, builder, remote, tmp_path / "md").run_once()
        assert result["blocked"]
        assert remote.operations == []
        assert store.connection.execute("SELECT COUNT(*) FROM sync_jobs").fetchone()[0] == 0


@pytest.mark.asyncio
async def test_terminal_partial_upload_can_recover_without_deleting_old_source(tmp_path):
    from ai_memory.notebook import NotebookLMError

    class PartialRemote(Remote):
        partial_id = None

        async def upload(self, path, title):
            sid = await super().upload(path, title)
            if self.partial_id is None:
                self.partial_id = sid
                error = NotebookLMError("partial upload failed")
                error.source_id = sid
                error.definitely_not_sent = True
                raise error
            return sid

        async def wait_ready(self, source_id):
            if source_id == self.partial_id:
                raise NotebookLMError("terminal processing failed", code="processing_failed")
            await super().wait_ready(source_id)

    with Store(tmp_path / "db") as store:
        store.ingest(conversation())
        remote = PartialRemote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        await engine.run_once()
        for _ in range(2):
            make_retries_due(store)
            await engine.run_once()
        assert remote.partial_id not in remote.sources
        assert len(remote.sources) == 1
        assert store.status()["sync_status"] == "up_to_date"


@pytest.mark.asyncio
async def test_known_body_upload_failure_reuploads_partial_and_keeps_mapping_until_ready(tmp_path):
    from ai_memory.notebook import NotebookLMError

    class BodyFailureRemote(Remote):
        fail_finalize = False
        fail_ready_once = None

        async def upload(self, path, title):
            sid = await super().upload(path, title)
            if self.fail_finalize:
                self.fail_finalize = False
                error = NotebookLMError("upload body failed", code="network_error")
                error.definitely_not_sent = True  # Explicit rejection before body transfer.
                error.source_id = sid
                raise error
            return sid

        async def wait_ready(self, source_id):
            if source_id == self.fail_ready_once:
                self.fail_ready_once = None
                self.operations.append(("ready", source_id))
                raise NotebookLMError("source is not ready", code="not_ready")
            await super().wait_ready(source_id)

    with Store(tmp_path / "db") as store:
        c = conversation()
        store.ingest(c)
        remote = BodyFailureRemote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        await engine.run_once()
        original_source = store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]

        c["messages"][0]["text"] = "edited content that requires a safe replacement"
        store.ingest(c)
        remote.fail_finalize = True
        await engine.run_once()
        upload_job = store.connection.execute("SELECT * FROM sync_jobs ORDER BY id DESC").fetchone()
        failed_partial = upload_job["new_source_id"]
        assert upload_job["stage"] == "processing"
        assert upload_job["error"] == "network_error"
        assert (
            store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
            == original_source
        )

        make_retries_due(store)
        remote.fail_ready_once = "source-4"
        await engine.run_once()
        retry_job = store.connection.execute("SELECT * FROM sync_jobs ORDER BY id DESC").fetchone()
        assert retry_job["stage"] == "processing"
        assert retry_job["new_source_id"] == "source-4"
        assert retry_job["error"] == "not_ready"
        assert failed_partial in retry_job["old_source_ids"]
        assert failed_partial in remote.sources
        assert (
            store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
            == original_source
        )

        uploads = [op for op in remote.operations if op[0] == "upload"]
        assert len(uploads) == 3  # original source, failed body, safe retry
        make_retries_due(store)
        await engine.run_once()
        assert len([op for op in remote.operations if op[0] == "upload"]) == 3
        assert (
            store.connection.execute("SELECT source_id FROM source_map").fetchone()[0] == "source-4"
        )
        assert set(remote.sources) == {"source-4"}
        ready_index = remote.operations.index(("ready", "source-4"))
        assert ready_index < remote.operations.index(("delete", failed_partial))
        assert ready_index < remote.operations.index(("delete", original_source))
        assert store.status()["sync_status"] == "up_to_date"


@pytest.mark.asyncio
async def test_known_upload_failure_reconciles_partial_that_is_already_ready(tmp_path):
    from ai_memory.notebook import NotebookLMError

    class ReadyPartialRemote(Remote):
        fail_finalize = False

        async def upload(self, path, title):
            sid = await super().upload(path, title)
            if self.fail_finalize:
                self.fail_finalize = False
                self.sources[sid]["ready"] = True
                error = NotebookLMError("finalize response failed", code="network_error")
                error.source_id = sid
                raise error
            return sid

    with Store(tmp_path / "db") as store:
        c = conversation()
        store.ingest(c)
        remote = ReadyPartialRemote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        await engine.run_once()
        old_source = store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]

        c["messages"][0]["text"] = "edited content"
        store.ingest(c)
        remote.fail_finalize = True
        await engine.run_once()
        failed_job = store.connection.execute("SELECT * FROM sync_jobs ORDER BY id DESC").fetchone()
        partial_id = failed_job["new_source_id"]
        assert failed_job["error"] == "network_error"
        assert remote.sources[partial_id]["ready"]

        make_retries_due(store)
        await engine.run_once()
        assert len([op for op in remote.operations if op[0] == "upload"]) == 2
        assert (
            store.connection.execute("SELECT source_id FROM source_map").fetchone()[0] == partial_id
        )
        assert set(remote.sources) == {partial_id}
        assert remote.operations.index(("ready", partial_id)) < remote.operations.index(
            ("delete", old_source)
        )


@pytest.mark.asyncio
async def test_terminal_error_never_adopts_ready_source_with_a_different_title(tmp_path):
    with Store(tmp_path / "db") as store:
        store.ingest(conversation())
        builder = SegmentBuilder(store)
        builder.build()
        segment = store.connection.execute("SELECT * FROM segments").fetchone()
        original, safe_text, safe_title = SyncEngine(
            store, builder, Remote(), tmp_path / "md"
        )._prepare_snapshot(segment["id"], segment["revision"])
        assert safe_text != original and "archive_receipt: " in safe_text
        md = tmp_path / "md"
        md.mkdir()
        (md / safe_title).write_text(safe_text, encoding="utf-8")
        with store.connection:
            store.save_outbound(segment["id"], segment["revision"], safe_text)
            store.connection.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id,error,failure_phase)
                VALUES(?,?,?,'processing','foreign-ready','network_error','upload')""",
                (segment["id"], segment["revision"], safe_title),
            )
        remote = Remote()
        remote.sources["foreign-ready"] = {
            "title": "foreign-source.md",
            "ready": True,
            "text": "unrelated source",
        }

        await SyncEngine(store, builder, remote, md).run_once()
        mapped = store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
        assert mapped != "foreign-ready"
        assert "foreign-ready" in remote.sources
        assert len([op for op in remote.operations if op[0] == "upload"]) == 1


@pytest.mark.asyncio
async def test_failed_partial_at_notebook_quota_yields_only_its_uncommitted_slot(tmp_path):
    from ai_memory.notebook import NotebookLMError

    class QuotaRemote(Remote):
        fail_finalize = False

        async def upload(self, path, title):
            sid = await super().upload(path, title)
            if self.fail_finalize:
                self.fail_finalize = False
                error = NotebookLMError("upload body failed", code="network_error")
                error.definitely_not_sent = True  # Explicit rejection before body transfer.
                error.source_id = sid
                raise error
            return sid

    with Store(tmp_path / "db") as store:
        c = conversation()
        store.ingest(c)
        remote = QuotaRemote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        await engine.run_once()
        old_source = store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
        foreign_ids = {f"foreign-{n}" for n in range(48)}
        remote.sources.update(
            {
                source_id: {"title": source_id, "ready": True, "text": "foreign"}
                for source_id in foreign_ids
            }
        )

        c["messages"][0]["text"] = "edited quota-bound message"
        store.ingest(c)
        remote.fail_finalize = True
        await engine.run_once()
        job = store.connection.execute("SELECT * FROM sync_jobs ORDER BY id DESC").fetchone()
        partial_id = job["new_source_id"]
        assert job["error"] == "network_error"
        assert len(remote.sources) == 50
        assert (
            store.connection.execute("SELECT source_id FROM source_map").fetchone()[0] == old_source
        )

        make_retries_due(store)
        await engine.run_once()
        new_source = store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
        assert new_source != old_source
        assert new_source != partial_id
        assert set(remote.sources) == foreign_ids | {new_source}
        retry_upload_index = max(
            index
            for index, operation in enumerate(remote.operations)
            if operation == ("upload", job["title"])
        )
        assert remote.operations.index(("delete", partial_id)) < retry_upload_index
        assert remote.operations.index(("ready", new_source)) < remote.operations.index(
            ("delete", old_source)
        )
        assert store.status()["sync_status"] == "up_to_date"


@pytest.mark.asyncio
async def test_foreign_source_budget_preserves_a_spare_and_merges_before_growth(tmp_path):
    with Store(tmp_path / "db") as store:
        remote = Remote()
        remote.sources["foreign"] = {"title": "Foreign", "ready": True, "text": "Foreign source"}
        builder = SegmentBuilder(store, target_words=2, max_words=10, max_active=49)
        for n in range(49):
            c = conversation(external_id=f"foreign-budget-{n}")
            c["messages"][0]["text"] = f"message {n}"
            store.ingest(c)
        result = await SyncEngine(store, builder, remote, tmp_path / "md").run_once()
        assert result["status"]["sync_status"] == "up_to_date"
        assert len(remote.sources) <= 49
        assert remote.peak_sources <= 50
        assert "foreign" in remote.sources


@pytest.mark.asyncio
async def test_tampered_pending_snapshot_is_never_uploaded(tmp_path):
    with Store(tmp_path / "db") as store:
        store.ingest(conversation())
        remote = Remote()
        remote.fail_upload = True
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        await engine.run_once()
        snapshot = next((tmp_path / "md").glob("*.md"))
        snapshot.write_text("unvalidated altered source")
        make_retries_due(store)
        remote.fail_upload = False
        result = await engine.run_once()
        assert result["blocked"]
        assert not remote.sources


@pytest.mark.asyncio
@pytest.mark.parametrize("stage,error", [("pending", None), ("blocked", "SensitiveData")])
@pytest.mark.parametrize("snapshot_exists", [True, False])
async def test_legacy_pending_snapshot_is_reframed_before_raw_publication(
    tmp_path, stage, error, snapshot_exists
):
    secret = "password = 'SyntheticPass987654!'"
    with Store(tmp_path / "db") as store:
        store.ingest(
            conversation(
                external_id="secret",
                title="Secret",
                messages=[dict(conversation()["messages"][0], text=secret)],
            ),
        )
        builder = SegmentBuilder(store, target_words=1)
        builder.build()
        segment = store.connection.execute("SELECT * FROM segments").fetchone()
        old_snapshot = builder.render(segment["id"])
        old_title = f"{segment['id']}-r{segment['revision']}-{digest(old_snapshot)[:16]}.md"
        md = tmp_path / "md"
        md.mkdir()
        old_path = md / old_title
        if snapshot_exists:
            old_path.write_text(old_snapshot, encoding="utf-8")
        with store.connection:
            cursor = store.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage,error,attempts) VALUES(?,?,?,?,?,1)",
                (segment["id"], segment["revision"], old_title, stage, error),
            )
        job_id = cursor.lastrowid
        remote = Remote()
        engine = SyncEngine(store, builder, remote, md)
        result = await engine.run_once()
        assert not result["blocked"]
        assert len(remote.sources) == 1
        uploaded = next(iter(remote.sources.values()))["text"]
        assert "SyntheticPass987654!" in uploaded
        job = store.connection.execute("SELECT * FROM sync_jobs WHERE id=?", (job_id,)).fetchone()
        assert job["stage"] == "done"
        assert job["title"] != old_title
        from hashlib import sha256

        assert (
            job["title"]
            == f"{segment['id']}-r{segment['revision']}-{sha256(uploaded.encode()).hexdigest()[:16]}.md"
        )
        assert not old_path.exists()
        assert (
            store.get_conversation(
                store.connection.execute(
                    "SELECT id FROM conversations WHERE external_id='secret'"
                ).fetchone()[0]
            )["messages"][0]["text"]
            == secret
        )


def add_legacy_source(engine_store, builder, remote, segment_id="SEG-001"):
    segment = engine_store.connection.execute(
        "SELECT * FROM segments WHERE id=?", (segment_id,)
    ).fetchone()
    original = builder.render(segment_id)
    title = f"{segment_id}-r{segment['revision']}-{digest(original)[:16]}.md"
    with engine_store.connection:
        engine_store.connection.execute(
            "INSERT INTO source_map(segment_id,source_id,revision) VALUES(?,?,?)",
            (segment_id, "legacy-raw", segment["revision"]),
        )
    remote.sources["legacy-raw"] = {"title": title, "ready": True, "text": original}
    return title, original


@pytest.mark.asyncio
async def test_legacy_mapped_raw_source_replaced_but_unproven_copy_never_deleted(tmp_path):
    secret = "password = 'SyntheticPass987654!'"
    with Store(tmp_path / "db") as store:
        store.ingest(
            conversation(
                external_id="mapped-legacy",
                messages=[dict(conversation()["messages"][0], text=secret)],
            ),
        )
        builder = SegmentBuilder(store)
        builder.build()
        remote = Remote()
        old_title, original = add_legacy_source(store, builder, remote)
        result = await SyncEngine(store, builder, remote, tmp_path / "md").run_once()
        assert not result["blocked"]
        assert "SyntheticPass987654!" in original
        assert remote.sources["legacy-raw"]["text"] == original
        published = [row for sid, row in remote.sources.items() if sid != "legacy-raw"]
        assert len(published) == 1 and "SyntheticPass987654!" in published[0]["text"]
        assert not [op for op in remote.operations if op[0] == "delete"]
        assert store.connection.execute("SELECT revision FROM segments").fetchone()[0] == 2
        mapped = store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
        assert mapped in remote.sources
        assert store.status()["sync_status"] == "up_to_date"


@pytest.mark.asyncio
async def test_explicit_legacy_cleanup_retries_completed_replacement(tmp_path):
    from ai_memory.diagnostics import PublicInputError
    from ai_memory.publication import cleanup_legacy_sources

    with Store(tmp_path / "db") as store:
        store.ingest(conversation())
        builder = SegmentBuilder(store)
        builder.build()
        remote = Remote()
        title, old_text = add_legacy_source(store, builder, remote)
        with store.connection:
            store.connection.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id)
                VALUES('SEG-001',1,?,'done','legacy-raw')""",
                (title,),
            )
        remote.sources["same-title"] = {"title": title, "ready": True, "text": old_text}
        await SyncEngine(store, builder, remote, tmp_path / "md").run_once()
        (current,) = store.connection.execute("SELECT source_id FROM source_map").fetchone()
        assert set(remote.sources) == {"legacy-raw", "same-title", current}
        before = remote.operations.copy()

        preview = await cleanup_legacy_sources(store, remote, [])
        assert [row["source_id"] for row in preview["candidates"]] == ["legacy-raw"]
        assert remote.operations == before
        for source_id in ("same-title", current):
            with pytest.raises(PublicInputError):
                await cleanup_legacy_sources(store, remote, ["legacy-raw", source_id])

        remote.sources[current]["ready"] = False
        with pytest.raises(PublicInputError):
            await cleanup_legacy_sources(store, remote, ["legacy-raw"])
        remote.sources[current]["ready"] = True
        assert remote.operations == before

        result = await cleanup_legacy_sources(store, remote, ["legacy-raw"])
        assert result["deleted"] == ["legacy-raw"]
        assert result["candidates"] == []
        assert set(remote.sources) == {"same-title", current}
        assert remote.operations[len(before) :] == [("delete", "legacy-raw")]
        assert (await cleanup_legacy_sources(store, remote, ["legacy-raw"]))["already_absent"] == [
            "legacy-raw"
        ]
        assert (await cleanup_legacy_sources(store, remote, []))["candidates"] == []


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "evidence",
    [
        "absent",
        "unavailable",
        "read_unavailable",
        "unowned",
        "wrong_title",
        "wrong_bytes",
        "verified",
        "verified_local_conflict",
    ],
)
async def test_legacy_inflight_requires_exact_owned_remote_source(tmp_path, evidence):
    secret = "password = 'SyntheticPass987654!'"
    db_path = tmp_path / "db"
    snapshot_dir = tmp_path / "md"
    snapshot_dir.mkdir()

    class ObservedRemote(Remote):
        lose_inventory_once = False

        async def list_sources(self):
            if self.lose_inventory_once:
                self.lose_inventory_once = False
                raise TimeoutError("synthetic failed inventory")
            return await super().list_sources()

        async def get_source_text(self, source_id):
            if evidence == "read_unavailable":
                raise TimeoutError("synthetic failed source read")
            return await super().get_source_text(source_id)

    remote = ObservedRemote()
    with Store(db_path) as store:
        store.ingest(
            conversation(
                external_id="inflight-processing",
                messages=[dict(conversation()["messages"][0], text=secret)],
            )
        )
        builder = SegmentBuilder(store)
        builder.build()
        segment_id, revision = store.connection.execute(
            "SELECT id,revision FROM segments"
        ).fetchone()
        original = builder.render(segment_id)
        old_title = f"{segment_id}-r{revision}-{digest(original)[:16]}.md"
        old_path = snapshot_dir / old_title
        legacy = original.encode("utf-8")
        old_path.write_bytes(legacy)
        if evidence == "verified_local_conflict":
            from ai_memory.sync import _filename

            safe = builder.render_outbound(segment_id)
            conflicting = snapshot_dir / _filename(segment_id, revision, safe)
            conflicting.write_bytes(b"retained conflicting replacement")
            conflict_inode = conflicting.stat().st_ino
        if evidence != "absent":
            remote.sources["legacy-raw"] = {
                "title": "wrong" if evidence == "wrong_title" else old_title,
                "ready": False,
                "text": original + "edited" if evidence == "wrong_bytes" else original,
            }
        with store.connection:
            job_id = store.connection.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id)
                VALUES(?,?,?,'processing','legacy-raw')""",
                (segment_id, revision, old_title),
            ).lastrowid
            if evidence != "verified":
                store.connection.execute(
                    "INSERT INTO legacy_job_snapshots VALUES(?,?,?)", (job_id, old_title, legacy)
                )
            if evidence != "unowned":
                store.connection.execute("INSERT INTO registered_sources VALUES('legacy-raw')")
            if evidence == "unavailable":
                # The original failure stays deferred, but so must an already
                # queued successor when its own retry deadline is due.
                store.connection.execute(
                    "UPDATE segments SET revision=revision+1 WHERE id=?", (segment_id,)
                )
                store.connection.execute(
                    "INSERT INTO sync_jobs(segment_id,revision,title) VALUES(?,?,?)",
                    (segment_id, revision + 1, "superseding-candidate.md"),
                )
    before = {key: value.copy() for key, value in remote.sources.items()}
    for _ in range(2):
        remote.lose_inventory_once = evidence == "unavailable"
        with Store(db_path, existing=True) as store:
            make_retries_due(store)
            result = await SyncEngine(store, SegmentBuilder(store), remote, snapshot_dir).run_once()
    with Store(db_path, existing=True) as store:
        if evidence == "verified":
            assert [kind for kind, _ in remote.operations] == ["upload", "ready", "delete"]
            mapped = store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
            assert (
                mapped != "legacy-raw"
                and "SyntheticPass987654!" in remote.sources[mapped]["text"]
            )
        elif evidence == "verified_local_conflict":
            assert result["completed"] == 0
            assert result["blocked"] == [
                {"segment_id": segment_id, "reason": "outbound_snapshot_conflict"}
            ]
            assert remote.operations == [] and remote.sources == before
            assert old_path.read_bytes() == legacy
            assert conflicting.read_bytes() == b"retained conflicting replacement"
            assert conflicting.stat().st_ino == conflict_inode
            assert tuple(
                store.connection.execute(
                    "SELECT title,stage,new_source_id FROM sync_jobs WHERE id=?", (job_id,)
                ).fetchone()
            ) == (old_title, "processing", "legacy-raw")
            assert not store.connection.execute("SELECT 1 FROM outbound_revisions").fetchone()
        else:
            assert result["completed"] == 0
            assert any(item["reason"] == "UploadUncertain" for item in result["blocked"])
            assert remote.operations == [] and remote.sources == before
            assert old_path.read_bytes() == legacy
            assert not store.connection.execute("SELECT 1 FROM source_map").fetchone()
            assert tuple(
                store.connection.execute(
                    "SELECT title,stage,new_source_id FROM sync_jobs WHERE id=?", (job_id,)
                ).fetchone()
            ) == (old_title, "uncertain", "legacy-raw")
        assert (
            bytes(
                store.connection.execute(
                    "SELECT snapshot FROM legacy_job_snapshots WHERE job_id=?", (job_id,)
                ).fetchone()[0]
            )
            == legacy
        )


@pytest.mark.asyncio
async def test_proven_legacy_source_cannot_bypass_another_unresolved_attempt(tmp_path):
    with Store(tmp_path / "db") as store:
        store.ingest(conversation())
        builder = SegmentBuilder(store)
        builder.build()
        segment, revision = store.connection.execute("SELECT id,revision FROM segments").fetchone()
        with store.connection:
            store.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,?,'older.md','uncertain')",
                (segment, revision),
            )
            store.connection.execute("UPDATE segments SET revision=revision+1")
            revision += 1
            original = builder.render(segment)
            title = f"{segment}-r{revision}-{digest(original)[:16]}.md"
            job_id = store.connection.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id)
                VALUES(?,?,?,'processing','verified')""",
                (segment, revision, title),
            ).lastrowid
            store.connection.execute("INSERT INTO registered_sources VALUES('verified')")
        output = tmp_path / "md"
        output.mkdir()
        (output / title).write_bytes(original.encode())
        remote = Remote()
        remote.sources["verified"] = {"title": title, "ready": True, "text": original}
        engine = SyncEngine(store, builder, remote, output)
        await engine.run_once()
        make_retries_due(store)
        await engine.run_once()
        assert remote.operations == []
        assert tuple(
            store.connection.execute(
                "SELECT stage,new_source_id FROM sync_jobs WHERE id=?", (job_id,)
            ).fetchone()
        ) == ("pending", None)
        assert (
            bytes(
                store.connection.execute(
                    "SELECT snapshot FROM legacy_job_snapshots WHERE job_id=?", (job_id,)
                ).fetchone()[0]
            )
            == original.encode()
        )


@pytest.mark.asyncio
@pytest.mark.parametrize("stage", ["uploading", "uncertain"])
@pytest.mark.parametrize("already_advanced", [False, True])
async def test_legacy_send_without_registration_does_not_enqueue_or_send_a_replacement(
    tmp_path, stage, already_advanced
):
    db_path = tmp_path / "db"
    snapshot_dir = tmp_path / "md"
    snapshot_dir.mkdir()
    remote = Remote()
    secret = "password = 'SyntheticPass987654!'"
    with Store(db_path) as store:
        store.ingest(conversation(messages=[dict(conversation()["messages"][0], text=secret)]))
        builder = SegmentBuilder(store)
        builder.build()
        segment_id, revision = store.connection.execute(
            "SELECT id,revision FROM segments"
        ).fetchone()
        original = builder.render(segment_id)
        title = f"{segment_id}-r{revision}-{digest(original)[:16]}.md"
        legacy = original.encode("utf-8")
        (snapshot_dir / title).write_bytes(legacy)
        remote.sources["possible-lost-ack"] = {"title": title, "ready": False, "text": original}
        with store.connection:
            job_id = store.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,?,?,?)",
                (segment_id, revision, title, stage),
            ).lastrowid
            store.connection.execute(
                "INSERT INTO legacy_job_snapshots VALUES(?,?,?)", (job_id, title, legacy)
            )
            if already_advanced:
                # An older release could already have bumped the version and enqueued it.
                store.connection.execute(
                    "UPDATE segments SET revision=? WHERE id=?", (revision + 1, segment_id)
                )
                store.connection.execute(
                    "INSERT INTO sync_jobs(segment_id,revision,title) VALUES(?,?,?)",
                    (segment_id, revision + 1, "previously-queued.md"),
                )

    # Reopen the actual SQLite Store and run the real worker twice.
    results = []
    for _ in range(2):
        with Store(db_path, existing=True) as store:
            make_retries_due(store)
            result = await SyncEngine(store, SegmentBuilder(store), remote, snapshot_dir).run_once()
            results.append(result)
    assert remote.operations == []
    assert remote.sources == {
        "possible-lost-ack": {"title": title, "ready": False, "text": original}
    }
    assert [result["completed"] for result in results] == [0, 0]
    assert all(
        any(failure["reason"] == "UploadUncertain" for failure in result["blocked"])
        for result in results
    )
    assert {p.name: p.read_bytes() for p in snapshot_dir.glob("*.md")} == {title: legacy}
    with Store(db_path, existing=True) as store:
        assert store.connection.execute("SELECT revision FROM segments").fetchone()[0] == (
            revision + int(already_advanced)
        )
        assert [
            tuple(row)
            for row in store.connection.execute(
                "SELECT revision,title,stage,new_source_id FROM sync_jobs ORDER BY id"
            )
        ] == [(revision, title, "uncertain", None)] + (
            [(revision + 1, "previously-queued.md", "pending", None)] if already_advanced else []
        )
        assert [
            tuple(row)
            for row in store.connection.execute(
                "SELECT job_id,title,snapshot FROM legacy_job_snapshots"
            )
        ] == [(job_id, title, legacy)]
        assert not store.connection.execute("SELECT 1 FROM outbound_revisions").fetchone()
        assert not store.connection.execute("SELECT 1 FROM source_map").fetchone()


@pytest.mark.asyncio
async def test_merge_cannot_publish_an_unresolved_legacy_upload_lineage(tmp_path):
    with Store(tmp_path / "db") as store:
        builder = SegmentBuilder(store, target_words=1)
        store.ingest(conversation(external_id="old"))
        store.ingest(conversation(external_id="later"))
        builder.build()
        segment_id, revision = store.connection.execute(
            "SELECT id,revision FROM segments ORDER BY id LIMIT 1"
        ).fetchone()
        with store.connection:
            store.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,?,?,'uncertain')",
                (segment_id, revision, "ambiguous.md"),
            )
        successor = builder.merge_oldest(include_open=True)
        assert store.connection.execute(
            "SELECT 1 FROM segment_parents WHERE segment_id=? AND parent_id=?",
            (successor, segment_id),
        ).fetchone()
        remote = Remote()
        result = await SyncEngine(store, builder, remote, tmp_path / "md").run_once()
        assert result["completed"] == 0
        assert any(failure["reason"] == "UploadUncertain" for failure in result["blocked"])
        assert not remote.operations
        assert not store.connection.execute(
            "SELECT 1 FROM sync_jobs WHERE segment_id=?", (successor,)
        ).fetchone()


@pytest.mark.asyncio
@pytest.mark.parametrize("stage", ["pending", "processing"])
async def test_stale_raw_source_cleanup_moves_to_current_revision_job(tmp_path, stage):
    secret = "password = 'SyntheticPass987654!';"
    with Store(tmp_path / "db") as store:
        store.ingest(
            conversation(
                external_id="stale-inflight",
                messages=[dict(conversation()["messages"][0], text=secret)],
            ),
        )
        builder = SegmentBuilder(store)
        builder.build()
        segment = store.connection.execute("SELECT * FROM segments").fetchone()
        original = builder.render(segment["id"])
        old_title = f"{segment['id']}-r{segment['revision']}-{digest(original)[:16]}.md"
        snapshot_dir = tmp_path / "md"
        snapshot_dir.mkdir()
        old_path = snapshot_dir / old_title
        old_path.write_text(original, encoding="utf-8")
        remote = Remote()
        remote.sources["legacy-raw"] = {
            "title": old_title,
            "ready": False,
            "text": original,
        }
        with store.connection:
            store.connection.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id,old_source_ids)
                VALUES(?,?,?,?,?,?)""",
                (
                    segment["id"],
                    segment["revision"],
                    old_title,
                    stage,
                    "legacy-raw" if stage == "processing" else None,
                    "[]" if stage == "processing" else '["legacy-raw"]',
                ),
            )

        if stage == "processing":
            with store.connection:
                store.connection.execute("INSERT INTO registered_sources VALUES('legacy-raw')")

        current = store.get_conversation(
            store.connection.execute("SELECT id FROM conversations").fetchone()[0]
        )
        current["messages"][0]["text"] = "A newer local decision."
        store.ingest(current)

        result = await SyncEngine(store, builder, remote, snapshot_dir).run_once()

        assert not result["blocked"]
        if stage == "processing":
            assert "legacy-raw" not in remote.sources
            assert remote.operations[-1] == ("delete", "legacy-raw")
        else:
            assert remote.sources["legacy-raw"]["text"] == original
            assert not [op for op in remote.operations if op[0] == "delete"]
        mapped = store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
        assert (
            mapped != "legacy-raw" and "A newer local decision." in remote.sources[mapped]["text"]
            and "SyntheticPass987654!" not in remote.sources[mapped]["text"]
        )
        jobs = store.connection.execute("SELECT stage FROM sync_jobs ORDER BY id").fetchall()
        assert [r[0] for r in jobs] == ["superseded", "done"]


@pytest.mark.asyncio
async def test_auth_failure_has_safe_status_retry_and_rate_limited_log(tmp_path, caplog):
    from ai_memory.notebook import NotebookLMAuthError

    class AuthRemote(Remote):
        async def list_sources(self):
            raise NotebookLMAuthError()

    with Store(tmp_path / "db") as store:
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), AuthRemote(), tmp_path / "md")
        result = await engine.run_once()
        failure = result["blocked"][0]
        assert failure["reason"] == "auth_required"
        assert failure["next_attempt"] > time.time()
        assert failure["attempts"] == 1
        assert result["status"]["sync_errors"][0]["reason"] == "auth_required"
        await engine.run_once()
        assert len(caplog.records) == 1
        assert "auth_required" in caplog.text and "retry" in caplog.text
        assert "Эх текст" not in caplog.text


@pytest.mark.asyncio
async def test_failed_unregistered_upload_then_edit_recovers_without_losing_revision(tmp_path):
    with Store(tmp_path / "db") as store:
        c = conversation()
        c["messages"][0]["text"] = "old exact content"
        store.ingest(c)
        remote = Remote()
        remote.fail_upload = True
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        await engine.run_once()
        first = store.connection.execute("SELECT * FROM sync_jobs").fetchone()
        assert first["stage"] == "pending" and not remote.sources
        c["messages"][0]["text"] = "new exact content"
        store.ingest(c)
        remote.fail_upload = False
        make_retries_due(store)
        result = await engine.run_once()
        assert not result["blocked"]
        assert result["status"]["sync_status"] == "up_to_date"
        assert len(remote.sources) == 1
        assert "new exact content\n" in next(iter(remote.sources.values()))["text"]
        assert [
            r[0] for r in store.connection.execute("SELECT stage FROM sync_jobs ORDER BY id")
        ] == ["superseded", "done"]


@pytest.mark.asyncio
@pytest.mark.parametrize("replacement_state", ["missing", "failed", "unknown"])
async def test_resumed_cleanup_preserves_predecessor_until_replacement_verified(
    tmp_path, replacement_state
):
    from ai_memory.notebook import NotebookLMError

    class UnreadyRemote(Remote):
        rejected_id = None

        async def wait_ready(self, source_id):
            if source_id == self.rejected_id:
                code = "processing_failed" if replacement_state == "failed" else "not_ready"
                raise NotebookLMError("Synthetic readiness failure", code)
            await super().wait_ready(source_id)

    with Store(tmp_path / "db") as store:
        c = conversation()
        store.ingest(c)
        remote = UnreadyRemote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        await engine.run_once()
        predecessor = next(iter(remote.sources))
        c["messages"][0]["text"] = "replacement exact text"
        store.ingest(c)
        remote.fail_delete = True
        await engine.run_once()
        job = store.connection.execute("SELECT * FROM sync_jobs ORDER BY id DESC").fetchone()
        replacement = job["new_source_id"]
        assert job["stage"] == "cleanup"
        if replacement_state == "missing":
            del remote.sources[replacement]
        else:
            remote.sources[replacement]["ready"] = False
            remote.rejected_id = replacement
        remote.fail_delete = False
        before = len(remote.operations)
        make_retries_due(store)
        result = await engine.run_once()
        if replacement_state == "missing" and predecessor not in remote.sources:
            # A repaired replacement may authorize cleanup, but only after ready.
            repaired = store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
            assert repaired in remote.sources and remote.sources[repaired]["ready"]
            operations = remote.operations[before:]
            assert operations.index(("ready", repaired)) < operations.index(("delete", predecessor))
        else:
            assert predecessor in remote.sources
            assert result["status"]["sync_status"] == "pending"
            if replacement_state == "failed":
                make_retries_due(store)
                recovered = await engine.run_once()
                assert not recovered["blocked"]
                assert recovered["status"]["sync_status"] == "up_to_date"
                repaired = store.connection.execute("SELECT source_id FROM source_map").fetchone()[
                    0
                ]
                assert repaired not in {predecessor, replacement}
                assert set(remote.sources) == {repaired}
                operations = remote.operations[before:]
                assert operations.index(("ready", repaired)) < operations.index(
                    ("delete", predecessor)
                )


@pytest.mark.asyncio
async def test_missing_current_managed_source_requires_republish_by_identity(tmp_path):
    with Store(tmp_path / "db") as store:
        store.ingest(conversation())
        remote = Remote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        await engine.run_once()
        lost = next(iter(remote.sources))
        del remote.sources[lost]
        remote.sources["foreign"] = {"title": "Foreign", "ready": True, "text": "untouched"}
        result = await engine.run_once()
        assert not result["blocked"]
        assert result["status"]["sync_status"] == "pending"
        assert set(remote.sources) == {"foreign"}
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "missing"
        from ai_memory.sync import republish

        assert republish(store, "SEG-001")["republish_authorized"] == "SEG-001"
        result = await engine.run_once()
        assert not result["blocked"]
        mapped = store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
        assert mapped != lost and set(remote.sources) == {"foreign", mapped}
        assert result["status"]["sync_status"] == "up_to_date"


@pytest.mark.asyncio
async def test_inventory_failure_is_unknown_and_preserves_current_mapping(tmp_path):
    class InventoryRemote(Remote):
        offline = False

        async def list_sources(self):
            if self.offline:
                raise ConnectionError("Synthetic inventory failure")
            return await super().list_sources()

    with Store(tmp_path / "db") as store:
        store.ingest(conversation())
        remote = InventoryRemote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        await engine.run_once()
        mapped = store.connection.execute("SELECT source_id FROM source_map").fetchone()[0]
        remote.offline = True
        result = await engine.run_once()
        assert result["blocked"]
        assert result["status"]["sync_status"] == "pending"
        assert store.connection.execute("SELECT source_id FROM source_map").fetchone()[0] == mapped
        assert mapped in remote.sources


@pytest.mark.asyncio
async def test_foreign_capacity_compacts_open_tail_and_preserves_exact_text(tmp_path):
    with Store(tmp_path / "db") as store:
        for n in range(2):
            c = conversation(external_id=f"tiny-{n}")
            c["messages"][0]["text"] = f"exact text {n}"
            store.ingest(c)
        remote = Remote()
        foreign = {f"foreign-{n}" for n in range(48)}
        remote.sources.update({sid: {"title": sid, "ready": True, "text": sid} for sid in foreign})
        builder = SegmentBuilder(store, target_words=3, max_words=20)
        engine = SyncEngine(store, builder, remote, tmp_path / "md")
        result = await engine.run_once()
        assert not result["blocked"]
        assert result["status"]["sync_status"] == "up_to_date"
        assert len(remote.sources) == 49 and remote.peak_sources <= 50
        assert foreign <= set(remote.sources)
        managed = [source for sid, source in remote.sources.items() if sid not in foreign]
        assert len(managed) == 1
        assert "exact text 0\n" in managed[0]["text"]
        assert "exact text 1\n" in managed[0]["text"]


@pytest.mark.asyncio
async def test_missing_cleanup_replacement_after_another_edit_transfers_obligations(tmp_path):
    with Store(tmp_path / "db") as store:
        c = conversation()
        store.ingest(c)
        remote = Remote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        await engine.run_once()
        predecessor = next(iter(remote.sources))
        c["messages"][0]["text"] = "first replacement"
        store.ingest(c)
        remote.fail_delete = True
        await engine.run_once()
        replacement = store.connection.execute(
            "SELECT new_source_id FROM sync_jobs WHERE stage='cleanup'"
        ).fetchone()[0]
        del remote.sources[replacement]
        c["messages"][0]["text"] = "newest replacement exact text"
        store.ingest(c)
        remote.fail_delete = False
        make_retries_due(store)
        result = await engine.run_once()
        assert not result["blocked"]
        assert result["status"]["sync_status"] == "pending"
        assert set(remote.sources) == {predecessor}
        from ai_memory.sync import republish

        republish(store, "SEG-001")
        result = await engine.run_once()
        assert not result["blocked"]
        assert result["status"]["sync_status"] == "up_to_date"
        assert len(remote.sources) == 1
        assert predecessor not in remote.sources
        assert "newest replacement exact text\n" in next(iter(remote.sources.values()))["text"]


@pytest.mark.asyncio
@pytest.mark.parametrize("code", ["processing_failed", "not_ready"])
async def test_unready_current_mapping_uses_queue_backoff_and_can_recover(tmp_path, code):
    from ai_memory.notebook import NotebookLMError

    class ReadinessRemote(Remote):
        rejected_id = None
        checks = 0

        async def wait_ready(self, source_id):
            if source_id == self.rejected_id:
                self.checks += 1
                raise NotebookLMError("Synthetic source not ready", code)
            await super().wait_ready(source_id)

    with Store(tmp_path / "db") as store:
        store.ingest(conversation())
        remote = ReadinessRemote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        await engine.run_once()
        source_id = next(iter(remote.sources))
        remote.rejected_id = source_id
        remote.sources[source_id]["ready"] = False
        result = await engine.run_once()
        assert result["blocked"]
        job = store.connection.execute("SELECT * FROM sync_jobs").fetchone()
        assert job["stage"] != "done" and job["next_attempt"] > time.time()
        await engine.run_once()
        assert remote.checks == 1
        assert source_id in remote.sources
        make_retries_due(store)
        if code == "not_ready":
            remote.rejected_id = None
        result = await engine.run_once()
        assert not result["blocked"]
        assert result["status"]["sync_status"] == "up_to_date"
        assert result["status"]["last_verified_remote"]["eligible_sources"] == 1
        assert len(remote.sources) == 1
        if code == "processing_failed":
            assert source_id not in remote.sources


@pytest.mark.asyncio
@pytest.mark.parametrize("max_active", [2, 49])
async def test_full_budget_failed_upload_then_edit_and_new_conversation_recovers(
    tmp_path, max_active
):
    with Store(tmp_path / "db") as store:
        first = conversation(external_id="conversation-0")
        first["messages"][0]["text"] = "first original"
        store.ingest(first)
        for n in range(1, max_active):
            item = conversation(external_id=f"conversation-{n}")
            item["messages"][0]["text"] = f"message {n}"
            store.ingest(item)
        remote = Remote()
        builder = SegmentBuilder(store, target_words=2, max_words=10, max_active=max_active)
        engine = SyncEngine(store, builder, remote, tmp_path / "md")
        await engine.run_once()
        original_source = store.connection.execute(
            "SELECT source_id FROM source_map WHERE segment_id='SEG-001'"
        ).fetchone()[0]

        first["messages"][0]["text"] = "first interim"
        store.ingest(first)
        remote.fail_upload = True
        failed = await engine.run_once()
        assert failed["blocked"][0]["reason"] == "ConnectionError"
        first["messages"][0]["text"] = "first corrected"
        store.ingest(first)
        extra = conversation(external_id="overflow")
        extra["messages"][0]["text"] = "overflow message"
        store.ingest(extra)
        make_retries_due(store)

        # Capacity pressure cannot invalidate the in-flight revision's hash or
        # delete the committed predecessor while the network is still down.
        retry = await engine.run_once()
        assert retry["blocked"][0]["reason"] == "ConnectionError"
        assert original_source in remote.sources
        assert not any(op == ("delete", original_source) for op in remote.operations)

        remote.fail_upload = False
        make_retries_due(store)
        recovered = await engine.run_once()
        assert not recovered["blocked"]
        assert recovered["status"]["sync_status"] == "up_to_date"
        assert recovered["status"]["unassigned_messages"] == 0
        assert recovered["status"]["messages"] == max_active + 1
        uploaded = "\n".join(source["text"] for source in remote.sources.values())
        assert "first corrected\n" in uploaded
        assert "first interim\n" not in uploaded
        assert "overflow message\n" in uploaded
        assert len(remote.sources) <= max_active
        assert remote.peak_sources <= max_active + 1


@pytest.mark.asyncio
async def test_already_locked_sync_keeps_shared_lock_until_operation_finishes(tmp_path):
    from ai_memory.archive_lock import archive_lock

    class LockCheckingRemote(Remote):
        async def upload(self, path, title):
            with pytest.raises(RuntimeError, match="active"):
                with archive_lock(store.path):
                    pytest.fail("Archive lock released before upload")
            return await super().upload(path, title)

    with Store(tmp_path / "db") as store:
        store.ingest(conversation())
        remote = LockCheckingRemote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        with archive_lock(store.path):
            result = await engine._run_once_locked()
        assert result["status"]["sync_status"] == "up_to_date"
        assert len(remote.sources) == 1


def test_snapshot_is_private_before_fsync_in_existing_public_directory(tmp_path, monkeypatch):
    import os
    import stat

    output = tmp_path / "public"
    output.mkdir(mode=0o755)
    output.chmod(0o755)  # Fixture must be public even with a restrictive caller umask.
    observed_modes = []
    real_fsync = os.fsync

    def inspect_before_fsync(fd):
        metadata = os.fstat(fd)
        observed_modes.append((stat.S_ISDIR(metadata.st_mode), stat.S_IMODE(metadata.st_mode)))
        assert [file.read_text() for file in output.iterdir()] == ["synthetic snapshot"]
        real_fsync(fd)

    monkeypatch.setattr(os, "fsync", inspect_before_fsync)
    mask = os.umask(0o022)
    try:
        with Store(tmp_path / "db") as store:
            engine = SyncEngine(store, SegmentBuilder(store), Remote(), output)
            path = engine._write_snapshot("segment.md", "synthetic snapshot", segment_id="SEG-001")
        assert observed_modes == [(False, 0o600), (True, 0o755)]
        assert path.read_text() == "synthetic snapshot"
        assert stat.S_IMODE(path.stat().st_mode) == 0o600
        assert stat.S_IMODE(output.stat().st_mode) == 0o755
        assert list(output.iterdir()) == [path]
    finally:
        os.umask(mask)


@pytest.mark.asyncio
async def test_first_sync_retains_notebook_binding_during_concurrent_rebind(tmp_path):
    class RebindingRemote(Remote):
        async def upload(self, path, title):
            with Store(db_path) as competing_store:
                with pytest.raises(RuntimeError, match="active"):
                    competing_store.set_setting("notebook_id", "notebook-B")
            return await super().upload(path, title)

    db_path = tmp_path / "archive.sqlite"
    with Store(db_path) as store:
        store.set_setting("notebook_id", "notebook-A")
        store.ingest(conversation())
        remote = RebindingRemote()
        result = await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md").run_once()
        assert result["blocked"] == []
        assert result["status"]["sync_status"] == "up_to_date"
        assert store.get_setting("notebook_id") == "notebook-A"
        (mapping,) = store.connection.execute("SELECT source_id FROM source_map").fetchall()
        assert mapping["source_id"] in remote.sources
        with pytest.raises(ValueError, match="separate archive"):
            store.set_setting("notebook_id", "notebook-B")


def test_notebook_rebind_guard_cannot_overlap_first_sync(tmp_path):
    import asyncio
    import sqlite3

    db_path = tmp_path / "archive.sqlite"
    with Store(db_path) as settings, Store(db_path) as syncing:
        settings.set_setting("notebook_id", "notebook-A")
        settings.ingest(conversation())
        remote = Remote()
        engine = SyncEngine(syncing, SegmentBuilder(syncing), remote, tmp_path / "md")
        attempted = blocked = False

        def interleave(cursor, raw):
            nonlocal attempted, blocked
            row = sqlite3.Row(cursor, raw)
            if not attempted and cursor.description[0][0] == "COUNT(*)":
                # Pause the real setting setter after reading its empty mapping
                # guard, at the exact boundary where the audit raced first sync.
                attempted = True
                try:
                    asyncio.run(engine.run_once())
                except RuntimeError as error:
                    assert "active" in str(error)
                    blocked = True
            return row

        settings.connection.row_factory = interleave
        settings.set_setting("notebook_id", "notebook-B")
        assert attempted and blocked
        assert settings.get_setting("notebook_id") == "notebook-B"
        assert remote.sources == {}
        assert settings.connection.execute("SELECT COUNT(*) FROM source_map").fetchone()[0] == 0


async def test_sync_activity_is_visible_across_readers_and_cleared_on_cancel(tmp_path):
    import asyncio
    import json
    import os
    from pathlib import Path

    from ai_memory.sync_activity import read_sync_activity

    started = asyncio.Event()
    release = asyncio.Event()

    class SlowRemote(Remote):
        async def upload(self, path, title):
            source_id = await super().upload(path, title)
            started.set()
            await release.wait()
            return source_id

        async def get_source_text(self, source_id):
            raise AssertionError("A stopped sync should resume using the recorded provider ID")

    path = tmp_path / "db"
    with Store(path) as store:
        store.ingest(conversation())
        remote = SlowRemote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        task = asyncio.create_task(engine.run_once())
        try:
            await asyncio.wait_for(started.wait(), 5)
            state = read_sync_activity(path)
            assert state is not None
            assert state["phase"] == "upload"
            assert state["segment_id"] == "SEG-001"
            assert state["started_at"] <= state["updated_at"]
            task.cancel()
            await asyncio.sleep(0)
            assert read_sync_activity(path) == state
        finally:
            release.set()
        with pytest.raises(asyncio.CancelledError):
            await asyncio.wait_for(task, 5)
        assert read_sync_activity(path) is None
        job = store.connection.execute("SELECT stage,new_source_id FROM sync_jobs").fetchone()
        assert tuple(job) == ("registered", next(iter(remote.sources)))
        assert [op[0] for op in remote.operations] == ["upload"]
        assert (await engine.run_once())["completed"] == 1
        assert [op[0] for op in remote.operations] == ["upload", "ready"]
        assert store.status()["sync_status"] == "up_to_date"

        # A stale record left by a crash never claims that a stopped worker runs.
        record = {
            "phase": "upload",
            "segment_id": "SEG-001",
            "started_at": 1,
            "updated_at": 2,
            "pid": os.getpid(),
            "process_start": "no-such-process-generation",
        }
        Path(str(path) + ".sync-progress.json").write_text(json.dumps(record))
        assert read_sync_activity(path) is None


async def test_restart_after_upload_interruption_uses_the_pretransfer_registration(tmp_path):
    import asyncio

    class TrackedRemote(Remote):
        async def upload_tracked(self, path, title, on_registration):
            self.operations.append(("upload", title))
            self.sources["registered-source"] = {"title": title, "ready": False}
            on_registration("registered-source")
            self.sources["registered-source"]["ready"] = True
            # The provider indexed it, but the process exited before upload() returned.
            raise asyncio.CancelledError

        async def get_source_text(self, source_id):
            raise AssertionError("Recovery should use the exact persisted source ID")

    remote = TrackedRemote()
    database = tmp_path / "db"
    with Store(database) as store:
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        with pytest.raises(asyncio.CancelledError):
            await engine.run_once()
        job = store.connection.execute("SELECT stage,new_source_id FROM sync_jobs").fetchone()
        assert tuple(job) == ("uploading", "registered-source")
    with Store(database, existing=True) as store:
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "md")
        assert (await engine.run_once())["completed"] == 1
        assert store.status()["sync_status"] == "up_to_date"
        assert sum(op[0] == "upload" for op in remote.operations) == 1


def test_sync_activity_reader_handles_other_process_death(tmp_path):
    import subprocess
    import sys

    from ai_memory.sync_activity import read_sync_activity

    path = tmp_path / "archive.sqlite"
    path.touch()
    source = """
import sys,time
from ai_memory.archive_lock import archive_lock
from ai_memory.sync_activity import sync_activity
with archive_lock(sys.argv[1]), sync_activity(sys.argv[1]) as publish:
    publish({"phase":"upload", "segment_id":"SEG-101"})
    print("ready", flush=True)
    time.sleep(60)
"""
    child = subprocess.Popen(
        [sys.executable, "-c", source, str(path)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        assert child.stdout.readline().strip() == "ready"
        progress = read_sync_activity(path)
        assert progress and progress["phase"] == "upload"
        assert progress["segment_id"] == "SEG-101"
    finally:
        child.kill()
        child.wait(timeout=5)
        child.stdout.close()
        child.stderr.close()
    assert read_sync_activity(path) is None


async def test_sync_does_not_label_replacement_archive_with_open_store_telemetry(tmp_path):
    from ai_memory.sync_activity import read_sync_activity

    original = tmp_path / "original.sqlite"
    replacement = tmp_path / "replacement.sqlite"
    with Store(replacement):
        pass

    class TelemetryOnly(SyncEngine):
        async def _run_with_activity(self):
            self._activity({"phase": "upload"})
            return {
                "store_messages": self.store.status()["messages"],
                "visible_activity": read_sync_activity(self.store.path),
            }

    with Store(original) as store:
        store.ingest(conversation())
        with store.read_snapshot():
            assert store.status()["messages"] == 1  # pin the old connection
            replacement.replace(original)
            engine = TelemetryOnly(store, SegmentBuilder(store), None, tmp_path / "sync")
            result = await engine.run_once()

    assert result == {"store_messages": 1, "visible_activity": None}


@pytest.mark.asyncio
@pytest.mark.parametrize("hold_due", [True, False])
@pytest.mark.parametrize("planner", ["python", "native", "invalid", "bundled"])
async def test_new_revision_waits_for_current_policy_uncertain_upload(
    tmp_path, monkeypatch, hold_due, planner
):
    import json
    import os

    from ai_memory import rust_sync_holds

    flag = "AI_MEMORY_RUST_SYNC_RETRY_BIN"
    seen = []
    monkeypatch.delenv(flag, raising=False)
    if planner == "python":
        actual = rust_sync_holds.upload_holds
        monkeypatch.setattr(
            "ai_memory.sync.upload_holds",
            lambda roots, edges, **_: actual(roots, edges, native=False),
        )
    elif planner == "bundled":
        helper = rust_sync_holds.rust_live_sync_clock._binary()
        if not (helper.is_file() and os.access(helper, os.X_OK)):
            pytest.skip("requires installed native default hold planner")
    elif planner == "native":
        raw = os.environ.get("AI_MEMORY_RUST_SYNC_TEST_BIN")
        if not raw:
            pytest.skip("Set AI_MEMORY_RUST_SYNC_TEST_BIN to use the real worker")
        monkeypatch.setenv(flag, raw)
    elif planner == "invalid":
        binary = tmp_path / "invalid-sync-binary"
        binary.write_text("#!/bin/sh\nexit 2\n")
        binary.chmod(0o700)
        monkeypatch.setenv(flag, str(binary))

    child = rust_sync_holds._run_local_rust

    def observe(argv, **kwargs):
        assert argv[1:] == ["--upload-holds"]
        request = json.loads(kwargs["request"])
        assert request == {"version": 1, "roots": ["SEG-001"], "edges": []}
        seen.append(request)
        return child(argv, **kwargs)

    monkeypatch.setattr(rust_sync_holds, "_run_local_rust", observe)
    db_path = tmp_path / "db"
    output = tmp_path / "md"
    remote = Remote()
    data = conversation()
    remote.lose_response = True
    with Store(db_path) as store:
        store.ingest(data)
        result = await SyncEngine(store, SegmentBuilder(store), remote, output).run_once()
        assert not result["completed"]
        old = store.connection.execute("SELECT * FROM sync_jobs").fetchone()
        assert old["stage"] == "uncertain"
        assert store.connection.execute("SELECT 1 FROM outbound_revisions").fetchone()
        witness_id = next(iter(remote.sources))
        witness = remote.sources.pop(witness_id)
        # Actual capture edits a conversation while the first send is unresolved.
        data["messages"][0]["text"] = "Different newer revision"
        store.ingest(data)

    with Store(db_path, existing=True) as store:
        if hold_due:
            make_retries_due(store)
        else:
            with store.connection:
                store.connection.execute(
                    "UPDATE sync_jobs SET next_attempt=? WHERE id=?",
                    (time.time() + 3600, old["id"]),
                )
        result = await SyncEngine(store, SegmentBuilder(store), remote, output).run_once()
        assert result["completed"] == 0
        assert [kind for kind, _ in remote.operations] == ["upload"]
        assert len(store.connection.execute("SELECT id FROM sync_jobs").fetchall()) == 2

        # Exact recovery of the older revision unblocks the real successor.
        remote.sources[witness_id] = witness
        make_retries_due(store)
        result = await SyncEngine(store, SegmentBuilder(store), remote, output).run_once()
        assert result["completed"] == 1
        assert [kind for kind, _ in remote.operations].count("upload") == 2
        assert [
            row[0] for row in store.connection.execute("SELECT stage FROM sync_jobs ORDER BY id")
        ] == ["superseded", "done"]
    assert bool(seen) == (planner != "python")


@pytest.mark.asyncio
async def test_upload_claim_rechecks_uncertainty_after_provider_inventory(tmp_path):
    with Store(tmp_path / "db") as store:
        store.ingest(conversation())
        builder = SegmentBuilder(store)
        builder.build()
        segment, previous = store.connection.execute("SELECT id,revision FROM segments").fetchone()
        with store.connection:
            store.connection.execute(
                "UPDATE segments SET revision=revision+1 WHERE id=?", (segment,)
            )

        class LateLocalEvidence(Remote):
            observed = False

            async def list_sources(self):
                if not self.observed:
                    self.observed = True
                    with store.connection:
                        store.connection.execute(
                            """INSERT INTO sync_jobs(segment_id,revision,title,stage)
                            VALUES(?,?,'older-attempt.md','uncertain')""",
                            (segment, previous),
                        )
                return await super().list_sources()

        remote = LateLocalEvidence()
        result = await SyncEngine(store, builder, remote, tmp_path / "md").run_once()
        assert remote.observed and result["completed"] == 0
        assert remote.operations == []
        assert [
            tuple(row)
            for row in store.connection.execute(
                "SELECT revision,stage,prior_source_ids FROM sync_jobs ORDER BY revision"
            )
        ] == [(previous, "uncertain", None), (previous + 1, "pending", None)]


@pytest.mark.parametrize("local_claim", ["registration", "adoption"])
@pytest.mark.parametrize("mode", ["fallback", "lying_child"])
async def test_unknown_upload_receipt_cannot_adopt_another_locally_claimed_source(
    tmp_path,
    monkeypatch,
    local_claim,
    mode,
):
    flag = "AI_MEMORY_RUST_SYNC_RETRY_BIN"
    monkeypatch.delenv(flag, raising=False)
    if mode == "lying_child":
        child = tmp_path / "claims-forged-witness"
        child.write_text(
            "#!/bin/sh\n"
            'test "$1" = --reconcile-receipt || exit 2\n'
            "cat >/dev/null\n"
            'echo \'{"version":1,"candidate":0}\'\n'
        )
        child.chmod(0o700)
        monkeypatch.setenv(flag, str(child))
    path = tmp_path / "archive.sqlite"
    output = tmp_path / "md"
    provider = Remote()
    provider.lose_response = True
    with Store(path) as store:
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), provider, output)
        first = await engine.run_once()
        assert first["completed"] == 0
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "uncertain"
        created = next(iter(provider.sources))
        with store.connection:
            if local_claim == "registration":
                store.connection.execute("INSERT INTO registered_sources VALUES(?)", (created,))
            else:
                store.connection.execute(
                    "INSERT INTO checkpoints VALUES(?, 'discovered')",
                    (f"source-adoption:{created}",),
                )

    # The source has the exact observed title and bytes but is claimed by
    # another journal. The old attempt must remain uncertain across reopen.
    with Store(path, existing=True) as store:
        engine = SyncEngine(store, SegmentBuilder(store), provider, output)
        for _ in range(2):
            make_retries_due(store)
            result = await engine.run_once()
            assert result["completed"] == 0
            assert any(failure["reason"] == "UploadUncertain" for failure in result["blocked"])
            assert tuple(
                store.connection.execute("SELECT stage,new_source_id FROM sync_jobs").fetchone()
            ) == ("uncertain", None)
            assert not store.connection.execute("SELECT 1 FROM source_map").fetchone()
        assert [operation for operation, _ in provider.operations] == ["upload"]


@pytest.mark.parametrize("portable", [False, True])
async def test_recheck_local_source_claim_inside_reconciliation_transaction(tmp_path, monkeypatch, portable):
    from ai_memory import sync as sync_module

    if portable:
        monkeypatch.setattr(sync_module, "open_native_job_router", lambda: None)
    generation_fenced = sync_module.open_native_job_router() is not None
    path = tmp_path / "archive.sqlite"
    output = tmp_path / "md"
    provider = Remote()
    provider.lose_response = True

    class LateClaim(SyncEngine):
        async def _prove_uncertain_registration(self, *args, **kwargs):
            candidate = await super()._prove_uncertain_registration(*args, **kwargs)
            with Store(path, existing=True) as concurrent:
                concurrent.connection.execute(
                    "INSERT INTO registered_sources VALUES(?)", (candidate,)
                )
                concurrent.connection.commit()
            return candidate

    with Store(path) as store:
        store.ingest(conversation())
        await SyncEngine(store, SegmentBuilder(store), provider, output).run_once()
        make_retries_due(store)
        original = store.connection.execute("SELECT * FROM outbound_revisions").fetchall()
        result = await LateClaim(store, SegmentBuilder(store), provider, output).run_once()
        # The native generation guard sees the concurrent claimant even
        # before the portable transaction checks source ownership.
        reason = "outbound_snapshot_conflict" if generation_fenced else "UploadUncertain"
        assert result["completed"] == 0 and result["blocked"][0]["reason"] == reason
        assert store.connection.execute("SELECT * FROM outbound_revisions").fetchall() == original
        assert store.connection.execute("SELECT count(*) FROM source_map").fetchone()[0] == 0
        assert store.connection.execute("SELECT count(*) FROM registered_sources").fetchone()[0] == 1
        assert tuple(
            store.connection.execute("SELECT stage,new_source_id FROM sync_jobs").fetchone()
        ) == ("uncertain", None)
        assert not store.connection.execute(
            "SELECT 1 FROM checkpoints WHERE key LIKE 'source-adoption:%'"
        ).fetchone()
        assert [operation for operation, _ in provider.operations] == ["upload"]


async def test_malformed_prior_inventory_cannot_authorize_exact_remote_adoption(tmp_path):
    path = tmp_path / "archive.sqlite"
    output = tmp_path / "md"
    provider = Remote()
    provider.lose_response = True
    with Store(path) as store:
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), provider, output)
        await engine.run_once()
        with store.connection:
            store.connection.execute("UPDATE sync_jobs SET prior_source_ids='{}',next_attempt=0")
        result = await engine.run_once()
        assert result["completed"] == 0 and result["blocked"][0]["reason"] == "UploadUncertain"
        assert tuple(
            store.connection.execute(
                "SELECT stage,new_source_id,prior_source_ids FROM sync_jobs"
            ).fetchone()
        ) == ("uncertain", None, "{}")
        assert [operation for operation, _ in provider.operations] == ["upload"]


@pytest.mark.asyncio
async def test_existing_outbound_file_conflict_stays_untouched_across_restart(tmp_path):
    from ai_memory.sync import _filename

    db_path = tmp_path / "db"
    output = tmp_path / "md"
    output.mkdir()
    remote = Remote()
    with Store(db_path) as store:
        store.ingest(conversation())
        builder = SegmentBuilder(store)
        builder.build()
        segment_id, revision = store.connection.execute(
            "SELECT id,revision FROM segments"
        ).fetchone()
        outbound = builder.render_outbound(segment_id)
        path = output / _filename(segment_id, revision, outbound)
    retained = b"Synthetic retained bytes from an earlier write"
    path.write_bytes(retained)
    original_stat = path.stat()

    for _ in range(2):
        with Store(db_path, existing=True) as store:
            result = await SyncEngine(store, SegmentBuilder(store), remote, output).run_once()
            assert result["completed"] == 0
            assert result["blocked"] == [
                {"segment_id": segment_id, "reason": "outbound_snapshot_conflict"}
            ]
            assert not store.connection.execute("SELECT 1 FROM sync_jobs").fetchone()
            assert not store.connection.execute("SELECT 1 FROM outbound_revisions").fetchone()
        assert path.read_bytes() == retained
        assert path.stat().st_ino == original_stat.st_ino
        assert remote.operations == []
        assert list(output.iterdir()) == [path]


@pytest.mark.asyncio
async def test_exact_snapshot_survives_interrupted_enqueue_without_rewrite(tmp_path, monkeypatch):
    db_path = tmp_path / "db"
    output = tmp_path / "md"
    remote = Remote()
    with Store(db_path) as store:
        store.ingest(conversation())
        builder = SegmentBuilder(store)
        builder.build()
        engine = SyncEngine(store, builder, remote, output)
        write = engine._write_snapshot

        def interrupted(*args, **kwargs):
            write(*args, **kwargs)
            raise KeyboardInterrupt

        monkeypatch.setattr(engine, "_write_snapshot", interrupted)
        with pytest.raises(KeyboardInterrupt):
            engine._enqueue()
        assert not store.connection.execute("SELECT 1 FROM sync_jobs").fetchone()
        assert not store.connection.execute("SELECT 1 FROM outbound_revisions").fetchone()
    (path,) = output.glob("*.md")
    original = path.stat()
    expected = path.read_bytes()

    class InspectingRemote(Remote):
        async def upload(self, staged_path, title):
            assert path.stat().st_ino == original.st_ino
            assert path.read_bytes() == expected == staged_path.read_bytes()
            return await super().upload(staged_path, title)

    remote = InspectingRemote()
    for _ in range(2):
        with Store(db_path, existing=True) as store:
            result = await SyncEngine(store, SegmentBuilder(store), remote, output).run_once()
            assert result["blocked"] == []
    assert [kind for kind, _ in remote.operations] == ["upload", "ready"]


@pytest.mark.parametrize("destination_type", ["symlink", "dangling_symlink", "directory", "fifo"])
def test_immutable_snapshot_destination_rejects_non_regular_entries(tmp_path, destination_type):
    import os

    from ai_memory.revisions import OutboundSnapshotConflict

    output = tmp_path / "md"
    output.mkdir()
    path = output / "SEG-001-r1-test.md"
    if destination_type == "directory":
        path.mkdir()
    elif destination_type == "fifo":
        os.mkfifo(path)
    else:
        target = tmp_path / "target"
        if destination_type == "symlink":
            target.write_bytes(b"expected bytes")
        path.symlink_to(target)
    initial = path.lstat()

    with Store(tmp_path / "db") as store:
        engine = SyncEngine(store, SegmentBuilder(store), Remote(), output)
        with pytest.raises(OutboundSnapshotConflict):
            engine._write_snapshot(path.name, "expected bytes", segment_id="SEG-001")
    assert path.lstat().st_ino == initial.st_ino
    assert list(output.iterdir()) == [path]
    if destination_type == "symlink":
        assert target.read_bytes() == b"expected bytes"
    elif destination_type == "dangling_symlink":
        assert not target.exists()


@pytest.mark.parametrize("matches", [True, False])
def test_immutable_snapshot_handles_destination_created_before_publish(
    tmp_path, monkeypatch, matches
):
    import os
    from pathlib import Path

    from ai_memory.revisions import OutboundSnapshotConflict

    output = tmp_path / "md"
    output.mkdir()
    target = output / "SEG-001-r1-test.md"
    expected = b"expected bytes"
    existing = expected if matches else b"retained bytes"
    real_link = os.link
    created = []

    def intervening_write(src, dst, *args, **kwargs):
        if Path(dst) == target:
            target.write_bytes(existing)
            created.append(target.stat().st_ino)
        return real_link(src, dst, *args, **kwargs)

    monkeypatch.setattr(os, "link", intervening_write)
    with Store(tmp_path / "db") as store:
        engine = SyncEngine(store, SegmentBuilder(store), Remote(), output)
        if matches:
            assert (
                engine._write_snapshot(target.name, expected.decode(), segment_id="SEG-001")
                == target
            )
        else:
            with pytest.raises(OutboundSnapshotConflict):
                engine._write_snapshot(target.name, expected.decode(), segment_id="SEG-001")
    assert created == [target.stat().st_ino]
    assert target.read_bytes() == existing
    assert list(output.iterdir()) == [target]


@pytest.mark.asyncio
@pytest.mark.parametrize("interruption", ["timeout-after-finalize", "crash-after-registration"])
@pytest.mark.parametrize("absent_status", ["remote_missing", "processing_failed"])
@pytest.mark.parametrize("map_crash", [False, True, "native-rollback", "native-after-commit"])
async def test_ambiguous_tracked_upload_keeps_identity_across_inventory_omissions(
    tmp_path, monkeypatch, interruption, absent_status, map_crash
):
    from ai_memory.notebook import NotebookLMError

    class InterruptedUpload(BaseException):
        pass

    native = map_crash in ("native-rollback", "native-after-commit")
    packets = []
    if native:
        import json
        import os
        from pathlib import Path
        from types import SimpleNamespace

        from ai_memory import rust_sync_finish_cleanup as owner
        from ai_memory import rust_sync_link_ready as writer
        from ai_memory.archive_lock import current_archive_lock_fd
        from ai_memory.rust_catalog import _BridgeError

        configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
        binary = Path(configured) if configured else owner.rust_live_sync_clock._binary()
        if configured:
            assert binary.is_file(), "configured native sync clock is missing"
        elif not binary.is_file():
            pytest.skip("native sync clock not installed or configured")
        monkeypatch.setattr(owner, "rust_live_sync_clock", SimpleNamespace(_binary=lambda: binary))
        actual = writer._run_local_rust

    class TemporarilyInvisibleRemote(Remote):
        invisible = True
        target = None

        async def list_sources(self):
            return [
                source
                for source in await super().list_sources()
                if not self.invisible or source["id"] != self.target
            ]

        async def upload_tracked(self, path, title, on_registered):
            source_id = await super().upload(path, title)
            on_registered(source_id)
            if self.target is None:
                self.target = source_id
                if interruption == "crash-after-registration":
                    raise InterruptedUpload
                raise TimeoutError("synthetic lost finalize response")
            return source_id

        async def wait_ready(self, source_id):
            if self.invisible and source_id == self.target:
                raise NotebookLMError("synthetic transient absence", absent_status)
            await super().wait_ready(source_id)

    remote = TemporarilyInvisibleRemote()
    db_path = tmp_path / "archive"
    output = tmp_path / "sync"
    with Store(db_path) as store:
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), remote, output)
        if interruption == "crash-after-registration":
            with pytest.raises(InterruptedUpload):
                await engine.run_once()
        else:
            assert (await engine.run_once())["completed"] == 0
        before = tuple(
            store.connection.execute(
                "SELECT title,sha256,snapshot FROM outbound_revisions JOIN sync_jobs "
                "USING(segment_id,revision)"
            ).fetchone()
        )

    def no_linkage(db):
        assert not db.execute("SELECT 1 FROM source_map").fetchone()
        assert not db.execute("SELECT 1 FROM source_receipts").fetchone()

    def committed_linkage(db, packet):
        assert db.execute("SELECT source_id,segment_id,revision FROM source_map").fetchone()[
            :
        ] == (remote.target, packet["segment"], packet["revision"])
        assert db.execute(
            "SELECT source_id,segment_id,revision,sha256,remote_state FROM source_receipts"
        ).fetchone()[:] == (remote.target, packet["segment"], packet["revision"], before[1], "ready")
        assert db.execute("SELECT stage,failure_phase,error FROM sync_jobs").fetchone()[:] == (
            "cleanup",
            None,
            None,
        )

    if native:
        def native_link(argv, **kwargs):
            assert argv[:2] == [str(binary), "--link-sync-ready"]
            fd = int(argv[2])
            assert kwargs["pass_fds"] == (fd,)
            assert kwargs["inherited_stdin"] == current_archive_lock_fd(store.path)
            packet = json.loads(os.pread(fd, 48 * 1024, 0))
            assert packet["source"] == remote.target
            assert packet["status"] == "processing"
            assert packet["failure_phase"] == "finalize_uncertain"
            assert packet["mapped_source"] is None
            assert remote.sources[remote.target]["ready"] is True
            packets.append(packet)
            db = store.connection
            no_linkage(db)
            if len(packets) == 1 and map_crash == "native-rollback":
                journal = (
                    "SELECT stage,failure_phase,new_source_id,prior_source_ids,attempts,next_attempt,error "
                    "FROM sync_jobs WHERE id=?"
                )
                prior = db.execute(journal, (packet["job_id"],)).fetchone()[:]
                # A synthetic CHECK, not a trigger (which the owner refuses),
                # rejects the final UPDATE after receipt and map INSERTs. The
                # real child must roll back all three writes. No fault hook is
                # added to production code, and admission remains unchanged.
                with db:
                    db.execute(
                        "ALTER TABLE sync_jobs ADD COLUMN test_reject_cleanup INTEGER "
                        "CHECK(stage <> 'cleanup')"
                    )
                try:
                    assert owner.borrow_archive_writer(store) is not None
                    with pytest.raises(_BridgeError, match="^rust_process_failed$"):
                        actual(argv, **kwargs)
                    no_linkage(db)
                    assert db.execute(journal, (packet["job_id"],)).fetchone()[:] == prior
                finally:
                    with db:
                        db.execute("ALTER TABLE sync_jobs DROP COLUMN test_reject_cleanup")
                # The child has returned an actual transaction error. Simulate
                # losing the parent before it handles that error.
                raise InterruptedUpload
            raw = actual(argv, **kwargs)
            assert json.loads(raw) == {"version": 1, "status": "committed"}
            committed_linkage(db, packet)
            if len(packets) == 1 and map_crash == "native-after-commit":
                # The native transaction committed, but the parent did not
                # receive its receipt or advance to cleanup.
                raise InterruptedUpload
            return raw

        monkeypatch.setattr(writer, "_run_local_rust", native_link)

        def unexpected_portable_attestation(*_args, **_kwargs):
            pytest.fail("native crash qualification reached portable attestation")

        monkeypatch.setattr(Store, "attest_source", unexpected_portable_attestation)

    expected_operations = ["upload"]
    if map_crash:
        # A positive poll indexed the original bytes. Fault the route that
        # actually owns mapping and attestation, not an unused Python method.
        remote.invisible = False
        with Store(db_path, existing=True) as store, monkeypatch.context() as patch:
            make_retries_due(store)
            if map_crash is True:
                # This is the portable rollback case, even on a native wheel.
                # Only its linkage call is selected explicitly; the native
                # cases above must run the real bundled executable instead.
                from ai_memory.rust_sync_direct_reconciliation import capture_inventory_binding

                journal = (
                    "SELECT stage,failure_phase,new_source_id,prior_source_ids,"
                    "attempts,next_attempt,error FROM sync_jobs WHERE id=?"
                )
                portable_calls = []

                def portable_link(
                    _store, _job, *, checkpoint=False, transport=None, resume=None, binding=None
                ):
                    assert _store is store and not checkpoint and transport is None
                    assert resume is None
                    # R53 can arrive here through native readiness with a
                    # pinned provider binding. Decline only the linkage write,
                    # not readiness admission or its binding checks.
                    if binding is not None:
                        assert binding == capture_inventory_binding(store.connection)[2]
                    assert _job["new_source_id"] == remote.target
                    prior = store.connection.execute(journal, (_job["id"],)).fetchone()[:]
                    assert prior[:4] == ("processing", "finalize_uncertain", remote.target, "[]")
                    assert remote.sources[remote.target]["ready"] is True
                    assert [kind for kind, _ in remote.operations] == ["upload", "ready"]
                    no_linkage(store.connection)
                    portable_calls.append((_job["id"], _job["segment_id"], _job["revision"], prior))
                    return None

                patch.setattr("ai_memory.sync.link_ready_source", portable_link)
                attest_source = store.attest_source

                def crash_after_attestation(*args):
                    assert len(portable_calls) == 1
                    _, segment, revision, _ = portable_calls[0]
                    assert args == (remote.target, segment, revision)
                    attest_source(*args)
                    # Observe the real receipt insert inside the transaction
                    # before interrupting it. The following restart must see
                    # neither this receipt nor a source mapping.
                    assert store.connection.in_transaction
                    assert store.connection.execute(
                        "SELECT source_id,segment_id,revision,sha256,remote_state FROM source_receipts"
                    ).fetchone()[:] == (remote.target, segment, revision, before[1], "ready")
                    assert not store.connection.execute("SELECT 1 FROM source_map").fetchone()
                    raise InterruptedUpload

                patch.setattr(store, "attest_source", crash_after_attestation)
            with pytest.raises(InterruptedUpload):
                await SyncEngine(store, SegmentBuilder(store), remote, output).run_once()
            if map_crash == "native-after-commit":
                committed_linkage(store.connection, packets[0])
            else:
                no_linkage(store.connection)
            if map_crash is True:
                assert len(portable_calls) == 1
                job_id, _, _, prior = portable_calls[0]
                assert store.connection.execute(journal, (job_id,)).fetchone()[:] == prior
                assert [row[0] for row in store.connection.execute(
                    "SELECT source_id FROM registered_sources"
                )] == [remote.target]
                assert [kind for kind, _ in remote.operations] == ["upload", "ready"]
            if native:
                assert len(packets) == 1
        remote.invisible = True
        expected_operations.append("ready")

    # A rolled-back mapping must retain the original identity during repeated
    # omissions. A committed mapping instead resumes cleanup, tested below.
    if map_crash != "native-after-commit":
        held = []
        for _ in range(2):
            with Store(db_path, existing=True) as store:
                make_retries_due(store)
                engine = SyncEngine(store, SegmentBuilder(store), remote, output)
                result = await engine.run_once()
                assert result["completed"] == 0
                assert engine._dispatch_upload_holds(native=False) == {"SEG-001"}
                no_linkage(store.connection)
                held.append(
                    tuple(
                        store.connection.execute(
                            "SELECT stage,failure_phase,new_source_id,prior_source_ids FROM sync_jobs"
                        ).fetchone()
                    )
                )
        assert [operation[0] for operation in remote.operations] == expected_operations
        assert held == [("processing", "finalize_uncertain", remote.target, "[]")] * 2
        assert (output / before[0]).read_bytes() == before[2]
        expected_operations.append("ready")

    remote.invisible = False
    with Store(db_path, existing=True) as store:
        make_retries_due(store)
        assert (await SyncEngine(store, SegmentBuilder(store), remote, output).run_once())[
            "completed"
        ] == 1
        assert store.connection.execute("SELECT source_id FROM source_map").fetchone()[0] == (
            remote.target
        )
        assert store.connection.execute(
            "SELECT source_id,sha256,remote_state FROM source_receipts"
        ).fetchone()[:] == (remote.target, before[1], "ready")
        assert store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "done"
        assert (
            tuple(
                store.connection.execute(
                    "SELECT title,sha256,snapshot FROM outbound_revisions JOIN sync_jobs "
                    "USING(segment_id,revision)"
                ).fetchone()
            )
            == before
        )
    assert [operation[0] for operation in remote.operations] == expected_operations
    assert set(remote.sources) == {remote.target}
    if native:
        assert len(packets) == (2 if map_crash == "native-rollback" else 1)


@pytest.mark.asyncio
async def test_ambiguous_terminal_failure_must_not_delete_or_reupload_visible_source(tmp_path):
    from ai_memory.notebook import NotebookLMError

    class FailedRegisteredRemote(Remote):
        target = None

        async def upload_tracked(self, path, title, on_registered):
            source_id = await super().upload(path, title)
            on_registered(source_id)
            if self.target is None:
                self.target = source_id
                raise TimeoutError("synthetic lost finalize response")
            return source_id

        async def wait_ready(self, source_id):
            if source_id == self.target:
                raise NotebookLMError("synthetic terminal failure", "processing_failed")
            await super().wait_ready(source_id)

    remote = FailedRegisteredRemote()
    db_path = tmp_path / "archive"
    output = tmp_path / "sync"
    with Store(db_path) as store:
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), remote, output)
        assert (await engine.run_once())["completed"] == 0
    for _ in range(2):
        with Store(db_path, existing=True) as store:
            make_retries_due(store)
            result = await SyncEngine(store, SegmentBuilder(store), remote, output).run_once()
            assert result["completed"] == 0
            assert result["blocked"][0]["reason"] == "UploadUncertain"
            assert tuple(
                store.connection.execute(
                    "SELECT stage,new_source_id,failure_phase FROM sync_jobs"
                ).fetchone()
            ) == ("processing", remote.target, "finalize_uncertain")
    assert [operation[0] for operation in remote.operations] == ["upload"]
    assert set(remote.sources) == {remote.target}


@pytest.mark.asyncio
async def test_exact_adoption_must_not_reupload_if_initial_readiness_is_temporarily_missing(
    tmp_path,
):
    from ai_memory.notebook import NotebookLMError

    class AdoptionThenOmission(Remote):
        missing = False
        recovered = False

        async def list_sources(self):
            entries = await super().list_sources()
            return [entry for entry in entries if not (self.missing and entry["id"] == "source-1")]

        async def wait_ready(self, source_id):
            if source_id == "source-1" and not self.recovered:
                self.missing = True
                raise NotebookLMError("synthetic transient omission", "remote_missing")
            return await super().wait_ready(source_id)

    remote = AdoptionThenOmission()
    remote.lose_response = True
    db = tmp_path / "archive"
    out = tmp_path / "md"
    with Store(db) as store:
        store.ingest(conversation())
        engine = SyncEngine(store, SegmentBuilder(store), remote, out)
        assert (await engine.run_once())["completed"] == 0
        assert tuple(
            store.connection.execute("SELECT stage,new_source_id FROM sync_jobs").fetchone()
        ) == ("uncertain", None)
    with Store(db, existing=True) as store:
        make_retries_due(store)
        result = await SyncEngine(store, SegmentBuilder(store), remote, out).run_once()
        assert result["completed"] == 0
        assert (
            store.connection.execute(
                "SELECT value FROM checkpoints WHERE key='source-adoption:source-1'"
            ).fetchone()
            is not None
        )
    with Store(db, existing=True) as store:
        make_retries_due(store)
        await SyncEngine(store, SegmentBuilder(store), remote, out).run_once()
    assert [kind for kind, _ in remote.operations].count("upload") == 1
    assert set(remote.sources) == {"source-1"}
    with Store(db, existing=True) as store:
        assert tuple(
            store.connection.execute(
                "SELECT stage,new_source_id,failure_phase FROM sync_jobs"
            ).fetchone()
        ) == ("processing", "source-1", "finalize_uncertain")

    remote.recovered = True
    remote.missing = False
    with Store(db, existing=True) as store:
        make_retries_due(store)
        result = await SyncEngine(store, SegmentBuilder(store), remote, out).run_once()
        assert result["completed"] == 1
        assert store.connection.execute("SELECT source_id FROM source_map").fetchone()[0] == (
            "source-1"
        )
    assert [kind for kind, _ in remote.operations] == ["upload", "ready"]


def test_snapshot_exact_reuse_resyncs_directory_after_publication_error(tmp_path, monkeypatch):
    import os
    import stat

    output = tmp_path / "output"
    path = output / "revision.md"
    real_fsync = os.fsync
    synced = []

    def fail_first_directory_syncs(fd):
        if stat.S_ISDIR(os.fstat(fd).st_mode):
            assert path.read_bytes() == b"same synthetic bytes"
            synced.append("directory")
            if synced.count("directory") <= 2:
                raise OSError("synthetic directory sync failure")
        else:
            synced.append("contents")
        real_fsync(fd)

    monkeypatch.setattr(os, "fsync", fail_first_directory_syncs)
    with Store(tmp_path / "db") as store:
        engine = SyncEngine(store, SegmentBuilder(store), Remote(), output)
        for _ in range(2):
            with pytest.raises(OSError, match="synthetic directory sync failure"):
                engine._write_snapshot(path.name, "same synthetic bytes", segment_id="SEG-001")
        inode = path.stat().st_ino
        assert (
            engine._write_snapshot(path.name, "same synthetic bytes", segment_id="SEG-001") == path
        )

    assert synced == ["contents", "directory", "directory", "directory"]
    assert path.stat().st_ino == inode
