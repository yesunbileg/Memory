"""Use the bundled Rust planner for cleanup, never a PATH or archive executable."""

import json
import os
import stat
import subprocess

from . import rust_live_sync_clock
from .rust_sync_inventory_inprocess import resident_cleanup_planner

_MAX_WIRE_BYTES = 1024 * 1024
_MAX_ITEMS = 1024


class CleanupPlanUnavailable(RuntimeError):
    """Bundled planner did not supply trustworthy effects."""


def _unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError
        result[key] = value
    return result


def plan_cleanup(candidates, links):
    """Return (ordered (delete_remote, ID) pairs, hold code), or None without a bundle."""
    binary = rust_live_sync_clock._binary()
    try:
        info = binary.lstat()
    except FileNotFoundError:
        return None
    except OSError:
        raise CleanupPlanUnavailable from None
    if not stat.S_ISREG(info.st_mode) or max(len(candidates), len(links)) > _MAX_ITEMS:
        raise CleanupPlanUnavailable

    packet = json.dumps({"predecessors": candidates, "drive_links": links}).encode("ascii")
    if len(packet) > _MAX_WIRE_BYTES:
        raise CleanupPlanUnavailable
    try:
        result = subprocess.run(
            [binary, "--plan-cleanup"],
            input=packet,
            capture_output=True,
            timeout=2,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        if result.returncode or result.stderr or len(result.stdout) > _MAX_WIRE_BYTES:
            raise CleanupPlanUnavailable
        reply = json.loads(result.stdout.decode("utf-8"), object_pairs_hook=_unique_object)
        if not isinstance(reply, dict):
            raise CleanupPlanUnavailable
        if reply.get("status") == "hold" and reply.keys() == {"status", "reason"}:
            reason = reply["reason"]
            if reason not in ("invalid_observation", "unverified_replacement_link"):
                raise CleanupPlanUnavailable
            return (), reason
        if reply.get("status") != "ok" or reply.keys() != {"status", "steps"}:
            raise CleanupPlanUnavailable
    except (OSError, TypeError, ValueError, RecursionError, subprocess.TimeoutExpired):
        raise CleanupPlanUnavailable from None

    # Prevent an output that omits, inserts or reorders effects or turns
    # detach-absent into a deletion. The Rust planner decides link proof;
    # the owner still checks each destructive operation before dispatch.
    allowed = [
        (row["present"], row["id"]) for row in candidates if row["owned"] and not row["replacement"]
    ]
    steps = reply["steps"]
    if not isinstance(steps, list) or len(steps) != len(allowed):
        raise CleanupPlanUnavailable
    for step, (present, source_id) in zip(steps, allowed, strict=True):
        expected = "verify_delete_then_detach" if present else "detach_absent"
        if step != {"kind": expected, "id": source_id}:
            raise CleanupPlanUnavailable
    return allowed, None


def plan_markdown_cleanup(candidates):
    """Use scoped opaque ordinals, never sending source IDs to the scalar ABI."""
    if not 1 <= len(candidates) <= 50:
        return None
    call = resident_cleanup_planner()
    if call is None:
        return None
    # Caller provides unique IDs and bool observations from the same locked
    # inventory and ownership checks used by the full wire protocol.
    owned = replacement = 0
    for index, row in enumerate(candidates):
        owned |= int(row["owned"]) << index
        replacement |= int(row["replacement"]) << index
    detach = call(len(candidates), owned, replacement)
    if detach != (owned & ~replacement):
        # Never turn an invalid native receipt into portable delete authority.
        raise CleanupPlanUnavailable
    return [
        (row["present"], row["id"]) for index, row in enumerate(candidates) if detach & (1 << index)
    ], None
