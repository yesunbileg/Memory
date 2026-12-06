"""Conservative cutover evidence; never substitutes for an enforced writer boundary."""

import hashlib
import json
import os
import re
import socket
import sqlite3
import stat
import struct
from contextlib import closing
from dataclasses import dataclass
from pathlib import Path
from typing import NoReturn

from .diagnostics import PublicInputError
from .store import _validate_archive


class WriterAdmissionRefused(RuntimeError):
    """A fixed, content-free refusal code."""


@dataclass(frozen=True, repr=False)
class WriterWitness:
    """Internal comparison witness, not enrollment or permission to repoint."""

    _identity: tuple[int, int, str]
    _digest: bytes


def _identity(info):
    if (
        not stat.S_ISREG(info.st_mode)
        or stat.S_IMODE(info.st_mode) != 0o600
        or info.st_nlink != 1
        or info.st_uid != os.geteuid()
    ):
        raise WriterAdmissionRefused("archive_identity_unverified")
    return info.st_dev, info.st_ino


def _hash_cell(digest, value):
    # SQLite TEXT can legally contain NUL. SQL quote()/iterdump() can omit
    # what follows it. Hash framed Python values exactly and preserve types.
    if value is None:
        tag, data = b"n", b""
    elif isinstance(value, str):
        tag, data = b"t", value.encode()
    elif isinstance(value, bytes):
        tag, data = b"b", value
    elif isinstance(value, int):
        tag, data = b"i", struct.pack("!q", value)
    elif isinstance(value, float):
        tag, data = b"f", struct.pack("!d", value)
    else:
        raise WriterAdmissionRefused("archive_state_unverified")
    digest.update(tag)
    digest.update(struct.pack("!Q", len(data)))
    digest.update(data)


def _hash_rows(digest, rows):
    for row in rows:
        digest.update(b"R")
        for value in row:
            _hash_cell(digest, value)


def _identifier(name):
    return '"' + name.replace('"', '""') + '"'


def _state(db):
    digest = hashlib.sha256(b"ai-memory-writer-witness-v1\0")
    _validate_archive(db)
    _hash_rows(digest, db.execute("PRAGMA main.user_version"))
    _hash_rows(digest, db.execute("PRAGMA main.application_id"))
    _hash_rows(
        digest,
        db.execute("SELECT type,name,tbl_name,sql FROM main.sqlite_schema ORDER BY type,name"),
    )
    for schema, table, kind, _, without_rowid, _ in db.execute(
        "SELECT * FROM pragma_table_list ORDER BY schema,name"
    ):
        if schema != "main" or table == "sqlite_schema":
            continue
        if kind != "table" or without_rowid:
            raise WriterAdmissionRefused("archive_state_unverified")
        columns = db.execute("SELECT name,hidden FROM pragma_table_xinfo(?, 'main')", (table,))
        if any(name.lower() == "_rowid_" or hidden for name, hidden in columns):
            raise WriterAdmissionRefused("archive_state_unverified")
        digest.update(b"T")
        _hash_cell(digest, table)
        _hash_rows(
            digest, db.execute(f"SELECT _rowid_,* FROM main.{_identifier(table)} ORDER BY _rowid_")
        )
    return digest.digest()


def capture_writer_witness(path: Path) -> WriterWitness:
    """Capture the local archive's committed SQLite state, including its WAL.

    The caller must select a private existing archive. This read-only,
    pinned snapshot cannot prove other users are fenced, and SQLite may
    coordinate normal WAL sidecars while reading. It returns no raw rows.
    """
    try:
        path = Path(path).absolute()
        before = _identity(path.lstat())
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
            db.execute("PRAGMA trusted_schema=OFF")
            db.execute("PRAGMA query_only=ON")
            version_before = db.execute("PRAGMA main.data_version").fetchone()
            db.execute("BEGIN")
            row = db.execute(
                "SELECT value FROM main.settings WHERE key='archive_instance_id'"
            ).fetchone()
            archive_id = json.loads(row[0]) if row is not None else None
            if not isinstance(archive_id, str) or re.fullmatch("[0-9a-f]{32}", archive_id) is None:
                raise WriterAdmissionRefused("archive_identity_unverified")
            digest = _state(db)
            # The read transaction pins its old view. Check the change counter
            # only after leaving it, on the same connection, so commits across
            # the audit cannot turn a stale snapshot into a current witness.
            db.rollback()
            if db.execute("PRAGMA main.data_version").fetchone() != version_before:
                raise WriterAdmissionRefused("archive_state_unverified")
        if _identity(path.lstat()) != before:
            raise WriterAdmissionRefused("archive_identity_unverified")
        return WriterWitness((*before, archive_id), digest)
    except (OSError, sqlite3.Error, PublicInputError, UnicodeError, ValueError, TypeError):
        raise WriterAdmissionRefused("archive_state_unverified") from None


def require_writer_activation(peer: socket.socket) -> NoReturn:
    """Refuse existing routes even if a kernel-authenticated peer is distinct.

    A distinct UID is necessary for this planned deployment shape, but alone
    does not prove every old route has drained or the new archive cannot be
    reopened outside the service. There is no activated service route here.
    """
    credentials = struct.Struct("3i")
    try:
        if peer.family != socket.AF_UNIX or not hasattr(socket, "SO_PEERCRED"):
            raise WriterAdmissionRefused("writer_peer_unverified")
        pid, uid, _ = credentials.unpack(
            peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, credentials.size)
        )
        if pid <= 0 or uid < 0:
            raise WriterAdmissionRefused("writer_peer_unverified")
    except (OSError, struct.error):
        raise WriterAdmissionRefused("writer_peer_unverified") from None
    if uid == os.geteuid():
        raise WriterAdmissionRefused("writer_uid_not_isolated")
    raise WriterAdmissionRefused("writer_access_boundary_unverified")


def require_writer_rollback(
    path: Path, witness: WriterWitness, *, acknowledged_write: bool = False
) -> NoReturn:
    """Do not roll back if a successor write could be lost or access is unfenced."""
    if acknowledged_write:
        raise WriterAdmissionRefused("new_state_requires_reconciliation")
    current = capture_writer_witness(path)
    if current._identity != witness._identity:
        raise WriterAdmissionRefused("archive_identity_unverified")
    if current._digest != witness._digest:
        raise WriterAdmissionRefused("new_state_requires_reconciliation")
    raise WriterAdmissionRefused("writer_access_boundary_unverified")
