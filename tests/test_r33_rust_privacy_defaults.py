"""Expected ordinary results for the default Rust planning and masking routes."""

import os
import subprocess
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory import privacy, rust_mask_pair, rust_segment_assign
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store


def _binary(name):
    candidate = os.environ.get(name)
    if not candidate:
        pytest.skip(f"requires compiled binary: {name}")
    return Path(candidate)


def test_single_recovery_unit_uses_native_membership(tmp_path, monkeypatch):
    cli = _binary("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    monkeypatch.setattr(rust_segment_assign, "bundled_helper", lambda _: cli)
    run = subprocess.run
    calls = []

    def witness(argv, **kwargs):
        result = run(argv, **kwargs)
        if argv[-1] == "--plan-segment-membership":
            assert result.returncode == 0
            assert b'"starts":[0]' in result.stdout
            assert b"archive-only example" not in kwargs["input"]
            calls.append(argv[-1])
        return result

    monkeypatch.setattr(rust_segment_assign.subprocess, "run", witness)
    with Store(tmp_path / "small.sqlite") as store:
        item = conversation()
        item["messages"] = [{**item["messages"][0], "text": "archive-only example"}]
        store.ingest(item)
        mid = store.connection.execute("SELECT id FROM messages").fetchone()[0]
        builder = SegmentBuilder(store, target_words=4, max_words=8)
        changed = builder._build(mid)
        assert len(calls) == 1
        assert [row["id"] for row in changed] == ["SEG-001"]
        assert tuple(
            store.connection.execute(
                "SELECT segment_id, message_id, position FROM segment_messages"
            ).fetchone()
        ) == ("SEG-001", mid, 0)


@pytest.mark.usefixtures("isolate_mask_helpers")
def test_large_snapshot_uses_exact_native_triple_mask(monkeypatch):
    helper = _binary("AI_MEMORY_RUST_R33_CLOCK")
    monkeypatch.setattr(rust_mask_pair, "bundled_helper", lambda _: helper)
    prefix = "ordinary archived prose without sensitive fields.\n" * 34_000
    key = "ghp_AbCdEfGhIjKlMnOpQrSt"
    cookie = "synthetic-cookiedoc"
    source = prefix + f"Cookie: SID={cookie}\n" + f"request https://example.invalid/?token={key}\n"
    run = subprocess.run
    calls = []

    def witness(argv, **kwargs):
        result = run(argv, **kwargs)
        if argv[-1] == "--mask-provider-cookie-tail":
            assert kwargs["input"].startswith(b"PCQ2")
            assert result.returncode == 0 and result.stdout.startswith(b"PCM2")
            calls.append(argv[-1])
        return result

    monkeypatch.setattr(rust_mask_pair.subprocess, "run", witness)
    from ai_memory.segments import mask_for_upload

    expected = (
        prefix
        + "Cookie: SID="
        + "*" * len(cookie)
        + "\n"
        + "request https://example.invalid/?token="
        + "*" * len(key)
        + "\n"
    )
    assert mask_for_upload(source) == expected
    assert calls == ["--mask-provider-cookie-tail"]
    assert not privacy.find_sensitive(expected)
