"""Build owned, synthetic SQLite oracles for the detached Rust planner test."""

import argparse
import ast
import inspect
import json
import textwrap
from pathlib import Path

from ai_memory.cold_archive import PLAN
from ai_memory.privacy import MASKING_POLICY
from ai_memory.publication import allowed_sources
from ai_memory.store import Store
from ai_memory.web_docs_publication import DocsPublisher, enable_web_docs

MIRRORS = next(
    node.value
    for node in ast.walk(
        ast.parse(textwrap.dedent(inspect.getsource(DocsPublisher.reconcile_mirrors)))
    )
    if isinstance(node, ast.Constant)
    and isinstance(node.value, str)
    and node.value.startswith("SELECT p.*")
)


def make(out, name, changes, expected_ids):
    path = out / f"{name}.sqlite"
    with Store(path) as store:
        store.set_setting("notebook_id", "synthetic")
        enable_web_docs(store, 3)
        db = store.connection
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
                    db.execute(
                        "INSERT INTO source_receipts VALUES(?,?,1,?,'proof',0,'ready')",
                        (source, seg, MASKING_POLICY),
                    )
                    db.execute(
                        "INSERT INTO google_docs_parts VALUES(?,?,?,?,0,0,'journal','journal')",
                        (seg, part, "doc-" + source, source),
                    )
            for sql in changes:
                db.execute(sql)
        if name == "staged":
            store.set_setting(PLAN, {"children": ["SEG-A"]})
        if name == "cleanup":
            store.set_setting(PLAN, {"children": ["SEG-A"], "cleanup": True})
        traces = []
        db.set_trace_callback(traces.append)
        allowed = allowed_sources(store)
        db.set_trace_callback(None)
        attested = next(x for x in traces if x.lstrip().startswith("WITH"))
        expected = []
        for row in db.execute(MIRRORS):
            mapped = allowed.get(row["source_id"])
            if (
                mapped
                and mapped["content_hash"]
                and mapped["source_revision"] == mapped["revision"]
            ):
                expected.append(
                    [
                        row["segment_id"],
                        row["part"],
                        row["source_id"],
                        row["document_id"],
                        row["written_hash"],
                        mapped["revision"],
                    ]
                )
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
