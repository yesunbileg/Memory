"""Executable parity and stale witness tests for the native publication decision."""

import copy
import json
import os
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest
from test_store import conversation

from ai_memory import _native_helpers, publication
from ai_memory.privacy import snapshot_sha256
from ai_memory.revisions import save_outbound
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store


@pytest.fixture
def binary():
    supplied = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not supplied:
        pytest.skip("requires the compiled native CLI")
    return Path(supplied).resolve()


def _section(chat, body):
    return f'## {chat}\n\n```yaml\nconversation_id: "{chat}"\n{body}'


def _packet(old, new):
    return {
        "version": 3,
        "operation": "compare_publication_sections",
        "old_sha256": snapshot_sha256(old),
        "old_snapshot": old,
        "current_snapshot": new,
    }


def _invoke(binary, packet):
    return subprocess.run(
        [binary, "--render-masked-outbound"],
        input=json.dumps(packet, ensure_ascii=False).encode(),
        capture_output=True,
        check=False,
        timeout=10,
    )


def test_order_repeated_sections_and_exact_bytes(binary):
    a, b, c = ("CG-0000000000000001", "CX-0000000000000002", "CG-0000000000000003")
    old = (
        "front\n"
        + _section(a, "Монгол 🌿\r\n")
        + _section(b, "masked ***\n")
        + _section(a, "again\n\n")
        + _section(c, "changed\n")
    )
    new = (
        "different front\n"
        + _section(b, "masked ***\n")
        + _section(a, "Монгол 🌿\r\n")
        + _section(a, "again\n")
        + _section(c, "changed!\n")
    )
    expected_old = publication._chat_sections(old)
    expected = [
        key for key, parts in publication._chat_sections(new).items()
        if expected_old.get(key) == parts
    ]
    assert expected == [b, a]
    result = _invoke(binary, _packet(old, new))
    assert result.returncode == 0 and not result.stderr
    assert json.loads(result.stdout) == expected
    assert "Монгол".encode() not in result.stdout and b"masked" not in result.stdout
    assert _invoke(binary, _packet(old, new)).stdout == result.stdout


def test_invalid_attestation_version_and_wire_limit(binary):
    a = "CG-0000000000000001"
    old = _section(a, "safe ***\n")
    packet = _packet(old, old)
    for overrides in (
        {"old_sha256": "0" * 64},
        {"version": 2},
        {"operation": "other"},
        {"unexpected": True},
        {"current_snapshot": "x" * (16 * 1024 * 1024)},
    ):
        result = _invoke(binary, dict(packet, **overrides))
        assert result.returncode != 0 and not result.stdout and not result.stderr


def test_real_publication_decision_and_stale_revision(binary, tmp_path, monkeypatch):
    with Store(tmp_path / "publication.sqlite") as store:
        first = conversation(external_id="first")
        second = conversation(external_id="second")
        synthetic_secret = "sk-" + "SyntheticLongTokenX" * 3
        second["messages"][0]["text"] = f"api_key={synthetic_secret}"
        first_id = store.ingest(first)
        second_id = store.ingest(second)
        builder = SegmentBuilder(store)
        segment = builder.build()[0]
        sid, old_revision = segment["id"], segment["revision"]
        snapshot = builder.render_outbound(sid)
        assert synthetic_secret not in snapshot
        with store.connection:
            sha = save_outbound(store, sid, old_revision, snapshot)
        changed = copy.deepcopy(first)
        changed["messages"][0]["text"] += " revised"
        assert store.ingest(changed) == first_id
        builder.build()
        row = store.connection.execute(
            "SELECT revision,content_hash FROM segments WHERE id=?", (sid,)
        ).fetchone()
        assert row["revision"] > old_revision
        source = {
            "segment_id": sid,
            "source_revision": old_revision,
            "revision": row["revision"],
            "content_hash": row["content_hash"],
            "sha256": sha,
        }
        sources = {"synthetic-source": source}
        monkeypatch.setattr(_native_helpers, "bundled_helper", lambda _: None)
        expected = publication.published_message_counts(store, sources)
        assert expected == {second_id: 1}
        actual_run = subprocess.run
        calls = []

        def run(args, **kwargs):
            packet = json.loads(kwargs["input"])
            assert args == [binary, "--render-masked-outbound"]
            assert packet["old_sha256"] == sha
            assert snapshot_sha256(packet["old_snapshot"]) == sha
            assert synthetic_secret.encode() not in kwargs["input"]
            result = actual_run(args, **kwargs)
            assert result.returncode == 0 and not result.stderr
            calls.append(json.loads(result.stdout))
            return result

        monkeypatch.setattr(_native_helpers, "bundled_helper", lambda _: binary)
        monkeypatch.setattr(
            publication,
            "subprocess",
            SimpleNamespace(run=run, TimeoutExpired=subprocess.TimeoutExpired),
        )
        # A native success may not silently fall back to the Python scanner.
        def forbidden(_):
            pytest.fail("portable scanner ran despite native success")

        monkeypatch.setattr(publication, "_chat_sections", forbidden)
        cache = {}
        assert publication.published_message_counts(store, sources, comparison_cache=cache) == expected
        assert calls == [[second_id]]
        assert publication.published_message_counts(store, sources, comparison_cache=cache) == expected
        assert len(calls) == 1
        with store.connection:
            current_sha = save_outbound(store, sid, row["revision"], builder.render_outbound(sid))
        current_view = {
            "synthetic-current": dict(source, source_revision=row["revision"], sha256=current_sha)
        }
        assert publication.published_message_counts(store, current_view) == {first_id: 1, second_id: 1}
        with store.connection:
            store.connection.execute("UPDATE segments SET revision=revision+1 WHERE id=?", (sid,))
        assert publication.published_message_counts(store, sources, comparison_cache=cache) == {}
        assert publication.published_message_counts(store, current_view) == {}
        assert not cache and len(calls) == 1
