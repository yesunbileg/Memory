"""Select an exact reconciliation witness; never authorize a provider operation."""

import json
import os
import stat
from enum import IntEnum
from pathlib import Path

from . import rust_live_sync_clock
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_inventory_inprocess import select_retained_inventory
from .rust_sync_retry import RETRY_BIN_ENV

MAX_CANDIDATES = 50


class Evidence(IntEnum):
    NO_MATCH = 0
    EXACT_UNCLAIMED = 1
    EXACT_CLAIMED = 2
    UNREADABLE = 3


def _receipt(binary, evidence, *, advisory=False):
    # Ordinal evidence only: no IDs, titles, text, auth, path, or provider call.
    raw = _run_local_rust(
        [str(binary), "--reconcile-receipt"],
        child_errors=set(),
        error_json=advisory,
        request=json.dumps({"version": 1, "evidence": evidence}, separators=(",", ":")).encode(
            "ascii"
        ),
        request_limit=256,
        response_limit=128,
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
        raise ValueError("Invalid reconciliation receipt")
    candidate = receipt["candidate"]
    if candidate is None:
        return None
    # The native planner chooses whether to proceed. The executor separately
    # protects the destructive boundary from bogus positive receipts: no other
    # candidate may be exact, claimed, or unreadable.
    if (
        type(candidate) is not int
        or not 0 <= candidate < len(evidence)
        or evidence[candidate] is not Evidence.EXACT_UNCLAIMED
        or any(item is not Evidence.NO_MATCH for i, item in enumerate(evidence) if i != candidate)
    ):
        raise ValueError("Unsafe reconciliation receipt")
    return candidate


def select_reconciliation(evidence: list[Evidence], *, use_inprocess=False) -> int | None:
    """Use the installed planner by default; a broken installed bundle holds."""
    if len(evidence) > MAX_CANDIDATES or any(type(value) is not Evidence for value in evidence):
        return None
    if use_inprocess:
        chosen = select_retained_inventory(evidence)
        if chosen is not NotImplemented:
            return chosen
    binary = rust_live_sync_clock._binary()
    try:
        info = binary.lstat()
    except FileNotFoundError:
        pass
    except OSError:
        return None
    else:
        if not stat.S_ISREG(info.st_mode):
            return None
        try:
            return _receipt(binary, evidence)
        except (OSError, ValueError, RecursionError, _BridgeError):
            return None

    # Preserve the exact source/unsupported-platform behavior without an
    # installed native executable. An advisory override is never trusted to
    # broaden that portable behavior or to replace a present wheel binary.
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
        candidate = _receipt(binary, evidence, advisory=True)
        if candidate == expected:
            return candidate
    except (OSError, ValueError, RecursionError, _BridgeError):
        pass
    return expected
