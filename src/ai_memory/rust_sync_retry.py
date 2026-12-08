"""Optional pure Rust arithmetic for the existing Python sync retry owner."""

import json
import math
import os
import struct
from pathlib import Path

from .rust_catalog import _BridgeError, _invalid_constant, _run_local_rust, _unique_keys

RETRY_BIN_ENV = "AI_MEMORY_RUST_SYNC_RETRY_BIN"
_MAX_ATTEMPTS = 2**63 - 1


def rust_retry(now: float, attempts: int) -> tuple[int, float] | None:
    """Use a trusted opt-in child for retry arithmetic; never retry an operation."""
    configured = os.environ.get(RETRY_BIN_ENV)
    if not configured:
        return None
    binary = Path(configured)
    if type(attempts) is not int or not 0 <= attempts < _MAX_ATTEMPTS:
        return None
    if not math.isfinite(now) or now < 0:
        return None
    # Integer bit encoding preserves Python's f64 exactly across JSON parsers.
    bits = struct.unpack(">Q", struct.pack(">d", now))[0]
    payload = f'{{"version":1,"now_bits":{bits},"attempts":{attempts}}}\n'.encode("ascii")
    try:
        if not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
            return None
        raw = _run_local_rust(
            [str(binary), "--retry-receipt"],
            child_errors=set(),
            error_json=True,
            request=payload,
            timeout=0.25,
        )
        result = json.loads(
            raw.decode(), object_pairs_hook=_unique_keys, parse_constant=_invalid_constant
        )
        if (
            type(result) is not dict
            or result.keys() != {"version", "attempts", "next_bits"}
            or type(result["version"]) is not int
            or result["version"] != 1
            or type(result["attempts"]) is not int
            or result["attempts"] != attempts + 1
            or type(result["next_bits"]) is not int
            or not 0 <= result["next_bits"] < 2**64
        ):
            return None
        deadline = struct.unpack(">d", struct.pack(">Q", result["next_bits"]))[0]
        expected = now + min(3600, 30 << min(attempts, 7))
        if not math.isfinite(deadline) or not now < deadline or deadline != expected:
            return None
    except (OSError, ValueError, RecursionError, _BridgeError):
        return None
    return result["attempts"], deadline
