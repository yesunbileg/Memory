"""Public, offline preview and archive recovery contracts (synthetic data only)."""

import hashlib
import json
import sqlite3
import subprocess
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.archive_files import prune_completed_snapshots
from ai_memory.cli import main
from ai_memory.privacy import snapshot_sha256
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store


def cli(db, capsys, *args, code=0):
    assert main(["--db", str(db), *map(str, args)]) == code
    return json.loads(capsys.readouterr().out)


def test_prune_removes_only_byte_identical_terminal_work_files(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        folder = store.workspace / "sync"
        folder.mkdir(parents=True)
        builder = SegmentBuilder(store)
        files = []
        with store.connection:
            for stage, changed in (("superseded", False), ("done", True), ("pending", False)):
                sid = builder._new("sealed")
                text = f"Synthetic snapshot for {sid}\n"
                title = f"{sid}-r1-{snapshot_sha256(text)[:16]}.md"
                store.save_outbound(sid, 1, text)
                store.connection.execute(
                    "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,1,?,?)",
                    (sid, title, stage),
                )
                path = folder / title
                path.write_text(text.replace("Synthetic", "Different") if changed else text)
                files.append(path)
        unrelated = folder / "my-notes.md"
        unrelated.write_text("local notes")
        assert prune_completed_snapshots(store, folder) == [files[0].name]
        assert not files[0].exists()
        assert all(path.is_file() for path in [*files[1:], unrelated])
        assert (
            store.connection.execute("SELECT count(*) FROM outbound_revisions").fetchone()[0] == 3
        )


def test_preview_masks_private_fields_without_changing_archive(tmp_path, capsys):
    path = tmp_path / "archive.sqlite"
    secret_text = '  Монгол 🙂\r\n\rcode\npassword="""test\r\nkey"""  '
    with Store(path) as store:
        a = store.ingest(
            conversation(
                account="private-account",
                project="/private/project",
                source_url="https://example.invalid/private",
                external_id="private-native",
                messages=[dict(conversation()["messages"][0], text=secret_text)],
            ),
        )
        store.ingest(conversation(account="separate"))
        before = tuple(store.connection.iterdump())
    preview = cli(path, capsys, "preview", a)["segments"][0]
    assert not any(
        x in preview["text"]
        for x in [
            "private-account",
            "/private/project",
            "https://example.invalid/private",
            "private-native",
            "test\r\nkey",
        ]
    )
    assert 'password="""****\r\n***"""' in preview["text"]
    assert hashlib.sha256(preview["text"].encode()).hexdigest() == preview["sha256"]
    with Store(path) as store:
        assert tuple(store.connection.iterdump()) == before
        builder = SegmentBuilder(store)
        sid = builder.build()[0]["id"]
        text = builder.render_outbound(sid)
        assert text == preview["text"]
        assert store.get_conversation(a)["messages"][0]["text"] == secret_text


def test_migration_v1_backup_keeps_jobs_and_restore_keeps_detached_snapshot(tmp_path, capsys):
    from ai_memory.archive_files import workspace_for
    from ai_memory.store import SCHEMA, digest

    path = tmp_path / "v1.sqlite"
    with sqlite3.connect(path) as old:
        old.executescript(SCHEMA)
        old.execute(
            "INSERT INTO segments(id,state,revision,created_at) VALUES('SEG-001','open',1,'fixture')"
        )
        text = "  fixture\r\nтекст\r  "
        title = "SEG-001-r1-" + digest(text)[:16] + ".md"
        old.execute(
            "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES('SEG-001',1,?,'uploading')",
            (title,),
        )
        old.execute("INSERT INTO source_map VALUES('SEG-001','old-source',1)")
    (tmp_path / "sync").mkdir()
    (tmp_path / "sync" / title).write_bytes(text.encode())
    with Store(path) as store:
        assert store.connection.execute("PRAGMA user_version").fetchone()[0] == 3
        assert store.connection.execute("SELECT COUNT(*) FROM source_receipts").fetchone()[0] == 0
    backup = tmp_path / "backup.sqlite"
    cli(path, capsys, "backup", backup)
    dest = tmp_path / "restored" / "new.sqlite"
    cli(dest, capsys, "restore", backup)
    assert (workspace_for(dest) / "prior-sync" / title).read_bytes() == text.encode()
    with Store(dest) as restored:
        assert restored.connection.execute("SELECT COUNT(*) FROM sync_jobs").fetchone()[0] == 0
        assert restored.connection.execute("SELECT COUNT(*) FROM source_map").fetchone()[0] == 0
    with sqlite3.connect(backup) as saved:
        assert saved.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "uploading"
        assert saved.execute("SELECT source_id FROM source_map").fetchone()[0] == "old-source"
    cli(dest, capsys, "restore", backup, code=1)
    cli(path, capsys, "backup", backup, code=1)


def test_exports_are_scoped_and_never_overwrite_user_files(tmp_path, capsys):
    paths = [tmp_path / f"{name}.sqlite" for name in ("one", "two")]
    for path in paths:
        with Store(path) as store:
            store.ingest(conversation())
    out = [Path(cli(p, capsys, "build")["output"]) for p in paths]
    assert out[0] != out[1]
    (out[0] / "SEG-001.md").write_text("handwritten")
    cli(paths[0], capsys, "build", "--output", out[0], code=1)
    assert (out[0] / "SEG-001.md").read_text() == "handwritten"


def test_v1_job_can_reconstruct_original_bytes_without_external_files(tmp_path):
    from ai_memory.archive_files import backup_archive, restore_archive, workspace_for
    from ai_memory.store import SCHEMA

    path = tmp_path / "legacy.sqlite"
    fixture = json.loads(
        (Path(__file__).parent / "fixtures" / "archive-v1-recovery.json").read_text(
            encoding="utf-8"
        )
    )
    with sqlite3.connect(path) as db:
        db.executescript(SCHEMA)
        db.execute("ALTER TABLE conversations ADD COLUMN consent INTEGER NOT NULL DEFAULT 1")
        # Frozen rows and expected UTF-8 digest came from the v1 writer at b5b86a5.
        # Today's build/ingest/renderer must not rewrite the legacy input or oracle.
        for table in (
            "conversations",
            "messages",
            "segments",
            "segment_messages",
            "segment_metadata",
            "sync_jobs",
            "checkpoints",
        ):
            for row in fixture["rows"][table]:
                db.execute(
                    f"INSERT INTO {table} ({','.join(row)}) VALUES ({','.join('?' for _ in row)})",
                    tuple(row.values()),
                )
    with Store(path) as store:
        (old_copy,) = tmp_path.glob("*.pre-v2-*.sqlite")
        with sqlite3.connect(old_copy) as prior:
            assert prior.execute("PRAGMA user_version").fetchone()[0] == 1
        backup_archive(store, tmp_path / "portable.db")
    dest = tmp_path / "restore" / "archive.db"
    restore_archive(dest, tmp_path / "portable.db")
    actual = (workspace_for(dest) / "prior-sync" / fixture["title"]).read_bytes()
    assert hashlib.sha256(actual).hexdigest() == fixture["snapshot_sha256"]
    with Store(dest) as store:
        restored = store.get_conversation(fixture["conversation_id"])
        assert restored["messages"][0]["text"] == fixture["text"]


def _assert_backup_refused(store, destination, portable_message, monkeypatch):
    """Check the actual installed route without assuming Python's error text."""
    from ai_memory import _native_helpers, archive_files
    from ai_memory.diagnostics import PublicInputError

    native = _native_helpers.bundled_helper("memory-rust-cli")
    if native is None:
        # Portable recovery must retain the detailed legacy refusal contract.
        with pytest.raises(PublicInputError, match=portable_message):
            archive_files.backup_archive(store, destination)
    else:
        # The native staging command intentionally exports one public failure
        # rather than private database details. Prove it actually rejected the
        # malformed archive; a Python fallback or probe failure is not enough.
        run = subprocess.run
        rejected = []

        def observe(args, **kwargs):
            result = run(args, **kwargs)
            if len(args) > 1 and args[1] == "--owner-backup-staging":
                assert Path(args[0]) == native
                assert Path(args[2]) == store.path
                assert result.returncode != 0
                rejected.append(Path(args[3]))
            return result

        with monkeypatch.context() as patch:
            patch.setattr(subprocess, "run", observe)
            patch.setattr(
                archive_files,
                "_publish_database",
                lambda *args, **kwargs: pytest.fail("native refusal fell back to Python"),
            )
            with pytest.raises(
                PublicInputError,
                match="^The verified native backup could not complete; no backup was published$",
            ):
                archive_files.backup_archive(store, destination)
        assert len(rejected) == 1
        assert not rejected[0].exists()
        assert not rejected[0].parent.exists()
    assert not destination.exists()
    for suffix in ("-wal", "-shm", "-journal"):
        assert not destination.with_name(destination.name + suffix).exists()


def test_unprovable_pending_backup_never_publishes_an_incomplete_file(tmp_path, monkeypatch):

    with Store(tmp_path / "archive.db") as store:
        store.ingest(conversation())
        row = SegmentBuilder(store).build()[0]
        with store.connection:
            store.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,?,?,'uploading')",
                (row["id"], row["revision"], "SEG-001-r1-aaaaaaaaaaaaaaaa.md"),
            )
        path = tmp_path / "backup.db"
        _assert_backup_refused(store, path, "snapshot unavailable", monkeypatch)
        assert not path.exists()


@pytest.mark.parametrize("restore_old_backup", [False, True])
async def test_v2_revoked_chat_returns_to_normal_sync_and_mcp(tmp_path, restore_old_backup):
    from test_sync import Remote

    from ai_memory.archive_files import restore_archive
    from ai_memory.gateway import MemoryApplication
    from ai_memory.sync import SyncEngine

    class Notebook(Remote):
        async def ask(self, question, source_ids):
            assert question == "What was archived?"
            assert len(source_ids) == 1
            self.asked_source = source_ids[0]
            return {"answer": "Synthetic answer", "references": [{"source_id": self.asked_source}]}

    path = tmp_path / "old.sqlite"
    remote = Notebook()
    chat = conversation()
    chat["messages"][0]["text"] = "Formerly withheld synthetic history"
    with Store(path) as store:
        chat_id = store.ingest(chat)
        store.set_setting("notebook_id", "synthetic-notebook")
        engine = SyncEngine(store, SegmentBuilder(store), remote, store.workspace / "sync")
        assert (await engine.run_once())["completed"] == 1
        old_segment, old_source = store.connection.execute(
            "SELECT segment_id,source_id FROM source_map"
        ).fetchone()
        with store.connection as db:
            # Reproduce the state left by the removed v2 command. A portable
            # backup also carries these fields, and can be restored without a provider.
            db.execute("ALTER TABLE conversations ADD COLUMN consent INTEGER NOT NULL DEFAULT 1")
            db.execute("UPDATE conversations SET consent=0 WHERE id=?", (chat_id,))
            db.execute("CREATE TABLE retained_segments(segment_id TEXT PRIMARY KEY)")
            db.execute("CREATE TABLE retained_sources(source_id TEXT PRIMARY KEY)")
            db.execute("INSERT INTO retained_segments VALUES(?)", (old_segment,))
            db.execute("INSERT INTO retained_sources VALUES(?)", (old_source,))
            db.execute("UPDATE segments SET state='retired' WHERE id=?", (old_segment,))
            db.execute("INSERT INTO settings VALUES('default_publication_v3','true')")
            db.execute("PRAGMA user_version=2")

    initial_operations = len(remote.operations)
    if restore_old_backup:
        restored = tmp_path / "restored.sqlite"
        restore_archive(restored, path)
        with sqlite3.connect(path) as backup:
            assert backup.execute("PRAGMA user_version").fetchone()[0] == 2
        path = restored
    with Store(path, existing=True) as store:
        db = store.connection
        assert db.execute("PRAGMA user_version").fetchone()[0] == 3
        assert db.execute("PRAGMA foreign_key_check").fetchall() == []
        assert not db.execute(
            "SELECT 1 FROM pragma_table_info('conversations') WHERE name='consent'"
        ).fetchone()
        assert not db.execute(
            "SELECT 1 FROM sqlite_master WHERE name IN ('retained_segments','retained_sources')"
        ).fetchone()
        assert store.get_setting("default_publication_v3") is None
        assert store.status()["unassigned_messages"] == len(chat["messages"])
        assert store.auto_sync_due() is None
        assert len(remote.operations) == initial_operations
        migrated = tuple(db.iterdump())

    with Store(path, existing=True) as store:
        assert tuple(store.connection.iterdump()) == migrated
        if restore_old_backup:
            assert store.get_setting("notebook_id") is None
            store.set_setting("notebook_id", "synthetic-new-notebook")
        engine = SyncEngine(store, SegmentBuilder(store), remote, store.workspace / "sync")
        assert (await engine.run_once())["status"]["ready_conversations"] == 1
        assert (await engine.run_once())["completed"] == 0
        assert [operation for operation, _ in remote.operations[initial_operations:]] == [
            "upload",
            "ready",
        ]
    answer = await MemoryApplication(path, adapter=remote).ask("What was archived?")
    assert answer["sources"][0]["source_id"] == remote.asked_source != old_source
    assert "Formerly withheld synthetic history" in remote.sources[remote.asked_source]["text"]


@pytest.mark.parametrize("args", [["status"], ["connect"]])
def test_cli_never_echoes_untrusted_error_values(args, capsys, monkeypatch):
    from ai_memory import cli as command

    def fail(_):
        raise ValueError("synthetic private prompt, transcript, cookie, bearer and answer")

    monkeypatch.setattr(command, "execute", fail)
    assert command.main(args) == 1
    assert "synthetic private" not in capsys.readouterr().out


def test_missing_remote_hold_is_backed_up_without_reactivated_restore_job(tmp_path):
    from ai_memory.archive_files import backup_archive, restore_archive

    with Store(tmp_path / "original.db") as store:
        store.ingest(conversation())
        seg = SegmentBuilder(store).build()[0]
        with store.connection:
            store.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage,error) VALUES(?,?,?,'missing','remote_missing')",
                (seg["id"], seg["revision"], f"{seg['id']}-r{seg['revision']}-missing.md"),
            )
        backup_archive(store, tmp_path / "copy.db")
    restore_archive(tmp_path / "new.db", tmp_path / "copy.db")
    with Store(tmp_path / "new.db") as store:
        assert store.connection.execute("SELECT COUNT(*) FROM sync_jobs").fetchone()[0] == 0
        assert not (store.workspace / "prior-sync").exists()
    with sqlite3.connect(tmp_path / "copy.db") as backup:
        assert backup.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "missing"


def test_backup_rejects_wrong_outbound_filename_digest(tmp_path, monkeypatch):

    with Store(tmp_path / "original.db") as store:
        store.ingest(conversation())
        builder = SegmentBuilder(store)
        seg = builder.build()[0]
        with store.connection:
            store.save_outbound(seg["id"], seg["revision"], builder.render_outbound(seg["id"]))
            store.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title) VALUES(?,?,?)",
                (seg["id"], seg["revision"], f"{seg['id']}-r{seg['revision']}-aaaaaaaaaaaaaaaa.md"),
            )
        _assert_backup_refused(store, tmp_path / "copy.db", "checksum", monkeypatch)
        assert not (tmp_path / "copy.db").exists()


def test_cli_provider_error_uses_only_bounded_codes_and_messages(monkeypatch, capsys):
    from ai_memory import cli as command
    from ai_memory.notebook import NotebookLMError

    def fail(_):
        raise NotebookLMError("synthetic private transcript", "synthetic private prompt")

    monkeypatch.setattr(command, "execute", fail)
    assert command.main(["sync"]) == 1
    assert json.loads(capsys.readouterr().out)["error"] == {
        "code": "notebooklm_error",
        "message": "NotebookLM request failed. Check login and retry.",
    }


def test_unmaskable_derived_title_never_blocks_safely_masked_message(tmp_path):
    from ai_memory.privacy import find_sensitive

    title = "Сайн байна уу 🙂 ... password = 'synthetic-title-value"
    packet = conversation(title=title)
    packet["messages"][0]["text"] = "Сайн байна уу 🙂\r\npassword = 'fixture-value'\r  "
    with Store(tmp_path / "archive.db") as store:
        cid = store.ingest(packet)
        builder = SegmentBuilder(store)
        sid = builder.build()[0]["id"]
        outward = builder.render_outbound(sid)
        assert not find_sensitive(outward)
        assert "title: " in outward
        assert "synthetic-title-value" not in outward
        assert "password = '*************'" in outward
        assert store.get_conversation(cid)["title"] == title
        assert store.get_conversation(cid)["messages"][0]["text"] == packet["messages"][0]["text"]


def test_outbound_masking_failure_is_limited_to_one_message(tmp_path, monkeypatch):
    from ai_memory import segments

    broken = "DB_PASSWORD=synthetic-only"
    other = "A separate message with useful context."
    redact = segments.redact_sensitive

    def fail_one_field(value):
        if value == broken:
            raise ValueError("synthetic matcher failure")
        return redact(value)

    monkeypatch.setattr(segments, "redact_sensitive", fail_one_field)
    with Store(tmp_path / "archive.db") as store:
        first = conversation(external_id="broken-mask")
        first["messages"][0]["text"] = broken
        second = conversation(external_id="other-message")
        second["messages"][0]["text"] = other
        first_id = store.ingest(first)
        store.ingest(second)
        builder = SegmentBuilder(store)
        outbound = builder.render_outbound(builder.build()[0]["id"])
        assert "\n***\n" in outbound and other in outbound
        assert broken not in outbound
        assert store.get_conversation(first_id)["messages"][0]["text"] == broken


def test_malformed_cli_arguments_do_not_echo_values(capsys):
    with pytest.raises(SystemExit) as exit_info:
        main(["ask", "synthetic question", "synthetic-private-cookie"])
    assert exit_info.value.code == 2
    stderr = capsys.readouterr().err
    assert "usage:" in stderr and "--help" in stderr
    assert "synthetic" not in stderr


def test_invalid_backup_does_not_publish_an_unusable_destination(tmp_path, capsys):
    from ai_memory.archive_files import workspace_for

    source = tmp_path / "original.sqlite"
    with Store(source) as store:
        store.ingest(conversation())
    copy = tmp_path / "backup.sqlite"
    cli(source, capsys, "backup", copy)
    with sqlite3.connect(copy) as corrupt:
        corrupt.execute("DROP TABLE source_receipts")
    destination = tmp_path / "restored.sqlite"
    cli(destination, capsys, "restore", copy, code=1)
    assert not destination.exists()
    assert not workspace_for(destination).exists()


async def test_restored_archive_starts_disconnected_and_cannot_remove_original_publications(
    tmp_path,
):
    from test_sync import Remote

    from ai_memory.archive_files import backup_archive, restore_archive
    from ai_memory.sync import SyncEngine

    original = tmp_path / "original.db"
    backup = tmp_path / "copy.db"
    destination = tmp_path / "restored.db"
    remote = Remote()
    with Store(original) as store:
        original_id = store.archive_instance_id()
        original_key = store.get_setting("receipt_key")
        chat_id = store.ingest(conversation())
        store.set_setting("notebook_id", "previous-notebook")
        store.set_setting("storage_path", "/synthetic/original/session.json")
        store.set_setting("tui_auto_sync", True)
        engine = SyncEngine(store, SegmentBuilder(store), remote, store.workspace / "sync")
        assert (await engine.run_once())["completed"] == 1
        original_source = next(iter(remote.sources))
        original_content = remote.sources[original_source].copy()
        with store.connection as db:
            db.execute("INSERT INTO checkpoints VALUES('docs-web:original-document','{}')")
            db.execute("INSERT INTO checkpoints VALUES('remote-absence:original-source','{}')")
            db.execute(
                "INSERT INTO checkpoints VALUES('docs-link-ownership:original-document','{}')"
            )
        before = tuple(store.connection.iterdump())
        backup_archive(store, backup)
        backup_content = backup.read_bytes()
    restore = restore_archive(destination, backup)
    assert backup.read_bytes() == backup_content
    assert not restore["status"]["notebook_configured"]
    assert restore["status"]["last_verified_remote"]["eligible_sources"] == 0
    with Store(original) as store:
        assert tuple(store.connection.iterdump()) == before
    action_count = len(remote.operations)
    with Store(destination) as store:
        assert store.get_setting("restored_from") == {
            "archive_instance_id": original_id,
            "notebook_id": "previous-notebook",
        }
        assert store.archive_instance_id() != original_id
        assert store.get_setting("receipt_key") != original_key
        assert store.get_setting("storage_path") is None
        assert store.get_setting("tui_auto_sync") is False
        assert store.auto_sync_due() is None
        assert store.get_conversation(chat_id)["messages"]
        with pytest.raises(ValueError, match="Archive changed"):
            from ai_memory.ingest import save_packet

            save_packet(
                store,
                {
                    "source": "chatgpt-web",
                    "adapter": "chatgpt-web",
                    "conversations": [],
                    "archive_instance_id": original_id,
                },
            )
        assert not store.connection.execute(
            "SELECT 1 FROM checkpoints WHERE key GLOB 'docs-*' OR key GLOB 'remote-absence:*'"
        ).fetchall()
        assert not store.connection.execute("SELECT 1 FROM registered_sources").fetchall()
        # Deliberately reuse an existing inventory after explicit binding.
        # An old registration alone must never grant the restored copy delete ownership.
        store.set_setting("notebook_id", "previous-notebook")
        engine = SyncEngine(store, SegmentBuilder(store), remote, store.workspace / "sync")
        assert (await engine.run_once())["completed"] == 1
        assert "SEG-002" in remote.operations[action_count][1]
        assert [op for op, _ in remote.operations[action_count:]] == ["upload", "ready"]
        assert remote.sources[original_source] == original_content


@pytest.mark.parametrize("legacy", [False, True])
def test_portable_backup_and_restore_reject_undecodable_pending_snapshot(tmp_path, legacy, monkeypatch):
    from ai_memory.archive_files import backup_archive, restore_archive, workspace_for
    from ai_memory.diagnostics import PublicInputError

    raw = b"invalid UTF-8 before EOF: \xff"
    real_digest = snapshot_sha256(raw)
    source = tmp_path / "source.db"
    prior = tmp_path / "existing-portable.db"
    with Store(source) as store:
        with store.connection:
            sid = SegmentBuilder(store)._new("sealed")
            title = f"{sid}-r1-{real_digest[:16]}.md"
            job = store.connection.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title) VALUES(?,1,?)", (sid, title)
            ).lastrowid
            if legacy:
                store.connection.execute(
                    "INSERT INTO legacy_job_snapshots VALUES(?,?,?)", (job, title, raw)
                )
            else:
                store.connection.execute(
                    "INSERT INTO outbound_revisions VALUES(?,1,3,?,?)", (sid, real_digest, raw)
                )
        with sqlite3.connect(prior) as previous:
            store.connection.backup(previous)

        new_copy = tmp_path / "new-portable.db"
        _assert_backup_refused(store, new_copy, "Pending snapshot is not valid UTF-8", monkeypatch)
        assert not new_copy.exists()

    old_bytes = prior.read_bytes()
    destination = tmp_path / "restored.db"
    with pytest.raises(PublicInputError, match="Pending snapshot is not valid UTF-8"):
        restore_archive(destination, prior)
    assert not destination.exists()
    assert not workspace_for(destination).exists()
    assert prior.read_bytes() == old_bytes


@pytest.mark.parametrize("suffix", ["-wal", "-shm", "-journal"])
@pytest.mark.parametrize("operation", ["backup", "restore"])
def test_portable_archive_preserves_preexisting_destination_sidecar(tmp_path, operation, suffix):
    from ai_memory.archive_files import backup_archive, restore_archive, workspace_for
    from ai_memory.diagnostics import PublicInputError

    source = tmp_path / "source.db"
    portable = tmp_path / "portable.db"
    destination = tmp_path / "new.db"
    sidecar = destination.with_name(destination.name + suffix)
    sidecar.write_bytes(b"previous local sidecar")
    with Store(source) as store:
        store.ingest(conversation())
        backup_archive(store, portable)
        original = portable.read_bytes()
        with pytest.raises(PublicInputError, match="SQLite sidecar"):
            if operation == "backup":
                backup_archive(store, destination)
            else:
                restore_archive(destination, portable)

    assert sidecar.read_bytes() == b"previous local sidecar"
    assert not destination.exists()
    assert not workspace_for(destination).exists()
    assert portable.read_bytes() == original


@pytest.mark.parametrize("operation", ["backup", "restore"])
def test_portable_archive_rejects_orphan_without_publishing(tmp_path, operation, monkeypatch):
    from ai_memory.archive_files import backup_archive, restore_archive, workspace_for
    from ai_memory.diagnostics import PublicInputError

    source = tmp_path / "source.sqlite"
    destination = tmp_path / "result.sqlite"
    with Store(source) as store:
        cid = store.ingest(conversation())
        # Give restore a valid portable file, then simulate damage by an
        # external SQLite writer that does not enforce foreign keys.
        if operation == "restore":
            backup_archive(store, tmp_path / "backup.sqlite")
            source = tmp_path / "backup.sqlite"
    with sqlite3.connect(source) as db:
        db.execute("PRAGMA foreign_keys=OFF")
        db.execute("DELETE FROM conversations WHERE id=?", (cid,))
        assert db.execute("PRAGMA quick_check").fetchone() == ("ok",)
        assert db.execute("PRAGMA foreign_key_check").fetchone()[0] == "messages"
    before = source.read_bytes()

    if operation == "backup":
        with Store(source, existing=True) as store:
            _assert_backup_refused(store, destination, "Archive integrity check failed", monkeypatch)
    else:
        with pytest.raises(PublicInputError, match="Archive integrity check failed"):
            restore_archive(destination, source)

    assert source.read_bytes() == before
    assert not destination.exists()
    assert not workspace_for(destination).exists()
    assert not list(tmp_path.glob(".memory-db-*"))
