"""Private installed MCP read/deny bridge; Python owns provider workflows."""

import json
import sqlite3

from ._native_helpers import bundled_helper
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .sync_activity import observed_archive_file_identity


def read_local(store, *, deny=False, worker=None):
    """Return a provably unbound local result, or yield to the ordinary gateway.

    The caller retains its validated Store for the entire bounded child call.
    A fresh read in Rust checks scope and projects the result in one snapshot.
    A failed subprocess is not evidence that a notebook isn't configured.
    """
    operation = "deny" if deny else "status"
    result = _read(store, operation, worker=worker)
    if result is None or not isinstance(result.get("sync_status"), str):
        return None
    if deny:
        if result.keys() != {"error", "sync_status"} or result["error"] != {
            "code": "not_configured",
            "message": "Configure a notebook with ai-memory init.",
        }:
            return None
    elif (
        result.get("notebook") != {"configured": False, "connected": False}
        or type(result.get("messages")) is not int
        or type(result.get("last_verified_remote")) is not dict
        or type(result.get("next_actions")) is not list
        or "error" in result
    ):
        return None
    return result


def read_archive_status(store, *, worker=None):
    """Project only local archive metrics after canonical provider handling."""
    # Subprocess startup is not worthwhile for small archives. The size is
    # only a routing hint; native schema/receipt gates still own qualification.
    try:
        size = sum(
            path.stat().st_size if path.exists() else 0
            for path in (store.path, store.path.with_name(store.path.name + "-wal"))
        )
    except OSError:
        return None
    if size < 2 * 1024 * 1024:
        return None
    result = _read(store, "archive-status", worker=worker)
    if (
        result is None
        or result.get("sync_status") not in ("pending", "up_to_date", "no_sources")
        or type(result.get("messages")) is not int
        or type(result.get("notebook_configured")) is not bool
        or type(result.get("pending_jobs")) is not int
        or type(result.get("unassigned_messages")) is not int
        or type(result.get("last_verified_remote")) is not dict
        or type(result["last_verified_remote"].get("managed_sources")) is not list
        or "error" in result
    ):
        return None
    return result


def _read(store, operation, *, worker=None):
    try:
        binary = bundled_helper("memory-rust-mcp")
    except ValueError:
        # Never execute an invalid package helper; keep the canonical gateway.
        return None
    identity = store.telemetry_file_identity
    if binary is None:
        if worker is not None:
            worker.close()
        return None
    if identity is None or store.connection.in_transaction:
        return None
    if observed_archive_file_identity(store.path) != identity:
        return None
    try:
        # A binding already visible to Python can only defer to the canonical
        # provider path. The real setting read also pins WAL/SHM in place.
        # No empty result here authorizes a refusal: Rust still rechecks in its
        # own current snapshot, including bindings committed after this read.
        with store.read_snapshot():
            if operation == "archive-status":
                store.connection.execute("SELECT 1 FROM main.sqlite_schema LIMIT 1").fetchone()
            elif store.get_setting("notebook_id"):
                if worker is not None:
                    worker.close()
                return None
            if worker is None:
                raw = _run_local_rust(
                    [str(binary), "--leased-local-v1", str(store.path), operation],
                    child_errors={"local_status_unavailable"},
                    timeout=0.75,
                )
                payload = json.loads(
                    raw, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
                )
            else:
                packet = {
                    "version": 1,
                    "operation": operation,
                    "path": str(store.path),
                    "device": identity[0],
                    "inode": identity[1],
                }
                payload = worker.request(
                    binary, json.dumps(packet, separators=(",", ":")).encode("ascii")
                )
        if observed_archive_file_identity(store.path) != identity:
            return None
    except (_BridgeError, sqlite3.Error, ValueError, RecursionError):
        return None
    if (
        type(payload) is not dict
        or payload.keys() != {"version", "result"}
        or type(payload["version"]) is not int
        or payload["version"] != 1
        or type(payload["result"]) is not dict
    ):
        return None
    return payload["result"]
