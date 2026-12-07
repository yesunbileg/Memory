"""Wheel-paired, read-only selection of ordinary OpenCode directory units."""

import csv
import json
import os
import sys
from contextlib import ExitStack
from pathlib import Path

from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys
from .rust_codex_first import _MAX_BINARY, _pinned_read, _wheel_artifact
from .rust_sync_finish_cleanup import _seal_packet

_MAX_REPLY = 2 * 1024 * 1024
_MAX_ENTRIES = 8192
_MAX_PATH = 8192


def _paths(root, raw):
    reply = json.loads(raw, object_pairs_hook=_unique_keys, parse_constant=_invalid_constant)
    if (type(reply) is not dict or reply.keys() != {"version", "paths"}
            or type(reply["version"]) is not int or reply["version"] != 1
            or type(reply["paths"]) is not list or len(reply["paths"]) > _MAX_ENTRIES):
        raise ValueError
    names = set()
    selected = []
    prior = None
    for item in reply["paths"]:
        if (type(item) is not str or not item or "\x00" in item
                or len(item.encode("utf-8")) > _MAX_PATH):
            raise ValueError
        relative = Path(item)
        parts = relative.parts
        if relative.is_absolute() or str(relative) != item or ".." in parts:
            raise ValueError
        if len(parts) == 4 and parts[:2] == ("storage", "session"):
            rank = (0, parts[2], parts[3])
        elif (len(parts) == 6 and parts[0] == "project"
                and parts[2:5] == ("storage", "session", "info")):
            rank = (1, parts[1], parts[5])
        else:
            raise ValueError
        name = relative.name
        if (not name.startswith("ses_") or not name.endswith(".json")
                or name in names or (prior is not None and prior >= rank)):
            raise ValueError
        names.add(name)
        prior = rank
        selected.append(root / relative)
    return selected


def select_directory_sessions(root):
    """None requests the exact old enumerator; an empty list is a valid result.

    No archive connection, lease or content is passed to this child. All
    unsupported observations can safely use the pre-existing enumeration.
    """
    if sys.platform != "linux" or os.geteuid() == 0 or not hasattr(os, "memfd_create"):
        return None
    try:
        # root is already selected_source()'s canonical directory in the caller.
        if not root.is_absolute() or root.resolve(strict=True) != root:
            return None
        artifact, pin, size = _wheel_artifact()
        binary, _ = _pinned_read(artifact, _MAX_BINARY, pin, executable=True, installed=True)
        if len(binary) != size:
            return None
        with ExitStack() as cleanup:
            executable = _seal_packet(binary, "memory-opencode-directory-select-executable")
            cleanup.callback(os.close, executable)
            os.fchmod(executable, 0o500)
            wire = json.dumps({"version": 1, "root": str(root)}, allow_nan=False).encode()
            packet = _seal_packet(wire, "memory-opencode-directory-select")
            cleanup.callback(os.close, packet)
            raw = _run_local_rust(
                [f"/proc/self/fd/{executable}", "--private-opencode-directory-select", str(packet)],
                child_errors={"opencode_directory_select_legacy"},
                pass_fds=(executable, packet), response_limit=_MAX_REPLY, timeout=20,
            )
            return _paths(root, raw)
    except (_BridgeError, OSError, ValueError, RuntimeError, csv.Error):
        return None
