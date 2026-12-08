"""PYTHONPATH=src python rust-core/tests/sync_decision_python_oracle.py"""

import asyncio
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from ai_memory import cold_archive
from ai_memory.cli import sync_archive
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.web_docs_publication import enable_web_docs

NOW = 1_000.0
CASES = (
    ("auto_disabled_local", "automatic", False, True, "unassigned", "none", "idle"),
    ("auto_unbound_local", "automatic", True, False, "unassigned", "none", "idle"),
    ("auto_due_local", "automatic", True, True, "unassigned", "none", "ran"),
    ("auto_settled", "automatic", True, True, "empty", "none", "idle"),
    ("auto_published_current", "automatic", True, True, "published", "none", "idle"),
    ("manual_published_current", "manual", False, True, "published", "none", "ran"),
    ("manual_inventory", "manual", False, True, "empty", "none", "ran"),
    ("manual_unbound", "manual", False, False, "unassigned", "none", "not_configured"),
    ("auto_retry_future", "automatic", True, True, "future_retry", "none", "idle"),
    ("manual_retry_future", "manual", False, True, "future_retry", "none", "ran"),
    ("auto_inflight", "automatic", True, True, "uncertain", "none", "ran"),
    ("auto_missing_hold", "automatic", True, True, "missing", "none", "idle"),
    ("auto_docs_maintenance", "automatic", True, True, "empty", "maintenance", "ran"),
    ("auto_docs_expired_login", "automatic", True, True, "unassigned", "auth_required", "ran"),
)


def populate(store, content):
    if content in {"unassigned", "published"}:
        store.ingest(
            {
                "platform": "codex",
                "account": "synthetic",
                "external_id": "bounded",
                "title": "Synthetic archive",
                "messages": [
                    {
                        "native_id": "user-1",
                        "sequence": 1,
                        "role": "user",
                        "kind": "text",
                        "text": "Local-only synthetic fixture.",
                    }
                ],
            }
        )
        if content == "published":
            builder = SegmentBuilder(store)
            builder.build()
            segment_id, revision = store.connection.execute(
                "SELECT id,revision FROM segments"
            ).fetchone()
            snapshot = builder.render_outbound(segment_id)
            with store.connection as db:
                store.save_outbound(segment_id, revision, snapshot)
                store.attest_source("synthetic-source", segment_id, revision)
                db.execute(
                    "INSERT INTO source_map VALUES(?,?,?)",
                    (segment_id, "synthetic-source", revision),
                )
    elif content != "empty":
        with store.connection as db:
            db.execute(
                "INSERT INTO segments(id,state,revision,created_at,content_hash) "
                "VALUES('SEG-001','sealed',1,'2026-01-01','synthetic')"
            )
            db.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt) "
                "VALUES('SEG-001',1,'synthetic',?,?)",
                ("pending" if content == "future_retry" else content,
                 NOW + 45 if content == "future_retry" else 0),
            )


class FakeAdapter:
    def __init__(self, *_):
        pass

    async def close(self):
        pass


async def generate(directory):
    records = []
    for name, mode, opt, bind, content, docs, expected in CASES:
        with Store(directory / f"{name}.sqlite") as store:
            populate(store, content)
            store.set_setting("tui_auto_sync", opt)
            if bind:
                store.set_setting("notebook_id", "synthetic-notebook")
            if docs != "none":
                enable_web_docs(store, 1)
            if docs == "maintenance":
                store.set_setting(cold_archive.ENABLED, True)
            status = store.status()
            due = store.auto_sync_due()
            # The actual manual CLI deliberately still runs inventory reconciliation before
            # deferring queued jobs. Capture the synthetic queue's real minimum separately.
            manual_due = store.connection.execute(
                "SELECT min(next_attempt) FROM sync_jobs "
                "WHERE stage NOT IN ('done','superseded','missing')"
            ).fetchone()[0]
            if status["unassigned_messages"]:
                manual_due = 0

            async def fake_run(_engine, *, docs=docs, **_options):
                failures = [{"reason": "docs_web_auth_required"}] if docs == "auth_required" else []
                return {"blocked": failures, "status": store.status()}

            with (
                patch("ai_memory.notebook.NotebookLMAdapter", FakeAdapter),
                patch("ai_memory.sync.SyncEngine._run_once_locked", fake_run),
                patch("ai_memory.cli.time.time", return_value=NOW),
            ):
                try:
                    result = await sync_archive(
                        store, automatic=mode == "automatic", docs_client=object()
                    )
                except ValueError as error:
                    if str(error) != "Set a notebook ID with init --notebook-id before syncing":
                        raise
                    result = {"automatic": "not_configured"}
            observed = result.get("automatic", "ran")
            assert observed == expected, (name, observed)
            records.append({
                "name": name,
                "mode": mode,
                "now": NOW,
                "opted_in": opt,
                "bound": bind,
                "status": status["sync_status"],
                "unassigned": status["unassigned_messages"],
                "pending_chats": status["pending_conversations"],
                "pending_jobs": status["pending_jobs"],
                "eligible_sources": status["last_verified_remote"]["eligible_sources"],
                "due": due,
                "manual_due": manual_due,
                "recovery": content if content in {"uncertain", "missing"} else "none",
                "docs": "auth_required" if any(
                    item["reason"] == "docs_web_auth_required"
                    for item in result.get("blocked", [])
                ) else "ready" if docs != "none" else "not_needed",
                "python_outcome": observed,
            })
    return records


if __name__ == "__main__":
    with TemporaryDirectory(prefix="memory-sync-decision-oracle-") as temporary:
        print(json.dumps(asyncio.run(generate(Path(temporary))), indent=2))
