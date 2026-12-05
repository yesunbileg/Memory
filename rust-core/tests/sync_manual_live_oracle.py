"""Generate provider-free real SQLite v3 fixtures for the Rust manual reader.

Run from repository root: PYTHONPATH=src python rust-core/tests/sync_manual_live_oracle.py
"""

import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from ai_memory.publication import observe_inventory
from ai_memory.rust_sync_advisory import _project
from ai_memory.store import Store

NOW = 1000.0
NAMES = (
    "empty", "unassigned", "unbound", "covered", "missing", "restored",
    "restored_cleanup", "future_retry", "uncertain", "registered", "unknown_stage",
    "unverified_map", "stale_fallback", "docs_fallback", "cold_plan_fallback",
    "pending_ambiguous_inventory", "held_current_successor", "held_descendant",
    "held_descendant_unrelated_due", "historical_docs_hold",
    "dot_only", "dot_mixed_covered", "dot_legacy_mixed_job", "adopted_predecessor",
)


def populate(store, name):
    db = store.connection
    if name != "unbound":
        store.set_setting("notebook_id", "fixture-notebook")
    store.set_setting("import_failures", [{"reason": "synthetic"}, {"reason": "synthetic"}])
    if name in {"empty", "docs_fallback", "cold_plan_fallback"}:
        if name == "docs_fallback":
            store.set_setting("docs_web_session", 1)
        if name == "cold_plan_fallback":
            store.set_setting("cold_archive_plan", {"children": ["staged"], "parents": []})
        return

    if name.startswith("dot_"):
        with db:
            db.execute("""INSERT INTO conversations
                (id,external_id,platform,account,title,models)
                VALUES('CG-AABBCCDDEEFF0011','dot:synthetic','chatgpt','fixture','Local chat','[]')""")
            db.execute("""INSERT INTO messages
                (id,conversation_id,native_id,sequence,role,kind,text,content_hash)
                VALUES('dot-m','CG-AABBCCDDEEFF0011','dot-m',1,'user','text','fixture','fixture')""")
        if name == "dot_only":
            return

    with db:
        db.execute("""INSERT INTO conversations
            (id,external_id,platform,account,title,models)
            VALUES('CX-1122334455667788','fixture','codex','fixture','Fixture','[]')""")
        db.execute("""INSERT INTO messages
            (id,conversation_id,native_id,sequence,role,kind,text,content_hash)
            VALUES('m','CX-1122334455667788','m',1,'user','text','fixture','fixture')""")
        if name in {"unassigned", "unbound"}:
            return
        db.execute("""INSERT INTO segments(id,state,revision,created_at,content_hash)
            VALUES('SEG-001','sealed',1,'2025-01-01','fixture')""")
        db.execute("INSERT INTO segment_messages VALUES('SEG-001','m',1)")

    if name == "dot_legacy_mixed_job":
        with db:
            db.execute("INSERT INTO segment_messages VALUES('SEG-001','dot-m',2)")
            db.execute("""INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt)
                VALUES('SEG-001',1,'legacy mixed fixture','pending',0)""")
        return

    if name in {"covered", "dot_mixed_covered", "missing", "restored", "restored_cleanup", "unverified_map", "stale_fallback"}:
        store.save_outbound("SEG-001", 1, "Synthetic fixture publication")
        with db, patch("time.time", return_value=NOW):
            if name != "unverified_map":
                store.attest_source("fixture-source", "SEG-001", 1)
            db.execute("INSERT INTO source_map VALUES('SEG-001','fixture-source',1)")
            if name == "stale_fallback":
                db.execute("UPDATE segments SET revision=2")
            if name == "restored_cleanup":
                db.execute("""INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id)
                        VALUES('SEG-001',1,'fixture','cleanup','fixture-source')""")
        with patch("time.time", return_value=NOW):
            if name in {"missing", "restored", "restored_cleanup"}:
                observe_inventory(store, [])
            if name in {"restored", "restored_cleanup"}:
                observe_inventory(store, [{"id": "fixture-source", "ready": True}])
        return

    if name == "adopted_predecessor":
        store.save_outbound("SEG-001", 1, "Synthetic older snapshot")
        with db:
            db.execute("UPDATE segments SET revision=2 WHERE id='SEG-001'")
            db.execute("""INSERT INTO checkpoints VALUES('source-adoption:old', 'true')""")
            db.execute("""INSERT INTO sync_jobs
                (segment_id,revision,title,stage,next_attempt,new_source_id)
                VALUES('SEG-001',1,'known older publication','registered',1800,'old'),
                      ('SEG-001',2,'successor','pending',0,NULL)""")
        return

    if name.startswith("held_") or name == "historical_docs_hold":
        descendant = name.startswith("held_descendant")
        historical = name == "historical_docs_hold"
        with db:
            db.execute(
                "UPDATE segments SET state=?,revision=? WHERE id='SEG-001'",
                ("retired" if descendant else "sealed", 1 if descendant else 2),
            )
            if descendant:
                db.execute("""INSERT INTO segments(id,state,revision,created_at,content_hash)
                    VALUES('SEG-002','sealed',2,'2025-01-01','fixture')""")
                db.execute("INSERT INTO segment_parents VALUES('SEG-002','SEG-001')")
                db.execute("INSERT INTO segment_messages VALUES('SEG-002','m',1)")
            db.execute("""INSERT INTO sync_jobs
                (segment_id,revision,title,stage,next_attempt, failure_phase)
                VALUES('SEG-001',1,'old',?,1800,?)""",
                ("superseded" if historical else "uncertain",
                 "google_docs_cutover" if historical else None))
            db.execute("""INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt)
                VALUES(?,2,'successor','pending',0)""",
                ("SEG-002" if descendant else "SEG-001",))
            if name == "held_descendant_unrelated_due":
                db.execute("""INSERT INTO segments(id,state,revision,created_at,content_hash)
                    VALUES('SEG-003','sealed',1,'2025-01-01','fixture')""")
                db.execute("""INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt)
                    VALUES('SEG-003',1,'unrelated','pending',1001)""")
        return

    stage = {"uncertain": "uncertain", "registered": "processing",
             "unknown_stage": "foreign_state"}.get(name, "pending")
    with db:
        db.execute("""INSERT INTO sync_jobs
            (segment_id,revision,title,stage,next_attempt,new_source_id,prior_source_ids)
            VALUES('SEG-001',1,'fixture',?,?,?,?)""",
            (stage, NOW + 45 if name == "future_retry" else 0,
             "fixture-id" if name == "registered" else None,
             "[]" if name == "pending_ambiguous_inventory" else None))


def generate():
    result = {"schema": None, "cases": []}
    with TemporaryDirectory(prefix="memory-synthetic-sync-live-") as temp:
        for name in NAMES:
            with Store(Path(temp) / (name + ".sqlite")) as store:
                populate(store, name)
                rows = list(store.connection.iterdump())
                if result["schema"] is None:
                    result["schema"] = [row for row in rows if row.startswith("CREATE ")]
                inserts = [row for row in rows if row.startswith("INSERT INTO ")
                           and not row.startswith('INSERT INTO "settings" VALUES(\'receipt_key\',')]
                # This key is only an archive marker in the Rust test. No private key is preserved.
                inserts.append("INSERT INTO settings VALUES('receipt_key',json_quote(lower(hex(zeroblob(32)))));")
                case = {"name": name, "inserts": inserts}
                if name.endswith("_fallback"):
                    case["python_only"] = True
                else:
                    observed = _project(store.connection, "manual", NOW)
                    relevant = ("local_status", "unassigned_messages", "pending_conversations",
                                "pending_jobs", "eligible_sources", "import_failures",
                                "recovery", "binding", "manual_due")
                    case["expected"] = {key: observed[key] for key in relevant}
                    if name == "pending_ambiguous_inventory":
                        assert observed["recovery"] == "none"
                        # The Rust reader conservatively recognizes a persisted
                        # inventory marker; the established public planner keeps
                        # a genuinely not-sent retry under its pending projection.
                        case["expected"]["recovery"] = "in_flight"
                result["cases"].append(case)
    return result


if __name__ == "__main__":
    print(json.dumps(generate(), indent=2))
