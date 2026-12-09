import os
import struct
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_cookie_guard, rust_mask_pair, rust_provider_guard

_PREFIX = "ordinary Markdown line before credential example.\n" * 23_000
_KEY = "ghp_AbCdEfGhIjKlMnOpQrSt"
_COOKIE = "синтетик-🧪-cookie"
_MIX = _PREFIX + (
    f'template {" " * 25}SID={_COOKIE}; HSID={_KEY}; SID=test\r\npassword="{_KEY}" and after\n'
)


def _provider_packet(tail):
    return b"PRM1" + b"".join(
        struct.pack("<II", *match.span()) + b"*" * len(match.group())
        for match in privacy._PROVIDER_TOKEN_BYTES.finditer(tail)
    )


def _cookie_packet(tail):
    chunks = [b"CRM1"]
    text = tail.decode()
    for match in privacy.PATTERNS["google_cookie"].finditer(text):
        start, end = match.span("value")
        if end - start in {4, 8} or not privacy._requires_mask(text, (start, end)):
            continue
        chunks.append(
            struct.pack("<III", len(text[:start].encode()), len(text[:end].encode()), end - start)
        )
        chunks.append(b"*" * (end - start))
    return b"".join(chunks)


def _packet(request):
    assert request.startswith(b"PCQ1")
    from_cookie = struct.unpack_from("<I", request, 4)[0]
    tail = request[8:]
    provider = _provider_packet(tail)
    cookie_tail = tail[from_cookie:]
    assert not cookie_tail.startswith(b"template")
    return b"PCM1" + struct.pack("<I", len(provider)) + provider + _cookie_packet(cookie_tail)


@pytest.mark.usefixtures("qualified_local_mask_protocol")
def test_one_child_produces_union_of_provider_cookie_and_other_rules(monkeypatch, tmp_path):
    helper = tmp_path / "memory-rust-sync-clock"
    helper.touch()
    with monkeypatch.context() as context:
        context.setattr(rust_mask_pair, "mask_tail_pair", lambda *_: None)
        context.setattr(rust_provider_guard, "mask_token_tail", lambda *_: None)
        context.setattr(rust_cookie_guard, "mask_cookie_tail", lambda *_: None)
        expected = privacy.redact_sensitive(_MIX)
    spawned = []

    def should_not_run(*args):
        pytest.fail("batch copied a known family to its individual route")

    def invoke(args, **kwargs):
        assert args == [helper, "--mask-provider-cookie-tail"]
        assert _COOKIE not in repr(args) and _COOKIE not in repr(kwargs["env"])
        spawned.append(args)
        return subprocess.CompletedProcess(args, 0, _packet(kwargs["input"]), b"")

    monkeypatch.setattr(rust_mask_pair, "bundled_helper", lambda _: helper)
    monkeypatch.setattr(rust_mask_pair.subprocess, "run", invoke)
    monkeypatch.setattr(rust_provider_guard, "mask_token_tail", should_not_run)
    monkeypatch.setattr(rust_cookie_guard, "mask_cookie_tail", should_not_run)
    got = privacy.redact_sensitive(_MIX)
    assert len(spawned) == 1 and got.encode() == expected.encode()
    assert _KEY not in got and _COOKIE not in got
    assert " SID=test\r\n" in got
    assert privacy.snapshot_sha256(got) == privacy.snapshot_sha256(expected)


@pytest.mark.parametrize("bad", ["provider", "cookie", "length", "timeout", "trailer"])
@pytest.mark.usefixtures("qualified_local_mask_protocol")
def test_malformed_pair_cannot_discard_independent_masks(monkeypatch, tmp_path, bad):
    helper = tmp_path / "memory-rust-sync-clock"
    helper.touch()
    with monkeypatch.context() as context:
        context.setattr(rust_mask_pair, "mask_tail_pair", lambda *_: None)
        context.setattr(rust_provider_guard, "mask_token_tail", lambda *_: None)
        context.setattr(rust_cookie_guard, "mask_cookie_tail", lambda *_: None)
        expected = privacy.redact_sensitive(_MIX)
    called = []

    def invoke(args, **kwargs):
        called.append(args[1])
        request = kwargs["input"]
        if args[1] == "--mask-provider-cookie-tail":
            reply = _packet(request)
            cookie_offset = 8 + struct.unpack_from("<I", reply, 4)[0]
            if bad == "provider":
                reply = reply[:8] + b"XXXX" + reply[12:]
            elif bad == "cookie":
                reply = reply[:cookie_offset] + b"XXXX" + reply[cookie_offset + 4 :]
            elif bad == "length":
                reply = reply[:4] + b"\xff" * 4 + reply[8:]
            elif bad == "timeout":
                raise subprocess.TimeoutExpired(args, 2)
            else:
                reply += b"unexpected"
        elif args[1] == "--mask-provider-tail":
            reply = _provider_packet(request)
        else:
            assert args[1] == "--mask-google-cookie-tail"
            reply = _cookie_packet(request)
        return subprocess.CompletedProcess(args, 0, reply, b"")

    monkeypatch.setattr(rust_mask_pair, "bundled_helper", lambda _: helper)
    monkeypatch.setattr(rust_provider_guard, "bundled_helper", lambda _: helper)
    monkeypatch.setattr(rust_cookie_guard, "bundled_helper", lambda _: helper)
    monkeypatch.setattr(rust_mask_pair.subprocess, "run", invoke)
    assert privacy.redact_sensitive(_MIX) == expected
    assert called == [
        "--mask-provider-cookie-tail",
        "--mask-provider-tail",
        "--mask-google-cookie-tail",
    ]


def test_real_pair_and_global_short_context_match_individual_and_python(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_PROVIDER_COOKIE_TEST_BINARY")
    helper = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not helper.is_file():
        pytest.skip("build and supply bundled sync clock for native pair parity")
    for module in (rust_mask_pair, rust_provider_guard, rust_cookie_guard):
        monkeypatch.setattr(module, "bundled_helper", lambda _: helper)
    native = rust_mask_pair.mask_tail_pair
    witnessed = []

    def witness(*args):
        result = native(*args)
        witnessed.append(result)
        return result

    monkeypatch.setattr(rust_mask_pair, "mask_tail_pair", witness)
    protected = privacy.redact_sensitive(_MIX)
    raw = _MIX.replace("template", "marker--")
    short = privacy.redact_sensitive(raw)
    assert witnessed[0] is not None and witnessed[1] is None
    assert " SID=test\r\n" in protected and " SID=****\r\n" in short
    monkeypatch.setattr(rust_mask_pair, "mask_tail_pair", lambda *_: None)
    assert protected == privacy.redact_sensitive(_MIX)
    assert short == privacy.redact_sensitive(raw)
    monkeypatch.setattr(rust_provider_guard, "mask_token_tail", lambda *_: None)
    monkeypatch.setattr(rust_cookie_guard, "mask_cookie_tail", lambda *_: None)
    assert protected == privacy.redact_sensitive(_MIX)
    assert short == privacy.redact_sensitive(raw)
