"""Process-restart regression for an editor save committed without an ACK."""

import asyncio
import json
import os
import subprocess
import sys
from pathlib import Path

from test_web_docs_sync import apply_editor_commands

from ai_memory.privacy import snapshot_sha256
from ai_memory.store import Store
from ai_memory.web_docs_journal import DocumentJournal
from ai_memory.web_docs_transport import DocsReconciliationRequired

_TARGET = "Authorized editor text 🧭\n"
_DOCUMENT = "synthetic-editor"
_CRASH_AFTER_SAVE = 73


class _Editor:
    def __init__(self, provider_state, mode):
        self.path = provider_state
        self.mode = mode
        self.calls = []

    async def call(self, action, *, id, known=None):
        assert id == _DOCUMENT
        self.calls.append(action)
        if action == "prepare":
            assert self.mode == "save" and known == snapshot_sha256("")
            return {"status": "ready"}
        if action == "close":
            assert self.mode == "committed"
            return {}
        assert action == "check"
        model = json.loads(self.path.read_text(encoding="utf-8"))
        if self.mode == "stale":
            # Simulate an editor read still returning its previous model.
            return {"hash": snapshot_sha256(""), "revision": 0}
        return {"hash": snapshot_sha256(model["text"]), "revision": model["writes"]}

    async def write(self, doc, transaction, before, after, commands, *, recovering):
        assert doc == _DOCUMENT and transaction and not recovering
        assert self.mode == "save" and not self.path.exists(), (
            "A retained packet must not be replayed"
        )
        assert before == snapshot_sha256("")
        text = apply_editor_commands("", commands)
        assert after == snapshot_sha256(text)
        self.path.write_text(json.dumps({"text": text, "writes": 1}), encoding="utf-8")
        # The irreversible provider operation survived, but no ACK, error
        # handler or graceful SQLite close ran in this process.
        os._exit(_CRASH_AFTER_SAVE)


async def _run_editor_fixture(archive, provider_state, mode):
    editor = _Editor(provider_state, mode)
    with Store(archive, existing=mode != "save") as store:
        journal = DocumentJournal(store, editor, _DOCUMENT)
        if mode == "save":
            await journal.sync(_TARGET)
            raise AssertionError("Expected process exit after the provider save")
        pending = journal._load()
        assert pending["text"] == "" and pending["pending"]["text"] == _TARGET
        if mode == "stale":
            for observe in (journal.preflight_pending, lambda: journal.sync(_TARGET)):
                try:
                    await observe()
                except DocsReconciliationRequired as error:
                    assert error.observation == "prior_revision"
                else:
                    raise AssertionError("A stale editor read was accepted as save proof")
            assert journal._load() == pending
            assert editor.calls == ["check", "check"]
        else:
            await journal.preflight_pending()
            assert journal._load() == pending
            assert await journal.sync(_TARGET) == 0
            assert journal._load() == {"text": _TARGET}
            assert editor.calls == ["check", "check", "close"]


def test_lost_save_ack_survives_process_exit_and_recovers_without_replay(tmp_path):
    archive = tmp_path / "archive.sqlite"
    provider_state = tmp_path / "synthetic-editor.json"
    for mode, expected in (("save", _CRASH_AFTER_SAVE), ("stale", 0), ("committed", 0)):
        result = subprocess.run(
            [
                sys.executable,
                str(Path(__file__).resolve()),
                str(archive),
                str(provider_state),
                mode,
            ],
            capture_output=True,
            text=True,
            timeout=15,
        )
        assert result.returncode == expected, result.stdout + result.stderr
        assert json.loads(provider_state.read_text(encoding="utf-8")) == {
            "text": _TARGET,
            "writes": 1,
        }


if __name__ == "__main__":
    archive_path, editor_path, scenario = sys.argv[1:]
    asyncio.run(_run_editor_fixture(Path(archive_path), Path(editor_path), scenario))
