import os
import subprocess
import sys
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory._native_helpers import bundled_helper
from ai_memory.archive_lock import archive_lock
from ai_memory.segments import SegmentBuilder
from ai_memory.store import Store
from ai_memory.sync import SnapshotError, SyncEngine


@pytest.mark.parametrize(
    "mode",
    [
        "exact",
        "changed",
        "unavailable_formatter",
        "oracle_raises",
        "oracle_finding",
        "formatter_raises",
    ],
)
def test_fresh_installed_enqueue_uses_rust_original_witness(tmp_path, monkeypatch, mode):
    if bundled_helper("memory-rust-sync-clock") is None or os.geteuid() == 0:
        pytest.skip("requires the ordinary paired wheel")
    cli = Path(sys.executable).with_name("ai-memory")
    assert cli.read_bytes()[:4] == b"\x7fELF"
    tmp_path.chmod(0o700)
    archive = tmp_path / "archive.sqlite"
    secret = "SyntheticForeignToken987654321"
    with Store(archive) as store:
        store.set_setting("notebook_id", "fixture")
        store.set_setting("archive_instance_id", "aa" * 16)
        store.ingest(
            conversation(
                external_id="fresh-session",
                messages=[
                    {**conversation()["messages"][0], "text": f"Authorization: Bearer {secret}"}
                ],
            )
        )
    built = subprocess.run(
        [cli, "--db", archive, "build"], cwd=tmp_path, capture_output=True, timeout=10
    )
    assert built.returncode == 0 and not built.stderr

    with Store(archive, existing=True) as store:
        db = store.connection
        segment, revision = db.execute("SELECT id,revision FROM segments").fetchone()
        assert db.execute("SELECT count(*) FROM outbound_revisions").fetchone()[0] == 0
        builder = SegmentBuilder(store)
        expected = builder.render_outbound(segment)
        assert secret not in expected
        if mode == "changed":
            with db:
                db.execute("UPDATE messages SET text='tampered while retaining stale digest'")
        calls = []

        def python_original(builder, segment_id):
            pytest.fail("ordinary qualified enqueue validated the original in Python again")

        monkeypatch.setattr(SegmentBuilder, "render", python_original)
        native = builder.render_outbound_native

        def render_masked(segment_id):
            calls.append(segment_id)
            if mode == "formatter_raises":
                raise OSError("synthetic installed formatter I/O failure")
            return None if mode == "unavailable_formatter" else native(segment_id)

        monkeypatch.setattr(builder, "render_outbound_native", render_masked)

        def failed_oracle(_):
            raise RuntimeError("synthetic oracle failure, not a clear verdict")

        if mode == "oracle_raises":
            monkeypatch.setattr("ai_memory.sync.redact_sensitive", failed_oracle)
        elif mode == "oracle_finding":
            monkeypatch.setattr("ai_memory.sync.find_sensitive", lambda _: ["synthetic finding"])
        engine = SyncEngine(store, builder, None, store.workspace / "sync")
        with archive_lock(store.path):
            if mode == "changed":
                with pytest.raises(SnapshotError, match="changed before"):
                    engine._enqueue()
            elif mode.startswith("oracle_"):
                with pytest.raises(SnapshotError, match="failed complete masking"):
                    engine._enqueue()
            elif mode == "formatter_raises":
                with pytest.raises(SnapshotError, match="preparation was not confirmed"):
                    engine._enqueue()
            else:
                engine._enqueue()
        rows = db.execute(
            "SELECT j.segment_id,j.revision,j.stage,j.title,o.snapshot FROM sync_jobs j "
            "JOIN outbound_revisions o USING(segment_id,revision)"
        ).fetchall()
        if mode in ("changed", "formatter_raises") or mode.startswith("oracle_"):
            assert rows == []
            assert db.execute("SELECT count(*) FROM sync_jobs").fetchone()[0] == 0
            assert db.execute("SELECT count(*) FROM outbound_revisions").fetchone()[0] == 0
            assert not list(engine.output_dir.glob("*.md"))
            assert calls == ([] if mode == "changed" else [segment])
        else:
            assert len(rows) == 1 and calls == [segment]
            row = rows[0]
            assert tuple(row)[:3] == (segment, revision, "pending")
            assert row["snapshot"] == expected.encode()
            assert (engine.output_dir / row["title"]).read_bytes() == expected.encode()
