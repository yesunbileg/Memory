import os
import random
import struct
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_pem_guard
from ai_memory.segments import mask_for_upload

pytestmark = pytest.mark.usefixtures("isolate_mask_helpers")


_LABELS = [f"TEST {i} PRIVATE KEY" for i in range(28)]
_BODY = "synthetic κείμενο — key body\r\n" * 23_000
_RAW = (
    'prefix only & password="synthetic-header"\n'
    + "".join(f"-----BEGIN {label}-----\r\n" for label in _LABELS)
    + _BODY
    + "".join(f"-----END {label}-----\n" for label in reversed(_LABELS))
    + "benign non-secret suffix 🧪"
)


def _union(spans):
    result = []
    for start, end in sorted(spans):
        if result and start <= result[-1][1]:
            result[-1] = (result[-1][0], max(end, result[-1][1]))
        else:
            result.append((start, end))
    return result


def _packet(tail):
    chunks = [b"KPM1"]
    for start, end in _union(privacy._private_key_payload_spans(tail)):
        value = tail[start:end]
        chunks.append(
            struct.pack("<III", len(tail[:start].encode()), len(tail[:end].encode()), len(value))
        )
        chunks.append("".join(ch if ch in "\r\n" else "*" for ch in value).encode())
    return b"".join(chunks)


def _marker_corpus():
    rng = random.Random(402818)
    markers = (
        "-----BEGIN PRIVATE KEY-----",
        "-----END PRIVATE KEY-----",
        "-----BEGIN PGP PRIVATE KEY BLOCK-----",
        "-----END PGP PRIVATE KEY BLOCK-----",
        "-----BEGIN 7 2 PRIVATE KEY-----",
        "-----END 7 2 PRIVATE KEY-----",
        "-----BEGIN PUBLIC KEY-----",
        "-----END PUBLIC KEY-----",
        "-----BEGIN private KEY-----",
        "-----END V PRIVATE KEY-----",
        "-----BEGIN V PRIVATE KEY-----",
        "END PGP PRIVATE KEY BLOCK-----",
        "BEGIN PRIVATE KEY-----",
        "END PRIVATE KEY-----",
        "🧪ᠠ synthetic body\r\n",
        "é\u0085\u2029\n",
        "-----",
        "",
    )
    return ["".join(rng.choices(markers, k=rng.randint(1, 32))) for _ in range(1600)]


def test_indexed_proof_matches_old_on_legacy_overlap_and_unicode():
    for text in _marker_corpus():
        assert privacy._private_key_payload_union(text) == _union(
            privacy._private_key_payload_spans(text)
        ), text


@pytest.fixture
def helper(monkeypatch, tmp_path):
    path = tmp_path / "memory-rust-sync-clock"
    path.touch()
    monkeypatch.setattr(rust_pem_guard, "bundled_helper", lambda _: path)
    return path


def test_native_applies_overlapping_pem_payload_before_other_span_render(monkeypatch, helper):
    with monkeypatch.context() as legacy:
        legacy.setattr(rust_pem_guard, "mask_pem_tail", lambda *_: None)
        expected = privacy.redact_sensitive(_RAW)
    observed = []

    def run(args, **kwargs):
        assert args == [helper, "--mask-pem-tail"]
        assert "synthetic" not in repr(args) and "synthetic" not in repr(kwargs["env"])
        tail = kwargs["input"].decode()
        assert tail.startswith("-----BEGIN TEST 0 PRIVATE KEY-----")
        assert 'password="' not in tail
        observed.append(tail)
        return subprocess.CompletedProcess(args, 0, _packet(tail), b"")

    monkeypatch.setattr(rust_pem_guard.subprocess, "run", run)
    original = privacy._mask_spans

    def witness(text, spans):
        assert "synthetic κείμενο" not in text and "benign non-secret suffix 🧪" in text
        return original(text, spans)

    monkeypatch.setattr(privacy, "_mask_spans", witness)
    result = privacy.redact_sensitive(_RAW)
    assert len(observed) == 1 and result.encode() == expected.encode()
    assert privacy.snapshot_sha256(result) == privacy.snapshot_sha256(expected)


@pytest.mark.parametrize("bad", ["missing", "range", "stars", "newline", "extra", "timeout"])
def test_bad_key_mask_falls_back_exactly(monkeypatch, helper, bad):
    with monkeypatch.context() as legacy:
        legacy.setattr(rust_pem_guard, "mask_pem_tail", lambda *_: None)
        expected = privacy.redact_sensitive(_RAW)

    def run(args, **kwargs):
        if bad == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        reply = _packet(kwargs["input"].decode())
        if bad == "missing":
            reply = b"KPM1"
        elif bad == "range":
            reply = reply[:4] + b"\0" * 4 + reply[8:]
        elif bad == "stars":
            reply = reply[:-1] + b"x"
        elif bad == "newline":
            reply = reply.replace(b"\r\n", b"\n\r", 1)
        elif bad == "extra":
            reply += b"x"
        return subprocess.CompletedProcess(args, 0, reply, b"")

    monkeypatch.setattr(rust_pem_guard.subprocess, "run", run)
    assert privacy.redact_sensitive(_RAW) == expected


def test_real_pem_replacement_is_used_in_outbound_mask_and_preserves_bytes(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_PEM_TEST_BINARY")
    helper = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not helper.is_file():
        pytest.skip("build and supply real clock to exercise native PEM replacement")
    monkeypatch.setattr(rust_pem_guard, "bundled_helper", lambda _: helper)
    for text in _marker_corpus()[:160]:
        result = subprocess.run(
            [helper, "--mask-pem-tail"],
            input=text.encode(),
            capture_output=True,
            timeout=2,
            check=True,
        )
        assert result.stdout == _packet(text) and not result.stderr, text
    real_mask = rust_pem_guard.mask_pem_tail
    calls = []

    def witness(*args):
        result = real_mask(*args)
        calls.append(result)
        return result

    monkeypatch.setattr(rust_pem_guard, "mask_pem_tail", witness)
    actual = mask_for_upload(_RAW)
    assert len(calls) == 1 and calls[0] is not None
    monkeypatch.setattr(rust_pem_guard, "mask_pem_tail", lambda *_: None)
    assert actual == mask_for_upload(_RAW)
    assert not privacy.find_sensitive(actual)
    assert "benign non-secret suffix 🧪" in actual and "synthetic κείμενο" not in actual
