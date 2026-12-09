"""Policy-3 webhook family: executable differential and ordinary-oracle tests."""

import hashlib
import json
import os
import random
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_webhook_rule
from ai_memory.segments import mask_for_upload


@pytest.fixture
def binary():
    supplied = os.environ.get("AI_MEMORY_RUST_NATIVE_TEST_BIN")
    if not supplied:
        pytest.skip("requires compiled native CLI")
    return Path(supplied).resolve()


# These are inert synthetic shapes, not live webhook credentials or requests.
SLACK = "https://hooks.slack.com/services/A1/B2/fixture-token_3"
DISCORD = "https://discord.com/api/webhooks/123/fixture_token-4"
DISCORDAPP = "https://discordapp.com/api/webhooks/45/a"
PATTERN = privacy.PATTERNS["webhook"]


def _request(text, /, **changes):
    packet = {
        "version": 7,
        "operation": "policy3_webhook_spans",
        "masking_policy": 3,
        "text": text,
    }
    return dict(packet, **changes)


def _invoke(binary, packet):
    raw = json.dumps(packet, ensure_ascii=False, separators=(",", ":")).encode()
    result = subprocess.run(
        [binary, "--render-masked-outbound"],
        input=raw,
        capture_output=True,
        check=False,
        timeout=10,
    )
    return raw, result


def test_native_scanner_exact_regex_unicode_order_and_greediness(binary):
    rng = random.Random(341)
    fragments = (
        SLACK,
        DISCORD,
        DISCORDAPP,
        "https://hooks.slack.com/services/A/B/",  # empty token
        "https://hooks.slack.com/services/А/B/t",  # non-ASCII group
        "https://discord.com/api/webhooks/١٢/token",  # not ASCII digits
        "https://discordapp.com/api/webhooks/12/токен",
        "HTTPS://discord.com/api/webhooks/12/token",
        "https://discord.com/api/webhooks/12/ab+cd",  # greedy until '+'
        "https://hooks.slack.com/services/A/B/-_",
        "https://discord.com/api/webhooks/12/ahttps://discordapp.com/api/webhooks/3/b",
    )
    separators = ("", "\r\n", "\u2028", "\x1c", "Монгол🌿", "e\u0301", " ", ":")
    text = "".join(rng.choice(separators) + rng.choice(fragments) for _ in range(350))
    expected = [list(match.span()) for match in PATTERN.finditer(text)]
    assert expected
    raw, result = _invoke(binary, _request(text))
    assert result.returncode == 0 and not result.stderr
    assert json.loads(result.stdout) == [7, hashlib.sha256(raw).hexdigest(), expected]
    assert b"https://" not in result.stdout
    assert _invoke(binary, _request(text))[1].stdout == result.stdout


@pytest.mark.parametrize(
    "changes",
    [
        {"version": 6},
        {"masking_policy": 4},
        {"operation": "unknown"},
        {"extra": True},
        {"text": "x" * (2 * 1024 * 1024 + 1)},
        {"text": (DISCORD + "\n") * 10_001},
    ],
    ids=["version", "policy", "operation", "field", "bytes", "spans"],
)
def test_native_refuses_unsupported_or_over_budget(binary, changes):
    _, result = _invoke(binary, _request(SLACK, **changes))
    assert result.returncode != 0 and not result.stdout and not result.stderr


def test_ordinary_policy_redaction_and_findings_use_native_family(binary, monkeypatch):
    text = (
        "Монгол🌿 e\u0301 " + SLACK + "\r\n" + DISCORD + "\u2028" + DISCORDAPP
        + "! api_key=sk-SyntheticLongTokenX1234567890"
    )
    with monkeypatch.context() as portable:
        portable.setattr(rust_webhook_rule, "bundled_helper", lambda _: None)
        expected = privacy.redact_sensitive(text)
        expected_findings = privacy.find_sensitive(text)
        expected_outbound = mask_for_upload(text)
    assert "webhook" in expected_findings
    assert all(url not in expected_outbound for url in (SLACK, DISCORD, DISCORDAPP))

    real_run = subprocess.run
    requests = []

    class Runner:
        TimeoutExpired = subprocess.TimeoutExpired

        @staticmethod
        def run(args, **kwargs):
            packet = json.loads(kwargs["input"])
            assert args == [binary, "--render-masked-outbound"]
            assert packet == _request(text)
            result = real_run(args, **kwargs)
            assert result.returncode == 0 and not result.stderr
            assert b"https://" not in result.stdout
            requests.append(packet)
            return result

    class ClaimedRangeOnly:
        pattern = PATTERN.pattern
        flags = PATTERN.flags
        groupindex = PATTERN.groupindex
        fullmatch = PATTERN.fullmatch

        @staticmethod
        def finditer(*args, **kwargs):
            pytest.fail("canonical full-source webhook regex ran on accepted native input")

    original_patterns = privacy._token_patterns

    def patterns(source, folded):
        for label, pattern in original_patterns(source, folded):
            yield label, ClaimedRangeOnly() if label == "webhook" and source == text else pattern

    monkeypatch.setattr(rust_webhook_rule, "bundled_helper", lambda _: binary)
    monkeypatch.setattr(rust_webhook_rule, "subprocess", Runner)
    monkeypatch.setattr(privacy, "_token_patterns", patterns)
    assert privacy.redact_sensitive(text) == expected
    assert privacy.find_sensitive(text) == expected_findings
    assert mask_for_upload(text) == expected_outbound
    assert len(requests) == 3


def test_malformed_literal_prefix_returns_to_canonical_oracle(binary, monkeypatch):
    text = "🌿 https://hooks.slack.com/services/A/B/\n" + DISCORD
    monkeypatch.setattr(rust_webhook_rule, "bundled_helper", lambda _: binary)
    assert rust_webhook_rule.mask_ranges(text, PATTERN, privacy.MASKING_POLICY) is None
    with monkeypatch.context() as portable:
        portable.setattr(rust_webhook_rule, "bundled_helper", lambda _: None)
        expected = privacy.redact_sensitive(text)
    assert privacy.redact_sensitive(text) == expected
    assert DISCORD not in mask_for_upload(text)


@pytest.mark.parametrize(
    "fault",
    ["omitted", "empty", "partial", "extra", "order", "bool", "hash", "stderr", "exit"],
)
def test_bridge_rejects_bad_receipt_and_uses_canonical_oracle(monkeypatch, fault):
    text = "🌿 " + SLACK + "\r\n" + DISCORD
    spans = [list(match.span()) for match in PATTERN.finditer(text)]
    with monkeypatch.context() as portable:
        portable.setattr(rust_webhook_rule, "bundled_helper", lambda _: None)
        expected = privacy.redact_sensitive(text)
    monkeypatch.setattr(rust_webhook_rule, "bundled_helper", lambda _: Path("/synthetic/helper"))

    class Runner:
        TimeoutExpired = subprocess.TimeoutExpired

        @staticmethod
        def run(args, **kwargs):
            coordinates = [list(span) for span in spans]
            checksum = hashlib.sha256(kwargs["input"]).hexdigest()
            if fault == "omitted":
                coordinates.pop()
            elif fault == "empty":
                coordinates.clear()
            elif fault == "partial":
                coordinates[0][1] -= 1
            elif fault == "extra":
                coordinates[0][0] -= 1
            elif fault == "order":
                coordinates.reverse()
            elif fault == "bool":
                coordinates[0][0] = False
            elif fault == "hash":
                checksum = "0" * 64
            return subprocess.CompletedProcess(
                args,
                int(fault == "exit"),
                json.dumps([7, checksum, coordinates]).encode(),
                b"unexpected" if fault == "stderr" else b"",
            )

    monkeypatch.setattr(rust_webhook_rule, "subprocess", Runner)
    assert rust_webhook_rule.mask_ranges(text, PATTERN, 3) is None
    assert privacy.redact_sensitive(text) == expected
    assert "webhook" in privacy.find_sensitive(text)
    assert all(url not in mask_for_upload(text) for url in (SLACK, DISCORD))


def test_policy_or_grammar_drift_never_calls_helper(monkeypatch):
    import re

    def forbidden(_):
        pytest.fail("unsupported policy or grammar invoked native helper")

    monkeypatch.setattr(rust_webhook_rule, "bundled_helper", forbidden)
    assert rust_webhook_rule.mask_ranges(SLACK, PATTERN, 4) is None
    assert rust_webhook_rule.mask_ranges(SLACK, re.compile(PATTERN.pattern, re.I), 3) is None
    assert rust_webhook_rule.mask_ranges(SLACK, re.compile(".*"), 3) is None
