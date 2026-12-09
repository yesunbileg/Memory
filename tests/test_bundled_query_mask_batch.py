import os
import random
import struct
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_mask_pair

pytestmark = pytest.mark.usefixtures("isolate_mask_helpers")


_PREFIX = "ordinary Markdown lines before a synthetic request.\n" * 22_000
_KEY = "ghp_AbCdEfGhIjKlMnOpQrSt"
_COOKIE = "данс-🧪-fixture"
_SOURCES = (
    f"request https://example.invalid/?token=SID={_COOKIE}&apı_Key={_KEY}\r\n"
    f'password="independent-value"\n'
)
_TEXT = _PREFIX + _SOURCES


def _mask_value_packet(tail, label, magic):
    text = tail.decode()
    pieces = [magic]
    for match in privacy.PATTERNS[label].finditer(text):
        start, end = match.span("value")
        if end - start in {4, 8} or not privacy._requires_mask(text, (start, end)):
            continue
        pieces.append(
            struct.pack("<III", len(text[:start].encode()), len(text[:end].encode()), end - start)
        )
        pieces.append(b"*" * (end - start))
    return b"".join(pieces)


def _packet(request):
    cookie_start = struct.unpack_from("<I", request, 4)[0]
    tail = request[8:]
    provider = b"PRM1" + b"".join(
        struct.pack("<II", *m.span()) + b"*" * len(m.group())
        for m in privacy._PROVIDER_TOKEN_BYTES.finditer(tail)
    )
    cookie = _mask_value_packet(tail[cookie_start:], "google_cookie", b"CRM1")
    if request.startswith(b"PCQ1"):
        return b"PCM1" + struct.pack("<I", len(provider)) + provider + cookie
    assert request.startswith(b"PCQ2")
    query = _mask_value_packet(tail, "credential_query", b"QRM1")
    return b"PCM2" + struct.pack("<II", len(provider), len(cookie)) + provider + cookie + query


@pytest.fixture
def local(monkeypatch, tmp_path):
    helper = tmp_path / "memory-rust-sync-clock"
    helper.touch()
    monkeypatch.setattr(rust_mask_pair, "bundled_helper", lambda name: helper)
    return helper


@pytest.mark.usefixtures("qualified_local_mask_protocol")
def test_three_overlapping_families_make_one_process_and_preserve_exact_bytes(monkeypatch, local):
    with monkeypatch.context() as legacy:
        legacy.setattr(rust_mask_pair, "mask_tail_triple", lambda *_: None)
        legacy.setattr(rust_mask_pair, "mask_tail_pair", lambda *_: None)
        baseline = privacy.redact_sensitive(_TEXT)
    received = []

    def invoke(args, **kwargs):
        assert args == [local, "--mask-provider-cookie-tail"]
        for secret in (_COOKIE, _KEY, "independent-value"):
            assert all(secret not in str(arg) for arg in args)
            assert all(secret not in value for value in kwargs["env"].values())
        request = kwargs["input"]
        assert request.startswith(b"PCQ2") and len(request) <= 4 * 64 * 1024 + 8
        received.append(request)
        return subprocess.CompletedProcess(args, 0, _packet(request), b"")

    monkeypatch.setattr(rust_mask_pair.subprocess, "run", invoke)
    original = privacy._mask_spans

    def witness(text, spans):
        assert f"token={'*' * len('SID=' + _COOKIE)}" in text
        assert _COOKIE not in text and _KEY not in text
        return original(text, spans)

    monkeypatch.setattr(privacy, "_mask_spans", witness)
    masked = privacy.redact_sensitive(_TEXT)
    assert len(received) == 1 and masked.encode() == baseline.encode()
    assert privacy.snapshot_sha256(masked) == privacy.snapshot_sha256(baseline)


@pytest.mark.parametrize(
    "bad", ["missing-query", "bad-cookie-offset", "bad-query-star", "v1", "timeout"]
)
@pytest.mark.usefixtures("qualified_local_mask_protocol")
def test_malformed_triple_uses_existing_pair_and_complete_python_query(monkeypatch, local, bad):
    with monkeypatch.context() as legacy:
        legacy.setattr(rust_mask_pair, "mask_tail_triple", lambda *_: None)
        legacy.setattr(rust_mask_pair, "mask_tail_pair", lambda *_: None)
        baseline = privacy.redact_sensitive(_TEXT)
    versions = []

    def invoke(args, **kwargs):
        packet = kwargs["input"]
        versions.append(packet[:4])
        response = _packet(packet)
        if packet.startswith(b"PCQ2"):
            if bad == "missing-query":
                response = response[: 12 + sum(struct.unpack_from("<II", response, 4))]
            elif bad == "bad-cookie-offset":
                response = response[:8] + b"\xff" * 4 + response[12:]
            elif bad == "bad-query-star":
                response = response[:-1] + b"x"
            elif bad == "v1":
                response = _packet(b"PCQ1" + packet[4:])
            else:
                raise subprocess.TimeoutExpired(args, 2)
        return subprocess.CompletedProcess(args, 0, response, b"")

    monkeypatch.setattr(rust_mask_pair.subprocess, "run", invoke)
    assert privacy.redact_sensitive(_TEXT) == baseline
    assert versions == [b"PCQ2", b"PCQ1"]


@pytest.mark.usefixtures("qualified_local_mask_protocol")
def test_ambiguous_prefix_or_short_query_stays_on_legacy_query_policy(monkeypatch, local):
    versions = []

    def invoke(args, **kwargs):
        packet = kwargs["input"]
        assert packet[:4] in (b"PCQ1", b"PCQ2")
        assert len(packet) <= 4 * 64 * 1024 + 8
        versions.append(packet[:4])
        return subprocess.CompletedProcess(args, 0, _packet(packet), b"")

    monkeypatch.setattr(rust_mask_pair.subprocess, "run", invoke)
    assert "token=*************" in privacy.redact_sensitive("?token=synthetic-key\n" + _TEXT)
    assert privacy.redact_sensitive(_TEXT + "?sig=Zp91\n").endswith("?sig=****\n")
    assert versions == [b"PCQ1", b"PCQ1"]
    # A large but syntactically unambiguous prefix now qualifies the bounded
    # last-window route. Check complete output against the portable path.
    large = _PREFIX + _TEXT
    masked = privacy.redact_sensitive(large)
    assert _KEY not in masked and _COOKIE not in masked
    assert versions == [b"PCQ1", b"PCQ1", b"PCQ2"]
    with monkeypatch.context() as portable:
        portable.setattr(rust_mask_pair, "bundled_helper", lambda _: None)
        assert masked == privacy.redact_sensitive(large)


def test_real_query_batch_unicode_modes_and_outbound_parity(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_QUERY_BATCH_TEST_BINARY")
    helper = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not helper.is_file():
        pytest.skip("build and supply real clock to exercise query masking")
    monkeypatch.setattr(rust_mask_pair, "bundled_helper", lambda name: helper)
    directed = (
        f"?token=SID={_COOKIE}&api_key={_KEY}",
        "?apı_Key=海🧪\u001c&ſig=synthetic-example",
        "?token=first?auth_token=synthetic-query",
        "?sig=<placeholder>&access_token=your_token_here",
        "?sig=test&access_token=synthetic-value>",
    )
    rng = random.Random(2741)
    random_queries = [
        "".join(
            rng.choice(("?", "&", "\\?", "\u0085&", "x", ""))
            + rng.choice(("token=", "accesſ_token=", "apı_Key=", "auth_token=", "SIG=", "other="))
            + rng.choice(("🔑あ-synthetic", "'fixture", "*****", "z9qp", "A-B", "", "query?<text>"))
            + rng.choice(("&", " ", "\u2029", "\u001f", "'", ""))
            for _ in range(rng.randrange(1, 14))
        )
        for _ in range(160)
    ]
    for suffix in (*directed, *random_queries):
        for version in (b"PCQ1", b"PCQ2"):
            packet = version + struct.pack("<I", 0) + suffix.encode()
            result = subprocess.run(
                [helper, "--mask-provider-cookie-tail"],
                input=packet,
                capture_output=True,
                timeout=2,
                check=True,
            )
            assert not result.stderr and result.stdout == _packet(packet)

    real = rust_mask_pair.mask_tail_triple
    routed = []

    def witness(*args):
        result = real(*args)
        routed.append(result)
        return result

    monkeypatch.setattr(rust_mask_pair, "mask_tail_triple", witness)
    from ai_memory.segments import mask_for_upload

    native = mask_for_upload(_TEXT)
    assert len(routed) == 1 and routed[0] is not None
    monkeypatch.setattr(rust_mask_pair, "mask_tail_triple", lambda *_: None)
    old = mask_for_upload(_TEXT)
    assert native == old and not privacy.find_sensitive(native)
