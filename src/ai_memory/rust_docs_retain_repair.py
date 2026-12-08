"""Clear an exactly observed retained Docs repair under the native archive lock."""

import json
import os
import sqlite3
import subprocess

from .privacy import snapshot_sha256
from .rust_docs_ready_writer import _helper_stamp, _pinned_helper
from .rust_sync_append_fresh import _close, _recv
from .rust_sync_finish_cleanup import _MAX_PACKET, _seal_packet, borrow_archive_writer
from .web_docs_transport import DocsReconciliationRequired

_BOUND_PART = """SELECT p.segment_id,p.part,s.revision,binding.value,notebook.value,
           p.source_id,c.value AS journal
    FROM main.google_docs_parts p JOIN main.segments s ON s.id=p.segment_id
    JOIN main.settings binding ON binding.key='docs_web_session'
    JOIN main.settings notebook ON notebook.key='notebook_id'
    JOIN main.checkpoints c ON c.key='docs-web:' || p.document_id
    WHERE p.document_id=? AND s.state IN ('open','sealed')"""


def capture_retained_repair(store, document_id, record):
    owner = borrow_archive_writer(store, docs=True)
    if owner is None:
        return None
    # This is the canonical record emitted by our repair writer. Legacy or
    # extended record shapes stay on the existing compatibility path.
    if list(record) != ["text", "repair", "repair_pending"] or record["repair"] is not True:
        return None
    if type(record["text"]) is not str or set(record["repair_pending"]) != {"before", "after"}:
        return None
    row = _bound(store, document_id)
    if row is None or not row[-2]:
        return None
    if row[-1] != json.dumps(record, ensure_ascii=False):
        return None
    dot = store.connection.execute(
        """SELECT 1 FROM segment_messages sm JOIN messages m ON m.id=sm.message_id
           JOIN conversations c ON c.id=m.conversation_id
           WHERE sm.segment_id=? AND c.platform='chatgpt'
           AND substr(c.external_id,1,4)='dot:'""",
        (row[0],),
    ).fetchone()
    if dot is not None:
        return None
    return owner, row, _stamp(store)


def _stamp(store):
    db = store.connection
    return db.total_changes, db.execute("PRAGMA main.data_version").fetchone()[0]


def _bound(store, document_id):
    try:
        row = store.connection.execute(_BOUND_PART, (document_id,)).fetchone()
    except sqlite3.Error:
        raise DocsReconciliationRequired("read_unavailable") from None
    return tuple(row) if row is not None else None


def adopt_retained_repair(store, document_id, record, remote_sha, revision, witness):
    owner, row, stamp = witness
    if (
        borrow_archive_writer(store, docs=True) != owner
        or _bound(store, document_id) != row
        or _stamp(store) != stamp
    ):
        raise DocsReconciliationRequired("journal_changed")
    binary, path, lock, (device, inode) = owner
    segment, part, generation, binding, notebook, source, journal = row
    if type(revision) is not int or not 0 <= revision < 2**63:
        raise DocsReconciliationRequired("read_unavailable")
    packet = json.dumps(
        dict(
            version=1,
            archive=str(path),
            device=device,
            inode=inode,
            document_id=document_id,
            source_id=source,
            segment=segment,
            part=part,
            generation=generation,
            docs_binding_sha256=snapshot_sha256(binding),
            notebook_binding_sha256=snapshot_sha256(notebook),
            journal_sha256=snapshot_sha256(journal),
            remote_sha256=remote_sha,
            remote_revision=revision,
        ),
        separators=(",", ":"),
    ).encode("ascii")
    if len(packet) > _MAX_PACKET:
        raise DocsReconciliationRequired("read_unavailable")
    descriptors = []
    process = None
    try:
        executable_stamp = _helper_stamp(binary)
        if not executable_stamp:
            raise DocsReconciliationRequired("read_unavailable")
        with _pinned_helper(binary, executable_stamp) as executable:
            fd = _seal_packet(packet, "memory-retain-repair")
            descriptors.append(fd)
            gate, sender = os.pipe2(os.O_CLOEXEC)
            descriptors.extend((gate, sender))
            process = subprocess.Popen(
                [f"/proc/self/fd/{executable}", "--adopt-docs-repair", str(fd), str(gate)],
                stdin=lock,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                pass_fds=(executable, fd, gate),
                start_new_session=True,
                env={"PATH": os.defpath, "LC_ALL": "C"},
            )
            output = process.stdout.fileno()
            prepared = _recv(output, b"P", 0.75)
            if (
                borrow_archive_writer(store, docs=True) != owner
                or _bound(store, document_id) != row
                or _stamp(store) != stamp
            ):
                raise DocsReconciliationRequired("journal_changed")
            if not prepared or os.write(sender, b"C") != 1 or not _recv(output, b"K", 0.75):
                raise DocsReconciliationRequired("read_unavailable")
            current = (
                *row[:-1],
                json.dumps({**record, "repair_pending": None}, ensure_ascii=False),
            )
            observed = _stamp(store)

            def verify():
                if (
                    borrow_archive_writer(store, docs=True) != owner
                    or _bound(store, document_id) != current
                    or _stamp(store) != observed
                ):
                    raise DocsReconciliationRequired("journal_changed")

            if observed[0] != stamp[0] or observed[1] == stamp[1]:
                raise DocsReconciliationRequired("read_unavailable")
            verify()
            if os.write(sender, b"F") != 1 or not _recv(output, b"A", 0.75):
                raise DocsReconciliationRequired("read_unavailable")
            verify()
    except (OSError, ValueError, sqlite3.Error):
        # In particular, a lost acknowledgement after C is not proof of a
        # failed commit. Stop here even if the exact postimage already exists.
        raise DocsReconciliationRequired("read_unavailable") from None
    finally:
        _close(process, descriptors)
