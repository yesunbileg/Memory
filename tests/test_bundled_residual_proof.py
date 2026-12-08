"""Prove exactly the negative whole-field class; failure never means clear."""

import hashlib
import os
import random
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest

from ai_memory import privacy, rust_residual_proof
from ai_memory.segments import mask_for_upload

_CLEAN = 'Meeting notes: "We meet tomorrow."\r\nOrdinary project updates here.\n' * 5000
_PROVIDER = "AKIA" + "ABCDEFGHIJKLMNOP"
_MIXED = "A12BcDEFgH3IJK456lmnopQRSTuvWX"
_ADVERSARIAL = (
    'Password is "synthetic-example-value".',
    "ALTER ROLE demo PASSWORD synthetic-local-value",
    "the p-ass-word: dummy-value and another secret word",
    "curl -u synthetic:credential",
    "mysql  -p synthetic",
    "mysql -u demo -psynthetic-value",
    "host:5432:db:user:example",
    f"Provider note: {_PROVIDER}",
    "Private note: -----BEGIN PRIVATE KEY-----",
    "Private note: -----BEGIN RSA PRIVATE KEY-----",
    'note: "x\\\\y"',
    "text: \x1fmalformed",
    "text: Монгол Á",
    "APİ KEY is dummy credential",
    "text: \u0301combining",
    "table|example",
    '\n  default: "configuration"',
    "options: {a: b}",
    "[a](target)",
    "raw `quoted` prose",
    "URI https://example.invalid/login",
    "default=value",
    "text:val",
    "first field: second field: two labels",
    f"new item: {_MIXED}",
    f"new item: {_MIXED} ",
    "only one region\rcarriage",
)


def _legacy(monkeypatch, text):
    with monkeypatch.context() as old:
        old.setattr(rust_residual_proof, "clear_prose", lambda _: False)
        old.setattr(privacy, "_clean_prose_scope", lambda _: None)
        return privacy.find_sensitive(text)


def _binary():
    value = os.environ.get("MEMORY_RUST_RESIDUAL_TEST_BINARY")
    if not value:
        pytest.skip("supply the real bundled clock")
    return Path(value).resolve()


def _real(binary, text):
    return subprocess.run(
        [binary, "--prove-ascii-prose-negative"],
        input=b"RNQ3" + text.encode(),
        capture_output=True,
        env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
        timeout=2,
        check=False,
    )


def test_native_full_field_negative_skips_only_the_covered_python_residual(monkeypatch):
    binary = _binary()
    assert _legacy(monkeypatch, _CLEAN) == []
    monkeypatch.setattr(rust_residual_proof, "bundled_helper", lambda _: binary)
    direct = _real(binary, _CLEAN)
    assert direct.returncode == 0 and not direct.stderr
    assert direct.stdout == b"RNC3" + hashlib.sha256(_CLEAN.encode()).digest()
    canonical = privacy._token_patterns

    def tripwire(*args):
        pytest.fail("the certified full-text residual must not fall back to Python")

    # Call find_sensitive directly: redaction remains canonical.
    monkeypatch.setattr(privacy, "_token_patterns", tripwire)
    assert privacy.find_sensitive(_CLEAN) == []
    monkeypatch.setattr(privacy, "_token_patterns", canonical)
    assert mask_for_upload(_CLEAN).encode() == _CLEAN.encode()


@pytest.mark.parametrize("case", _ADVERSARIAL)
def test_native_refusal_keeps_full_policy(case, monkeypatch):
    binary = _binary()
    monkeypatch.setattr(rust_residual_proof, "bundled_helper", lambda _: binary)
    # Prove refusal at the actual Rust boundary, not merely the Python route.
    raw = _real(binary, 'Meeting notes: "ordinary material."\n' + case).stdout
    assert raw == b"RNU3"
    text = _CLEAN + case
    expected = _legacy(monkeypatch, text)
    assert not rust_residual_proof.clear_prose(text)
    assert privacy.find_sensitive(text) == expected


def test_native_standard_full_negative_differential(monkeypatch):
    binary = _binary()
    rng = random.Random(8023)
    atoms = (
        "word",
        "meet",
        "hello",
        "alpha",
        "demo",
        "ordinary",
        "quietly",
        "12",
        "999",
        "update",
        "AKIA",
        "credential",
        "password",
        "sql",
        "curl",
        "xox",
        "api",
        "ordinary-text",
    )
    accepted = 0
    for i in range(220):
        phrase = " ".join(rng.choices(atoms[:10] if i % 3 else atoms, k=rng.randrange(1, 18)))
        text = f'Meeting notes: "{phrase}."\n' + rng.choice(
            ("", "", "Words at the end go here.\r\n", rng.choice(_ADVERSARIAL))
        )
        reply = _real(binary, text)
        assert reply.returncode == 0 and not reply.stderr
        if reply.stdout == b"RNC3" + hashlib.sha256(text.encode()).digest():
            assert _legacy(monkeypatch, text) == []
            accepted += 1
        else:
            assert reply.stdout == b"RNU3"
    assert accepted > 80


@pytest.mark.parametrize("fault", ["tamper", "stale", "extra", "stderr", "timeout", "nonzero"])
def test_bad_negative_receipt_never_suppresses_canonical_policy(monkeypatch, fault):
    source = _CLEAN + f'Important note: "{_PROVIDER}"'
    expected = _legacy(monkeypatch, source)
    assert expected == ["api_key"]
    monkeypatch.setattr(rust_residual_proof, "bundled_helper", lambda _: "/synthetic/clock")
    calls = []

    def call(args, **kwargs):
        calls.append(args)
        assert args == ["/synthetic/clock", "--prove-ascii-prose-negative"]
        assert _PROVIDER not in repr(args) and _PROVIDER not in repr(kwargs["env"])
        assert kwargs["input"] == b"RNQ3" + source.encode()
        if fault == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        result = b"RNC3" + hashlib.sha256(source.encode()).digest()
        if fault == "tamper":
            result = b"RNC3" + b"\0" * 32
        elif fault == "stale":
            result = b"RNC2" + result[4:]
        elif fault == "extra":
            result += b"junk"
        return subprocess.CompletedProcess(
            args, 1 if fault == "nonzero" else 0, result, b"warning" if fault == "stderr" else b""
        )

    monkeypatch.setattr(
        rust_residual_proof,
        "subprocess",
        SimpleNamespace(run=call, TimeoutExpired=subprocess.TimeoutExpired),
    )
    assert privacy.find_sensitive(source) == expected
    assert len(calls) == 1


def test_policy_mismatch_never_invokes_negative_native_route(monkeypatch):
    text = _CLEAN + f"Important note: {_PROVIDER}"
    expected = _legacy(monkeypatch, text)
    monkeypatch.setattr(privacy, "MASKING_POLICY", privacy.MASKING_POLICY + 1)

    def unexpected(_):
        pytest.fail("an unknown masking policy cannot use a v3 negative proof")

    monkeypatch.setattr(rust_residual_proof, "clear_prose", unexpected)
    assert privacy.find_sensitive(text) == expected


def test_grammar_drift_cannot_reuse_a_valid_negative_receipt(monkeypatch):
    import re

    assert privacy._residual_proof_grammar() == rust_residual_proof.POLICY_GRAMMAR
    monkeypatch.setattr(rust_residual_proof, "clear_prose", lambda _: True)
    monkeypatch.setitem(privacy.PATTERNS, "jwt", re.compile(r"Meeting notes"))
    monkeypatch.setitem(privacy._TOKEN_HINTS, "jwt", ("Meeting",))
    assert privacy.find_sensitive(_CLEAN) == ["jwt"]
