"""Single local process for a fresh Markdown claim and its SDK registration."""

import fcntl
import json
import os
import select
import signal
import sqlite3
import subprocess
from contextlib import ExitStack, contextmanager, suppress

from .outbound_policy import OUTBOUND_POLICY
from .privacy import snapshot_sha256
from .rust_catalog import _BridgeError
from .rust_sync_attempt_binding import AttemptBinding
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer
from .rust_sync_register_upload import _SOURCE_ID

_LEGACY_CLAIM = object()


class MarkdownLease:
    def __init__(self, register, finish_body, registration_authorized=lambda: True, *,
                 run_result_witness=None):
        self._register = register
        self.finish_body = finish_body
        self.registration_authorized = registration_authorized
        self.run_result_witness = run_result_witness

    def __call__(self, packet):
        return self._register(packet)


def _dispose(process):
    try:
        if process.poll() is None:
            with suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGKILL)
        process.wait()
    finally:
        process.stdout.close()


def _receive(process, limit, deadline):
    fd = process.stdout.fileno()
    if not select.select([fd], [], [], deadline)[0]:
        raise _BridgeError("rust_claim_timeout")
    return os.read(fd, limit)


def _empty_packet(name, resources):
    fd = os.memfd_create(name, os.MFD_ALLOW_SEALING | os.MFD_CLOEXEC)
    resources.callback(os.close, fd)
    return fd


def _fill_packet(fd, packet):
    with os.fdopen(fd, "wb", closefd=False) as sink:
        sink.write(packet)
    fcntl.fcntl(fd, getattr(fcntl, "F_ADD_SEALS", 1033), 0x0F)


class _Slot:
    def __init__(self, process, sender, callback):
        self.process = process
        self.sender = sender
        self.callback = callback
        self.reusable = False


class MarkdownWriterPool:
    """A two-row lease within one already exclusively locked queue drain."""

    def __init__(self, *, pair=True):
        self._pair = pair
        self._spare = None

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def close(self):
        if self._spare is not None:
            *_, resources = self._spare
            self._spare = None
            resources.close()

    @contextmanager
    def reserve(self, owner, binding, request):
        binary, _, lock, _ = owner
        key = (owner, binding)
        if self._spare is not None:
            existing, process, sender, second_claim, second_callback, resources = self._spare
            if key == existing and process.poll() is None:
                self._spare = None
                with resources:
                    try:
                        _fill_packet(second_claim, request)
                    except (OSError, ValueError):
                        resources.close()
                        yield None  # Second slot never signaled.
                        return
                    try:
                        os.write(sender, b"S")
                    except OSError:
                        resources.close()
                        yield False
                        return
                    yield _Slot(process, sender, second_callback)
                return
            self.close()
        with ExitStack() as resources:
            try:
                request_fd = _seal_packet(request, "memory-claim-markdown")
                resources.callback(os.close, request_fd)
                callback = _empty_packet("memory-register-upload", resources)
                second = ()
                if self._pair:
                    second = (
                        _empty_packet("memory-claim-markdown", resources),
                        _empty_packet("memory-register-upload", resources),
                    )
                gate, sender = os.pipe2(os.O_CLOEXEC)
                resources.callback(os.close, sender)
                try:
                    args = (request_fd, gate, callback, *second)
                    process = subprocess.Popen(
                        [str(binary), "--claim-markdown-upload", *(str(fd) for fd in args)],
                        stdin=lock,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.DEVNULL,
                        pass_fds=args,
                        env={"PATH": os.defpath, "LC_ALL": "C"},
                        start_new_session=True,
                    )
                finally:
                    # The parent only writes commands; keep no extra read end
                    # that would hide a child exit from the writer.
                    os.close(gate)
            except (OSError, ValueError):
                resources.close()
                yield None
                return
            resources.callback(_dispose, process)
            slot = _Slot(process, sender, callback)
            yield slot
            if second and slot.reusable:
                self._spare = (key, process, sender, *second, resources.pop_all())


@contextmanager
def claim_markdown(store, job, raw, sha, old, prior, notebook_id, pool=None, *,
                   attempt_binding=_LEGACY_CLAIM):
    """Bound claim is fail-closed; explicit None never permits legacy fallback."""
    bound = attempt_binding is not _LEGACY_CLAIM
    binding_packet = None
    # A retained marker is never reusable as a new pending claim, including
    # when no native binary is installed. A02 owns explicit attempt retirement.
    try:
        retained = store.connection.execute(
            "SELECT 1 FROM main.checkpoints WHERE key='markdown-attempt-binding:'||?",
            (job["id"],),
        ).fetchone() is not None
    except sqlite3.Error:
        retained = True
    if retained:
        yield False
        return
    if bound:
        if not isinstance(attempt_binding, AttemptBinding) or old:
            yield False
            return
        try:
            binding_packet = attempt_binding.packet(store, job, raw, sha, notebook_id, prior)
        except Exception:
            binding_packet = None
        if binding_packet is None:
            yield False
            return
    def binding_valid():
        return not bound or attempt_binding.valid(committed=True)

    if (
        OUTBOUND_POLICY != 4
        or job["stage"] != "pending"
        or job["new_source_id"] is not None
        or job["old_source_ids"] != "[]"
        or job["prior_source_ids"] is not None
        or job["failure_phase"] is not None
        or job["error"] is not None
        or job["attempts"] != 0
        or job["next_attempt"] != 0
        or any(type(x) is not str or not _SOURCE_ID.fullmatch(x) for x in (*old, *prior))
        or len(old) > 49
        or len(prior) >= (50 if old else 49)
        or len(set(old)) != len(old)
        or len(set(prior)) != len(prior)
    ):
        yield False if bound else None
        return
    db = store.connection
    if (
        store.get_setting("notebook_id") != notebook_id
        or db.execute(
            """SELECT EXISTS(SELECT 1 FROM main.settings WHERE key IN
                    ('cold_archive_enabled','notebook_source_names'))
                OR EXISTS(SELECT 1 FROM temp.sqlite_schema)
                OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key='markdown-upload-name:'||?)
                OR EXISTS(SELECT 1 FROM main.legacy_job_snapshots WHERE job_id=?)""",
            (job["id"], job["id"]),
        ).fetchone()[0]
        or (owner := borrow_archive_writer(store)) is None
    ):
        yield False if bound else None
        return

    def binding():
        value = db.execute("SELECT value FROM main.settings WHERE key='notebook_id'").fetchone()
        return snapshot_sha256(value[0] if value is not None else "")

    binary, path, lock, identity = owner
    notebook = binding()
    old_json, prior_json = json.dumps(old), json.dumps(prior)
    request = json.dumps(
        dict(
            version=2 if bound else 1,
            **({"attempt_binding": binding_packet} if bound else {}),
            archive=str(path),
            device=identity[0],
            inode=identity[1],
            job_id=job["id"],
            segment=job["segment_id"],
            revision=job["revision"],
            title=job["title"],
            old_sources=old_json,
            prior_sources=prior_json,
            snapshot_sha256=sha,
            notebook_sha256=notebook,
            masking_policy=OUTBOUND_POLICY,
        ),
        separators=(",", ":"),
    ).encode("ascii")
    if len(request) > _MAX_PACKET:
        yield False if bound else None
        return

    # Bound sessions may not share a prewarmed legacy slot or cross accounts.
    if bound and pool is not None:
        pool.close()
    scope = pool if pool is not None and not bound else MarkdownWriterPool(pair=False)
    with scope.reserve(owner, notebook, request) as slot:
        if slot is None or slot is False:
            yield False if bound else slot
            return
        process, sender, callback_fd = slot.process, slot.sender, slot.callback
        try:
            vote = _receive(process, 1, 0.75)
        except (_BridgeError, OSError, ValueError):
            # The claim may exist after loss of the first response.
            vote = None
        if vote == b"X":
            yield False
            return

        try:
            info = _private(path)
            valid = (info.st_dev, info.st_ino) == identity and binding() == notebook
            valid = valid and binding_valid() and bool(
                db.execute(
                    """SELECT 1 FROM main.sync_jobs j
                   JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
                   JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
                   WHERE j.id=? AND j.segment_id=? AND j.revision=? AND j.title=?
                     AND j.stage='uploading' AND j.new_source_id IS NULL
                     AND j.attempts=0 AND j.next_attempt=0 AND j.error IS NULL AND j.failure_phase IS NULL
                     AND j.old_source_ids=? AND j.prior_source_ids=?
                     AND s.state IN ('open','sealed') AND s.content_hash<>''
                     AND o.masking_policy=? AND o.sha256=? AND o.snapshot=?""",
                    (
                        job["id"],
                        job["segment_id"],
                        job["revision"],
                        job["title"],
                        old_json,
                        prior_json,
                        OUTBOUND_POLICY,
                        sha,
                        raw,
                    ),
                ).fetchone()
            )
        except (OSError, sqlite3.Error, ValueError):
            valid = False
        if not valid:
            yield False
            return

        used = False
        finished = False
        callback_source = None

        active = True

        def registration_authorized():
            return active and not finished and binding_valid() if bound else True

        def followup(packet):
            nonlocal used, callback_source
            if bound and (used or not registration_authorized()):
                return b'{"version":1,"status":"conflict"}\n'
            if used:
                raise _BridgeError("rust_claim_callback_reused")
            used = True
            callback_source = json.loads(packet)["source"]
            try:
                if binding() != notebook or not binding_valid():
                    # Explicit conflict, not a lost ACK that might allow a body
                    # on a previously registered ID under a changed session.
                    if bound:
                        return b'{"version":1,"status":"conflict"}\n'
                    raise _BridgeError("rust_claim_binding_changed")
                _fill_packet(callback_fd, packet)
                os.write(sender, b"C")
                # The dedicated Rust response is at most one short record.
                collect = bytearray()
                while b"\n" not in collect and len(collect) < 128:
                    chunk = _receive(process, 128 - len(collect), 0.75)
                    if not chunk:
                        raise _BridgeError("rust_claim_callback_no_receipt")
                    collect.extend(chunk)
                receipt = bytes(collect)
                # A late first acknowledgment can precede the actual receipt.
                return receipt[1:] if vote is None and receipt.startswith((b"A", b"B")) else receipt
            except (OSError, ValueError, sqlite3.Error):
                raise _BridgeError("rust_claim_callback_no_receipt") from None

        def finish_body(source, *, failure=None):
            nonlocal finished
            if bound and (not active or not used or not binding_valid()):
                return False
            if vote == b"A":  # An older bundled clock has no third transition.
                return False if bound else None
            if finished or source != callback_source:
                return False
            command = {None: b"F", "timeout": b"T", "network_error": b"N"}.get(failure)
            if command is None:
                return False
            finished = True
            try:
                os.write(sender, command)
                settle_vote = _receive(process, 1, 0.75)
            except (_BridgeError, OSError, ValueError):
                settle_vote = None
            # A provider ACK is not a ledger ACK. Re-open no remote path,
            # even if the child was killed before or after the local commit.
            try:
                info = _private(path)
                durable = (
                    (info.st_dev, info.st_ino) == identity
                    and binding() == notebook
                    and binding_valid()
                    and db.execute(
                        """SELECT 1 FROM main.sync_jobs j
                           JOIN main.registered_sources r ON r.source_id=j.new_source_id
                           JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
                           JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
                           WHERE j.id=? AND j.segment_id=? AND j.revision=? AND j.title=?
                             AND j.stage=? AND j.new_source_id=?
                             AND j.old_source_ids=? AND j.prior_source_ids=?
                             AND j.next_attempt=0 AND j.attempts=0 AND j.error IS ? AND j.failure_phase IS ?
                             AND s.state IN ('open','sealed') AND s.content_hash<>''
                             AND o.masking_policy=? AND o.sha256=? AND o.snapshot=?""",
                        (
                            job["id"],
                            job["segment_id"],
                            job["revision"],
                            job["title"],
                            "processing" if failure is not None else "registered",
                            source,
                            old_json,
                            prior_json,
                            failure,
                            "finalize_uncertain" if failure is not None else None,
                            OUTBOUND_POLICY,
                            sha,
                            raw,
                        ),
                    ).fetchone()
                    is not None
                )
                # Reuse never relies on a guessed/lost process acknowledgment.
                slot.reusable = not bound and durable and settle_vote == b"F" and vote == b"B"
                return durable and binding_valid()
            except (OSError, sqlite3.Error, ValueError):
                return False

        def run_result_witness(source):
            # Report only the exact authorized request and callback identity
            # retained in this lease. Never adopt a newly read marker or ID.
            if source is None or source != callback_source:
                return None
            return dict(title=job["title"], snapshot_sha256=sha,
                        prior_sources=prior_json, old_sources=old_json,
                        source=source, attempt_binding=binding_packet)

        try:
            yield MarkdownLease(followup, finish_body, registration_authorized,
                                run_result_witness=run_result_witness)
        finally:
            active = False
