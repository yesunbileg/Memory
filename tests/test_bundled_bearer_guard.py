import itertools
import os
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_assignment_guard

_PREFIX = "ordinary Markdown notes about synthetic things. 🧪\n" * 7_000
_HEADER = "Proxy-Authorization: Bearer syn.the-tic_~+/=..."
_RAW = _PREFIX + _HEADER + "\r\n"
_MODE = "--validate-bounded-assignments"
_HIT = b"bounded-assignment-v1 sensitive\n"
_NOHIT = b"bounded-assignment-v1 clear\n"


@pytest.fixture
def helper(monkeypatch, tmp_path):
    binary = tmp_path / "memory-rust-sync-clock"
    binary.touch()
    monkeypatch.setattr(rust_assignment_guard, "bundled_helper", lambda _: binary)
    return binary


def test_two_assignment_families_share_one_bounded_child(monkeypatch, helper):
    observed = []

    def invoke(args, **kwargs):
        assert args == [helper, _MODE]
        assert _HEADER not in repr(args) and _HEADER not in repr(kwargs["env"])
        tail = kwargs["input"].decode()
        assert len(tail) <= 64 * 1024
        assert tail.endswith(_HEADER + "\r\npassword='independent-value'\r\n")
        observed.append(tail)
        return subprocess.CompletedProcess(args, 0, _HIT, b"")

    monkeypatch.setattr(rust_assignment_guard.subprocess, "run", invoke)
    got = privacy.find_sensitive(_RAW + "password='independent-value'\r\n")
    assert got == ["credential_assignment"]
    assert len(observed) == 1


@pytest.mark.parametrize("mode", ["clear", "stderr", "tail", "status", "timeout"])
def test_inconclusive_batch_never_suppresses_python(monkeypatch, helper, mode):
    def invoke(args, **kwargs):
        assert args == [helper, _MODE]
        if mode == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        cases = {
            "clear": (0, _NOHIT, b""),
            "stderr": (0, _HIT, b"unverified"),
            "tail": (0, _HIT + b"extra", b""),
            "status": (1, _HIT, b""),
        }
        return subprocess.CompletedProcess(args, *cases[mode])

    monkeypatch.setattr(rust_assignment_guard.subprocess, "run", invoke)
    assert privacy.find_sensitive(_RAW) == ["credential_assignment"]


def test_masked_short_early_and_non_ascii_routes_stay_legacy(monkeypatch, helper):
    def should_not_run(*args, **kwargs):
        pytest.fail("out-of-scope bearer line should not launch native validator")

    monkeypatch.setattr(rust_assignment_guard.subprocess, "run", should_not_run)
    for text, expected in [
        (_HEADER, True),
        (_HEADER + "\n" + _PREFIX, True),
        (_PREFIX + "Authorization: Bearer test", True),
        (_PREFIX + "Authorization: Bearer ****************", False),
        (_PREFIX + "éAuthorization: Bearer synthetic-token", False),
        (_PREFIX + "Authorization: Bearer é-truncated-value", False),
        (_RAW + "\ud800", True),
    ]:
        assert ("credential_assignment" in privacy.find_sensitive(text)) == expected


def test_real_bearer_clock_crosschecks_unicode_boundary_and_value_semantics(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_BEARER_TEST_BINARY")
    binary = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not binary.is_file():
        pytest.skip("build and supply bundled sync clock for bearer parity")
    monkeypatch.setattr(rust_assignment_guard, "bundled_helper", lambda _: binary)

    allowed = ("Authorization", "PROXY-AUTHORIZATION", "authorizatioN")
    tails = (
        "synthetic-token",
        "Aa09_~+/.=*-synth...",
        "your_token_here...",
        "*************...",
        "login...",
        "test...",
        "password...",
        "....",
    )
    for header, scheme, value, ending in itertools.product(
        allowed, ("Bearer", "BEarer"), tails, ("", " \r\n", "\t\n")
    ):
        text = f"\t{header} \t: {scheme}\t{value}{ending}"
        python_hit = "credential_assignment" in privacy.find_sensitive(text)
        expected = python_hit and len(value.rstrip(".")) not in {4, 8}
        result = subprocess.run(
            [binary, _MODE], input=text.encode(), capture_output=True, timeout=2, check=True
        )
        assert not result.stderr
        assert result.stdout == (_HIT if expected else _NOHIT), text

    unsupported = (
        "\u0301Authorization: Bearer synthetic-token",
        "界Authorization: Bearer synthetic-token",
        "🧪Authorization: Bearer synthetic-token",
        "Authorization:\u00a0Bearer synthetic-token",
        "Authorization: Bearer\ufeffsynthetic-token",
        "Authorization: Bearer 'synthetic-token'",
        "Authorization: Bearer URLtoken # comment",
        "Authorization: Basic synthetic-token",
        "Authorization: Bearer éxample",
        "Authorization: Bearer synthetic-token\rX",
    )
    for text in unsupported:
        result = subprocess.run(
            [binary, _MODE], input=text.encode(), capture_output=True, timeout=2, check=True
        )
        assert not result.stderr and result.stdout == _NOHIT, text
    assert rust_assignment_guard.has_unmasked_assignment(_RAW)
    assert privacy.find_sensitive(_RAW) == ["credential_assignment"]
    rendered = privacy.redact_sensitive(_RAW)
    assert rendered.endswith(
        "Proxy-Authorization: Bearer " + "*" * len("syn.the-tic_~+/=") + "...\r\n"
    )
    assert not privacy.find_sensitive(rendered)
