"""Gated future coordinator acceptance: mapped old + disjoint first publication."""

import json
import os
import shutil
import sqlite3
import subprocess
import sys
import sysconfig
from contextlib import closing
from pathlib import Path

import pytest
from test_installed_native_fresh_publication_r73 import SITE, SOURCE, seed
from test_store import conversation

from ai_memory.privacy import MASKING_POLICY, snapshot_sha256
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store

pytestmark = pytest.mark.skipif(
    os.getenv("AI_MEMORY_DISJOINT_MAPPED_PUBLICATION_GATE") != "1",
    reason="enable only for the paired wheel with the next mapped-first coordinator",
)

OLD = "already-owned-source"
# Observe compatibility entry in the negative tests, then stop before Python
# can claim anything. The positive uses the existing unmodified poison.
OBSERVED_SITE = SITE.replace(
    'if not sys.flags.isolated and not scenario.get("allow_compatibility"):',
    '''if not sys.flags.isolated and scenario.get("observe_compatibility"):
    with contextlib.closing(sqlite3.connect(root / "archive.sqlite")) as observer:
        assert observer.execute("SELECT count(*) FROM sync_jobs WHERE stage='pending'").fetchone() == (1,)
        assert observer.execute("SELECT count(*) FROM sync_jobs WHERE stage='uploading'").fetchone()[:] == (0,)
    event("compatibility-before-claim")
    os._exit(78)

if not sys.flags.isolated and not scenario.get("allow_compatibility"):''',
)
assert OBSERVED_SITE != SITE


@pytest.fixture(scope="module")
def isolated_disjoint_sdk(tmp_path_factory):
    root = tmp_path_factory.mktemp("disjoint-publication-venv")
    root.chmod(0o700)
    source = Path(sys.executable).absolute().parent.parent
    runtime = root / "wheel"
    shutil.copytree(source, runtime, symlinks=True, ignore=shutil.ignore_patterns("__pycache__"))
    shim = runtime / "bin" / "ai-memory-python"
    first, rest = shim.read_bytes().split(b"\n", 1)
    assert first.startswith(b"#!")
    shim.write_bytes(b"#!" + os.fsencode(runtime / "bin" / "python") + b"\n" + rest)
    private_site = runtime / Path(sysconfig.get_path("purelib")).relative_to(source)
    (private_site / "sitecustomize.py").write_text(OBSERVED_SITE)
    assert (runtime / "bin" / "ai-memory").read_bytes()[:4] == b"\x7fELF"
    return runtime


def seed_disjoint(root, *, prepared=True):
    archive, old_segment, old_revision, old_digest, old_title, old_bytes = seed(root)
    with Store(archive, existing=True) as store:
        db = store.connection
        with db:
            db.execute("UPDATE segments SET state='sealed' WHERE id=?", (old_segment,))
            db.execute("UPDATE sync_jobs SET stage='done',new_source_id=? WHERE segment_id=?", (OLD, old_segment))
            db.execute("INSERT INTO registered_sources VALUES(?)", (OLD,))
            store.attest_source(OLD, old_segment, old_revision)
            db.execute("INSERT INTO source_map VALUES(?,?,?)", (old_segment, OLD, old_revision))
        packet = conversation(external_id="r73-disjoint-new-conversation")
        # Keep this gate on the incumbent whole-policy verifier, not the
        # conservative plain-V2 fast path tested in the dedicated privacy gate.
        packet["messages"][0]["text"] = "A winter meadow.\n\n```text\nSnow falls.\n```"
        store.ingest(packet)
        builder = SegmentBuilder(store)
        builder.build()
        new_segment, new_revision = db.execute(
            "SELECT id,revision FROM segments WHERE id!=?", (old_segment,),
        ).fetchone()
        assert db.execute("SELECT count(*) FROM segment_parents").fetchone()[:] == (0,)
        assert db.execute(
            """SELECT count(*) FROM segment_messages a JOIN segment_messages b
               USING(message_id) WHERE a.segment_id=? AND b.segment_id=?""",
            (old_segment, new_segment),
        ).fetchone()[:] == (0,)
        text = builder.render_outbound(new_segment)
        digest = snapshot_sha256(text)
        title = f"{new_segment}-r{new_revision}-{digest[:16]}.md"
        if not prepared:
            return archive, old_segment, old_title, new_segment, new_revision, digest, title, text.encode()
        store.save_outbound(new_segment, new_revision, text)
        with db:
            db.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title) VALUES(?,?,?)",
                (new_segment, new_revision, title),
            )
        work = store.workspace / "sync" / title
        work.write_bytes(text.encode())
        work.chmod(0o600)
        assert db.execute(
            "SELECT sha256,snapshot FROM outbound_revisions WHERE segment_id=?", (old_segment,),
        ).fetchone()[:] == (old_digest, old_bytes)
    return archive, old_segment, old_title, new_segment, new_revision, digest, title, text.encode()


def old_rows(db, segment):
    rows = tuple(
        db.execute(f"SELECT * FROM {table} WHERE segment_id=? ORDER BY 1", (segment,)).fetchall()
        for table in ("source_map", "outbound_revisions", "sync_jobs")
    )
    receipt = db.execute(
        "SELECT source_id,segment_id,revision,masking_policy,sha256,remote_state,verified_at "
        "FROM source_receipts WHERE segment_id=? ORDER BY 1", (segment,),
    ).fetchone()
    return (rows, receipt[:-1]), receipt[-1]


@pytest.mark.parametrize("old_evidence", ["ready", "missing", "unready"])
@pytest.mark.parametrize("prepared", [True, False], ids=["prepared", "prequeue"])
def test_installed_native_cli_first_publication_preserves_disjoint_mapping(
    tmp_path, isolated_disjoint_sdk, old_evidence, prepared,
):
    archive, old_segment, old_title, segment, revision, sha, title, raw = seed_disjoint(tmp_path, prepared=prepared)
    with closing(sqlite3.connect(archive)) as db:
        old, verified_at = old_rows(db, old_segment)
    prior_rows = [] if old_evidence == "missing" else [
        {"id": OLD, "title": old_title, "is_ready": old_evidence == "ready"}
    ]
    work_dir = tmp_path / "archive.sqlite.files" / "sync"
    old_inode = (work_dir / old_title).stat().st_ino
    old_bytes = (work_dir / old_title).read_bytes()
    if not prepared:
        assert not (work_dir / title).exists()
        with closing(sqlite3.connect(archive)) as db:
            assert db.execute("SELECT count(*) FROM sync_jobs WHERE segment_id=?", (segment,)).fetchone() == (0,)
    # Compatibility is permitted in negative cases but stops/testifies before
    # its own claim so the observed ledger is unequivocally native evidence.
    (tmp_path / "sdk-fixture.json").write_text(json.dumps({
        "title": title, "lose_reply": False, "prior_rows": prior_rows,
        "observe_compatibility": old_evidence != "ready",
    }))
    command = subprocess.run(
        [isolated_disjoint_sdk / "bin" / "ai-memory", "--db", archive, "sync"],
        env={"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "LC_ALL": "C.UTF-8"},
        cwd=tmp_path, input=b"", capture_output=True, timeout=30,
    )
    trace = tmp_path / "sdk-events.jsonl"
    events = [json.loads(line) for line in trace.read_text().splitlines()] if trace.exists() else []
    names = [name for name, _ in events]
    assert (work_dir / old_title).stat().st_ino == old_inode
    assert (work_dir / old_title).read_bytes() == old_bytes
    if not prepared:
        assert (work_dir / title).read_bytes() == raw
        assert "compatibility-before-claim" not in names
    with closing(sqlite3.connect(archive)) as db:
        history, refreshed = old_rows(db, old_segment)
        assert history == old and "unexpected-delete" not in names
        if old_evidence != "ready":
            assert refreshed == verified_at
            assert names.count("open") == names.count("inventory:unmapped") == 1
            assert command.returncode != 0
            assert not ({"register", "start-after-durable-grant", "body", "wait"} & set(names))
            assert not (tmp_path / "accepted-body").exists()
            assert db.execute("SELECT stage,new_source_id,attempts FROM sync_jobs WHERE segment_id=?", (segment,)).fetchone() == (
                "pending", None, 0,
            )
            assert db.execute("SELECT source_id FROM registered_sources").fetchall() == [(OLD,)]
            assert db.execute("SELECT source_id FROM source_map").fetchall() == [(OLD,)]
            if "compatibility-before-claim" in names:
                assert names.index("inventory:unmapped") < names.index("close") < names.index("compatibility-before-claim")
            return

        assert command.returncode == 0, (command.stdout, command.stderr)
        assert refreshed > verified_at
        assert json.loads(command.stdout)["completed"] == 1
        assert not ({"entered-python-cli", "entered-python-engine", "compatibility-before-claim"} & set(names))
        sdk_events = [(name, pid) for name, pid in events if not name.startswith("policy:")]
        assert [name for name, _ in sdk_events] == [
            "open", "inventory:unmapped", "inventory:unmapped", "register", "start-after-durable-grant", "body", "wait",
            "readback", "inventory:mapped", "close",
        ]
        assert len({pid for _, pid in sdk_events}) == 1
        if prepared:
            assert names.index("policy:" + sha) < names.index("register")
        else:
            assert "policy:" + sha not in names
        assert (tmp_path / "accepted-body").read_bytes() == raw
        assert db.execute(
            "SELECT stage,new_source_id,prior_source_ids,old_source_ids FROM sync_jobs WHERE segment_id=?",
            (segment,),
        ).fetchone() == ("done", SOURCE, json.dumps([OLD]), "[]")
        assert db.execute(
            "SELECT segment_id,revision,masking_policy,sha256,remote_state FROM source_receipts WHERE source_id=?",
            (SOURCE,),
        ).fetchone() == (segment, revision, MASKING_POLICY, sha, "ready")
        assert db.execute(
            "SELECT source_id FROM source_map WHERE segment_id=? AND revision=?", (segment, revision),
        ).fetchone() == (SOURCE,)
