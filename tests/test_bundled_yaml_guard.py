import json
import os
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_yaml_guard

_INPUT = ("#pad\n" * 55_000) + 'password:\n  default: "synthetic-test-value"\n'


@pytest.fixture
def bundled(monkeypatch, tmp_path):
    helper = tmp_path / "memory-rust-sync-clock"
    helper.touch()
    monkeypatch.setattr(rust_yaml_guard, "bundled_helper", lambda name: helper)
    return helper


@pytest.mark.usefixtures("qualified_local_mask_protocol")
def test_native_positive_blocks_without_running_python_parser(monkeypatch, bundled):
    def run(args, **kwargs):
        assert args == [bundled, "--validate-yaml-secret-default"]
        assert kwargs["input"] == _INPUT.encode("utf-8")
        assert "synthetic-test-value" not in repr(kwargs["env"])
        assert kwargs["capture_output"] and kwargs["timeout"] == 2
        return subprocess.CompletedProcess(args, 0, b"yaml-guard-v1 sensitive\n", b"")

    def python_was_used(*args):
        pytest.fail("native detection did not handle publication refusal")

    monkeypatch.setattr(rust_yaml_guard.subprocess, "run", run)
    monkeypatch.setattr(privacy, "_requires_mask", python_was_used)
    with pytest.raises(privacy.SensitiveData) as refusal:
        privacy.reject_unmasked_yaml_default(_INPUT)
    assert "synthetic" not in str(refusal.value)


@pytest.mark.parametrize(
    ("stdout", "stderr", "code"),
    [
        (b"yaml-guard-v1 clear\n", b"", 0),
        (b"yaml-guard-v1 sensitive\nextra", b"", 0),
        (b"yaml-guard-v1 sensitive\n", b"unexpected", 0),
        (b"yaml-guard-v1 sensitive\n", b"", 1),
        (b"", b"", 1),
    ],
)
def test_negative_or_invalid_native_reply_cannot_skip_python_gate(
    monkeypatch, bundled, stdout, stderr, code
):
    monkeypatch.setattr(
        rust_yaml_guard.subprocess,
        "run",
        lambda args, **kwargs: subprocess.CompletedProcess(args, code, stdout, stderr),
    )
    with pytest.raises(privacy.SensitiveData):
        privacy.reject_unmasked_yaml_default(_INPUT)

    assert not privacy.has_unmasked_yaml_default(_INPUT.replace("synthetic-test-value", "***"))


def test_timeout_is_content_free_and_never_allows_publication(monkeypatch, bundled):
    def timeout(args, **kwargs):
        raise subprocess.TimeoutExpired(args, 2, output=b"synthetic-test-value")

    monkeypatch.setattr(rust_yaml_guard.subprocess, "run", timeout)
    with pytest.raises(privacy.SensitiveData) as refusal:
        privacy.reject_unmasked_yaml_default(_INPUT)
    assert "synthetic" not in str(refusal.value)


def test_short_invalid_and_oversized_input_do_not_spawn(monkeypatch, bundled):
    def should_not_run(*args, **kwargs):
        pytest.fail("out-of-contract text was sent to native YAML guard")

    monkeypatch.setattr(rust_yaml_guard.subprocess, "run", should_not_run)
    for text in (
        'password:\n  default: "synthetic"',
        _INPUT + "\ud800",
        "ж" * rust_yaml_guard._MAX_BYTES,
    ):
        assert not rust_yaml_guard.blocks_publication(text)


def test_benign_routing_hints_do_not_launch_native_helper(monkeypatch):
    def should_not_route(*args):
        pytest.fail("document without a typical unmasked YAML value used the native helper")

    monkeypatch.setattr(rust_yaml_guard, "blocks_publication", should_not_route)
    assert not privacy.has_unmasked_yaml_default(_INPUT.replace("synthetic-test-value", "***"))
    assert not privacy.has_unmasked_yaml_default(
        _INPUT.replace("synthetic-test-value", "<fixture>")
    )
    assert not privacy.has_unmasked_yaml_default(
        _INPUT.replace('default: "', 'default without quote "')
    )
    # Vertical tab is a Python splitlines boundary but deliberately not a
    # native routing hint, so the authoritative fallback must still block.
    assert privacy.has_unmasked_yaml_default(_INPUT.replace("password:\n", "password:\v"))


def test_real_clock_matches_qualified_yaml_oracle(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_YAML_GUARD_TEST_BINARY")
    binary = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not binary.is_file():
        pytest.skip("build and supply the bundled sync clock to exercise real Rust")
    monkeypatch.setattr(rust_yaml_guard, "bundled_helper", lambda name: binary)
    monkeypatch.setattr(rust_yaml_guard, "MIN_CHARS", 0)
    fixture = Path(__file__).resolve().parents[1] / (
        "rust-core/tests/fixtures/yaml_default_python_oracle.json"
    )
    cases = json.loads(fixture.read_text(encoding="utf-8"))["cases"]
    for name, text, expected in cases:
        assert rust_yaml_guard.blocks_publication(text) == expected, name
    assert rust_yaml_guard.blocks_publication(_INPUT)
