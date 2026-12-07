"""Synthetic-only A07 integration regressions."""
import hashlib
import subprocess

import pytest
from ai_memory import privacy, rust_residual_proof
from test_bundled_residual_proof import _binary, _real, _CLEAN, _MIXED


def check(ok):
    if not ok:
        pytest.fail("synthetic masking parity failed", pytrace=False)


def legacy(text, monkeypatch):
    with monkeypatch.context() as old:
        old.setattr(rust_residual_proof, "clear_prose", lambda _: False)
        old.setattr(privacy, "_clean_prose_scope", lambda _: None)
        return privacy.redact_sensitive(text), privacy.find_sensitive(text)


def test_identity(monkeypatch):
    binary = _binary()
    monkeypatch.setattr(rust_residual_proof, "bundled_helper", lambda _: binary)
    check(legacy(_CLEAN, monkeypatch) == (_CLEAN, []))
    r = _real(binary, _CLEAN)
    check(r.returncode == 0 and not r.stderr)
    check(r.stdout == b"RNC3" + hashlib.sha256(_CLEAN.encode()).digest())

    def unexpected(*args):
        pytest.fail("native proof reached Python scanner", pytrace=False)

    for name in ("_token_patterns", "_assignment_patterns", "_entropy_spans", "_mask_spans"):
        monkeypatch.setattr(privacy, name, unexpected)
    check(privacy.redact_sensitive(_CLEAN) == _CLEAN)


@pytest.mark.parametrize("kind", range(7))
def test_positions(monkeypatch, kind):
    binary = _binary()
    monkeypatch.setattr(rust_residual_proof, "bundled_helper", lambda _: binary)
    tail = (
        "Ordinary ending.\r\n", "Монгол хэл.\n", "Ordinary words: 'sample'.",
        "Password is '" + _MIXED + "'.", "Нууц үг нь '" + _MIXED + "'.",
        "A unicode boundary: Ө" + _MIXED + "ү", "Ordinary line: " + _MIXED,
    )[kind]
    source = _CLEAN + tail
    expected, labels = legacy(source, monkeypatch)
    result = privacy.redact_sensitive(source)
    check(result == expected and len(result) == len(source))
    check(privacy.find_sensitive(source) == labels)
    if kind >= 3:
        check(_MIXED not in result and bool(labels))
        check(all(a == b or b == "*" for a, b in zip(source, result)))
    else:
        check(result == source)


def test_oversized(monkeypatch):
    binary = _binary()
    monkeypatch.setattr(rust_residual_proof, "bundled_helper", lambda _: binary)
    source = "Ordinary text.\n" * 150000 + "Password is '" + _MIXED + "'."
    check(len(source) > 2 * 1024 * 1024)
    r = _real(binary, source)
    check(r.returncode != 0 and not r.stdout)
    check(not rust_residual_proof.clear_prose(source))
    expected, _ = legacy(source, monkeypatch)
    check(privacy.redact_sensitive(source) == expected and _MIXED not in expected)


@pytest.mark.parametrize("fault", ["digest", "magic", "extra", "stderr", "nonzero", "timeout"])
def test_fault(monkeypatch, fault):
    source = _CLEAN + "Password is '" + _MIXED + "'."
    expected, _ = legacy(source, monkeypatch)
    monkeypatch.setattr(rust_residual_proof, "bundled_helper", lambda _: "/synthetic/clock")

    def call(args, **kwargs):
        if fault == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        body = b"RNC3" + hashlib.sha256(source.encode()).digest()
        if fault == "digest":
            body = b"RNC3" + bytes(32)
        elif fault == "magic":
            body = b"RNC2" + body[4:]
        elif fault == "extra":
            body += b"x"
        return subprocess.CompletedProcess(args, int(fault == "nonzero"), body,
                                           b"warning" if fault == "stderr" else b"")

    monkeypatch.setattr(rust_residual_proof.subprocess, "run", call)
    result = privacy.redact_sensitive(source)
    check(result == expected and _MIXED not in result)
