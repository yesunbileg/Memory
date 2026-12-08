"""Build owned, synthetic SQLite oracles for the detached Rust planner test."""

import argparse
import json
from pathlib import Path
from types import SimpleNamespace

from ai_memory.cold_archive import PLAN
from ai_memory.privacy import MASKING_POLICY, snapshot_sha256
from ai_memory.publication import allowed_sources
from ai_memory.store import Store
from ai_memory.web_docs_journal import INDEX_RECEIPT_PREFIX, DocumentJournal
from ai_memory.web_docs_publication import DocsPublisher, enable_web_docs


class AttestationQuery:
    """Capture the actual bound production query by its result shape, not its SQL text."""

    fields = {"source_id", "segment_id", "source_revision", "revision", "content_hash"}

    def __init__(self, db):
        self.db = db
        self.statements = []

    def execute(self, sql, params=()):
        traced = []
        self.db.set_trace_callback(traced.append)
        try:
            result = self.db.execute(sql, params)
        finally:
            self.db.set_trace_callback(None)
        if self.fields <= {column[0] for column in result.description or ()}:
            assert len(traced) == 1, ("expected exactly one attestation statement", traced)
            self.statements.extend(traced)
        return result


def make(out, name, changes, expected_ids):
    path = out / f"{name}.sqlite"
    with Store(path) as store:
        store.set_setting("notebook_id", "synthetic")
        enable_web_docs(store, 3)
        db = store.connection
        inventory = {}
        with db:
            for seg, count in [("SEG-A", 2), ("SEG-B", 1)]:
                db.execute(
                    "INSERT INTO segments(id,state,revision,created_at,content_hash) VALUES(?,'sealed',1,'fixture','content')",
                    (seg,),
                )
                db.execute("INSERT INTO source_map VALUES(?,?,1)", (seg, f"{seg}-0"))
                db.execute(
                    "INSERT INTO outbound_revisions VALUES(?,1,?,'proof',X'')",
                    (seg, MASKING_POLICY),
                )
                db.execute("INSERT INTO google_docs_publications VALUES(?,1,0,?)", (seg, count))
                for part in range(count):
                    source = f"{seg}-{part}"
                    document = f"doc-{source}"
                    body = f"owned synthetic body for {source}"
                    checksum = snapshot_sha256(body)
                    inventory[source] = {"drive_document_id": document}
                    db.execute(
                        "INSERT INTO source_receipts VALUES(?,?,1,?,'proof',0,'ready')",
                        (source, seg, MASKING_POLICY),
                    )
                    db.execute(
                        "INSERT INTO google_docs_parts VALUES(?,?,?,?,0,0,?,?)",
                        (seg, part, document, source, checksum, checksum),
                    )
            for sql in changes:
                db.execute(sql)
        publisher = DocsPublisher(store, None, None, None)
        for source, item in inventory.items():
            document = item["drive_document_id"]
            body = f"owned synthetic body for {source}"
            receipt = publisher._receipt(document, snapshot_sha256(body))
            DocumentJournal(store, None, document)._save(
                {"text": f"{INDEX_RECEIPT_PREFIX}{receipt}\n{body}"}
            )
        if name == "staged":
            store.set_setting(PLAN, {"children": ["SEG-A"]})
        if name == "cleanup":
            store.set_setting(PLAN, {"children": ["SEG-A"], "cleanup": True})
        capture = AttestationQuery(db)
        allowed = allowed_sources(
            SimpleNamespace(connection=capture, get_setting=store.get_setting)
        )
        [attested] = capture.statements
        if name == "foreign_segment":
            # Purely synthetic inventory can agree on the document even though
            # the allowed source attests a different segment. Only exact
            # segment ownership prevents that row from becoming a candidate.
            assert allowed["SEG-B-0"]["segment_id"] == "SEG-B"
            inventory["SEG-B-0"] = {"drive_document_id": "doc-SEG-A-0"}
        blocked = []
        expected = [
            [
                row["segment_id"],
                row["part"],
                row["source_id"],
                row["document_id"],
                row["written_hash"],
                mapping["revision"],
            ]
            for row, mapping, _, _ in publisher._reconciliation_candidates(
                publisher._stable_mirror_parts(), allowed, inventory, blocked
            )
        ]
        assert not blocked, (name, blocked)
        assert [row[2] for row in expected] == expected_ids, (name, expected)
    return {"name": name, "attested": attested, "expected": expected}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path, help="existing private empty fixture directory")
    out = parser.parse_args().out
    if not out.is_dir() or any(out.iterdir()):
        parser.error("fixture directory must already exist and be empty")
    all_ids = ["SEG-A-0", "SEG-A-1", "SEG-B-0"]
    b = ["SEG-B-0"]
    cases = [
        make(out, "ordered", [], all_ids),
        make(out, "empty", ["UPDATE google_docs_publications SET updating=1"], []),
        make(
            out,
            "hash_disagreement",
            ["UPDATE google_docs_parts SET indexed_hash='different' WHERE source_id='SEG-A-1'"],
            ["SEG-A-0", "SEG-B-0"],
        ),
        make(
            out,
            "foreign_segment",
            [
                "INSERT INTO source_receipts SELECT 'SEG-B-replacement',segment_id,revision,"
                "masking_policy,sha256,verified_at,remote_state FROM source_receipts "
                "WHERE source_id='SEG-B-0'",
                "UPDATE google_docs_parts SET source_id='SEG-B-replacement' WHERE segment_id='SEG-B'",
                "UPDATE google_docs_parts SET source_id='SEG-B-0' WHERE source_id='SEG-A-0'",
            ],
            [],
        ),
        make(out, "no_content", ["UPDATE segments SET content_hash='' WHERE id='SEG-A'"], b),
        make(out, "staged", [], b),
        make(out, "cleanup", [], all_ids),
        make(out, "stale", ["UPDATE segments SET revision=2 WHERE id='SEG-A'"], b),
        make(
            out,
            "missing",
            [
                "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES('SEG-A',1,'fixture','missing')"
            ],
            b,
        ),
        make(
            out,
            "uncertain",
            [
                "INSERT INTO sync_jobs(segment_id,revision,title,stage,error) VALUES('SEG-A',1,'fixture','blocked','docs_web_reconciliation_required')"
            ],
            b,
        ),
        make(
            out,
            "unready",
            ["UPDATE source_receipts SET remote_state='unready' WHERE source_id='SEG-A-1'"],
            b,
        ),
        make(
            out,
            "unattested",
            ["UPDATE outbound_revisions SET sha256='other' WHERE segment_id='SEG-A'"],
            b,
        ),
    ]
    (out / "oracle.json").write_text(json.dumps(cases), encoding="utf-8")


if __name__ == "__main__":
    main()
