"""Synthetic leader-validation cases for the v10 authorization header family."""

import hashlib
import json
import os
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_authorization_header_rule as rule, rust_policy_batch

LABEL = "authorization_header"
FIXTURES = (
    "Монгол🌿\r\nAuthorization: Bearer synthetic_value...\r\n"
    "\tProxy-Authorization : BASIC demo=encoded!tail\n"
    "authorization: token ***\nAuthorization: Basic Your_key_here\n",
    "fixture\nAuthorization: Bearer TEST\nProxy-Authorization: Basic Password\n"
    "Authorization: Token null\nAuthorization: Bearer ...\n",
    "Authorization: Bearer quoted?\nAuthorization: Basic sample.value...\n"
    "password = sample_assignment\nAuthorization: 'Bearer sample_quoted'\n"
    "embedded Authorization: Bearer sample_embedded\nAuthorization: Basic\n",
)


def records(text):
    return [[left, right, privacy._requires_mask(text, (left, right))]
            for _, left, right in rule._expected(text)]


@pytest.mark.parametrize("text", FIXTURES)
def test_verified_plan_matches_canonical_assignment_union(text):
    assert rule._PATTERN == privacy._ASSIGNMENT.pattern
    assert rule._VALUE_PATTERN == privacy._AUTH_VALUE.pattern
    plan = rule.verified_assignment_plan(text, records(text), privacy._requires_mask)
    assert plan is not None
    expected = list(privacy._redaction_assignment_spans(text, privacy._ASSIGNMENT))
    assert list(privacy._redaction_assignment_spans(
        text, privacy._ASSIGNMENT, authorization_plan=plan)) == expected


@pytest.mark.parametrize("fault", ["omitted", "extra", "bit", "short", "bool_offset"])
def test_refuses_incomplete_or_incorrect_receipt(fault):
    text = FIXTURES[0]
    spans = records(text)
    if fault == "omitted":
        spans.pop()
    elif fault == "extra":
        spans.append(spans[0][:])
    elif fault == "bit":
        spans[0][2] = not spans[0][2]
    elif fault == "short":
        spans[0][1] -= 1
    else:
        spans[0][0] = False
    assert rule.verified_assignment_plan(text, spans, privacy._requires_mask) is None


def test_no_header_or_covered_header_needs_no_helper(monkeypatch):
    def forbidden(_):
        pytest.fail("unexpected helper lookup")
    monkeypatch.setattr(rust_policy_batch, "bundled_helper", forbidden)
    patterns = {LABEL: privacy._ASSIGNMENT}
    for text in ("ordinary prose", "Authorization: 'Bearer sample_quoted'",
                 "inline Authorization: Bearer sample_embedded"):
        assert rust_policy_batch.plan(text, patterns, set(), 3, privacy._requires_mask) == {}
    assert rust_policy_batch.plan(FIXTURES[0], patterns, {LABEL}, 3, privacy._requires_mask) == {}


@pytest.fixture
def binary():
    path = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not path:
        pytest.skip("requires compiled native CLI")
    return Path(path).resolve()


def invoke(binary, text, families):
    raw = json.dumps({"version": 10, "operation": "policy3_batch_spans", "masking_policy": 3,
                      "families": families, "text": text}, ensure_ascii=False).encode()
    result = subprocess.run([binary, "--render-masked-outbound"], input=raw,
                            capture_output=True, timeout=10, check=False)
    assert result.returncode == 0 and not result.stderr
    return raw, json.loads(result.stdout)


@pytest.mark.parametrize("text", FIXTURES)
def test_executable_exact_applied_receipt(binary, text):
    raw, reply = invoke(binary, text, [LABEL])
    assert reply == [10, hashlib.sha256(raw).hexdigest(), [[LABEL, records(text)]]]


def test_unsupported_unicode_context_refuses_only_header(binary):
    text = "Монгол fixture\nAuthorization: Basic TEST\nmysql -u local -psample_value"
    raw, reply = invoke(binary, text, ["database_password_flag", LABEL])
    db = [[*m.span("value"), privacy._requires_mask(text, m.span("value"))]
          for m in privacy.PATTERNS["database_password_flag"].finditer(text)]
    assert reply == [10, hashlib.sha256(raw).hexdigest(),
                     [["database_password_flag", db], [LABEL, None]]]


def test_ordinary_path_uses_one_shared_batch(binary, monkeypatch):
    text = FIXTURES[0] + "\nmysql -u local -psample_value"
    with monkeypatch.context() as portable:
        portable.setattr(rust_policy_batch, "bundled_helper", lambda _: None)
        expected = privacy.redact_sensitive(text)
    real_run = subprocess.run
    calls = []
    def run(args, **kwargs):
        calls.append(json.loads(kwargs["input"])["families"])
        return real_run(args, **kwargs)
    from types import SimpleNamespace
    monkeypatch.setattr(rust_policy_batch, "bundled_helper", lambda _: binary)
    monkeypatch.setattr(rust_policy_batch, "subprocess", SimpleNamespace(
        run=run, TimeoutExpired=subprocess.TimeoutExpired))
    assert privacy.redact_sensitive(text) == expected
    assert calls == [["database_password_flag", LABEL]]
