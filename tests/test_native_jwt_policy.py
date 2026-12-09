"""Standalone JWT policy: native parity and production oracle regressions."""

import hashlib
import json
import os
import random
import re
import subprocess
import sys
from pathlib import Path

import pytest

from ai_memory import privacy, rust_jwt_rule
from ai_memory.segments import mask_for_upload

PATTERN = privacy.PATTERNS["jwt"]
# Inert synthetic grammar fixtures, not actual authentication tokens.
JWT = "eyJ" + "A" * 12 + "." + "b" * 12 + "." + "C" * 12
JWT2 = "eyJ" + "d-_" * 4 + "." + "E" * 12 + "." + "f" * 12


@pytest.fixture
def binary():
    supplied = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not supplied:
        pytest.skip("requires compiled native CLI")
    return Path(supplied).resolve()


def packet(text, /, **changes):
    return dict(
        {"version": 8, "operation": "policy3_jwt_spans", "masking_policy": 3, "text": text},
        **changes,
    )


def invoke(binary, request):
    raw = json.dumps(request, ensure_ascii=False, separators=(",", ":")).encode()
    result = subprocess.run(
        [binary, "--render-masked-outbound"],
        input=raw,
        capture_output=True,
        check=False,
        timeout=10,
    )
    return raw, result


def test_native_exact_unicode_order_and_greediness(binary):
    if sys.implementation.name != "cpython" or sys.version_info[:2] != (3, 12):
        pytest.skip("native boundary table is pinned to CPython 3.12")
    rng = random.Random(918)
    fragments = (JWT, JWT2, "eyJshort", JWT + "-_9", "é" + JWT, "_" + JWT,
                 "-" + JWT, "Ж" + JWT, "²" + JWT, "\u0301" + JWT,
                 "eyJx-" + JWT, JWT + "." + JWT2, JWT[:-2], "EYJ" + JWT[3:])
    separators = ("", " ", "\r\n", "🌿", "\u2028", "\x1c", "Монгол", "\u0301", "_")
    text = "".join(rng.choice(separators) + rng.choice(fragments) for _ in range(600))
    expected = [list(m.span()) for m in PATTERN.finditer(text)]
    assert expected
    raw, result = invoke(binary, packet(text))
    assert result.returncode == 0 and not result.stderr
    assert json.loads(result.stdout) == [8, hashlib.sha256(raw).hexdigest(), expected]
    assert b"eyJ" not in result.stdout
    assert invoke(binary, packet(text))[1].stdout == result.stdout


@pytest.mark.parametrize("changes", [
    {"version": 7}, {"masking_policy": 4}, {"operation": "unknown"}, {"extra": True},
    {"text": "🌿" * (512 * 1024 + 1)}, {"text": (JWT + "\n") * 10_001},
])
def test_native_refuses_invalid_wire(binary, changes):
    _, result = invoke(binary, packet(JWT, **changes))
    assert result.returncode != 0 and not result.stdout and not result.stderr


def test_ordinary_oracle_native_redaction_and_independent_residual(binary, monkeypatch):
    text = "Монгол🌿 e\u0301 " + JWT + "\r\n" + JWT2 + "\u2028" + "_" + JWT
    with monkeypatch.context() as portable:
        portable.setattr(rust_jwt_rule, "bundled_helper", lambda _: None)
        expected = privacy.redact_sensitive(text)
        expected_findings = privacy.find_sensitive(text)
        expected_outbound = mask_for_upload(text)
    assert "jwt" in expected_findings
    assert JWT2 not in expected_outbound
    real_run = subprocess.run
    requests = []

    class Runner:
        TimeoutExpired = subprocess.TimeoutExpired

        @staticmethod
        def run(args, **kwargs):
            assert args == [binary, "--render-masked-outbound"]
            assert json.loads(kwargs["input"]) == packet(text)
            result = real_run(args, **kwargs)
            assert result.returncode == 0 and not result.stderr
            requests.append(1)
            return result

    class RangeOnly:
        pattern = PATTERN.pattern
        flags = PATTERN.flags
        groupindex = PATTERN.groupindex
        match = PATTERN.match

        @staticmethod
        def finditer(*args, **kwargs):
            pytest.fail("standalone redaction rescanned the complete JWT regex")

    monkeypatch.setattr(rust_jwt_rule, "bundled_helper", lambda _: binary)
    monkeypatch.setattr(rust_jwt_rule, "subprocess", Runner)
    original = privacy._token_patterns

    def patterns(source, folded):
        for label, pattern in original(source, folded):
            yield label, RangeOnly() if label == "jwt" and source == text else pattern

    with monkeypatch.context() as route:
        route.setattr(privacy, "_token_patterns", patterns)
        assert privacy.redact_sensitive(text) == expected
    # Residual recognition must run the canonical detector without trusting
    # the native range receipt, including when no native helper is present.
    assert privacy.find_sensitive(text) == expected_findings
    assert len(requests) == 1
    assert mask_for_upload(text) == expected_outbound
    assert len(requests) == 2


@pytest.mark.parametrize("fault", ["omitted", "empty", "short", "boundary", "order", "boolean", "hash", "stderr", "exit"])
def test_bridge_refusal_preserves_canonical_oracle(monkeypatch, fault):
    text = "🌿 " + JWT + "\r\n" + JWT2
    expected_spans = [list(m.span()) for m in PATTERN.finditer(text)]
    with monkeypatch.context() as portable:
        portable.setattr(rust_jwt_rule, "bundled_helper", lambda _: None)
        expected = privacy.redact_sensitive(text)
    monkeypatch.setattr(rust_jwt_rule, "bundled_helper", lambda _: Path("/synthetic/helper"))

    class Runner:
        TimeoutExpired = subprocess.TimeoutExpired

        @staticmethod
        def run(args, **kwargs):
            spans = [list(s) for s in expected_spans]
            checksum = hashlib.sha256(kwargs["input"]).hexdigest()
            if fault == "omitted":
                spans.pop()
            elif fault == "empty":
                spans.clear()
            elif fault == "short":
                spans[0][1] -= 1
            elif fault == "boundary":
                spans[0][0] -= 1
            elif fault == "order":
                spans.reverse()
            elif fault == "boolean":
                spans[0][0] = False
            elif fault == "hash":
                checksum = "0" * 64
            return subprocess.CompletedProcess(
                args, int(fault == "exit"), json.dumps([8, checksum, spans]).encode(),
                b"unexpected" if fault == "stderr" else b"",
            )

    monkeypatch.setattr(rust_jwt_rule, "subprocess", Runner)
    assert rust_jwt_rule.mask_ranges(text, PATTERN, 3) is None
    assert privacy.redact_sensitive(text) == expected
    assert "jwt" in privacy.find_sensitive(text)
    assert JWT not in mask_for_upload(text)


def test_unaccounted_malformed_boundary_and_policy_drift(monkeypatch):
    text = "eyJshort 🌿 " + JWT
    raw = b"synthetic request"
    spans = [list(m.span()) for m in PATTERN.finditer(text)]
    reply = json.dumps([8, hashlib.sha256(raw).hexdigest(), spans]).encode()
    assert rust_jwt_rule._verified_spans(text, PATTERN, raw, reply) is None

    def forbidden(_):
        pytest.fail("unsupported policy or grammar used native helper")

    monkeypatch.setattr(rust_jwt_rule, "bundled_helper", forbidden)
    assert rust_jwt_rule.mask_ranges(JWT, PATTERN, 4) is None
    assert rust_jwt_rule.mask_ranges(JWT, re.compile(PATTERN.pattern, re.I), 3) is None
    assert rust_jwt_rule.mask_ranges(JWT, re.compile(".*"), 3) is None
