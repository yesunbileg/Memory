import os
import struct
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_cookie_guard, rust_provider_guard

pytestmark = pytest.mark.usefixtures("isolate_mask_helpers")


_PREFIX = "same Markdown paragraph before the secret.\n" * 25_000
_VALUE = "🧪синтетик-é"
_TOKEN = "ghp_AbCdEfGhIjKlMnOpQrSt"
_TEXT = _PREFIX + (
    f'α\u0301__Secure-1PSID={_VALUE}; HSID={_TOKEN}\r\npassword="independent-{_TOKEN}"\r\n'
)


def _packet(tail):
    chunks = [b"CRM1"]
    for match in privacy.PATTERNS["google_cookie"].finditer(tail):
        start, end = match.span("value")
        if end - start in {4, 8} or not privacy._requires_mask(tail, (start, end)):
            continue
        byte_start = len(tail[:start].encode())
        byte_end = len(tail[:end].encode())
        chunks.append(struct.pack("<III", byte_start, byte_end, end - start))
        chunks.append(b"*" * (end - start))
    return b"".join(chunks)


@pytest.fixture
def helper(monkeypatch, tmp_path):
    path = tmp_path / "memory-rust-sync-clock"
    path.touch()
    monkeypatch.setattr(rust_cookie_guard, "bundled_helper", lambda name: path)
    return path


@pytest.mark.usefixtures("qualified_local_mask_protocol")
def test_native_cookie_replacements_and_provider_overlay_preserve_exact_bytes(monkeypatch, helper):
    with monkeypatch.context() as context:
        context.setattr(rust_cookie_guard, "mask_cookie_tail", lambda *_: None)
        context.setattr(rust_provider_guard, "mask_token_tail", lambda *_: None)
        expected = privacy.redact_sensitive(_TEXT)

    monkeypatch.setattr(
        rust_provider_guard,
        "mask_token_tail",
        lambda text, *_: text.replace(_TOKEN, "*" * len(_TOKEN)),
    )
    received = []

    def run(args, **kwargs):
        assert args == [helper, "--mask-google-cookie-tail"]
        tail = kwargs["input"].decode()
        assert tail.startswith("\u0301__Secure-1PSID=")
        assert _VALUE not in repr(args) and _VALUE not in repr(kwargs["env"])
        received.append(tail)
        return subprocess.CompletedProcess(args, 0, _packet(tail), b"")

    monkeypatch.setattr(rust_cookie_guard.subprocess, "run", run)
    original = privacy._mask_spans

    def witness(text, spans):
        assert _VALUE not in text and _TOKEN not in text
        return original(text, spans)

    monkeypatch.setattr(privacy, "_mask_spans", witness)
    rendered = privacy.redact_sensitive(_TEXT)
    assert len(received) == 1 and rendered.encode() == expected.encode()
    assert privacy.snapshot_sha256(rendered) == privacy.snapshot_sha256(expected)
    assert privacy.find_sensitive(rendered) == []


@pytest.mark.parametrize("bad", ["missing", "offset", "bad_count", "literal", "trailer", "timeout"])
@pytest.mark.usefixtures("qualified_local_mask_protocol")
def test_bad_replacements_fall_back_exactly(monkeypatch, helper, bad):
    with monkeypatch.context() as context:
        context.setattr(rust_cookie_guard, "mask_cookie_tail", lambda *_: None)
        expected = privacy.redact_sensitive(_TEXT)
    called = []

    def run(args, **kwargs):
        if args[1] != "--mask-google-cookie-tail":
            raise OSError()
        data = kwargs["input"]
        called.append(data)
        packet = _packet(data.decode())
        if bad == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        if bad == "missing":
            packet = b"CRM1"
        elif bad == "offset":
            packet = packet[:4] + struct.pack("<I", 1) + packet[8:]
        elif bad == "bad_count":
            packet = packet[:12] + struct.pack("<I", 1) + packet[16:]
        elif bad == "literal":
            packet = packet[:-1] + b"x"
        else:
            packet += b"unexpected"
        return subprocess.CompletedProcess(args, 0, packet, b"")

    monkeypatch.setattr(rust_cookie_guard.subprocess, "run", run)
    assert privacy.redact_sensitive(_TEXT) == expected
    assert len(called) == 1


def test_real_cookie_mask_matches_exact_unicode_and_short_literal_fallback(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_GOOGLE_COOKIE_TEST_BINARY")
    executable = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not executable.is_file():
        pytest.skip("build and supply bundled sync clock for cookie mask parity")
    monkeypatch.setattr(rust_cookie_guard, "bundled_helper", lambda name: executable)
    monkeypatch.setattr(rust_provider_guard, "bundled_helper", lambda name: executable)
    for tail in ("", f"🧪SID={_VALUE}\u001cHSID={_TOKEN}", "éSID=synthetic-value", "SID=<fixture>"):
        result = subprocess.run(
            [executable, "--mask-google-cookie-tail"],
            input=tail.encode(),
            capture_output=True,
            timeout=2,
            check=True,
        )
        assert result.stdout == _packet(tail) and not result.stderr

    mask = rust_cookie_guard.mask_cookie_tail
    results = []

    def witness(*args):
        render = mask(*args)
        results.append(render)
        return render

    monkeypatch.setattr(rust_cookie_guard, "mask_cookie_tail", witness)
    want = privacy.redact_sensitive(_TEXT)
    # Short values need document context and cannot be certified by the native
    # packet. Original Python redaction must still mask the additional value.
    with_short = _TEXT + " SID=test"
    want_with_short = privacy.redact_sensitive(with_short)
    assert results[0] is not None and results[1] is None
    assert want_with_short.endswith(" SID=****")
    monkeypatch.setattr(rust_cookie_guard, "mask_cookie_tail", lambda *_: None)
    assert want == privacy.redact_sensitive(_TEXT)
    assert want_with_short == privacy.redact_sensitive(with_short)
