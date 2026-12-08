"""Synthetic native multipart differential and refusal tests."""
import copy
import json
import os
import subprocess
from pathlib import Path

import pytest

from ai_memory import hooks, normalization


@pytest.fixture
def native(monkeypatch):
    path = os.environ.get("MEMORY_TEST_INGEST_BINARY")
    if not path:
        pytest.skip("Set MEMORY_TEST_INGEST_BINARY to built ingest helper")
    binary = Path(path)
    assert binary.is_file()
    monkeypatch.setattr(hooks, "_hook_binary", lambda: binary)
    return binary


@pytest.mark.parametrize("platform", ["chatgpt", "codex", "opencode"])
def test_full_normalization_parity(native, monkeypatch, platform):
    message = {
        "role": "assistant", "clientId": "native🌱", "createdAt": 1000.25,
        "metadata": {"kind": "progress", "identityRecord": 2, "source": "event",
                     "mirror": {"role": "assistant", "id": "old",
                                "metadata": {"record": 1, "source": "event"}}},
        "parts": [
            {"type": "text", "text": "Монгол", "updatedAt": 1001.5},
            {"type": "thinking", "text": "private"},
            {"type": "text", "text": "🌱", "updatedAt": 1002.5},
            {"type": "thinking", "text": "summary", "visibility": "ui"},
            {"type": "text", "text": "hidden", "visibility": "hidden"},
            {"type": "text", "text": "synthetic", "synthetic": True},
            {"type": "text", "text": "ignored", "ignored": True},
            {"type": "text", "text": "end"},
        ],
    }
    raw = {"externalId": "conversation", "messages": [
        {"role": "user", "content": "start"}, message,
        {"role": "assistant", "content": "finish"},
        {"role": "assistant", "metadata": {"channel": "analysis"}, "content": "hidden"},
    ]}
    before = copy.deepcopy(raw)
    actual = normalization.normalize_conversation(raw, platform, "synthetic")
    monkeypatch.setattr(hooks, "_hook_binary", lambda: None)
    expected = normalization.normalize_conversation(raw, platform, "synthetic")
    assert actual == expected
    assert raw == before
    assert [m["text"] for m in actual["messages"]] == [
        "start", "Монгол🌱", "summary", "end", "finish"
    ]
    assert [m["sequence"] for m in actual["messages"]] == list(range(1, 6))
    if platform == "codex":
        assert "old" in actual["messages"][1]["native_aliases"]


def test_native_plan_refuses_bad_and_large_packets(native):
    for raw, error in [(b"{", "invalid_event"), (b"{}", "invalid_messages"),
                       (b" " * (16 * 1024 * 1024 + 1), "event_too_large")]:
        result = subprocess.run([native, "--part-groups", "v1"],
                                input=raw, capture_output=True, timeout=10)
        assert result.returncode == 0 and not result.stderr
        assert json.loads(result.stdout) == {"version": 1, "error": error}


def test_failed_plan_does_not_mutate_input(native, monkeypatch):
    raw = {"externalId": "x", "messages": [
        {"role": "user", "parts": [{"type": "text", "text": "visible"}]}
    ]}
    before = copy.deepcopy(raw)
    monkeypatch.setattr(normalization.subprocess, "run", lambda *a, **k:
        subprocess.CompletedProcess([], 0, b'{"version":1,"route":[[["text",[9]]]]}', b""))
    with pytest.raises(ValueError, match="Invalid native multipart plan"):
        normalization.normalize_conversation(raw, "chatgpt", "synthetic")
    assert raw == before


@pytest.mark.parametrize("plan", [
    [["text", [True]]], [["text", [0, 0]]], [["text", [-1]]],
    [["text", [0]], ["text", [1]]], [["unknown", [0]]],
])
def test_materializer_rejects_bad_indices(plan):
    with pytest.raises(ValueError, match="Invalid native multipart plan"):
        normalization._planned_groups([{"text": "a"}, {"text": "b"}], plan)


@pytest.mark.parametrize("platform", ["chatgpt", "codex", "opencode"])
def test_admission_content_and_identity_occurrences(native, monkeypatch, platform):
    hidden = {"role": "assistant", "metadata": {"channel": "analysis"}, "content": "secret"}
    empty = {"role": "assistant", "content": "same", "parts": [
        {"type": "thinking", "text": "hidden"}
    ]}
    # Empty admitted messages must still consume derived occurrence counters.
    raw = {"externalId": "x", "messages": [
        hidden, empty, copy.deepcopy(empty),
        {"role": "user", "content": "Монгол", "parts": []},
        {"role": "assistant", "content": "summary",
         "metadata": {"kind": "thinking_summary", "visibility": "ui"}},
        {"role": "assistant", "content": "not visible",
         "metadata": {"kind": "thinking_summary"}},
        {"role": "assistant", "content": "progress", "metadata": {"kind": "progress"}},
        {"role": "tool", "content": "tool"},
        {"role": "assistant", "content": "agent",
         "metadata": {"source": "response_item.agent_message"}},
    ]}
    actual = normalization.normalize_conversation(raw, platform, "synthetic")
    monkeypatch.setattr(hooks, "_hook_binary", lambda: None)
    expected = normalization.normalize_conversation(raw, platform, "synthetic")
    assert actual == expected
    assert [m["text"] for m in actual["messages"]] == ["Монгол", "summary", "progress"]
    assert [m["kind"] for m in actual["messages"]] == ["text", "thinking_summary", "progress"]


def test_projection_does_not_send_source_data(monkeypatch):
    raw = {"role": "assistant", "clientId": "private-id", "content": "private-body",
           "metadata": {"kind": "progress", "unused": object()},
           "parts": [{"type": "text", "text": "private-part", "updatedAt": object()}]}
    projected = normalization._project_message(raw)
    assert projected == ["assistant", None, None, None, "progress", True,
                         [["text", None, True, False, False]]]
    encoded = json.dumps(projected)
    assert "private" not in encoded


def test_large_text_and_unused_non_json_preserve_legacy(native, monkeypatch):
    raw = {"externalId": "x", "messages": [
        {"role": "user", "clientId": "id", "content": "x" * (17 * 1024 * 1024),
         "metadata": {"unused": object()}},
        {"role": "assistant", "clientId": "id2", "parts": [
            {"type": "text", "text": "yes", "unused": object()}
        ]},
    ]}
    actual = normalization.normalize_conversation(raw, "chatgpt", "synthetic")
    monkeypatch.setattr(hooks, "_hook_binary", lambda: None)
    assert actual == normalization.normalize_conversation(raw, "chatgpt", "synthetic")


def test_batched_and_individual_legacy_paths(native, monkeypatch):
    monkeypatch.setattr(normalization, "_PLAN_BYTES", 100)
    monkeypatch.setattr(normalization, "_PLAN_PARTS", 2)
    raw = {"externalId": "x", "messages": [
        {"role": "user", "clientId": "a", "content": "a"},
        {"role": "assistant", "clientId": "b", "parts": [
            {"type": "text", "text": "b"} for _ in range(3)
        ]},
        {"role": "user", "clientId": "c", "content": "c"},
        {"role": "assistant", "clientId": "d", "content": "d"},
    ]}
    plans = normalization._native_part_plans(raw["messages"])
    assert plans[1] is normalization._LEGACY_PLAN
    assert all(plans[i] is not normalization._LEGACY_PLAN for i in (0, 2, 3))
    actual = normalization.normalize_conversation(raw, "chatgpt", "synthetic")
    monkeypatch.setattr(hooks, "_hook_binary", lambda: None)
    assert actual == normalization.normalize_conversation(raw, "chatgpt", "synthetic")


def test_malformed_role_preserves_legacy_failure(native, monkeypatch):
    raw = {"externalId": "x", "messages": [{"role": [], "content": "x"}]}
    with pytest.raises(TypeError):
        normalization.normalize_conversation(raw, "chatgpt", "synthetic")
    monkeypatch.setattr(hooks, "_hook_binary", lambda: None)
    with pytest.raises(TypeError):
        normalization.normalize_conversation(raw, "chatgpt", "synthetic")


def test_v2_malformed_wire(native):
    result = subprocess.run(
        [native, "--visible-plans", "v2"], input=b'[["user"]]',
        capture_output=True, timeout=10,
    )
    assert result.returncode == 0 and not result.stderr
    assert json.loads(result.stdout) == {"version": 1, "error": "invalid_messages"}
