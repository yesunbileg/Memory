import json

import pytest
from test_store import conversation
from test_sync import Remote
from test_web_docs_sync import Docs

from ai_memory.preview import preview
from ai_memory.privacy import has_unmasked_yaml_default
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_journal import DocumentJournal
from ai_memory.web_docs_publication import DocsPublisher

_SAMPLE = "fictional phrase only"


def yaml_example(ending, literal):
    return ending.join(
        ("Configuration", "api_key:", "  type: string", f'  default: "{literal}"', "")
    )


class NoWrites:
    def __getattr__(self, name):
        raise AssertionError(f"Unexpected provider operation: {name}")


@pytest.mark.parametrize("ending", ["\n", "\r\n"])
async def test_legacy_mask_gaps_are_not_previewed_or_uploaded(tmp_path, ending):
    remote = Remote()
    with Store(tmp_path / "archive.sqlite") as store:
        entry = conversation()
        entry["messages"][0]["text"] = yaml_example(ending, _SAMPLE)
        store.ingest(entry)
        cid = store.connection.execute("SELECT id FROM conversations").fetchone()[0]
        (row,) = preview(store, cid)["segments"]
        assert row["blocked"] and row["text"] is None
        builder = SegmentBuilder(store)
        result = await SyncEngine(store, builder, remote, tmp_path / "out").run_once()
        assert result["completed"] == 0
        assert {failure["reason"] for failure in result["blocked"]} == {"SensitiveData"}
        assert remote.operations == []
        snapshot = store.connection.execute(
            "SELECT masking_policy FROM outbound_revisions"
        ).fetchone()
        assert snapshot[0] == 3
        assert _SAMPLE in store.connection.execute("SELECT text FROM messages").fetchone()[0]


async def test_docs_keeps_unsafe_retry_checkpoint_without_replaying_it(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        journal = DocumentJournal(store, NoWrites(), "synthetic-document")
        unsafe = {
            "text": "previous",
            "pending": {"id": "atomic-write", "text": yaml_example("\n", _SAMPLE)},
        }
        raw = json.dumps(unsafe)
        with store.connection as db:
            db.execute("INSERT INTO checkpoints VALUES(?, ?)", (journal.key, raw))
        with pytest.raises(RuntimeError, match="credential defaults"):
            await journal.sync("safe latest text")
        saved = store.connection.execute(
            "SELECT value FROM checkpoints WHERE key=?", (journal.key,)
        ).fetchone()
        assert saved[0] == raw


async def test_docs_rejects_unsafe_full_model_before_publication(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        before = tuple(store.connection.iterdump())
        publisher = DocsPublisher(store, NoWrites(), NoWrites(), lambda *a: None)
        with pytest.raises(RuntimeError, match="credential defaults"):
            await publisher.publish("SEG-001", yaml_example("\r\n", _SAMPLE))
        assert tuple(store.connection.iterdump()) == before


@pytest.mark.parametrize("safe", ["*********************", "your_api_key_here", ""])
async def test_masked_or_placeholder_values_still_sync(tmp_path, safe):
    remote = Remote()
    with Store(tmp_path / "archive.sqlite") as store:
        entry = conversation()
        entry["messages"][0]["text"] = yaml_example("\n", safe)
        store.ingest(entry)
        result = await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "out").run_once()
        assert result["completed"] == 1
        assert [operation[0] for operation in remote.operations] == ["upload", "ready"]


async def test_doc_mirror_can_remove_unsafe_remote_value_without_rewriting_it(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        docs = Docs()
        doc = await docs.create("Synthetic")
        journal = DocumentJournal(store, docs, doc)
        safe = yaml_example("\n", "********")
        docs.documents[doc] = yaml_example("\n", _SAMPLE)
        # A fresh edit has no retained repair request. Let sync_mirror enter
        # the repair path after observing the conflict.
        journal._save({"text": "last trusted content"})
        assert await journal.sync_mirror(safe) > 0
        assert docs.documents[doc] == safe
        assert _SAMPLE not in repr(docs.writes)


async def test_doc_mirror_rejects_unsafe_repair_target_before_provider(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        journal = DocumentJournal(store, NoWrites(), "synthetic")
        journal._save({"text": "last trusted content", "repair": True})
        before = journal._load()
        with pytest.raises(RuntimeError, match="credential defaults"):
            await journal.sync_mirror("safe", repair_target=lambda: yaml_example("\n", _SAMPLE))
        assert journal._load() == before


def test_quoted_guard_retains_nested_parent_and_exits_the_credential_scope():
    parent = 'service_password:\n  nested_api_key:\n    default: "********"\n'
    assert has_unmasked_yaml_default(parent + '  example: "synthetic phrase only"')
    assert not has_unmasked_yaml_default(parent + 'label:\n  default: "a public title"')


@pytest.mark.parametrize(
    "key", ['"api_key"', "'admin.password'", "service_api_key ", "admin.password  "]
)
async def test_credential_mapping_defaults_do_not_leave_archive(tmp_path, key):
    remote = Remote()
    with Store(tmp_path / "archive.sqlite") as store:
        entry = conversation()
        entry["messages"][0]["text"] = f"{key}:\n  default: '{_SAMPLE}'\n"
        cid = store.ingest(entry)
        (row,) = preview(store, cid)["segments"]
        assert row["blocked"] and row["text"] is None
        result = await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "out").run_once()
        assert result["completed"] == 0
        assert {failure["reason"] for failure in result["blocked"]} == {"SensitiveData"}
        assert remote.operations == []
