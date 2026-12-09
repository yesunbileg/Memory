"""Ordinary query credential redaction, strict receipts and native parity."""

import hashlib
import json
import os
import random
import re
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_query_rule
from ai_memory.segments import mask_for_upload

PATTERN = privacy.PATTERNS["credential_query"]
# Inert synthetic values only. Mixed Unicode, Python re.I special letters,
# and nested '?' delimiters exercise the exact existing grammar.
TEXT = (
    "Монгол🌿 ?TOKEN=жишээ🌿&access_token=sample-value\r\n"
    "?apİ_Key=example1&ſig=sample2 ?auth_token=outer?token=inner\n"
    "fixture ?token=test &sig=******** &api_key=your_api_key_here\n"
    "?token=changeme &sig=abcd &token=Монгол\u2028tail"
)


def packet(text, /, **changes):
    return dict(
        {"version": 9, "operation": "policy3_credential_query_spans",
         "masking_policy": 3, "text": text},
        **changes,
    )


@pytest.fixture
def binary():
    supplied = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not supplied:
        pytest.skip("requires compiled native CLI")
    return Path(supplied).resolve()


def invoke(binary, request):
    raw = json.dumps(request, ensure_ascii=False, separators=(",", ":")).encode()
    result = subprocess.run(
        [binary, "--render-masked-outbound"], input=raw, capture_output=True,
        check=False, timeout=10,
    )
    return raw, result


def expected_ranges(text):
    return [list(m.span("value")) for m in PATTERN.finditer(text)]


def test_native_exact_unicode_greedy_ranges(binary):
    rng = random.Random(903)
    fragments = (
        TEXT, "?token=", "&sig=", "?api_Key=🌿", "?ſig=ж", "?TOKEN=foo?sig=bar",
        "?token=\x1c", "&auth_token=\u0085", "?not_token=hello", "?token=<>hello",
        "?access_token=\"hello\"", "?api_key=****", "&sig=foo/bar;baz",
    )
    separators = ("", " ", "\r\n", "🌿", "\u2028", "&", "?", "\x1f")
    text = "".join(rng.choice(separators) + rng.choice(fragments) for _ in range(350))
    raw, result = invoke(binary, packet(text))
    assert result.returncode == 0 and not result.stderr
    assert json.loads(result.stdout) == [9, hashlib.sha256(raw).hexdigest(), expected_ranges(text)]
    assert invoke(binary, packet(text))[1].stdout == result.stdout
    assert b"sample-value" not in result.stdout


@pytest.mark.parametrize("changes", [
    {"version": 8}, {"masking_policy": 4}, {"operation": "other"}, {"extra": True},
    {"text": "🌿" * (512 * 1024 + 1)}, {"text": "?sig=a " * 10_001},
])
def test_invalid_native_wire(binary, changes):
    _, result = invoke(binary, packet(TEXT, **changes))
    assert result.returncode != 0 and not result.stdout and not result.stderr


def test_ordinary_oracle_replaces_query_finditer(binary, monkeypatch):
    with monkeypatch.context() as portable:
        portable.setattr(rust_query_rule, "bundled_helper", lambda _: None)
        expected = privacy.redact_sensitive(TEXT)
        expected_upload = mask_for_upload(TEXT)
        findings = privacy.find_sensitive(TEXT)
    assert "credential_query" in findings
    real_run = subprocess.run
    calls = []

    class Runner:
        TimeoutExpired = subprocess.TimeoutExpired

        @staticmethod
        def run(args, **kwargs):
            assert args == [binary, "--render-masked-outbound"]
            assert json.loads(kwargs["input"]) == packet(TEXT)
            result = real_run(args, **kwargs)
            assert result.returncode == 0 and not result.stderr
            calls.append(1)
            return result

    class RangeOnly:
        pattern = PATTERN.pattern
        flags = PATTERN.flags
        groupindex = PATTERN.groupindex
        match = PATTERN.match

        @staticmethod
        def finditer(*args, **kwargs):
            pytest.fail("query family repeated full regex scan after native success")

    original = privacy._token_patterns

    def patterns(text, folded):
        for label, pattern in original(text, folded):
            yield label, RangeOnly() if label == "credential_query" and text == TEXT else pattern

    monkeypatch.setattr(rust_query_rule, "bundled_helper", lambda _: binary)
    monkeypatch.setattr(rust_query_rule, "subprocess", Runner)
    with monkeypatch.context() as route:
        route.setattr(privacy, "_token_patterns", patterns)
        assert privacy.redact_sensitive(TEXT) == expected
    assert privacy.find_sensitive(TEXT) == findings
    assert len(calls) == 1
    assert mask_for_upload(TEXT) == expected_upload
    assert len(calls) == 2


@pytest.mark.parametrize("fault", ["omitted", "empty", "short", "shift", "order", "boolean", "hash", "stderr", "exit"])
def test_bad_receipt_falls_back(monkeypatch, fault):
    with monkeypatch.context() as portable:
        portable.setattr(rust_query_rule, "bundled_helper", lambda _: None)
        expected = privacy.redact_sensitive(TEXT)
    monkeypatch.setattr(rust_query_rule, "bundled_helper", lambda _: Path("/synthetic/helper"))

    class Runner:
        TimeoutExpired = subprocess.TimeoutExpired

        @staticmethod
        def run(args, **kwargs):
            spans = expected_ranges(TEXT)
            checksum = hashlib.sha256(kwargs["input"]).hexdigest()
            if fault == "omitted":
                spans.pop()
            elif fault == "empty":
                spans.clear()
            elif fault == "short":
                spans[0][1] -= 1
            elif fault == "shift":
                spans[0][0] += 1
            elif fault == "order":
                spans.reverse()
            elif fault == "boolean":
                spans[0][0] = False
            elif fault == "hash":
                checksum = "0" * 64
            return subprocess.CompletedProcess(
                args, int(fault == "exit"), json.dumps([9, checksum, spans]).encode(),
                b"unexpected" if fault == "stderr" else b"",
            )

    monkeypatch.setattr(rust_query_rule, "subprocess", Runner)
    assert rust_query_rule.mask_ranges(TEXT, PATTERN, 3, privacy._requires_mask) is None
    assert privacy.redact_sensitive(TEXT) == expected
    assert "credential_query" in privacy.find_sensitive(TEXT)


def test_no_absent_family_spawn_and_policy_drift(monkeypatch):
    def forbidden(_):
        pytest.fail("absent or unsupported family attempted helper lookup")

    monkeypatch.setattr(rust_query_rule, "bundled_helper", forbidden)
    for text in ("ordinary text", "a? b & c", "?unknown=example", "?tokenization=example", "?token=&sig=", "?token=\n"):
        assert rust_query_rule.mask_ranges(text, PATTERN, 3, privacy._requires_mask) is None
    assert rust_query_rule.mask_ranges(TEXT, PATTERN, 4, privacy._requires_mask) is None
    assert rust_query_rule.mask_ranges(TEXT, re.compile(".*"), 3, privacy._requires_mask) is None


def test_empty_candidate_and_original_context():
    text = "?token=&sig=test fixture\n?token=actual-value"
    raw = b"synthetic input"
    receipt = json.dumps([9, hashlib.sha256(raw).hexdigest(), expected_ranges(text)]).encode()
    assert rust_query_rule._verified_spans(text, PATTERN, raw, receipt) == [tuple(p) for p in expected_ranges(text)]
    raw = b"synthetic complete input"
    receipt = json.dumps([9, hashlib.sha256(raw).hexdigest(), expected_ranges(TEXT)]).encode()
    spans = rust_query_rule._verified_spans(TEXT, PATTERN, raw, receipt)
    assert spans == [tuple(p) for p in expected_ranges(TEXT)]
    assert any(not privacy._requires_mask(TEXT, span) for span in spans)
