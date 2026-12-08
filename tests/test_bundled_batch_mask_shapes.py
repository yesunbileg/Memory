import os
import struct
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_mask_shape
from ai_memory.segments import mask_for_upload

_A = "🧪example synthetic text\r\n" * 1700
_B = "ϵsample synthetic key body\n" * 1600
_RAW = (
    f"open\npassword='''{_A}'''\nleave this alone\n"
    f"-----BEGIN TEST PRIVATE KEY-----\r\n{_B}-----END TEST PRIVATE KEY-----\r\n"
)


def _shape_reply(packet):
    assert packet.startswith(b"BMS1")
    (n,) = struct.unpack_from("<I", packet, 4)
    assert n == 2
    offset = 8
    output = bytearray()
    for expected in (_A, "\r\n" + _B):
        length, breaks = struct.unpack_from("<II", packet, offset)
        assert length == len(expected)
        offset += 8
        actual = list(struct.iter_unpack("<Ic", packet[offset : offset + breaks * 5]))
        assert actual == [(i, ch.encode()) for i, ch in enumerate(expected) if ch in "\r\n"]
        output.extend("".join(ch if ch in "\r\n" else "*" for ch in expected).encode())
        offset += breaks * 5
    assert offset == len(packet)
    return bytes(output)


@pytest.fixture
def helper(monkeypatch, tmp_path):
    binary = tmp_path / "memory-rust-sync-clock"
    binary.touch()
    monkeypatch.setattr(rust_mask_shape, "_binary", lambda: binary)
    return binary


def test_one_real_policy_batch_sends_only_replacement_shapes(monkeypatch, helper):
    with monkeypatch.context() as legacy:
        legacy.setattr(rust_mask_shape, "render_masks", lambda shapes: None)
        expected = mask_for_upload(_RAW)
    calls = []

    def invoke(args, **kwargs):
        assert args == [helper, "--render-mask-shapes"]
        packet = bytes(kwargs["input"])
        assert b"synthetic" not in packet and "synthetic" not in repr(kwargs["env"])
        calls.append(args)
        return subprocess.CompletedProcess(args, 0, _shape_reply(packet), b"")

    monkeypatch.setattr(rust_mask_shape.subprocess, "run", invoke)
    got = mask_for_upload(_RAW)
    assert len(calls) == 1
    assert got.encode() == expected.encode()
    assert privacy.snapshot_sha256(got) == privacy.snapshot_sha256(expected)
    assert "leave this alone" in got and not privacy.find_sensitive(got)


@pytest.mark.parametrize("bad", ["wrong-break", "omits-shape", "wrong-star", "status", "timeout"])
def test_invalid_batch_reverts_to_original_field_policy(monkeypatch, helper, bad):
    with monkeypatch.context() as legacy:
        legacy.setattr(rust_mask_shape, "render_masks", lambda shapes: None)
        want = mask_for_upload(_RAW)

    def invoke(args, **kwargs):
        if bad == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        answer = _shape_reply(bytes(kwargs["input"]))
        if bad == "wrong-break":
            answer = answer.replace(b"\r\n", b"\n\r", 1)
        elif bad == "omits-shape":
            answer = answer[: len(_A)]
        elif bad == "wrong-star":
            answer = b"X" + answer[1:]
        return subprocess.CompletedProcess(args, 1 if bad == "status" else 0, answer, b"")

    monkeypatch.setattr(rust_mask_shape.subprocess, "run", invoke)
    assert mask_for_upload(_RAW) == want


def test_real_batch_applies_to_actual_outbound_and_matches_legacy(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_BATCH_SHAPES_TEST_BINARY")
    helper = Path(supplied).resolve() if supplied else rust_mask_shape._binary()
    if not supplied and not helper.is_file():
        pytest.skip("build and supply bundled sync clock for actual batch parity")
    monkeypatch.setattr(rust_mask_shape, "_binary", lambda: helper)
    native = rust_mask_shape.render_masks
    witnessed = []

    def call(shapes):
        answer = native(shapes)
        assert answer is not None
        witnessed.append(answer)
        return answer

    monkeypatch.setattr(rust_mask_shape, "render_masks", call)
    raw_masked = mask_for_upload(_RAW)
    assert len(witnessed) == 1 and len(raw_masked) == len(_RAW)
    monkeypatch.setattr(rust_mask_shape, "render_masks", lambda shapes: None)
    assert raw_masked == mask_for_upload(_RAW)


def test_small_or_already_native_large_spans_do_not_enter_batch(monkeypatch):
    def no_batch(*args):
        pytest.fail("ineligible spans invoked the batch renderer")

    monkeypatch.setattr(rust_mask_shape, "render_masks", no_batch)
    monkeypatch.setattr(rust_mask_shape, "render_mask", lambda *_: None)
    for unit in ("å\r\n" * 20, "å\r\n" * 22_000):
        source = unit + "keep" + unit
        second = len(unit) + len("keep")
        outcome = privacy._mask_spans(source, [(0, len(unit)), (second, len(source))])
        assert "å" not in outcome and "keep" in outcome
        assert outcome.count("\r\n") == source.count("\r\n")
