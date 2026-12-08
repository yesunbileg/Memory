"""The installed Sync clock owns the retained repair clear, not a remote replay."""

import sqlite3
from types import SimpleNamespace

import pytest

from ai_memory import rust_docs_retain_repair as writer
from ai_memory import rust_live_sync_clock
from ai_memory.archive_lock import archive_lock
from ai_memory.privacy import snapshot_sha256
from ai_memory.store import Store
from ai_memory.web_docs_journal import DocumentJournal
from ai_memory.web_docs_publication import enable_web_docs
from ai_memory.web_docs_transport import DocsReconciliationRequired


@pytest.mark.parametrize(
    "mode",
    [
        "committed",
        "lost_ack",
        "prior",
        "generation_aba",
        "source_rebind",
        "prelaunch_aba",
        "no_ack",
    ],
)
async def test_installed_retained_docs_repair_is_single_local_cas(tmp_path, monkeypatch, mode):
    binary = rust_live_sync_clock._binary()
    if not binary.is_file():
        pytest.skip("requires installed paired wheel")
    target = "archive 🪶\n"
    old_remote = "remote-only text"
    pending = {
        "text": target,
        "repair": True,
        "repair_pending": {"before": snapshot_sha256(old_remote), "after": snapshot_sha256(target)},
    }
    observed = []
    native_launch = writer.subprocess.Popen
    native_recv = writer._recv

    def launch(argv, **kwargs):
        assert argv[1] == "--adopt-docs-repair"
        if mode == "no_ack":
            raise OSError("test launch failure")
        if mode in ("source_rebind", "prelaunch_aba"):
            other = sqlite3.connect(store.path)
            try:
                with other:
                    other.execute("UPDATE google_docs_parts SET source_id='replacement'")
                if mode == "prelaunch_aba":
                    with other:
                        other.execute("UPDATE google_docs_parts SET source_id='source'")
            finally:
                other.close()
        return native_launch(argv, **kwargs)

    def recv(fd, expected, timeout):
        ready = native_recv(fd, expected, timeout)
        if ready:
            observed.append(expected)
        return ready and not (mode == "lost_ack" and expected == b"K")

    monkeypatch.setattr(
        writer,
        "subprocess",
        SimpleNamespace(
            Popen=launch, PIPE=writer.subprocess.PIPE, DEVNULL=writer.subprocess.DEVNULL
        ),
    )
    monkeypatch.setattr(writer, "_recv", recv)
    tmp_path.chmod(0o700)
    with Store(tmp_path / "archive") as store:
        store.set_setting("notebook_id", "fixture")
        enable_web_docs(store, 8)
        with store.connection as db:
            db.execute(
                """INSERT INTO segments(id,state,revision,created_at)
                   VALUES('fixture','sealed',3,'2026-01-01')"""
            )
            db.execute(
                """INSERT INTO google_docs_parts(segment_id,part,document_id,source_id)
                   VALUES('fixture',0,'document','source')"""
            )

        class Remote:
            async def read_repair_base(self, doc):
                assert doc == "document"
                text = old_remote if mode == "prior" else target
                return {"text": text, "hash": snapshot_sha256(text), "revision": 17}

            async def call(self, action, *, id):
                assert (action, id) == ("close", "document")
                if mode == "generation_aba":
                    with store.connection as db:
                        db.execute("UPDATE segments SET revision=4 WHERE id='fixture'")
                        db.execute("UPDATE segments SET revision=3 WHERE id='fixture'")

        with archive_lock(store.path):
            journal = DocumentJournal(store, Remote(), "document", before_mutation=lambda: None)
            journal._save(pending)
            save = journal._save

            def no_python_clear(record):
                assert record == {"text": target}
                assert journal._load() == {**pending, "repair_pending": None}
                save(record)

            monkeypatch.setattr(journal, "_save", no_python_clear)
            if mode == "committed":
                assert await journal.sync_mirror(target) == 0
                assert journal._load() == {"text": target}
                assert observed == [b"P", b"K", b"A"]
            else:
                with pytest.raises(DocsReconciliationRequired) as hold:
                    await journal.sync_mirror(target)
                assert (
                    hold.value.observation
                    == {
                        "prior": "prior_revision",
                        "generation_aba": "journal_changed",
                        "source_rebind": "journal_changed",
                        "prelaunch_aba": "journal_changed",
                        "lost_ack": "read_unavailable",
                        "no_ack": "read_unavailable",
                    }[mode]
                )
                expected = {**pending, "repair_pending": None} if mode == "lost_ack" else pending
                assert journal._load() == expected
                assert observed == {
                    "prelaunch_aba": [b"P"],
                    "lost_ack": [b"P", b"K"],
                }.get(mode, [])
