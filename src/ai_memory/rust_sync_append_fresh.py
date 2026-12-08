"""WAL-owner handshake for immutable, never-dispatched snapshot batches."""

import fcntl
import json
import os
import select
import signal
import sqlite3
import subprocess
from contextlib import suppress

from ._native_helpers import bundled_helper
from .privacy import MASKING_POLICY, snapshot_sha256
from .revisions import OutboundSnapshotConflict
from .rust_sync_direct_reconciliation import capture_inventory_binding
from .rust_sync_finish_cleanup import _private, _seal_packet, borrow_archive_writer

_CAP = 4 * 1024 * 1024
_MAX_ROWS = 50


def _fill_and_seal(fd, data):
    with os.fdopen(fd, "wb", closefd=False) as target:
        target.write(data)
    # Linux F_ADD_SEALS: seal, shrink, grow, write.
    fcntl.fcntl(fd, getattr(fcntl, "F_ADD_SEALS", 1033), 0x0F)


def _durable(db, expected):
    for segment, revision, title, content_hash, raw in expected:
        row = db.execute(
            """SELECT j.title,j.stage,j.new_source_id,j.old_source_ids,j.prior_source_ids,
                      j.attempts,j.next_attempt,j.error,j.failure_phase,
                      o.masking_policy,o.sha256,o.snapshot,s.content_hash
               FROM main.sync_jobs j
               JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
               JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
               WHERE j.segment_id=? AND j.revision=?""",
            (segment, revision),
        ).fetchone()
        if row is None or tuple(row) != (
            title,
            "pending",
            None,
            "[]",
            None,
            0,
            0,
            None,
            None,
            MASKING_POLICY,
            snapshot_sha256(raw),
            raw,
            content_hash,
        ):
            return False
    return bool(expected)


class AppendWriter:
    def __init__(self, store, path, identity, process, descriptors, batch, sender, native_files, witness):
        self.store = store
        self.path = path
        self.identity = identity
        self.process = process
        self.descriptors = descriptors
        self.batch = batch
        self.sender = sender
        self.native_files = native_files
        self.witness = witness
        self.file_scope_unavailable = False
        self.verified_witness = False

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def close(self):
        if self.process is not None:
            _close(self.process, self.descriptors)
            self.process = None

    def claim(self, candidates, prepare, write, *, wait_for_startup=False):
        """Use this worker once, releasing it before any portable fallback."""
        try:
            result = self._claim(candidates, prepare, write, wait_for_startup=wait_for_startup)
            if result is None and self.verified_witness:
                from .sync import SnapshotError

                raise SnapshotError("Native outbound snapshot preparation was not confirmed")
            return result
        finally:
            self.close()

    def _verify_initial(self, prepare, output, segment, revision, content_hash):
        from .segments import SegmentBuilder
        from .sync import SnapshotError, SyncEngine

        engine = getattr(prepare, "__self__", None)
        if (
            self.witness is None
            or type(engine) is not SyncEngine
            or type(engine.builder) is not SegmentBuilder
            or getattr(prepare, "__func__", None) is not SyncEngine._prepare_snapshot_contract
            or getattr(engine.builder.render_outbound, "__func__", None)
               is not SegmentBuilder._render_outbound_contract
        ):
            return None
        packet = json.dumps(
            dict(segment=segment, revision=revision, content_hash=content_hash),
            separators=(",", ":"),
        ).encode("ascii")
        _fill_and_seal(self.witness, packet)
        # This signals a read/validation only. No commit authority is sent.
        os.write(self.sender, b'W')
        if not select.select([output], [], [], 0.75)[0]:
            raise TimeoutError
        outcome = os.read(output, 1)
        if outcome == b'M':
            raise SnapshotError("Segment changed before its snapshot was validated")
        if outcome == b'N':
            return None
        if outcome != b'V':
            raise EOFError
        self.verified_witness = True
        # Once V is observed, an application/formatter/oracle failure cannot
        # look like a pre-admission channel failure at the caller.
        try:
            rendered = engine._prepare_native_verified_snapshot(segment, revision)
            if rendered is None:
                raise SnapshotError("Native outbound snapshot preparation was not confirmed")
            return rendered
        except SnapshotError:
            raise
        except Exception:
            raise SnapshotError("Native outbound snapshot preparation was not confirmed") from None

    def _claim(self, candidates, prepare, write, *, wait_for_startup):
        db = self.store.connection
        process, path, identity = self.process, self.path, self.identity
        if process is None or db.in_transaction:
            return None
        batch, sender = self.batch, self.sender
        output = process.stdout.fileno()
        try:
            wait = 0.75 if wait_for_startup else 0
            if self.witness is None:
                if not _recv(output, b"I", wait):
                    return None
            else:
                if not select.select([output], [], [], wait)[0]:
                    return None
                hello = os.read(output, 1)
                if hello != b"I":
                    self.file_scope_unavailable = hello == b"U"
                    return None
            os.write(sender, b"S")
            if not _recv(output, b"R", 0.75):
                return None
        except (OSError, ValueError):
            return None
        expected = []
        gate_sent = False
        reply = b""
        try:
            # Rust has acquired BEGIN IMMEDIATE but hasn't changed anything. Read
            # and render from one freshly opened snapshot on the owner connection.
            db.execute("BEGIN")
            try:
                entries = list(candidates())
                fresh = [(row, previous) for row, previous in entries if previous is None]
                if not 1 <= len(fresh) <= _MAX_ROWS or any(
                    previous is not None
                    and previous["stage"] in ("pending", "blocked")
                    and not previous["new_source_id"]
                    for _, previous in entries
                ):
                    return None
                items = []
                size = 0
                for row, _ in fresh:
                    segment, revision = row["id"], row["revision"]
                    if (
                        row["state"] not in ("open", "sealed")
                        or not segment.startswith("SEG-")
                        or not (number := segment[4:]).isascii()
                        or not number.isdigit()
                        or db.execute(
                            "SELECT 1 FROM outbound_revisions WHERE segment_id=? AND revision=?",
                            (segment, revision),
                        ).fetchone()
                    ):
                        return None
                    rendered = None
                    if len(fresh) == 1:
                        try:
                            rendered = self._verify_initial(
                                prepare, output, segment, revision, row["content_hash"]
                            )
                        except (OSError, EOFError, ValueError):
                            # Definitive pre-C decline only; release the owner
                            # before reopening the original validation path.
                            return None
                    if rendered is None:
                        _, text, title = prepare(segment, revision)
                    else:
                        text, title = rendered
                    if not text.startswith("---\nschema: 2\n"):
                        return None
                    raw = text.encode("utf-8")
                    size += len(raw)
                    if size > _CAP:
                        return None
                    items.append(
                        dict(
                            segment=segment,
                            revision=revision,
                            content_hash=row["content_hash"],
                            title=title,
                            text=text,
                        )
                    )
                    expected.append((segment, revision, title, row["content_hash"], raw))
                data = json.dumps(
                    dict(items=items), ensure_ascii=False, separators=(",", ":")
                ).encode()
                if len(data) > _CAP:
                    return None
                if not self.native_files:
                    for item in items:
                        write(item["title"], item["text"], segment_id=item["segment"])
                _fill_and_seal(batch, data)
            finally:
                db.rollback()
            # R is only a readiness receipt: the child cannot mutate SQLite
            # without C. An already reaped child therefore leaves only the
            # immutable staged files, which the portable writer can reuse.
            if process.poll() is not None:
                return None
            # Once C is attempted, an absent acknowledgement cannot rule out
            # a commit. Never repeat this append in Python after that point.
            gate_sent = True
            os.write(sender, b"C")
            process.wait(timeout=0.75)
            if self.native_files:
                reply = process.stdout.read(129)
        except (OSError, ValueError, OverflowError, subprocess.TimeoutExpired):
            if not gate_sent:
                raise
        # Resolve the sole writer before observing its durable result. Never
        # return to the portable path after the commit signal was attempted.
        self.close()
        try:
            info = _private(path)
            if (info.st_dev, info.st_ino) != identity:
                return False
            if _durable(db, expected):
                return True
        except (OSError, sqlite3.Error, ValueError):
            return False
        for segment, *_ in expected:
            if reply == f"X{segment}\n".encode("ascii"):
                raise OutboundSnapshotConflict(segment)
        return False


def _recv(fd, exact, timeout):
    return bool(select.select([fd], [], [], timeout)[0]) and os.read(fd, 1) == exact


def _close(process, descriptors):
    for fd in reversed(descriptors):
        os.close(fd)
    if process is not None:
        try:
            if process.poll() is None:
                with suppress(ProcessLookupError):
                    os.killpg(process.pid, signal.SIGKILL)
            process.wait()
        finally:
            process.stdout.close()


def _helper_stamp(info):
    return info.st_dev, info.st_ino, info.st_size, info.st_mode, info.st_uid, info.st_ctime_ns


def prepare_append_writer(store, *, require_inventory=False, native_files=False, exact_witness=False):
    """Start only the local reader/handshake, not the archive transaction."""
    if MASKING_POLICY != 3:
        return None
    db = store.connection
    # Avoid launching a writer for unchanged/warm archives or every existing
    # pending migration. This check only qualifies a candidate for the real
    # scan while the Rust connection holds the sole WAL writer lock.
    if not db.execute(
        """SELECT 1 FROM segments s
           WHERE s.state IN ('open','sealed') AND s.content_hash<>''
             AND (NOT ? OR EXISTS(SELECT 1 FROM source_map))
             AND NOT EXISTS(SELECT 1 FROM sync_jobs j WHERE j.segment_id=s.id AND j.revision=s.revision)
             AND NOT EXISTS(SELECT 1 FROM source_map m WHERE m.segment_id=s.id AND m.revision=s.revision)
           LIMIT 1""",
        (require_inventory,),
    ).fetchone():
        return None
    if (
        db.execute(
            """SELECT EXISTS(SELECT 1 FROM main.settings WHERE key='cold_archive_enabled')
                OR EXISTS(SELECT 1 FROM temp.sqlite_schema)"""
        ).fetchone()[0]
        or (owner := borrow_archive_writer(store)) is None
    ):
        return None
    binary, path, lock, identity = owner
    exact_witness = exact_witness and native_files
    request = dict(version=3 if exact_witness else 2 if native_files else 1, archive=str(path),
                   device=identity[0], inode=identity[1])
    if native_files:
        binding = capture_inventory_binding(db)[2]
        try:
            notebook, archive_id = (json.loads(value) if value is not None else None
                                    for value in binding[:2])
        except (ValueError, TypeError, RecursionError):
            return None
        if (type(notebook) is not str or not notebook or type(archive_id) is not str
                or not archive_id or binding[4] is not None):
            return None
        request["binding"] = binding
    meta = json.dumps(request, separators=(",", ":")).encode("ascii")
    if len(meta) > 48 * 1024:
        return None
    descriptors = []
    process = None
    try:
        if bundled_helper("memory-rust-sync-clock") != binary:
            return None
        stamp = _helper_stamp(binary.lstat())
        executable_fd = os.open(
            binary, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC,
        )
        descriptors.append(executable_fd)
        opened = os.fstat(executable_fd)
        if (
            opened.st_nlink != 1
            or _helper_stamp(opened) != stamp
            or bundled_helper("memory-rust-sync-clock") != binary
            or _helper_stamp(binary.lstat()) != stamp
        ):
            _close(process, descriptors)
            return None
        header = _seal_packet(meta, "memory-append-owner")
        descriptors.append(header)
        batch = os.memfd_create("memory-append-batch", os.MFD_ALLOW_SEALING | os.MFD_CLOEXEC)
        descriptors.append(batch)
        witness = None
        if exact_witness:
            witness = os.memfd_create("memory-append-witness", os.MFD_ALLOW_SEALING | os.MFD_CLOEXEC)
            descriptors.append(witness)
        gate, sender = os.pipe2(os.O_CLOEXEC)
        descriptors.extend((gate, sender))
        process = subprocess.Popen(
            [f"/proc/self/fd/{executable_fd}", "--append-fresh-outbound",
             str(header), str(gate), str(batch), *([str(witness)] if witness is not None else [])],
            stdin=lock,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            pass_fds=(executable_fd, header, gate, batch, *([witness] if witness is not None else [])),
            start_new_session=True,
            env={"PATH": os.defpath, "LC_ALL": "C"},
        )
        return AppendWriter(store, path, identity, process, descriptors, batch, sender, native_files, witness)
    except (OSError, ValueError, OverflowError):
        _close(process, descriptors)
        return None


def append_fresh(store, candidates, prepare, write, *, native_files=False):
    """A declined capability may fall back only before a possible commit."""
    file_scope_unavailable = False
    for native_file_owner, exact_witness in (
        ((True, True), (True, False), (False, False))
        if native_files
        else ((False, False),)
    ):
        if native_file_owner and file_scope_unavailable:
            continue
        worker = prepare_append_writer(
            store, native_files=native_file_owner, exact_witness=exact_witness
        )
        if worker is None:
            continue
        result = worker.claim(candidates, prepare, write, wait_for_startup=True)
        if result is not None:
            return result
        file_scope_unavailable = worker.file_scope_unavailable
    return None
