"""Synthetic-only, real native entropy runtime differential tests."""

import hashlib
import json
import os
import random
import struct
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy
from ai_memory import rust_entropy_proof as entropy

PAD = "Ordinary record 1 🧪.\r\n" * 220
TOKEN = "g0Q1r2S3t4U5v6W7x8Y9zAaBbCcDdEeFfGgHh"
BALANCED = "0123456789GHIJKL"
ORACLE = Path(__file__).resolve().parents[1] / "rust-core/tests/fixtures/entropy_python_oracle.json"


def check(ok):
    if not ok:
        pytest.fail("synthetic entropy parity/refusal failed", pytrace=False)


@pytest.fixture
def binary(monkeypatch):
    path = os.environ.get("MEMORY_RUST_ENTROPY_PROOF_TEST_BINARY")
    if not path:
        pytest.skip("real Rust clock required")
    helper = Path(path).resolve()
    check(helper.is_file())
    monkeypatch.setattr(entropy, "bundled_helper", lambda _: helper)
    return helper


def legacy(source, monkeypatch):
    with monkeypatch.context() as old:
        old.setattr(entropy, "exact_spans", lambda _: None)
        return list(privacy._entropy_spans(source)), privacy.redact_sensitive(source)


def direct(binary, data):
    return subprocess.run(
        [str(binary), "--prove-no-entropy-runs"],
        input=b"EPR2" + data,
        capture_output=True,
        timeout=5,
        check=False,
        env={"PATH": os.defpath, "LC_ALL": "C.UTF-8"},
    )


def test_actual_redaction_uses_native_positive_ranges(binary, monkeypatch):
    source = PAD + "Ө" + TOKEN + "界 and " + TOKEN + "\n"
    expected, masked = legacy(source, monkeypatch)
    check(privacy._native_entropy_grammar())
    check(len(expected) == 2 and entropy.exact_spans(source) == expected)
    check(TOKEN not in masked and len(masked) == len(source))

    def forbidden(*args):
        pytest.fail("native positive route repeated Python entropy scoring", pytrace=False)

    monkeypatch.setattr(privacy, "Counter", forbidden)
    check(privacy.redact_sensitive(source) == masked)
    check("credential_entropy" in privacy.find_sensitive(source))


def test_fixture_oracle_and_numeric_refusal(binary, monkeypatch):
    for _, tail, _, ambiguous in json.loads(ORACLE.read_text()):
        source = PAD + tail
        expected, masked = legacy(source, monkeypatch)
        spans = entropy.exact_spans(source)
        if ambiguous:
            check(spans is None)
            check(direct(binary, source.encode()).stdout == b"EPU2")
        else:
            check(spans == expected)
        check(list(privacy._entropy_spans(source)) == expected)
        check(privacy.redact_sensitive(source) == masked)


def test_seeded_mixed_offsets(binary, monkeypatch):
    rng = random.Random(70301)
    atoms = [
        TOKEN,
        "g" * 30 + "01234",
        BALANCED * 2,
        TOKEN[:27],
        "aB01cDeF2345" * 4,
        "АӨҮ界",
        "1234567890" * 4,
    ]
    separators = [" ", "🧪", "\u2003", "\u2028", ";", "/", "\\", "()", "\r\n"]
    exact = 0
    for _ in range(80):
        source = PAD + "".join(rng.choice(atoms) + rng.choice(separators) for _ in range(10))
        expected, masked = legacy(source, monkeypatch)
        spans = entropy.exact_spans(source)
        if spans is not None:
            exact += 1
            check(spans == expected)
        check(privacy.redact_sensitive(source) == masked)
    check(exact >= 60)


def test_wire_bounds(binary, monkeypatch):
    for data in (b"\xff", b" " * (entropy.EXACT_MAX_BYTES + 1)):
        reply = direct(binary, data)
        check(reply.returncode != 0 and not reply.stdout and not reply.stderr)
    source = "🧪" * 70_000 + TOKEN
    check(entropy.exact_spans(source) is None)
    check(TOKEN not in privacy.redact_sensitive(source))


@pytest.mark.parametrize("fault", range(8))
def test_bad_receipt_keeps_oracle(monkeypatch, fault):
    source = PAD + TOKEN
    expected, masked = legacy(source, monkeypatch)
    data = source.encode()
    at = data.index(TOKEN.encode())
    records = struct.pack("<II", at, len(data))
    monkeypatch.setattr(entropy, "bundled_helper", lambda _: "/synthetic/clock")

    def call(args, **kwargs):
        check(kwargs["input"] == b"EPR2" + data)
        if fault == 0:
            raise subprocess.TimeoutExpired(args, 2)
        payload = records
        if fault == 1:
            payload = records[:-1]
        elif fault == 2:
            payload = struct.pack("<II", at + 1, len(data))
        elif fault == 3:
            payload = records * 2
        body = b"EPC2" + hashlib.sha256(data + payload).digest() + payload
        if fault == 4:
            body = b"EPC2" + bytes(32) + payload
        elif fault == 5:
            body = b"EPU2"
        return subprocess.CompletedProcess(
            args, int(fault == 6), body, b"warning" if fault == 7 else b""
        )

    monkeypatch.setattr(entropy.subprocess, "run", call)
    check(entropy.exact_spans(source) is None)
    check(list(privacy._entropy_spans(source)) == expected)
    check(privacy.redact_sensitive(source) == masked and TOKEN not in masked)


def test_policy_drift_refuses_native(monkeypatch):
    source = PAD + TOKEN
    expected, masked = legacy(source, monkeypatch)

    def forbidden(*args):
        pytest.fail("changed masking policy invoked native entropy", pytrace=False)

    monkeypatch.setattr(privacy, "MASKING_POLICY", 4)
    monkeypatch.setattr(entropy, "exact_spans", forbidden)
    check(list(privacy._entropy_spans(source)) == expected)
    check(privacy.redact_sensitive(source) == masked)
