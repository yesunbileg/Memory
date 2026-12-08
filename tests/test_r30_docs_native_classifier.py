"""Installed R30 Docs mirror classifier against offline inventory and a synthetic Doc."""

import json
import os

import pytest
from test_docs_mirror_journal import Mirror

from ai_memory import rust_docs_mirror_plan as native
from ai_memory.privacy import snapshot_sha256
from ai_memory.store import Store
from ai_memory.web_docs_journal import INDEX_RECEIPT_PREFIX, DocumentJournal
from ai_memory.web_docs_publication import DocsPublisher, enable_web_docs
from ai_memory.web_docs_transport import DocsWebError

SEGMENT = "SEG-001"
DOCUMENT = "offline-drive-document"
SOURCE = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
TEXT = "Монгол 🧭\nSynthetic approved document\n"
HASH = snapshot_sha256(TEXT)
PREFIX = f"{INDEX_RECEIPT_PREFIX}{HASH[:24]}\n"
MODEL = PREFIX + TEXT
PENDING_TEXT = "synthetic retained target 🦦\n"
PENDING_ID = "synthetic-retained-packet-id"


class ReadOnlyMirror(Mirror):
    def __init__(self, text):
        super().__init__(text)
        self.reads = []

    async def call(self, action, *, id, known=None):
        assert id == DOCUMENT and action in {"inspect", "check"}
        self.reads.append(action)
        return await super().call(action, id=id, known=known)

    async def write(self, *args, **kwargs):
        pytest.fail("Docs mirror classifier or retained recovery attempted a write")


@pytest.fixture
def launches(monkeypatch):
    helper = native.bundled_helper("memory-rust-cli")
    if helper is None:
        if os.environ.get("AI_MEMORY_REQUIRE_R30_DOCS_NATIVE") == "1":
            pytest.fail("installed memory-rust-cli missing")
        pytest.skip("requires the installed native wheel")
    with helper.open("rb") as stream:
        assert stream.read(4) == b"\x7fELF"
    original = native._run_local_rust
    calls = []

    def dispatch(argv, **kwargs):
        assert argv == [str(helper), "--classify-docs-mirror"]
        request = kwargs["request"]
        assert PENDING_ID.encode() not in request
        assert PENDING_TEXT.encode() not in request
        response = original(argv, **kwargs)
        calls.append((json.loads(request), response))
        return response

    monkeypatch.setattr(native, "_run_local_rust", dispatch)
    return calls


def seed(store):
    store.set_setting("notebook_id", "offline-fixture")
    enable_web_docs(store, 8)
    db = store.connection
    with db:
        db.execute(
            "INSERT INTO segments(id,state,revision,created_at,content_hash)"
            " VALUES(?,'sealed',1,'2026-12-07',?)",
            (SEGMENT, HASH),
        )
        store.save_outbound(SEGMENT, 1, TEXT)
        store.attest_source(SOURCE, SEGMENT, 1)
        db.execute("INSERT INTO source_map VALUES(?,?,1)", (SEGMENT, SOURCE))
        db.execute(
            "INSERT INTO google_docs_parts(segment_id,part,document_id,source_id,"
            "written_hash,indexed_hash) VALUES(?,0,?,?,?,?)",
            (SEGMENT, DOCUMENT, SOURCE, HASH, HASH),
        )
        db.execute(
            "INSERT INTO google_docs_publications(segment_id,ready_revision,part_count)"
            " VALUES(?,1,1)",
            (SEGMENT,),
        )


def local_state(store):
    return tuple(
        tuple(tuple(row) for row in store.connection.execute(f"SELECT * FROM {table} ORDER BY 1"))
        for table in ("segments", "google_docs_parts", "google_docs_publications", "checkpoints")
    )


def test_installed_bridge_checks_exact_drive_identity_and_utf8_receipt(launches):
    row = {"source_id": SOURCE, "document_id": DOCUMENT, "segment_id": SEGMENT}
    mapping = {
        "source_id": SOURCE,
        "segment_id": SEGMENT,
        "content_hash": HASH,
        "source_revision": 1,
        "revision": 1,
    }
    for document, expected in [(DOCUMENT, "eligible"), ("different-document", "skip")]:
        assert (
            native.classify_source(row, mapping, {SOURCE: {"drive_document_id": document}})
            == expected
        )
    for model, expected in [
        (MODEL, "candidate"),
        (MODEL + "wrong payload", "blocked"),
        (MODEL.replace(HASH[:24], "0" * 24, 1), "blocked"),
    ]:
        assert native.classify_committed_journal(model, PREFIX, HASH) == expected
    assert launches == [
        (
            {
                "version": 1,
                "operation": "source",
                "segment_id": SEGMENT,
                "mapped_segment": SEGMENT,
                "content_hash": HASH,
                "source_revision": 1,
                "revision": 1,
                "document_id": DOCUMENT,
                "remote_document_id": document,
            },
            reply,
        )
        for document, reply in [(DOCUMENT, b"eligible\n"), ("different-document", b"skip\n")]
    ] + [
        (
            {
                "version": 1,
                "operation": "journal",
                "text": model,
                "prefix": PREFIX,
                "written_hash": HASH,
            },
            reply,
        )
        for model, reply in [
            (MODEL, b"candidate\n"),
            (MODEL + "wrong payload", b"blocked\n"),
            (MODEL.replace(HASH[:24], "0" * 24, 1), b"blocked\n"),
        ]
    ]


@pytest.mark.parametrize(
    "case", ["eligible", "identity", "hash", "prefix", "pending", "repair_pending"]
)
async def test_ordinary_docs_publisher_dispatches_admitted_rust_proofs(tmp_path, launches, case):
    archive = tmp_path / "synthetic.sqlite"
    remote = ReadOnlyMirror(MODEL)
    inventory = {
        SOURCE: {"drive_document_id": "different-document" if case == "identity" else DOCUMENT}
    }
    record = {"text": MODEL}
    if case == "hash":
        record["text"] += "wrong payload"
    elif case == "prefix":
        record["text"] = MODEL.replace(HASH[:24], "0" * 24, 1)
    elif case == "pending":
        record["pending"] = {"id": PENDING_ID, "text": PENDING_TEXT}
    elif case == "repair_pending":
        record.update(
            repair=True,
            repair_pending={
                "before": snapshot_sha256(MODEL),
                "after": snapshot_sha256(PENDING_TEXT),
            },
        )

    with Store(archive) as store:
        seed(store)
        DocumentJournal(store, remote, DOCUMENT)._save(record)

    with Store(archive, existing=True) as store:
        prior = local_state(store)
        publisher = DocsPublisher(store, None, remote, None)
        blocked = await publisher.reconcile_mirrors(inventory)
        assert blocked == (
            []
            if case in {"eligible", "identity"}
            else [{"reason": "docs_web_uncertain", "document_segment": SEGMENT}]
        )
        assert remote.reads == (["inspect"] if case == "eligible" else [])
        replies = {
            "eligible": [("source", b"eligible\n"), ("journal", b"candidate\n")],
            "identity": [("source", b"skip\n")],
            "hash": [("source", b"eligible\n"), ("journal", b"blocked\n")],
            "prefix": [("source", b"eligible\n"), ("journal", b"blocked\n")],
            "pending": [("source", b"eligible\n")],
            "repair_pending": [("source", b"eligible\n")],
        }
        assert [(packet["operation"], reply) for packet, reply in launches] == replies[case]
        assert local_state(store) == prior
        if case in {"pending", "repair_pending"}:
            # Restart with the retained record and an editor still at the prior hash.
            # Manual recovery is read-only here and must not hand the packet to Rust.
            journal = DocumentJournal(store, remote, DOCUMENT)
            with pytest.raises(DocsWebError) as caught:
                await journal.sync_mirror(PENDING_TEXT)
            assert caught.value.code == "docs_web_reconciliation_required"
            assert caught.value.observation == "prior_revision"
            assert remote.reads == ["check"]
            assert journal._load() == record
            assert local_state(store) == prior
            assert len(launches) == 1


@pytest.mark.parametrize("changed_evidence", [None, "receipt", "journal"])
async def test_ordinary_docs_drift_rechecks_fresh_local_evidence(
    tmp_path, launches, changed_evidence
):
    archive = tmp_path / "synthetic-drift.sqlite"

    class Drift(ReadOnlyMirror):
        async def call(self, action, *, id, known=None):
            result = await super().call(action, id=id, known=known)
            if changed_evidence:
                with Store(archive, existing=True) as writer:
                    if changed_evidence == "receipt":
                        other = DocsPublisher(writer, None, self, None)
                        with writer.connection:
                            other._write_receipt_state(DOCUMENT, {"nonce": "rebound"})
                    else:
                        DocumentJournal(writer, self, DOCUMENT)._save(
                            {"text": MODEL, "pending": {"id": PENDING_ID, "text": PENDING_TEXT}}
                        )
            return result

    remote = Drift("synthetic remote edit\n")
    with Store(archive) as store:
        seed(store)
        DocumentJournal(store, remote, DOCUMENT)._save({"text": MODEL})
        publisher = DocsPublisher(store, None, remote, None)
        blocked = await publisher.reconcile_mirrors({SOURCE: {"drive_document_id": DOCUMENT}})
        assert [row[0] for row in store.connection.execute("SELECT revision FROM segments")] == [
            1 if changed_evidence else 2
        ]
        assert store.connection.execute(
            "SELECT indexed_hash FROM google_docs_parts"
        ).fetchone()[0] == (HASH if changed_evidence else None)
        assert store.connection.execute(
            "SELECT updating FROM google_docs_publications"
        ).fetchone()[0] == (0 if changed_evidence else 1)
        assert blocked == (
            [{"reason": "docs_web_uncertain", "document_segment": SEGMENT}] if changed_evidence
            else []
        )
        assert remote.reads == ["inspect"]
        # No child is started under the write transaction, and no retained
        # local evidence is sent back to the helper.
        assert [(packet["operation"], reply) for packet, reply in launches] == [
            ("source", b"eligible\n"),
            ("journal", b"candidate\n"),
        ]


@pytest.mark.parametrize("operation", ["source", "journal"])
async def test_installed_classifier_failure_holds_without_provider_or_local_effects(
    tmp_path, launches, monkeypatch, operation,
):
    remote = ReadOnlyMirror("synthetic remote edit\n")
    actual = native._run_local_rust

    def fail_reply(argv, **kwargs):
        if json.loads(kwargs["request"])["operation"] == operation:
            return b"invalid response\n"
        return actual(argv, **kwargs)

    monkeypatch.setattr(native, "_run_local_rust", fail_reply)
    with Store(tmp_path / "failure.sqlite") as store:
        seed(store)
        DocumentJournal(store, remote, DOCUMENT)._save({"text": MODEL})
        prior = local_state(store)
        publisher = DocsPublisher(store, None, remote, None)
        assert await publisher.reconcile_mirrors({SOURCE: {"drive_document_id": DOCUMENT}}) == [
            {"reason": "docs_web_uncertain", "document_segment": SEGMENT}
        ]
        assert remote.reads == []
        assert local_state(store) == prior
