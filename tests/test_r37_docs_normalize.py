"""Exact native legacy Docs mode normalization after synthetic readiness proof."""

import os
import sqlite3
from contextlib import closing

import pytest
from test_bundled_inventory_warm import seed

from ai_memory import cli, rust_docs_enable, web_docs_background
from ai_memory._native_helpers import bundled_helper
from ai_memory.diagnostics import PublicInputError
from ai_memory.store import Store
from ai_memory.web_docs_publication import enable_web_docs


@pytest.mark.parametrize("mode", ["normal", "uncertain", "active", "rebound", "lost_ack"])
def test_installed_normalizes_legacy_docs_mode_only(tmp_path, monkeypatch, mode):
    if os.environ.get("AI_MEMORY_REQUIRE_NATIVE_COMMAND") != "1" or os.geteuid() == 0:
        pytest.skip("requires non-root installed native wheel")
    assert bundled_helper("memory-rust-sync-clock") is not None
    db = tmp_path / "archive.sqlite"
    storage = str(tmp_path / "fixture.json")
    with Store(db) as store:
        store.set_setting("archive_instance_id", "ab" * 16)
        store.set_setting("notebook_id", "synthetic")
        store.set_setting("storage_path", storage)
        enable_web_docs(store, "background")
        store.set_setting("docs_web_session", 42)
        seed(store, 1, foreign=True)
        with store.connection:
            if mode in {"uncertain", "active"}:
                store.connection.execute(
                    "UPDATE sync_jobs SET stage=? WHERE segment_id='SEG-001'",
                    ("uncertain" if mode == "uncertain" else "registered",),
                )
            store.connection.execute(
                "INSERT INTO google_docs_parts(segment_id,part,document_id) VALUES('SEG-001',0,'kept')"
            )
    proof, dispatched = [], []
    actual = rust_docs_enable._run_local_rust

    async def ready(path):
        assert path == storage
        proof.append(path)
        if mode == "rebound":
            with closing(sqlite3.connect(db)) as conn, conn:
                conn.execute("UPDATE settings SET value=? WHERE key='notebook_id'", ('"changed"',))

    def invoke(argv, **kwargs):
        assert proof
        if argv[1] == "--docs-enable-capability-v2":
            assert len(argv) == 2 and kwargs.get("inherited_stdin") is None
        else:
            assert argv[1] == "--normalize-docs-enable"
            assert kwargs.get("inherited_stdin") is not None
            dispatched.append(argv[1])
        out = actual(argv, **kwargs)
        if mode == "lost_ack" and argv[1] == "--normalize-docs-enable":
            assert out == b'{"version":2,"status":"committed"}\n'
            raise rust_docs_enable._BridgeError("synthetic lost receipt")
        return out

    monkeypatch.setattr(web_docs_background, "require_docs_ready", ready)
    monkeypatch.setattr(rust_docs_enable, "_run_local_rust", invoke)
    args = cli.parser().parse_args(["--db", str(db), "docs-web-enable"])
    if mode == "normal":
        assert cli.execute(args)["docs_web_enabled"] is True
    else:
        with pytest.raises(
            PublicInputError,
            match={
                "uncertain": "uncertain Markdown upload",
                "active": "Finish in-progress Markdown jobs",
                "rebound": "binding changed",
                "lost_ack": "could not be confirmed",
            }[mode],
        ):
            cli.execute(args)
    changed = mode in {"normal", "lost_ack"}
    if changed:
        assert cli.execute(args)["docs_web_enabled"] is True
    assert len(proof) == (2 if changed else 1)
    assert len(dispatched) == (0 if mode == "rebound" else 1)
    with Store(db, existing=True) as store:
        assert store.get_setting("docs_web_session") == ("background" if changed else 42)
        assert (
            store.connection.execute("SELECT revision FROM segments WHERE id='SEG-001'").fetchone()[
                0
            ]
            == 1
        )
        assert (
            store.connection.execute(
                "SELECT document_id FROM google_docs_parts WHERE segment_id='SEG-001' AND part=0"
            ).fetchone()[0]
            == "kept"
        )
