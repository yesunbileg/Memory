"""Synthetic integration fixtures for the applied pgpass family (leader runs)."""

import hashlib
import json
import os
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest

from ai_memory import privacy, rust_pgpass_rule as rule, rust_policy_batch

LABEL = "pgpass"
PATTERN = privacy.PATTERNS[LABEL]
FIXTURES = (
    "Монгол🌿\nhost:5432:db:local:synthetic_value\n"
    "хост:１２:сан:нэр:жишээ:өгөгдөл\n"
    "host:5432:db:local:<sample>\n"
    "host:5432:db:local:****\n",
    "fixture\nhost:5432:db:local:TEST\n"
    "host:5432:db:local:Password\nhost:5432:db:local:Your_key_here\n",
    "host:1:db:local:sample\nhost:123456:db:local:sample\n"
    "host:5432:db:local:sample\r\n"
    "host:5432:db:local:sample \n"
    "host:5432:db:local:\nhost:5432:db:local:sample_value",
)


def records(text):
    return [
        [*match.span("value"), privacy._requires_mask(text, match.span("value"))]
        for match in PATTERN.finditer(text)
    ]


def required(text):
    return [(left, right) for left, right, mask in records(text) if mask]


@pytest.mark.parametrize("text", FIXTURES)
def test_pgpass_receipt_coverage(text):
    assert rule._PATTERN == PATTERN.pattern
    assert rule.verified_applied_spans(text, records(text), privacy._requires_mask) == required(text)


@pytest.mark.parametrize("fault", ["omission", "extra", "decision", "short", "bool", "order"])
def test_pgpass_refuses_incomplete_receipt(fault):
    text = FIXTURES[0]
    plan = records(text)
    if fault == "omission":
        plan.pop()
    elif fault == "extra":
        plan.append(plan[-1][:])
    elif fault == "decision":
        plan[0][2] = not plan[0][2]
    elif fault == "short":
        plan[0][1] -= 1
    elif fault == "bool":
        plan[0][0] = True
    else:
        plan.reverse()
    assert rule.verified_applied_spans(text, plan, privacy._requires_mask) is None


def test_pgpass_absent_and_covered_do_not_launch(monkeypatch):
    def forbidden(_):
        pytest.fail("unexpected native helper lookup")

    monkeypatch.setattr(rust_policy_batch, "bundled_helper", forbidden)
    for text in ("ordinary text", "host:5432:db:local:", "host:5432:db:local:sample\r\n"):
        assert rust_policy_batch.plan(text, {LABEL: PATTERN}, set(), 3, privacy._requires_mask) == {}
    assert rust_policy_batch.plan(
        FIXTURES[0], {LABEL: PATTERN}, {LABEL}, 3, privacy._requires_mask
    ) == {}


@pytest.fixture
def binary():
    path = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not path:
        pytest.skip("requires compiled native CLI")
    return Path(path).resolve()


def invoke(binary, text, families):
    raw = json.dumps({
        "version": 10, "operation": "policy3_batch_spans", "masking_policy": 3,
        "families": families, "text": text,
    }, ensure_ascii=False, separators=(",", ":")).encode()
    reply = subprocess.run([binary, "--render-masked-outbound"], input=raw,
                           capture_output=True, check=False, timeout=10)
    assert reply.returncode == 0 and not reply.stderr
    return raw, json.loads(reply.stdout)


@pytest.mark.parametrize("text", FIXTURES)
def test_pgpass_executable_decisions(binary, text):
    raw, reply = invoke(binary, text, [LABEL])
    assert reply == [10, hashlib.sha256(raw).hexdigest(), [[LABEL, records(text)]]]


def test_pgpass_unicode_context_refusal_is_per_family(binary):
    text = "Монгол fixture\nhost:5432:db:local:TEST\n?token=synthetic_value"
    raw, reply = invoke(binary, text, ["credential_query", LABEL])
    query = [list(m.span("value")) for m in privacy.PATTERNS["credential_query"].finditer(text)]
    assert reply == [10, hashlib.sha256(raw).hexdigest(), [["credential_query", query], [LABEL, None]]]


@pytest.mark.parametrize("refuse", [False, True])
def test_pgpass_ordinary_route_and_legacy_fallback(binary, monkeypatch, refuse):
    text = FIXTURES[0] + "?token=synthetic_value"
    with monkeypatch.context() as portable:
        portable.setattr(rust_policy_batch, "bundled_helper", lambda _: None)
        expected = privacy.redact_sensitive(text)
    calls = []
    run_real = subprocess.run

    def run(args, **kwargs):
        request = json.loads(kwargs["input"])
        calls.append(request["families"])
        result = run_real(args, **kwargs)
        if refuse and result.returncode == 0:
            reply = json.loads(result.stdout)
            reply[2][-1][1] = None
            result.stdout = json.dumps(reply).encode()
        return result

    monkeypatch.setattr(rust_policy_batch, "bundled_helper", lambda _: binary)
    monkeypatch.setattr(rust_policy_batch, "subprocess", SimpleNamespace(
        run=run, TimeoutExpired=subprocess.TimeoutExpired,
    ))
    assert privacy.redact_sensitive(text) == expected
    assert calls == [["credential_query", LABEL]]
