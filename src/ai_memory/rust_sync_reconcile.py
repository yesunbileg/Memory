"""Select an exact reconciliation witness; never authorize a provider operation."""

import json
import os
from enum import IntEnum
from pathlib import Path

from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_retry import RETRY_BIN_ENV

MAX_CANDIDATES = 50


class Evidence(IntEnum):
    NO_MATCH = 0
    EXACT_UNCLAIMED = 1
    EXACT_CLAIMED = 2
    UNREADABLE = 3


def select_reconciliation(evidence: list[Evidence]) -> int | None:
    """Take one bounded receipt; an absent or invalid child cannot upgrade evidence."""
    if len(evidence) > MAX_CANDIDATES or any(type(value) is not Evidence for value in evidence):
        return None
    exact = [i for i, value in enumerate(evidence) if value is Evidence.EXACT_UNCLAIMED]
    expected = (
        exact[0]
        if len(exact) == 1
        and not {Evidence.EXACT_CLAIMED, Evidence.UNREADABLE}.intersection(evidence)
        else None
    )
    configured = os.environ.get(RETRY_BIN_ENV)
    if not configured:
        return expected
    binary = Path(configured)
    try:
        if not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
            return expected
        # Ordinal evidence only: no IDs, titles, text, auth, path, or provider call.
        raw = _run_local_rust(
            [str(binary), "--reconcile-receipt"],
            child_errors=set(),
            error_json=True,
            request=json.dumps(
                {"version": 1, "evidence": evidence}, separators=(",", ":")
            ).encode(),
            timeout=0.25,
        )
        receipt = json.loads(
            raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            type(receipt) is not dict
            or receipt.keys() != {"version", "candidate"}
            or type(receipt["version"]) is not int
            or receipt["version"] != 1
        ):
            return expected
        candidate = receipt["candidate"]
        if (candidate is None or type(candidate) is int) and candidate == expected:
            return candidate
    except (OSError, ValueError, RecursionError, _BridgeError):
        pass
    return expected
