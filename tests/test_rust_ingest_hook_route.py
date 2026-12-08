"""Synthetic differential and runtime tests for the bundled hook router."""

import io
import json
import os
import subprocess
from pathlib import Path

import pytest

from ai_memory import hooks


@pytest.fixture
def native(monkeypatch):
    binary = os.environ.get("MEMORY_TEST_INGEST_BINARY")
    if not binary:
        pytest.skip("Set MEMORY_TEST_INGEST_BINARY to the built router")
    binary = Path(binary)
    assert binary.is_file()
    monkeypatch.setattr(hooks, "_hook_binary", lambda: binary)
    return binary


@pytest.mark.parametrize(
    "platform,event",
    [
        (
            "codex",
            {
                "session_id": "Монгол🌱",
                "hook_event_name": "Stop",
                "transcript_path": "/tmp/é.jsonl",
                "last_assistant_message": "private",
            },
        ),
        ("codex", {"session_id": "🌱" * 512, "hook_event_name": "Stop", "transcript_path": None}),
        ("opencode", {"session_id": "s", "event": "session.idle", "transcript_path": "ignored"}),
    ],
)
def test_route_parity(native, platform, event):
    raw = json.dumps(event, ensure_ascii=False).encode()
    assert hooks._hook_route(raw, platform) == hooks._python_hook_route(raw, platform)


@pytest.mark.parametrize(
    "platform,raw",
    [
        ("codex", b"{"),
        ("codex", b"[]"),
        ("codex", b'{"session_id":"s","hook_event_name":"Stop"}'),
        ("codex", b'{"session_id":"s","hook_event_name":"Stop","transcript_path":1}'),
        ("opencode", b'{"session_id":"s","event":"start"}'),
        ("opencode", b'{"session_id":true,"event":"session.idle"}'),
        ("opencode", b'{"session_id":"' + b"x" * 513 + b'","event":"session.idle"}'),
    ],
)
def test_invalid_no_collection(native, monkeypatch, platform, raw):
    def forbidden(*args, **kwargs):
        pytest.fail("Invalid event must not access collectors or archive")

    monkeypatch.setattr(hooks, "collect", forbidden)
    monkeypatch.setattr(hooks, "_python_hook_route", forbidden)
    with pytest.raises(ValueError):
        hooks.capture_event(None, platform, "test", None, io.BytesIO(raw))


def test_oversized_refusal(native, monkeypatch):
    raw = b" " * (hooks._MAX_EVENT + 1)
    result = subprocess.run([native, "--hook-route", "codex"], input=raw, capture_output=True)
    assert result.returncode == 0 and not result.stderr
    assert json.loads(result.stdout) == {"version": 1, "error": "event_too_large"}
    with pytest.raises(ValueError, match="size limit"):
        hooks.capture_event(None, "codex", "test", None, io.BytesIO(raw))


def test_capture_preserves_order_and_aliases(native, tmp_path, monkeypatch):
    source = tmp_path / "synthetic.jsonl"
    source.touch()
    conversation = {
        "external_id": "Монгол",
        "messages": [
            {"native_id": "a", "native_aliases": ["old-a", "older-a"], "sequence": 1},
            {"native_id": "b", "sequence": 2},
        ],
    }
    calls = []

    class Store:
        def ingest(self, row, **kwargs):
            calls.append((row, kwargs))

    monkeypatch.setattr(hooks, "codex_thread_metadata", lambda *args: {})
    monkeypatch.setattr(hooks, "collect", lambda *args, **kwargs: [conversation])

    def no_fallback(*args):
        pytest.fail("Native route must not use Python oracle")

    monkeypatch.setattr(hooks, "_python_hook_route", no_fallback)
    raw = json.dumps(
        {"session_id": "Монгол", "hook_event_name": "Stop", "transcript_path": str(source)}
    ).encode()
    hooks.capture_event(Store(), "codex", "test", None, io.BytesIO(raw))
    assert calls == [(conversation, {"reconcile_order": True, "codex_snapshot": True})]
    assert calls[0][0]["messages"][0]["native_aliases"] == ["old-a", "older-a"]
