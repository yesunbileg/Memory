"""Cross-family receipts for ordinary outbound field and segment rendering."""

import json
import os
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory import rust_mask_pair
from ai_memory.privacy import find_sensitive, has_unmasked_yaml_default, snapshot_sha256
from ai_memory.segments import SegmentBuilder, mask_for_upload
from ai_memory.store import Store

_FIXTURE = Path(__file__).with_name("fixtures") / "outbound_mask_replay.json"
_ROWS = json.loads(_FIXTURE.read_text(encoding="utf-8"))


@pytest.mark.parametrize("case", _ROWS, ids=lambda row: row["id"])
def test_outbound_field_bytes_and_privacy_receipt(case):
    rendered = mask_for_upload(case["text"])
    assert rendered.encode() == case["masked"].encode()
    assert snapshot_sha256(rendered) == case["sha256"]
    assert not find_sensitive(rendered)
    assert find_sensitive(case["text"]) == case["findings"]
    assert has_unmasked_yaml_default(rendered) is case["publication_blocked"]


def test_ordinary_segment_body_preserves_each_original_message_without_mutating_archive(tmp_path, monkeypatch):
    from ai_memory import segments

    def forbidden(*args, **kwargs):
        raise AssertionError("outbound scan/mask must not run")

    for name in ("mask_for_upload", "redact_sensitive", "find_sensitive"):
        monkeypatch.setattr(segments, name, forbidden)
    timestamped = conversation()
    initial = timestamped["messages"][0]
    cases = [
        row
        for row in _ROWS
        if row["findings"] and row["masked"] != "***" and not row["publication_blocked"]
    ]
    timestamped["messages"] = [
        dict(initial, native_id=f"fixture-{i}", sequence=i, text=case["text"])
        for i, case in enumerate(cases, 1)
    ]
    with Store(tmp_path / "synthetic.db") as store:
        archive_key = store.ingest(timestamped)
        builder = SegmentBuilder(store)
        segment = builder.build()[0]["id"]
        outbound = builder.render_outbound(segment)
        originals = store.get_conversation(archive_key)["messages"]
    for original, case in zip(originals, cases, strict=True):
        assert original["text"] == case["text"]
        assert case["text"] in outbound
    assert "masking_policy: 4" in outbound


def test_ordinary_outbound_segment_bypasses_native_mask_pair(tmp_path, monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_PROVIDER_COOKIE_TEST_BINARY")
    if not supplied:
        pytest.skip("build and supply bundled clock for ordinary native outbound rendering")
    helper = Path(supplied).resolve()
    monkeypatch.setattr(rust_mask_pair, "bundled_helper", lambda _: helper)
    source = _ROWS[0]
    padding = "ordinary synthetic Markdown body.\n" * 34_000
    raw = padding + source["text"]
    observed = []
    native_pair = rust_mask_pair.mask_tail_pair

    def record(*args):
        result = native_pair(*args)
        if result is not None:
            observed.append(result)
        return result

    monkeypatch.setattr(rust_mask_pair, "mask_tail_pair", record)
    c = conversation()
    c["messages"][0]["text"] = raw
    with Store(tmp_path / "synthetic-native.db") as store:
        key = store.ingest(c)
        builder = SegmentBuilder(store, target_words=250_000, max_words=450_000)
        segment = builder.build()[0]["id"]
        observed.clear()
        outbound = builder.render_outbound(segment)
        assert store.get_conversation(key)["messages"][0]["text"] == raw
    assert observed == []
    assert raw in outbound
    assert "masking_policy: 4" in outbound
