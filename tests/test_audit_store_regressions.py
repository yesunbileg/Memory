import json
import sqlite3
import stat
from concurrent.futures import ThreadPoolExecutor
from threading import Barrier

import pytest

from ai_memory.archive_files import backup_archive, restore_archive
from ai_memory.cli import main
from ai_memory.ingest import save_packet
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store

FIRST = 1_767_225_600_000
LATER = 1_767_312_000_000


def packet(title, text, *, clock=FIRST, message_update=None):
    return {
        "source": "chatgpt-web",
        "adapter": "chatgpt-web",
        "conversations": [
            {
                "externalId": "synthetic-capture",
                "title": title,
                "updatedAt": clock,
                "metadata": {"accountId": "synthetic"},
                "messages": [
                    {
                        "role": "assistant",
                        "content": text,
                        "createdAt": FIRST,
                        "updatedAt": message_update,
                        "metadata": {"id": "visible-message"},
                    }
                ],
            }
        ],
    }


def only_conversation(store):
    (identity,) = store.connection.execute("SELECT id FROM conversations").fetchone()
    return identity


def test_equal_provider_clock_does_not_replace_primary_and_replay_is_idempotent(tmp_path):
    path = tmp_path / "archive.sqlite"
    backup = tmp_path / "backup.sqlite"
    restored = tmp_path / "restored.sqlite"
    with Store(path) as store:
        assert save_packet(store, packet("Completed", "Completed answer"))["created"] == 1
        old = packet("Earlier", "Unfinished answer")
        assert save_packet(store, old)["updated"] == 1
        assert save_packet(store, old)["unchanged"] == 1
        cid = only_conversation(store)
        current = store.get_conversation(cid)
        assert (current["title"], current["messages"][0]["text"]) == (
            "Completed",
            "Completed answer",
        )
        assert current["revision"] == 2
        assert store.status()["capture_conflicts"] == 1
        (candidate,) = current["snapshot_conflicts"]
        assert (candidate["title"], candidate["messages"][0]["text"]) == (
            "Earlier",
            "Unfinished answer",
        )
        segment = SegmentBuilder(store)
        (entry,) = segment.build()
        assert "Completed answer" in segment.render_outbound(entry["id"])
        assert "Unfinished answer" not in segment.render_outbound(entry["id"])
        assert (
            save_packet(store, packet("Latest", "New verified edit", clock=LATER))["updated"] == 1
        )
        current = store.get_conversation(cid)
        assert current["messages"][0]["text"] == "New verified edit"
        assert current["snapshot_conflicts"] == [candidate]
        backup_archive(store, backup)
    restore_archive(restored, backup)
    with Store(restored, existing=True) as store:
        assert store.get_conversation(cid) == current


def test_equal_message_clock_with_unchanged_title_is_retained(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        save_packet(store, packet("Title", "Earlier observed", clock=None, message_update=FIRST))
        save_packet(store, packet("Title", "Alternate", clock=None, message_update=FIRST))
        current = store.get_conversation(only_conversation(store))
        assert current["messages"][0]["text"] == "Earlier observed"
        assert current["snapshot_conflicts"][0]["messages"][0]["text"] == "Alternate"


def test_no_update_clock_does_not_block_ordinary_reimport(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        save_packet(store, packet("Title", "First import", clock=None))
        assert (
            save_packet(store, packet("Title", "Ordinary no-clock edit", clock=None))["updated"]
            == 1
        )
        current = store.get_conversation(only_conversation(store))
        assert current["messages"][0]["text"] == "Ordinary no-clock edit"
        assert "snapshot_conflicts" not in current


@pytest.mark.parametrize("command", ["init", "collect"])
def test_foreign_sqlite_stays_byte_for_byte_identical(tmp_path, capsys, command):
    path = tmp_path / "foreign.sqlite"
    with sqlite3.connect(path) as db:
        db.execute("CREATE TABLE customer_owned (value TEXT)")
        db.execute("INSERT INTO customer_owned VALUES ('synthetic')")
    path.chmod(0o640)
    preimage = path.read_bytes()
    args = ["--db", str(path), command]
    if command == "collect":
        args.extend(("codex", str(tmp_path / "unused-source")))

    assert main(args) == 1
    assert "not a Memory archive" in json.loads(capsys.readouterr().out)["error"]["message"]
    assert path.read_bytes() == preimage
    assert stat.S_IMODE(path.stat().st_mode) == 0o640
    assert list(tmp_path.iterdir()) == [path]
    with sqlite3.connect(path) as db:
        assert db.execute("PRAGMA journal_mode").fetchone()[0] == "delete"


def test_get_conversation_reads_title_and_body_from_one_wal_snapshot(tmp_path):
    path = tmp_path / "archive.sqlite"
    with Store(path) as reader:
        save_packet(reader, packet("Old title", "Old body"))
        cid = only_conversation(reader)
        with Store(path) as writer:
            committed = []

            def write_between_queries(sql):
                if not committed and "FROM messages WHERE conversation_id" in sql:
                    try:
                        committed.append(
                            save_packet(writer, packet("New title", "New body", clock=LATER))
                        )
                    finally:
                        reader.connection.set_trace_callback(None)

            reader.connection.set_trace_callback(write_between_queries)
            earlier = reader.get_conversation(cid)
            assert committed[0]["updated"] == 1
            assert (earlier["title"], earlier["messages"][0]["text"], earlier["revision"]) == (
                "Old title",
                "Old body",
                1,
            )
            later = reader.get_conversation(cid)
            assert (later["title"], later["messages"][0]["text"], later["revision"]) == (
                "New title",
                "New body",
                2,
            )


def test_local_review_does_not_commit_callers_write_transaction(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        save_packet(store, packet("Original", "Body"))
        cid = only_conversation(store)
        store.connection.execute("BEGIN IMMEDIATE")
        store.connection.execute("UPDATE conversations SET title='uncommitted' WHERE id=?", (cid,))
        assert store.get_conversation(cid)["title"] == "uncommitted"
        assert store.connection.in_transaction
        store.connection.rollback()
        assert store.get_conversation(cid)["title"] == "Original"


def test_concurrent_first_open_sees_only_complete_archive(tmp_path):
    path = tmp_path / "archive.sqlite"
    simultaneous = Barrier(8)

    def initialize(_):
        simultaneous.wait(timeout=10)
        with Store(path) as store:
            return store.archive_instance_id()

    with ThreadPoolExecutor(max_workers=8) as workers:
        ids = list(workers.map(initialize, range(8)))
    assert len(set(ids)) == 1
    assert not list(tmp_path.glob(".memory-init-*"))


def test_tied_capture_retain_alternate_and_archive_new_ordered_turns(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        baseline = packet("Primary title", "Canonical answer")
        assert save_packet(store, baseline)["created"] == 1
        alternate = packet("Alternate title", "Equally ranked answer")
        raw_messages = alternate["conversations"][0]["messages"]
        raw_messages.insert(
            0,
            {
                "role": "user",
                "content": "Earlier undiscovered question",
                "createdAt": FIRST - 1_000,
                "metadata": {"id": "earlier-visible"},
            },
        )
        raw_messages.append(
            {
                "role": "user",
                "content": "An unambiguous new turn",
                "createdAt": FIRST + 1_000,
                "metadata": {"id": "new-visible"},
            }
        )
        receipt = save_packet(store, alternate)
        assert receipt == {
            "conversations": 1,
            "created": 0,
            "updated": 1,
            "unchanged": 0,
            "capture_conflicts": 1,
        }
        chat = store.get_conversation(only_conversation(store))
        assert chat["title"] == "Primary title"
        assert chat["revision"] == 2
        assert [message["text"] for message in chat["messages"]] == [
            "Earlier undiscovered question",
            "Canonical answer",
            "An unambiguous new turn",
        ]
        assert chat["snapshot_conflicts"][0]["messages"][1]["text"] == "Equally ranked answer"
        assert save_packet(store, alternate) == {
            "conversations": 1,
            "created": 0,
            "updated": 0,
            "unchanged": 1,
            "capture_conflicts": 1,
        }
        assert store.get_conversation(chat["id"]) == chat
        builder = SegmentBuilder(store)
        segment = builder.build()[0]
        outbound = builder.render_outbound(segment["id"])
        assert "An unambiguous new turn" in outbound
        assert "Equally ranked answer" not in outbound


def test_status_counts_share_snapshot_with_concurrent_capture(tmp_path):
    path = tmp_path / "archive.sqlite"
    with Store(path) as reader, Store(path) as writer:
        save_packet(reader, packet("First chat", "First message"))
        added = []
        update = packet("Second chat", "Second message")
        update["conversations"][0]["externalId"] = "other-conversation"

        def interpose(sql):
            if not added and "SELECT COUNT(*) FROM conversations" in sql:
                added.append(save_packet(writer, update))

        reader.connection.set_trace_callback(interpose)
        initial = reader.status()
        reader.connection.set_trace_callback(None)
        assert added[0]["created"] == 1
        assert not reader.connection.in_transaction
        assert (
            initial["conversations"],
            initial["messages"],
            initial["pending_conversations"],
        ) == (
            1,
            1,
            1,
        )
        current = reader.status()
        assert (
            current["conversations"],
            current["messages"],
            current["pending_conversations"],
        ) == (
            2,
            2,
            2,
        )
        with reader.import_transaction():
            reader.status()
            assert reader.connection.in_transaction
