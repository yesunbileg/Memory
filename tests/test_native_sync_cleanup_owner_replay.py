"""Ordinary sync local receipt acceptance, using only an offline synthetic archive.

Run against exact built sources with AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN.
No real provider object is constructed or called, and every remote mutation
is an explicit test failure. This is a cleanup receipt gate, not full Rust.
"""

import fcntl
import json
import os
import re
import stat
from pathlib import Path

import pytest

from ai_memory import notebook
from ai_memory import rust_sync_finish_cleanup as native
from ai_memory.archive_lock import current_archive_lock_fd
from ai_memory.cli import sync_archive
from ai_memory.privacy import snapshot_sha256
from ai_memory.rust_catalog import _BridgeError
from ai_memory.store import Store

pytestmark = pytest.mark.skipif(
    not hasattr(os, "memfd_create"), reason="Linux installed sync owner protocol"
)

SOURCE = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"
SEGMENT = "SEG-001"
NOTEBOOK = "fixture-notebook-offline"
TEXT = "# Synthetic archive\n\nNo network or private data.\n"
TITLE = f"{SEGMENT}-r1-{snapshot_sha256(TEXT)[:16]}.md"


class OfflineInventory:
    def __init__(self):
        self.observations = 0
        self.closed = 0

    async def list_sources(self):
        self.observations += 1
        return [{"id": SOURCE, "title": TITLE, "ready": True}]

    async def close(self):
        self.closed += 1

    async def _unexpected(self, *_args, **_kwargs):
        pytest.fail("ordinary cleanup must not call a provider mutation or poll")

    upload = upload_tracked = delete = add_document = refresh_document = wait_ready = _unexpected


def _scope(store):
    db = store.connection
    return tuple(
        tuple(tuple(row) for row in db.execute(f"SELECT * FROM {table} ORDER BY 1"))
        for table in ("source_map", "source_receipts", "sync_jobs", "outbound_revisions")
    )


def _stage(store):
    return store.connection.execute(
        "SELECT stage,error,failure_phase,next_attempt FROM sync_jobs WHERE segment_id=?",
        (SEGMENT,),
    ).fetchone()[:]


@pytest.mark.asyncio
@pytest.mark.parametrize("lost", ["without_commit", "after_commit"])
async def test_cleanup_owned_handoff_never_repeats_or_falls_back(tmp_path, monkeypatch, lost):
    configured = os.environ.get("AI_MEMORY_RUST_LIVE_SYNC_TEST_BIN")
    if not configured:
        pytest.skip("supply actual built Rust sync helper")
    helper = Path(configured).resolve(strict=True)
    archive = tmp_path / "archive.sqlite"
    remote = OfflineInventory()
    monkeypatch.setattr(notebook, "NotebookLMAdapter", lambda *a, **kw: remote)
    monkeypatch.setattr(native.rust_live_sync_clock, "_binary", lambda: helper)
    original = native._run_local_rust
    launches = []
    python_sql = []

    with Store(archive) as seeded:
        seeded.set_setting("notebook_id", NOTEBOOK)
        db = seeded.connection
        with db:
            db.execute(
                "INSERT INTO segments(id,state,revision,created_at,content_hash)"
                " VALUES(?,'sealed',1,'2026-12-07','fixture')",
                (SEGMENT,),
            )
            seeded.save_outbound(SEGMENT, 1, TEXT)
            seeded.attest_source(SOURCE, SEGMENT, 1)
            db.execute("INSERT INTO source_map VALUES(?,?,1)", (SEGMENT, SOURCE))
            db.execute(
                "INSERT INTO sync_jobs(segment_id,revision,title,stage,new_source_id)"
                " VALUES(?,1,?,'cleanup',?)",
                (SEGMENT, TITLE, SOURCE),
            )

    def dispatch(argv, **kwargs):
        if argv[1:] == ["--cleanup-detach-capability-v4"]:
            binary_fd, = kwargs["pass_fds"]
            assert argv[0] == f"/proc/self/fd/{binary_fd}"
            selected, installed = os.fstat(binary_fd), helper.stat()
            assert (selected.st_dev, selected.st_ino) == (installed.st_dev, installed.st_ino)
            return original(argv, **kwargs)
        assert len(argv) == 3 and argv[1] == "--finish-sync-cleanup"
        fd = int(argv[2])
        if argv[0] == str(helper):
            assert kwargs["pass_fds"] == (fd,)
        else:
            binary_fd, = (item for item in kwargs["pass_fds"] if item != fd)
            assert argv[0] == f"/proc/self/fd/{binary_fd}"
            assert kwargs["pass_fds"] == (fd, binary_fd)
            selected = os.fstat(binary_fd)
            installed = helper.stat()
            assert (selected.st_dev, selected.st_ino) == (installed.st_dev, installed.st_ino)
        owner_fd = kwargs["inherited_stdin"]
        assert owner_fd == current_archive_lock_fd(archive)
        opened = os.fstat(owner_fd)
        named = Path(f"{archive}.sync.lock").stat()
        assert (opened.st_dev, opened.st_ino) == (named.st_dev, named.st_ino)
        assert opened.st_uid == os.geteuid() and stat.S_IMODE(opened.st_mode) == 0o600
        assert fcntl.fcntl(fd, getattr(fcntl, "F_GET_SEALS", 1034)) & 15 == 15
        packet = json.loads(os.pread(fd, 48 * 1024, 0))
        after = archive.stat()
        assert (packet["archive"], packet["device"], packet["inode"]) == (
            str(archive),
            after.st_dev,
            after.st_ino,
        )
        assert (packet["segment"], packet["revision"], packet["source"], packet["title"]) == (
            SEGMENT,
            1,
            SOURCE,
            TITLE,
        )
        launches.append(packet)
        if len(launches) == 1 and lost == "without_commit":
            raise _BridgeError("synthetic outcome loss before any known commit")
        response = original(argv, **kwargs)
        assert json.loads(response) == {"version": 1, "status": "committed"}
        if len(launches) == 1:
            raise _BridgeError("synthetic outcome loss after confirmed local commit")
        return response

    monkeypatch.setattr(native, "_run_local_rust", dispatch)
    with Store(archive, existing=True) as active:
        active.connection.set_trace_callback(python_sql.append)
        original_scope = _scope(active)
        result = await sync_archive(active)
        stage = "cleanup" if lost == "without_commit" else "done"
        assert (result["completed"], result["deferred"]) == (
            (0, 1) if stage == "cleanup" else (1, 0)
        )
        assert _stage(active) == (stage, None, None, 0)
        assert len(launches) == 1
        current_scope = _scope(active)
        assert current_scope[0] == original_scope[0]
        assert current_scope[3] == original_scope[3]
        assert len(current_scope[1]) == len(current_scope[2]) == 1

    with Store(archive, existing=True) as reopened:
        reopened.connection.set_trace_callback(python_sql.append)
        result = await sync_archive(reopened)
        assert not result["blocked"] and result["deferred"] == 0
        assert result["completed"] == int(lost == "without_commit")
        assert _stage(reopened) == ("done", None, None, 0)
        assert len(_scope(reopened)[1]) == len(_scope(reopened)[2]) == 1
        assert _scope(reopened)[0] == original_scope[0]
        assert _scope(reopened)[3] == original_scope[3]

    assert remote.observations >= 2 and remote.closed == 2
    assert len(launches) == (2 if lost == "without_commit" else 1)
    done = re.compile(r"\bUPDATE\s+(?:MAIN\.)?SYNC_JOBS\b.*\bSTAGE\s*=\s*'DONE'", re.I | re.S)
    assert not any(done.search(sql) for sql in python_sql), (
        "portable end-of-cleanup write was executed after native admission"
    )
