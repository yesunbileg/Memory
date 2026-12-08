"""Serialize sync and notebook-binding changes for one archive."""

import fcntl
import os
from contextlib import contextmanager
from contextvars import ContextVar
from pathlib import Path

_HELD_ARCHIVE_LOCKS = ContextVar("memory_held_archive_locks", default=())


def current_archive_lock_fd(path):
    """Borrow the current caller's cooperative lock FD for a synchronous worker."""
    lock_path = Path(str(Path(path).expanduser().resolve()) + ".sync.lock")
    for held_path, lease in reversed(_HELD_ARCHIVE_LOCKS.get()):
        if held_path == lock_path and lease[0] is not None:
            return lease[0]
    return None


class ArchiveBusyError(RuntimeError):
    pass


@contextmanager
def archive_lock(path: Path | str):
    """Hold the existing sync lock nonblockingly until the operation finishes.

    Callers must acquire this before reading notebook configuration. This lock
    is intentionally nonreentrant, including separate handles in one process.
    The stable lock file is never unlinked, so other workers share its inode.
    """
    lock_path = Path(str(Path(path).expanduser().resolve()) + ".sync.lock")
    fd = os.open(lock_path, os.O_RDWR | os.O_CREAT | os.O_CLOEXEC | os.O_NOFOLLOW, 0o600)
    try:
        os.fchmod(fd, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as exc:
            raise ArchiveBusyError("Another archive operation or sync worker is active") from exc
        lease = [fd]
        active = _HELD_ARCHIVE_LOCKS.set((*_HELD_ARCHIVE_LOCKS.get(), (lock_path, lease)))
        try:
            yield
        finally:
            lease[0] = None
            _HELD_ARCHIVE_LOCKS.reset(active)
            fcntl.flock(fd, fcntl.LOCK_UN)
    finally:
        os.close(fd)
