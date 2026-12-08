"""Exercise the ordinary Rust cleanup with an installed, isolated fake SDK."""

import json
import os
import shutil
import sqlite3
import subprocess
import sys
import sysconfig
import time
from contextlib import closing
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.privacy import snapshot_sha256
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store

pytestmark = pytest.mark.skipif(
    os.getenv("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1",
    reason="requires the paired installed wheel",
)

FAKE_SDK = """
import json, os, sys
from pathlib import Path
from types import SimpleNamespace

root = Path(os.environ["HOME"])
settings = root / "sdk-fixture.json"
if settings.is_file():
    scenario = json.loads(settings.read_bytes())
    def event(what):
        with (root / "sdk-events.jsonl").open("a") as out:
            out.write(json.dumps([what, os.getpid()]) + "\\n")

    if not sys.flags.isolated and scenario.get("check_compatibility", False):
        assert not (root / "archive.sqlite.sync.lock").exists()
        event("fallback-before-lease")
    elif not sys.flags.isolated and not scenario.get("allow_oracle", False):
        event("entered-python-cli")
        os._exit(79)

    import notebooklm

    class Context:
        def __init__(self):
            self.calls = 0
            self.sources = self

        async def __aenter__(self):
            event("open")
            return self

        async def __aexit__(self, *args):
            event("close")

        async def list(self, notebook, *, strict):
            assert notebook == "synthetic-mapped-notebook" and strict is True
            self.calls += 1
            event(f"inventory:{self.calls}")
            if scenario.get("pause_second") and self.calls == 2:
                import asyncio
                for _ in range(200):
                    if (root / "release-sdk").is_file():
                        break
                    await asyncio.sleep(0.01)
                else:
                    raise AssertionError("test did not release the SDK barrier")
            mode = scenario["observations"][self.calls-1]
            if mode == "missing":
                return []
            if mode == "timeout":
                raise TimeoutError("test private SDK detail")
            return [SimpleNamespace(id="synthetic-source", title=scenario["title"], is_ready=mode=="ready")]

        async def wait_until_ready(self, notebook, source, **kwargs):
            assert notebook == "synthetic-mapped-notebook" and source == "synthetic-source"
            event("wait")
            if scenario.get("fail_wait"):
                from notebooklm.exceptions import SourceProcessingError
                raise SourceProcessingError(source_id=source)
            return SimpleNamespace(id=source, is_ready=True)

        async def add_file(self, *args, **kwargs):
            event("unexpected-upload")
            raise AssertionError

        async def delete(self, *args, **kwargs):
            event("unexpected-delete")
            raise AssertionError

    notebooklm.NotebookLMClient.from_storage = staticmethod(lambda **kwargs: Context())
"""


@pytest.fixture(scope="module")
def isolated_installed_sdk(tmp_path_factory):
    root = tmp_path_factory.mktemp("mapped-cleanup-venv")
    root.chmod(0o700)
    source = Path(sys.executable).absolute().parent.parent
    runtime = root / "wheel"
    shutil.copytree(source, runtime, symlinks=True, ignore=shutil.ignore_patterns("__pycache__"))
    # venv console scripts contain an original absolute interpreter. Relocate
    # only the named compatibility sibling while keeping trusted wheel lookup.
    shim = runtime / "bin" / "ai-memory-python"
    script = shim.read_bytes().split(b"\n", 1)
    shim.write_bytes(b"#!" + os.fsencode(runtime / "bin" / "python") + b"\n" + script[1])
    private_site = runtime / Path(sysconfig.get_path("purelib")).relative_to(source)
    (private_site / "sitecustomize.py").write_text(FAKE_SDK)
    assert (runtime / "bin" / "ai-memory").read_bytes()[:4] == b"\x7fELF"
    return runtime


def seed(root, *, deadline=0):
    root.mkdir(mode=0o700)
    archive = root / "archive.sqlite"
    with Store(archive) as store:
        store.set_setting("notebook_id", "synthetic-mapped-notebook")
        store.set_setting("archive_instance_id", "aa" * 16)
        store.set_setting("receipt_key", "bb" * 32)
        store.ingest(conversation(external_id="synthetic-mapped"))
        builder = SegmentBuilder(store)
        builder.build()
        segment, revision = store.connection.execute("SELECT id,revision FROM segments").fetchone()
        text = builder.render_outbound(segment)
        store.save_outbound(segment, revision, text)
        title = f"{segment}-r{revision}-{snapshot_sha256(text)[:16]}.md"
        with store.connection:
            store.attest_source("synthetic-source", segment, revision)
            store.connection.execute("INSERT INTO source_map VALUES(?,'synthetic-source',?)", (segment, revision))
            store.connection.execute(
                """INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id,next_attempt)
                   VALUES(?,?,?,'cleanup','synthetic-source',?)""", (segment, revision, title, deadline),
            )
        out = store.workspace / "sync"
        out.mkdir(mode=0o700, parents=True)
        out.parent.chmod(0o700)
        work = out / title
        work.write_text(text)
        work.chmod(0o600)
    return archive, work


def invoke(runtime, root, archive, work, observations, *, oracle=False, fail_wait=False, compat=False):
    (root / "sdk-fixture.json").write_text(json.dumps({
        "title": work.name, "observations": observations, "allow_oracle": oracle, "fail_wait": fail_wait,
        "check_compatibility": compat,
    }))
    command = runtime / "bin" / ("ai-memory-python" if oracle else "ai-memory")
    result = subprocess.run(
        [command, "--db", archive, "sync"],
        env={"PATH": "/usr/bin:/bin", "HOME": str(root), "LC_ALL": "C.UTF-8"},
        cwd=root, input=b"", capture_output=True, timeout=15,
    )
    events = [json.loads(line) for line in (root / "sdk-events.jsonl").read_text().splitlines()]
    assert len({pid for _, pid in events}) == 1
    return result, [name for name, _ in events]


@pytest.mark.parametrize(
    "subscope, observations, stage, complete, events",
    [
        ("ready", ["ready", "ready"], "done", 1, ["open", "inventory:1", "inventory:2", "close"]),
        ("wait", ["unready", "unready"], "done", 1, ["open", "inventory:1", "inventory:2", "wait", "close"]),
        ("missing-first", ["missing"], "missing", 0, ["open", "inventory:1", "close"]),
        ("missing-second", ["ready", "missing"], "missing", 0, ["open", "inventory:1", "inventory:2", "close"]),
        ("timeout-second", ["ready", "timeout"], "cleanup", 0, ["open", "inventory:1", "inventory:2", "close"]),
        ("timeout-first", ["timeout"], "cleanup", 0, ["open", "inventory:1", "close"]),
        ("before-deadline", ["ready"], "cleanup", 0, ["open", "inventory:1", "close"]),
    ],
)
def test_installed_native_mapped_cleanup_uses_one_pinned_sdk(
    tmp_path, isolated_installed_sdk, subscope, observations, stage, complete, events,
):
    tmp_path.chmod(0o700)
    deadline = 4_102_444_800 if subscope == "before-deadline" else 0
    results = []
    for oracle in (False, True):
        root = tmp_path / ("oracle" if oracle else "native")
        db, work = seed(root, deadline=deadline)
        result, actual = invoke(isolated_installed_sdk, root, db, work, observations, oracle=oracle)
        assert result.returncode == (0 if complete else 1), result.stdout
        if subscope in {"missing-second", "timeout-second"}:
            assert result.stderr.startswith(b"Sync SEG-001: ")
            assert int(result.stderr.split(b"retry at ")[1].split()[0]) > 0
            assert result.stderr.endswith(b" (attempt 1)\n")
            assert b"test private SDK detail" not in result.stderr
        else:
            assert result.stderr == b""
        assert actual == events
        report = json.loads(result.stdout)
        assert report["completed"] == complete
        assert report["deferred"] == int(subscope == "before-deadline")
        assert report["status"]["sync_status"] == ("up_to_date" if complete else "pending")
        assert work.exists() is (not complete)
        assert report["status"]["sources"] == 1
        with closing(sqlite3.connect(db)) as conn:
            job = conn.execute("SELECT stage,attempts,error,next_attempt FROM sync_jobs").fetchone()
            assert job[0] == stage
            assert conn.execute("SELECT COUNT(*) FROM source_receipts").fetchone() == (1,)
            assert conn.execute("SELECT COUNT(*) FROM source_map").fetchone() == (1,)
            assert conn.execute("SELECT COUNT(*) FROM registered_sources").fetchone() == (0,)
            assert conn.execute("PRAGMA foreign_key_check").fetchall() == []
            if subscope == "timeout-second":
                assert job[1] == 1 and "timeout" in job[2].lower()
            if subscope.startswith("missing"):
                assert conn.execute("SELECT value FROM checkpoints WHERE key LIKE 'remote-absence:%'").fetchall() == [('"cleanup"',)]
            normalized = (job[:3], report)
            # Independent invocations have different monotonic wall timestamps;
            # all visible state and every non-time journal field must match.
            for item in report["status"]["last_verified_remote"]["managed_sources"]:
                item.pop("verified_at")
            for error in [*report["blocked"], *report["status"]["sync_errors"]]:
                error.pop("next_attempt", None)
            results.append((actual, normalized))
    assert results[0] == results[1]


def test_installed_native_mapped_cleanup_refuses_same_binding_after_external_aba(
    tmp_path, isolated_installed_sdk,
):
    tmp_path.chmod(0o700)
    root = tmp_path / "native"
    db, work = seed(root)
    events = root / "sdk-events.jsonl"
    (root / "sdk-fixture.json").write_text(json.dumps({
        "title": work.name, "observations": ["ready", "ready"], "pause_second": True,
    }))
    command = isolated_installed_sdk / "bin" / "ai-memory"
    with subprocess.Popen(
        [command, "--db", db, "sync"],
        env={"PATH": "/usr/bin:/bin", "HOME": str(root), "LC_ALL": "C.UTF-8"},
        cwd=root, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    ) as process:
        try:
            for _ in range(200):
                if events.is_file() and '"inventory:2"' in events.read_text():
                    break
                time.sleep(0.01)
            else:
                pytest.fail("the installed native SDK did not reach the second inventory barrier")
            with closing(sqlite3.connect(db)) as writer, writer:
                writer.execute("INSERT INTO settings VALUES('notebook_identity','{}')")
                writer.commit()
                writer.execute("DELETE FROM settings WHERE key='notebook_identity'")
        finally:
            (root / "release-sdk").touch()
        stdout, _ = process.communicate(timeout=10)
        assert process.returncode == 1
    assert json.loads(stdout)["error"]["code"] == "native_cleanup_unconfirmed"
    assert work.is_file()
    with closing(sqlite3.connect(db)) as conn:
        assert conn.execute("SELECT stage,attempts,error FROM sync_jobs").fetchall() == [("cleanup", 0, None)]
        assert conn.execute("SELECT COUNT(*) FROM source_receipts").fetchone() == (1,)
        assert conn.execute("SELECT COUNT(*) FROM source_map").fetchone() == (1,)
    observed = [json.loads(line) for line in events.read_text().splitlines()]
    assert len({pid for _, pid in observed}) == 1
    assert [name for name, _ in observed][:3] == ["open", "inventory:1", "inventory:2"]
    assert not any(name.startswith(("unexpected", "entered-python")) for name, _ in observed)



def test_terminal_readiness_failure_retains_mapping_but_revokes_ready_authority(
    tmp_path, isolated_installed_sdk,
):
    tmp_path.chmod(0o700)
    root = tmp_path / "native"
    db, work = seed(root)
    observed, events = invoke(
        isolated_installed_sdk, root, db, work, ["ready", "unready"], fail_wait=True,
    )
    assert observed.returncode == 1 and work.is_file()
    assert events == ["open", "inventory:1", "inventory:2", "wait", "close"]
    report = json.loads(observed.stdout)
    assert report["completed"] == 0 and report["blocked"][0]["reason"] == "processing_failed"
    assert report["status"]["last_verified_remote"]["eligible_sources"] == 0
    with closing(sqlite3.connect(db)) as conn:
        assert conn.execute(
            "SELECT stage,attempts,error,new_source_id FROM sync_jobs"
        ).fetchall() == [("cleanup", 1, "processing_failed", "synthetic-source")]
        assert conn.execute("SELECT remote_state FROM source_receipts").fetchall() == [("unready",)]
        assert conn.execute("SELECT source_id FROM source_map").fetchall() == [("synthetic-source",)]


@pytest.mark.parametrize("missing", ["sync", "workspace"])
def test_installed_cleanup_missing_workspace_reaches_compatibility_before_lease(
    tmp_path, isolated_installed_sdk, missing,
):
    tmp_path.chmod(0o700)
    root = tmp_path / "native"
    db, work = seed(root)
    shutil.rmtree(work.parent if missing == "sync" else work.parent.parent)
    # The test seed owns its private lock path; remove it once while nothing
    # runs so the fixture can witness any premature lease creation.
    Path(f"{db}.sync.lock").unlink()
    observed, events = invoke(
        isolated_installed_sdk, root, db, work, ["ready", "ready"], compat=True,
    )
    assert observed.returncode == 0 and observed.stderr == b""
    assert events == ["fallback-before-lease", "open", "inventory:1", "inventory:2", "close"]
    assert json.loads(observed.stdout)["completed"] == 1
    assert not work.exists() and not work.parent.exists()
    with closing(sqlite3.connect(db)) as conn:
        assert conn.execute("SELECT stage FROM sync_jobs").fetchall() == [("done",)]


@pytest.mark.parametrize("unsafe", ["sync", "workspace"])
def test_unsafe_present_cleanup_workspace_does_not_fall_back(
    tmp_path, isolated_installed_sdk, unsafe,
):
    tmp_path.chmod(0o700)
    root = tmp_path / "native"
    db, work = seed(root)
    target = work.parent if unsafe == "sync" else work.parent.parent
    shutil.rmtree(target)
    target.symlink_to(root / "does-not-exist", target_is_directory=True)
    Path(f"{db}.sync.lock").unlink()
    (root / "sdk-fixture.json").write_text(json.dumps({
        "title": work.name, "observations": [], "check_compatibility": False,
    }))
    command = isolated_installed_sdk / "bin" / "ai-memory"
    observed = subprocess.run(
        [command, "--db", db, "sync"],
        env={"PATH": "/usr/bin:/bin", "HOME": str(root), "LC_ALL": "C.UTF-8"},
        cwd=root, input=b"", capture_output=True, timeout=15,
    )
    assert observed.returncode == 1
    assert json.loads(observed.stdout)["error"]["code"] == "operation_failed"
    assert target.is_symlink()
    assert not Path(f"{db}.sync.lock").exists() and not (root / "sdk-events.jsonl").exists()
    with closing(sqlite3.connect(db)) as conn:
        assert conn.execute("SELECT stage FROM sync_jobs").fetchall() == [("cleanup",)]


@pytest.mark.parametrize("width", [54, 100])
@pytest.mark.parametrize("second", ["ready", "timeout"])
def test_installed_mem_sync_owns_mapped_cleanup_without_python_cli(
    tmp_path, isolated_installed_sdk, width, second,
):
    import fcntl
    import pty
    import select
    import struct
    import termios

    tmp_path.chmod(0o700)
    root = tmp_path / "ui"
    archive, work = seed(root)
    old_blob = work.read_bytes()
    with closing(sqlite3.connect(archive)) as db:
        old_fields = db.execute("SELECT source_id,segment_id,revision,masking_policy,sha256 FROM source_receipts").fetchall()
    (root / "sdk-fixture.json").write_text(json.dumps({
        "title": work.name, "observations": ["ready", second], "pause_second": True,
    }))
    master, tty = pty.openpty()
    fcntl.ioctl(tty, termios.TIOCSWINSZ, struct.pack("HHHH", 30, width, 0, 0))
    child = subprocess.Popen(
        [isolated_installed_sdk / "bin" / "mem", "--db", archive], cwd=root,
        env={"TERM": "xterm-256color", "HOME": str(root), "PATH": os.defpath, "LC_ALL": "C.UTF-8"},
        stdin=tty, stdout=tty, stderr=tty,
    )
    def until(needle):
        data = bytearray()
        end = time.monotonic() + 10
        while needle not in data and time.monotonic() < end and child.poll() is None:
            if select.select([master], [], [], 0.05)[0]:
                data.extend(os.read(master, 8192))
        assert needle in data, bytes(data[-4096:])
        return bytes(data)

    try:
        until(b"> ")
        os.write(master, b"/sync\r")
        frame = until(b"q/Esc hide; Ctrl-X stop")
        assert b"Memory | manual sync" in frame
        assert b"ACK" not in frame and b"KiB" not in frame
        if b"Running" not in frame:
            until(b"Running")
        (root / "release-sdk").touch()
        if second == "ready":
            until("Sync completed · 1 cleanup job.".encode())
        else:
            rendered = until(b"Sync engine failed or has pending work")
            assert b"1 cleanup job" not in rendered
    finally:
        if child.poll() is None:
            child.kill()
            child.wait(timeout=10)
        os.close(master)
        os.close(tty)
    assert work.exists() == (second != "ready")
    if work.exists():
        assert work.read_bytes() == old_blob
    events = [json.loads(row) for row in (root / "sdk-events.jsonl").read_text().splitlines()]
    names = [kind for kind, _pid in events]
    assert names[:3] == ["open", "inventory:1", "inventory:2"]
    if second == "ready":
        assert names[3:] == ["close"]
    else:
        assert names[3:] in (["close"], [])
    assert len({pid for _kind, pid in events}) == 1
    with closing(sqlite3.connect(archive)) as db:
        expected = ("done", 0, None) if second == "ready" else ("cleanup", 1, "timeout")
        assert db.execute("SELECT stage,attempts,error FROM sync_jobs").fetchall() == [expected]
        assert db.execute("SELECT snapshot FROM outbound_revisions").fetchall() == [(old_blob,)]
        assert db.execute("SELECT source_id,segment_id,revision,masking_policy,sha256 FROM source_receipts").fetchall() == old_fields
        assert db.execute("SELECT count(*) FROM source_map").fetchone() == (1,)
        assert db.execute("SELECT remote_state FROM source_receipts").fetchone() == ("ready",)


def test_prompt_worker_stale_binding_refuses_before_sdk_and_compatible_replay_keeps_pid(tmp_path, isolated_installed_sdk):
    import hashlib

    tmp_path.chmod(0o700)
    root = tmp_path / "worker"
    archive, work = seed(root)
    info = archive.stat()
    digest = hashlib.sha256()
    with closing(sqlite3.connect(archive)) as db:
        for key, val in db.execute(
            "SELECT key,value FROM settings WHERE key IN('notebook_id','storage_path','notebook_identity',"
            "'notebook_login_profile','docs_web_session','tui_auto_sync','cold_archive_plan') ORDER BY key"
        ):
            digest.update(key.encode() + b"\0" + val.encode() + b"\0")
    packet = dict(version=1, path=str(archive), dev=info.st_dev, ino=info.st_ino,
                  instance="aa" * 16, binding=digest.hexdigest())
    (root / "sdk-fixture.json").write_text(json.dumps({
        "title": work.name, "observations": ["ready", "ready"],
    }))
    env = {"HOME": str(root), "PATH": os.defpath, "LC_ALL": "C.UTF-8"}
    bad = json.dumps({**packet, "binding": "0" * 64}).encode()
    worker = isolated_installed_sdk / "bin" / "ai-memory"
    result = subprocess.run([worker, "--native-prompt-sync-worker"], env=env, cwd=root,
                            input=bad, capture_output=True, timeout=10)
    assert result.returncode != 0
    assert not (root / "sdk-events.jsonl").exists()
    assert work.exists()
    with closing(sqlite3.connect(archive)) as db:
        assert db.execute("SELECT stage FROM sync_jobs").fetchall() == [("cleanup",)]

    # Remove the native path's work directory to force an effect-free
    # decline. The same PID must receive the original exact byte sequence.
    shutil.rmtree(work.parent)
    bindir = root / "bin"
    bindir.mkdir(mode=0o700)
    cli, fallback = bindir / "ai-memory", bindir / "mem-python"
    shutil.copy2(worker, cli)
    fallback.write_text(f"#!{sys.executable}\n"
        "import os, stat, sys, json\n"
        "assert stat.S_ISFIFO(os.fstat(0).st_mode)\n"
        "assert sys.argv[1:] == ['--native-prompt-sync-worker']\n"
        "sys.stdout.write(json.dumps([os.getpid(), os.getpgrp(), sys.stdin.buffer.read().hex()]))\n")
    fallback.chmod(0o700)
    exact = b"  " + json.dumps(packet, indent=2).encode() + b"\n"
    proc = subprocess.Popen([cli, "--native-prompt-sync-worker"], env=env, cwd=root,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, process_group=0)
    output, stderr = proc.communicate(exact, timeout=10)
    assert proc.returncode == 0, (output, stderr)
    assert json.loads(output) == [proc.pid, proc.pid, exact.hex()]
