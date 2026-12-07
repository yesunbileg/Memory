"""Batch production routing and exact legacy span parity (synthetic text only)."""

import hashlib
import json
import os
import re
import subprocess
from pathlib import Path

import pytest

from ai_memory import rust_jwt_rule, rust_policy_batch, rust_query_rule, rust_webhook_rule

RULES = {
    "webhook": rust_webhook_rule,
    "jwt": rust_jwt_rule,
    "credential_query": rust_query_rule,
}
PATTERNS = {label: re.compile(rule._PATTERN) for label, rule in RULES.items()}
LABELS = tuple(RULES)
WEBHOOK = "https://discordapp.com/api/webhooks/123/synthetic_fixture"
JWT = "eyJ" + "A" * 12 + "." + "b" * 12 + "." + "C" * 12
TEXT = f"Монгол🌿 {WEBHOOK}\r\n?token={JWT}&ſig=жишээ🌿\n&api_Key=****"


def expected_ranges(text, label):
    pattern = PATTERNS[label]
    return [list(m.span("value") if label == "credential_query" else m.span())
            for m in pattern.finditer(text)]


def qualify(text, span):
    return text[slice(*span)] != "****"


def expected(text, label):
    return [tuple(pair) for pair in expected_ranges(text, label)
            if label != "credential_query" or qualify(text, pair)]


def packet(text=TEXT, families=LABELS, **changes):
    return dict({"version": 10, "operation": "policy3_batch_spans", "masking_policy": 3,
                 "families": list(families), "text": text}, **changes)


def receipt(raw):
    request = json.loads(raw)
    return [10, hashlib.sha256(raw).hexdigest(),
            [[label, expected_ranges(request["text"], label)] for label in request["families"]]]


def install_mock(monkeypatch, transform=lambda reply: reply, **result_fields):
    calls = []
    monkeypatch.setattr(rust_policy_batch, "bundled_helper", lambda _: Path("/synthetic/helper"))

    class Runner:
        TimeoutExpired = subprocess.TimeoutExpired

        @staticmethod
        def run(args, **kwargs):
            assert args == [Path("/synthetic/helper"), "--render-masked-outbound"]
            raw = kwargs["input"]
            calls.append(json.loads(raw))
            reply = transform(receipt(raw))
            return subprocess.CompletedProcess(args, result_fields.get("returncode", 0),
                                               json.dumps(reply).encode(),
                                               result_fields.get("stderr", b""))

    monkeypatch.setattr(rust_policy_batch, "subprocess", Runner)
    return calls


@pytest.mark.parametrize("covered", [set(), {"webhook"}, {"jwt"}, {"credential_query"}])
def test_one_batch_for_remaining_families(monkeypatch, covered):
    calls = install_mock(monkeypatch)
    labels = [label for label in LABELS if label not in covered]
    assert rust_policy_batch.plan(TEXT, PATTERNS, covered, 3, qualify) == {
        label: expected(TEXT, label) for label in labels
    }
    assert calls == [packet(families=labels)]


@pytest.mark.parametrize("fault", ["null", "omitted", "boolean", "short", "extra", "overlap"])
@pytest.mark.parametrize("bad_label", LABELS)
def test_family_refusal_does_not_discard_siblings(monkeypatch, fault, bad_label):
    def damage(reply):
        pair = next(pair for pair in reply[2] if pair[0] == bad_label)
        spans = pair[1]
        if fault == "null":
            pair[1] = None
        elif fault == "omitted":
            spans.clear()
        elif fault == "boolean":
            spans[0][0] = False
        elif fault == "short":
            spans[0][1] -= 1
        elif fault == "extra":
            spans.append([len(TEXT) - 1, len(TEXT)])
        elif fault == "overlap":
            spans.insert(0, spans[0][:])
        return reply

    calls = install_mock(monkeypatch, damage)
    result = rust_policy_batch.plan(TEXT, PATTERNS, set(), 3, qualify)
    assert result == {label: None if label == bad_label else expected(TEXT, label)
                      for label in LABELS}
    assert len(calls) == 1


@pytest.mark.parametrize("fault", ["hash", "version", "missing", "duplicate", "unknown", "order",
                                  "exit", "stderr", "non_list"])
def test_bad_batch_envelope_falls_back_without_second_child(monkeypatch, fault):
    def damage(reply):
        if fault == "hash":
            reply[1] = "0" * 64
        elif fault == "version":
            reply[0] = True
        elif fault == "missing":
            reply[2].pop()
        elif fault == "duplicate":
            reply[2][1] = reply[2][0]
        elif fault == "unknown":
            reply[2][1][0] = "other"
        elif fault == "order":
            reply[2].reverse()
        elif fault == "non_list":
            return {}
        return reply

    calls = install_mock(monkeypatch, damage, returncode=int(fault == "exit"),
                         stderr=b"refuse" if fault == "stderr" else b"")
    assert rust_policy_batch.plan(TEXT, PATTERNS, set(), 3, qualify) == dict.fromkeys(LABELS)
    assert len(calls) == 1


def test_absent_single_covered_and_policy_drift_do_not_lookup(monkeypatch):
    def forbidden(_):
        pytest.fail("batch helper looked up without two admitted families")

    monkeypatch.setattr(rust_policy_batch, "bundled_helper", forbidden)
    for text in ("ordinary text ? &", WEBHOOK, JWT, "?token=fixture", "?token=&sig="):
        assert rust_policy_batch.plan(text, PATTERNS, set(), 3, qualify) == {}
    assert rust_policy_batch.plan(TEXT, PATTERNS, {"webhook", "jwt"}, 3, qualify) == {}
    assert rust_policy_batch.plan(TEXT, PATTERNS, set(), 4, qualify) == {}
    drift = dict(PATTERNS, webhook=re.compile("changed"), jwt=re.compile("changed"))
    assert rust_policy_batch.plan(TEXT, drift, set(), 3, qualify) == {}


def test_missing_helper_surrogate_and_byte_limit_fallback(monkeypatch):
    monkeypatch.setattr(rust_policy_batch, "bundled_helper", lambda _: None)
    assert rust_policy_batch.plan(TEXT, PATTERNS, set(), 3, qualify) == dict.fromkeys(LABELS)
    monkeypatch.setattr(rust_policy_batch, "bundled_helper", lambda _: Path("/synthetic/helper"))
    for text in (TEXT + "\ud800", TEXT + "🌿" * (512 * 1024 + 1), TEXT + "x" * (2 * 1024 * 1024)):
        assert rust_policy_batch.plan(text, PATTERNS, set(), 3, qualify) == dict.fromkeys(LABELS)


@pytest.fixture
def binary():
    supplied = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not supplied:
        pytest.skip("requires compiled native CLI")
    return Path(supplied).resolve()


def invoke(binary, request):
    raw = json.dumps(request, ensure_ascii=False, separators=(",", ":")).encode()
    return raw, subprocess.run([binary, "--render-masked-outbound"], input=raw,
                               capture_output=True, check=False, timeout=10)


@pytest.mark.parametrize("families", [LABELS, LABELS[:2], LABELS[1:], (LABELS[0], LABELS[2])])
def test_executable_batch_parity(binary, families):
    raw, result = invoke(binary, packet(families=families))
    assert result.returncode == 0 and not result.stderr
    assert json.loads(result.stdout) == receipt(raw)
    assert b"synthetic_fixture" not in result.stdout
    assert invoke(binary, packet(families=families))[1].stdout == result.stdout


@pytest.mark.parametrize("changes", [
    {"version": 9}, {"masking_policy": 4}, {"operation": "other"}, {"extra": True},
    {"families": ["jwt"]}, {"families": ["jwt", "jwt"]},
    {"families": ["jwt", "webhook"]}, {"families": ["jwt", "other"]},
    {"text": "🌿" * (512 * 1024 + 1)},
])
def test_executable_refuses_malformed_batch(binary, changes):
    _, result = invoke(binary, packet(**changes))
    assert result.returncode != 0 and not result.stdout and not result.stderr


def test_executable_over_budget_one_family_retains_others(binary):
    text = TEXT + "\n" + (WEBHOOK + "\n") * 10_001
    raw, result = invoke(binary, packet(text))
    assert result.returncode == 0 and not result.stderr
    reply = receipt(raw)
    reply[2][0][1] = None
    assert json.loads(result.stdout) == reply


@pytest.mark.parametrize("failed_label", [None, *LABELS])
def test_ordinary_production_redaction_uses_one_batch_and_legacy_per_family(monkeypatch, failed_label):
    from ai_memory import privacy

    with monkeypatch.context() as portable:
        portable.setattr(rust_policy_batch, "bundled_helper", lambda _: None)
        for rule in RULES.values():
            portable.setattr(rule, "bundled_helper", lambda _: None)
        baseline = privacy.redact_sensitive(TEXT)
        baseline_findings = privacy.find_sensitive(TEXT)

    def damage(reply):
        for pair in reply[2]:
            if pair[0] == failed_label:
                pair[1] = None
        return reply

    calls = install_mock(monkeypatch, damage)
    scans = []

    class RangeWitness:
        def __init__(self, label, pattern):
            self.label = label
            self.pattern = pattern.pattern
            self.flags = pattern.flags
            self.groupindex = pattern.groupindex
            self.match = pattern.match
            self.fullmatch = pattern.fullmatch
            self._pattern = pattern

        def finditer(self, *args, **kwargs):
            scans.append(self.label)
            assert self.label == failed_label
            return self._pattern.finditer(*args, **kwargs)

    def forbidden(*args, **kwargs):
        pytest.fail("batch attempted standalone retry")

    original = privacy._token_patterns

    def patterns(text, folded):
        for label, pattern in original(text, folded):
            yield label, RangeWitness(label, pattern) if label in RULES else pattern

    with monkeypatch.context() as route:
        route.setattr(privacy, "_token_patterns", patterns)
        for rule in RULES.values():
            route.setattr(rule, "mask_ranges", forbidden)
        assert privacy.redact_sensitive(TEXT) == baseline
    assert scans == ([failed_label] if failed_label is not None else [])
    assert calls == [packet()]
    # Separate independent residual scan; do not reuse the batch's decisions.
    with monkeypatch.context() as residual:
        residual.setattr(rust_webhook_rule, "bundled_helper", lambda _: None)
        assert privacy.find_sensitive(TEXT) == baseline_findings
        assert not set(LABELS).intersection(privacy.find_sensitive(baseline))
