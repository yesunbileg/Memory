import os
import random
import struct
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_provider_guard, rust_provider_url
from ai_memory.segments import mask_for_upload

_PREFIX = "ordinary archived Markdown with https://example.invalid/page and a note.\r\n" * 15_000
_KEY = "ghp_AbCdEfGhIjKlMnOpQrSt"
_SECRET = "синтé🧪-example-value"
_TEXT = _PREFIX + (
    f"notes: ✓ https://user:{_KEY}@fixture.invalid/ "
    f"and \u0301K://user:{_SECRET}@example.invalid/\r\n"
)
_RECORD = struct.Struct("<III")


def _packet(request):
    assert request.startswith(b"PVQ1")
    tail = request[4:]
    provider = b"PRM1" + b"".join(
        struct.pack("<II", *match.span()) + b"*" * len(match.group())
        for match in privacy._PROVIDER_TOKEN_BYTES.finditer(tail)
    )
    text = tail.decode()
    urls = [b"URM1"]
    for match in privacy.PATTERNS["url_password"].finditer(text):
        start, end = match.span("value")
        if end - start in {4, 8} or not privacy._requires_mask(text, (start, end)):
            continue
        urls.append(_RECORD.pack(len(text[:start].encode()), len(text[:end].encode()), end - start))
        urls.append(b"*" * (end - start))
    return b"PVM1" + struct.pack("<I", len(provider)) + provider + b"".join(urls)


def _legacy(monkeypatch, raw):
    with monkeypatch.context() as old:
        old.setattr(rust_provider_url, "mask_provider_url_tail", lambda *_: None)
        old.setattr(rust_provider_guard, "mask_token_tail", lambda *_: None)
        return mask_for_upload(raw)


@pytest.fixture
def helper(monkeypatch, tmp_path):
    binary = tmp_path / "memory-rust-sync-clock"
    binary.touch()
    monkeypatch.setattr(rust_provider_url, "bundled_helper", lambda _: binary)
    return binary


@pytest.mark.usefixtures("qualified_local_mask_protocol")
def test_one_provider_url_child_covers_overlapping_unicode_and_legacy_bytes(monkeypatch, helper):
    baseline = _legacy(monkeypatch, _TEXT)
    called = []

    def invoke(args, **kwargs):
        assert args == [helper, "--mask-provider-url-tail"]
        for secret in (_KEY, _SECRET):
            assert all(secret not in str(arg) for arg in args)
            assert all(secret not in value for value in kwargs["env"].values())
        packet = kwargs["input"]
        assert len(packet) <= 4 * 64 * 1024 + 4 and _SECRET.encode() in packet
        called.append(args)
        return subprocess.CompletedProcess(args, 0, _packet(packet), b"")

    def no_single(*args):
        pytest.fail("complete provider/URL batch launched a separate provider child")

    monkeypatch.setattr(rust_provider_url.subprocess, "run", invoke)
    monkeypatch.setattr(rust_provider_guard, "mask_token_tail", no_single)
    result = mask_for_upload(_TEXT)
    assert len(called) == 1 and result.encode() == baseline.encode()
    assert privacy.snapshot_sha256(result) == privacy.snapshot_sha256(baseline)
    assert _KEY not in result and _SECRET not in result and not privacy.find_sensitive(result)


@pytest.mark.parametrize("kind", ["omitted-url", "bad-offset", "literal", "extra", "timeout"])
def test_inexact_packet_cannot_discard_url_or_provider_mask(monkeypatch, helper, kind):
    baseline = _legacy(monkeypatch, _TEXT)

    def invoke(args, **kwargs):
        packet = _packet(kwargs["input"])
        if kind == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        if kind == "omitted-url":
            decoded = 8 + struct.unpack_from("<I", packet, 4)[0]
            packet = packet[:decoded] + b"URM1"
        elif kind == "bad-offset":
            packet = packet[:4] + b"\xff" * 4 + packet[8:]
        elif kind == "literal":
            packet = packet[:-1] + b"x"
        else:
            packet += b"x"
        return subprocess.CompletedProcess(args, 0, packet, b"")

    monkeypatch.setattr(rust_provider_url.subprocess, "run", invoke)
    assert mask_for_upload(_TEXT) == baseline


def test_prefix_and_short_url_uncertainty_stays_legacy(monkeypatch, helper):
    def should_not_run(*args, **kwargs):
        pytest.fail("out-of-scope URL profile attempted a native request")

    monkeypatch.setattr(rust_provider_url.subprocess, "run", should_not_run)
    for raw in (
        "https://user:earlier-sensitive-value@example.invalid\n" + _TEXT,
        _TEXT + "\nhttps://user:Zp91@host.invalid",
        _TEXT + " https://user:short-live-placeholder@example.invalid\ud800",
    ):
        assert mask_for_upload(raw) == _legacy(monkeypatch, raw)


def test_real_helper_preserves_exact_boundaries_and_values_in_seeded_url_corpus(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_PROVIDER_URL_TEST_BINARY")
    helper = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not helper.is_file():
        pytest.skip("build and supply bundled clock for provider/URL parity")
    monkeypatch.setattr(rust_provider_url, "bundled_helper", lambda _: helper)
    rng = random.Random(395700)
    for _ in range(180):
        parts = []
        for _ in range(rng.randrange(1, 9)):
            prefix = rng.choice(("", "🧪", "é", ".", "a", " ", "\u0301"))
            scheme = rng.choice(("https", "ftp", "K", "İ", "A+9", "s-s", "ſ"))
            username = rng.choice(("", "user", "emptyß", "non/a", "á"))
            value = rng.choice(
                (_KEY, _SECRET, "short", "test", "your_password_here", "a b", "*****")
            )
            ending = rng.choice(("@host", "/host", " host", "@host/\n", "@", "\u001f@"))
            parts.append(f"{prefix}{scheme}://{username}:{value}{ending}")
        text = ";\n".join(parts)
        request = b"PVQ1" + text.encode()
        reply = subprocess.run(
            [helper, "--mask-provider-url-tail"],
            input=request,
            capture_output=True,
            timeout=2,
            check=True,
        )
        assert not reply.stderr and reply.stdout == _packet(request), text

    observed = []
    actual = rust_provider_url.mask_provider_url_tail

    def witness(*args):
        result = actual(*args)
        observed.append(result)
        return result

    monkeypatch.setattr(rust_provider_url, "mask_provider_url_tail", witness)
    native = mask_for_upload(_TEXT)
    assert len(observed) == 1 and observed[0] is not None
    assert native.encode() == _legacy(monkeypatch, _TEXT).encode()
