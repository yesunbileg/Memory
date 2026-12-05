"""Observe an active archive sync across processes without exposing chat content."""

import json
import math
import os
import re
import stat
import time
from contextlib import contextmanager
from itertools import islice
from pathlib import Path

from .private_io import write_private_text

_PHASES = {"prepare", "reconcile", "upload", "readiness", "cleanup"}
_SEGMENT = re.compile(r"SEG-[0-9]{3,}\Z")
_NO_STORE_IDENTITY = object()


def progress_fields(event):
    """Allowlist advisory counters, never identifiers or message content."""
    result = {}
    batch = event.get("batch_id")
    processed = event.get("tasks_processed")
    total = event.get("tasks_total")
    if (
        type(batch) is int
        and type(total) is int
        and type(processed) is int
        and 0 < batch < 2**53
        and 0 <= processed <= total < 2**53
        and total > 0
    ):
        result.update(batch_id=batch, tasks_processed=processed, tasks_total=total)
        completed = event.get("tasks_completed")
        if type(completed) is int and 0 <= completed <= processed:
            result["tasks_completed"] = completed
    for size_key, time_key in (
        ("upload_bytes_acknowledged", "upload_seconds"),
        ("docs_write_bytes_acknowledged", "docs_write_seconds"),
    ):
        size, seconds = event.get(size_key), event.get(time_key)
        if (
            type(size) is int
            and 0 < size < 2**53
            and type(seconds) in (int, float)
            and 0 <= seconds < 2**53
            and math.isfinite(seconds)
        ):
            result.update({size_key: size, time_key: seconds})
    return result


def _archive_path(db_path):
    return Path(db_path).expanduser().resolve()


def _stamp(info):
    return (info.st_dev, info.st_ino) if stat.S_ISREG(info.st_mode) else None


def _current_stamp(path):
    return _stamp(path.stat(follow_symlinks=False))


def observed_archive_file_identity(path):
    """Best-effort path observation for telemetry, not SQLite ownership proof."""
    try:
        return _current_stamp(path)
    except OSError:
        return None


def _process_start(pid):
    try:
        # The command field can contain spaces or parentheses.
        stat = Path(f"/proc/{pid}/stat").read_text()
        fields = stat[stat.rfind(")") + 2 :].split()
        return fields[19] if fields[0] != "Z" else None
    except (OSError, IndexError):
        return None


def _owns_lock(archive, pid):
    # Mere contention can be from an unrelated operation after the publisher
    # released its lock. Match the exact Linux flock owner and lock inode.
    lock_path = Path(f"{archive}.sync.lock")
    metadata = lock_path.stat(follow_symlinks=False)
    if not stat.S_ISREG(metadata.st_mode):
        return False
    expected = (os.major(metadata.st_dev), os.minor(metadata.st_dev), metadata.st_ino)
    with os.scandir(f"/proc/{pid}/fdinfo") as entries:
        for entry in islice(entries, 256):
            try:
                with open(entry.path, "rb") as info:
                    record = info.read(4097)
            except OSError:
                continue
            if len(record) > 4096:
                continue
            for line in record.splitlines():
                fields = line.split()
                if (
                    len(fields) != 9
                    or fields[0] != b"lock:"
                    or fields[2:6] != [b"FLOCK", b"ADVISORY", b"WRITE", str(pid).encode()]
                    or fields[7:] != [b"0", b"EOF"]
                ):
                    continue
                try:
                    major, minor, inode = fields[6].split(b":")
                    observed = (int(major, 16), int(minor, 16), int(inode, 10))
                except ValueError:
                    continue
                if observed == expected:
                    return _current_stamp(lock_path) == _stamp(metadata)
    return False


def read_sync_activity(db_path):
    """Return an active sync only while its exact process owns the archive lock."""
    try:
        archive = _archive_path(db_path)
        identity = _current_stamp(archive)
        if identity is None:
            return None
        data = json.loads(Path(f"{archive}.sync-progress.json").read_text())
        device, inode = data["archive_device"], data["archive_inode"]
        if type(device) is not int or type(inode) is not int or (device, inode) != identity:
            return None
        pid = data["pid"]
        start = data["process_start"]
        phase = data["phase"]
        started = data["started_at"]
        updated = data["updated_at"]
        segment = data.get("segment_id")
        if (
            type(pid) is not int
            or pid <= 0
            or not isinstance(start, str)
            or not start
            or _process_start(pid) != start
            or phase not in _PHASES
            or type(started) not in (int, float)
            or type(updated) not in (int, float)
            or (
                segment is not None
                and (not isinstance(segment, str) or not _SEGMENT.fullmatch(segment))
            )
            or not _owns_lock(archive, pid)
            or _process_start(pid) != start
            or _current_stamp(archive) != identity
        ):
            return None
        result = {
            "phase": phase,
            "started_at": started,
            "updated_at": updated,
            **progress_fields(data),
        }
        if data.get("automatic") is True:
            result["automatic"] = True
        if segment is not None:
            result["segment_id"] = segment
        return result
    except (OSError, RuntimeError, ValueError, TypeError, KeyError, AttributeError):
        return None


@contextmanager
def sync_activity(db_path, *, automatic=False, store_file_identity=_NO_STORE_IDENTITY):
    """Publish advisory phase updates while the caller holds the archive lock."""
    if store_file_identity is None:
        yield lambda _event: None
        return
    try:
        archive = _archive_path(db_path)
        descriptor = os.open(archive, os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW | os.O_NONBLOCK)
    except (OSError, RuntimeError):
        # Telemetry is advisory: missing/replaced archive paths must not
        # introduce a new failure path in the sync worker.
        yield lambda _event: None
        return
    try:
        try:
            identity = _stamp(os.fstat(descriptor))
        except OSError:
            identity = None
        if identity is None or (
            store_file_identity is not _NO_STORE_IDENTITY and store_file_identity != identity
        ):
            yield lambda _event: None
            return
        with _publish_activity(archive, identity, automatic) as publish:
            yield publish
    finally:
        os.close(descriptor)


@contextmanager
def _publish_activity(archive, identity, automatic):
    path = Path(f"{archive}.sync-progress.json")
    pid = os.getpid()
    process_start = _process_start(pid)
    started = time.time()

    def publish(event):
        phase = event.get("phase")
        if not process_start or not isinstance(phase, str) or phase not in _PHASES:
            return
        payload = {
            "phase": phase,
            **progress_fields(event),
            "pid": pid,
            "process_start": process_start,
            "archive_device": identity[0],
            "archive_inode": identity[1],
            "started_at": started,
            "updated_at": time.time(),
            "automatic": automatic,
        }
        segment = event.get("segment_id")
        if isinstance(segment, str) and _SEGMENT.fullmatch(segment):
            payload["segment_id"] = segment
        try:
            write_private_text(path, json.dumps(payload))
        except OSError:
            pass

    try:
        publish({"phase": "prepare"})
        yield publish
    finally:
        try:
            path.unlink(missing_ok=True)
        except OSError:
            pass
