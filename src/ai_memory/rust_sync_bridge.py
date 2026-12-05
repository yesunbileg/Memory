"""One no-send exchange with the trusted Rust sync-plan binary."""

import json
import math
import os
from pathlib import Path

from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_advisory import SyncAdvisoryError, snapshot_facts

_CHILD_ERRORS = {
    "invalid_arguments",
    "request_too_large",
    "invalid_request",
    "unsupported_version",
    "untrusted_access_claim",
    "invalid_sync_clock",
    "inconsistent_sync_facts",
    "wire_io_error",
}
_ERRORS = {
    "archive_unavailable": "The selected snapshot is unavailable.",
    "not_memory_archive": "The selected file is not a supported Memory backup.",
    "snapshot_required": "Provide a closed portable backup, not a live archive.",
    "unsupported_schema": "The adviser requires a version 3 Memory backup.",
    "snapshot_changed": "The selected snapshot changed while it was being inspected.",
    "invalid_sync_mode": "Choose automatic or manual mode.",
    "invalid_sync_clock": "The timestamp is not valid for the adviser.",
    "invalid_sync_facts": "The snapshot could not supply consistent advisory facts.",
    "inconsistent_sync_facts": "The snapshot could not supply consistent advisory facts.",
    "rust_binary_unavailable": "Provide an absolute path to a trusted, executable Rust adviser.",
    "rust_process_failed": "The Rust adviser exited unsuccessfully.",
    "rust_invalid_response": "The Rust adviser returned an invalid response.",
    "rust_output_too_large": "The Rust adviser response exceeded the size limit.",
    "rust_timeout": "The Rust adviser did not finish in time.",
}
_ACTIONS = {"no_op", "blocked", "reconcile", "unknown"}
_NEEDS = {"pending", "reconcile", "no_known_work", "unknown"}
_REASONS = {
    "not_opted_in",
    "retry_later",
    "idle",
    "missing_binding",
    "binding_unverified",
    "schedule_unverified",
    "archive_busy",
    "archive_unavailable",
    "missing_hold",
    "existing_attempt",
    "manual_inventory_check",
    "scheduled_inventory_check",
    "local_state_unverified",
    "docs_route_unverified",
} | {
    f"{provider}_{reason}"
    for provider in ("notebook", "docs")
    for reason in (
        "access_unknown",
        "auth_required",
        "account_mismatch",
        "read_only",
        "unavailable",
    )
}


def _response(raw: bytes) -> dict:
    try:
        data = json.loads(
            raw.decode("utf-8"), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            type(data) is not dict
            or data.keys()
            != {
                "version",
                "advisory_only",
                "action",
                "reason",
                "local_need",
                "next_at",
                "eligible_sources",
                "import_failures",
            }
            or type(data["version"]) is not int
            or data["version"] != 1
            or data["advisory_only"] is not True
            or type(data["action"]) is not str
            or data["action"] not in _ACTIONS
            or type(data["reason"]) is not str
            or data["reason"] not in _REASONS
            or type(data["local_need"]) is not str
            or data["local_need"] not in _NEEDS
        ):
            raise ValueError
        for field in ("eligible_sources", "import_failures"):
            number = data[field]
            if number is not None and (type(number) is not int or not 0 <= number <= 2**63 - 1):
                raise ValueError
        next_at = data["next_at"]
        if next_at is not None and (
            type(next_at) not in {int, float}
            or not math.isfinite(next_at)
            or not 0 <= next_at <= 253_402_300_799
        ):
            raise ValueError
        return data
    except (ValueError, OverflowError, RecursionError):
        raise _BridgeError("rust_invalid_response") from None


def sync_plan(snapshot: Path, binary: Path, mode: str) -> dict:
    """Evaluate local snapshot facts without starting Python or Rust sync."""
    try:
        if not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
            raise _BridgeError("rust_binary_unavailable")
        facts = snapshot_facts(snapshot, mode)
        request = json.dumps(facts, separators=(",", ":"), allow_nan=False).encode("utf-8") + b"\n"
        return _response(
            _run_local_rust(
                [str(binary)], child_errors=_CHILD_ERRORS, request=request, error_json=True
            )
        )
    except (SyncAdvisoryError, _BridgeError) as exc:
        code = exc.code if isinstance(exc, SyncAdvisoryError) else exc.args[0]
        if code not in _ERRORS and code not in _CHILD_ERRORS:
            code = "rust_process_failed"
        return {
            "error": {
                "code": code,
                "message": _ERRORS.get(code, "The adviser refused the request."),
            }
        }
