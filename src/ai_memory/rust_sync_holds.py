"""Provider-free publication fence for the existing sync worker."""

import json
import os
import re
from pathlib import Path

from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_retry import RETRY_BIN_ENV

_SEGMENT = re.compile(r"SEG-[0-9]{3,20}\Z")
_MAX_REQUEST = 160 * 1024


def _python_holds(roots, edges):
    children = {}
    for parent, child in edges:
        children.setdefault(parent, []).append(child)
    held = set(roots)
    pending = list(roots)
    while pending:
        for child in children.get(pending.pop(), ()):
            if child not in held:
                held.add(child)
                pending.append(child)
    return held


def upload_holds(roots, edges, *, native=True):
    if not roots:
        return set()
    configured = os.environ.get(RETRY_BIN_ENV) if native else None
    if configured and len(roots) <= 1024 and len(edges) <= 2048:
        nodes = roots | {node for edge in edges for node in edge}
        if all(type(node) is str and _SEGMENT.fullmatch(node) for node in nodes):
            binary = Path(configured)
            try:
                if binary.is_absolute() and binary.is_file() and os.access(binary, os.X_OK):
                    raw = _run_local_rust(
                        [str(binary), "--upload-holds"],
                        child_errors=set(),
                        request=json.dumps(
                            {"version": 1, "roots": sorted(roots), "edges": sorted(edges)},
                            separators=(",", ":"),
                        ).encode("ascii"),
                        request_limit=_MAX_REQUEST,
                        response_limit=_MAX_REQUEST,
                        timeout=0.25,
                    )
                    receipt = json.loads(
                        raw.decode(),
                        object_pairs_hook=_unique_keys,
                        parse_constant=_invalid_constant,
                    )
                    if (
                        type(receipt) is dict
                        and receipt.keys() == {"version", "held"}
                        and type(receipt["version"]) is int
                        and receipt["version"] == 1
                        and type(receipt["held"]) is list
                        and all(type(node) is str for node in receipt["held"])
                    ):
                        held = set(receipt["held"])
                        # An omitted ambiguous root or descendant could permit a
                        # send. Accept only a closed set covering the known roots.
                        if (
                            len(held) == len(receipt["held"])
                            and roots <= held <= nodes
                            and all(parent not in held or child in held for parent, child in edges)
                        ):
                            return held
            except (OSError, ValueError, RecursionError, _BridgeError):
                pass
    # Recompute only a local deny-set. Never rerun a sync call or transport.
    return _python_holds(roots, edges)
