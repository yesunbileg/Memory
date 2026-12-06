import os
import random
import re
import struct
import subprocess
from pathlib import Path

import pytest

from ai_memory import privacy, rust_entropy_proof

_CLEAN = "Markdown section 123 with ordinary words and separator 🧪.\n" * 5_500
_LONG_LETTERS = "abcdefghijklmnopqrstuvwxyzABCDE"
_LONG_MIXED = "SyntheticZa9cD2eF4gH6iJ8kL0mN_B7"
_RECORD = struct.Struct("<II")


@pytest.fixture
def helper(monkeypatch, tmp_path):
    binary = tmp_path / "memory-rust-sync-clock"
    binary.touch()
    monkeypatch.setattr(rust_entropy_proof, "bundled_helper", lambda _: binary)
    return binary


def test_valid_clean_certificate_skips_regex_after_exact_independent_verification(
    monkeypatch, helper
):
    called = []

    class ForbiddenTokenizer:
        pattern = privacy._LONG_TOKEN.pattern
        flags = privacy._LONG_TOKEN.flags

        def finditer(self, text):
            pytest.fail("verified native lexical certificate repeated Python token regex")

    def run(args, **kwargs):
        assert args == [helper, "--prove-no-entropy-runs"]
        projected = kwargs["input"]
        assert projected.startswith(b"EPR1")
        assert set(projected[4:]) <= set(b"LDTS")
        assert b"ordinary" not in projected and b"123" not in projected
        called.append(projected)
        return subprocess.CompletedProcess(args, 0, b"EPC1", b"")

    monkeypatch.setattr(rust_entropy_proof.subprocess, "run", run)
    monkeypatch.setattr(privacy, "_LONG_TOKEN", ForbiddenTokenizer())
    assert privacy.find_sensitive(_CLEAN) == []
    assert privacy.redact_sensitive(_CLEAN) == _CLEAN
    assert len(called) == 2


@pytest.mark.parametrize("kind", ["omitted", "mixed", "wrong-boundary", "extra", "timeout"])
def test_false_negative_or_partial_reply_cannot_suppress_entropy(monkeypatch, helper, kind):
    text = _CLEAN + " " + _LONG_LETTERS + " 🧪 " + _LONG_MIXED + " harmless tail " * 350
    called = []
    clean_raw = text.encode()
    first_start = clean_raw.index(_LONG_LETTERS.encode())
    second_start = clean_raw.index(_LONG_MIXED.encode())
    witness = _RECORD.pack(first_start, first_start + len(_LONG_LETTERS))

    def run(args, **kwargs):
        called.append(args)
        if kind == "timeout":
            raise subprocess.TimeoutExpired(args, 2)
        reply = b"EPC1" + witness
        if kind == "mixed":
            reply += _RECORD.pack(second_start, second_start + len(_LONG_MIXED))
        elif kind == "wrong-boundary":
            reply = b"EPC1" + _RECORD.pack(first_start + 1, first_start + len(_LONG_LETTERS))
        elif kind == "extra":
            reply += b"x"
        return subprocess.CompletedProcess(args, 0, reply, b"")

    monkeypatch.setattr(rust_entropy_proof.subprocess, "run", run)
    assert "credential_entropy" in privacy.find_sensitive(text)
    assert _LONG_MIXED not in privacy.redact_sensitive(text)
    assert len(called) == 2


def test_early_mixed_or_small_document_does_not_launch_proof_child(monkeypatch, helper):
    def should_not_run(*_, **kwargs):
        pytest.fail("unsupported text should not start entropy helper")

    monkeypatch.setattr(rust_entropy_proof.subprocess, "run", should_not_run)
    assert "credential_entropy" in privacy.find_sensitive(_LONG_MIXED)
    assert "credential_entropy" in privacy.find_sensitive(_LONG_MIXED + " " + _CLEAN)
    assert "credential_entropy" in privacy.find_sensitive(_CLEAN + " " + _LONG_MIXED)


def test_real_certificate_matches_independent_randomized_byte_boundaries(monkeypatch):
    supplied = os.environ.get("MEMORY_RUST_ENTROPY_PROOF_TEST_BINARY")
    helper = (
        Path(supplied).resolve()
        if supplied
        else Path(privacy.__file__).with_name("memory-rust-sync-clock")
    )
    if not supplied and not helper.is_file():
        pytest.skip("build and supply real clock to exercise exact entropy proof")
    monkeypatch.setattr(rust_entropy_proof, "bundled_helper", lambda _: helper)
    randomizer = random.Random(212021)
    families = (
        "AaZazo",
        "012349",
        "-_",
        "AaZazo_01",
        "١ংé𝟙",
        "?!ū\u0085🧪\n\r",
    )
    for _ in range(240):
        parts = []
        for _ in range(randomizer.randrange(1, 15)):
            chars = randomizer.choice(families)
            parts.append("".join(randomizer.choices(chars, k=randomizer.randrange(0, 90))))
            parts.append(randomizer.choice((" ", "\u0301", "🧪", "", "\r\n")))
        text = "".join(parts)
        data = text.encode()
        shape = data.translate(rust_entropy_proof._SHAPE)
        result = subprocess.run(
            [helper, "--prove-no-entropy-runs"],
            input=b"EPR1" + shape,
            capture_output=True,
            timeout=2,
            check=True,
        )
        assert not result.stderr
        expected = []
        mixed = False
        for match in re.finditer(r"(?<![A-Za-z0-9_-])[A-Za-z0-9_-]{28,}", text):
            start, end = match.span()
            chunk = match.group()
            mixed |= bool(re.search(r"[A-Za-z]", chunk) and re.search(r"[0-9]", chunk))
            expected.append((len(text[:start].encode()), len(text[:end].encode())))
        reply = (
            b"EPU1" if mixed else b"EPC1" + b"".join(_RECORD.pack(*bounds) for bounds in expected)
        )
        assert result.stdout == reply, text
        assert rust_entropy_proof._verify(
            shape, shape.translate(rust_entropy_proof._TOKEN), reply
        ) is (not mixed)

    assert rust_entropy_proof.no_possible_candidates(_CLEAN + _LONG_LETTERS)
    # Clean for entropy is not clean for provider formats.
    token = "AKIAABCDEFGHIJKLMNOP"
    assert rust_entropy_proof.no_possible_candidates(_CLEAN + token)
    assert privacy.find_sensitive(_CLEAN + token) == ["api_key"]
    assert token not in privacy.redact_sensitive(_CLEAN + token)


def test_lexical_policy_change_disables_certificate(monkeypatch):
    def should_not_run(*args):
        pytest.fail("stale certificate cannot apply to a different token grammar")

    monkeypatch.setattr(rust_entropy_proof, "no_possible_candidates", should_not_run)
    monkeypatch.setattr(
        privacy,
        "_LONG_TOKEN",
        re.compile(r"(?<![A-Za-z0-9_-])[A-Za-z0-9_-]{16,}"),
    )
    new_token = "gH3jK5Lm7No9Pq2r"
    assert "credential_entropy" in privacy.find_sensitive(_CLEAN + new_token)
