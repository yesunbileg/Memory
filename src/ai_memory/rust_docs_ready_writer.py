"""Qualified local owner for already-ready, exact Google Docs inventory."""

import json
import math
import os
import sqlite3
import struct
import subprocess
import time
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
from pathlib import Path

from ._native_helpers import bundled_helper
from .notebook import NotebookLMError
from .outbound_policy import OUTBOUND_POLICY
from .privacy import snapshot_sha256
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_claim_markdown import _dispose, _empty_packet, _fill_packet, _receive
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer

_QUERY = Path(__file__).with_name("docs-ready-inventory.sql").read_text(encoding="utf-8")
_SCOPE_KEYS = ("docs_web_session", "notebook_id", "notebook_identity", "storage_path")
_HOLD = """SELECT 1 FROM checkpoints
    WHERE (key>='remote-absence:' AND key<'remote-absence:~')
       OR (key>='sync-attempt-account-v1:' AND key<'sync-attempt-account-v1:~')
    LIMIT 1"""
_CAPABILITY = "--docs-ready-writer-capability-v1"
_CAPABILITY_REPLY = b"memory-docs-ready-writer-v1\n"


@dataclass(frozen=True)
class PackagedDocsObservation:
    owner: tuple
    binding: tuple
    helper_stamp: tuple


def _helper_stamp(binary):
    if bundled_helper("memory-rust-sync-clock") != binary:
        return None
    st = binary.lstat()
    if st.st_nlink != 1:
        return None
    return _stat_stamp(st)


def _stat_stamp(st):
    return st.st_dev, st.st_ino, st.st_size, st.st_mode, st.st_uid, st.st_ctime_ns


@contextmanager
def _pinned_helper(binary, stamp):
    fd = os.open(binary, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK)
    try:
        if _stat_stamp(os.fstat(fd)) != stamp or _helper_stamp(binary) != stamp:
            raise ValueError("Docs inventory helper changed")
        yield fd
    finally:
        os.close(fd)


def begin_packaged_docs_observation(store):
    """Select a known capable package before any dispatch or provider read."""
    owner = borrow_archive_writer(store, docs=True)
    if owner is None:
        return None
    binary = owner[0]
    try:
        stamp = _helper_stamp(binary)
        if not stamp:
            return None
        # No archive path, trusted lock or packet is passed to this probe.
        with _pinned_helper(binary, stamp) as binary_fd:
            raw = _run_local_rust(
                [f"/proc/self/fd/{binary_fd}", _CAPABILITY],
                child_errors=set(), pass_fds=(binary_fd,), response_limit=64, timeout=0.75,
            )
        if raw != _CAPABILITY_REPLY or _helper_stamp(binary) != stamp:
            return None
    except (OSError, ValueError, _BridgeError):
        return None
    binding = tuple(_binding(store.connection))
    if binding[0] is None or binding[1] is None:
        return None
    return PackagedDocsObservation(owner, binding, stamp)


def refresh_packaged_ready_docs(store, observation, sources):
    """Use the one-shot Rust transaction and retain its durable ACK fence."""
    if observation is None:
        return None
    try:
        if (
            borrow_archive_writer(store, docs=True) != observation.owner
            or _helper_stamp(observation.owner[0]) != observation.helper_stamp
        ):
            raise _fail()
    except (OSError, ValueError):
        raise _fail() from None
    return refresh_ready_docs(
        store, list(observation.binding), sources, observation=observation,
    )


def _binding(db):
    scope = dict(
        db.execute(
            """SELECT key,value FROM settings
           WHERE key IN ('docs_web_session','notebook_id','notebook_identity','storage_path')"""
        )
    )
    return [snapshot_sha256(scope[key]) if key in scope else None for key in _SCOPE_KEYS]


class ReadyDocsLease:
    """At most two sealed observations under one locked publisher session."""

    def __init__(self):
        self.resources = None
        self.owner = None
        self.slots = ()
        self.process = None
        self.sender = None
        self.confirmed = False

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def close(self):
        if self.resources is not None:
            resources, self.resources = self.resources, None
            resources.close()
        self.owner = None
        self.slots = ()
        self.process = None
        self.sender = None
        self.confirmed = False

    def prewarm(self, owner):
        if self.process is not None and self.owner == owner and self.slots:
            if self.process.poll() is None:
                return
        self.close()
        binary, _, lock, _ = owner
        with ExitStack() as cleanup:
            try:
                slots = tuple(
                    _empty_packet("memory-docs-ready-inventory", cleanup) for _ in range(2)
                )
                gate, sender = os.pipe2(os.O_CLOEXEC)
                cleanup.callback(os.close, sender)
                try:
                    args = (gate, *slots)
                    child = subprocess.Popen(
                        [
                            str(binary),
                            "--refresh-sync-docs-ready-session",
                            *(str(fd) for fd in args),
                        ],
                        pass_fds=args,
                        stdin=lock,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.DEVNULL,
                        env={"PATH": os.defpath, "LC_ALL": "C"},
                        start_new_session=True,
                    )
                finally:
                    os.close(gate)
            except (OSError, ValueError):
                return
            cleanup.callback(_dispose, child)
            self.owner, self.process, self.sender = owner, child, sender
            self.slots = slots
            self.resources = cleanup.pop_all()

    def send(self, owner, packet):
        """None only before dispatch; any uncertain signal requires durable proof."""
        if self.owner != owner or self.process is None or not self.slots:
            return None
        try:
            if not self.confirmed:
                greeting = _receive(self.process, 96, 0.75)
                if greeting != b"memory-docs-ready-session-v1\n":
                    self.close()
                    return None
                self.confirmed = True
            fd, *unused = self.slots
            _fill_packet(fd, packet)
        except (OSError, ValueError, _BridgeError):
            self.close()
            return None
        self.slots = tuple(unused)
        try:
            if os.write(self.sender, b"R") != 1:
                raise _BridgeError("docs_ready_signal_unconfirmed")
            reply = _receive(self.process, 128, 0.75)
            if not reply.endswith(b"\n"):
                raise _BridgeError("docs_ready_reply_unconfirmed")
            return reply
        except (OSError, _BridgeError):
            self.close()
            raise


def begin_ready_docs_observation(store, lease=None):
    """Capture binding before the provider's single fresh inventory read."""
    if os.environ.get("AI_MEMORY_EXPERIMENT_DOCS_READY_WRITER") != "1":
        return None
    owner = borrow_archive_writer(store, docs=True)
    if owner is None:
        return None
    binding = _binding(store.connection)
    if binding[0] is None or binding[1] is None:
        return None
    # A retained marker already excludes the fast writer. Keep its pre-read
    # binding witness and recheck the marker after inventory as before.
    if lease is not None and not store.connection.execute(_HOLD).fetchone():
        lease.prewarm(owner)
    return binding


def _snapshot(db):
    return [tuple(row) for row in db.execute(_QUERY, (OUTBOUND_POLICY,))]


def _fail():
    return NotebookLMError(
        "The native Docs inventory refresh was not confirmed. The existing evidence was retained."
    )


def refresh_ready_docs(store, binding, sources, lease=None, *, observation=None):
    """True on exact durable refresh, None only before selecting the writer."""
    if binding is None:
        return None
    db = store.connection
    if _binding(db) != binding:
        raise _fail()
    if db.execute(_HOLD).fetchone():
        return None
    rows = _snapshot(db)
    if not 1 <= len(rows) <= 50 or len({row[1] for row in rows}) != len(rows):
        return None
    for segment, source, revision, document, digest, prior in rows:
        # Also fences previously unattested and unready current rows.
        remote = sources.get(source)
        if (
            type(segment) is not str
            or type(source) is not str
            or type(revision) is not int
            or not document
            or not digest
            or type(prior) not in {float, int}
            or remote is None
            or remote.get("ready") is not True
            or remote.get("drive_document_id") != document
        ):
            return None
    owner = borrow_archive_writer(store, docs=True)
    if observation is not None and owner != observation.owner:
        raise _fail()
    if owner is None:
        return None
    binary, path, lock, identity = owner
    observed = time.time()
    if not math.isfinite(observed) or any(not row[-1] < observed for row in rows):
        return None
    expected = [list(row[:-1]) for row in rows]
    request_rows = [
        [*key, int.from_bytes(struct.pack(">d", row[-1]), "big")]
        for key, row in zip(expected, rows, strict=True)
    ]
    packet = json.dumps(
        dict(
            version=1,
            archive=str(path),
            device=identity[0],
            inode=identity[1],
            binding=binding,
            observed_bits=int.from_bytes(struct.pack(">d", observed), "big"),
            masking_policy=OUTBOUND_POLICY,
            rows=request_rows,
        ),
        separators=(",", ":"),
    ).encode("ascii")
    if len(packet) > _MAX_PACKET:
        return None
    fd = None
    if lease is None:
        try:
            fd = _seal_packet(packet, "memory-docs-ready-inventory")
        except (OSError, ValueError):
            return None
    try:
        if lease is not None:
            raw = lease.send(owner, packet)
            if raw is None:
                return None
        elif observation is None:
            raw = _run_local_rust(
                [str(binary), "--refresh-sync-docs-ready", str(fd)],
                child_errors=set(),
                inherited_stdin=lock,
                pass_fds=(fd,),
                response_limit=128,
                timeout=0.75,
            )
        else:
            with _pinned_helper(binary, observation.helper_stamp) as binary_fd:
                raw = _run_local_rust(
                    [f"/proc/self/fd/{binary_fd}", "--refresh-sync-docs-ready", str(fd)],
                    child_errors=set(),
                    inherited_stdin=lock,
                    pass_fds=(fd, binary_fd),
                    response_limit=128,
                    timeout=0.75,
                )
        reply = json.loads(
            raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if type(reply) is dict and reply == {"version": 1, "status": "conflict"}:
            raise _fail()
    except (OSError, ValueError, RecursionError, _BridgeError):
        # ACK is not the durable proof, including when delivery was lost.
        pass
    finally:
        if fd is not None:
            os.close(fd)
    try:
        after = _private(path)
        if (after.st_dev, after.st_ino) != identity or _binding(db) != binding:
            raise _fail()
        durable = _snapshot(db)
        if durable != [(*row, observed) for row in expected]:
            raise _fail()
    except (OSError, ValueError, sqlite3.Error):
        raise _fail() from None
    return True
