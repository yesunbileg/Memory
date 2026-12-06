import hashlib
import os
import struct
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_mask_shape
from ai_memory.segments import mask_for_upload

_PREFIX = "🧪 before\n-----BEGIN PRIVATE KEY-----"
_SUFFIX = "-----END PRIVATE KEY-----\r\nafter"
_SECRET = ("жэ🤖e\u0301\r\nrest\u2028\x00" * 5_700) + "\n"
_INPUT = _PREFIX + _SECRET + _SUFFIX
_MASK = "".join(c if c in "\r\n" else "*" for c in _SECRET)
_EXPECTED = _PREFIX + _MASK + _SUFFIX


def test_outbound_mask_runs_native_without_transmitting_literal(monkeypatch, tmp_path):
    binary = tmp_path / "local-helper"
    binary.touch()
    monkeypatch.setattr(rust_mask_shape, "_binary", lambda: binary)
    invoked = []

    def invoke(args, **kwargs):
        assert args == [binary, "--render-mask-shape"]
        packet = bytes(kwargs["input"])
        assert packet[:4] == b"MSK1"
        assert struct.unpack("<I", packet[4:8]) == (len(_SECRET),)
        assert list(struct.iter_unpack("<Ic", packet[8:])) == [
            (offset, char.encode("ascii"))
            for offset, char in enumerate(_SECRET)
            if char in "\r\n"
        ]
        assert kwargs["capture_output"] and kwargs["timeout"] == 2
        invoked.append(packet)
        return subprocess.CompletedProcess(args, 0, _MASK.encode(), b"")

    monkeypatch.setattr(rust_mask_shape.subprocess, "run", invoke)
    result = mask_for_upload(_INPUT)
    assert len(invoked) == 1
    assert result == _EXPECTED
    assert privacy.find_sensitive(result) == []
    assert privacy.snapshot_sha256(result) == hashlib.sha256(_EXPECTED.encode("utf-8")).hexdigest()


@pytest.mark.parametrize("failure", ["timeout", "error", "stderr", "literal", "bad_length", "lost_break", "swapped_breaks"])
def test_invalid_native_output_keeps_exact_verified_redaction(monkeypatch, tmp_path, failure):
    binary = tmp_path / "local-helper"
    binary.touch()
    monkeypatch.setattr(rust_mask_shape, "_binary", lambda: binary)

    def invoke(args, **kwargs):
        if failure == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        if failure == "error":
            raise OSError()
        raw = _MASK.encode()
        stderr = b""
        if failure == "stderr":
            stderr = b"unexpected"
        elif failure == "literal":
            raw = b"x" + raw[1:]
        elif failure == "bad_length":
            raw = raw[:-1]
        elif failure == "lost_break":
            raw = raw.replace(b"\r", b"*")
        elif failure == "swapped_breaks":
            raw = raw.replace(b"\r\n", b"\n\r")
        return subprocess.CompletedProcess(args, 0, raw, stderr)

    monkeypatch.setattr(rust_mask_shape.subprocess, "run", invoke)
    assert mask_for_upload(_INPUT) == _EXPECTED


def test_short_masks_do_not_run_helper(monkeypatch):
    def fail():
        pytest.fail("small redaction attempted to boot native process")

    monkeypatch.setattr(rust_mask_shape, "_binary", fail)
    assert mask_for_upload('password="synthetic"') == 'password="*********"'


def test_bundled_mask_shape_real_native_parity(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_MASK_SHAPE_TEST_BINARY")
    binary = Path(supplied).resolve() if supplied else rust_mask_shape._binary()
    if not supplied and not binary.is_file():
        pytest.skip("build and supply the bundled sync clock to exercise real Rust")
    monkeypatch.setattr(rust_mask_shape, "_binary", lambda: binary)
    original = rust_mask_shape.render_mask
    witnessed = []

    def witness(*args):
        result = original(*args)
        assert result == _MASK
        witnessed.append(result)
        return result

    monkeypatch.setattr(rust_mask_shape, "render_mask", witness)
    assert mask_for_upload(_INPUT) == _EXPECTED
    assert len(witnessed) == 1
