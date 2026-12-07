"""Differential qualification of the opt-in native Docs split planner."""

import os
import random
import subprocess

import pytest

from ai_memory import web_docs_journal as journal
from ai_memory.web_docs_transport import DocsWebError

LIMIT = journal.DOCS_LIMIT - len(journal.INDEX_RECEIPT_PREFIX) - 25


@pytest.fixture
def binary(monkeypatch):
    path = os.environ.get("MEMORY_RUST_DOCS_TEST_BIN")
    if not path:
        pytest.skip("explicit local native binary required")
    monkeypatch.setenv("MEMORY_RUST_DOCS_SPLIT_BIN", path)
    return path


@pytest.mark.parametrize(
    "text",
    [
        "",
        "abc\r\nxyz\r\t\x00\x08\x0b\x0c\x1f\ue000\uf8ff\uffff😀",
        "a" * LIMIT,
        "a" * (LIMIT + 1),
        "a" * (LIMIT - 1) + "😀",
        "😀" * (LIMIT // 2 + 1),
        "a" * (LIMIT - 8193) + "\n" + "b" * 8200,
        "a" * (LIMIT - 8192) + "\n" + "b" * 8200,
        "a" * (LIMIT - 1) + "\r\n" + "b" * LIMIT + "\x00",
        "\x00" * (LIMIT // 6 + 1),
        "e\u0301👩\u200d💻" * 200000,
    ],
    ids=[
        "empty",
        "controls",
        "exact",
        "over",
        "surrogate",
        "astral",
        "lookback-out",
        "lookback-in",
        "crlf-multiple",
        "escape-growth",
        "combining-zwj",
    ],
)
def test_native_matches_python(binary, text):
    expected = journal._python_split_document(text)
    assert journal.split_document(text) == expected
    assert "".join(expected) == journal.docs_text(text)


def test_seeded_unicode_replay(binary):
    rng = random.Random(1409)
    alphabet = "a\r\n\t\x00\x0b\ue000\uf8ff😀🦊e\u0301\u200d\u2028漢"
    for _ in range(16):
        text = "".join(rng.choices(alphabet, k=rng.randrange(0, 6000)))
        assert journal.split_document(text) == journal._python_split_document(text)


def test_explicit_native_failure_does_not_fallback(monkeypatch):
    monkeypatch.setenv("MEMORY_RUST_DOCS_SPLIT_BIN", "/nonexistent/native-docs-planner")
    monkeypatch.setattr(journal, "_python_split_document", lambda _: pytest.fail("fallback"))
    with pytest.raises(DocsWebError):
        journal.split_document("private synthetic text")


def test_native_rejects_invalid_input(binary):
    for payload in (b"\xff", b"a" * (8 * 1024 * 1024 + 1)):
        result = subprocess.run(
            [binary, "--split-document"],
            input=payload,
            capture_output=True,
            timeout=15,
        )
        assert result.returncode != 0
        assert result.stdout == b""
        assert result.stderr == b"Docs split planning failed\n"


def test_default_python_route(monkeypatch):
    monkeypatch.delenv("MEMORY_RUST_DOCS_SPLIT_BIN", raising=False)
    assert journal.split_document("x\r\n😀") == ["x\n😀"]


def test_native_rejects_wrong_text(monkeypatch):
    monkeypatch.setenv("MEMORY_RUST_DOCS_SPLIT_BIN", "/synthetic/native-docs")
    monkeypatch.setattr(
        journal.subprocess,
        "run",
        lambda *args, **kwargs: subprocess.CompletedProcess(args, 0, b'["wrong"]'),
    )
    with pytest.raises(DocsWebError):
        journal.split_document("original")
