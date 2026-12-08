"""Offline installed acceptance for replacing one mapped Markdown revision."""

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
    os.getenv("AI_MEMORY_MAPPED_REPLACEMENT_GATE") != "1",
    reason="only enable for the paired installed replacement coordinator",
)

OLD = "11111111-2222-3333-4444-555555555555"
REPLACEMENT_SITE = SITE.replace(
    "def durable_grant():",
    """def assert_old_mapping():
    with contextlib.closing(sqlite3.connect(archive)) as observer:
        row = observer.execute("SELECT source_id,revision FROM source_map").fetchall()
    assert row == [(scenario["old_source"], scenario["old_revision"])], row

def durable_grant():""",
).replace(
    "    if command == \"start\":",
    "    if command == \"start\":\n        assert_old_mapping()",
).replace(
    '    if command == "upload, finalize":',
    '    if command == "upload, finalize":\n        assert_old_mapping()',
).replace(
    "        event(\"readback\")",
    "        assert_old_mapping()\n        event(\"readback\")",
).replace(
    "        async def delete(*args, **kwargs):\n            event(\"unexpected-delete\")\n            raise AssertionError",
    """        async def delete(notebook, source, **kwargs):
            event("delete-attempt")
            assert notebook == NOTEBOOK and source == scenario["old_source"]
            with contextlib.closing(sqlite3.connect(archive)) as observer:
                row = observer.execute(
                    "SELECT j.stage,m.source_id,m.revision,r.remote_state "
                    "FROM source_map m JOIN source_receipts r USING(source_id,segment_id,revision) "
                    "JOIN sync_jobs j USING(segment_id,revision) WHERE m.source_id=?", (SOURCE,),
                ).fetchone()
            assert row == ("cleanup", SOURCE, scenario["old_revision"] + 1, "ready"), row
            event("delete-after-verified-link")
            with (root / "deleted-old").open("x"):
                pass
            return True""",
).replace(
    "accepted.read_text()",
    '(accepted.read_text() + " synthetic mismatch" if scenario.get("wrong_readback") else accepted.read_text())',
).replace(
    "                result.append(SimpleNamespace(**row))",
    """                if row["id"] != scenario["old_source"] or not (root / "deleted-old").exists():
                    result.append(SimpleNamespace(**row))""",
)
REPLACEMENT_SITE = REPLACEMENT_SITE.replace(
    '            event("inventory:mapped" if mapped else "inventory:unmapped")',
    """            if mapped and reads == 2 and scenario.get("cleanup_rebind"):
                with contextlib.closing(sqlite3.connect(archive)) as bounce:
                    key = "notebook_identity"
                    original = bounce.execute("SELECT value FROM settings WHERE key=?", (key,)).fetchone()
                    bounce.execute("INSERT OR REPLACE INTO settings VALUES(?,?)", (key, "{}"))
                    bounce.commit()
                    if original is None:
                        bounce.execute("DELETE FROM settings WHERE key=?", (key,))
                    else:
                        bounce.execute("INSERT OR REPLACE INTO settings VALUES(?,?)", (key, original[0]))
                    bounce.commit()
            event("inventory:mapped" if mapped else "inventory:unmapped")""",
)
assert "cleanup_rebind" in REPLACEMENT_SITE
REPLACEMENT_SITE = REPLACEMENT_SITE.replace(
    "WHERE segment_id='SEG-001' AND revision=1",
    "WHERE segment_id='SEG-001' ORDER BY revision DESC LIMIT 1",
)
assert REPLACEMENT_SITE.count("assert_old_mapping()") == 4
assert "unexpected-delete" not in REPLACEMENT_SITE


@pytest.fixture(scope="module")
def replacement_runtime(tmp_path_factory):
    root = tmp_path_factory.mktemp("mapped-replacement-runtime")
    root.chmod(0o700)
    source = Path(sys.prefix).resolve()
    runtime = root / "wheel"
    shutil.copytree(source, runtime, symlinks=True, ignore=shutil.ignore_patterns("__pycache__"))
    shim = runtime / "bin" / "ai-memory-python"
    first, rest = shim.read_bytes().split(b"\n", 1)
    assert first.startswith(b"#!")
    shim.write_bytes(b"#!" + os.fsencode(runtime / "bin" / "python") + b"\n" + rest)
    private_site = runtime / Path(sysconfig.get_path("purelib")).relative_to(source)
    (private_site / "sitecustomize.py").write_text(REPLACEMENT_SITE)
    assert (runtime / "bin" / "ai-memory").read_bytes()[:4] == b"\x7fELF"
    return runtime


def seed_replacement(root, *, prepared=True, built=True, secret=None):
    archive, segment, old_revision, old_sha, old_title, old_raw = seed(root)
    with Store(archive, existing=True) as store:
        with store.connection as db:
            db.execute("INSERT INTO registered_sources VALUES(?)", (OLD,))
            db.execute("INSERT INTO source_map VALUES(?,?,?)", (segment, OLD, old_revision))
            db.execute(
                "UPDATE sync_jobs SET stage='done',new_source_id=?,prior_source_ids='[]'", (OLD,),
            )
            db.execute(
                "INSERT INTO source_receipts(source_id,segment_id,revision,masking_policy,sha256,"
                "verified_at,remote_state) VALUES(?,?,?,?,?,1.0,'ready')",
                (OLD, segment, old_revision, MASKING_POLICY, old_sha),
            )
        packet = conversation(external_id="r83-mapped-replacement-appended-chat")
        packet["messages"][0]["text"] = "A different synthetic conversation adds the next revision."
        if secret is not None:
            packet["messages"][0]["text"] += f"\napi_key = {secret}\n"
        store.ingest(packet)
        if not built:
            return archive, segment, old_revision, old_sha, old_title, old_raw, None, None, None
        builder = SegmentBuilder(store)
        builder.build()
        assert db.execute("SELECT id,revision FROM segments").fetchone()[:] == (segment, old_revision + 1)
        revision = old_revision + 1
        snapshot = builder.render_outbound(segment)
        raw = snapshot.encode()
        assert raw != old_raw
        digest = snapshot_sha256(raw)
        title = f"{segment}-r{revision}-{digest[:16]}.md"
        if not prepared:
            return archive, segment, old_revision, old_sha, old_title, old_raw, digest, title, raw
        store.save_outbound(segment, revision, snapshot)
        with db:
            db.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title) VALUES(?,?,?)",
                (segment, revision, title),
            )
        work = store.workspace / "sync" / title
        work.write_bytes(raw)
        work.chmod(0o600)
    return archive, segment, old_revision, old_sha, old_title, old_raw, digest, title, raw


@pytest.mark.parametrize("case", ["ready", "ready-unapproved", "finalize-lost", "finalize-lost-unapproved", "prior-missing", "prior-unready", "reuse-old-id", "wrong-readback"])
def test_installed_replacement_binds_new_before_old_cleanup(tmp_path, replacement_runtime, case):
    archive, segment, old_rev, old_sha, old_title, old_raw, sha, title, raw = seed_replacement(
        tmp_path, prepared=not case.endswith("unapproved"),
    )
    revision = old_rev + 1
    old = {"id": OLD, "title": old_title, "is_ready": case != "prior-unready"}
    fixture = {
        "title": title, "old_source": OLD, "old_revision": old_rev,
        "lose_reply": case.startswith("finalize-lost"),
        "prior_rows": [] if case == "prior-missing" else [old],
    }

    def run(**changes):
        (tmp_path / "sdk-fixture.json").write_text(json.dumps({**fixture, **changes}))
        result = subprocess.run(
            [replacement_runtime / "bin" / "ai-memory", "--db", archive, "sync"],
            env={"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "LC_ALL": "C.UTF-8"},
            cwd=tmp_path, input=b"", capture_output=True, timeout=30,
        )
        trace = tmp_path / "sdk-events.jsonl"
        events = [json.loads(line) for line in trace.read_text().splitlines()] if trace.exists() else []
        return result, events, [name for name, _ in events]

    def assert_history(db):
        assert db.execute(
            "SELECT revision,sha256,snapshot FROM outbound_revisions WHERE segment_id=? ORDER BY revision",
            (segment,),
        ).fetchall() == [(old_rev, old_sha, old_raw), (revision, sha, raw)]
        assert db.execute(
            "SELECT stage,new_source_id FROM sync_jobs WHERE segment_id=? AND revision=?",
            (segment, old_rev),
        ).fetchone() == ("done", OLD)

    def assert_old(db):
        assert db.execute("SELECT segment_id,revision,source_id FROM source_map").fetchall() == [
            (segment, old_rev, OLD),
        ]
        assert db.execute(
            "SELECT source_id,revision,sha256 FROM source_receipts ORDER BY revision"
        ).fetchall() == [(OLD, old_rev, old_sha)]

    result, events, names = run(
        returned_source=OLD if case == "reuse-old-id" else None,
        wrong_readback=case == "wrong-readback",
    )
    assert "delete-attempt" not in names
    with closing(sqlite3.connect(archive)) as db:
        assert_history(db)
        job = db.execute(
            "SELECT stage,new_source_id,old_source_ids,failure_phase FROM sync_jobs WHERE revision=?", (revision,),
        ).fetchone()
        if case.startswith("prior-"):
            assert result.returncode != 0
            assert "inventory:unmapped" in names, (result.stdout, result.stderr, names)
            assert names.index("open") < names.index("inventory:unmapped") < names.index("close")
            if "entered-python-cli" in names:
                assert names.index("close") < names.index("entered-python-cli")
            assert not ({"register", "start-after-durable-grant", "body", "delete-after-verified-link"} & set(names))
            assert job == ("pending", None, "[]", None)
            assert_old(db)
            assert db.execute("SELECT source_id FROM registered_sources").fetchall() == [(OLD,)]
            return
        assert not ({"entered-python-cli", "entered-python-engine"} & set(names)), names
        sdk_events = [(name, pid) for name, pid in events if not name.startswith("policy:")]
        assert len({pid for _, pid in sdk_events}) == 1
        assert names.count("inventory:unmapped") >= 1
        assert names.index("open") < names.index("inventory:unmapped") < names.index("register")
        if case == "reuse-old-id":
            assert result.returncode != 0 and names.count("register") == 1
            assert not ({"start-after-durable-grant", "body", "readback"} & set(names))
            assert job[0] == "uploading" and job[1] is None
            assert_old(db)
            assert db.execute("SELECT source_id FROM registered_sources").fetchall() == [(OLD,)]
            return
        assert names.count("register") == names.count("start-after-durable-grant") == names.count("body") == 1
        if case.endswith("unapproved"):
            assert "policy:" + sha not in names
        else:
            assert names.index("policy:" + sha) < names.index("register")
        assert names.index("register") < names.index("start-after-durable-grant") < names.index("body")
        assert (tmp_path / "accepted-body").read_bytes() == raw
        if case == "wrong-readback":
            assert result.returncode != 0 and names.count("readback") == 1
            assert job[0] == "processing" and job[1] == SOURCE
            assert_old(db)
            return
        if case.startswith("finalize-lost"):
            assert result.returncode != 0
            assert "delete-after-verified-link" not in names
            assert job[0] in {"uploading", "registered", "processing"} and job[1] == SOURCE
            assert_old(db)
        else:
            fresh_inventory = max(i for i, name in enumerate(names) if name == "inventory:unmapped")
            assert names.index("body") < names.index("wait") < names.index("readback") < fresh_inventory < names.index("close")
            assert "inventory:mapped" not in names
            assert result.returncode == 0
            summary = json.loads(result.stdout)
            assert summary.pop("status")["sync_status"] == "pending"
            assert summary == {"completed": 0, "deferred": 1, "blocked": [], "cleanup_pending": True}
            assert db.execute("SELECT segment_id,revision,source_id FROM source_map").fetchall() == [
                (segment, revision, SOURCE),
            ]
            assert db.execute(
                "SELECT segment_id,revision,masking_policy,sha256,remote_state FROM source_receipts WHERE source_id=?",
                (SOURCE,),
            ).fetchone() == (segment, revision, MASKING_POLICY, sha, "ready")
            assert job[1] == SOURCE
            assert job == ("cleanup", SOURCE, json.dumps([OLD]), None)
            assert db.execute("SELECT source_id FROM registered_sources ORDER BY source_id").fetchall() == [
                (OLD,), (SOURCE,),
            ]
            assert db.execute("SELECT revision,sha256 FROM source_receipts WHERE source_id=?", (OLD,)).fetchone() == (
                old_rev, old_sha,
            )
            if result.returncode == 0:
                assert json.loads(result.stdout)["completed"] == 0
            return

    for _ in range(2):
        result, _, names = run(lose_reply=False, omit_registered=True, allow_compatibility=True)
        assert result.returncode != 0
        assert names.count("register") == names.count("start-after-durable-grant") == names.count("body") == 1
        assert "delete-attempt" not in names
        with closing(sqlite3.connect(archive)) as db:
            assert_history(db)
            assert_old(db)
            assert db.execute(
                "SELECT stage,new_source_id FROM sync_jobs WHERE revision=?", (revision,),
            ).fetchone() in {("uploading", SOURCE), ("registered", SOURCE), ("processing", SOURCE)}


@pytest.mark.parametrize("state", ["prepared", "unapproved", "unassigned"])
def test_installed_prompt_reports_indexed_but_cleanup_pending(tmp_path, replacement_runtime, state):
    import fcntl
    import pty
    import select
    import struct
    import termios
    import time

    archive, segment, old_rev, old_sha, old_title, _, sha, title, raw = seed_replacement(
        tmp_path, prepared=(state == "prepared"), built=(state != "unassigned"),
    )
    (tmp_path / "sdk-fixture.json").write_text(json.dumps({
        "title": title, "old_source": OLD, "old_revision": old_rev, "lose_reply": False,
        "prior_rows": [{"id": OLD, "title": old_title, "is_ready": True}],
    }))
    mem = replacement_runtime / "bin" / "mem"
    master, tty = pty.openpty()
    original = termios.tcgetattr(tty)
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    worker = subprocess.Popen(
        [mem, "--db", archive], cwd=tmp_path, stdin=tty, stdout=tty, stderr=tty,
        env={"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "TERM": "xterm-256color",
             "LC_ALL": "C.UTF-8"},
    )

    def until(needle):
        transcript = bytearray()
        deadline = time.monotonic() + 15
        while needle not in transcript and time.monotonic() < deadline and worker.poll() is None:
            if select.select([master], [], [], 0.05)[0]:
                transcript.extend(os.read(master, 8192))
                assert len(transcript) < 2 * 1024 * 1024
        assert needle in transcript, bytes(transcript[-4096:])
        return transcript

    try:
        until(b"> ")
        assert Path(os.readlink(f"/proc/{worker.pid}/exe")) == mem
        os.write(master, b"/sync\r")
        transcript = until("Sync paused · new source indexed; old source cleanup pending.".encode())
        assert b"Sync completed" not in transcript
        os.write(master, b"/exit\r")
        assert worker.wait(timeout=5) == 0
        assert termios.tcgetattr(tty) == original
    finally:
        if worker.poll() is None:
            worker.kill()
            worker.wait(timeout=5)
        os.close(tty)
        os.close(master)

    trace = [json.loads(line)[0] for line in (tmp_path / "sdk-events.jsonl").read_text().splitlines()]
    assert not ({"entered-python-cli", "entered-python-engine", "delete-attempt"} & set(trace))
    assert trace.count("body") == trace.count("register") == 1
    accepted = (tmp_path / "accepted-body").read_bytes()
    if raw is not None:
        assert accepted == raw
    else:
        with Store(archive, existing=True) as store:
            assert accepted == SegmentBuilder(store).render_outbound(segment).encode()
        sha = snapshot_sha256(accepted)
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT source_id,revision FROM source_map WHERE segment_id=?", (segment,)).fetchone() == (
            SOURCE, old_rev + 1,
        )
        assert db.execute(
            "SELECT source_id,sha256 FROM source_receipts ORDER BY revision"
        ).fetchall() == [(OLD, old_sha), (SOURCE, sha)]
        assert db.execute("SELECT stage,old_source_ids FROM sync_jobs WHERE revision=?", (old_rev + 1,)).fetchone() == (
            "cleanup", json.dumps([OLD]),
        )


def test_unapproved_replacement_refuses_changed_old_work(tmp_path, replacement_runtime):
    archive, segment, old_rev, old_sha, old_title, _, _, title, _ = seed_replacement(
        tmp_path, prepared=False,
    )
    work = tmp_path / "archive.sqlite.files" / "sync"
    old_work = work / old_title
    changed = b"Unrecognized old work file - do not alter or use."
    old_work.write_bytes(changed)
    (tmp_path / "sdk-fixture.json").write_text(json.dumps({
        "title": title, "old_source": OLD, "old_revision": old_rev, "lose_reply": False,
        "prior_rows": [{"id": OLD, "title": old_title, "is_ready": True}],
    }))
    result = subprocess.run(
        [replacement_runtime / "bin" / "ai-memory", "--db", archive, "sync"],
        env={"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "LC_ALL": "C.UTF-8"},
        cwd=tmp_path, input=b"", capture_output=True, timeout=30,
    )
    assert result.returncode != 0
    assert not (tmp_path / "sdk-events.jsonl").exists()
    assert old_work.read_bytes() == changed and not (work / title).exists()
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT source_id,revision FROM source_map WHERE segment_id=?", (segment,)).fetchone() == (
            OLD, old_rev,
        )
        assert db.execute("SELECT revision,sha256 FROM outbound_revisions").fetchall() == [(old_rev, old_sha)]
        assert db.execute("SELECT revision,stage FROM sync_jobs").fetchall() == [(old_rev, "done")]


@pytest.mark.parametrize(
    "case", ["absent", "absent-tui", "present-first", "present-second", "missing-new", "duplicate", "generation", "known-present", "old-title", "old-unready"],
)
def test_installed_replacement_cleanup_only_finishes_with_two_strict_absences(
    tmp_path, replacement_runtime, case,
):
    archive, segment, old_rev, old_sha, old_title, old_raw, sha, title, raw = seed_replacement(tmp_path)
    old = {"id": OLD, "title": old_title, "is_ready": True}
    marker = tmp_path / "sdk-fixture.json"
    trace = tmp_path / "sdk-events.jsonl"

    def invoke(rows, **fields):
        marker.write_text(json.dumps({
            "title": title, "old_source": OLD, "old_revision": old_rev,
            "lose_reply": False, "prior_rows": rows, **fields,
        }))
        return subprocess.run(
            [replacement_runtime / "bin" / "ai-memory", "--db", archive, "sync"],
            env={"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "LC_ALL": "C.UTF-8"},
            cwd=tmp_path, input=b"", capture_output=True, timeout=30,
        )

    first = invoke([old])
    assert first.returncode == 0 and json.loads(first.stdout)["cleanup_pending"]
    trace.unlink()
    initial = [old] if case in {"present-first", "known-present"} else []
    if case == "old-title":
        initial = [dict(old, title="Foreign title")]
    if case == "old-unready":
        initial = [dict(old, is_ready=False)]
    second = ([old] if case in {"present-second", "known-present"} else
              [old, old] if case == "duplicate" else [])
    if case == "absent-tui":
        import fcntl
        import pty
        import select
        import struct
        import termios
        import time

        marker.write_text(json.dumps({
            "title": title, "old_source": OLD, "old_revision": old_rev,
            "lose_reply": False, "prior_rows": [],
        }))
        mem = replacement_runtime / "bin" / "mem"
        master, tty = pty.openpty()
        original = termios.tcgetattr(tty)
        fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        worker = subprocess.Popen(
            [mem, "--db", archive], cwd=tmp_path, stdin=tty, stdout=tty, stderr=tty,
            env={"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "TERM": "xterm-256color",
                 "LC_ALL": "C.UTF-8"},
        )

        def read_until(needle):
            transcript = bytearray()
            deadline = time.monotonic() + 15
            while needle not in transcript and time.monotonic() < deadline and worker.poll() is None:
                if select.select([master], [], [], 0.05)[0]:
                    transcript.extend(os.read(master, 8192))
                    assert len(transcript) < 2 * 1024 * 1024
            assert needle in transcript, bytes(transcript[-4096:])

        try:
            read_until(b"> ")
            os.write(master, b"/sync\r")
            read_until(b"Sync completed")
            os.write(master, b"/exit\r")
            assert worker.wait(timeout=5) == 0
            assert termios.tcgetattr(tty) == original
        finally:
            if worker.poll() is None:
                worker.kill()
                worker.wait(timeout=5)
            os.close(tty)
            os.close(master)
        result = None
    else:
        result = invoke(initial, relist_rows=second, omit_registered=case == "missing-new",
                        cleanup_rebind=case == "generation", allow_compatibility=case == "known-present")
    events = [json.loads(line) for line in trace.read_text().splitlines()]
    names = [name for name, _pid in events]
    admitted = [name for name, pid in events if pid == events[0][1]]
    assert names[:2] == ["open", "inventory:mapped"]
    assert not {"register", "body", "wait", "delete-attempt"}.intersection(admitted)
    if case == "known-present":
        assert admitted == ["open", "inventory:mapped", "inventory:mapped", "close"]
        assert names.index("close") < names.index("delete-attempt")
        assert names.count("delete-after-verified-link") == 1
        assert result.returncode == 0 and json.loads(result.stdout)["completed"] == 1
    else:
        assert not {"entered-python-cli", "entered-python-engine", "register", "body",
                    "wait", "delete-attempt", "delete-after-verified-link"}.intersection(names)
        assert len({pid for _name, pid in events}) == 1
        if case in {"absent", "absent-tui"}:
            assert names == ["open", "inventory:mapped", "inventory:mapped", "close"]
            if case != "absent-tui":
                assert result.returncode == 0, (result.stdout, result.stderr)
                assert json.loads(result.stdout)["completed"] == 1
        else:
            assert result.returncode != 0
            if case in {"generation", "present-first", "present-second"}:
                assert names == ["open", "inventory:mapped", "inventory:mapped", "close"]
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute(
            "SELECT revision,new_source_id,stage,old_source_ids FROM sync_jobs ORDER BY revision",
        ).fetchall() == [
            (old_rev, OLD, "done", "[]"),
            (old_rev + 1, SOURCE, "done" if case in {"absent", "absent-tui", "known-present"} else "cleanup", json.dumps([OLD])),
        ]
        assert db.execute(
            "SELECT revision,sha256,snapshot FROM outbound_revisions ORDER BY revision",
        ).fetchall() == [(old_rev, old_sha, old_raw), (old_rev + 1, sha, raw)]
        assert db.execute("SELECT source_id,revision FROM source_map").fetchall() == [(SOURCE, old_rev + 1)]
        assert db.execute(
            "SELECT source_id,verified_at,remote_state FROM source_receipts WHERE source_id=?",
            (OLD,),
        ).fetchone() == (OLD, 1.0, "ready")
    assert (tmp_path / "deleted-old").exists() == (case == "known-present")
    assert (tmp_path / "accepted-body").read_bytes() == raw


@pytest.mark.parametrize("lost", [False, True], ids=["confirmed", "finalize-lost"])
def test_installed_sync_builds_replacement_from_unassigned_messages(tmp_path, replacement_runtime, lost):
    secret = "sk-abcdefghijklmnopqrstuv0123456789"
    archive, segment, old_rev, old_sha, old_title, old_raw, _, _, _ = seed_replacement(
        tmp_path, built=False, secret=secret,
    )
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT revision FROM segments").fetchall() == [(old_rev,)]
        assert db.execute("SELECT revision FROM outbound_revisions").fetchall() == [(old_rev,)]
        assert db.execute(
            "SELECT count(*) FROM messages m WHERE NOT EXISTS"
            "(SELECT 1 FROM segment_messages s WHERE s.message_id=m.id)"
        ).fetchone() == (1,)
    marker = tmp_path / "sdk-fixture.json"
    trace = tmp_path / "sdk-events.jsonl"

    def invoke(**changes):
        marker.write_text(json.dumps({
            "title": None, "old_source": OLD, "old_revision": old_rev, "lose_reply": lost,
            "prior_rows": [{"id": OLD, "title": old_title, "is_ready": True}],
            **changes,
        }))
        command = subprocess.run(
            [replacement_runtime / "bin" / "ai-memory", "--db", archive, "sync"],
            env={"PATH": "/usr/bin:/bin", "HOME": str(tmp_path), "LC_ALL": "C.UTF-8"},
            cwd=tmp_path, input=b"", capture_output=True, timeout=30,
        )
        return command, [json.loads(x)[0] for x in trace.read_text().splitlines()]

    result, events = invoke()
    assert events.count("register") == events.count("body") == 1, (result, events)
    assert not ({"entered-python-cli", "entered-python-engine", "delete-attempt"} & set(events))
    accepted = (tmp_path / "accepted-body").read_bytes()
    assert secret.encode() not in accepted
    with Store(archive, existing=True) as store:
        db = store.connection
        assert db.execute("SELECT revision FROM segments").fetchone()[0] == old_rev + 1
        assert db.execute("SELECT sha256,snapshot FROM outbound_revisions WHERE revision=?",
                          (old_rev,)).fetchone()[:] == (old_sha, old_raw)
        assert accepted == SegmentBuilder(store).render_outbound(segment).encode()
        assert db.execute("SELECT count(*) FROM messages WHERE instr(text,?)>0", (secret,)).fetchone()[0] == 1
        assert db.execute("SELECT source_id,revision FROM source_map").fetchone()[:] == (
            (OLD, old_rev) if lost else (SOURCE, old_rev + 1)
        )
        stage, source = db.execute("SELECT stage,new_source_id FROM sync_jobs WHERE revision=?",
                                   (old_rev + 1,)).fetchone()
        assert source == SOURCE
    if lost:
        assert result.returncode != 0 and stage != "done"
        for _ in range(2):
            retry, observed = invoke(omit_registered=True, allow_compatibility=True)
            assert retry.returncode != 0
            assert observed.count("register") == observed.count("body") == 1
            assert "delete-attempt" not in observed
    else:
        assert result.returncode == 0 and stage == "cleanup"
        assert json.loads(result.stdout)["cleanup_pending"] is True
