"""Strict detached-import packet admission and parity with the canonical form."""

import json

import pytest

from ai_memory import rust_import_copy
from ai_memory.rust_catalog import _BridgeError


def canonical(raw):
    return json.dumps(
        {"protocol_version": 1, "conversations": json.loads(raw)},
        ensure_ascii=False,
        separators=(",", ":"),
        allow_nan=False,
    ).encode()


def test_validated_utf8_integer_packet_fast_path(tmp_path, monkeypatch):
    records = tmp_path / "input.json"
    raw = (
        '  [ { "sequence": 1, "unknown": {"literal": "🧪 ê \\/ \\u0000 \\u0065",'
        ' "wide":18446744073709551616, "negative":-20,"items":[true,null]}} ] \r\n'
    ).encode()
    oracle = json.loads(canonical(raw))
    records.write_bytes(raw)

    def no_reserialization(*args, **kwargs):
        pytest.fail("validated JSON should not be serialized again")

    monkeypatch.setattr(rust_import_copy.json, "dumps", no_reserialization)
    payload, count = rust_import_copy._request(records)
    assert count == 1 and json.loads(payload) == oracle
    assert raw in payload


@pytest.mark.parametrize(
    "raw",
    [
        rb'[{"unknown":-0,"sequence":-0}]',
        rb'[{"nested":[-3.100,10e-200,0.0]}]',
        rb'[{"escaped":"\ud83e\uddea","upper":"\uD83e\uDDea"}]',
        rb'[{"surrogate_like_literal":"\\ud800"}]',
    ],
)
def test_packet_edge_cases_keep_canonical_wire_bytes(tmp_path, raw):
    records = tmp_path / "input.json"
    records.write_bytes(raw)
    assert rust_import_copy._request(records) == (canonical(raw), 1)


@pytest.mark.parametrize(
    "raw",
    [
        rb'[{"unknown":{"\u0061":1,"a":2}}]',
        rb'[{"a":{"duplicate":false,"duplicate":true}}]',
        rb'[{"surrogate":"\ud800"}]',
        rb'[{"\udfff":0}]',
        rb'[{"future":[1e999]}]',
        rb'[{"future":NaN}]',
        rb'[{"future":Infinity}]',
        b"\xef\xbb\xbf[{}]",
        b'[{"invalid":"\xed\xa0\x80"}]',
        b'[{"invalid":"\xff"}]',
        b"[]",
        b"{}",
        b"[" + b"{}," * 100 + b"{}]",
    ],
)
def test_invalid_packet_never_crosses_wrapper(tmp_path, raw):
    records = tmp_path / "input.json"
    records.write_bytes(raw)
    with pytest.raises(_BridgeError, match="invalid_input"):
        rust_import_copy._request(records)


def test_original_and_canonical_limits_are_both_preserved(tmp_path, monkeypatch):
    records = tmp_path / "input.json"
    dense = b'[{"a":1}]'
    raw = b" " * 251 + dense
    old = canonical(raw)
    records.write_bytes(raw)
    # The input fits but its raw frame would be larger; the old compact frame fits.
    monkeypatch.setattr(rust_import_copy, "_MAX", len(raw))
    assert rust_import_copy._request(records) == (old, 1)

    records.write_bytes(dense)
    monkeypatch.setattr(rust_import_copy, "_MAX", len(old))
    assert rust_import_copy._request(records) == (old, 1)
    monkeypatch.setattr(rust_import_copy, "_MAX", len(old) - 1)
    with pytest.raises(_BridgeError, match="packet_too_large"):
        rust_import_copy._request(records)

    records.write_bytes(raw)
    monkeypatch.setattr(rust_import_copy, "_MAX", len(raw) - 1)
    with pytest.raises(_BridgeError, match="packet_too_large"):
        rust_import_copy._request(records)
