"""Exercise ordinary historical Dot-only preview on the installed native CLI."""

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
from test_store import conversation

from ai_memory.preview import preview
from ai_memory.store import Store


@pytest.mark.skipif(
    os.getenv("AI_MEMORY_REQUIRE_BUNDLED_RUNTIME") != "1", reason="requires paired installed CLI"
)
@pytest.mark.parametrize("key_byte", ["00", "73", "ff"])
def test_dot_only_historical_preview_exact_structural_report(tmp_path, key_byte):
    tmp_path.chmod(0o700)
    path = tmp_path / "archive.sqlite"
    with Store(path) as store:
        store.set_setting("receipt_key", key_byte * 32)
        example = conversation(platform="chatgpt", external_id="dot:historical-preview")
        example["messages"][0]["text"] = "Synthetic local-only transcript: never put this in stdout."
        store.ingest(example)
        db = store.connection
        cid, msg = db.execute(
            "SELECT conversation_id,id FROM messages",
        ).fetchone()
        with db:
            db.execute(
                "INSERT INTO segments(id,state,revision,created_at,content_hash) "
                "VALUES('SEG-001','sealed',3,'2025-01-01T00:00:00Z','retained')",
            )
            db.execute("INSERT INTO segment_messages VALUES('SEG-001',?,0)", (msg,))
        expected = (json.dumps(preview(store, cid), ensure_ascii=False, indent=2) + "\n").encode()
        assert b"# SEG-001" in expected and b"local-only transcript" not in expected
        previous = tuple(db.iterdump())
    bindir = tmp_path / "bin"
    bindir.mkdir(mode=0o700)
    source = Path(os.getenv("AI_MEMORY_STRUCTURAL_PREVIEW_TEST_BIN", Path(sys.executable).with_name("ai-memory")))
    cli = bindir / "ai-memory"
    shutil.copy2(source, cli)
    # Full paired runtime scope, but executing compatibility must fail.
    shim = bindir / "ai-memory-python"
    shim.write_text("#!/bin/sh\nexit 79\n")
    shim.chmod(0o700)
    actual = subprocess.run(
        [cli, "--db", path, "preview", cid],
        env={"HOME": str(tmp_path), "PATH": os.defpath, "LC_ALL": "C.UTF-8"},
        capture_output=True,
        timeout=10,
    )
    assert (actual.returncode, actual.stdout, actual.stderr) == (0, expected, b"")
    assert b"local-only transcript" not in actual.stdout
    with Store(path, existing=True) as store:
        assert tuple(store.connection.iterdump()) == previous
