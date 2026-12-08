"""Commit a never-sent legacy pending revision using the packaged WAL owner."""

import json
import os
from contextlib import ExitStack

from .diagnostics import PublicInputError
from .outbound_policy import OUTBOUND_POLICY
from .revisions import OutboundSnapshotConflict
from .rust_catalog import _BridgeError, _run_local_rust
from .rust_docs_ready_writer import _helper_stamp, _pinned_helper
from .rust_sync_direct_reconciliation import capture_inventory_binding
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer
from .rust_sync_successor import _EXCLUDED


class PendingRevisionUnconfirmed(OutboundSnapshotConflict):
    """Halt the whole drain, not just the selected job."""

    def __init__(self, segment_id):
        PublicInputError.__init__(self, "Pending revision commit was not confirmed")
        self.segment_id = segment_id


def commit_pending_revision(store, job, *, content_hash, legacy_title, text, title, output, stage):
    """None only before staging/dispatch, False when enqueue must stop."""
    if (
        OUTBOUND_POLICY != 4
        or job["stage"] != "pending"
        or job["attempts"] != 0
        or job["next_attempt"] != 0
        or job["title"] != legacy_title
        or any(
            job[key] is not None
            for key in ("new_source_id", "prior_source_ids", "failure_phase", "error")
        )
        or os.path.lexists(output / legacy_title)
    ):
        return None
    owner = borrow_archive_writer(store)
    if owner is None:
        return None
    binary, path, lock, (device, inode) = owner
    db = store.connection
    binding = capture_inventory_binding(db)
    if not binding[2][1] or db.execute(_EXCLUDED).fetchone()[0]:
        return None
    if not db.execute(
        """SELECT 1 FROM main.segments s
           WHERE s.id=? AND s.revision=? AND s.content_hash=? AND s.state IN ('open','sealed')
           AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots WHERE job_id=?)
           AND NOT EXISTS(SELECT 1 FROM main.sync_jobs h WHERE h.segment_id=s.id AND h.stage='missing')
           AND NOT EXISTS(SELECT 1 FROM main.segment_messages member
             JOIN main.messages m ON m.id=member.message_id
             JOIN main.conversations c ON c.id=m.conversation_id
             WHERE member.segment_id=s.id AND c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')""",
        (job["segment_id"], job["revision"], content_hash, job["id"]),
    ).fetchone():
        return None
    try:
        stamp = _helper_stamp(binary)
        if stamp is None:
            return None
        with _pinned_helper(binary, stamp) as elf:
            probe = _run_local_rust(
                [f"/proc/self/fd/{elf}", "--pending-revision-capability-v2"],
                child_errors=set(),
                pass_fds=(elf,),
                response_limit=64,
                timeout=0.75,
            )
        if probe != b"memory-sync-pending-revision-v2\n":
            return None
        packet = json.dumps(
            dict(
                policy=OUTBOUND_POLICY,
                archive=str(path),
                device=device,
                inode=inode,
                binding=binding[2][:4],
                job=job["id"],
                segment=job["segment_id"],
                revision=job["revision"],
                content_hash=content_hash,
                old_title=legacy_title,
                title=title,
                text=text,
                snapshot=str((output / title).resolve()),
            ),
            separators=(",", ":"),
            ensure_ascii=False,
        ).encode("utf-8")
        if len(packet) > _MAX_PACKET:
            return None
        fd = _seal_packet(packet, "memory-sync-pending-revision")
    except (OSError, ValueError, _BridgeError):
        return None
    with ExitStack() as stack:
        stack.callback(os.close, fd)
        if (
            borrow_archive_writer(store) != owner
            or capture_inventory_binding(db) != binding
            or os.path.lexists(output / legacy_title)
        ):
            return False
        # Crash/retry may reuse only the exact outbound bytes. The old file
        # is never recreated or removed by this narrowly admitted route.
        stage(title, text, segment_id=job["segment_id"])
        try:
            if capture_inventory_binding(db) != binding or (
                title != legacy_title and os.path.lexists(output / legacy_title)
            ):
                return False
            with _pinned_helper(binary, stamp) as elf:
                reply = _run_local_rust(
                    [f"/proc/self/fd/{elf}", "--commit-sync-pending-revision-v2", str(fd)],
                    child_errors=set(),
                    inherited_stdin=lock,
                    pass_fds=(fd, elf),
                    response_limit=64,
                    timeout=0.75,
                )
            after = _private(path)
            return (
                reply == b"memory-sync-pending-revision-v2 committed\n"
                and (after.st_dev, after.st_ino) == (device, inode)
                and capture_inventory_binding(db)[2] == binding[2]
            )
        except (OSError, ValueError, _BridgeError):
            return False
