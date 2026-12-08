"""Executable differential qualification for the Docs text edit planner."""

import json
import os
import random
import subprocess
from pathlib import Path
from unicodedata import category, unidata_version

import pytest

from ai_memory import web_docs_journal as journal
from ai_memory import web_text_delta as delta
from ai_memory.web_docs_protocol import editor_commands
from ai_memory.web_docs_transport import DocsWebError


@pytest.fixture
def binary():
    value = os.environ.get("MEMORY_RUST_DOCS_TEST_BIN")
    if not value:
        pytest.skip("explicit local native binary required")
    return Path(value)


def assert_parity(binary, before, after):
    expected = delta._python_text_edits(before, after)
    with delta.local_native_text_edits(binary):
        actual = delta.text_edits(before, after)
    assert actual == expected
    assert editor_commands(actual) == editor_commands(expected)
    payload = before.encode("utf-16-le")
    for edit in actual:
        payload = (
            payload[: edit.start * 2] + edit.text.encode("utf-16-le") + payload[edit.end * 2 :]
        )
    assert payload.decode("utf-16-le") == after


@pytest.mark.parametrize(
    "before,after",
    [
        ("", ""),
        ("", "😀\r\n"),
        ("😀\r\n", ""),
        ("a\u0301", "b\u0301"),
        ("a", "a\u0301"),
        ("👩\u200d💻", "👩\u200d🔧"),
        ("x\u200d", "x\u200dy"),
        ("😀a\r\nsame\nold", "😀b\r\nsame\nnew"),
        (
            "a\r\nb\rc\nd\x0be\x0cf\x1cg\x1dh\x1ei\x85j\u2028k\u2029l",
            "A\r\nb\rc\nd\x0be\x0cf\x1cg\x1dh\x1ei\x85j\u2028k\u2029L",
        ),
        ("a\nb\na\nb\n", "b\na\nb\na\n"),
        ("a\n" * 300, "b\n" * 300),
        (
            "same\n" * 10000 + "old\n" + "last\n" * 10000,
            "same\n" * 10000 + "new\n" + "last\n" * 10000,
        ),
        ("a\n" * 510000 + "x", "a\n" * 510000 + "y"),
        ("😀" * 200000 + "old", "😀" * 200000 + "new"),
        ("abc\x00xyz", "abc\x1fxyz"),
    ],
)
def test_exact_oracle(binary, before, after):
    assert_parity(binary, before, after)


def test_seeded_differential(binary):
    rng = random.Random(31784)
    alphabet = [
        "a",
        "b",
        "😀",
        "\u0301",
        "\u200d",
        "\u0903",
        "\u20dd",
        "\r",
        "\n",
        "\r\n",
        "\x85",
        "\u2028",
        "\x00",
    ]
    lines = ["a\n", "b\n", "a\r\n", "😀\n", "x\u0301\n", "\n", "z\u2029"]
    for _ in range(160):
        before = "".join(rng.choices(alphabet, k=rng.randrange(0, 80)))
        after = "".join(rng.choices(alphabet, k=rng.randrange(0, 80)))
        assert_parity(binary, before, after)
    for _ in range(160):
        before = rng.choices(lines, k=rng.randrange(1, 80))
        after = before.copy()
        for _ in range(rng.randrange(1, 12)):
            i = rng.randrange(len(after) + 1)
            after[i : i + rng.randrange(0, 4)] = rng.choices(lines, k=rng.randrange(0, 4))
        assert_parity(binary, "".join(before), "".join(after))


def test_all_mark_range_endpoints(binary):
    assert unidata_version == "15.0.0"
    # Force trimming at every transition between mark and non-mark categories.
    # One edit per case, grouped into a small bounded sample of line changes.
    points = []
    previous = False
    for n in range(0x110000):
        is_mark = category(chr(n)).startswith("M")
        if is_mark != previous:
            points.extend((n - 1, n))
        previous = is_mark
    for i in range(0, len(points), 50):
        chars = [chr(n) for n in points[i : i + 50]]
        before = "".join(f"a{c}x\nkeep-{j}\n" for j, c in enumerate(chars))
        after = "".join(f"b{c}x\nkeep-{j}\n" for j, c in enumerate(chars))
        assert_parity(binary, before, after)


def test_journal_real_planning_route(binary, monkeypatch):
    before = "😀old\n" + "keep\n" * 50
    after = "😀new\n" + "keep\n" * 50 + "a" * 70000
    expected = journal._next_target(before, after)

    def fail(*args):
        pytest.fail("Python planner used despite explicit native scope")

    monkeypatch.setattr(delta, "_python_text_edits", fail)
    with delta.local_native_text_edits(binary):
        assert journal._next_target(before, after) == expected
        assert journal._next_target("", "😀" * 70000) == "😀" * 63936


def test_native_scope_and_no_environment_override(binary, monkeypatch):
    monkeypatch.setenv("MEMORY_RUST_DOCS_DELTA_BIN", "/nonexistent")
    original = delta._python_text_edits
    with delta.local_native_text_edits(binary):
        assert delta.text_edits("a", "b") == original("a", "b")
    monkeypatch.setattr(delta, "_native_text_edits", lambda *a: pytest.fail("native leak"))
    assert delta.text_edits("a", "b") == original("a", "b")


@pytest.mark.parametrize(
    "raw",
    [
        b"[]",
        b'[{"start":true,"end":2,"text":"x"}]',
        b'[{"start":1,"end":2,"text":"x"}]',
        b'[{"start":0,"start":0,"end":2,"text":"x"}]',
        b'[{"start":0,"end":2,"text":"wrong"}]',
        b'[{"start":0,"end":2,"text":"x"},{"start":0,"end":2,"text":"x"}]',
        b'[{"start":0,"end":2,"text":"x","extra":0}]',
    ],
)
def test_reject_bad_response(binary, monkeypatch, raw):
    monkeypatch.setattr(delta, "_run_local_rust", lambda *a, **k: raw)
    monkeypatch.setattr(delta, "_python_text_edits", lambda *a: pytest.fail("fallback"))
    with delta.local_native_text_edits(binary), pytest.raises(DocsWebError) as caught:
        delta.text_edits("😀", "x")
    assert not caught.value.definitely_not_sent


def test_missing_binary_no_fallback(monkeypatch):
    monkeypatch.setattr(delta, "_python_text_edits", lambda *a: pytest.fail("fallback"))
    with delta.local_native_text_edits(Path("/nonexistent/memory-rust-docs")):
        with pytest.raises(DocsWebError):
            delta.text_edits("a", "b")


def test_wire_refusal(binary):
    packet = dict(version=1, unicode_version="15.0.0", before="a", after="b")
    bad = [
        b"\xff",
        b"{}",
        b"x" * (8 * 1024 * 1024 + 1),
        json.dumps(dict(packet, version=2)).encode(),
        json.dumps(dict(packet, unicode_version="16.0.0")).encode(),
        json.dumps(dict(packet, unexpected=1)).encode(),
        b'{"version":1,"version":1,"unicode_version":"15.0.0","before":"a","after":"b"}',
        b'{"version":1,"unicode_version":"15.0.0","before":"\\ud800","after":"b"}',
    ]
    for payload in bad:
        result = subprocess.run(
            [str(binary), "--text-edits-v1"],
            input=payload,
            capture_output=True,
            timeout=15,
        )
        assert result.returncode != 0
        assert result.stdout == b""
        assert result.stderr == b"Docs text edit planning failed\n"


@pytest.mark.asyncio
async def test_retained_pending_unchanged_on_native_refusal(monkeypatch):
    instance = object.__new__(journal.DocumentJournal)
    instance.document_id = "synthetic"
    monkeypatch.setattr(instance, "_save", lambda *a: pytest.fail("journal write"))

    async def unexpected_write(*args, **kwargs):
        pytest.fail("provider write")

    monkeypatch.setattr(instance, "_write", unexpected_write)
    record = {"text": "before", "pending": {"id": "synthetic", "text": "after"}}
    with delta.local_native_text_edits(Path("/nonexistent/memory-rust-docs")):
        with pytest.raises(DocsWebError) as caught:
            await instance._send(record)
    assert not caught.value.definitely_not_sent
    assert record == {"text": "before", "pending": {"id": "synthetic", "text": "after"}}


def test_protocol_probe(binary):
    result = subprocess.run([str(binary), "--docs-protocol"], capture_output=True, timeout=15)
    assert result.returncode == 0
    assert result.stdout == b"memory-rust-docs-v1 unicode=15.0.0\n"
    assert result.stderr == b""
