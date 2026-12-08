"""Provider-free publication fence for the existing sync worker."""

import json
import os
import re
import stat
from pathlib import Path

from . import rust_live_sync_clock
from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_sync_inventory_inprocess import hold_graph_entry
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


def _scalar_holds(roots, edges):
    if not edges or len(edges) > 50 or len(roots) > 50:
        return None
    entry = hold_graph_entry()
    if entry is None:
        return None
    ordinals = dict.fromkeys(roots)
    for parent, child in edges:
        ordinals.setdefault(parent)
        ordinals.setdefault(child)
    if len(ordinals) > 50:
        return None
    ordinals = {segment: i for i, segment in enumerate(ordinals)}
    root_mask = sum(1 << ordinals[segment] for segment in roots)
    packed = [0] * 10
    for row, (parent, child) in enumerate(edges):
        ordinal = ordinals[parent] | (ordinals[child] << 6)
        packed[row // 5] |= ordinal << ((row % 5) * 12)
    answer = entry(len(ordinals), root_mask, len(edges), *packed)
    if answer >> len(ordinals) or root_mask & ~answer:
        return None
    held = {segment for segment, i in ordinals.items() if answer & (1 << i)}
    # Native receipt may deny additional work but cannot miss a held
    # descendant. Restore exact portable policy on malformed evidence.
    return held if all(parent not in held or child in held for parent, child in edges) else None


def upload_holds(roots, edges, *, native=True, use_inprocess=False):
    if not roots:
        return set()
    if not native:
        # The explicit portable recheck at the publication boundary must not
        # depend on either native receipt path.
        return _python_holds(roots, edges)
    if use_inprocess:
        held = _scalar_holds(roots, edges)
        if held is not None:
            return held
    # Keep the explicit legacy override, otherwise use the installed worker.
    # This also covers Docs and batches larger than the scalar graph encoding.
    configured = os.environ.get(RETRY_BIN_ENV)
    if len(roots) <= 1024 and len(edges) <= 2048:
        nodes = roots | {node for edge in edges for node in edge}
        if all(type(node) is str and _SEGMENT.fullmatch(node) for node in nodes):
            binary = Path(configured) if configured else rust_live_sync_clock._binary()
            try:
                if (
                    binary.is_absolute()
                    and (configured or stat.S_ISREG(binary.lstat().st_mode))
                    and binary.is_file()
                    and os.access(binary, os.X_OK)
                ):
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
