"""Trusted native-framed Dot capture stays in the local SQLite archive."""

import hashlib
import io
import json
import struct
from types import SimpleNamespace

import pytest

from ai_memory import cold_archive
from ai_memory.ingest import save_packet
from ai_memory.native import _handle
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store, digest

DOT_ID = "a" * 64 + "~" + "b" * 32
DOT_URL = f"https://chatgpt.com/dots/{DOT_ID}"
ORIGIN = "chrome-extension://" + "a" * 32 + "/"


def dot_packet(text="  Дотоод 🐾\r\n", user="user-synthetic-a"):
    return {
        "source": "dot-web",
        "adapter": "dot-web",
        "conversations": [
            {
                "externalId": "dot:" + DOT_ID,
                "title": "Synthetic Dot",
                "createdAt": 1000,
                "updatedAt": 2000,
                "metadata": {
                    "url": DOT_URL,
                    "accountId": "synthetic-account",
                    "capturePrincipal": [user, "synthetic-account"],
                },
                "messages": [
                    {
                        "role": "user",
                        "content": text,
                        "metadata": {"id": "Sentinel_synthetic_001"},
                        "createdAt": 1000,
                    }
                ],
            }
        ],
    }


def regular_packet():
    return {
        "source": "chatgpt-web",
        "adapter": "chatgpt-web",
        "conversations": [
            {
                "externalId": "ordinary-chat",
                "createdAt": 1000,
                "updatedAt": 2000,
                "messages": [{"role": "user", "content": "A regular cloud-publishable chat."}],
            }
        ],
    }


def native_ingest(path, identity, packet):
    message = json.dumps({**packet, "archive_instance_id": identity}).encode()
    args = SimpleNamespace(
        origin=ORIGIN, allowed_origin=ORIGIN, discover=False, archive_id=identity, db=path
    )
    return _handle(args, io.BytesIO(struct.pack("=I", len(message)) + message))


def test_native_dot_archives_stable_rooms_and_never_triggers_sync(tmp_path, monkeypatch):
    calls = []
    monkeypatch.setattr("ai_memory.auto_publish.kick_sync", lambda store: calls.append(store.path))
    path = tmp_path / "local.sqlite"
    with Store(path) as store:
        case = store.archive_instance_id()
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("tui_auto_sync", True)

    packet = dot_packet()
    assert native_ingest(path, case, packet) == {
        "conversations": 1,
        "created": 1,
        "updated": 0,
        "unchanged": 0,
    }
    assert native_ingest(path, case, packet)["unchanged"] == 1
    with Store(path) as store:
        account = (
            "browser-principal-v1:"
            + hashlib.sha256(b'["user-synthetic-a","synthetic-account"]').hexdigest()
        )
        conversation_id = "CG-" + digest(["chatgpt", account, "dot:" + DOT_ID])[:16].upper()
        archived = store.get_conversation(conversation_id)
        assert archived["account"] == account and archived["source_url"] == DOT_URL
        assert archived["messages"][0]["text"] == "  Дотоод 🐾\r\n"
        original_message = archived["messages"][0]["id"]
        assert store.auto_sync_due() is None
        assert store.status()["unassigned_messages"] == 0
        assert store.status()["pending_conversations"] == 0

    packet = dot_packet("Edited local text.")
    packet["conversations"][0]["updatedAt"] = 5000
    assert native_ingest(path, case, packet)["updated"] == 1
    assert native_ingest(path, case, dot_packet(user="user-synthetic-b"))["created"] == 1
    assert calls == []
    with Store(path) as store:
        archived = store.get_conversation(conversation_id)
        assert archived["messages"][0]["id"] == original_message
        assert archived["messages"][0]["text"] == "Edited local text."
        assert store.status()["conversations"] == 2
        assert store.status()["messages"] == 2
        assert SegmentBuilder(store).build() == []
    assert native_ingest(path, case, regular_packet())["created"] == 1
    assert calls == [path]
    with Store(path) as store:
        assert store.auto_sync_due() == 0
        builder = SegmentBuilder(store)
        (segment,) = builder.build()
        assert "A regular cloud-publishable chat." in builder.render_outbound(segment["id"])
        assert "Edited local text." not in builder.render_outbound(segment["id"])


@pytest.mark.parametrize("entry", ["direct", "cold"])
def test_dot_remains_local_through_ordinary_and_cold_segmenting(tmp_path, entry):
    with Store(tmp_path / "local.sqlite") as store:
        save_packet(store, dot_packet())
        save_packet(store, regular_packet())
        builder = SegmentBuilder(store)
        if entry == "cold":
            cold_archive.stage_unassigned(builder)
        else:
            builder.build()
        assert (
            store.connection.execute(
                "SELECT c.external_id FROM segment_messages sm JOIN messages m ON m.id=sm.message_id "
                "JOIN conversations c ON c.id=m.conversation_id"
            ).fetchall()[0][0]
            == "ordinary-chat"
        )
        assert store.connection.execute("SELECT count(*) FROM segment_messages").fetchone()[0] == 1
        assert store.status()["messages"] == 2


@pytest.mark.parametrize(
    "bad",
    [
        "anonymous",
        "principal-mismatch",
        "invalid-room",
        "wrong-url",
        "query-url",
        "wrong-source",
        "masquerade-as-chatgpt",
        "no-native-message-id",
    ],
)
def test_dot_scope_requires_exact_room_url_principal_and_native_ids(tmp_path, bad):
    packet = dot_packet()
    chat = packet["conversations"][0]
    metadata = chat["metadata"]
    if bad == "anonymous":
        metadata.pop("capturePrincipal")
    elif bad == "principal-mismatch":
        metadata["capturePrincipal"][1] = "wrong-account"
    elif bad == "invalid-room":
        chat["externalId"] += "!"
    elif bad == "wrong-url":
        metadata["url"] = DOT_URL.replace("/dots/", "/c/")
    elif bad == "query-url":
        metadata["url"] = f"https://chatgpt.com/dots?id={DOT_ID}"
    elif bad == "wrong-source":
        packet["source"] = "chatgpt-web"
    elif bad == "masquerade-as-chatgpt":
        packet["adapter"] = packet["source"] = "chatgpt-web"
    elif bad == "no-native-message-id":
        chat["messages"][0].pop("metadata")

    with Store(tmp_path / "local.sqlite") as store:
        with pytest.raises(ValueError):
            save_packet(store, packet)
        assert store.status()["conversations"] == 0


@pytest.mark.asyncio
@pytest.mark.parametrize("route", ["markdown", "google-docs"])
async def test_cached_mixed_legacy_segment_is_held_without_contact_or_mutation(tmp_path, route):
    from ai_memory.sync import SyncEngine, _filename

    class NoNetwork:
        def __getattr__(self, name):
            raise AssertionError(f"Unexpected transport interaction: {name}")

    with Store(tmp_path / "local.sqlite") as store:
        save_packet(store, dot_packet())
        save_packet(store, regular_packet())
        builder = SegmentBuilder(store)
        (row,) = builder.build()
        segment = row["id"]
        # Model an old/archive-imported membership and immutable already
        # prepared job for a revision published by an older implementation.
        db = store.connection
        dot_message = db.execute(
            "SELECT m.id FROM messages m JOIN conversations c ON c.id=m.conversation_id "
            "WHERE c.external_id=?",
            ("dot:" + DOT_ID,),
        ).fetchone()[0]
        leak_fixture = "Ordinary legacy source.\n  Дотоод 🐾\n"
        title = _filename(segment, row["revision"], leak_fixture)
        with db:
            db.execute("INSERT INTO segment_messages VALUES(?,?,1)", (segment, dot_message))
            store.save_outbound(segment, row["revision"], leak_fixture)
            db.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title) VALUES(?,?,?)",
                (segment, row["revision"], title),
            )
        store.set_setting("notebook_id", "synthetic-notebook")
        store.set_setting("tui_auto_sync", True)
        assert store.auto_sync_due() is None
        assert "Дотоод" in builder.render(segment)
        assert "Дотоод" not in builder.render_outbound(segment)
        engine = SyncEngine(
            store,
            builder,
            NoNetwork(),
            tmp_path / "sync",
            docs_client=NoNetwork() if route == "google-docs" else None,
        )
        cached = engine._write_snapshot(title, leak_fixture, segment_id=segment)
        before = tuple(db.iterdump())
        job = db.execute("SELECT * FROM sync_jobs").fetchone()
        assert not await engine._process(job)
        if route == "google-docs":
            assert await engine._publish_docs(job) is None
        result = {"blocked": [], "deferred": 0}
        await engine._drain_queue(result, set())
        assert result["deferred"] == 1
        assert result["blocked"][0]["segment_id"] == segment
        assert cached.read_text() == leak_fixture
        assert tuple(db.iterdump()) == before


def test_invalid_dot_in_batch_rolls_back_every_conversation(tmp_path):
    packet = dot_packet()
    invalid = dot_packet()["conversations"][0]
    invalid["metadata"]["url"] += "?unexpected=true"
    packet["conversations"].append(invalid)
    with Store(tmp_path / "local.sqlite") as store:
        with pytest.raises(ValueError, match="invalid Dot identity"):
            save_packet(store, packet)
        assert store.status()["conversations"] == 0


@pytest.mark.asyncio
async def test_manual_sync_publishes_regular_messages_not_dot_text(tmp_path):
    from test_sync import Remote

    from ai_memory.sync import SyncEngine

    with Store(tmp_path / "local.sqlite") as store:
        save_packet(store, dot_packet())
        save_packet(store, regular_packet())
        remote = Remote()
        engine = SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "sync")
        result = await engine.run_once()
        assert not result["blocked"]
        payloads = [source["text"] for source in remote.sources.values()]
        assert len(payloads) == 1
        assert "A regular cloud-publishable chat." in payloads[0]
        assert "Дотоод" not in payloads[0]
        assert DOT_ID not in payloads[0] and "Sentinel_synthetic_001" not in payloads[0]
        assert store.status()["messages"] == 2
