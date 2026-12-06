"""Bridge to the installed Rust publication-journal transaction planner."""

import json
import stat

from . import rust_live_sync_clock
from .notebook import NotebookLMError
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys

_MAX_ROWS = 16_384
_MAX_REQUEST = 512 * 1024
_MAX_RESPONSE = 192 * 1024


def inventory_journal_binary():
    binary = rust_live_sync_clock._binary()
    try:
        mode = binary.lstat().st_mode
    except FileNotFoundError:
        return None
    except OSError:
        raise _failure() from None
    if stat.S_ISREG(mode):
        return binary
    raise _failure()


def plan_inventory_journal(binary, missing, recovery):
    """Return executable mutation opcodes; never return SQL or archive identifiers."""
    if len(missing) + len(recovery) > _MAX_ROWS:
        raise _failure()
    try:
        raw = _run_local_rust(
            [str(binary), "--inventory-journal"],
            child_errors=set(),
            request=json.dumps(
                {"version": 1, "missing": missing, "recovery": recovery}, separators=(",", ":")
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
            or result.keys() != {"version", "absence_actions", "recovery_actions"}
            or type(result["version"]) is not int
            or result["version"] != 1
        ):
            raise ValueError
        absence_actions, recovery_actions = result["absence_actions"], result["recovery_actions"]
        if type(absence_actions) is not list or type(recovery_actions) is not list:
            raise ValueError
        # Verify exact authorization of each received mutation before executing.
        # A false capture can later resurrect unclassified jobs, while omitting
        # one can strand a valid publication. A forged recovery cannot clear one.
        authorized_groups = set()
        for action, (group, stage) in zip(absence_actions, missing, strict=True):
            expected = stage + 1 if group not in authorized_groups and stage < 3 else 0
            if type(action) is not int or action != expected:
                raise ValueError
            authorized_groups.add(group)
        for action, (prior, matched, expected) in zip(recovery_actions, recovery, strict=True):
            authorized = prior if expected and matched == expected else 0
            if type(action) is not int or action != authorized:
                raise ValueError
        return absence_actions, recovery_actions
    except (OSError, ValueError, RecursionError, _BridgeError):
        raise _failure() from None


def _failure():
    return NotebookLMError(
        "The bundled publication journal returned no verified plan. No inventory changes were applied."
    )
