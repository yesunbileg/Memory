import itertools
import os
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_cookie_guard

_VALUE = "синтетик-данс"
_PADDING = "ordinary Markdown body. " * 12_000
_RAW = _PADDING + "é́__Secure-3PSID=синтетик-данс\r\n"


@pytest.fixture
def helper(monkeypatch, tmp_path):
    executable = tmp_path / "memory-rust-sync-clock"
    executable.touch()
    monkeypatch.setattr(rust_cookie_guard, "bundled_helper", lambda name: executable)
    return executable


@pytest.mark.usefixtures("qualified_local_mask_protocol")
def test_precise_native_hit_preserves_unicode_left_context(monkeypatch, helper):
    def invoke(args, **kwargs):
        assert args == [helper, "--validate-google-cookie"]
        assert kwargs["input"] == "\u0301__Secure-3PSID=синтетик-данс\r\n".encode()
        assert "синтетик" not in repr(args) and "синтетик" not in repr(kwargs["env"])
        return subprocess.CompletedProcess(args, 0, b"cookie-guard-v1 sensitive\n", b"")

    class PoisonPythonPattern:
        def finditer(self, text):
            pytest.fail("native cookie residual check repeated Python regex")

    monkeypatch.setattr(rust_cookie_guard.subprocess, "run", invoke)
    monkeypatch.setitem(privacy.PATTERNS, "google_cookie", PoisonPythonPattern())
    assert privacy.find_sensitive(_RAW) == ["google_cookie"]


@pytest.mark.parametrize(
    ("stdout", "stderr", "code"),
    [
        (b"cookie-guard-v1 clear\n", b"", 0),
        (b"cookie-guard-v1 sensitive\nextra", b"", 0),
        (b"cookie-guard-v1 sensitive\n", b"unexpected", 0),
        (b"cookie-guard-v1 sensitive\n", b"", 1),
        (b"", b"", 1),
    ],
)
def test_unknown_native_reply_cannot_bypass_original_policy(
    monkeypatch, helper, stdout, stderr, code
):
    monkeypatch.setattr(
        rust_cookie_guard.subprocess,
        "run",
        lambda args, **kwargs: subprocess.CompletedProcess(args, code, stdout, stderr),
    )
    assert privacy.find_sensitive(_RAW) == ["google_cookie"]
    redacted = privacy.redact_sensitive(_RAW)
    assert redacted == _RAW.replace(_VALUE, "*" * len(_VALUE))
    assert privacy.find_sensitive(redacted) == []


def test_cookie_timeout_and_malformed_utf8_fall_back(monkeypatch, helper):
    def invoke(args, **kwargs):
        raise subprocess.TimeoutExpired(args, 2, output=b"synthetic")

    monkeypatch.setattr(rust_cookie_guard.subprocess, "run", invoke)
    for text in (_RAW, _RAW + "\ud800"):
        assert privacy.find_sensitive(text) == ["google_cookie"]


def test_ordinary_early_masked_and_short_cookie_do_not_spawn(monkeypatch, helper):
    def should_not_run(*args, **kwargs):
        pytest.fail("legacy route should not spawn the native helper")

    monkeypatch.setattr(rust_cookie_guard.subprocess, "run", should_not_run)
    for text, expected in [
        ("SID=synthetic-value", ["google_cookie"]),
        ("SID=synthetic-value\n" + _PADDING, ["google_cookie"]),
        (_PADDING + "SID=*********", []),
        (_PADDING + "SID=<fixture-example>", []),
        (_PADDING + "SID=test", ["google_cookie"]),
        (_PADDING + "SID=test # template", []),
    ]:
        assert privacy.find_sensitive(text) == expected


def test_real_clock_matches_unicode_cookie_oracle(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_GOOGLE_COOKIE_TEST_BINARY")
    executable = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not executable.is_file():
        pytest.skip("build and supply bundled clock to exercise real native cookie scanner")
    monkeypatch.setattr(rust_cookie_guard, "bundled_helper", lambda name: executable)
    prefixes = ("SID=", "HSID=", "SAPISID=", "__Secure-1PSID=", "__Secure-3PSID=")
    boundaries = ("", "0", "é", "界", "²", "_", "🧪", "\u0301")
    clauses = (
        "sample-value;next",
        "нууц-φψω_42\u2029other",
        "sample\u001cother",
        "sample\u0085other",
        "******",
        "password # placeholder",
        "<fixture>",
        "Your_Key_here",
        "hiddenSID=nested, SID=another-credential",
        "<SID=placeholder> SID=other-long",
    )
    for prior, prefix, clause in itertools.product(boundaries, prefixes, clauses):
        text = prior + prefix + clause
        expected = any(
            len(match["value"]) not in {4, 8} and privacy._requires_mask(text, match.span("value"))
            for match in privacy.PATTERNS["google_cookie"].finditer(text)
        )
        result = subprocess.run(
            [executable, "--validate-google-cookie"],
            input=text.encode(),
            capture_output=True,
            timeout=2,
            check=True,
        )
        assert not result.stderr
        assert result.stdout == (
            b"cookie-guard-v1 sensitive\n" if expected else b"cookie-guard-v1 clear\n"
        ), (prior, prefix, clause)
    assert rust_cookie_guard.has_unmasked_cookie(_RAW)
    assert privacy.find_sensitive(_RAW) == ["google_cookie"]
    assert not privacy.find_sensitive(privacy.redact_sensitive(_RAW))
