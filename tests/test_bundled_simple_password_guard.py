import itertools
import os
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_assignment_guard

_PREFIX = "ordinary Markdown statement with no credential assignment.\n" * 5_000
_RAW = _PREFIX + "same sentence; unrelated 🧪\n\tPassPhrase = 'synthetic-value'\r\n"


@pytest.fixture
def helper(monkeypatch, tmp_path):
    path = tmp_path / "memory-rust-sync-clock"
    path.touch()
    monkeypatch.setattr(rust_assignment_guard, "bundled_helper", lambda name: path)
    return path


def test_real_runtime_route_only_sends_full_bounded_lines(monkeypatch, helper):
    observed = []

    def invoke(args, **kwargs):
        assert args == [helper, "--validate-simple-password"]
        tail = kwargs["input"].decode()
        assert len(tail) <= rust_assignment_guard._TAIL_CHARS
        assert tail.startswith("ordinary Markdown")
        assert "synthetic-value" not in repr(args) and "synthetic-value" not in repr(kwargs["env"])
        observed.append(tail)
        return subprocess.CompletedProcess(args, 0, b"simple-password-v1 sensitive\n", b"")

    def no_fallback(*args):
        pytest.fail("verified positive repeated the complete assignment scan")

    monkeypatch.setattr(rust_assignment_guard.subprocess, "run", invoke)
    monkeypatch.setattr(privacy, "_assignment_patterns", no_fallback)
    assert privacy.find_sensitive(_RAW) == ["credential_assignment"]
    assert len(observed) == 1


@pytest.mark.parametrize(
    ("stdout", "stderr", "code"),
    [
        (b"simple-password-v1 clear\n", b"", 0),
        (b"simple-password-v1 sensitive\n", b"unexpected", 0),
        (b"simple-password-v1 sensitive\nextra", b"", 0),
        (b"simple-password-v1 sensitive\n", b"", 1),
    ],
)
def test_invalid_native_reply_does_not_bypass_original_assignment_scan(
    monkeypatch, helper, stdout, stderr, code
):
    monkeypatch.setattr(
        rust_assignment_guard.subprocess,
        "run",
        lambda args, **kwargs: subprocess.CompletedProcess(args, code, stdout, stderr),
    )
    assert privacy.find_sensitive(_RAW) == ["credential_assignment"]


def test_short_early_unicode_only_or_malformed_tail_keep_python(monkeypatch, helper):
    def should_not_run(*args, **kwargs):
        pytest.fail("out-of-scope input attempted native password recognition")

    monkeypatch.setattr(rust_assignment_guard.subprocess, "run", should_not_run)
    for text in (
        "password = 'synthetic-value'",
        "password = 'synthetic-value'\n" + _PREFIX,
        _PREFIX + "нууц үг = 'зохиомол-үг'\n",
        _RAW + "\ud800",
    ):
        assert privacy.find_sensitive(text) == ["credential_assignment"]
    assert privacy.find_sensitive(_PREFIX + "password='**************'\n") == []
    assert privacy.find_sensitive(_PREFIX + "password=undefined\r\n") == []


def test_real_simple_password_detector_matches_exact_supported_and_fallback_forms(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_SIMPLE_PASSWORD_TEST_BINARY")
    helper = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not helper.is_file():
        pytest.skip("build and supply bundled clock for native simple password parity")
    monkeypatch.setattr(rust_assignment_guard, "bundled_helper", lambda name: helper)
    names = ("PASSWORD", "passphrase", "PaSsWd")
    pairs = (("'", "'"), ('"', '"'), ("", ""))
    endings = ("", "\n", "  \r\n", "\t")
    values = (
        "synthetic-value",
        "synthetic-value_",
        "Null",
        "test",
        "token",
        "bearer",
        "basic",
        "*****",
    )
    for name, (left, right), ending, value in itertools.product(names, pairs, endings, values):
        text = f"\t{name} = {left}{value}{right}{ending}"
        python = "credential_assignment" in privacy.find_sensitive(text)
        native_supported = len(value) not in {4, 8}
        expected = python and native_supported
        result = subprocess.run(
            [helper, "--validate-simple-password"],
            input=text.encode(),
            capture_output=True,
            timeout=2,
            check=True,
        )
        assert not result.stderr
        assert result.stdout == (
            b"simple-password-v1 sensitive\n" if expected else b"simple-password-v1 clear\n"
        ), text
    for text in (
        'password = f"token{value}"',
        'password = "нууц-үг"',
        'password = "test run"',
        'password = """triple-quoted"""',
        'not_password = "unsupported-prefix"',
        "Password = token(secret_value)",
        "password==synthetic",
        "\u0301password='synthetic-value'",
    ):
        result = subprocess.run(
            [helper, "--validate-simple-password"],
            input=text.encode(),
            capture_output=True,
            timeout=2,
            check=True,
        )
        assert result.stdout == b"simple-password-v1 clear\n"
    assert rust_assignment_guard.has_unmasked_assignment(_RAW)
    assert privacy.find_sensitive(_RAW) == ["credential_assignment"]
