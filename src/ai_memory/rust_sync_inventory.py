"""Default native inventory classifier. No source IDs or provider text cross the wire."""

import json
import stat
from collections import deque

from . import rust_live_sync_clock
from .notebook import NotebookLMError
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys

# Drive observation: 0 not required / matching, 1 not disclosed, 2 mismatch.
# A nullable readiness means absent; false is an explicitly observed unready source.
_MAX_ROWS = 16_384
_MAX_REQUEST = 512 * 1024
_MAX_RESPONSE = 192 * 1024
# These are pure Rust policy receipts only, never provider observations, IDs,
# local authority, or permission to skip a fresh inventory. A new binary or
# ordinal shape must issue its own receipt.
_READY_CERTIFICATES = deque(maxlen=64)


def classify_inventory(facts, groups, *, ready_batch=False):
    """Return (per-row states, per-group recovery flags), or None on portable installs."""
    binary = rust_live_sync_clock._binary()
    try:
        info = binary.lstat()
    except FileNotFoundError:
        return None
    except OSError:
        raise _failure() from None
    if not stat.S_ISREG(info.st_mode) or len(facts) > _MAX_ROWS or len(groups) > _MAX_ROWS:
        raise _failure()
    certificate = None
    if (
        ready_batch
        and 1 <= len(facts) <= 50
        and len(groups) == len(facts)
        and all(
            type(fact) is tuple
            and len(fact) == 2
            and fact[0] is True
            and type(fact[1]) is int
            and fact[1] == 0
            for fact in facts
        )
        and all(
            type(group) is list and len(group) == 1 and type(group[0]) is int and group[0] == i
            for i, group in enumerate(groups)
        )
    ):
        certificate = (
            info.st_dev,
            info.st_ino,
            info.st_size,
            info.st_mtime_ns,
            info.st_ctime_ns,
            len(facts),
        )
        if certificate in _READY_CERTIFICATES:
            return [2] * len(facts), [True] * len(facts), True
    try:
        raw = _run_local_rust(
            [str(binary), "--inventory-readiness"],
            child_errors=set(),
            request=json.dumps(
                {"version": 1, "facts": facts, "groups": groups}, separators=(",", ":")
            ).encode("ascii"),
            request_limit=_MAX_REQUEST,
            response_limit=_MAX_RESPONSE,
            timeout=0.5,
        )
        result = json.loads(
            raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            type(result) is not dict
            or result.keys() != {"version", "states", "recover"}
            or type(result["version"]) is not int
            or result["version"] != 1
        ):
            raise ValueError
        states, recover = result["states"], result["recover"]
        if (
            type(states) is not list
            or len(states) != len(facts)
            or any(type(value) is not int or not 0 <= value <= 2 for value in states)
            or type(recover) is not list
            or len(recover) != len(groups)
            or any(type(value) is not bool for value in recover)
        ):
            raise ValueError
        # Both false-ready and false-missing receipts can mutate the durable
        # journal. Check every class and every recovery flag before applying
        # anything; no fallback when an installed helper disagrees.
        if any(
            state != (0 if ready is None or link == 2 else 2 if ready else 1)
            for state, (ready, link) in zip(states, facts, strict=True)
        ) or any(
            restore != all(states[i] == 2 and facts[i][1] == 0 for i in group)
            for restore, group in zip(recover, groups, strict=True)
        ):
            raise ValueError
        if certificate is not None:
            _READY_CERTIFICATES.append(certificate)
        if ready_batch:
            # A cache miss follows the exact existing journal path. Only a
            # subsequent fresh inventory can use the set-based branch.
            return states, recover, False
        return states, recover
    except (OSError, ValueError, RecursionError, _BridgeError):
        raise _failure() from None


def _failure():
    return NotebookLMError(
        "The bundled inventory planner returned no verified result. No inventory changes were applied."
    )
