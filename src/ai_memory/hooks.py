"""One-shot native event capture. No discovery, network, or upload approval."""

import json
import os
import stat
import subprocess
import sys
from pathlib import Path
from typing import BinaryIO

from .collectors import codex_thread_metadata, collect, selected_source
from .store import Store

# Native Stop includes the final reply. Only routing fields are needed here.
_MAX_EVENT = 16 * 1024 * 1024


def _python_hook_route(raw: bytes, platform: str) -> dict:
    """Compatibility oracle for installations without the native helper."""
    event = json.loads(raw)
    if not isinstance(event, dict):
        raise ValueError("Invalid hook input")
    session_id = event.get("session_id")
    if not isinstance(session_id, str) or not 0 < len(session_id) <= 512:
        raise ValueError("Missing native session ID")
    if platform == "codex":
        if event.get("hook_event_name") != "Stop" or "transcript_path" not in event:
            raise ValueError("Expected a Codex Stop event")
        transcript = event["transcript_path"]
        if transcript is not None and not isinstance(transcript, str):
            raise ValueError("Expected a Codex rollout")
        return {"session_id": session_id, "transcript_path": transcript}
    if platform != "opencode" or event.get("event") != "session.idle":
        raise ValueError("Expected an OpenCode idle event")
    return {"session_id": session_id}


def _hook_binary() -> Path | None:
    """Resolve only the installed sibling; never PATH or environment."""
    if sys.platform != "linux" or os.uname().machine != "x86_64":
        return None
    binary = Path(__file__).resolve().with_name("memory-rust-ingest")
    try:
        record = binary.lstat()
    except FileNotFoundError:
        return None
    except OSError:
        raise ValueError("Native hook router unavailable") from None
    if (
        not stat.S_ISREG(record.st_mode)
        or record.st_uid not in {0, os.geteuid()}
        or record.st_mode & 0o6022
        or not os.access(binary, os.X_OK)
    ):
        raise ValueError("Native hook router unavailable")
    return binary


def _hook_route(raw: bytes, platform: str) -> dict:
    binary = _hook_binary()
    if binary is None:
        return _python_hook_route(raw, platform)
    try:
        result = subprocess.run(
            [binary, "--hook-route", platform],
            input=raw,
            capture_output=True,
            timeout=10,
            env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
            check=False,
        )
        if result.returncode or result.stderr or len(result.stdout) > _MAX_EVENT + 1024:
            raise ValueError()
        response = json.loads(result.stdout)
        if not isinstance(response, dict) or response.get("version") != 1:
            raise ValueError()
        if set(response) != {"version", "route"} or not isinstance(response["route"], dict):
            raise ValueError()
        route = response["route"]
        expected = {"session_id", "transcript_path"} if platform == "codex" else {"session_id"}
        if platform not in {"codex", "opencode"} or set(route) != expected:
            raise ValueError()
        if not isinstance(route["session_id"], str) or not 0 < len(route["session_id"]) <= 512:
            raise ValueError()
        if route.get("transcript_path") is not None and not isinstance(
            route["transcript_path"], str
        ):
            raise ValueError()
        return route
    except (OSError, ValueError, subprocess.TimeoutExpired):
        raise ValueError("Invalid native hook route") from None


def capture_event(
    store: Store, platform: str, account: str, source: Path | None, stream: BinaryIO
) -> None:
    raw = stream.read(_MAX_EVENT + 1)
    if len(raw) > _MAX_EVENT:
        raise ValueError("Event exceeds size limit")
    if not account:
        raise ValueError("Invalid hook input")
    route = _hook_route(raw, platform)
    session_id = route["session_id"]
    if platform == "codex":
        transcript = route["transcript_path"]
        if transcript is None:
            return
        source = Path(transcript)
        if not source.name.endswith((".jsonl", ".jsonl.zst")):
            raise ValueError("Expected a Codex rollout")
    if source is None or not source.is_absolute() or not selected_source(source).is_file():
        raise ValueError("Expected an absolute native session source file")
    local_codex = platform == "codex"
    conversations = collect(
        platform,
        source,
        account=account,
        _index=codex_thread_metadata(source, session_id) if local_codex else None,
        _session_id=None if local_codex else session_id,
    )
    # A valid but entirely hidden/subagent rollout can yield no visible conversation.
    if not conversations:
        return
    if len(conversations) != 1 or conversations[0]["external_id"] != session_id:
        raise ValueError("Source did not match the event session")
    store.ingest(conversations[0], reconcile_order=True, codex_snapshot=local_codex)
