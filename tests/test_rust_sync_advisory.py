import json
import sqlite3
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory import rust_sync_advisory
from ai_memory.archive_files import backup_archive
from ai_memory.rust_sync_advisory import SyncAdvisoryError, snapshot_facts
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine
from ai_memory.web_docs_publication import enable_web_docs

_NOW = 1_780_000_000
_PRIVATE = "synthetic-private-field-fixture"


def _backup(store, target):
    backup_archive(store, target)
    return target


def _job(store, stage, *, at=0):
    builder = SegmentBuilder(store)
    builder.build()
    segment_id, rev = store.connection.execute(
        "SELECT id,revision FROM segments ORDER BY id DESC LIMIT 1"
    ).fetchone()
    snapshot = builder.render_outbound(segment_id)
    sha = store.save_outbound(segment_id, rev, snapshot)
    filename = f"{segment_id}-r{rev}-{sha[:16]}.md"
    with store.connection as db:
        db.execute(
            "INSERT INTO sync_jobs(segment_id,revision,title,stage,next_attempt) VALUES(?,?,?,?,?)",
            (segment_id, rev, filename, stage, at),
        )


def _assert_matches_oracle(store, facts):
    status = store.status()
    assert facts["local_status"] == status["sync_status"]
    assert facts["auto_due"] == store.auto_sync_due()
    for key in {"pending_conversations", "pending_jobs", "unassigned_messages"}:
        assert facts[key] == status[key]
    assert facts["eligible_sources"] == status["last_verified_remote"]["eligible_sources"]


def test_unassigned_counts_bound_and_unknown_provenance_without_providers(tmp_path, monkeypatch):
    db = tmp_path / "archive.sqlite"
    snapshot = tmp_path / "backup.sqlite"
    with Store(db) as store:
        store.set_setting("notebook_id", _PRIVATE)
        store.set_setting("storage_path", f"/{_PRIVATE}")
        store.set_setting("tui_auto_sync", True)
        store.set_setting("notebook_identity", {"id": _PRIVATE, "can_write": True})
        store.set_setting("sync_preflight_errors", [{"reason": "auth_required"}])
        store.set_setting("import_failures", [{"name": _PRIVATE}])
        store.ingest(conversation())
        _backup(store, snapshot)

        def forbidden(*args, **kwargs):
            pytest.fail("projection constructed a Store or tried to contact a provider")

        monkeypatch.setattr(Store, "__init__", forbidden)
        monkeypatch.setattr("socket.create_connection", forbidden)
        before = {p.name: p.read_bytes() for p in (snapshot,)}
        facts = snapshot_facts(snapshot, "automatic", now=_NOW)
        _assert_matches_oracle(store, facts)
        assert facts["binding"] == "bound" and facts["opted_in"] is True
        assert facts["manual_due"] == facts["auto_due"] == 0
        assert facts["notebook_access"] == "unknown"
        assert facts["docs_access"] == "not_needed"
        assert facts["import_failures"] == 1
        assert _PRIVATE not in json.dumps(facts)
        assert before == {p.name: p.read_bytes() for p in (snapshot,)}
        assert not list(tmp_path.glob("backup.sqlite-*"))
        assert not Path(f"{snapshot}.sync.lock").exists()


@pytest.mark.parametrize(
    ("state", "signed_in_docs", "extra", "manual_due", "recovery"),
    [
        ("pending", False, False, _NOW + 120, "none"),
        ("blocked", False, False, _NOW + 120, "none"),
        ("uncertain", False, False, _NOW + 120, "in_flight"),
        ("missing", False, False, None, "missing_only"),
        ("missing", False, True, 0, "none"),
        ("pending", True, False, _NOW + 120, "none"),
    ],
)
def test_held_and_retryable_work_matches_production_queue(
    tmp_path,
    state,
    signed_in_docs,
    extra,
    manual_due,
    recovery,
):
    db = tmp_path / "archive.sqlite"
    snapshot = tmp_path / "backup.sqlite"
    with Store(db) as store:
        store.set_setting("notebook_id", "synthetic")
        store.set_setting("tui_auto_sync", False)
        store.ingest(conversation())
        if signed_in_docs:
            enable_web_docs(store, "background")
        _job(store, state, at=_NOW + 120)
        if extra:
            other = conversation()
            other["external_id"] = "new"
            store.ingest(other)
        _backup(store, snapshot)
        facts = snapshot_facts(snapshot, "manual", now=_NOW)
        _assert_matches_oracle(store, facts)
        assert facts["manual_due"] == manual_due
        assert facts["recovery"] == recovery
        assert facts["docs_access"] == ("unknown" if signed_in_docs else "not_needed")


@pytest.mark.parametrize("bad", ["live", "missing", "unsupported", "invalid", "symlink"])
def test_rejects_unqualified_storage_without_creating_or_migrating(tmp_path, bad):
    db = tmp_path / "archive.sqlite"
    selected = tmp_path / "backup.sqlite"
    with Store(db) as store:
        if bad == "live":
            selected = db
        elif bad == "symlink":
            target = _backup(store, tmp_path / "extra.sqlite")
            selected.symlink_to(target)
        elif bad in {"unsupported", "invalid"}:
            _backup(store, selected)
            with sqlite3.connect(selected) as conn:
                if bad == "unsupported":
                    conn.execute("PRAGMA user_version=2")
                else:
                    conn.execute("DROP TABLE sync_jobs")
        with pytest.raises(SyncAdvisoryError) as exc:
            snapshot_facts(selected, "manual", now=_NOW)
        expected = {
            "live": "snapshot_required",
            "missing": "archive_unavailable",
            "unsupported": "unsupported_schema",
            "invalid": "not_memory_archive",
            "symlink": "archive_unavailable",
        }
        assert exc.value.code == expected[bad]
        if bad == "missing":
            assert not selected.exists()


def test_snapshot_change_is_not_reported_as_stable_facts(tmp_path, monkeypatch):
    db = tmp_path / "archive.sqlite"
    snapshot = tmp_path / "backup.sqlite"
    with Store(db) as store:
        _backup(store, snapshot)
    project = rust_sync_advisory._project

    def mark_changed(conn, mode, now):
        facts = project(conn, mode, now)
        snapshot.chmod(0o400)
        return facts

    monkeypatch.setattr(rust_sync_advisory, "_project", mark_changed)
    with pytest.raises(SyncAdvisoryError) as exc:
        snapshot_facts(snapshot, "manual", now=_NOW)
    assert exc.value.code == "snapshot_changed"


def test_attested_source_is_local_evidence_not_provider_permission(tmp_path):
    db = tmp_path / "archive.sqlite"
    snapshot = tmp_path / "backup.sqlite"
    with Store(db) as store:
        store.set_setting("notebook_id", _PRIVATE)
        store.set_setting("tui_auto_sync", True)
        enable_web_docs(store, "background")
        store.ingest(conversation())
        builder = SegmentBuilder(store)
        builder.build()
        sid, rev = store.connection.execute("SELECT id,revision FROM segments").fetchone()
        raw = builder.render_outbound(sid)
        with store.connection as conn:
            store.save_outbound(sid, rev, raw)
            store.attest_source(_PRIVATE, sid, rev)
            conn.execute("INSERT INTO source_map VALUES(?,?,?)", (sid, _PRIVATE, rev))
        _backup(store, snapshot)
        facts = snapshot_facts(snapshot, "automatic", now=_NOW)
        _assert_matches_oracle(store, facts)
        assert facts["eligible_sources"] == 1 and facts["local_status"] == "up_to_date"
        assert facts["notebook_access"] == facts["docs_access"] == "unknown"
        assert _PRIVATE not in json.dumps(facts)

        with store.connection as conn:
            conn.execute(
                "INSERT INTO google_docs_publications(segment_id,updating) VALUES(?,1)", (sid,)
            )
        next_snapshot = _backup(store, tmp_path / "docs-backup.sqlite")
        recovered = snapshot_facts(next_snapshot, "manual", now=_NOW)
        assert recovered["recovery"] == "in_flight"
        assert recovered["local_status"] == "pending"
        assert recovered["eligible_sources"] == 1


@pytest.mark.parametrize("automatic", [False, True])
@pytest.mark.parametrize("held", [False, True])
def test_old_mapping_without_masking_receipt_needs_sync_now(tmp_path, automatic, held):
    with Store(tmp_path / "archive.sqlite") as store:
        store.set_setting("notebook_id", "synthetic")
        store.set_setting("tui_auto_sync", automatic)
        store.ingest(conversation())
        SegmentBuilder(store).build()
        sid, revision = store.connection.execute("SELECT id,revision FROM segments").fetchone()
        # Legacy mapping predates attestation and must not be reported as a no-op
        # or as unknown-deadline work: enqueue replaces it at the next run.
        with store.connection as db:
            db.execute("INSERT INTO source_map VALUES(?,?,?)", (sid, _PRIVATE, revision))
            if held:
                db.execute(
                    "INSERT INTO sync_jobs(segment_id,revision,title,stage) VALUES(?,?,?,'missing')",
                    (sid, revision, "synthetic-held"),
                )
        snapshot = _backup(store, tmp_path / "backup.sqlite")
        facts = snapshot_facts(snapshot, "manual", now=_NOW)
        _assert_matches_oracle(store, facts)
        assert facts["local_status"] == "pending"
        assert facts["manual_due"] == (None if held else 0)
        assert facts["auto_due"] == (0 if automatic and not held else None)
        assert facts["recovery"] == ("missing_only" if held else "none")
        assert facts["eligible_sources"] == 0
        assert facts["notebook_access"] == "unknown"

        # Exercise the real local queue insertion without a provider.
        SyncEngine(store, SegmentBuilder(store), None, tmp_path / "sync")._enqueue()
        actual_rev = store.connection.execute("SELECT revision FROM segments").fetchone()[0]
        assert actual_rev == (revision if held else revision + 1)
        stage = store.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0]
        assert stage == ("missing" if held else "pending")
