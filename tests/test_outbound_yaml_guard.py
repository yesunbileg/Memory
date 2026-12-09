import json

import pytest
from test_store import conversation
from test_sync import Remote
from test_web_docs_sync import Docs, Notebook
from test_privacy import no_outbound_detectors

from ai_memory.preview import preview
from ai_memory.privacy import has_unmasked_yaml_default, snapshot_sha256
from ai_memory.outbound_policy import OUTBOUND_POLICY
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_journal import DocumentJournal
from ai_memory.web_docs_publication import DocsPublisher, enable_web_docs
from ai_memory.web_docs_transport import DocsReconciliationRequired

_SAMPLE = "fictional phrase only"


def yaml_example(ending, literal):
    return ending.join(
        ("Configuration", "api_key:", "  type: string", f'  default: "{literal}"', "")
    )


@pytest.mark.parametrize("ending", ["\n", "\r\n"])
async def test_yaml_defaults_are_previewed_and_uploaded_raw(tmp_path, ending, no_outbound_detectors):
    remote = Remote()
    with Store(tmp_path / "archive.sqlite") as store:
        entry = conversation()
        payload = yaml_example(ending, _SAMPLE)
        entry["messages"][0]["text"] = payload
        cid = store.ingest(entry)
        (row,) = preview(store, cid)["segments"]
        assert not row["blocked"]
        assert row["masking_policy"] == OUTBOUND_POLICY == 4
        assert payload.encode() in row["text"].encode()
        assert row["sha256"] == snapshot_sha256(row["text"])
        result = await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "out").run_once()
        assert result["completed"] == 1 and result["blocked"] == []
        assert [op[0] for op in remote.operations] == ["upload", "ready"]
        artifact = next(iter(remote.sources.values()))["text"]
        snapshot = store.connection.execute(
            "SELECT masking_policy, snapshot, sha256 FROM outbound_revisions"
        ).fetchone()
        assert snapshot[0] == OUTBOUND_POLICY
        assert snapshot[1] == artifact.encode()
        assert snapshot[2] == snapshot_sha256(artifact)
        assert artifact.encode() == row["text"].encode()
        assert store.get_conversation(cid)["messages"][0]["text"] == payload


async def test_docs_keeps_unconfirmed_raw_retry_checkpoint_without_replaying_it(
    tmp_path, no_outbound_detectors
):
    docs = Docs()
    doc = await docs.create("Synthetic")
    docs.documents[doc] = "previous"
    with Store(tmp_path / "archive.sqlite") as store:
        journal = DocumentJournal(store, docs, doc)
        retained = {
            "text": "previous",
            "pending": {"id": "atomic-write", "text": yaml_example("\n", _SAMPLE)},
        }
        raw = json.dumps(retained)
        with store.connection as db:
            db.execute("INSERT INTO checkpoints VALUES(?, ?)", (journal.key, raw))
        with pytest.raises(DocsReconciliationRequired) as refused:
            await journal.sync("safe latest text")
        assert refused.value.observation == "prior_revision"
        saved = store.connection.execute(
            "SELECT value FROM checkpoints WHERE key=?", (journal.key,)
        ).fetchone()
        assert saved[0] == raw
        assert docs.documents[doc] == "previous"
        assert docs.writes == []


async def test_docs_publishes_raw_full_model(tmp_path, no_outbound_detectors):
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", "synthetic-notebook")
        enable_web_docs(store, 8)
        store.ingest(conversation())
        SegmentBuilder(store).build()
        notebook, docs = Notebook(), Docs()
        publisher = DocsPublisher(store, notebook, docs, lambda *a: None)
        await publisher.publish("SEG-001", yaml_example("\r\n", _SAMPLE))
        (model,) = docs.documents.values()
        assert model.split("\n", 1)[1] == yaml_example("\n", _SAMPLE)
        assert len(docs.writes) == 1
        (source,) = notebook.sources.values()
        assert source["ready"]
        written, indexed = store.connection.execute(
            "SELECT written_hash, indexed_hash FROM google_docs_parts"
        ).fetchone()
        assert written == indexed == snapshot_sha256(yaml_example("\n", _SAMPLE))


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


async def test_doc_mirror_holds_legacy_repair_until_raw_target_is_proved(
    tmp_path, no_outbound_detectors
):
    docs = Docs()
    doc = await docs.create("Synthetic")
    docs.documents[doc] = "last trusted content"
    target = yaml_example("\n", _SAMPLE)
    with Store(tmp_path / "archive.sqlite") as store:
        journal = DocumentJournal(store, docs, doc)
        journal._save({"text": "last trusted content", "repair": True})
        before = journal._load()
        with pytest.raises(DocsReconciliationRequired) as refused:
            await journal.sync_mirror("safe", repair_target=lambda: target)
        assert refused.value.observation == "other_revision"
        assert journal._load() == before
        assert docs.writes == []
        docs.documents[doc] = target
        assert await journal.sync_mirror("safe", repair_target=lambda: target) == 0
        assert journal._load() == {"text": target}
        assert docs.writes == []


def test_quoted_guard_retains_nested_parent_and_exits_the_credential_scope():
    parent = 'service_password:\n  nested_api_key:\n    default: "********"\n'
    assert has_unmasked_yaml_default(parent + '  example: "synthetic phrase only"')
    assert not has_unmasked_yaml_default(parent + 'label:\n  default: "a public title"')


@pytest.mark.parametrize(
    "key", ['"api_key"', "'admin.password'", "service_api_key ", "admin.password  "]
)
async def test_credential_mapping_defaults_upload_raw(tmp_path, key, no_outbound_detectors):
    remote = Remote()
    with Store(tmp_path / "archive.sqlite") as store:
        entry = conversation()
        entry["messages"][0]["text"] = f"{key}:\n  default: '{_SAMPLE}'\n"
        cid = store.ingest(entry)
        (row,) = preview(store, cid)["segments"]
        assert not row["blocked"]
        payload = entry["messages"][0]["text"]
        assert payload.encode() in row["text"].encode()
        result = await SyncEngine(store, SegmentBuilder(store), remote, tmp_path / "out").run_once()
        assert result["completed"] == 1 and result["blocked"] == []
        assert [op[0] for op in remote.operations] == ["upload", "ready"]
        assert next(iter(remote.sources.values()))["text"].encode() == row["text"].encode()
        assert store.get_conversation(cid)["messages"][0]["text"] == payload
