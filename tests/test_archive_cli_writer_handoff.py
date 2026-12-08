"""Private cooperative handoff exercising the existing Memory CLI commands.

This harness is not enrollment, a production route, or an OS ACL. All archive
paths and the normalized input are made from synthetic records by this test.
"""

import fcntl
import json
import os
import shutil
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
from contextlib import closing, contextmanager
from pathlib import Path

import pytest

from ai_memory.store import Store

ROOT = Path(__file__).resolve().parents[1]
ORACLE = ROOT / "rust-core/tests/fixtures/import_writer_oracle.json"
pytestmark = pytest.mark.skipif(sys.platform != "linux", reason="Linux flock/FD semantics")


class Refused(Exception):
    pass


@contextmanager
def _lease(root):
    lock = root / "writer.lease"
    fd = os.open(lock, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
    try:
        opened, named = os.fstat(fd), lock.lstat()
        if (
            not stat.S_ISREG(opened.st_mode)
            or stat.S_IMODE(opened.st_mode) != 0o600
            or opened.st_nlink != 1
            or opened.st_uid != os.geteuid()
            or (opened.st_dev, opened.st_ino) != (named.st_dev, named.st_ino)
        ):
            raise Refused("lease_identity_unverified")
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise Refused("writer_not_drained") from error
        yield fd
    finally:
        # Close, rather than explicitly unlock, so an admitted child still
        # holding the same open description retains the lease.
        os.close(fd)


def _connect_readonly(db):
    return sqlite3.connect(db.as_uri() + "?mode=ro", uri=True)


def _inspect(db):
    with closing(_connect_readonly(db)) as conn:
        conn.execute("BEGIN")
        version = conn.execute("PRAGMA user_version").fetchone()[0]
        if version != 3 or conn.execute("PRAGMA quick_check").fetchall() != [("ok",)]:
            raise Refused("archive_not_verified")
        settings = dict(conn.execute("SELECT key,value FROM settings"))
        if settings.get("notebook_id") or settings.get("tui_auto_sync") not in (None, "false"):
            raise Refused("provider_state_not_allowed")
        data = [
            tuple(conn.execute(f"SELECT * FROM {table} ORDER BY 1"))
            for table in (
                "conversations",
                "messages",
                "checkpoints",
                "segments",
                "source_map",
                "sync_jobs",
                "registered_sources",
                "source_receipts",
                "outbound_revisions",
            )
        ]
        return json.loads(settings["archive_instance_id"]), data


def _switch(root, path):
    identity, _ = _inspect(path)
    current = path.stat()
    route = {
        "file": str(path.relative_to(root)),
        "id": identity,
        "device": current.st_dev,
        "inode": current.st_ino,
    }
    # Caller holds the one lease throughout the replacement and directory fsync.
    with tempfile.NamedTemporaryFile(dir=root, prefix=".routing-", delete=False) as stage:
        stage.write(json.dumps(route, sort_keys=True).encode())
        stage.flush()
        os.fsync(stage.fileno())
    os.replace(stage.name, root / "active.json")
    directory = os.open(root, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


def _selected(root, expected):
    route = json.loads((root / "active.json").read_bytes())
    if route["file"] != str(expected.relative_to(root)):
        raise Refused("writer_not_selected")
    present = expected.lstat()
    if (
        not stat.S_ISREG(present.st_mode)
        or present.st_nlink != 1
        or stat.S_IMODE(present.st_mode) != 0o600
        or present.st_uid != os.geteuid()
        or (route["device"], route["inode"]) != (present.st_dev, present.st_ino)
        or _inspect(expected)[0] != route["id"]
    ):
        raise Refused("archive_identity_unverified")


def _rollback(root, legacy, candidate, sealed):
    _selected(root, candidate)
    original_at_switch, candidate_at_switch = sealed
    if (
        _inspect(legacy) != original_at_switch
        or _inspect(candidate) != candidate_at_switch
        or original_at_switch[1] != candidate_at_switch[1]
    ):
        raise Refused("new_state_requires_reconciliation")
    _switch(root, legacy)


def _process(root, lease, *arguments, **kwargs):
    return subprocess.Popen(
        [sys.executable, "-m", "ai_memory", *(str(arg) for arg in arguments)],
        cwd=root,
        env={
            **os.environ,
            "PYTHONPATH": str(ROOT / "src"),
            "AI_MEMORY_DB": str(root / "must-not-open.sqlite"),
        },
        pass_fds=(lease,),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        **kwargs,
    )


def _run(root, lease, *arguments):
    with _process(root, lease, *arguments) as process:
        try:
            result, error = process.communicate(timeout=30)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)
            raise
        assert process.returncode == 0, (result, error)
        assert not error
        return json.loads(result)


def _await(path, timeout=10):
    until = time.monotonic() + timeout
    while not path.exists() and time.monotonic() < until:
        time.sleep(0.01)
    assert path.exists(), f"synthetic checkpoint {path.name} was not reached"


@pytest.fixture
def rehearsal(tmp_path):
    executable = os.environ.get("AI_MEMORY_RUST_IMPORT_TEST_BIN")
    if not executable:
        pytest.skip("Set AI_MEMORY_RUST_IMPORT_TEST_BIN to the compiled Rust writer")
    binary = Path(executable).resolve(strict=True)
    root = tmp_path / "handoff"
    root.mkdir(mode=0o700)
    legacy = root / "legacy.sqlite"
    initial = json.loads(ORACLE.read_text())["input"][0]
    with Store(legacy) as owner:
        owner.archive_instance_id()
        conversation = owner.ingest(initial, reconcile_order=True)
    replay = root / "replay.json"
    replay.write_text(json.dumps([initial]))
    extended = root / "extended.json"
    initial["messages"].append(
        {
            "native_id": "new/rehearsal",
            "sequence": len(initial["messages"]) + 1,
            "role": "user",
            "text": "Synthetic acknowledged, preserve it.",
        }
    )
    extended.write_text(json.dumps([initial]))
    with _lease(root):
        _switch(root, legacy)
    return root, legacy, binary, conversation, replay, extended


def _build(root, lease, snapshot, records, candidate, binary):
    return _run(
        root,
        lease,
        "rust-import-copy",
        "--snapshot",
        snapshot,
        "--records",
        records,
        "--output",
        candidate,
        "--rust-bin",
        binary,
    )


def test_admitted_old_process_blocks_handoff_and_only_unchanged_candidate_can_roll_back(rehearsal):
    root, legacy, binary, conversation, replay, extended = rehearsal
    with _lease(root) as lease:
        _selected(root, legacy)
        ready = root / "legacy-ready"
        # The child actually opens the old Store after inheriting the lease
        # and keeps that connection alive until explicitly killed.
        holder = subprocess.Popen(
            [
                sys.executable,
                "-c",
                "from ai_memory.store import Store; from pathlib import Path; import sys;"
                "owner = Store(Path(sys.argv[1]), existing=True);"
                "Path(sys.argv[2]).touch(); sys.stdin.buffer.read(); owner.close()",
                str(legacy),
                str(ready),
            ],
            stdin=subprocess.PIPE,
            env={**os.environ, "PYTHONPATH": str(ROOT / "src")},
            pass_fds=(lease,),
        )
    try:
        _await(ready)
        with pytest.raises(Refused, match="^writer_not_drained$"), _lease(root):
            pytest.fail("old client still has its SQLite connection open")
    finally:
        holder.kill()
        holder.communicate(timeout=15)
    assert holder.returncode == -9

    snapshot = root / "portable.sqlite"
    stage = root / ".memory-detached-import-rehearsal"
    stage.mkdir(mode=0o700)
    exact = stage / "archive.sqlite"
    original = _inspect(legacy)
    with _lease(root) as lease:
        _selected(root, legacy)
        _run(root, lease, "--db", legacy, "backup", snapshot)
        before = snapshot.read_bytes()

        assert _build(root, lease, snapshot, replay, exact, binary)["exact_replays"] == 1
        neutral = _inspect(exact)
        assert neutral[0] != original[0] and neutral[1] == original[1]
        _switch(root, exact)
        _selected(root, exact)
        with pytest.raises(Refused, match="^writer_not_selected$"):
            _selected(root, legacy)
        _rollback(root, legacy, exact, (original, neutral))
        _selected(root, legacy)

        _switch(root, exact)
        _selected(root, exact)
        request = json.dumps(
            {"protocol_version": 1, "conversations": json.loads(extended.read_text())}
        )
        # Exercise the actual Rust writer against the same admitted synthetic
        # identity. Inherited flock stays until this process closes its FD.
        write = subprocess.run(
            [binary, "--staged-copy", exact],
            input=request,
            text=True,
            capture_output=True,
            pass_fds=(lease,),
            timeout=15,
        )
        assert write.returncode == 0 and not write.stderr, (write.stdout, write.stderr)
        assert json.loads(write.stdout) == {
            "protocol_version": 1,
            "inserted": 0,
            "exact_replays": 0,
            "appended": 1,
        }
        acknowledged = _inspect(exact)
        assert acknowledged[0] == neutral[0]
        assert len(acknowledged[1][1]) == len(original[1][1]) + 1
        with pytest.raises(Refused, match="^new_state_requires_reconciliation$"):
            _rollback(root, legacy, exact, (original, neutral))

    with _lease(root) as lease:
        _selected(root, exact)  # Persisted route and exact SQLite identity reopened.
        peek = root / "show-scratch.sqlite"
        shutil.copyfile(exact, peek)
        shown = _run(root, lease, "--db", peek, "show", conversation)
        assert shown["revision"] == 2
        assert shown["messages"][-1]["text"] == "Synthetic acknowledged, preserve it."
    assert _inspect(legacy) == original and snapshot.read_bytes() == before
    assert not (root / "must-not-open.sqlite").exists()


def test_dead_import_launcher_cannot_publish_even_if_its_rust_child_commits(rehearsal):
    root, legacy, binary, _, _, extended = rehearsal
    snapshot, candidate = root / "portable.sqlite", root / "candidate.sqlite"
    original = _inspect(legacy)
    ready, release, done = (root / name for name in ("child-ready", "child-release", "child-done"))
    bridge = root / "controlled-rust-writer"
    # Child is in a separate subprocess session. Delay only its receipt
    # lifecycle long enough to kill the orchestrating Python CLI. The real
    # Rust binary then commits on the isolated stage, whose name is not routed.
    bridge.write_text(
        f"#!{sys.executable}\n"
        "import pathlib, subprocess, sys, time\n"
        "packet = sys.stdin.buffer.read()\n"
        f"pathlib.Path({str(ready)!r}).touch()\n"
        "deadline = time.monotonic() + 15\n"
        f"while not pathlib.Path({str(release)!r}).exists():\n"
        "    if time.monotonic() > deadline: sys.exit(90)\n"
        "    time.sleep(0.01)\n"
        f"run = subprocess.run([{str(binary)!r}, *sys.argv[1:]], input=packet, capture_output=True)\n"
        f"pathlib.Path({str(done)!r}).write_text(str(run.returncode))\n"
        "sys.exit(run.returncode)\n"
    )
    bridge.chmod(0o700)
    with _lease(root) as lease:
        _selected(root, legacy)
        _run(root, lease, "--db", legacy, "backup", snapshot)
        before = snapshot.read_bytes()
        with _process(
            root,
            lease,
            "rust-import-copy",
            "--snapshot",
            snapshot,
            "--records",
            extended,
            "--output",
            candidate,
            "--rust-bin",
            bridge,
        ) as process:
            try:
                _await(ready)
            finally:
                process.kill()
                release.touch()
                process.communicate(timeout=20)
            assert process.returncode == -9
        _await(done)
        assert done.read_text() == "0"
        assert not candidate.exists()
        _selected(root, legacy)
        (orphan,) = root.glob(".memory-detached-import-*/archive.sqlite")
        assert len(_inspect(orphan)[1][1]) == len(original[1][1]) + 1
        assert _inspect(legacy) == original and snapshot.read_bytes() == before
        # A deliberate restart does not reuse ambiguous/private child state.
        assert _build(root, lease, snapshot, extended, candidate, binary)["appended"] == 1
        assert _inspect(candidate)[0] != _inspect(orphan)[0]
        _selected(root, legacy)  # The candidate is inert until explicitly routed.


def test_unenrolled_legacy_handle_is_not_fenced_and_identity_replacement_is_refused(rehearsal):
    root, legacy, binary, _, replay, _ = rehearsal
    snapshot, candidate = root / "portable.sqlite", root / "candidate.sqlite"
    original = _inspect(legacy)
    # Represents an existing tool that never agreed to the cooperative lease.
    with Store(legacy, existing=True) as unenrolled:
        with _lease(root) as lease:
            _selected(root, legacy)
            _run(root, lease, "--db", legacy, "backup", snapshot)
            _build(root, lease, snapshot, replay, candidate, binary)
            sealed = _inspect(candidate)
            _switch(root, candidate)
            assert sealed[1] == original[1]

        altered = json.loads(ORACLE.read_text())["input"][1]
        unenrolled.ingest(altered, reconcile_order=True)
        assert _inspect(legacy) != original
        assert _inspect(candidate) == sealed
        # The lease opening did NOT prove this outside process had drained.
        # Once divergence is observed, returning to it cannot be a rollback.
        with _lease(root):
            with pytest.raises(Refused, match="^new_state_requires_reconciliation$"):
                _rollback(root, legacy, candidate, (original, sealed))
            substituted = root / "replaced.sqlite"
            shutil.copyfile(candidate, substituted)
            substituted.chmod(0o600)
            os.replace(substituted, candidate)
            with pytest.raises(Refused, match="^archive_identity_unverified$"):
                _selected(root, candidate)
