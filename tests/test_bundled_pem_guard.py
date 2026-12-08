import itertools
import os
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_pem_guard

_BEGIN = "-----BEGIN TEST PRIVATE KEY-----"
_END = "-----END TEST PRIVATE KEY-----"
_PREFIX = "🧪 unicode unrelated\n" * 14_500
_RAW = f"{_PREFIX}{_BEGIN * 16}\r\nз-é-synthetic\n*\r{_END * 16}"


@pytest.fixture
def bundled(monkeypatch, tmp_path):
    helper = tmp_path / "memory-rust-sync-clock"
    helper.touch()
    monkeypatch.setattr(rust_pem_guard, "bundled_helper", lambda name: helper)
    return helper


def test_native_residual_hit_does_not_repeat_python_pem_pairing(monkeypatch, bundled):
    def run(args, **kwargs):
        assert args == [bundled, "--validate-pem-key"]
        assert kwargs["input"] == _RAW[len(_PREFIX) :].encode("utf-8")
        assert "з-é-synthetic" not in repr(kwargs["env"])
        return subprocess.CompletedProcess(args, 0, b"pem-guard-v1 sensitive\n", b"")

    def python_was_used(*args):
        pytest.fail("native residual hit repeated Python PEM pairing")

    monkeypatch.setattr(rust_pem_guard.subprocess, "run", run)
    monkeypatch.setattr(privacy, "_private_key_payload_spans", python_was_used)
    assert privacy.find_sensitive(_RAW) == ["private_key"]


@pytest.mark.parametrize(
    ("stdout", "stderr", "code"),
    [
        (b"pem-guard-v1 clear\n", b"", 0),
        (b"pem-guard-v1 sensitive\nextra", b"", 0),
        (b"pem-guard-v1 sensitive\n", b"unexpected", 0),
        (b"pem-guard-v1 sensitive\n", b"", 1),
        (b"", b"", 1),
    ],
)
def test_native_clear_or_failure_cannot_bypass_python_detection(
    monkeypatch, bundled, stdout, stderr, code
):
    monkeypatch.setattr(
        rust_pem_guard.subprocess,
        "run",
        lambda args, **kwargs: subprocess.CompletedProcess(args, code, stdout, stderr),
    )
    assert privacy.find_sensitive(_RAW) == ["private_key"]
    assert privacy.find_sensitive(privacy.redact_sensitive(_RAW)) == []


def test_timeout_does_not_log_secret_in_an_exception(monkeypatch, bundled):
    def timeout(args, **kwargs):
        raise subprocess.TimeoutExpired(args, 2, output=b"synthetic")

    monkeypatch.setattr(rust_pem_guard.subprocess, "run", timeout)
    assert privacy.find_sensitive(_RAW) == ["private_key"]


def test_non_candidates_do_not_spawn(monkeypatch, bundled):
    def should_not_run(*args, **kwargs):
        pytest.fail("out-of-contract input was sent to native PEM guard")

    monkeypatch.setattr(rust_pem_guard.subprocess, "run", should_not_run)
    for text in (
        _BEGIN,
        _RAW + "\ud800",
        _BEGIN + "ж" * (rust_pem_guard._MAX_BYTES - len(_BEGIN)),
        _PREFIX + "-----BEGIN PUBLIC KEY-----",
        _PREFIX + "PRIVATE KEY",
        _PREFIX + _BEGIN + "\r\nsynthetic" + _END,
    ):
        assert not rust_pem_guard.has_unmasked_payload(text)


def test_real_clock_matches_python_pem_pairing_and_mixed_redaction(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_PEM_GUARD_TEST_BINARY")
    binary = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not binary.is_file():
        pytest.skip("build and supply bundled sync clock for native PEM parity")
    monkeypatch.setattr(rust_pem_guard, "bundled_helper", lambda name: binary)
    monkeypatch.setattr(rust_pem_guard, "_MIN_CHARS", 0)
    monkeypatch.setattr(rust_pem_guard, "_MIN_OPEN_MARKERS", 1)
    marker_labels = ("", "RSA ", "OPENSSH ", "EXPERIMENTAL 9 ")
    for label, middle, suffix in itertools.product(
        marker_labels,
        ("", "\r\n*****\n", "\r\n嵐*", "\r\n\v", _BEGIN + "***" + _END),
        ("", "_WRONG", "same"),
    ):
        head = f"-----BEGIN {label}PRIVATE KEY BLOCK-----"
        close = f"-----END {label}PRIVATE KEY BLOCK-----" if suffix == "same" else suffix
        text = "🧪 test\r\n" + head + middle + close + "\u2028"
        expected = any(
            not privacy._is_fully_masked(text, span)
            for span in privacy._private_key_payload_spans(text)
        )
        assert rust_pem_guard.has_unmasked_payload(text) == expected, (label, middle, suffix)

    text = _RAW + '\npassword="synthetic-line"'
    assert privacy.find_sensitive(text) == ["credential_assignment", "private_key"]
    redacted = privacy.redact_sensitive(text)
    assert privacy.find_sensitive(redacted) == []
    assert redacted.endswith('password="**************"')
    assert "з-é-synthetic" not in redacted
    assert redacted.count("\r") == text.count("\r") and redacted.count("\n") == text.count("\n")
