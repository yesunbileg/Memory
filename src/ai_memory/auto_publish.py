"""Wake a bounded NotebookLM publisher after a local capture commits."""

import asyncio
import fcntl
import os
import sqlite3
import subprocess
import sys
import time
from contextlib import contextmanager, suppress
from pathlib import Path

from .archive_lock import ArchiveBusyError
from .diagnostics import failure_code
from .sync_activity import observed_archive_file_identity

STARTED_AT = "automatic_sync_started_at"
DEBOUNCE = 600
_STOP_REASONS = {"auth_required", "docs_web_auth_required", "outbound_snapshot_conflict"}


@contextmanager
def _lock(path: Path, suffix: str, *, nonblocking=False):
    fd = os.open(str(path) + suffix, os.O_RDWR | os.O_CREAT | os.O_CLOEXEC | os.O_NOFOLLOW, 0o600)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | (fcntl.LOCK_NB if nonblocking else 0))
        except BlockingIOError:
            yield None
        else:
            yield fd
    finally:
        os.close(fd)


def archive_is_current(store) -> bool:
    """Stop automatic work when the archive path no longer names its opened file."""
    expected = store.telemetry_file_identity
    return expected is not None and observed_archive_file_identity(store.path) == expected


def kick_sync(store) -> None:
    """Wake one detached worker. Scheduler errors never undo local capture."""
    with suppress(OSError, RuntimeError, ValueError, sqlite3.Error):
        if (
            not archive_is_current(store)
            or not store.get_setting("notebook_id")
            or store.get_setting("tui_auto_sync", False) is not True
        ):
            return
        with _lock(store.path, ".publish-request.lock"):
            if store.auto_sync_due() is None:
                return
            with _lock(store.path, ".publish-worker.lock", nonblocking=True) as owner:
                if owner is None or not archive_is_current(store):
                    return
                device, inode = store.telemetry_file_identity
                subprocess.Popen(
                    [
                        sys.executable,
                        "-m",
                        "ai_memory.auto_publish",
                        str(store.path),
                        str(owner),
                        str(device),
                        str(inode),
                    ],
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    start_new_session=True,
                    pass_fds=(owner,),
                )


async def _publish(store, owner: int) -> None:
    from .cli import sync_archive

    try:
        while True:
            with _lock(store.path, ".publish-request.lock"):
                if not archive_is_current(store):
                    return
                due = store.auto_sync_due()
                if not archive_is_current(store):
                    return
                if due is None:
                    # Serialize the idle decision with capture's next wake-up.
                    os.close(owner)
                    owner = -1
                    return
                started = store.get_setting(STARTED_AT, 0)
                earliest = max(due, started + DEBOUNCE) if type(started) in (int, float) else due
            delay = earliest - time.time()
            if delay > 0:
                await asyncio.sleep(min(delay, 60))
                continue
            try:
                outcome = await sync_archive(store, automatic=True)
            except ArchiveBusyError:
                await asyncio.sleep(5)
                continue
            except Exception as exc:
                if failure_code(exc) in _STOP_REASONS:
                    return
                await asyncio.sleep(5)
            else:
                if outcome.get("automatic") == "stopped" or any(
                    item.get("reason") in _STOP_REASONS for item in outcome.get("blocked", ())
                ):
                    return
    finally:
        if owner >= 0:
            os.close(owner)


def main(path: str, owner: str, device: str, inode: str) -> None:
    from .store import Store

    expected = (int(device), int(inode))
    if observed_archive_file_identity(Path(path)) != expected:
        return
    with Store(path, existing=True) as store:
        if store.telemetry_file_identity == expected:
            asyncio.run(_publish(store, int(owner)))


if __name__ == "__main__":
    main(*sys.argv[1:])
