"""Synthetic leader-validation cases for the applied v10 database family."""

import hashlib
import json
import os
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest

from ai_memory import privacy, rust_policy_batch
from ai_memory import rust_database_flag_rule as rule

LABEL = "database_password_flag"
PATTERN = privacy.PATTERNS[LABEL]
FIXTURES = (
    "Монгол🌿\r\nmysql -u local -pжишээ🌿\r\n"
    " $ mysqldump -u local -p<sample>\n"
    "mariadb  -p****\nmysql -pignored\n",
    "fixture\nmysql -u local -pTEST\nmariadb  -pPassword\n"
    "mysql -u local -pchangeme\nmysql  -pYour_api_key_here\n",
    "mysql  -pfirst -u local -psecond\n"
    "mysql -u local -p$variable\nmysql -u local -pvalid;tail\n",
)


def records(text):
    return [
        [*match.span("value"), privacy._requires_mask(text, match.span("value"))]
        for match in PATTERN.finditer(text)
    ]


def required(text):
    return [(left, right) for left, right, mask in records(text) if mask]


@pytest.mark.parametrize("text", FIXTURES)
def test_applied_receipt_exact_policy(text):
    assert rule._PATTERN == PATTERN.pattern
    assert rule.verified_applied_spans(text, records(text), privacy._requires_mask) == required(text)


@pytest.mark.parametrize("fault", ["omission", "false", "bool_offset", "short", "extra", "order"])
def test_applied_receipt_refuses_bad_native_decision(fault):
    text = FIXTURES[0]
    spans = records(text)
    if fault == "omission":
        spans.pop()
    elif fault == "false":
        spans[0][2] = not spans[0][2]
    elif fault == "bool_offset":
        spans[0][0] = False
    elif fault == "short":
        spans[0][1] -= 1
    elif fault == "extra":
        spans.append(spans[0][:])
    else:
        spans.reverse()
    assert rule.verified_applied_spans(text, spans, privacy._requires_mask) is None


def test_absent_and_already_covered_no_new_child(monkeypatch):
    def forbidden(_):
        pytest.fail("helper looked up for absent/covered database family")

    monkeypatch.setattr(rust_policy_batch, "bundled_helper", forbidden)
    for text in ("ordinary text", "mysql -pignored", "mysql -u local -p$variable"):
        assert rust_policy_batch.plan(text, {LABEL: PATTERN}, set(), 3, privacy._requires_mask) == {}
    assert rust_policy_batch.plan(FIXTURES[0], {LABEL: PATTERN}, {LABEL}, 3, privacy._requires_mask) == {}


@pytest.fixture
def binary():
    path = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not path:
        pytest.skip("requires compiled native CLI")
    return Path(path).resolve()


def invoke(binary, text, families):
    raw = json.dumps({"version": 10, "operation": "policy3_batch_spans",
                      "masking_policy": 3, "families": families, "text": text},
                     ensure_ascii=False, separators=(",", ":")).encode()
    result = subprocess.run([binary, "--render-masked-outbound"], input=raw,
                            capture_output=True, check=False, timeout=10)
    assert result.returncode == 0 and not result.stderr
    return raw, json.loads(result.stdout)


@pytest.mark.parametrize("text", FIXTURES)
def test_executable_applied_receipt(binary, text):
    raw, reply = invoke(binary, text, [LABEL])
    assert reply == [10, hashlib.sha256(raw).hexdigest(), [[LABEL, records(text)]]]


def test_unicode_context_refusal_keeps_other_family(binary):
    text = "Монгол fixture\nmysql -u local -pTEST\n?token=sample_value"
    raw, reply = invoke(binary, text, ["credential_query", LABEL])
    query = [list(m.span("value")) for m in privacy.PATTERNS["credential_query"].finditer(text)]
    assert reply == [10, hashlib.sha256(raw).hexdigest(),
                     [["credential_query", query], [LABEL, None]]]


@pytest.mark.parametrize("fail", [False, True])
def test_ordinary_redaction_single_batch_and_fallback(binary, monkeypatch, fail):
    text = FIXTURES[0] + "\n?token=sample_value"
    with monkeypatch.context() as portable:
        portable.setattr(rust_policy_batch, "bundled_helper", lambda _: None)
        expected = privacy.redact_sensitive(text)
    calls = []
    real_run = subprocess.run

    def run(args, **kwargs):
        request = json.loads(kwargs["input"])
        calls.append(request["families"])
        result = real_run(args, **kwargs)
        if fail and result.returncode == 0:
            reply = json.loads(result.stdout)
            reply[2][-1][1] = None
            result.stdout = json.dumps(reply).encode()
        return result

    monkeypatch.setattr(rust_policy_batch, "bundled_helper", lambda _: binary)
    monkeypatch.setattr(rust_policy_batch, "subprocess", SimpleNamespace(
        run=run, TimeoutExpired=subprocess.TimeoutExpired))
    assert privacy.redact_sensitive(text) == expected
    assert calls == [["credential_query", LABEL]]
