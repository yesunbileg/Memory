import itertools
import os
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_provider_guard

_HINTS = privacy._TOKEN_HINTS["api_key"]
_TOKEN = "ghp_AbCdEfGhIjKlMnOpQrSt"
_BIG = "regular Markdown paragraph. " * 12_000 + "🧪 " + _TOKEN + " ж."
_PROVIDER_FIXTURES = (
    "sk_live_AbCdEfGh12",
    "sk_test_AbCdEfGh12",
    "sk-AbCdEfGhIjKlMnOpQr_1",
    "rk_live_AbCdEfGh12",
    "rk_test_AbCdEfGh12",
    "whsec_AbCdEfGh12",
    "xoxb-AbCdEfGh-1",
    "AIzaAbCdEfGh_1",
    "ya29.AbCdEfGh_1",
    "SG.AbCdEfGhIj_1.AbCdEfGhIjKlMn_1",
    "hvs.AbCdEfGhIjKlMnOpQr_1",
    "12345678:AAAbCdEfGhIjKlMnOpQrStUv_1",
    "123456789012:AAAbCdEfGhIjKlMnOpQrStUv_1",
    "github_pat_AbCdEfGh_1",
    "glpat-AbCdEfGh_1",
    "npm_AbCdEfGh12",
    _TOKEN,
    "gho_AbCdEfGhIjKlMnOpQrSt",
    "ghu_AbCdEfGhIjKlMnOpQrSt",
    "ghs_AbCdEfGhIjKlMnOpQrSt",
    "ghr_AbCdEfGhIjKlMnOpQrSt",
    "AKIAABCDEFGHIJKLMNOP",
)


@pytest.fixture
def bundled(monkeypatch, tmp_path):
    helper = tmp_path / "memory-rust-sync-clock"
    helper.touch()
    monkeypatch.setattr(rust_provider_guard, "bundled_helper", lambda name: helper)
    return helper


def test_native_positive_supplies_existing_api_key_finding(monkeypatch, bundled):
    def run(args, **kwargs):
        assert args == [bundled, "--validate-provider-token"]
        assert kwargs["input"] == ("X" + _BIG[-rust_provider_guard._TAIL_CHARS :]).encode()
        assert _TOKEN not in repr(args) and _TOKEN not in repr(kwargs["env"])
        return subprocess.CompletedProcess(args, 0, b"provider-guard-v1 sensitive\n", b"")

    class PoisonPythonPattern:
        def finditer(self, text):
            pytest.fail("verified native hit repeated provider regex")

    monkeypatch.setattr(rust_provider_guard.subprocess, "run", run)
    monkeypatch.setitem(privacy.PATTERNS, "api_key", PoisonPythonPattern())
    assert privacy.find_sensitive(_BIG) == ["api_key"]


@pytest.mark.parametrize(
    ("stdout", "stderr", "code"),
    [
        (b"provider-guard-v1 clear\n", b"", 0),
        (b"provider-guard-v1 sensitive\nextra", b"", 0),
        (b"provider-guard-v1 sensitive\n", b"unexpected", 0),
        (b"provider-guard-v1 sensitive\n", b"", 1),
        (b"", b"", 1),
    ],
)
def test_invalid_or_negative_native_result_does_not_bypass_masking(
    monkeypatch, bundled, stdout, stderr, code
):
    monkeypatch.setattr(
        rust_provider_guard.subprocess,
        "run",
        lambda args, **kwargs: subprocess.CompletedProcess(args, code, stdout, stderr),
    )
    assert privacy.find_sensitive(_BIG) == ["api_key"]
    assert privacy.find_sensitive(privacy.redact_sensitive(_BIG)) == []


def test_short_and_early_only_tokens_do_not_spawn(monkeypatch, bundled):
    def should_not_run(*args, **kwargs):
        pytest.fail("input outside native provider routing was sent to child")

    monkeypatch.setattr(rust_provider_guard.subprocess, "run", should_not_run)
    for text in (_TOKEN, _TOKEN + " padding" * 100_000, _BIG + "\ud800"):
        assert privacy.find_sensitive(text) == ["api_key"]
    assert not privacy.find_sensitive(_BIG.replace(_TOKEN, "ghp_short"))


def test_case_sensitive_family_corpus_and_fenced_tail_against_real_clock(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_PROVIDER_GUARD_TEST_BINARY")
    binary = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not binary.is_file():
        pytest.skip("build and supply the bundled sync clock for provider parity")
    monkeypatch.setattr(rust_provider_guard, "bundled_helper", lambda name: binary)
    monkeypatch.setattr(rust_provider_guard, "_MIN_CHARS", 0)
    for token in _PROVIDER_FIXTURES:
        assert privacy.PATTERNS["api_key"].fullmatch(token), token
    boundaries = [
        ("é", "ж"),
        ("١", "９"),
        ("\u0301", "\u200d"),
        ("_", ""),
        ("", "-"),
        ("x", ""),
        ("", "A"),
        ("🧪.", ".é"),
    ]
    checked = (
        before + variant + after
        for token, (before, after) in itertools.product(_PROVIDER_FIXTURES, boundaries)
        for variant in (token, token[:-1], token.swapcase())
    )
    for text in checked:
        expected = any(
            privacy._requires_mask(text, match.span())
            for match in privacy.PATTERNS["api_key"].finditer(text)
        )
        result = subprocess.run(
            [binary, "--validate-provider-token"],
            input=text.encode(),
            capture_output=True,
            timeout=2,
            check=True,
        )
        assert result.stderr == b""
        assert result.stdout == (
            b"provider-guard-v1 sensitive\n" if expected else b"provider-guard-v1 clear\n"
        )
        assert rust_provider_guard.has_unmasked_token(text, _HINTS) == expected

    # A clipped boundary cannot turn an originally adjacent token into a hit.
    monkeypatch.setattr(rust_provider_guard, "_TAIL_CHARS", len(_TOKEN))
    for text in ("prefix_" + _TOKEN, "prefixé" + _TOKEN):
        assert not rust_provider_guard.has_unmasked_token(text, _HINTS)
    # The second case is valid in the source, so Python must still detect it.
    assert privacy.find_sensitive("prefixé" + _TOKEN) == ["api_key"]
