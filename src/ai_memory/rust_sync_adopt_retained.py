"""Retained Markdown adoption and later link share one scoped Rust process."""

import json
import os
import sqlite3
import struct
import subprocess
from contextlib import ExitStack, contextmanager

from .privacy import MASKING_POLICY, snapshot_sha256
from .rust_catalog import _BridgeError
from .rust_sync_claim_markdown import _dispose, _empty_packet, _fill_packet, _receive
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer
from .rust_sync_register_upload import _SOURCE_ID


@contextmanager
def adopt_retained(store, job, source, old, text, notebook_id):
    """Yield the linked transport, False unknown, 'conflict', or None unsupported."""
    if (
        MASKING_POLICY != 3
        or job["stage"] not in ("uploading", "uncertain")
        or job["new_source_id"] is not None
        or not _SOURCE_ID.fullmatch(source)
        or store.get_setting("notebook_id") != notebook_id
    ):
        yield None
        return
    db = store.connection
    if (
        db.execute(
            """SELECT EXISTS(SELECT 1 FROM main.settings WHERE key IN
                    ('cold_archive_enabled','notebook_source_names'))
                OR EXISTS(SELECT 1 FROM temp.sqlite_schema)
                OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key='markdown-upload-name:'||?)""",
            (job["id"],),
        ).fetchone()[0]
        or (owner := borrow_archive_writer(store)) is None
    ):
        yield None
        return
    try:
        prior = json.loads(job["prior_source_ids"])
        previous = json.loads(job["old_source_ids"])
        retry_bits = int.from_bytes(struct.pack(">d", job["next_attempt"]), "big")
    except (TypeError, ValueError, OverflowError, RecursionError, struct.error):
        yield None
        return
    if any(
        type(group) is not list
        or len(group) > 50
        or any(
            type(key) is not str or not _SOURCE_ID.fullmatch(key) or key == source for key in group
        )
        for group in (prior, previous, old)
    ):
        yield None
        return

    binary, archive, lock, identity = owner

    def binding():
        row = db.execute("SELECT value FROM main.settings WHERE key='notebook_id'").fetchone()
        return snapshot_sha256(row[0] if row else "")

    notebook = binding()
    raw = text.encode("utf-8")
    sha = snapshot_sha256(raw)
    old_json = json.dumps(old)
    request = json.dumps(
        dict(
            version=1,
            archive=str(archive),
            device=identity[0],
            inode=identity[1],
            job_id=job["id"],
            segment=job["segment_id"],
            revision=job["revision"],
            title=job["title"],
            source=source,
            previous=job["old_source_ids"],
            old_sources=old_json,
            prior_sources=job["prior_source_ids"],
            status=job["stage"],
            failure=job["failure_phase"],
            error=job["error"],
            attempts=job["attempts"],
            retry_bits=retry_bits,
            snapshot_sha=sha,
            notebook_sha=notebook,
            masking_policy=MASKING_POLICY,
        ),
        separators=(",", ":"),
    ).encode("ascii")
    if len(request) > _MAX_PACKET:
        yield None
        return

    with ExitStack() as resources:
        try:
            initial = _seal_packet(request, "memory-adopt-retained")
            resources.callback(os.close, initial)
            link = _empty_packet("memory-link-ready", resources)
            gate, sender = os.pipe2(os.O_CLOEXEC)
            resources.callback(os.close, sender)
            try:
                args = (initial, gate, link)
                worker = subprocess.Popen(
                    [str(binary), "--adopt-sync-retained", *(str(fd) for fd in args)],
                    stdin=lock,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.DEVNULL,
                    pass_fds=args,
                    env={"PATH": os.defpath, "LC_ALL": "C"},
                    start_new_session=True,
                )
            finally:
                os.close(gate)
        except (OSError, ValueError):
            resources.close()
            yield None
            return
        resources.callback(_dispose, worker)
        try:
            vote = _receive(worker, 1, 0.75)
        except (_BridgeError, OSError, ValueError):
            vote = None
        if vote == b"X":
            yield "conflict"
            return
        try:
            info = _private(archive)
            valid = (info.st_dev, info.st_ino) == identity and binding() == notebook
            valid = valid and bool(
                db.execute(
                    """SELECT 1 FROM main.sync_jobs j JOIN main.checkpoints c
                   ON c.key='source-adoption:'||j.new_source_id AND c.value='discovered'
                   JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
                   JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
                   WHERE j.id=? AND j.segment_id=? AND j.revision=? AND j.title=? AND j.new_source_id=?
                     AND j.stage='processing' AND j.failure_phase='finalize_uncertain'
                     AND j.error IS ? AND j.attempts=? AND j.next_attempt=?
                     AND j.old_source_ids=? AND j.prior_source_ids=?
                     AND s.state IN ('open','sealed') AND s.content_hash<>''
                     AND o.masking_policy=? AND o.sha256=? AND o.snapshot=?
                     AND NOT EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=j.new_source_id)""",
                    (
                        job["id"],
                        job["segment_id"],
                        job["revision"],
                        job["title"],
                        source,
                        job["error"],
                        job["attempts"],
                        job["next_attempt"],
                        old_json,
                        job["prior_source_ids"],
                        MASKING_POLICY,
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

        def observe(packet):
            nonlocal used
            if used:
                raise _BridgeError("rust_adopted_link_reused")
            used = True
            try:
                _fill_packet(link, packet)
                os.write(sender, b"L")
                response = bytearray()
                while b"\n" not in response and len(response) < 128:
                    chunk = _receive(worker, 128 - len(response), 0.75)
                    if not chunk:
                        raise _BridgeError("rust_adopted_link_unconfirmed")
                    response.extend(chunk)
                raw_response = bytes(response)
                return (
                    raw_response[1:]
                    if vote is None and raw_response.startswith(b"A")
                    else raw_response
                )
            except (OSError, ValueError):
                raise _BridgeError("rust_adopted_link_unconfirmed") from None

        yield observe
