"""Ordinary wheel calls use the native pure planner without changing journal authority."""

import os
from unittest.mock import AsyncMock

import pytest

from ai_memory import web_docs_journal as journal
from ai_memory import web_text_delta as delta
from ai_memory._native_helpers import bundled_helper
from ai_memory.web_docs_transport import DocsWebError


@pytest.fixture
def bundled_docs(monkeypatch):
    monkeypatch.delenv("MEMORY_RUST_DOCS_SPLIT_BIN", raising=False)
    helper = bundled_helper("memory-rust-docs")
    if helper is None and os.environ.get("AI_MEMORY_REQUIRE_DOCS_PLANNER") != "1":
        pytest.skip("requires a wheel with the package-owned Docs planner")
    assert helper is not None
    return helper


def test_installed_default_routes_use_pure_rust_and_preserve_raw(bundled_docs, monkeypatch):
    before = "a\r\nunchanged 👩\u200d💻\n"
    after = before.replace("a\r", "b\r") + 'archive_password:\n  default: "fixture-value"\n'
    expected_parts = journal._python_split_document(after)
    expected_edits = delta._python_text_edits(before, after)
    calls = []
    bridge = delta._run_local_rust

    def observe(argv, **kwargs):
        assert argv[0] == str(bundled_docs)
        calls.append(argv[1])
        return bridge(argv, **kwargs)

    def forbidden(*_args, **_kwargs):
        pytest.fail("ordinary installed path called the Python planner")

    monkeypatch.setattr(journal, "_run_local_rust", observe)
    monkeypatch.setattr(delta, "_run_local_rust", observe)
    monkeypatch.setattr(journal, "_python_split_document", forbidden)
    monkeypatch.setattr(delta, "_python_text_edits", forbidden)
    assert journal.split_document(after) == expected_parts
    assert delta.text_edits(before, after) == expected_edits
    assert "fixture-value" in "".join(expected_parts)
    assert calls == ["--split-document", "--text-edits-v1"]


@pytest.mark.asyncio
async def test_installed_bad_plan_retains_pending_without_a_provider_call(bundled_docs, monkeypatch):
    instance = object.__new__(journal.DocumentJournal)
    instance.document_id = "synthetic"
    instance._save = AsyncMock()
    instance._write = AsyncMock()
    monkeypatch.setattr(delta, "_run_local_rust", lambda *_args, **_kwargs: b"[]")
    record = {"text": "original", "pending": {"id": "synthetic-attempt", "text": "different"}}
    with pytest.raises(DocsWebError) as exc:
        await instance._send(record)
    assert exc.value.code == "docs_web_text_edits_failed"
    assert not exc.value.definitely_not_sent
    instance._save.assert_not_called()
    instance._write.assert_not_called()
    assert record["pending"] == {"id": "synthetic-attempt", "text": "different"}
