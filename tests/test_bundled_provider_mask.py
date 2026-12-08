import os
import struct
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_provider_guard

pytestmark = pytest.mark.usefixtures("isolate_mask_helpers")


_KEY = "ghp_AbCdEfGhIjKlMnOpQrSt"
_OUTER = "ya29." + _KEY
_FILL = "unrelated Markdown 🧪 é text\r\n" * 38_000
_DATA = _FILL + f'ж{_OUTER}é\npassword="{_KEY}"; cookie="SID=synthetic"\n'


def _packet(data):
    return b"PRM1" + b"".join(
        struct.pack("<II", *match.span()) + b"*" * len(match.group())
        for match in privacy._PROVIDER_TOKEN_BYTES.finditer(data)
    )


@pytest.fixture
def native_route(monkeypatch, tmp_path):
    executable = tmp_path / "memory-rust-sync-clock"
    executable.touch()
    monkeypatch.setattr(rust_provider_guard, "bundled_helper", lambda _: executable)
    return executable


def test_native_replacement_is_used_in_combination_with_other_redaction(monkeypatch, native_route):
    with monkeypatch.context() as context:
        context.setattr(rust_provider_guard, "mask_token_tail", lambda *_: None)
        want = privacy.redact_sensitive(_DATA)

    called = []

    def run(args, **kwargs):
        assert args == [native_route, "--mask-provider-tail"]
        tail = kwargs["input"]
        assert tail.endswith(f'ж{_OUTER}é\npassword="{_KEY}"; cookie="SID=synthetic"\n'.encode())
        assert len(tail.decode()) < len(_DATA)
        assert _KEY not in repr(args) and _KEY not in repr(kwargs["env"])
        called.append(tail)
        return subprocess.CompletedProcess(args, 0, _packet(tail), b"")

    monkeypatch.setattr(rust_provider_guard.subprocess, "run", run)
    original = privacy._mask_spans

    def witness(text, spans):
        # Provider tokens are already replaced by the Rust packet, before the
        # existing assignment/cookie/entropy span renderer runs.
        assert _KEY not in text
        return original(text, spans)

    monkeypatch.setattr(privacy, "_mask_spans", witness)
    got = privacy.redact_sensitive(_DATA)
    assert called and got == want
    assert privacy.snapshot_sha256(got) == privacy.snapshot_sha256(want)
    assert got.count("\r") == _DATA.count("\r")
    assert got.count("\n") == _DATA.count("\n")
    assert privacy.find_sensitive(got) == []


@pytest.mark.parametrize("bad", ["missing", "overlap", "literal", "extra", "timeout", "stderr"])
def test_bad_native_output_preserves_exact_python_mask(monkeypatch, native_route, bad):
    with monkeypatch.context() as context:
        context.setattr(rust_provider_guard, "mask_token_tail", lambda *_: None)
        want = privacy.redact_sensitive(_DATA)

    called = []

    def run(args, **kwargs):
        data = kwargs["input"]
        called.append(data)
        good = _packet(data)
        if bad == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        if bad == "overlap":
            start = data.find(_KEY.encode())
            altered = b"PRM1" + struct.pack("<II", start, start + len(_KEY)) + b"*" * len(_KEY)
        elif bad == "literal":
            altered = good[:-1] + b"x"
        elif bad == "extra":
            altered = good + b"extra"
        elif bad == "missing":
            altered = b"PRM1"
        else:
            altered = good
        return subprocess.CompletedProcess(args, 0, altered, b"err" if bad == "stderr" else b"")

    monkeypatch.setattr(rust_provider_guard.subprocess, "run", run)
    assert privacy.redact_sensitive(_DATA) == want
    assert called


def test_simple_early_cross_fence_and_mixed_prefix_never_start_mask_child(
    monkeypatch, native_route
):
    def should_not_run(*args, **kwargs):
        pytest.fail("provider mask launched without exact bounded coverage")

    monkeypatch.setattr(rust_provider_guard.subprocess, "run", should_not_run)
    for text in (
        _KEY,
        _FILL[: 256 * 1024] + " " + _KEY,
        _KEY + _FILL,
        _KEY + _DATA,
        (_FILL + "ya29." + "a" * 70_000 + _KEY).replace(" ", "-"),
    ):
        assert _KEY not in privacy.redact_sensitive(text)


def test_real_native_provider_mask_bytes_and_fence(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_PROVIDER_GUARD_TEST_BINARY")
    binary = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not binary.is_file():
        pytest.skip("build and supply sync clock for native provider mask parity")
    monkeypatch.setattr(rust_provider_guard, "bundled_helper", lambda _: binary)
    for text in (
        "",
        f"🧪{_OUTER}é \r\n{_KEY}ж",
        "prefix_" + _KEY,
        "é SG.AbCdEfGhIj_1.AbCdEfGhIjKlMn_1 ж",
    ):
        data = text.encode("utf-8")
        result = subprocess.run(
            [binary, "--mask-provider-tail"], input=data, capture_output=True, timeout=2, check=True
        )
        assert result.stderr == b"" and result.stdout == _packet(data)
    verified = []
    native_mask = rust_provider_guard.mask_token_tail

    def witness(*args):
        rendered = native_mask(*args)
        assert rendered is not None and _KEY not in rendered
        verified.append(rendered)
        return rendered

    monkeypatch.setattr(rust_provider_guard, "mask_token_tail", witness)
    expected = privacy.redact_sensitive(_DATA)
    monkeypatch.setattr(rust_provider_guard, "mask_token_tail", lambda *_: None)
    assert len(verified) == 1 and expected == privacy.redact_sensitive(_DATA)
