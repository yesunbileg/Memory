"""Synthetic authenticated-proof seam with the genuine packaged Docs owner."""

import os
import sqlite3
from contextlib import closing

import pytest
from test_bundled_inventory_warm import seed

from ai_memory import cli, rust_docs_enable, web_docs_background
from ai_memory._native_helpers import bundled_helper
from ai_memory.diagnostics import PublicInputError
from ai_memory.store import Store


@pytest.mark.parametrize(
    "mode", ["first", "lost_ack", "held", "active", "rebound", "post_rebound", "exhausted"]
)
def test_installed_first_docs_cutover(tmp_path, monkeypatch, mode):
    if os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1" or os.geteuid() == 0:
        pytest.skip("requires non-root installed native wheel")
    assert bundled_helper("memory-rust-sync-clock") is not None
    db = tmp_path / "archive.sqlite"
    storage = str(tmp_path / "fixture.json")
    with Store(db) as store:
        store.set_setting("archive_instance_id", "ab" * 16)
        store.set_setting("notebook_id", "synthetic")
        store.set_setting("storage_path", storage)
        seed(store, 3, foreign=True)
        with store.connection:
            store.connection.execute("UPDATE segments SET state='retired' WHERE id='SEG-002'")
            store.connection.execute(
                "UPDATE sync_jobs SET stage='missing' WHERE segment_id='SEG-003'"
            )
            if mode == "held":
                store.connection.execute(
                    "UPDATE sync_jobs SET stage='registered' WHERE segment_id='SEG-002'"
                )
                store.connection.execute(
                    "UPDATE sync_jobs SET stage='uncertain' WHERE segment_id='SEG-001'"
                )
            if mode == "exhausted":
                store.connection.execute(
                    "UPDATE segments SET revision=9223372036854775807 WHERE id='SEG-001'"
                )
            if mode == "active":
                store.connection.execute(
                    "UPDATE sync_jobs SET stage='cleanup' WHERE segment_id='SEG-001'"
                )
    probes, dispatched = [], []
    actual = rust_docs_enable._run_local_rust

    def change_binding():
        with closing(sqlite3.connect(db)) as changed, changed:
            changed.execute("UPDATE settings SET value=? WHERE key='notebook_id'", ('"different"',))

    async def ready(path):
        assert path == storage
        probes.append(path)
        if mode == "rebound":
            change_binding()

    def invoke(argv, **kwargs):
        assert probes
        if argv[1] == "--docs-enable-capability-v1":
            assert len(argv) == 2
            assert kwargs.get("inherited_stdin") is None
        else:
            assert argv[1] == "--commit-docs-enable"
            assert kwargs.get("inherited_stdin") is not None
            dispatched.append(argv[1])
        out = actual(argv, **kwargs)
        if mode == "lost_ack" and len(argv) == 3:
            assert b"committed" in out
            raise rust_docs_enable._BridgeError("synthetic lost receipt")
        if mode == "post_rebound" and len(argv) == 3:
            assert b"committed" in out
            change_binding()
        return out

    monkeypatch.setattr(web_docs_background, "require_docs_ready", ready)
    monkeypatch.setattr(rust_docs_enable, "_run_local_rust", invoke)
    args = cli.parser().parse_args(["--db", str(db), "docs-web-enable"])
    if mode == "first":
        assert cli.execute(args)["docs_web_enabled"] is True
    else:
        pattern = {
            "lost_ack": "could not be confirmed",
            "held": "uncertain Markdown upload",
            "active": "Finish in-progress Markdown jobs",
            "rebound": "binding changed",
            "post_rebound": "could not be confirmed",
            "exhausted": "could not be confirmed",
        }[mode]
        with pytest.raises(PublicInputError, match=pattern):
            cli.execute(args)
    changed = mode in {"first", "lost_ack", "post_rebound"}
    repeated = mode in {"first", "lost_ack"}
    if repeated:
        # Even an unknown ACK must not trigger a second switch. An explicit
        # future invocation sees background already enabled.
        assert cli.execute(args)["docs_web_enabled"] is True
    assert len(probes) == (2 if repeated else 1)
    assert len(dispatched) == (0 if mode == "rebound" else 1)
    with Store(db, existing=True) as store:
        assert store.get_setting("docs_web_session") == ("background" if changed else None)
        assert [
            row[0] for row in store.connection.execute("SELECT revision FROM segments ORDER BY id")
        ] == [2 if changed else 9223372036854775807 if mode == "exhausted" else 1, 1, 1, 1]
        tables = store.connection.execute(
            "SELECT name FROM sqlite_schema WHERE name IN (?,?) ORDER BY name",
            ("google_docs_parts", "google_docs_publications"),
        )
        assert [row[0] for row in tables] == (
            ["google_docs_parts", "google_docs_publications"] if changed else []
        )
