"""Synthetic provider-free migration planner checks."""

import hashlib
import sqlite3
from contextlib import closing

import pytest
from test_store import conversation

from ai_memory.mask_policy_migration import plan_v4
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SyncEngine


@pytest.fixture
def candidate(tmp_path):
    with Store(tmp_path / "archive.sqlite") as store:
        store.ingest(conversation())
        builder = SegmentBuilder(store)
        builder.build()
        SyncEngine(store, builder, None, tmp_path / "sync")._enqueue()
        # This planner examines historical policy-3 evidence only. Construct a
        # synthetic pre-upgrade archive, not a new policy-3 publication approval.
        from ai_memory.outbound_policy import OUTBOUND_POLICY
        from ai_memory.revisions import receipt_marker

        assert OUTBOUND_POLICY == 4
        with store.connection as db:
            segment, revision, policy, raw = db.execute(
                "SELECT segment_id,revision,masking_policy,snapshot FROM outbound_revisions"
            ).fetchone()
            assert policy == OUTBOUND_POLICY
            current = receipt_marker(store, segment, revision, policy=OUTBOUND_POLICY)
            historical = receipt_marker(store, segment, revision, policy=3)
            snapshot = raw.replace(b"\nmasking_policy: 4\n", b"\nmasking_policy: 3\n", 1)
            snapshot = snapshot.replace(current.encode(), historical.encode(), 1)
            assert snapshot != raw and historical.encode() in snapshot
            sha = hashlib.sha256(snapshot).hexdigest()
            db.execute(
                "UPDATE outbound_revisions SET masking_policy=3,sha256=?,snapshot=?",
                (sha, snapshot),
            )
            db.execute("UPDATE sync_jobs SET title=?", (f"{segment}-r{revision}-{sha[:16]}.md",))
        yield store


def preview(store, tmp_path):
    file = tmp_path / "preview.sqlite"
    # Raw SQLite copy intentionally allows synthetic malformed evidence to reach this unit.
    with closing(sqlite3.connect(file)) as copy:
        store.connection.backup(copy)
        copy.execute("PRAGMA journal_mode=DELETE")
    before = file.read_bytes()
    with closing(sqlite3.connect(file.as_uri() + "?mode=ro", uri=True)) as conn:
        conn.execute("PRAGMA query_only=ON")
        conn.execute("BEGIN")
        plan = plan_v4(conn)
        assert conn.in_transaction
    assert file.read_bytes() == before
    assert not list(tmp_path.glob("preview.sqlite-*"))
    return plan


def test_candidate_is_proven_only_locally(candidate, tmp_path):
    result = preview(candidate, tmp_path)
    assert result.eligible and result.candidates == 1 and not result.holds
    assert candidate.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "pending"


@pytest.mark.parametrize(
    "mutation",
    [
        "UPDATE sync_jobs SET stage='uploading'",
        "UPDATE sync_jobs SET stage='uncertain'",
        "UPDATE sync_jobs SET stage='registered',new_source_id='synthetic'",
        "UPDATE sync_jobs SET stage='processing'",
        "UPDATE sync_jobs SET stage='ready'",
        "UPDATE sync_jobs SET stage='cleanup'",
        "UPDATE sync_jobs SET stage='missing'",
        "UPDATE sync_jobs SET stage='unknown'",
        "UPDATE sync_jobs SET prior_source_ids='[]'",
        "UPDATE sync_jobs SET prior_source_ids='junk'",
        "UPDATE sync_jobs SET new_source_id='synthetic'",
        "UPDATE sync_jobs SET failure_phase='upload'",
        """UPDATE sync_jobs SET old_source_ids='["synthetic"]'""",
        "UPDATE outbound_revisions SET sha256='bad'",
        "UPDATE sync_jobs SET attempts=1",
        "UPDATE segments SET revision=revision+1",
        "UPDATE sync_jobs SET title='not-validated.md'",
        """INSERT INTO checkpoints VALUES('markdown-upload-name:1','"synthetic.md"')""",
        """INSERT INTO checkpoints VALUES('docs-web:synthetic','{}')""",
        """INSERT INTO settings VALUES('cold_archive_plan','{}')""",
        "CREATE TABLE google_docs_parts (dummy)",
    ],
)
def test_ambiguous_or_unqualified_archive_never_authorizes_migration(candidate, tmp_path, mutation):
    with candidate.connection:
        candidate.connection.execute(mutation)
    result = preview(candidate, tmp_path)
    assert not result.eligible and result.holds
    assert result.candidates == 0


def test_refuses_to_borrow_write_capable_connection(candidate):
    with candidate.read_snapshot():
        result = plan_v4(candidate.connection)
        assert not result.eligible and result.holds == ("read_snapshot_required",)


def test_rechecks_owner_marker_even_for_internally_matching_digest(candidate, tmp_path):
    with candidate.connection as db:
        segment, revision, blob = db.execute(
            "SELECT segment_id,revision,snapshot FROM outbound_revisions"
        ).fetchone()
        blob = blob.replace(b"archive_receipt:", b"other_receipt:  ", 1)
        sha = hashlib.sha256(blob).hexdigest()
        db.execute("UPDATE outbound_revisions SET snapshot=?,sha256=?", (blob, sha))
        db.execute("UPDATE sync_jobs SET title=?", (f"{segment}-r{revision}-{sha[:16]}.md",))
    result = preview(candidate, tmp_path)
    assert result.holds == ("missing_v3_provenance",)


def test_mapped_archive_is_held_without_changing_source_evidence(candidate, tmp_path):
    with candidate.connection as db:
        db.execute("INSERT INTO source_map SELECT id,'synthetic',revision FROM segments")
    result = preview(candidate, tmp_path)
    assert result.holds == ("mapped_sources_require_review",)


def test_prior_empty_inventory_is_distinct_from_initial_null(candidate, tmp_path):
    with candidate.connection:
        candidate.connection.execute("UPDATE sync_jobs SET stage='blocked',prior_source_ids='[]'")
    result = preview(candidate, tmp_path)
    assert result.holds == ("not_proven_never_entered_upload",)


def test_completed_rows_are_history_not_migration_candidates(candidate, tmp_path):
    with candidate.connection:
        candidate.connection.execute("UPDATE sync_jobs SET stage='superseded'")
    result = preview(candidate, tmp_path)
    assert result.eligible and result.candidates == 0


def test_real_cli_uses_only_explicit_private_copy(candidate, tmp_path, capsys, monkeypatch):
    import json

    from ai_memory.archive_files import backup_archive
    from ai_memory.cli import main

    snapshot = tmp_path / "explicit-copy.sqlite"
    ignored = tmp_path / "do-not-open.sqlite"
    backup_archive(candidate, snapshot)
    before = snapshot.read_bytes()

    def forbidden(*_args, **_kwargs):
        pytest.fail("CLI opened live Store or attempted network")

    monkeypatch.setattr(Store, "__init__", forbidden)
    monkeypatch.setattr("socket.create_connection", forbidden)
    assert main(["--db", str(ignored), "masking-migration-plan", "--snapshot", str(snapshot)]) == 0
    result = json.loads(capsys.readouterr().out)
    assert result == {
        "scope": "local_snapshot_only",
        "applied": False,
        "remote_verified": False,
        "candidate_jobs": 1,
        "blocked": [],
    }
    assert snapshot.read_bytes() == before and not ignored.exists()
    assert not list(tmp_path.glob("explicit-copy.sqlite-*"))


@pytest.mark.parametrize(
    ("kind", "code"),
    [
        ("live", "snapshot_required"),
        ("sidecar", "snapshot_required"),
        ("writer_lock", "snapshot_required"),
        ("symlink", "archive_unavailable"),
        ("public", "snapshot_not_private"),
        ("hardlink", "snapshot_not_private"),
        ("held_descriptor", "snapshot_busy"),
        ("oversized", "preview_limit"),
        ("changed", "snapshot_changed"),
    ],
)
def test_cli_rejects_unsafe_path_without_echo(candidate, tmp_path, capsys, monkeypatch, kind, code):
    import fcntl
    import json
    import os
    from contextlib import ExitStack

    from ai_memory import _native_helpers, mask_policy_migration as planner
    from ai_memory.archive_files import backup_archive
    from ai_memory.cli import main

    # These two injections mutate Python-only hooks. Other cases exercise
    # the normal installed route and its archive admission.
    if kind in {"oversized", "changed"}:
        monkeypatch.setattr(_native_helpers, "bundled_helper", lambda _: None)
    marker = "synthetic-private-path"
    path = tmp_path / (marker + ".sqlite")
    with ExitStack() as stack:
        if kind == "live":
            path = candidate.path
        elif kind in ("hardlink", "symlink"):
            target = tmp_path / "copy.sqlite"
            backup_archive(candidate, target)
            if kind == "hardlink":
                os.link(target, path)
            else:
                path.symlink_to(target)
        else:
            backup_archive(candidate, path)
            if kind == "sidecar":
                path.with_name(path.name + "-journal").touch()
            if kind == "writer_lock":
                path.with_name(path.name + ".sync.lock").touch()
            if kind == "public":
                path.chmod(0o644)
            if kind == "held_descriptor":
                handle = stack.enter_context(path.open("rb"))
                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            if kind == "oversized":
                monkeypatch.setattr(planner, "_MAX_SNAPSHOT", 1)
            if kind == "changed":
                original = planner.plan_v4

                def replace(conn):
                    copy = tmp_path / "replacement.sqlite"
                    backup_archive(candidate, copy)
                    copy.replace(path)
                    return original(conn)

                monkeypatch.setattr(planner, "plan_v4", replace)
        assert main(["masking-migration-plan", "--snapshot", str(path)]) == 1
    output = capsys.readouterr()
    assert marker not in output.out + output.err
    result = json.loads(output.out)
    assert result["blocked"] == [code] and result["candidate_jobs"] == 0
    assert result["applied"] is False and result["remote_verified"] is False


def test_cli_requires_explicit_copy_even_when_global_db_is_set(tmp_path, capsys):
    from ai_memory.cli import main

    ignored = tmp_path / "synthetic-private-path.sqlite"
    with pytest.raises(SystemExit, match="2"):
        main(["--db", str(ignored), "masking-migration-plan"])
    assert not ignored.exists() and str(ignored) not in capsys.readouterr().err


@pytest.mark.parametrize(
    "sql",
    [
        "INSERT INTO registered_sources VALUES('unattributed-registration')",
        """INSERT INTO source_receipts
           SELECT 'old-on-same-segment',id,0,3,content_hash,5,'ready' FROM segments""",
        "INSERT INTO checkpoints VALUES('source-adoption:possible', 'true')",
        """INSERT INTO sync_jobs(segment_id,revision,title,stage,prior_source_ids)
           SELECT id,0,'older.md','superseded','[]' FROM segments""",
        """INSERT INTO sync_jobs(segment_id,revision,title,stage)
           SELECT id,0,'older.md','done' FROM segments""",
    ],
)
def test_planner_holds_possible_earlier_upload(candidate, tmp_path, sql):
    with candidate.connection as db:
        db.execute(sql)
    result = preview(candidate, tmp_path)
    assert not result.eligible and result.candidates == 0


def test_prior_upload_in_merge_parent_holds_child_migration(candidate, tmp_path):
    """A new segment ID does not clear publication ambiguity in its parent."""
    with candidate.connection as db:
        db.execute(
            "INSERT INTO segments(id,state,revision,created_at) "
            "VALUES('SEG-999','retired',1,'2026-11-10T15:00:00Z')"
        )
        db.execute("INSERT INTO segment_parents SELECT segment_id,'SEG-999' FROM sync_jobs")
        db.execute(
            "INSERT INTO sync_jobs(segment_id,revision,title,stage,prior_source_ids) "
            "VALUES('SEG-999',1,'synthetic-parent.md','superseded','[]')"
        )

    result = preview(candidate, tmp_path)

    assert not result.eligible
    assert result.candidates == 0
    assert result.holds == ("merged_lineage_requires_review",)


@pytest.mark.parametrize(
    ("stage", "candidates", "blocked", "exit_code"),
    [("pending", 1, [], 0), ("uncertain", 0, ["unresolved_upload"], 1)],
)
def test_migration_preview_survives_kill_and_reopen(
    candidate, tmp_path, stage, candidates, blocked, exit_code
):
    import json
    import select
    import signal
    import subprocess
    import sys

    from ai_memory.archive_files import backup_archive

    with candidate.connection as db:
        db.execute("UPDATE sync_jobs SET stage=?", (stage,))
    snapshot = tmp_path / "crash-preview.sqlite"
    backup_archive(candidate, snapshot)
    original = snapshot.read_bytes()
    script = """
import signal
import sys

from ai_memory import _native_helpers, mask_policy_migration
from ai_memory.cli import main

# Inject at the Python reader only. The reopening process below uses its
# ordinary packaged path, without the crash hook or the helper override.
_native_helpers.bundled_helper = lambda _: None

def stop_inside_pinned_snapshot(db):
    assert db.in_transaction
    assert db.execute("PRAGMA query_only").fetchone()[0] == 1
    print("pinned", flush=True)
    while True:
        signal.pause()

mask_policy_migration._inspect = stop_inside_pinned_snapshot
raise SystemExit(main(["masking-migration-plan", "--snapshot", sys.argv[1]]))
"""
    with subprocess.Popen(
        [sys.executable, "-c", script, str(snapshot)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    ) as process:
        try:
            assert select.select([process.stdout], [], [], 10)[0], "CLI did not reach pinned read"
            assert process.stdout.readline().strip() == "pinned"
        finally:
            process.kill()
            process.communicate(timeout=10)
        assert process.returncode == -signal.SIGKILL

    resumed = subprocess.run(
        [
            sys.executable,
            "-c",
            "from ai_memory.cli import main; raise SystemExit(main())",
            "masking-migration-plan",
            "--snapshot",
            str(snapshot),
        ],
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    assert resumed.returncode == exit_code
    assert json.loads(resumed.stdout) == {
        "scope": "local_snapshot_only",
        "applied": False,
        "remote_verified": False,
        "candidate_jobs": candidates,
        "blocked": blocked,
    }
    assert snapshot.read_bytes() == original
    assert not list(tmp_path.glob("crash-preview.sqlite-*"))
    assert candidate.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == stage


def test_restored_history_cannot_prove_content_was_never_sent(candidate, tmp_path):
    from ai_memory.archive_files import backup_archive, restore_archive

    with candidate.connection as db:
        db.execute("UPDATE sync_jobs SET stage='uncertain',prior_source_ids='[]'")
    assert preview(candidate, tmp_path).holds == ("unresolved_upload",)
    backup = tmp_path / "original-history.sqlite"
    backup_archive(candidate, backup)
    path = tmp_path / "restored.sqlite"
    restore_archive(path, backup)
    with Store(path) as restored:
        builder = SegmentBuilder(restored)
        builder.build()
        SyncEngine(restored, builder, None, tmp_path / "restored-sync")._enqueue()
        assert restored.connection.execute("SELECT stage FROM sync_jobs").fetchone()[0] == "pending"
        assert not restored.connection.execute("SELECT 1 FROM segment_parents").fetchone()
        result = preview(restored, tmp_path)
        assert result.candidates == 0
        assert result.holds == ("restored_history_requires_review",)


def test_invalid_utf8_is_not_a_policy_migration_candidate(candidate, tmp_path):
    with candidate.connection as db:
        segment, revision, snapshot = db.execute(
            "SELECT segment_id,revision,snapshot FROM outbound_revisions"
        ).fetchone()
        snapshot += b"\xff"
        sha = hashlib.sha256(snapshot).hexdigest()
        db.execute("UPDATE outbound_revisions SET snapshot=?,sha256=?", (snapshot, sha))
        db.execute("UPDATE sync_jobs SET title=?", (f"{segment}-r{revision}-{sha[:16]}.md",))
    result = preview(candidate, tmp_path)
    assert result.candidates == 0
    assert result.holds == ("missing_v3_provenance",)
