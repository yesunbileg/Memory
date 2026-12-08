"""Ordinary local successor preparation through the packaged Rust WAL owner."""

import json
import os

from .privacy import MASKING_POLICY
from .rust_catalog import _BridgeError, _run_local_rust
from .rust_docs_ready_writer import _helper_stamp, _pinned_helper
from .rust_sync_direct_reconciliation import capture_inventory_binding
from .rust_sync_finish_cleanup import _MAX_PACKET, _private, _seal_packet, borrow_archive_writer

_EXCLUDED = """SELECT EXISTS(SELECT 1 FROM main.settings
             WHERE key IN ('docs_web_session','cold_archive_plan','cold_archive_enabled'))
          OR EXISTS(SELECT 1 FROM main.sqlite_schema
             WHERE name IN ('google_docs_parts','google_docs_publications'))
          OR EXISTS(SELECT 1 FROM main.sync_jobs WHERE failure_phase='google_docs_cutover')
          OR EXISTS(SELECT 1 FROM main.checkpoints WHERE key>='docs-' AND key<'docs.')"""


def prepare_legacy_successors(store):
    """True on exact ACK, None before effects, False if enqueue must stop."""
    if MASKING_POLICY != 3:
        return None
    owner = borrow_archive_writer(store)
    if owner is None:
        return None
    binary, path, lock, (device, inode) = owner
    db = store.connection
    binding = capture_inventory_binding(db)
    if not binding[2][1] or db.execute(_EXCLUDED).fetchone()[0]:
        return None
    try:
        stamp = _helper_stamp(binary)
        if stamp is None:
            return None
        with _pinned_helper(binary, stamp) as elf:
            # Capability probe cannot see the archive, packet, or lock.
            reply = _run_local_rust(
                [f"/proc/self/fd/{elf}", "--successor-capability-v1"],
                child_errors=set(),
                pass_fds=(elf,),
                response_limit=64,
                timeout=0.75,
            )
        if reply != b"memory-sync-successor-v1\n":
            return None
        packet = json.dumps(
            dict(archive=str(path), device=device, inode=inode, binding=binding[2][:4]),
            separators=(",", ":"),
        ).encode("ascii")
        if len(packet) > _MAX_PACKET:
            return None
        fd = _seal_packet(packet, "memory-sync-successor")
    except (OSError, ValueError, _BridgeError):
        return None
    try:
        if borrow_archive_writer(store) != owner or capture_inventory_binding(db) != binding:
            return False
        with _pinned_helper(binary, stamp) as elf:
            reply = _run_local_rust(
                [f"/proc/self/fd/{elf}", "--prepare-sync-successor", str(fd)],
                child_errors=set(),
                inherited_stdin=lock,
                pass_fds=(fd, elf),
                response_limit=64,
                timeout=0.75,
            )
        after = _private(path)
        return (
            reply == b"memory-sync-successor-v1 committed\n"
            and (after.st_dev, after.st_ino) == (device, inode)
            and capture_inventory_binding(db)[2] == binding[2]
        )
    except (OSError, ValueError, _BridgeError):
        # An unconfirmed commit is never permission to enqueue in this cycle.
        return False
    finally:
        os.close(fd)
