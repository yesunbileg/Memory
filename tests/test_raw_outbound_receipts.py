"""Synthetic immutable publication evidence; no sync or provider calls."""

import pytest

from ai_memory import publication, revisions
from ai_memory.outbound_policy import OUTBOUND_POLICY
from ai_memory.privacy import MASKING_POLICY, snapshot_sha256
from ai_memory.store import Store


def test_raw_and_legacy_evidence_remains_distinct(tmp_path, monkeypatch):
    with Store(tmp_path / "archive") as store:
        db = store.connection
        store.set_setting("receipt_key", "12" * 32)
        legacy = b"synthetic historical masked bytes"
        raw = b"synthetic verbatim bytes"
        rows = [
            {"id": "s-old", "title": "legacy", "ready": True},
            {"id": "s-new", "title": "raw", "ready": True},
        ]
        with db:
            for index, segment in enumerate(("SEG-001", "SEG-002"), 1):
                db.execute(
                    """INSERT INTO segments(id,state,revision,created_at,content_hash)
                       VALUES(?,'sealed',1,'2026-12-05','fixture')""",
                    (segment,),
                )
                db.execute("INSERT INTO source_map VALUES(?,?,1)", (segment, rows[index - 1]["id"]))
            db.execute(
                "INSERT INTO outbound_revisions VALUES('SEG-001',1,?,?,?)",
                (MASKING_POLICY, snapshot_sha256(legacy), legacy),
            )
            assert revisions.receipt_marker(store, "SEG-001", 1, policy=MASKING_POLICY) != (
                revisions.receipt_marker(store, "SEG-001", 1)
            )
            assert revisions.save_outbound(
                store, "SEG-001", 1, legacy, policy=MASKING_POLICY
            ) == snapshot_sha256(legacy)
            with pytest.raises(revisions.OutboundSnapshotConflict):
                revisions.save_outbound(store, "SEG-001", 1, legacy)
            with pytest.raises(revisions.OutboundSnapshotConflict):
                revisions.save_outbound(store, "SEG-002", 1, raw, policy=MASKING_POLICY)
            raw_sha = revisions.save_outbound(store, "SEG-002", 1, raw)
            revisions.attest_source(store, "s-old", "SEG-001", 1)
            revisions.attest_source(store, "s-new", "SEG-002", 1)

        assert raw_sha == snapshot_sha256(raw)
        assert [tuple(row) for row in db.execute(
            "SELECT masking_policy,snapshot FROM outbound_revisions ORDER BY segment_id"
        )] == [(MASKING_POLICY, legacy), (OUTBOUND_POLICY, raw)]
        assert set(publication.allowed_sources(store)) == {"s-old", "s-new"}
        assert [tuple(row) for row in db.execute(
            "SELECT source_id,masking_policy FROM source_receipts ORDER BY segment_id"
        )] == [("s-old", MASKING_POLICY), ("s-new", OUTBOUND_POLICY)]

        monkeypatch.setattr(publication, "_plain_inventory_planner", lambda: None)
        publication.observe_inventory(store, rows[:1], reconcile_batch=True)
        assert set(publication.allowed_sources(store)) == {"s-old"}
        publication.observe_inventory(store, rows, reconcile_batch=True)
        assert set(publication.allowed_sources(store)) == {"s-old", "s-new"}

        with db:
            db.execute("UPDATE source_receipts SET masking_policy=? WHERE source_id='s-new'", (MASKING_POLICY,))
        assert set(publication.allowed_sources(store)) == {"s-old"}
