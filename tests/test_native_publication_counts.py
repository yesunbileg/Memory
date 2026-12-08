"""Parity of the actual fully-current publication count route."""

import json
import os
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation

from ai_memory import _native_helpers, publication
from ai_memory.privacy import snapshot_sha256
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store


@pytest.fixture
def binary():
    supplied = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not supplied:
        pytest.skip("requires compiled native CLI")
    return Path(supplied).resolve()


A = "CG-0000000000000001"
B = "CX-0000000000000002"
H = "a" * 64
J = "b" * 64


def _packet():
    return {
        "version": 4,
        "operation": "count_current_publication",
        "segments": [[f"SEG-{i:03}", 2, H] for i in range(1, 7)],
        "rows": [
            [0, 2, H, "open", 1, A],
            [0, 2, H, "open", 2, B],
            [1, 2, H, "sealed", 1, A],  # same message across segments
            [1, 2, H, "sealed", 3, A],
            [2, 3, H, "open", 4, A],  # stale revision
            [3, 2, J, "sealed", 5, B],  # stale hash
            [4, 2, H, "retired", 6, B],
            [5, None, None, None, None, None],
        ],
    }


def _invoke(binary, packet):
    raw = json.dumps(packet, separators=(",", ":")).encode()
    result = subprocess.run(
        [binary, "--render-masked-outbound"],
        input=raw,
        capture_output=True,
        check=False,
        timeout=10,
    )
    return raw, result


def test_native_count_union_and_stale_witness(binary):
    packet = _packet()
    for rows in (packet["rows"], list(reversed(packet["rows"]))):
        raw, result = _invoke(binary, dict(packet, rows=rows))
        assert result.returncode == 0 and not result.stderr
        assert json.loads(result.stdout) == [4, snapshot_sha256(raw), [[A, 2], [B, 1]]]


@pytest.mark.parametrize("fault", ["slot", "chat", "conflict", "identity", "missing", "limit"])
def test_native_count_refuses_invalid_observation(binary, fault):
    packet = _packet()
    rows = packet["rows"]
    if fault == "slot":
        rows[0][0] = 99
    elif fault == "chat":
        rows[0][-1] = "synthetic-private-text"
    elif fault == "conflict":
        rows[1][1] = 3
    elif fault == "identity":
        rows[2][-1] = B
    elif fault == "missing":
        rows.pop()
    else:
        packet["rows"] = [rows[0]] * 65_537
    _, result = _invoke(binary, packet)
    assert result.returncode != 0 and not result.stdout and not result.stderr


def test_real_current_publication_count_invokes_native(binary, tmp_path, monkeypatch):
    with Store(tmp_path / "publication-count.sqlite") as store:
        base = conversation()["messages"][0]
        ids = []
        for chat in range(2):
            messages = [
                dict(
                    base,
                    native_id=f"count-{chat}-{i}",
                    sequence=i + 1,
                    text=f"private synthetic body {chat} {i}",
                )
                for i in range(10)
            ]
            ids.append(store.ingest(conversation(external_id=f"count-{chat}", messages=messages)))
        builder = SegmentBuilder(store)
        segments = builder.build()
        assert len(segments) == 1
        segment = segments[0]
        sid = segment["id"]
        source = {
            "segment_id": sid,
            "source_revision": segment["revision"],
            "revision": segment["revision"],
            "content_hash": segment["content_hash"],
            "sha256": H,
        }
        # Duplicate Docs-style source observations must not double-count.
        sources = {"provider-private-1": source, "provider-private-2": dict(source)}
        monkeypatch.setattr(_native_helpers, "bundled_helper", lambda _: None)
        expected = publication.published_message_counts(store, sources)
        assert expected == dict.fromkeys(ids, 10)

        real_run = subprocess.run
        calls = []

        def run(args, **kwargs):
            raw = kwargs["input"]
            packet = json.loads(raw)
            assert args == [binary, "--render-masked-outbound"]
            assert packet["version"] == 4 and len(packet["segments"]) == 1
            assert len(packet["rows"]) == 20
            assert b"private synthetic body" not in raw
            assert b"provider-private" not in raw
            result = real_run(args, **kwargs)
            assert result.returncode == 0 and not result.stderr
            calls.append(packet)
            return result

        monkeypatch.setattr(_native_helpers, "bundled_helper", lambda _: binary)
        monkeypatch.setattr(
            publication,
            "subprocess",
            SimpleNamespace(run=run, TimeoutExpired=subprocess.TimeoutExpired),
        )

        def forbidden(_):
            pytest.fail("portable count route ran after native success")

        monkeypatch.setattr(publication, "current_segments", forbidden)
        cache = {"old": ("stale", [])}
        actual = publication.published_message_counts(store, sources, comparison_cache=cache)
        assert actual == expected and list(actual) == sorted(ids)
        assert not cache and len(calls) == 1
        with store.connection:
            store.connection.execute(
                "UPDATE segments SET revision=revision+1 WHERE id=?", (sid,)
            )
        assert publication.published_message_counts(store, sources) == {}
        assert len(calls) == 2


def test_python_receipt_refusal_and_legacy_fallback(tmp_path, monkeypatch):
    with Store(tmp_path / "publication-fallback.sqlite") as store:
        fixture = conversation()
        base = fixture["messages"][0]
        fixture["messages"] = [
            dict(base, native_id=f"fallback-{i}", sequence=i + 1, text="synthetic")
            for i in range(20)
        ]
        chat = store.ingest(fixture)
        segment = SegmentBuilder(store).build()[0]
        source = {
            "segment_id": segment["id"],
            "source_revision": segment["revision"],
            "revision": segment["revision"],
            "content_hash": segment["content_hash"],
            "sha256": H,
        }
        sources = {"synthetic": source}
        monkeypatch.setattr(_native_helpers, "bundled_helper", lambda _: Path("/synthetic/helper"))
        calls = []

        def run(args, **kwargs):
            calls.append(args)
            return subprocess.CompletedProcess(
                args, 0, json.dumps([4, "0" * 64, [[chat, 1]]]).encode(), b""
            )

        monkeypatch.setattr(
            publication,
            "subprocess",
            SimpleNamespace(run=run, TimeoutExpired=subprocess.TimeoutExpired),
        )
        assert publication.published_message_counts(store, sources) == {chat: 20}
        assert len(calls) == 1

        def old_helper(args, **kwargs):
            return subprocess.CompletedProcess(args, 1, b"", b"")

        monkeypatch.setattr(publication.subprocess, "run", old_helper)
        assert publication.published_message_counts(store, sources) == {chat: 20}

        def changed_during_request(args, **kwargs):
            # A syntactically valid, input-bound receipt is not accepted after
            # a same-connection write changes the observed segment.
            with store.connection:
                store.connection.execute(
                    "UPDATE segments SET revision=revision+1 WHERE id=?", (segment["id"],)
                )
            reply = [4, snapshot_sha256(kwargs["input"]), [[chat, 20]]]
            return subprocess.CompletedProcess(args, 0, json.dumps(reply).encode(), b"")

        monkeypatch.setattr(publication.subprocess, "run", changed_during_request)
        assert publication.published_message_counts(store, sources) == {}
